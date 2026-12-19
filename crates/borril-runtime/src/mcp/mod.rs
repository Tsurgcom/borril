//! Clients for Model Context Protocol servers, over stdio or streamable HTTP.

mod http;
mod stdio;

use crate::typed_tool::tool_spec_of;
use crate::{
    BorrilRuntime, Permission, Plugin, PluginRegistrar, RuntimeBuilder, Tool, ToolCx, ToolEffect,
    ToolError, ToolOutput,
};
use async_trait::async_trait;
use borril_kernel::{ContentPart, ToolSpec, TrustLevel};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;
use tokio::sync::Mutex;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

const LEGACY_VERSION: &str = "2025-11-25";
const MODERN_VERSION: &str = "2026-07-28";
const LEGACY_VERSIONS: [&str; 4] = [LEGACY_VERSION, "2025-06-18", "2025-03-26", "2024-11-05"];
const MAX_MESSAGE_BYTES: usize = 1024 * 1024;
const MAX_TOOL_PAGES: usize = 32;
const MAX_QUEUED_CALLS: usize = 16;
const RECONNECT_BACKOFF: Duration = Duration::from_secs(1);

/// How Borril treats one tool of an MCP server: whether it changes anything and whether its
/// calls need approval.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpToolPolicy {
    /// Whether the tool only reads. A mutating tool must use [`Permission::Ask`].
    pub effect: ToolEffect,
    /// When a call needs approval.
    pub permission: Permission,
}

impl McpToolPolicy {
    /// Returns the policy for a tool that only reads: it runs in parallel without approval.
    pub fn read_only() -> Self {
        Self {
            effect: ToolEffect::ReadOnly,
            permission: Permission::Allow,
        }
    }
}

impl Default for McpToolPolicy {
    fn default() -> Self {
        Self {
            effect: ToolEffect::Mutating,
            permission: Permission::Ask,
        }
    }
}

/// How Borril reaches an MCP server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpTransport {
    /// A subprocess that speaks newline-delimited JSON-RPC on its stdin and stdout.
    Stdio {
        /// The program to run.
        program: PathBuf,
        /// Its arguments.
        args: Vec<OsString>,
        /// Its working directory, or the host's when `None`.
        current_dir: Option<PathBuf>,
        /// Its whole environment: nothing else from the host's environment is passed on.
        env: BTreeMap<OsString, OsString>,
        /// Whether its stderr goes to the host's stderr instead of being discarded.
        inherit_stderr: bool,
    },
    /// A server at an `http` or `https` URL that speaks the streamable HTTP transport.
    Http {
        /// The MCP endpoint.
        url: String,
        /// Headers sent with every request, such as `Authorization`.
        headers: BTreeMap<String, String>,
    },
}

/// One MCP server: how to reach it, which of its tools agents get, and whether its output is
/// trusted.
///
/// Only the tools named with [`allow_tool`](Self::allow_tool) are exposed, as
/// `mcp__NAMESPACE__TOOL`, so permission rules such as `mcp__github__*=ask` match them.
/// Their output is untrusted unless [`trusted`](Self::trusted) is set.
///
/// # Examples
///
/// ```
/// use borril_runtime::{McpServerConfig, McpToolPolicy};
///
/// let docs = McpServerConfig::http("docs", "https://mcp.example.com/mcp")
///     .header("Authorization", "Bearer token")
///     .allow_tool("search", McpToolPolicy::read_only());
/// let files = McpServerConfig::stdio("files", "mcp-files").arg("--root").arg("/srv");
/// # let _ = (docs, files);
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpServerConfig {
    /// The name in the tools' qualified names: 1 to 32 ASCII letters, digits, `-` or `_`.
    pub namespace: String,
    /// How to reach the server.
    pub transport: McpTransport,
    /// How long one request may take. Defaults to 15 seconds.
    pub request_timeout: Duration,
    /// The tools agents get, by the server's name for them.
    pub tools: BTreeMap<String, McpToolPolicy>,
    /// Whether the server's output is trusted, so the model sees it unmarked. Defaults to false,
    /// which marks it as untrusted data.
    pub trusted: bool,
}

