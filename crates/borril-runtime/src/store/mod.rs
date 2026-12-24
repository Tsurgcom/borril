#[cfg(feature = "conformance")]
pub mod conformance;
#[cfg(feature = "postgres")]
pub mod postgres;
pub(crate) mod shared;
pub mod sqlite;
pub mod upgrade;

pub(crate) use shared::{
    TRACE_CHAT_CLEARED, TRACE_COMPACTION_CALL, TRACE_JUDGE_CALL, TRACE_MODEL_CALL,
    TRACE_PROACTIVE_CHECK, TRACE_REVIEW_CALL, TRACE_SUBAGENT_MODEL_CALL, TRACE_WEB_SEARCH_CALL,
};

use crate::client_token::{ClientGrant, StoredClientToken};
use async_trait::async_trait;
use borril_kernel::{
    CoreProfile, Envelope, FailureCode, FrameEntry, HostEvent, InstanceId, Limit, ModelRef,
    PendingInteraction, PermissionMode, SteerMessage, SuspendedSnapshot, TokenUsage, ToolReceipt,
    TurnCost, TurnOutcome,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("fence lost for instance '{instance_id}': expected {expected}, observed {observed}")]
    FenceLost {
        instance_id: String,
        expected: u64,
        observed: u64,
    },
    #[error("instance '{instance_id}' is currently leased by another active owner")]
    AlreadyLeased { instance_id: String },
    #[error("idempotency key for instance '{instance_id}' already belongs to a different request")]
    IdempotencyConflict {
        instance_id: String,
        idempotency_key: String,
        /// The turn the key already started.
        turn_id: String,
    },
    #[error("instance '{instance_id}' already has {limit} active schedules")]
    ScheduleLimit { instance_id: String, limit: usize },
    #[error("instance '{instance_id}' has {pending} messages waiting to run")]
    MailboxBusy { instance_id: String, pending: u64 },
    #[error("instance '{instance_id}' has nothing stored")]
    InstanceNotFound { instance_id: String },
    #[error("instance '{instance_id}' already exists")]
    InstanceExists { instance_id: String },
    #[error("{0}")]
    InvalidId(String),
    #[error("transient database busy/locked: {0}")]
    Busy(String),
    #[error("database error: {0}")]
    Db(String),
    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),
}

impl StoreError {
    pub fn is_transient(&self) -> bool {
        matches!(self, Self::Busy(_))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SqliteSynchronous {
    #[default]
    Full,
    Normal,
}

impl SqliteSynchronous {
    pub fn as_pragma_str(self) -> &'static str {
        match self {
            Self::Full => "FULL",
            Self::Normal => "NORMAL",
        }
    }
}

/// Who last wrote a notebook document.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotebookWriter {
    /// Written by the host or the user.
    User,
    /// Written by the model through a notebook tool.
    #[default]
    Model,
}

impl NotebookWriter {
    /// Returns the canonical wire and database representation.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Model => "model",
        }
    }

    /// Decodes a stored writer value, defaulting unknown values to [`Self::Model`].
    pub fn from_str_lossy(raw: &str) -> Self {
        match raw {
            "user" => Self::User,
            _ => Self::Model,
        }
    }
}

/// A durable UTF-8 text document stored in an instance's notebook.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotebookDoc {
    pub instance_id: String,
    pub path: String,
    pub content: String,
    pub byte_len: u64,
    pub rev: String,
    pub pinned: bool,
    pub last_writer: NotebookWriter,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

impl NotebookDoc {
    pub(crate) fn refuse_unless_writable(&self, lifecycle: Option<&str>) -> Result<(), StoreError> {
        let writable = match lifecycle {
            Some(lifecycle) => lifecycle != "deleting",
            None => self.last_writer == NotebookWriter::User,
        };
        if writable {
            return Ok(());
        }
        Err(StoreError::InstanceNotFound {
            instance_id: self.instance_id.clone(),
        })
    }
}

/// Metadata for a notebook document without its content.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotebookEntry {
    pub path: String,
    pub byte_len: u64,
    pub rev: String,
    pub pinned: bool,
    pub last_writer: NotebookWriter,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

/// Aggregate file count and total bytes used by an instance's notebook.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotebookUsage {
    pub file_count: u64,
    pub total_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqliteOptions {
    pub synchronous: SqliteSynchronous,
    pub busy_timeout_ms: u32,
    /// What opening a database with an older schema does.
    pub upgrade: UpgradePolicy,
}

impl Default for SqliteOptions {
    fn default() -> Self {
        Self {
            synchronous: SqliteSynchronous::Full,
            busy_timeout_ms: 5_000,
            upgrade: UpgradePolicy::Automatic,
        }
    }
}

/// What opening a store whose schema is older than this build does.
///
/// A store newer than the build is always refused, and a new, empty store is always created.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum UpgradePolicy {
    /// Upgrade on open. A SQLite file is first copied to `<path>.schema<old>.bak` and the copy is
    /// checked. The development profile uses this.
    #[default]
    Automatic,
    /// Refuse to open until `borrild upgrade` has run. The production profile uses this.
    Explicit,
}

/// Selects which stored rows [`Runtime::gc`](crate::Runtime::gc) prunes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionPolicy {
    /// Prunes only rows created before this absolute time, in milliseconds since the Unix
    /// epoch. It is a cutoff timestamp, not an age; `None` prunes regardless of age.
    #[serde(alias = "older_than_ms")]
    pub created_before_ms: Option<u64>,
    /// Prunes only this instance's rows; `None` prunes every instance.
    pub instance_id: Option<String>,
    /// Prunes stored artifacts, keeping those the instance's live context or compaction summary
    /// still names.
    pub prune_artifacts: bool,
    /// Prunes model call traces.
    pub prune_traces: bool,
    /// Prunes durable events.
    pub prune_durable_events: bool,
    /// Prunes mailbox items that are done.
    pub prune_done_mailbox: bool,
    /// Prunes frames that compaction has replaced.
    pub prune_compacted_frames: bool,
    /// Prunes schedules that will not fire again.
    #[serde(default)]
    pub prune_finished_schedules: bool,
}

