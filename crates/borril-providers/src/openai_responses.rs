use crate::catalog::{DEFAULT_OPENAI_BASE_URL, ModelCatalog, ModelInfo};
use crate::http_common::{
    HttpTransportConfig, MAX_AUDIO_BYTES, MAX_IMAGE_BYTES, OpenAiUsageFields, PreparedAudio,
    PreparedImage, RedactedBodyKeys, RedactedHeaders, RedactedSecret, SseDialectHandler,
    StreamControl, build_auth_header_value, build_sse_headers, classify_http_error,
    classify_stream_error, drive_sse_stream, endpoint_url, env_non_empty, format_value_text,
    images_for_model, new_tool_call_id, parse_tool_arguments, prepare_audio_block,
    prepare_image_block, prepare_strict_json_schema, prompt_cache_key_for_retention,
    provider_http_client, render_compaction_summary, render_fragment_text, render_layer1_system,
    render_layer2_epoch, required_env_non_empty, response_error_parts, send_post_json,
    send_post_json_checked,
};
use crate::sse::SseEvent;
use crate::{
    CacheMode, CacheRetention, ModelProvider, ProviderCapabilities, ProviderError, ProviderEvent,
    ProviderEventStream, ProviderRequestOverrides, ProviderSession, SessionConfig,
};
use async_trait::async_trait;
use borril_kernel::{
    ContentPart, FragmentRole, ProjectedBlock, ProjectedMessage, ProjectedRequest, ProjectedRole,
    ReasoningBlock, ReasoningEffort, StopReason, TokenUsage,
};
use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderMap, HeaderValue};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex as StdMutex};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub struct OpenAiResponsesConfig {
    pub id: String,
    pub base_url: String,
    pub api_key: String,
    pub stateful_continuation: bool,
    pub max_output_tokens: Option<u32>,
    pub extra_headers: Vec<(String, String)>,
    pub extra_body: Map<String, Value>,
    pub transport: HttpTransportConfig,
    pub strict_tools: Option<bool>,
}

impl fmt::Debug for OpenAiResponsesConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiResponsesConfig")
            .field("id", &self.id)
            .field("base_url", &self.base_url)
            .field("api_key", &RedactedSecret(&self.api_key))
            .field("stateful_continuation", &self.stateful_continuation)
            .field("max_output_tokens", &self.max_output_tokens)
            .field("extra_headers", &RedactedHeaders(&self.extra_headers))
            .field("extra_body_keys", &RedactedBodyKeys(&self.extra_body))
            .field("transport", &self.transport)
            .field("strict_tools", &self.strict_tools)
            .finish()
    }
}

impl OpenAiResponsesConfig {
    pub fn new(api_key: impl Into<String>) -> Self {
        let base_url = ModelCatalog::builtin_shared()
            .provider("openai")
            .map(|p| p.base_url)
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| DEFAULT_OPENAI_BASE_URL.into());
        Self {
            id: "openai".into(),
            base_url,
            api_key: api_key.into(),
            stateful_continuation: true,
            max_output_tokens: None,
            extra_headers: Vec::new(),
            extra_body: Map::new(),
            transport: HttpTransportConfig::default(),
            strict_tools: None,
        }
    }

    pub fn from_env() -> Result<Self, ProviderError> {
        let key = required_env_non_empty("OPENAI_API_KEY")?;
        let mut cfg = Self::new(key);
        if let Some(url) = env_non_empty("OPENAI_BASE_URL") {
            cfg.base_url = url;
        }
        Ok(cfg)
    }
}

pub struct OpenAiResponsesProvider {
    config: OpenAiResponsesConfig,
    client: reqwest::Client,
    catalog: ModelCatalog,
}

impl OpenAiResponsesProvider {
    pub fn new(config: OpenAiResponsesConfig) -> Self {
        Self::with_catalog(config, ModelCatalog::builtin_shared())
    }

    pub fn with_catalog(config: OpenAiResponsesConfig, catalog: ModelCatalog) -> Self {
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
        Ok(Self::new(OpenAiResponsesConfig::from_env()?))
    }

    pub fn catalog(&self) -> &ModelCatalog {
        &self.catalog
    }
}

#[async_trait]
impl ModelProvider for OpenAiResponsesProvider {
    fn id(&self) -> &str {
        &self.config.id
    }

    fn capabilities(&self, model: &str) -> ProviderCapabilities {
        let info = self.catalog.resolve_model(Some(&self.config.id), model);
        let (default_cache_ttl_secs, idle_compaction_ttl_secs) =
            self.catalog.cache_ttls(&self.config.id);
        let max_output = self
            .config
            .max_output_tokens
            .map(|c| c.min(info.max_output_tokens))
            .unwrap_or(info.max_output_tokens);
        ProviderCapabilities {
            supports_ws_continuation: self.config.stateful_continuation,
            cache_mode: CacheMode::ImplicitPrefix,
            default_cache_ttl_secs,
            idle_compaction_ttl_secs,
            max_cache_breakpoints: 0,
            supports_mid_convo_system_deltas: info.capabilities.mid_convo_system,
            supports_incremental_tools: true,
            max_context_tokens: info.input_window(),
            max_output_tokens: max_output,
        }
    }

