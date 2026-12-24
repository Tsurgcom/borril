use crate::catalog::{
    DEFAULT_ANTHROPIC_API_VERSION, DEFAULT_ANTHROPIC_BASE_URL, ModelCatalog, ModelInfo,
};
use crate::http_common::{
    AnthropicUsageFields, HttpTransportConfig, PreparedImage, RedactedBodyKeys, RedactedHeaders,
    RedactedSecret, SseDialectHandler, StreamControl, build_auth_header_value, build_sse_headers,
    classify_stream_error, decode_base64, drive_sse_stream, endpoint_url, env_non_empty,
    format_value_text, images_for_model, is_system_notice, new_tool_call_id, prepare_image_block,
    prepare_strict_json_schema, provider_http_client, render_compaction_summary,
    render_fragment_text, render_layer1_system, render_layer2_epoch, required_env_non_empty,
    send_post_json_checked, strip_data_url_base64, truncated_tool_args,
};
use crate::sse::SseEvent;
use crate::{
    CacheMode, CacheRetention, ModelProvider, ProviderCapabilities, ProviderError, ProviderEvent,
    ProviderEventStream, ProviderRequestOverrides, ProviderSession, SessionConfig,
};
use async_trait::async_trait;
use borril_kernel::{
    ContentPart, FragmentRole, ProjectedBlock, ProjectedRequest, ProjectedRole, ReasoningBlock,
    ReasoningEffort, StopReason, TokenUsage,
};
use reqwest::header::{ACCEPT, HeaderMap, HeaderName, HeaderValue};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::fmt;
use tokio_util::sync::CancellationToken;

/// The largest base64-encoded image the Messages API accepts, 10 MB.
pub const ANTHROPIC_MAX_IMAGE_BASE64_BYTES: usize = 10_000_000;

const ANTHROPIC_MAX_IMAGE_BYTES: usize = ANTHROPIC_MAX_IMAGE_BASE64_BYTES / 4 * 3;

const DEFAULT_MAX_TOKENS: u32 = 64_000;

#[derive(Clone)]
pub struct AnthropicConfig {
    pub id: String,
    pub base_url: String,
    pub api_key: String,
    pub api_version: String,
    pub max_tokens: u32,
    pub extra_headers: Vec<(String, String)>,
    pub transport: HttpTransportConfig,
    pub strict_tools: Option<bool>,
    pub eager_input_streaming: bool,
    pub extra_body: Map<String, Value>,
}

impl fmt::Debug for AnthropicConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnthropicConfig")
            .field("id", &self.id)
            .field("base_url", &self.base_url)
            .field("api_key", &RedactedSecret(&self.api_key))
            .field("api_version", &self.api_version)
            .field("max_tokens", &self.max_tokens)
            .field("extra_headers", &RedactedHeaders(&self.extra_headers))
            .field("transport", &self.transport)
            .field("strict_tools", &self.strict_tools)
            .field("eager_input_streaming", &self.eager_input_streaming)
            .field("extra_body_keys", &RedactedBodyKeys(&self.extra_body))
            .finish()
    }
}

impl AnthropicConfig {
    pub fn new(api_key: impl Into<String>) -> Self {
        let catalog = ModelCatalog::builtin_shared();
        let (base_url, api_version) = catalog
            .provider("anthropic")
            .map(|p| {
                let ver = p
                    .option_str("api_version")
                    .unwrap_or(DEFAULT_ANTHROPIC_API_VERSION)
                    .to_string();
                let url = if p.base_url.is_empty() {
                    DEFAULT_ANTHROPIC_BASE_URL.to_string()
                } else {
                    p.base_url
                };
                (url, ver)
            })
            .unwrap_or_else(|| {
                (
                    DEFAULT_ANTHROPIC_BASE_URL.into(),
                    DEFAULT_ANTHROPIC_API_VERSION.into(),
                )
            });

        Self {
            id: "anthropic".into(),
            base_url,
            api_key: api_key.into(),
            api_version,
            max_tokens: DEFAULT_MAX_TOKENS,
            extra_headers: Vec::new(),
            transport: HttpTransportConfig::default(),
            strict_tools: None,
            eager_input_streaming: false,
            extra_body: Map::new(),
        }
    }

    pub fn from_env() -> Result<Self, ProviderError> {
        let key = required_env_non_empty("ANTHROPIC_API_KEY")?;
        let mut cfg = Self::new(key);
        if let Some(url) = env_non_empty("ANTHROPIC_BASE_URL") {
            cfg.base_url = url;
        }
        Ok(cfg)
    }
}

pub struct AnthropicMessagesProvider {
    config: AnthropicConfig,
    client: reqwest::Client,
    catalog: ModelCatalog,
}

impl AnthropicMessagesProvider {
    pub fn new(config: AnthropicConfig) -> Self {
        Self::with_catalog(config, ModelCatalog::builtin_shared())
    }