impl RetentionPolicy {
    /// Prunes every kind of row except compacted frames when it was created before
    /// `created_before_ms`, an absolute time in milliseconds since the Unix epoch.
    ///
    /// To keep the last 30 days, pass the current time minus 30 days, not the age itself.
    ///
    /// # Examples
    ///
    /// ```
    /// use borril_runtime::RetentionPolicy;
    ///
    /// let now_ms: u64 = 1_800_000_000_000;
    /// let thirty_days_ms = 30 * 24 * 60 * 60 * 1000;
    /// let policy = RetentionPolicy::all_created_before(now_ms - thirty_days_ms);
    /// assert_eq!(policy.created_before_ms, Some(now_ms - thirty_days_ms));
    /// ```
    pub fn all_created_before(created_before_ms: u64) -> Self {
        Self {
            created_before_ms: Some(created_before_ms),
            instance_id: None,
            prune_artifacts: true,
            prune_traces: true,
            prune_durable_events: true,
            prune_done_mailbox: true,
            prune_compacted_frames: false,
            prune_finished_schedules: true,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcStats {
    pub artifacts_deleted: u64,
    pub traces_deleted: u64,
    pub durable_events_deleted: u64,
    pub mailbox_rows_deleted: u64,
    pub frame_entries_deleted: u64,
    #[serde(default)]
    pub schedules_deleted: u64,
    /// Client tokens past their expiry, which every collection removes.
    #[serde(default)]
    pub client_tokens_deleted: u64,
}

pub const DEFAULT_MAILBOX_MAX_ATTEMPTS: u32 = 5;

/// The last model call that sent an instance's conversation, which the provider may still
/// have in its prompt cache.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastModelCall {
    pub provider: String,
    pub model: String,
    /// When the request started, which is when the provider starts counting the lifetime of
    /// its cache entry.
    pub started_at_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HydratedInstance {
    pub instance_id: InstanceId,
    pub template_id: String,
    pub fence: u64,
    pub history_version: u64,
    pub checkpoint_seq: u64,
    #[serde(default)]
    pub compaction_summary: Option<String>,
    pub host_truth_baseline: Value,
    pub core_profile: CoreProfile,
    #[serde(default)]
    pub core_profile_baseline: Option<CoreProfile>,
    #[serde(default)]
    pub thinking_floor_seq: u64,
    /// The last model call that sent this conversation, from the instance's traces.
    #[serde(default)]
    pub last_model_call: Option<LastModelCall>,
    pub suspended: Option<SuspendedSnapshot>,
    pub frame_entries: Vec<FrameEntry>,
    #[serde(default)]
    pub timezone: Option<String>,
    #[serde(default)]
    pub last_message_at_ms: Option<u64>,
    #[serde(default)]
    pub permission_mode: Option<PermissionMode>,
    #[serde(default)]
    pub model_override: Option<borril_kernel::ModelRef>,
    /// The receipts of calls without a result, as
    /// [`load_tool_receipts`](BorrilStore::load_tool_receipts) lists them.
    #[serde(default)]
    pub receipts: Vec<(ToolReceipt, bool)>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DurableEventRecord {
    pub instance_id: String,
    pub event_seq: u64,
    pub turn_id: String,
    pub event: HostEvent,
    pub created_at_ms: u64,
}

/// A durable event of a proactive or scheduled wake, with its position in the store's event
/// log.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProactiveEventRecord {
    /// Position in the store's event log across all instances. Later events have larger cursors.
    pub cursor: u64,
    /// The event.
    pub record: DurableEventRecord,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VaultEntry {
    pub id: String,
    pub namespace: String,
    pub category: String,
    pub content: String,
    pub source_turn_id: String,
    pub confidence: f64,
    pub citation_count: u64,
    pub last_cited_at_ms: Option<u64>,
    pub created_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactRecord {
    pub artifact_id: String,
    pub instance_id: String,
    pub turn_id: String,
    pub bookmark_key: Option<String>,
    pub content_type: String,
    pub byte_len: usize,
    pub sha256: String,
    pub content: String,
    pub created_at_ms: u64,
    /// Whether the content came from a trusted source. Reading an untrusted artifact back
    /// marks the result untrusted, as its source was.
    #[serde(default)]
    pub trusted: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactSummary {
    pub artifact_id: String,
    pub instance_id: String,
    pub turn_id: String,
    pub bookmark_key: Option<String>,
    pub content_type: String,
    pub byte_len: usize,
    pub sha256: String,
    pub created_at_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TraceRecord {
    #[serde(default)]
    pub id: i64,
    pub instance_id: String,
    pub turn_id: String,
    pub root_turn_id: String,
    pub step_index: u32,
    pub event_type: String,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub tokens_in: u32,
    pub tokens_cached: u32,
    pub tokens_cache_write: u32,
    pub tokens_out: u32,
    #[serde(default)]
    pub tokens_reasoning: u32,
    #[serde(default)]
    pub cost_microdollars: i64,
    pub latency_ms: u64,
    pub payload: Value,
    pub created_at_ms: u64,
}

impl TraceRecord {
    /// Starts a trace row for a turn, with no model, zero tokens, zero cost and a null payload.
    ///
    /// The store assigns `id` on append. Fill the rest with struct update syntax or
    /// [`TraceRecord::with_model_usage`].
    pub fn new(
        instance_id: String,
        turn_id: String,
        root_turn_id: String,
        event_type: impl Into<String>,
        created_at_ms: u64,
    ) -> Self {
        Self {
            id: 0,
            instance_id,
            turn_id,
            root_turn_id,
            step_index: 0,
            event_type: event_type.into(),
            provider: None,
            model: None,
            tokens_in: 0,
            tokens_cached: 0,
            tokens_cache_write: 0,
            tokens_out: 0,
            tokens_reasoning: 0,
            cost_microdollars: 0,
            latency_ms: 0,
            payload: Value::Null,
            created_at_ms,
        }
    }

    /// Records the model that was called, the tokens it used and what the call cost.
    #[must_use]
    pub fn with_model_usage(
        mut self,
        provider: String,
        model: String,
        usage: &TokenUsage,
        cost_microdollars: i64,
    ) -> Self {
        self.provider = Some(provider);
        self.model = Some(model);
        self.tokens_in = usage.input_tokens;
        self.tokens_cached = usage.cached_read_tokens;
        self.tokens_cache_write = usage.cache_write_tokens;
        self.tokens_out = usage.output_tokens;
        self.tokens_reasoning = usage.reasoning_tokens;
        self.cost_microdollars = cost_microdollars;
        self
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TraceQuery {
    pub instance_id: Option<String>,
    pub root_turn_id: Option<String>,
    pub turn_id: Option<String>,
    pub event_type: Option<String>,
    pub since_ms: Option<u64>,
    pub until_ms: Option<u64>,
    pub after_id: Option<i64>,
    pub limit: usize,
}

/// Model spend in one minute, as [`BorrilStore::spend_since`] returns it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpendBucket {
    /// Start of the minute, in milliseconds since the Unix epoch.
    pub start_ms: u64,
    /// Spend in the minute, in micro-dollars.
    pub cost_microdollars: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MetricsQuery {
    pub instance_id: Option<String>,
    pub template_id: Option<String>,
    pub root_turn_id: Option<String>,
    pub since_ms: Option<u64>,
    pub until_ms: Option<u64>,
    pub group_by: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MetricsGroup {
    pub key: String,
    pub total_calls: u64,
    pub tokens_in: u64,
    pub tokens_cached: u64,
    pub tokens_cache_write: u64,
    pub tokens_out: u64,
    pub tokens_reasoning: u64,
    pub cache_hit_rate: f64,
    pub avg_latency_ms: f64,
    pub cost_microdollars: i64,
    pub total_cost_usd: f64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MetricsSummary {
    pub total_calls: u64,
    pub tokens_in: u64,
    pub tokens_cached: u64,
    pub tokens_cache_write: u64,
    pub tokens_out: u64,
    pub tokens_reasoning: u64,
    pub cache_hit_rate: f64,
    pub avg_latency_ms: f64,
    pub cost_microdollars: i64,
    pub total_cost_usd: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<MetricsGroup>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveTurnStatus {
    pub turn_id: String,
    pub port_id: String,
    pub phase: String,
    pub step_index: u32,
    pub model_retries: u8,
    pub gate_retries: u8,
    pub usage: TokenUsage,
    pub started_at_ms: u64,
    #[serde(default)]
    pub spend: TurnSpend,
    /// The tool call running now, if any.
    #[serde(default)]
    pub tool: Option<LiveToolCall>,
    /// What the model has written so far in the turn's latest step. Empty once the history
    /// holds that text, while a failed call waits for its retry, and always on a port that
    /// keeps its draft until the check has passed.
    #[serde(default)]
    pub text: String,
    /// The live event sequence `text` covers: deltas at or below it are already in `text`.
    #[serde(default)]
    pub text_stream_seq: u64,
}

/// A tool call a running turn is executing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveToolCall {
    /// The call's id.
    pub call_id: String,
    /// The tool's name.
    pub name: String,
}

/// Where a running turn stands against its spending limit, counted across its whole subagent tree.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnSpend {
    /// Settled spend of the turn so far, in micro-dollars.
    pub spent_microdollars: u64,
    /// Spend held for model calls still running, included in `spent_microdollars` once they settle.
    pub reserved_microdollars: u64,
    /// Spending limit for the turn, or `None` when the turn has none.
    pub cap_microdollars: Option<u64>,
    /// Extra spend the root agent may use to wrap up once the limit is reached.
    pub allowance_microdollars: u64,
    /// Hard ceiling, the limit plus the allowance, that no call is allowed to pass.
    pub ceiling_microdollars: Option<u64>,
    /// Whether the turn has reached its limit and is wrapping up.
    pub wrapping_up: bool,
}

impl TurnSpend {
    /// Reads the current state of a turn's shared tree budget.
    pub fn of(budget: &borril_kernel::ExecutionTreeBudget) -> Self {
        let spent = budget.spent_microdollars();
        Self {
            spent_microdollars: spent,
            reserved_microdollars: budget.committed_microdollars().saturating_sub(spent),
            cap_microdollars: budget.spend_cap_microdollars(),
            allowance_microdollars: budget.allowance_microdollars(),
            ceiling_microdollars: budget.ceiling_microdollars(),
            wrapping_up: budget.in_wrap_up(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InstanceInspection {
    pub instance_id: String,
    pub template_id: String,
    pub lifecycle: String,
    pub resident: bool,
    pub fence: u64,
    pub history_version: u64,
    #[serde(default)]
    pub checkpoint_seq: u64,
    #[serde(default)]
    pub compaction_summary: Option<String>,
    pub core_profile: CoreProfile,
    pub last_active_at_ms: u64,
    pub mailbox_queued: u64,
    pub mailbox_claimed: u64,
    #[serde(default)]
    pub mailbox_dead_letter: u64,
    pub latest_event_seq: u64,
    /// The first event seq of this incarnation of the instance id: a recreated instance
    /// starts above every seq its id had before it was erased.
    #[serde(default)]
    pub first_event_seq: u64,
    /// The oldest event seq still stored, or `latest_event_seq + 1` when none is.
    #[serde(default)]
    pub oldest_event_seq: u64,
    pub frame_entry_count: u64,
    pub suspended_interaction: Option<PendingInteraction>,
    pub active_turn: Option<LiveTurnStatus>,
    pub active_subagents: usize,
    pub usage_summary: MetricsSummary,
    /// Usage since the conversation was last cleared, or all of it when it never was.
    #[serde(default)]
    pub chat_usage: MetricsSummary,
    /// Usage and cost of the most recent turn that called a model, subagents included.
    #[serde(default)]
    pub last_turn_usage: Option<MetricsSummary>,
    /// The turn `last_turn_usage` belongs to. A turn that ended before a model answered is
    /// newer than this one and cost nothing.
    #[serde(default)]
    pub last_turn_id: Option<String>,
    #[serde(default)]
    pub idle_compaction_due_at_ms: Option<u64>,
    #[serde(default)]
    pub idle_compaction_cache_expires_at_ms: Option<u64>,
    /// When the last model request started, in epoch milliseconds.
    #[serde(default)]
    pub last_model_call_at_ms: Option<u64>,
    /// The last model call that sent this conversation. It is not serialized.
    #[serde(skip)]
    pub last_model_call: Option<LastModelCall>,
    /// When the provider's prompt cache for the last request expires: the last request's start
    /// plus the cache lifetime the model catalog gives. `None` when another model than the
    /// session's current one answered that request, as after a switch or a failover.
    #[serde(default)]
    pub prompt_cache_expires_at_ms: Option<u64>,
    /// How full the context is against the compaction threshold. `None` while the instance is
    /// not loaded; it is measured again when the instance next loads.
    #[serde(default)]
    pub context: Option<borril_kernel::state::ContextUsage>,
    /// The permission mode the host set for this session, overriding the template default.
    #[serde(default)]
    pub permission_mode: Option<PermissionMode>,
    /// The call the permission judge is deciding, while the turn waits on it. A judge wait is
    /// not a suspension: no one needs to answer it.
    #[serde(default)]
    pub awaiting_judge: Option<PendingInteraction>,
    /// The model and reasoning effort the host or the user switched this session to, or
    /// `None` while it runs on its agent definition's.
    #[serde(default)]
    pub model_override: Option<borril_kernel::ModelRef>,
    /// The model and reasoning effort the session's next turn runs on, filled in by the runtime.
    #[serde(default)]
    pub model: Option<borril_kernel::ModelRef>,
}

/// An idle compaction whose deadline has passed, taken from the store by the runtime's sweeper.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DueIdleCompaction {
    pub instance_id: InstanceId,
    pub cache_expires_at_ms: u64,
    pub port_id: String,
    pub use_fallback: bool,
}

/// Whether a schedule fires once or repeats at a fixed interval.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleKind {
    Once,
    Every,
}

impl ScheduleKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Once => "once",
            Self::Every => "every",
        }
    }
}

/// Who created a schedule: the host application, or the agent itself through a tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleCreator {
    Host,
    Agent,
}

impl ScheduleCreator {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Host => "host",
            Self::Agent => "agent",
        }
    }
}

/// A durable schedule that delivers a message to an instance's mailbox at a set time or interval.
///
/// `next_fire_at_ms` is `None` once a one-off schedule has fired or any schedule is cancelled.
/// Each firing is dispatched with the idempotency key `sched:<schedule_id>:<fire_count>`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Schedule {
    pub schedule_id: String,
    pub instance_id: String,
    pub kind: ScheduleKind,
    pub next_fire_at_ms: Option<u64>,
    pub interval_ms: Option<u64>,
    pub port_id: String,
    pub message: Value,
    pub created_by: ScheduleCreator,
    pub fire_count: u64,
    pub last_dispatch_id: Option<String>,
    pub cancelled_at_ms: Option<u64>,
    pub created_at_ms: u64,
}

impl Schedule {
    /// Returns whether the schedule can still fire.
    pub fn is_active(&self) -> bool {
        self.cancelled_at_ms.is_none() && self.next_fire_at_ms.is_some()
    }
}

/// A schedule firing recorded by the store and owed to the instance's mailbox.
#[derive(Clone, Debug, PartialEq)]
pub struct DueSchedule {
    pub schedule_id: String,
    pub instance_id: InstanceId,
    pub port_id: String,
    pub message: Value,
    pub dispatch_id: String,
    pub fire_count: u64,
}

/// Where a durable subagent stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentStatus {
    /// A run is in progress, or was when the process stopped.
    Running,
    /// The subagent is suspended on an approval or other interaction.
    Waiting,
    /// The subagent was stopped before it finished. Its history is kept and it can be resumed.
    Stopped,
    /// The last run finished with an answer, which is kept as the result.
    Completed,
    /// The last run ended in an error other than a stop.
    Failed,
}

impl SubagentStatus {
    /// Returns the status as stored and sent over the wire.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Waiting => "waiting",
            Self::Stopped => "stopped",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }

    /// Parses a stored status, or returns `None` for an unknown value.
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "running" => Self::Running,
            "waiting" => Self::Waiting,
            "stopped" => Self::Stopped,
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            _ => return None,
        })
    }

