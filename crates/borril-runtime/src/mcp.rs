use crate::typed_tool::tool_spec_of;
use crate::{
    ApprovalPolicy, BorrilRuntime, RuntimeBuilder, Tool, ToolCx, ToolEffect, ToolError, ToolOutput,
};
use async_trait::async_trait;
use borril_kernel::{ToolSpec, TrustLevel};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, timeout, timeout_at};
use tokio_util::sync::CancellationToken;

const MCP_VERSION: &str = "2025-11-25";
const SUPPORTED_VERSIONS: [&str; 4] = [MCP_VERSION, "2025-06-18", "2025-03-26", "2024-11-05"];
const MAX_MESSAGE_BYTES: usize = 1024 * 1024;
const MAX_TOOL_PAGES: usize = 32;
const MAX_QUEUED_CALLS: usize = 16;

#[derive(Clone, Debug)]
pub struct McpToolPolicy {
    pub effect: ToolEffect,
    pub approval: ApprovalPolicy,
}

impl McpToolPolicy {
    pub fn read_only() -> Self {
        Self {
            effect: ToolEffect::ReadOnly,
            approval: ApprovalPolicy::Never,
        }
    }
}

impl Default for McpToolPolicy {
    fn default() -> Self {
        Self {
            effect: ToolEffect::Mutating,
            approval: ApprovalPolicy::Always,
        }
    }
}

#[derive(Clone)]
pub struct McpStdioConfig {
    pub namespace: String,
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub current_dir: Option<PathBuf>,
    pub env: BTreeMap<OsString, OsString>,
    pub inherit_stderr: bool,
    pub request_timeout: Duration,
    pub tools: BTreeMap<String, McpToolPolicy>,
}

impl McpStdioConfig {
    pub fn new(namespace: impl Into<String>, program: impl Into<PathBuf>) -> Self {
        Self {
            namespace: namespace.into(),
            program: program.into(),
            args: Vec::new(),
            current_dir: None,
            env: BTreeMap::new(),
            inherit_stderr: false,
            request_timeout: Duration::from_secs(15),
            tools: BTreeMap::new(),
        }
    }

    pub fn allow_tool(mut self, name: impl Into<String>, policy: McpToolPolicy) -> Self {
        self.tools.insert(name.into(), policy);
        self
    }
}

