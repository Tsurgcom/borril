use crate::actor::{
    ActorCommand, ActorControlCommand, ActorHandles, AgentEventSubscription, EventBus,
    EventSubscription, IDLE_COMPACTION_MISSED_MARGIN_MS, ResidentEntry, TurnEventSubscription,
    build_instance_state, fresh_turn_tree_budget, now_epoch_ms, run_instance_actor,
};
use crate::blocked::{Blocked, RecoveryReport, Sweep};
use crate::builder::RuntimeBuilder;
use crate::builtins::{
    ASK_USER_TOOL, LOAD_SKILL_TOOL, PROPOSE_PLAN_TOOL, READ_ARTIFACT_TOOL, RECALL_VAULT_TOOL,
    SPAWN_SUBAGENT_TOOL, WEB_SEARCH_TOOL,
};
use crate::compaction::CompactionReport;
use crate::context::ActorContext;
use crate::events::{AgentEvent, ToolProgress};
use crate::held_lease::{HeldLease, HeldLeases};
use crate::hooks::{HookHandler, HookSlot};
use crate::permissions::TemplatePermissions;
use crate::plugin::{LoadedPlugin, Plugin, PluginInfo, expand_plugins, load_plugin};
use crate::policy::{PinnedTools, ToolPolicies, pin_tools, tool_policies};
use crate::proactive::ProactiveEvent;
use crate::session::Session;
use crate::store::{
    ArtifactRecord, ArtifactSummary, BorrilStore, DurableEventRecord, GcStats, InstanceInspection,
    InstanceListQuery, MetricsQuery, MetricsSummary, RetentionPolicy, StoreError, TraceQuery,
    TraceRecord, VaultEntry,
};
use crate::subagent::{ActiveSubagentEntry, ProxiedInteractionMap, WarmForkSnapshot};
use crate::telemetry::TelemetryExporter;
use crate::time::CacheClock;
use crate::tools::{
    BorrilCallToolHandler, BorrilLoadSkillHandler, BorrilReadArtifactHandler,
    BorrilSpawnSubagentHandler, BorrilToolSearchHandler, BorrilVaultRecallHandler,
    DEFAULT_HOOK_TIMEOUT, DEFAULT_MAX_TOOL_ERROR_BYTES, DEFAULT_TOOL_TIMEOUT, OutputHygiene,
    ScopedToolRegistry, ToolHandler, VerifierGateHandler,
};
use crate::typed_tool::{Permission, Tool, ToolRegistrationMeta, TypedToolAdapter};
use borril_kernel::{
    CALL_TOOL_NAME, CancelReason, CancelScope, ContentPart, Envelope, FailureCode, FrameEntry,
    HostEvent, InstanceId, ModelRef, PermissionMode, PermissionRule, Recovery, ResumeDecision,
    SEARCH_TOOLS_NAME, SenderRef, SteerMessage, TemplateSpec, TokenUsage, ToolSpec, TurnCost,
    TurnOutcome,
};
use borril_providers::{
    ModelCatalog, ModelPricing, ModelProvider, PricingEntry, PricingRegistry, ProviderCapabilities,
};
use futures::stream::{self, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::sync::{
    Mutex, Notify, OwnedMutexGuard, OwnedRwLockReadGuard, RwLock, Semaphore, broadcast, mpsc,
    oneshot, watch,
};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

#[derive(Clone, Debug)]
pub struct RuntimeConfig {
    pub lease_ms: u64,
    pub speculative_execution: bool,
    pub scrub_tags: Vec<String>,
    pub tool_timeout: Duration,
    pub max_tool_timeout: Duration,
    pub hook_timeout: Duration,
    pub hitl_proxy_timeout: Duration,
    pub limits: crate::profile::EffectiveLimits,
    pub max_tool_error_bytes: usize,
    pub idle_compaction_sweep_interval: Duration,
    pub schedule_sweep_interval: Duration,
    pub max_agent_schedules: usize,
    pub min_agent_schedule_delay: Duration,
    pub exclusive_store: bool,
    pub allow_all_confirmed: bool,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            lease_ms: 60_000,
            speculative_execution: false,
            scrub_tags: Vec::new(),
            tool_timeout: DEFAULT_TOOL_TIMEOUT,
            max_tool_timeout: crate::tools::DEFAULT_MAX_TOOL_TIMEOUT,
            hook_timeout: DEFAULT_HOOK_TIMEOUT,
            hitl_proxy_timeout: Duration::from_secs(300),
            limits: crate::profile::EffectiveLimits::default(),
            max_tool_error_bytes: DEFAULT_MAX_TOOL_ERROR_BYTES,
            idle_compaction_sweep_interval: Duration::from_secs(5),
            schedule_sweep_interval: Duration::from_secs(1),
            max_agent_schedules: crate::schedules::DEFAULT_MAX_AGENT_SCHEDULES,
            min_agent_schedule_delay: crate::schedules::DEFAULT_MIN_AGENT_SCHEDULE_DELAY,
            exclusive_store: false,
            allow_all_confirmed: false,
        }
    }
}

const CANCEL_REPLY_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) const RESERVED_TOOL_NAMES: &[&str] = &[
    LOAD_SKILL_TOOL,
    crate::skills::RESOURCE_TOOL_NAME,
    SEARCH_TOOLS_NAME,
    CALL_TOOL_NAME,
    SPAWN_SUBAGENT_TOOL,
    READ_ARTIFACT_TOOL,
    RECALL_VAULT_TOOL,
    crate::schedules::SCHEDULE_WAKEUP_TOOL,
    crate::schedules::LIST_SCHEDULES_TOOL,
    crate::schedules::CANCEL_SCHEDULE_TOOL,
    crate::subagent::LIST_SUBAGENTS_TOOL,
    crate::subagent::RESUME_SUBAGENT_TOOL,
    crate::subagent::DISCARD_SUBAGENT_TOOL,
];

pub(crate) struct TemplateEntry {
    pub(crate) spec: Arc<TemplateSpec>,
    pub(crate) builtins: HashMap<String, Arc<dyn ToolHandler>>,
    pub(crate) plugin_tool_meta: std::collections::BTreeMap<String, crate::plugin::PluginToolMeta>,
    pub(crate) plugin_hooks: Option<Arc<dyn HookHandler>>,
    pub(crate) checkpoints: Option<Arc<dyn crate::FileCheckpoints>>,
    pub(crate) session_context: Vec<crate::prompts::SessionContextSource>,
    pub(crate) judge_guidance: Vec<String>,
    pub(crate) secret_sources: Vec<crate::prompts::SecretSource>,
    pub(crate) notebook: Option<crate::NotebookConfig>,
    plugins: Vec<Arc<LoadedPlugin>>,
    pub(crate) commands: crate::commands::CommandRegistry,
    pub(crate) generation: u64,
}

#[derive(Default)]
pub(crate) struct GlobalTools {
    pub(crate) handlers: HashMap<String, Arc<dyn ToolHandler>>,
    pub(crate) meta: HashMap<String, ToolRegistrationMeta>,
}

impl TemplateEntry {
    pub(crate) async fn resolve_handlers(
        &self,
        globals: &RwLock<GlobalTools>,
    ) -> ScopedToolRegistry {
        self.handlers_from(&*globals.read().await)
    }

    pub(crate) fn handlers_from(&self, globals: &GlobalTools) -> ScopedToolRegistry {
        ScopedToolRegistry::resolve_permitted(&self.spec, &globals.handlers, &self.builtins)
    }
}

