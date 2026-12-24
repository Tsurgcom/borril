use crate::actor::{
    ActiveStreamTask, EventBus, ModelStreamParams, SharedProviderSession, SpeculativeBatch,
    SpeculativeMap, clear_speculative_reads, fresh_turn_tree_budget, judge_model, now_epoch_ms,
    recheck_permissions, refuse_calls, reset_provider_sessions, run_child_tool_batch,
    run_tool_batch_within_budget, spawn_model_stream_task, tighten_calls, tool_batch_options,
};
use crate::builtins::SPAWN_SUBAGENT_TOOL;
use crate::compaction::{
    COMPACTION_UNAFFORDABLE, CompactionBill, CompactionPipeline, CompactionPipelineError,
    CompactionReserveOutcome, ModelCallTracker, bookmark_compaction_entries,
    bookmark_pruned_candidates, compaction_custom_span, compaction_failure_span,
    compaction_success_span, derive_compaction_plan, ensure_bookmarks_in_summary,
    render_bookmark_manifest, reserve_compaction_spend, run_after_compact_hook,
    run_before_compact_hook, run_compaction_pipeline, settle_compaction_cost, summary_cached_at,
    transcript_retry_target,
};
use crate::context::ActorContext;
use crate::held_lease::HeldLease;
use crate::hooks::{
    AfterCompactInput, BeforeCompactDecision, BeforeCompactInput, HookSlot, run_after_suspend_hook,
    run_after_turn_hook, run_before_resume_hook,
};
use crate::judge::launch_judge;
use crate::live_permissions::{LiveMode, LivePermissions};
use crate::notebook::{NotebookHandle, ReservedPath};
use crate::policy::{PinnedTools, ToolPolicies};
use crate::receipt::{ActiveBatch, note_calls_before_a_stop, receipts_recovered, stop_calls};
use crate::runtime::{BorrilRuntime, RuntimeConfig, RuntimeError, RuntimeInner, TemplateEntry};
use crate::store::shared::retry_store_op;
use crate::store::{LastModelCall, StoreError, SubagentRecord, SubagentSeed, SubagentStatus};
use crate::telemetry::now_unix_nano;
use crate::tools::{ScopedToolRegistry, ToolHandler, VerifierGateHandler, review_tool_calls};
use async_trait::async_trait;
use borril_kernel::{
    CancelReason, CancelScope, CompactionReason, ConcurrencyClass, CoreProfile, Effect, Envelope,
    ExecutionTreeBudget, FailureCode, FrameEntryKind, FrameLog, HostEvent, InputOrigin, InstanceId,
    InstanceState, JUDGE_INTERACTION_KIND, KernelEvent, LifecycleState, Limit, ModelError,
    ModelRef, PendingInteraction, PermissionMode, ResumeDecision, RuleVerdict, SavedDocument,
    SenderRef, SpawnMode, TemplateSpec, TokenUsage, ToolExecutionOutcome, ToolReceipt, ToolSpec,
    TrustLevel, TurnOutcome,
};
use borril_providers::ModelProvider;
use futures::stream::{FuturesOrdered, StreamExt};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::Duration;
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub use crate::builtins::{DISCARD_SUBAGENT_TOOL, LIST_SUBAGENTS_TOOL, RESUME_SUBAGENT_TOOL};
/// Longest message, in characters, that may be sent when a subagent is resumed.
pub const MAX_SUBAGENT_MESSAGE_CHARS: usize = 4_000;
/// Most subagents `list_subagents` shows, newest first.
pub const MAX_LISTED_SUBAGENTS: usize = 20;

const NO_SUBAGENTS_AT_CAP: &str =
    "not started: this turn has reached its spending limit, so no subagent can start or resume";

const LIST_PREVIEW_CHARS: usize = 300;
const REPLY_PREVIEW_CHARS: usize = 500;
const OUTPUT_PATH: &str = "output_path";
const CONTINUE_MESSAGE: &str =
    "You were stopped before you finished. Continue your task from where you left off.";
const STOP_WAIT: Duration = Duration::from_secs(10);

/// A copy of a parent's conversation that a warm-forked subagent starts from.
#[derive(Clone, Debug)]
pub struct WarmForkSnapshot {
    pub frame: FrameLog,
    pub host_truth_baseline: Value,
    pub core_profile: CoreProfile,
    pub core_profile_baseline: Option<CoreProfile>,
    pub checkpoint_seq: u64,
    pub compaction_summary: Option<String>,
    pub thinking_floor_seq: u64,
    pub template: Arc<TemplateSpec>,
    pub prompt_cache_key: String,
}

/// A subagent to spawn: its template, the port its task goes to, and how it starts.
#[derive(Clone, Debug)]
pub struct SubagentRequest {
    /// Template the subagent runs. The parent's template must allow it.
    pub template_id: String,
    /// Port that receives the task. Empty means the template's first port.
    pub port_id: String,
    /// Whether the subagent starts clean or from a copy of the parent's conversation, and its task.
    pub mode: SpawnMode,
    /// Narrows the subagent to these tools.
    pub allowed_tools_override: Option<Vec<String>>,
    /// Caps the subagent's model calls per run below what its templates allow.
    pub max_steps_override: Option<u32>,
}

/// How a subagent run ended, as its parent or the host sees it.
#[derive(Clone, Debug)]
pub struct SubagentResult {
    /// Stable ID of the subagent, used to resume or discard it.
    pub subagent_id: String,
    /// Template the subagent runs.
    pub template_id: String,
    /// Where the subagent stands after this run.
    pub status: SubagentStatus,
    /// Outcome of the run. A stopped subagent reports a cancelled failure and keeps its work.
    pub outcome: TurnOutcome,
    /// The last text the subagent wrote in this run, kept so a parent whose subagent was
    /// stopped still gets its latest work.
    pub latest_text: Option<String>,
}

impl SubagentResult {
    /// Returns the result as the outcome of a tool call that ran the subagent.
    pub fn to_tool_outcome(&self) -> ToolExecutionOutcome {
        untrusted_ok(self.to_tool_json())
    }

    /// Returns the result as the JSON a parent's tool call receives.
    pub fn to_tool_json(&self) -> Value {
        let mut out = json!({
            "subagent_id": self.subagent_id,
            "template_id": self.template_id,
            "status": self.status.as_str(),
            "outcome": self.outcome,
        });
        let note = match self.status {
            SubagentStatus::Stopped => Some(
                "The subagent was stopped before it finished. Its work so far is kept, and it can be resumed with this subagent_id.",
            ),
            SubagentStatus::Waiting => Some(
                "The subagent is waiting for an approval. Its work so far is kept, and it can be resumed with this subagent_id.",
            ),
            _ => None,
        };
        if let Some(note) = note {
            out["note"] = json!(note);
        }
        if self.status != SubagentStatus::Completed
            && let Some(latest) = &self.latest_text
        {
            out["latest"] = json!(latest);
        }
        out
    }

    fn not_run(record: &SubagentRecord, detail: impl Into<String>) -> Self {
        Self {
            subagent_id: record.subagent_id.clone(),
            template_id: record.template_id.clone(),
            status: match record.status {
                SubagentStatus::Running => SubagentStatus::Stopped,
                other => other,
            },
            outcome: TurnOutcome::Failed {
                code: FailureCode::Cancelled,
                detail: detail.into(),
                usage: TokenUsage::default(),
            },
            latest_text: None,
        }
    }
}

type PermitSlot = Arc<StdMutex<Option<OwnedSemaphorePermit>>>;

pub(crate) struct ActiveSubagentEntry {
    pub root_canonical: String,
    pub parent_canonical: String,
    pub cancel: CancellationToken,
    pub template: Arc<TemplateSpec>,
    pub template_generation: u64,
    pub mode: PermissionMode,
    registration: u64,
    permit: PermitSlot,
    semaphore: Arc<Semaphore>,
}

pub(crate) struct ProxiedInteractionEntry {
    pub token: u64,
    pub parent_turn_id: String,
    pub template_id: String,
    pub interaction: PendingInteraction,
    pub sender: oneshot::Sender<ResumeDecision>,
}

pub(crate) type ProxiedInteractionMap =
    Arc<StdMutex<HashMap<(String, String), ProxiedInteractionEntry>>>;

static NEXT_PROXY_TOKEN: AtomicU64 = AtomicU64::new(1);
static NEXT_REGISTRATION: AtomicU64 = AtomicU64::new(1);

struct ActiveRegistration {
    key: String,
    registration: u64,
    registry: Arc<StdMutex<HashMap<String, ActiveSubagentEntry>>>,
}

impl Drop for ActiveRegistration {
    fn drop(&mut self) {
        let mut guard = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        if guard
            .get(&self.key)
            .is_some_and(|e| e.registration == self.registration)
        {
            guard.remove(&self.key);
        }
    }
}

struct Registered {
    _guard: ActiveRegistration,
    permit: PermitSlot,
    semaphore: Arc<Semaphore>,
}

enum Launch {
    Settled(SubagentResult),
    Run(Box<ChildRun>, Registered),
}

struct ProxiedInteractionGuard {
    key: (String, String),
    token: u64,
    map: ProxiedInteractionMap,
}

impl Drop for ProxiedInteractionGuard {
    fn drop(&mut self) {
        let mut guard = self.map.lock().unwrap_or_else(|e| e.into_inner());
        if guard.get(&self.key).is_some_and(|e| e.token == self.token) {
            guard.remove(&self.key);
        }
    }
}

struct StopOnDrop {
    cancel: CancellationToken,
    armed: bool,
}

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.cancel.cancel();
        }
    }
}

struct ReleasedPermit {
    slot: Option<(PermitSlot, Arc<Semaphore>)>,
}

impl ReleasedPermit {
    async fn restore(self, cancel: &CancellationToken) {
        let Some((slot, semaphore)) = self.slot else {
            return;
        };
        let permit = tokio::select! {
            biased;
            () = cancel.cancelled() => return,
            p = semaphore.acquire_owned() => match p {
                Ok(p) => p,
                Err(_) => return,
            },
        };
        *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(permit);
    }
}

pub(crate) enum PrefixGateRole {
    Leader(PrefixGateLeader),
    Follower(PrefixGateFollower),
}

pub(crate) struct PrefixGateLeader {
    tx: watch::Sender<bool>,
    signaled: bool,
}

impl PrefixGateLeader {
    pub(crate) fn new(tx: watch::Sender<bool>) -> Self {
        Self {
            tx,
            signaled: false,
        }
    }

    pub(crate) fn signal_warmed(&mut self) {
        if !self.signaled {
            self.signaled = true;
            let _ = self.tx.send(true);
        }
    }
}

impl Drop for PrefixGateLeader {
    fn drop(&mut self) {
        self.signal_warmed();
    }
}

pub(crate) struct PrefixGateFollower {
    rx: watch::Receiver<bool>,
    max_wait: Duration,
}

impl PrefixGateFollower {
    pub(crate) fn new(rx: watch::Receiver<bool>, max_wait: Duration) -> Self {
        Self { rx, max_wait }
    }

    pub(crate) async fn wait_until_warmed(&mut self, cancel: &CancellationToken) -> bool {
        if *self.rx.borrow() {
            return !cancel.is_cancelled();
        }
        let sleep = tokio::time::sleep(self.max_wait);
        tokio::pin!(sleep);
        tokio::select! {
            biased;
            () = cancel.cancelled() => false,
            _ = self.rx.changed() => !cancel.is_cancelled(),
            () = &mut sleep => !cancel.is_cancelled(),
        }
    }
}

pub(crate) fn create_prefix_gate_pair(
    max_wait: Duration,
) -> (PrefixGateLeader, watch::Receiver<bool>, Duration) {
    let (tx, rx) = watch::channel(false);
    (PrefixGateLeader::new(tx), rx, max_wait)
}

fn prefix_group_key(parent_id: &InstanceId, req: &SubagentRequest) -> String {
    let mode_tag = match &req.mode {
        SpawnMode::CleanRoom { .. } => "clean".to_string(),
        SpawnMode::WarmFork { .. } => format!("warm:{}", parent_id.canonical()),
    };
    let tools_tag = match &req.allowed_tools_override {
        Some(list) => {
            let mut sorted = list.clone();
            sorted.sort();
            sorted.join(",")
        }
        None => "*".to_string(),
    };
    format!("{}|{}|{}", req.template_id, mode_tag, tools_tag)
}

fn stable_subagent_id(parent_ctx: &ActorContext, index: usize) -> String {
    let Some(call_id) = parent_ctx.tool_call_id.as_deref() else {
        return format!("sub_{}", Uuid::new_v4().simple());
    };
    let mut hasher = Sha256::new();
    for part in [
        parent_ctx.instance_id.canonical().as_str(),
        parent_ctx.turn_id.as_str(),
        call_id,
        index.to_string().as_str(),
    ] {
        hasher.update(part.as_bytes());
        hasher.update([0u8]);
    }
    let digest = format!("{:x}", hasher.finalize());
    format!("sub_{}", &digest[..32])
}

fn stored_limit(max_steps: u32) -> Limit<u32> {
    if max_steps == u32::MAX {
        Limit::Unlimited
    } else {
        Limit::At(max_steps)
    }
}

fn effective_template(
    entry: &TemplateEntry,
    tools: &ScopedToolRegistry,
    record: &SubagentRecord,
) -> (TemplateSpec, ScopedToolRegistry) {
    let mut template = (*entry.spec).clone();
    template.budget_policy.max_steps_per_turn = template
        .budget_policy
        .max_steps_per_turn
        .tighter(stored_limit(record.max_steps.max(1)));
    template.max_subagent_depth = template
        .max_subagent_depth
        .tighter(Limit::At(record.max_depth));
    let scoped = match &record.allowed_tools {
        Some(allowed) => {
            let narrowed = tools.narrow(allowed);
            let permitted = narrowed.tool_names();
            template
                .tools
                .retain(|t| permitted.iter().any(|n| n == &t.name));
            narrowed
        }
        None => tools.clone(),
    };
    (template, scoped)
}

fn seed_from(fork: Option<WarmForkSnapshot>, child_template: &TemplateSpec) -> SubagentSeed {
    let mut seed = SubagentSeed {
        host_truth_baseline: json!({}),
        ..Default::default()
    };
    let mut frame = FrameLog::new();
    if let Some(fork) = fork {
        seed.thinking_floor_seq = if *fork.template == *child_template {
            fork.thinking_floor_seq
        } else {
            fork.frame.last_seq()
        };
        frame = fork.frame;
        seed.host_truth_baseline = fork.host_truth_baseline;
        seed.core_profile = fork.core_profile;
        seed.core_profile_baseline = fork.core_profile_baseline;
        seed.checkpoint_seq = fork.checkpoint_seq;
        seed.compaction_summary = fork.compaction_summary;
    }
    seed.frame_entries = frame.entries().to_vec();
    for entry in &mut seed.frame_entries {
        entry.metadata.carried = None;
        let is_input = matches!(entry.kind, FrameEntryKind::UserInput { .. })
            || (entry.metadata.is_steer
                && matches!(entry.kind, FrameEntryKind::SystemNotice { .. }));
        if is_input && entry.metadata.origin.is_host() {
            entry.metadata.origin = InputOrigin::Instance;
        }
    }
    seed
}