#[derive(Debug, Error)]
pub enum McpError {
    #[error("invalid MCP configuration: {0}")]
    Configuration(String),
    #[error("MCP stdio error: {0}")]
    Io(#[from] io::Error),
    #[error("MCP JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("MCP protocol error: {0}")]
    Protocol(String),
    #[error("MCP server returned error {code}: {message}")]
    Remote { code: i64, message: String },
    #[error("MCP request timed out")]
    Timeout,
    #[error("MCP request was cancelled")]
    Cancelled,
    #[error("MCP request queue is full")]
    Busy,
    #[error("MCP connection is closed")]
    Closed,
}

#[derive(Clone)]
pub struct McpStdioClient {
    tools: Vec<McpTool>,
    transport: Transport,
}

impl McpStdioClient {
    pub async fn connect(config: McpStdioConfig) -> Result<Self, McpError> {
        if config.namespace.is_empty()
            || !config.namespace.bytes().all(is_tool_name_byte)
            || config.namespace.len() > 32
            || config.namespace.contains("__")
            || config.namespace.ends_with('_')
        {
            return Err(McpError::Configuration(
                "namespace must contain 1–32 ASCII letters, digits, hyphens or underscores, without consecutive or trailing underscores".into(),
            ));
        }
        if config.program.as_os_str().is_empty() || config.request_timeout.is_zero() {
            return Err(McpError::Configuration(
                "program and nonzero request_timeout are required".into(),
            ));
        }
        if config.tools.values().any(|policy| {
            !matches!(policy.effect, ToolEffect::ReadOnly)
                && policy.approval != ApprovalPolicy::Always
        }) {
            return Err(McpError::Configuration(
                "mutable MCP tools require ApprovalPolicy::Always".into(),
            ));
        }

        let mut connection = Connection::spawn(&config)?;
        let cancelled = CancellationToken::new();
        let deadline = Instant::now() + config.request_timeout;
        let initialized = connection
            .request(
                "initialize",
                json!({
                    "protocolVersion": MCP_VERSION,
                    "capabilities": {},
                    "clientInfo": {"name": "borril", "version": env!("CARGO_PKG_VERSION")}
                }),
                deadline,
                &cancelled,
            )
            .await?;
        let version = initialized
            .get("protocolVersion")
            .and_then(Value::as_str)
            .ok_or_else(|| protocol("missing negotiated protocol version"))?;
        if !SUPPORTED_VERSIONS.contains(&version) {
            return Err(protocol(format!(
                "unsupported negotiated protocol version {version}"
            )));
        }
        if !initialized
            .pointer("/capabilities/tools")
            .is_some_and(Value::is_object)
        {
            return Err(protocol("server did not advertise tools capability"));
        }
        connection
            .write(
                json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
                deadline,
            )
            .await?;

        let mut pending = config.tools;
        let mut selected = Vec::new();
        let mut aliases = HashSet::new();
        let mut seen_cursors = HashSet::new();
        let mut cursor = None;
        for _ in 0..MAX_TOOL_PAGES {
            let params = cursor
                .as_ref()
                .map_or_else(|| json!({}), |input| json!({"cursor": input}));
            let page: ToolPage = serde_json::from_value(
                connection
                    .request("tools/list", params, deadline, &cancelled)
                    .await?,
            )?;
            for tool in page.tools {
                let Some(policy) = pending.remove(&tool.name) else {
                    continue;
                };
                let alias = qualified_name(&config.namespace, &tool.name)?;
                if !aliases.insert(alias.clone()) {
                    return Err(McpError::Configuration(format!(
                        "tool name collision for {alias}"
                    )));
                }
                if tool.schema.get("type").and_then(Value::as_str) != Some("object") {
                    return Err(protocol(format!(
                        "tool {} does not declare an object inputSchema",
                        tool.name
                    )));
                }
                selected.push((alias, tool, policy));
            }
            let Some(next) = page.next_cursor else {
                cursor = None;
                break;
            };
            if next.is_empty() || !seen_cursors.insert(next.clone()) {
                return Err(protocol("invalid or repeated MCP tools/list cursor"));
            }
            cursor = Some(next);
        }
        if cursor.is_some() {
            return Err(protocol("MCP tools/list exceeded the page limit"));
        }
        if !pending.is_empty() {
            return Err(McpError::Configuration(format!(
                "server did not list configured tools: {}",
                pending
                    .keys()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
        selected.sort_by(|a, b| a.0.cmp(&b.0));

        let (requests, inbox) = mpsc::channel(MAX_QUEUED_CALLS);
        let shutdown = CancellationToken::new();
        tokio::spawn(connection.serve(inbox, shutdown.clone()));
        let transport = Transport {
            requests,
            shutdown,
            timeout: config.request_timeout,
        };
        let tools = selected
            .into_iter()
            .map(|(alias, tool, policy)| McpTool {
                alias,
                tool,
                policy,
                transport: transport.clone(),
            })
            .collect();
        Ok(Self { tools, transport })
    }

    pub fn tool_specs(&self) -> Vec<ToolSpec> {
        self.tools.iter().map(tool_spec_of).collect()
    }

    pub fn add_to_builder(&self, builder: RuntimeBuilder) -> RuntimeBuilder {
        self.tools
            .iter()
            .cloned()
            .fold(builder, RuntimeBuilder::tool)
    }

    pub async fn register_tools(&self, runtime: &BorrilRuntime) -> Vec<ToolSpec> {
        let mut specs = Vec::with_capacity(self.tools.len());
        for tool in &self.tools {
            specs.push(runtime.register_typed_tool(tool.clone()).await);
        }
        specs
    }

    pub fn close(&self) {
        self.transport.shutdown.cancel();
    }
}

#[derive(Clone, Deserialize)]
struct RemoteTool {
    name: String,
    description: Option<String>,
    #[serde(rename = "inputSchema")]
    schema: Value,
}

#[derive(Deserialize)]
struct ToolPage {
    tools: Vec<RemoteTool>,
    #[serde(rename = "nextCursor")]
    next_cursor: Option<String>,
}

fn is_tool_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')
}

fn qualified_name(namespace: &str, remote: &str) -> Result<String, McpError> {
    if remote.is_empty()
        || !remote
            .bytes()
            .all(|byte| is_tool_name_byte(byte) || byte == b'.')
    {
        return Err(McpError::Configuration(format!(
            "unsupported MCP name {remote:?}"
        )));
    }
    let alias = format!("mcp__{}__{}", namespace, remote.replace('.', "_"));
    if alias.len() > 64 {
        return Err(McpError::Configuration(format!(
            "qualified tool name is longer than 64 bytes: {alias}"
        )));
    }
    Ok(alias)
}

#[derive(Clone)]
struct McpTool {
    alias: String,
    tool: RemoteTool,
    policy: McpToolPolicy,
    transport: Transport,
}

#[async_trait]
impl Tool for McpTool {
    type Args = Value;

    fn name(&self) -> &str {
        &self.alias
    }

    fn description(&self) -> &str {
        self.tool
            .description
            .as_deref()
            .unwrap_or(self.tool.name.as_str())
    }

    fn parameters(&self) -> Value {
        self.tool.schema.clone()
    }

    fn effect(&self) -> ToolEffect {
        self.policy.effect.clone()
    }

    fn approval(&self) -> ApprovalPolicy {
        self.policy.approval
    }

    fn trust(&self) -> TrustLevel {
        TrustLevel::UntrustedExternal
    }

    async fn call(&self, args: Value, cx: ToolCx) -> Result<ToolOutput, ToolError> {
        let mut result = self
            .transport
            .call(&self.tool.name, args, &cx.cancel)
            .await
            .map_err(|error| ToolError::model(error.to_string()))?;
        let failure = match result.get("isError") {
            None => false,
            Some(value) => value
                .as_bool()
                .ok_or_else(|| ToolError::model("MCP result isError must be a boolean"))?,
        };
        let content = result
            .get("content")
            .filter(|value| value.is_array())
            .ok_or_else(|| ToolError::model("MCP tool result must contain a content array"))?;
        if failure {
            return Err(ToolError::model(format!("MCP tool failed: {content}")));
        }
        if let Some(object) = result.as_object_mut() {
            object.remove("_meta");
        }
        Ok(ToolOutput::json(result))
    }
}

#[derive(Clone)]
struct Transport {
    requests: mpsc::Sender<Call>,
    shutdown: CancellationToken,
    timeout: Duration,
}

struct Call {
    params: Value,
    deadline: Instant,
    cancel: CancellationToken,
    reply: oneshot::Sender<Result<Value, McpError>>,
}

impl Transport {
    async fn call(
        &self,
        name: &str,
        args: Value,
        cancel: &CancellationToken,
    ) -> Result<Value, McpError> {
        if self.shutdown.is_cancelled() {
            return Err(McpError::Closed);
        }
        if cancel.is_cancelled() {
            return Err(McpError::Cancelled);
        }
        let deadline = Instant::now() + self.timeout;
        let (reply, result) = oneshot::channel();
        let abandoned = CancellationToken::new();
        let _guard = abandoned.clone().drop_guard();
        self.requests
            .try_send(Call {
                params: json!({"name": name, "arguments": args}),
                deadline,
                cancel: abandoned,
                reply,
            })
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => McpError::Busy,
                mpsc::error::TrySendError::Closed(_) => McpError::Closed,
            })?;
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(McpError::Cancelled),
            result = timeout_at(deadline, result) => match result {
                Ok(Ok(value)) => value,
                Ok(Err(_)) => Err(McpError::Closed),
                Err(_) => Err(McpError::Timeout),
            },
        }
    }
}

struct Connection {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    partial: Vec<u8>,
    next_id: u64,
    usable: bool,
}

impl Connection {
    fn spawn(config: &McpStdioConfig) -> Result<Self, McpError> {
        let mut command = Command::new(&config.program);
        command
            .args(&config.args)
            .env_clear()
            .envs(&config.env)
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(if config.inherit_stderr {
                Stdio::inherit()
            } else {
                Stdio::null()
            });
        if let Some(directory) = &config.current_dir {
            command.current_dir(directory);
        }
        let mut child = command.spawn()?;
        let input = child
            .stdin
            .take()
            .ok_or_else(|| protocol("missing subprocess stdin"))?;
        let output = child
            .stdout
            .take()
            .ok_or_else(|| protocol("missing subprocess stdout"))?;
        Ok(Self {
            child,
            input,
            output: BufReader::new(output),
            partial: Vec::new(),
            next_id: 1,
            usable: true,
        })
    }

