use crate::actor::AgentEventSubscription;
use crate::agent_def::DEFAULT_PORT_ID;
use crate::events::AgentEvent;
use crate::runtime::{BorrilRuntime, RuntimeError};
use crate::schedules::{NewSchedule, ScheduleAt};
use crate::store::{
    DurableEventRecord, InstanceDeletion, InstanceExport, NotebookDoc, NotebookEntry,
    NotebookUsage, Schedule, StoreError, SubagentRecord,
};
use crate::subagent::SubagentResult;
use borril_kernel::{
    CancelScope, ContentPart, DenialSource, HostEvent, InstanceId, ResumeDecision, TokenUsage,
    TurnOutcome,
};
use borril_providers::CostBreakdown;
use futures::stream::{self, BoxStream, Stream, StreamExt};
use serde_json::{Value, json};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct TurnInput {
    pub payload: Value,
    pub attachments: Vec<ContentPart>,
    pub host_truth: Option<Value>,
}

impl TurnInput {
    pub fn text(message: impl Into<String>) -> Self {
        Self {
            payload: json!({ "message": message.into() }),
            attachments: Vec::new(),
            host_truth: None,
        }
    }

    pub fn json(payload: Value) -> Self {
        Self {
            payload,
            attachments: Vec::new(),
            host_truth: None,
        }
    }

    pub fn with_attachments(mut self, attachments: Vec<ContentPart>) -> Self {
        self.attachments = attachments;
        self
    }

    pub fn with_host_truth(mut self, host_truth: Value) -> Self {
        self.host_truth = Some(host_truth);
        self
    }
}

impl From<&str> for TurnInput {
    fn from(s: &str) -> Self {
        Self::text(s)
    }
}

impl From<String> for TurnInput {
    fn from(s: String) -> Self {
        Self::text(s)
    }
}

impl From<Value> for TurnInput {
    fn from(v: Value) -> Self {
        Self::json(v)
    }
}

#[derive(Clone, Debug)]
pub struct TurnResult {
    pub turn_id: String,
    pub text: String,
    pub output: Value,
    pub outcome: TurnOutcome,
    /// The tokens of the turn's own model calls and of the permission judge.
    pub usage: TokenUsage,
    /// What the turn cost, in US dollars: its model calls, each at its own price, and those of
    /// its subagents, the permission judge, compaction and web search. For a suspended turn,
    /// what its own model calls cost since it started or was resumed.
    pub cost: f64,
}

/// What [`Session::submit`] did with a line the user typed.
pub enum SessionInput {
    /// The line became a message; the turn streams its events.
    Turn(TurnStream),
    /// The line ran a command and no turn started.
    Command(crate::CommandOutcome),
}

pub struct TurnStream {
    turn_id: String,
    stream: BoxStream<'static, AgentEvent>,
}

async fn recover_turn_terminal(
    runtime: &BorrilRuntime,
    instance_id: &InstanceId,
    turn_id: &str,
) -> Result<Option<AgentEvent>, StoreError> {
    const PAGE: usize = 256;
    let Some(info) = runtime.store().inspect_instance(instance_id).await? else {
        return Ok(None);
    };
    let mut end_exclusive = info.latest_event_seq.saturating_add(1);
    while end_exclusive > 1 {
        let after_seq = end_exclusive.saturating_sub(PAGE as u64 + 1);
        let records = runtime
            .store()
            .events_since(instance_id, after_seq, PAGE)
            .await?;
        let earlier = records.iter().filter(|rec| rec.event_seq < end_exclusive);
        let Some(oldest) = earlier.clone().map(|rec| rec.event_seq).min() else {
            break;
        };
        if let Some(progress) = last_progress(earlier, turn_id) {
            return Ok(ending(progress));
        }
        end_exclusive = oldest;
    }
    Ok(None)
}

/// How the turn ended after event `seen`, with the last event read. A failed read returns
/// nothing, so that the next one starts from `seen` again.
async fn ending_since(
    runtime: &BorrilRuntime,
    instance_id: &InstanceId,
    turn_id: &str,
    mut seen: u64,
) -> Result<(u64, Option<AgentEvent>), StoreError> {
    const PAGE: usize = 256;
    let mut ended = None;
    loop {
        let records = runtime
            .store()
            .events_since(instance_id, seen, PAGE)
            .await?;
        seen = records.last().map_or(seen, |rec| rec.event_seq);
        if let Some(progress) = last_progress(records.iter(), turn_id) {
            ended = ending(progress);
        }
        if records.len() < PAGE {
            return Ok((seen, ended));
        }
    }
}

/// The last stored event that says where a turn stands: ended, waiting or answered.
fn last_progress<'a>(
    records: impl DoubleEndedIterator<Item = &'a DurableEventRecord>,
    turn_id: &str,
) -> Option<&'a HostEvent> {
    records
        .rev()
        .filter(|rec| rec.turn_id == turn_id)
        .map(|rec| &rec.event)
        .find(|event| {
            matches!(
                event,
                HostEvent::TurnFinished { .. }
                    | HostEvent::TurnSuspended { .. }
                    | HostEvent::InteractionAnswered { .. }
            )
        })
}

fn ending(progress: &HostEvent) -> Option<AgentEvent> {
    match progress {
        HostEvent::InteractionAnswered { .. } => None,
        event => AgentEvent::from_host_event(event),
    }
}

const STORE_POLL: Duration = Duration::from_secs(1);

/// Follows a turn through the store while no resident of this runtime is known to run it: its
/// session may still be leased to a process that died or to one that is alive.
struct StoreFollower {
    seen_seq: Option<u64>,
    next_poll: tokio::time::Instant,
}

enum Stored {
    Ended(Box<AgentEvent>),
    Pending,
    Gone,
}

impl StoreFollower {
    fn new() -> Self {
        Self {
            seen_seq: None,
            next_poll: tokio::time::Instant::now() + STORE_POLL,
        }
    }

    async fn poll(
        &mut self,
        runtime: &BorrilRuntime,
        instance_id: &InstanceId,
        turn_id: &str,
    ) -> Stored {
        self.next_poll = tokio::time::Instant::now() + STORE_POLL;
        let stopping = runtime.inner().is_shutting_down();
        let info = match runtime.store().inspect_instance(instance_id).await {
            Ok(Some(info)) => info,
            Err(_) if !stopping => return Stored::Pending,
            _ => return Stored::Gone,
        };
        let read = match self.seen_seq {
            None => recover_turn_terminal(runtime, instance_id, turn_id)
                .await
                .map(|ended| (info.latest_event_seq, ended)),
            Some(seen) => ending_since(runtime, instance_id, turn_id, seen).await,
        };
        let ended = match read {
            Ok((seen, ended)) => {
                self.seen_seq = Some(seen);
                ended
            }
            Err(_) if !stopping => return Stored::Pending,
            Err(_) => return Stored::Gone,
        };
        match ended {
            Some(event) => Stored::Ended(Box::new(event)),
            None if !stopping && info.mailbox_queued + info.mailbox_claimed > 0 => Stored::Pending,
            None => Stored::Gone,
        }
    }
}