impl McpServerConfig {
    /// Describes a server Borril starts as a subprocess, with an empty environment.
    pub fn stdio(namespace: impl Into<String>, program: impl Into<PathBuf>) -> Self {
        Self::with_transport(
            namespace,
            McpTransport::Stdio {
                program: program.into(),
                args: Vec::new(),
                current_dir: None,
                env: BTreeMap::new(),
                inherit_stderr: false,
            },
        )
    }

    /// Describes a server reached over streamable HTTP at `url`.
    pub fn http(namespace: impl Into<String>, url: impl Into<String>) -> Self {
        Self::with_transport(
            namespace,
            McpTransport::Http {
                url: url.into(),
                headers: BTreeMap::new(),
            },
        )
    }

    fn with_transport(namespace: impl Into<String>, transport: McpTransport) -> Self {
        Self {
            namespace: namespace.into(),
            transport,
            request_timeout: Duration::from_secs(15),
            tools: BTreeMap::new(),
            trusted: false,
        }
    }

    /// Exposes the server's tool `name` to agents under `policy`.
    pub fn allow_tool(mut self, name: impl Into<String>, policy: McpToolPolicy) -> Self {
        self.tools.insert(name.into(), policy);
        self
    }

    /// Adds an argument for a stdio server. Does nothing for an HTTP server.
    pub fn arg(mut self, arg: impl Into<OsString>) -> Self {
        if let McpTransport::Stdio { args, .. } = &mut self.transport {
            args.push(arg.into());
        }
        self
    }

    /// Sets an environment variable for a stdio server. Does nothing for an HTTP server.
    pub fn env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        if let McpTransport::Stdio { env, .. } = &mut self.transport {
            env.insert(key.into(), value.into());
        }
        self
    }

    /// Sets the working directory of a stdio server. Does nothing for an HTTP server.
    pub fn current_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        if let McpTransport::Stdio { current_dir, .. } = &mut self.transport {
            *current_dir = Some(dir.into());
        }
        self
    }

    /// Adds a header to every request to an HTTP server. Does nothing for a stdio server.
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        if let McpTransport::Http { headers, .. } = &mut self.transport {
            headers.insert(name.into(), value.into());
        }
        self
    }

    /// Sets how long one request may take.
    pub fn request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }

    /// Marks the server's output as trusted, so the model sees it unmarked.
    pub fn trusted(mut self, trusted: bool) -> Self {
        self.trusted = trusted;
        self
    }

    fn validate(&self) -> Result<(), McpError> {
        if self.namespace.is_empty()
            || !self.namespace.bytes().all(is_tool_name_byte)
            || self.namespace.len() > 32
            || self.namespace.contains("__")
            || self.namespace.ends_with('_')
        {
            return Err(McpError::Configuration(
                "namespace must contain 1–32 ASCII letters, digits, hyphens or underscores, without consecutive or trailing underscores".into(),
            ));
        }
        if self.request_timeout.is_zero() {
            return Err(McpError::Configuration(
                "request_timeout must be nonzero".into(),
            ));
        }
        match &self.transport {
            McpTransport::Stdio { program, .. } if program.as_os_str().is_empty() => {
                return Err(McpError::Configuration("program is required".into()));
            }
            McpTransport::Http { url, headers } => {
                let parsed = reqwest::Url::parse(url)
                    .map_err(|e| McpError::Configuration(format!("invalid url {url:?}: {e}")))?;
                if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
                    return Err(McpError::Configuration(format!(
                        "url {url:?} must be http or https"
                    )));
                }
                for (name, value) in headers {
                    if reqwest::header::HeaderName::from_bytes(name.as_bytes()).is_err()
                        || reqwest::header::HeaderValue::from_str(value).is_err()
                    {
                        return Err(McpError::Configuration(format!("invalid header {name:?}")));
                    }
                }
            }
            McpTransport::Stdio { .. } => {}
        }
        if self.tools.values().any(|policy| {
            !matches!(policy.effect, ToolEffect::ReadOnly) && policy.permission != Permission::Ask
        }) {
            return Err(McpError::Configuration(
                "mutable MCP tools require Permission::Ask".into(),
            ));
        }
        Ok(())
    }
}