    async fn serve(mut self, mut inbox: mpsc::Receiver<Call>, shutdown: CancellationToken) {
        loop {
            let call = tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                call = inbox.recv() => match call {
                    Some(call) => call,
                    None => break,
                },
                received = self.read() => {
                    let Ok(message) = received else { break };
                    let deadline = Instant::now() + Duration::from_millis(250);
                    match self.service_server_message(&message, deadline).await {
                        Ok(true) => continue,
                        Ok(false) if message.get("id").and_then(Value::as_u64)
                            .is_some_and(|id| id < self.next_id) => continue,
                        _ => break,
                    }
                }
            };
            let result = tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                result = self.request("tools/call", call.params, call.deadline, &call.cancel) => result,
            };
            let _ = call.reply.send(result);
            if !self.usable {
                break;
            }
        }
        inbox.close();
        drop(inbox);
        drop(self.input);
        if timeout(Duration::from_millis(250), self.child.wait())
            .await
            .is_err()
        {
            let _ = self.child.kill().await;
        }
    }

    async fn request(
        &mut self,
        method: &str,
        params: Value,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> Result<Value, McpError> {
        if cancel.is_cancelled() {
            return Err(McpError::Cancelled);
        }
        if Instant::now() >= deadline {
            return Err(McpError::Timeout);
        }
        let id = self.next_id;
        self.next_id = self
            .next_id
            .checked_add(1)
            .ok_or_else(|| protocol("request ID space exhausted"))?;
        self.write(
            json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
            deadline,
        )
        .await?;
        loop {
            let received = tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(McpError::Cancelled),
                message = timeout_at(deadline, self.read()) => match message {
                    Ok(message) => message,
                    Err(_) => Err(McpError::Timeout),
                }
            };
            let message = match received {
                Ok(message) => message,
                Err(error @ (McpError::Cancelled | McpError::Timeout)) => {
                    let reason = if matches!(error, McpError::Timeout) {
                        "request timeout"
                    } else {
                        "request cancelled"
                    };
                    if method != "initialize" {
                        let _ = self.write(
                            json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": id, "reason": reason}}),
                            Instant::now() + Duration::from_millis(100),
                        ).await;
                    }
                    return Err(error);
                }
                Err(error) => {
                    self.usable = false;
                    return Err(error);
                }
            };
            if self.service_server_message(&message, deadline).await? {
                continue;
            }
            match message.get("id").and_then(Value::as_u64) {
                Some(received_id) if received_id < id => continue,
                Some(received_id) if received_id == id => return response_value(message),
                _ => {
                    self.usable = false;
                    return Err(protocol("response ID does not match the pending request"));
                }
            }
        }
    }

    async fn service_server_message(
        &mut self,
        message: &Value,
        deadline: Instant,
    ) -> Result<bool, McpError> {
        let Some(method) = message.get("method") else {
            return Ok(false);
        };
        let Some(method) = method.as_str() else {
            self.usable = false;
            return Err(protocol("server message method must be a string"));
        };
        if let Some(id) = message.get("id") {
            if !id.is_string() && id.as_i64().is_none() && id.as_u64().is_none() {
                self.usable = false;
                return Err(protocol("server request ID must be an integer or a string"));
            }
            let response = if method == "ping" {
                json!({"jsonrpc": "2.0", "id": id, "result": {}})
            } else {
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "Method not found"}})
            };
            self.write(response, deadline).await?;
        }
        Ok(true)
    }

    async fn write(&mut self, value: Value, deadline: Instant) -> Result<(), McpError> {
        let mut bytes = serde_json::to_vec(&value)?;
        if bytes.len() >= MAX_MESSAGE_BYTES {
            return Err(protocol("outbound frame exceeds the byte limit"));
        }
        bytes.push(b'\n');
        let written = timeout_at(deadline, async {
            self.input.write_all(&bytes).await?;
            self.input.flush().await
        })
        .await;
        match written {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => {
                self.usable = false;
                Err(error.into())
            }
            Err(_) => {
                self.usable = false;
                Err(McpError::Timeout)
            }
        }
    }

    async fn read(&mut self) -> Result<Value, McpError> {
        loop {
            let chunk = self.output.fill_buf().await?;
            if chunk.is_empty() {
                return Err(McpError::Closed);
            }
            let newline = chunk.iter().position(|byte| *byte == b'\n');
            let length = newline.map_or(chunk.len(), |index| index + 1);
            if self.partial.len() + length > MAX_MESSAGE_BYTES {
                return Err(protocol("inbound frame exceeds the byte limit"));
            }
            self.partial.extend_from_slice(&chunk[..length]);
            self.output.consume(length);
            if newline.is_some() {
                let message: Value = serde_json::from_slice(&self.partial)?;
                self.partial.clear();
                if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
                    return Err(protocol("received a non-JSON-RPC 2.0 frame"));
                }
                return Ok(message);
            }
        }
    }
}

fn response_value(message: Value) -> Result<Value, McpError> {
    match (message.get("result"), message.get("error")) {
        (Some(value), None) => Ok(value.clone()),
        (None, Some(error)) => {
            let code = error
                .get("code")
                .and_then(Value::as_i64)
                .ok_or_else(|| protocol("invalid JSON-RPC error code"))?;
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .ok_or_else(|| protocol("invalid JSON-RPC error message"))?;
            Err(McpError::Remote {
                code,
                message: message.into(),
            })
        }
        _ => Err(protocol(
            "response must have exactly one of result or error",
        )),
    }
}

fn protocol(message: impl Into<String>) -> McpError {
    McpError::Protocol(message.into())
}
