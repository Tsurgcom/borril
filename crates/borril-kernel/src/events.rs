use crate::budget::{SpendLimit, TurnCost};
use crate::frame::{ContextEditReplacement, FrameEntry, ProjectedRequest, PruneCandidate};
use crate::permissions::{JudgeDecision, JudgeRequest};
use crate::rewind::{HeadMoveRefusal, HeadMoveReport};
use crate::state::{PendingToolCall, StoppedCalls, SuspendedSnapshot};
use crate::time::{EpochFacts, ZoneOffset};
use crate::types::{
    CancelReason, CompactionReason, ConcurrencyClass, ContentPart, CoreProfile, Envelope,
    HostNotice, InstanceId, NotebookDiff, PendingInteraction, ProfilePatch, ReasoningBlock,
    ResumeDecision, SteerMessage, StopReason, TokenUsage, ToolReceipt, TrustLevel, TurnOutcome,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelResponse {
    pub text: Option<String>,
    pub structured_output: Option<Value>,
    pub tool_calls: Vec<PendingToolCall>,
    #[serde(default)]
    pub reasoning_blocks: Vec<ReasoningBlock>,
    pub stop_reason: StopReason,
    pub usage: TokenUsage,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModelError {
    TransientRateLimit { retry_after_ms: Option<u64> },
    Overloaded { retry_after_ms: Option<u64> },
    TransientNetwork { detail: String },
    ContextOverflow { detail: String },
    RunawayRepetition { detail: String },
    ContentFiltered { detail: String },
    InvalidRequest { detail: String },
    Auth { detail: String },
}

fn trusted() -> TrustLevel {
    TrustLevel::Trusted
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolExecutionOutcome {
    Ok {
        content: Value,
        raw_byte_len: usize,
        profile_patch: Option<ProfilePatch>,
        #[serde(default = "trusted")]
        trust: TrustLevel,
        /// Display data for user interfaces, never sent to the model.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        details: Option<Value>,
        /// Multimodal attachments (such as images) returned to the model alongside `content`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<ContentPart>,
    },
    Error {
        message: String,
    },
    Suspend {
        interaction: PendingInteraction,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum GateVerdict {
    Pass {
        normalized_output: Option<Value>,
    },
    Fail {
        diagnostics: String,
        retryable: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutableToolCall {
    pub call_id: String,
    pub tool_name: String,
    pub args: Value,
    pub concurrency: ConcurrencyClass,
    pub trust: TrustLevel,
    pub approved: bool,
    #[serde(default)]
    pub approved_by_person: bool,
    #[serde(default)]
    pub reviewed: bool,
    #[serde(default)]
    pub plan_mode: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HookVerdict {
    Allow,
    EditArgs { args: Value },
    Deny { reason: String },
    Suspend { interaction: PendingInteraction },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallReview {
    pub call_id: String,
    pub verdict: HookVerdict,
}

/// Who answered an interaction: the connection's label, the end user a request acted for,
/// and the key that makes a retried answer apply once.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Answerer {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
}

fn default_utf8_encoding() -> String {
    "utf-8".into()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HostEvent {
    TurnStarted {
        turn_id: String,
        port_id: String,
    },
    StreamFlushBarrier {
        turn_id: String,
        stream_gen: u64,
    },
    StreamReset {
        turn_id: String,
        stream_gen: u64,
        reason: String,
    },
    ToolStarted {
        turn_id: String,
        call_id: String,
        tool_name: String,
        /// The validated arguments, credentials masked by the runtime before it emits the
        /// event; null in events stored before they were recorded.
        #[serde(default)]
        args: Value,
    },
    ToolFinished {
        turn_id: String,
        call_id: String,
        tool_name: String,
        is_error: bool,
        /// The call's result with credentials masked, or its error; null in events stored
        /// before the result was recorded.
        #[serde(default)]
        result: Value,
        /// The call's display details, capped; never sent to the model.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        details: Option<Value>,
    },
    ToolSettled {
        turn_id: String,
        call_id: String,
        tool_name: String,
        result: Value,
        /// Whether the call failed or was refused; false when a person's answer settled it.
        #[serde(default = "settled_as_error")]
        is_error: bool,
    },
    SubagentProgress {
        turn_id: String,
        subagent_id: String,
        status: String,
    },
    GateRetrying {
        turn_id: String,
        attempt: u8,
        diagnostics: String,
    },
    TurnSuspended {
        turn_id: String,
        interaction: PendingInteraction,
    },
    TurnFinished {
        turn_id: String,
        outcome: TurnOutcome,
        /// What the turn cost, its subagents included. Absent in events stored before it was
        /// recorded, and when a crashed turn is given up.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cost: Option<TurnCost>,
    },
    ProactiveCheckFailed {
        check_id: String,
        error: String,
    },
    TurnsUndone(HeadMoveReport),
    TurnsRedone(HeadMoveReport),
    ToolJudged {
        turn_id: String,
        call_id: String,
        tool_name: String,
        decision: JudgeDecision,
    },
    /// A person or client answered the interaction a turn was suspended on.
    InteractionAnswered {
        turn_id: String,
        interaction_id: String,
        approved: bool,
        decision: ResumeDecision,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        principal: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        idempotency_key: Option<String>,
    },
    /// The model delivered a file to the host with `send_file`, stored as a durable turn
    /// artifact.
    FileSent {
        turn_id: String,
        call_id: String,
        artifact_id: String,
        path: String,
        filename: String,
        media_type: String,
        #[serde(default = "default_utf8_encoding")]
        encoding: String,
        byte_len: usize,
        sha256: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        caption: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KernelEvent {
    MailboxPop {
        envelope: Envelope,
        now_ms: u64,
        zone: Option<ZoneOffset>,
        turn_started_at_ms: Option<u64>,
        turn_spent_before_microdollars: u64,
        /// What the session context of a new epoch is frozen from. The runtime sends it when
        /// the current epoch has none yet.
        epoch: Option<EpochFacts>,
    },
    /// A queued message whose turn must not run, because its user reached the daily spend cap
    /// while it waited. The turn fails with [`FailureCode::BudgetExhausted`] and `detail`,
    /// and the message stays out of the history.
    ///
    /// [`FailureCode::BudgetExhausted`]: crate::types::FailureCode::BudgetExhausted
    MailboxRefused {
        envelope: Envelope,
        detail: String,
    },
    SteeringArrived(SteerMessage),
    /// A notice from the host, such as a plugin reporting that background work finished.
    ///
    /// The model reads it as a system notice, never as a user message, at its next call: in
    /// the running turn, or in the next turn when the instance is idle.
    NoticeArrived(HostNotice),
    /// A host-side edit, pin, unpin, or delete of a pinned session notebook document.
    ///
    /// Dropped before an epoch freezes its Layer 2 session context (the upcoming epoch reads the
    /// latest document directly). Mid-epoch, appended to Layer 3 when idle or queued until the
    /// next safe frame boundary while a turn is active or suspended.
    NotebookDiffArrived(NotebookDiff),
    /// Steers a previous owner accepted for `turn_id` and persisted but never wrote to history.
    SteersRecovered {
        turn_id: String,
        steers: Vec<SteerMessage>,
    },
    /// Receipts that calls of `turn_id` left and that have no result yet.
    ///
    /// It is sent when the instance is loaded, before the turn starts again and before
    /// [`SteersRecovered`](Self::SteersRecovered), and right after the end of a turn that
    /// failed without results for its calls. Each receipt settles its call in history.
    /// `turn_ended` is set when the turn won't start again, and then nothing is announced for
    /// it. A suspended turn keeps the receipts for the calls it ends without running them.
    ReceiptsRecovered {
        turn_id: String,
        receipts: Vec<ToolReceipt>,
        turn_ended: bool,
    },
    /// The runtime stopped the calls of a batch, so none of them starts or records a receipt
    /// any more.
    ///
    /// It is sent right before a cancel or the end of the time budget, which then answers each
    /// call by what it had done, and in answer to [`Effect::StopToolBatch`].
    CallsStopped {
        batch_id: u64,
        stopped: StoppedCalls,
    },
    HostResume {
        interaction_id: String,
        decision: ResumeDecision,
        now_ms: u64,
        /// Who answered. The kernel stores it with the answer.
        answerer: Answerer,
    },
    CancelRequested {
        reason: CancelReason,
    },

    ToolCallsPersisted {
        batch_id: u64,
    },
    ToolCallsReviewed {
        batch_id: u64,
        reviews: Vec<ToolCallReview>,
    },
    SuspensionPersisted {
        interaction_id: String,
    },
    TurnCommitted {
        turn_id: String,
        cost: TurnCost,
        now_ms: u64,
    },
    FenceLost {
        expected: u64,
        observed: u64,
    },

    ModelOutputStarted {
        request_id: u64,
    },
    ModelPartialText {
        request_id: u64,
        accumulated_text: String,
    },
    ModelCompleted {
        request_id: u64,
        response: ModelResponse,
        now_ms: u64,
    },
    OnYieldContinue {
        request_id: u64,
        response: ModelResponse,
        message: String,
        now_ms: u64,
    },
    ModelFailed {
        request_id: u64,
        error: ModelError,
        now_ms: u64,
    },
    /// The model call `request_id` stopped mid-stream after the provider reported `usage`,
    /// which counts toward the turn's usage total. Sent before the call's `ModelFailed`.
    ModelUsageInterrupted {
        request_id: u64,
        usage: TokenUsage,
    },
    /// The model call `request_id` could not be reserved under `spend_limit`, the limit its
    /// `CallModel` effect carried, so it was not sent.
    ModelCallUnaffordable {
        request_id: u64,
        spend_limit: SpendLimit,
    },
    BackoffElapsed {
        turn_id: String,
        generation: u64,
    },

    ToolCallFinished {
        batch_id: u64,
        call_id: String,
        outcome: ToolExecutionOutcome,
        now_ms: u64,
    },
    TimeBudgetElapsed {
        turn_id: String,
        batch_id: u64,
        now_ms: u64,
    },
    PortGateResult {
        turn_id: String,
        generation: u64,
        verdict: GateVerdict,
    },

    ContextPruned {
        edits: Vec<ContextEditReplacement>,
        thinking_floor_seq: u64,
    },
    ContextPruningFailed {
        detail: String,
    },
    CompactionCompleted {
        summary: String,
        new_checkpoint_seq: u64,
        /// What the session context of the epoch the compaction starts is frozen from.
        epoch: Option<EpochFacts>,
    },
    CompactionFailed {
        detail: String,
    },
    BackgroundCompactionFinished {
        new_checkpoint_seq: u64,
        result: Result<String, String>,
        /// What the session context of the epoch the compaction starts is frozen from.
        epoch: Option<EpochFacts>,
    },

    IdleTimerFired {
        now_ms: u64,
    },
    IdleCompactionDue {
        port_id: String,
        use_fallback: bool,
    },
    CompactRequested {
        port_id: String,
        use_fallback: bool,
        instructions: Option<String>,
    },

    ClearRequested {
        op_id: String,
        queued_messages: u32,
    },
    UndoRequested {
        op_id: String,
        turns: u32,
        queued_messages: u32,
        now_ms: u64,
    },
    RedoRequested {
        op_id: String,
        queued_messages: u32,
        now_ms: u64,
    },
    EditRequested {
        replaces_turn_id: String,
        envelope: Envelope,
        queued_messages: u32,
        now_ms: u64,
    },
    JudgeVerdictReady {
        interaction_id: String,
        decision: JudgeDecision,
        usage: TokenUsage,
        now_ms: u64,
    },
    JudgeRecovery {
        now_ms: u64,
    },
}

#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    PersistFrameAppend {
        fence: u64,
        entries: Vec<FrameEntry>,
    },
    PersistToolCalls {
        fence: u64,
        batch_id: u64,
        assistant_entry: FrameEntry,
    },
    PersistSuspension {
        fence: u64,
        snapshot: SuspendedSnapshot,
    },
    ClearSuspension {
        fence: u64,
        /// The answer that cleared it, stored as a durable event in the same write.
        answered: Option<HostEvent>,
    },
    CommitTurn {
        fence: u64,
        turn_id: String,
        outcome: TurnOutcome,
        profile_patches: Vec<ProfilePatch>,
    },

    CallModel {
        request_id: u64,
        request: ProjectedRequest,
        use_fallback: bool,
        /// The limit the call's worst-case cost is reserved against.
        spend_limit: SpendLimit,
    },
    PruneContext {
        fence: u64,
        reason: CompactionReason,
        candidates: Vec<PruneCandidate>,
        thinking_floor_seq: u64,
    },
    CompactContext {
        fence: u64,
        reason: CompactionReason,
        new_checkpoint_seq: u64,
        entries_to_summarize: Vec<FrameEntry>,
        previous_summary: Option<String>,
        instructions: Option<String>,
        request: ProjectedRequest,
        use_fallback: bool,
        thinking_floor_seq: u64,
        host_truth_baseline: Value,
        core_profile_baseline: CoreProfile,
    },
    PersistCheckpoint {
        fence: u64,
        checkpoint_seq: u64,
        summary: String,
        core_profile_baseline: CoreProfile,
        host_truth_baseline: Value,
        thinking_floor_seq: u64,
    },
    CancelBackgroundCompaction,
    ArmIdleCompaction {
        fence: u64,
        port_id: String,
        use_fallback: bool,
    },
    CancelModelStream {
        request_id: u64,
    },
    ScheduleBackoff {
        turn_id: String,
        generation: u64,
        retry_at_ms: u64,
        /// What went wrong with the model call, for people to read.
        reason: String,
    },
    ReviewToolCalls {
        batch_id: u64,
        calls: Vec<ExecutableToolCall>,
    },
    ExecuteToolBatch {
        batch_id: u64,
        calls: Vec<ExecutableToolCall>,
    },
    CancelToolBatch {
        batch_id: u64,
    },
    /// Cancels the batch's calls as [`CancelToolBatch`](Self::CancelToolBatch) does and answers
    /// with [`KernelEvent::CallsStopped`], before any other event.
    StopToolBatch {
        batch_id: u64,
    },
    RunPortGate {
        turn_id: String,
        generation: u64,
        port_id: String,
        draft: Value,
        attempt: u8,
    },

    PersistHeadMove {
        fence: u64,
        entries: Vec<FrameEntry>,
        last_message_at_ms: Option<u64>,
        event: HostEvent,
        dispatch: Option<Envelope>,
    },
    HeadMoveRefused {
        op_id: String,
        refusal: HeadMoveRefusal,
    },
    JudgeToolCall {
        request: JudgeRequest,
    },

    EmitHostEvent(HostEvent),
    SendBusMessage {
        target: InstanceId,
        port_id: String,
        payload: Value,
    },

    SuspendAndEvict {
        interaction: PendingInteraction,
    },
    EvictToHibernation,
    AbortOnFenceLost,
}

fn settled_as_error() -> bool {
    true
}