    pub fn with_catalog(config: AnthropicConfig, catalog: ModelCatalog) -> Self {
        let client = provider_http_client(&config.transport, &config.base_url);
        Self {
            config,
            client,
            catalog,
        }
    }

    pub fn with_client(mut self, client: reqwest::Client) -> Self {
        self.client = client;
        self
    }

    pub fn from_env() -> Result<Self, ProviderError> {
        Ok(Self::new(AnthropicConfig::from_env()?))
    }

    pub fn catalog(&self) -> &ModelCatalog {
        &self.catalog
    }
}

#[async_trait]
impl ModelProvider for AnthropicMessagesProvider {
    fn id(&self) -> &str {
        &self.config.id
    }

    fn capabilities(&self, model: &str) -> ProviderCapabilities {
        let info = self.catalog.resolve_model(Some(&self.config.id), model);
        let cache = self.catalog.cache_lifetimes(&self.config.id);
        ProviderCapabilities {
            supports_ws_continuation: false,
            cache_mode: CacheMode::ExplicitBreakpoints,
            default_cache_ttl_secs: cache.default_secs,
            idle_compaction_ttl_secs: cache.idle_compaction_secs,
            extended_cache_ttl_secs: cache.extended_secs,
            max_cache_breakpoints: 4,
            supports_mid_convo_system_deltas: info.capabilities.mid_convo_system,
            supports_incremental_tools: true,
            max_context_tokens: info.input_window(),
            max_output_tokens: info.max_output_tokens.min(self.config.max_tokens),
        }
    }

    async fn web_search(
        &self,
        request: crate::NativeSearchRequest,
        cancel: CancellationToken,
    ) -> Result<crate::NativeSearchResponse, ProviderError> {
        let session = AnthropicSession {
            config: self.config.clone(),
            client: self.client.clone(),
            catalog: self.catalog.clone(),
            session_cfg: SessionConfig {
                model: request.model.clone(),
                prompt_cache_key: None,
                cache_retention: CacheRetention::None,
            },
        };
        let mut headers = session.build_headers(&ProviderRequestOverrides::default())?;
        headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
        let url = endpoint_url(&self.config.base_url, "/v1/messages");
        let body = crate::search::anthropic_body(&request);
        let timeout = self.config.transport.response_header_timeout;
        let reply =
            crate::search::post_json(&self.client, &url, &headers, &body, &cancel, timeout).await?;
        Ok(crate::search::parse_anthropic(&reply))
    }

    async fn open_session(
        &self,
        cfg: SessionConfig,
    ) -> Result<Box<dyn ProviderSession>, ProviderError> {
        Ok(Box::new(AnthropicSession {
            config: self.config.clone(),
            client: self.client.clone(),
            catalog: self.catalog.clone(),
            session_cfg: cfg,
        }))
    }
}

struct AnthropicSession {
    config: AnthropicConfig,
    client: reqwest::Client,
    catalog: ModelCatalog,
    session_cfg: SessionConfig,
}

impl AnthropicSession {
    fn build_headers(
        &self,
        overrides: &ProviderRequestOverrides,
    ) -> Result<HeaderMap, ProviderError> {
        let mut provider_headers: Vec<(HeaderName, HeaderValue)> = Vec::new();
        if let Some(v) = build_auth_header_value(&self.config.api_key, "")? {
            provider_headers.push((HeaderName::from_static("x-api-key"), v));
        }
        let ver = self.config.api_version.trim();
        if !ver.is_empty()
            && let Ok(v) = HeaderValue::from_str(ver)
        {
            provider_headers.push((HeaderName::from_static("anthropic-version"), v));
        }
        Ok(build_sse_headers(
            &provider_headers,
            &self.config.extra_headers,
            &overrides.extra_headers,
        ))
    }

    fn build_body(
        &self,
        request: &ProjectedRequest,
        overrides: &ProviderRequestOverrides,
    ) -> Value {
        let model_info = self
            .catalog
            .resolve_model(Some(&self.config.id), &self.session_cfg.model);
        let configured = self.config.max_tokens;
        let limit_applies = model_info.known || configured == DEFAULT_MAX_TOKENS;
        let allowed = if limit_applies && model_info.max_output_tokens > 0 {
            configured.min(model_info.max_output_tokens)
        } else {
            configured
        };
        let max_tokens = overrides
            .max_output_tokens
            .map_or(allowed, |cap| cap.min(allowed));
        let mut body = build_anthropic_request_body_with_model(
            &self.session_cfg.model,
            max_tokens,
            self.session_cfg.cache_retention,
            request,
            &model_info,
            overrides.reasoning_effort,
            self.config.strict_tools,
            self.config.eager_input_streaming,
        );
        if let Some(map) = body.as_object_mut() {
            for (k, v) in &self.config.extra_body {
                if !matches!(k.as_str(), "model" | "messages" | "stream") {
                    map.insert(k.clone(), v.clone());
                }
            }
            for (k, v) in &overrides.extra_body {
                map.insert(k.clone(), v.clone());
            }
        }
        body
    }
}

