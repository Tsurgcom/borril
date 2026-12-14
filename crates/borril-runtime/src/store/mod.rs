pub mod sqlite;

use async_trait::async_trait;
use borril_kernel::{
    CoreProfile, Envelope, FrameEntry, HostEvent, InstanceId, PendingInteraction,
    SuspendedSnapshot, TokenUsage, TurnOutcome,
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
    IdempotencyConflict { instance_id: String },
    #[error("instance '{instance_id}' already has {limit} active schedules")]
    ScheduleLimit { instance_id: String, limit: usize },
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqliteOptions {
    pub synchronous: SqliteSynchronous,
    pub busy_timeout_ms: u32,
}

impl Default for SqliteOptions {
    fn default() -> Self {
        Self {
            synchronous: SqliteSynchronous::Full,
            busy_timeout_ms: 5_000,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionPolicy {
    pub older_than_ms: Option<u64>,
    pub instance_id: Option<String>,
    pub prune_artifacts: bool,
    pub prune_traces: bool,
    pub prune_durable_events: bool,
    pub prune_done_mailbox: bool,
    pub prune_compacted_frames: bool,
    #[serde(default)]
    pub prune_finished_schedules: bool,
}

impl RetentionPolicy {
    pub fn all_older_than(older_than_ms: u64) -> Self {
        Self {
            older_than_ms: Some(older_than_ms),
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
}

pub const DEFAULT_MAILBOX_MAX_ATTEMPTS: u32 = 5;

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
    #[serde(default)]
    pub last_active_at_ms: Option<u64>,
    pub suspended: Option<SuspendedSnapshot>,
    pub frame_entries: Vec<FrameEntry>,
    #[serde(default)]
    pub tainted: bool,
    #[serde(default)]
    pub timezone: Option<String>,
    #[serde(default)]
    pub last_message_at_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DurableEventRecord {
    pub instance_id: String,
    pub event_seq: u64,
    pub turn_id: String,
    pub event: HostEvent,
    pub created_at_ms: u64,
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
    pub tainted: bool,
    pub usage: TokenUsage,
    pub started_at_ms: u64,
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
    pub frame_entry_count: u64,
    pub suspended_interaction: Option<PendingInteraction>,
    pub active_turn: Option<LiveTurnStatus>,
    pub active_subagents: usize,
    pub usage_summary: MetricsSummary,
    #[serde(default)]
    pub idle_compaction_due_at_ms: Option<u64>,
    #[serde(default)]
    pub idle_compaction_cache_expires_at_ms: Option<u64>,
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
    /// Trace records removed.
    pub traces: u64,
    /// Schedules removed, including proactive ones.
    pub schedules: u64,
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
    pub messages: Vec<ExportedMessage>,
    pub events: Vec<DurableEventRecord>,
    pub vault: Vec<VaultEntry>,
    /// All schedules, including cancelled, finished and proactive ones.
    pub schedules: Vec<Schedule>,
    pub artifacts: Vec<ArtifactRecord>,
    pub traces: Vec<TraceRecord>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct InstanceListQuery {
    pub template_id: Option<String>,
    pub lifecycle: Option<String>,
    pub limit: usize,
    pub offset: usize,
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
}

#[async_trait]
pub trait BorrilStore: Send + Sync {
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

    async fn clear_suspension_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        now_ms: u64,
    ) -> Result<(), StoreError>;

    #[allow(clippy::too_many_arguments)]
    async fn commit_turn_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        turn_id: &str,
        outcome: &TurnOutcome,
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

    async fn reap_orphaned_leases(
        &self,
        current_boot_id: &str,
        now_ms: u64,
    ) -> Result<Vec<String>, StoreError>;

    async fn checkpoint_wal(&self) -> Result<(), StoreError>;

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

    async fn fork_instance(
        &self,
        source: &InstanceId,
        target: &InstanceId,
        allow_idle_active: bool,
        now_ms: u64,
    ) -> Result<(), StoreError>;

    async fn release_lease_on_crash_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        self.release_lease_fenced(instance_id, expected_fence, "hibernated", now_ms)
            .await
    }

    async fn list_recovery_queue_page(
        &self,
        _limit: usize,
        _after_instance: Option<&InstanceId>,
    ) -> Result<Vec<InstanceId>, StoreError> {
        Ok(Vec::new())
    }

    async fn cancel_suspended_instance(
        &self,
        _instance_id: &InstanceId,
        _detail: &str,
        _now_ms: u64,
    ) -> Result<bool, StoreError> {
        Ok(false)
    }

    async fn set_instance_tainted_fenced(
        &self,
        _instance_id: &InstanceId,
        _expected_fence: u64,
        _tainted: bool,
        _now_ms: u64,
    ) -> Result<(), StoreError> {
        Ok(())
    }

    async fn gc(&self, _policy: &RetentionPolicy) -> Result<GcStats, StoreError> {
        Ok(GcStats::default())
    }

    #[allow(clippy::too_many_arguments)]
    async fn arm_idle_compaction_fenced(
        &self,
        _instance_id: &InstanceId,
        _expected_fence: u64,
        _due_at_ms: u64,
        _cache_expires_at_ms: u64,
        _port_id: &str,
        _use_fallback: bool,
        _now_ms: u64,
    ) -> Result<(), StoreError> {
        Ok(())
    }

    async fn clear_idle_compaction(&self, _instance_id: &InstanceId) -> Result<(), StoreError> {
        Ok(())
    }

    async fn take_due_idle_compactions(
        &self,
        _now_ms: u64,
        _limit: usize,
    ) -> Result<Vec<DueIdleCompaction>, StoreError> {
        Ok(Vec::new())
    }

    async fn create_schedule(
        &self,
        _schedule: &Schedule,
        _expected_fence: Option<u64>,
        _max_active: Option<usize>,
    ) -> Result<(), StoreError> {
        Err(StoreError::Db(
            "this store does not support schedules".into(),
        ))
    }

    async fn list_schedules(&self, _instance_id: &InstanceId) -> Result<Vec<Schedule>, StoreError> {
        Ok(Vec::new())
    }

    async fn cancel_schedule(
        &self,
        _instance_id: &InstanceId,
        _schedule_id: &str,
        _expected_fence: Option<u64>,
        _now_ms: u64,
    ) -> Result<bool, StoreError> {
        Ok(false)
    }

    async fn take_due_schedules(
        &self,
        _now_ms: u64,
        _limit: usize,
    ) -> Result<Vec<DueSchedule>, StoreError> {
        Ok(Vec::new())
    }

    async fn ack_schedule_dispatch(
        &self,
        _schedule_id: &str,
        _dispatch_id: &str,
    ) -> Result<(), StoreError> {
        Ok(())
    }

    /// Stores or clears the IANA time zone an instance renders message stamps in.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot persist the zone.
    async fn set_instance_timezone(
        &self,
        _instance_id: &InstanceId,
        _timezone: Option<&str>,
        _now_ms: u64,
    ) -> Result<(), StoreError> {
        Err(StoreError::Db(
            "this store does not support instance time zones".into(),
        ))
    }

    /// Returns the time zone stored for an instance, or `None` when it follows its template.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot be read.
    async fn instance_timezone(
        &self,
        _instance_id: &InstanceId,
    ) -> Result<Option<String>, StoreError> {
        Ok(None)
    }

    async fn arm_schedule(&self, _schedule: &Schedule) -> Result<(), StoreError> {
        Err(StoreError::Db(
            "this store does not support schedules".into(),
        ))
    }

    async fn get_schedule(&self, _schedule_id: &str) -> Result<Option<Schedule>, StoreError> {
        Ok(None)
    }

    async fn record_schedule_use(
        &self,
        _schedule_id: &str,
        _period: i64,
        _limit: u32,
    ) -> Result<bool, StoreError> {
        Ok(false)
    }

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
        _instance_id: &InstanceId,
        _owner_boot_id: &str,
        _now_ms: u64,
    ) -> Result<InstanceDeletion, StoreError> {
        Err(StoreError::Db(
            "this store does not support deleting instances".into(),
        ))
    }

    /// Returns everything stored for an instance and the subagents it ran, or `None` when
    /// nothing is stored.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot be read.
    async fn export_instance(
        &self,
        _instance_id: &InstanceId,
        _now_ms: u64,
    ) -> Result<Option<InstanceExport>, StoreError> {
        Err(StoreError::Db(
            "this store does not support exporting instances".into(),
        ))
    }

    /// Lists the instances with anything stored under `key`, in any template.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot be read.
    async fn instances_with_key(&self, _key: &str) -> Result<Vec<InstanceId>, StoreError> {
        Ok(Vec::new())
    }

    /// Returns whether the store holds the instance or a queued message for it.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot be read.
    async fn instance_exists(&self, _instance_id: &InstanceId) -> Result<bool, StoreError> {
        Ok(true)
    }

    async fn rearm_failed_schedule(
        &self,
        _schedule_id: &str,
        _dispatch_id: &str,
        _next_fire_at_ms: u64,
        _max_fire_count: u64,
    ) -> Result<bool, StoreError> {
        Ok(false)
    }
}
