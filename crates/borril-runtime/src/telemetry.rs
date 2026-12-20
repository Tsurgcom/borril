use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;
use uuid::Uuid;

const DEFAULT_SERVICE_NAME: &str = "borril";
const SCOPE_NAME: &str = "borril.runtime";
const SCOPE_VERSION: &str = env!("CARGO_PKG_VERSION");
const CHANNEL_CAPACITY: usize = 1024;
const MAX_BATCH_SIZE: usize = 64;
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
#[cfg(feature = "otel")]
const HTTP_TIMEOUT: Duration = Duration::from_millis(1500);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelemetryConfig {
    #[serde(default)]
    pub otlp_endpoint: Option<String>,
    #[serde(default)]
    pub otlp_headers: Vec<(String, String)>,
    #[serde(default)]
    pub jsonl_path: Option<PathBuf>,
    #[serde(default = "default_service_name")]
    pub service_name: String,
}

fn default_service_name() -> String {
    DEFAULT_SERVICE_NAME.to_string()
}

impl Default for TelemetryConfig {
    fn default() -> Self {
        Self {
            otlp_endpoint: None,
            otlp_headers: Vec::new(),
            jsonl_path: None,
            service_name: default_service_name(),
        }
    }
}

impl TelemetryConfig {
    pub fn from_env() -> Self {
        let otlp_endpoint = std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let otlp_headers = std::env::var("OTEL_EXPORTER_OTLP_HEADERS")
            .ok()
            .map(|raw| parse_otlp_headers(&raw))
            .unwrap_or_default();
        let jsonl_path = std::env::var("BORRIL_OTEL_FILE")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let service_name = std::env::var("OTEL_SERVICE_NAME")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(default_service_name);

        Self {
            otlp_endpoint,
            otlp_headers,
            jsonl_path,
            service_name,
        }
    }

    pub fn is_enabled(&self) -> bool {
        #[cfg(feature = "otel")]
        {
            self.otlp_endpoint.is_some() || self.jsonl_path.is_some()
        }
        #[cfg(not(feature = "otel"))]
        {
            self.jsonl_path.is_some()
        }
    }
}

pub fn parse_otlp_headers(raw: &str) -> Vec<(String, String)> {
    raw.split(',')
        .filter_map(|pair| {
            let (k, v) = pair.split_once('=')?;
            let key = k.trim();
            let val = v.trim();
            if key.is_empty() {
                None
            } else {
                Some((key.to_string(), val.to_string()))
            }
        })
        .collect()
}

pub fn new_trace_id() -> String {
    Uuid::new_v4().simple().to_string()
}

pub fn new_span_id() -> String {
    Uuid::new_v4().simple().to_string()[..16].to_string()
}

