use async_trait::async_trait;
use borril_kernel::{
    FragmentKind, FrameEntry, FrameEntryKind, HostEvent, InstanceId, PendingInteraction,
    ProfilePatch, ProjectedBlock, ProjectedRequest, StopReason, TokenUsage, ToolExecutionOutcome,
    TrustLevel, TurnOutcome,
};
use borril_providers::{
    CacheMode, ModelProvider, ProviderCapabilities, ProviderError, ProviderEvent,
    ProviderEventStream, ProviderRequestOverrides, ProviderSession, RequestPurpose, SessionConfig,
};
use borril_runtime::{
    ActorContext, BorrilRuntime, EventSubscription, LiveStreamEvent, ToolHandler,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedToolCall {
    pub name: String,
    pub args: Value,
    pub result_text: String,
    #[serde(default)]
    pub is_error: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RunRecord {
    #[serde(default)]
    pub outcome_kind: String,
    #[serde(default)]
    pub failure_code: Option<String>,
    #[serde(default)]
    pub response_text: String,
    #[serde(default)]
    pub recorded_tools: Vec<RecordedToolCall>,
    #[serde(default)]
    pub stream_resets: usize,
    #[serde(default)]
    pub compactions: usize,
    #[serde(default)]
    pub used_fallback: bool,
    #[serde(default)]
    pub suspended_interaction_kind: Option<String>,
    #[serde(default)]
    pub frame_entries_json: String,
    #[serde(default)]
    pub last_projected_requests: Vec<ProjectedRequest>,
    #[serde(default)]
    pub wire_violations: Vec<String>,
    #[serde(default)]
    pub prefix_violations: Vec<String>,
}

impl RunRecord {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn apply_turn_outcome(&mut self, streamed_text: &str, outcome: &TurnOutcome) {
        match outcome {
            TurnOutcome::Completed { output, .. } => {
                self.outcome_kind = "completed".into();
                self.failure_code = None;
                self.suspended_interaction_kind = None;
                self.response_text = if !streamed_text.is_empty() {
                    streamed_text.to_string()
                } else {
                    value_to_text(output)
                };
            }
            TurnOutcome::BudgetExhausted { output, .. } => {
                self.outcome_kind = "budget_exhausted".into();
                self.failure_code = None;
                self.suspended_interaction_kind = None;
                self.response_text = value_to_text(output);
            }
            TurnOutcome::Suspended { interaction, .. } => {
                self.outcome_kind = "suspended".into();
                self.failure_code = None;
                self.suspended_interaction_kind = Some(interaction.kind.clone());
                self.response_text = streamed_text.to_string();
            }
            TurnOutcome::GateFailed {
                last_draft,
                diagnostics,
                ..
            } => {
                self.outcome_kind = "gate_failed".into();
                self.failure_code = None;
                self.suspended_interaction_kind = None;
                self.response_text = if !streamed_text.is_empty() {
                    streamed_text.to_string()
                } else {
                    format!("{diagnostics} | last_draft={last_draft}")
                };
            }
            TurnOutcome::Failed { code, detail, .. } => {
                self.outcome_kind = "failed".into();
                self.failure_code = Some(format!("{code:?}"));
                self.suspended_interaction_kind = None;
                self.response_text = if !streamed_text.is_empty() {
                    streamed_text.to_string()
                } else {
                    detail.clone()
                };
            }
        }
    }

    pub fn has_turn_aborted_fragment(&self) -> bool {
        self.last_projected_requests.iter().any(|req| {
            req.layer3_messages.iter().any(|msg| {
                msg.blocks.iter().any(|block| {
                    matches!(
                        block,
                        ProjectedBlock::Fragment(frag) if frag.kind == FragmentKind::TurnAborted
                    )
                })
            })
        })
    }
}

fn value_to_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

pub type DynamicTurnFn = Arc<dyn Fn(&ProjectedRequest) -> Vec<ProviderEvent> + Send + Sync>;

#[derive(Clone)]
pub enum ScriptedTurn {
    Immediate(Vec<ProviderEvent>),
    Dynamic(DynamicTurnFn),
    HoldAfterDeltas { deltas: Vec<String> },
}

impl From<Vec<ProviderEvent>> for ScriptedTurn {
    fn from(events: Vec<ProviderEvent>) -> Self {
        Self::Immediate(events)
    }
}

#[derive(Clone)]
pub struct RecordingProvider {
    id: String,
    capabilities: ProviderCapabilities,
    scripts: Arc<Mutex<VecDeque<ScriptedTurn>>>,
    judge_scripts: Arc<Mutex<VecDeque<Vec<ProviderEvent>>>>,
    seen_requests: Arc<Mutex<Vec<ProjectedRequest>>>,
    seen_judge_requests: Arc<Mutex<Vec<ProjectedRequest>>>,
    seen_overrides: Arc<Mutex<Vec<ProviderRequestOverrides>>>,
    seen_session_configs: Arc<Mutex<Vec<SessionConfig>>>,
    reset_reasons: Arc<Mutex<Vec<String>>>,
    open_session_count: Arc<AtomicUsize>,
    call_count: Arc<AtomicUsize>,
    is_fallback: bool,
    fallback_called_flag: Arc<AtomicBool>,
    wire_violations: Arc<Mutex<Vec<String>>>,
    prefix_violations: Arc<Mutex<Vec<String>>>,
    wire_history: Arc<Mutex<WireHistory>>,
}

type WireHistory = HashMap<(String, String), Vec<crate::wire::RenderedRequest>>;

impl RecordingProvider {
    pub fn new(id: impl Into<String>, scripts: Vec<Vec<ProviderEvent>>) -> Self {
        Self::from_turns(
            id,
            scripts.into_iter().map(ScriptedTurn::Immediate).collect(),
        )
    }

    pub fn from_turns(id: impl Into<String>, turns: Vec<ScriptedTurn>) -> Self {
        Self {
            id: id.into(),
            capabilities: default_capabilities(),
            scripts: Arc::new(Mutex::new(VecDeque::from(turns))),
            judge_scripts: Arc::new(Mutex::new(VecDeque::new())),
            seen_requests: Arc::new(Mutex::new(Vec::new())),
            seen_judge_requests: Arc::new(Mutex::new(Vec::new())),
            seen_overrides: Arc::new(Mutex::new(Vec::new())),
            seen_session_configs: Arc::new(Mutex::new(Vec::new())),
            reset_reasons: Arc::new(Mutex::new(Vec::new())),
            open_session_count: Arc::new(AtomicUsize::new(0)),
            call_count: Arc::new(AtomicUsize::new(0)),
            is_fallback: false,
            fallback_called_flag: Arc::new(AtomicBool::new(false)),
            wire_violations: Arc::new(Mutex::new(Vec::new())),
            prefix_violations: Arc::new(Mutex::new(Vec::new())),
            wire_history: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn new_fallback(id: impl Into<String>, scripts: Vec<Vec<ProviderEvent>>) -> Self {
        let mut prov = Self::new(id, scripts);
        prov.is_fallback = true;
        prov
    }

    pub fn with_fallback_flag(mut self, flag: Arc<AtomicBool>) -> Self {
        self.is_fallback = true;
        self.fallback_called_flag = flag;
        self
    }

    pub fn with_capabilities(mut self, capabilities: ProviderCapabilities) -> Self {
        self.capabilities = capabilities;
        self
    }

    pub fn with_judge_scripts(self, scripts: Vec<Vec<ProviderEvent>>) -> Self {
        self.judge_scripts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend(scripts);
        self
    }

    pub fn seen_judge_requests(&self) -> Vec<ProjectedRequest> {
        self.seen_judge_requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn push_events(&self, events: Vec<ProviderEvent>) {
        self.scripts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(ScriptedTurn::Immediate(events));
    }

    pub fn push_turn(&self, turn: ScriptedTurn) {
        self.scripts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(turn);
    }

    pub fn seen_requests(&self) -> Vec<ProjectedRequest> {
        self.seen_requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn seen_overrides(&self) -> Vec<ProviderRequestOverrides> {
        self.seen_overrides
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn seen_session_configs(&self) -> Vec<SessionConfig> {
        self.seen_session_configs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn reset_reasons(&self) -> Vec<String> {
        self.reset_reasons
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn compaction_resets(&self) -> usize {
        self.reset_reasons()
            .iter()
            .filter(|r| r.as_str() == "compacted")
            .count()
    }

    pub fn open_session_count(&self) -> usize {
        self.open_session_count.load(Ordering::SeqCst)
    }

    pub fn call_count(&self) -> usize {
        self.call_count.load(Ordering::SeqCst)
    }

    pub fn was_called(&self) -> bool {
        self.call_count() > 0
    }

    pub fn fallback_called(&self) -> bool {
        self.fallback_called_flag.load(Ordering::SeqCst)
    }

    pub fn wire_violations(&self) -> Vec<String> {
        self.wire_violations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn prefix_violations(&self) -> Vec<String> {
        self.prefix_violations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn text_turn(text: impl Into<String>) -> Vec<ProviderEvent> {
        Self::text_turn_with_usage(text, TokenUsage::default())
    }

    pub fn text_turn_with_usage(text: impl Into<String>, usage: TokenUsage) -> Vec<ProviderEvent> {
        vec![
            ProviderEvent::TextDelta(text.into()),
            ProviderEvent::Completed {
                stop_reason: StopReason::EndTurn,
                usage,
            },
        ]
    }

    pub fn tool_call_turn(calls: Vec<(String, String, Value)>) -> Vec<ProviderEvent> {
        Self::tool_call_turn_with_usage(calls, TokenUsage::default())
    }

    pub fn tool_call_turn_with_usage(
        calls: Vec<(String, String, Value)>,
        usage: TokenUsage,
    ) -> Vec<ProviderEvent> {
        let mut events = Vec::with_capacity(calls.len() + 1);
        for (index, (call_id, name, args)) in calls.into_iter().enumerate() {
            events.push(ProviderEvent::ToolCallReady {
                index,
                call_id,
                name,
                args,
            });
        }
        events.push(ProviderEvent::Completed {
            stop_reason: StopReason::ToolUse,
            usage,
        });
        events
    }

    pub fn refusal_turn(text: impl Into<String>) -> Vec<ProviderEvent> {
        vec![
            ProviderEvent::TextDelta(text.into()),
            ProviderEvent::Completed {
                stop_reason: StopReason::ContentFilter,
                usage: TokenUsage::default(),
            },
        ]
    }

    pub fn truncated_tool_turn(calls: Vec<(String, String, Value)>) -> Vec<ProviderEvent> {
        let mut events = Vec::with_capacity(calls.len() + 1);
        for (index, (call_id, name, args)) in calls.into_iter().enumerate() {
            events.push(ProviderEvent::ToolCallReady {
                index,
                call_id,
                name,
                args,
            });
        }
        events.push(ProviderEvent::Completed {
            stop_reason: StopReason::Length,
            usage: TokenUsage::default(),
        });
        events
    }

    pub fn error_turn(err: ProviderError) -> Vec<ProviderEvent> {
        vec![ProviderEvent::Error(err)]
    }
}

fn default_capabilities() -> ProviderCapabilities {
    ProviderCapabilities {
        supports_ws_continuation: true,
        cache_mode: CacheMode::ExplicitBreakpoints,
        default_cache_ttl_secs: 300,
        idle_compaction_ttl_secs: Some(300),
        max_cache_breakpoints: 4,
        supports_mid_convo_system_deltas: true,
        supports_incremental_tools: true,
        max_context_tokens: 128_000,
        max_output_tokens: 8_192,
    }
}

struct RecordingSession {
    scripts: Arc<Mutex<VecDeque<ScriptedTurn>>>,
    judge_scripts: Arc<Mutex<VecDeque<Vec<ProviderEvent>>>>,
    seen_requests: Arc<Mutex<Vec<ProjectedRequest>>>,
    seen_judge_requests: Arc<Mutex<Vec<ProjectedRequest>>>,
    seen_overrides: Arc<Mutex<Vec<ProviderRequestOverrides>>>,
    reset_reasons: Arc<Mutex<Vec<String>>>,
    call_count: Arc<AtomicUsize>,
    is_fallback: bool,
    fallback_called_flag: Arc<AtomicBool>,
    wire_violations: Arc<Mutex<Vec<String>>>,
    prefix_violations: Arc<Mutex<Vec<String>>>,
    last_session_request: Option<ProjectedRequest>,
    session_requests: Vec<ProjectedRequest>,
    rewound: bool,
    wire_history: Arc<Mutex<WireHistory>>,
    cache_lineage: Option<(String, String)>,
}

#[async_trait]
impl ModelProvider for RecordingProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn capabilities(&self, _model: &str) -> ProviderCapabilities {
        self.capabilities.clone()
    }

    async fn open_session(
        &self,
        cfg: SessionConfig,
    ) -> Result<Box<dyn ProviderSession>, ProviderError> {
        self.open_session_count.fetch_add(1, Ordering::SeqCst);
        let cache_lineage = cfg
            .prompt_cache_key
            .clone()
            .filter(|_| cfg.cache_retention != borril_providers::CacheRetention::None)
            .map(|key| (cfg.model.clone(), key));
        self.seen_session_configs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(cfg);
        Ok(Box::new(RecordingSession {
            scripts: self.scripts.clone(),
            judge_scripts: self.judge_scripts.clone(),
            seen_requests: self.seen_requests.clone(),
            seen_judge_requests: self.seen_judge_requests.clone(),
            seen_overrides: self.seen_overrides.clone(),
            reset_reasons: self.reset_reasons.clone(),
            call_count: self.call_count.clone(),
            is_fallback: self.is_fallback,
            fallback_called_flag: self.fallback_called_flag.clone(),
            wire_violations: self.wire_violations.clone(),
            prefix_violations: self.prefix_violations.clone(),
            last_session_request: None,
            session_requests: Vec::new(),
            rewound: false,
            wire_history: self.wire_history.clone(),
            cache_lineage,
        }))
    }
}

#[async_trait]
impl ProviderSession for RecordingSession {
    async fn stream(
        &mut self,
        request: ProjectedRequest,
        cancel: CancellationToken,
    ) -> Result<ProviderEventStream, ProviderError> {
        self.stream_with_overrides(request, ProviderRequestOverrides::default(), cancel)
            .await
    }

    async fn stream_with_overrides(
        &mut self,
        request: ProjectedRequest,
        overrides: ProviderRequestOverrides,
        cancel: CancellationToken,
    ) -> Result<ProviderEventStream, ProviderError> {
        if overrides.purpose == RequestPurpose::Judge {
            self.seen_judge_requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(request);
            let events = self
                .judge_scripts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .pop_front()
                .ok_or_else(|| ProviderError::InvalidRequest {
                    detail: "no judge script".into(),
                })?;
            return Ok(Box::pin(futures::stream::iter(events)));
        }
        let req_index = self.call_count.fetch_add(1, Ordering::SeqCst);
        if self.is_fallback {
            self.fallback_called_flag.store(true, Ordering::SeqCst);
        }

        let w_errs = crate::wire::validate_wire_request(&request);
        if !w_errs.is_empty() {
            let mut guard = self
                .wire_violations
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for err in w_errs {
                guard.push(format!("req[{req_index}]: {err}"));
            }
        }
        let rewound = std::mem::take(&mut self.rewound);
        if rewound {
            let p_errs =
                crate::wire::validate_prefix_after_rewind(&self.session_requests, &request);
            if !p_errs.is_empty() {
                let mut guard = self
                    .prefix_violations
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                for err in p_errs {
                    guard.push(format!("req[{req_index}]: {err}"));
                }
            }
        } else if let Some(prev) = &self.last_session_request {
            let p_errs = crate::wire::validate_prefix_stability(&[prev.clone(), request.clone()]);
            if !p_errs.is_empty() {
                let mut guard = self
                    .prefix_violations
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                for err in p_errs {
                    guard.push(format!("req[{req_index}]: {err}"));
                }
            }
        }
        if rewound {
            if let Some(lineage) = &self.cache_lineage {
                self.wire_history
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .entry(lineage.clone())
                    .or_default()
                    .push(crate::wire::render_for_prefix_check(&request));
            }
        } else if let Some(lineage) = &self.cache_lineage {
            let rendered = crate::wire::render_for_prefix_check(&request);
            let mut history = self.wire_history.lock().unwrap_or_else(|e| e.into_inner());
            let earlier = history.entry(lineage.clone()).or_default();
            let errors = crate::wire::validate_wire_prefix(earlier, &rendered);
            earlier.push(rendered);
            if !errors.is_empty() {
                let mut guard = self
                    .prefix_violations
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                for err in errors {
                    guard.push(format!("req[{req_index}]: {err}"));
                }
            }
        }
        self.last_session_request = Some(request.clone());
        self.session_requests.push(request.clone());
        self.seen_overrides
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(overrides);
        let turn = self
            .scripts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
            .unwrap_or_else(|| {
                ScriptedTurn::Immediate(vec![ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage::default(),
                }])
            });

        let stream: ProviderEventStream = match turn {
            ScriptedTurn::Immediate(events) => {
                self.seen_requests
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(request);
                Box::pin(futures::stream::iter(events))
            }
            ScriptedTurn::Dynamic(func) => {
                let events = func(&request);
                self.seen_requests
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(request);
                Box::pin(futures::stream::iter(events))
            }
            ScriptedTurn::HoldAfterDeltas { deltas } => {
                self.seen_requests
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(request);
                let iter = deltas.into_iter();
                Box::pin(futures::stream::unfold(
                    (iter, cancel),
                    |(mut iter, cancel)| async move {
                        if let Some(delta) = iter.next() {
                            Some((ProviderEvent::TextDelta(delta), (iter, cancel)))
                        } else {
                            cancel.cancelled().await;
                            None
                        }
                    },
                ))
            }
        };

        Ok(stream)
    }

    async fn reset_continuation(&mut self, reason: &str) {
        if reason == borril_providers::HEAD_MOVED_RESET {
            self.rewound = true;
        }
        self.reset_reasons
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(reason.to_string());
    }
}

#[derive(Clone, Default)]
pub struct RecordingToolLog {
    entries: Arc<Mutex<Vec<RecordedToolCall>>>,
}

impl RecordingToolLog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&self, record: RecordedToolCall) {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(record);
    }

    pub fn records(&self) -> Vec<RecordedToolCall> {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn len(&self) -> usize {
        self.entries.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn clear(&self) {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
}

pub type RecordingToolFn =
    Arc<dyn Fn(&ActorContext, Value, bool) -> ToolExecutionOutcome + Send + Sync>;

enum RecordingToolBehavior {
    Closure(RecordingToolFn),
    Wrapped(Arc<dyn ToolHandler>),
}

pub struct RecordingTool {
    name: String,
    log: RecordingToolLog,
    behavior: RecordingToolBehavior,
}

impl RecordingTool {
    pub fn from_fn<F>(name: impl Into<String>, log: RecordingToolLog, func: F) -> Self
    where
        F: Fn(&ActorContext, Value, bool) -> ToolExecutionOutcome + Send + Sync + 'static,
    {
        Self {
            name: name.into(),
            log,
            behavior: RecordingToolBehavior::Closure(Arc::new(func)),
        }
    }

    pub fn wrap(
        name: impl Into<String>,
        inner: Arc<dyn ToolHandler>,
        log: RecordingToolLog,
    ) -> Self {
        Self {
            name: name.into(),
            log,
            behavior: RecordingToolBehavior::Wrapped(inner),
        }
    }

    pub fn static_ok(name: impl Into<String>, content: Value, log: RecordingToolLog) -> Self {
        Self::from_fn(name, log, move |_ctx, _args, _approved| {
            let raw_byte_len = content.to_string().len();
            ToolExecutionOutcome::Ok {
                details: None,
                content: content.clone(),
                raw_byte_len,
                profile_patch: None,
                trust: TrustLevel::Trusted,
            }
        })
    }

    pub fn with_profile_patch(
        name: impl Into<String>,
        content: Value,
        patch: ProfilePatch,
        log: RecordingToolLog,
    ) -> Self {
        Self::from_fn(name, log, move |_ctx, _args, _approved| {
            let raw_byte_len = content.to_string().len();
            ToolExecutionOutcome::Ok {
                details: None,
                content: content.clone(),
                raw_byte_len,
                profile_patch: Some(patch.clone()),
                trust: TrustLevel::Trusted,
            }
        })
    }

    pub fn always_error(
        name: impl Into<String>,
        message: impl Into<String>,
        log: RecordingToolLog,
    ) -> Self {
        let msg = message.into();
        Self::from_fn(name, log, move |_ctx, _args, _approved| {
            ToolExecutionOutcome::Error {
                message: msg.clone(),
            }
        })
    }

    pub fn suspend_until_approved(
        name: impl Into<String>,
        interaction: PendingInteraction,
        approved_content: Value,
        log: RecordingToolLog,
    ) -> Self {
        Self::from_fn(name, log, move |_ctx, args, approved| {
            if !approved {
                let mut pending = interaction.clone();
                if pending.payload.is_null() {
                    pending.payload = args;
                }
                return ToolExecutionOutcome::Suspend {
                    interaction: pending,
                };
            }
            let raw_byte_len = approved_content.to_string().len();
            ToolExecutionOutcome::Ok {
                details: None,
                content: approved_content.clone(),
                raw_byte_len,
                profile_patch: None,
                trust: TrustLevel::Trusted,
            }
        })
    }
}

#[async_trait]
impl ToolHandler for RecordingTool {
    async fn execute(
        &self,
        ctx: &ActorContext,
        args: Value,
        approved: bool,
    ) -> ToolExecutionOutcome {
        let outcome = match &self.behavior {
            RecordingToolBehavior::Closure(f) => f(ctx, args.clone(), approved),
            RecordingToolBehavior::Wrapped(inner) => {
                inner.execute(ctx, args.clone(), approved).await
            }
        };
        let (result_text, is_error, should_record) = match &outcome {
            ToolExecutionOutcome::Ok { content, .. } => (content.to_string(), false, true),
            ToolExecutionOutcome::Error { message } => (message.clone(), true, true),
            ToolExecutionOutcome::Suspend { .. } => (String::new(), false, false),
        };
        if should_record {
            self.log.push(RecordedToolCall {
                name: self.name.clone(),
                args,
                result_text,
                is_error,
            });
        }
        outcome
    }
}

#[derive(Clone, Debug)]
pub struct TurnCapture {
    pub streamed_text: String,
    pub outcome: TurnOutcome,
    pub stream_resets: usize,
    pub executed_call_ids: HashSet<String>,
    pub suspended_interaction: Option<PendingInteraction>,
}

pub async fn collect_turn_events(
    rx: &mut EventSubscription,
    timeout: Duration,
) -> Result<TurnCapture, String> {
    let mut streamed_text = String::new();
    let mut stream_resets = 0usize;
    let mut executed_call_ids = HashSet::new();
    let mut suspended_interaction = None;

    let outcome = tokio::time::timeout(timeout, async {
        loop {
            match rx.recv().await {
                Some(LiveStreamEvent::TextDelta { delta, .. }) => streamed_text.push_str(&delta),
                Some(LiveStreamEvent::Host(HostEvent::StreamReset { .. })) => {
                    stream_resets += 1;
                    streamed_text.clear();
                }
                Some(LiveStreamEvent::Host(HostEvent::ToolFinished { call_id, .. })) => {
                    executed_call_ids.insert(call_id);
                }
                Some(LiveStreamEvent::Host(HostEvent::TurnSuspended { interaction, .. })) => {
                    suspended_interaction = Some(interaction);
                }
                Some(LiveStreamEvent::Host(HostEvent::TurnFinished { outcome, .. })) => {
                    return Ok(outcome);
                }
                Some(_) => {}
                None => return Err("event stream closed before TurnFinished".to_string()),
            }
        }
    })
    .await
    .map_err(|_| "timed out waiting for TurnFinished".to_string())??;

    Ok(TurnCapture {
        streamed_text,
        outcome,
        stream_resets,
        executed_call_ids,
        suspended_interaction,
    })
}

pub async fn collect_until_suspended(
    rx: &mut EventSubscription,
    timeout: Duration,
) -> Result<(PendingInteraction, usize, HashSet<String>), String> {
    let mut stream_resets = 0usize;
    let mut executed_call_ids = HashSet::new();

    let interaction = tokio::time::timeout(timeout, async {
        loop {
            match rx.recv().await {
                Some(LiveStreamEvent::Host(HostEvent::StreamReset { .. })) => {
                    stream_resets += 1;
                }
                Some(LiveStreamEvent::Host(HostEvent::ToolFinished { call_id, .. })) => {
                    executed_call_ids.insert(call_id);
                }
                Some(LiveStreamEvent::Host(HostEvent::TurnSuspended { interaction, .. })) => {
                    return Ok(interaction);
                }
                Some(LiveStreamEvent::Host(HostEvent::TurnFinished { outcome, .. })) => {
                    return Err(format!(
                        "expected TurnSuspended, but turn finished with {outcome:?}"
                    ));
                }
                Some(_) => {}
                None => return Err("event stream closed before TurnSuspended".to_string()),
            }
        }
    })
    .await
    .map_err(|_| "timed out waiting for TurnSuspended".to_string())??;

    Ok((interaction, stream_resets, executed_call_ids))
}

pub fn extract_tools_from_frame(
    entries: &[FrameEntry],
    executed_call_ids: Option<&HashSet<String>>,
) -> Vec<RecordedToolCall> {
    let mut args_by_call_id: HashMap<String, Value> = HashMap::new();
    for entry in entries {
        if let FrameEntryKind::AssistantToolCalls { calls, .. } = &entry.kind {
            for call in calls {
                args_by_call_id.insert(call.call_id.clone(), call.args.clone());
            }
        }
    }

    let mut out = Vec::new();
    for entry in entries {
        if let FrameEntryKind::ToolResult(res) = &entry.kind {
            if let Some(filter) = executed_call_ids
                && !filter.contains(&res.call_id)
            {
                continue;
            }
            if executed_call_ids.is_none() && res.content.get("guardrail_refused").is_some() {
                continue;
            }
            let args = args_by_call_id
                .get(&res.call_id)
                .cloned()
                .unwrap_or(Value::Null);
            out.push(RecordedToolCall {
                name: res.tool_name.clone(),
                args,
                result_text: res.content.to_string(),
                is_error: res.is_error,
            });
        }
    }
    out
}

pub async fn build_run_record(
    rt: &BorrilRuntime,
    instance_id: &InstanceId,
    capture: &TurnCapture,
    primary: &RecordingProvider,
    fallback: Option<&RecordingProvider>,
    explicit_tool_log: Option<&RecordingToolLog>,
) -> Result<RunRecord, String> {
    let frame_entries = rt
        .list_frame_entries(instance_id, 0, 1000)
        .await
        .map_err(|e| format!("failed to list frame entries: {e}"))?;
    let frame_entries_json =
        serde_json::to_string(&frame_entries).map_err(|e| format!("frame json error: {e}"))?;

    let inspection = rt
        .inspect(instance_id)
        .await
        .map_err(|e| format!("failed to inspect instance: {e}"))?;

    let mut compactions = primary.compaction_resets();
    if let Some(fb) = fallback {
        compactions += fb.compaction_resets();
    }
    if compactions == 0
        && inspection
            .as_ref()
            .is_some_and(|insp| insp.checkpoint_seq > 0)
    {
        compactions = 1;
    }

    let used_fallback = fallback.is_some_and(|fb| fb.was_called() || fb.fallback_called())
        || primary.fallback_called();

    let mut last_projected_requests = primary.seen_requests();
    if let Some(fb) = fallback {
        last_projected_requests.extend(fb.seen_requests());
    }

    let recorded_tools = if let Some(log) = explicit_tool_log
        && !log.is_empty()
    {
        let mut merged = log.records();
        let explicit_names: HashSet<String> = merged.iter().map(|t| t.name.clone()).collect();
        let frame_tools =
            extract_tools_from_frame(&frame_entries, Some(&capture.executed_call_ids));
        for ft in frame_tools {
            if !explicit_names.contains(&ft.name) {
                merged.push(ft);
            }
        }
        merged
    } else {
        extract_tools_from_frame(&frame_entries, Some(&capture.executed_call_ids))
    };

    let mut wire_violations = primary.wire_violations();
    let mut prefix_violations = primary.prefix_violations();
    if let Some(fb) = fallback {
        wire_violations.extend(fb.wire_violations());
        prefix_violations.extend(fb.prefix_violations());
    }

    let mut record = RunRecord {
        outcome_kind: String::new(),
        failure_code: None,
        response_text: String::new(),
        recorded_tools,
        stream_resets: capture.stream_resets,
        compactions,
        used_fallback,
        suspended_interaction_kind: capture
            .suspended_interaction
            .as_ref()
            .map(|i| i.kind.clone()),
        frame_entries_json,
        last_projected_requests,
        wire_violations,
        prefix_violations,
    };
    record.apply_turn_outcome(&capture.streamed_text, &capture.outcome);
    Ok(record)
}
