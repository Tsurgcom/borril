use crate::budget::{ExecutionTreeBudget, TurnCost};
use crate::frame::{FrameEntryKind, FrameLog};
use crate::guardrails::GuardrailState;
use crate::permissions::{JudgeDecision, PermissionSettings};
use crate::types::{
    CompactionReason, ContentPart, ContextFragment, CoreProfile, DenialSource, HostNotice,
    InstanceId, PendingInteraction, ProfilePatch, ReasoningBlock, SenderRef, SteerMessage,
    TemplateSpec, TokenUsage, ToolReceipt, TrustLevel, TurnOutcome,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::VecDeque;
use std::sync::Arc;

/// The estimated size of an instance's context against its compaction threshold.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextUsage {
    /// Estimated input tokens of the next model call, summary and static prompt included.
    pub tokens: u32,
    /// The size at which a turn compacts the history before calling the model.
    pub compaction_threshold: u32,
    /// The model's context window, or the template's budget when the model has none.
    pub context_window: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LifecycleState {
    Active,
    Suspended,
    Evicted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum StreamState {
    BeforeOutput,
    StreamingOutput,
}

pub const LEGACY_TRUNCATED_ARGS_KEY: &str = "_truncated_raw";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingToolCall {
    pub call_id: String,
    pub tool_name: String,
    pub args: Value,
    pub approved: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub approved_by_person: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args_error: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reviewed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewed_args: Option<Value>,
}

impl PendingToolCall {
    pub fn new(call_id: impl Into<String>, tool_name: impl Into<String>, args: Value) -> Self {
        Self {
            call_id: call_id.into(),
            tool_name: tool_name.into(),
            args,
            approved: false,
            approved_by_person: false,
            args_error: None,
            reviewed: false,
            reviewed_args: None,
        }
    }

    pub fn invalid_args_reason(&self) -> Option<String> {
        if let Some(err) = &self.args_error {
            return Some(err.clone());
        }
        if self.args.get(LEGACY_TRUNCATED_ARGS_KEY).is_some() {
            return Some("arguments were truncated or not valid JSON".into());
        }
        None
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallResult {
    pub call_id: String,
    pub tool_name: String,
    pub content: Value,
    pub is_error: bool,
    pub trust: TrustLevel,
    pub denial_source: Option<DenialSource>,
    pub raw_byte_len: usize,
    /// Display details carried until the result is written, then kept in the entry's metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    /// Multimodal attachments (such as images) returned alongside `content`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<ContentPart>,
}

impl ToolCallResult {
    /// Creates a result whose raw length is the JSON byte length of `content`.
    pub fn new(
        call_id: impl Into<String>,
        tool_name: impl Into<String>,
        content: Value,
        is_error: bool,
        trust: TrustLevel,
        denial_source: Option<DenialSource>,
    ) -> Self {
        let raw_byte_len = content.to_string().len();
        Self {
            call_id: call_id.into(),
            tool_name: tool_name.into(),
            content,
            is_error,
            trust,
            denial_source,
            raw_byte_len,
            details: None,
            attachments: Vec::new(),
        }
    }

    /// Creates a trusted error result for a call.
    pub fn error(
        call: &PendingToolCall,
        content: Value,
        denial_source: Option<DenialSource>,
    ) -> Self {
        Self::error_with_trust(call, content, TrustLevel::Trusted, denial_source)
    }

    /// Creates an error result for a call with the resolved call's `trust`.
    pub fn error_with_trust(
        call: &PendingToolCall,
        content: Value,
        trust: TrustLevel,
        denial_source: Option<DenialSource>,
    ) -> Self {
        Self::new(
            call.call_id.clone(),
            call.tool_name.clone(),
            content,
            true,
            trust,
            denial_source,
        )
    }

    /// Creates an error result saying the call was aborted with `reason`.
    pub fn aborted(call: &PendingToolCall, reason: &str, denial_source: DenialSource) -> Self {
        Self::error(
            call,
            serde_json::json!({ "aborted": reason }),
            Some(denial_source),
        )
    }

    /// Returns the result of a call that left one of `receipts` and then ended without a result.
    pub fn from_receipts(call: &PendingToolCall, receipts: &[ToolReceipt]) -> Option<Self> {
        let receipt = receipts.iter().find(|r| r.call_id == call.call_id)?;
        Some(Self::new(
            call.call_id.clone(),
            call.tool_name.clone(),
            ToolReceipt::result_content(receipt.content.clone()),
            false,
            receipt.trust,
            None,
        ))
    }

    /// Adds the receipt that the call left before it ended this way, if there is one.
    pub fn beside_receipt(self, receipts: &[ToolReceipt]) -> Self {
        let Some(receipt) = receipts.iter().find(|r| r.call_id == self.call_id) else {
            return self;
        };
        let mut content = match self.content {
            Value::Object(fields) => fields,
            other => serde_json::Map::from_iter([("result".to_string(), other)]),
        };
        if let Value::Object(fields) = ToolReceipt::result_content(receipt.content.clone()) {
            content.extend(fields);
        }
        let trust = match receipt.trust {
            TrustLevel::UntrustedExternal => TrustLevel::UntrustedExternal,
            TrustLevel::Trusted => self.trust,
        };
        Self::new(
            self.call_id,
            self.tool_name,
            Value::Object(content),
            self.is_error,
            trust,
            self.denial_source,
        )
    }

    /// Replaces the recorded raw length, for a result measured by its tool.
    pub fn with_raw_byte_len(mut self, raw_byte_len: usize) -> Self {
        self.raw_byte_len = raw_byte_len;
        self
    }

    /// Adds display details to the result.
    pub fn with_details(mut self, details: Option<Value>) -> Self {
        self.details = details;
        self
    }

    /// Adds multimodal attachments to the result.
    pub fn with_attachments(mut self, attachments: Vec<ContentPart>) -> Self {
        self.attachments = attachments;
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolCallSlot {
    Running(PendingToolCall),
    AwaitingResume {
        call: PendingToolCall,
        interaction: PendingInteraction,
    },
    Settled(ToolCallResult),
}

impl ToolCallSlot {
    pub fn call_id(&self) -> &str {
        match self {
            Self::Running(c) | Self::AwaitingResume { call: c, .. } => &c.call_id,
            Self::Settled(r) => &r.call_id,
        }
    }

    pub fn tool_name(&self) -> &str {
        match self {
            Self::Running(c) | Self::AwaitingResume { call: c, .. } => &c.tool_name,
            Self::Settled(r) => &r.tool_name,
        }
    }

    pub fn is_running(&self) -> bool {
        matches!(self, Self::Running(_))
    }

    pub fn is_settled(&self) -> bool {
        matches!(self, Self::Settled(_))
    }
}

/// What the calls of a batch had done when the runtime stopped them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoppedCalls {
    /// The receipts they left.
    pub receipts: Vec<ToolReceipt>,
    /// The IDs of the calls whose tool had been called.
    pub started: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResumePoint {
    ToolBatch {
        batch_id: u64,
        interaction_id: String,
        call_id: String,
    },
}

fn default_sender() -> SenderRef {
    SenderRef::Host
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuspendedSnapshot {
    pub turn_id: String,
    pub port_id: String,
    pub interaction: PendingInteraction,
    pub resume_point: ResumePoint,
    pub batch_slots: Vec<ToolCallSlot>,
    pub step_index: u32,
    #[serde(default)]
    pub usage: TokenUsage,
    #[serde(default = "default_sender")]
    pub sender: SenderRef,
    #[serde(default)]
    pub guardrails: GuardrailState,
    #[serde(default)]
    pub using_fallback: bool,
    #[serde(default)]
    pub pending_profile_patches: Vec<ProfilePatch>,
    #[serde(default)]
    pub pending_advisories: Vec<String>,
    #[serde(default)]
    pub gate_retries: u8,
    #[serde(default)]
    pub truncation_retries: u8,
    #[serde(default)]
    pub compactions_this_turn: u8,
    #[serde(default)]
    pub overflow_pruned_this_turn: bool,
    #[serde(default)]
    pub overflow_compacted_this_turn: bool,
    #[serde(default)]
    pub compaction_stalled: bool,
    #[serde(default)]
    pub stream_gen: u64,
    #[serde(default)]
    pub pending_steers: Vec<SteerMessage>,
    #[serde(default)]
    pub time_used_ms: u64,
    #[serde(default)]
    pub tree_spent_microdollars: u64,
    /// What the turn cost so far. Absent in snapshots stored before it was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<TurnCost>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judge: Option<JudgeDecision>,
}

impl SuspendedSnapshot {
    /// Captures the turn state and the suspended tool batch into one snapshot.
    pub fn capture(
        turn: &TurnState,
        interaction: PendingInteraction,
        resume_point: ResumePoint,
        batch_slots: Vec<ToolCallSlot>,
        pending_steers: Vec<SteerMessage>,
        budget: &ExecutionTreeBudget,
    ) -> Self {
        Self {
            turn_id: turn.turn_id.clone(),
            port_id: turn.port_id.clone(),
            interaction,
            resume_point,
            batch_slots,
            step_index: turn.step_index,
            usage: turn.usage,
            sender: turn.sender.clone(),
            guardrails: turn.guardrails.clone(),
            using_fallback: turn.using_fallback,
            pending_profile_patches: turn.profile_patches.clone(),
            pending_advisories: turn.pending_advisories.clone(),
            gate_retries: turn.gate_retries,
            truncation_retries: turn.truncation_retries,
            compactions_this_turn: turn.compactions_over_threshold,
            overflow_pruned_this_turn: turn.overflow_pruned_this_turn,
            overflow_compacted_this_turn: turn.overflow_compacted_this_turn,
            compaction_stalled: turn.compaction_stalled,
            stream_gen: turn.stream_gen,
            pending_steers,
            time_used_ms: turn.time_used_ms(),
            tree_spent_microdollars: budget.spent_microdollars(),
            cost: Some(budget.cost()),
            judge: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TurnPhase {
    Preparing,
    Pruning {
        reason: CompactionReason,
        #[serde(default)]
        estimated_before: u32,
        #[serde(default)]
        thinking_floor_seq: u64,
    },
    Compacting {
        reason: CompactionReason,
        new_checkpoint_seq: u64,
        #[serde(default)]
        estimated_before: u32,
        #[serde(default)]
        slice_tokens: u32,
        #[serde(default)]
        attempt: u8,
        #[serde(default)]
        thinking_floor_seq: u64,
    },
    CallingModel {
        request_id: u64,
        stream_state: StreamState,
        is_final_completion: bool,
        streamed_visible_text: String,
    },
    BackoffWait {
        retry_at_ms: u64,
    },
    PersistingToolCalls {
        batch_id: u64,
        assistant_text: Option<String>,
        calls: Vec<PendingToolCall>,
    },
    ReviewingToolCalls {
        batch_id: u64,
        slots: Vec<ToolCallSlot>,
    },
    ExecutingTools {
        batch_id: u64,
        slots: Vec<ToolCallSlot>,
    },
    PersistingSuspension {
        snapshot: Box<SuspendedSnapshot>,
    },
    CheckingPortGate {
        draft_output: Value,
        #[serde(default)]
        draft_text: Option<String>,
        #[serde(default)]
        reasoning_blocks: Vec<ReasoningBlock>,
    },
    CommittingTurn {
        outcome: TurnOutcome,
    },
}

#[derive(Clone, Debug)]
pub struct TurnState {
    pub turn_id: String,
    pub port_id: String,
    pub sender: SenderRef,
    pub step_index: u32,
    pub gate_retries: u8,
    pub model_retries: u8,
    pub truncation_retries: u8,
    pub activity_generation: u64,
    pub stream_gen: u64,
    pub profile_patches: Vec<ProfilePatch>,
    pub guardrails: GuardrailState,
    pub pending_advisories: Vec<String>,
    pub compactions_over_threshold: u8,
    pub overflow_pruned_this_turn: bool,
    pub overflow_compacted_this_turn: bool,
    pub compaction_stalled: bool,
    pub using_fallback: bool,
    pub phase: TurnPhase,
    pub usage: TokenUsage,
    pub started_at_ms: u64,
    pub clock_ms: u64,
    pub time_used_before_ms: u64,
    /// The call a person's answer resumed, with the principal that answered it.
    pub answered_by: Option<(String, String)>,
    /// Receipts that the turn's calls left before the turn had to wait.
    pub earlier_receipts: Vec<ToolReceipt>,
    /// What the batch's calls had done, once the runtime has stopped them.
    pub stopped: Option<StoppedCalls>,
    /// Why a guardrail ends the turn, once the runtime has stopped the batch's calls.
    pub halting: Option<String>,
}

impl TurnState {
    pub fn new(turn_id: String, port_id: String, sender: SenderRef) -> Self {
        Self {
            turn_id,
            port_id,
            sender,
            step_index: 0,
            gate_retries: 0,
            model_retries: 0,
            truncation_retries: 0,
            activity_generation: 1,
            stream_gen: 1,
            profile_patches: Vec::new(),
            guardrails: GuardrailState::default(),
            pending_advisories: Vec::new(),
            compactions_over_threshold: 0,
            overflow_pruned_this_turn: false,
            overflow_compacted_this_turn: false,
            compaction_stalled: false,
            using_fallback: false,
            phase: TurnPhase::Preparing,
            usage: TokenUsage::default(),
            started_at_ms: 0,
            clock_ms: 0,
            time_used_before_ms: 0,
            answered_by: None,
            earlier_receipts: Vec::new(),
            stopped: None,
            halting: None,
        }
    }

    pub fn start_clock(&mut self, now_ms: u64) {
        self.started_at_ms = now_ms;
        self.clock_ms = now_ms;
    }

    pub fn observe_clock(&mut self, now_ms: u64) {
        self.clock_ms = self.clock_ms.max(now_ms);
    }

    pub fn time_used_ms(&self) -> u64 {
        self.time_used_before_ms
            .saturating_add(self.clock_ms.saturating_sub(self.started_at_ms))
    }

    pub fn from_snapshot(snapshot: &SuspendedSnapshot) -> Self {
        let ResumePoint::ToolBatch { batch_id, .. } = &snapshot.resume_point;
        Self {
            turn_id: snapshot.turn_id.clone(),
            port_id: snapshot.port_id.clone(),
            sender: snapshot.sender.clone(),
            step_index: snapshot.step_index,
            gate_retries: snapshot.gate_retries,
            model_retries: 0,
            truncation_retries: snapshot.truncation_retries,
            activity_generation: 1,
            stream_gen: snapshot.stream_gen.max(1),
            profile_patches: snapshot.pending_profile_patches.clone(),
            guardrails: snapshot.guardrails.clone(),
            pending_advisories: snapshot.pending_advisories.clone(),
            compactions_over_threshold: snapshot.compactions_this_turn,
            overflow_pruned_this_turn: snapshot.overflow_pruned_this_turn,
            overflow_compacted_this_turn: snapshot.overflow_compacted_this_turn,
            compaction_stalled: snapshot.compaction_stalled,
            using_fallback: snapshot.using_fallback,
            phase: TurnPhase::ExecutingTools {
                batch_id: *batch_id,
                slots: snapshot.batch_slots.clone(),
            },
            usage: snapshot.usage,
            started_at_ms: 0,
            clock_ms: 0,
            time_used_before_ms: snapshot.time_used_ms,
            answered_by: None,
            earlier_receipts: Vec::new(),
            stopped: None,
            halting: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackgroundCompaction {
    pub reason: CompactionReason,
    pub port_id: String,
    pub base_checkpoint_seq: u64,
    pub new_checkpoint_seq: u64,
    pub thinking_floor_seq: u64,
    pub estimated_before: u32,
    pub summary: Option<String>,
    pub epoch: Option<crate::time::EpochFacts>,
}

/// Stage 1 pruning that runs while the instance has no turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PruningBetweenTurns {
    pub reason: CompactionReason,
    pub port_id: String,
    pub use_fallback: bool,
    pub estimated_before: u32,
}

pub struct Hydration {
    pub history_version: u64,
    pub checkpoint_seq: u64,
    pub compaction_summary: Option<String>,
    pub host_truth_baseline: Value,
    pub core_profile: CoreProfile,
    pub core_profile_baseline: Option<CoreProfile>,
    pub thinking_floor_seq: u64,
    pub suspended: Option<SuspendedSnapshot>,
    pub frame: FrameLog,
    pub last_message_at_ms: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct HistorySnapshot {
    frame: FrameLog,
    last_message_at_ms: Option<u64>,
    host_truth_current: Option<Value>,
    recalled_context: Vec<ContextFragment>,
    history_version: u64,
    background_compaction: Option<BackgroundCompaction>,
    checkpoint_seq: u64,
    compaction_summary: Option<String>,
    host_truth_baseline: Value,
    core_profile_baseline: Option<CoreProfile>,
    thinking_floor_seq: u64,
    summary_floor_seq: u64,
}

pub struct InstanceState {
    pub id: InstanceId,
    pub template: Arc<TemplateSpec>,
    pub fence: u64,
    pub lifecycle: LifecycleState,
    pub frame: FrameLog,
    pub checkpoint_seq: u64,
    pub compaction_summary: Option<String>,
    pub recalled_context: Vec<ContextFragment>,
    pub history_version: u64,
    pub host_truth_baseline: Value,
    pub host_truth_current: Option<Value>,
    pub core_profile: CoreProfile,
    pub core_profile_baseline: Option<CoreProfile>,
    pub thinking_floor_seq: u64,
    pub summary_floor_seq: u64,
    pub background_compaction: Option<BackgroundCompaction>,
    pub background_compaction_stalled: bool,
    pub pruning_between_turns: Option<PruningBetweenTurns>,
    pub active_turn: Option<TurnState>,
    pub suspended: Option<SuspendedSnapshot>,
    /// Receipts that calls of the suspended turn left before they had to wait.
    pub suspended_receipts: Vec<ToolReceipt>,
    pub pending_steers: VecDeque<SteerMessage>,
    pub pending_notices: VecDeque<HostNotice>,
    pub pending_notebook_diffs: VecDeque<crate::types::NotebookDiff>,
    pub idle_since_ms: Option<u64>,
    pub tree_budget: Arc<ExecutionTreeBudget>,
    pub is_child_subagent: bool,
    pub next_request_id: u64,
    pub next_batch_id: u64,
    pub model_context_window: Option<u32>,
    pub(crate) fallback_model_context_window: Option<u32>,
    pub last_message_at_ms: Option<u64>,
    pub permissions: PermissionSettings,
}

impl InstanceState {
    pub fn turn_budget_ms(&self) -> Option<u64> {
        self.template
            .time
            .turn_budget
            .map(|b| u64::try_from(b.as_millis()).unwrap_or(u64::MAX))
    }

    pub fn turn_budget_deadline_ms(&self) -> Option<u64> {
        let budget = self.turn_budget_ms()?;
        let turn = self.active_turn.as_ref()?;
        Some(
            turn.started_at_ms
                .saturating_add(budget.saturating_sub(turn.time_used_before_ms)),
        )
    }

    pub fn new(
        id: InstanceId,
        template: Arc<TemplateSpec>,
        fence: u64,
        tree_budget: Arc<ExecutionTreeBudget>,
        is_child_subagent: bool,
    ) -> Self {
        Self {
            id,
            template,
            fence,
            lifecycle: LifecycleState::Active,
            frame: FrameLog::new(),
            checkpoint_seq: 0,
            compaction_summary: None,
            recalled_context: Vec::new(),
            history_version: 0,
            host_truth_baseline: Value::Object(Default::default()),
            host_truth_current: None,
            core_profile: CoreProfile::default(),
            core_profile_baseline: None,
            thinking_floor_seq: 0,
            summary_floor_seq: 0,
            background_compaction: None,
            background_compaction_stalled: false,
            pruning_between_turns: None,
            active_turn: None,
            suspended: None,
            suspended_receipts: Vec::new(),
            pending_steers: VecDeque::new(),
            pending_notices: VecDeque::new(),
            pending_notebook_diffs: VecDeque::new(),
            idle_since_ms: None,
            tree_budget,
            is_child_subagent,
            next_request_id: 1,
            next_batch_id: 1,
            model_context_window: None,
            fallback_model_context_window: None,
            last_message_at_ms: None,
            permissions: PermissionSettings::default(),
        }
    }

    pub fn alloc_request_id(&mut self) -> u64 {
        let id = self.next_request_id;
        self.next_request_id += 1;
        id
    }

    pub fn alloc_batch_id(&mut self) -> u64 {
        let id = self.next_batch_id;
        self.next_batch_id += 1;
        id
    }

    /// Loads persisted history into a freshly constructed instance.
    ///
    /// A suspended snapshot also moves the lifecycle to `Suspended`, so the two never disagree.
    pub fn hydrate(&mut self, hydration: Hydration) {
        self.history_version = hydration.history_version;
        self.checkpoint_seq = hydration.checkpoint_seq;
        self.compaction_summary = hydration.compaction_summary;
        self.host_truth_baseline = hydration.host_truth_baseline;
        self.core_profile = hydration.core_profile;
        self.core_profile_baseline = hydration.core_profile_baseline;
        self.thinking_floor_seq = hydration.thinking_floor_seq;
        self.summary_floor_seq = hydration.thinking_floor_seq;
        if let Some(suspended) = hydration.suspended {
            self.lifecycle = LifecycleState::Suspended;
            self.suspended = Some(suspended);
        }
        self.frame = hydration.frame;
        self.last_message_at_ms = hydration.last_message_at_ms;
    }

    /// Captures the history a head move or a clear may change, so a failed move can be rolled back.
    pub fn history_snapshot(&self) -> HistorySnapshot {
        HistorySnapshot {
            frame: self.frame.clone(),
            last_message_at_ms: self.last_message_at_ms,
            host_truth_current: self.host_truth_current.clone(),
            recalled_context: self.recalled_context.clone(),
            history_version: self.history_version,
            background_compaction: self.background_compaction.clone(),
            checkpoint_seq: self.checkpoint_seq,
            compaction_summary: self.compaction_summary.clone(),
            host_truth_baseline: self.host_truth_baseline.clone(),
            core_profile_baseline: self.core_profile_baseline.clone(),
            thinking_floor_seq: self.thinking_floor_seq,
            summary_floor_seq: self.summary_floor_seq,
        }
    }

    /// Puts back history captured by [`InstanceState::history_snapshot`].
    pub fn restore_history(&mut self, snapshot: HistorySnapshot) {
        self.frame = snapshot.frame;
        self.last_message_at_ms = snapshot.last_message_at_ms;
        self.host_truth_current = snapshot.host_truth_current;
        self.recalled_context = snapshot.recalled_context;
        self.history_version = snapshot.history_version;
        self.background_compaction = snapshot.background_compaction;
        self.checkpoint_seq = snapshot.checkpoint_seq;
        self.compaction_summary = snapshot.compaction_summary;
        self.host_truth_baseline = snapshot.host_truth_baseline;
        self.core_profile_baseline = snapshot.core_profile_baseline;
        self.thinking_floor_seq = snapshot.thinking_floor_seq;
        self.summary_floor_seq = snapshot.summary_floor_seq;
    }

    /// Replaces the template the instance runs on.
    pub fn replace_template(&mut self, template: Arc<TemplateSpec>) {
        self.template = template;
    }

    /// Replaces the permission settings the kernel checks tool calls against.
    pub fn set_permissions(&mut self, permissions: PermissionSettings) {
        self.permissions = permissions;
    }

    /// Records that the instance became idle at `now_ms`.
    pub fn mark_idle(&mut self, now_ms: u64) {
        self.idle_since_ms = Some(now_ms);
    }

    /// Replaces the context recalled for the next turn.
    pub fn set_recalled_context(&mut self, recalled: Vec<ContextFragment>) {
        self.recalled_context = recalled;
    }

    /// Starts a fresh execution-tree budget for the next turn.
    pub fn reset_tree_budget(&mut self, budget: Arc<ExecutionTreeBudget>) {
        self.tree_budget = budget;
    }

    pub fn set_model_context_window(&mut self, window: Option<u32>) {
        self.model_context_window = window.filter(|w| *w > 0);
    }

    pub fn set_fallback_model_context_window(&mut self, window: Option<u32>) {
        self.fallback_model_context_window = window.filter(|w| *w > 0);
    }

    /// How full the context of the instance's first port is, measured on the primary model.
    ///
    /// Returns `None` when the template has no port.
    pub fn context_usage(&self) -> Option<ContextUsage> {
        let port = self.template.ports.first()?;
        let window = self.context_window_for(false);
        let budget = &self.template.budget_policy;
        Some(ContextUsage {
            tokens: crate::step::estimate_current_tokens(self, &port.id),
            compaction_threshold: budget.effective_compaction_threshold(window),
            context_window: budget.effective_context_window(window),
        })
    }

    pub(crate) fn context_window_for(&self, using_fallback: bool) -> Option<u32> {
        if using_fallback && self.fallback_model_context_window.is_some() {
            self.fallback_model_context_window
        } else {
            self.model_context_window
        }
    }

    /// Whether a steer arriving now would be read by the model within the running turn.
    ///
    /// A steer is refused when no turn is running, when the turn is suspended or about to
    /// suspend, and once the final answer is being checked, committed, or streamed as a
    /// forced final completion: none of those reach another model call.
    pub fn accepts_steer(&self) -> bool {
        if self.lifecycle != LifecycleState::Active {
            return false;
        }
        match self.active_turn.as_ref().map(|t| &t.phase) {
            Some(
                TurnPhase::Preparing
                | TurnPhase::Pruning { .. }
                | TurnPhase::Compacting { .. }
                | TurnPhase::BackoffWait { .. }
                | TurnPhase::PersistingToolCalls { .. }
                | TurnPhase::ReviewingToolCalls { .. }
                | TurnPhase::ExecutingTools { .. },
            ) => true,
            Some(TurnPhase::CallingModel {
                stream_state,
                is_final_completion,
                ..
            }) => !is_final_completion || *stream_state == StreamState::BeforeOutput,
            Some(TurnPhase::PersistingSuspension { .. })
            | Some(TurnPhase::CheckingPortGate { .. })
            | Some(TurnPhase::CommittingTurn { .. })
            | None => false,
        }
    }

    pub fn reset_turn_budget(&mut self) {
        if self.is_child_subagent {
            self.tree_budget.reset_cost();
        } else {
            self.tree_budget.reset();
        }
    }

    /// Returns whether no message has started a turn in the current epoch, counting messages a
    /// head move hides.
    pub fn epoch_is_fresh(&self) -> bool {
        !self.frame.has_user_input_after(self.checkpoint_seq)
    }

    /// Returns whether the current epoch still needs its session context, which the runtime
    /// then gathers for the next turn or compaction.
    pub fn needs_epoch_context(&self) -> bool {
        self.epoch_is_fresh() && self.frame.epoch_context(self.checkpoint_seq).is_none()
    }

    pub fn epoch_core_profile(&self) -> &CoreProfile {
        self.core_profile_baseline
            .as_ref()
            .unwrap_or(&self.core_profile)
    }

    pub fn baselines_after_compaction(&self, new_checkpoint_seq: u64) -> (Value, CoreProfile) {
        let mut host_truth = self.host_truth_baseline.clone();
        let mut profile = self.epoch_core_profile().clone();
        for entry in self
            .frame
            .entries()
            .iter()
            .filter(|e| e.seq > self.checkpoint_seq && e.seq <= new_checkpoint_seq)
        {
            match &entry.kind {
                FrameEntryKind::HostTruthDiff { diff } => {
                    apply_host_truth_diff(&mut host_truth, diff)
                }
                FrameEntryKind::ProfilePatchNotice { patch } => {
                    let _ = profile.apply_patch(&self.template.core_profile_schema, patch);
                }
                _ => {}
            }
        }
        (host_truth, profile)
    }

    pub fn effective_host_truth(&self) -> Value {
        if let Some(current) = &self.host_truth_current {
            return current.clone();
        }
        let mut truth = self.host_truth_baseline.clone();
        for entry in self
            .frame
            .entries()
            .iter()
            .filter(|e| e.seq > self.checkpoint_seq)
        {
            if let FrameEntryKind::HostTruthDiff { diff } = &entry.kind {
                apply_host_truth_diff(&mut truth, diff);
            }
        }
        truth
    }
}

pub fn apply_host_truth_diff(truth: &mut Value, diff: &Value) {
    match (truth.as_object_mut(), diff.as_object()) {
        (Some(base), Some(d)) => {
            for (k, v) in d {
                if v.is_null() {
                    base.remove(k);
                } else {
                    base.insert(k.clone(), v.clone());
                }
            }
        }
        _ => *truth = diff.clone(),
    }
}