#[async_trait]
impl ProviderSession for AnthropicSession {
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
        let headers = self.build_headers(&overrides)?;
        let body = self.build_body(&request, &overrides);
        let url = endpoint_url(&self.config.base_url, "/v1/messages");

        let resp = send_post_json_checked(
            &self.client,
            &url,
            &headers,
            &body,
            &cancel,
            Some(self.config.transport.response_header_timeout),
        )
        .await?;

        Ok(drive_sse_stream(
            resp,
            cancel,
            self.config.transport.idle_stream_timeout,
            AnthropicStreamHandler::default(),
        ))
    }

    async fn reset_continuation(&mut self, _reason: &str) {}
}

fn cache_control_value(retention: CacheRetention) -> Option<Value> {
    match retention {
        CacheRetention::None => None,
        CacheRetention::Standard => Some(json!({ "type": "ephemeral" })),
        CacheRetention::Extended => Some(json!({ "type": "ephemeral", "ttl": "1h" })),
    }
}

pub fn normalize_anthropic_tool_id(id: &str) -> String {
    let mut out = String::with_capacity(id.len().min(64));
    for ch in id.chars() {
        if out.len() >= 64 {
            break;
        }
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "toolu_0".into()
    } else {
        out
    }
}

pub fn build_anthropic_request_body(
    model: &str,
    max_tokens: u32,
    cache_retention: CacheRetention,
    req: &ProjectedRequest,
) -> Value {
    let model_info = ModelCatalog::builtin_shared().resolve_model(Some("anthropic"), model);
    build_anthropic_request_body_with_model(
        model,
        max_tokens,
        cache_retention,
        req,
        &model_info,
        None,
        None,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_anthropic_request_body_with_model(
    model: &str,
    max_tokens: u32,
    cache_retention: CacheRetention,
    req: &ProjectedRequest,
    model_info: &ModelInfo,
    reasoning_effort_override: Option<ReasoningEffort>,
    strict_tools_override: Option<bool>,
    eager_input_streaming: bool,
) -> Value {
    let cc = cache_control_value(cache_retention);
    let caps = &model_info.capabilities;
    let readable = images_for_model(req, model_info);
    let req: &ProjectedRequest = &readable;

    let mut system_blocks = Vec::new();
    let layer1 = render_layer1_system(req);
    if !layer1.is_empty() {
        system_blocks.push(json!({
            "type": "text",
            "text": layer1,
        }));
    }
    if let Some(layer2) = render_layer2_epoch(req)
        && !layer2.is_empty()
    {
        system_blocks.push(json!({
            "type": "text",
            "text": layer2,
        }));
    }
    if let Some(ref cc_val) = cc {
        for block in &mut system_blocks {
            block["cache_control"] = cc_val.clone();
        }
    }

    let allow_strict_tools = strict_tools_override.unwrap_or(caps.strict_tools);
    let mut tools: Vec<Value> = req
        .layer1_direct_tools
        .iter()
        .map(|t| {
            let mut obj = if allow_strict_tools
                && let Some(strict_schema) = prepare_strict_json_schema(&t.params_schema)
            {
                json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": strict_schema,
                    "strict": true,
                })
            } else {
                json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": t.params_schema,
                })
            };
            if eager_input_streaming {
                obj["eager_input_streaming"] = Value::Bool(true);
            }
            obj
        })
        .collect();
    if let Some(ref cc_val) = cc
        && system_blocks.is_empty()
        && let Some(last_tool) = tools.last_mut()
    {
        last_tool["cache_control"] = cc_val.clone();
    }

    let mut messages = build_anthropic_messages(req, caps.mid_convo_system);

    if let Some(ref cc_val) = cc {
        let cacheable_indices: Vec<usize> = messages
            .iter()
            .enumerate()
            .filter(|(_, m)| is_cacheable_anthropic_message(m))
            .map(|(i, _)| i)
            .collect();
        for idx in cacheable_indices.iter().rev().take(2) {
            if let Some(blocks) = messages[*idx]
                .get_mut("content")
                .and_then(|c| c.as_array_mut())
                && let Some(last_block) = blocks.last_mut()
            {
                last_block["cache_control"] = cc_val.clone();
            }
        }
    }

    let mut body = json!({
        "model": model,
        "max_tokens": max_tokens,
        "stream": true,
        "messages": messages,
    });
    if !system_blocks.is_empty() {
        body["system"] = Value::Array(system_blocks);
    }
    if !tools.is_empty() {
        body["tools"] = Value::Array(tools);
    }

    let mut output_config = serde_json::Map::new();
    if let Some(schema) = req
        .layer1_output_schema
        .as_ref()
        .filter(|_| model_info.accepts_output_schema())
        .and_then(prepare_strict_json_schema)
    {
        output_config.insert(
            "format".into(),
            json!({
                "type": "json_schema",
                "schema": schema,
            }),
        );
    }

    let effective_effort = reasoning_effort_override.or(req.reasoning_effort);
    if let Some(effort) = effective_effort
        && caps.reasoning
    {
        match effort {
            ReasoningEffort::None => {
                if !caps.thinking_always_on {
                    body["thinking"] = json!({ "type": "disabled" });
                } else if let Some(lowest) = lowest_supported_effort(&caps.reasoning_efforts) {
                    output_config.insert("effort".into(), json!(lowest));
                }
            }
            ReasoningEffort::Low
            | ReasoningEffort::Medium
            | ReasoningEffort::High
            | ReasoningEffort::Max
            | ReasoningEffort::Adaptive => {
                if caps.adaptive_thinking {
                    body["thinking"] = json!({
                        "type": "adaptive",
                        "display": "summarized",
                    });
                    if let Some(effort_str) =
                        select_supported_effort(effort, &caps.reasoning_efforts)
                    {
                        output_config.insert("effort".into(), json!(effort_str));
                    }
                } else if max_tokens > 1024 {
                    let desired: u32 = match effort {
                        ReasoningEffort::Low => 2_048,
                        ReasoningEffort::Medium | ReasoningEffort::Adaptive => 6_144,
                        ReasoningEffort::High => 16_384,
                        ReasoningEffort::Max => 32_768,
                        ReasoningEffort::None => 0,
                    };
                    let ceiling = max_tokens.saturating_sub(512).max(1024);
                    let budget = desired.min(ceiling).min(max_tokens - 1);
                    if budget >= 1024 {
                        body["thinking"] = json!({
                            "type": "enabled",
                            "budget_tokens": budget,
                            "display": "summarized",
                        });
                    }
                    if !caps.reasoning_efforts.is_empty()
                        && let Some(effort_str) =
                            select_supported_effort(effort, &caps.reasoning_efforts)
                    {
                        output_config.insert("effort".into(), json!(effort_str));
                    }
                }
            }
        }
    }

    if !output_config.is_empty() {
        body["output_config"] = Value::Object(output_config);
    }
    body
}