#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("template '{0}' is not registered")]
    UnknownTemplate(String),
    #[error("provider '{0}' is not registered")]
    UnknownProvider(String),
    /// The provider is known but was not registered, because its API key or base URL is
    /// missing.
    #[error("provider '{provider}' is not set up: {remedy}")]
    ProviderNotSetUp {
        /// The provider's ID.
        provider: String,
        /// What to do about it, such as `set OPENAI_API_KEY`.
        remedy: String,
    },
    #[error("{0}")]
    Validation(String),
    #[error("template '{parent}' does not allow spawning subagent '{child}'")]
    SubagentNotAllowed { parent: String, child: String },
    #[error("subagent depth {depth} exceeds allowed max_subagent_depth {max_depth}")]
    SubagentDepthExceeded { depth: u8, max_depth: u8 },
    #[error("runtime is draining and not accepting new work")]
    Draining,
    #[error("instance '{instance_id}' is not suspended on interaction '{interaction_id}'")]
    InvalidResume {
        instance_id: String,
        interaction_id: String,
        /// The interaction the instance is suspended on instead, if any.
        pending_interaction_id: Option<String>,
    },
    /// Another answer already resumed the interaction; it carries the winning answer.
    #[error("interaction '{}' was already answered", .0.interaction_id)]
    AlreadyAnswered(Box<AnswerRecord>),
    #[error("instance '{0}' is being deleted")]
    Deleting(String),
    #[error("instance '{0}' has nothing stored")]
    NotFound(String),
    #[error("deleting agent '{agent}' stopped after {} instances: {source}", deleted.len())]
    AgentDeletionIncomplete {
        agent: String,
        deleted: Vec<crate::store::InstanceDeletion>,
        #[source]
        source: Box<RuntimeError>,
    },
    #[error("plugin '{plugin}' could not remove the data of instance '{instance_id}': {message}")]
    PluginCleanup {
        plugin: String,
        instance_id: String,
        message: String,
    },
    #[error("store error: {0}")]
    Store(#[from] StoreError),
    /// The user has reached their daily spend cap, so no new turn starts for them until
    /// enough of the last 24 hours' spend leaves the window.
    #[error("{}", crate::spend::daily_limit_message(key, *spent_microdollars, *cap_microdollars, *resets_in_ms))]
    DailySpendLimitReached {
        /// The user, an instance key.
        key: String,
        /// Spent in the last 24 hours, in micro-dollars.
        spent_microdollars: u64,
        /// The user's daily cap, in micro-dollars.
        cap_microdollars: u64,
        /// Milliseconds until a new turn can start.
        resets_in_ms: u64,
    },
    /// File checkpoints could not be listed or restored.
    #[error(transparent)]
    Checkpoint(#[from] crate::CheckpointError),
    /// Files can't be restored while a turn of the instance runs or waits for an answer.
    #[error("files can't be restored while instance '{0}' has a turn running or waiting")]
    RestoreWhileBusy(String),
    /// Undo, redo or an edit was refused, for example because a turn is running.
    #[error("{0}")]
    HeadMoveRefused(borril_kernel::HeadMoveRefusal),
    /// A turn run with [`Session::run`](crate::Session::run) failed or did not pass its output
    /// gate. The result holds the outcome, usage and any text the model wrote.
    #[error("{}", turn_failure(.0))]
    TurnFailed(Box<crate::session::TurnResult>),
    /// The command waits for a person to confirm it; nothing was done. Show the dialog and
    /// repeat the command with the answer.
    #[error("confirmation required: {}", .0.dialog.title)]
    ConfirmationRequired(Box<crate::models::ConfirmationRequired>),
}

fn turn_failure(result: &crate::session::TurnResult) -> String {
    match &result.outcome {
        TurnOutcome::Failed { code, detail, .. } => {
            format!("turn '{}' failed ({code:?}): {detail}", result.turn_id)
        }
        TurnOutcome::GateFailed { diagnostics, .. } => format!(
            "turn '{}' did not pass its output gate: {diagnostics}",
            result.turn_id
        ),
        other => format!("turn '{}' ended as {other:?}", result.turn_id),
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProviderSummary {
    pub id: String,
    pub capabilities: ProviderCapabilities,
}

/// The result of [`BorrilRuntime::edit`]: what the edit hid, and the turn that runs the
/// edited message.
pub struct EditHandle {
    /// The turns the edit hid and the side effects they had, which stay in place.
    pub undone: borril_kernel::HeadMoveReport,
    /// The turn that runs the edited message. Its events stream like a dispatched turn's.
    pub dispatch: DispatchHandle,
}

pub struct DispatchHandle {
    pub turn_id: String,
    pub queued_position: usize,
    pub deduplicated: bool,
    pub events: EventSubscription,
}

impl DispatchHandle {
    pub fn into_turn_events(self) -> TurnEventSubscription {
        self.events.for_turn(self.turn_id)
    }
}

pub struct ResumeHandle {
    pub turn_id: String,
    pub events: EventSubscription,
    /// Whether this was a retry with the winning answer's idempotency key, which changed
    /// nothing.
    pub replayed: bool,
}

/// The answer that resumed an interaction: who gave it and what it decided.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnswerRecord {
    pub interaction_id: String,
    pub turn_id: String,
    pub approved: bool,
    pub decision: ResumeDecision,
    pub by: Option<String>,
    pub principal: Option<String>,
    pub idempotency_key: Option<String>,
}

fn value_contains_nul(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::String(s) => s.contains('\0'),
        serde_json::Value::Array(items) => items.iter().any(value_contains_nul),
        serde_json::Value::Object(map) => map
            .iter()
            .any(|(k, v)| k.contains('\0') || value_contains_nul(v)),
        _ => false,
    }
}

/// Accepts a stored message whose session could not be loaded now: recovery delivers it, so
/// reporting the failure as a refusal would make the sender send it twice.
fn stored_but_not_woken(
    instance_id: &InstanceId,
    turn_id: &str,
    error: RuntimeError,
) -> Result<(), RuntimeError> {
    if matches!(error, RuntimeError::Deleting(_)) {
        return Err(error);
    }
    tracing::warn!(
        instance_id = %instance_id.canonical(),
        turn_id,
        %error,
        "a stored message waits for recovery, because its session could not be loaded"
    );
    Ok(())
}

pub(crate) fn validate_answer(
    interaction_id: &str,
    decision: &ResumeDecision,
    answerer: &borril_kernel::Answerer,
) -> Result<(), RuntimeError> {
    if serde_json::to_value((interaction_id, decision, answerer))
        .is_ok_and(|v| value_contains_nul(&v))
    {
        return Err(RuntimeError::Validation(
            "the answer contains a NUL character".into(),
        ));
    }
    Ok(())
}

pub(crate) fn validate_plan_exit_mode(mode: Option<PermissionMode>) -> Result<(), RuntimeError> {
    if mode == Some(PermissionMode::Plan) {
        return Err(RuntimeError::Validation(
            "approving a plan leaves plan mode; choose another mode".into(),
        ));
    }
    Ok(())
}

enum Answered {
    Proxied {
        turn_id: String,
    },
    Suspended {
        turn_id: String,
        session_grant: Option<String>,
    },
    Replayed {
        turn_id: String,
    },
}

impl ResumeHandle {
    pub fn into_turn_events(self) -> TurnEventSubscription {
        self.events.for_turn(self.turn_id)
    }
}

pub(crate) struct RuntimeInner {
    pub(crate) store: Arc<dyn BorrilStore>,
    pub(crate) boot_id: String,
    config: Arc<StdMutex<RuntimeConfig>>,
    pub(crate) hygiene: Arc<OutputHygiene>,
    pub(crate) parked_notices: StdMutex<HashMap<String, Vec<borril_kernel::HostNotice>>>,
    pub(crate) parked_notebook_diffs: StdMutex<HashMap<String, Vec<borril_kernel::NotebookDiff>>>,
    pub(crate) pricing: Arc<PricingRegistry>,
    pub(crate) telemetry: TelemetryExporter,
    pub(crate) hooks: Arc<RwLock<Option<Arc<dyn HookHandler>>>>,
    shutting_down: AtomicBool,
    pub(crate) tasks: TaskTracker,
    recovery_cancel: CancellationToken,
    pub(crate) cache_clock: CacheClock,
    recovery_notify: Arc<Notify>,
    templates_changed: Notify,
    pub(crate) client_tokens_revoked: watch::Sender<()>,
    recovery_pass: Mutex<()>,
    pub(crate) recovery_report: StdMutex<RecoveryReport>,
    pub(crate) providers: RwLock<HashMap<String, Arc<dyn ModelProvider>>>,
    provider_remedies: StdMutex<HashMap<String, String>>,
    pub(crate) search_backend: RwLock<Option<Arc<dyn crate::search::SearchBackend>>>,
    pub(crate) tools: Arc<RwLock<GlobalTools>>,
    pub(crate) gates: RwLock<HashMap<String, Arc<dyn VerifierGateHandler>>>,
    pub(crate) templates: RwLock<HashMap<String, Arc<TemplateEntry>>>,
    pub(crate) plugins: RwLock<HashMap<String, Arc<LoadedPlugin>>>,
    pub(crate) residents: Arc<RwLock<HashMap<String, ResidentEntry>>>,
    pub(crate) buses: crate::watch::InstanceBuses,
    answers: StdMutex<HashMap<String, AnswerRecord>>,
    instance_locks: RwLock<HashMap<String, std::sync::Weak<Mutex<()>>>>,
    pub(crate) active_subagents: Arc<StdMutex<HashMap<String, ActiveSubagentEntry>>>,
    pub(crate) proxied_interactions: ProxiedInteractionMap,
    pub(crate) session_approved_tools: Arc<StdMutex<HashMap<String, HashMap<String, String>>>>,
    pub(crate) template_permissions: StdMutex<HashMap<String, TemplatePermissions>>,
    pub(crate) template_notebooks: StdMutex<HashMap<String, crate::NotebookConfig>>,
    pub(crate) notebook_write_tools: StdMutex<HashMap<String, &'static str>>,
    pub(crate) conversation_rules: StdMutex<HashMap<String, Vec<PermissionRule>>>,
    pub(crate) config_rules: StdMutex<Vec<PermissionRule>>,
    pub(crate) secret_flow: StdMutex<HashMap<String, BTreeMap<String, String>>>,
    pub(crate) host_secrets: StdMutex<BTreeMap<String, String>>,
    pub(crate) subagent_semaphores: Arc<StdMutex<HashMap<String, Arc<Semaphore>>>>,
    pub(crate) proactive_events: broadcast::Sender<ProactiveEvent>,
    pub(crate) proactive_in_flight: StdMutex<HashSet<String>>,
    pub(crate) registry_generation: Arc<AtomicU64>,
    template_generations: AtomicU64,
    pub(crate) deleting: StdMutex<HashMap<String, usize>>,
    pub(crate) deleting_agents: StdMutex<HashMap<String, usize>>,
    pub(crate) boot_event_cursor: StdMutex<Option<u64>>,
    pub(crate) abandoned_leases: crate::actor::AbandonedLeases,
    held_leases: HeldLeases,
}

impl RuntimeInner {
    pub(crate) async fn forget_instance_state(&self, instance_id: &InstanceId) {
        let key = instance_id.canonical();
        self.parked_notices
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
        self.parked_notebook_diffs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
        self.answers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
        self.secret_flow
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
        self.session_approved_tools
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
        self.conversation_rules
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
        self.subagent_semaphores
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
        self.proxied_interactions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(instance, _), _| instance != &key);
        self.buses.prune(&key);
        self.prune_instance_lock(instance_id).await;
    }

    fn answer_of(&self, instance: &InstanceId, interaction_id: &str) -> Option<AnswerRecord> {
        self.answers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&instance.canonical())
            .filter(|answered| answered.interaction_id == interaction_id)
            .cloned()
    }

    fn claim_answer(
        &self,
        instance: &InstanceId,
        record: AnswerRecord,
    ) -> Result<(), Box<AnswerRecord>> {
        let mut answers = self.answers.lock().unwrap_or_else(|e| e.into_inner());
        let key = instance.canonical();
        if let Some(answered) = answers
            .get(&key)
            .filter(|answered| answered.interaction_id == record.interaction_id)
        {
            return Err(Box::new(answered.clone()));
        }
        answers.insert(key, record);
        Ok(())
    }

    pub(crate) fn release_answer(&self, instance: &InstanceId, interaction_id: &str) {
        let mut answers = self.answers.lock().unwrap_or_else(|e| e.into_inner());
        let key = instance.canonical();
        if answers
            .get(&key)
            .is_some_and(|answered| answered.interaction_id == interaction_id)
        {
            answers.remove(&key);
        }
    }

    /// Sends an answer that a leaving resident did not read to the next one, or forgets it so
    /// that it can be given again.
    pub(crate) fn redeliver_answer(
        self: &Arc<Self>,
        instance_id: &InstanceId,
        interaction_id: String,
        decision: ResumeDecision,
        answerer: borril_kernel::Answerer,
    ) {
        let rt = self.clone();
        let instance_id = instance_id.clone();
        self.tasks.spawn(async move {
            let sent = rt
                .send_command_with_retry(&instance_id, |guard| ActorCommand::Resume {
                    interaction_id: interaction_id.clone(),
                    decision: decision.clone(),
                    answerer: answerer.clone(),
                    _residency_guard: guard,
                })
                .await;
            if let Err(error) = sent {
                tracing::warn!(
                    instance_id = %instance_id.canonical(),
                    %error,
                    "an answer did not reach its turn; it can be given again"
                );
                rt.release_answer(&instance_id, &interaction_id);
            }
        });
    }

    async fn release_abandoned_lease(&self, instance_id: &InstanceId) {
        if let Some((id, fence)) = self.abandoned_leases.take(instance_id) {
            self.abandoned_leases
                .give_back_crashed(&self.store, &id, fence)
                .await;
        }
    }

    fn announce_answer(
        &self,
        instance: &InstanceId,
        turn_id: &str,
        interaction_id: &str,
        approved: bool,
        answers: Option<Vec<borril_kernel::DialogAnswer>>,
        answerer: &borril_kernel::Answerer,
    ) {
        self.buses.emit_agent_event(
            instance,
            AgentEvent::InteractionAnswered {
                turn_id: turn_id.to_string(),
                interaction_id: interaction_id.to_string(),
                approved,
                answers,
                by: answerer.by.clone(),
                principal: answerer.principal.clone(),
            },
        );
    }

    pub(crate) fn park_notices(
        &self,
        instance: &InstanceId,
        notices: impl IntoIterator<Item = borril_kernel::HostNotice>,
    ) {
        let notices: Vec<_> = notices.into_iter().collect();
        if notices.is_empty() {
            return;
        }
        self.parked_notices
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(instance.canonical())
            .or_default()
            .extend(notices);
    }

    pub(crate) fn take_parked_notices(
        &self,
        instance: &InstanceId,
    ) -> Vec<borril_kernel::HostNotice> {
        self.parked_notices
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&instance.canonical())
            .unwrap_or_default()
    }

    pub(crate) fn park_notebook_diffs(
        &self,
        instance: &InstanceId,
        diffs: impl IntoIterator<Item = borril_kernel::NotebookDiff>,
    ) {
        let diffs: Vec<_> = diffs.into_iter().collect();
        if diffs.is_empty() {
            return;
        }
        self.parked_notebook_diffs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(instance.canonical())
            .or_default()
            .extend(diffs);
    }

    pub(crate) fn take_parked_notebook_diffs(
        &self,
        instance: &InstanceId,
    ) -> Vec<borril_kernel::NotebookDiff> {
        self.parked_notebook_diffs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&instance.canonical())
            .unwrap_or_default()
    }

    pub(crate) fn config_snapshot(&self) -> RuntimeConfig {
        self.config
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) async fn emit_live_host_event(&self, instance_id: &InstanceId, event: HostEvent) {
        let residents = self.residents.read().await;
        if let Some(entry) = residents.get(&instance_id.canonical()) {
            entry.events.emit_host(event);
        } else {
            self.buses.emit_host(instance_id, event);
        }
    }

    pub(crate) async fn claim_instance_hydrated(
        &self,
        instance_id: &InstanceId,
        lease_ms: u64,
    ) -> Result<(crate::store::HydratedInstance, HeldLease), StoreError> {
        self.release_abandoned_lease(instance_id).await;
        let held = self.held_leases.hold(instance_id);
        let hydrated = crate::store::shared::retry_store_op(|| {
            self.store
                .claim_and_hydrate(instance_id, &self.boot_id, lease_ms, now_epoch_ms())
        })
        .await?;
        Ok((hydrated, held))
    }

    /// Releases the leases of this runtime that nothing runs under, such as the one of a claim
    /// whose caller went away before it had an answer, and returns their instances.
    async fn release_unheld_leases(&self) -> Result<Vec<InstanceId>, StoreError> {
        const PAGE_SIZE: usize = 256;
        let mut released = Vec::new();
        let mut cursor = None;
        loop {
            let page = self
                .store
                .list_own_leases_page(&self.boot_id, now_epoch_ms(), PAGE_SIZE, cursor.as_ref())
                .await?;
            let last = page.len() < PAGE_SIZE;
            cursor = page.last().map(|(id, _)| id.clone());
            for (id, fence) in page {
                if self.held_leases.contains(&id) {
                    continue;
                }
                tracing::warn!(
                    instance_id = %id.canonical(),
                    "nothing runs under a lease of this runtime; releasing it"
                );
                self.abandoned_leases
                    .give_back_crashed(&self.store, &id, fence)
                    .await;
                released.push(id);
            }
            if last {
                return Ok(released);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn prepare_claimed_instance(
        &self,
        instance_id: &InstanceId,
        secrets_from: &InstanceId,
        hydrated: crate::store::HydratedInstance,
        template: Arc<TemplateSpec>,
        provider: Arc<dyn ModelProvider>,
        tree_budget: Arc<borril_kernel::ExecutionTreeBudget>,
        is_child_subagent: bool,
    ) -> (
        borril_kernel::InstanceState,
        Arc<TemplateSpec>,
        Arc<dyn ModelProvider>,
    ) {
        self.reseed_secrets(instance_id, secrets_from).await;
        let (template, provider) = self
            .instance_model(
                &template,
                hydrated.model_override.as_ref(),
                provider,
                instance_id,
            )
            .await;
        let mut state =
            build_instance_state(hydrated, template.clone(), tree_budget, is_child_subagent);
        state.set_model_context_window(Some(
            provider
                .capabilities(&template.model_policy.primary.model)
                .max_context_tokens,
        ));
        if let Some(fallback) = template.model_policy.fallback.as_ref()
            && let Some(fallback_provider) = self.get_provider(&fallback.provider).await
        {
            state.set_fallback_model_context_window(Some(
                fallback_provider
                    .capabilities(&fallback.model)
                    .max_context_tokens,
            ));
        }
        (state, template, provider)
    }

    pub(crate) async fn default_port_for_template(&self, template_id: &str) -> Option<String> {
        let map = self.templates.read().await;
        map.get(template_id)
            .and_then(|entry| entry.spec.ports.first().map(|p| p.id.clone()))
    }

    pub(crate) async fn default_port_for_instance(
        &self,
        instance_id: &InstanceId,
    ) -> Option<String> {
        let resident = self
            .residents
            .read()
            .await
            .get(&instance_id.canonical())
            .map(|e| e.template.clone());
        match resident {
            Some(template) => template.ports.first().map(|p| p.id.clone()),
            None => {
                self.default_port_for_template(&instance_id.template_id)
                    .await
            }
        }
    }

    pub(crate) fn bump_registry_generation(&self) {
        self.registry_generation.fetch_add(1, Ordering::SeqCst);
    }

    pub(crate) async fn pin_tools(&self, entry: &TemplateEntry) -> PinnedTools {
        pin_tools(entry, &*self.tools.read().await)
    }

    async fn newer_entry(&self, base: &Arc<TemplateSpec>) -> Option<Arc<TemplateEntry>> {
        self.templates
            .read()
            .await
            .get(&base.id)
            .filter(|entry| !Arc::ptr_eq(&entry.spec, base))
            .cloned()
    }

    pub(crate) async fn tool_policies_for(
        &self,
        base: &Arc<TemplateSpec>,
        pinned: &PinnedTools,
    ) -> ToolPolicies {
        let current = self.newer_entry(base).await;
        let globals = self.tools.read().await;
        tool_policies(base, pinned, &globals, current.as_deref())
    }

    pub(crate) async fn step_tools(
        &self,
        entry: &TemplateEntry,
        pinned: &PinnedTools,
    ) -> (ScopedToolRegistry, ToolPolicies) {
        let current = self.newer_entry(&entry.spec).await;
        let globals = self.tools.read().await;
        (
            entry.handlers_from(&globals),
            tool_policies(&entry.spec, pinned, &globals, current.as_deref()),
        )
    }

    async fn tool_identity(&self, instance_id: &InstanceId, tool_name: &str) -> Option<String> {
        let resident = self
            .residents
            .read()
            .await
            .get(&instance_id.canonical())
            .map(|e| (e.template.clone(), e.pinned_tools.clone()));
        let (base, pinned) = match resident {
            Some(found) => found,
            None => {
                let entry = self.template_entry(&instance_id.template_id).await.ok()?;
                let pinned = self.pin_tools(&entry).await;
                (entry.spec.clone(), pinned)
            }
        };
        self.tool_policies_for(&base, &pinned)
            .await
            .identities
            .remove(tool_name)
    }

    pub(crate) async fn template_entry(
        &self,
        template_id: &str,
    ) -> Result<Arc<TemplateEntry>, RuntimeError> {
        self.templates
            .read()
            .await
            .get(template_id)
            .cloned()
            .ok_or_else(|| RuntimeError::UnknownTemplate(template_id.to_string()))
    }

    pub(crate) async fn parent_template(
        &self,
        parent_ctx: &ActorContext,
    ) -> Result<Arc<TemplateSpec>, RuntimeError> {
        let template_id = &parent_ctx.instance_id.template_id;
        let subagent = self
            .active_subagents
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&parent_ctx.instance_id.canonical())
            .filter(|e| &e.template.id == template_id)
            .map(|e| e.template.clone());
        if let Some(template) = subagent {
            return Ok(template);
        }
        let resident = self
            .residents
            .read()
            .await
            .get(&parent_ctx.instance_id.canonical())
            .map(|e| e.template.clone());
        match resident {
            Some(template) => Ok(template),
            None => Ok(self.template_entry(template_id).await?.spec.clone()),
        }
    }

    pub(crate) fn session_grants_for(&self, instance_id: &InstanceId) -> HashMap<String, String> {
        self.session_approved_tools
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&instance_id.canonical())
            .cloned()
            .unwrap_or_default()
    }

    pub(crate) async fn approve_tool_for_session(
        &self,
        instance_id: &InstanceId,
        tool_name: String,
    ) {
        let Some(identity) = self.tool_identity(instance_id, &tool_name).await else {
            return;
        };
        let changed = {
            let mut map = self
                .session_approved_tools
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let grants = map.entry(instance_id.canonical()).or_default();
            let changed = grants.get(&tool_name) != Some(&identity);
            grants.insert(tool_name, identity);
            changed
        };
        if changed {
            self.bump_registry_generation();
        }
    }

    pub(crate) fn restore_session_grant(
        &self,
        instance_id: &InstanceId,
        tool_name: String,
        previous: Option<String>,
    ) {
        {
            let mut map = self
                .session_approved_tools
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let grants = map.entry(instance_id.canonical()).or_default();
            match previous {
                Some(identity) => {
                    grants.insert(tool_name, identity);
                }
                None => {
                    grants.remove(&tool_name);
                }
            }
        }
        self.bump_registry_generation();
    }

    pub(crate) fn fanout_semaphore_for(&self, root_instance_id: &InstanceId) -> Arc<Semaphore> {
        let cap = self
            .config_snapshot()
            .limits
            .concurrent_subagents()
            .min(Semaphore::MAX_PERMITS);
        let key = root_instance_id.canonical();
        let mut map = self
            .subagent_semaphores
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.entry(key)
            .or_insert_with(|| Arc::new(Semaphore::new(cap)))
            .clone()
    }

    pub(crate) fn spawn_wake_instance(self: &Arc<Self>, instance_id: InstanceId) {
        if self.is_shutting_down() {
            return;
        }
        let rt = self.clone();
        self.tasks.spawn(async move {
            let _ = rt.wake_instance(&instance_id).await;
        });
    }

    pub(crate) fn wake_instance<'a>(
        self: &'a Arc<Self>,
        instance_id: &'a InstanceId,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), RuntimeError>> + Send + 'a>>
    {
        Box::pin(async move {
            if self.is_shutting_down() {
                return Err(RuntimeError::Draining);
            }
            if self.template_entry(&instance_id.template_id).await.is_err() {
                return Ok(());
            }
            let _ = self
                .send_command_to_existing(instance_id, |guard| ActorCommand::MailboxWake {
                    _residency_guard: guard,
                })
                .await?;
            Ok(())
        })
    }

    pub(crate) fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire)
    }

    pub(crate) async fn get_provider(&self, provider_id: &str) -> Option<Arc<dyn ModelProvider>> {
        self.providers.read().await.get(provider_id).cloned()
    }

    pub(crate) fn provider_remedy(&self, provider_id: &str) -> Option<String> {
        self.provider_remedies
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(provider_id)
            .cloned()
    }

    pub(crate) fn missing_provider(&self, provider_id: &str) -> RuntimeError {
        let provider = provider_id.to_string();
        match self.provider_remedy(provider_id) {
            Some(remedy) => RuntimeError::ProviderNotSetUp { provider, remedy },
            None => RuntimeError::UnknownProvider(provider),
        }
    }

    pub(crate) fn spawn_background_task<F>(&self, fut: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        if self.is_shutting_down() {
            return;
        }
        self.tasks.spawn(fut);
    }

    pub(crate) async fn store_instance_timezone(
        &self,
        instance_id: &InstanceId,
        timezone: Option<&str>,
    ) -> Result<(), RuntimeError> {
        let _inst_lock = self.acquire_instance_lock(instance_id).await;
        self.reject_if_deleting(instance_id)?;
        self.store
            .set_instance_timezone(instance_id, timezone, now_epoch_ms())
            .await?;
        if let Some(entry) = self.residents.read().await.get(&instance_id.canonical()) {
            *entry.timezone.lock().unwrap_or_else(|e| e.into_inner()) =
                timezone.map(str::to_string);
        }
        Ok(())
    }

    pub(crate) async fn store_instance_permission_mode(
        &self,
        instance_id: &InstanceId,
        mode: Option<PermissionMode>,
    ) -> Result<(), RuntimeError> {
        let _inst_lock = self.acquire_instance_lock(instance_id).await;
        self.reject_if_deleting(instance_id)?;
        self.store
            .set_instance_permission_mode(instance_id, mode, now_epoch_ms())
            .await?;
        if let Some(entry) = self.residents.read().await.get(&instance_id.canonical()) {
            *entry
                .permission_mode
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = mode;
        }
        let effective =
            mode.unwrap_or_else(|| self.template_permissions(&instance_id.template_id).mode);
        self.buses.emit_agent_event(
            instance_id,
            AgentEvent::PermissionModeChanged { mode: effective },
        );
        Ok(())
    }

    pub(crate) fn template_permissions(&self, template_id: &str) -> TemplatePermissions {
        self.template_permissions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(template_id)
            .cloned()
            .unwrap_or_default()
    }

    pub(crate) async fn acquire_instance_lock(
        &self,
        instance_id: &InstanceId,
    ) -> OwnedMutexGuard<()> {
        let key = instance_id.canonical();
        let lock = {
            let map = self.instance_locks.read().await;
            map.get(&key).and_then(|w| w.upgrade())
        };
        let lock = match lock {
            Some(l) => l,
            None => {
                let mut map = self.instance_locks.write().await;
                if let Some(existing) = map.get(&key).and_then(|w| w.upgrade()) {
                    existing
                } else {
                    let fresh = Arc::new(Mutex::new(()));
                    map.insert(key, Arc::downgrade(&fresh));
                    fresh
                }
            }
        };
        lock.lock_owned().await
    }

    pub(crate) async fn prune_instance_lock(&self, instance_id: &InstanceId) {
        let key = instance_id.canonical();
        let mut map = self.instance_locks.write().await;
        if let Some(w) = map.get(&key)
            && w.strong_count() == 0
        {
            map.remove(&key);
        }
    }

    pub(crate) fn spawn_tracked_bus_send(
        self: &Arc<Self>,
        from: InstanceId,
        target: InstanceId,
        port_id: String,
        payload: Value,
    ) {
        if self.is_shutting_down() {
            return;
        }
        let rt = self.clone();
        self.tasks.spawn(async move {
            let _ = rt.send_bus_message(&from, &target, port_id, payload).await;
        });
    }

    pub(crate) fn send_bus_message<'a>(
        self: &'a Arc<Self>,
        from: &'a InstanceId,
        target: &'a InstanceId,
        port_id: impl Into<String>,
        payload: Value,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<String, RuntimeError>> + Send + 'a>,
    > {
        let port_id = port_id.into();
        Box::pin(async move {
            if self.is_shutting_down() {
                return Err(RuntimeError::Draining);
            }
            self.template_entry(&target.template_id).await?;
            let turn_id = format!("bus_{}", Uuid::new_v4().simple());
            let env = Envelope {
                turn_id: turn_id.clone(),
                port_id,
                sender: SenderRef::Instance(from.clone()),
                payload,
                attachments: Vec::new(),
                host_truth: None,
                timestamp_ms: now_epoch_ms(),
                preamble: Vec::new(),
                provenance: borril_kernel::Provenance::default(),
            };
            let enq = self.enqueue_admitted(target, env, None, None).await?;
            let is_res = self
                .residents
                .read()
                .await
                .contains_key(&target.canonical());
            if !is_res
                && let Ok(Some(info)) = self.store.inspect_instance(target).await
                && info.lifecycle == "suspended"
            {
                return Ok(enq.turn_id);
            }
            if let Err(error) = self
                .send_command_to_existing(target, |guard| ActorCommand::MailboxWake {
                    _residency_guard: guard,
                })
                .await
            {
                stored_but_not_woken(target, &enq.turn_id, error)?;
            }
            Ok(enq.turn_id)
        })
    }

    pub(crate) fn cancel_children_of(&self, parent_id: &InstanceId) {
        let parent_key = parent_id.canonical();
        let tokens: Vec<tokio_util::sync::CancellationToken> = {
            let guard = self
                .active_subagents
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard
                .values()
                .filter(|entry| {
                    entry.parent_canonical == parent_key || entry.root_canonical == parent_key
                })
                .map(|entry| entry.cancel.clone())
                .collect()
        };
        for tok in tokens {
            tok.cancel();
        }
    }

    pub(crate) async fn template_spec(&self, template_id: &str) -> Option<Arc<TemplateSpec>> {
        self.templates
            .read()
            .await
            .get(template_id)
            .map(|e| e.spec.clone())
    }

    pub(crate) async fn send_command_with_retry<F>(
        self: &Arc<Self>,
        instance_id: &InstanceId,
        make_cmd: F,
    ) -> Result<EventSubscription, RuntimeError>
    where
        F: Fn(OwnedRwLockReadGuard<()>) -> ActorCommand,
    {
        self.send_command_inner(instance_id, false, make_cmd).await
    }

    pub(crate) async fn send_command_to_existing<F>(
        self: &Arc<Self>,
        instance_id: &InstanceId,
        make_cmd: F,
    ) -> Result<EventSubscription, RuntimeError>
    where
        F: Fn(OwnedRwLockReadGuard<()>) -> ActorCommand,
    {
        self.send_command_inner(instance_id, true, make_cmd).await
    }

    pub(crate) async fn send_command_with_agent_events<F>(
        self: &Arc<Self>,
        instance_id: &InstanceId,
        make_cmd: F,
    ) -> Result<(EventSubscription, AgentEventSubscription), RuntimeError>
    where
        F: Fn(OwnedRwLockReadGuard<()>) -> ActorCommand,
    {
        self.send_command_inner_events(instance_id, false, make_cmd)
            .await
    }

    async fn send_command_inner<F>(
        self: &Arc<Self>,
        instance_id: &InstanceId,
        require_existing: bool,
        make_cmd: F,
    ) -> Result<EventSubscription, RuntimeError>
    where
        F: Fn(OwnedRwLockReadGuard<()>) -> ActorCommand,
    {
        self.send_command_inner_events(instance_id, require_existing, make_cmd)
            .await
            .map(|(events, _)| events)
    }

    async fn send_command_inner_events<F>(
        self: &Arc<Self>,
        instance_id: &InstanceId,
        require_existing: bool,
        make_cmd: F,
    ) -> Result<(EventSubscription, AgentEventSubscription), RuntimeError>
    where
        F: Fn(OwnedRwLockReadGuard<()>) -> ActorCommand,
    {
        for attempt in 0..2 {
            let (tx, guard, sub, agent_sub) = self
                .ensure_resident_inner(instance_id, require_existing)
                .await?;
            if tx.send(make_cmd(guard)).await.is_ok() {
                return Ok((sub, agent_sub));
            }
            if attempt == 0 {
                let key = instance_id.canonical();
                let mut map = self.residents.write().await;
                if let Some(entry) = map.get(&key)
                    && entry.tx.is_closed()
                {
                    map.remove(&key);
                }
            }
        }
        Err(RuntimeError::Validation(format!(
            "failed to deliver command to instance '{}'",
            instance_id.canonical()
        )))
    }

    pub(crate) async fn ensure_resident_with_agent_events(
        self: &Arc<Self>,
        instance_id: &InstanceId,
    ) -> Result<
        (
            mpsc::Sender<ActorCommand>,
            OwnedRwLockReadGuard<()>,
            EventSubscription,
            AgentEventSubscription,
        ),
        RuntimeError,
    > {
        self.ensure_resident_inner(instance_id, false).await
    }

    async fn ensure_resident_inner(
        self: &Arc<Self>,
        instance_id: &InstanceId,
        require_existing: bool,
    ) -> Result<
        (
            mpsc::Sender<ActorCommand>,
            OwnedRwLockReadGuard<()>,
            EventSubscription,
            AgentEventSubscription,
        ),
        RuntimeError,
    > {
        if self.is_shutting_down() {
            return Err(RuntimeError::Draining);
        }
        self.reject_if_deleting(instance_id)?;

        let key = instance_id.canonical();

        {
            let map = self.residents.read().await;
            if let Some(entry) = map.get(&key)
                && !entry.tx.is_closed()
                && let Ok(guard) = entry.residency_gate.clone().try_read_owned()
            {
                return Ok((
                    entry.tx.clone(),
                    guard,
                    entry.events.subscribe(),
                    entry.events.subscribe_agent_events(),
                ));
            }
        }

        let _inst_lock = self.acquire_instance_lock(instance_id).await;
        if self.is_shutting_down() {
            return Err(RuntimeError::Draining);
        }
        self.reject_if_deleting(instance_id)?;

        {
            let map = self.residents.read().await;
            if let Some(entry) = map.get(&key)
                && !entry.tx.is_closed()
                && let Ok(guard) = entry.residency_gate.clone().try_read_owned()
            {
                return Ok((
                    entry.tx.clone(),
                    guard,
                    entry.events.subscribe(),
                    entry.events.subscribe_agent_events(),
                ));
            }
        }

        let entry = self.template_entry(&instance_id.template_id).await?;
        if require_existing && !self.store.instance_exists(instance_id).await? {
            return Err(RuntimeError::NotFound(instance_id.canonical()));
        }
        let template = entry.spec.clone();
        let template_for_parent = entry.spec.clone();
        let pinned_tools = self.pin_tools(&entry).await;

        let provider_id = &template.model_policy.primary.provider;
        let provider = self
            .providers
            .read()
            .await
            .get(provider_id)
            .cloned()
            .ok_or_else(|| self.missing_provider(provider_id))?;

        let cfg = self.config_snapshot();
        let (mut hydrated, held_lease) = match self
            .claim_instance_hydrated(instance_id, cfg.lease_ms)
            .await
        {
            Err(StoreError::AlreadyLeased { .. })
                if self
                    .store
                    .inspect_instance(instance_id)
                    .await?
                    .is_some_and(|i| i.lifecycle == "deleting") =>
            {
                return Err(RuntimeError::Deleting(instance_id.canonical()));
            }
            claimed => claimed?,
        };

        let last_model_call = hydrated.last_model_call.clone();
        let unread_receipts = std::mem::take(&mut hydrated.receipts);
        let timezone = Arc::new(StdMutex::new(hydrated.timezone.clone()));
        let permission_mode = Arc::new(StdMutex::new(hydrated.permission_mode));
        let tree_budget = fresh_turn_tree_budget(&template);
        let (state, _, provider) = self
            .prepare_claimed_instance(
                instance_id,
                instance_id,
                hydrated,
                template,
                provider,
                tree_budget,
                false,
            )
            .await;

        let residency_gate = Arc::new(RwLock::new(()));
        let stopped = CancellationToken::new();
        let initial_guard = residency_gate.clone().read_owned().await;
        let (cmd_tx, cmd_rx) = mpsc::channel(64);
        let (ctrl_tx, ctrl_rx) = mpsc::unbounded_channel();
        let events = self.buses.enter_residency(self, instance_id);
        let residency_key = instance_id.canonical();
        let buses_owner = Arc::downgrade(self);
        let arm_proactive = state
            .template
            .time
            .proactive
            .is_some()
            .then(|| state.template.clone());
        let sub = events.subscribe();
        let agent_sub = events.subscribe_agent_events();
        let live_turn = Arc::new(StdMutex::new(None));
        let live_text: crate::actor::LiveTextSlot = Arc::new(StdMutex::new(None));
        let context_usage: crate::actor::ContextUsageSlot = Arc::new(StdMutex::new(None));

        let reload = Arc::new(AtomicBool::new(false));
        let gates_snapshot = Arc::new(self.gates.read().await.clone());
        let handles = ActorHandles {
            store: self.store.clone(),
            provider: StdMutex::new(provider),
            pricing: self.pricing.clone(),
            template: entry.clone(),
            pinned_tools: pinned_tools.clone(),
            registry_generation: self.registry_generation.clone(),
            global_tools: self.tools.clone(),
            gates: gates_snapshot,
            hygiene: self.hygiene.clone(),
            hooks: HookSlot::new(self.hooks.clone(), entry.plugin_hooks.clone()),
            telemetry: self.telemetry.clone(),
            residents: self.residents.clone(),
            events: events.clone(),
            live_turn: live_turn.clone(),
            live_text: live_text.clone(),
            context_usage: context_usage.clone(),
            lease_ms: cfg.lease_ms,
            boot_id: self.boot_id.clone(),
            config: self.config.clone(),
            runtime: Arc::downgrade(self),
            cache_clock: self.cache_clock.clone(),
            reload: reload.clone(),
            timezone: timezone.clone(),
            permission_mode: permission_mode.clone(),
            abandoned_leases: self.abandoned_leases.clone(),
        };

        {
            let mut map = self.residents.write().await;
            map.insert(
                key,
                ResidentEntry {
                    tx: cmd_tx.clone(),
                    ctrl_tx,
                    residency_gate: residency_gate.clone(),
                    events,
                    live_turn,
                    live_text,
                    context_usage,
                    template: template_for_parent,
                    timezone,
                    permission_mode,
                    template_generation: entry.generation,
                    reload,
                    pinned_tools,
                    stopped: stopped.clone(),
                },
            );
        }

        let stopped_on_exit = stopped.drop_guard();
        self.tasks.spawn(async move {
            let _stopped_on_exit = stopped_on_exit;
            let _held_lease = held_lease;
            run_instance_actor(
                state,
                unread_receipts,
                last_model_call,
                handles,
                residency_gate,
                cmd_rx,
                ctrl_rx,
            )
            .await;
            if let Some(runtime) = buses_owner.upgrade() {
                runtime.buses.leave_residency(&residency_key);
            }
        });

        if let Some(template) = arm_proactive {
            self.arm_proactive(instance_id, &template).await;
        }

        Ok((cmd_tx, initial_guard, sub, agent_sub))
    }

    pub(crate) async fn snapshot_parent_for_warm_fork(
        &self,
        parent_id: &InstanceId,
    ) -> Result<WarmForkSnapshot, RuntimeError> {
        let key = parent_id.canonical();
        let (tx, guard) = {
            let map = self.residents.read().await;
            let entry = map.get(&key).ok_or_else(|| {
                RuntimeError::Validation(format!(
                    "WarmFork requires resident parent instance '{key}'"
                ))
            })?;
            let guard = entry.residency_gate.clone().try_read_owned().map_err(|_| {
                RuntimeError::Validation(format!(
                    "WarmFork parent instance '{key}' is currently evicting"
                ))
            })?;
            (entry.tx.clone(), guard)
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        tx.send(ActorCommand::SnapshotForWarmFork {
            reply: reply_tx,
            _residency_guard: guard,
        })
        .await
        .map_err(|_| {
            RuntimeError::Validation(format!("WarmFork parent instance '{key}' mailbox closed"))
        })?;
        reply_rx.await.map_err(|_| {
            RuntimeError::Validation(format!(
                "WarmFork parent instance '{key}' dropped snapshot reply"
            ))
        })
    }
}

