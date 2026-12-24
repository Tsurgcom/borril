use crate::context::ActorContext;
use crate::store::shared::retry_store_op;
use crate::store::{BorrilStore, StoreError};
use crate::time::now_epoch_ms;
use crate::tools::OutputHygiene;
use crate::typed_tool::FATAL_TOOL_ERROR_PREFIX;
use borril_kernel::{
    CancelReason, InstanceId, InstanceState, KernelEvent, MAY_HAVE_RUN, StoppedCalls,
    ToolExecutionOutcome, ToolReceipt, TrustLevel, TurnPhase,
};
use serde_json::Value;
use std::sync::{Arc, Mutex as StdMutex};
use thiserror::Error;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

/// Why a receipt was not recorded, from [`ReceiptSink::record`].
#[derive(Debug, Error)]
pub enum ReceiptError {
    /// The call has already ended, so its result stands.
    #[error("the tool call has already ended, so its receipt was not recorded")]
    CallEnded,
    /// The call was cancelled while the receipt was being stored.
    #[error("the tool call was cancelled, so the model may not see its receipt")]
    Cancelled,
    /// The store refused the write.
    #[error("the receipt was not recorded: {0}")]
    Store(#[from] StoreError),
}

/// Records what a running tool call has done outside Borril.
///
/// A call that is cut off after its receipt, by a crash, a timeout or a lost host, is
/// answered with the receipt instead of being treated as unknown.
#[derive(Clone, Default)]
pub struct ReceiptSink {
    call: Option<Arc<ReceiptCall>>,
}

struct ReceiptCall {
    store: Arc<dyn BorrilStore>,
    hygiene: Arc<OutputHygiene>,
    ctx: ActorContext,
    call_id: String,
    trust: TrustLevel,
    slot: Mutex<Slot>,
}

#[derive(Default)]
struct Slot {
    ended: bool,
    content: Option<Value>,
}

/// The calls of a batch whose tool has been called.
///
/// Stopping the batch and calling a tool exclude each other: a call either is among the ones
/// that [`stop`](Self::stop) returns or never reaches its tool.
#[derive(Clone, Default)]
pub struct StartedCalls(Arc<StdMutex<StartedState>>);

#[derive(Default)]
struct StartedState {
    stopped: bool,
    calls: Vec<String>,
}

impl StartedCalls {
    /// Records that the call's tool is about to be called. Returns `false` when the batch has
    /// been stopped, and then the tool must not be called.
    pub fn begin(&self, call_id: &str) -> bool {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if !state.stopped {
            state.calls.push(call_id.to_string());
        }
        !state.stopped
    }

    /// Keeps every further call from starting, and returns the ones that had started.
    pub fn stop(&self) -> Vec<String> {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        state.stopped = true;
        state.calls.clone()
    }
}

#[derive(Clone)]
pub(crate) struct ActiveBatch {
    pub(crate) cancel: CancellationToken,
    pub(crate) started: StartedCalls,
}

impl ActiveBatch {
    pub(crate) fn new(cancel: CancellationToken) -> Self {
        Self {
            cancel,
            started: StartedCalls::default(),
        }
    }

    pub(crate) fn stop(&self) -> Vec<String> {
        let started = self.started.stop();
        self.cancel.cancel();
        started
    }
}

pub(crate) async fn load_receipts(
    store: &dyn BorrilStore,
    instance_id: &InstanceId,
) -> Result<Vec<(ToolReceipt, bool)>, StoreError> {
    retry_store_op(|| store.load_tool_receipts(instance_id)).await
}

pub(crate) fn receipts_recovered(stored: Vec<(ToolReceipt, bool)>) -> Vec<KernelEvent> {
    let mut turns: Vec<(String, bool, Vec<ToolReceipt>)> = Vec::new();
    for (receipt, turn_ended) in stored {
        match turns.iter_mut().find(|(id, ..)| *id == receipt.turn_id) {
            Some((_, _, receipts)) => receipts.push(receipt),
            None => turns.push((receipt.turn_id.clone(), turn_ended, vec![receipt])),
        }
    }
    turns
        .into_iter()
        .map(
            |(turn_id, turn_ended, receipts)| KernelEvent::ReceiptsRecovered {
                turn_id,
                receipts,
                turn_ended,
            },
        )
        .collect()
}

/// Stops the calls of the running batch, and returns what they had done.
///
/// A receipt that is still being stored then is refused as cancelled, so a tool that was told
/// its receipt counts never has it left out here.
pub(crate) async fn stop_calls(
    store: &dyn BorrilStore,
    state: &InstanceState,
    batch: Option<&ActiveBatch>,
) -> Result<StoppedCalls, StoreError> {
    let started = batch.map(ActiveBatch::stop).unwrap_or_default();
    let turn_id = state.active_turn.as_ref().map(|turn| turn.turn_id.as_str());
    let receipts = load_receipts(store, &state.id)
        .await?
        .into_iter()
        .map(|(receipt, _)| receipt)
        .filter(|receipt| Some(receipt.turn_id.as_str()) == turn_id)
        .collect();
    Ok(StoppedCalls { receipts, started })
}

/// Tells the kernel what the calls that `event` is about to end had done.
pub(crate) async fn note_calls_before_a_stop(
    store: &dyn BorrilStore,
    state: &mut InstanceState,
    event: &KernelEvent,
    batch: Option<&ActiveBatch>,
) -> Result<(), StoreError> {
    let elapsed = match event {
        KernelEvent::CancelRequested {
            reason: CancelReason::DaemonHandoff,
        } => return Ok(()),
        KernelEvent::CancelRequested { .. } => None,
        KernelEvent::TimeBudgetElapsed { batch_id, .. } => Some(*batch_id),
        _ => return Ok(()),
    };
    let Some(turn) = state.active_turn.as_ref() else {
        if elapsed.is_none() && state.suspended.is_some() {
            for recovered in receipts_recovered(load_receipts(store, &state.id).await?) {
                borril_kernel::step(state, recovered);
            }
        }
        return Ok(());
    };
    let TurnPhase::ExecutingTools { batch_id, .. } = turn.phase else {
        return Ok(());
    };
    if elapsed.is_none_or(|elapsed| elapsed == batch_id) {
        let stopped = stop_calls(store, state, batch).await?;
        borril_kernel::step(state, KernelEvent::CallsStopped { batch_id, stopped });
    }
    Ok(())
}

impl std::fmt::Debug for ReceiptSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReceiptSink")
            .field("connected", &self.call.is_some())
            .finish()
    }
}