fn lowest_supported_effort(supported: &[String]) -> Option<&'static str> {
    ["low", "medium", "high", "xhigh", "max"]
        .into_iter()
        .find(|level| supported.iter().any(|s| s.eq_ignore_ascii_case(level)))
}

fn select_supported_effort(effort: ReasoningEffort, supported: &[String]) -> Option<&'static str> {
    let preferred = match effort {
        ReasoningEffort::None => return None,
        ReasoningEffort::Low => "low",
        ReasoningEffort::Medium | ReasoningEffort::Adaptive => "medium",
        ReasoningEffort::High => "high",
        ReasoningEffort::Max => "max",
    };
    if supported.is_empty() {
        return Some(preferred);
    }
    crate::http_common::nearest_listed_reasoning_effort(effort, supported)
}

fn is_cacheable_anthropic_message(msg: &Value) -> bool {
    let Some(blocks) = msg.get("content").and_then(|c| c.as_array()) else {
        return false;
    };
    blocks.iter().any(|b| {
        matches!(
            b.get("type").and_then(|t| t.as_str()),
            Some("text" | "tool_use" | "tool_result")
        )
    })
}

fn push_anthropic_message(out: &mut Vec<Value>, role: &'static str, mut blocks: Vec<Value>) {
    if blocks.is_empty() {
        return;
    }
    if let Some(last) = out.last_mut()
        && last.get("role").and_then(|r| r.as_str()) == Some(role)
        && let Some(existing) = last.get_mut("content").and_then(|c| c.as_array_mut())
    {
        existing.append(&mut blocks);
        return;
    }
    out.push(json!({ "role": role, "content": blocks }));
}

fn last_message_role(out: &[Value]) -> Option<&str> {
    out.last()
        .and_then(|m| m.get("role"))
        .and_then(Value::as_str)
}

struct NoticeQueue {
    pending: Vec<(String, bool)>,
    mid_convo_system: bool,
}

impl NoticeQueue {
    fn push(&mut self, text: &str) {
        self.pending.push((text.to_string(), false));
    }

    fn push_wrapped(&mut self, text: &str) {
        self.pending.push((text.to_string(), true));
    }

    fn before_user_content(&mut self, out: &mut Vec<Value>) {
        if !self.mid_convo_system {
            self.flush(out);
        }
    }