fn text_preview(value: &Value) -> String {
    let text = match value {
        Value::String(s) => s.clone(),
        Value::Object(map) => match map.get("message").or_else(|| map.get("text")) {
            Some(Value::String(s)) => s.clone(),
            _ => value.to_string(),
        },
        other => other.to_string(),
    };
    first_chars(&text, LIST_PREVIEW_CHARS)
}

fn first_chars(text: &str, max: usize) -> String {
    let mut preview: String = text.chars().take(max).collect();
    if preview.len() < text.len() {
        preview.push('…');
    }
    preview
}

fn reply_document(output: &Value) -> String {
    let text = match output {
        Value::String(text) => Some(text),
        Value::Object(map) if map.len() == 1 => match map.values().next() {
            Some(Value::String(text))
                if map.contains_key("message") || map.contains_key("text") =>
            {
                Some(text)
            }
            _ => None,
        },
        _ => None,
    };
    text.cloned().unwrap_or_else(|| format!("{output:#}"))
}

pub(crate) fn offer_output_path(tools: &mut [ToolSpec]) {
    for spec in tools {
        if [SPAWN_SUBAGENT_TOOL, RESUME_SUBAGENT_TOOL].contains(&spec.name.as_str()) {
            spec.params_schema["properties"][OUTPUT_PATH] = json!({
                "type": "string",
                "description": "Optional notebook path, such as `%/research/auth.md`. The subagent's full reply is saved there, and you get the path, its rev and a short preview instead. Use it for a long reply, then `read` or `grep` the parts you need. It can't replace a document that is pinned or that the user wrote."
            });
        }
    }
}

pub(crate) fn saved_replies(write_tool: &str) -> BTreeMap<String, SavedDocument> {
    [SPAWN_SUBAGENT_TOOL, RESUME_SUBAGENT_TOOL]
        .into_iter()
        .map(|name| {
            let saved = SavedDocument {
                arg: OUTPUT_PATH.into(),
                write_tool: write_tool.into(),
            };
            (name.to_string(), saved)
        })
        .collect()
}

pub(crate) struct ReplyTarget {
    notebook: NotebookHandle,
    place: ReservedPath,
}

fn outcome_preview(outcome: &TurnOutcome) -> Value {
    match outcome {
        TurnOutcome::Completed { output, .. } | TurnOutcome::BudgetExhausted { output, .. } => {
            json!(text_preview(output))
        }
        TurnOutcome::Failed { detail, .. } => json!(text_preview(&json!(detail))),
        TurnOutcome::GateFailed { diagnostics, .. } => json!(text_preview(&json!(diagnostics))),
        TurnOutcome::Suspended { interaction, .. } => {
            json!(text_preview(&json!(interaction.prompt)))
        }
    }
}

/// Who drives a subagent run: a parent's tool call, or the host through a session.
pub(crate) enum Caller<'a> {
    Parent(&'a ActorContext),
    Host(InstanceId),
}

impl Caller<'_> {
    fn instance(&self) -> InstanceId {
        match self {
            Self::Parent(ctx) => ctx.instance_id.clone(),
            Self::Host(parent) => parent.clone(),
        }
    }

    fn cancel(&self) -> CancellationToken {
        match self {
            Self::Parent(ctx) => ctx.cancel.clone(),
            Self::Host(_) => CancellationToken::new(),
        }
    }
}

enum ChildInput {
    Send(Value),
    Continue,
    Pending,
    Answer {
        interaction_id: String,
        decision: ResumeDecision,
        answerer: borril_kernel::Answerer,
    },
}

struct ChildDriver {
    sender: SenderRef,
    root_instance_id: InstanceId,
    root_turn_id: String,
    tree_budget: Arc<ExecutionTreeBudget>,
    cancel: CancellationToken,
    root_events: Option<EventBus>,
    caller_mode: PermissionMode,
    caller: InstanceId,
    attended: bool,
}

struct ChildRun {
    record: SubagentRecord,
    input: ChildInput,
    template: Arc<TemplateSpec>,
    tools: ScopedToolRegistry,
    pinned_tools: PinnedTools,
    template_generation: u64,
    provider: Arc<dyn ModelProvider>,
    hooks: HookSlot,
    session_context: Vec<crate::prompts::SessionContextSource>,
    judge_guidance: Vec<String>,
    gates: Arc<HashMap<String, Arc<dyn VerifierGateHandler>>>,
    driver: ChildDriver,
    prefix_gate: Option<PrefixGateRole>,
}

impl ChildRun {
    fn mode(&self, rt: &RuntimeInner) -> PermissionMode {
        rt.template_permissions(&self.template.id)
            .mode
            .stricter(self.driver.caller_mode)
    }
}

#[allow(clippy::large_enum_variant)]
enum Prepared {
    Run(Box<ChildRun>),
    Settled(SubagentResult),
}

fn input_for(
    record: &SubagentRecord,
    message: Option<Value>,
    reattach: bool,
) -> Option<ChildInput> {
    match (message, record.status) {
        (Some(message), _) => Some(ChildInput::Send(message)),
        (None, SubagentStatus::Completed) => None,
        (None, SubagentStatus::Failed) if reattach => None,
        (None, SubagentStatus::Waiting) => Some(ChildInput::Pending),
        (None, _) => Some(ChildInput::Continue),
    }
}

fn refuse_nested_warm_fork(parent_ctx: &ActorContext) -> Result<(), RuntimeError> {
    if parent_ctx.instance_id == parent_ctx.root_instance_id {
        return Ok(());
    }
    Err(RuntimeError::Validation(
        "warm_fork is only available to the top-level agent; a subagent's own subagents start from their brief"
            .into(),
    ))
}