/// Why an MCP server could not be used.
#[derive(Debug, Error)]
pub enum McpError {
    /// The configuration is unusable, or doesn't match what the server offers.
    #[error("invalid MCP configuration: {0}")]
    Configuration(String),
    /// The subprocess could not be started or its pipes failed.
    #[error("MCP stdio error: {0}")]
    Io(#[from] io::Error),
    /// A message was not valid JSON.
    #[error("MCP JSON error: {0}")]
    Json(#[from] serde_json::Error),
    /// An HTTP request failed or returned an unexpected status.
    #[error("MCP HTTP error: {0}")]
    Http(String),
    /// The server broke the protocol.
    #[error("MCP protocol error: {0}")]
    Protocol(String),
    /// The server answered with a JSON-RPC error.
    #[error("MCP server returned error {code}: {message}")]
    Remote {
        /// The JSON-RPC error code.
        code: i64,
        /// The server's message.
        message: String,
    },
    /// The request took longer than the configured timeout.
    #[error("MCP request timed out")]
    Timeout,
    /// The call was cancelled.
    #[error("MCP request was cancelled")]
    Cancelled,
    /// Too many calls are waiting for a stdio server.
    #[error("MCP request queue is full")]
    Busy,
    /// The connection is closed, by [`McpClient::close`] or because the server went away and
    /// could not be reached again.
    #[error("MCP connection is closed")]
    Closed,
}

enum Session {
    Stdio(stdio::StdioSession),
    Http(Arc<http::HttpSession>),
}

impl Session {
    async fn open(config: &McpServerConfig, deadline: Instant) -> Result<Self, McpError> {
        match &config.transport {
            McpTransport::Stdio { .. } => Ok(Self::Stdio(
                stdio::StdioSession::open(config, deadline).await?,
            )),
            McpTransport::Http { url, headers } => Ok(Self::Http(Arc::new(
                http::HttpSession::open(url, headers, deadline).await?,
            ))),
        }
    }

    async fn request(
        &self,
        method: &str,
        params: Value,
        param_headers: &[(String, String)],
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> Result<Value, McpError> {
        match self {
            Self::Stdio(session) => session.request(method, params, deadline, cancel).await,
            Self::Http(session) => {
                session
                    .request(method, params, param_headers, deadline, cancel)
                    .await
            }
        }
    }

    fn alive(&self) -> bool {
        match self {
            Self::Stdio(session) => session.alive(),
            Self::Http(_) => true,
        }
    }

    fn close(&self) {
        match self {
            Self::Stdio(session) => session.close(),
            Self::Http(session) => {
                let session = session.clone();
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move { session.close().await });
                }
            }
        }
    }

    async fn list_tools(&self, deadline: Instant) -> Result<Vec<RemoteTool>, McpError> {
        let cancelled = CancellationToken::new();
        let mut tools = Vec::new();
        let mut seen_cursors = HashSet::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_TOOL_PAGES {
            let params = cursor
                .as_ref()
                .map_or_else(|| json!({}), |input| json!({"cursor": input}));
            let page: ToolPage = serde_json::from_value(
                self.request("tools/list", params, &[], deadline, &cancelled)
                    .await?,
            )?;
            tools.extend(page.tools);
            match page.next_cursor {
                None => return Ok(tools),
                Some(next) => {
                    if next.is_empty() || !seen_cursors.insert(next.clone()) {
                        return Err(protocol("invalid or repeated MCP tools/list cursor"));
                    }
                    cursor = Some(next);
                }
            }
        }
        Err(protocol("MCP tools/list exceeded the page limit"))
    }
}

struct Selected {
    alias: String,
    tool: RemoteTool,
    policy: McpToolPolicy,
    param_headers: Vec<(String, Vec<String>)>,
}

struct Shared {
    config: McpServerConfig,
    session: Mutex<Option<Arc<Session>>>,
    last_failure: std::sync::Mutex<Option<Instant>>,
    closed: CancellationToken,
}

impl Shared {
    async fn session(&self, tools: &[Arc<Selected>]) -> Result<Arc<Session>, McpError> {
        if self.closed.is_cancelled() {
            return Err(McpError::Closed);
        }
        let mut slot = self.session.lock().await;
        if let Some(session) = slot.as_ref()
            && session.alive()
        {
            return Ok(session.clone());
        }
        if let Some(old) = slot.take() {
            old.close();
        }
        let recent_failure = self
            .last_failure
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some_and(|at| at.elapsed() < RECONNECT_BACKOFF);
        if recent_failure {
            return Err(McpError::Closed);
        }
        let deadline = Instant::now() + self.config.request_timeout;
        let reconnected = async {
            let session = Session::open(&self.config, deadline).await?;
            let listed = session.list_tools(deadline).await?;
            for selected in tools {
                let same = listed.iter().any(|remote| {
                    remote.name == selected.tool.name && remote.schema == selected.tool.schema
                });
                if !same {
                    session.close();
                    return Err(McpError::Configuration(format!(
                        "server no longer offers tool {} as it did when it was connected",
                        selected.tool.name
                    )));
                }
            }
            Ok(session)
        }
        .await;
        match reconnected {
            Ok(session) => {
                let session = Arc::new(session);
                *slot = Some(session.clone());
                if self.closed.is_cancelled() {
                    session.close();
                    *slot = None;
                    return Err(McpError::Closed);
                }
                Ok(session)
            }
            Err(error) => {
                *self.last_failure.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
                Err(error)
            }
        }
    }

