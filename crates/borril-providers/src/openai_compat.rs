use crate::catalog::{ModelCatalog, ModelInfo, ProviderInfo};
use crate::http_common::{
    HttpTransportConfig, MAX_AUDIO_BYTES, MAX_IMAGE_BYTES, OpenAiUsageFields, PreparedAudio,
    PreparedImage, RedactedBodyKeys, RedactedHeaders, RedactedOptionalSecret, SseDialectHandler,
    StreamControl, build_auth_header_value, build_sse_headers, classify_stream_error,
    drive_sse_stream, endpoint_url, format_value_text, images_for_model, new_tool_call_id,
    parse_tool_arguments, prepare_audio_block, prepare_image_block, prepare_strict_json_schema,
    prompt_cache_key_for_retention, provider_http_client, render_compaction_summary,
    render_fragment_text, render_layer1_system, render_layer2_epoch, send_post_json_checked,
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
use reqwest::header::AUTHORIZATION;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub struct OpenAiCompatConfig {
    pub id: String,
    pub base_url: String,
    pub api_key: Option<String>,
    pub cache_mode: CacheMode,
    pub send_prompt_cache_key: bool,
    pub local_cache_prompt: bool,
    pub send_stream_options_usage: bool,
    pub use_max_completion_tokens: bool,
    pub max_tokens: Option<u32>,
    pub extra_headers: Vec<(String, String)>,
    pub extra_body: Map<String, Value>,
    pub transport: HttpTransportConfig,
    pub replay_reasoning_content: bool,
    pub replay_reasoning_details: bool,
}

impl fmt::Debug for OpenAiCompatConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiCompatConfig")
            .field("id", &self.id)
            .field("base_url", &self.base_url)
            .field("api_key", &RedactedOptionalSecret(self.api_key.as_deref()))
            .field("cache_mode", &self.cache_mode)
            .field("send_prompt_cache_key", &self.send_prompt_cache_key)
            .field("local_cache_prompt", &self.local_cache_prompt)
            .field("send_stream_options_usage", &self.send_stream_options_usage)
            .field("use_max_completion_tokens", &self.use_max_completion_tokens)
            .field("max_tokens", &self.max_tokens)
            .field("extra_headers", &RedactedHeaders(&self.extra_headers))
            .field("extra_body_keys", &RedactedBodyKeys(&self.extra_body))
            .field("transport", &self.transport)
            .field("replay_reasoning_content", &self.replay_reasoning_content)
            .field("replay_reasoning_details", &self.replay_reasoning_details)
            .finish()
    }
}

impl OpenAiCompatConfig {
    pub fn from_provider_info(info: &ProviderInfo, api_key: Option<String>) -> Self {
        let use_max_completion_tokens = info
            .option_str("max_tokens_field")
            .is_some_and(|f| f == "max_completion_tokens");
        let send_prompt_cache_key = info.option_bool("send_prompt_cache_key").unwrap_or(false);
        let local_cache_prompt = info.option_bool("cache_prompt").unwrap_or(false);
        let send_stream_options_usage = info
            .option_bool("send_stream_options_usage")
            .unwrap_or(true);
        let replay_reasoning_content = info
            .option_bool("replay_reasoning_content")
            .unwrap_or(false);
        let replay_reasoning_details = info
            .option_bool("replay_reasoning_details")
            .unwrap_or(false);
        let max_tokens = info.option_u64("max_tokens").map(|v| v as u32);
        let extra_headers = info
            .headers
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();

        Self {
            id: info.id.clone(),
            base_url: info.base_url.clone(),
            api_key,
            cache_mode: info.cache_mode(),
            send_prompt_cache_key,
            local_cache_prompt,
            send_stream_options_usage,
            use_max_completion_tokens,
            max_tokens,
            extra_headers,
            extra_body: Map::new(),
            transport: HttpTransportConfig::default(),
            replay_reasoning_content,
            replay_reasoning_details,
        }
    }

    fn from_builtin_preset(
        provider_id: &str,
        api_key: Option<String>,
        base_url_override: Option<String>,
    ) -> Self {
        let mut cfg = if let Some(info) = ModelCatalog::builtin_shared().provider(provider_id) {
            Self::from_provider_info(&info, api_key)
        } else {
            Self {
                id: provider_id.into(),
                base_url: String::new(),
                api_key,
                cache_mode: CacheMode::ImplicitPrefix,
                send_prompt_cache_key: false,
                local_cache_prompt: false,
                send_stream_options_usage: true,
                use_max_completion_tokens: false,
                max_tokens: None,
                extra_headers: Vec::new(),
                extra_body: Map::new(),
                transport: HttpTransportConfig::default(),
                replay_reasoning_content: false,
                replay_reasoning_details: false,
            }
        };
        if let Some(url) = base_url_override {
            cfg.base_url = url;
        }
        cfg
    }