    async fn web_search(
        &self,
        request: crate::NativeSearchRequest,
        cancel: CancellationToken,
    ) -> Result<crate::NativeSearchResponse, ProviderError> {
        let session = OpenAiResponsesSession {
            config: self.config.clone(),
            client: self.client.clone(),
            catalog: self.catalog.clone(),
            session_cfg: SessionConfig {
                model: request.model.clone(),
                prompt_cache_key: None,
                cache_retention: CacheRetention::None,
            },
            continuation: Arc::new(StdMutex::new(ContinuationState::default())),
        };
        let mut headers = session.build_headers(&ProviderRequestOverrides::default())?;
        headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
        let url = endpoint_url(&self.config.base_url, "/responses");
        let body = crate::search::openai_body(&request);
        let timeout = self.config.transport.response_header_timeout;
        let reply =
            crate::search::post_json(&self.client, &url, &headers, &body, &cancel, timeout).await?;
        Ok(crate::search::parse_openai(&reply))
    }

    async fn open_session(
        &self,
        cfg: SessionConfig,
    ) -> Result<Box<dyn ProviderSession>, ProviderError> {
        Ok(Box::new(OpenAiResponsesSession {
            config: self.config.clone(),
            client: self.client.clone(),
            catalog: self.catalog.clone(),
            session_cfg: cfg,
            continuation: Arc::new(StdMutex::new(ContinuationState::default())),
        }))
    }
}

#[derive(Default, Debug)]
struct ContinuationState {
    previous_response_id: Option<String>,
    last_sent_seq: u64,
    chained_output: ResponsesChainedOutput,
    function_call_ids: HashMap<String, (String, String)>,
}

/// The assistant output of the response a request chains to with `previous_response_id`.
///
/// Only a newer assistant message with this text and these tool call IDs is left out of an
/// incremental request; when history holds a different reply, the request is sent in full.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResponsesChainedOutput {
    /// The text and refusal text the response streamed.
    pub text: String,
    /// The call IDs of the function calls the response made, in order.
    pub call_ids: Vec<String>,
}

impl ResponsesChainedOutput {
    fn matches(&self, msg: &ProjectedMessage) -> bool {
        let mut text = String::new();
        let mut call_ids: Vec<&str> = Vec::new();
        for block in &msg.blocks {
            match block {
                ProjectedBlock::Text { text: t } => text.push_str(t),
                ProjectedBlock::ToolUse { call_id, .. } => call_ids.push(call_id),
                _ => {}
            }
        }
        text.trim() == self.text.trim()
            && call_ids.len() == self.call_ids.len()
            && call_ids
                .iter()
                .zip(&self.call_ids)
                .all(|(a, b)| *a == b.as_str())
    }
}

struct OpenAiResponsesSession {
    config: OpenAiResponsesConfig,
    client: reqwest::Client,
    catalog: ModelCatalog,
    session_cfg: SessionConfig,
    continuation: Arc<StdMutex<ContinuationState>>,
}

impl OpenAiResponsesSession {
    fn build_headers(
        &self,
        overrides: &ProviderRequestOverrides,
    ) -> Result<HeaderMap, ProviderError> {
        let mut provider_headers = Vec::new();
        if let Some(v) = build_auth_header_value(&self.config.api_key, "Bearer ")? {
            provider_headers.push((AUTHORIZATION, v));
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
        prev_id: Option<&str>,
        last_seq: u64,
        chained_output: &ResponsesChainedOutput,
        fc_ids: &HashMap<String, (String, String)>,
    ) -> Value {
        let model_info = self
            .catalog
            .resolve_model(Some(&self.config.id), &self.session_cfg.model);
        let mut body = build_openai_responses_request_body_with_model(
            &self.config,
            &self.session_cfg,
            request,
            &model_info,
            prev_id,
            last_seq,
            Some(chained_output),
            overrides.reasoning_effort,
            Some(fc_ids),
        );
        if let Some(cap) = overrides.max_output_tokens {
            let capped = body
                .get("max_output_tokens")
                .and_then(Value::as_u64)
                .map_or(u64::from(cap), |current| current.min(u64::from(cap)));
            body["max_output_tokens"] = json!(capped);
        }
        if let Some(map) = body.as_object_mut() {
            for (k, v) in &overrides.extra_body {
                map.insert(k.clone(), v.clone());
            }
        }
        body
    }
}

fn is_stale_previous_response_error(status: reqwest::StatusCode, err_body: &str) -> bool {
    if !matches!(status.as_u16(), 400 | 404) {
        return false;
    }
    let lower = err_body.to_ascii_lowercase();
    lower.contains("previous_response_not_found")
        || lower.contains("previous_response_id")
        || (lower.contains("previous response")
            && (lower.contains("not found")
                || lower.contains("expired")
                || lower.contains("invalid")))
}

#[async_trait]
impl ProviderSession for OpenAiResponsesSession {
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
        let (prev_id, last_seq, chained_output, fc_ids) = {
            let guard = self.continuation.lock().unwrap_or_else(|e| e.into_inner());
            if self.config.stateful_continuation {
                (
                    guard.previous_response_id.clone(),
                    guard.last_sent_seq,
                    guard.chained_output.clone(),
                    guard.function_call_ids.clone(),
                )
            } else {
                (
                    None,
                    0,
                    ResponsesChainedOutput::default(),
                    guard.function_call_ids.clone(),
                )
            }
        };