    async fn call(
        &self,
        tools: &[Arc<Selected>],
        selected: &Selected,
        args: Value,
        cancel: &CancellationToken,
    ) -> Result<Value, McpError> {
        if cancel.is_cancelled() {
            return Err(McpError::Cancelled);
        }
        let session = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(McpError::Cancelled),
            _ = self.closed.cancelled() => return Err(McpError::Closed),
            session = self.session(tools) => session?,
        };
        let headers = param_header_values(&selected.param_headers, &args);
        let deadline = Instant::now() + self.config.request_timeout;
        tokio::select! {
            biased;
            _ = self.closed.cancelled() => Err(McpError::Closed),
            result = session.request(
                "tools/call",
                json!({"name": selected.tool.name, "arguments": args}),
                &headers,
                deadline,
                cancel,
            ) => result,
        }
    }
}

/// A connection to one MCP server, and the tools it exposes to agents.
///
/// The connection is made by [`connect`](Self::connect), which checks that the server offers
/// every tool the configuration allows. When the server goes away later, the next call
/// connects again and checks that the tools are unchanged; until then, and if they changed,
/// calls fail with an error the model sees. [`close`](Self::close) ends the connection for
/// good.
///
/// Add the tools to agents with [`add_to_builder`](Self::add_to_builder) or
/// [`register_tools`](Self::register_tools), or register the client as a plugin named
/// `mcp-NAMESPACE`, which agents enable with
/// [`AgentDef::plugin`](crate::AgentDef::plugin).
///
/// # Examples
///
/// ```no_run
/// use borril_runtime::prelude::*;
/// use borril_runtime::{McpClient, McpServerConfig, McpToolPolicy};
///
/// # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
/// let github = McpClient::connect(
///     McpServerConfig::http("github", "https://api.githubcopilot.com/mcp/")
///         .header("Authorization", format!("Bearer {}", std::env::var("GITHUB_TOKEN")?))
///         .allow_tool("search_issues", McpToolPolicy::read_only()),
/// )
/// .await?;
/// let rt = BorrilRuntime::builder()
///     .plugin(github.clone())
///     .agent(AgentDef::new("helper").model("anthropic/claude-sonnet-5-5").plugin("mcp-github"))
///     .build()
///     .await?;
/// # let _ = rt;
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct McpClient {
    shared: Arc<Shared>,
    tools: Arc<Vec<Arc<Selected>>>,
    plugin_name: Arc<str>,
}