    fn flush(&mut self, out: &mut Vec<Value>) {
        if self.pending.is_empty() {
            return;
        }
        let texts = std::mem::take(&mut self.pending);
        if self.mid_convo_system && last_message_role(out) == Some("user") {
            let blocks = texts
                .into_iter()
                .map(|(text, _)| json!({ "type": "text", "text": text }))
                .collect();
            push_anthropic_message(out, "system", blocks);
        } else {
            let blocks = texts
                .into_iter()
                .map(|(text, wrapped)| {
                    let text = if wrapped {
                        text
                    } else {
                        borril_kernel::system_notice(&text)
                    };
                    json!({ "type": "text", "text": text })
                })
                .collect();
            push_anthropic_message(out, "user", blocks);
        }
    }
}

fn is_textual_media_type(media_type: &str) -> bool {
    media_type.starts_with("text/")
        || media_type.ends_with("+json")
        || media_type.ends_with("+xml")
        || matches!(
            media_type,
            "application/json"
                | "application/x-ndjson"
                | "application/xml"
                | "application/yaml"
                | "application/x-yaml"
                | "application/toml"
                | "application/csv"
                | "application/javascript"
                | "application/x-sh"
                | "application/sql"
        )
}

fn anthropic_document_block(media_type: &str, data_or_url: &str, filename: Option<&str>) -> Value {
    if data_or_url.starts_with("http://") || data_or_url.starts_with("https://") {
        return json!({
            "type": "document",
            "source": { "type": "url", "url": data_or_url },
        });
    }
    let essence = media_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let payload = strip_data_url_base64(data_or_url);
    if essence == "application/pdf" {
        return json!({
            "type": "document",
            "source": { "type": "base64", "media_type": "application/pdf", "data": payload },
        });
    }
    if is_textual_media_type(&essence)
        && let Some(text) = decode_base64(payload).and_then(|bytes| String::from_utf8(bytes).ok())
        && !text.trim().is_empty()
    {
        return json!({
            "type": "document",
            "source": { "type": "text", "media_type": "text/plain", "data": text },
        });
    }
    let label = filename.unwrap_or(media_type);
    json!({
        "type": "text",
        "text": format!("[attached document: {label} ({} bytes)]", data_or_url.len()),
    })
}

