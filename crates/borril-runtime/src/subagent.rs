use crate::actor::{
    ActiveStreamTask, EventBus, ModelStreamParams, SharedProviderSession, SpeculativeBatch,
    SpeculativeMap, clear_speculative_reads, now_epoch_ms, run_child_tool_batch,
    run_tool_batch_within_budget, spawn_model_stream_task, tighten_calls,
};
use crate::compaction::{CachedCompactionError, run_cached_compaction, run_compaction_summary};
use crate::context::ActorContext;
use crate::policy::{PinnedTools, ToolPolicies};
use crate::runtime::{RuntimeConfig, RuntimeInner};
use crate::store::BorrilStore;
use crate::telemetry::{
    GenAiSpan, TelemetryExporter, new_span_id, now_unix_nano, trace_id_from_seed,
};
use crate::tools::{OutputHygiene, ScopedToolRegistry, ToolBatchOptions, VerifierGateHandler};
use borril_kernel::{
    CancelReason, CancelScope, CompactionReason, CoreProfile, Effect, Envelope, FailureCode,
    FrameLog, HostEvent, InstanceId, InstanceState, KernelEvent, ResumeDecision, SenderRef,
    SpawnMode, TemplateSpec, TokenUsage, TurnOutcome,
};
use borril_providers::{CacheRetention, ModelProvider, PricingRegistry, SessionConfig};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::sync::{Mutex, OwnedSemaphorePermit, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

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
    pub tainted: bool,
}

