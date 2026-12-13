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
    pub dirty_tokens: u32,
    pub dirty_turns: u32,
    #[serde(default)]
    pub tainted: bool,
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
    pub dirty_tokens: u32,
    pub dirty_turns: u32,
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
        owner_pid: u32,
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

    async fn list_instances_with_queued_mail(
        &self,
        _now_ms: u64,
        _limit: usize,
    ) -> Result<Vec<InstanceId>, StoreError> {
        Ok(Vec::new())
    }

    async fn list_recovery_queue_page(
        &self,
        now_ms: u64,
        limit: usize,
        after_instance: Option<&InstanceId>,
    ) -> Result<Vec<InstanceId>, StoreError> {
        if after_instance.is_some() {
            return Ok(Vec::new());
        }
        self.list_instances_with_queued_mail(now_ms, limit).await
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
}