impl McpClient {
    /// Connects to the server, completes the handshake and finds the allowed tools.
    ///
    /// # Errors
    ///
    /// Returns [`McpError::Configuration`] when the configuration is invalid or the server
    /// doesn't list an allowed tool, and another [`McpError`] when the server can't be
    /// reached or breaks the protocol.
    pub async fn connect(config: McpServerConfig) -> Result<Self, McpError> {
        config.validate()?;
        let deadline = Instant::now() + config.request_timeout;
        let session = Session::open(&config, deadline).await?;
        let listed = match session.list_tools(deadline).await {
            Ok(listed) => listed,
            Err(error) => {
                session.close();
                return Err(error);
            }
        };
        let selected = match select_tools(&config, listed) {
            Ok(selected) => selected,
            Err(error) => {
                session.close();
                return Err(error);
            }
        };
        let plugin_name: Arc<str> = format!("mcp-{}", config.namespace).into();
        Ok(Self {
            shared: Arc::new(Shared {
                config,
                session: Mutex::new(Some(Arc::new(session))),
                last_failure: std::sync::Mutex::new(None),
                closed: CancellationToken::new(),
            }),
            tools: Arc::new(selected.into_iter().map(Arc::new).collect()),
            plugin_name,
        })
    }

    /// Returns the configuration the client was connected with.
    pub fn config(&self) -> &McpServerConfig {
        &self.shared.config
    }

    /// Returns the specs of the exposed tools, sorted by name.
    pub fn tool_specs(&self) -> Vec<ToolSpec> {
        self.tool_handles().iter().map(tool_spec_of).collect()
    }

    /// Adds the exposed tools to a runtime that is being built.
    pub fn add_to_builder(&self, builder: RuntimeBuilder) -> RuntimeBuilder {
        self.tool_handles()
            .into_iter()
            .fold(builder, RuntimeBuilder::tool)
    }

    /// Registers the exposed tools on a running runtime and returns their specs.
    pub async fn register_tools(&self, runtime: &BorrilRuntime) -> Vec<ToolSpec> {
        let mut specs = Vec::with_capacity(self.tools.len());
        for tool in self.tool_handles() {
            specs.push(runtime.register_typed_tool(tool).await);
        }
        specs
    }

    /// Ends the connection. Calls in progress and later calls fail with
    /// [`McpError::Closed`].
    pub fn close(&self) {
        self.shared.closed.cancel();
        if let Ok(mut slot) = self.shared.session.try_lock()
            && let Some(session) = slot.take()
        {
            session.close();
        } else {
            let shared = self.shared.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    if let Some(session) = shared.session.lock().await.take() {
                        session.close();
                    }
                });
            }
        }
    }

    /// Returns whether [`close`](Self::close) was called.
    pub fn is_closed(&self) -> bool {
        self.shared.closed.is_cancelled()
    }

    fn tool_handles(&self) -> Vec<McpTool> {
        (0..self.tools.len())
            .map(|index| McpTool {
                shared: self.shared.clone(),
                tools: self.tools.clone(),
                index,
            })
            .collect()
    }
}

impl Plugin for McpClient {
    fn name(&self) -> &str {
        &self.plugin_name
    }

    fn description(&self) -> &str {
        "Tools from an MCP server."
    }

    fn register(&self, plugin: &mut PluginRegistrar) {
        for tool in self.tool_handles() {
            plugin.tool(tool);
        }
    }
}

struct UnavailableServer {
    name: String,
}

impl Plugin for UnavailableServer {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        "An MCP server that could not be reached at startup."
    }

    fn register(&self, _plugin: &mut PluginRegistrar) {}
}

impl BorrilRuntime {
    /// Connects the MCP servers a config file names and registers each as a plugin named
    /// `mcp-NAME`, which agents enable with [`AgentDef::plugin`](crate::AgentDef::plugin).
    ///
    /// A server marked `required = false` that can't be reached is registered with no tools
    /// and a warning is logged, so agents that enable it still load.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Validation`](crate::RuntimeError::Validation) naming the
    /// server when a required one can't be reached or its configuration is wrong.
    pub async fn connect_mcp_servers(
        &self,
        servers: &[crate::config_file::ConfigMcpServer],
    ) -> Result<Vec<McpClient>, crate::RuntimeError> {
        let mut clients = Vec::new();
        for server in servers {
            let config = server
                .to_config()
                .map_err(crate::RuntimeError::Validation)?;
            match McpClient::connect(config).await {
                Ok(client) => {
                    self.register_plugin(client.clone()).await?;
                    clients.push(client);
                }
                Err(error) if !server.required => {
                    tracing::warn!("MCP server '{}' is unavailable: {error}", server.name);
                    self.register_plugin(UnavailableServer {
                        name: format!("mcp-{}", server.name),
                    })
                    .await?;
                }
                Err(error) => {
                    return Err(crate::RuntimeError::Validation(format!(
                        "MCP server '{}': {error}",
                        server.name
                    )));
                }
            }
        }
        Ok(clients)
    }
}