    pub fn openai(api_key: impl Into<String>) -> Self {
        Self::from_builtin_preset("openai", Some(api_key.into()), None)
    }

    pub fn gemini(api_key: impl Into<String>) -> Self {
        Self::from_builtin_preset("gemini", Some(api_key.into()), None)
    }

    pub fn deepseek(api_key: impl Into<String>) -> Self {
        Self::from_builtin_preset("deepseek", Some(api_key.into()), None)
    }

    pub fn openrouter(api_key: impl Into<String>) -> Self {
        Self::from_builtin_preset("openrouter", Some(api_key.into()), None)
    }

    pub fn groq(api_key: impl Into<String>) -> Self {
        Self::from_builtin_preset("groq", Some(api_key.into()), None)
    }

    pub fn llama_cpp(base_url: impl Into<String>) -> Self {
        Self::from_builtin_preset("llama_cpp", None, Some(base_url.into()))
    }

    pub fn ollama(base_url: impl Into<String>) -> Self {
        Self::from_builtin_preset("ollama", None, Some(base_url.into()))
    }

    pub fn vllm(base_url: impl Into<String>) -> Self {
        Self::from_builtin_preset("vllm", None, Some(base_url.into()))
    }

    pub fn from_env(provider_id: &str) -> Result<Self, ProviderError> {
        let info = ModelCatalog::builtin_shared()
            .provider(provider_id)
            .ok_or_else(|| ProviderError::InvalidRequest {
                detail: format!("unknown provider '{provider_id}' in built-in catalog"),
            })?;
        let lookup = |names: &[String]| -> Option<String> {
            names.iter().find_map(|k| {
                std::env::var(k)
                    .ok()
                    .map(|v| v.trim().to_string())
                    .filter(|v| !v.is_empty())
            })
        };
        let api_key = lookup(&info.api_key_env);
        if !info.api_key_env.is_empty()
            && api_key.is_none()
            && info.cache_mode() != CacheMode::LocalSlot
        {
            return Err(ProviderError::AuthFatal {
                detail: format!(
                    "provider '{}' requires one of {:?} to be set",
                    info.id, info.api_key_env
                ),
            });
        }
        let mut cfg = Self::from_provider_info(&info, api_key);
        if let Some(url) = lookup(&info.base_url_env) {
            cfg.base_url = url;
        }
        Ok(cfg)
    }
}

pub struct OpenAiCompatProvider {
    config: OpenAiCompatConfig,
    client: reqwest::Client,
    catalog: ModelCatalog,
}

impl OpenAiCompatProvider {
    pub fn new(config: OpenAiCompatConfig) -> Self {
        Self::with_catalog(config, ModelCatalog::builtin_shared())
    }

    pub fn with_catalog(config: OpenAiCompatConfig, catalog: ModelCatalog) -> Self {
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

    pub fn from_env(provider_id: &str) -> Result<Self, ProviderError> {
        Ok(Self::new(OpenAiCompatConfig::from_env(provider_id)?))
    }

    pub fn catalog(&self) -> &ModelCatalog {
        &self.catalog
    }
}

#[async_trait]
impl ModelProvider for OpenAiCompatProvider {
    fn id(&self) -> &str {
        &self.config.id
    }

    fn capabilities(&self, model: &str) -> ProviderCapabilities {
        let info = self.catalog.resolve_model(Some(&self.config.id), model);
        let cache = self.catalog.cache_lifetimes(&self.config.id);
        let max_output = self
            .config
            .max_tokens
            .map(|c| c.min(info.max_output_tokens))
            .unwrap_or(info.max_output_tokens);
        ProviderCapabilities {
            supports_ws_continuation: false,
            cache_mode: self.config.cache_mode,
            default_cache_ttl_secs: cache.default_secs,
            idle_compaction_ttl_secs: cache.idle_compaction_secs,
            extended_cache_ttl_secs: cache.extended_secs,
            max_cache_breakpoints: 0,
            supports_mid_convo_system_deltas: info.capabilities.mid_convo_system,
            supports_incremental_tools: true,
            max_context_tokens: info.input_window(),
            max_output_tokens: max_output,
        }
    }