impl ReceiptSink {
    pub(crate) fn new(
        store: Arc<dyn BorrilStore>,
        hygiene: Arc<OutputHygiene>,
        ctx: &ActorContext,
        call_id: &str,
        trust: TrustLevel,
    ) -> Self {
        let mut ctx = ctx.clone();
        ctx.receipts = Self::default();
        Self {
            call: Some(Arc::new(ReceiptCall {
                store,
                hygiene,
                ctx,
                call_id: call_id.to_string(),
                trust,
                slot: Mutex::default(),
            })),
        }
    }

    /// Stores `content` as the call's receipt, replacing an earlier one, and returns once it
    /// is durable.
    ///
    /// Secrets are masked and long content is shortened as in a tool result. A sink that
    /// belongs to no running call, such as the default one, does nothing.
    ///
    /// # Errors
    ///
    /// Fails when the call has ended or been cancelled, or when the store refuses the write.
    /// The effect the receipt describes has still happened.
    pub async fn record(&self, content: Value) -> Result<(), ReceiptError> {
        let Some(call) = &self.call else {
            return Ok(());
        };
        let mut slot = call.slot.lock().await;
        if slot.ended {
            return Err(ReceiptError::CallEnded);
        }
        let now_ms = now_epoch_ms();
        let (content, _) = call
            .hygiene
            .sanitize_and_maybe_spill(
                call.store.as_ref(),
                &call.ctx,
                &call.call_id,
                content,
                call.trust,
                now_ms,
            )
            .await;
        let receipt = ToolReceipt {
            turn_id: call.ctx.turn_id.clone(),
            call_id: call.call_id.clone(),
            content,
            trust: call.trust,
            created_at_ms: now_ms,
        };
        retry_store_op(|| {
            call.store
                .put_tool_receipt_fenced(&call.ctx.instance_id, call.ctx.fence, &receipt)
        })
        .await?;
        slot.content = Some(receipt.content);
        if call.ctx.cancel.is_cancelled() {
            return Err(ReceiptError::Cancelled);
        }
        Ok(())
    }

    pub(crate) async fn settle(&self, outcome: ToolExecutionOutcome) -> ToolExecutionOutcome {
        let Some(call) = &self.call else {
            return outcome;
        };
        let mut slot = call.slot.lock().await;
        slot.ended = true;
        let ToolExecutionOutcome::Error { message } = outcome else {
            return outcome;
        };
        let Some(content) = slot
            .content
            .take()
            .filter(|_| !message.starts_with(FATAL_TOOL_ERROR_PREFIX))
        else {
            return ToolExecutionOutcome::Error { message };
        };
        if !message.ends_with(MAY_HAVE_RUN) {
            return ToolExecutionOutcome::Error {
                message: format!(
                    "{message}\n\nBefore this error, the call recorded a receipt of what it had done: {content}"
                ),
            };
        }
        let content = ToolReceipt::result_content(content);
        ToolExecutionOutcome::Ok {
            details: None,
            raw_byte_len: content.to_string().len(),
            content,
            profile_patch: None,
            trust: call.trust,
            attachments: Vec::new(),
        }
    }
}
