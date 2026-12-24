pub mod anthropic;
pub mod catalog;
pub mod http_common;
pub mod models_dev;
pub mod openai_compat;
pub mod openai_responses;
pub mod pricing;
pub mod search;
pub mod sse;

pub use anthropic::{AnthropicConfig, AnthropicMessagesProvider};
pub use catalog::{
    CapabilitiesPatch, CatalogDocument, CatalogError, DEFAULT_ALLOWED_API_KEY_BASE_URLS,
    DEFAULT_ALLOWED_API_KEY_ENVS, LongPromptPatch, ModelCapabilities, ModelCatalog, ModelInfo,
    ModelPatch, PricingPatch, ProviderApi, ProviderInfo, ProviderPatch, RefreshOutcome,
    RemoteCatalogFormat, RemoteCatalogSource, build_provider, build_provider_from_env,
};
pub use http_common::HttpTransportConfig;
pub use openai_compat::{OpenAiCompatConfig, OpenAiCompatProvider};
pub use openai_responses::{OpenAiResponsesConfig, OpenAiResponsesProvider};
pub use pricing::{CostBreakdown, LongPromptPricing, ModelPricing, PricingEntry, PricingRegistry};
pub use search::{NativeSearchRequest, NativeSearchResponse, SearchSource};

use async_trait::async_trait;
use borril_kernel::{ProjectedRequest, ReasoningBlock, ReasoningEffort, StopReason, TokenUsage};
use futures::stream::Stream;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use thiserror::Error;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CacheMode {
    ExplicitBreakpoints,
    ImplicitPrefix,
    ExplicitHandle,
    LocalSlot,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CacheRetention {
    Standard,
    Extended,
    None,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderCapabilities {
    pub supports_ws_continuation: bool,
    pub cache_mode: CacheMode,
    pub default_cache_ttl_secs: u32,
    /// The prompt cache lifetime, counted from the start of the last request, that idle
    /// compaction is timed against. `None` means the provider's cache cannot be timed, and idle
    /// agents are not compacted.
    pub idle_compaction_ttl_secs: Option<u32>,
    /// How long the provider keeps a prompt sent with [`CacheRetention::Extended`]. `None` when
    /// no longer lifetime is known for it.
    pub extended_cache_ttl_secs: Option<u32>,
    pub max_cache_breakpoints: u8,
    pub supports_mid_convo_system_deltas: bool,
    pub supports_incremental_tools: bool,
    pub max_context_tokens: u32,
    pub max_output_tokens: u32,
}

#[derive(Clone, Debug)]
pub struct SessionConfig {
    pub model: String,
    pub prompt_cache_key: Option<String>,
    pub cache_retention: CacheRetention,
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum ProviderError {
    #[error("rate limited (retry_after_ms={retry_after_ms:?})")]
    TransientRateLimit { retry_after_ms: Option<u64> },
    #[error("transient network error: {detail}")]
    TransientNetwork { detail: String },
    #[error("provider overloaded (retry_after_ms={retry_after_ms:?}): {detail}")]
    Overloaded {
        retry_after_ms: Option<u64>,
        detail: String,
    },
    #[error("context overflow (limit={limit_tokens:?}): {detail}")]
    ContextOverflow {
        limit_tokens: Option<u32>,
        detail: String,
    },
    #[error("content filtered: {detail}")]
    ContentFiltered { detail: String },
    #[error("invalid request: {detail}")]
    InvalidRequest { detail: String },
    #[error("auth failure: {detail}")]
    AuthFatal { detail: String },
}

impl ProviderError {
    pub fn is_overloaded(&self) -> bool {
        match self {
            Self::Overloaded { .. } => true,
            Self::TransientNetwork { detail } => detail.to_ascii_lowercase().contains("overloaded"),
            _ => false,
        }
    }

    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::TransientRateLimit { .. }
                | Self::TransientNetwork { .. }
                | Self::Overloaded { .. }
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderEvent {
    TextDelta(String),
    ReasoningDelta(String),
    ReasoningBlock(ReasoningBlock),
    ToolCallStarted {
        index: usize,
        call_id: String,
        name: String,
    },
    ToolCallArgsDelta {
        index: usize,
        delta: String,
    },
    ToolCallReady {
        index: usize,
        call_id: String,
        name: String,
        args: Value,
    },
    Usage(TokenUsage),
    Completed {
        stop_reason: StopReason,
        usage: TokenUsage,
    },
    Error(ProviderError),
}

pub type ProviderEventStream = Pin<Box<dyn Stream<Item = ProviderEvent> + Send>>;

#[async_trait]
pub trait ModelProvider: Send + Sync {
    fn id(&self) -> &str;
    fn capabilities(&self, model: &str) -> ProviderCapabilities;

    async fn open_session(
        &self,
        cfg: SessionConfig,
    ) -> Result<Box<dyn ProviderSession>, ProviderError>;

    /// Runs a web search with the provider's own search tool, outside any conversation, and
    /// returns the model's answer with its sources.
    ///
    /// # Errors
    ///
    /// Returns [`ProviderError::InvalidRequest`] when the provider has no search tool, which
    /// is the default, and the usual errors when the request fails.
    async fn web_search(
        &self,
        request: NativeSearchRequest,
        cancel: CancellationToken,
    ) -> Result<NativeSearchResponse, ProviderError> {
        let _ = (request, cancel);
        Err(ProviderError::InvalidRequest {
            detail: format!("provider '{}' has no web search tool", self.id()),
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderRequestOverrides {
    #[serde(default)]
    pub extra_body: serde_json::Map<String, Value>,
    #[serde(default)]
    pub extra_headers: Vec<(String, String)>,
    #[serde(default)]
    pub reasoning_effort: Option<ReasoningEffort>,
    #[serde(default)]
    pub max_output_tokens: Option<u32>,
    /// What the runtime sends the request for. Adapters send every purpose the same way.
    #[serde(default, skip_serializing_if = "RequestPurpose::is_conversation")]
    pub purpose: RequestPurpose,
}

/// What a model request is for, so test providers can answer each kind from its own script.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestPurpose {
    /// A turn of the agent's own conversation, or work done for it.
    #[default]
    Conversation,
    /// A permission judge deciding whether one tool call may run.
    Judge,
}

impl RequestPurpose {
    fn is_conversation(&self) -> bool {
        *self == Self::Conversation
    }
}

#[async_trait]
pub trait ProviderSession: Send {
    async fn stream(
        &mut self,
        request: ProjectedRequest,
        cancel: CancellationToken,
    ) -> Result<ProviderEventStream, ProviderError>;

    async fn stream_with_overrides(
        &mut self,
        request: ProjectedRequest,
        overrides: ProviderRequestOverrides,
        cancel: CancellationToken,
    ) -> Result<ProviderEventStream, ProviderError> {
        let _ = overrides;
        self.stream(request, cancel).await
    }

    async fn reset_continuation(&mut self, reason: &str);
}

/// The `reset_continuation` reason given after an undo, redo or edit moved the conversation head.
///
/// The next request no longer extends the last one, so stateful continuations must start over.
pub const HEAD_MOVED_RESET: &str = "head_moved";

/// The `reset_continuation` reason given after Stage 1 mechanical compaction pruned older
/// tool results into bookmark stubs.
pub const CONTEXT_PRUNED_RESET: &str = "context_pruned";

/// Builds a dynamic scripted turn's events from the request the runtime sent.
pub type DynamicTurnFn = Arc<dyn Fn(&ProjectedRequest) -> Vec<ProviderEvent> + Send + Sync>;

/// One scripted turn for [`ScriptedProvider`] and evaluation providers.
#[derive(Clone)]
pub enum ScriptedTurn {
    /// Returns the given events immediately.
    Immediate(Vec<ProviderEvent>),
    /// Builds events from the request when the turn runs.
    Dynamic(DynamicTurnFn),
    /// Streams text deltas and then waits for cancellation without completing the turn.
    HoldAfterDeltas { deltas: Vec<String> },
}

impl From<Vec<ProviderEvent>> for ScriptedTurn {
    fn from(events: Vec<ProviderEvent>) -> Self {
        Self::Immediate(events)
    }
}

#[derive(Clone, Default)]
pub struct ScriptedProvider {
    id: String,
    scripts: Arc<Mutex<VecDeque<ScriptedTurn>>>,
    judge_scripts: Arc<Mutex<VecDeque<Vec<ProviderEvent>>>>,
    seen_requests: Arc<Mutex<Vec<ProjectedRequest>>>,
    seen_judge_requests: Arc<Mutex<Vec<ProjectedRequest>>>,
    seen_session_configs: Arc<Mutex<Vec<SessionConfig>>>,
    seen_overrides: Arc<Mutex<Vec<ProviderRequestOverrides>>>,
    open_session_count: Arc<AtomicUsize>,
    reset_reasons: Arc<Mutex<Vec<String>>>,
    token_delay: std::time::Duration,
    quiet: bool,
    context_windows: std::collections::HashMap<String, u32>,
    searches: Arc<Mutex<VecDeque<NativeSearchResponse>>>,
    seen_searches: Arc<Mutex<Vec<NativeSearchRequest>>>,
}

impl ScriptedProvider {
    pub fn new(id: impl Into<String>, scripts: Vec<Vec<ProviderEvent>>) -> Self {
        Self::from_turns(
            id,
            scripts.into_iter().map(ScriptedTurn::Immediate).collect(),
        )
    }

    /// Creates a provider that answers successive model calls with `turns`, in order.
    pub fn from_turns(id: impl Into<String>, turns: Vec<ScriptedTurn>) -> Self {
        Self {
            id: id.into(),
            scripts: Arc::new(Mutex::new(VecDeque::from(turns))),
            judge_scripts: Arc::new(Mutex::new(VecDeque::new())),
            seen_requests: Arc::new(Mutex::new(Vec::new())),
            seen_judge_requests: Arc::new(Mutex::new(Vec::new())),
            seen_session_configs: Arc::new(Mutex::new(Vec::new())),
            seen_overrides: Arc::new(Mutex::new(Vec::new())),
            open_session_count: Arc::new(AtomicUsize::new(0)),
            reset_reasons: Arc::new(Mutex::new(Vec::new())),
            token_delay: std::time::Duration::ZERO,
            quiet: false,
            context_windows: std::collections::HashMap::new(),
            searches: Arc::new(Mutex::new(VecDeque::new())),
            seen_searches: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Returns the default capabilities for scripted providers.
    pub fn default_capabilities() -> ProviderCapabilities {
        ProviderCapabilities {
            supports_ws_continuation: true,
            cache_mode: CacheMode::ExplicitBreakpoints,
            default_cache_ttl_secs: 300,
            idle_compaction_ttl_secs: Some(300),
            extended_cache_ttl_secs: None,
            max_cache_breakpoints: 4,
            supports_mid_convo_system_deltas: true,
            supports_incremental_tools: true,
            max_context_tokens: 128_000,
            max_output_tokens: 8_192,
        }
    }

    /// Reports `tokens` as the context window of `model`, instead of the default 128,000.
    ///
    /// # Examples
    ///
    /// ```
    /// use borril_providers::{ModelProvider, ScriptedProvider};
    ///
    /// let provider = ScriptedProvider::new("scripted", vec![]).with_context_window("small", 8_000);
    /// assert_eq!(provider.capabilities("small").max_context_tokens, 8_000);
    /// assert_eq!(provider.capabilities("large").max_context_tokens, 128_000);
    /// ```
    pub fn with_context_window(mut self, model: impl Into<String>, tokens: u32) -> Self {
        self.context_windows.insert(model.into(), tokens);
        self
    }

    /// Answers [`ModelProvider::web_search`] requests from `responses`, in order. Without
    /// one, a search fails as it does for a provider with no search tool.
    ///
    /// # Examples
    ///
    /// ```
    /// use borril_providers::{NativeSearchResponse, ScriptedProvider};
    ///
    /// let provider = ScriptedProvider::new("scripted", vec![]).with_search_responses(vec![
    ///     NativeSearchResponse { answer: "It rained.".into(), ..Default::default() },
    /// ]);
    /// ```
    pub fn with_search_responses(self, responses: Vec<NativeSearchResponse>) -> Self {
        self.searches.lock().unwrap().extend(responses);
        self
    }

    /// Returns the web search requests seen so far.
    pub fn seen_searches(&self) -> Vec<NativeSearchRequest> {
        self.seen_searches.lock().unwrap().clone()
    }

    /// Answers permission-judge requests from `scripts`, in order, apart from the conversation.
    ///
    /// Without a judge script, a judge request fails, so the runtime escalates the call.
    ///
    /// # Examples
    ///
    /// ```
    /// use borril_providers::ScriptedProvider;
    ///
    /// let provider = ScriptedProvider::new("scripted", vec![ScriptedProvider::text("Done.")])
    ///     .with_judge_scripts(vec![ScriptedProvider::text("APPROVE the user asked for it")]);
    /// ```
    pub fn with_judge_scripts(self, scripts: Vec<Vec<ProviderEvent>>) -> Self {
        self.judge_scripts.lock().unwrap().extend(scripts);
        self
    }

    /// Returns the permission-judge requests seen so far, kept apart from [`Self::seen_requests`].
    pub fn seen_judge_requests(&self) -> Vec<ProjectedRequest> {
        self.seen_judge_requests.lock().unwrap().clone()
    }

    /// Waits `delay` before each streamed event, to simulate a model producing tokens.
    ///
    /// # Examples
    ///
    /// ```
    /// use borril_providers::ScriptedProvider;
    /// use std::time::Duration;
    ///
    /// let provider = ScriptedProvider::new("scripted", vec![ScriptedProvider::text("Hi")])
    ///     .with_token_delay(Duration::from_millis(20));
    /// ```
    pub fn with_token_delay(mut self, delay: std::time::Duration) -> Self {
        self.token_delay = delay;
        self
    }

    /// Stops keeping the requests and session configs the provider sees, so long load runs
    /// use flat memory. [`seen_requests`](Self::seen_requests) then stays empty.
    ///
    /// # Examples
    ///
    /// ```
    /// use borril_providers::ScriptedProvider;
    ///
    /// let provider = ScriptedProvider::new("scripted", vec![]).without_recording();
    /// assert!(provider.seen_requests().is_empty());
    /// ```
    pub fn without_recording(mut self) -> Self {
        self.quiet = true;
        self
    }

    /// Returns one scripted model reply that answers with `text` and ends the turn.
    ///
    /// # Examples
    ///
    /// ```
    /// use borril_providers::ScriptedProvider;
    ///
    /// let provider = ScriptedProvider::new("scripted", vec![ScriptedProvider::text("Hello!")]);
    /// ```
    pub fn text(text: impl Into<String>) -> Vec<ProviderEvent> {
        vec![
            ProviderEvent::TextDelta(text.into()),
            ProviderEvent::Completed {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]
    }

    /// Returns one scripted model reply that calls tools, given as name and arguments, in
    /// parallel. The runtime sends the results back in the next request.
    ///
    /// # Examples
    ///
    /// ```
    /// use borril_providers::ScriptedProvider;
    /// use serde_json::json;
    ///
    /// let provider = ScriptedProvider::new(
    ///     "scripted",
    ///     vec![
    ///         ScriptedProvider::tool_calls([("get_weather", json!({"city": "Paris"}))]),
    ///         ScriptedProvider::text("It is sunny in Paris."),
    ///     ],
    /// );
    /// ```
    pub fn tool_calls<N: Into<String>>(
        calls: impl IntoIterator<Item = (N, Value)>,
    ) -> Vec<ProviderEvent> {
        let mut events: Vec<ProviderEvent> = calls
            .into_iter()
            .enumerate()
            .map(|(index, (name, args))| ProviderEvent::ToolCallReady {
                index,
                call_id: http_common::new_tool_call_id(),
                name: name.into(),
                args,
            })
            .collect();
        events.push(ProviderEvent::Completed {
            stop_reason: StopReason::ToolUse,
            usage: TokenUsage::default(),
        });
        events
    }

    /// Returns one scripted model reply that never answers, so a test can stop the runtime in
    /// the middle of a model call and check how the next runtime recovers the turn.
    ///
    /// The runtime treats a [shutdown](https://borril.com/docs/concepts/durability) mid-turn
    /// as it treats a crash. Every reply before this one has been stored once the provider is
    /// asked for it, which [`seen_requests`](Self::seen_requests) shows.
    ///
    /// # Examples
    ///
    /// ```
    /// use borril_providers::ScriptedProvider;
    /// use serde_json::json;
    ///
    /// let provider = ScriptedProvider::from_turns(
    ///     "scripted",
    ///     vec![
    ///         ScriptedProvider::tool_calls([("order_status", json!({"order_id": "A-1"}))]).into(),
    ///         ScriptedProvider::hold(),
    ///     ],
    /// );
    /// ```
    pub fn hold() -> ScriptedTurn {
        ScriptedTurn::HoldAfterDeltas { deltas: Vec::new() }
    }

    pub fn push_script(&self, events: Vec<ProviderEvent>) {
        self.push_turn(ScriptedTurn::Immediate(events));
    }

    /// Queues `turn` as the answer to the next model call not yet scripted.
    pub fn push_turn(&self, turn: ScriptedTurn) {
        self.scripts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(turn);
    }

    pub fn seen_requests(&self) -> Vec<ProjectedRequest> {
        self.seen_requests.lock().unwrap().clone()
    }

    pub fn seen_session_configs(&self) -> Vec<SessionConfig> {
        self.seen_session_configs.lock().unwrap().clone()
    }

    pub fn seen_overrides(&self) -> Vec<ProviderRequestOverrides> {
        self.seen_overrides.lock().unwrap().clone()
    }

    pub fn open_session_count(&self) -> usize {
        self.open_session_count.load(Ordering::SeqCst)
    }

    pub fn reset_reasons(&self) -> Vec<String> {
        self.reset_reasons.lock().unwrap().clone()
    }
}

struct ScriptedSession {
    scripts: Arc<Mutex<VecDeque<ScriptedTurn>>>,
    judge_scripts: Arc<Mutex<VecDeque<Vec<ProviderEvent>>>>,
    seen_requests: Arc<Mutex<Vec<ProjectedRequest>>>,
    seen_judge_requests: Arc<Mutex<Vec<ProjectedRequest>>>,
    seen_overrides: Arc<Mutex<Vec<ProviderRequestOverrides>>>,
    reset_reasons: Arc<Mutex<Vec<String>>>,
    token_delay: std::time::Duration,
    quiet: bool,
}

fn scripted_events_stream(
    events: Vec<ProviderEvent>,
    delay: std::time::Duration,
) -> ProviderEventStream {
    if delay.is_zero() {
        return Box::pin(futures::stream::iter(events));
    }
    Box::pin(futures::StreamExt::then(
        futures::stream::iter(events),
        move |event| async move {
            tokio::time::sleep(delay).await;
            event
        },
    ))
}

#[async_trait]
impl ModelProvider for ScriptedProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn capabilities(&self, model: &str) -> ProviderCapabilities {
        let mut capabilities = Self::default_capabilities();
        capabilities.max_context_tokens =
            self.context_windows.get(model).copied().unwrap_or(128_000);
        capabilities
    }

    async fn web_search(
        &self,
        request: NativeSearchRequest,
        _cancel: CancellationToken,
    ) -> Result<NativeSearchResponse, ProviderError> {
        self.seen_searches.lock().unwrap().push(request);
        self.searches
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| ProviderError::InvalidRequest {
                detail: format!("provider '{}' has no web search tool", self.id),
            })
    }

    async fn open_session(
        &self,
        cfg: SessionConfig,
    ) -> Result<Box<dyn ProviderSession>, ProviderError> {
        self.open_session_count.fetch_add(1, Ordering::SeqCst);
        if !self.quiet {
            self.seen_session_configs.lock().unwrap().push(cfg);
        }
        Ok(Box::new(ScriptedSession {
            scripts: self.scripts.clone(),
            judge_scripts: self.judge_scripts.clone(),
            seen_requests: self.seen_requests.clone(),
            seen_judge_requests: self.seen_judge_requests.clone(),
            seen_overrides: self.seen_overrides.clone(),
            reset_reasons: self.reset_reasons.clone(),
            token_delay: self.token_delay,
            quiet: self.quiet,
        }))
    }
}

#[async_trait]
impl ProviderSession for ScriptedSession {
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
            if !self.quiet {
                self.seen_judge_requests
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(request);
            }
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
        if !self.quiet {
            self.seen_overrides
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(overrides);
        }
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
        let delay = self.token_delay;
        match turn {
            ScriptedTurn::Immediate(events) => {
                if !self.quiet {
                    self.seen_requests
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(request);
                }
                Ok(scripted_events_stream(events, delay))
            }
            ScriptedTurn::Dynamic(func) => {
                let events = func(&request);
                if !self.quiet {
                    self.seen_requests
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(request);
                }
                Ok(scripted_events_stream(events, delay))
            }
            ScriptedTurn::HoldAfterDeltas { deltas } => {
                if !self.quiet {
                    self.seen_requests
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(request);
                }
                let iter = deltas.into_iter();
                Ok(Box::pin(futures::stream::unfold(
                    (iter, cancel),
                    |(mut iter, cancel)| async move {
                        if let Some(delta) = iter.next() {
                            Some((ProviderEvent::TextDelta(delta), (iter, cancel)))
                        } else {
                            cancel.cancelled().await;
                            None
                        }
                    },
                )))
            }
        }
    }

    async fn reset_continuation(&mut self, reason: &str) {
        self.reset_reasons.lock().unwrap().push(reason.to_string());
    }
}