#[derive(Clone, Debug)]
pub struct SubagentRequest {
    pub template_id: String,
    pub port_id: String,
    pub mode: SpawnMode,
    pub allowed_tools_override: Option<Vec<String>>,
    pub max_steps_override: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct SubagentResult {
    pub subagent_id: String,
    pub template_id: String,
    pub outcome: TurnOutcome,
}

pub(crate) struct ActiveSubagentEntry {
    pub root_canonical: String,
    pub parent_canonical: String,
    pub cancel: CancellationToken,
    pub tainted: bool,
    pub template: Arc<TemplateSpec>,
    pub template_generation: u64,
}

pub(crate) struct ProxiedInteractionEntry {
    pub token: u64,
    pub parent_turn_id: String,
    pub sender: oneshot::Sender<ResumeDecision>,
}

pub(crate) type ProxiedInteractionMap =
    Arc<StdMutex<HashMap<(String, String), ProxiedInteractionEntry>>>;

static NEXT_PROXY_TOKEN: AtomicU64 = AtomicU64::new(1);

pub(crate) struct PendingSpawnGuard {
    subagent_id: String,
    cancel: CancellationToken,
    registry: Arc<StdMutex<HashMap<String, ActiveSubagentEntry>>>,
}

impl PendingSpawnGuard {
    pub(crate) fn register(
        subagent_id: String,
        entry: ActiveSubagentEntry,
        registry: Arc<StdMutex<HashMap<String, ActiveSubagentEntry>>>,
    ) -> Self {
        let cancel = entry.cancel.clone();
        let mut guard = registry.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(subagent_id.clone(), entry);
        drop(guard);
        Self {
            subagent_id,
            cancel,
            registry,
        }
    }
}

impl Drop for PendingSpawnGuard {
    fn drop(&mut self) {
        self.cancel.cancel();
        let mut guard = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&self.subagent_id);
    }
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

pub(crate) struct EphemeralSubagentParams {
    pub subagent_id: String,
    pub child_depth: u8,
    pub parent_ctx: ActorContext,
    pub parent_tainted: bool,
    pub root_events: Option<EventBus>,
    pub child_template: Arc<TemplateSpec>,
    pub registered_template: Arc<TemplateSpec>,
    pub child_tools: ScopedToolRegistry,
    pub provider: Arc<dyn ModelProvider>,
    pub pricing: Arc<PricingRegistry>,
    pub gates: Arc<HashMap<String, Arc<dyn VerifierGateHandler>>>,
    pub store: Arc<dyn BorrilStore>,
    pub hygiene: Arc<OutputHygiene>,
    pub hooks: crate::hooks::HookSlot,
    pub telemetry: TelemetryExporter,
    pub runtime: Arc<RuntimeInner>,
    pub config: RuntimeConfig,
    pub pinned_tools: PinnedTools,
    pub template_generation: u64,
    pub port_id: String,
    pub brief: Value,
    pub warm_fork: Option<WarmForkSnapshot>,
    pub prefix_gate: Option<PrefixGateRole>,
    pub child_cancel: CancellationToken,
    pub fanout_permit: Option<OwnedSemaphorePermit>,
}

pub(crate) async fn run_ephemeral_subagent(params: EphemeralSubagentParams) -> SubagentResult {
    let EphemeralSubagentParams {
        subagent_id,
        child_depth,
        parent_ctx,
        parent_tainted,
        root_events,
        child_template,
        registered_template,
        child_tools,
        provider,
        pricing,
        gates,
        store,
        hygiene,
        hooks,
        telemetry,
        runtime,
        config,
        pinned_tools,
        template_generation,
        port_id,
        brief,
        warm_fork,
        mut prefix_gate,
        child_cancel,
        fanout_permit: _fanout_permit,
    } = params;

    let inherited_taint = parent_tainted || warm_fork.as_ref().is_some_and(|w| w.tainted);
    let template_id = child_template.id.clone();
    let root_canonical = parent_ctx.root_instance_id.canonical();
    let parent_canonical = parent_ctx.instance_id.canonical();
    let _spawn_guard = PendingSpawnGuard::register(
        subagent_id.clone(),
        ActiveSubagentEntry {
            root_canonical: root_canonical.clone(),
            parent_canonical,
            cancel: child_cancel.clone(),
            tainted: inherited_taint,
            template: registered_template,
            template_generation,
        },
        runtime.active_subagents.clone(),
    );

    emit_root_progress(
        &root_events,
        &parent_ctx.root_turn_id,
        &subagent_id,
        "started",
    );

    let child_instance_id = InstanceId::new(template_id.clone(), subagent_id.clone());
    let prompt_cache_key = warm_fork
        .as_ref()
        .map(|w| w.prompt_cache_key.clone())
        .unwrap_or_else(|| subagent_id.clone());

    let mut state = InstanceState::new(
        child_instance_id.clone(),
        child_template.clone(),
        1,
        parent_ctx.tree_budget.clone(),
        true,
    );
    state.set_model_context_window(Some(
        provider
            .capabilities(&child_template.model_policy.primary.model)
            .max_context_tokens,
    ));
    if let Some(fallback) = child_template.model_policy.fallback.as_ref() {
        let fallback_provider = if fallback.provider == provider.id() {
            Some(provider.clone())
        } else {
            runtime.get_provider(&fallback.provider).await
        };
        if let Some(fallback_provider) = fallback_provider {
            state.set_fallback_model_context_window(Some(
                fallback_provider
                    .capabilities(&fallback.model)
                    .max_context_tokens,
            ));
        }
    }

    if let Some(fork) = warm_fork {
        state.thinking_floor_seq = if *fork.template == *child_template {
            fork.thinking_floor_seq
        } else {
            fork.frame.last_seq()
        };
        state.frame = fork.frame;
        state.host_truth_baseline = fork.host_truth_baseline;
        state.core_profile = fork.core_profile;
        state.core_profile_baseline = fork.core_profile_baseline;
        state.checkpoint_seq = fork.checkpoint_seq;
        state.compaction_summary = fork.compaction_summary;
    }

    if inherited_taint {
        state.tainted = true;
    }
    if inherited_taint && !state.frame.entries().iter().any(|e| e.metadata.tainted) {
        state.frame.push(
            subagent_id.clone(),
            borril_kernel::FrameEntryKind::SystemNotice {
                text: "Inherited untrusted-input taint from parent session.".into(),
            },
            borril_kernel::EntryMetadata {
                tainted: true,
                timestamp_ms: Some(now_epoch_ms()),
                ..Default::default()
            },
        );
    }

    let (internal_tx, mut internal_rx) = mpsc::channel::<KernelEvent>(64);
    let mut active_stream: Option<ActiveStreamTask> = None;
    let mut active_tool_cancel: Option<CancellationToken> = None;
    let mut active_gate_cancel: Option<CancellationToken> = None;
    let mut active_backoff_cancel: Option<CancellationToken> = None;
    let mut speculative_reads: Arc<Mutex<SpeculativeMap>> = Arc::new(Mutex::new(HashMap::new()));
    let mut speculative_cancel = CancellationToken::new();
    let speculative_dedup: Arc<StdMutex<HashSet<String>>> = Arc::new(StdMutex::new(HashSet::new()));
    let provider_session: SharedProviderSession = Arc::new(Mutex::new(None));
    let fallback_session: SharedProviderSession = Arc::new(Mutex::new(None));

    let env = Envelope {
        turn_id: subagent_id.clone(),
        port_id,
        sender: SenderRef::Instance(parent_ctx.instance_id.clone()),
        payload: brief,
        attachments: Vec::new(),
        host_truth: None,
        timestamp_ms: now_epoch_ms(),
    };

    let mut policy_cache: Option<(u64, Arc<ToolPolicies>)> = None;
    refresh_child_policies(
        &runtime,
        &child_template,
        &pinned_tools,
        &mut policy_cache,
        &mut state,
    )
    .await;
    let mut pending_effects = borril_kernel::step(
        &mut state,
        KernelEvent::MailboxPop {
            now_ms: env.timestamp_ms,
            envelope: env,
            zone: None,
            turn_started_at_ms: None,
        },
    );
    let mut final_outcome: Option<TurnOutcome> = None;

    loop {
        let mut idx = 0;
        while idx < pending_effects.len() {
            let effect = pending_effects[idx].clone();
            idx += 1;
            let policies = refresh_child_policies(
                &runtime,
                &child_template,
                &pinned_tools,
                &mut policy_cache,
                &mut state,
            )
            .await;

            match effect {
                Effect::PersistFrameAppend { .. } => {}
                Effect::PersistToolCalls { batch_id, .. } => {
                    pending_effects.extend(borril_kernel::step(
                        &mut state,
                        KernelEvent::ToolCallsPersisted { batch_id },
                    ));
                }
                Effect::PersistSuspension { snapshot, .. } => {
                    let interaction = snapshot.interaction.clone();
                    let interaction_id = interaction.interaction_id.clone();

                    let (resume_tx, resume_rx) = oneshot::channel::<ResumeDecision>();
                    let token = NEXT_PROXY_TOKEN.fetch_add(1, Ordering::Relaxed);
                    let key = (root_canonical.clone(), interaction_id.clone());
                    {
                        let mut map = runtime
                            .proxied_interactions
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        map.insert(
                            key.clone(),
                            ProxiedInteractionEntry {
                                token,
                                parent_turn_id: parent_ctx.root_turn_id.clone(),
                                sender: resume_tx,
                            },
                        );
                    }
                    let _proxy_guard = ProxiedInteractionGuard {
                        key,
                        token,
                        map: runtime.proxied_interactions.clone(),
                    };

                    let _ = borril_kernel::step(
                        &mut state,
                        KernelEvent::SuspensionPersisted {
                            interaction_id: interaction_id.clone(),
                        },
                    );
                    emit_root_progress(
                        &root_events,
                        &parent_ctx.root_turn_id,
                        &subagent_id,
                        "suspended",
                    );
                    if let Some(ref bus) = root_events {
                        bus.emit_host(HostEvent::TurnSuspended {
                            turn_id: parent_ctx.root_turn_id.clone(),
                            interaction,
                        });
                    }

                    enum WaitRes {
                        Decision(ResumeDecision),
                        Cancelled,
                        TimedOut,
                    }
                    let wait_res = tokio::select! {
                        biased;
                        () = child_cancel.cancelled() => WaitRes::Cancelled,
                        () = tokio::time::sleep(config.hitl_proxy_timeout) => WaitRes::TimedOut,
                        res = resume_rx => match res {
                            Ok(d) => WaitRes::Decision(d),
                            Err(_) => WaitRes::Cancelled,
                        },
                    };
                    drop(_proxy_guard);

                    match wait_res {
                        WaitRes::Decision(decision) => {
                            emit_root_progress(
                                &root_events,
                                &parent_ctx.root_turn_id,
                                &subagent_id,
                                "resumed",
                            );
                            pending_effects.extend(borril_kernel::step(
                                &mut state,
                                KernelEvent::HostResume {
                                    interaction_id,
                                    decision,
                                    now_ms: now_epoch_ms(),
                                },
                            ));
                        }
                        WaitRes::TimedOut => {
                            emit_root_progress(
                                &root_events,
                                &parent_ctx.root_turn_id,
                                &subagent_id,
                                "timed_out",
                            );
                            final_outcome = Some(TurnOutcome::Failed {
                                code: FailureCode::Cancelled,
                                detail: format!(
                                    "subagent timed out after {}ms awaiting proxied HITL resume",
                                    config.hitl_proxy_timeout.as_millis()
                                ),
                                usage: TokenUsage::default(),
                            });
                            break;
                        }
                        WaitRes::Cancelled => {
                            final_outcome = Some(TurnOutcome::Failed {
                                code: FailureCode::Cancelled,
                                detail: "subagent cancelled while awaiting proxied HITL resume"
                                    .into(),
                                usage: TokenUsage::default(),
                            });
                            break;
                        }
                    }
                }
                Effect::CommitTurn {
                    turn_id, outcome, ..
                } => {
                    final_outcome = Some(outcome);
                    pending_effects.extend(borril_kernel::step(
                        &mut state,
                        KernelEvent::TurnCommitted {
                            turn_id,
                            now_ms: now_epoch_ms(),
                        },
                    ));
                }
                Effect::CompactContext {
                    reason,
                    new_checkpoint_seq,
                    entries_to_summarize,
                    previous_summary,
                    request,
                    use_fallback,
                    ..
                } => {
                    let start_ns = now_unix_nano();
                    let conversation_model = match child_template.model_policy.fallback.as_ref() {
                        Some(fb) if use_fallback => fb,
                        _ => &child_template.model_policy.primary,
                    };
                    let conversation_provider =
                        resolve_child_provider(&runtime, &provider, &conversation_model.provider)
                            .await;
                    let cached = if reason == CompactionReason::Overflow {
                        Err(CachedCompactionError::ContextOverflow)
                    } else {
                        run_cached_compaction(
                            conversation_provider,
                            SessionConfig {
                                model: conversation_model.model.clone(),
                                prompt_cache_key: Some(prompt_cache_key.clone()),
                                cache_retention: CacheRetention::Standard,
                            },
                            request,
                            child_cancel.child_token(),
                        )
                        .await
                    };
                    let out = match cached {
                        Ok(out) => out,
                        Err(err) => {
                            tracing::warn!(
                                subagent_id = %subagent_id,
                                error = %err,
                                "cache-reusing compaction failed; summarizing a transcript instead"
                            );
                            let model_ref = child_template
                                .model_policy
                                .utility
                                .as_ref()
                                .unwrap_or(conversation_model);
                            let compact_provider =
                                resolve_child_provider(&runtime, &provider, &model_ref.provider)
                                    .await;
                            let window = compact_provider
                                .capabilities(&model_ref.model)
                                .max_context_tokens;
                            run_compaction_summary(
                                compact_provider,
                                model_ref,
                                Some(window),
                                &entries_to_summarize,
                                previous_summary.as_deref(),
                                child_cancel.child_token(),
                            )
                            .await
                        }
                    };
                    if let Some(session) = provider_session.lock().await.as_mut() {
                        session.reset_continuation("compacted").await;
                    }
                    if let Some(session) = fallback_session.lock().await.as_mut() {
                        session.reset_continuation("compacted").await;
                    }
                    let cost = pricing.calculate(&out.provider_id, &out.model, &out.usage);
                    telemetry.emit(GenAiSpan {
                        trace_id: trace_id_from_seed(&parent_ctx.root_turn_id),
                        span_id: new_span_id(),
                        parent_span_id: None,
                        name: "compact".into(),
                        operation_name: "compact".into(),
                        provider_name: Some(out.provider_id),
                        request_model: Some(out.model),
                        finish_reasons: Vec::new(),
                        input_tokens: Some(u64::from(out.usage.input_tokens)),
                        output_tokens: Some(u64::from(out.usage.output_tokens)),
                        cache_read_tokens: Some(u64::from(out.usage.cached_read_tokens)),
                        cache_write_tokens: Some(u64::from(out.usage.cache_write_tokens)),
                        tool_name: None,
                        tool_call_id: None,
                        conversation_id: Some(child_instance_id.canonical()),
                        turn_id: Some(subagent_id.clone()),
                        cost_usd: Some(cost.total_usd),
                        is_error: false,
                        error_message: None,
                        start_time_unix_nano: start_ns,
                        end_time_unix_nano: now_unix_nano(),
                    });
                    pending_effects.extend(borril_kernel::step(
                        &mut state,
                        KernelEvent::CompactionCompleted {
                            summary: out.summary,
                            new_checkpoint_seq,
                        },
                    ));
                }
                Effect::CallModel {
                    request_id,
                    request,
                    use_fallback,
                } => {
                    if let Some(prev) = active_stream.take() {
                        prev.cancel_gracefully().await;
                    }
                    speculative_cancel.cancel();
                    clear_speculative_reads(&speculative_reads).await;
                    speculative_reads = Arc::new(Mutex::new(HashMap::new()));
                    speculative_cancel = child_cancel.child_token();

                    let (effective_provider, effective_model, effective_session_slot) =
                        if use_fallback
                            && let Some(fb) = child_template.model_policy.fallback.as_ref()
                        {
                            let fb_provider = if fb.provider == provider.id() {
                                provider.clone()
                            } else {
                                runtime
                                    .get_provider(&fb.provider)
                                    .await
                                    .unwrap_or_else(|| provider.clone())
                            };
                            (fb_provider, fb.model.clone(), fallback_session.clone())
                        } else {
                            (
                                provider.clone(),
                                child_template.model_policy.primary.model.clone(),
                                provider_session.clone(),
                            )
                        };

                    let stream_cancel = child_cancel.child_token();
                    let output_emitted = Arc::new(AtomicBool::new(false));
                    let visible_text = Arc::new(StdMutex::new(String::new()));
                    let step_index = state
                        .active_turn
                        .as_ref()
                        .map(|t| t.step_index)
                        .unwrap_or(0);
                    let step_gate = prefix_gate.take();

                    let child_tainted =
                        inherited_taint || state.active_turn.as_ref().is_some_and(|t| t.tainted);
                    let handle = spawn_model_stream_task(ModelStreamParams {
                        request_id,
                        turn_id: subagent_id.clone(),
                        root_turn_id: parent_ctx.root_turn_id.clone(),
                        step_index,
                        depth: child_depth,
                        instance_id: child_instance_id.clone(),
                        root_instance_id: parent_ctx.root_instance_id.clone(),
                        fence: state.fence,
                        prompt_cache_key: prompt_cache_key.clone(),
                        model_name: effective_model,
                        template: state.template.clone(),
                        template_generation,
                        tree_budget: parent_ctx.tree_budget.clone(),
                        request,
                        session_slot: effective_session_slot,
                        provider: effective_provider,
                        pricing: pricing.clone(),
                        tools: child_tools.clone(),
                        store: store.clone(),
                        hygiene: hygiene.clone(),
                        hooks: hooks.clone(),
                        telemetry: telemetry.clone(),
                        events: None,
                        internal_tx: internal_tx.clone(),
                        speculative_reads: speculative_reads.clone(),
                        speculative_cancel: speculative_cancel.clone(),
                        speculative_dedup: speculative_dedup.clone(),
                        speculative_enabled: config.speculative_execution && !child_tainted,
                        speculative_safe_tools: policies.speculative_safe.clone(),
                        approval_policies: policies.approvals.clone(),
                        scrub_tags: config.scrub_tags.clone(),
                        tool_timeout: config.tool_timeout,
                        hook_timeout: config.hook_timeout,
                        max_error_bytes: config.max_tool_error_bytes,
                        output_emitted: output_emitted.clone(),
                        visible_text: visible_text.clone(),
                        prefix_gate: step_gate,
                        cancel: stream_cancel.clone(),
                    });
                    let _ = active_stream.replace(ActiveStreamTask {
                        request_id,
                        cancel: stream_cancel,
                        output_emitted,
                        visible_text,
                        handle: Some(handle),
                    });
                }
                Effect::CancelModelStream { .. } => {
                    if let Some(prev) = active_stream.take() {
                        prev.cancel_gracefully().await;
                    }
                    speculative_cancel.cancel();
                    clear_speculative_reads(&speculative_reads).await;
                    speculative_reads = Arc::new(Mutex::new(HashMap::new()));
                    speculative_cancel = child_cancel.child_token();
                    if let Some(session) = provider_session.lock().await.as_mut() {
                        session
                            .reset_continuation("subagent_stream_cancelled")
                            .await;
                    }
                    if let Some(session) = fallback_session.lock().await.as_mut() {
                        session
                            .reset_continuation("subagent_stream_cancelled")
                            .await;
                    }
                }
                Effect::ScheduleBackoff {
                    turn_id,
                    generation,
                    retry_at_ms,
                } => {
                    if let Some(c) = active_backoff_cancel.take() {
                        c.cancel();
                    }
                    let cancel = child_cancel.child_token();
                    active_backoff_cancel = Some(cancel.clone());
                    let wait_ms = retry_at_ms.saturating_sub(now_epoch_ms());
                    let tx = internal_tx.clone();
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
                    let budget_deadline = state
                        .turn_budget_deadline_ms()
                        .map(|deadline_ms| (subagent_id.clone(), deadline_ms));
                    let tool_cancel = child_cancel.child_token();
                    active_tool_cancel = Some(tool_cancel.clone());
                    let spec_c = speculative_cancel.clone();
                    let ctx = ActorContext {
                        template_generation,
                        instance_id: child_instance_id.clone(),
                        root_instance_id: parent_ctx.root_instance_id.clone(),
                        fence: state.fence,
                        turn_id: subagent_id.clone(),
                        root_turn_id: parent_ctx.root_turn_id.clone(),
                        depth: child_depth,
                        tool_call_id: None,
                        tree_budget: parent_ctx.tree_budget.clone(),
                        cancel: tool_cancel,
                    };
                    let registry = child_tools.clone();
                    let store_c = store.clone();
                    let hygiene_c = hygiene.clone();
                    let hooks_c = hooks.snapshot().await;
                    let telemetry_c = telemetry.clone();
                    let tx = internal_tx.clone();
                    let calls = tighten_calls(calls, &policies);
                    let options = ToolBatchOptions {
                        schema_conflicts: policies.schema_conflicts.clone(),
                        tainted: inherited_taint
                            || state.active_turn.as_ref().is_some_and(|t| t.tainted),
                        ..ToolBatchOptions::default()
                    };
                    let speculative = SpeculativeBatch {
                        reads: speculative_reads.clone(),
                        cancel: spec_c,
                        policies,
                    };
                    let budget_tx = tx.clone();
                    tokio::spawn(run_tool_batch_within_budget(
                        run_child_tool_batch(
                            batch_id,
                            calls,
                            registry,
                            store_c,
                            hygiene_c,
                            hooks_c,
                            Some(telemetry_c),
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
                    speculative_cancel.cancel();
                    if let Some(c) = active_tool_cancel.take() {
                        c.cancel();
                    }
                }
                Effect::RunPortGate {
                    turn_id,
                    generation,
                    port_id,
                    draft,
                    attempt,
                } => {
                    if let Some(c) = active_gate_cancel.take() {
                        c.cancel();
                    }
                    let gate_cancel = child_cancel.child_token();
                    active_gate_cancel = Some(gate_cancel.clone());

                    let gate_key = format!("{}:{}", child_template.id, port_id);
                    let gate = gates
                        .get(&gate_key)
                        .or_else(|| gates.get(&port_id))
                        .cloned();
                    let ctx = ActorContext {
                        template_generation,
                        instance_id: child_instance_id.clone(),
                        root_instance_id: parent_ctx.root_instance_id.clone(),
                        fence: state.fence,
                        turn_id: turn_id.clone(),
                        root_turn_id: parent_ctx.root_turn_id.clone(),
                        depth: child_depth,
                        tool_call_id: None,
                        tree_budget: parent_ctx.tree_budget.clone(),
                        cancel: gate_cancel.clone(),
                    };
                    let tx = internal_tx.clone();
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
                Effect::EmitHostEvent(HostEvent::TurnFinished { outcome, .. }) => {
                    final_outcome = Some(outcome);
                }
                Effect::EmitHostEvent(_) => {}
                Effect::SendBusMessage {
                    target,
                    port_id,
                    payload,
                } => {
                    let _ = runtime
                        .send_bus_message(&child_instance_id, &target, port_id, payload)
                        .await;
                }
                Effect::ClearSuspension { .. }
                | Effect::PersistCheckpoint { .. }
                | Effect::CancelBackgroundCompaction
                | Effect::ArmIdleCompaction { .. }
                | Effect::SuspendAndEvict { .. }
                | Effect::EvictToHibernation
                | Effect::AbortOnFenceLost => {}
            }
        }

        if let Some(outcome) = final_outcome.take() {
            if let Some(prev) = active_stream.take() {
                prev.cancel_gracefully().await;
            }
            if let Some(c) = active_tool_cancel.take() {
                c.cancel();
            }
            if let Some(c) = active_gate_cancel.take() {
                c.cancel();
            }
            if let Some(c) = active_backoff_cancel.take() {
                c.cancel();
            }
            speculative_cancel.cancel();
            clear_speculative_reads(&speculative_reads).await;

            let status = match &outcome {
                TurnOutcome::Completed { .. } => "completed",
                _ => "failed",
            };
            emit_root_progress(&root_events, &parent_ctx.root_turn_id, &subagent_id, status);
            return SubagentResult {
                subagent_id,
                template_id,
                outcome,
            };
        }

        let next_event = tokio::select! {
            biased;
            () = child_cancel.cancelled() => {
                KernelEvent::CancelRequested {
                    reason: CancelReason::UserStop { scope: CancelScope::Turn },
                }
            }
            maybe_ev = internal_rx.recv() => {
                match maybe_ev {
                    Some(ev) => {
                        if matches!(ev, KernelEvent::ModelCompleted { .. } | KernelEvent::ModelFailed { .. }) {
                            active_stream = None;
                        }
                        ev
                    }
                    None => {
                        emit_root_progress(&root_events, &parent_ctx.root_turn_id, &subagent_id, "failed");
                        return SubagentResult {
                            subagent_id,
                            template_id,
                            outcome: TurnOutcome::Failed {
                                code: FailureCode::Cancelled,
                                detail: "subagent event channel closed".into(),
                                usage: TokenUsage::default(),
                            },
                        };
                    }
                }
            }
        };

        refresh_child_policies(
            &runtime,
            &child_template,
            &pinned_tools,
            &mut policy_cache,
            &mut state,
        )
        .await;
        pending_effects = borril_kernel::step(&mut state, next_event);
    }
}

async fn refresh_child_policies(
    runtime: &RuntimeInner,
    base: &Arc<TemplateSpec>,
    pinned: &PinnedTools,
    cache: &mut Option<(u64, Arc<ToolPolicies>)>,
    state: &mut InstanceState,
) -> Arc<ToolPolicies> {
    let generation = runtime.registry_generation.load(Ordering::SeqCst);
    if let Some((seen, policies)) = cache.as_ref()
        && *seen == generation
    {
        return policies.clone();
    }
    let policies = Arc::new(runtime.tool_policies_for(base, pinned).await);
    state.template = policies.template.clone();
    *cache = Some((generation, policies.clone()));
    policies
}

fn emit_root_progress(
    root_events: &Option<EventBus>,
    root_turn_id: &str,
    subagent_id: &str,
    status: &str,
) {
    if let Some(bus) = root_events {
        bus.emit_host(HostEvent::SubagentProgress {
            turn_id: root_turn_id.to_string(),
            subagent_id: subagent_id.to_string(),
            status: status.to_string(),
        });
    }
}

async fn resolve_child_provider(
    runtime: &Arc<RuntimeInner>,
    default: &Arc<dyn ModelProvider>,
    provider_id: &str,
) -> Arc<dyn ModelProvider> {
    if provider_id == default.id() {
        return default.clone();
    }
    runtime
        .get_provider(provider_id)
        .await
        .unwrap_or_else(|| default.clone())
}