pub fn trace_id_from_seed(seed: &str) -> String {
    let digest = Sha256::digest(seed.as_bytes());
    let mut out = String::with_capacity(32);
    for byte in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

pub fn now_unix_nano() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct GenAiSpan {
    pub trace_id: String,
    pub span_id: String,
    #[serde(default)]
    pub parent_span_id: Option<String>,
    pub name: String,
    pub operation_name: String,
    #[serde(default)]
    pub provider_name: Option<String>,
    #[serde(default)]
    pub request_model: Option<String>,
    #[serde(default)]
    pub finish_reasons: Vec<String>,
    #[serde(default)]
    pub input_tokens: Option<u64>,
    #[serde(default)]
    pub output_tokens: Option<u64>,
    #[serde(default)]
    pub cache_read_tokens: Option<u64>,
    #[serde(default)]
    pub cache_write_tokens: Option<u64>,
    #[serde(default)]
    pub tool_name: Option<String>,
    #[serde(default)]
    pub tool_call_id: Option<String>,
    #[serde(default)]
    pub conversation_id: Option<String>,
    #[serde(default)]
    pub turn_id: Option<String>,
    #[serde(default)]
    pub cost_usd: Option<f64>,
    #[serde(default)]
    pub is_error: bool,
    #[serde(default)]
    pub error_type: Option<String>,
    #[serde(default)]
    pub error_message: Option<String>,
    #[serde(default)]
    pub start_time_unix_nano: u64,
    #[serde(default)]
    pub end_time_unix_nano: u64,
}

impl GenAiSpan {
    /// Starts a root span for a conversation turn that ends now.
    ///
    /// The span gets a fresh span ID, the trace ID derived from `trace_seed`, and the
    /// conversation and turn IDs; every other attribute is empty. Fill the rest with struct
    /// update syntax: `GenAiSpan { is_error: true, ..GenAiSpan::for_turn(..) }`.
    pub fn for_turn(
        trace_seed: &str,
        name: impl Into<String>,
        operation_name: impl Into<String>,
        conversation_id: String,
        turn_id: String,
        start_time_unix_nano: u64,
    ) -> Self {
        Self {
            trace_id: trace_id_from_seed(trace_seed),
            span_id: new_span_id(),
            name: name.into(),
            operation_name: operation_name.into(),
            conversation_id: Some(conversation_id),
            turn_id: Some(turn_id),
            start_time_unix_nano,
            end_time_unix_nano: now_unix_nano(),
            ..Self::default()
        }
    }
}

fn otlp_string_attr(key: &str, value: &str) -> Value {
    json!({
        "key": key,
        "value": { "stringValue": value }
    })
}

fn otlp_int_attr(key: &str, value: u64) -> Value {
    json!({
        "key": key,
        "value": { "intValue": value.to_string() }
    })
}

fn otlp_double_attr(key: &str, value: f64) -> Value {
    json!({
        "key": key,
        "value": { "doubleValue": value }
    })
}

fn otlp_string_array_attr(key: &str, values: &[String]) -> Value {
    let items: Vec<Value> = values.iter().map(|v| json!({ "stringValue": v })).collect();
    json!({
        "key": key,
        "value": {
            "arrayValue": {
                "values": items
            }
        }
    })
}

fn span_to_otlp_json(span: &GenAiSpan) -> Value {
    let mut attributes = Vec::with_capacity(14);
    attributes.push(otlp_string_attr(
        "gen_ai.operation.name",
        &span.operation_name,
    ));

    if let Some(ref provider) = span.provider_name {
        attributes.push(otlp_string_attr("gen_ai.provider.name", provider));
    }
    if let Some(ref model) = span.request_model {
        attributes.push(otlp_string_attr("gen_ai.request.model", model));
    }
    if !span.finish_reasons.is_empty() {
        attributes.push(otlp_string_array_attr(
            "gen_ai.response.finish_reasons",
            &span.finish_reasons,
        ));
    }
    if let Some(tokens) = span.input_tokens {
        attributes.push(otlp_int_attr("gen_ai.usage.input_tokens", tokens));
    }
    if let Some(tokens) = span.output_tokens {
        attributes.push(otlp_int_attr("gen_ai.usage.output_tokens", tokens));
    }
    if let Some(tokens) = span.cache_read_tokens {
        attributes.push(otlp_int_attr(
            "gen_ai.usage.cache_read.input_tokens",
            tokens,
        ));
    }
    if let Some(tokens) = span.cache_write_tokens {
        attributes.push(otlp_int_attr(
            "gen_ai.usage.cache_write.input_tokens",
            tokens,
        ));
    }
    if let Some(ref tool_name) = span.tool_name {
        attributes.push(otlp_string_attr("gen_ai.tool.name", tool_name));
    }
    if let Some(ref call_id) = span.tool_call_id {
        attributes.push(otlp_string_attr("gen_ai.tool.call.id", call_id));
    }
    if let Some(ref conv_id) = span.conversation_id {
        attributes.push(otlp_string_attr("gen_ai.conversation.id", conv_id));
    }
    if let Some(ref turn_id) = span.turn_id {
        attributes.push(otlp_string_attr("borril.turn_id", turn_id));
    }
    if let Some(cost_usd) = span.cost_usd {
        attributes.push(otlp_double_attr("borril.cost_usd", cost_usd));
    }
    if span.is_error {
        let err_type = span
            .error_type
            .as_deref()
            .or(span.error_message.as_deref())
            .unwrap_or("error");
        attributes.push(otlp_string_attr("error.type", err_type));
    }

    let kind: u8 = match span.operation_name.as_str() {
        "chat" | "invoke_agent" => 3,
        _ => 1,
    };

    let status = if span.is_error {
        match &span.error_message {
            Some(msg) => json!({ "code": 2, "message": msg }),
            None => json!({ "code": 2 }),
        }
    } else {
        json!({ "code": 1 })
    };

    let mut obj = serde_json::Map::new();
    obj.insert("traceId".into(), json!(span.trace_id));
    obj.insert("spanId".into(), json!(span.span_id));
    if let Some(ref parent) = span.parent_span_id {
        obj.insert("parentSpanId".into(), json!(parent));
    }
    obj.insert("name".into(), json!(span.name));
    obj.insert("kind".into(), json!(kind));
    obj.insert(
        "startTimeUnixNano".into(),
        json!(span.start_time_unix_nano.to_string()),
    );
    obj.insert(
        "endTimeUnixNano".into(),
        json!(span.end_time_unix_nano.to_string()),
    );
    obj.insert("attributes".into(), Value::Array(attributes));
    obj.insert("status".into(), status);
    Value::Object(obj)
}

pub fn format_otlp_json(service_name: &str, spans: &[GenAiSpan]) -> Value {
    let otlp_spans: Vec<Value> = spans.iter().map(span_to_otlp_json).collect();
    json!({
        "resourceSpans": [
            {
                "resource": {
                    "attributes": [
                        otlp_string_attr("service.name", service_name)
                    ]
                },
                "scopeSpans": [
                    {
                        "scope": {
                            "name": SCOPE_NAME,
                            "version": SCOPE_VERSION
                        },
                        "spans": otlp_spans
                    }
                ]
            }
        ]
    })
}

#[cfg_attr(not(feature = "otel"), allow(dead_code))]
fn resolve_traces_url(endpoint: &str) -> String {
    let trimmed = endpoint.trim().trim_end_matches('/');
    if trimmed.ends_with("/v1/traces") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/v1/traces")
    }
}