#[derive(Clone)]
pub struct BorrilRuntime {
    inner: Arc<RuntimeInner>,
}

impl BorrilRuntime {
    pub fn builder() -> RuntimeBuilder {
        RuntimeBuilder::new()
    }

    pub fn new(store: Arc<dyn BorrilStore>, hygiene: OutputHygiene) -> Self {
        Self::with_telemetry(store, hygiene, TelemetryExporter::disabled())
    }

    pub fn with_telemetry(
        store: Arc<dyn BorrilStore>,
        hygiene: OutputHygiene,
        telemetry: TelemetryExporter,
    ) -> Self {
        Self::construct(
            store,
            hygiene,
            telemetry,
            PricingRegistry::with_builtin_defaults(),
            RuntimeConfig::default(),
            true,
        )
    }

    pub fn with_telemetry_and_catalog(
        store: Arc<dyn BorrilStore>,
        hygiene: OutputHygiene,
        telemetry: TelemetryExporter,
        catalog: ModelCatalog,
    ) -> Self {
        Self::with_telemetry_and_catalog_and_maintenance(store, hygiene, telemetry, catalog, true)
    }

    /// Builds a runtime over `store` and `catalog` that starts recovery, schedule and
    /// idle-compaction sweeps only when `maintenance` is true.
    ///
    /// A read-only or inspection runtime passes `false`, so opening the store runs no work
    /// of its own.
    ///
    /// # Examples
    ///
    /// ```
    /// use borril_providers::ModelCatalog;
    /// use borril_runtime::{BorrilRuntime, OutputHygiene, SqliteStore, TelemetryExporter};
    /// use std::sync::Arc;
    ///
    /// let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    /// let runtime = BorrilRuntime::with_telemetry_and_catalog_and_maintenance(
    ///     store,
    ///     OutputHygiene::default(),
    ///     TelemetryExporter::disabled(),
    ///     ModelCatalog::builtin_shared(),
    ///     false,
    /// );
    /// # drop(runtime);
    /// ```
    pub fn with_telemetry_and_catalog_and_maintenance(
        store: Arc<dyn BorrilStore>,
        hygiene: OutputHygiene,
        telemetry: TelemetryExporter,
        catalog: ModelCatalog,
        maintenance: bool,
    ) -> Self {
        Self::construct(
            store,
            hygiene,
            telemetry,
            PricingRegistry::from_catalog(catalog),
            RuntimeConfig::default(),
            maintenance,
        )
    }

    pub(crate) fn construct(
        store: Arc<dyn BorrilStore>,
        hygiene: OutputHygiene,
        telemetry: TelemetryExporter,
        pricing: PricingRegistry,
        config: RuntimeConfig,
        start_maintenance: bool,
    ) -> Self {
        let mut builtin_tools: HashMap<String, Arc<dyn ToolHandler>> = HashMap::new();
        builtin_tools.insert(
            READ_ARTIFACT_TOOL.into(),
            Arc::new(BorrilReadArtifactHandler::new(store.clone())),
        );
        builtin_tools.insert(
            RECALL_VAULT_TOOL.into(),
            Arc::new(BorrilVaultRecallHandler::new(store.clone())),
        );
        let rt = Self {
            inner: Arc::new_cyclic(|weak| {
                for (name, handler) in crate::schedules::SchedulingToolHandler::all(weak.clone()) {
                    builtin_tools.insert(name.into(), Arc::new(handler));
                }
                for (name, handler) in crate::subagent::SubagentToolHandler::all(weak.clone()) {
                    builtin_tools.insert(name.into(), Arc::new(handler));
                }
                RuntimeInner {
                    store,
                    boot_id: Uuid::new_v4().to_string(),
                    config: Arc::new(StdMutex::new(config)),
                    hygiene: Arc::new(hygiene),
                    parked_notices: StdMutex::new(HashMap::new()),
                    parked_notebook_diffs: StdMutex::new(HashMap::new()),
                    pricing: Arc::new(pricing),
                    telemetry,
                    hooks: Arc::new(RwLock::new(None)),
                    shutting_down: AtomicBool::new(false),
                    tasks: TaskTracker::new(),
                    recovery_cancel: CancellationToken::new(),
                    cache_clock: CacheClock::default(),
                    recovery_notify: Arc::new(Notify::new()),
                    templates_changed: Notify::new(),
                    client_tokens_revoked: watch::Sender::new(()),
                    recovery_pass: Mutex::new(()),
                    recovery_report: StdMutex::default(),
                    providers: RwLock::new(HashMap::new()),
                    provider_remedies: StdMutex::new(HashMap::new()),
                    search_backend: RwLock::new(None),
                    tools: Arc::new(RwLock::new(GlobalTools {
                        handlers: builtin_tools,
                        meta: HashMap::new(),
                    })),
                    gates: RwLock::new(HashMap::new()),
                    templates: RwLock::new(HashMap::new()),
                    plugins: RwLock::new(HashMap::new()),
                    residents: Arc::new(RwLock::new(HashMap::new())),
                    buses: Default::default(),
                    answers: StdMutex::new(HashMap::new()),
                    instance_locks: RwLock::new(HashMap::new()),
                    active_subagents: Arc::new(StdMutex::new(HashMap::new())),
                    proxied_interactions: Arc::new(StdMutex::new(HashMap::new())),
                    session_approved_tools: Arc::new(StdMutex::new(HashMap::new())),
                    template_permissions: StdMutex::new(HashMap::new()),
                    template_notebooks: StdMutex::new(HashMap::new()),
                    notebook_write_tools: StdMutex::new(HashMap::new()),
                    conversation_rules: StdMutex::new(HashMap::new()),
                    config_rules: StdMutex::new(Vec::new()),
                    secret_flow: StdMutex::new(HashMap::new()),
                    host_secrets: StdMutex::new(BTreeMap::new()),
                    subagent_semaphores: Arc::new(StdMutex::new(HashMap::new())),
                    proactive_events: crate::proactive::proactive_channel(),
                    proactive_in_flight: StdMutex::new(HashSet::new()),
                    registry_generation: Arc::new(AtomicU64::new(0)),
                    template_generations: AtomicU64::new(0),
                    deleting: StdMutex::new(HashMap::new()),
                    deleting_agents: StdMutex::new(HashMap::new()),
                    boot_event_cursor: StdMutex::new(None),
                    abandoned_leases: Default::default(),
                    held_leases: Default::default(),
                }
            }),
        };

        if start_maintenance && tokio::runtime::Handle::try_current().is_ok() {
            rt.start_recovery_maintenance();
        }
        rt
    }