    async fn open_session(
        &self,
        cfg: SessionConfig,
    ) -> Result<Box<dyn ProviderSession>, ProviderError> {
        Ok(Box::new(OpenAiCompatSession {
            config: self.config.clone(),
            client: self.client.clone(),
            catalog: self.catalog.clone(),
            session_cfg: cfg,
        }))
    }
}

struct OpenAiCompatSession {
    config: OpenAiCompatConfig,
    client: reqwest::Client,
    catalog: ModelCatalog,
    session_cfg: SessionConfig,
}

#[async_trait]
impl ProviderSession for OpenAiCompatSession {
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
        let model_info = self
            .catalog
            .resolve_model(Some(&self.config.id), &self.session_cfg.model);
        let mut body = build_openai_compat_request_body_with_model(
            &self.config,
            &self.session_cfg,
            &request,
            &model_info,
            overrides.reasoning_effort,
        );
        if let Some(cap) = overrides.max_output_tokens {
            let key = if self.config.use_max_completion_tokens {
                "max_completion_tokens"
            } else {
                "max_tokens"
            };
            let capped = body
                .get(key)
                .and_then(Value::as_u64)
                .map_or(u64::from(cap), |current| current.min(u64::from(cap)));
            body[key] = json!(capped);
        }
        if let Some(map) = body.as_object_mut() {
            for (k, v) in &overrides.extra_body {
                map.insert(k.clone(), v.clone());
            }
        }

        let base = self.config.base_url.trim_end_matches('/');
        let url = if base.ends_with("/chat/completions") {
            base.to_string()
        } else {
            endpoint_url(base, "/chat/completions")
        };

        let mut provider_headers = Vec::new();
        if let Some(ref key) = self.config.api_key
            && let Some(v) = build_auth_header_value(key, "Bearer ")?
        {
            provider_headers.push((AUTHORIZATION, v));
        }
        let headers = build_sse_headers(
            &provider_headers,
            &self.config.extra_headers,
            &overrides.extra_headers,
        );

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
            OpenAiCompatStreamHandler::default(),
        ))
    }

    async fn reset_continuation(&mut self, _reason: &str) {}
}

pub fn build_openai_compat_request_body(
    config: &OpenAiCompatConfig,
    session_cfg: &SessionConfig,
    req: &ProjectedRequest,
) -> Value {
    let model_info =
        ModelCatalog::builtin_shared().resolve_model(Some(&config.id), &session_cfg.model);
    build_openai_compat_request_body_with_model(config, session_cfg, req, &model_info, None)
}

pub fn build_openai_compat_request_body_with_model(
    config: &OpenAiCompatConfig,
    session_cfg: &SessionConfig,
    req: &ProjectedRequest,
    model_info: &ModelInfo,
    reasoning_effort_override: Option<ReasoningEffort>,
) -> Value {
    let readable = images_for_model(req, model_info);
    let req: &ProjectedRequest = &readable;
    let mut messages: Vec<Value> = Vec::new();

    let mut system_text = render_layer1_system(req);
    if let Some(layer2) = render_layer2_epoch(req) {
        if !system_text.is_empty() {
            system_text.push_str("\n\n");
        }
        system_text.push_str(&layer2);
    }
    if !system_text.is_empty() {
        messages.push(json!({
            "role": "system",
            "content": system_text,
        }));
    }

    if let Some(summary) = req
        .compaction_summary
        .as_deref()
        .and_then(render_compaction_summary)
    {
        messages.push(json!({
            "role": "user",
            "content": summary,
        }));
    }

    let reasoning_field: Option<&str> = model_info
        .capabilities
        .interleaved_reasoning_field
        .as_deref()
        .or(if config.replay_reasoning_content {
            Some("reasoning_content")
        } else {
            None
        });
    let require_reasoning_on_tool_turns =
        config.replay_reasoning_content && model_info.capabilities.reasoning;

    let mut deferred_tool_parts: Vec<Value> = Vec::new();
    for msg in &req.layer3_messages {
        if msg.role != ProjectedRole::Tool && !deferred_tool_parts.is_empty() {
            flush_compat_user_parts(&mut deferred_tool_parts, &mut messages);
        }
        convert_openai_messages(
            msg,
            reasoning_field,
            config.replay_reasoning_details,
            require_reasoning_on_tool_turns,
            &mut deferred_tool_parts,
            &mut messages,
        );
    }
    flush_compat_user_parts(&mut deferred_tool_parts, &mut messages);

    let mut body = Map::new();
    body.insert("model".into(), json!(session_cfg.model));
    body.insert("stream".into(), json!(true));
    body.insert("messages".into(), Value::Array(messages));

    if config.send_stream_options_usage {
        body.insert("stream_options".into(), json!({ "include_usage": true }));
    }

    if let Some(max_tok) = config.max_tokens {
        let key = if config.use_max_completion_tokens {
            "max_completion_tokens"
        } else {
            "max_tokens"
        };
        body.insert(key.into(), json!(max_tok));
    }

    if !req.layer1_direct_tools.is_empty() {
        let tools: Vec<Value> = req
            .layer1_direct_tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.params_schema,
                    }
                })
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
            "response_format".into(),
            json!({
                "type": "json_schema",
                "json_schema": {
                    "name": "borril_output",
                    "strict": true,
                    "schema": schema,
                }
            }),
        );
    }

    let effective_effort = reasoning_effort_override.or(req.reasoning_effort);
    if let Some(effort) = effective_effort
        && (!model_info.known || model_info.capabilities.reasoning)
    {
        let effort_str =
            compat_reasoning_effort(effort, &model_info.capabilities.reasoning_efforts);
        body.insert("reasoning_effort".into(), json!(effort_str));
    }

    if config.send_prompt_cache_key
        && let Some(key) = prompt_cache_key_for_retention(session_cfg)
    {
        body.insert("prompt_cache_key".into(), json!(key));
    }

    if config.local_cache_prompt {
        let keep_cache = !matches!(session_cfg.cache_retention, CacheRetention::None);
        body.insert("cache_prompt".into(), json!(keep_cache));
    }

    for (k, v) in &config.extra_body {
        body.insert(k.clone(), v.clone());
    }

    Value::Object(body)
}