fn build_anthropic_messages(req: &ProjectedRequest, supports_mid_convo_system: bool) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let mut notices = NoticeQueue {
        pending: Vec::new(),
        mid_convo_system: supports_mid_convo_system,
    };

    if let Some(text) = req
        .compaction_summary
        .as_deref()
        .and_then(render_compaction_summary)
    {
        push_anthropic_message(
            &mut out,
            "user",
            vec![json!({"type": "text", "text": text})],
        );
    }

    for msg in &req.layer3_messages {
        for block in &msg.blocks {
            match block {
                ProjectedBlock::Text { text } => {
                    if text.trim().is_empty() {
                        continue;
                    }
                    let wire = json!({ "type": "text", "text": text });
                    match msg.role {
                        ProjectedRole::SystemDelta => notices.push(text),
                        ProjectedRole::Assistant => {
                            notices.flush(&mut out);
                            push_anthropic_message(&mut out, "assistant", vec![wire]);
                        }
                        ProjectedRole::User | ProjectedRole::Tool => {
                            notices.before_user_content(&mut out);
                            push_anthropic_message(&mut out, "user", vec![wire]);
                        }
                    }
                }
                ProjectedBlock::Image {
                    media_type,
                    data_or_url,
                } => {
                    let wire_block = match prepare_image_block(
                        media_type,
                        data_or_url,
                        ANTHROPIC_MAX_IMAGE_BYTES,
                    ) {
                        PreparedImage::Ready {
                            is_url: true,
                            data_or_url,
                            ..
                        } => json!({
                            "type": "image",
                            "source": { "type": "url", "url": data_or_url },
                        }),
                        PreparedImage::Ready {
                            is_url: false,
                            media_type,
                            data_or_url,
                        } => json!({
                            "type": "image",
                            "source": {
                                "type": "base64",
                                "media_type": media_type,
                                "data": data_or_url,
                            },
                        }),
                        PreparedImage::OmittedPlaceholder(placeholder) => json!({
                            "type": "text",
                            "text": placeholder,
                        }),
                    };
                    let role = if msg.role == ProjectedRole::Assistant {
                        notices.flush(&mut out);
                        "assistant"
                    } else {
                        notices.before_user_content(&mut out);
                        "user"
                    };
                    push_anthropic_message(&mut out, role, vec![wire_block]);
                }
                ProjectedBlock::Document {
                    media_type,
                    data_or_url,
                    filename,
                } => {
                    let block =
                        anthropic_document_block(media_type, data_or_url, filename.as_deref());
                    let role = if msg.role == ProjectedRole::Assistant {
                        notices.flush(&mut out);
                        "assistant"
                    } else {
                        notices.before_user_content(&mut out);
                        "user"
                    };
                    push_anthropic_message(&mut out, role, vec![block]);
                }
                ProjectedBlock::Audio {
                    media_type,
                    data_or_url,
                } => {
                    let role = if msg.role == ProjectedRole::Assistant {
                        notices.flush(&mut out);
                        "assistant"
                    } else {
                        notices.before_user_content(&mut out);
                        "user"
                    };
                    push_anthropic_message(
                        &mut out,
                        role,
                        vec![json!({
                            "type": "text",
                            "text": format!(
                                "[attached audio: {media_type} ({} bytes) — unsupported by this provider]",
                                data_or_url.len()
                            ),
                        })],
                    );
                }
                ProjectedBlock::Thinking(rb) => {
                    if rb.provider_kind == "anthropic_thinking"
                        && let (Some(thinking), Some(sig)) = (&rb.text, &rb.signature)
                    {
                        notices.flush(&mut out);
                        push_anthropic_message(
                            &mut out,
                            "assistant",
                            vec![json!({
                                "type": "thinking",
                                "thinking": thinking,
                                "signature": sig,
                            })],
                        );
                    } else if rb.provider_kind == "anthropic_redacted"
                        && let Some(data) = &rb.encrypted_content
                    {
                        notices.flush(&mut out);
                        push_anthropic_message(
                            &mut out,
                            "assistant",
                            vec![json!({
                                "type": "redacted_thinking",
                                "data": data,
                            })],
                        );
                    }
                }
                ProjectedBlock::ToolUse {
                    call_id,
                    tool_name,
                    args,
                } => {
                    notices.flush(&mut out);
                    push_anthropic_message(
                        &mut out,
                        "assistant",
                        vec![json!({
                            "type": "tool_use",
                            "id": normalize_anthropic_tool_id(call_id),
                            "name": tool_name,
                            "input": args,
                        })],
                    );
                }
                ProjectedBlock::ToolResult {
                    call_id,
                    content,
                    is_error,
                    attachments,
                    ..
                } => {
                    let wire_content = if attachments.is_empty() {
                        Value::String(format_value_text(content))
                    } else {
                        let mut blocks = Vec::with_capacity(1 + attachments.len());
                        let text = format_value_text(content);
                        if !text.is_empty() {
                            blocks.push(json!({ "type": "text", "text": text }));
                        }
                        for part in attachments {
                            match part {
                                ContentPart::Text { text } if !text.is_empty() => {
                                    blocks.push(json!({ "type": "text", "text": text }));
                                }
                                ContentPart::Image {
                                    media_type,
                                    data_or_url,
                                } => match prepare_image_block(
                                    media_type,
                                    data_or_url,
                                    ANTHROPIC_MAX_IMAGE_BYTES,
                                ) {
                                    PreparedImage::Ready {
                                        is_url: true,
                                        data_or_url,
                                        ..
                                    } => blocks.push(json!({
                                        "type": "image",
                                        "source": { "type": "url", "url": data_or_url },
                                    })),
                                    PreparedImage::Ready {
                                        is_url: false,
                                        media_type,
                                        data_or_url,
                                    } => blocks.push(json!({
                                        "type": "image",
                                        "source": {
                                            "type": "base64",
                                            "media_type": media_type,
                                            "data": data_or_url,
                                        },
                                    })),
                                    PreparedImage::OmittedPlaceholder(placeholder) => {
                                        blocks.push(json!({ "type": "text", "text": placeholder }));
                                    }
                                },
                                ContentPart::Document {
                                    media_type,
                                    data_or_url,
                                    filename,
                                } => {
                                    blocks.push(anthropic_document_block(
                                        media_type,
                                        data_or_url,
                                        filename.as_deref(),
                                    ));
                                }
                                ContentPart::Audio {
                                    media_type,
                                    data_or_url,
                                } => {
                                    blocks.push(json!({
                                        "type": "text",
                                        "text": format!(
                                            "[attached audio: {media_type} ({} bytes) — unsupported by this provider]",
                                            data_or_url.len()
                                        ),
                                    }));
                                }
                                ContentPart::Text { .. } => {}
                            }
                        }
                        Value::Array(blocks)
                    };
                    let mut wire = json!({
                        "type": "tool_result",
                        "tool_use_id": normalize_anthropic_tool_id(call_id),
                        "content": wire_content,
                    });
                    if *is_error {
                        wire["is_error"] = Value::Bool(true);
                    }
                    push_anthropic_message(&mut out, "user", vec![wire]);
                }
                ProjectedBlock::Fragment(frag) => {
                    let text = render_fragment_text(frag);
                    if text.is_empty() {
                        continue;
                    }
                    match frag.role {
                        FragmentRole::System | FragmentRole::Developer
                            if is_system_notice(frag) =>
                        {
                            notices.push_wrapped(&text)
                        }
                        FragmentRole::System | FragmentRole::Developer => notices.push(&text),
                        FragmentRole::User => {
                            notices.before_user_content(&mut out);
                            push_anthropic_message(
                                &mut out,
                                "user",
                                vec![json!({ "type": "text", "text": text })],
                            );
                        }
                    }
                }
            }
        }
    }

    notices.flush(&mut out);
    out
}