    /// Returns the status a run that ended with `outcome` leaves the subagent in.
    ///
    /// A cancelled run counts as stopped, not failed, because its work is kept.
    pub fn from_outcome(outcome: &TurnOutcome) -> Self {
        match outcome {
            TurnOutcome::Completed { .. } | TurnOutcome::BudgetExhausted { .. } => Self::Completed,
            TurnOutcome::Suspended { .. } => Self::Waiting,
            TurnOutcome::Failed {
                code: FailureCode::Cancelled | FailureCode::RecoveryRequired,
                ..
            } => Self::Stopped,
            TurnOutcome::Failed { .. } | TurnOutcome::GateFailed { .. } => Self::Failed,
        }
    }

    /// Returns whether the subagent has a final result that a reattaching parent reuses.
    pub fn is_settled(self) -> bool {
        matches!(self, Self::Completed | Self::Failed)
    }
}

/// The durable link between a parent instance and a subagent it spawned, with the task and result.
///
/// The subagent itself is an instance whose ID is `(template_id, subagent_id)`. The record is
/// written before the subagent first runs, so a parent that spawns again with the same
/// subagent ID reattaches instead of starting over.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SubagentRecord {
    /// Stable ID, also the key of the subagent's instance.
    pub subagent_id: String,
    /// Template the subagent runs.
    pub template_id: String,
    /// Canonical ID of the instance that spawned it.
    pub parent_id: String,
    /// Canonical ID of the top-level instance of the tree.
    pub root_id: String,
    /// Parent turn that spawned it.
    pub parent_turn_id: String,
    /// Parent tool call that spawned it, when it was spawned by a tool call.
    pub parent_call_id: Option<String>,
    /// Nesting depth: 1 for a child of a top-level instance.
    pub depth: u8,
    /// Port the task is delivered to.
    pub port_id: String,
    /// The task as the parent gave it.
    pub task: Value,
    /// Whether the subagent started from a copy of the parent's conversation.
    pub warm_fork: bool,
    /// Tools the subagent is narrowed to, or `None` for its template's full set.
    pub allowed_tools: Option<Vec<String>>,
    /// Model calls allowed per run.
    pub max_steps: u32,
    /// Deepest nesting the subagent's own children may reach.
    pub max_depth: u8,
    /// Prompt cache key its model requests use.
    pub prompt_cache_key: String,
    /// Last frame sequence number copied from the parent at spawn, or 0.
    pub seed_seq: u64,
    /// Where the subagent stands.
    pub status: SubagentStatus,
    /// Outcome of the last run, including the answer of a completed one.
    pub outcome: Option<TurnOutcome>,
    /// Runs started so far.
    pub runs: u32,
    /// When the subagent was spawned, in milliseconds since the Unix epoch.
    pub created_at_ms: u64,
    /// When the record last changed, in milliseconds since the Unix epoch.
    pub updated_at_ms: u64,
}