fn select_tools(
    config: &McpServerConfig,
    listed: Vec<RemoteTool>,
) -> Result<Vec<Selected>, McpError> {
    let http = matches!(config.transport, McpTransport::Http { .. });
    let mut pending = config.tools.clone();
    let mut selected = Vec::new();
    let mut aliases = HashSet::new();
    for tool in listed {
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
        let param_headers = if http {
            param_headers(&tool.schema).map_err(|reason| {
                McpError::Configuration(format!(
                    "tool {} has an invalid x-mcp-header: {reason}",
                    tool.name
                ))
            })?
        } else {
            Vec::new()
        };
        selected.push(Selected {
            alias,
            tool,
            policy,
            param_headers,
        });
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
    selected.sort_by(|a, b| a.alias.cmp(&b.alias));
    Ok(selected)
}

fn param_headers(schema: &Value) -> Result<Vec<(String, Vec<String>)>, String> {
    fn walk(schema: &Value, path: &mut Vec<String>, out: &mut Vec<(String, Vec<String>)>) {
        let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
            return;
        };
        for (key, property) in properties {
            path.push(key.clone());
            if let Some(name) = property.get("x-mcp-header") {
                out.push((name.as_str().unwrap_or("").to_string(), path.clone()));
            }
            walk(property, path, out);
            path.pop();
        }
    }
    fn count(value: &Value) -> usize {
        match value {
            Value::Object(map) => map
                .iter()
                .map(|(k, v)| usize::from(k == "x-mcp-header") + count(v))
                .sum(),
            Value::Array(items) => items.iter().map(count).sum(),
            _ => 0,
        }
    }
    let mut found = Vec::new();
    walk(schema, &mut Vec::new(), &mut found);
    if found.len() != count(schema) {
        return Err("an annotation is not reachable through properties alone".into());
    }
    let mut names = HashSet::new();
    for (name, path) in &found {
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
        {
            return Err(format!("{name:?} is not a header token"));
        }
        if !names.insert(name.to_ascii_lowercase()) {
            return Err(format!("{name:?} is used twice"));
        }
        let mut node = schema;
        for key in path {
            node = &node["properties"][key];
        }
        if !matches!(
            node.get("type").and_then(Value::as_str),
            Some("string" | "integer" | "boolean")
        ) {
            return Err(format!(
                "{name:?} is on a parameter that is not a string, integer or boolean"
            ));
        }
    }
    Ok(found)
}

fn param_header_values(headers: &[(String, Vec<String>)], args: &Value) -> Vec<(String, String)> {
    headers
        .iter()
        .filter_map(|(name, path)| {
            let mut node = args;
            for key in path {
                node = node.get(key)?;
            }
            let text = match node {
                Value::String(text) => text.clone(),
                Value::Bool(flag) => flag.to_string(),
                Value::Number(number) if number.is_i64() || number.is_u64() => number.to_string(),
                _ => return None,
            };
            Some((format!("Mcp-Param-{name}"), header_safe(&text)))
        })
        .collect()
}

fn header_safe(text: &str) -> String {
    let plain = !text.is_empty()
        && text
            .bytes()
            .all(|b| (0x20..=0x7e).contains(&b) || b == b'\t')
        && text.trim() == text
        && !(text.starts_with("=?base64?") && text.ends_with("?="));
    if plain {
        text.to_string()
    } else {
        format!("=?base64?{}?=", base64(text.as_bytes()))
    }
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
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
    shared: Arc<Shared>,
    tools: Arc<Vec<Arc<Selected>>>,
    index: usize,
}

impl McpTool {
    fn selected(&self) -> &Selected {
        &self.tools[self.index]
    }
}

#[async_trait]
impl Tool for McpTool {
    type Args = Value;

    fn name(&self) -> &str {
        &self.selected().alias
    }