    pub(crate) fn start_recovery_maintenance(&self) {
        let weak = Arc::downgrade(&self.inner);
        let notify = self.inner.recovery_notify.clone();
        let cancel = self.inner.recovery_cancel.clone();
        self.inner.spawn_background_task(async move {
            let cadence = Duration::from_secs(1);
            let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + cadence, cadence);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => break,
                    () = notify.notified() => {},
                    _ = tick.tick() => {},
                }
                let Some(inner) = weak.upgrade() else {
                    break;
                };
                let runtime = Self { inner };
                if let Err(error) = runtime.reap_and_wake().await {
                    tracing::warn!(%error, "mailbox recovery sweep failed");
                }
            }
        });
        self.start_idle_compaction_sweeper();
        self.start_schedule_sweeper();
    }

    fn start_schedule_sweeper(&self) {
        let weak = Arc::downgrade(&self.inner);
        let cancel = self.inner.recovery_cancel.clone();
        let cadence = self
            .inner
            .config_snapshot()
            .schedule_sweep_interval
            .max(Duration::from_millis(10));
        self.inner.spawn_background_task(async move {
            let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + cadence, cadence);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => break,
                    _ = tick.tick() => {},
                }
                let Some(inner) = weak.upgrade() else {
                    break;
                };
                let runtime = Self { inner };
                runtime.sweep_schedules_at(now_epoch_ms()).await;
            }
        });
    }

    pub(crate) fn inner(&self) -> &Arc<RuntimeInner> {
        &self.inner
    }

    fn start_idle_compaction_sweeper(&self) {
        let weak = Arc::downgrade(&self.inner);
        let cancel = self.inner.recovery_cancel.clone();
        let cadence = self
            .inner
            .config_snapshot()
            .idle_compaction_sweep_interval
            .max(Duration::from_millis(10));
        self.inner.spawn_background_task(async move {
            let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + cadence, cadence);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => break,
                    _ = tick.tick() => {},
                }
                let Some(inner) = weak.upgrade() else {
                    break;
                };
                let runtime = Self { inner };
                let now_ms = runtime.inner.cache_clock.now_ms();
                runtime.sweep_idle_compactions_at(now_ms).await;
            }
        });
    }

    #[doc(hidden)]
    pub fn advance_cache_clock(&self, by: Duration) {
        self.inner.cache_clock.advance(by.as_millis() as u64);
    }

    #[doc(hidden)]
    pub async fn sweep_idle_compactions_at(&self, now_ms: u64) -> usize {
        const PAGE_SIZE: usize = 64;
        const MAX_CONCURRENT_WAKES: usize = crate::schedules::MAX_CONCURRENT_WAKES;
        if self.inner.is_shutting_down() {
            return 0;
        }
        let due = match self
            .inner
            .store
            .take_due_idle_compactions(now_ms, PAGE_SIZE)
            .await
        {
            Ok(due) => due,
            Err(error) => {
                tracing::warn!(%error, "idle compaction sweep failed");
                return 0;
            }
        };
        let inner = &self.inner;
        stream::iter(due)
            .filter(|compaction| {
                std::future::ready(
                    now_ms.saturating_add(IDLE_COMPACTION_MISSED_MARGIN_MS)
                        < compaction.cache_expires_at_ms,
                )
            })
            .map(|compaction| async move {
                if !inner
                    .may_spend_unasked(&compaction.instance_id, "idle summary")
                    .await
                {
                    return false;
                }
                inner
                    .send_command_to_existing(&compaction.instance_id, |guard| {
                        ActorCommand::IdleCompaction {
                            port_id: compaction.port_id.clone(),
                            use_fallback: compaction.use_fallback,
                            cache_expires_at_ms: compaction.cache_expires_at_ms,
                            _residency_guard: guard,
                        }
                    })
                    .await
                    .is_ok()
            })
            .buffer_unordered(MAX_CONCURRENT_WAKES)
            .filter(|woken| std::future::ready(*woken))
            .count()
            .await
    }

    pub fn session(&self, agent_id: impl Into<String>, key: impl Into<String>) -> Session {
        Session::new(self.clone(), InstanceId::new(agent_id, key))
    }

    pub(crate) fn store(&self) -> &Arc<dyn BorrilStore> {
        &self.inner.store
    }

    pub fn config(&self) -> RuntimeConfig {
        self.inner.config_snapshot()
    }

    pub fn set_scrub_tags(&self, tags: impl IntoIterator<Item = impl Into<String>>) {
        let mut cfg = self.inner.config.lock().unwrap_or_else(|e| e.into_inner());
        cfg.scrub_tags = tags.into_iter().map(Into::into).collect();
    }

    pub fn set_tool_timeout(&self, timeout: Duration) {
        let mut cfg = self.inner.config.lock().unwrap_or_else(|e| e.into_inner());
        cfg.tool_timeout = timeout;
    }

    /// Sets the longest a tool that declares its own timeout may run.
    ///
    /// See [`RuntimeBuilder::max_tool_timeout`].
    pub fn set_max_tool_timeout(&self, timeout: Duration) {
        let mut cfg = self.inner.config.lock().unwrap_or_else(|e| e.into_inner());
        cfg.max_tool_timeout = timeout;
    }

    pub fn set_hook_timeout(&self, timeout: Duration) {
        let mut cfg = self.inner.config.lock().unwrap_or_else(|e| e.into_inner());
        cfg.hook_timeout = timeout;
    }

    pub fn set_hitl_proxy_timeout(&self, timeout: Duration) {
        let mut cfg = self.inner.config.lock().unwrap_or_else(|e| e.into_inner());
        cfg.hitl_proxy_timeout = timeout;
    }

    pub fn set_max_subagent_fanout(&self, cap: usize) {
        let mut cfg = self.inner.config.lock().unwrap_or_else(|e| e.into_inner());
        let mut overrides = crate::profile::LimitOverrides::default();
        overrides
            .set(
                crate::profile::LimitName::ConcurrentSubagents,
                crate::profile::concurrent_subagents_limit(cap),
            )
            .expect("a clamped concurrent subagent limit is always valid");
        cfg.limits
            .apply(&overrides, crate::profile::LimitSource::Flag);
    }

    /// Replaces the active profile and limits for templates registered afterwards and for
    /// the subagent cap of roots that start afterwards.
    pub fn set_limits(&self, limits: crate::profile::EffectiveLimits) {
        let mut cfg = self.inner.config.lock().unwrap_or_else(|e| e.into_inner());
        cfg.limits = limits;
    }

    /// Lets the host use the `allow_all` permission mode under the production profile, which
    /// otherwise refuses it.
    pub fn set_allow_all_confirmed(&self, confirmed: bool) {
        let mut cfg = self.inner.config.lock().unwrap_or_else(|e| e.into_inner());
        cfg.allow_all_confirmed = confirmed;
    }

    pub(crate) fn allow_all_confirmed(&self) -> bool {
        self.inner.config_snapshot().allow_all_confirmed
    }

    /// Returns the active profile and the limits it runs under, with their sources.
    pub fn limits(&self) -> crate::profile::EffectiveLimits {
        self.inner.config_snapshot().limits
    }

    pub fn set_speculative_execution(&self, enabled: bool) {
        let mut cfg = self.inner.config.lock().unwrap_or_else(|e| e.into_inner());
        cfg.speculative_execution = enabled;
    }

    /// Declares whether this runtime is the only process using its store.
    ///
    /// When it is, a lease left by an earlier boot belongs to a process that is gone, so
    /// recovery and deletion right after a crash take that lease over instead of waiting for
    /// it to expire: a turn the gone process was running resumes at once. Set it only while something such as a lock file keeps every other process
    /// away from the store; `borrild` does while it holds its database lock.
    pub fn set_exclusive_store(&self, exclusive: bool) {
        let mut cfg = self.inner.config.lock().unwrap_or_else(|e| e.into_inner());
        cfg.exclusive_store = exclusive;
    }

    /// Lets a tool run without asking again for the rest of an instance's session.
    ///
    /// The grant covers the tool's definition as the instance currently sees it: its spec,
    /// trust, concurrency and approval policy. A grant for a tool the instance doesn't have is
    /// ignored. Once a registration changes any of these, the tool asks for approval again.
    pub async fn approve_tool_for_session(
        &self,
        instance_id: &InstanceId,
        tool_name: impl Into<String>,
    ) {
        self.inner
            .approve_tool_for_session(instance_id, tool_name.into())
            .await;
    }

    pub async fn set_tool_approval_policy(&self, tool_name: impl Into<String>, policy: Permission) {
        let mut tools = self.inner.tools.write().await;
        tools.meta.entry(tool_name.into()).or_default().permission = policy;
        drop(tools);
        self.inner.bump_registry_generation();
    }

    pub async fn set_tool_speculative_safe(&self, tool_name: impl Into<String>, safe: bool) {
        let mut tools = self.inner.tools.write().await;
        tools
            .meta
            .entry(tool_name.into())
            .or_default()
            .speculative_safe = safe;
        drop(tools);
        self.inner.bump_registry_generation();
    }

    pub async fn register_typed_tool<T: Tool>(&self, tool: T) -> ToolSpec {
        let adapter = self.typed_adapter(tool);
        let spec = adapter.spec();
        let meta = adapter.meta();
        let name = spec.name.clone();
        let mut tools = self.inner.tools.write().await;
        tools.meta.insert(name.clone(), meta);
        tools.handlers.insert(name, Arc::new(adapter));
        drop(tools);
        self.inner.bump_registry_generation();
        self.inner.recovery_notify.notify_one();
        spec
    }

    pub(crate) fn typed_tool_handler<T: Tool>(&self, tool: T) -> Arc<dyn ToolHandler> {
        Arc::new(self.typed_adapter(tool))
    }

    pub(crate) fn hygiene(&self) -> Arc<OutputHygiene> {
        self.inner.hygiene.clone()
    }

    pub(crate) fn downgrade_inner(&self) -> std::sync::Weak<RuntimeInner> {
        Arc::downgrade(&self.inner)
    }

    /// Returns a callback that shows a tool call's progress to the instance's subscribers as
    /// [`AgentEvent::ToolCallProgress`].
    ///
    /// Typed tools get this through [`ToolCx::progress`]. A raw [`ToolHandler`], such as a
    /// bridge to tools in another process, calls it with the turn, call id and tool name.
    /// Credentials are masked from the message and data as from a tool result.
    pub fn tool_progress_callback(&self) -> crate::typed_tool::ToolProgressCallback {
        let residents = self.inner.residents.clone();
        let hygiene = self.inner.hygiene.clone();
        Arc::new(move |turn_id, call_id, tool_name, progress| {
            let progress = ToolProgress {
                message: progress.message.map(|m| hygiene.mask_str(&m)),
                data: hygiene.mask_value(progress.data),
            };
            let residents = residents.clone();
            let turn_id = turn_id.to_string();
            let call_id = call_id.to_string();
            let tool_name = tool_name.to_string();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let map = residents.read().await;
                    for entry in map.values() {
                        let is_match = entry
                            .live_turn
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .as_ref()
                            .is_some_and(|t| t.turn_id == turn_id);
                        if is_match {
                            entry.events.emit_agent_event(AgentEvent::ToolCallProgress {
                                turn_id: turn_id.clone(),
                                item_id: format!("tool_{call_id}"),
                                call_id: call_id.clone(),
                                tool_name: tool_name.clone(),
                                progress: progress.clone(),
                            });
                            break;
                        }
                    }
                });
            }
        })
    }

    fn typed_adapter<T: Tool>(&self, tool: T) -> TypedToolAdapter<T> {
        let inner = Arc::downgrade(&self.inner);
        let notify_inner = inner.clone();
        let secret_inner = inner.clone();
        let nb_inner = inner.clone();
        let hygiene = self.inner.hygiene.clone();
        TypedToolAdapter::new(tool)
            .with_known_secrets_source(Arc::new(move || hygiene.known()))
            .with_notebook_source(Arc::new(move |instance, session| {
                let inner = nb_inner.upgrade()?;
                let cfg = inner
                    .template_notebooks
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&instance.template_id)
                    .cloned()?;
                Some(crate::notebook::NotebookHandle::new(
                    inner.store.clone(),
                    session.clone(),
                    cfg,
                ))
            }))
            .with_secret_sink(Arc::new(move |session, source, values| {
                if let Some(inner) = secret_inner.upgrade() {
                    inner.record_secrets(session, &source, values);
                }
            }))
            .with_notice_sink(Arc::new(move |instance, text| {
                let Some(inner) = notify_inner.upgrade() else {
                    return;
                };
                let instance = instance.clone();
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move {
                        let text = inner.hygiene.mask_str(&text);
                        let rt = BorrilRuntime { inner };
                        if let Err(e) = rt.notify(&instance, text).await {
                            tracing::warn!(instance_id = %instance.canonical(), "could not deliver a notice: {e}");
                        }
                    });
                }
            }))
            .with_rules_source(Arc::new(move |session| {
                inner
                    .upgrade()
                    .map(|inner| inner.rules_now(session))
                    .unwrap_or_default()
            }))
            .with_progress_callback(self.tool_progress_callback())
    }

    pub(crate) async fn registered_tool_meta(&self) -> HashMap<String, ToolRegistrationMeta> {
        let tools = self.inner.tools.read().await;
        tools
            .meta
            .iter()
            .filter(|(_, v)| v.spec.is_some())
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    pub(crate) async fn registered_tool_specs(&self) -> HashMap<String, ToolSpec> {
        let tools = self.inner.tools.read().await;
        tools
            .meta
            .iter()
            .filter_map(|(k, v)| v.spec.as_ref().map(|s| (k.clone(), s.clone())))
            .collect()
    }

    pub fn telemetry(&self) -> &TelemetryExporter {
        &self.inner.telemetry
    }

    pub async fn register_hooks(&self, handler: Arc<dyn HookHandler>) {
        *self.inner.hooks.write().await = Some(handler);
        self.inner.bump_registry_generation();
    }

    pub async fn clear_hooks(&self) {
        *self.inner.hooks.write().await = None;
        self.inner.bump_registry_generation();
    }

    pub fn boot_id(&self) -> &str {
        &self.inner.boot_id
    }

    pub fn is_draining(&self) -> bool {
        self.inner.is_shutting_down()
    }

    /// Returns a token that is cancelled when the runtime shuts down.
    ///
    /// Use it to stop background work that belongs to the runtime, such as a periodic
    /// cleanup a plugin needs.
    pub fn shutdown_signal(&self) -> CancellationToken {
        self.inner.recovery_cancel.child_token()
    }

    pub fn pricing(&self) -> &Arc<PricingRegistry> {
        &self.inner.pricing
    }

    pub fn catalog(&self) -> &ModelCatalog {
        self.inner.pricing.catalog()
    }

    fn suggested_utility_model(&self, primary: &ModelRef) -> Option<ModelRef> {
        let model = self
            .catalog()
            .provider(&primary.provider)?
            .option_str("utility_model")?
            .to_string();
        if model == primary.model {
            return None;
        }
        let pricing = &self.inner.pricing;
        if let (Some(serving), Some(utility)) = (
            pricing.lookup(&primary.provider, &primary.model),
            pricing.lookup(&primary.provider, &model),
        ) && serving.input_per_mtok_usd <= utility.input_per_mtok_usd
        {
            return None;
        }
        Some(ModelRef {
            provider: primary.provider.clone(),
            model,
            reasoning_effort: None,
        })
    }

    pub fn register_pricing(&self, model_pattern: impl Into<String>, pricing: ModelPricing) {
        self.inner.pricing.register(model_pattern, pricing);
    }

    pub fn list_pricing(&self) -> Vec<PricingEntry> {
        self.inner.pricing.list()
    }

    pub fn active_subagent_count(&self) -> usize {
        self.inner
            .active_subagents
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    pub fn active_subagent_count_for(&self, instance_id: &InstanceId) -> usize {
        let key = instance_id.canonical();
        self.inner
            .active_subagents
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|e| e.root_canonical == key || e.parent_canonical == key)
            .count()
    }

    pub async fn resident_count(&self) -> usize {
        self.inner.residents.read().await.len()
    }

    pub async fn active_turn_count(&self) -> usize {
        let map = self.inner.residents.read().await;
        map.values()
            .filter(|e| {
                e.live_turn
                    .lock()
                    .unwrap_or_else(|g| g.into_inner())
                    .is_some()
            })
            .count()
    }

    /// Records a secret the host holds, such as a model provider's API key, for every
    /// conversation: the runtime masks `value` wherever a tool's output carries it, and a
    /// call that would send it off the machine asks a person first. `source` names it in
    /// that question.
    ///
    /// # Examples
    ///
    /// ```
    /// use borril_runtime::BorrilRuntime;
    /// # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
    /// let rt = BorrilRuntime::builder().build().await?;
    /// rt.add_host_secret("the anthropic API key", "sk-ant-example-0123456789".into());
    /// # Ok(())
    /// # }
    /// ```
    pub fn add_host_secret(&self, source: &str, value: String) {
        if value.trim().is_empty() {
            return;
        }
        self.inner.hygiene.learned.add([value.clone()]);
        let mut known = self
            .inner
            .host_secrets
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if known.insert(value, source.to_string()).is_none() {
            drop(known);
            self.inner.bump_registry_generation();
        }
    }

    pub async fn register_provider(&self, provider: Arc<dyn ModelProvider>) {
        let id = provider.id().to_string();
        self.inner.providers.write().await.insert(id, provider);
        self.inner.bump_registry_generation();
    }

    /// Says how to set up a provider the host knows but did not register, such as one whose
    /// API key is missing.
    ///
    /// Until `provider_id` is registered, what needs it fails with
    /// [`RuntimeError::ProviderNotSetUp`] and this `remedy`, instead of
    /// [`RuntimeError::UnknownProvider`]. `remedy` is an instruction, such as
    /// `set OPENAI_API_KEY`, and is shown to users, so never put a key in it.
    /// [`RuntimeBuilder::providers_from_catalog`](crate::RuntimeBuilder::providers_from_catalog)
    /// calls this for each provider it skips.
    pub fn explain_missing_provider(
        &self,
        provider_id: impl Into<String>,
        remedy: impl Into<String>,
    ) {
        self.inner
            .provider_remedies
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(provider_id.into(), remedy.into());
    }

    pub async fn list_providers(&self) -> Vec<ProviderSummary> {
        let map = self.inner.providers.read().await;
        let mut out: Vec<ProviderSummary> = map
            .values()
            .map(|p| ProviderSummary {
                id: p.id().to_string(),
                capabilities: p.capabilities(""),
            })
            .collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    pub async fn register_tool(&self, name: impl Into<String>, handler: Arc<dyn ToolHandler>) {
        self.inner
            .tools
            .write()
            .await
            .handlers
            .insert(name.into(), handler);
        self.inner.bump_registry_generation();
        self.inner.recovery_notify.notify_one();
    }

    /// Registers a tool from its spec and handler, together with the permission its calls need.
    ///
    /// The spec, handler and permission replace any earlier registration of the name at once.
    /// Loaded instances run each call under the stricter of the permission they loaded with and
    /// this one, so a stricter permission applies at once and a looser one from their next load.
    pub async fn register_tool_with_permission(
        &self,
        spec: ToolSpec,
        handler: Arc<dyn ToolHandler>,
        permission: Permission,
    ) {
        self.register_tool_with_settings(spec, handler, permission, Recovery::Manual)
            .await;
    }

    /// Registers a tool from its spec and handler, with the permission its calls need and what
    /// a restart does with a call that was interrupted before its result was stored.
    ///
    /// Like [`register_tool_with_permission`](Self::register_tool_with_permission), which
    /// declares [`Recovery::Manual`]. A turn uses the stricter of the declaration in force when
    /// the call was made and the one in force when the turn resumes.
    pub async fn register_tool_with_settings(
        &self,
        spec: ToolSpec,
        handler: Arc<dyn ToolHandler>,
        permission: Permission,
        recovery: Recovery,
    ) {
        let mut tools = self.inner.tools.write().await;
        let name = spec.name.clone();
        let meta = tools.meta.entry(name.clone()).or_default();
        meta.spec = Some(spec);
        meta.permission = permission;
        meta.recovery = recovery;
        tools.handlers.insert(name, handler);
        drop(tools);
        self.inner.bump_registry_generation();
        self.inner.recovery_notify.notify_one();
    }

    pub async fn register_tool_with_spec(&self, spec: ToolSpec, handler: Arc<dyn ToolHandler>) {
        let mut tools = self.inner.tools.write().await;
        let name = spec.name.clone();
        tools.meta.entry(name.clone()).or_default().spec = Some(spec);
        tools.handlers.insert(name, handler);
        drop(tools);
        self.inner.bump_registry_generation();
        self.inner.recovery_notify.notify_one();
    }

    /// Returns the generation of a template's current registration.
    ///
    /// Every registration gets a new generation, higher than any before it in this runtime.
    /// [`ActorContext::template_generation`] names the one a tool call runs under.
    pub async fn template_generation(&self, template_id: &str) -> Option<u64> {
        self.inner
            .templates
            .read()
            .await
            .get(template_id)
            .map(|e| e.generation)
    }

    pub(crate) async fn template_notebook(
        &self,
        template_id: &str,
    ) -> Option<crate::NotebookConfig> {
        self.inner
            .templates
            .read()
            .await
            .get(template_id)
            .and_then(|e| e.notebook.clone())
    }

    /// Waits until a template is registered and returns the generation of its registration.
    ///
    /// Returns at once when it is already registered. Wrap the call in a timeout or a
    /// `select!` to give up waiting.
    pub async fn wait_template_registered(&self, template_id: &str) -> u64 {
        loop {
            let changed = self.inner.templates_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if let Some(generation) = self.template_generation(template_id).await {
                return generation;
            }
            changed.await;
        }
    }

    /// Returns the generations of a template that loaded instances still run under.
    ///
    /// The current registration's generation is always included while the template is
    /// registered.
    pub async fn live_template_generations(&self, template_id: &str) -> HashSet<u64> {
        let mut live: HashSet<u64> = self
            .inner
            .residents
            .read()
            .await
            .iter()
            .filter(|(_, e)| e.template.id == template_id)
            .map(|(_, e)| e.template_generation)
            .collect();
        live.extend(
            self.inner
                .active_subagents
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .values()
                .filter(|e| e.template.id == template_id)
                .map(|e| e.template_generation),
        );
        if let Some(generation) = self.template_generation(template_id).await {
            live.insert(generation);
        }
        live
    }

    pub async fn register_gate(
        &self,
        template_or_port_key: impl Into<String>,
        handler: Arc<dyn VerifierGateHandler>,
    ) {
        self.inner
            .gates
            .write()
            .await
            .insert(template_or_port_key.into(), handler);
        self.inner.recovery_notify.notify_one();
    }

    /// Sets the search backend that runs the `web_search` tool for models whose provider has
    /// no search tool of its own, or removes it with `None`.
    ///
    /// Templates registered afterwards pick it up; a template whose model has neither gets
    /// no `web_search` tool.
    ///
    /// # Examples
    ///
    /// ```
    /// use async_trait::async_trait;
    /// use borril_runtime::BorrilRuntime;
    /// use borril_runtime::search::{SearchBackend, SearchQuery, SearchResults};
    /// use std::sync::Arc;
    /// use tokio_util::sync::CancellationToken;
    ///
    /// struct NoResults;
    ///
    /// #[async_trait]
    /// impl SearchBackend for NoResults {
    ///     async fn search(&self, _: &SearchQuery, _: CancellationToken) -> Result<SearchResults, String> {
    ///         Ok(SearchResults::default())
    ///     }
    /// }
    ///
    /// # #[tokio::main]
    /// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let provider = std::sync::Arc::new(borril_providers::ScriptedProvider::new("mock", vec![]));
    /// let rt = BorrilRuntime::builder()
    /// #   .provider(provider)
    ///     .build()
    ///     .await?;
    /// rt.set_search_backend(Some(Arc::new(NoResults))).await;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn set_search_backend(&self, backend: Option<Arc<dyn crate::search::SearchBackend>>) {
        *self.inner.search_backend.write().await = backend;
    }

    async fn web_search_handler(
        &self,
        spec: &TemplateSpec,
    ) -> Option<crate::search::WebSearchHandler> {
        let models = crate::models::allowed_models(spec);
        let mut available = self.inner.search_backend.read().await.is_some();
        for model in &models {
            if available {
                break;
            }
            available = crate::search::can_search_natively(&self.inner, model)
                && self.inner.get_provider(&model.provider).await.is_some();
        }
        available.then(|| crate::search::WebSearchHandler {
            rt: Arc::downgrade(&self.inner),
            models,
        })
    }

    /// Makes the loaded instances of a template pick up its current registration, providers
    /// and hooks soon, instead of once they have been idle for a while: each hibernates as
    /// soon as it has nothing to do and loads again with its next message. A turn that runs
    /// or waits for an answer goes on with what it started with.
    pub async fn reload_instances(&self, template_id: &str) {
        for entry in self.inner.residents.read().await.values() {
            if entry.template.id == template_id {
                entry.reload.store(true, Ordering::SeqCst);
            }
        }
    }

    pub async fn register_template(&self, template: TemplateSpec) -> Result<(), RuntimeError> {
        self.register_template_with_plugins(template, &[], Default::default())
            .await
    }

    /// Registers a template that enables plugins by name and serves skill resources.
    ///
    /// Each plugin's tools join the template's tools, its skills join the template's skills
    /// and its instructions are appended to the persona, in the order the plugins are listed.
    /// Its hooks run for instances of this template only.
    ///
    /// Registering a template under an id that is already registered replaces it atomically.
    /// Instances loaded afterwards use the new registration, while loaded instances keep the
    /// one they started with, tools and approval policies included, until they hibernate.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Validation`] when the template id is empty or contains `:`,
    /// which separates the template from the key in an instance id, when a plugin isn't
    /// registered, two plugins
    /// provide the same tool, or a plugin tool or skill clashes with one the template
    /// already has under the same name, and the same errors as
    /// [`register_template`](Self::register_template).
    pub async fn register_template_with_plugins(
        &self,
        template: TemplateSpec,
        plugins: &[String],
        skill_resources: crate::skills::SkillResources,
    ) -> Result<(), RuntimeError> {
        self.register_template_with_commands(
            template,
            plugins,
            skill_resources,
            crate::CommandSet::default(),
        )
        .await
    }

    /// Registers a template with plugins, as
    /// [`register_template_with_plugins`](Self::register_template_with_plugins) does, plus
    /// the host's slash commands.
    ///
    /// The host's commands override built-in, skill and plugin commands of the same name,
    /// and its disabled names are removed whatever their source.
    ///
    /// # Errors
    ///
    /// The errors of [`register_template_with_plugins`](Self::register_template_with_plugins),
    /// and [`RuntimeError::Validation`] when two plugins provide the same command, a command
    /// name is invalid, or a command loads a skill the template does not have.
    pub async fn register_template_with_commands(
        &self,
        template: TemplateSpec,
        plugins: &[String],
        skill_resources: crate::skills::SkillResources,
        commands: crate::CommandSet,
    ) -> Result<(), RuntimeError> {
        self.register_template_full(template, plugins, skill_resources, commands, None)
            .await
    }

    /// Registers a template with plugins, slash commands, and an optional session notebook
    /// configuration.
    ///
    /// # Errors
    ///
    /// The errors of [`register_template_with_commands`](Self::register_template_with_commands),
    /// and [`RuntimeError::Validation`] if a notebook tool conflicts with another tool.
    pub async fn register_template_with_notebook(
        &self,
        template: TemplateSpec,
        plugins: &[String],
        skill_resources: crate::skills::SkillResources,
        commands: crate::CommandSet,
        notebook: Option<crate::NotebookConfig>,
    ) -> Result<(), RuntimeError> {
        self.register_template_full(template, plugins, skill_resources, commands, notebook)
            .await
    }

    pub(crate) async fn register_template_full(
        &self,
        mut template: TemplateSpec,
        plugins: &[String],
        mut skill_resources: crate::skills::SkillResources,
        commands: crate::CommandSet,
        notebook: Option<crate::NotebookConfig>,
    ) -> Result<(), RuntimeError> {
        borril_kernel::validate_agent_name(&template.id).map_err(RuntimeError::Validation)?;
        let provider_id = &template.model_policy.primary.provider;
        if !self.inner.providers.read().await.contains_key(provider_id) {
            self.check_production_template(&template).await?;
            return Err(self.inner.missing_provider(provider_id));
        }
        self.inner
            .config_snapshot()
            .limits
            .resolve_template(&mut template);
        template.validate().map_err(|err| {
            RuntimeError::Validation(format!("template '{}': {err}", template.id))
        })?;
        let invalid_time =
            |err: String| RuntimeError::Validation(format!("template '{}': {err}", template.id));
        if let Some(zone) = template.time.timezone.as_deref() {
            let canonical = crate::time::canonical_timezone(zone).map_err(|err| match err {
                RuntimeError::Validation(message) => invalid_time(message),
                other => other,
            })?;
            template.time.timezone = Some(canonical);
        }
        let loaded = {
            let registry = self.inner.plugins.read().await;
            let mut loaded: Vec<Arc<LoadedPlugin>> = Vec::with_capacity(plugins.len());
            for name in plugins {
                if loaded.iter().any(|plugin| &plugin.info.name == name) {
                    continue;
                }
                let plugin = registry.get(name).ok_or_else(|| {
                    RuntimeError::Validation(format!(
                        "template '{}' enables unknown plugin '{name}'",
                        template.id
                    ))
                })?;
                loaded.push(plugin.clone());
            }
            loaded
        };
        let mut expansion = expand_plugins(&mut template, &mut skill_resources, &loaded)?;
        if template.model_policy.utility.is_none() {
            template.model_policy.utility =
                self.suggested_utility_model(&template.model_policy.primary);
        }
        self.check_production_template(&template).await?;

        let mut builtins: HashMap<String, Arc<dyn ToolHandler>> =
            expansion.handlers.into_iter().collect();
        let global_handlers: HashSet<String> = self
            .inner
            .tools
            .read()
            .await
            .handlers
            .keys()
            .cloned()
            .collect();

        if template.tools.iter().any(|t| t.name == WEB_SEARCH_TOOL)
            && !builtins.contains_key(WEB_SEARCH_TOOL)
            && !global_handlers.contains(WEB_SEARCH_TOOL)
        {
            match self.web_search_handler(&template).await {
                Some(handler) => {
                    builtins.insert(WEB_SEARCH_TOOL.into(), Arc::new(handler));
                }
                None => {
                    tracing::info!(
                        template = %template.id,
                        model = %template.model_policy.primary.model,
                        "the model has no web search and no search backend is registered; web_search is left out"
                    );
                    template.tools.retain(|t| t.name != WEB_SEARCH_TOOL);
                }
            }
        }

        if template.tools.iter().any(|t| t.name == PROPOSE_PLAN_TOOL)
            && !builtins.contains_key(PROPOSE_PLAN_TOOL)
            && !global_handlers.contains(PROPOSE_PLAN_TOOL)
        {
            builtins.insert(
                PROPOSE_PLAN_TOOL.into(),
                Arc::new(crate::plan::ProposePlanHandler),
            );
        }

        if template.tools.iter().any(|t| t.name == ASK_USER_TOOL)
            && !builtins.contains_key(ASK_USER_TOOL)
            && !global_handlers.contains(ASK_USER_TOOL)
        {
            builtins.insert(ASK_USER_TOOL.into(), Arc::new(crate::ask::AskUserHandler));
        }

        let resource_paths: HashMap<String, Vec<String>> = skill_resources
            .iter()
            .map(|(id, files)| (id.clone(), files.keys().cloned().collect()))
            .collect();

        if !skill_resources.is_empty() {
            use crate::skills::{RESOURCE_TOOL_NAME, SkillResourceHandler};
            if template
                .tools
                .iter()
                .any(|tool| tool.name == RESOURCE_TOOL_NAME)
            {
                return Err(RuntimeError::Validation(format!(
                    "template '{}' conflicts with built-in tool '{RESOURCE_TOOL_NAME}'",
                    template.id
                )));
            }
            template.tools.push(SkillResourceHandler::spec());
            builtins.insert(
                RESOURCE_TOOL_NAME.into(),
                Arc::new(SkillResourceHandler(skill_resources)),
            );
        }

        let deferred_specs: Vec<_> = template
            .tools
            .iter()
            .filter(|t| t.deferred)
            .cloned()
            .collect();
        if !deferred_specs.is_empty() {
            if template.tools.iter().any(|t| t.name == CALL_TOOL_NAME) {
                return Err(RuntimeError::Validation(format!(
                    "template '{}' has deferred tools and conflicts with built-in tool '{CALL_TOOL_NAME}'",
                    template.id
                )));
            }
            if !template.tools.iter().any(|t| t.name == SEARCH_TOOLS_NAME) {
                template.tools.push(BorrilToolSearchHandler::tool_spec());
                builtins.insert(
                    SEARCH_TOOLS_NAME.into(),
                    Arc::new(BorrilToolSearchHandler::new(deferred_specs)),
                );
            }
            template.tools.push(BorrilCallToolHandler::tool_spec());
            builtins.insert(CALL_TOOL_NAME.into(), Arc::new(BorrilCallToolHandler));
        }

        let has_load_skill = template.tools.iter().any(|t| t.name == LOAD_SKILL_TOOL);
        if !template.available_skills.is_empty() || has_load_skill {
            let skill_map: HashMap<String, (String, Option<String>)> = template
                .available_skills
                .iter()
                .map(|s| (s.id.clone(), (s.summary.clone(), s.body_md.clone())))
                .collect();
            if !has_load_skill {
                template
                    .tools
                    .push(crate::tools::BorrilLoadSkillHandler::tool_spec());
            }
            if !builtins.contains_key(LOAD_SKILL_TOOL) {
                builtins.insert(
                    LOAD_SKILL_TOOL.into(),
                    Arc::new(
                        BorrilLoadSkillHandler::new(skill_map).with_resource_paths(resource_paths),
                    ),
                );
            }
        }

        if !template.allowed_subagents.is_empty()
            && !template.tools.iter().any(|t| t.name == SPAWN_SUBAGENT_TOOL)
        {
            let allowed = template.allowed_subagents.clone();
            template
                .tools
                .push(crate::builtins::spawn_subagent_tool_spec(&allowed));
            builtins.insert(
                SPAWN_SUBAGENT_TOOL.into(),
                Arc::new(BorrilSpawnSubagentHandler::new(
                    Arc::downgrade(&self.inner),
                    allowed,
                )),
            );
        }

        if let Some(ref cfg) = notebook {
            crate::subagent::offer_output_path(&mut template.tools);
            for (spec, attributes, handler) in crate::notebook::notebook_tools(
                self,
                self.inner.store.clone(),
                cfg.clone(),
                expansion.file_root.clone(),
            ) {
                if template.tools.iter().any(|t| t.name == spec.name) {
                    return Err(RuntimeError::Validation(format!(
                        "template '{}' has notebook enabled and conflicts with tool '{}'",
                        template.id, spec.name
                    )));
                }
                expansion.meta.insert(spec.name.clone(), attributes);
                builtins.insert(spec.name.clone(), handler);
                template.tools.push(spec);
            }
            let instructions = match expansion.file_root.as_deref() {
                Some(root) => crate::notebook::paired_notebook_instructions(root, cfg.send_file),
                None => crate::notebook::notebook_instructions(cfg.send_file),
            };
            template
                .prompt
                .app_instructions
                .push(borril_kernel::InstructionBlock {
                    kind: borril_kernel::InstructionSource::Plugin,
                    source: "notebook".into(),
                    text: instructions,
                });
        }

        let id = template.id.clone();
        let commands = crate::commands::CommandRegistry::build(&template, &loaded, &commands)?;
        {
            let mut nbs = self
                .inner
                .template_notebooks
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(ref cfg) = notebook {
                nbs.insert(id.clone(), cfg.clone());
            } else {
                nbs.remove(&id);
            }
            let write_tool = match expansion.file_root.as_deref() {
                Some(root) => root.write_tool(),
                None => crate::notebook::NOTEBOOK_WRITE_TOOL,
            };
            self.inner
                .notebook_write_tools
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id.clone(), write_tool);
        }
        let entry = Arc::new(TemplateEntry {
            spec: Arc::new(template),
            builtins,
            plugin_tool_meta: expansion.meta,
            plugin_hooks: expansion.hooks,
            checkpoints: expansion.checkpoints,
            session_context: expansion.session_context,
            judge_guidance: expansion.judge_guidance,
            secret_sources: expansion.secret_sources,
            notebook,
            plugins: loaded,
            commands,
            generation: self
                .inner
                .template_generations
                .fetch_add(1, Ordering::SeqCst)
                + 1,
        });
        self.inner.templates.write().await.insert(id, entry);
        self.inner.bump_registry_generation();
        self.inner.recovery_notify.notify_one();
        self.inner.templates_changed.notify_waiters();
        Ok(())
    }

    /// Loads a plugin once and makes it available to templates by name.
    ///
    /// Calls [`Plugin::register`] and keeps what it collects, shared by every template that
    /// enables the plugin.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Validation`] when a plugin of that name is already registered
    /// (use [`replace_plugin`](Self::replace_plugin) to load a new version), the name is
    /// invalid, a tool or skill is declared twice, a tool uses a built-in tool's name, or a
    /// registrar method rejected its input.
    pub async fn register_plugin(&self, plugin: impl Plugin) -> Result<PluginInfo, RuntimeError> {
        self.register_shared_plugin(Arc::new(plugin)).await
    }

    /// Registers a plugin that is already shared behind an [`Arc`].
    ///
    /// # Errors
    ///
    /// The same as [`register_plugin`](Self::register_plugin).
    pub async fn register_shared_plugin(
        &self,
        plugin: Arc<dyn Plugin>,
    ) -> Result<PluginInfo, RuntimeError> {
        if self.inner.plugins.read().await.contains_key(plugin.name()) {
            return Err(RuntimeError::Validation(format!(
                "plugin '{}' is already registered",
                plugin.name()
            )));
        }
        let loaded = Arc::new(load_plugin(self, plugin)?);
        let info = loaded.info.clone();
        let mut registry = self.inner.plugins.write().await;
        if registry.contains_key(&info.name) {
            return Err(RuntimeError::Validation(format!(
                "plugin '{}' is already registered",
                info.name
            )));
        }
        registry.insert(info.name.clone(), loaded);
        Ok(info)
    }

    /// Loads a new version of a plugin, which templates registered afterwards enable by its name.
    ///
    /// A plugin is immutable, so a changed one is a new version rather than an edit. Templates
    /// registered before keep the version they were registered with, and so do the instances
    /// loaded from them, until the template is registered again and the instance hibernates.
    /// A version stays loaded while any template or loaded instance still uses it, and is
    /// dropped with the last of them. A conversation's history never changes: skill
    /// instructions it already loaded stay as they were, and new pinned skill instructions
    /// reach it only in the static prefix of the snapshot it takes when it loads again. With
    /// no plugin of that name this is [`register_plugin`](Self::register_plugin).
    ///
    /// # Errors
    ///
    /// The same as [`register_plugin`](Self::register_plugin), except that an existing plugin
    /// of the same name is not an error.
    ///
    /// # Examples
    ///
    /// ```
    /// use borril_runtime::prelude::*;
    ///
    /// struct Notes(&'static str);
    ///
    /// impl Plugin for Notes {
    ///     fn name(&self) -> &str {
    ///         "notes"
    ///     }
    ///
    ///     fn register(&self, plugin: &mut PluginRegistrar) {
    ///         plugin.instructions(self.0);
    ///     }
    /// }
    ///
    /// # #[tokio::main]
    /// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let provider = std::sync::Arc::new(borril_providers::ScriptedProvider::new("mock", vec![]));
    /// let rt = BorrilRuntime::builder()
    /// #   .provider(provider)
    ///     .plugin(Notes("Write notes."))
    ///     .build()
    ///     .await?;
    /// rt.replace_plugin(Notes("Write short notes.")).await?;
    /// assert_eq!(rt.list_plugins().await[0].instructions, "Write short notes.");
    /// # Ok(())
    /// # }
    /// ```
    pub async fn replace_plugin(&self, plugin: impl Plugin) -> Result<PluginInfo, RuntimeError> {
        let loaded = Arc::new(load_plugin(self, Arc::new(plugin))?);
        let info = loaded.info.clone();
        self.inner
            .plugins
            .write()
            .await
            .insert(info.name.clone(), loaded);
        Ok(info)
    }

    pub(crate) async fn global_tool_names(&self) -> HashSet<String> {
        self.inner
            .tools
            .read()
            .await
            .handlers
            .keys()
            .cloned()
            .collect()
    }

    /// Lists registered plugins, sorted by name.
    pub async fn list_plugins(&self) -> Vec<PluginInfo> {
        let mut out: Vec<PluginInfo> = self
            .inner
            .plugins
            .read()
            .await
            .values()
            .map(|p| p.info.clone())
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// Returns the plugins a registered template enables, in the order they were listed.
    pub async fn template_plugins(&self, template_id: &str) -> Option<Vec<String>> {
        self.inner
            .templates
            .read()
            .await
            .get(template_id)
            .map(|e| e.plugins.iter().map(|p| p.info.name.clone()).collect())
    }

    pub async fn list_templates(&self) -> Vec<TemplateSpec> {
        let map = self.inner.templates.read().await;
        let mut out: Vec<TemplateSpec> = map.values().map(|e| (*e.spec).clone()).collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    pub async fn template_primary_model(&self, template_id: &str) -> Option<(String, String)> {
        let map = self.inner.templates.read().await;
        map.get(template_id).map(|e| {
            (
                e.spec.model_policy.primary.provider.clone(),
                e.spec.model_policy.primary.model.clone(),
            )
        })
    }

    pub async fn default_port_for_template(&self, template_id: &str) -> Option<String> {
        self.inner.default_port_for_template(template_id).await
    }

    pub(crate) async fn store_instance_timezone(
        &self,
        instance_id: &InstanceId,
        timezone: Option<&str>,
    ) -> Result<(), RuntimeError> {
        self.inner
            .store_instance_timezone(instance_id, timezone)
            .await
    }

    pub(crate) async fn template_time_settings(
        &self,
        template_id: &str,
    ) -> Option<borril_kernel::TimeSettings> {
        self.inner
            .templates
            .read()
            .await
            .get(template_id)
            .map(|entry| entry.spec.time.clone())
    }

    /// Releases every lease a dead owner left, a page of instances per store transaction, and
    /// returns the instances it released.
    ///
    /// It also releases this runtime's own leases that nothing runs under, which are not among
    /// the returned instances.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Store`] when the store fails. The pages before the failure stay
    /// released.
    pub async fn reap_orphans_on_boot(&self) -> Result<Vec<String>, RuntimeError> {
        const PAGE_SIZE: usize = 64;
        let before = self.inner.store.durable_event_cursor().await?;
        self.inner
            .boot_event_cursor
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert(before);
        let mut own = Vec::new();
        for (id, _) in self.inner.abandoned_leases.all() {
            self.inner.release_abandoned_lease(&id).await;
            own.push(id);
        }
        let unheld = self.inner.release_unheld_leases().await.map(|ids| {
            own.extend(ids);
        });
        let exclusive = self.inner.config_snapshot().exclusive_store;
        let mut reaped = Vec::new();
        let failure = loop {
            let page = self
                .inner
                .store
                .reap_orphaned_leases(&self.inner.boot_id, now_epoch_ms(), exclusive, PAGE_SIZE)
                .await;
            match page {
                Ok(page) => {
                    let last = page.len() < PAGE_SIZE;
                    reaped.extend(page);
                    if last {
                        break None;
                    }
                }
                Err(error) => break Some(error),
            }
        };
        let mut recovered: Vec<String> = own.iter().map(InstanceId::canonical).collect();
        recovered.extend(reaped.iter().cloned());
        if !recovered.is_empty() {
            self.inner
                .publish_recovered_proactive_turns(before, &recovered)
                .await;
        }
        match failure.or(unheld.err()) {
            Some(error) => Err(error.into()),
            None => Ok(reaped),
        }
    }

    pub async fn wake_queued_instances(&self) -> Result<usize, RuntimeError> {
        const PAGE_SIZE: usize = 256;
        let bindings = self.inner.missing_bindings().await;
        let mut sweep = Sweep::default();
        let mut cursor = None;
        let mut woken = 0usize;
        while !self.inner.is_shutting_down() {
            let queued = self
                .inner
                .store
                .list_recovery_queue_page(PAGE_SIZE, cursor.as_ref())
                .await?;
            let page_len = queued.len();
            cursor = queued.last().cloned();
            let mut ready = Vec::with_capacity(page_len);
            for id in queued {
                match bindings.get(&id.template_id) {
                    Some(None) => ready.push(id),
                    Some(Some(blocked)) => sweep.blocked(&id, blocked),
                    None => sweep.blocked(&id, &Blocked::agent_not_registered(&id.template_id)),
                }
            }
            let mut wakes = stream::iter(ready)
                .map(|id| async move { (self.inner.wake_instance(&id).await, id) })
                .buffer_unordered(8);
            while let Some((result, id)) = wakes.next().await {
                match result {
                    Ok(()) => woken += 1,
                    Err(error) => sweep.failed(&id, &error),
                }
            }
            if page_len < PAGE_SIZE {
                break;
            }
        }
        for (id, error) in self.inner.abandoned_leases.all() {
            if self.pending_messages(&id).await? > 0 {
                sweep.lease_stuck(&id, &error);
            }
        }
        self.inner.finish_sweep(sweep);
        Ok(woken)
    }

    pub async fn reap_and_wake(&self) -> Result<(Vec<String>, usize), RuntimeError> {
        let _pass = self.inner.recovery_pass.lock().await;
        if self.inner.is_shutting_down() {
            return Ok((Vec::new(), 0));
        }
        let deletions = self.inner.finish_pending_deletions().await;
        let reaped = self.reap_orphans_on_boot().await;
        let woken = self.wake_queued_instances().await;
        deletions?;
        Ok((reaped?, woken?))
    }

    pub async fn is_resident(&self, instance_id: &InstanceId) -> bool {
        self.inner
            .residents
            .read()
            .await
            .contains_key(&instance_id.canonical())
    }

    pub async fn prewarm(&self, instance_id: &InstanceId) -> Result<(), RuntimeError> {
        let _ = self
            .inner
            .send_command_with_retry(instance_id, |guard| ActorCommand::Prewarm {
                _residency_guard: guard,
            })
            .await?;
        Ok(())
    }

    pub async fn dispatch_with_meta(
        &self,
        instance_id: &InstanceId,
        port_id: impl Into<String>,
        payload: Value,
        host_truth: Option<Value>,
        idempotency_key: Option<&str>,
    ) -> Result<DispatchHandle, RuntimeError> {
        self.dispatch_full(
            instance_id,
            port_id,
            payload,
            Vec::new(),
            host_truth,
            idempotency_key,
        )
        .await
    }

    pub async fn dispatch_full(
        &self,
        instance_id: &InstanceId,
        port_id: impl Into<String>,
        payload: Value,
        attachments: Vec<ContentPart>,
        host_truth: Option<Value>,
        idempotency_key: Option<&str>,
    ) -> Result<DispatchHandle, RuntimeError> {
        self.dispatch_with_preamble(
            instance_id,
            port_id.into(),
            payload,
            attachments,
            host_truth,
            idempotency_key,
            Vec::new(),
            crate::events::Origin::default(),
        )
        .await
    }

    /// Dispatches a message as [`dispatch_full`](Self::dispatch_full) does, with the
    /// instructions and skills a parsed command line adds ahead of it.
    ///
    /// Pass the `preamble` of a [`ParsedInput::Message`](crate::ParsedInput::Message) from
    /// [`parse_input`](Self::parse_input) of text the user typed. `by` names the client that
    /// sent the message, such as an attached terminal, in the
    /// [`AgentEvent::UserMessage`](crate::AgentEvent::UserMessage) every client sees.
    ///
    /// # Errors
    ///
    /// The errors of [`dispatch_full`](Self::dispatch_full).
    #[allow(clippy::too_many_arguments)]
    pub async fn dispatch_with_preamble(
        &self,
        instance_id: &InstanceId,
        port_id: String,
        payload: Value,
        attachments: Vec<ContentPart>,
        host_truth: Option<Value>,
        idempotency_key: Option<&str>,
        preamble: Vec<borril_kernel::InputPreamble>,
        origin: crate::events::Origin,
    ) -> Result<DispatchHandle, RuntimeError> {
        self.dispatch_inner(
            instance_id,
            port_id,
            payload,
            attachments,
            host_truth,
            idempotency_key,
            preamble,
            origin,
        )
        .await
        .map(|(handle, _)| handle)
    }

    #[allow(clippy::too_many_arguments)]
    async fn dispatch_inner(
        &self,
        instance_id: &InstanceId,
        port_id: String,
        payload: Value,
        attachments: Vec<ContentPart>,
        host_truth: Option<Value>,
        idempotency_key: Option<&str>,
        preamble: Vec<borril_kernel::InputPreamble>,
        origin: crate::events::Origin,
    ) -> Result<(DispatchHandle, AgentEventSubscription), RuntimeError> {
        let resident = match self
            .inner
            .ensure_resident_with_agent_events(instance_id)
            .await
        {
            Ok(resident) => Some(resident),
            Err(RuntimeError::Store(StoreError::AlreadyLeased { .. })) => None,
            Err(error) => return Err(error),
        };
        let watched = (
            self.subscribe_instance(instance_id),
            self.subscribe_instance(instance_id).agent_only(),
        );
        let notebook_cfg = self
            .inner
            .template_notebooks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&instance_id.template_id)
            .cloned();
        let env = Envelope {
            turn_id: format!("turn_{}", Uuid::new_v4().simple()),
            port_id,
            sender: SenderRef::Host,
            payload,
            attachments,
            host_truth,
            timestamp_ms: now_epoch_ms(),
            preamble,
            provenance: borril_kernel::Provenance {
                by: origin.by,
                principal: origin.principal,
                client: origin.client,
                ..Default::default()
            },
        };
        let enq = self
            .inner
            .enqueue_admitted(instance_id, env, idempotency_key, notebook_cfg.as_ref())
            .await?;
        let woken = match resident {
            Some((tx, guard, events, agent_events)) => {
                let wake = ActorCommand::MailboxWake {
                    _residency_guard: guard,
                };
                if tx.send(wake).await.is_ok() {
                    Ok((events, agent_events))
                } else {
                    self.inner
                        .send_command_with_agent_events(instance_id, |guard| {
                            ActorCommand::MailboxWake {
                                _residency_guard: guard,
                            }
                        })
                        .await
                }
            }
            None => Err(RuntimeError::Store(StoreError::AlreadyLeased {
                instance_id: instance_id.canonical(),
            })),
        };
        let (events, agent_events) = match woken {
            Ok(live) => live,
            Err(error) => {
                stored_but_not_woken(instance_id, &enq.turn_id, error)?;
                watched
            }
        };
        Ok((
            DispatchHandle {
                turn_id: enq.turn_id,
                queued_position: enq.queued_position,
                deduplicated: enq.deduplicated,
                events,
            },
            agent_events,
        ))
    }

    pub async fn dispatch(
        &self,
        instance_id: &InstanceId,
        port_id: impl Into<String>,
        payload: Value,
        host_truth: Option<Value>,
        idempotency_key: Option<&str>,
    ) -> Result<(String, EventSubscription), RuntimeError> {
        let handle = self
            .dispatch_with_meta(instance_id, port_id, payload, host_truth, idempotency_key)
            .await?;
        Ok((handle.turn_id, handle.events))
    }

    pub async fn send_bus_message(
        &self,
        from: &InstanceId,
        target: &InstanceId,
        port_id: impl Into<String>,
        payload: Value,
    ) -> Result<String, RuntimeError> {
        self.inner
            .send_bus_message(from, target, port_id, payload)
            .await
    }

    pub(crate) async fn edit_agent_events(
        &self,
        instance_id: &InstanceId,
        replaces_turn_id: &str,
        port_id: String,
        input: crate::session::TurnInput,
        origin: crate::events::Origin,
    ) -> Result<
        (
            borril_kernel::HeadMoveReport,
            String,
            crate::actor::AgentEventSubscription,
        ),
        RuntimeError,
    > {
        let (_tx, _guard, _live, agent_events) = self
            .inner
            .ensure_resident_with_agent_events(instance_id)
            .await?;
        let handle = self
            .edit_from(
                instance_id,
                replaces_turn_id,
                port_id,
                input.payload,
                input.attachments,
                input.host_truth,
                origin,
            )
            .await?;
        Ok((handle.undone, handle.dispatch.turn_id, agent_events))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn dispatch_agent_events(
        &self,
        instance_id: &InstanceId,
        port_id: impl Into<String>,
        payload: Value,
        attachments: Vec<ContentPart>,
        host_truth: Option<Value>,
        idempotency_key: Option<&str>,
        preamble: Vec<borril_kernel::InputPreamble>,
        origin: crate::events::Origin,
    ) -> Result<(String, AgentEventSubscription), RuntimeError> {
        let (handle, agent_events) = self
            .dispatch_inner(
                instance_id,
                port_id.into(),
                payload,
                attachments,
                host_truth,
                idempotency_key,
                preamble,
                origin,
            )
            .await?;
        Ok((handle.turn_id, agent_events))
    }

    pub(crate) async fn resume_agent_events(
        &self,
        instance_id: &InstanceId,
        interaction_id: impl Into<String>,
        decision: ResumeDecision,
        plan_exit: Option<Option<PermissionMode>>,
        answerer: borril_kernel::Answerer,
    ) -> Result<(String, AgentEventSubscription), RuntimeError> {
        let (turn_id, _, agent_events, _) = self
            .resume_events_inner(
                instance_id,
                interaction_id.into(),
                decision,
                plan_exit,
                answerer,
                false,
            )
            .await?;
        Ok((turn_id, agent_events))
    }

    pub(crate) async fn resume_agent_events_for_session(
        &self,
        instance_id: &InstanceId,
        interaction_id: impl Into<String>,
        answerer: borril_kernel::Answerer,
    ) -> Result<(String, AgentEventSubscription), RuntimeError> {
        let (turn_id, _, agent_events, _) = self
            .resume_events_inner(
                instance_id,
                interaction_id.into(),
                ResumeDecision::Approve,
                None,
                answerer,
                true,
            )
            .await?;
        Ok((turn_id, agent_events))
    }

    async fn resume_events_inner(
        &self,
        instance_id: &InstanceId,
        interaction_id: String,
        decision: ResumeDecision,
        plan_exit: Option<Option<PermissionMode>>,
        answerer: borril_kernel::Answerer,
        for_session: bool,
    ) -> Result<(String, EventSubscription, AgentEventSubscription, bool), RuntimeError> {
        validate_answer(&interaction_id, &decision, &answerer)?;
        let (turn_id, session_grant) = match self
            .answer_interaction(
                instance_id,
                &interaction_id,
                &decision,
                plan_exit,
                answerer.clone(),
                for_session,
            )
            .await?
        {
            Answered::Replayed { turn_id } => {
                let map = self.inner.residents.read().await;
                let (events, agent_events) = match map.get(&instance_id.canonical()) {
                    Some(entry) => (
                        entry.events.subscribe(),
                        entry.events.subscribe_agent_events(),
                    ),
                    None => {
                        let bus = EventBus::new();
                        (bus.subscribe(), bus.subscribe_agent_events())
                    }
                };
                return Ok((turn_id, events, agent_events, true));
            }
            Answered::Proxied { turn_id } => {
                let map = self.inner.residents.read().await;
                let (events, agent_events) = match map.get(&instance_id.canonical()) {
                    Some(entry) => (
                        entry.events.subscribe(),
                        entry.events.subscribe_agent_events(),
                    ),
                    None => {
                        let bus = EventBus::new();
                        (bus.subscribe(), bus.subscribe_agent_events())
                    }
                };
                return Ok((turn_id, events, agent_events, false));
            }
            Answered::Suspended {
                turn_id,
                session_grant,
            } => (turn_id, session_grant),
        };
        let previous_grant = match &session_grant {
            Some(tool) => {
                let previous = self.inner.session_grants_for(instance_id).remove(tool);
                self.inner
                    .approve_tool_for_session(instance_id, tool.clone())
                    .await;
                Some(previous)
            }
            None => None,
        };
        let iid_clone = interaction_id.clone();
        match self
            .inner
            .send_command_with_agent_events(instance_id, move |guard| ActorCommand::Resume {
                interaction_id: iid_clone.clone(),
                decision: decision.clone(),
                answerer: answerer.clone(),
                _residency_guard: guard,
            })
            .await
        {
            Ok((events, agent_events)) => Ok((turn_id, events, agent_events, false)),
            Err(error) => {
                if let (Some(tool), Some(previous)) = (session_grant, previous_grant) {
                    self.inner
                        .restore_session_grant(instance_id, tool, previous);
                }
                self.inner.release_answer(instance_id, &interaction_id);
                Err(error)
            }
        }
    }

    async fn answer_interaction(
        &self,
        instance_id: &InstanceId,
        interaction_id: &str,
        decision: &ResumeDecision,
        plan_exit: Option<Option<PermissionMode>>,
        answerer: borril_kernel::Answerer,
        for_session: bool,
    ) -> Result<Answered, RuntimeError> {
        let approved = matches!(
            decision,
            ResumeDecision::Approve | ResumeDecision::Edit { .. }
        );
        let answers = match decision {
            ResumeDecision::Answer { answers } => Some(answers.clone()),
            _ => None,
        };
        let refused = |message: String| {
            RuntimeError::Validation(format!(
                "interaction '{interaction_id}' was not answered: {message}"
            ))
        };
        let proxy_key = (instance_id.canonical(), interaction_id.to_string());
        let proxied_entry = {
            let mut map = self
                .inner
                .proxied_interactions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            match map.get(&proxy_key) {
                Some(_) if for_session => {
                    return Err(refused(
                        "a subagent's approval can't grant a tool for the session".into(),
                    ));
                }
                Some(entry) => {
                    borril_kernel::check_resume(&entry.interaction, decision).map_err(refused)?;
                    map.remove(&proxy_key)
                }
                None => None,
            }
        };
        if let Some(entry) = proxied_entry {
            let _ = self.inner.claim_answer(
                instance_id,
                AnswerRecord {
                    interaction_id: interaction_id.to_string(),
                    turn_id: entry.parent_turn_id.clone(),
                    approved,
                    decision: decision.clone(),
                    by: answerer.by.clone(),
                    principal: answerer.principal.clone(),
                    idempotency_key: answerer.idempotency_key.clone(),
                },
            );
            self.inner.announce_answer(
                instance_id,
                &entry.parent_turn_id,
                interaction_id,
                approved,
                answers,
                &answerer,
            );
            let _ = entry.sender.send(decision.clone());
            return Ok(Answered::Proxied {
                turn_id: entry.parent_turn_id,
            });
        }

        let settled = |winner: AnswerRecord| {
            if let Some(key) = winner.idempotency_key.clone()
                && winner.idempotency_key == answerer.idempotency_key
            {
                if winner.decision == *decision {
                    Ok(Answered::Replayed {
                        turn_id: winner.turn_id,
                    })
                } else {
                    Err(RuntimeError::Store(StoreError::IdempotencyConflict {
                        instance_id: instance_id.canonical(),
                        idempotency_key: key,
                        turn_id: winner.turn_id,
                    }))
                }
            } else {
                Err(RuntimeError::AlreadyAnswered(Box::new(winner)))
            }
        };
        if let Some(winner) = self.inner.answer_of(instance_id, interaction_id) {
            return settled(winner);
        }
        let info = self.inner.store.inspect_instance(instance_id).await?;
        let pending = info
            .as_ref()
            .and_then(|info| info.suspended_interaction.as_ref());
        let Some((info, interaction)) = info
            .as_ref()
            .zip(pending)
            .filter(|(_, i)| i.interaction_id == interaction_id)
        else {
            if let Some(winner) = self.stored_answer(instance_id, interaction_id).await? {
                return settled(winner);
            }
            return Err(RuntimeError::InvalidResume {
                instance_id: instance_id.canonical(),
                interaction_id: interaction_id.to_string(),
                pending_interaction_id: pending.map(|i| i.interaction_id.clone()),
            });
        };
        borril_kernel::check_resume(interaction, decision).map_err(refused)?;
        let session_grant = if for_session {
            let tool = interaction
                .payload
                .get("tool_name")
                .and_then(|v| v.as_str())
                .filter(|_| interaction.kind == borril_kernel::TOOL_APPROVAL_KIND)
                .filter(|_| matches!(decision, ResumeDecision::Approve));
            match tool {
                Some(tool) => Some(tool.to_string()),
                None => {
                    return Err(refused(
                        "only an approval of a tool call can grant the tool for the session".into(),
                    ));
                }
            }
        } else {
            None
        };
        let turn_id = self
            .inner
            .store
            .suspended_turn_id(instance_id, interaction_id)
            .await?
            .unwrap_or_default();
        let record = AnswerRecord {
            interaction_id: interaction_id.to_string(),
            turn_id: turn_id.clone(),
            approved,
            decision: decision.clone(),
            by: answerer.by.clone(),
            principal: answerer.principal.clone(),
            idempotency_key: answerer.idempotency_key.clone(),
        };
        if let Err(winner) = self.inner.claim_answer(instance_id, record) {
            return settled(*winner);
        }
        if let Err(error) = self
            .settle_plan_approval(instance_id, info, decision, plan_exit)
            .await
        {
            self.inner.release_answer(instance_id, interaction_id);
            return Err(error);
        }
        self.inner.announce_answer(
            instance_id,
            &turn_id,
            interaction_id,
            approved,
            answers,
            &answerer,
        );
        Ok(Answered::Suspended {
            turn_id,
            session_grant,
        })
    }

    async fn stored_answer(
        &self,
        instance_id: &InstanceId,
        interaction_id: &str,
    ) -> Result<Option<AnswerRecord>, RuntimeError> {
        let found = self
            .inner
            .store
            .interaction_answer(instance_id, interaction_id)
            .await?;
        Ok(found.and_then(|rec| match rec.event {
            HostEvent::InteractionAnswered {
                turn_id,
                interaction_id: answered,
                approved,
                decision,
                by,
                principal,
                idempotency_key,
            } if answered == interaction_id => Some(AnswerRecord {
                interaction_id: answered,
                turn_id,
                approved,
                decision,
                by,
                principal,
                idempotency_key,
            }),
            _ => None,
        }))
    }

    /// Adds a message to the running turn, returning `true` when the model will read it there.
    ///
    /// A steer reaches the turn's next model call. A steer that arrives once the final answer
    /// is streaming makes the turn continue with one more call that reads it. `false` means
    /// nothing was added: no turn is running, the turn is suspended on an interaction (one
    /// whose steer policy is cancel is cancelled), or the turn is already committing. Send the
    /// text as a normal message then.
    ///
    /// # Errors
    ///
    /// Fails when the instance cannot be loaded.
    pub async fn steer(
        &self,
        instance_id: &InstanceId,
        content: impl Into<String>,
    ) -> Result<bool, RuntimeError> {
        self.steer_inner(
            instance_id,
            content.into(),
            crate::events::Origin::default(),
        )
        .await
    }

    /// Steers the running turn as [`steer`](Self::steer) does, naming the client that sent
    /// the steer, such as an attached terminal, in the
    /// [`AgentEvent::UserMessage`](crate::AgentEvent::UserMessage) every client sees.
    ///
    /// # Errors
    ///
    /// Fails when the instance cannot be loaded.
    pub async fn steer_as(
        &self,
        instance_id: &InstanceId,
        content: impl Into<String>,
        by: impl Into<String>,
    ) -> Result<bool, RuntimeError> {
        self.steer_from(instance_id, content, crate::events::Origin::by(by))
            .await
    }

    /// Steers the running turn as [`steer`](Self::steer) does, from `origin`: the label,
    /// end user and kind of connection that sent it, which every client sees in the
    /// [`AgentEvent::UserMessage`](crate::AgentEvent::UserMessage).
    ///
    /// # Errors
    ///
    /// Fails when the instance cannot be loaded.
    pub async fn steer_from(
        &self,
        instance_id: &InstanceId,
        content: impl Into<String>,
        origin: crate::events::Origin,
    ) -> Result<bool, RuntimeError> {
        self.steer_inner(instance_id, content.into(), origin).await
    }

    async fn steer_inner(
        &self,
        instance_id: &InstanceId,
        content: String,
        origin: crate::events::Origin,
    ) -> Result<bool, RuntimeError> {
        let content = self.inner.hygiene.mask_str(&content);
        let ts = now_epoch_ms();
        let sender = Some(match (&origin.by, origin.client) {
            (Some(by), _) => by.clone(),
            (None, true) => "a client".to_string(),
            (None, false) => "the host".to_string(),
        });
        let (tx, rx) = oneshot::channel();
        let reply: crate::actor::SteerReply = Arc::new(StdMutex::new(Some(tx)));
        let _ = self
            .inner
            .send_command_with_retry(instance_id, move |guard| ActorCommand::Steer {
                steer: SteerMessage {
                    content: content.clone(),
                    timestamp_ms: ts,
                    seq: 0,
                    sender: sender.clone(),
                },
                origin: origin.clone(),
                reply: reply.clone(),
                _residency_guard: guard,
            })
            .await?;
        Ok(rx.await.unwrap_or(false))
    }

    /// Adds a notice to the instance's history for the model to read as a system notice.
    ///
    /// Use it to tell the model about something that happened outside its calls, such as
    /// background work finishing. The model reads the notice at its next call: in the running
    /// turn, or at the start of the next turn when the instance is idle. A notice never starts
    /// a turn, never reads as a message from the user, and is cut to
    /// [`MAX_HOST_NOTICE_BYTES`](borril_kernel::MAX_HOST_NOTICE_BYTES). A notice that arrives
    /// while a turn runs or waits on an approval is kept in this runtime's memory, also while
    /// the waiting instance hibernates, until a model call reads it or the turn ends, so a
    /// restart in between loses it. Returns once the notice is stored or queued.
    ///
    /// # Errors
    ///
    /// Fails when the instance cannot be loaded.
    pub async fn notify(
        &self,
        instance_id: &InstanceId,
        text: impl Into<String>,
    ) -> Result<(), RuntimeError> {
        let notice = borril_kernel::HostNotice::new(text, now_epoch_ms());
        let (tx, rx) = oneshot::channel();
        let reply: crate::actor::SteerReply = Arc::new(StdMutex::new(Some(tx)));
        self.inner
            .send_command_with_retry(instance_id, move |guard| ActorCommand::Notice {
                notice: notice.clone(),
                reply: reply.clone(),
                _residency_guard: guard,
            })
            .await?;
        let _ = rx.await;
        Ok(())
    }

    pub(crate) async fn deliver_notebook_diff(
        &self,
        instance_id: &InstanceId,
        diff: borril_kernel::NotebookDiff,
    ) -> Result<(), RuntimeError> {
        let (tx, rx) = oneshot::channel();
        let reply: crate::actor::SteerReply = Arc::new(StdMutex::new(Some(tx)));
        match self
            .inner
            .send_command_to_existing(instance_id, move |guard| ActorCommand::NotebookDiff {
                diff: diff.clone(),
                reply: reply.clone(),
                _residency_guard: guard,
            })
            .await
        {
            Ok(_) => {
                let _ = rx.await;
                Ok(())
            }
            Err(RuntimeError::NotFound(_)) => Ok(()),
            Err(err) => Err(err),
        }
    }

    /// Replaces the instance's older history with a summary now, instead of waiting for the
    /// context to fill.
    ///
    /// `instructions` are added to the summary prompt, for example what to keep. The recent
    /// turns stay verbatim, as with automatic compaction. If a turn is running, the summary
    /// starts when it ends. If a summary is already being written, the request waits for that
    /// one (`joined` in the report) and never starts a second.
    ///
    /// # Errors
    ///
    /// Fails with [`RuntimeError::NotFound`] when the instance has never been used, and fails
    /// when it is suspended on an interaction, cannot be loaded, or is unloaded before the
    /// summary finishes.
    pub async fn compact(
        &self,
        instance_id: &InstanceId,
        instructions: Option<String>,
    ) -> Result<CompactionReport, RuntimeError> {
        if !self.is_resident(instance_id).await
            && !self.inner.store.instance_exists(instance_id).await?
        {
            return Err(RuntimeError::NotFound(instance_id.canonical()));
        }
        let (tx, rx) = oneshot::channel();
        let reply: crate::actor::CompactReply = Arc::new(StdMutex::new(Some(tx)));
        let _ = self
            .inner
            .send_command_with_retry(instance_id, move |guard| ActorCommand::Compact {
                instructions: instructions.clone(),
                reply: reply.clone(),
                _residency_guard: guard,
            })
            .await?;
        match rx.await {
            Ok(Ok(report)) => Ok(report),
            Ok(Err(detail)) => Err(RuntimeError::Validation(detail)),
            Err(_) => Err(RuntimeError::Validation(format!(
                "instance '{}' was unloaded before the compaction finished",
                instance_id.canonical()
            ))),
        }
    }

    /// Empties what the model sees of a conversation, so the next message starts afresh.
    ///
    /// Nothing is deleted: memories, the core profile, notebook documents, schedules and the
    /// chosen model and mode stay, and the earlier messages stay in history and exports. The
    /// cleared turns can't be undone. Returns `false` when there was nothing to clear.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::HeadMoveRefused`] when a turn is running or waiting for an
    /// approval, messages are queued, or a compaction the host asked for is running.
    pub async fn clear(&self, instance_id: &InstanceId) -> Result<bool, RuntimeError> {
        if !self.is_resident(instance_id).await
            && !self.inner.store.instance_exists(instance_id).await?
        {
            return Ok(false);
        }
        let (tx, rx) = oneshot::channel();
        let reply: crate::actor::ClearReply = Arc::new(StdMutex::new(Some(tx)));
        let _ = self
            .inner
            .send_command_with_retry(instance_id, move |guard| ActorCommand::Clear {
                reply: reply.clone(),
                _residency_guard: guard,
            })
            .await?;
        rx.await.unwrap_or_else(|_| {
            Err(RuntimeError::Validation(format!(
                "instance '{}' was unloaded before it was cleared",
                instance_id.canonical()
            )))
        })
    }

    async fn head_move(
        &self,
        instance_id: &InstanceId,
        request: crate::actor::HeadMoveRequest,
    ) -> Result<(borril_kernel::HeadMoveReport, EventSubscription), RuntimeError> {
        let (tx, rx) = oneshot::channel();
        let reply: crate::actor::HeadMoveReply = Arc::new(StdMutex::new(Some(tx)));
        let events = self
            .inner
            .send_command_with_retry(instance_id, move |guard| ActorCommand::HeadMove {
                request: request.clone(),
                reply: reply.clone(),
                _residency_guard: guard,
            })
            .await?;
        match rx.await {
            Ok(Ok(report)) => Ok((report, events)),
            Ok(Err(err)) => Err(err),
            Err(_) => Err(RuntimeError::Validation(format!(
                "instance '{}' was unloaded before the change was made",
                instance_id.canonical()
            ))),
        }
    }

    /// Takes back the last `turns` turns of a conversation, as if they had not happened.
    ///
    /// The turns stay stored and hidden: the model no longer sees them, history leaves them
    /// out, and export marks them. Side effects they had stay, such as tools that ran, profile
    /// and memory writes, schedules and subagents. The report lists the tool calls and profile
    /// writes so a UI can warn about them. Subscribers get `TurnsUndone`. [`redo`](Self::redo) brings the turns back until the next message.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::HeadMoveRefused`] when a turn is running or waiting for an
    /// approval, messages are queued, a compaction the host asked for is running, fewer turns
    /// can be undone, or a turn is part of a compaction summary.
    pub async fn undo(
        &self,
        instance_id: &InstanceId,
        turns: u32,
    ) -> Result<borril_kernel::HeadMoveReport, RuntimeError> {
        self.head_move(instance_id, crate::actor::HeadMoveRequest::Undo { turns })
            .await
            .map(|(report, _)| report)
    }

    /// Brings back the turns the last [`undo`](Self::undo) took back.
    ///
    /// Possible until the next message or compaction. Subscribers get `TurnsRedone`.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::HeadMoveRefused`] when there is nothing to redo, a turn is
    /// running or waiting for an approval, or messages are queued.
    pub async fn redo(
        &self,
        instance_id: &InstanceId,
    ) -> Result<borril_kernel::HeadMoveReport, RuntimeError> {
        self.head_move(instance_id, crate::actor::HeadMoveRequest::Redo)
            .await
            .map(|(report, _)| report)
    }

    /// Replaces an earlier user message and runs the conversation again from there.
    ///
    /// Hides the turn of `replaces_turn_id` and every turn after it, then runs `payload` as a
    /// new turn. The two happen in one write, so a crash or a concurrent message never leaves
    /// one without the other. The hidden turns cannot be redone. Side effects are kept as
    /// with [`undo`](Self::undo).
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::HeadMoveRefused`] for the same reasons as `undo`, and when the
    /// turn has no visible user message, and [`RuntimeError::DailySpendLimitReached`] before
    /// hiding anything when the user is at their daily spend cap.
    pub async fn edit(
        &self,
        instance_id: &InstanceId,
        replaces_turn_id: &str,
        port_id: impl Into<String>,
        payload: Value,
        attachments: Vec<ContentPart>,
        host_truth: Option<Value>,
    ) -> Result<EditHandle, RuntimeError> {
        self.edit_from(
            instance_id,
            replaces_turn_id,
            port_id,
            payload,
            attachments,
            host_truth,
            crate::events::Origin::default(),
        )
        .await
    }

    /// Replaces an earlier user message as [`edit`](Self::edit) does, from `origin`: the
    /// label, end user and kind of connection that sent the new one, which history and the
    /// [`AgentEvent::UserMessage`](crate::AgentEvent::UserMessage) name.
    ///
    /// # Errors
    ///
    /// The errors of [`edit`](Self::edit).
    #[allow(clippy::too_many_arguments)]
    pub async fn edit_from(
        &self,
        instance_id: &InstanceId,
        replaces_turn_id: &str,
        port_id: impl Into<String>,
        payload: Value,
        attachments: Vec<ContentPart>,
        host_truth: Option<Value>,
        origin: crate::events::Origin,
    ) -> Result<EditHandle, RuntimeError> {
        let envelope = self.inner.hygiene.mask_envelope(Envelope {
            turn_id: format!("turn_{}", Uuid::new_v4().simple()),
            port_id: port_id.into(),
            sender: SenderRef::Host,
            payload,
            attachments,
            host_truth,
            timestamp_ms: now_epoch_ms(),
            preamble: Vec::new(),
            provenance: borril_kernel::Provenance {
                by: origin.by,
                principal: origin.principal,
                client: origin.client,
                ..Default::default()
            },
        });
        let turn_id = envelope.turn_id.clone();
        self.inner
            .check_daily_spend(instance_id, now_epoch_ms())
            .await?;
        let (undone, events) = self
            .head_move(
                instance_id,
                crate::actor::HeadMoveRequest::Edit {
                    replaces_turn_id: replaces_turn_id.to_string(),
                    envelope: Box::new(envelope),
                },
            )
            .await?;
        if let Err(error) = self
            .inner
            .send_command_with_retry(instance_id, |guard| ActorCommand::MailboxWake {
                _residency_guard: guard,
            })
            .await
        {
            stored_but_not_woken(instance_id, &turn_id, error)?;
        }
        Ok(EditHandle {
            undone,
            dispatch: DispatchHandle {
                turn_id,
                queued_position: 0,
                deduplicated: false,
                events,
            },
        })
    }

    async fn file_checkpoints(
        &self,
        instance_id: &InstanceId,
    ) -> Result<Arc<dyn crate::FileCheckpoints>, RuntimeError> {
        let entry = self.inner.template_entry(&instance_id.template_id).await?;
        entry.checkpoints.clone().ok_or_else(|| {
            crate::CheckpointError::Unavailable(format!(
                "agent '{}' enables no plugin that keeps file checkpoints",
                instance_id.template_id
            ))
            .into()
        })
    }

    /// Lists the turns of a conversation whose files can be restored, oldest first.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Checkpoint`] with [`CheckpointError::Unavailable`] when the
    /// agent enables no plugin that keeps file checkpoints, or they can't work here, for
    /// example without `git`.
    ///
    /// [`CheckpointError::Unavailable`]: crate::CheckpointError::Unavailable
    pub async fn list_checkpoints(
        &self,
        instance_id: &InstanceId,
    ) -> Result<Vec<crate::CheckpointInfo>, RuntimeError> {
        Ok(self
            .file_checkpoints(instance_id)
            .await?
            .list(instance_id)
            .await?)
    }

    /// Puts the project's files back to a checkpoint, or with `dry_run` reports what that
    /// would change.
    ///
    /// Undo, redo and edit move only the conversation. Call this afterwards, once the user
    /// agrees, with `to: None` to make the files match the new head. Only files the agent
    /// changed are touched. A file that also changed outside the agent since its last turn
    /// is a conflict, and nothing is restored while any remain unless each is listed in
    /// `force`. A file the agent did not create is never deleted.
    ///
    /// An edit starts its new turn at once, so to restore before an edit, call this first
    /// with [`CheckpointTarget::before`](crate::CheckpointTarget::before) the edited turn.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::RestoreWhileBusy`] when a turn is running or waiting for an
    /// answer, and [`RuntimeError::Checkpoint`] when there is no such checkpoint or
    /// checkpoints are unavailable.
    pub async fn restore_files(
        &self,
        instance_id: &InstanceId,
        request: crate::RestoreRequest,
    ) -> Result<crate::RestorePlan, RuntimeError> {
        let checkpoints = self.file_checkpoints(instance_id).await?;
        if !request.dry_run
            && let Some(info) = self.inspect(instance_id).await?
            && (info.active_turn.is_some() || info.suspended_interaction.is_some())
        {
            return Err(RuntimeError::RestoreWhileBusy(instance_id.canonical()));
        }
        Ok(checkpoints.restore(instance_id, request).await?)
    }

    /// Cancels `turn_id` when it is running, suspended or queued, and returns whether it was.
    ///
    /// A running or suspended turn is cancelled as [`cancel`](Self::cancel) cancels it; a
    /// queued one is removed before it starts, and whoever follows it gets a live
    /// [`HostEvent::TurnFinished`] with [`FailureCode::Cancelled`], which is not stored. Any
    /// other turn, such as one that already
    /// finished, is left alone and the instance's running turn is not touched.
    ///
    /// # Errors
    ///
    /// Fails when the store cannot be read or written.
    pub async fn cancel_turn(
        &self,
        instance_id: &InstanceId,
        turn_id: &str,
        scope: CancelScope,
    ) -> Result<bool, RuntimeError> {
        if let Some(info) = self.inspect(instance_id).await? {
            let running = info
                .active_turn
                .as_ref()
                .is_some_and(|turn| turn.turn_id == turn_id);
            let suspended = match &info.suspended_interaction {
                Some(waiting) => {
                    self.inner
                        .store
                        .suspended_turn_id(instance_id, &waiting.interaction_id)
                        .await?
                }
                None => None,
            };
            if running || suspended.as_deref() == Some(turn_id) {
                self.cancel(instance_id, scope).await;
                return Ok(true);
            }
        }
        if self
            .inner
            .store
            .remove_queued_turn(instance_id, turn_id)
            .await?
        {
            self.inner
                .emit_live_host_event(
                    instance_id,
                    HostEvent::TurnFinished {
                        turn_id: turn_id.to_string(),
                        outcome: TurnOutcome::Failed {
                            code: FailureCode::Cancelled,
                            detail: "cancelled before it started".into(),
                            usage: TokenUsage::default(),
                        },
                        cost: Some(TurnCost::default()),
                    },
                )
                .await;
            return Ok(true);
        }
        Ok(self.cancel_starting_turn(instance_id, turn_id, scope).await)
    }

    async fn cancel_starting_turn(
        &self,
        instance_id: &InstanceId,
        turn_id: &str,
        scope: CancelScope,
    ) -> bool {
        let ctrl_tx = {
            let _inst_lock = self.inner.acquire_instance_lock(instance_id).await;
            let map = self.inner.residents.read().await;
            map.get(&instance_id.canonical())
                .map(|entry| entry.ctrl_tx.clone())
        };
        let Some(ctrl_tx) = ctrl_tx else {
            return false;
        };
        let (reply, running) = tokio::sync::oneshot::channel();
        let _ = ctrl_tx.send(ActorControlCommand::CancelTurn {
            turn_id: turn_id.to_string(),
            scope,
            reply,
        });
        let cancelled = matches!(
            tokio::time::timeout(CANCEL_REPLY_TIMEOUT, running).await,
            Ok(Ok(true))
        );
        if cancelled && scope == CancelScope::Tree {
            self.inner.cancel_children_of(instance_id);
        }
        cancelled
    }

    pub async fn cancel(&self, instance_id: &InstanceId, scope: CancelScope) {
        if scope == CancelScope::Tree {
            self.inner.cancel_children_of(instance_id);
        }

        let ctrl_tx = {
            let map = self.inner.residents.read().await;
            map.get(&instance_id.canonical())
                .map(|entry| entry.ctrl_tx.clone())
        };

        if let Some(tx) = ctrl_tx {
            let _ = tx.send(ActorControlCommand::Cancel {
                reason: CancelReason::UserStop { scope },
            });
            return;
        }

        let _inst_lock = self.inner.acquire_instance_lock(instance_id).await;
        let ctrl_tx = {
            let map = self.inner.residents.read().await;
            map.get(&instance_id.canonical())
                .map(|entry| entry.ctrl_tx.clone())
        };
        if let Some(tx) = ctrl_tx {
            let _ = tx.send(ActorControlCommand::Cancel {
                reason: CancelReason::UserStop { scope },
            });
            return;
        }
        let _ = self
            .inner
            .store
            .cancel_suspended_instance(instance_id, "cancelled while suspended", now_epoch_ms())
            .await;
    }

    pub async fn resume_with_meta(
        &self,
        instance_id: &InstanceId,
        interaction_id: impl Into<String>,
        decision: ResumeDecision,
    ) -> Result<ResumeHandle, RuntimeError> {
        self.resume_inner(
            instance_id,
            interaction_id.into(),
            decision,
            None,
            borril_kernel::Answerer::default(),
        )
        .await
    }

    /// Answers a suspended turn as [`resume_with_meta`](Self::resume_with_meta) does, naming
    /// who answered.
    ///
    /// Every subscriber of the instance gets [`AgentEvent::InteractionAnswered`] with `by`,
    /// so a client that also showed the question can say who answered it. The first valid
    /// answer wins; a later answer to the same question fails.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::InvalidResume`] when the turn is not waiting on that
    /// interaction, including when another answer already resumed it.
    pub async fn resume_as(
        &self,
        instance_id: &InstanceId,
        interaction_id: impl Into<String>,
        decision: ResumeDecision,
        by: impl Into<String>,
    ) -> Result<ResumeHandle, RuntimeError> {
        self.resume_with(
            instance_id,
            interaction_id,
            decision,
            borril_kernel::Answerer {
                by: Some(by.into()),
                ..Default::default()
            },
        )
        .await
    }

    /// Answers a suspended turn as [`resume_as`](Self::resume_as) does, naming who answered
    /// with `answerer`: its label, the end user it acted for and an idempotency key.
    ///
    /// The answer is stored with the instance's durable events. A retry that carries the
    /// winning answer's idempotency key and the same decision returns its turn with
    /// [`ResumeHandle::replayed`] set and changes nothing, however long ago the answer won.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::AlreadyAnswered`] with the winning answer when another answer
    /// already resumed the interaction, [`StoreError::IdempotencyConflict`] inside
    /// [`RuntimeError::Store`] when the winning answer carried the same idempotency key with
    /// a different decision, and [`RuntimeError::InvalidResume`] when the turn is not waiting
    /// on it.
    pub async fn resume_with(
        &self,
        instance_id: &InstanceId,
        interaction_id: impl Into<String>,
        decision: ResumeDecision,
        answerer: borril_kernel::Answerer,
    ) -> Result<ResumeHandle, RuntimeError> {
        self.resume_inner(instance_id, interaction_id.into(), decision, None, answerer)
            .await
    }

    /// Approves the tool call a suspended turn waits on and lets the session call that tool
    /// again without asking, naming who answered with `answerer`.
    ///
    /// The tool comes from the pending approval itself. The grant is made only once this
    /// answer has won, before the turn resumes, and is taken back when resuming fails. It
    /// lives in memory: a restart or a changed tool definition asks again.
    ///
    /// # Errors
    ///
    /// Returns what [`resume_with`](Self::resume_with) returns, and
    /// [`RuntimeError::Validation`] when the interaction is not the session's own approval of
    /// a tool call.
    pub async fn resume_for_session_with(
        &self,
        instance_id: &InstanceId,
        interaction_id: impl Into<String>,
        answerer: borril_kernel::Answerer,
    ) -> Result<ResumeHandle, RuntimeError> {
        let (turn_id, events, _, replayed) = self
            .resume_events_inner(
                instance_id,
                interaction_id.into(),
                ResumeDecision::Approve,
                None,
                answerer,
                true,
            )
            .await?;
        Ok(ResumeHandle {
            turn_id,
            events,
            replayed,
        })
    }

    /// Answers the dialog a suspended turn waits on, and lets the turn go on.
    ///
    /// A question the model asked with `ask_user` takes answers that fit its dialog, and they
    /// become the call's result; they never approve a call or end plan mode. A tool or plan
    /// approval takes the answer to its own dialog, from [`interaction_dialog`]: approve,
    /// approve and add the suggested rule to the conversation (tool approvals only), or
    /// reject, with free text as the reason. As with [`resume_as`](Self::resume_as), the
    /// first valid answer wins.
    ///
    /// [`interaction_dialog`]: borril_kernel::interaction_dialog
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::InvalidResume`] when the turn is not waiting on that
    /// interaction, and [`RuntimeError::Validation`] when the answers don't fit the dialog or
    /// the interaction has none.
    pub async fn answer(
        &self,
        instance_id: &InstanceId,
        interaction_id: impl Into<String>,
        answers: Vec<borril_kernel::DialogAnswer>,
    ) -> Result<ResumeHandle, RuntimeError> {
        self.answer_inner(
            instance_id,
            interaction_id.into(),
            answers,
            borril_kernel::Answerer::default(),
        )
        .await
    }

    /// Answers a dialog as [`answer`](Self::answer) does, naming who answered as
    /// [`resume_as`](Self::resume_as) does.
    ///
    /// # Errors
    ///
    /// Returns what [`answer`](Self::answer) returns.
    pub async fn answer_as(
        &self,
        instance_id: &InstanceId,
        interaction_id: impl Into<String>,
        answers: Vec<borril_kernel::DialogAnswer>,
        by: impl Into<String>,
    ) -> Result<ResumeHandle, RuntimeError> {
        self.answer_with(
            instance_id,
            interaction_id,
            answers,
            borril_kernel::Answerer {
                by: Some(by.into()),
                ..Default::default()
            },
        )
        .await
    }

    /// Answers a dialog as [`answer`](Self::answer) does, naming who answered as
    /// [`resume_with`](Self::resume_with) does.
    ///
    /// # Errors
    ///
    /// Returns what [`answer`](Self::answer) and [`resume_with`](Self::resume_with) return.
    pub async fn answer_with(
        &self,
        instance_id: &InstanceId,
        interaction_id: impl Into<String>,
        answers: Vec<borril_kernel::DialogAnswer>,
        answerer: borril_kernel::Answerer,
    ) -> Result<ResumeHandle, RuntimeError> {
        self.answer_inner(instance_id, interaction_id.into(), answers, answerer)
            .await
    }

    async fn answer_inner(
        &self,
        instance_id: &InstanceId,
        interaction_id: String,
        answers: Vec<borril_kernel::DialogAnswer>,
        answerer: borril_kernel::Answerer,
    ) -> Result<ResumeHandle, RuntimeError> {
        if let Some(winner) = self.inner.answer_of(instance_id, &interaction_id) {
            return self
                .resume_inner(instance_id, interaction_id, winner.decision, None, answerer)
                .await;
        }
        let (decision, added) = self
            .dialog_decision(instance_id, &interaction_id, answers)
            .await?;
        let resumed = self
            .resume_inner(instance_id, interaction_id, decision, None, answerer)
            .await;
        if resumed.is_err() {
            self.drop_added_rule(instance_id, added).await;
        }
        resumed
    }

    pub(crate) async fn drop_added_rule(
        &self,
        instance_id: &InstanceId,
        added: Option<borril_kernel::PermissionRule>,
    ) {
        if let Some(rule) = added {
            let _ = self
                .remove_permission_rule(instance_id, borril_kernel::RuleScope::Conversation, &rule)
                .await;
        }
    }

    pub(crate) async fn dialog_decision(
        &self,
        instance_id: &InstanceId,
        interaction_id: &str,
        answers: Vec<borril_kernel::DialogAnswer>,
    ) -> Result<(ResumeDecision, Option<borril_kernel::PermissionRule>), RuntimeError> {
        let proxied = {
            let map = self
                .inner
                .proxied_interactions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.get(&(instance_id.canonical(), interaction_id.to_string()))
                .map(|e| e.interaction.clone())
        };
        let interaction = match proxied {
            Some(interaction) => interaction,
            None => self
                .inner
                .store
                .inspect_instance(instance_id)
                .await?
                .and_then(|info| info.suspended_interaction)
                .filter(|i| i.interaction_id == interaction_id)
                .ok_or_else(|| RuntimeError::InvalidResume {
                    instance_id: instance_id.canonical(),
                    interaction_id: interaction_id.to_string(),
                    pending_interaction_id: None,
                })?,
        };
        if !borril_kernel::is_approval_kind(&interaction.kind) {
            return Ok((ResumeDecision::Answer { answers }, None));
        }
        let choice = borril_kernel::approval_choice(&interaction, &answers)
            .map_err(RuntimeError::Validation)?;
        Ok(match choice {
            borril_kernel::ApprovalChoice::Approve => (ResumeDecision::Approve, None),
            borril_kernel::ApprovalChoice::ApproveAlways => {
                let mut added = None;
                if interaction.kind != borril_kernel::PLAN_APPROVAL_KIND
                    && let Some(rule) = self.suggested_rule(instance_id, &interaction).await
                    && self
                        .add_permission_rule(
                            instance_id,
                            borril_kernel::RuleScope::Conversation,
                            rule.clone(),
                        )
                        .await?
                {
                    added = Some(rule);
                }
                (ResumeDecision::Approve, added)
            }
            borril_kernel::ApprovalChoice::Reject(reason) => (
                ResumeDecision::Reject {
                    source: borril_kernel::DenialSource::User,
                    reason,
                },
                None,
            ),
        })
    }

    /// Approves a plan as [`approve_plan`](Self::approve_plan) does, naming who answered as
    /// [`resume_as`](Self::resume_as) does.
    ///
    /// # Errors
    ///
    /// Returns what [`approve_plan`](Self::approve_plan) returns.
    pub async fn approve_plan_as(
        &self,
        instance_id: &InstanceId,
        interaction_id: impl Into<String>,
        mode: Option<PermissionMode>,
        by: impl Into<String>,
    ) -> Result<ResumeHandle, RuntimeError> {
        self.approve_plan_with(
            instance_id,
            interaction_id,
            mode,
            borril_kernel::Answerer {
                by: Some(by.into()),
                ..Default::default()
            },
        )
        .await
    }

    /// Approves a plan as [`approve_plan`](Self::approve_plan) does, naming who answered as
    /// [`resume_with`](Self::resume_with) does.
    ///
    /// # Errors
    ///
    /// Returns what [`approve_plan`](Self::approve_plan) and
    /// [`resume_with`](Self::resume_with) return.
    pub async fn approve_plan_with(
        &self,
        instance_id: &InstanceId,
        interaction_id: impl Into<String>,
        mode: Option<PermissionMode>,
        answerer: borril_kernel::Answerer,
    ) -> Result<ResumeHandle, RuntimeError> {
        validate_plan_exit_mode(mode)?;
        self.resume_inner(
            instance_id,
            interaction_id.into(),
            ResumeDecision::Approve,
            Some(mode),
            answerer,
        )
        .await
    }

    /// Approves a plan the model presented with `propose_plan`, ends plan mode and lets the
    /// turn go on.
    ///
    /// The session moves to `mode`, or with `None` follows its template again, or `ask` when
    /// the template's own mode is plan. Only a host or a person can end plan mode this way;
    /// the model can't. An ordinary approval of the plan does the same as `None`, and a
    /// rejection keeps plan mode and gives the model the reason.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::InvalidResume`] when the session is not in plan mode or not
    /// waiting on that plan approval, [`RuntimeError::Validation`] when `mode` is plan, or `allow_all` in
    /// production without confirmation, and the errors of
    /// [`set_permission_mode`](Self::set_permission_mode).
    pub async fn approve_plan(
        &self,
        instance_id: &InstanceId,
        interaction_id: impl Into<String>,
        mode: Option<PermissionMode>,
    ) -> Result<ResumeHandle, RuntimeError> {
        validate_plan_exit_mode(mode)?;
        self.resume_inner(
            instance_id,
            interaction_id.into(),
            ResumeDecision::Approve,
            Some(mode),
            borril_kernel::Answerer::default(),
        )
        .await
    }

    async fn settle_plan_approval(
        &self,
        instance_id: &InstanceId,
        info: &crate::store::InstanceInspection,
        decision: &ResumeDecision,
        plan_exit: Option<Option<PermissionMode>>,
    ) -> Result<(), RuntimeError> {
        let Some(interaction) = info.suspended_interaction.as_ref() else {
            return Ok(());
        };
        let plan_approval = interaction.kind == crate::plan::PLAN_APPROVAL_KIND
            && self.permission_mode(instance_id).await? == PermissionMode::Plan;
        if plan_exit.is_some() && !plan_approval {
            return Err(RuntimeError::InvalidResume {
                instance_id: instance_id.canonical(),
                interaction_id: interaction.interaction_id.clone(),
                pending_interaction_id: Some(interaction.interaction_id.clone()),
            });
        }
        if plan_approval
            && matches!(
                decision,
                ResumeDecision::Approve | ResumeDecision::Edit { .. }
            )
        {
            self.leave_plan_mode(instance_id, plan_exit.flatten())
                .await?;
        }
        Ok(())
    }

    async fn leave_plan_mode(
        &self,
        instance_id: &InstanceId,
        mode: Option<PermissionMode>,
    ) -> Result<(), RuntimeError> {
        let mode = match mode {
            Some(mode) => Some(mode),
            None if self.template_permission_mode(&instance_id.template_id)
                == PermissionMode::Plan =>
            {
                Some(PermissionMode::Ask)
            }
            None => None,
        };
        self.set_permission_mode(instance_id, mode).await
    }

    async fn resume_inner(
        &self,
        instance_id: &InstanceId,
        interaction_id: String,
        decision: ResumeDecision,
        plan_exit: Option<Option<PermissionMode>>,
        answerer: borril_kernel::Answerer,
    ) -> Result<ResumeHandle, RuntimeError> {
        let (turn_id, events, _, replayed) = self
            .resume_events_inner(
                instance_id,
                interaction_id,
                decision,
                plan_exit,
                answerer,
                false,
            )
            .await?;
        Ok(ResumeHandle {
            turn_id,
            events,
            replayed,
        })
    }

    pub async fn resume(
        &self,
        instance_id: &InstanceId,
        interaction_id: impl Into<String>,
        decision: ResumeDecision,
    ) -> Result<EventSubscription, RuntimeError> {
        Ok(self
            .resume_with_meta(instance_id, interaction_id, decision)
            .await?
            .events)
    }

    /// Reads an instance's stored state, live turn, context size, cache expiry and usage
    /// without loading it.
    ///
    /// Returns `None` when the instance does not exist. `context` is only measured while the
    /// instance is loaded.
    ///
    /// # Errors
    ///
    /// Fails when the store cannot be read.
    pub async fn inspect(
        &self,
        instance_id: &InstanceId,
    ) -> Result<Option<InstanceInspection>, RuntimeError> {
        let key = instance_id.canonical();
        let mut info = loop {
            let was_loaded = self.inner.residents.read().await.contains_key(&key);
            let mut row = self.inner.store.inspect_instance(instance_id).await?;
            let map = self.inner.residents.read().await;
            let entry = map.get(&key);
            if let (Some(entry), Some(row)) = (entry, row.as_mut()) {
                entry.fill_inspection(row);
            }
            if entry.is_some() || !was_loaded {
                break row;
            }
        };
        if let Some(ref mut i) = info {
            i.active_subagents = self.active_subagent_count_for(instance_id);
            self.fill_model_and_cache_expiry(i).await;
        }
        Ok(info)
    }

    async fn fill_model_and_cache_expiry(&self, info: &mut InstanceInspection) {
        let Ok(entry) = self.inner.template_entry(&info.template_id).await else {
            return;
        };
        let model = info
            .model_override
            .clone()
            .filter(|choice| crate::models::is_allowed(&entry.spec, choice))
            .unwrap_or_else(|| entry.spec.model_policy.primary.clone());
        info.model = Some(model.clone());
        let Some(last_call) = info.last_model_call.clone() else {
            return;
        };
        let Some(provider) = self
            .inner
            .providers
            .read()
            .await
            .get(&model.provider)
            .cloned()
        else {
            return;
        };
        if last_call.provider != provider.id() || last_call.model != model.model {
            return;
        }
        let caps = provider.capabilities(&model.model);
        let ttl_secs = caps
            .idle_compaction_ttl_secs
            .unwrap_or(caps.default_cache_ttl_secs);
        info.prompt_cache_expires_at_ms = Some(
            last_call
                .started_at_ms
                .saturating_add(u64::from(ttl_secs) * 1_000),
        );
    }

    pub async fn list_instances(
        &self,
        query: &InstanceListQuery,
        resident_only: bool,
    ) -> Result<Vec<InstanceInspection>, RuntimeError> {
        if resident_only {
            let resident_entries: Vec<(InstanceId, Option<crate::store::LiveTurnStatus>)> = {
                let res_map = self.inner.residents.read().await;
                res_map
                    .iter()
                    .filter_map(|(canonical, entry)| {
                        let (tpl, key) = canonical.split_once(':')?;
                        if query
                            .template_id
                            .as_ref()
                            .is_some_and(|filter| filter != tpl)
                            || query.key.as_deref().is_some_and(|k| k != key)
                        {
                            return None;
                        }
                        let live = entry
                            .live_turn
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .clone();
                        Some((InstanceId::new(tpl, key), live))
                    })
                    .collect()
            };
            let mut rows = Vec::with_capacity(resident_entries.len());
            for (id, live_turn) in resident_entries {
                if let Some(scope) = &query.scope
                    && !scope.admits(&self.session_key(&id).await?)
                {
                    continue;
                }
                if let Some(mut info) = self.inner.store.inspect_instance(&id).await? {
                    if query
                        .lifecycle
                        .as_ref()
                        .is_some_and(|lc| info.lifecycle != *lc)
                    {
                        continue;
                    }
                    info.resident = true;
                    info.active_turn = live_turn;
                    rows.push(info);
                }
            }
            rows.sort_by(|a, b| {
                b.last_active_at_ms
                    .cmp(&a.last_active_at_ms)
                    .then_with(|| a.instance_id.cmp(&b.instance_id))
            });
            let limit = if query.limit == 0 {
                100
            } else {
                query.limit.min(500)
            };
            let mut out: Vec<InstanceInspection> =
                rows.into_iter().skip(query.offset).take(limit).collect();
            self.decorate_rows(&mut out).await;
            return Ok(out);
        }

        let mut rows = self.inner.store.list_instances(query).await?;
        self.decorate_rows(&mut rows).await;
        Ok(rows)
    }

    async fn decorate_rows(&self, rows: &mut [InstanceInspection]) {
        {
            let res_map = self.inner.residents.read().await;
            for row in rows.iter_mut() {
                if let Some(entry) = res_map.get(&row.instance_id) {
                    entry.fill_inspection(row);
                }
                if let Some((tpl, key)) = row.instance_id.split_once(':') {
                    row.active_subagents =
                        self.active_subagent_count_for(&InstanceId::new(tpl, key));
                }
            }
        }
        for row in rows.iter_mut() {
            self.fill_model_and_cache_expiry(row).await;
        }
    }

    /// Returns the key of the session `instance_id` belongs to: its own key, or for a
    /// subagent's instance the key of the root session that spawned it.
    ///
    /// # Errors
    ///
    /// Fails when the store cannot be read.
    pub async fn session_key(&self, instance_id: &InstanceId) -> Result<String, RuntimeError> {
        if let Some(record) = self.inner.store.subagent(&instance_id.key).await?
            && record.template_id == instance_id.template_id
            && let Some((_, key)) = record.root_id.split_once(':')
        {
            return Ok(key.to_string());
        }
        Ok(instance_id.key.clone())
    }

    pub async fn list_frame_entries(
        &self,
        instance_id: &InstanceId,
        after_seq: u64,
        limit: usize,
    ) -> Result<Vec<FrameEntry>, RuntimeError> {
        Ok(self
            .inner
            .store
            .list_frame_entries(instance_id, after_seq, limit)
            .await?)
    }

    /// Masks credentials in the user's messages, steers and text attachments in `entries`, as
    /// [`AgentEvent::UserMessage`] masks them live, with [`OutputHygiene::mask_str`].
    ///
    /// For showing history to someone other than the host, such as an attached terminal, so
    /// that replaying history never shows what the live view hid. Other entries are already
    /// redacted when they are stored.
    pub fn redact_user_messages(&self, entries: &mut [FrameEntry]) {
        let hygiene = &self.inner.hygiene;
        for entry in entries {
            entry.metadata.carried = None;
            match &mut entry.kind {
                borril_kernel::FrameEntryKind::UserInput {
                    payload,
                    attachments,
                    ..
                } => {
                    *payload = hygiene.mask_value(std::mem::take(payload));
                    for part in attachments {
                        if let borril_kernel::ContentPart::Text { text } = part {
                            *text = hygiene.mask_str(text);
                        }
                    }
                }
                borril_kernel::FrameEntryKind::SystemNotice { text } if entry.metadata.is_steer => {
                    *text = hygiene.mask_str(text);
                }
                _ => {}
            }
        }
    }

    pub async fn query_traces(&self, query: &TraceQuery) -> Result<Vec<TraceRecord>, RuntimeError> {
        Ok(self.inner.store.query_traces(query).await?)
    }

    pub async fn metrics_summary(
        &self,
        query: &MetricsQuery,
    ) -> Result<MetricsSummary, RuntimeError> {
        Ok(self.inner.store.metrics_summary(query).await?)
    }

    pub async fn load_artifact(
        &self,
        artifact_id: &str,
    ) -> Result<Option<ArtifactRecord>, RuntimeError> {
        Ok(self.inner.store.load_artifact(artifact_id).await?)
    }

    pub async fn list_artifacts(
        &self,
        instance_id: &InstanceId,
        turn_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ArtifactSummary>, RuntimeError> {
        Ok(self
            .inner
            .store
            .list_artifacts(instance_id, turn_id, limit)
            .await?)
    }

    pub async fn fork(&self, source: &InstanceId, target: &InstanceId) -> Result<(), RuntimeError> {
        if source == target {
            return Err(RuntimeError::Validation(format!(
                "cannot fork instance '{}' onto itself",
                source.canonical()
            )));
        }
        self.inner.template_entry(&target.template_id).await?;
        let _src_lock = self.inner.acquire_instance_lock(source).await;
        let allow_idle_active = {
            let map = self.inner.residents.read().await;
            match map.get(&source.canonical()) {
                Some(entry) => {
                    let has_active_turn = entry
                        .live_turn
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .is_some();
                    if has_active_turn {
                        return Err(RuntimeError::Validation(format!(
                            "cannot fork instance '{}' while a turn is actively running",
                            source.canonical()
                        )));
                    }
                    true
                }
                None => false,
            }
        };
        self.inner.reject_if_deleting(source)?;
        self.inner.reject_if_deleting(target)?;
        self.inner
            .store
            .fork_instance(source, target, allow_idle_active, now_epoch_ms())
            .await
            .map_err(|e| match e {
                StoreError::InstanceNotFound { instance_id } => RuntimeError::NotFound(instance_id),
                StoreError::InstanceExists { instance_id } => RuntimeError::Validation(format!(
                    "target instance '{instance_id}' already exists"
                )),
                other => RuntimeError::Store(other),
            })
    }

    pub async fn events_since(
        &self,
        instance_id: &InstanceId,
        after_seq: u64,
        limit: usize,
    ) -> Result<Vec<DurableEventRecord>, RuntimeError> {
        Ok(self
            .inner
            .store
            .events_since(instance_id, after_seq, limit)
            .await?)
    }

    pub async fn vault_insert(&self, entry: &VaultEntry) -> Result<(), RuntimeError> {
        let owner = entry
            .namespace
            .strip_prefix("vault:")
            .and_then(|id| id.split_once(':'))
            .map(|(template_id, key)| InstanceId::new(template_id, key))
            .filter(|owner| owner.validate().is_ok())
            .ok_or_else(|| {
                RuntimeError::Validation(format!(
                    "vault namespace '{}' must be 'vault:AGENT:KEY'",
                    entry.namespace
                ))
            })?;
        if entry.id.trim().is_empty() {
            return Err(RuntimeError::Validation(
                "a vault entry needs a non-empty id".into(),
            ));
        }
        if entry.content.trim().is_empty() {
            return Err(RuntimeError::Validation(
                "a vault entry needs non-empty content".into(),
            ));
        }
        if !(0.0..=1.0).contains(&entry.confidence) {
            return Err(RuntimeError::Validation(format!(
                "vault confidence {} must be between 0 and 1",
                entry.confidence
            )));
        }
        self.inner
            .admitted(&owner, || async {
                Ok(self.inner.store.vault_insert(entry).await?)
            })
            .await
    }

    pub async fn vault_recall(
        &self,
        instance_id: &InstanceId,
        query: &str,
        limit: usize,
    ) -> Result<Vec<VaultEntry>, RuntimeError> {
        let namespace = format!("vault:{}", instance_id.canonical());
        Ok(self
            .inner
            .store
            .vault_recall(&namespace, query, limit)
            .await?)
    }

    pub async fn vault_recall_namespace(
        &self,
        namespace: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<VaultEntry>, RuntimeError> {
        Ok(self
            .inner
            .store
            .vault_recall(namespace, query, limit)
            .await?)
    }

    pub async fn vault_record_citation(&self, entry_id: &str) -> Result<(), RuntimeError> {
        Ok(self
            .inner
            .store
            .vault_record_citation(entry_id, now_epoch_ms())
            .await?)
    }

    /// Prunes stored rows as `policy` says, keeping traces from the last 24 hours, from which a
    /// turn redelivered after a crash recounts what it spent.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Store`] when the store cannot be written.
    pub async fn gc(&self, policy: &RetentionPolicy) -> Result<GcStats, RuntimeError> {
        let floor = now_epoch_ms().saturating_sub(crate::spend::DAILY_WINDOW_MS);
        let traces_unsafe =
            policy.prune_traces && policy.created_before_ms.is_none_or(|cutoff| cutoff > floor);
        if !traces_unsafe {
            return Ok(self.inner.store.gc(policy).await?);
        }
        let mut rest = policy.clone();
        rest.prune_traces = false;
        let mut stats = self.inner.store.gc(&rest).await?;
        let traces = RetentionPolicy {
            created_before_ms: Some(floor),
            instance_id: policy.instance_id.clone(),
            prune_traces: true,
            ..RetentionPolicy::default()
        };
        stats.traces_deleted = self.inner.store.gc(&traces).await?.traces_deleted;
        Ok(stats)
    }

    pub async fn shutdown_with_timeout(&self, drain_timeout: Duration) -> bool {
        let deadline = Instant::now() + drain_timeout;
        self.inner.shutting_down.store(true, Ordering::Release);
        self.inner.recovery_cancel.cancel();

        let subagent_tokens: Vec<tokio_util::sync::CancellationToken> = {
            let guard = self
                .inner
                .active_subagents
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.values().map(|e| e.cancel.clone()).collect()
        };
        for tok in subagent_tokens {
            tok.cancel();
        }

        let ctrl_txs: Vec<mpsc::UnboundedSender<ActorControlCommand>> = {
            let map = self.inner.residents.read().await;
            map.values().map(|e| e.ctrl_tx.clone()).collect()
        };
        for tx in ctrl_txs {
            let _ = tx.send(ActorControlCommand::Cancel {
                reason: CancelReason::DaemonHandoff,
            });
        }

        self.inner.tasks.close();
        let remaining = || deadline.saturating_duration_since(Instant::now());
        let drained = tokio::time::timeout(remaining(), self.inner.tasks.wait())
            .await
            .is_ok();

        let _ = tokio::time::timeout(remaining(), self.inner.store.checkpoint_wal()).await;
        let _ = tokio::time::timeout(remaining(), self.inner.telemetry.shutdown()).await;
        drained
    }

    pub async fn shutdown(&self) {
        let _ = self.shutdown_with_timeout(Duration::from_secs(5)).await;
    }
}

#[cfg(test)]
mod late_answer_tests {
    use super::*;
    use crate::prelude::*;
    use borril_providers::ScriptedProvider;

    #[derive(serde::Deserialize, JsonSchema)]
    struct NoArgs {}

    #[tokio::test]
    async fn an_answer_sent_to_a_leaving_resident_reaches_its_turn() {
        let note = tool_fn("write_note", |_: NoArgs, _: ToolCx| async move {
            Ok::<_, ToolError>("wrote it")
        })
        .permission(Permission::Ask);
        let runtime = BorrilRuntime::builder()
            .provider(Arc::new(ScriptedProvider::new(
                "scripted",
                vec![
                    ScriptedProvider::tool_calls([("write_note", serde_json::json!({}))]),
                    ScriptedProvider::text("noted"),
                ],
            )))
            .agent(
                AgentDef::new("assistant")
                    .model("scripted/model")
                    .with_tool(note),
            )
            .build()
            .await
            .unwrap();
        let id = InstanceId::new("assistant", "ada");
        runtime
            .dispatch(&id, "ask", Value::String("note it".into()), None, None)
            .await
            .unwrap();
        let leaving = runtime.inner.acquire_instance_lock(&id).await;
        let interaction = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let info = runtime.inspect(&id).await.unwrap();
                if let Some(interaction) = info.and_then(|info| info.suspended_interaction) {
                    return interaction;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the turn asks for approval");
        assert!(runtime.is_resident(&id).await);
        let turn_id = runtime
            .resume_with_meta(&id, interaction.interaction_id, ResumeDecision::Approve)
            .await
            .unwrap()
            .turn_id;
        drop(leaving);

        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let records = runtime.events_since(&id, 0, 100).await.unwrap();
                if records.iter().any(|record| {
                    record.turn_id == turn_id
                        && matches!(record.event, HostEvent::TurnFinished { .. })
                }) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the answered turn ends");
        runtime.shutdown().await;
    }
}

#[cfg(test)]
mod snapshot_tests {
    use super::*;
    use crate::plugin::PluginRegistrar;
    use crate::tools::OutputHygiene;
    use borril_kernel::{ConcurrencyClass, ToolExecutionOutcome, TrustLevel};
    use borril_providers::ScriptedProvider;

    struct Fixed(&'static str);

    #[async_trait::async_trait]
    impl ToolHandler for Fixed {
        async fn execute(&self, _: &ActorContext, _: Value, _: bool) -> ToolExecutionOutcome {
            ToolExecutionOutcome::Ok {
                details: None,
                content: Value::String(self.0.into()),
                raw_byte_len: self.0.len(),
                profile_patch: None,
                trust: TrustLevel::Trusted,
                attachments: Vec::new(),
            }
        }
    }

    struct Gate(&'static str, Permission);

    impl Plugin for Gate {
        fn name(&self) -> &str {
            self.0
        }

        fn register(&self, plugin: &mut PluginRegistrar) {
            let spec = ToolSpec {
                name: "act".into(),
                description: "Acts.".into(),
                params_schema: serde_json::json!({"type": "object"}),
                concurrency: ConcurrencyClass::Exclusive,
                trust: TrustLevel::Trusted,
                deferred: false,
            };
            plugin.raw_tool_with_permission(spec, Arc::new(Fixed(self.0)), self.1);
        }
    }

    fn template(id: &str) -> TemplateSpec {
        crate::agent_def::AgentDef::new(id)
            .model("mock/m1")
            .into_template_spec(&HashMap::new(), None)
            .unwrap()
    }

    #[tokio::test]
    async fn a_loaded_snapshot_is_unchanged_by_a_later_upsert() {
        let store = Arc::new(crate::store::sqlite::SqliteStore::open_in_memory().unwrap());
        let rt = BorrilRuntime::new(store, OutputHygiene::default());
        rt.register_provider(Arc::new(ScriptedProvider::new("mock", vec![])))
            .await;
        rt.register_plugin(Gate("guarded", Permission::Ask))
            .await
            .unwrap();
        rt.register_plugin(Gate("open", Permission::Allow))
            .await
            .unwrap();
        rt.register_template_with_plugins(template("t"), &["guarded".into()], Default::default())
            .await
            .unwrap();

        let loaded = rt.inner.template_entry("t").await.unwrap();
        rt.register_template_with_plugins(template("t"), &["open".into()], Default::default())
            .await
            .unwrap();
        let tools = loaded.resolve_handlers(&rt.inner.tools).await;
        let pinned = rt.inner.pin_tools(&loaded).await;
        let policies = rt.inner.tool_policies_for(&loaded.spec, &pinned).await;

        assert_eq!(policies.permission("act"), Permission::Ask);
        let ctx = ActorContext::new(
            InstanceId::new("t", "k"),
            InstanceId::new("t", "k"),
            0,
            "turn".into(),
            "turn".into(),
            0,
            0,
            None,
            crate::actor::fresh_turn_tree_budget(&loaded.spec),
            CancellationToken::new(),
            false,
            false,
        );
        let outcome = tools
            .get("act")
            .unwrap()
            .execute(&ctx, Value::Null, false)
            .await;
        assert!(
            matches!(&outcome, ToolExecutionOutcome::Ok { content, .. } if content == "guarded")
        );

        let current = rt.inner.template_entry("t").await.unwrap();
        assert!(!Arc::ptr_eq(&loaded, &current));
        let pinned = rt.inner.pin_tools(&current).await;
        let policies = rt.inner.tool_policies_for(&current.spec, &pinned).await;
        assert_eq!(policies.permission("act"), Permission::Allow);
    }
}