fn compat_reasoning_effort(effort: ReasoningEffort, supported: &[String]) -> &'static str {
    if let Some(listed) = crate::http_common::nearest_listed_reasoning_effort(effort, supported) {
        return listed;
    }
    match effort {
        ReasoningEffort::None => crate::http_common::lowest_reasoning_effort(supported),
        ReasoningEffort::Low => "low",
        ReasoningEffort::Medium | ReasoningEffort::Adaptive => "medium",
        ReasoningEffort::High | ReasoningEffort::Max => "high",
    }
}

fn compat_fragment_role(role: FragmentRole) -> &'static str {
    match role {
        FragmentRole::System | FragmentRole::Developer => "system",
        FragmentRole::User => "user",
    }
}

fn flush_compat_user_parts(parts: &mut Vec<Value>, out: &mut Vec<Value>) {
    if parts.is_empty() {
        return;
    }
    let taken = std::mem::take(parts);
    out.push(json!({
        "role": "user",
        "content": taken,
    }));
}

fn push_compat_attachment(part: &ContentPart, parts: &mut Vec<Value>) {
    match part {
        ContentPart::Text { text } => {
            if !text.is_empty() {
                parts.push(json!({ "type": "text", "text": text }));
            }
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
                parts.push(json!({
                    "type": "image_url",
                    "image_url": { "url": data_or_url },
                }));
            }
            PreparedImage::Ready {
                is_url: false,
                media_type,
                data_or_url,
            } => {
                parts.push(json!({
                    "type": "image_url",
                    "image_url": { "url": format!("data:{media_type};base64,{data_or_url}") },
                }));
            }
            PreparedImage::OmittedPlaceholder(placeholder) => {
                parts.push(json!({ "type": "text", "text": placeholder }));
            }
        },
        ContentPart::Document {
            media_type,
            data_or_url,
            filename,
        } => {
            let label = filename.as_deref().unwrap_or(media_type.as_str());
            parts.push(json!({
                "type": "text",
                "text": format!("[attached document: {label} ({} bytes)]", data_or_url.len()),
            }));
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
                parts.push(json!({ "type": "text", "text": placeholder }));
            }
        },
    }
}