    fn description(&self) -> &str {
        let selected = self.selected();
        selected
            .tool
            .description
            .as_deref()
            .unwrap_or(selected.tool.name.as_str())
    }

    fn parameters(&self) -> Value {
        self.selected().tool.schema.clone()
    }

    fn effect(&self) -> ToolEffect {
        self.selected().policy.effect.clone()
    }

    fn permission(&self) -> Permission {
        self.selected().policy.permission
    }

    fn sends_data(&self) -> bool {
        true
    }

    fn trust(&self) -> TrustLevel {
        if self.shared.config.trusted {
            TrustLevel::Trusted
        } else {
            TrustLevel::UntrustedExternal
        }
    }

    async fn call(&self, args: Value, cx: ToolCx) -> Result<ToolOutput, ToolError> {
        let mut result = self
            .shared
            .call(&self.tools, self.selected(), args, &cx.cancel)
            .await
            .map_err(|error| ToolError::model(error.to_string()))?;
        if result.get("resultType").and_then(Value::as_str) == Some("input_required") {
            return Err(ToolError::model(
                "MCP server asked for more input, which Borril does not provide",
            ));
        }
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
            object.remove("resultType");
        }
        let attachments = extract_mcp_attachments(&mut result);
        let mut out = ToolOutput::json(result);
        for part in attachments {
            out = out.with_attachment(part);
        }
        Ok(out)
    }
}