#[derive(Default)]
struct ActiveToolBlock {
    call_id: String,
    name: String,
    args_buf: String,
}

#[derive(Default)]
struct ActiveThinkingBlock {
    text_buf: String,
    signature_buf: String,
}

struct AnthropicStreamHandler {
    uncached_input: u32,
    usage: TokenUsage,
    stop_reason: StopReason,
    saw_tool_calls: bool,
    active_tools: HashMap<usize, ActiveToolBlock>,
    active_thinking: HashMap<usize, ActiveThinkingBlock>,
    deferred_truncated_tools: Vec<(usize, ActiveToolBlock)>,
}

impl Default for AnthropicStreamHandler {
    fn default() -> Self {
        Self {
            uncached_input: 0,
            usage: TokenUsage::default(),
            stop_reason: StopReason::EndTurn,
            saw_tool_calls: false,
            active_tools: HashMap::new(),
            active_thinking: HashMap::new(),
            deferred_truncated_tools: Vec::new(),
        }
    }
}

impl AnthropicStreamHandler {
    fn recompute_total_input(&mut self) {
        self.usage.input_tokens = AnthropicUsageFields::streaming_total_input(
            self.uncached_input,
            self.usage.cached_read_tokens,
            self.usage.cache_write_tokens,
        );
    }

    fn merge_usage_object(&mut self, u: &Value) -> bool {
        let fields = AnthropicUsageFields::from_json(u);
        if !fields.has_any() {
            return false;
        }
        if let Some(v) = fields.input_tokens {
            self.uncached_input = v;
        }
        if let Some(v) = fields.cached_read_tokens {
            self.usage.cached_read_tokens = v;
        }
        if let Some(v) = fields.cache_write_tokens {
            self.usage.cache_write_tokens = v;
        }
        if let Some(v) = fields.cache_write_1h_tokens {
            self.usage.cache_write_1h_tokens = v;
        }
        if let Some(v) = fields.output_tokens {
            self.usage.output_tokens = v;
        }
        if let Some(v) = fields.reasoning_tokens {
            self.usage.reasoning_tokens = v;
        }
        self.recompute_total_input();
        true
    }
}

impl SseDialectHandler for AnthropicStreamHandler {
    fn current_usage(&self) -> TokenUsage {
        self.usage
    }