        let max_seq_in_req = request
            .layer3_messages
            .iter()
            .map(|m| m.seq)
            .max()
            .unwrap_or(0);

        let url = endpoint_url(&self.config.base_url, "/responses");
        let body = self.build_body(
            &request,
            &overrides,
            prev_id.as_deref(),
            last_seq,
            &chained_output,
            &fc_ids,
        );
        let used_previous_id = body.get("previous_response_id").is_some();

        let response_timeout = Some(self.config.transport.response_header_timeout);
        let mut resp = send_post_json(
            &self.client,
            &url,
            &headers,
            &body,
            &cancel,
            response_timeout,
        )
        .await?;

        if !resp.status().is_success() {
            let (status, resp_headers, err_body) = response_error_parts(resp, &cancel).await?;

            if let Ok(mut g) = self.continuation.lock() {
                g.previous_response_id = None;
                g.last_sent_seq = 0;
                g.chained_output = ResponsesChainedOutput::default();
            }

            if used_previous_id && is_stale_previous_response_error(status, &err_body) {
                let full_body = self.build_body(
                    &request,
                    &overrides,
                    None,
                    0,
                    &ResponsesChainedOutput::default(),
                    &fc_ids,
                );
                resp = send_post_json_checked(
                    &self.client,
                    &url,
                    &headers,
                    &full_body,
                    &cancel,
                    response_timeout,
                )
                .await?;
            } else {
                return Err(classify_http_error(status, &resp_headers, &err_body));
            }
        }

        let handler = ResponsesStreamHandler::new(
            self.session_cfg.model.clone(),
            self.config.stateful_continuation,
            max_seq_in_req,
            self.continuation.clone(),
        );
        Ok(drive_sse_stream(
            resp,
            cancel,
            self.config.transport.idle_stream_timeout,
            handler,
        ))
    }

    async fn reset_continuation(&mut self, _reason: &str) {
        if let Ok(mut g) = self.continuation.lock() {
            g.previous_response_id = None;
            g.last_sent_seq = 0;
            g.chained_output = ResponsesChainedOutput::default();
        }
    }
}