struct ExporterState {
    tx: Option<mpsc::Sender<GenAiSpan>>,
    task: Option<tokio::task::JoinHandle<()>>,
    shutdown_called: bool,
}

struct ExporterInner {
    config: TelemetryConfig,
    enabled: bool,
    state: Mutex<ExporterState>,
}

#[derive(Clone)]
pub struct TelemetryExporter {
    inner: Arc<ExporterInner>,
}

impl std::fmt::Debug for TelemetryExporter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TelemetryExporter")
            .field("enabled", &self.inner.enabled)
            .field("config", &self.inner.config)
            .finish()
    }
}

impl TelemetryExporter {
    pub fn from_env() -> Self {
        Self::new(TelemetryConfig::from_env())
    }

    pub fn disabled() -> Self {
        Self::new(TelemetryConfig::default())
    }

    pub fn new(config: TelemetryConfig) -> Self {
        let enabled = config.is_enabled();
        let state = if enabled {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let (tx, task) = spawn_worker(&handle, config.clone());
                ExporterState {
                    tx: Some(tx),
                    task: Some(task),
                    shutdown_called: false,
                }
            } else {
                ExporterState {
                    tx: None,
                    task: None,
                    shutdown_called: false,
                }
            }
        } else {
            ExporterState {
                tx: None,
                task: None,
                shutdown_called: false,
            }
        };

        Self {
            inner: Arc::new(ExporterInner {
                config,
                enabled,
                state: Mutex::new(state),
            }),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.inner.enabled
    }

    pub fn config(&self) -> &TelemetryConfig {
        &self.inner.config
    }