fn convert_openai_messages(
    msg: &ProjectedMessage,
    reasoning_field: Option<&str>,
    replay_reasoning_details: bool,
    require_reasoning_on_tool_turns: bool,
    deferred_tool_parts: &mut Vec<Value>,
    out: &mut Vec<Value>,
) {
    match msg.role {
        ProjectedRole::User => {
            if let [ProjectedBlock::Text { text }] = msg.blocks.as_slice() {
                if !text.is_empty() {
                    out.push(json!({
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
                            parts.push(json!({ "type": "text", "text": text }));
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
                            parts.push(json!({
                                "type": "image_url",
                                "image_url": { "url": data_or_url },
                            }));
                        }
                        PreparedImage::Ready {
                            is_url: false,
                            media_type,
                            data_or_url,
                        } => {
                            parts.push(json!({
                                "type": "image_url",
                                "image_url": { "url": format!("data:{media_type};base64,{data_or_url}") },
                            }));
                        }
                        PreparedImage::OmittedPlaceholder(placeholder) => {
                            parts.push(json!({ "type": "text", "text": placeholder }));
                        }
                    },
                    ProjectedBlock::Document {
                        media_type,
                        data_or_url,
                        filename,
                    } => {
                        let label = filename.as_deref().unwrap_or(media_type.as_str());
                        parts.push(json!({
                            "type": "text",
                            "text": format!("[attached document: {label} ({} bytes)]", data_or_url.len()),
                        }));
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
                            parts.push(json!({ "type": "text", "text": placeholder }));
                        }
                    },
                    ProjectedBlock::Fragment(frag) => {
                        let text = render_fragment_text(frag);
                        if !text.is_empty() {
                            flush_compat_user_parts(&mut parts, out);
                            out.push(json!({
                                "role": compat_fragment_role(frag.role),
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
                        flush_compat_user_parts(&mut parts, out);
                        out.push(json!({
                            "role": "tool",
                            "tool_call_id": call_id,
                            "content": format_value_text(content),
                        }));
                        for part in attachments {
                            push_compat_attachment(part, &mut parts);
                        }
                    }
                    ProjectedBlock::Thinking(_) | ProjectedBlock::ToolUse { .. } => {}
                }
            }
            flush_compat_user_parts(&mut parts, out);
        }
        ProjectedRole::SystemDelta => {
            for block in &msg.blocks {
                match block {
                    ProjectedBlock::Fragment(frag) => {
                        let text = render_fragment_text(frag);
                        if !text.is_empty() {
                            out.push(json!({
                                "role": compat_fragment_role(frag.role),
                                "content": text,
                            }));
                        }
                    }
                    ProjectedBlock::Text { text } if !text.is_empty() => {
                        out.push(json!({
                            "role": "system",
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
                            "role": "tool",
                            "tool_call_id": call_id,
                            "content": format_value_text(content),
                        }));
                        for part in attachments {
                            push_compat_attachment(part, deferred_tool_parts);
                        }
                    }
                    ProjectedBlock::Fragment(frag) => {
                        let text = render_fragment_text(frag);
                        if !text.is_empty() {
                            out.push(json!({
                                "role": compat_fragment_role(frag.role),
                                "content": text,
                            }));
                        }
                    }
                    _ => {}
                }
            }
        }
        ProjectedRole::Assistant => {
            let mut text_buf = String::new();
            let mut reasoning_texts: Vec<String> = Vec::new();
            let mut reasoning_details: Option<Vec<Value>> = None;
            let mut tool_calls: Vec<Value> = Vec::new();
            let mut trailing_fragments: Vec<Value> = Vec::new();
            let mut tool_extra_content: HashMap<&str, Value> = HashMap::new();

            for block in &msg.blocks {
                match block {
                    ProjectedBlock::Text { text } => {
                        text_buf.push_str(text);
                    }
                    ProjectedBlock::Thinking(rb) => {
                        if rb.provider_kind == TOOL_EXTRA_CONTENT_KIND {
                            if let Some(call_id) = rb.id.as_deref()
                                && let Some(sig) = &rb.signature
                                && let Ok(val) = serde_json::from_str::<Value>(sig)
                                && val.is_object()
                            {
                                tool_extra_content.insert(call_id, val);
                            }
                        } else if rb.provider_kind == "compat_reasoning" {
                            if let Some(t) = &rb.text
                                && !t.is_empty()
                            {
                                reasoning_texts.push(t.clone());
                            }
                            if replay_reasoning_details
                                && let Some(sig) = &rb.signature
                                && let Ok(Value::Array(details)) =
                                    serde_json::from_str::<Value>(sig)
                            {
                                reasoning_details
                                    .get_or_insert_with(Vec::new)
                                    .extend(details);
                            }
                        }
                    }
                    ProjectedBlock::ToolUse {
                        call_id,
                        tool_name,
                        args,
                    } => {
                        let args_str = serde_json::to_string(args).unwrap_or_else(|_| "{}".into());
                        tool_calls.push(json!({
                            "id": call_id,
                            "type": "function",
                            "function": {
                                "name": tool_name,
                                "arguments": args_str,
                            }
                        }));
                    }
                    ProjectedBlock::Fragment(frag) => {
                        let text = render_fragment_text(frag);
                        if !text.is_empty() {
                            trailing_fragments.push(json!({
                                "role": compat_fragment_role(frag.role),
                                "content": text,
                            }));
                        }
                    }
                    ProjectedBlock::Image { .. }
                    | ProjectedBlock::Document { .. }
                    | ProjectedBlock::Audio { .. }
                    | ProjectedBlock::ToolResult { .. } => {}
                }
            }

            for call in &mut tool_calls {
                if let Some(extra) = call
                    .get("id")
                    .and_then(Value::as_str)
                    .and_then(|id| tool_extra_content.remove(id))
                {
                    call["extra_content"] = extra;
                }
            }

            if !text_buf.is_empty() || !tool_calls.is_empty() {
                let mut obj = Map::new();
                obj.insert("role".into(), json!("assistant"));
                if text_buf.is_empty() {
                    obj.insert("content".into(), Value::Null);
                } else {
                    obj.insert("content".into(), json!(text_buf));
                }
                if !tool_calls.is_empty() {
                    obj.insert("tool_calls".into(), Value::Array(tool_calls));
                }
                if let Some(details) = reasoning_details {
                    obj.insert("reasoning_details".into(), Value::Array(details));
                } else if let Some(field) = reasoning_field {
                    if !reasoning_texts.is_empty() {
                        obj.insert(field.into(), json!(reasoning_texts.join("\n")));
                    } else if require_reasoning_on_tool_turns && obj.contains_key("tool_calls") {
                        obj.insert(field.into(), json!(""));
                    }
                }
                out.push(Value::Object(obj));
            }
            out.extend(trailing_fragments);
        }
    }
}

const TOOL_EXTRA_CONTENT_KIND: &str = "compat_tool_extra_content";

#[derive(Default)]
struct OpenAiToolAccumulator {
    call_id: String,
    name: String,
    args_buf: String,
    extra_content: Option<Value>,
    started_emitted: bool,
    ready_emitted: bool,
    extra_emitted: bool,
}

struct OpenAiCompatStreamHandler {
    usage: TokenUsage,
    stop_reason: StopReason,
    saw_finish_reason: bool,
    saw_tool_calls: bool,
    saw_refusal: bool,
    tools: BTreeMap<usize, OpenAiToolAccumulator>,
    id_to_index: HashMap<String, usize>,
    last_tool_index: Option<usize>,
    next_synthetic_index: usize,
    reasoning_buf: String,
    reasoning_details: Vec<Value>,
    reasoning_flushed: bool,
}

impl Default for OpenAiCompatStreamHandler {
    fn default() -> Self {
        Self {
            usage: TokenUsage::default(),
            stop_reason: StopReason::EndTurn,
            saw_finish_reason: false,
            saw_tool_calls: false,
            saw_refusal: false,
            tools: BTreeMap::new(),
            id_to_index: HashMap::new(),
            last_tool_index: None,
            next_synthetic_index: 0,
            reasoning_buf: String::new(),
            reasoning_details: Vec::new(),
            reasoning_flushed: false,
        }
    }
}

impl OpenAiCompatStreamHandler {
    fn resolve_tool_index(&mut self, tc: &Value) -> usize {
        if let Some(idx) = tc.get("index").and_then(Value::as_u64) {
            let idx = idx as usize;
            if idx >= self.next_synthetic_index {
                self.next_synthetic_index = idx + 1;
            }
            if let Some(id) = tc
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                self.id_to_index.insert(id.to_string(), idx);
            }
            self.last_tool_index = Some(idx);
            return idx;
        }
        if let Some(id) = tc
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            if let Some(&existing) = self.id_to_index.get(id) {
                self.last_tool_index = Some(existing);
                return existing;
            }
            let idx = self.next_synthetic_index;
            self.next_synthetic_index += 1;
            self.id_to_index.insert(id.to_string(), idx);
            self.last_tool_index = Some(idx);
            return idx;
        }
        if let Some(last) = self.last_tool_index {
            return last;
        }
        let idx = self.next_synthetic_index;
        self.next_synthetic_index += 1;
        self.last_tool_index = Some(idx);
        idx
    }

    fn complete(&mut self, out: &mut Vec<ProviderEvent>) -> StreamControl {
        self.flush_reasoning_block(out);
        self.flush_pending_tools(out);
        let stop_reason = if self.stop_reason == StopReason::EndTurn && self.saw_tool_calls {
            StopReason::ToolUse
        } else if self.stop_reason == StopReason::EndTurn && self.saw_refusal {
            StopReason::ContentFilter
        } else {
            self.stop_reason
        };
        out.push(ProviderEvent::Completed {
            stop_reason,
            usage: self.usage,
        });
        StreamControl::Finished { completed_ok: true }
    }

    fn flush_reasoning_block(&mut self, out: &mut Vec<ProviderEvent>) {
        if self.reasoning_flushed
            || (self.reasoning_buf.is_empty() && self.reasoning_details.is_empty())
        {
            return;
        }
        self.reasoning_flushed = true;
        let text = if self.reasoning_buf.is_empty() {
            None
        } else {
            Some(std::mem::take(&mut self.reasoning_buf))
        };
        let signature = if self.reasoning_details.is_empty() {
            None
        } else {
            let details = std::mem::take(&mut self.reasoning_details);
            serde_json::to_string(&Value::Array(details)).ok()
        };
        out.push(ProviderEvent::ReasoningBlock(ReasoningBlock {
            provider_kind: "compat_reasoning".into(),
            id: None,
            text,
            signature,
            encrypted_content: None,
        }));
    }

    fn flush_tool_ready(
        index: usize,
        acc: &mut OpenAiToolAccumulator,
        require_valid_json: bool,
        out: &mut Vec<ProviderEvent>,
    ) {
        if acc.ready_emitted || acc.name.is_empty() {
            return;
        }
        let args: Value = if acc.args_buf.trim().is_empty() {
            if require_valid_json {
                return;
            }
            json!({})
        } else if require_valid_json {
            match serde_json::from_str(&acc.args_buf) {
                Ok(v) => v,
                Err(_) => return,
            }
        } else {
            parse_tool_arguments(&acc.args_buf)
        };
        acc.ready_emitted = true;
        out.push(ProviderEvent::ToolCallReady {
            index,
            call_id: acc.call_id.clone(),
            name: acc.name.clone(),
            args,
        });
    }

    fn flush_pending_tools(&mut self, out: &mut Vec<ProviderEvent>) {
        for (&index, acc) in self.tools.iter_mut() {
            Self::flush_tool_ready(index, acc, false, out);
            if !acc.ready_emitted || acc.extra_emitted {
                continue;
            }
            let Some(signature) = acc
                .extra_content
                .as_ref()
                .and_then(|extra| serde_json::to_string(extra).ok())
            else {
                continue;
            };
            acc.extra_emitted = true;
            out.push(ProviderEvent::ReasoningBlock(ReasoningBlock {
                provider_kind: TOOL_EXTRA_CONTENT_KIND.into(),
                id: Some(acc.call_id.clone()),
                text: None,
                signature: Some(signature),
                encrypted_content: None,
            }));
        }
    }
}

impl SseDialectHandler for OpenAiCompatStreamHandler {
    fn current_usage(&self) -> TokenUsage {
        self.usage
    }

    fn on_end_of_stream(&mut self, out: &mut Vec<ProviderEvent>) -> StreamControl {
        if self.saw_finish_reason {
            self.complete(out)
        } else {
            StreamControl::Continue
        }
    }

    fn handle_event(&mut self, ev: SseEvent, out: &mut Vec<ProviderEvent>) -> StreamControl {
        let trimmed = ev.data.trim();
        if trimmed == "[DONE]" {
            return self.complete(out);
        }

        let Ok(json_val) = serde_json::from_str::<Value>(trimmed) else {
            return StreamControl::Continue;
        };

        if let Some(err_obj) = json_val.get("error").filter(|e| !e.is_null()) {
            let msg = err_obj
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown OpenAI-compat SSE error");
            let code_str = err_obj
                .get("code")
                .and_then(|v| {
                    v.as_str()
                        .map(String::from)
                        .or_else(|| v.as_i64().map(|n| n.to_string()))
                })
                .or_else(|| {
                    err_obj
                        .get("type")
                        .and_then(Value::as_str)
                        .map(String::from)
                })
                .unwrap_or_default();
            out.push(ProviderEvent::Error(classify_stream_error(&code_str, msg)));
            return StreamControl::Finished {
                completed_ok: false,
            };
        }

        if let Some(u) = json_val.get("usage").filter(|v| v.is_object()) {
            let fields = OpenAiUsageFields::from_chat_usage(u);
            if let Some(v) = fields.input_tokens {
                self.usage.input_tokens = v;
            }
            if let Some(v) = fields.output_tokens {
                self.usage.output_tokens = v;
            }
            if let Some(v) = fields.cached_read_tokens {
                self.usage.cached_read_tokens = v;
            }
            if let Some(v) = fields.reasoning_tokens {
                self.usage.reasoning_tokens = v;
            }
            out.push(ProviderEvent::Usage(self.usage));
        }

        let Some(choice) = json_val
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
        else {
            return StreamControl::Continue;
        };

        if let Some(delta) = choice.get("delta") {
            if let Some(reasoning) = delta
                .get("reasoning_content")
                .or_else(|| delta.get("reasoning"))
                .and_then(Value::as_str)
                && !reasoning.is_empty()
            {
                self.reasoning_flushed = false;
                self.reasoning_buf.push_str(reasoning);
                out.push(ProviderEvent::ReasoningDelta(reasoning.to_string()));
            }

            if let Some(details) = delta.get("reasoning_details").and_then(Value::as_array) {
                for d in details {
                    self.reasoning_flushed = false;
                    self.reasoning_details.push(d.clone());
                }
            }

            if let Some(text) = delta.get("content").and_then(Value::as_str)
                && !text.is_empty()
            {
                self.flush_reasoning_block(out);
                out.push(ProviderEvent::TextDelta(text.to_string()));
            }

            if let Some(refusal) = delta.get("refusal").and_then(Value::as_str)
                && !refusal.is_empty()
            {
                self.saw_refusal = true;
                self.flush_reasoning_block(out);
                out.push(ProviderEvent::TextDelta(refusal.to_string()));
            }

            if let Some(tc_arr) = delta.get("tool_calls").and_then(Value::as_array) {
                self.flush_reasoning_block(out);
                for tc in tc_arr {
                    let index = self.resolve_tool_index(tc);
                    self.saw_tool_calls = true;

                    let prior_indices: Vec<usize> =
                        self.tools.keys().copied().filter(|&k| k < index).collect();
                    for prior_idx in prior_indices {
                        if let Some(prior_acc) = self.tools.get_mut(&prior_idx) {
                            Self::flush_tool_ready(prior_idx, prior_acc, true, out);
                        }
                    }

                    let given_id = tc.get("id").and_then(Value::as_str).unwrap_or("");
                    let id_taken = self
                        .tools
                        .iter()
                        .any(|(&other, acc)| other != index && acc.call_id == given_id);
                    let acc = self.tools.entry(index).or_default();
                    if acc.call_id.is_empty() && !given_id.is_empty() {
                        acc.call_id = if id_taken {
                            new_tool_call_id()
                        } else {
                            given_id.to_string()
                        };
                    }
                    if let Some(name) = tc.pointer("/function/name").and_then(Value::as_str)
                        && !name.is_empty()
                        && acc.name.is_empty()
                    {
                        acc.name = name.to_string();
                    }
                    if let Some(extra) = tc.get("extra_content").filter(|v| v.is_object()) {
                        acc.extra_content = Some(extra.clone());
                    }
                    if !acc.started_emitted && !acc.name.is_empty() {
                        acc.started_emitted = true;
                        if acc.call_id.is_empty() {
                            acc.call_id = new_tool_call_id();
                        }
                        out.push(ProviderEvent::ToolCallStarted {
                            index,
                            call_id: acc.call_id.clone(),
                            name: acc.name.clone(),
                        });
                    }
                    if let Some(arg_chunk) =
                        tc.pointer("/function/arguments").and_then(Value::as_str)
                        && !arg_chunk.is_empty()
                    {
                        acc.args_buf.push_str(arg_chunk);
                        out.push(ProviderEvent::ToolCallArgsDelta {
                            index,
                            delta: arg_chunk.to_string(),
                        });
                    }
                }
            }
        }

        if let Some(fr) = choice.get("finish_reason").and_then(Value::as_str) {
            if fr == "error" {
                out.push(ProviderEvent::Error(ProviderError::TransientNetwork {
                    detail: "provider finish_reason: error".into(),
                }));
                return StreamControl::Finished {
                    completed_ok: false,
                };
            }
            self.saw_finish_reason = true;
            self.stop_reason = match fr {
                "stop" => {
                    if self.saw_tool_calls {
                        StopReason::ToolUse
                    } else if self.saw_refusal {
                        StopReason::ContentFilter
                    } else {
                        StopReason::EndTurn
                    }
                }
                "tool_calls" | "function_call" => StopReason::ToolUse,
                "length" => StopReason::Length,
                "content_filter" => StopReason::ContentFilter,
                _ => {
                    if self.saw_tool_calls {
                        StopReason::ToolUse
                    } else {
                        StopReason::EndTurn
                    }
                }
            };
            self.flush_reasoning_block(out);
            self.flush_pending_tools(out);
        }

        StreamControl::Continue
    }
}