pub fn build_openai_responses_request_body(
    config: &OpenAiResponsesConfig,
    session_cfg: &SessionConfig,
    req: &ProjectedRequest,
    previous_response_id: Option<&str>,
    last_sent_seq: u64,
) -> Value {
    let model_info =
        ModelCatalog::builtin_shared().resolve_model(Some(&config.id), &session_cfg.model);
    build_openai_responses_request_body_with_model(
        config,
        session_cfg,
        req,
        &model_info,
        previous_response_id,
        last_sent_seq,
        None,
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_openai_responses_request_body_with_model(
    config: &OpenAiResponsesConfig,
    session_cfg: &SessionConfig,
    req: &ProjectedRequest,
    model_info: &ModelInfo,
    previous_response_id: Option<&str>,
    last_sent_seq: u64,
    chained_output: Option<&ResponsesChainedOutput>,
    reasoning_effort_override: Option<ReasoningEffort>,
    function_call_ids: Option<&HashMap<String, (String, String)>>,
) -> Value {
    let caps = &model_info.capabilities;
    let readable = images_for_model(req, model_info);
    let req: &ProjectedRequest = &readable;

    let mut instructions = render_layer1_system(req);
    if let Some(layer2) = render_layer2_epoch(req) {
        instructions.push_str("\n\n");
        instructions.push_str(&layer2);
    }

    let first_new_assistant = req
        .layer3_messages
        .iter()
        .position(|m| m.seq > last_sent_seq && m.role == ProjectedRole::Assistant);
    let chain_matches_history = match chained_output {
        None => true,
        Some(output) => {
            first_new_assistant.is_some_and(|i| output.matches(&req.layer3_messages[i]))
        }
    };
    let use_incremental = previous_response_id.is_some()
        && chain_matches_history
        && req.layer3_messages.iter().any(|m| m.seq > last_sent_seq);

    let mut input_items: Vec<Value> = Vec::new();

    if !use_incremental
        && let Some(summary) = req
            .compaction_summary
            .as_deref()
            .and_then(render_compaction_summary)
    {
        input_items.push(json!({
            "type": "message",
            "role": "user",
            "content": summary,
        }));
    }

    for (i, msg) in req.layer3_messages.iter().enumerate() {
        if use_incremental && msg.seq <= last_sent_seq {
            continue;
        }
        if use_incremental
            && msg.role == ProjectedRole::Assistant
            && (chained_output.is_none() || first_new_assistant == Some(i))
        {
            continue;
        }
        convert_responses_items(msg, &session_cfg.model, function_call_ids, &mut input_items);
    }

    let mut body = Map::new();
    body.insert("model".into(), json!(session_cfg.model));
    body.insert("stream".into(), json!(true));
    body.insert("store".into(), json!(config.stateful_continuation));
    body.insert("instructions".into(), json!(instructions));
    body.insert("input".into(), Value::Array(input_items));

    if caps.reasoning {
        body.insert("include".into(), json!(["reasoning.encrypted_content"]));
    }

    if use_incremental && let Some(prev) = previous_response_id {
        body.insert("previous_response_id".into(), json!(prev));
    }

    if let Some(max_out) = config.max_output_tokens {
        body.insert("max_output_tokens".into(), json!(max_out));
    }

    let effective_effort = reasoning_effort_override.or(req.reasoning_effort);
    if let Some(effort) = effective_effort
        && caps.reasoning
    {
        let effort_str = responses_reasoning_effort(effort, &caps.reasoning_efforts);
        if effort_str == "none" {
            body.insert("reasoning".into(), json!({ "effort": "none" }));
        } else {
            body.insert(
                "reasoning".into(),
                json!({ "effort": effort_str, "summary": "auto" }),
            );
        }
    }

    let allow_strict_tools = config.strict_tools.unwrap_or(caps.strict_tools);
    if !req.layer1_direct_tools.is_empty() {
        let tools: Vec<Value> = req
            .layer1_direct_tools
            .iter()
            .map(|t| {
                if allow_strict_tools
                    && let Some(strict_schema) = prepare_strict_json_schema(&t.params_schema)
                {
                    json!({
                        "type": "function",
                        "name": t.name,
                        "description": t.description,
                        "parameters": strict_schema,
                        "strict": true,
                    })
                } else {
                    json!({
                        "type": "function",
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.params_schema,
                        "strict": false,
                    })
                }
            })
            .collect();
        body.insert("tools".into(), Value::Array(tools));
    }

    if let Some(schema) = req
        .layer1_output_schema
        .as_ref()
        .filter(|_| model_info.accepts_output_schema())
        .and_then(prepare_strict_json_schema)
    {
        body.insert(
            "text".into(),
            json!({
                "format": {
                    "type": "json_schema",
                    "name": "borril_output",
                    "strict": true,
                    "schema": schema,
                }
            }),
        );
    }

    if let Some(key) = prompt_cache_key_for_retention(session_cfg) {
        body.insert("prompt_cache_key".into(), json!(key));
    }
    if matches!(session_cfg.cache_retention, CacheRetention::Extended) {
        body.insert("prompt_cache_retention".into(), json!("24h"));
    }

    for (k, v) in &config.extra_body {
        body.insert(k.clone(), v.clone());
    }

    Value::Object(body)
}

fn responses_input_file(media_type: &str, data_or_url: &str, filename: Option<&str>) -> Value {
    let trimmed = data_or_url.trim();
    let mut obj = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        json!({ "type": "input_file", "file_url": trimmed })
    } else if data_or_url.starts_with("data:") {
        json!({ "type": "input_file", "file_data": data_or_url })
    } else {
        json!({
            "type": "input_file",
            "file_data": format!("data:{media_type};base64,{data_or_url}"),
        })
    };
    if let Some(fname) = filename {
        obj["filename"] = json!(fname);
    }
    obj
}

fn responses_reasoning_effort(effort: ReasoningEffort, supported: &[String]) -> &'static str {
    if let Some(listed) = crate::http_common::nearest_listed_reasoning_effort(effort, supported) {
        return listed;
    }
    match effort {
        ReasoningEffort::None => crate::http_common::lowest_reasoning_effort(supported),
        ReasoningEffort::Low => "low",
        ReasoningEffort::Medium | ReasoningEffort::Adaptive => "medium",
        ReasoningEffort::High => "high",
        ReasoningEffort::Max => "xhigh",
    }
}

fn encode_reasoning_envelope(model: &str, raw_item: &Value) -> String {
    json!({
        "borril_responses_v1": {
            "model": model,
            "item": raw_item,
        }
    })
    .to_string()
}