impl SubagentRecord {
    /// Returns the ID of the subagent's own instance.
    pub fn instance_id(&self) -> InstanceId {
        InstanceId::new(self.template_id.clone(), self.subagent_id.clone())
    }
}

/// The state a new subagent instance starts from, written together with its [`SubagentRecord`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SubagentSeed {
    pub frame_entries: Vec<FrameEntry>,
    pub checkpoint_seq: u64,
    pub compaction_summary: Option<String>,
    pub host_truth_baseline: Value,
    pub core_profile: CoreProfile,
    pub core_profile_baseline: Option<CoreProfile>,
    pub thinking_floor_seq: u64,
}

/// What [`BorrilStore::delete_instance`] removed for an instance and the subagents it ran.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceDeletion {
    /// Canonical ID of the deleted instance, `template_id:key`.
    pub instance_id: String,
    /// Whether the store held anything for the instance before the deletion.
    pub existed: bool,
    /// Conversation history entries removed.
    pub history_entries: u64,
    /// Mailbox messages removed, whether queued, running or done.
    pub messages: u64,
    /// Durable host events removed.
    pub events: u64,
    /// Vault memories removed, together with their search index rows.
    pub vault_entries: u64,
    /// Artifacts removed.
    pub artifacts: u64,
    /// Notebook documents removed.
    #[serde(default)]
    pub notebook_documents: u64,
    /// Trace records removed.
    pub traces: u64,
    /// Schedules removed, including proactive ones.
    pub schedules: u64,
    /// Canonical IDs of the subagent instances removed with it, at any depth.
    pub subagents: Vec<String>,
}

/// The stored state of an instance, as part of an [`InstanceExport`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExportedInstanceState {
    pub lifecycle: String,
    pub core_profile: CoreProfile,
    pub compaction_summary: Option<String>,
    pub host_truth: Value,
    pub suspended: Option<Value>,
    pub timezone: Option<String>,
    /// The permission mode set for the session, or `None` when it uses its agent's.
    #[serde(default)]
    pub permission_mode: Option<PermissionMode>,
    /// The model chosen for the session, or `None` when it uses its agent's.
    #[serde(default)]
    pub model_override: Option<ModelRef>,
    pub last_active_at_ms: u64,
    pub last_message_at_ms: Option<u64>,
    pub updated_at_ms: u64,
}

/// A mailbox message, as part of an [`InstanceExport`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExportedMessage {
    pub status: String,
    pub attempts: u32,
    pub envelope: Envelope,
    pub created_at_ms: u64,
}

/// A subagent an exported instance spawned, as part of an [`InstanceExport`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExportedSubagent {
    /// The subagent's record, with its task and last outcome.
    pub record: SubagentRecord,
    /// Everything stored for the subagent's own instance, including its own subagents.
    pub export: InstanceExport,
}

/// Everything the store holds for an instance and the subagents it ran, for a user's data request.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InstanceExport {
    pub instance_id: String,
    pub template_id: String,
    pub key: String,
    pub exported_at_ms: u64,
    /// The instance's own state, or `None` when it has never run.
    pub state: Option<ExportedInstanceState>,
    pub history: Vec<FrameEntry>,
    /// Sequence numbers of `history` entries that undo or an edit hid from the conversation,
    /// including the markers that hid them.
    #[serde(default)]
    pub hidden_history_seqs: Vec<u64>,
    pub messages: Vec<ExportedMessage>,
    /// Steers the running turn has accepted and not yet added to `history`, oldest first.
    #[serde(default)]
    pub pending_steers: Vec<SteerMessage>,
    /// Receipts that calls of the running turn left, oldest first.
    #[serde(default)]
    pub tool_receipts: Vec<ToolReceipt>,
    /// Client tokens issued for the session and not yet removed, oldest first, without anything
    /// that opens the session.
    #[serde(default)]
    pub client_tokens: Vec<ClientGrant>,
    pub events: Vec<DurableEventRecord>,
    pub vault: Vec<VaultEntry>,
    /// Notebook documents with their content, in path order.
    #[serde(default)]
    pub notebook: Vec<NotebookDoc>,
    /// All schedules, including cancelled, finished and proactive ones.
    pub schedules: Vec<Schedule>,
    pub artifacts: Vec<ArtifactRecord>,
    pub traces: Vec<TraceRecord>,
    /// Subagents the instance spawned, each with its own data.
    pub subagents: Vec<ExportedSubagent>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct InstanceListQuery {
    pub template_id: Option<String>,
    pub lifecycle: Option<String>,
    pub limit: usize,
    pub offset: usize,
    /// Only the instance with this exact key, under any template the other filters allow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Only instances whose session key the scope admits: a subagent's is its root's key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<KeyScope>,
}