impl RuntimeInner {
    pub(crate) fn is_subagent_live(&self, instance_id: &InstanceId) -> bool {
        self.active_subagents
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&instance_id.canonical())
    }

    fn release_caller_permit(&self, caller: &InstanceId) -> ReleasedPermit {
        let found = self
            .active_subagents
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&caller.canonical())
            .map(|e| (e.permit.clone(), e.semaphore.clone()));
        let Some((slot, semaphore)) = found else {
            return ReleasedPermit { slot: None };
        };
        let held = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
        if held.is_none() {
            return ReleasedPermit { slot: None };
        }
        drop(held);
        ReleasedPermit {
            slot: Some((slot, semaphore)),
        }
    }

    pub(crate) async fn session_mode(
        &self,
        instance_id: &InstanceId,
    ) -> Result<PermissionMode, RuntimeError> {
        Ok(self.permitted_mode(self.stored_session_mode(instance_id).await?))
    }

    async fn stored_session_mode(
        &self,
        instance_id: &InstanceId,
    ) -> Result<PermissionMode, RuntimeError> {
        let key = instance_id.canonical();
        let template_mode = self.template_permissions(&instance_id.template_id).mode;
        if let Some(entry) = self.residents.read().await.get(&key) {
            let own = *entry
                .permission_mode
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            return Ok(own.unwrap_or(template_mode));
        }
        if let Some(mode) = self
            .active_subagents
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .map(|entry| entry.mode)
        {
            return Ok(mode);
        }
        let inspection = self.store.inspect_instance(instance_id).await?;
        Ok(match inspection {
            Some(inspection) => inspection.permission_mode.unwrap_or(template_mode),
            None => template_mode,
        })
    }

    async fn ancestry_mode(&self, caller: &InstanceId) -> Result<PermissionMode, RuntimeError> {
        let mut id = caller.clone();
        let mut mode = self.session_mode(&id).await?;
        for _ in 0..u8::MAX {
            let key = id.canonical();
            let live = self.residents.read().await.contains_key(&key) || self.is_subagent_live(&id);
            if live {
                break;
            }
            let Some(record) = self.store.subagent(&id.key).await? else {
                break;
            };
            if record.instance_id() != id {
                break;
            }
            let Some(parent) = crate::store::shared::split_canonical(&record.parent_id) else {
                break;
            };
            id = parent;
            mode = mode.stricter(self.session_mode(&id).await?);
        }
        Ok(mode)
    }

    pub(crate) async fn live_caller_mode(&self, caller: &InstanceId) -> Option<PermissionMode> {
        let residents = self.residents.read().await;
        let mut modes: Vec<(String, Option<PermissionMode>)> = Vec::new();
        let mut key = caller.canonical();
        {
            let active = self
                .active_subagents
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for _ in 0..u8::MAX {
                if let Some(entry) = residents.get(&key) {
                    let own = *entry
                        .permission_mode
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if let Some(id) = crate::store::shared::split_canonical(&key) {
                        modes.push((id.template_id, own));
                    }
                    break;
                }
                let Some(entry) = active.get(&key) else {
                    break;
                };
                modes.push((entry.template.id.clone(), Some(entry.mode)));
                modes.push((entry.template.id.clone(), None));
                key = entry.parent_canonical.clone();
            }
        }
        drop(residents);
        modes
            .into_iter()
            .map(|(template_id, mode)| {
                mode.unwrap_or_else(|| self.template_permissions(&template_id).mode)
            })
            .reduce(PermissionMode::stricter)
    }

    async fn resident_events(&self, instance_id: &InstanceId) -> Option<EventBus> {
        self.residents
            .read()
            .await
            .get(&instance_id.canonical())
            .map(|e| e.events.clone())
    }

    async fn driver_for(
        self: &Arc<Self>,
        caller: &Caller<'_>,
        template: &TemplateSpec,
        record_parent: &str,
    ) -> Result<ChildDriver, RuntimeError> {
        Ok(match caller {
            Caller::Parent(ctx) => ChildDriver {
                sender: SenderRef::Instance(ctx.instance_id.clone()),
                root_instance_id: ctx.root_instance_id.clone(),
                root_turn_id: ctx.root_turn_id.clone(),
                tree_budget: ctx.tree_budget.clone(),
                cancel: ctx.cancel.child_token(),
                root_events: self.resident_events(&ctx.root_instance_id).await,
                caller_mode: self.ancestry_mode(&ctx.instance_id).await?,
                caller: ctx.instance_id.clone(),
                attended: ctx.attended,
            },
            Caller::Host(parent) => {
                let direct = crate::store::shared::split_canonical(record_parent)
                    .unwrap_or_else(|| (*parent).clone());
                ChildDriver {
                    sender: SenderRef::Host,
                    root_instance_id: parent.clone(),
                    root_turn_id: format!("turn_{}", Uuid::new_v4().simple()),
                    tree_budget: fresh_turn_tree_budget(template),
                    cancel: CancellationToken::new(),
                    root_events: self.resident_events(parent).await,
                    caller_mode: self
                        .ancestry_mode(&direct)
                        .await?
                        .stricter(self.session_mode(parent).await?),
                    caller: direct,
                    attended: false,
                }
            }
        })
    }

    async fn child_run(
        self: &Arc<Self>,
        record: SubagentRecord,
        input: ChildInput,
        entry: Arc<TemplateEntry>,
        driver: ChildDriver,
        prefix_gate: Option<PrefixGateRole>,
    ) -> Result<ChildRun, RuntimeError> {
        let tools = entry.resolve_handlers(&self.tools).await;
        let pinned_tools = self.pin_tools(&entry).await;
        let (template, tools) = effective_template(&entry, &tools, &record);
        let provider_id = &template.model_policy.primary.provider;
        let provider = self
            .get_provider(provider_id)
            .await
            .ok_or_else(|| self.missing_provider(provider_id))?;
        Ok(ChildRun {
            record,
            input,
            template: Arc::new(template),
            tools,
            pinned_tools,
            template_generation: entry.generation,
            provider,
            hooks: HookSlot::new(self.hooks.clone(), entry.plugin_hooks.clone()),
            session_context: entry.session_context.clone(),
            judge_guidance: entry.judge_guidance.clone(),
            gates: Arc::new(self.gates.read().await.clone()),
            driver,
            prefix_gate,
        })
    }

    async fn prepare_spawn(
        self: &Arc<Self>,
        parent_ctx: &ActorContext,
        req: SubagentRequest,
        index: usize,
        shared_warm_fork: Option<WarmForkSnapshot>,
        prefix_gate: Option<PrefixGateRole>,
    ) -> Result<Prepared, RuntimeError> {
        if self.is_shutting_down() {
            return Err(RuntimeError::Draining);
        }
        if parent_ctx.tree_budget.in_wrap_up() {
            return Err(RuntimeError::Validation(NO_SUBAGENTS_AT_CAP.into()));
        }
        let parent_template = self.parent_template(parent_ctx).await?;
        if !parent_template.allows_subagent(&req.template_id) {
            return Err(RuntimeError::SubagentNotAllowed {
                parent: parent_template.id.clone(),
                child: req.template_id,
            });
        }
        let entry = self.template_entry(&req.template_id).await?;
        let port_id = if req.port_id.is_empty() {
            entry
                .spec
                .ports
                .first()
                .map(|p| p.id.clone())
                .ok_or_else(|| {
                    RuntimeError::Validation(format!(
                        "subagent template '{}' has no ports",
                        req.template_id
                    ))
                })?
        } else {
            req.port_id.clone()
        };
        let max_depth = parent_template
            .max_subagent_depth
            .tighter(entry.spec.max_subagent_depth)
            .tighter(Limit::At(crate::profile::MAX_SUBAGENT_DEPTH))
            .value_or_max();
        let child_depth = parent_ctx.depth.saturating_add(1);
        if child_depth > max_depth {
            return Err(RuntimeError::SubagentDepthExceeded {
                depth: child_depth,
                max_depth,
            });
        }
        let mut max_steps = entry
            .spec
            .budget_policy
            .max_steps_per_turn
            .tighter(parent_template.budget_policy.max_steps_per_turn);
        if let Some(cap) = req.max_steps_override {
            max_steps = max_steps.tighter(Limit::At(cap));
        }
        let max_steps = max_steps.value_or_max();

        let subagent_id = stable_subagent_id(parent_ctx, index);
        if let Some(existing) = self.store.subagent(&subagent_id).await? {
            return self
                .reattach(
                    &Caller::Parent(parent_ctx),
                    existing,
                    None,
                    true,
                    prefix_gate,
                )
                .await;
        }

        let (task, warm_fork) = match req.mode {
            SpawnMode::CleanRoom { brief } => (brief, None),
            SpawnMode::WarmFork { brief } => {
                refuse_nested_warm_fork(parent_ctx)?;
                let snap = match shared_warm_fork {
                    Some(s) => s,
                    None => {
                        self.snapshot_parent_for_warm_fork(&parent_ctx.instance_id)
                            .await?
                    }
                };
                (brief, Some(snap))
            }
        };
        let now_ms = now_epoch_ms();
        let child_instance = InstanceId::new(req.template_id.clone(), subagent_id.clone());
        let mut record = SubagentRecord {
            subagent_id: subagent_id.clone(),
            template_id: req.template_id.clone(),
            parent_id: parent_ctx.instance_id.canonical(),
            root_id: parent_ctx.root_instance_id.canonical(),
            parent_turn_id: parent_ctx.turn_id.clone(),
            parent_call_id: parent_ctx.tool_call_id.clone(),
            depth: child_depth,
            port_id,
            task: task.clone(),
            warm_fork: warm_fork.is_some(),
            allowed_tools: req.allowed_tools_override.clone(),
            max_steps,
            max_depth,
            prompt_cache_key: warm_fork
                .as_ref()
                .map(|w| w.prompt_cache_key.clone())
                .unwrap_or_else(|| child_instance.canonical()),
            seed_seq: 0,
            status: SubagentStatus::Stopped,
            outcome: None,
            runs: 0,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
        };
        let driver = self
            .driver_for(&Caller::Parent(parent_ctx), &entry.spec, &record.parent_id)
            .await?;
        let tools = entry.resolve_handlers(&self.tools).await;
        let (child_template, _) = effective_template(&entry, &tools, &record);
        let seed = seed_from(warm_fork, &child_template);
        record.seed_seq = seed.frame_entries.iter().map(|e| e.seq).max().unwrap_or(0);
        let (record, created) = self.store.create_subagent(&record, &seed).await?;
        if !created {
            return self
                .reattach(&Caller::Parent(parent_ctx), record, None, true, prefix_gate)
                .await;
        }
        let run = self
            .child_run(record, ChildInput::Send(task), entry, driver, prefix_gate)
            .await?;
        Ok(Prepared::Run(Box::new(run)))
    }

    async fn reattach(
        self: &Arc<Self>,
        caller: &Caller<'_>,
        mut record: SubagentRecord,
        message: Option<Value>,
        from_spawn: bool,
        prefix_gate: Option<PrefixGateRole>,
    ) -> Result<Prepared, RuntimeError> {
        let instance_id = record.instance_id();
        if self
            .live_cancel(&instance_id)
            .is_some_and(|token| token.is_cancelled())
        {
            self.wait_until_idle(&instance_id).await;
            if !self.is_subagent_live(&instance_id)
                && let Some(fresh) = self.store.subagent(&record.subagent_id).await?
            {
                record = fresh;
            }
        }
        if self.is_subagent_live(&instance_id) {
            return Err(RuntimeError::Validation(format!(
                "subagent '{}' is already running",
                record.subagent_id
            )));
        }
        let Some(input) = input_for(&record, message, from_spawn) else {
            let outcome = record.outcome.clone().unwrap_or(TurnOutcome::Failed {
                code: FailureCode::ModelFatal,
                detail: "the subagent ended without a recorded outcome".into(),
                usage: TokenUsage::default(),
            });
            return Ok(Prepared::Settled(SubagentResult {
                subagent_id: record.subagent_id,
                template_id: record.template_id,
                status: record.status,
                outcome,
                latest_text: None,
            }));
        };
        let entry = self.template_entry(&record.template_id).await?;
        let driver = self
            .driver_for(caller, &entry.spec, &record.parent_id)
            .await?;
        let run = self
            .child_run(record, input, entry, driver, prefix_gate)
            .await?;
        Ok(Prepared::Run(Box::new(run)))
    }

    fn register(&self, run: &ChildRun) -> Result<Registered, RuntimeError> {
        let key = run.record.instance_id().canonical();
        let registration = NEXT_REGISTRATION.fetch_add(1, Ordering::Relaxed);
        let permit: PermitSlot = Arc::new(StdMutex::new(None));
        let semaphore = self.fanout_semaphore_for(&run.driver.root_instance_id);
        let mut map = self
            .active_subagents
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if map.contains_key(&key) {
            return Err(RuntimeError::Validation(format!(
                "subagent '{}' is already running",
                run.record.subagent_id
            )));
        }
        let owners = [
            run.record.instance_id().canonical(),
            run.record.parent_id.clone(),
            run.driver.root_instance_id.canonical(),
        ];
        if let Some(deleting) = owners.into_iter().find(|id| self.deleting_canonical(id)) {
            return Err(RuntimeError::Deleting(deleting));
        }
        if let Some(deleting) = [
            run.record.instance_id(),
            run.driver.root_instance_id.clone(),
        ]
        .into_iter()
        .find(|id| self.is_deleting(id))
        {
            return Err(RuntimeError::Deleting(deleting.canonical()));
        }
        map.insert(
            key.clone(),
            ActiveSubagentEntry {
                root_canonical: run.driver.root_instance_id.canonical(),
                parent_canonical: run.record.parent_id.clone(),
                cancel: run.driver.cancel.clone(),
                template: run.template.clone(),
                template_generation: run.template_generation,
                mode: run.mode(self),
                registration,
                permit: permit.clone(),
                semaphore: semaphore.clone(),
            },
        );
        Ok(Registered {
            _guard: ActiveRegistration {
                key,
                registration,
                registry: self.active_subagents.clone(),
            },
            permit,
            semaphore,
        })
    }

    async fn launch(self: &Arc<Self>, run: ChildRun, registered: Registered) -> SubagentResult {
        let record = run.record.clone();
        let mut stop = StopOnDrop {
            cancel: run.driver.cancel.clone(),
            armed: true,
        };
        let rt = self.clone();
        let handle = self
            .tasks
            .spawn(async move { run_child(rt, run, registered).await });
        let result = match handle.await {
            Ok(result) => result,
            Err(error) => {
                SubagentResult::not_run(&record, format!("subagent task failed: {error}"))
            }
        };
        stop.armed = false;
        result
    }

    async fn finish(
        self: &Arc<Self>,
        prepared: Vec<Prepared>,
        caller: &Caller<'_>,
    ) -> Result<Vec<SubagentResult>, RuntimeError> {
        let mut launches = Vec::with_capacity(prepared.len());
        for item in prepared {
            launches.push(match item {
                Prepared::Settled(result) => Launch::Settled(result),
                Prepared::Run(run) => {
                    let registered = self.register(&run)?;
                    Launch::Run(run, registered)
                }
            });
        }
        let released = self.release_caller_permit(&caller.instance());
        let mut ordered = FuturesOrdered::new();
        for item in launches {
            let rt = self.clone();
            ordered.push_back(async move {
                match item {
                    Launch::Settled(result) => result,
                    Launch::Run(run, registered) => rt.launch(*run, registered).await,
                }
            });
        }
        let mut results = Vec::new();
        while let Some(res) = ordered.next().await {
            results.push(res);
        }
        released.restore(&caller.cancel()).await;
        Ok(results)
    }

    pub(crate) async fn spawn_subagent_internal(
        self: &Arc<Self>,
        parent_ctx: &ActorContext,
        req: SubagentRequest,
    ) -> Result<SubagentResult, RuntimeError> {
        let prepared = self.prepare_spawn(parent_ctx, req, 0, None, None).await?;
        let mut results = self
            .finish(vec![prepared], &Caller::Parent(parent_ctx))
            .await?;
        results
            .pop()
            .ok_or_else(|| RuntimeError::Validation("the subagent produced no result".into()))
    }

    pub(crate) async fn spawn_subagent_batch_internal(
        self: &Arc<Self>,
        parent_ctx: &ActorContext,
        reqs: Vec<SubagentRequest>,
        stagger_timeout: Duration,
    ) -> Result<Vec<SubagentResult>, RuntimeError> {
        if reqs.is_empty() {
            return Ok(Vec::new());
        }
        let needs_warm_fork = reqs
            .iter()
            .any(|r| matches!(r.mode, SpawnMode::WarmFork { .. }));
        if needs_warm_fork {
            refuse_nested_warm_fork(parent_ctx)?;
        }
        let shared_warm_fork = if needs_warm_fork {
            Some(
                self.snapshot_parent_for_warm_fork(&parent_ctx.instance_id)
                    .await?,
            )
        } else {
            None
        };

        let mut group_counts: HashMap<String, usize> = HashMap::new();
        let group_keys: Vec<String> = reqs
            .iter()
            .map(|r| {
                let key = prefix_group_key(&parent_ctx.root_instance_id, r);
                *group_counts.entry(key.clone()).or_insert(0) += 1;
                key
            })
            .collect();
        let mut group_followers: HashMap<String, watch::Receiver<bool>> = HashMap::new();
        let mut prepared = Vec::with_capacity(reqs.len());
        for (index, (req, group_key)) in reqs.into_iter().zip(group_keys).enumerate() {
            let role = if group_counts.get(&group_key).copied().unwrap_or(0) >= 2 {
                if let Some(rx) = group_followers.get(&group_key) {
                    Some(PrefixGateRole::Follower(PrefixGateFollower::new(
                        rx.clone(),
                        stagger_timeout,
                    )))
                } else {
                    let (leader, rx, _) = create_prefix_gate_pair(stagger_timeout);
                    group_followers.insert(group_key, rx);
                    Some(PrefixGateRole::Leader(leader))
                }
            } else {
                None
            };
            prepared.push(
                self.prepare_spawn(parent_ctx, req, index, shared_warm_fork.clone(), role)
                    .await?,
            );
        }
        self.finish(prepared, &Caller::Parent(parent_ctx)).await
    }

    pub(crate) async fn resume_subagent_internal(
        self: &Arc<Self>,
        caller: Caller<'_>,
        subagent_id: &str,
        message: Option<String>,
    ) -> Result<SubagentResult, RuntimeError> {
        let record = self.owned_subagent(&caller.instance(), subagent_id).await?;
        if let Caller::Parent(ctx) = &caller {
            if ctx.tree_budget.in_wrap_up() {
                return Err(RuntimeError::Validation(NO_SUBAGENTS_AT_CAP.into()));
            }
            let parent_template = self.parent_template(ctx).await?;
            if !parent_template.allows_subagent(&record.template_id) {
                return Err(RuntimeError::SubagentNotAllowed {
                    parent: parent_template.id.clone(),
                    child: record.template_id,
                });
            }
        }
        let message = match message.map(|m| m.trim().to_string()) {
            Some(m) if m.chars().count() > MAX_SUBAGENT_MESSAGE_CHARS => {
                return Err(RuntimeError::Validation(format!(
                    "a message to a subagent must be at most {MAX_SUBAGENT_MESSAGE_CHARS} characters"
                )));
            }
            Some(m) if !m.is_empty() => Some(json!({ "message": m })),
            _ => None,
        };
        let prepared = self.reattach(&caller, record, message, false, None).await?;
        let mut results = self.finish(vec![prepared], &caller).await?;
        results
            .pop()
            .ok_or_else(|| RuntimeError::Validation("the subagent produced no result".into()))
    }

    pub(crate) async fn answer_subagent_internal(
        self: &Arc<Self>,
        parent: &InstanceId,
        subagent_id: &str,
        interaction_id: &str,
        decision: ResumeDecision,
        answerer: borril_kernel::Answerer,
    ) -> Result<SubagentResult, RuntimeError> {
        crate::runtime::validate_answer(interaction_id, &decision, &answerer)?;
        let owner = parent.canonical();
        let record = match self.store.subagent(subagent_id).await? {
            Some(record) if record.parent_id == owner || record.root_id == owner => record,
            _ => {
                return Err(RuntimeError::Validation(format!(
                    "'{owner}' has no subagent '{subagent_id}'"
                )));
            }
        };
        let asked = record.status == SubagentStatus::Waiting
            && matches!(
                &record.outcome,
                Some(TurnOutcome::Suspended { interaction, .. })
                    if interaction.interaction_id == interaction_id
            );
        if !asked {
            return Err(RuntimeError::InvalidResume {
                instance_id: record.instance_id().canonical(),
                interaction_id: interaction_id.to_string(),
                pending_interaction_id: None,
            });
        }
        if self.is_subagent_live(&record.instance_id()) {
            return Err(RuntimeError::Validation(format!(
                "subagent '{subagent_id}' is running and asks through its parent's turn; answer it with resume on '{}'",
                parent.canonical()
            )));
        }
        let caller = Caller::Host(parent.clone());
        let entry = self.template_entry(&record.template_id).await?;
        let driver = self
            .driver_for(&caller, &entry.spec, &record.parent_id)
            .await?;
        let input = ChildInput::Answer {
            interaction_id: interaction_id.to_string(),
            decision,
            answerer,
        };
        let run = self.child_run(record, input, entry, driver, None).await?;
        let mut results = self
            .finish(vec![Prepared::Run(Box::new(run))], &caller)
            .await?;
        results
            .pop()
            .ok_or_else(|| RuntimeError::Validation("the subagent produced no result".into()))
    }

    pub(crate) async fn owned_subagent(
        &self,
        parent: &InstanceId,
        subagent_id: &str,
    ) -> Result<SubagentRecord, RuntimeError> {
        match self.store.subagent(subagent_id).await? {
            Some(record) if record.parent_id == parent.canonical() => Ok(record),
            _ => Err(RuntimeError::Validation(format!(
                "'{}' has no subagent '{subagent_id}'",
                parent.canonical()
            ))),
        }
    }

    pub(crate) async fn list_owned_subagents(
        &self,
        parent: &InstanceId,
    ) -> Result<Vec<SubagentRecord>, RuntimeError> {
        let mut records = self.store.list_subagents(parent).await?;
        let active = self
            .active_subagents
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for record in &mut records {
            if record.status == SubagentStatus::Running
                && !active.contains_key(&record.instance_id().canonical())
            {
                record.status = SubagentStatus::Stopped;
            }
        }
        Ok(records)
    }

    fn live_cancel(&self, instance_id: &InstanceId) -> Option<CancellationToken> {
        self.active_subagents
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&instance_id.canonical())
            .map(|e| e.cancel.clone())
    }

    async fn wait_until_idle(&self, instance_id: &InstanceId) {
        let deadline = tokio::time::Instant::now() + STOP_WAIT;
        while self.is_subagent_live(instance_id) && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    pub(crate) fn stop_tree_subagents(&self, root: &InstanceId) {
        let root = root.canonical();
        let tokens: Vec<CancellationToken> = self
            .active_subagents
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|entry| entry.root_canonical == root)
            .map(|entry| entry.cancel.clone())
            .collect();
        for token in tokens {
            token.cancel();
        }
    }

    pub(crate) async fn stop_owned_subagent(
        &self,
        parent: &InstanceId,
        subagent_id: &str,
    ) -> Result<bool, RuntimeError> {
        let instance_id = self
            .owned_subagent(parent, subagent_id)
            .await?
            .instance_id();
        let Some(token) = self.live_cancel(&instance_id) else {
            return Ok(false);
        };
        token.cancel();
        self.wait_until_idle(&instance_id).await;
        Ok(true)
    }

    pub(crate) async fn discard_owned_subagent(
        &self,
        parent: &InstanceId,
        subagent_id: &str,
    ) -> Result<Vec<String>, RuntimeError> {
        let Ok(record) = self.owned_subagent(parent, subagent_id).await else {
            return Ok(Vec::new());
        };
        let instance_id = record.instance_id();
        let _deleting = self.begin_deleting(&instance_id);
        let running = self.store.subagent_tree(&instance_id).await?;
        let _deleting_running: Vec<_> = running.iter().map(|id| self.begin_deleting(id)).collect();
        self.stop_resident(&instance_id).await?;
        self.stop_subagents(&instance_id, &running).await?;
        for child in &running {
            self.stop_resident(child).await?;
        }
        let lock = self.acquire_instance_lock(&instance_id).await;
        let tree = self.store.subagent_tree(&instance_id).await?;
        let _deleting_tree: Vec<_> = tree.iter().map(|id| self.begin_deleting(id)).collect();
        for child in tree.iter().filter(|id| !running.contains(id)) {
            self.stop_subagents(child, &[]).await?;
            self.stop_resident(child).await?;
        }
        let mut doomed = vec![instance_id.clone()];
        doomed.extend(tree);
        self.run_plugin_cleanup(&doomed).await?;
        let result = match self
            .store
            .discard_subagent(subagent_id, now_epoch_ms())
            .await
        {
            Ok(ids) => Ok(ids),
            Err(StoreError::AlreadyLeased { instance_id }) => Err(RuntimeError::Validation(
                format!("subagent instance '{instance_id}' is still running"),
            )),
            Err(error) => Err(error.into()),
        };
        if result.is_ok() {
            for id in &doomed {
                self.forget_instance_state(id).await;
            }
        }
        drop(lock);
        if result.is_ok() {
            self.prune_instance_lock(&instance_id).await;
        }
        result
    }
}