impl TurnStream {
    pub(crate) fn new(
        runtime: BorrilRuntime,
        instance_id: InstanceId,
        turn_id: String,
        sub: AgentEventSubscription,
    ) -> Self {
        struct State {
            runtime: BorrilRuntime,
            instance_id: InstanceId,
            turn_id: String,
            sub: AgentEventSubscription,
            store: Option<StoreFollower>,
            finished: bool,
            pending_recovery: Option<AgentEvent>,
        }

        let state = State {
            runtime,
            instance_id,
            turn_id: turn_id.clone(),
            store: sub.watches().then(StoreFollower::new),
            sub,
            finished: false,
            pending_recovery: None,
        };

        let inner = stream::unfold(state, |mut st| async move {
            if st.finished {
                return None;
            }
            if let Some(ev) = st.pending_recovery.take() {
                if ev.is_terminal() {
                    st.finished = true;
                }
                return Some((ev, st));
            }

            loop {
                let received = match &mut st.store {
                    None => st.sub.recv().await,
                    Some(store) => {
                        match tokio::time::timeout_at(store.next_poll, st.sub.recv()).await {
                            Ok(received) => received,
                            Err(_) => {
                                match store.poll(&st.runtime, &st.instance_id, &st.turn_id).await {
                                    Stored::Ended(event) => {
                                        st.finished = true;
                                        return Some((*event, st));
                                    }
                                    Stored::Pending => continue,
                                    Stored::Gone => return None,
                                }
                            }
                        }
                    }
                };
                match received {
                    Some(AgentEvent::Gap { missed, channel }) => {
                        match recover_turn_terminal(&st.runtime, &st.instance_id, &st.turn_id).await
                        {
                            Ok(ended) => st.pending_recovery = ended,
                            Err(_) => st.store = Some(StoreFollower::new()),
                        }
                        return Some((AgentEvent::Gap { missed, channel }, st));
                    }
                    Some(ev) => {
                        if ev.turn_id() != Some(st.turn_id.as_str()) {
                            continue;
                        }
                        if ev.is_terminal() {
                            st.finished = true;
                        }
                        return Some((ev, st));
                    }
                    None => {
                        st.sub = st.runtime.subscribe_instance(&st.instance_id).agent_only();
                        let mut store = StoreFollower::new();
                        match store.poll(&st.runtime, &st.instance_id, &st.turn_id).await {
                            Stored::Ended(event) => {
                                st.finished = true;
                                return Some((*event, st));
                            }
                            Stored::Pending => st.store = Some(store),
                            Stored::Gone => return None,
                        }
                    }
                }
            }
        });

        Self {
            turn_id,
            stream: Box::pin(inner),
        }
    }

    pub fn turn_id(&self) -> &str {
        &self.turn_id
    }

    /// Waits for the turn to end and returns how it ended, whether it completed, suspended or
    /// failed.
    ///
    /// Check [`TurnResult::outcome`] before using the text. [`Session::run`] instead returns
    /// an error for a failed turn.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Validation`] if the stream ends without the turn's end.
    pub async fn collect_result(mut self) -> Result<TurnResult, RuntimeError> {
        let mut streamed_text = String::new();
        let mut total_cost = 0.0f64;
        let mut last_usage = TokenUsage::default();
        let mut final_outcome: Option<TurnOutcome> = None;

        while let Some(ev) = self.next().await {
            match ev {
                AgentEvent::MessageStart { .. } => streamed_text.clear(),
                AgentEvent::MessageDelta { delta, .. } => streamed_text.push_str(&delta),
                AgentEvent::MessageEnd { text, .. } => streamed_text = text,
                AgentEvent::StreamReset { .. } | AgentEvent::Retrying { .. } => {
                    streamed_text.clear();
                }
                AgentEvent::Usage {
                    cost_usd, usage, ..
                } => {
                    total_cost += cost_usd;
                    last_usage.accumulate(&usage);
                }
                AgentEvent::Suspended { interaction, .. } => {
                    final_outcome = Some(TurnOutcome::Suspended {
                        interaction,
                        usage: last_usage,
                    });
                }
                AgentEvent::TurnFinished { outcome, cost, .. } => {
                    if let Some(cost) = cost {
                        total_cost = CostBreakdown::from(cost).total_usd;
                    }
                    final_outcome = Some(outcome);
                }
                _ => {}
            }
        }

        let outcome = final_outcome.ok_or_else(|| {
            RuntimeError::Validation(format!(
                "turn '{}' stream ended without a terminal event",
                self.turn_id
            ))
        })?;

        let (output, usage) = match &outcome {
            TurnOutcome::Completed { output, usage } => (output.clone(), *usage),
            TurnOutcome::Suspended { usage, .. } => (Value::Null, *usage),
            TurnOutcome::GateFailed {
                last_draft, usage, ..
            } => (last_draft.clone(), *usage),
            TurnOutcome::Failed { usage, .. } => (Value::Null, *usage),
            TurnOutcome::BudgetExhausted { output, usage } => (output.clone(), *usage),
        };

        let text = if !streamed_text.is_empty()
            && !matches!(outcome, TurnOutcome::BudgetExhausted { .. })
        {
            streamed_text
        } else {
            match &output {
                Value::String(s) => s.clone(),
                Value::Null => String::new(),
                other => other.to_string(),
            }
        };

        Ok(TurnResult {
            turn_id: self.turn_id,
            text,
            output,
            outcome,
            usage,
            cost: total_cost,
        })
    }
}

impl Stream for TurnStream {
    type Item = AgentEvent;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.stream.as_mut().poll_next(cx)
    }
}

#[derive(Clone)]
pub struct Session {
    runtime: BorrilRuntime,
    instance_id: InstanceId,
    port_id: Option<String>,
    label: Option<String>,
}

impl Session {
    pub(crate) fn new(runtime: BorrilRuntime, instance_id: InstanceId) -> Self {
        Self {
            runtime,
            instance_id,
            port_id: None,
            label: None,
        }
    }

    pub fn instance_id(&self) -> &InstanceId {
        &self.instance_id
    }

    pub fn with_port(mut self, port_id: impl Into<String>) -> Self {
        self.port_id = Some(port_id.into());
        self
    }