fn extract_mcp_attachments(result: &mut Value) -> Vec<ContentPart> {
    let mut attachments = Vec::new();
    let Some(items) = result.get_mut("content").and_then(Value::as_array_mut) else {
        return attachments;
    };
    for item in items.iter_mut() {
        let Some(obj) = item.as_object() else {
            continue;
        };
        match obj.get("type").and_then(Value::as_str) {
            Some("image") => {
                if let (Some(data), Some(mime)) = (
                    obj.get("data").and_then(Value::as_str),
                    obj.get("mimeType").and_then(Value::as_str),
                ) {
                    let len = data.len();
                    attachments.push(ContentPart::Image {
                        media_type: mime.to_string(),
                        data_or_url: data.to_string(),
                    });
                    *item = json!({
                        "type": "image",
                        "mimeType": mime,
                        "attached": true,
                        "base64_len": len,
                    });
                }
            }
            Some("audio") => {
                if let (Some(data), Some(mime)) = (
                    obj.get("data").and_then(Value::as_str),
                    obj.get("mimeType").and_then(Value::as_str),
                ) {
                    let len = data.len();
                    attachments.push(ContentPart::Audio {
                        media_type: mime.to_string(),
                        data_or_url: data.to_string(),
                    });
                    *item = json!({
                        "type": "audio",
                        "mimeType": mime,
                        "attached": true,
                        "base64_len": len,
                    });
                }
            }
            Some("resource") => {
                if let Some(res) = obj.get("resource").and_then(Value::as_object)
                    && let Some(blob) = res.get("blob").and_then(Value::as_str)
                {
                    let mime = res
                        .get("mimeType")
                        .and_then(Value::as_str)
                        .unwrap_or("application/octet-stream");
                    let uri = res.get("uri").and_then(Value::as_str);
                    let len = blob.len();
                    let part = if mime.starts_with("image/") {
                        ContentPart::Image {
                            media_type: mime.to_string(),
                            data_or_url: blob.to_string(),
                        }
                    } else if mime.starts_with("audio/") {
                        ContentPart::Audio {
                            media_type: mime.to_string(),
                            data_or_url: blob.to_string(),
                        }
                    } else {
                        let filename = uri
                            .and_then(|u| u.rsplit('/').next())
                            .filter(|s| !s.is_empty())
                            .map(ToString::to_string);
                        ContentPart::Document {
                            media_type: mime.to_string(),
                            data_or_url: blob.to_string(),
                            filename,
                        }
                    };
                    attachments.push(part);
                    let mut stub = json!({
                        "type": "resource",
                        "mimeType": mime,
                        "attached": true,
                        "base64_len": len,
                    });
                    if let Some(u) = uri {
                        stub["uri"] = json!(u);
                    }
                    *item = stub;
                }
            }
            _ => {}
        }
    }
    attachments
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

fn client_info() -> Value {
    json!({"name": "borril", "version": env!("CARGO_PKG_VERSION")})
}

fn check_legacy_initialized(initialized: &Value) -> Result<String, McpError> {
    let version = initialized
        .get("protocolVersion")
        .and_then(Value::as_str)
        .ok_or_else(|| protocol("missing negotiated protocol version"))?;
    if !LEGACY_VERSIONS.contains(&version) {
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
    Ok(version.to_string())
}

fn protocol(message: impl Into<String>) -> McpError {
    McpError::Protocol(message.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_values_are_encoded_when_unsafe() {
        assert_eq!(header_safe("us-west1"), "us-west1");
        assert_eq!(
            header_safe("Hello, 世界"),
            "=?base64?SGVsbG8sIOS4lueVjA==?="
        );
        assert_eq!(header_safe(" padded "), "=?base64?IHBhZGRlZCA=?=");
        assert_eq!(header_safe("line1\nline2"), "=?base64?bGluZTEKbGluZTI=?=");
        assert_eq!(
            header_safe("=?base64?literal?="),
            "=?base64?PT9iYXNlNjQ/bGl0ZXJhbD89?="
        );
    }

    #[test]
    fn param_headers_follow_properties_only() {
        let schema = json!({"type": "object", "properties": {
            "region": {"type": "string", "x-mcp-header": "Region"},
            "nested": {"type": "object", "properties": {"n": {"type": "integer", "x-mcp-header": "N"}}}
        }});
        let found = param_headers(&schema).unwrap();
        assert_eq!(found.len(), 2);
        let values = param_header_values(&found, &json!({"region": "eu", "nested": {"n": 3}}));
        assert!(values.contains(&("Mcp-Param-Region".into(), "eu".into())));
        assert!(values.contains(&("Mcp-Param-N".into(), "3".into())));
        let in_items = json!({"type": "object", "properties": {
            "list": {"type": "array", "items": {"type": "string", "x-mcp-header": "L"}}
        }});
        assert!(param_headers(&in_items).is_err());
        let number = json!({"type": "object", "properties": {
            "x": {"type": "number", "x-mcp-header": "X"}
        }});
        assert!(param_headers(&number).is_err());
        let twice = json!({"type": "object", "properties": {
            "a": {"type": "string", "x-mcp-header": "A"},
            "b": {"type": "string", "x-mcp-header": "a"}
        }});
        assert!(param_headers(&twice).is_err());
    }

    #[test]
    fn extract_mcp_attachments_pulls_image_audio_and_binary_resources() {
        let mut payload = json!({
            "content": [
                {"type": "text", "text": "captured"},
                {"type": "image", "mimeType": "image/png", "data": "iVBORw0KGgo="},
                {"type": "audio", "mimeType": "audio/wav", "data": "UklGRg=="},
                {
                    "type": "resource",
                    "resource": {
                        "uri": "file:///reports/q4.pdf",
                        "mimeType": "application/pdf",
                        "blob": "JVBERi0x"
                    }
                }
            ]
        });
        let attachments = extract_mcp_attachments(&mut payload);
        assert_eq!(attachments.len(), 3);
        assert_eq!(
            attachments[0],
            ContentPart::Image {
                media_type: "image/png".into(),
                data_or_url: "iVBORw0KGgo=".into(),
            }
        );
        assert_eq!(
            attachments[1],
            ContentPart::Audio {
                media_type: "audio/wav".into(),
                data_or_url: "UklGRg==".into(),
            }
        );
        assert_eq!(
            attachments[2],
            ContentPart::Document {
                media_type: "application/pdf".into(),
                data_or_url: "JVBERi0x".into(),
                filename: Some("q4.pdf".into()),
            }
        );
        assert_eq!(payload["content"][0]["text"], "captured");
        assert_eq!(payload["content"][1]["attached"], true);
        assert!(payload["content"][1].get("data").is_none());
        assert_eq!(payload["content"][2]["attached"], true);
        assert!(payload["content"][2].get("data").is_none());
        assert_eq!(payload["content"][3]["attached"], true);
        assert_eq!(payload["content"][3]["uri"], "file:///reports/q4.pdf");
    }
}