    pub fn emit(&self, span: GenAiSpan) {
        if span.is_error {
            tracing::warn!(
                target: "borril.genai",
                operation = %span.operation_name,
                name = %span.name,
                provider = span.provider_name.as_deref().unwrap_or(""),
                model = span.request_model.as_deref().unwrap_or(""),
                tool = span.tool_name.as_deref().unwrap_or(""),
                conversation_id = span.conversation_id.as_deref().unwrap_or(""),
                turn_id = span.turn_id.as_deref().unwrap_or(""),
                error = span.error_message.as_deref().unwrap_or("error"),
                "borril genai operation failed"
            );
        } else {
            tracing::info!(
                target: "borril.genai",
                operation = %span.operation_name,
                name = %span.name,
                provider = span.provider_name.as_deref().unwrap_or(""),
                model = span.request_model.as_deref().unwrap_or(""),
                tool = span.tool_name.as_deref().unwrap_or(""),
                conversation_id = span.conversation_id.as_deref().unwrap_or(""),
                turn_id = span.turn_id.as_deref().unwrap_or(""),
                input_tokens = span.input_tokens.unwrap_or(0),
                output_tokens = span.output_tokens.unwrap_or(0),
                cost_usd = span.cost_usd.unwrap_or(0.0),
                "borril genai span"
            );
        }

        if !self.inner.enabled {
            return;
        }
        let Ok(mut state) = self.inner.state.lock() else {
            return;
        };
        if state.shutdown_called {
            return;
        }
        if state.tx.is_none()
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            let (tx, task) = spawn_worker(&handle, self.inner.config.clone());
            state.tx = Some(tx);
            state.task = Some(task);
        }
        if let Some(ref tx) = state.tx {
            let _ = tx.try_send(span);
        }
    }

    pub async fn shutdown(&self) {
        if !self.inner.enabled {
            return;
        }
        let task = {
            let Ok(mut state) = self.inner.state.lock() else {
                return;
            };
            state.shutdown_called = true;
            let _ = state.tx.take();
            state.task.take()
        };
        if let Some(handle) = task {
            let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, handle).await;
        }
    }
}

fn spawn_worker(
    handle: &tokio::runtime::Handle,
    config: TelemetryConfig,
) -> (mpsc::Sender<GenAiSpan>, tokio::task::JoinHandle<()>) {
    let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
    let task = handle.spawn(run_export_loop(config, rx));
    (tx, task)
}

async fn run_export_loop(config: TelemetryConfig, mut rx: mpsc::Receiver<GenAiSpan>) {
    #[cfg(feature = "otel")]
    let http_client = config.otlp_endpoint.as_ref().and_then(|_| {
        reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            .build()
            .ok()
    });
    #[cfg(feature = "otel")]
    let traces_url = config.otlp_endpoint.as_deref().map(resolve_traces_url);

    let mut batch = Vec::with_capacity(MAX_BATCH_SIZE);

    while let Some(first) = rx.recv().await {
        batch.clear();
        batch.push(first);
        while batch.len() < MAX_BATCH_SIZE {
            match rx.try_recv() {
                Ok(span) => batch.push(span),
                Err(_) => break,
            }
        }
        #[cfg(feature = "otel")]
        flush_batch(&config, http_client.as_ref(), traces_url.as_deref(), &batch).await;
        #[cfg(not(feature = "otel"))]
        flush_batch_jsonl_only(&config, &batch).await;
    }
}

#[cfg(feature = "otel")]
async fn flush_batch(
    config: &TelemetryConfig,
    http_client: Option<&reqwest::Client>,
    traces_url: Option<&str>,
    batch: &[GenAiSpan],
) {
    if batch.is_empty() {
        return;
    }
    let payload = format_otlp_json(&config.service_name, batch);

    if let Some(ref path) = config.jsonl_path {
        let _ = append_jsonl(path, &payload).await;
    }

    if let (Some(client), Some(url)) = (http_client, traces_url) {
        let mut req = client.post(url).header("content-type", "application/json");
        for (key, val) in &config.otlp_headers {
            req = req.header(key.as_str(), val.as_str());
        }
        let _ = req.json(&payload).send().await;
    }
}

#[cfg(not(feature = "otel"))]
async fn flush_batch_jsonl_only(config: &TelemetryConfig, batch: &[GenAiSpan]) {
    if batch.is_empty() {
        return;
    }
    if let Some(ref path) = config.jsonl_path {
        let payload = format_otlp_json(&config.service_name, batch);
        let _ = append_jsonl(path, &payload).await;
    }
}