impl BorrilRuntime {
    /// Spawns a subagent for the caller's turn and waits for its run to end.
    ///
    /// The subagent is a durable instance. Its record, with the task, is written before it
    /// runs, and its ID is derived from the caller's instance, turn and tool call, so spawning
    /// again for the same call reattaches to it: a finished subagent returns its stored
    /// result without running again, and a stopped one continues with its history. A
    /// cancelled caller stops the subagent, which keeps its work.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::SubagentNotAllowed`] when the caller's template doesn't allow the
    /// child template, [`RuntimeError::SubagentDepthExceeded`] past the depth limit, and
    /// [`RuntimeError::Store`] when the record can't be written, including when the caller's
    /// instance does not exist in the store.
    pub async fn spawn_subagent(
        &self,
        parent_ctx: &ActorContext,
        req: SubagentRequest,
    ) -> Result<SubagentResult, RuntimeError> {
        self.inner().spawn_subagent_internal(parent_ctx, req).await
    }

    /// Spawns several subagents for the caller's turn and waits for all of them.
    ///
    /// Siblings that share a cached prefix wait up to `stagger_timeout` for the first of them
    /// to warm the provider's cache. Results come back in request order.
    ///
    /// # Errors
    ///
    /// Returns the first error from validating or recording a request, before any subagent runs.
    pub async fn spawn_subagent_batch(
        &self,
        parent_ctx: &ActorContext,
        reqs: Vec<SubagentRequest>,
        stagger_timeout: Duration,
    ) -> Result<Vec<SubagentResult>, RuntimeError> {
        self.inner()
            .spawn_subagent_batch_internal(parent_ctx, reqs, stagger_timeout)
            .await
    }

    /// Lists the subagents an instance spawned, oldest first.
    ///
    /// A subagent whose run was interrupted by a restart is reported as stopped.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Store`] when the store can't be read.
    pub async fn subagents(
        &self,
        parent: &InstanceId,
    ) -> Result<Vec<SubagentRecord>, RuntimeError> {
        self.inner().list_owned_subagents(parent).await
    }

    /// Continues one of an instance's subagents and waits for the run to end.
    ///
    /// With a `message`, the subagent gets it as a new turn after its earlier history. Without
    /// one, a stopped or failed subagent is told to continue its task, a subagent waiting for
    /// an approval asks for it again through `parent`, and a completed one returns its result.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Validation`] when `parent` has no such subagent, it is already
    /// running, or the message is longer than [`MAX_SUBAGENT_MESSAGE_CHARS`].
    pub async fn resume_subagent(
        &self,
        parent: &InstanceId,
        subagent_id: &str,
        message: Option<String>,
    ) -> Result<SubagentResult, RuntimeError> {
        self.inner()
            .resume_subagent_internal(Caller::Host(parent.clone()), subagent_id, message)
            .await
    }

    /// Answers the approval a waiting subagent of `parent` asks for and waits for its run to end.
    ///
    /// `parent` is the instance that spawned the subagent or the session at the root of its
    /// tree. The subagent continues the turn it suspended, with `decision` applied to the call
    /// it asked about. Use this once no turn of `parent` waits on the subagent, for example after
    /// the parent's turn moved on or after a restart. While a parent turn still waits, the
    /// question reaches the host as that turn's suspension, answered with
    /// [`BorrilRuntime::resume`] on `parent`.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::InvalidResume`] when the subagent isn't waiting for
    /// `interaction_id`, and [`RuntimeError::Validation`] when `parent` has no such subagent or
    /// a parent turn is still waiting on it.
    pub async fn answer_subagent(
        &self,
        parent: &InstanceId,
        subagent_id: &str,
        interaction_id: &str,
        decision: ResumeDecision,
    ) -> Result<SubagentResult, RuntimeError> {
        self.answer_subagent_with(
            parent,
            subagent_id,
            interaction_id,
            decision,
            borril_kernel::Answerer::default(),
        )
        .await
    }

    /// Answers a waiting subagent as [`answer_subagent`](Self::answer_subagent) does, naming
    /// who answered; the answer is stored with the subagent's durable events.
    ///
    /// # Errors
    ///
    /// The errors of [`answer_subagent`](Self::answer_subagent).
    pub async fn answer_subagent_with(
        &self,
        parent: &InstanceId,
        subagent_id: &str,
        interaction_id: &str,
        decision: ResumeDecision,
        answerer: borril_kernel::Answerer,
    ) -> Result<SubagentResult, RuntimeError> {
        self.inner()
            .answer_subagent_internal(parent, subagent_id, interaction_id, decision, answerer)
            .await
    }

    /// Stops a running subagent of `parent`, keeping its history so it can be resumed.
    ///
    /// Waits until the subagent has stopped. Returns `false` if it was not running.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Validation`] when `parent` has no such subagent.
    pub async fn stop_subagent(
        &self,
        parent: &InstanceId,
        subagent_id: &str,
    ) -> Result<bool, RuntimeError> {
        self.inner().stop_owned_subagent(parent, subagent_id).await
    }

    /// Deletes a subagent of `parent`, its own subagents and all of their work.
    ///
    /// A running subagent is stopped first. Every registered plugin then removes what it keeps
    /// for each discarded subagent through
    /// [`Plugin::on_instance_deleted`](crate::Plugin::on_instance_deleted), before the store
    /// rows are removed. Returns `false` if `parent` has no such subagent.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Validation`] when the subagent can't be stopped in time,
    /// [`RuntimeError::PluginCleanup`] when a plugin can't remove its data (in which case the
    /// store keeps the subagent's rows so a retry or [`delete_instance`](Self::delete_instance)
    /// can finish), and [`RuntimeError::Store`] when the store can't delete it.
    pub async fn discard_subagent(
        &self,
        parent: &InstanceId,
        subagent_id: &str,
    ) -> Result<bool, RuntimeError> {
        Ok(!self
            .inner()
            .discard_owned_subagent(parent, subagent_id)
            .await?
            .is_empty())
    }
}

struct Progress {
    events: Option<EventBus>,
    root_turn_id: String,
    subagent_id: String,
}

impl Progress {
    fn emit(&self, status: &str) {
        if let Some(bus) = &self.events {
            bus.emit_host(HostEvent::SubagentProgress {
                turn_id: self.root_turn_id.clone(),
                subagent_id: self.subagent_id.clone(),
                status: status.to_string(),
            });
        }
    }
}

async fn run_child(rt: Arc<RuntimeInner>, run: ChildRun, registered: Registered) -> SubagentResult {
    let instance_id = run.record.instance_id();
    let Registered {
        _guard,
        permit,
        semaphore,
    } = registered;

    let acquired = tokio::select! {
        biased;
        () = run.driver.cancel.cancelled() => None,
        p = semaphore.acquire_owned() => p.ok(),
    };
    let Some(acquired) = acquired else {
        return SubagentResult::not_run(
            &run.record,
            "subagent cancelled while waiting for fanout slot",
        );
    };
    *permit.lock().unwrap_or_else(|e| e.into_inner()) = Some(acquired);

    let _lock = rt.acquire_instance_lock(&instance_id).await;
    let progress = Progress {
        events: run.driver.root_events.clone(),
        root_turn_id: run.driver.root_turn_id.clone(),
        subagent_id: run.record.subagent_id.clone(),
    };
    progress.emit(if run.record.runs == 0 {
        "started"
    } else {
        "resumed"
    });
    ChildLoop::new(rt.clone(), run, progress).drive().await
}

#[allow(clippy::large_enum_variant)]
enum Flow {
    Continue,
    Done(SubagentResult),
}

enum Decision {
    Resume(ResumeDecision),
    Cancelled,
    TimedOut,
}

struct ChildLoop {
    rt: Arc<RuntimeInner>,
    config: RuntimeConfig,
    mode: PermissionMode,
    instance_id: InstanceId,
    record: SubagentRecord,
    input: Option<ChildInput>,
    template: Arc<TemplateSpec>,
    tools: ScopedToolRegistry,
    pinned_tools: PinnedTools,
    template_generation: u64,
    policy_cache: Option<(u64, Arc<ToolPolicies>)>,
    provider: Arc<dyn ModelProvider>,
    hooks: HookSlot,
    session_context: Vec<crate::prompts::SessionContextSource>,
    judge_guidance: Vec<String>,
    gates: Arc<HashMap<String, Arc<dyn VerifierGateHandler>>>,
    driver: ChildDriver,
    prefix_gate: Option<PrefixGateRole>,
    progress: Progress,
    turn_id: String,
    held_lease: Option<HeldLease>,
    unread_receipts: Vec<(ToolReceipt, bool)>,
    cancel_sent: bool,
    latest_text: Option<String>,
    internal_tx: mpsc::Sender<KernelEvent>,
    internal_rx: mpsc::Receiver<KernelEvent>,
    active_stream: Option<ActiveStreamTask>,
    active_batch: Option<ActiveBatch>,
    active_gate_cancel: Option<CancellationToken>,
    active_backoff_cancel: Option<CancellationToken>,
    active_judge_cancel: Option<CancellationToken>,
    model_calls: ModelCallTracker,
    speculative_reads: Arc<Mutex<SpeculativeMap>>,
    speculative_cancel: CancellationToken,
    speculative_dedup: Arc<StdMutex<HashSet<String>>>,
    issued_call_ids: Arc<StdMutex<HashSet<String>>>,
    provider_session: SharedProviderSession,
    fallback_session: SharedProviderSession,
}

impl ChildLoop {
    async fn epoch_facts(&self, now_ms: u64) -> borril_kernel::EpochFacts {
        let resident_zone = self
            .rt
            .residents
            .read()
            .await
            .get(&self.record.root_id)
            .map(|root| {
                root.timezone
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
            });
        let root = crate::store::shared::split_canonical(&self.record.root_id);
        let stored_zone = match (resident_zone, &root) {
            (Some(zone), _) => zone,
            (None, Some(root)) => self.rt.store.instance_timezone(root).await.ok().flatten(),
            (None, None) => None,
        };
        let root_template_zone = match &root {
            Some(root) => self
                .rt
                .templates
                .read()
                .await
                .get(&root.template_id)
                .and_then(|entry| entry.spec.time.timezone.clone()),
            None => None,
        };
        let zone = stored_zone
            .or(root_template_zone)
            .or_else(|| self.template.time.timezone.clone());
        let mut facts =
            crate::prompts::epoch_facts(&self.session_context, zone.as_deref(), now_ms).await;
        let notebook_cfg = self
            .rt
            .templates
            .read()
            .await
            .get(&self.template.id)
            .and_then(|entry| entry.notebook.clone());
        if let Some(cfg) = notebook_cfg {
            if let Ok(pinned) = self
                .rt
                .store
                .notebook_pinned(&self.driver.root_instance_id)
                .await
            {
                facts
                    .environment
                    .extend(crate::notebook::render_pinned_epoch_lines(
                        &pinned,
                        cfg.max_pinned_bytes,
                    ));
            }
            if let Ok(entries) = self
                .rt
                .store
                .notebook_list(&self.driver.root_instance_id, None)
                .await
                && let Some(line) = crate::notebook::render_unpinned_epoch_manifest(&entries)
            {
                facts.environment.push(line);
            }
        }
        facts
    }

    fn new(rt: Arc<RuntimeInner>, mut run: ChildRun, progress: Progress) -> Self {
        run.driver.tree_budget = Arc::new(ExecutionTreeBudget::for_child(run.driver.tree_budget));
        let (internal_tx, internal_rx) = mpsc::channel::<KernelEvent>(64);
        let config = rt.config_snapshot();
        let speculative_cancel = run.driver.cancel.child_token();
        let mode = run.mode(&rt);
        Self {
            config,
            mode,
            instance_id: run.record.instance_id(),
            turn_id: String::new(),
            record: run.record,
            input: Some(run.input),
            template: run.template,
            tools: run.tools,
            pinned_tools: run.pinned_tools,
            template_generation: run.template_generation,
            policy_cache: None,
            provider: run.provider,
            hooks: run.hooks,
            session_context: run.session_context,
            judge_guidance: run.judge_guidance,
            gates: run.gates,
            driver: run.driver,
            prefix_gate: run.prefix_gate,
            progress,
            held_lease: None,
            unread_receipts: Vec::new(),
            cancel_sent: false,
            latest_text: None,
            internal_tx,
            internal_rx,
            active_stream: None,
            active_batch: None,
            active_gate_cancel: None,
            active_backoff_cancel: None,
            active_judge_cancel: None,
            model_calls: ModelCallTracker::default(),
            speculative_reads: Arc::new(Mutex::new(HashMap::new())),
            speculative_cancel,
            speculative_dedup: Arc::new(StdMutex::new(HashSet::new())),
            issued_call_ids: Arc::new(StdMutex::new(HashSet::new())),
            provider_session: Arc::new(Mutex::new(None)),
            fallback_session: Arc::new(Mutex::new(None)),
            rt,
        }
    }