fn decode_reasoning_envelope(sig: &str) -> Option<(String, Value)> {
    let val: Value = serde_json::from_str(sig).ok()?;
    let env = val.get("borril_responses_v1")?.as_object()?;
    let model = env.get("model")?.as_str()?.to_string();
    let item = env.get("item")?.clone();
    Some((model, item))
}

fn responses_fragment_role(role: FragmentRole) -> &'static str {
    match role {
        FragmentRole::System | FragmentRole::Developer => "developer",
        FragmentRole::User => "user",
    }
}

fn flush_user_parts(parts: &mut Vec<Value>, out: &mut Vec<Value>) {
    if parts.is_empty() {
        return;
    }
    let taken = std::mem::take(parts);
    out.push(json!({
        "type": "message",
        "role": "user",
        "content": taken,
    }));
}

fn render_responses_tool_output(content: &Value, attachments: &[ContentPart]) -> Value {
    let text = format_value_text(content);
    if attachments.is_empty() {
        return Value::String(text);
    }
    let mut parts = Vec::with_capacity(1 + attachments.len());
    if !text.is_empty() {
        parts.push(json!({ "type": "input_text", "text": text }));
    }
    for part in attachments {
        match part {
            ContentPart::Text { text } if !text.is_empty() => {
                parts.push(json!({ "type": "input_text", "text": text }));
            }
            ContentPart::Image {
                media_type,
                data_or_url,
            } => match prepare_image_block(media_type, data_or_url, MAX_IMAGE_BYTES) {
                PreparedImage::Ready {
                    is_url: true,
                    data_or_url,
                    ..
                } => {
                    parts.push(json!({ "type": "input_image", "image_url": data_or_url }));
                }
                PreparedImage::Ready {
                    is_url: false,
                    media_type,
                    data_or_url,
                } => {
                    parts.push(json!({
                        "type": "input_image",
                        "image_url": format!("data:{media_type};base64,{data_or_url}"),
                    }));
                }
                PreparedImage::OmittedPlaceholder(placeholder) => {
                    parts.push(json!({ "type": "input_text", "text": placeholder }));
                }
            },
            ContentPart::Document {
                media_type,
                data_or_url,
                filename,
            } => {
                parts.push(responses_input_file(
                    media_type,
                    data_or_url,
                    filename.as_deref(),
                ));
            }
            ContentPart::Audio {
                media_type,
                data_or_url,
            } => match prepare_audio_block(media_type, data_or_url, MAX_AUDIO_BYTES) {
                PreparedAudio::Ready { format, data } => {
                    parts.push(json!({
                        "type": "input_audio",
                        "input_audio": { "data": data, "format": format },
                    }));
                }
                PreparedAudio::OmittedPlaceholder(placeholder) => {
                    parts.push(json!({ "type": "input_text", "text": placeholder }));
                }
            },
            ContentPart::Text { .. } => {}
        }
    }
    Value::Array(parts)
}

