use super::{
    LEGACY_VERSION, LEGACY_VERSIONS, MAX_MESSAGE_BYTES, MODERN_VERSION, McpError,
    check_legacy_initialized, client_info, header_safe, protocol, response_value,
};
use borril_providers::HttpTransportConfig;
use borril_providers::http_common::http_client_builder_for;
use borril_providers::sse::SseParser;
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use reqwest::{StatusCode, Url};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::Mutex;
use tokio::time::{Duration, Instant, timeout_at};
use tokio_util::sync::CancellationToken;

const SESSION_HEADER: &str = "mcp-session-id";
const MODERN_ERRORS: [i64; 3] = [-32020, -32021, -32022];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Era {
    Modern,
    Legacy,
}

struct Legacy {
    session_id: Option<String>,
    version: String,
}

pub(super) struct HttpSession {
    client: reqwest::Client,
    url: Url,
    headers: HeaderMap,
    era: Era,
    legacy: Mutex<Legacy>,
    next_id: AtomicU64,
}

struct Reply {
    status: StatusCode,
    session_id: Option<String>,
    message: Option<Value>,
}

impl HttpSession {
    pub(super) async fn open(
        url: &str,
        headers: &BTreeMap<String, String>,
        deadline: Instant,
    ) -> Result<Self, McpError> {
        let url = Url::parse(url).map_err(|e| McpError::Configuration(e.to_string()))?;
        let mut header_map = HeaderMap::new();
        for (name, value) in headers {
            header_map.insert(
                HeaderName::from_bytes(name.as_bytes())
                    .map_err(|e| McpError::Configuration(e.to_string()))?,
                HeaderValue::from_str(value).map_err(|e| McpError::Configuration(e.to_string()))?,
            );
        }
        let client = http_client_builder_for(&HttpTransportConfig::default(), url.as_str())
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| McpError::Http(e.to_string()))?;
        let mut session = Self {
            client,
            url,
            headers: header_map,
            era: Era::Modern,
            legacy: Mutex::new(Legacy {
                session_id: None,
                version: LEGACY_VERSION.into(),
            }),
            next_id: AtomicU64::new(1),
        };
        let cancel = CancellationToken::new();
        let id = session.next_id();
        let body = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "server/discover",
            "params": {"_meta": modern_meta()},
        });
        let reply = session
            .post(
                &body,
                session.modern_headers("server/discover", None, &[]),
                deadline,
                &cancel,
            )
            .await?;
        let modern_error = reply
            .message
            .as_ref()
            .and_then(|m| m.pointer("/error/code"))
            .and_then(Value::as_i64)
            .filter(|code| MODERN_ERRORS.contains(code));
        let legacy_error = reply.status.is_success()
            && modern_error.is_none()
            && reply
                .message
                .as_ref()
                .is_some_and(|m| m.get("error").is_some());
        if let Some(code) = modern_error {
            let supported: Vec<String> = reply
                .message
                .as_ref()
                .and_then(|m| m.pointer("/error/data/supported"))
                .and_then(Value::as_array)
                .map(|v| {
                    v.iter()
                        .filter_map(Value::as_str)
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default();
            if code != -32022
                || !supported
                    .iter()
                    .any(|v| LEGACY_VERSIONS.contains(&v.as_str()))
            {
                return Err(response_value(reply.message.unwrap_or(Value::Null))
                    .err()
                    .unwrap_or_else(|| protocol("server rejected server/discover")));
            }
        } else if reply.status.is_success() && !legacy_error {
            let result = response_value(
                reply
                    .message
                    .ok_or_else(|| protocol("server/discover returned no response"))?,
            )?;
            let versions: Vec<&str> = result
                .get("supportedVersions")
                .and_then(Value::as_array)
                .map(|v| v.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            if versions.contains(&MODERN_VERSION) {
                if !result
                    .pointer("/capabilities/tools")
                    .is_some_and(Value::is_object)
                {
                    return Err(protocol("server did not advertise tools capability"));
                }
                return Ok(session);
            }
            if !versions.iter().any(|v| LEGACY_VERSIONS.contains(v)) {
                return Err(protocol(format!(
                    "server supports none of Borril's protocol versions: {versions:?}"
                )));
            }
        } else if !legacy_error
            && !matches!(
                reply.status,
                StatusCode::BAD_REQUEST | StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
            )
        {
            return Err(status_error(reply.status, reply.message.as_ref()));
        }
        session.era = Era::Legacy;
        session.initialize(deadline).await?;
        Ok(session)
    }

    fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    fn modern_headers(
        &self,
        method: &str,
        name: Option<&str>,
        params: &[(String, String)],
    ) -> HeaderMap {
        let mut headers = HeaderMap::new();
        insert(&mut headers, "mcp-protocol-version", MODERN_VERSION);
        insert(&mut headers, "mcp-method", &header_safe(method));
        if let Some(name) = name {
            insert(&mut headers, "mcp-name", &header_safe(name));
        }
        for (header, value) in params {
            insert(&mut headers, header, value);
        }
        headers
    }

    async fn legacy_headers(&self) -> HeaderMap {
        let legacy = self.legacy.lock().await;
        let mut headers = HeaderMap::new();
        insert(&mut headers, "mcp-protocol-version", &legacy.version);
        if let Some(id) = &legacy.session_id {
            insert(&mut headers, SESSION_HEADER, id);
        }
        headers
    }

    async fn initialize(&self, deadline: Instant) -> Result<(), McpError> {
        let cancel = CancellationToken::new();
        let body = json!({
            "jsonrpc": "2.0",
            "id": self.next_id(),
            "method": "initialize",
            "params": {
                "protocolVersion": LEGACY_VERSION,
                "capabilities": {},
                "clientInfo": client_info()
            }
        });
        let reply = self
            .post(&body, HeaderMap::new(), deadline, &cancel)
            .await?;
        if !reply.status.is_success() {
            return Err(status_error(reply.status, reply.message.as_ref()));
        }
        let initialized = response_value(
            reply
                .message
                .ok_or_else(|| protocol("initialize returned no response"))?,
        )?;
        let version = check_legacy_initialized(&initialized)?;
        if let Some(id) = &reply.session_id
            && !id.bytes().all(|b| (0x21..=0x7e).contains(&b))
        {
            return Err(protocol("session ID has characters outside visible ASCII"));
        }
        {
            let mut legacy = self.legacy.lock().await;
            legacy.session_id = reply.session_id;
            legacy.version = version;
        }
        let notified = self
            .post(
                &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
                self.legacy_headers().await,
                deadline,
                &cancel,
            )
            .await?;
        if !notified.status.is_success() {
            return Err(status_error(notified.status, notified.message.as_ref()));
        }
        Ok(())
    }

    pub(super) async fn request(
        &self,
        method: &str,
        params: Value,
        param_headers: &[(String, String)],
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> Result<Value, McpError> {
        let mut retried = false;
        loop {
            let id = self.next_id();
            let (body, headers) = match self.era {
                Era::Modern => {
                    let mut params = params.clone();
                    if let Some(object) = params.as_object_mut() {
                        let meta = object.entry("_meta").or_insert_with(|| json!({}));
                        if let (Some(meta), Value::Object(extra)) =
                            (meta.as_object_mut(), modern_meta())
                        {
                            meta.extend(extra);
                        }
                    }
                    let name = params.get("name").and_then(Value::as_str).map(String::from);
                    let headers = self.modern_headers(
                        method,
                        if method == "tools/call" {
                            name.as_deref()
                        } else {
                            None
                        },
                        param_headers,
                    );
                    (
                        json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
                        headers,
                    )
                }
                Era::Legacy => (
                    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
                    self.legacy_headers().await,
                ),
            };
            let had_session = headers.contains_key(SESSION_HEADER);
            let reply = match self.post(&body, headers, deadline, cancel).await {
                Err(error @ (McpError::Cancelled | McpError::Timeout)) => {
                    if self.era == Era::Legacy {
                        self.cancel_legacy(id, &error).await;
                    }
                    return Err(error);
                }
                other => other?,
            };
            if self.era == Era::Legacy
                && reply.status == StatusCode::NOT_FOUND
                && had_session
                && !retried
            {
                retried = true;
                self.legacy.lock().await.session_id = None;
                self.initialize(deadline).await?;
                continue;
            }
            if !reply.status.is_success() {
                return Err(match reply.message {
                    Some(message) if message.get("error").is_some() => response_value(message)
                        .err()
                        .unwrap_or_else(|| status_error(reply.status, None)),
                    message => status_error(reply.status, message.as_ref()),
                });
            }
            let message = reply
                .message
                .ok_or_else(|| protocol("server returned no response to a request"))?;
            if message.get("id").and_then(Value::as_u64) != Some(id) {
                return Err(protocol("response ID does not match the pending request"));
            }
            return response_value(message);
        }
    }

    async fn cancel_legacy(&self, id: u64, error: &McpError) {
        let reason = if matches!(error, McpError::Timeout) {
            "request timeout"
        } else {
            "request cancelled"
        };
        let body = json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": id, "reason": reason}});
        let headers = self.legacy_headers().await;
        let request = self
            .client
            .post(self.url.clone())
            .headers(self.headers.clone())
            .headers(headers)
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json, text/event-stream")
            .json(&body);
        let _ = tokio::time::timeout(Duration::from_millis(500), request.send()).await;
    }

    pub(super) async fn close(&self) {
        if self.era != Era::Legacy {
            return;
        }
        let Some(id) = self.legacy.lock().await.session_id.take() else {
            return;
        };
        let request = self
            .client
            .delete(self.url.clone())
            .headers(self.headers.clone())
            .header(SESSION_HEADER, id);
        let _ = tokio::time::timeout(Duration::from_secs(1), request.send()).await;
    }

    async fn post(
        &self,
        body: &Value,
        headers: HeaderMap,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> Result<Reply, McpError> {
        let bytes = serde_json::to_vec(body)?;
        if bytes.len() >= MAX_MESSAGE_BYTES {
            return Err(protocol("outbound message exceeds the byte limit"));
        }
        let expected = body.get("id").cloned();
        let work = async {
            let response = self
                .client
                .post(self.url.clone())
                .headers(self.headers.clone())
                .headers(headers)
                .header(CONTENT_TYPE, "application/json")
                .header(ACCEPT, "application/json, text/event-stream")
                .body(bytes)
                .send()
                .await
                .map_err(|e| McpError::Http(e.without_url().to_string()))?;
            let status = response.status();
            let session_id = response
                .headers()
                .get(SESSION_HEADER)
                .and_then(|v| v.to_str().ok())
                .map(String::from);
            if status.is_redirection() {
                return Err(McpError::Http(format!(
                    "server answered {status}; redirects are not followed"
                )));
            }
            let event_stream = response
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.starts_with("text/event-stream"));
            let message = if status == StatusCode::ACCEPTED {
                None
            } else if event_stream {
                self.read_events(response, expected.as_ref()).await?
            } else {
                read_json(response).await?
            };
            Ok(Reply {
                status,
                session_id,
                message,
            })
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(McpError::Cancelled),
            result = timeout_at(deadline, work) => result.unwrap_or(Err(McpError::Timeout)),
        }
    }

    async fn read_events(
        &self,
        mut response: reqwest::Response,
        expected: Option<&Value>,
    ) -> Result<Option<Value>, McpError> {
        let mut parser = SseParser::with_max_event_bytes(MAX_MESSAGE_BYTES);
        loop {
            let chunk = response
                .chunk()
                .await
                .map_err(|e| McpError::Http(e.without_url().to_string()))?;
            let ended = chunk.is_none();
            let events = match chunk {
                Some(chunk) => parser
                    .push_checked(&chunk)
                    .map_err(|_| protocol("inbound frame exceeds the byte limit"))?,
                None => parser.finish(),
            };
            for event in events {
                if event.data.trim().is_empty() {
                    continue;
                }
                let message: Value = serde_json::from_str(&event.data)?;
                if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
                    return Err(protocol("received a non-JSON-RPC 2.0 frame"));
                }
                let is_response = message.get("result").is_some() || message.get("error").is_some();
                if is_response && message.get("method").is_none() {
                    if expected.is_none() || message.get("id") == expected {
                        return Ok(Some(message));
                    }
                    continue;
                }
                if let (Some(id), Some(method)) = (message.get("id"), message.get("method"))
                    && self.era == Era::Legacy
                {
                    self.answer_server_request(id.clone(), method.as_str() == Some("ping"))
                        .await;
                }
            }
            if ended {
                return Err(protocol("event stream ended before the response"));
            }
        }
    }

    async fn answer_server_request(&self, id: Value, ping: bool) {
        let body = if ping {
            json!({"jsonrpc": "2.0", "id": id, "result": {}})
        } else {
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "Method not found"}})
        };
        let headers = self.legacy_headers().await;
        let request = self
            .client
            .post(self.url.clone())
            .headers(self.headers.clone())
            .headers(headers)
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json, text/event-stream")
            .json(&body);
        let _ = tokio::time::timeout(Duration::from_millis(500), request.send()).await;
    }
}