/// The keys a scoped connection may reach.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyScope {
    /// Exactly these keys.
    Keys(Vec<String>),
    /// Every key that starts with this prefix.
    KeyPrefix(String),
}

impl KeyScope {
    /// Returns whether the scope admits `key`.
    pub fn admits(&self, key: &str) -> bool {
        match self {
            Self::Keys(keys) => keys.iter().any(|k| k == key),
            Self::KeyPrefix(prefix) => key.starts_with(prefix.as_str()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnqueueResult {
    pub row_id: i64,
    pub turn_id: String,
    pub queued_position: usize,
    pub deduplicated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuedMailboxItem {
    pub row_id: i64,
    pub envelope: Envelope,
    pub attempts: u32,
    pub max_attempts: u32,
    pub turn_started_at_ms: Option<u64>,
}

#[async_trait]
pub trait BorrilStore: Send + Sync {
    /// Takes the instance's lease and returns what is stored of it, in one step: when any of it
    /// can't be read, the call fails and the lease is not taken.
    async fn claim_and_hydrate(
        &self,
        instance_id: &InstanceId,
        owner_boot_id: &str,
        lease_ms: u64,
        now_ms: u64,
    ) -> Result<HydratedInstance, StoreError>;

    async fn renew_lease_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        new_lease_expires_at_ms: u64,
        now_ms: u64,
    ) -> Result<(), StoreError>;

    async fn enqueue_mailbox(
        &self,
        instance_id: &InstanceId,
        envelope: &Envelope,
        idempotency_key: Option<&str>,
    ) -> Result<EnqueueResult, StoreError>;

    async fn pop_mailbox_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
    ) -> Result<Option<QueuedMailboxItem>, StoreError>;

    async fn set_mailbox_status_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        row_id: i64,
        status: &str,
    ) -> Result<(), StoreError>;

    #[allow(clippy::too_many_arguments)]
    async fn append_frame_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        entries: &[FrameEntry],
        events: &[HostEvent],
        host_truth_baseline: Option<&Value>,
        lease_ms: u64,
        now_ms: u64,
    ) -> Result<(), StoreError>;

    async fn persist_suspension_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        snapshot: &SuspendedSnapshot,
        events: &[HostEvent],
        now_ms: u64,
    ) -> Result<(), StoreError>;