fn convert_responses_items(
    msg: &ProjectedMessage,
    current_model: &str,
    function_call_ids: Option<&HashMap<String, (String, String)>>,
    out: &mut Vec<Value>,
) {
    match msg.role {
        ProjectedRole::User => {
            if let [ProjectedBlock::Text { text }] = msg.blocks.as_slice() {
                if !text.is_empty() {
                    out.push(json!({
                        "type": "message",
                        "role": "user",
                        "content": text,
                    }));
                }
                return;
            }
            let mut parts: Vec<Value> = Vec::new();
            for block in &msg.blocks {
                match block {
                    ProjectedBlock::Text { text } => {
                        if !text.is_empty() {
                            parts.push(json!({ "type": "input_text", "text": text }));
                        }
                    }
                    ProjectedBlock::Image {
                        media_type,
                        data_or_url,
                    } => match prepare_image_block(media_type, data_or_url, MAX_IMAGE_BYTES) {
                        PreparedImage::Ready {
                            is_url: true,
                            data_or_url,
                            ..
                        } => {
                            parts.push(json!({ "type": "input_image", "image_url": data_or_url }));
                        }
                        PreparedImage::Ready {
                            is_url: false,
                            media_type,
                            data_or_url,
                        } => {
                            parts.push(json!({
                                "type": "input_image",
                                "image_url": format!("data:{media_type};base64,{data_or_url}"),
                            }));
                        }
                        PreparedImage::OmittedPlaceholder(placeholder) => {
                            parts.push(json!({ "type": "input_text", "text": placeholder }));
                        }
                    },
                    ProjectedBlock::Document {
                        media_type,
                        data_or_url,
                        filename,
                    } => {
                        parts.push(responses_input_file(
                            media_type,
                            data_or_url,
                            filename.as_deref(),
                        ));
                    }
                    ProjectedBlock::Audio {
                        media_type,
                        data_or_url,
                    } => match prepare_audio_block(media_type, data_or_url, MAX_AUDIO_BYTES) {
                        PreparedAudio::Ready { format, data } => {
                            parts.push(json!({
                                "type": "input_audio",
                                "input_audio": { "data": data, "format": format },
                            }));
                        }
                        PreparedAudio::OmittedPlaceholder(placeholder) => {
                            parts.push(json!({ "type": "input_text", "text": placeholder }));
                        }
                    },
                    ProjectedBlock::Fragment(frag) => {
                        let text = render_fragment_text(frag);
                        if !text.is_empty() {
                            flush_user_parts(&mut parts, out);
                            out.push(json!({
                                "type": "message",
                                "role": responses_fragment_role(frag.role),
                                "content": text,
                            }));
                        }
                    }
                    ProjectedBlock::ToolResult {
                        call_id,
                        content,
                        attachments,
                        ..
                    } => {
                        flush_user_parts(&mut parts, out);
                        out.push(json!({
                            "type": "function_call_output",
                            "call_id": call_id,
                            "output": render_responses_tool_output(content, attachments),
                        }));
                    }
                    ProjectedBlock::Thinking(_) | ProjectedBlock::ToolUse { .. } => {}
                }
            }
            flush_user_parts(&mut parts, out);
        }
        ProjectedRole::SystemDelta => {
            for block in &msg.blocks {
                match block {
                    ProjectedBlock::Fragment(frag) => {
                        let text = render_fragment_text(frag);
                        if !text.is_empty() {
                            out.push(json!({
                                "type": "message",
                                "role": responses_fragment_role(frag.role),
                                "content": text,
                            }));
                        }
                    }
                    ProjectedBlock::Text { text } if !text.is_empty() => {
                        out.push(json!({
                            "type": "message",
                            "role": "developer",
                            "content": text,
                        }));
                    }
                    _ => {}
                }
            }
        }
        ProjectedRole::Tool => {
            for block in &msg.blocks {
                match block {
                    ProjectedBlock::ToolResult {
                        call_id,
                        content,
                        attachments,
                        ..
                    } => {
                        out.push(json!({
                            "type": "function_call_output",
                            "call_id": call_id,
                            "output": render_responses_tool_output(content, attachments),
                        }));
                    }
                    ProjectedBlock::Fragment(frag) => {
                        let text = render_fragment_text(frag);
                        if !text.is_empty() {
                            out.push(json!({
                                "type": "message",
                                "role": responses_fragment_role(frag.role),
                                "content": text,
                            }));
                        }
                    }
                    _ => {}
                }
            }
        }
        ProjectedRole::Assistant => {
            let mut text_block_idx = 0usize;
            for block in &msg.blocks {
                match block {
                    ProjectedBlock::Thinking(b) => {
                        if b.provider_kind != "openai_reasoning" {
                            continue;
                        }
                        if let Some(sig) = &b.signature
                            && let Some((origin_model, raw_item)) = decode_reasoning_envelope(sig)
                        {
                            if origin_model == current_model {
                                out.push(raw_item);
                            }
                            continue;
                        }
                        if let Some(enc) = &b.encrypted_content {
                            let mut item = json!({
                                "type": "reasoning",
                                "encrypted_content": enc,
                                "summary": b.text.as_ref().map(|t| vec![json!({ "type": "summary_text", "text": t })]).unwrap_or_default(),
                            });
                            if let Some(id) = &b.id {
                                item["id"] = json!(id);
                            }
                            out.push(item);
                        }
                    }
                    ProjectedBlock::Text { text } => {
                        if !text.is_empty() {
                            let msg_id = if text_block_idx == 0 {
                                format!("msg_borril_{}", msg.seq)
                            } else {
                                format!("msg_borril_{}_{}", msg.seq, text_block_idx)
                            };
                            text_block_idx += 1;
                            out.push(json!({
                                "type": "message",
                                "id": msg_id,
                                "role": "assistant",
                                "status": "completed",
                                "content": [{ "type": "output_text", "text": text, "annotations": [] }],
                            }));
                        }
                    }
                    ProjectedBlock::ToolUse {
                        call_id,
                        tool_name,
                        args,
                    } => {
                        let args_str = serde_json::to_string(args).unwrap_or_else(|_| "{}".into());
                        let (wire_call_id, embedded_item_id) = match call_id.split_once('|') {
                            Some((cid, fid)) => (cid, Some(fid.to_string())),
                            None => (call_id.as_str(), None),
                        };
                        let tracked_item_id = embedded_item_id.or_else(|| {
                            function_call_ids.and_then(|map| {
                                map.get(wire_call_id).and_then(|(fid, origin_model)| {
                                    if origin_model == current_model && fid.starts_with("fc_") {
                                        Some(fid.clone())
                                    } else {
                                        None
                                    }
                                })
                            })
                        });
                        let mut fc = json!({
                            "type": "function_call",
                            "call_id": wire_call_id,
                            "name": tool_name,
                            "arguments": args_str,
                            "status": "completed",
                        });
                        if let Some(fid) = tracked_item_id
                            && fid.starts_with("fc_")
                        {
                            fc["id"] = json!(fid);
                        }
                        out.push(fc);
                    }
                    ProjectedBlock::Fragment(frag) => {
                        let text = render_fragment_text(frag);
                        if !text.is_empty() {
                            out.push(json!({
                                "type": "message",
                                "role": responses_fragment_role(frag.role),
                                "content": text,
                            }));
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

struct ResponsesStreamHandler {
    model: String,
    stateful: bool,
    max_seq_in_req: u64,
    continuation: Arc<StdMutex<ContinuationState>>,
    response_id: Option<String>,
    usage: TokenUsage,
    stop_reason: StopReason,
    saw_tool_calls: bool,
    saw_refusal: bool,
    output: ResponsesChainedOutput,
    active_calls: HashMap<String, (usize, String, String, String, bool)>,
    next_tool_index: usize,
}

impl ResponsesStreamHandler {
    fn new(
        model: String,
        stateful: bool,
        max_seq_in_req: u64,
        continuation: Arc<StdMutex<ContinuationState>>,
    ) -> Self {
        Self {
            model,
            stateful,
            max_seq_in_req,
            continuation,
            response_id: None,
            usage: TokenUsage::default(),
            stop_reason: StopReason::EndTurn,
            saw_tool_calls: false,
            saw_refusal: false,
            output: ResponsesChainedOutput::default(),
            active_calls: HashMap::new(),
            next_tool_index: 0,
        }
    }

    fn record_fc_id(&self, call_id: &str, item_id: &str) {
        if item_id.starts_with("fc_")
            && !call_id.is_empty()
            && let Ok(mut g) = self.continuation.lock()
        {
            g.function_call_ids.insert(
                call_id.to_string(),
                (item_id.to_string(), self.model.clone()),
            );
        }
    }
}

impl SseDialectHandler for ResponsesStreamHandler {
    fn current_usage(&self) -> TokenUsage {
        self.usage
    }

    fn on_terminal(&mut self, completed_ok: bool) {
        if self.stateful
            && completed_ok
            && let Some(resp_id) = self.response_id.take()
            && let Ok(mut g) = self.continuation.lock()
        {
            g.previous_response_id = Some(resp_id);
            g.last_sent_seq = self.max_seq_in_req;
            g.chained_output = std::mem::take(&mut self.output);
        }
    }

    fn handle_event(&mut self, ev: SseEvent, out: &mut Vec<ProviderEvent>) -> StreamControl {
        let trimmed = ev.data.trim();
        if trimmed.is_empty() || trimmed == "[DONE]" {
            return StreamControl::Continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            return StreamControl::Continue;
        };
        let ev_type = val
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or(ev.event.as_deref().unwrap_or(""));

        match ev_type {
            "response.created" => {
                if let Some(id) = val.pointer("/response/id").and_then(Value::as_str) {
                    self.response_id = Some(id.to_string());
                }
            }
            "response.output_text.delta" => {
                if let Some(delta) = val.get("delta").and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    self.output.text.push_str(delta);
                    out.push(ProviderEvent::TextDelta(delta.to_string()));
                }
            }
            "response.refusal.delta" => {
                self.saw_refusal = true;
                if let Some(delta) = val.get("delta").and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    self.output.text.push_str(delta);
                    out.push(ProviderEvent::TextDelta(delta.to_string()));
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(delta) = val.get("delta").and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    out.push(ProviderEvent::ReasoningDelta(delta.to_string()));
                }
            }
            "response.output_item.added" => {
                if let Some(item) = val.get("item")
                    && item.get("type").and_then(Value::as_str) == Some("function_call")
                {
                    let item_id = item
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let call_id = item
                        .get("call_id")
                        .and_then(Value::as_str)
                        .or(Some(item_id.as_str()))
                        .filter(|id| !id.is_empty())
                        .map_or_else(new_tool_call_id, str::to_string);
                    let name = item
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    self.record_fc_id(&call_id, &item_id);
                    let idx = self.next_tool_index;
                    self.next_tool_index += 1;
                    self.saw_tool_calls = true;
                    self.active_calls.insert(
                        item_id,
                        (idx, call_id.clone(), name.clone(), String::new(), false),
                    );
                    out.push(ProviderEvent::ToolCallStarted {
                        index: idx,
                        call_id,
                        name,
                    });
                }
            }
            "response.function_call_arguments.delta" => {
                let item_id = val.get("item_id").and_then(Value::as_str).unwrap_or("");
                if let Some(delta) = val.get("delta").and_then(Value::as_str)
                    && let Some((idx, _, _, buf, _)) = self.active_calls.get_mut(item_id)
                {
                    buf.push_str(delta);
                    out.push(ProviderEvent::ToolCallArgsDelta {
                        index: *idx,
                        delta: delta.to_string(),
                    });
                }
            }
            "response.output_item.done" => {
                if let Some(item) = val.get("item") {
                    match item.get("type").and_then(Value::as_str) {
                        Some("function_call") => {
                            let item_id = item.get("id").and_then(Value::as_str).unwrap_or("");
                            let (idx, call_id, name, args_str) =
                                if let Some(entry) = self.active_calls.get_mut(item_id) {
                                    if entry.4 {
                                        return StreamControl::Continue;
                                    }
                                    entry.4 = true;
                                    let raw = item
                                        .get("arguments")
                                        .and_then(Value::as_str)
                                        .filter(|s| !s.is_empty())
                                        .unwrap_or(&entry.3)
                                        .to_string();
                                    (entry.0, entry.1.clone(), entry.2.clone(), raw)
                                } else {
                                    let idx = self.next_tool_index;
                                    self.next_tool_index += 1;
                                    self.saw_tool_calls = true;
                                    let call_id = item
                                        .get("call_id")
                                        .and_then(Value::as_str)
                                        .or(Some(item_id))
                                        .filter(|id| !id.is_empty())
                                        .map_or_else(new_tool_call_id, str::to_string);
                                    let name = item
                                        .get("name")
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .to_string();
                                    let raw = item
                                        .get("arguments")
                                        .and_then(Value::as_str)
                                        .unwrap_or("{}")
                                        .to_string();
                                    (idx, call_id, name, raw)
                                };
                            self.record_fc_id(&call_id, item_id);
                            self.output.call_ids.push(call_id.clone());
                            let args = parse_tool_arguments(&args_str);
                            out.push(ProviderEvent::ToolCallReady {
                                index: idx,
                                call_id,
                                name,
                                args,
                            });
                        }
                        Some("reasoning") => {
                            let id = item.get("id").and_then(Value::as_str).map(String::from);
                            let encrypted = item
                                .get("encrypted_content")
                                .and_then(Value::as_str)
                                .map(String::from);
                            let summary_text = item
                                .get("summary")
                                .and_then(Value::as_array)
                                .map(|arr| {
                                    arr.iter()
                                        .filter_map(|s| s.get("text").and_then(Value::as_str))
                                        .collect::<Vec<_>>()
                                        .join("\n")
                                })
                                .filter(|s| !s.is_empty());
                            if encrypted.is_some() || summary_text.is_some() {
                                let sig = encode_reasoning_envelope(&self.model, item);
                                out.push(ProviderEvent::ReasoningBlock(ReasoningBlock {
                                    provider_kind: "openai_reasoning".into(),
                                    id,
                                    text: summary_text,
                                    signature: Some(sig),
                                    encrypted_content: encrypted,
                                }));
                            }
                        }
                        Some("message") => {
                            if let Some(parts) = item.get("content").and_then(Value::as_array) {
                                for part in parts {
                                    if part.get("type").and_then(Value::as_str) == Some("refusal") {
                                        self.saw_refusal = true;
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            "response.completed" | "response.incomplete" => {
                if let Some(resp) = val.get("response") {
                    if let Some(id) = resp.get("id").and_then(Value::as_str) {
                        self.response_id = Some(id.to_string());
                    }
                    if let Some(usage) = resp.get("usage") {
                        self.usage = parse_responses_usage(usage);
                        out.push(ProviderEvent::Usage(self.usage));
                    }
                    let incomplete_reason = resp
                        .pointer("/incomplete_details/reason")
                        .and_then(Value::as_str);
                    self.stop_reason = if ev_type == "response.incomplete" {
                        match incomplete_reason {
                            Some("max_output_tokens") => StopReason::Length,
                            Some("content_filter") => StopReason::ContentFilter,
                            _ => StopReason::Length,
                        }
                    } else if self.saw_tool_calls {
                        StopReason::ToolUse
                    } else if self.saw_refusal {
                        StopReason::ContentFilter
                    } else {
                        StopReason::EndTurn
                    };
                }
                let completed_ok = ev_type == "response.completed";
                out.push(ProviderEvent::Completed {
                    stop_reason: self.stop_reason,
                    usage: self.usage,
                });
                return StreamControl::Finished { completed_ok };
            }
            "response.failed" | "error" => {
                let msg = val
                    .pointer("/response/error/message")
                    .or_else(|| val.pointer("/error/message"))
                    .or_else(|| val.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("OpenAI Responses API error");
                let code = val
                    .pointer("/response/error/code")
                    .or_else(|| val.pointer("/error/code"))
                    .or_else(|| val.get("code"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                out.push(ProviderEvent::Error(classify_stream_error(code, msg)));
                return StreamControl::Finished {
                    completed_ok: false,
                };
            }
            _ => {}
        }

        StreamControl::Continue
    }
}

fn parse_responses_usage(u: &Value) -> TokenUsage {
    OpenAiUsageFields::from_responses_usage(u).total_input_usage()
}