async fn read_json(mut response: reqwest::Response) -> Result<Option<Value>, McpError> {
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| McpError::Http(e.without_url().to_string()))?
    {
        if body.len() + chunk.len() > MAX_MESSAGE_BYTES {
            return Err(protocol("inbound frame exceeds the byte limit"));
        }
        body.extend_from_slice(&chunk);
    }
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    match serde_json::from_slice::<Value>(&body) {
        Ok(message) if message.get("jsonrpc").and_then(Value::as_str) == Some("2.0") => {
            Ok(Some(message))
        }
        _ => Ok(None),
    }
}

fn modern_meta() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": MODERN_VERSION,
        "io.modelcontextprotocol/clientInfo": client_info(),
        "io.modelcontextprotocol/clientCapabilities": {},
    })
}

fn insert(headers: &mut HeaderMap, name: &str, value: &str) {
    if let (Ok(name), Ok(value)) = (
        HeaderName::from_bytes(name.as_bytes()),
        HeaderValue::from_str(value),
    ) {
        headers.insert(name, value);
    }
}

fn status_error(status: StatusCode, message: Option<&Value>) -> McpError {
    match message.and_then(|m| m.get("error")) {
        Some(error) => McpError::Http(format!("server answered {status}: {error}")),
        None => McpError::Http(format!("server answered {status}")),
    }
}