    /// Names who answers approvals through this session, such as a terminal, so every
    /// subscriber's [`AgentEvent::InteractionAnswered`] says who answered.
    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// Subscribes to every event of this session's agent, whatever started the work. See
    /// [`BorrilRuntime::instance_events`].
    pub fn events(&self) -> crate::InstanceEvents {
        self.runtime.instance_events(&self.instance_id)
    }

    async fn resolve_port_id(&self) -> String {
        if let Some(ref p) = self.port_id {
            return p.clone();
        }
        self.runtime
            .inner()
            .default_port_for_instance(&self.instance_id)
            .await
            .unwrap_or_else(|| DEFAULT_PORT_ID.to_string())
    }

    pub async fn send(&self, input: impl Into<TurnInput>) -> Result<TurnStream, RuntimeError> {
        self.send_inner(input.into(), None).await
    }

    pub async fn send_with_idempotency(
        &self,
        input: impl Into<TurnInput>,
        idempotency_key: &str,
    ) -> Result<TurnStream, RuntimeError> {
        self.send_inner(input.into(), Some(idempotency_key)).await
    }

    async fn send_inner(
        &self,
        input: TurnInput,
        idempotency_key: Option<&str>,
    ) -> Result<TurnStream, RuntimeError> {
        self.send_with_preamble(input, idempotency_key, Vec::new())
            .await
    }

    async fn send_with_preamble(
        &self,
        input: TurnInput,
        idempotency_key: Option<&str>,
        preamble: Vec<borril_kernel::InputPreamble>,
    ) -> Result<TurnStream, RuntimeError> {
        let port_id = self.resolve_port_id().await;
        let (turn_id, sub) = self
            .runtime
            .dispatch_agent_events(
                &self.instance_id,
                port_id,
                input.payload,
                input.attachments,
                input.host_truth,
                idempotency_key,
                preamble,
                crate::events::Origin {
                    by: self.label.clone(),
                    ..Default::default()
                },
            )
            .await?;
        Ok(TurnStream::new(
            self.runtime.clone(),
            self.instance_id.clone(),
            turn_id,
            sub,
        ))
    }

    /// Sends `input` as a new turn and waits for its result.
    ///
    /// A turn that stops to wait for an approval is not an error: its
    /// [`outcome`](TurnResult::outcome) is [`TurnOutcome::Suspended`] with the interaction to
    /// answer through [`approve`](Self::approve) or [`reject`](Self::reject).
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::TurnFailed`] if the turn failed or did not pass its output
    /// gate, and the errors of [`send`](Self::send) if it could not start.
    ///
    /// # Examples
    ///
    /// ```
    /// # use borril_runtime::{AgentDef, BorrilRuntime, RuntimeError};
    /// # use borril_providers::{ProviderError, ProviderEvent, ScriptedProvider};
    /// # use std::sync::Arc;
    /// # #[tokio::main(flavor = "current_thread")]
    /// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let revoked = ProviderError::AuthFatal { detail: "key revoked".into() };
    /// let runtime = BorrilRuntime::builder()
    ///     .provider(Arc::new(ScriptedProvider::new(
    ///         "scripted",
    ///         vec![ScriptedProvider::text("Hello!"), vec![ProviderEvent::Error(revoked)]],
    ///     )))
    ///     .agent(AgentDef::new("assistant").model("scripted/model"))
    ///     .build()
    ///     .await?;
    /// let session = runtime.session("assistant", "user-42");
    /// assert_eq!(session.run("Hi").await?.text, "Hello!");
    /// let error = session.run("Still there?").await.unwrap_err();
    /// assert!(error.to_string().contains("key revoked"));
    /// let RuntimeError::TurnFailed(failed) = error else {
    ///     panic!("expected a failed turn");
    /// };
    /// assert!(failed.text.is_empty());
    /// # Ok(())
    /// # }
    /// ```
    pub async fn run(&self, input: impl Into<TurnInput>) -> Result<TurnResult, RuntimeError> {
        let result = self.send(input).await?.collect_result().await?;
        match result.outcome {
            TurnOutcome::Failed { .. } | TurnOutcome::GateFailed { .. } => {
                Err(RuntimeError::TurnFailed(Box::new(result)))
            }
            _ => Ok(result),
        }
    }