    fn note_latest_text(&mut self, entry: &borril_kernel::FrameEntry) {
        let text = match &entry.kind {
            FrameEntryKind::AssistantText { text, .. } => Some(text),
            FrameEntryKind::AssistantToolCalls {
                text: Some(text), ..
            } => Some(text),
            _ => None,
        };
        if let Some(text) = text.filter(|t| !t.trim().is_empty()) {
            self.latest_text = Some(text.clone());
        }
    }

    fn result(&self, outcome: TurnOutcome) -> SubagentResult {
        SubagentResult {
            subagent_id: self.record.subagent_id.clone(),
            template_id: self.record.template_id.clone(),
            status: SubagentStatus::from_outcome(&outcome),
            outcome,
            latest_text: self.latest_text.clone(),
        }
    }

    fn failed(&self, code: FailureCode, detail: impl Into<String>) -> SubagentResult {
        self.result(TurnOutcome::Failed {
            code,
            detail: detail.into(),
            usage: TokenUsage::default(),
        })
    }

    fn waiting(&self, interaction: PendingInteraction) -> SubagentResult {
        self.result(TurnOutcome::Suspended {
            interaction,
            usage: TokenUsage::default(),
        })
    }

    async fn claim(&mut self) -> Result<InstanceState, Box<SubagentResult>> {
        let lease_ms = self.config.lease_ms;
        let (mut hydrated, held_lease) = match self
            .rt
            .claim_instance_hydrated(&self.instance_id, lease_ms)
            .await
        {
            Ok(h) => h,
            Err(StoreError::AlreadyLeased { .. }) => {
                return Err(Box::new(self.failed(
                    FailureCode::Cancelled,
                    "the subagent is still held by an earlier run; try again when its lease expires",
                )));
            }
            Err(error) => {
                return Err(Box::new(self.failed(
                    FailureCode::ModelFatal,
                    format!("could not load the subagent: {error}"),
                )));
            }
        };
        self.held_lease = Some(held_lease);
        self.unread_receipts = std::mem::take(&mut hydrated.receipts);
        let (state, template, provider) = self
            .rt
            .prepare_claimed_instance(
                &self.instance_id,
                &self.driver.root_instance_id,
                hydrated,
                self.template.clone(),
                self.provider.clone(),
                self.driver.tree_budget.clone(),
                true,
            )
            .await;
        self.template = template;
        self.provider = provider;
        Ok(state)
    }

    async fn resolve_provider(
        &self,
        provider_id: &str,
    ) -> Result<Arc<dyn ModelProvider>, RuntimeError> {
        if provider_id == self.provider.id() {
            return Ok(self.provider.clone());
        }
        self.rt
            .get_provider(provider_id)
            .await
            .ok_or_else(|| self.rt.missing_provider(provider_id))
    }

    fn brief_delivered(&self, state: &InstanceState) -> bool {
        let prefix = format!("{}.", self.record.subagent_id);
        state.checkpoint_seq > self.record.seed_seq
            || state.frame.entries().iter().any(|e| {
                e.turn_id.starts_with(&prefix) && matches!(e.kind, FrameEntryKind::UserInput { .. })
            })
    }

    async fn drive(mut self) -> SubagentResult {
        let mut state = match self.claim().await {
            Ok(state) => state,
            Err(result) => {
                self.progress.emit(result.status.as_str());
                return *result;
            }
        };
        let result = self.drive_with(&mut state).await;
        self.shutdown_inflight().await;
        if self.held_lease.is_some() {
            let lifecycle = if state.lifecycle == LifecycleState::Suspended {
                "suspended"
            } else {
                "hibernated"
            };
            self.give_back_lease(state.fence, lifecycle).await;
        }
        self.progress.emit(result.status.as_str());
        result
    }

    async fn give_back_lease(&self, fence: u64, lifecycle: &str) {
        self.rt
            .abandoned_leases
            .give_back(&self.instance_id, fence, || {
                self.rt.store.release_lease_fenced(
                    &self.instance_id,
                    fence,
                    lifecycle,
                    now_epoch_ms(),
                )
            })
            .await;
    }

    fn recover_receipts(&mut self, state: &mut InstanceState) -> Vec<Effect> {
        receipts_recovered(std::mem::take(&mut self.unread_receipts))
            .into_iter()
            .flat_map(|event| borril_kernel::step(state, event))
            .collect()
    }

    async fn drive_with(&mut self, state: &mut InstanceState) -> SubagentResult {
        let effects = self.recover_receipts(state);
        if let Flow::Done(result) = self.process(state, effects).await {
            return result;
        }
        let input = self.input.take().unwrap_or(ChildInput::Continue);
        let payload = match input {
            ChildInput::Pending => match state.suspended.as_ref() {
                Some(snapshot) => {
                    self.turn_id = snapshot.turn_id.clone();
                    let interaction = snapshot.interaction.clone();
                    self.give_back_lease(state.fence, "suspended").await;
                    self.held_lease = None;
                    let effects = match self.resume_after_decision(state, interaction).await {
                        Ok(effects) => effects,
                        Err(result) => return *result,
                    };
                    return self.run_loop(state, effects).await;
                }
                None => json!({ "message": CONTINUE_MESSAGE }),
            },
            ChildInput::Answer {
                interaction_id,
                decision,
                answerer,
            } => {
                return match state.suspended.as_ref() {
                    Some(snapshot) if snapshot.interaction.interaction_id == interaction_id => {
                        let turn_id = snapshot.turn_id.clone();
                        self.turn_id = turn_id.clone();
                        run_before_resume_hook(
                            &self.hooks,
                            self.config.hook_timeout,
                            &self.instance_id,
                            &turn_id,
                        )
                        .await;
                        let effects = self
                            .step(
                                state,
                                KernelEvent::HostResume {
                                    interaction_id,
                                    decision,
                                    now_ms: now_epoch_ms(),
                                    answerer,
                                },
                            )
                            .await;
                        let effects = match effects {
                            Ok(effects) => effects,
                            Err(result) => return *result,
                        };
                        self.run_loop(state, effects).await
                    }
                    Some(snapshot) => self.waiting(snapshot.interaction.clone()),
                    None => self.failed(
                        FailureCode::Cancelled,
                        "the subagent is no longer waiting for that approval",
                    ),
                };
            }
            ChildInput::Continue if !self.brief_delivered(state) => self.record.task.clone(),
            ChildInput::Continue => json!({ "message": CONTINUE_MESSAGE }),
            ChildInput::Send(payload) => payload,
        };

        if state.suspended.is_some() {
            let effects = self
                .step(
                    state,
                    KernelEvent::CancelRequested {
                        reason: CancelReason::UserStop {
                            scope: CancelScope::Turn,
                        },
                    },
                )
                .await;
            let effects = match effects {
                Ok(effects) => effects,
                Err(result) => return *result,
            };
            if let Flow::Done(result) = self.process(state, effects).await {
                return result;
            }
        }

        let run_number = match self
            .rt
            .store
            .begin_subagent_run(&self.record.subagent_id, now_epoch_ms())
            .await
        {
            Ok(n) => n,
            Err(error) => {
                return self.failed(
                    FailureCode::ModelFatal,
                    format!("could not record the subagent run: {error}"),
                );
            }
        };
        self.turn_id = format!("{}.{run_number}", self.record.subagent_id);
        let now_ms = now_epoch_ms();
        let epoch = if state.needs_epoch_context() {
            Some(self.epoch_facts(now_ms).await)
        } else {
            None
        };
        let envelope = Envelope {
            turn_id: self.turn_id.clone(),
            port_id: self.record.port_id.clone(),
            sender: self.driver.sender.clone(),
            payload,
            attachments: Vec::new(),
            host_truth: None,
            timestamp_ms: now_ms,
            preamble: Vec::new(),
            provenance: borril_kernel::Provenance {
                delegated: matches!(self.driver.sender, SenderRef::Instance(_)),
                attended: self.driver.attended,
                ..Default::default()
            },
        };
        let effects = self
            .step(
                state,
                KernelEvent::MailboxPop {
                    envelope,
                    now_ms,
                    zone: None,
                    turn_started_at_ms: None,
                    turn_spent_before_microdollars: 0,
                    epoch,
                },
            )
            .await;
        match effects {
            Ok(effects) => self.run_loop(state, effects).await,
            Err(result) => *result,
        }
    }

    async fn run_loop(
        &mut self,
        state: &mut InstanceState,
        effects: Vec<Effect>,
    ) -> SubagentResult {
        let renew_every = Duration::from_millis((self.config.lease_ms / 3).max(1_000));
        let mut lease_tick =
            tokio::time::interval_at(tokio::time::Instant::now() + renew_every, renew_every);
        lease_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut flow = self.process(state, effects).await;
        loop {
            if let Flow::Done(result) = flow {
                return result;
            }
            let cancel = self.driver.cancel.clone();
            let event = tokio::select! {
                biased;
                () = cancel.cancelled(), if !self.cancel_sent => {
                    self.cancel_sent = true;
                    if let Some(c) = self.active_judge_cancel.take() {
                        c.cancel();
                    }
                    if state.active_turn.is_none() {
                        return self.failed(FailureCode::Cancelled, "subagent stopped");
                    }
                    if let Some(stream) = self.active_stream.as_ref() {
                        let partial = stream
                            .visible_text
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .clone();
                        if !partial.is_empty() {
                            let _ = borril_kernel::step(
                                state,
                                KernelEvent::ModelPartialText {
                                    request_id: stream.request_id,
                                    accumulated_text: partial,
                                },
                            );
                        }
                    }
                    KernelEvent::CancelRequested {
                        reason: CancelReason::UserStop { scope: CancelScope::Turn },
                    }
                }
                maybe = self.internal_rx.recv() => match maybe {
                    Some(ev) => {
                        if matches!(ev, KernelEvent::ModelCompleted { .. } | KernelEvent::ModelFailed { .. }) {
                            self.active_stream = None;
                        }
                        if let KernelEvent::ModelCompleted { request_id, .. } = &ev {
                            self.model_calls.completed(*request_id);
                        }
                        ev
                    }
                    None => {
                        return self.failed(FailureCode::Cancelled, "subagent event channel closed");
                    }
                },
                _ = lease_tick.tick() => {
                    let now = now_epoch_ms();
                    match self
                        .rt
                        .store
                        .renew_lease_fenced(
                            &self.instance_id,
                            state.fence,
                            now.saturating_add(self.config.lease_ms),
                            now,
                        )
                        .await
                    {
                        Err(StoreError::FenceLost { expected, observed, .. }) => {
                            KernelEvent::FenceLost { expected, observed }
                        }
                        _ => continue,
                    }
                }
            };
            flow = match self.step(state, event).await {
                Ok(effects) => self.process(state, effects).await,
                Err(result) => Flow::Done(*result),
            };
        }
    }