    /// Stores the snapshot of a turn waiting on the permission judge, keeping the lease.
    ///
    /// Unlike [`persist_suspension_fenced`](Self::persist_suspension_fenced) the instance stays
    /// active under the same fence, so the runtime that asked the judge applies its verdict. If
    /// that runtime stops first, the next one to load the instance finds the snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::FenceLost`] when the lease moved on, or another [`StoreError`] when
    /// the store cannot persist the snapshot.
    async fn persist_judge_wait_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        snapshot: &SuspendedSnapshot,
        now_ms: u64,
    ) -> Result<(), StoreError>;

    /// Clears the instance's suspension and stores `events`, such as the answer that cleared
    /// it, as durable events in the same write.
    async fn clear_suspension_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        events: &[HostEvent],
        now_ms: u64,
    ) -> Result<(), StoreError>;

    /// Appends one durable host event to `instance_id`'s event log, fenced by `expected_fence`,
    /// returning its assigned `event_seq`.
    async fn append_durable_event_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        event: &HostEvent,
        now_ms: u64,
    ) -> Result<u64, StoreError>;

    #[allow(clippy::too_many_arguments)]
    async fn commit_turn_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        turn_id: &str,
        outcome: &TurnOutcome,
        cost: &TurnCost,
        core_profile: &CoreProfile,
        core_profile_baseline: Option<&CoreProfile>,
        lease_ms: u64,
        now_ms: u64,
    ) -> Result<(), StoreError>;

    #[allow(clippy::too_many_arguments)]
    async fn advance_checkpoint_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        new_checkpoint_seq: u64,
        summary: &str,
        core_profile_baseline: &CoreProfile,
        host_truth_baseline: &Value,
        thinking_floor_seq: u64,
        now_ms: u64,
    ) -> Result<(), StoreError>;

    async fn release_lease_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        target_lifecycle: &str,
        now_ms: u64,
    ) -> Result<(), StoreError>;

    async fn events_since(
        &self,
        instance_id: &InstanceId,
        after_seq: u64,
        limit: usize,
    ) -> Result<Vec<DurableEventRecord>, StoreError>;

    /// Finds the stored `InteractionAnswered` event that resumed this interaction, however
    /// old it is.
    async fn interaction_answer(
        &self,
        instance_id: &InstanceId,
        interaction_id: &str,
    ) -> Result<Option<DurableEventRecord>, StoreError>;

    /// Finds the turn that waits for an answer to this interaction, or `None` when no turn
    /// does.
    ///
    /// The default takes the turn of the instance's last stored event, which is another one
    /// when something was recorded while the turn waited. A store that keeps the suspension
    /// should read the turn from there, and one that wraps another store should pass the call on.
    ///
    /// # Errors
    ///
    /// Returns a [`StoreError`] when the store cannot be read.
    async fn suspended_turn_id(
        &self,
        instance_id: &InstanceId,
        interaction_id: &str,
    ) -> Result<Option<String>, StoreError> {
        let Some(info) = self.inspect_instance(instance_id).await? else {
            return Ok(None);
        };
        if info
            .suspended_interaction
            .is_none_or(|waiting| waiting.interaction_id != interaction_id)
        {
            return Ok(None);
        }
        let last = self
            .events_since(instance_id, info.latest_event_seq.saturating_sub(1), 4)
            .await?
            .pop();
        Ok(last.map(|event| event.turn_id))
    }

    /// Releases the leases of at most `limit` active instances that another boot left: those
    /// that expired by `now_ms`, or, when `exclusive` says no other process can use the
    /// store, any of them. Returns the instances it released, so fewer than `limit` means
    /// none is left.
    ///
    /// A claimed turn whose stored tool calls can't be read ends as `RecoveryRequired`
    /// instead of failing the page.
    async fn reap_orphaned_leases(
        &self,
        current_boot_id: &str,
        now_ms: u64,
        exclusive: bool,
        limit: usize,
    ) -> Result<Vec<String>, StoreError>;

    /// Lists a page of the active instances whose lease `boot_id` holds and whose lease expired
    /// by `now_ms` or that have a queued message, ordered by ID, each with its fence.
    ///
    /// The runtime releases the ones it runs nothing under, such as the lease of a claim whose
    /// caller went away.
    async fn list_own_leases_page(
        &self,
        boot_id: &str,
        now_ms: u64,
        limit: usize,
        after_instance: Option<&InstanceId>,
    ) -> Result<Vec<(InstanceId, u64)>, StoreError>;

    async fn checkpoint_wal(&self) -> Result<(), StoreError>;

    /// Stores a memory, replacing the entry with the same id in the same namespace.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidId`] when another namespace holds the id, and another
    /// [`StoreError`] when the store cannot be written.
    async fn vault_insert(&self, entry: &VaultEntry) -> Result<(), StoreError>;

    async fn vault_recall(
        &self,
        namespace: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<VaultEntry>, StoreError>;

    async fn vault_record_citation(&self, entry_id: &str, now_ms: u64) -> Result<(), StoreError>;

    async fn store_artifact(&self, artifact: &ArtifactRecord) -> Result<(), StoreError>;

    async fn load_artifact(&self, artifact_id: &str) -> Result<Option<ArtifactRecord>, StoreError>;

    async fn list_artifacts(
        &self,
        instance_id: &InstanceId,
        turn_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ArtifactSummary>, StoreError>;

    async fn append_trace(&self, trace: &TraceRecord) -> Result<(), StoreError>;

    async fn query_traces(&self, query: &TraceQuery) -> Result<Vec<TraceRecord>, StoreError>;

    async fn metrics_summary(&self, query: &MetricsQuery) -> Result<MetricsSummary, StoreError>;

    async fn inspect_instance(
        &self,
        instance_id: &InstanceId,
    ) -> Result<Option<InstanceInspection>, StoreError>;

    async fn list_instances(
        &self,
        query: &InstanceListQuery,
    ) -> Result<Vec<InstanceInspection>, StoreError>;

    async fn list_frame_entries(
        &self,
        instance_id: &InstanceId,
        after_seq: u64,
        limit: usize,
    ) -> Result<Vec<FrameEntry>, StoreError>;

    /// Counts the messages queued or claimed for an instance that have not finished.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot be read.
    async fn pending_mailbox_count(&self, instance_id: &InstanceId) -> Result<u64, StoreError>;

    /// Removes the queued message that would start `turn_id`, returning whether one was
    /// queued. A message already claimed by a running turn is left alone.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot be written.
    async fn remove_queued_turn(
        &self,
        instance_id: &InstanceId,
        turn_id: &str,
    ) -> Result<bool, StoreError>;

    /// Records an undo, redo or edit in one transaction: the marker entries, the host event,
    /// the restored last-message time and, for an edit, the queued replacement message.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::MailboxBusy`] when any message is queued or running,
    /// [`StoreError::FenceLost`] when another owner holds the instance, and [`StoreError`]
    /// when the store cannot be written.
    #[allow(clippy::too_many_arguments)]
    async fn apply_head_move_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        entries: &[FrameEntry],
        event: &HostEvent,
        last_message_at_ms: Option<u64>,
        dispatch: Option<&Envelope>,
        lease_ms: u64,
        now_ms: u64,
    ) -> Result<(), StoreError>;

    async fn fork_instance(
        &self,
        source: &InstanceId,
        target: &InstanceId,
        allow_idle_active: bool,
        now_ms: u64,
    ) -> Result<(), StoreError>;

    /// Releases the lease of an actor that stopped mid-turn, leaving its claimed messages for
    /// recovery as a crash leaves them.
    ///
    /// `counts_attempt` is false for a clean stop, such as a deploy, which must not bring a
    /// message closer to being dead-lettered as poison.
    async fn release_lease_on_crash_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        now_ms: u64,
        counts_attempt: bool,
    ) -> Result<(), StoreError>;

    /// Lists instances after `after_instance`, in ID order, that have queued messages and no
    /// owner. A row whose instance ID is malformed is left out.
    async fn list_recovery_queue_page(
        &self,
        limit: usize,
        after_instance: Option<&InstanceId>,
    ) -> Result<Vec<InstanceId>, StoreError>;

    async fn cancel_suspended_instance(
        &self,
        instance_id: &InstanceId,
        detail: &str,
        now_ms: u64,
    ) -> Result<bool, StoreError>;

    /// Persists a steer accepted for the running turn `turn_id` and returns its sequence
    /// number, which is positive and grows within the instance. The steer stays pending until
    /// a frame entry whose `metadata.steer_seq` names it is written: writing that entry, by any
    /// frame write, removes the pending steer in the same transaction.
    async fn insert_pending_steer_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        turn_id: &str,
        steer: &SteerMessage,
    ) -> Result<u64, StoreError>;

    /// Lists the instance's pending steers by turn, oldest first, each with its `seq`.
    async fn load_pending_steers(
        &self,
        instance_id: &InstanceId,
    ) -> Result<Vec<(String, SteerMessage)>, StoreError>;

    /// Stores what a running tool call recorded about its effect, replacing an earlier
    /// receipt of the same call. The write that stores the call's result removes it.
    ///
    /// The commit of a turn's end keeps the receipts of its calls that have no result, and
    /// removes every other receipt of the instance.
    ///
    /// Recovery counts a call with a receipt as settled, so it doesn't end the turn.
    async fn put_tool_receipt_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        receipt: &ToolReceipt,
    ) -> Result<(), StoreError>;

    /// Lists the instance's receipts, oldest first, each with whether its turn has ended.
    async fn load_tool_receipts(
        &self,
        instance_id: &InstanceId,
    ) -> Result<Vec<(ToolReceipt, bool)>, StoreError>;

    /// Stores or clears the permission mode a session runs in, overriding its template default.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot persist the mode.
    async fn set_instance_permission_mode(
        &self,
        instance_id: &InstanceId,
        mode: Option<PermissionMode>,
        now_ms: u64,
    ) -> Result<(), StoreError>;

    /// Stores the model and reasoning effort a session was switched to, or `None` to run on its
    /// agent definition's.
    ///
    /// With `expected_fence` the write is fenced by the instance's lease. Without it, the row is
    /// created when missing, as for a session that has not run yet.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::FenceLost`] when the lease moved on, or another [`StoreError`] when
    /// the store cannot persist the choice.
    async fn set_instance_model(
        &self,
        instance_id: &InstanceId,
        expected_fence: Option<u64>,
        model: Option<&borril_kernel::ModelRef>,
        now_ms: u64,
    ) -> Result<(), StoreError>;

    /// Prunes the rows `policy` names, and client tokens past their expiry.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot be written.
    async fn gc(&self, policy: &RetentionPolicy) -> Result<GcStats, StoreError>;

    /// Stores a client token, and returns `false` without storing it when its session is being
    /// deleted. Removes some of the tokens that had expired when this one was created.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot be written.
    async fn insert_client_token(&self, token: &StoredClientToken) -> Result<bool, StoreError>;

    /// Returns the client token with this ID, expired or not, or `None` when there is none.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot be read.
    async fn client_token(&self, token_id: &str) -> Result<Option<StoredClientToken>, StoreError>;

    /// Returns those of `token_ids` that are stored and expire after `now_ms`, in any order.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot be read.
    async fn live_client_tokens(
        &self,
        token_ids: &[String],
        now_ms: u64,
    ) -> Result<Vec<String>, StoreError>;

    /// Lists the session's client tokens that expire after `now_ms`, oldest first.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot be read.
    async fn list_client_tokens(
        &self,
        instance_id: &InstanceId,
        now_ms: u64,
    ) -> Result<Vec<ClientGrant>, StoreError>;

    /// Removes the session's client tokens that expire after `now_ms`, or the one with
    /// `token_id` if it is among them, and returns how many it removed.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot be written.
    async fn revoke_client_tokens(
        &self,
        instance_id: &InstanceId,
        token_id: Option<&str>,
        now_ms: u64,
    ) -> Result<u64, StoreError>;

    #[allow(clippy::too_many_arguments)]
    async fn arm_idle_compaction_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        due_at_ms: u64,
        cache_expires_at_ms: u64,
        port_id: &str,
        use_fallback: bool,
        now_ms: u64,
    ) -> Result<(), StoreError>;

    async fn clear_idle_compaction(&self, instance_id: &InstanceId) -> Result<(), StoreError>;

    async fn take_due_idle_compactions(
        &self,
        now_ms: u64,
        limit: usize,
    ) -> Result<Vec<DueIdleCompaction>, StoreError>;

    async fn create_schedule(
        &self,
        schedule: &Schedule,
        expected_fence: Option<u64>,
        max_active: Option<usize>,
    ) -> Result<(), StoreError>;

    async fn list_schedules(&self, instance_id: &InstanceId) -> Result<Vec<Schedule>, StoreError>;

    async fn cancel_schedule(
        &self,
        instance_id: &InstanceId,
        schedule_id: &str,
        expected_fence: Option<u64>,
        now_ms: u64,
    ) -> Result<bool, StoreError>;

    async fn take_due_schedules(
        &self,
        now_ms: u64,
        limit: usize,
    ) -> Result<Vec<DueSchedule>, StoreError>;

    async fn ack_schedule_dispatch(
        &self,
        schedule_id: &str,
        dispatch_id: &str,
    ) -> Result<(), StoreError>;

    /// Stores or clears the IANA time zone an instance renders message stamps in.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot persist the zone.
    async fn set_instance_timezone(
        &self,
        instance_id: &InstanceId,
        timezone: Option<&str>,
        now_ms: u64,
    ) -> Result<(), StoreError>;

    /// Returns the position of the newest durable event across all instances, or 0 when there
    /// are none.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot be read.
    async fn durable_event_cursor(&self) -> Result<u64, StoreError>;

    /// Returns the identity of the durable event log. Positions from
    /// [`durable_event_cursor`](Self::durable_event_cursor) and
    /// [`proactive_events_after`](Self::proactive_events_after) only compare within one
    /// identity: a new store has a new one.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot be read.
    async fn event_log_id(&self) -> Result<String, StoreError>;

    /// Gives the durable event log a new identity and returns it, for when positions handed
    /// out earlier no longer belong to it, such as after the store was restored from a backup.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot be written.
    async fn renew_event_log_id(&self) -> Result<String, StoreError>;

    /// Lists durable events of wakes after `after_cursor`, oldest first: the end or suspension
    /// of proactive and scheduled turns, and failed proactive checks, for one template or all
    /// of them.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot be read.
    async fn proactive_events_after(
        &self,
        template_id: Option<&str>,
        after_cursor: u64,
        limit: usize,
    ) -> Result<Vec<ProactiveEventRecord>, StoreError>;

    /// Returns the time zone stored for an instance, or `None` when it follows its template.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot be read.
    async fn instance_timezone(
        &self,
        instance_id: &InstanceId,
    ) -> Result<Option<String>, StoreError>;

    async fn arm_schedule(&self, schedule: &Schedule) -> Result<(), StoreError>;

    async fn get_schedule(&self, schedule_id: &str) -> Result<Option<Schedule>, StoreError>;

    async fn record_schedule_use(
        &self,
        schedule_id: &str,
        period: i64,
        limit: u32,
    ) -> Result<bool, StoreError>;

    /// Removes everything stored for an instance and the subagents it ran, in one transaction.
    ///
    /// Idempotent: deleting an instance with nothing stored returns a deletion with `existed`
    /// set to `false`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::AlreadyLeased`] while another owner than `owner_boot_id` holds a
    /// live lease on the instance, and [`StoreError`] when the store cannot be written.
    async fn delete_instance(
        &self,
        instance_id: &InstanceId,
        owner_boot_id: &str,
        now_ms: u64,
    ) -> Result<InstanceDeletion, StoreError>;

    /// Returns everything stored for an instance and the subagents it ran, or `None` when
    /// nothing is stored.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot be read.
    async fn export_instance(
        &self,
        instance_id: &InstanceId,
        now_ms: u64,
    ) -> Result<Option<InstanceExport>, StoreError>;

    /// Returns whether a message with this idempotency key was already enqueued for the
    /// instance, so a retry is answered with the existing turn.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot be read.
    async fn has_idempotency_key(
        &self,
        instance_id: &InstanceId,
        idempotency_key: &str,
    ) -> Result<bool, StoreError>;

    /// Returns what the user `key` spent on model calls since `since_ms`, in every agent and
    /// every subagent below them, summed into one-minute buckets, oldest first.
    ///
    /// The spend is recorded when a trace with a cost is appended, under the key of the
    /// instance's root session, and stays counted after its traces, subagents or sessions are
    /// deleted, until [`forget_spend`](Self::forget_spend) removes it.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot be read.
    async fn spend_since(&self, key: &str, since_ms: u64) -> Result<Vec<SpendBucket>, StoreError>;

    /// Returns the host's daily spend cap for the user `key`, or `None` when it set none.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot be read.
    async fn daily_spend_cap(&self, key: &str) -> Result<Option<Limit<u64>>, StoreError>;

    /// Stores the host's daily spend cap for the user `key`, or removes it with `None`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot be written.
    async fn set_daily_spend_cap(
        &self,
        key: &str,
        cap: Option<Limit<u64>>,
        now_ms: u64,
    ) -> Result<(), StoreError>;

    /// Removes the spend recorded for the user `key`, so the daily spend cap counts from zero.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot be written.
    async fn forget_spend(&self, key: &str) -> Result<(), StoreError>;

    /// Lists the instances with anything stored under `key`, in any template.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot be read.
    async fn instances_with_key(&self, key: &str) -> Result<Vec<InstanceId>, StoreError>;

    /// Lists the instances of `template_id` that the store holds data for, ordered by ID.
    ///
    /// Subagent instances are left out
    /// when their root session has an `instances` row of this template, since
    /// [`subagent_tree`](Self::subagent_tree) lists them under that root; any other
    /// subagent instance with the prefix is listed.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot be read.
    async fn instances_with_template(
        &self,
        template_id: &str,
    ) -> Result<Vec<InstanceId>, StoreError>;

    /// Lists the subagent instances below an instance at any depth, parents before children.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot be read.
    async fn subagent_tree(&self, instance_id: &InstanceId) -> Result<Vec<InstanceId>, StoreError>;

    /// Marks an instance and the subagents below it as being deleted, and returns the subagents.
    ///
    /// The marked instances can't be claimed, forked or given subagents, and their turns can't
    /// write artifacts, traces or memories, until [`delete_instance`](Self::delete_instance)
    /// removes them. The mark is durable and leased to `owner_boot_id` for `lease_ms`. Once
    /// that lease expires without the deletion finishing,
    /// [`pending_deletions`](Self::pending_deletions) lists the instance so it can be finished.
    /// With `take_over`, leases held by other boots are treated as dead and taken over, which is
    /// only sound while no other process uses the store.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::AlreadyLeased`] while another owner than `owner_boot_id` holds a
    /// live lease on one of them, a deletion lease included, unless `take_over` is set, and
    /// [`StoreError`] when the store cannot be written.
    async fn begin_deletion(
        &self,
        instance_id: &InstanceId,
        owner_boot_id: &str,
        lease_ms: u64,
        now_ms: u64,
        take_over: bool,
    ) -> Result<Vec<InstanceId>, StoreError>;

    /// Lists instances marked by [`begin_deletion`](Self::begin_deletion) whose deletion hasn't
    /// finished and whose deletion lease expired at `now_ms`.
    ///
    /// With `take_over`, deletions leased by boots other than `owner_boot_id` are listed even
    /// while their lease is live, because they are known to be dead.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot be read.
    async fn pending_deletions(
        &self,
        owner_boot_id: &str,
        now_ms: u64,
        take_over: bool,
    ) -> Result<Vec<InstanceId>, StoreError>;

    /// Stores an artifact written during a turn, unless the turn is gone or being deleted.
    ///
    /// Returns whether it was stored. A tool task cut off by a deletion can't write after it.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot be written.
    async fn store_turn_artifact(&self, artifact: &ArtifactRecord) -> Result<bool, StoreError>;

    /// Appends a trace of a turn, unless the turn is gone or being deleted.
    ///
    /// Returns whether it was stored.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot be written.
    async fn append_turn_trace(&self, trace: &TraceRecord) -> Result<bool, StoreError>;

    /// Appends a trace that belongs to an instance but to none of its turns, such as a
    /// proactive check, unless the instance is gone or being deleted.
    ///
    /// Returns whether it was stored.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot be written.
    async fn append_instance_trace(&self, trace: &TraceRecord) -> Result<bool, StoreError>;

    /// Stores a memory learned in the entry's source turn of `instance_id`, unless that turn
    /// is gone or being deleted.
    ///
    /// Returns whether it was stored.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot be written.
    async fn vault_insert_for_turn(
        &self,
        instance_id: &InstanceId,
        entry: &VaultEntry,
    ) -> Result<bool, StoreError>;

    /// Returns whether the store holds the instance or a queued message for it.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot be read.
    async fn instance_exists(&self, instance_id: &InstanceId) -> Result<bool, StoreError>;

    async fn rearm_failed_schedule(
        &self,
        schedule_id: &str,
        dispatch_id: &str,
        next_fire_at_ms: u64,
        max_fire_count: u64,
    ) -> Result<bool, StoreError>;

    /// Puts back a one-off schedule's pending firing `dispatch_id` that delivered nothing, to
    /// fire again at `next_fire_at_ms` as the same firing, without counting it.
    ///
    /// Returns `false`, changing nothing, unless the schedule is an active one-off whose
    /// pending firing is `dispatch_id`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot be written.
    async fn defer_schedule_firing(
        &self,
        schedule_id: &str,
        dispatch_id: &str,
        next_fire_at_ms: u64,
    ) -> Result<bool, StoreError>;

    /// Moves an active schedule's next firing earlier, to `next_fire_at_ms`; a repeating
    /// schedule then keeps its interval from there.
    ///
    /// Returns `false`, changing nothing, when the schedule is cancelled, will not fire again,
    /// or already fires at or before `next_fire_at_ms`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot be written.
    async fn bring_schedule_forward(
        &self,
        schedule_id: &str,
        next_fire_at_ms: u64,
    ) -> Result<bool, StoreError>;

    /// Records a new subagent and creates its instance from `seed`, or returns the existing record.
    ///
    /// Returns the stored record and whether this call created it. Creation writes the
    /// instance, its starting frame and the record in one transaction.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot write, when the parent instance does not
    /// exist (so a spawn cannot outlive the parent's deletion), or when the subagent ID belongs
    /// to another parent or names an instance that is not a subagent.
    async fn create_subagent(
        &self,
        record: &SubagentRecord,
        seed: &SubagentSeed,
    ) -> Result<(SubagentRecord, bool), StoreError>;

    /// Returns the subagent with this ID, if any.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot be read.
    async fn subagent(&self, subagent_id: &str) -> Result<Option<SubagentRecord>, StoreError>;

    /// Lists the subagents an instance spawned, oldest first.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot be read.
    async fn list_subagents(
        &self,
        parent_id: &InstanceId,
    ) -> Result<Vec<SubagentRecord>, StoreError>;

    /// Marks a subagent as running and returns the number of the run that starts.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the subagent does not exist or the store cannot write.
    async fn begin_subagent_run(&self, subagent_id: &str, now_ms: u64) -> Result<u32, StoreError>;

    /// Deletes a subagent, its descendants and all of their instance data.
    ///
    /// Returns the IDs of the deleted subagents, or an empty list if none had this ID.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::AlreadyLeased`] when one of them holds a live lease, and
    /// [`StoreError`] when the store cannot write.
    async fn discard_subagent(
        &self,
        subagent_id: &str,
        now_ms: u64,
    ) -> Result<Vec<String>, StoreError>;

    /// Reads one notebook document for `instance_id`, or `None` when absent.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot be read.
    async fn notebook_get(
        &self,
        instance_id: &InstanceId,
        path: &str,
    ) -> Result<Option<NotebookDoc>, StoreError>;

    /// Creates or replaces a notebook document for its instance, preserving `created_at_ms`
    /// when updating an existing path.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InstanceNotFound`] when the instance is being deleted, or when the
    /// model writes to an instance that doesn't exist. A host may write before the first turn.
    /// Returns another [`StoreError`] when the store cannot write.
    async fn notebook_put(&self, doc: &NotebookDoc) -> Result<(), StoreError>;

    /// Atomically creates or updates a notebook document only when its current revision matches
    /// `expected_rev`.
    ///
    /// - `None` writes unconditionally (identical to [`notebook_put`](Self::notebook_put)).
    /// - `Some("")` succeeds only if the path does not yet exist (create-only).
    /// - `Some(rev)` succeeds only if the path currently exists with revision `rev`.
    ///
    /// Returns `Ok(true)` when the write was applied, or `Ok(false)` on a revision conflict.
    ///
    /// # Errors
    ///
    /// Refuses the same writes as [`notebook_put`](Self::notebook_put), and returns
    /// [`StoreError`] when the store cannot write.
    async fn notebook_put_if_rev(
        &self,
        doc: &NotebookDoc,
        expected_rev: Option<&str>,
    ) -> Result<bool, StoreError>;

    /// Deletes one notebook document for `instance_id`, returning whether a row was removed.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot write.
    async fn notebook_delete(
        &self,
        instance_id: &InstanceId,
        path: &str,
    ) -> Result<bool, StoreError>;

    /// Deletes one notebook document only while its revision is `expected_rev`, returning whether
    /// a row was removed. The comparison and the deletion are one atomic step.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot write.
    async fn notebook_delete_if_rev(
        &self,
        instance_id: &InstanceId,
        path: &str,
        expected_rev: &str,
    ) -> Result<bool, StoreError>;

    /// Lists notebook document metadata for `instance_id` in path order, optionally filtered
    /// by a directory or path `prefix`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot be read.
    async fn notebook_list(
        &self,
        instance_id: &InstanceId,
        prefix: Option<&str>,
    ) -> Result<Vec<NotebookEntry>, StoreError>;

    /// Returns every pinned notebook document for `instance_id` in path order.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot be read.
    async fn notebook_pinned(
        &self,
        instance_id: &InstanceId,
    ) -> Result<Vec<NotebookDoc>, StoreError>;

    /// Returns the total document count and byte size of `instance_id`'s notebook.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot be read.
    async fn notebook_usage(&self, instance_id: &InstanceId) -> Result<NotebookUsage, StoreError>;
}