async fn append_jsonl(path: &Path, payload: &Value) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent).await?;
    }
    let mut line = serde_json::to_string(payload)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    line.push('\n');
    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .await?;
    file.write_all(line.as_bytes()).await?;
    file.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn sample_chat_span() -> GenAiSpan {
        GenAiSpan {
            trace_id: "0123456789abcdef0123456789abcdef".into(),
            span_id: "0123456789abcdef".into(),
            parent_span_id: Some("fedcba9876543210".into()),
            name: "chat claude-sonnet-5-5".into(),
            operation_name: "chat".into(),
            provider_name: Some("anthropic".into()),
            request_model: Some("claude-sonnet-5-5".into()),
            finish_reasons: vec!["end_turn".into()],
            input_tokens: Some(1200),
            output_tokens: Some(340),
            cache_read_tokens: Some(900),
            cache_write_tokens: Some(150),
            tool_name: None,
            tool_call_id: None,
            conversation_id: Some("assistant:user-42".into()),
            turn_id: Some("turn-abc".into()),
            cost_usd: Some(0.00425),
            is_error: false,
            error_type: None,
            error_message: None,
            start_time_unix_nano: 1_700_000_000_000_000_000,
            end_time_unix_nano: 1_700_000_001_500_000_000,
        }
    }

    fn sample_tool_span() -> GenAiSpan {
        GenAiSpan {
            trace_id: "0123456789abcdef0123456789abcdef".into(),
            span_id: "1111222233334444".into(),
            parent_span_id: Some("0123456789abcdef".into()),
            name: "execute_tool calendar_add".into(),
            operation_name: "execute_tool".into(),
            provider_name: None,
            request_model: None,
            finish_reasons: Vec::new(),
            input_tokens: None,
            output_tokens: None,
            cache_read_tokens: None,
            cache_write_tokens: None,
            tool_name: Some("calendar_add".into()),
            tool_call_id: Some("call_99".into()),
            conversation_id: Some("assistant:user-42".into()),
            turn_id: Some("turn-abc".into()),
            cost_usd: None,
            is_error: true,
            error_type: None,
            error_message: Some("permission denied".into()),
            start_time_unix_nano: 1_700_000_002_000_000_000,
            end_time_unix_nano: 1_700_000_002_250_000_000,
        }
    }

    fn attrs_map(span_json: &Value) -> HashMap<String, Value> {
        span_json["attributes"]
            .as_array()
            .expect("attributes array")
            .iter()
            .map(|a| {
                (
                    a["key"].as_str().expect("key").to_string(),
                    a["value"].clone(),
                )
            })
            .collect()
    }

    #[test]
    fn otlp_json_contains_exact_genai_semantic_convention_attributes() {
        let chat = sample_chat_span();
        let tool = sample_tool_span();
        let payload = format_otlp_json("borril-test", &[chat, tool]);

        let resource_spans = payload["resourceSpans"].as_array().expect("resourceSpans");
        assert_eq!(resource_spans.len(), 1);
        assert_eq!(
            resource_spans[0]["resource"]["attributes"][0],
            json!({ "key": "service.name", "value": { "stringValue": "borril-test" } })
        );

        let spans = resource_spans[0]["scopeSpans"][0]["spans"]
            .as_array()
            .expect("spans array");
        assert_eq!(spans.len(), 2);

        let chat_json = &spans[0];
        assert_eq!(chat_json["traceId"], "0123456789abcdef0123456789abcdef");
        assert_eq!(chat_json["spanId"], "0123456789abcdef");
        assert_eq!(chat_json["parentSpanId"], "fedcba9876543210");
        assert_eq!(chat_json["name"], "chat claude-sonnet-5-5");
        assert_eq!(chat_json["kind"], 3);
        assert_eq!(chat_json["status"]["code"], 1);

        let chat_attrs = attrs_map(chat_json);
        assert_eq!(
            chat_attrs["gen_ai.operation.name"],
            json!({ "stringValue": "chat" })
        );
        assert_eq!(
            chat_attrs["gen_ai.provider.name"],
            json!({ "stringValue": "anthropic" })
        );
        assert_eq!(
            chat_attrs["gen_ai.request.model"],
            json!({ "stringValue": "claude-sonnet-5-5" })
        );
        assert_eq!(
            chat_attrs["gen_ai.response.finish_reasons"],
            json!({ "arrayValue": { "values": [ { "stringValue": "end_turn" } ] } })
        );
        assert_eq!(
            chat_attrs["gen_ai.usage.input_tokens"],
            json!({ "intValue": "1200" })
        );
        assert_eq!(
            chat_attrs["gen_ai.usage.output_tokens"],
            json!({ "intValue": "340" })
        );
        assert_eq!(
            chat_attrs["gen_ai.usage.cache_read.input_tokens"],
            json!({ "intValue": "900" })
        );
        assert_eq!(
            chat_attrs["gen_ai.usage.cache_write.input_tokens"],
            json!({ "intValue": "150" })
        );
        assert_eq!(
            chat_attrs["gen_ai.conversation.id"],
            json!({ "stringValue": "assistant:user-42" })
        );
        assert_eq!(
            chat_attrs["borril.turn_id"],
            json!({ "stringValue": "turn-abc" })
        );
        assert_eq!(
            chat_attrs["borril.cost_usd"],
            json!({ "doubleValue": 0.00425 })
        );

        let tool_json = &spans[1];
        assert_eq!(tool_json["kind"], 1);
        assert_eq!(tool_json["status"]["code"], 2);
        assert_eq!(tool_json["status"]["message"], "permission denied");

        let tool_attrs = attrs_map(tool_json);
        assert_eq!(
            tool_attrs["gen_ai.operation.name"],
            json!({ "stringValue": "execute_tool" })
        );
        assert_eq!(
            tool_attrs["gen_ai.tool.name"],
            json!({ "stringValue": "calendar_add" })
        );
        assert_eq!(
            tool_attrs["gen_ai.tool.call.id"],
            json!({ "stringValue": "call_99" })
        );
        assert_eq!(
            tool_attrs["gen_ai.conversation.id"],
            json!({ "stringValue": "assistant:user-42" })
        );
        assert_eq!(
            tool_attrs["borril.turn_id"],
            json!({ "stringValue": "turn-abc" })
        );
        assert_eq!(
            tool_attrs["error.type"],
            json!({ "stringValue": "permission denied" })
        );
    }

    #[tokio::test]
    async fn jsonl_exporter_flushes_all_emitted_spans_on_shutdown() {
        let tmp_path = std::env::temp_dir().join(format!(
            "borril-otel-test-{}.jsonl",
            Uuid::new_v4().simple()
        ));
        let exporter = TelemetryExporter::new(TelemetryConfig {
            otlp_endpoint: None,
            otlp_headers: Vec::new(),
            jsonl_path: Some(tmp_path.clone()),
            service_name: "borril-jsonl-test".into(),
        });
        assert!(exporter.is_enabled());

        exporter.emit(sample_chat_span());
        exporter.emit(sample_tool_span());
        exporter.shutdown().await;

        let content = tokio::fs::read_to_string(&tmp_path)
            .await
            .expect("jsonl file created");
        let _ = tokio::fs::remove_file(&tmp_path).await;

        let mut exported_names = Vec::new();
        for line in content.lines() {
            let doc: Value = serde_json::from_str(line).expect("valid OTLP JSON line");
            assert_eq!(
                doc["resourceSpans"][0]["resource"]["attributes"][0]["value"]["stringValue"],
                "borril-jsonl-test"
            );
            for span in doc["resourceSpans"][0]["scopeSpans"][0]["spans"]
                .as_array()
                .expect("spans array")
            {
                exported_names.push(span["name"].as_str().expect("span name").to_string());
            }
        }
        assert_eq!(
            exported_names,
            vec!["chat claude-sonnet-5-5", "execute_tool calendar_add"]
        );
    }

    #[tokio::test]
    async fn disabled_exporter_is_clean_noop() {
        let exporter = TelemetryExporter::disabled();
        assert!(!exporter.is_enabled());
        exporter.emit(sample_chat_span());
        exporter.shutdown().await;
    }

    #[test]
    fn helpers_generate_valid_ids_urls_and_headers() {
        assert_eq!(new_trace_id().len(), 32);
        assert_eq!(new_span_id().len(), 16);
        assert_eq!(trace_id_from_seed("turn-1"), trace_id_from_seed("turn-1"));
        assert_eq!(trace_id_from_seed("turn-1").len(), 32);
        assert_ne!(trace_id_from_seed("turn-1"), trace_id_from_seed("turn-2"));

        assert_eq!(
            resolve_traces_url("http://localhost:4318"),
            "http://localhost:4318/v1/traces"
        );
        assert_eq!(
            resolve_traces_url("http://localhost:4318/"),
            "http://localhost:4318/v1/traces"
        );
        assert_eq!(
            resolve_traces_url("https://otel.example.com/v1/traces"),
            "https://otel.example.com/v1/traces"
        );

        assert_eq!(
            parse_otlp_headers("Authorization=Bearer tok, x-custom = val=1 "),
            vec![
                ("Authorization".to_string(), "Bearer tok".to_string()),
                ("x-custom".to_string(), "val=1".to_string()),
            ]
        );
    }
}