    /// Takes back the last `turns` turns, as if they had not happened.
    ///
    /// See [`BorrilRuntime::undo`](crate::BorrilRuntime::undo) for what stays and when it is
    /// refused.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::HeadMoveRefused`] when the turns cannot be undone now.
    ///
    /// # Examples
    ///
    /// ```
    /// # use borril_runtime::{AgentDef, BorrilRuntime};
    /// # use borril_providers::ScriptedProvider;
    /// # use std::sync::Arc;
    /// # #[tokio::main(flavor = "current_thread")]
    /// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let runtime = BorrilRuntime::builder()
    ///     .provider(Arc::new(ScriptedProvider::new(
    ///         "scripted",
    ///         vec![ScriptedProvider::text("Hello!"), ScriptedProvider::text("Bye!")],
    ///     )))
    ///     .agent(AgentDef::new("assistant").model("scripted/model"))
    ///     .build()
    ///     .await?;
    /// let session = runtime.session("assistant", "user-42");
    /// session.run("Hi").await?;
    /// let second = session.run("Leaving now").await?;
    /// let undone = session.undo(1).await?;
    /// assert_eq!(undone.turn_ids, vec![second.turn_id]);
    /// session.redo().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn undo(&self, turns: u32) -> Result<borril_kernel::HeadMoveReport, RuntimeError> {
        self.runtime.undo(&self.instance_id, turns).await
    }

    /// Brings back the turns the last [`undo`](Self::undo) took back.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::HeadMoveRefused`] when there is nothing to redo or the session
    /// is busy.
    pub async fn redo(&self) -> Result<borril_kernel::HeadMoveReport, RuntimeError> {
        self.runtime.redo(&self.instance_id).await
    }

    /// Lists the turns whose files can be restored, oldest first. See
    /// [`BorrilRuntime::list_checkpoints`](crate::BorrilRuntime::list_checkpoints).
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Checkpoint`] when the agent keeps no file checkpoints or they
    /// can't work here.
    pub async fn checkpoints(&self) -> Result<Vec<crate::CheckpointInfo>, RuntimeError> {
        self.runtime.list_checkpoints(&self.instance_id).await
    }

    /// Puts the project's files back to a checkpoint, or reports what that would change. See
    /// [`BorrilRuntime::restore_files`](crate::BorrilRuntime::restore_files).
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::RestoreWhileBusy`] while a turn runs, and
    /// [`RuntimeError::Checkpoint`] when there is no such checkpoint or checkpoints are
    /// unavailable.
    pub async fn restore_files(
        &self,
        request: crate::RestoreRequest,
    ) -> Result<crate::RestorePlan, RuntimeError> {
        self.runtime.restore_files(&self.instance_id, request).await
    }

    /// Replaces the user message of `turn_id` with `input` and runs it as a new turn.
    ///
    /// Every turn from `turn_id` on is hidden first, in the same write that queues the new
    /// message. Returns what was hidden and the stream of the new turn. See
    /// [`BorrilRuntime::edit`](crate::BorrilRuntime::edit).
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::HeadMoveRefused`] when the turn cannot be edited now.
    pub async fn edit(
        &self,
        turn_id: &str,
        input: impl Into<TurnInput>,
    ) -> Result<(borril_kernel::HeadMoveReport, TurnStream), RuntimeError> {
        let port_id = self.resolve_port_id().await;
        let (undone, new_turn_id, sub) = self
            .runtime
            .edit_agent_events(
                &self.instance_id,
                turn_id,
                port_id,
                input.into(),
                crate::events::Origin {
                    by: self.label.clone(),
                    ..Default::default()
                },
            )
            .await?;
        Ok((
            undone,
            TurnStream::new(
                self.runtime.clone(),
                self.instance_id.clone(),
                new_turn_id,
                sub,
            ),
        ))
    }

    /// Adds a message to the running turn, returning `true` when the model will read it there.
    ///
    /// `false` means nothing was added because no turn could read it: send the text as a
    /// normal message instead. See [`BorrilRuntime::steer`](crate::BorrilRuntime::steer).
    ///
    /// # Errors
    ///
    /// Fails when the session cannot be loaded.
    pub async fn steer(&self, message: impl Into<String>) -> Result<bool, RuntimeError> {
        match &self.label {
            Some(by) => {
                self.runtime
                    .steer_as(&self.instance_id, message, by.clone())
                    .await
            }
            None => self.runtime.steer(&self.instance_id, message).await,
        }
    }

    /// Replaces the session's older history with a summary now, with optional instructions
    /// for what the summary keeps.
    ///
    /// See [`BorrilRuntime::compact`](crate::BorrilRuntime::compact) for what happens while a
    /// turn or another summary is running.
    ///
    /// # Errors
    ///
    /// Fails when the session is suspended on an interaction or cannot be loaded.
    ///
    /// # Examples
    ///
    /// ```
    /// # use borril_runtime::{AgentDef, BorrilRuntime, CompactionStatus};
    /// # use borril_providers::ScriptedProvider;
    /// # use std::sync::Arc;
    /// # #[tokio::main(flavor = "current_thread")]
    /// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let runtime = BorrilRuntime::builder()
    ///     .provider(Arc::new(ScriptedProvider::new(
    ///         "scripted",
    ///         vec![ScriptedProvider::text("Hello!")],
    ///     )))
    ///     .agent(AgentDef::new("assistant").model("scripted/model"))
    ///     .build()
    ///     .await?;
    /// let session = runtime.session("assistant", "user-42");
    /// session.run("Hi").await?;
    /// let report = session.compact(Some("keep names".into())).await?;
    /// assert_eq!(report.status, CompactionStatus::NothingToCompact);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn compact(
        &self,
        instructions: Option<String>,
    ) -> Result<crate::CompactionReport, RuntimeError> {
        self.runtime.compact(&self.instance_id, instructions).await
    }

    /// Empties what the model sees of this conversation, keeping its memory and history.
    ///
    /// The next message starts afresh. Memories, the core profile, notebook documents and
    /// schedules stay; [`delete`](Self::delete) removes those too. Returns `false` when there
    /// was nothing to clear.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::HeadMoveRefused`] when a turn is running or waiting for an
    /// approval, or messages are queued.
    pub async fn clear(&self) -> Result<bool, RuntimeError> {
        self.runtime.clear(&self.instance_id).await
    }

    /// Lists the slash commands this session offers.
    ///
    /// # Errors
    ///
    /// Fails when the session's template is not registered.
    pub async fn commands(&self) -> Result<Vec<crate::CommandInfo>, RuntimeError> {
        self.runtime.commands(&self.instance_id.template_id).await
    }

    /// Runs a command by name with JSON arguments.
    /// See [`BorrilRuntime::invoke_command`](crate::BorrilRuntime::invoke_command).
    ///
    /// # Errors
    ///
    /// The errors of [`BorrilRuntime::invoke_command`](crate::BorrilRuntime::invoke_command).
    pub async fn invoke_command(
        &self,
        name: &str,
        args: Value,
    ) -> Result<crate::CommandOutcome, RuntimeError> {
        self.runtime
            .invoke_command(&self.instance_id, name, args)
            .await
    }

    /// Handles a line the user typed: runs it as a slash command, or sends it as a message.
    ///
    /// Only pass text a person typed. See [`BorrilRuntime::submit`](crate::BorrilRuntime::submit).
    ///
    /// # Errors
    ///
    /// Fails for an unknown or misused command, and as [`send`](Self::send) does.
    ///
    /// # Examples
    ///
    /// ```
    /// # use borril_runtime::{AgentDef, BorrilRuntime, Command, SessionInput};
    /// # use borril_providers::ScriptedProvider;
    /// # use std::sync::Arc;
    /// # #[tokio::main(flavor = "current_thread")]
    /// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let runtime = BorrilRuntime::builder()
    ///     .provider(Arc::new(ScriptedProvider::new(
    ///         "scripted",
    ///         vec![ScriptedProvider::text("Looks fine.")],
    ///     )))
    ///     .agent(
    ///         AgentDef::new("assistant")
    ///             .model("scripted/model")
    ///             .command(Command::prompt("review", "Review code", "Review for bugs.")),
    ///     )
    ///     .build()
    ///     .await?;
    /// let session = runtime.session("assistant", "user-42");
    /// let SessionInput::Turn(turn) = session.submit("/review fn main() {}").await? else {
    ///     panic!("a prompt command sends a message");
    /// };
    /// assert_eq!(turn.collect_result().await?.text, "Looks fine.");
    /// let SessionInput::Command(model) = session.submit("/model").await? else {
    ///     panic!("/model is a session command");
    /// };
    /// assert_eq!(model.result["current"]["model"], "model");
    /// # Ok(())
    /// # }
    /// ```
    pub async fn submit(&self, text: &str) -> Result<SessionInput, RuntimeError> {
        self.submit_with_attachments(text, Vec::new()).await
    }

    /// Handles a line the user typed, as [`submit`](Self::submit) does, sending
    /// `attachments`, such as files the line mentions, with the message it becomes.
    ///
    /// # Errors
    ///
    /// Fails as [`submit`](Self::submit) does, and with [`RuntimeError::Validation`] when
    /// the line runs a command and there are attachments, which a command can't take.
    pub async fn submit_with_attachments(
        &self,
        text: &str,
        attachments: Vec<ContentPart>,
    ) -> Result<SessionInput, RuntimeError> {
        match self
            .runtime
            .parse_input(&self.instance_id.template_id, text)
            .await?
        {
            crate::ParsedInput::Command { name, .. } if !attachments.is_empty() => {
                Err(RuntimeError::Validation(format!(
                    "/{name} runs a command, which can't take attachments"
                )))
            }
            crate::ParsedInput::Command { name, args } => Ok(SessionInput::Command(
                self.invoke_command(&name, args).await?,
            )),
            crate::ParsedInput::Message { text, preamble } => Ok(SessionInput::Turn(
                self.send_with_preamble(
                    TurnInput::text(text).with_attachments(attachments),
                    None,
                    preamble,
                )
                .await?,
            )),
        }
    }

    pub async fn cancel(&self) {
        self.runtime
            .cancel(&self.instance_id, CancelScope::Tree)
            .await;
    }

    pub async fn cancel_with_scope(&self, scope: CancelScope) {
        self.runtime.cancel(&self.instance_id, scope).await;
    }

    pub async fn resume(
        &self,
        interaction_id: impl Into<String>,
        decision: ResumeDecision,
    ) -> Result<TurnStream, RuntimeError> {
        let (turn_id, sub) = self
            .runtime
            .resume_agent_events(
                &self.instance_id,
                interaction_id,
                decision,
                None,
                borril_kernel::Answerer {
                    by: self.label.clone(),
                    ..Default::default()
                },
            )
            .await?;
        Ok(TurnStream::new(
            self.runtime.clone(),
            self.instance_id.clone(),
            turn_id,
            sub,
        ))
    }

    pub async fn approve(
        &self,
        interaction_id: impl Into<String>,
    ) -> Result<TurnStream, RuntimeError> {
        self.resume(interaction_id, ResumeDecision::Approve).await
    }

    /// Answers the dialog this session's turn waits on, and lets the turn go on.
    ///
    /// Takes the answers to a question the model asked with `ask_user`, or to the dialog of a
    /// tool or plan approval. See [`BorrilRuntime::answer`].
    ///
    /// # Errors
    ///
    /// Returns what [`BorrilRuntime::answer`] returns.
    ///
    /// # Examples
    ///
    /// ```
    /// use borril_kernel::{StopReason, TokenUsage, TurnOutcome};
    /// use borril_providers::{ProviderEvent, ScriptedProvider};
    /// use borril_runtime::{AgentDef, BorrilRuntime, DialogAnswer, ASK_USER_TOOL};
    /// use serde_json::json;
    /// use std::sync::Arc;
    ///
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// let ask = vec![
    ///     ProviderEvent::ToolCallReady {
    ///         index: 0,
    ///         call_id: "c1".into(),
    ///         name: ASK_USER_TOOL.into(),
    ///         args: json!({
    ///             "title": "Pick a database",
    ///             "questions": [{
    ///                 "id": "db",
    ///                 "text": "Which database should the service use?",
    ///                 "options": [
    ///                     {"id": "sqlite", "label": "SQLite"},
    ///                     {"id": "pg", "label": "Postgres"},
    ///                 ],
    ///             }],
    ///         }),
    ///     },
    ///     ProviderEvent::Completed { stop_reason: StopReason::ToolUse, usage: TokenUsage::default() },
    /// ];
    /// let rt = BorrilRuntime::builder()
    ///     .provider(Arc::new(ScriptedProvider::new(
    ///         "scripted",
    ///         vec![ask, ScriptedProvider::text("Postgres it is.")],
    ///     )))
    ///     .agent(AgentDef::new("assistant").model("scripted/m").tool(ASK_USER_TOOL))
    ///     .build()
    ///     .await
    ///     .unwrap();
    /// let session = rt.session("assistant", "alice");
    /// let asked = session.run("Set up storage").await.unwrap();
    /// let TurnOutcome::Suspended { interaction, .. } = asked.outcome else { panic!() };
    /// let answered = session
    ///     .answer(interaction.interaction_id, vec![DialogAnswer::choose("db", ["pg"])])
    ///     .await
    ///     .unwrap()
    ///     .collect_result()
    ///     .await
    ///     .unwrap();
    /// assert_eq!(answered.text, "Postgres it is.");
    /// # rt.shutdown().await;
    /// # });
    /// ```
    pub async fn answer(
        &self,
        interaction_id: impl Into<String>,
        answers: Vec<borril_kernel::DialogAnswer>,
    ) -> Result<TurnStream, RuntimeError> {
        let interaction_id = interaction_id.into();
        let (decision, added) = self
            .runtime
            .dialog_decision(&self.instance_id, &interaction_id, answers)
            .await?;
        let resumed = self.resume(interaction_id, decision).await;
        if resumed.is_err() {
            self.runtime.drop_added_rule(&self.instance_id, added).await;
        }
        resumed
    }

    /// Approves the plan the model presented with `propose_plan`, ends plan mode and lets
    /// the turn go on in `mode`, or with `None` in the template's mode (`ask` when that is
    /// plan).
    ///
    /// # Errors
    ///
    /// Returns what [`BorrilRuntime::approve_plan`] returns.
    pub async fn approve_plan(
        &self,
        interaction_id: impl Into<String>,
        mode: Option<borril_kernel::PermissionMode>,
    ) -> Result<TurnStream, RuntimeError> {
        crate::runtime::validate_plan_exit_mode(mode)?;
        let (turn_id, sub) = self
            .runtime
            .resume_agent_events(
                &self.instance_id,
                interaction_id,
                ResumeDecision::Approve,
                Some(mode),
                borril_kernel::Answerer {
                    by: self.label.clone(),
                    ..Default::default()
                },
            )
            .await?;
        Ok(TurnStream::new(
            self.runtime.clone(),
            self.instance_id.clone(),
            turn_id,
            sub,
        ))
    }

    /// Approves the tool call a suspended turn waits on and lets this session call that tool
    /// again without asking.
    ///
    /// The tool comes from the pending approval itself. The grant is made only once this
    /// answer has won, and is taken back when resuming fails. It lives in memory: a restart
    /// or a changed tool definition asks again.
    ///
    /// # Errors
    ///
    /// Returns what [`resume`](Self::resume) returns, and [`RuntimeError::Validation`] when
    /// the interaction is not the session's own approval of a tool call.
    pub async fn approve_for_session(
        &self,
        interaction_id: impl Into<String>,
    ) -> Result<TurnStream, RuntimeError> {
        let (turn_id, sub) = self
            .runtime
            .resume_agent_events_for_session(
                &self.instance_id,
                interaction_id,
                borril_kernel::Answerer {
                    by: self.label.clone(),
                    ..Default::default()
                },
            )
            .await?;
        Ok(TurnStream::new(
            self.runtime.clone(),
            self.instance_id.clone(),
            turn_id,
            sub,
        ))
    }

    /// Approves a pending call and adds `rule`, typically from
    /// [`suggested_rule`](Self::suggested_rule), so matching calls run without asking.
    ///
    /// # Errors
    ///
    /// Returns what [`BorrilRuntime::add_permission_rule`] and [`resume`](Self::resume)
    /// return. The rule is added before the call resumes, so it already covers the calls that
    /// follow; when resuming fails, a rule this call added is removed again.
    pub async fn approve_with_rule(
        &self,
        interaction_id: impl Into<String>,
        scope: borril_kernel::RuleScope,
        rule: borril_kernel::PermissionRule,
    ) -> Result<TurnStream, RuntimeError> {
        let added = self
            .runtime
            .add_permission_rule(&self.instance_id, scope, rule.clone())
            .await?;
        let resumed = self.resume(interaction_id, ResumeDecision::Approve).await;
        if resumed.is_err() && added {
            let _ = self
                .runtime
                .remove_permission_rule(&self.instance_id, scope, &rule)
                .await;
        }
        resumed
    }

    /// Suggests the rule an "always allow" answer to `interaction` would add. See
    /// [`BorrilRuntime::suggested_rule`].
    pub async fn suggested_rule(
        &self,
        interaction: &borril_kernel::PendingInteraction,
    ) -> Option<borril_kernel::PermissionRule> {
        self.runtime
            .suggested_rule(&self.instance_id, interaction)
            .await
    }

    /// Adds a permission rule to this conversation or to the developer's rules. See
    /// [`BorrilRuntime::add_permission_rule`].
    ///
    /// # Errors
    ///
    /// Returns what [`BorrilRuntime::add_permission_rule`] returns.
    pub async fn add_permission_rule(
        &self,
        scope: borril_kernel::RuleScope,
        rule: borril_kernel::PermissionRule,
    ) -> Result<bool, RuntimeError> {
        self.runtime
            .add_permission_rule(&self.instance_id, scope, rule)
            .await
    }

    /// Returns the permission rules in effect for this conversation, in the order they are
    /// tried. See [`BorrilRuntime::permission_rules`].
    ///
    /// # Errors
    ///
    /// Returns what [`BorrilRuntime::permission_rules`] returns.
    pub async fn permission_rules(&self) -> Result<Vec<borril_kernel::ScopedRule>, RuntimeError> {
        self.runtime.permission_rules(&self.instance_id).await
    }

    pub async fn reject(
        &self,
        interaction_id: impl Into<String>,
        reason: impl Into<String>,
    ) -> Result<TurnStream, RuntimeError> {
        self.resume(
            interaction_id,
            ResumeDecision::Reject {
                source: DenialSource::User,
                reason: reason.into(),
            },
        )
        .await
    }

    /// Schedules `input` to arrive in this session once, at a set time or after a delay.
    ///
    /// The schedule is durable: it fires after a restart and wakes a hibernated agent. Its turn
    /// runs like any other, so read the result through the event stream or history.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::UnknownTemplate`] if the agent is not registered, and
    /// [`RuntimeError::Validation`] if `input` carries attachments or host truth, which schedules
    /// do not store.
    ///
    /// # Examples
    ///
    /// ```
    /// # use borril_runtime::{AgentDef, BorrilRuntime};
    /// # use borril_providers::ScriptedProvider;
    /// # use std::sync::Arc;
    /// # use std::time::Duration;
    /// # #[tokio::main(flavor = "current_thread")]
    /// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let runtime = BorrilRuntime::builder()
    ///     .provider(Arc::new(ScriptedProvider::new("scripted", vec![])))
    ///     .agent(AgentDef::new("assistant").model("scripted/model"))
    ///     .build()
    ///     .await?;
    /// let session = runtime.session("assistant", "user-42");
    /// let schedule = session
    ///     .schedule_once(Duration::from_secs(3600), "Check whether the export finished.")
    ///     .await?;
    /// assert_eq!(session.schedules().await?.len(), 1);
    /// assert!(session.cancel_schedule(&schedule.schedule_id).await?);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn schedule_once(
        &self,
        at: impl Into<ScheduleAt>,
        input: impl Into<TurnInput>,
    ) -> Result<Schedule, RuntimeError> {
        let at = at.into().resolve(crate::time::now_epoch_ms());
        self.create_schedule(at, None, input.into()).await
    }

    /// Schedules `input` to arrive in this session every `interval`, first after one interval.
    ///
    /// If the process was down when a firing came due, that firing runs once soon after the
    /// runtime comes back. Later firings stay on the original interval boundaries, so several
    /// missed intervals produce one catch-up firing, not one for each missed interval.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Validation`] if `interval` is shorter than
    /// [`MIN_SCHEDULE_INTERVAL`](crate::schedules::MIN_SCHEDULE_INTERVAL), plus the errors of
    /// [`Session::schedule_once`].
    pub async fn schedule_every(
        &self,
        interval: Duration,
        input: impl Into<TurnInput>,
    ) -> Result<Schedule, RuntimeError> {
        let first = ScheduleAt::After(interval).resolve(crate::time::now_epoch_ms());
        self.create_schedule(first, Some(interval), input.into())
            .await
    }

    async fn create_schedule(
        &self,
        first_fire_at_ms: u64,
        interval: Option<Duration>,
        input: TurnInput,
    ) -> Result<Schedule, RuntimeError> {
        if !input.attachments.is_empty() || input.host_truth.is_some() {
            return Err(RuntimeError::Validation(
                "scheduled messages carry a payload only, without attachments or host truth".into(),
            ));
        }
        self.runtime
            .create_schedule(
                &self.instance_id,
                NewSchedule {
                    first_fire_at_ms,
                    interval,
                    port_id: self.port_id.clone(),
                    payload: input.payload,
                },
            )
            .await
    }

    /// Lists this session's active schedules, soonest first, including ones the agent set itself.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Store`] if the store cannot be read.
    pub async fn schedules(&self) -> Result<Vec<Schedule>, RuntimeError> {
        self.runtime.schedules(&self.instance_id).await
    }

    /// Cancels a schedule of this session. Returns `false` if it was not active.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Store`] if the store rejects the write.
    pub async fn cancel_schedule(&self, schedule_id: &str) -> Result<bool, RuntimeError> {
        self.runtime
            .cancel_schedule(&self.instance_id, schedule_id)
            .await
    }

    /// Lists the subagents this session's agent spawned, oldest first.
    ///
    /// Each record has the subagent's task, status and, once it has ended a run, its outcome.
    /// A subagent whose run was interrupted is reported as stopped and keeps its work.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Store`] if the store cannot be read.
    pub async fn subagents(&self) -> Result<Vec<SubagentRecord>, RuntimeError> {
        self.runtime.subagents(&self.instance_id).await
    }

    /// Continues one of this session's subagents and waits for the run to end.
    ///
    /// With a `message`, the subagent gets it as a new turn after its earlier history. Without
    /// one, a stopped subagent is told to continue its task, a subagent waiting for an approval
    /// asks for it again on this session, and a completed one returns its stored result.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Validation`] if this session has no such subagent, it is already
    /// running, or the message is too long.
    pub async fn resume_subagent(
        &self,
        subagent_id: &str,
        message: Option<String>,
    ) -> Result<SubagentResult, RuntimeError> {
        self.runtime
            .resume_subagent(&self.instance_id, subagent_id, message)
            .await
    }

    /// Answers the approval a waiting subagent of this session asks for and waits for its run.
    ///
    /// The subagent may sit anywhere below this session. It continues the turn it suspended,
    /// with `decision` applied to the call it asked about. While a turn of this session still
    /// waits on the subagent, answer with [`Session::resume`] instead.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::InvalidResume`] if the subagent isn't waiting for
    /// `interaction_id`, and [`RuntimeError::Validation`] if this session has no such subagent
    /// or a turn still waits on it.
    pub async fn answer_subagent(
        &self,
        subagent_id: &str,
        interaction_id: &str,
        decision: ResumeDecision,
    ) -> Result<SubagentResult, RuntimeError> {
        self.runtime
            .answer_subagent(&self.instance_id, subagent_id, interaction_id, decision)
            .await
    }

    /// Stops a running subagent of this session and keeps its work so it can be resumed.
    ///
    /// Returns `false` if the subagent was not running.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Validation`] if this session has no such subagent.
    pub async fn stop_subagent(&self, subagent_id: &str) -> Result<bool, RuntimeError> {
        self.runtime
            .stop_subagent(&self.instance_id, subagent_id)
            .await
    }

    /// Deletes a subagent of this session, its own subagents and all of their work.
    ///
    /// Returns `false` if this session has no such subagent.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Store`] if the store rejects the delete.
    pub async fn discard_subagent(&self, subagent_id: &str) -> Result<bool, RuntimeError> {
        self.runtime
            .discard_subagent(&self.instance_id, subagent_id)
            .await
    }

    /// Sets the IANA time zone, such as `Europe/Berlin`, that stamps this session's future
    /// messages, and returns its canonical name.
    ///
    /// The zone overrides the template's
    /// [`TimeSettings::timezone`](borril_kernel::TimeSettings::timezone) for this session only.
    /// Stamps already in the history keep the zone they were written with. It can be set before
    /// the first message.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Validation`] if the zone is unknown, plus the errors of
    /// [`BorrilRuntime::set_timezone`].
    ///
    /// # Examples
    ///
    /// ```
    /// # use borril_runtime::{AgentDef, BorrilRuntime};
    /// # use borril_providers::ScriptedProvider;
    /// # use std::sync::Arc;
    /// # #[tokio::main(flavor = "current_thread")]
    /// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let runtime = BorrilRuntime::builder()
    ///     .provider(Arc::new(ScriptedProvider::new("scripted", vec![])))
    ///     .agent(AgentDef::new("assistant").model("scripted/model"))
    ///     .build()
    ///     .await?;
    /// let session = runtime.session("assistant", "user-42");
    /// assert_eq!(session.timezone().await?, "UTC");
    /// assert_eq!(session.set_timezone("europe/berlin").await?, "Europe/Berlin");
    /// assert_eq!(session.timezone().await?, "Europe/Berlin");
    /// assert!(session.set_timezone("Berlin").await.is_err());
    /// # Ok(())
    /// # }
    /// ```
    pub async fn set_timezone(&self, timezone: &str) -> Result<String, RuntimeError> {
        self.runtime
            .set_session_timezone(&self.instance_id, timezone)
            .await
    }

    /// Returns the time zone this session's next message will be stamped in.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`BorrilRuntime::timezone`].
    pub async fn timezone(&self) -> Result<String, RuntimeError> {
        self.runtime.timezone(&self.instance_id).await
    }

    /// Sets the permission mode this session runs in, or `None` to follow its agent's default.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`BorrilRuntime::set_permission_mode`].
    ///
    /// # Examples
    ///
    /// ```
    /// # use borril_runtime::prelude::*;
    /// # use borril_runtime::PermissionMode;
    /// # use borril_providers::ScriptedProvider;
    /// # use std::sync::Arc;
    /// # async fn demo() -> Result<(), RuntimeError> {
    /// let runtime = BorrilRuntime::builder()
    ///     .provider(Arc::new(ScriptedProvider::new("scripted", vec![])))
    ///     .agent(AgentDef::new("assistant").model("scripted/model"))
    ///     .build()
    ///     .await?;
    /// let session = runtime.session("assistant", "user-42");
    /// assert_eq!(session.permission_mode().await?, PermissionMode::Auto);
    /// session.set_permission_mode(Some(PermissionMode::Ask)).await?;
    /// assert_eq!(session.permission_mode().await?, PermissionMode::Ask);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn set_permission_mode(
        &self,
        mode: Option<borril_kernel::PermissionMode>,
    ) -> Result<(), RuntimeError> {
        self.runtime
            .set_permission_mode(&self.instance_id, mode)
            .await
    }

    /// Returns the permission mode this session's next call is decided in.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`BorrilRuntime::permission_mode`].
    pub async fn permission_mode(&self) -> Result<borril_kernel::PermissionMode, RuntimeError> {
        self.runtime.permission_mode(&self.instance_id).await
    }

    /// Runs a proactive check for this session now, outside its schedule.
    ///
    /// See [`BorrilRuntime::check_proactive`].
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::UnknownTemplate`] if the agent is not registered.
    pub async fn check_proactive(
        &self,
    ) -> Result<crate::proactive::ProactiveOutcome, RuntimeError> {
        self.runtime.check_proactive(&self.instance_id).await
    }

    /// Deletes everything stored for this session and its subagents, so the agent forgets it.
    ///
    /// See [`BorrilRuntime::delete_instance`]. The session stays usable: its next message
    /// starts a new, empty conversation.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`BorrilRuntime::delete_instance`].
    pub async fn delete(&self) -> Result<InstanceDeletion, RuntimeError> {
        self.runtime.delete_instance(&self.instance_id).await
    }

    /// Returns everything stored for this session and its subagents, or `None` when nothing is
    /// stored.
    ///
    /// See [`BorrilRuntime::export_instance`].
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Store`] if the store cannot be read.
    pub async fn export(&self) -> Result<Option<InstanceExport>, RuntimeError> {
        self.runtime.export_instance(&self.instance_id).await
    }

    /// Runs a proactive check for this session now, with an event the host just observed.
    ///
    /// See [`BorrilRuntime::check_proactive_with`].
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Validation`] if `context` is too long, and
    /// [`RuntimeError::UnknownTemplate`] if the agent is not registered.
    pub async fn check_proactive_with(
        &self,
        context: impl Into<String>,
        force: bool,
    ) -> Result<crate::proactive::ProactiveOutcome, RuntimeError> {
        self.runtime
            .check_proactive_with(&self.instance_id, context, force)
            .await
    }

    /// Reads one document from this session's notebook, or `None` when absent.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Validation`] if `path` is invalid, or [`RuntimeError::Store`]
    /// if the store cannot be read.
    pub async fn notebook_get(&self, path: &str) -> Result<Option<NotebookDoc>, RuntimeError> {
        let normalized = crate::notebook::normalize_path(path)
            .map_err(|e| RuntimeError::Validation(e.to_string()))?;
        Ok(self
            .runtime
            .store()
            .notebook_get(&self.instance_id, &normalized)
            .await?)
    }

    /// Creates or replaces a document in this session's notebook as the user/host.
    ///
    /// When `pinned` is `true`, the document is included in the Layer 2 epoch baseline of the
    /// next context epoch (the first turn or after compaction). If the session is already
    /// mid-epoch and this call edits, pins, or unpins a pinned document, an append-only diff is
    /// injected into Layer 3 so the model and proactive checks see the change without mutating
    /// Layer 2 or invalidating the prompt cache.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Validation`] if `path` is invalid or the write exceeds the
    /// agent's [`NotebookConfig`](crate::NotebookConfig) limits, [`RuntimeError::Deleting`]
    /// while the session is being deleted, or [`RuntimeError::Store`] if the store cannot be
    /// written.
    pub async fn notebook_put(
        &self,
        path: &str,
        content: &str,
        pinned: bool,
    ) -> Result<NotebookDoc, RuntimeError> {
        self.notebook_put_inner(path, content, pinned, None).await
    }

    /// Creates or replaces a document in this session's notebook only when its current revision
    /// matches `expected_rev` (optimistic concurrency control).
    ///
    /// Pass `""` for create-only (fails if the document already exists), or the 8-character
    /// revision token from a prior [`notebook_get`](Self::notebook_get) or
    /// [`notebook_put`](Self::notebook_put) call. On conflict, returns
    /// [`RuntimeError::Validation`] without writing or injecting a Layer 3 diff.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Validation`] on a revision conflict, invalid `path`, or notebook
    /// limit violation, [`RuntimeError::Deleting`] while the session is being deleted, or
    /// [`RuntimeError::Store`] if the store cannot be written.
    pub async fn notebook_put_if_rev(
        &self,
        path: &str,
        content: &str,
        pinned: bool,
        expected_rev: &str,
    ) -> Result<NotebookDoc, RuntimeError> {
        self.notebook_put_inner(path, content, pinned, Some(expected_rev))
            .await
    }

    async fn notebook_put_inner(
        &self,
        path: &str,
        content: &str,
        pinned: bool,
        expected_rev: Option<&str>,
    ) -> Result<NotebookDoc, RuntimeError> {
        let cfg = self
            .runtime
            .template_notebook(&self.instance_id.template_id)
            .await;
        let (doc, prev) = self
            .runtime
            .inner()
            .admitted(&self.instance_id, || {
                crate::notebook::put_host_doc(
                    self.runtime.store().as_ref(),
                    &self.instance_id,
                    cfg.as_ref(),
                    path,
                    content,
                    pinned,
                    expected_rev,
                )
            })
            .await?;
        if cfg.as_ref().is_some_and(|c| c.max_pinned_bytes > 0)
            && let Some(diff) = crate::notebook::pinned_host_diff(
                &doc.path,
                prev.as_ref(),
                Some(&doc),
                doc.updated_at_ms,
            )
        {
            self.runtime
                .deliver_notebook_diff(&self.instance_id, diff)
                .await?;
        }
        Ok(doc)
    }

    /// Deletes one document from this session's notebook, returning whether it existed.
    ///
    /// If the deleted document was pinned and the session is mid-epoch, an append-only deletion
    /// notice is injected into Layer 3 without mutating Layer 2.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Validation`] if `path` is invalid, or [`RuntimeError::Store`]
    /// if the store cannot be written.
    pub async fn notebook_delete(&self, path: &str) -> Result<bool, RuntimeError> {
        let normalized = crate::notebook::normalize_path(path)
            .map_err(|e| RuntimeError::Validation(e.to_string()))?;
        let cfg = self
            .runtime
            .template_notebook(&self.instance_id.template_id)
            .await;
        let prev = self
            .runtime
            .store()
            .notebook_get(&self.instance_id, &normalized)
            .await?;
        let deleted = self
            .runtime
            .store()
            .notebook_delete(&self.instance_id, &normalized)
            .await?;
        if deleted
            && cfg.as_ref().is_some_and(|c| c.max_pinned_bytes > 0)
            && let Some(diff) = crate::notebook::pinned_host_diff(
                &normalized,
                prev.as_ref(),
                None,
                crate::time::now_epoch_ms(),
            )
        {
            self.runtime
                .deliver_notebook_diff(&self.instance_id, diff)
                .await?;
        }
        Ok(deleted)
    }

    /// Lists notebook document metadata for this session in path order, optionally filtered by
    /// a directory or path prefix.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Validation`] if `prefix` is invalid, or [`RuntimeError::Store`]
    /// if the store cannot be read.
    pub async fn notebook_list(
        &self,
        prefix: Option<&str>,
    ) -> Result<Vec<NotebookEntry>, RuntimeError> {
        let normalized = crate::notebook::normalize_prefix(prefix)
            .map_err(|e| RuntimeError::Validation(e.to_string()))?;
        Ok(self
            .runtime
            .store()
            .notebook_list(&self.instance_id, normalized.as_deref())
            .await?)
    }

    /// Returns every pinned notebook document for this session in path order.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Store`] if the store cannot be read.
    pub async fn notebook_pinned(&self) -> Result<Vec<NotebookDoc>, RuntimeError> {
        Ok(self
            .runtime
            .store()
            .notebook_pinned(&self.instance_id)
            .await?)
    }

    /// Returns the total document count and byte size of this session's notebook.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Store`] if the store cannot be read.
    pub async fn notebook_usage(&self) -> Result<NotebookUsage, RuntimeError> {
        Ok(self
            .runtime
            .store()
            .notebook_usage(&self.instance_id)
            .await?)
    }
}