    fn handle_event(&mut self, ev: SseEvent, out: &mut Vec<ProviderEvent>) -> StreamControl {
        let Ok(json_val) = serde_json::from_str::<Value>(&ev.data) else {
            return StreamControl::Continue;
        };
        let ev_type = ev
            .event
            .as_deref()
            .or_else(|| json_val.get("type").and_then(Value::as_str))
            .unwrap_or("");

        match ev_type {
            "message_start" => {
                if let Some(u) = json_val.pointer("/message/usage")
                    && self.merge_usage_object(u)
                {
                    out.push(ProviderEvent::Usage(self.usage));
                }
            }
            "content_block_start" => {
                let index = json_val.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                if let Some(block) = json_val.get("content_block") {
                    match block.get("type").and_then(Value::as_str) {
                        Some("tool_use") => {
                            let call_id = block
                                .get("id")
                                .and_then(Value::as_str)
                                .filter(|id| !id.is_empty())
                                .map_or_else(new_tool_call_id, str::to_string);
                            let name = block
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("unknown")
                                .to_string();
                            self.saw_tool_calls = true;
                            self.active_tools.insert(
                                index,
                                ActiveToolBlock {
                                    call_id: call_id.clone(),
                                    name: name.clone(),
                                    args_buf: String::new(),
                                },
                            );
                            out.push(ProviderEvent::ToolCallStarted {
                                index,
                                call_id,
                                name,
                            });
                        }
                        Some("thinking") => {
                            let init_text = block
                                .get("thinking")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let init_sig = block
                                .get("signature")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            self.active_thinking.insert(
                                index,
                                ActiveThinkingBlock {
                                    text_buf: init_text,
                                    signature_buf: init_sig,
                                },
                            );
                        }
                        Some("redacted_thinking") => {
                            if let Some(data) = block.get("data").and_then(Value::as_str) {
                                out.push(ProviderEvent::ReasoningBlock(ReasoningBlock {
                                    provider_kind: "anthropic_redacted".into(),
                                    id: None,
                                    text: None,
                                    signature: None,
                                    encrypted_content: Some(data.to_string()),
                                }));
                            }
                        }
                        _ => {}
                    }
                }
            }
            "content_block_delta" => {
                let index = json_val.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                if let Some(delta) = json_val.get("delta") {
                    match delta.get("type").and_then(Value::as_str).unwrap_or("") {
                        "text_delta" => {
                            if let Some(text) = delta.get("text").and_then(Value::as_str)
                                && !text.is_empty()
                            {
                                out.push(ProviderEvent::TextDelta(text.to_string()));
                            }
                        }
                        "thinking_delta" => {
                            if let Some(thinking) = delta.get("thinking").and_then(Value::as_str)
                                && !thinking.is_empty()
                            {
                                if let Some(tb) = self.active_thinking.get_mut(&index) {
                                    tb.text_buf.push_str(thinking);
                                }
                                out.push(ProviderEvent::ReasoningDelta(thinking.to_string()));
                            }
                        }
                        "signature_delta" => {
                            if let Some(sig) = delta.get("signature").and_then(Value::as_str)
                                && let Some(tb) = self.active_thinking.get_mut(&index)
                            {
                                tb.signature_buf.push_str(sig);
                            }
                        }
                        "input_json_delta" => {
                            if let Some(partial) = delta.get("partial_json").and_then(Value::as_str)
                            {
                                if let Some(tb) = self.active_tools.get_mut(&index) {
                                    tb.args_buf.push_str(partial);
                                }
                                out.push(ProviderEvent::ToolCallArgsDelta {
                                    index,
                                    delta: partial.to_string(),
                                });
                            }
                        }
                        _ => {}
                    }
                }
            }
            "content_block_stop" => {
                let index = json_val.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                if let Some(th) = self.active_thinking.remove(&index)
                    && (!th.text_buf.is_empty() || !th.signature_buf.is_empty())
                {
                    out.push(ProviderEvent::ReasoningBlock(ReasoningBlock {
                        provider_kind: "anthropic_thinking".into(),
                        id: None,
                        text: Some(th.text_buf),
                        signature: if th.signature_buf.is_empty() {
                            None
                        } else {
                            Some(th.signature_buf)
                        },
                        encrypted_content: None,
                    }));
                }
                if let Some(tb) = self.active_tools.remove(&index) {
                    let parsed: Option<Value> = if tb.args_buf.trim().is_empty() {
                        Some(json!({}))
                    } else {
                        serde_json::from_str(&tb.args_buf).ok()
                    };
                    if let Some(args) = parsed {
                        out.push(ProviderEvent::ToolCallReady {
                            index,
                            call_id: tb.call_id,
                            name: tb.name,
                            args,
                        });
                    } else {
                        self.deferred_truncated_tools.push((index, tb));
                    }
                }
            }
            "message_delta" => {
                if let Some(sr) = json_val
                    .pointer("/delta/stop_reason")
                    .and_then(Value::as_str)
                {
                    self.stop_reason = match sr {
                        "end_turn" | "stop_sequence" | "pause_turn" => StopReason::EndTurn,
                        "tool_use" => StopReason::ToolUse,
                        "max_tokens" | "model_context_window_exceeded" => StopReason::Length,
                        "refusal" | "sensitive" => StopReason::ContentFilter,
                        _ => {
                            if self.saw_tool_calls {
                                StopReason::ToolUse
                            } else {
                                StopReason::EndTurn
                            }
                        }
                    };
                }
                if let Some(u) = json_val.get("usage")
                    && self.merge_usage_object(u)
                {
                    out.push(ProviderEvent::Usage(self.usage));
                }
                if json_val
                    .pointer("/delta/stop_reason")
                    .and_then(Value::as_str)
                    == Some("schema_enforcement_failed")
                {
                    out.push(ProviderEvent::Error(ProviderError::TransientNetwork {
                        detail: "the response did not match its schema (schema_enforcement_failed)"
                            .into(),
                    }));
                    return StreamControl::Finished {
                        completed_ok: false,
                    };
                }
            }
            "message_stop" => {
                for (index, tb) in self.deferred_truncated_tools.drain(..) {
                    out.push(ProviderEvent::ToolCallReady {
                        index,
                        call_id: tb.call_id,
                        name: tb.name,
                        args: truncated_tool_args(&tb.args_buf),
                    });
                }
                out.push(ProviderEvent::Completed {
                    stop_reason: self.stop_reason,
                    usage: self.usage,
                });
                return StreamControl::Finished { completed_ok: true };
            }
            "error" => {
                let err_type = json_val
                    .pointer("/error/type")
                    .and_then(Value::as_str)
                    .unwrap_or("api_error");
                let err_msg = json_val
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown Anthropic SSE error");
                out.push(ProviderEvent::Error(classify_stream_error(
                    err_type, err_msg,
                )));
                return StreamControl::Finished {
                    completed_ok: false,
                };
            }
            _ => {}
        }

        StreamControl::Continue
    }
}
