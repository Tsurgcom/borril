use crate::context::ActorContext;
use crate::store::shared::retry_store_op;
use crate::store::{BorrilStore, StoreError};
use crate::time::now_epoch_ms;
use crate::tools::{MAY_HAVE_RUN, OutputHygiene};
use crate::typed_tool::FATAL_TOOL_ERROR_PREFIX;
use borril_kernel::{
    CancelReason, InstanceId, InstanceState, KernelEvent, ToolExecutionOutcome, ToolReceipt,
    TrustLevel, TurnPhase,
};
use serde_json::Value;
use std::sync::Arc;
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

pub(crate) async fn note_receipts_before_a_stop(
    store: &dyn BorrilStore,
    state: &mut InstanceState,
    event: &KernelEvent,
    cancel: Option<&CancellationToken>,
) {
    let Some(turn) = state.active_turn.as_ref() else {
        return;
    };
    let TurnPhase::ExecutingTools { batch_id, .. } = &turn.phase else {
        return;
    };
    let stops_the_calls = match event {
        KernelEvent::CancelRequested { reason } => !matches!(reason, CancelReason::DaemonHandoff),
        KernelEvent::TimeBudgetElapsed {
            batch_id: stopped, ..
        } => stopped == batch_id,
        _ => false,
    };
    if !stops_the_calls {
        return;
    }
    let turn_id = turn.turn_id.clone();
    if let Some(cancel) = cancel {
        cancel.cancel();
    }
    let stored = load_receipts(store, &state.id).await.unwrap_or_else(|e| {
        tracing::error!(instance_id = %state.id.canonical(), error = %e, "loading tool receipts failed");
        Vec::new()
    });
    for recovered in receipts_recovered(stored) {
        if matches!(&recovered, KernelEvent::ReceiptsRecovered { turn_id: id, .. } if *id == turn_id)
        {
            borril_kernel::step(state, recovered);
        }
    }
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