    async fn await_decision(&self, interaction: &PendingInteraction) -> Decision {
        let (resume_tx, resume_rx) = oneshot::channel::<ResumeDecision>();
        let token = NEXT_PROXY_TOKEN.fetch_add(1, Ordering::Relaxed);
        let key = (
            self.driver.root_instance_id.canonical(),
            interaction.interaction_id.clone(),
        );
        self.rt
            .release_answer(&self.driver.root_instance_id, &interaction.interaction_id);
        self.rt
            .proxied_interactions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                key.clone(),
                ProxiedInteractionEntry {
                    token,
                    parent_turn_id: self.driver.root_turn_id.clone(),
                    template_id: self.instance_id.template_id.clone(),
                    interaction: interaction.clone(),
                    sender: resume_tx,
                },
            );
        let _proxy_guard = ProxiedInteractionGuard {
            key,
            token,
            map: self.rt.proxied_interactions.clone(),
        };
        self.progress.emit("suspended");
        if let Some(bus) = &self.driver.root_events {
            bus.emit_host(HostEvent::TurnSuspended {
                turn_id: self.driver.root_turn_id.clone(),
                interaction: interaction.clone(),
            });
        }
        tokio::select! {
            biased;
            () = self.driver.cancel.cancelled() => Decision::Cancelled,
            () = tokio::time::sleep(self.config.hitl_proxy_timeout) => Decision::TimedOut,
            res = resume_rx => match res {
                Ok(d) => Decision::Resume(d),
                Err(_) => Decision::Cancelled,
            },
        }
    }

    async fn resume_after_decision(
        &mut self,
        state: &mut InstanceState,
        interaction: PendingInteraction,
    ) -> Result<Vec<Effect>, Box<SubagentResult>> {
        let decision = match self.await_decision(&interaction).await {
            Decision::Resume(decision) => decision,
            Decision::Cancelled | Decision::TimedOut => {
                return Err(Box::new(self.waiting(interaction)));
            }
        };
        self.progress.emit("resumed");
        *state = self.claim().await?;
        if let Some(suspended) = state.suspended.as_ref() {
            let turn_id = suspended.turn_id.clone();
            run_before_resume_hook(
                &self.hooks,
                self.config.hook_timeout,
                &self.instance_id,
                &turn_id,
            )
            .await;
        }
        let mut effects = self.recover_receipts(state);
        effects.extend(
            self.step(
                state,
                KernelEvent::HostResume {
                    interaction_id: interaction.interaction_id,
                    decision,
                    now_ms: now_epoch_ms(),
                    answerer: Default::default(),
                },
            )
            .await?,
        );
        Ok(effects)
    }

    async fn shutdown_inflight(&mut self) {
        if let Some(prev) = self.active_stream.take() {
            prev.cancel_gracefully().await;
        }
        if let Some(batch) = self.active_batch.take() {
            batch.stop();
        }
        for slot in [
            &mut self.active_gate_cancel,
            &mut self.active_backoff_cancel,
            &mut self.active_judge_cancel,
        ] {
            if let Some(c) = slot.take() {
                c.cancel();
            }
        }
        self.speculative_cancel.cancel();
        clear_speculative_reads(&self.speculative_reads).await;
    }

    async fn reset_speculation(&mut self) {
        self.speculative_cancel.cancel();
        clear_speculative_reads(&self.speculative_reads).await;
        self.speculative_reads = Arc::new(Mutex::new(HashMap::new()));
        self.speculative_cancel = self.driver.cancel.child_token();
    }

    fn tool_ctx(
        &self,
        state: &InstanceState,
        turn_id: String,
        cancel: CancellationToken,
    ) -> ActorContext {
        let mut ctx = ActorContext::new(
            self.instance_id.clone(),
            self.driver.root_instance_id.clone(),
            state.fence,
            turn_id,
            self.driver.root_turn_id.clone(),
            self.record.depth,
            self.template_generation,
            None,
            self.driver.tree_budget.clone(),
            cancel,
            false,
            false,
        );
        ctx.attended = self.driver.attended;
        ctx
    }

    async fn refresh_policies(&mut self, state: &mut InstanceState) -> Arc<ToolPolicies> {
        let generation = self.rt.registry_generation.load(Ordering::SeqCst);
        if let Some((seen, policies)) = self.policy_cache.as_ref()
            && *seen == generation
        {
            state.replace_template(policies.template.clone());
            let policies = policies.clone();
            self.refresh_permissions(state, &policies).await;
            return policies;
        }
        let policies = Arc::new(
            self.rt
                .tool_policies_for(&self.template, &self.pinned_tools)
                .await,
        );
        state.replace_template(policies.template.clone());
        self.policy_cache = Some((generation, policies.clone()));
        self.refresh_permissions(state, &policies).await;
        policies
    }

    async fn judge(&self, state: &InstanceState) -> Option<(Arc<dyn ModelProvider>, ModelRef)> {
        let template = self.rt.template_permissions(&state.template.id);
        let model = judge_model(state, &template)?;
        let provider = self.rt.get_provider(&model.provider).await?;
        Some((provider, model))
    }

    async fn refresh_mode(&mut self) {
        let Some(caller) = self.rt.live_caller_mode(&self.driver.caller).await else {
            return;
        };
        let current = self
            .rt
            .template_permissions(&self.template.id)
            .mode
            .stricter(caller);
        let mode = self.mode.stricter(current);
        if mode == self.mode {
            return;
        }
        self.mode = mode;
        if let Some(entry) = self
            .rt
            .active_subagents
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&self.instance_id.canonical())
        {
            entry.mode = entry.mode.stricter(mode);
        }
    }

    async fn refresh_permissions(&mut self, state: &mut InstanceState, policies: &ToolPolicies) {
        self.refresh_mode().await;
        let judge_available = self.judge(state).await.is_some();
        let mut inputs = self
            .rt
            .permission_scope(&self.driver.root_instance_id, policies);
        inputs.session_grants.clear();
        let permissions = crate::permissions::permission_settings(
            self.mode,
            policies,
            judge_available,
            self.hooks.snapshot().await.is_some(),
            inputs,
        );
        state.set_permissions(permissions);
    }

    async fn step(
        &mut self,
        state: &mut InstanceState,
        event: KernelEvent,
    ) -> Result<Vec<Effect>, Box<SubagentResult>> {
        self.refresh_policies(state).await;
        note_calls_before_a_stop(
            self.rt.store.as_ref(),
            state,
            &event,
            self.active_batch.as_ref(),
        )
        .await
        .map_err(|error| Box::new(self.store_failure(error)))?;
        Ok(borril_kernel::step(state, event))
    }

    async fn process(&mut self, state: &mut InstanceState, mut effects: Vec<Effect>) -> Flow {
        let mut finished: Option<TurnOutcome> = None;
        let mut idx = 0;
        while idx < effects.len() {
            let effect = effects[idx].clone();
            idx += 1;
            let policies = self.refresh_policies(state).await;
            let lease_ms = self.config.lease_ms;
            match effect {
                Effect::PersistFrameAppend { fence, entries } => {
                    for entry in &entries {
                        self.note_latest_text(entry);
                    }
                    let baseline = state.host_truth_baseline.clone();
                    let res = retry_store_op(|| {
                        self.rt.store.append_frame_fenced(
                            &self.instance_id,
                            fence,
                            &entries,
                            &[],
                            Some(&baseline),
                            lease_ms,
                            now_epoch_ms(),
                        )
                    })
                    .await;
                    match res {
                        Ok(()) => {}
                        Err(StoreError::FenceLost {
                            expected, observed, ..
                        }) => effects.extend(borril_kernel::step(
                            state,
                            KernelEvent::FenceLost { expected, observed },
                        )),
                        Err(error) => return Flow::Done(self.store_failure(error)),
                    }
                }
                Effect::PersistToolCalls {
                    fence,
                    batch_id,
                    assistant_entry,
                } => {
                    self.note_latest_text(&assistant_entry);
                    let res = retry_store_op(|| {
                        self.rt.store.append_frame_fenced(
                            &self.instance_id,
                            fence,
                            std::slice::from_ref(&assistant_entry),
                            &[],
                            None,
                            lease_ms,
                            now_epoch_ms(),
                        )
                    })
                    .await;
                    let ack = match res {
                        Ok(()) => KernelEvent::ToolCallsPersisted { batch_id },
                        Err(StoreError::FenceLost {
                            expected, observed, ..
                        }) => KernelEvent::FenceLost { expected, observed },
                        Err(error) => return Flow::Done(self.store_failure(error)),
                    };
                    effects.extend(borril_kernel::step(state, ack));
                }
                Effect::PersistSuspension { fence, snapshot }
                    if snapshot.interaction.kind == JUDGE_INTERACTION_KIND =>
                {
                    let interaction_id = snapshot.interaction.interaction_id.clone();
                    let res = retry_store_op(|| {
                        self.rt.store.persist_judge_wait_fenced(
                            &self.instance_id,
                            fence,
                            &snapshot,
                            now_epoch_ms(),
                        )
                    })
                    .await;
                    let event = match res {
                        Ok(()) => KernelEvent::SuspensionPersisted { interaction_id },
                        Err(StoreError::FenceLost {
                            expected, observed, ..
                        }) => KernelEvent::FenceLost { expected, observed },
                        Err(error) => return Flow::Done(self.store_failure(error)),
                    };
                    effects.extend(borril_kernel::step(state, event));
                }
                Effect::ReviewToolCalls { batch_id, calls } => {
                    let hooks = self.hooks.snapshot().await;
                    let hygiene = self.rt.hygiene.clone();
                    let timeout = self.config.hook_timeout;
                    let instance_id = self.instance_id.canonical();
                    let turn_id = state
                        .active_turn
                        .as_ref()
                        .map(|t| t.turn_id.clone())
                        .unwrap_or_else(|| self.turn_id.clone());
                    let tx = self.internal_tx.clone();
                    tokio::spawn(async move {
                        let reviews = review_tool_calls(
                            hooks,
                            &hygiene,
                            instance_id,
                            turn_id,
                            calls,
                            timeout,
                        )
                        .await;
                        let _ = tx
                            .send(KernelEvent::ToolCallsReviewed { batch_id, reviews })
                            .await;
                    });
                }
                Effect::JudgeToolCall { request } => {
                    if let Some(c) = self.active_judge_cancel.take() {
                        c.cancel();
                    }
                    let judge_cancel = CancellationToken::new();
                    self.active_judge_cancel = Some(judge_cancel.clone());
                    let judge = self.judge(state).await;
                    launch_judge(
                        judge,
                        self.rt.store.clone(),
                        self.instance_id.canonical(),
                        self.driver.root_turn_id.clone(),
                        request,
                        self.judge_guidance.clone(),
                        crate::spend_gate::SpendGate {
                            budget: self.driver.tree_budget.clone(),
                            pricing: self.rt.pricing.clone(),
                            limit: crate::spend_gate::spend_limit_for(&self.driver.tree_budget),
                        },
                        judge_cancel,
                        self.internal_tx.clone(),
                    );
                }
                Effect::PersistSuspension { fence, snapshot } => {
                    let interaction = snapshot.interaction.clone();
                    let event = HostEvent::TurnSuspended {
                        turn_id: snapshot.turn_id.clone(),
                        interaction: interaction.clone(),
                    };
                    let res = retry_store_op(|| {
                        self.rt.store.persist_suspension_fenced(
                            &self.instance_id,
                            fence,
                            &snapshot,
                            std::slice::from_ref(&event),
                            now_epoch_ms(),
                        )
                    })
                    .await;
                    match res {
                        Ok(()) => {}
                        Err(StoreError::FenceLost {
                            expected, observed, ..
                        }) => {
                            effects.extend(borril_kernel::step(
                                state,
                                KernelEvent::FenceLost { expected, observed },
                            ));
                            continue;
                        }
                        Err(error) => return Flow::Done(self.store_failure(error)),
                    }
                    self.held_lease = None;
                    self.rt
                        .release_answer(&self.instance_id, &interaction.interaction_id);
                    run_after_suspend_hook(
                        &self.hooks,
                        self.config.hook_timeout,
                        &self.instance_id,
                        &snapshot.turn_id,
                    )
                    .await;
                    let _ = borril_kernel::step(
                        state,
                        KernelEvent::SuspensionPersisted {
                            interaction_id: interaction.interaction_id.clone(),
                        },
                    );
                    self.shutdown_inflight().await;
                    effects.truncate(idx);
                    match self.resume_after_decision(state, interaction).await {
                        Ok(resumed) => effects.extend(resumed),
                        Err(result) => return Flow::Done(*result),
                    }
                }
                Effect::ClearSuspension { fence, answered } => {
                    let answered: Vec<HostEvent> = answered.into_iter().collect();
                    let res = retry_store_op(|| {
                        self.rt.store.clear_suspension_fenced(
                            &self.instance_id,
                            fence,
                            &answered,
                            now_epoch_ms(),
                        )
                    })
                    .await;
                    match res {
                        Ok(()) => {}
                        Err(StoreError::FenceLost {
                            expected, observed, ..
                        }) => {
                            effects.truncate(idx);
                            effects.extend(borril_kernel::step(
                                state,
                                KernelEvent::FenceLost { expected, observed },
                            ));
                        }
                        Err(error) => return Flow::Done(self.store_failure(error)),
                    }
                }
                Effect::CommitTurn {
                    fence,
                    turn_id,
                    outcome,
                    ..
                } => {
                    let now = now_epoch_ms();
                    let cost = state.tree_budget.cost();
                    let res = retry_store_op(|| {
                        self.rt.store.commit_turn_fenced(
                            &self.instance_id,
                            fence,
                            &turn_id,
                            &outcome,
                            &cost,
                            &state.core_profile,
                            state.core_profile_baseline.as_ref(),
                            lease_ms,
                            now,
                        )
                    })
                    .await;
                    if let Some(c) = self.active_gate_cancel.take() {
                        c.cancel();
                    }
                    if let Some(c) = self.active_backoff_cancel.take() {
                        c.cancel();
                    }
                    clear_speculative_reads(&self.speculative_reads).await;
                    let ack = match res {
                        Ok(()) => {
                            if turn_id == self.turn_id {
                                finished = Some(outcome.clone());
                            }
                            run_after_turn_hook(
                                &self.hooks,
                                self.config.hook_timeout,
                                &self.instance_id,
                                &turn_id,
                                &outcome,
                            )
                            .await;
                            KernelEvent::TurnCommitted {
                                turn_id,
                                cost,
                                now_ms: now,
                            }
                        }
                        Err(StoreError::FenceLost {
                            expected, observed, ..
                        }) => KernelEvent::FenceLost { expected, observed },
                        Err(error) => return Flow::Done(self.store_failure(error)),
                    };
                    effects.extend(borril_kernel::step(state, ack));
                }
                Effect::PersistCheckpoint {
                    fence,
                    checkpoint_seq,
                    summary,
                    core_profile_baseline,
                    host_truth_baseline,
                    thinking_floor_seq,
                } => {
                    if let Err(error) = retry_store_op(|| {
                        self.rt.store.advance_checkpoint_fenced(
                            &self.instance_id,
                            fence,
                            checkpoint_seq,
                            &summary,
                            &core_profile_baseline,
                            &host_truth_baseline,
                            thinking_floor_seq,
                            now_epoch_ms(),
                        )
                    })
                    .await
                    {
                        tracing::warn!(subagent_id = %self.record.subagent_id, %error, "could not persist a subagent checkpoint");
                    }
                }
                Effect::PruneContext {
                    candidates,
                    thinking_floor_seq,
                    ..
                } => {
                    let edits = bookmark_pruned_candidates(
                        self.rt.store.as_ref(),
                        &self.instance_id,
                        &candidates,
                        state.template.reads_artifacts(),
                        now_epoch_ms(),
                    )
                    .await;
                    let next_ev = if edits.is_empty() {
                        KernelEvent::ContextPruningFailed {
                            detail:
                                "could not bookmark subagent observations for mechanical compaction"
                                    .into(),
                        }
                    } else {
                        reset_provider_sessions(
                            &[&self.provider_session, &self.fallback_session],
                            borril_providers::CONTEXT_PRUNED_RESET,
                        )
                        .await;
                        KernelEvent::ContextPruned {
                            edits,
                            thinking_floor_seq,
                        }
                    };
                    effects.extend(borril_kernel::step(state, next_ev));
                }
                Effect::CompactContext {
                    fence,
                    reason,
                    new_checkpoint_seq,
                    entries_to_summarize,
                    previous_summary,
                    instructions,
                    request,
                    use_fallback,
                    thinking_floor_seq,
                    host_truth_baseline,
                    core_profile_baseline,
                } => {
                    let turn_id = state
                        .active_turn
                        .as_ref()
                        .map(|t| t.turn_id.clone())
                        .unwrap_or_else(|| self.turn_id.clone());
                    let summary = match self
                        .compact(
                            state,
                            turn_id.clone(),
                            reason,
                            entries_to_summarize,
                            previous_summary,
                            instructions.as_deref(),
                            request,
                            use_fallback,
                            new_checkpoint_seq,
                        )
                        .await
                    {
                        Ok(summary) => summary,
                        Err(detail) => {
                            effects.extend(borril_kernel::step(
                                state,
                                KernelEvent::CompactionFailed { detail },
                            ));
                            continue;
                        }
                    };
                    match retry_store_op(|| {
                        self.rt.store.advance_checkpoint_fenced(
                            &self.instance_id,
                            fence,
                            new_checkpoint_seq,
                            &summary,
                            &core_profile_baseline,
                            &host_truth_baseline,
                            thinking_floor_seq,
                            now_epoch_ms(),
                        )
                    })
                    .await
                    {
                        Ok(()) => {
                            let hook = self.hooks.snapshot().await;
                            run_after_compact_hook(
                                hook.as_ref(),
                                self.config.hook_timeout,
                                AfterCompactInput {
                                    instance_id: self.instance_id.canonical(),
                                    turn_id,
                                    reason,
                                    new_checkpoint_seq,
                                    summary_chars: summary.chars().count(),
                                },
                            )
                            .await;
                        }
                        Err(error) => {
                            tracing::warn!(subagent_id = %self.record.subagent_id, %error, "could not persist a subagent compaction");
                        }
                    }
                    effects.extend(borril_kernel::step(
                        state,
                        KernelEvent::CompactionCompleted {
                            summary,
                            new_checkpoint_seq,
                            epoch: Some(self.epoch_facts(now_epoch_ms()).await),
                        },
                    ));
                }
                Effect::CallModel {
                    request_id,
                    request,
                    use_fallback,
                    spend_limit,
                } => {
                    let started_at_ms = self.rt.cache_clock.now_ms();
                    if let Some(prev) = self.active_stream.take() {
                        prev.cancel_gracefully().await;
                    }
                    self.reset_speculation().await;
                    let resolved = if use_fallback
                        && let Some(fb) = self.template.model_policy.fallback.as_ref()
                    {
                        self.resolve_provider(&fb.provider).await.map(|provider| {
                            (provider, fb.model.clone(), self.fallback_session.clone())
                        })
                    } else {
                        Ok((
                            self.provider.clone(),
                            self.template.model_policy.primary.model.clone(),
                            self.provider_session.clone(),
                        ))
                    };
                    let (provider, model, session_slot) = match resolved {
                        Ok(resolved) => resolved,
                        Err(error) => {
                            effects.extend(borril_kernel::step(
                                state,
                                KernelEvent::ModelFailed {
                                    request_id,
                                    error: ModelError::InvalidRequest {
                                        detail: error.to_string(),
                                    },
                                    now_ms: now_epoch_ms(),
                                },
                            ));
                            continue;
                        }
                    };
                    self.model_calls.started(
                        request_id,
                        LastModelCall {
                            provider: provider.id().to_string(),
                            model: model.clone(),
                            started_at_ms,
                        },
                    );
                    let stream_cancel = self.driver.cancel.child_token();
                    let output_emitted = Arc::new(AtomicBool::new(false));
                    let visible_text = Arc::new(StdMutex::new(String::new()));
                    let step_index = state
                        .active_turn
                        .as_ref()
                        .map(|t| t.step_index)
                        .unwrap_or(0);
                    let turn_id = state
                        .active_turn
                        .as_ref()
                        .map(|t| t.turn_id.clone())
                        .unwrap_or_else(|| self.turn_id.clone());
                    let handle = spawn_model_stream_task(ModelStreamParams {
                        request_id,
                        turn_id,
                        root_turn_id: self.driver.root_turn_id.clone(),
                        step_index,
                        depth: self.record.depth,
                        instance_id: self.instance_id.clone(),
                        root_instance_id: self.driver.root_instance_id.clone(),
                        fence: state.fence,
                        prompt_cache_key: self.record.prompt_cache_key.clone(),
                        model_name: model,
                        template: state.template.clone(),
                        template_generation: self.template_generation,
                        tree_budget: self.driver.tree_budget.clone(),
                        spend_limit,
                        runtime: Some(Arc::downgrade(&self.rt)),
                        request,
                        session_slot,
                        provider,
                        pricing: self.rt.pricing.clone(),
                        tools: self.tools.clone(),
                        store: self.rt.store.clone(),
                        hygiene: self.rt.hygiene.clone(),
                        hooks: self.hooks.clone(),
                        telemetry: self.rt.telemetry.clone(),
                        events: None,
                        context: None,
                        internal_tx: self.internal_tx.clone(),
                        speculative_reads: self.speculative_reads.clone(),
                        speculative_cancel: self.speculative_cancel.clone(),
                        speculative_dedup: self.speculative_dedup.clone(),
                        issued_call_ids: self.issued_call_ids.clone(),
                        speculative_enabled: self.config.speculative_execution,
                        speculative_safe_tools: policies.speculative_safe.clone(),
                        tool_permissions: policies.permissions.clone(),
                        scrub_tags: self.config.scrub_tags.clone(),
                        tool_timeout: self.config.tool_timeout,
                        max_tool_timeout: self.config.max_tool_timeout,
                        hook_timeout: self.config.hook_timeout,
                        max_error_bytes: self.config.max_tool_error_bytes,
                        output_emitted: output_emitted.clone(),
                        visible_text: visible_text.clone(),
                        prefix_gate: self.prefix_gate.take(),
                        cancel: stream_cancel.clone(),
                    });
                    self.active_stream = Some(ActiveStreamTask {
                        request_id,
                        cancel: stream_cancel,
                        output_emitted,
                        visible_text,
                        handle: Some(handle),
                    });
                }
                Effect::CancelModelStream { .. } => {
                    if let Some(prev) = self.active_stream.take() {
                        prev.cancel_gracefully().await;
                    }
                    self.reset_speculation().await;
                    reset_provider_sessions(
                        &[&self.provider_session, &self.fallback_session],
                        "subagent_stream_cancelled",
                    )
                    .await;
                }
                Effect::ScheduleBackoff {
                    turn_id,
                    generation,
                    retry_at_ms,
                    ..
                } => {
                    if let Some(c) = self.active_backoff_cancel.take() {
                        c.cancel();
                    }
                    let cancel = self.driver.cancel.child_token();
                    self.active_backoff_cancel = Some(cancel.clone());
                    let wait_ms = retry_at_ms.saturating_sub(now_epoch_ms());
                    let tx = self.internal_tx.clone();
                    tokio::spawn(async move {
                        tokio::select! {
                            biased;
                            () = cancel.cancelled() => {}
                            () = tokio::time::sleep(Duration::from_millis(wait_ms)) => {
                                let _ = tx.send(KernelEvent::BackoffElapsed { turn_id, generation }).await;
                            }
                        }
                    });
                }
                Effect::ExecuteToolBatch { batch_id, calls } => {
                    let tool_cancel = self.driver.cancel.child_token();
                    let batch = ActiveBatch::new(tool_cancel.clone());
                    self.active_batch = Some(batch.clone());
                    let turn_id = state
                        .active_turn
                        .as_ref()
                        .map(|t| t.turn_id.clone())
                        .unwrap_or_else(|| self.turn_id.clone());
                    let budget_deadline = state
                        .turn_budget_deadline_ms()
                        .map(|deadline_ms| (turn_id.clone(), deadline_ms));
                    let ctx = self.tool_ctx(state, turn_id, tool_cancel);
                    let registry = self.tools.clone();
                    let store = self.rt.store.clone();
                    let hygiene = self.rt.hygiene.clone();
                    let hooks = self.hooks.snapshot().await;
                    let telemetry = self.rt.telemetry.clone();
                    let tx = self.internal_tx.clone();
                    let calls = tighten_calls(calls, &policies);
                    let (calls, refused) = recheck_permissions(&state.permissions, calls);
                    refuse_calls(batch_id, refused, self.internal_tx.clone());
                    let mut options = tool_batch_options(
                        &self.rt.config_snapshot(),
                        &policies,
                        None,
                        state.active_turn.as_ref().map_or(0, |t| t.step_index),
                        batch.started,
                        false,
                    );
                    options.live_permissions = Some(LivePermissions {
                        runtime: Arc::downgrade(&self.rt),
                        template_id: self.template.id.clone(),
                        base: self.template.clone(),
                        pinned: self.pinned_tools.clone(),
                        generation: self.policy_cache.as_ref().map_or(0, |seen| seen.0),
                        policies: policies.clone(),
                        scope: self.driver.root_instance_id.clone(),
                        mode: LiveMode::Subagent {
                            caller: self.driver.caller.clone(),
                            ceiling: self.mode,
                        },
                        judge_available: state.permissions.judge_available,
                        review_calls: state.permissions.review_calls,
                    });
                    let speculative = SpeculativeBatch {
                        reads: self.speculative_reads.clone(),
                        cancel: self.speculative_cancel.clone(),
                        policies,
                    };
                    let budget_tx = tx.clone();
                    tokio::spawn(run_tool_batch_within_budget(
                        run_child_tool_batch(
                            batch_id,
                            calls,
                            registry,
                            store,
                            hygiene,
                            hooks,
                            Some(telemetry),
                            ctx,
                            speculative,
                            tx,
                            options,
                        ),
                        batch_id,
                        budget_deadline,
                        budget_tx,
                    ));
                }
                Effect::CancelToolBatch { .. } => {
                    self.speculative_cancel.cancel();
                    if let Some(batch) = self.active_batch.take() {
                        batch.stop();
                    }
                }
                Effect::StopToolBatch { batch_id } => {
                    self.speculative_cancel.cancel();
                    let batch = self.active_batch.take();
                    match stop_calls(self.rt.store.as_ref(), state, batch.as_ref()).await {
                        Ok(stopped) => effects.extend(borril_kernel::step(
                            state,
                            KernelEvent::CallsStopped { batch_id, stopped },
                        )),
                        Err(error) => return Flow::Done(self.store_failure(error)),
                    }
                }
                Effect::RunPortGate {
                    turn_id,
                    generation,
                    port_id,
                    draft,
                    attempt,
                } => {
                    if let Some(c) = self.active_gate_cancel.take() {
                        c.cancel();
                    }
                    let gate_cancel = self.driver.cancel.child_token();
                    self.active_gate_cancel = Some(gate_cancel.clone());
                    let gate = self
                        .gates
                        .get(&format!("{}:{}", self.template.id, port_id))
                        .or_else(|| self.gates.get(&port_id))
                        .cloned();
                    let ctx = self.tool_ctx(state, turn_id.clone(), gate_cancel.clone());
                    let tx = self.internal_tx.clone();
                    tokio::spawn(async move {
                        let verdict = tokio::select! {
                            biased;
                            () = gate_cancel.cancelled() => return,
                            v = async {
                                match gate {
                                    Some(handler) => handler.verify(&ctx, &port_id, &draft, attempt).await,
                                    None => borril_kernel::GateVerdict::Pass {
                                        normalized_output: None,
                                    },
                                }
                            } => v,
                        };
                        let _ = tx
                            .send(KernelEvent::PortGateResult {
                                turn_id,
                                generation,
                                verdict,
                            })
                            .await;
                    });
                }
                Effect::SendBusMessage {
                    target,
                    port_id,
                    payload,
                } => {
                    let _ = self
                        .rt
                        .send_bus_message(&self.instance_id, &target, port_id, payload)
                        .await;
                }
                Effect::AbortOnFenceLost => {
                    self.held_lease = None;
                    return Flow::Done(self.failed(
                        FailureCode::Cancelled,
                        "the subagent lost its lease to another run",
                    ));
                }
                Effect::EmitHostEvent(_)
                | Effect::CancelBackgroundCompaction
                | Effect::ArmIdleCompaction { .. }
                | Effect::SuspendAndEvict { .. }
                | Effect::EvictToHibernation
                | Effect::PersistHeadMove { .. }
                | Effect::HeadMoveRefused { .. } => {}
            }
        }
        match finished {
            Some(outcome) => Flow::Done(self.result(outcome)),
            None => Flow::Continue,
        }
    }

    fn store_failure(&self, error: StoreError) -> SubagentResult {
        tracing::error!(subagent_id = %self.record.subagent_id, %error, "subagent persistence failed");
        self.failed(
            FailureCode::ModelFatal,
            format!("store persistence error: {error}"),
        )
    }

    #[allow(clippy::too_many_arguments)]
    async fn compact(
        &self,
        state: &InstanceState,
        turn_id: String,
        reason: CompactionReason,
        entries_to_summarize: Vec<borril_kernel::FrameEntry>,
        previous_summary: Option<String>,
        instructions: Option<&str>,
        request: borril_kernel::ProjectedRequest,
        use_fallback: bool,
        new_checkpoint_seq: u64,
    ) -> Result<String, String> {
        let start_ns = now_unix_nano();
        let conversation_model = match self.template.model_policy.fallback.as_ref() {
            Some(fb) if use_fallback => fb.clone(),
            _ => self.template.model_policy.primary.clone(),
        };
        let conversation_provider = match self.resolve_provider(&conversation_model.provider).await
        {
            Ok(provider) => provider,
            Err(error) => {
                let detail = error.to_string();
                self.rt.telemetry.emit(compaction_failure_span(
                    &self.driver.root_turn_id,
                    &self.instance_id,
                    &turn_id,
                    start_ns,
                    detail.clone(),
                    None,
                    None,
                ));
                return Err(detail);
            }
        };
        let conversation_caps = conversation_provider.capabilities(&conversation_model.model);
        let transcript_model = self
            .template
            .model_policy
            .utility
            .clone()
            .unwrap_or_else(|| conversation_model.clone());
        let transcript_provider = match self.resolve_provider(&transcript_model.provider).await {
            Ok(provider) => provider,
            Err(error) => {
                let detail = error.to_string();
                self.rt.telemetry.emit(compaction_failure_span(
                    &self.driver.root_turn_id,
                    &self.instance_id,
                    &turn_id,
                    start_ns,
                    detail.clone(),
                    Some(&conversation_model.provider),
                    Some(&conversation_model.model),
                ));
                return Err(detail);
            }
        };
        let transcript_window = transcript_provider
            .capabilities(&transcript_model.model)
            .max_context_tokens;
        let retry_transcript = transcript_retry_target(
            &conversation_provider,
            &conversation_model,
            &transcript_model,
            conversation_caps.max_context_tokens,
        );
        let plan = derive_compaction_plan(
            reason,
            false,
            summary_cached_at(
                state,
                self.model_calls.last.as_ref(),
                conversation_provider.id(),
                &conversation_model.model,
            ),
            self.rt.cache_clock.now_ms(),
            conversation_caps.default_cache_ttl_secs,
            conversation_caps.max_context_tokens.max(transcript_window),
            retry_transcript.is_some(),
        );
        let gate = crate::spend_gate::SpendGate {
            budget: self.driver.tree_budget.clone(),
            pricing: self.rt.pricing.clone(),
            limit: borril_kernel::SpendLimit::Cap,
        };
        let cancel = self.driver.cancel.child_token();
        let (mut held, per_call_output) = match reserve_compaction_spend(
            &gate,
            &conversation_model,
            &transcript_model,
            request.estimated_input_tokens,
            plan.window_bound,
            plan.attempts,
            &cancel,
        )
        .await
        {
            CompactionReserveOutcome::Reserved(reservation) => {
                (Some(reservation.held), reservation.per_call_output)
            }
            CompactionReserveOutcome::Cancelled => return Err("cancelled".into()),
            CompactionReserveOutcome::Unaffordable => {
                let detail = COMPACTION_UNAFFORDABLE.to_string();
                self.rt.telemetry.emit(compaction_failure_span(
                    &self.driver.root_turn_id,
                    &self.instance_id,
                    &turn_id,
                    start_ns,
                    detail.clone(),
                    Some(&conversation_model.provider),
                    Some(&conversation_model.model),
                ));
                return Err(detail);
            }
        };
        let hook = self.hooks.snapshot().await;
        let Some(decision) = run_before_compact_hook(
            hook.as_ref(),
            self.config.hook_timeout,
            &cancel,
            BeforeCompactInput {
                instance_id: self.instance_id.canonical(),
                turn_id: turn_id.clone(),
                reason,
                entries_count: entries_to_summarize.len(),
                new_checkpoint_seq,
                previous_summary: previous_summary.clone(),
            },
        )
        .await
        else {
            return Err("cancelled".into());
        };
        let (summary, _, cost_usd, out) = match decision {
            BeforeCompactDecision::Decline => {
                let detail = "declined by before_compact hook".to_string();
                if let Some(held) = held.take() {
                    held.release();
                }
                self.rt.telemetry.emit(compaction_failure_span(
                    &self.driver.root_turn_id,
                    &self.instance_id,
                    &turn_id,
                    start_ns,
                    detail.clone(),
                    None,
                    None,
                ));
                return Err(detail);
            }
            BeforeCompactDecision::CustomSummary { summary } => {
                if let Some(held) = held.take() {
                    held.release();
                }
                (summary, false, None, None)
            }
            BeforeCompactDecision::Proceed => {
                let bookmarks = bookmark_compaction_entries(
                    self.rt.store.as_ref(),
                    &self.instance_id,
                    &entries_to_summarize,
                    now_epoch_ms(),
                )
                .await
                .stored;
                let notebook_manifest = self
                    .rt
                    .store
                    .notebook_list(&self.driver.root_instance_id, None)
                    .await
                    .ok()
                    .and_then(|entries| {
                        crate::notebook::render_compaction_notebook_manifest(&entries)
                    });
                let bookmark_manifest = crate::notebook::combine_compaction_manifests(
                    render_bookmark_manifest(&bookmarks),
                    notebook_manifest,
                );
                let mut bill = CompactionBill::default();
                let result = run_compaction_pipeline(
                    CompactionPipeline {
                        conversation_provider,
                        conversation_model,
                        prompt_cache_key: self.record.prompt_cache_key.clone(),
                        transcript_provider,
                        transcript_model,
                        transcript_window: Some(transcript_window),
                        retry_transcript,
                        entries: &entries_to_summarize,
                        previous_summary: previous_summary.as_deref(),
                        instructions,
                        bookmark_manifest: bookmark_manifest.as_deref(),
                        per_call_output,
                        cancel: cancel.clone(),
                        reuse_cache: plan.reuse_cache,
                        idle: false,
                        log_instance_id: self.instance_id.canonical(),
                    },
                    request,
                    &mut bill,
                )
                .await;
                let cancelled = matches!(result, Err(CompactionPipelineError::Cancelled));
                let cost_usd = settle_compaction_cost(
                    self.rt.store.as_ref(),
                    &self.rt.pricing,
                    &self.instance_id,
                    &turn_id,
                    &self.driver.root_turn_id,
                    bill,
                    if cancelled { None } else { held.take() },
                )
                .await;
                let out = match result {
                    Ok(out) => out,
                    Err(CompactionPipelineError::Cancelled) => return Err("cancelled".into()),
                    Err(CompactionPipelineError::Failed(detail)) => {
                        self.rt.telemetry.emit(compaction_failure_span(
                            &self.driver.root_turn_id,
                            &self.instance_id,
                            &turn_id,
                            start_ns,
                            detail.clone(),
                            None,
                            None,
                        ));
                        return Err(detail);
                    }
                };
                let summary = ensure_bookmarks_in_summary(out.summary.clone(), &bookmarks);
                (summary, out.used_fallback_digest, Some(cost_usd), Some(out))
            }
        };
        if cancel.is_cancelled() {
            return Err("cancelled".into());
        }
        reset_provider_sessions(
            &[&self.provider_session, &self.fallback_session],
            "compacted",
        )
        .await;
        match out.as_ref() {
            Some(out) => self.rt.telemetry.emit(compaction_success_span(
                &self.driver.root_turn_id,
                &self.instance_id,
                &turn_id,
                start_ns,
                out,
                cost_usd.unwrap_or(0.0),
            )),
            None => self.rt.telemetry.emit(compaction_custom_span(
                &self.driver.root_turn_id,
                &self.instance_id,
                &turn_id,
                start_ns,
            )),
        }
        Ok(summary)
    }
}

impl RuntimeInner {
    pub(crate) async fn reply_target(
        &self,
        ctx: &ActorContext,
        args: &Value,
    ) -> Result<Option<ReplyTarget>, String> {
        let path = match args.get(OUTPUT_PATH) {
            None | Some(Value::Null) => return Ok(None),
            Some(Value::String(path)) if path.trim().is_empty() => return Ok(None),
            Some(Value::String(path)) => path,
            Some(_) => return Err(format!("`{OUTPUT_PATH}` must be a string")),
        };
        if ctx.plan_mode {
            return Err(format!(
                "`{OUTPUT_PATH}` writes to the notebook, which plan mode doesn't allow; leave it out"
            ));
        }
        let config = self
            .template_notebooks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&ctx.instance_id.template_id)
            .cloned()
            .ok_or_else(|| format!("`{OUTPUT_PATH}` needs a notebook, and you have none"))?;
        let notebook =
            NotebookHandle::new(self.store.clone(), ctx.root_instance_id.clone(), config);
        let place = notebook.reserve(path).await.map_err(|error| {
            let reason = error.to_string();
            format!(
                "{}. The subagent did not run.",
                reason.trim_end_matches('.')
            )
        })?;
        if self.heartbeat_path(&ctx.root_instance_id).await.as_ref() == Some(&place.path) {
            return Err(format!(
                "%/{} holds the instructions of your proactive checks, so a subagent's reply \
                 can't be saved there; use another path. The subagent did not run.",
                place.path
            ));
        }
        Ok(Some(ReplyTarget { notebook, place }))
    }

    async fn heartbeat_path(&self, session: &InstanceId) -> Option<String> {
        let template = self.template_spec(&session.template_id).await?;
        let heartbeat = template.time.proactive.as_ref()?.heartbeat_doc.as_deref()?;
        crate::notebook::normalize_path(heartbeat).ok()
    }

    async fn save_refusal(&self, ctx: &ActorContext, place: &ReservedPath) -> Option<String> {
        let mode = match self.live_caller_mode(&ctx.instance_id).await {
            Some(mode) => Ok(mode),
            None => self.ancestry_mode(&ctx.instance_id).await,
        };
        match mode {
            Ok(PermissionMode::Plan) => {
                return Some(
                    "plan mode is on now, and it doesn't allow writing to the notebook".into(),
                );
            }
            Ok(_) => {}
            Err(error) => return Some(format!("the permission mode could not be read: {error}")),
        }
        let (path, verdict) = self
            .save_verdict(
                &ctx.root_instance_id,
                &ctx.instance_id.template_id,
                SPAWN_SUBAGENT_TOOL,
                &json!({ OUTPUT_PATH: format!("%/{}", place.path) }),
            )
            .await?;
        match verdict {
            RuleVerdict::Deny(rule) => Some(format!(
                "the permission rule {rule} now denies saving to {path}"
            )),
            RuleVerdict::Ask if !ctx.approved_by_person => Some(format!(
                "a permission rule now asks before saving to {path}, and nobody approved it"
            )),
            _ => None,
        }
    }

    pub(crate) async fn deliver_reply(
        &self,
        ctx: &ActorContext,
        target: Option<ReplyTarget>,
        result: &SubagentResult,
    ) -> ToolExecutionOutcome {
        let (Some(target), TurnOutcome::Completed { output, .. }) = (target, &result.outcome)
        else {
            return result.to_tool_outcome();
        };
        let output = self.hygiene.mask_value(output.clone());
        let reply = self.hygiene.mask_str(&reply_document(&output));
        let saved = match self.save_refusal(ctx, &target.place).await {
            Some(reason) => Err(reason),
            None => target
                .notebook
                .put_reserved(&target.place, &reply)
                .await
                .map_err(|error| error.to_string()),
        };
        let content = match saved {
            Ok(doc) => json!({
                "subagent_id": result.subagent_id,
                "template_id": result.template_id,
                "status": result.status.as_str(),
                "path": format!("%/{}", doc.path),
                "rev": doc.rev,
                "bytes": doc.byte_len,
                "preview": first_chars(&reply, REPLY_PREVIEW_CHARS),
            }),
            Err(error) => {
                let mut content = result.to_tool_json();
                content["note"] = json!(format!(
                    "The reply was not saved to the notebook, so it is given here in full: {error}"
                ));
                content
            }
        };
        untrusted_ok(content)
    }
}

/// Returns the tool specs a parent gets with `manage_subagents(true)`.
pub fn subagent_tool_specs() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: LIST_SUBAGENTS_TOOL.into(),
            description: "List the subagents you spawned, newest first, with their status: \
                running, waiting (for an approval), stopped (interrupted, work kept), completed \
                or failed."
                .into(),
            params_schema: json!({ "type": "object", "properties": {} }),
            concurrency: ConcurrencyClass::ReadOnlyParallel,
            trust: TrustLevel::UntrustedExternal,
            deferred: false,
        },
        ToolSpec {
            name: RESUME_SUBAGENT_TOOL.into(),
            description: "Continue a subagent you spawned, with all of its earlier work. A \
                stopped subagent picks up where it stopped. Add a message to give it more \
                instructions or a follow-up task."
                .into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "subagent_id": {
                        "type": "string",
                        "description": "ID of the subagent, as spawn_subagent or list_subagents returned it."
                    },
                    "message": {
                        "type": "string",
                        "description": "Optional instructions for the subagent's next turn."
                    }
                },
                "required": ["subagent_id"]
            }),
            concurrency: ConcurrencyClass::Exclusive,
            trust: TrustLevel::UntrustedExternal,
            deferred: false,
        },
        ToolSpec {
            name: DISCARD_SUBAGENT_TOOL.into(),
            description: "Delete a subagent you spawned and all of its work. It can't be \
                resumed afterwards."
                .into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "subagent_id": {
                        "type": "string",
                        "description": "ID of the subagent to delete."
                    }
                },
                "required": ["subagent_id"]
            }),
            concurrency: ConcurrencyClass::Exclusive,
            trust: TrustLevel::Trusted,
            deferred: false,
        },
    ]
}

#[derive(Clone, Copy)]
enum SubagentOp {
    List,
    Resume,
    Discard,
}

pub(crate) struct SubagentToolHandler {
    runtime: Weak<RuntimeInner>,
    op: SubagentOp,
}

impl SubagentToolHandler {
    pub(crate) fn all(runtime: Weak<RuntimeInner>) -> Vec<(&'static str, Self)> {
        vec![
            (
                LIST_SUBAGENTS_TOOL,
                Self {
                    runtime: runtime.clone(),
                    op: SubagentOp::List,
                },
            ),
            (
                RESUME_SUBAGENT_TOOL,
                Self {
                    runtime: runtime.clone(),
                    op: SubagentOp::Resume,
                },
            ),
            (
                DISCARD_SUBAGENT_TOOL,
                Self {
                    runtime,
                    op: SubagentOp::Discard,
                },
            ),
        ]
    }
}

fn tool_ok(content: Value) -> ToolExecutionOutcome {
    let raw_byte_len = content.to_string().len();
    ToolExecutionOutcome::Ok {
        details: None,
        content,
        raw_byte_len,
        profile_patch: None,
        trust: TrustLevel::Trusted,
        attachments: Vec::new(),
    }
}

fn untrusted_ok(content: Value) -> ToolExecutionOutcome {
    ToolExecutionOutcome::Ok {
        details: None,
        raw_byte_len: content.to_string().len(),
        content,
        profile_patch: None,
        trust: TrustLevel::UntrustedExternal,
        attachments: Vec::new(),
    }
}

fn tool_err(message: impl Into<String>) -> ToolExecutionOutcome {
    ToolExecutionOutcome::Error {
        message: message.into(),
    }
}

fn describe(record: &SubagentRecord) -> Value {
    let mut out = json!({
        "subagent_id": record.subagent_id,
        "template_id": record.template_id,
        "status": record.status.as_str(),
        "task": text_preview(&record.task),
        "runs": record.runs,
    });
    if let Some(outcome) = &record.outcome {
        out["result"] = outcome_preview(outcome);
    }
    out
}

#[async_trait]
impl ToolHandler for SubagentToolHandler {
    async fn execute(
        &self,
        ctx: &ActorContext,
        args: Value,
        _approved: bool,
    ) -> ToolExecutionOutcome {
        let Some(rt) = self.runtime.upgrade() else {
            return tool_err("the runtime is shutting down");
        };
        let subagent_id = args
            .get("subagent_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default();
        match self.op {
            SubagentOp::List => match rt.list_owned_subagents(&ctx.instance_id).await {
                Ok(records) => {
                    let total = records.len();
                    let listed: Vec<Value> = records
                        .iter()
                        .rev()
                        .take(MAX_LISTED_SUBAGENTS)
                        .map(describe)
                        .collect();
                    tool_ok(json!({ "subagents": listed, "total": total }))
                }
                Err(error) => tool_err(format!("could not list subagents: {error}")),
            },
            SubagentOp::Resume => {
                if subagent_id.is_empty() {
                    return tool_err("`subagent_id` is required");
                }
                let message = args
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let target = match rt.reply_target(ctx, &args).await {
                    Ok(target) => target,
                    Err(message) => return tool_err(message),
                };
                match rt
                    .resume_subagent_internal(Caller::Parent(ctx), subagent_id, message)
                    .await
                {
                    Ok(result) => rt.deliver_reply(ctx, target, &result).await,
                    Err(error) => tool_err(error.to_string()),
                }
            }
            SubagentOp::Discard => {
                if subagent_id.is_empty() {
                    return tool_err("`subagent_id` is required");
                }
                match rt
                    .discard_owned_subagent(&ctx.instance_id, subagent_id)
                    .await
                {
                    Ok(ids) if ids.is_empty() => {
                        tool_err(format!("you have no subagent '{subagent_id}'"))
                    }
                    Ok(ids) => tool_ok(json!({ "discarded": ids })),
                    Err(error) => tool_err(error.to_string()),
                }
            }
        }
    }

    fn timeout(&self) -> Option<Duration> {
        matches!(self.op, SubagentOp::Resume).then_some(Duration::MAX)
    }
}
