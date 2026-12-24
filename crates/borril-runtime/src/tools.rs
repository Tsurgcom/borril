use crate::actor::EventBus;
use crate::builtins::{
    LOAD_SKILL_TOOL, READ_ARTIFACT_TOOL, RECALL_VAULT_TOOL, SPAWN_SUBAGENT_TOOL,
};
use crate::context::ActorContext;
use crate::events::AgentEvent;
use crate::hooks::{AfterToolInput, BeforeToolDecision, BeforeToolInput, HookHandler};
use crate::live_permissions::LivePermissions;
use crate::receipt::{ReceiptSink, StartedCalls};
use crate::runtime::RuntimeInner;
use crate::schema::{format_validation_error, validate_json_schema};
use crate::store::{ArtifactRecord, BorrilStore};
use crate::subagent::SubagentRequest;
use crate::telemetry::{GenAiSpan, TelemetryExporter, now_unix_nano};
use crate::typed_tool::{FATAL_TOOL_ERROR_PREFIX, without_fatal_mark};
use async_trait::async_trait;
use borril_kernel::{
    CALL_TOOL_NAME, ConcurrencyClass, ExecutableToolCall, GateVerdict, HookVerdict,
    SEARCH_TOOLS_NAME, SpawnMode, TemplateSpec, ToolCallReview, ToolExecutionOutcome, ToolSpec,
    TrustLevel, closest_name,
};
use futures::FutureExt;
use futures::stream::{FuturesOrdered, StreamExt};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use uuid::Uuid;

#[async_trait]
pub trait ToolHandler: Send + Sync {
    async fn execute(
        &self,
        ctx: &ActorContext,
        args: Value,
        approved: bool,
    ) -> ToolExecutionOutcome;

    /// Returns the longest a call may run, or `None` to use the runtime's
    /// [`tool_timeout`](crate::RuntimeBuilder::tool_timeout).
    ///
    /// The runtime caps a declared limit at its
    /// [`max_tool_timeout`](crate::RuntimeBuilder::max_tool_timeout), or at its `tool_timeout`
    /// when that is longer.
    fn timeout(&self) -> Option<Duration> {
        None
    }
}

pub(crate) fn note_spill(details: Option<Value>, content: &Value) -> Option<Value> {
    let Some(artifact_id) = content.get("spilled_to_artifact").and_then(Value::as_str) else {
        return details;
    };
    let detail = borril_kernel::ToolDetail::Truncated {
        original_bytes: content
            .get("original_bytes")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        artifact_id: Some(artifact_id.to_string()),
    }
    .to_value();
    Some(match details {
        None | Some(Value::Null) => detail,
        Some(Value::Array(mut items)) => {
            items.push(detail);
            Value::Array(items)
        }
        Some(other) => Value::Array(vec![other, detail]),
    })
}

pub(crate) fn call_timeout(
    handler: &dyn ToolHandler,
    default: Duration,
    max: Duration,
) -> Duration {
    handler
        .timeout()
        .map_or(default, |declared| declared.min(max.max(default)))
}

#[async_trait]
pub trait VerifierGateHandler: Send + Sync {
    async fn verify(
        &self,
        ctx: &ActorContext,
        port_id: &str,
        draft: &Value,
        attempt: u8,
    ) -> GateVerdict;
}

#[derive(Clone)]
pub struct ScopedToolRegistry {
    handlers: Arc<HashMap<String, Arc<dyn ToolHandler>>>,
}

impl ScopedToolRegistry {
    pub fn resolve_permitted(
        template: &TemplateSpec,
        global_tools: &HashMap<String, Arc<dyn ToolHandler>>,
        builtins: &HashMap<String, Arc<dyn ToolHandler>>,
    ) -> Self {
        let mut scoped = HashMap::with_capacity(template.tools.len());
        for spec in &template.tools {
            if let Some(handler) = builtins
                .get(&spec.name)
                .or_else(|| global_tools.get(&spec.name))
            {
                scoped.insert(spec.name.clone(), handler.clone());
            }
        }
        Self {
            handlers: Arc::new(scoped),
        }
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn ToolHandler>> {
        self.handlers.get(name)
    }

    pub fn narrow(&self, allowed_names: &[String]) -> Self {
        let mut narrowed = HashMap::new();
        for name in allowed_names {
            if let Some(handler) = self.handlers.get(name) {
                narrowed.insert(name.clone(), handler.clone());
            }
        }
        Self {
            handlers: Arc::new(narrowed),
        }
    }

    pub fn tool_names(&self) -> Vec<String> {
        self.handlers.keys().cloned().collect()
    }
}

const DEFAULT_SEARCH_LIMIT: usize = 8;
const MAX_SEARCH_LIMIT: usize = 50;
const MAX_LISTED_TOOL_NAMES: usize = 40;

pub struct BorrilToolSearchHandler {
    deferred_specs: Arc<Vec<ToolSpec>>,
}

impl BorrilToolSearchHandler {
    pub fn new(deferred_specs: Vec<ToolSpec>) -> Self {
        Self {
            deferred_specs: Arc::new(deferred_specs),
        }
    }

    pub fn tool_spec() -> ToolSpec {
        ToolSpec {
            name: SEARCH_TOOLS_NAME.into(),
            description: format!(
                "Find deferred tools listed in <deferred_tools> and get their parameter schemas. Search with keywords, or fetch exact tools with \"select:name1,name2\". Then run a tool with {CALL_TOOL_NAME}."
            ),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Keywords describing the tool you need, or \"select:name1,name2\" to fetch tools by exact name. Empty lists deferred tools."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_SEARCH_LIMIT,
                        "description": "Most tools to return. Defaults to 8."
                    }
                }
            }),
            concurrency: ConcurrencyClass::ReadOnlyParallel,
            trust: TrustLevel::Trusted,
            deferred: false,
        }
    }

    fn search(&self, query: &str, limit: usize) -> Value {
        let query = query.trim();
        if let Some(names) = query.strip_prefix("select:") {
            return self.select(names);
        }
        let terms = search_terms(query);
        let mut ranked: Vec<(u32, &ToolSpec)> = self
            .deferred_specs
            .iter()
            .map(|spec| (search_score(spec, query, &terms), spec))
            .filter(|(score, _)| terms.is_empty() || *score > 0)
            .collect();
        ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.cmp(&b.1.name)));
        let total_matches = ranked.len();
        let tools: Vec<Value> = ranked
            .into_iter()
            .take(limit)
            .map(|(_, spec)| describe_deferred(spec))
            .collect();
        if tools.is_empty() {
            return json!({
                "tools": [],
                "count": 0,
                "message": format!(
                    "No deferred tool matches '{query}'. Try other words, or fetch tools by name with select:<name>. Deferred tools include: {}.",
                    self.sample_names()
                ),
            });
        }
        let mut out = json!({
            "tools": tools,
            "count": tools.len(),
            "usage": run_hint(),
        });
        if total_matches > tools.len() {
            out["more_matches"] = json!(total_matches - tools.len());
        }
        out
    }

    fn select(&self, names: &str) -> Value {
        let mut tools = Vec::new();
        let mut missing = Vec::new();
        for name in names.split(',').map(str::trim).filter(|n| !n.is_empty()) {
            match self.deferred_specs.iter().find(|s| s.name == name) {
                Some(spec) => tools.push(describe_deferred(spec)),
                None => {
                    let hint =
                        closest_name(name, self.deferred_specs.iter().map(|s| s.name.as_str()))
                            .map(|n| format!("{name} (did you mean {n}?)"))
                            .unwrap_or_else(|| name.to_string());
                    missing.push(hint);
                }
            }
        }
        let mut out = json!({
            "tools": tools,
            "count": tools.len(),
            "usage": run_hint(),
        });
        if !missing.is_empty() {
            out["not_found"] = json!(missing);
            out["message"] = json!(format!(
                "Not deferred tools: {}. Deferred tools include: {}.",
                missing.join(", "),
                self.sample_names()
            ));
        }
        out
    }

    fn sample_names(&self) -> String {
        let mut names: Vec<&str> = self
            .deferred_specs
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        names.sort_unstable();
        list_names(&names, 12)
    }
}

fn run_hint() -> String {
    format!(
        "Run a tool with {CALL_TOOL_NAME}: {{\"name\": \"<tool>\", \"arguments\": {{...its parameters}}}}."
    )
}

fn describe_deferred(spec: &ToolSpec) -> Value {
    json!({
        "name": spec.name,
        "description": spec.description,
        "parameters": spec.params_schema,
    })
}

fn search_terms(query: &str) -> Vec<String> {
    query
        .split(|c: char| c.is_whitespace() || c == '_' || c == '-' || c == ',' || c == '.')
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

fn search_score(spec: &ToolSpec, query: &str, terms: &[String]) -> u32 {
    let name = spec.name.to_ascii_lowercase();
    let name_words = search_terms(&name);
    let description = spec.description.to_ascii_lowercase();
    let description_words = search_terms(&description);
    let mut score = 0;
    if !query.is_empty() && name == query.to_ascii_lowercase() {
        score += 20;
    }
    for term in terms {
        if name_words.iter().any(|w| w == term) {
            score += 6;
        } else if name.contains(term.as_str()) {
            score += 3;
        }
        if description_words.iter().any(|w| w == term) {
            score += 2;
        } else if description.contains(term.as_str()) {
            score += 1;
        }
    }
    score
}

fn list_names(names: &[&str], cap: usize) -> String {
    if names.len() <= cap {
        return names.join(", ");
    }
    format!("{} and {} more", names[..cap].join(", "), names.len() - cap)
}

#[async_trait]
impl ToolHandler for BorrilToolSearchHandler {
    async fn execute(
        &self,
        _ctx: &ActorContext,
        args: Value,
        _approved: bool,
    ) -> ToolExecutionOutcome {
        let query = args.get("query").and_then(Value::as_str).unwrap_or("");
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| (n as usize).clamp(1, MAX_SEARCH_LIMIT))
            .unwrap_or(DEFAULT_SEARCH_LIMIT);
        let out = self.search(query, limit);
        let raw_byte_len = out.to_string().len();
        ToolExecutionOutcome::Ok {
            details: None,
            content: out,
            raw_byte_len,
            profile_patch: None,
            trust: TrustLevel::Trusted,
            attachments: Vec::new(),
        }
    }
}

pub struct BorrilCallToolHandler;

impl BorrilCallToolHandler {
    pub fn tool_spec() -> ToolSpec {
        ToolSpec {
            name: CALL_TOOL_NAME.into(),
            description: format!(
                "Run a deferred tool listed in <deferred_tools>. Get its parameter schema with {SEARCH_TOOLS_NAME} first, then pass the tool's name and its parameters."
            ),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Exact name of the deferred tool to run."
                    },
                    "arguments": {
                        "type": "object",
                        "description": "The deferred tool's parameters, matching the schema search_tools returned."
                    }
                },
                "required": ["name", "arguments"]
            }),
            concurrency: ConcurrencyClass::Exclusive,
            trust: TrustLevel::Trusted,
            deferred: false,
        }
    }
}

#[async_trait]
impl ToolHandler for BorrilCallToolHandler {
    async fn execute(
        &self,
        _ctx: &ActorContext,
        args: Value,
        _approved: bool,
    ) -> ToolExecutionOutcome {
        let target = args.get("name").and_then(Value::as_str).unwrap_or("");
        ToolExecutionOutcome::Error {
            message: format!(
                "{CALL_TOOL_NAME} could not run '{target}'. Use {SEARCH_TOOLS_NAME} to find deferred tools and their parameters."
            ),
        }
    }
}

fn lookup_handler(
    registry: &ScopedToolRegistry,
    opts: &ToolBatchOptions,
    name: &str,
) -> Result<Arc<dyn ToolHandler>, String> {
    registry
        .get(name)
        .cloned()
        .ok_or_else(|| unknown_tool_message(name, registry, &opts.tool_specs))
}

fn unknown_tool_message(
    name: &str,
    registry: &ScopedToolRegistry,
    specs: &HashMap<String, ToolSpec>,
) -> String {
    if specs.contains_key(name) {
        return format!("Tool '{name}' is not available in this session.");
    }
    let mut direct: Vec<&str> = if specs.is_empty() {
        registry.handlers.keys().map(String::as_str).collect()
    } else {
        specs
            .values()
            .filter(|s| !s.deferred)
            .map(|s| s.name.as_str())
            .collect()
    };
    direct.sort_unstable();
    let has_deferred = specs.values().any(|s| s.deferred);
    let candidates = direct.iter().copied().chain(
        specs
            .values()
            .filter(|s| s.deferred)
            .map(|s| s.name.as_str()),
    );
    let mut message = format!("Tool '{name}' does not exist.");
    if let Some(close) = closest_name(name, candidates) {
        if specs.get(close).is_some_and(|s| s.deferred) {
            message.push_str(&format!(
                " Did you mean '{close}'? It is a deferred tool: run it with {CALL_TOOL_NAME}."
            ));
        } else {
            message.push_str(&format!(" Did you mean '{close}'?"));
        }
    }
    if !direct.is_empty() {
        message.push_str(&format!(
            " Available tools: {}.",
            list_names(&direct, MAX_LISTED_TOOL_NAMES)
        ));
    }
    if has_deferred {
        message.push_str(&format!(
            " More tools can be found with {SEARCH_TOOLS_NAME}."
        ));
    }
    message
}

pub struct BorrilSpawnSubagentHandler {
    runtime: Weak<RuntimeInner>,
    allowed: Vec<String>,
}

impl BorrilSpawnSubagentHandler {
    pub(crate) fn new(runtime: Weak<RuntimeInner>, allowed: Vec<String>) -> Self {
        Self { runtime, allowed }
    }

    pub fn tool_spec(allowed: &[String]) -> ToolSpec {
        ToolSpec {
            name: SPAWN_SUBAGENT_TOOL.into(),
            description: format!(
                "Delegate a scoped task to a subagent and wait for its result (allowed templates: {}). \
                 The result includes a subagent_id. A subagent that was stopped keeps its work and can be resumed.",
                allowed.join(", ")
            ),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "template_id": {
                        "type": "string",
                        "enum": allowed,
                        "description": "Child Template ID to run."
                    },
                    "port_id": {
                        "type": "string",
                        "description": "Optional Port ID on the child Template (defaults to its first port)."
                    },
                    "brief": {
                        "type": "string",
                        "description": "Concise task instructions and context for the subagent."
                    },
                    "warm_fork": {
                        "type": "boolean",
                        "description": "If true, start the subagent from a copy of your conversation, which reuses its prompt cache. Only a top-level agent can warm fork; a subagent's own subagents start from their brief."
                    }
                },
                "required": ["template_id", "brief"]
            }),
            concurrency: ConcurrencyClass::Exclusive,
            trust: TrustLevel::UntrustedExternal,
            deferred: false,
        }
    }
}

#[async_trait]
impl ToolHandler for BorrilSpawnSubagentHandler {
    async fn execute(
        &self,
        ctx: &ActorContext,
        args: Value,
        _approved: bool,
    ) -> ToolExecutionOutcome {
        let Some(rt) = self.runtime.upgrade() else {
            return ToolExecutionOutcome::Error {
                message: "runtime shutting down".into(),
            };
        };
        let Some(template_id) = args.get("template_id").and_then(|v| v.as_str()) else {
            return ToolExecutionOutcome::Error {
                message: "missing required `template_id`".into(),
            };
        };
        if !self.allowed.iter().any(|a| a == template_id) {
            return ToolExecutionOutcome::Error {
                message: format!("subagent template '{template_id}' is not in allowed_subagents"),
            };
        }
        let port_id = args
            .get("port_id")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let brief = args.get("brief").cloned().unwrap_or_else(|| json!(""));
        let warm_fork = args
            .get("warm_fork")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let mode = if warm_fork {
            SpawnMode::WarmFork { brief }
        } else {
            SpawnMode::CleanRoom { brief }
        };

        let req = SubagentRequest {
            template_id: template_id.to_string(),
            port_id,
            mode,
            allowed_tools_override: None,
            max_steps_override: None,
        };
        let target = match rt.reply_target(ctx, &args).await {
            Ok(target) => target,
            Err(message) => return ToolExecutionOutcome::Error { message },
        };
        match rt.spawn_subagent_internal(ctx, req).await {
            Ok(res) => rt.deliver_reply(ctx, target, &res).await,
            Err(e) => ToolExecutionOutcome::Error {
                message: e.to_string(),
            },
        }
    }

    fn timeout(&self) -> Option<Duration> {
        Some(Duration::MAX)
    }
}

pub struct BorrilReadArtifactHandler {
    store: Arc<dyn BorrilStore>,
}

impl BorrilReadArtifactHandler {
    pub fn new(store: Arc<dyn BorrilStore>) -> Self {
        Self { store }
    }

    pub fn tool_spec() -> ToolSpec {
        ToolSpec {
            name: READ_ARTIFACT_TOOL.into(),
            description:
                "Read or search a spilled output or compacted observation bookmark (`art_...` ID) \
                 from the Artifact store verbatim. Pass `query` (optionally with `regex: true`) to \
                 search matching lines in one call, `tail_bytes` to read the end of a large log, \
                 or `byte_offset`/`max_bytes` to read a specific slice."
                    .into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "artifact_id": { "type": "string", "description": "The `art_...` artifact ID or bookmark key to read." },
                    "query": { "type": "string", "description": "Optional case-insensitive substring (or Rust regex when `regex` is true) to search lines within the artifact, returning matching lines with context and byte offsets." },
                    "regex": { "type": "boolean", "description": "Treat `query` as a case-insensitive regular expression instead of a literal substring (default false)." },
                    "context_lines": { "type": "integer", "description": "Optional lines of context before and after each `query` match (default 2, max 10)." },
                    "byte_offset": { "type": "integer", "description": "Optional starting UTF-8 byte offset when reading sequentially (default 0). Mutually exclusive with `tail_bytes`." },
                    "tail_bytes": { "type": "integer", "description": "Optional number of trailing UTF-8 bytes to read from the end of the artifact (4 to 262144). Mutually exclusive with `byte_offset`." },
                    "max_bytes": { "type": "integer", "description": "Optional max bytes to return (default 16384)." }
                },
                "required": ["artifact_id"]
            }),
            concurrency: ConcurrencyClass::ReadOnlyParallel,
            trust: TrustLevel::Trusted,
            deferred: false,
        }
    }
}

fn clip_search_window(text: &str, match_pos: usize, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let half = max_bytes / 2;
    let mut start = match_pos.saturating_sub(half);
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    let mut end = start.saturating_add(max_bytes).min(text.len());
    while end > start && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.push_str(&text[start..end]);
    if end < text.len() {
        out.push('…');
    }
    out
}

fn search_artifact_content(
    content: &str,
    query: &str,
    use_regex: bool,
    context_lines: usize,
    max_bytes: usize,
) -> Result<(String, usize, bool), String> {
    const MAX_SEARCH_LINE_BYTES: usize = 800;
    let compiled = if use_regex {
        Some(
            regex::RegexBuilder::new(query)
                .case_insensitive(true)
                .size_limit(4 * 1024 * 1024)
                .build()
                .map_err(|e| format!("invalid regex '{query}': {e}"))?,
        )
    } else {
        None
    };
    let needle = query.to_ascii_lowercase();
    let find_pos = |text: &str| -> Option<usize> {
        match &compiled {
            Some(re) => re.find(text).map(|m| m.start()),
            None => text.to_ascii_lowercase().find(&needle),
        }
    };
    let lines: Vec<(usize, &str)> = {
        let mut out = Vec::new();
        let mut offset = 0usize;
        for line in content.split_inclusive('\n') {
            out.push((offset, line.trim_end_matches(['\r', '\n'])));
            offset += line.len();
        }
        out
    };
    let hits: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, (_, text))| find_pos(text).is_some())
        .map(|(i, _)| i)
        .collect();
    if hits.is_empty() {
        return Ok((String::new(), 0, false));
    }
    let mut rendered = String::new();
    let mut truncated = false;
    let mut printed_to = 0usize;
    for &hit in &hits {
        let from = hit.saturating_sub(context_lines).max(printed_to);
        let to = (hit + context_lines + 1).min(lines.len());
        if from > printed_to && printed_to > 0 {
            if rendered.len() + 3 > max_bytes {
                truncated = true;
                break;
            }
            rendered.push_str("--\n");
        }
        for (idx, (byte_off, text)) in lines.iter().enumerate().take(to).skip(from) {
            let match_pos = find_pos(text);
            let sep = if idx == hit || match_pos.is_some() {
                ':'
            } else {
                '-'
            };
            let display = clip_search_window(text, match_pos.unwrap_or(0), MAX_SEARCH_LINE_BYTES);
            let entry = format!("{}{sep}@{byte_off}{sep}{display}\n", idx + 1);
            if !rendered.is_empty() && rendered.len() + entry.len() > max_bytes {
                truncated = true;
                break;
            }
            rendered.push_str(&entry);
        }
        if truncated {
            break;
        }
        printed_to = to;
    }
    Ok((rendered, hits.len(), truncated))
}

#[async_trait]
impl ToolHandler for BorrilReadArtifactHandler {
    async fn execute(
        &self,
        ctx: &ActorContext,
        args: Value,
        _approved: bool,
    ) -> ToolExecutionOutcome {
        let Some(artifact_id) = args.get("artifact_id").and_then(|v| v.as_str()) else {
            return ToolExecutionOutcome::Error {
                message: "missing required `artifact_id`".into(),
            };
        };
        let query = args
            .get("query")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|q| !q.is_empty());
        let use_regex = args.get("regex").and_then(|v| v.as_bool()).unwrap_or(false);
        let context_lines = args
            .get("context_lines")
            .and_then(|v| v.as_u64())
            .unwrap_or(2)
            .min(10) as usize;
        let has_byte_offset = args.get("byte_offset").is_some_and(|v| !v.is_null());
        let byte_offset = args
            .get("byte_offset")
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as usize;
        let tail_bytes = args
            .get("tail_bytes")
            .and_then(|v| v.as_u64())
            .map(|n| n.clamp(4, 256 * 1024) as usize);
        if tail_bytes.is_some() && has_byte_offset {
            return ToolExecutionOutcome::Error {
                message: "cannot combine `tail_bytes` with `byte_offset`".into(),
            };
        }
        let max_bytes = args
            .get("max_bytes")
            .and_then(|v| v.as_u64())
            .unwrap_or(16_384)
            .clamp(4, 256 * 1024) as usize;
        let loaded = match self.store.load_artifact(artifact_id).await {
            Ok(Some(art)) => Ok(Some(art)),
            Ok(None) => {
                let mut resolved = None;
                for owner in [&ctx.instance_id, &ctx.root_instance_id] {
                    if let Ok(list) = self.store.list_artifacts(owner, None, 256).await
                        && let Some(found) = list
                            .into_iter()
                            .find(|a| a.bookmark_key.as_deref() == Some(artifact_id))
                    {
                        resolved = self
                            .store
                            .load_artifact(&found.artifact_id)
                            .await
                            .ok()
                            .flatten();
                        if resolved.is_some() {
                            break;
                        }
                    }
                }
                Ok(resolved)
            }
            Err(e) => Err(e),
        };
        let owned = loaded.map(|found| {
            found.filter(|art| {
                art.instance_id == ctx.instance_id.canonical()
                    || art.instance_id == ctx.root_instance_id.canonical()
            })
        });
        match owned {
            Ok(Some(art)) => {
                let total = art.content.len();
                let out = if let Some(q) = query {
                    let (matches_text, match_count, truncated) = match search_artifact_content(
                        &art.content,
                        q,
                        use_regex,
                        context_lines,
                        max_bytes,
                    ) {
                        Ok(res) => res,
                        Err(message) => return ToolExecutionOutcome::Error { message },
                    };
                    json!({
                        "artifact_id": art.artifact_id,
                        "query": q,
                        "regex": use_regex,
                        "matches": match_count,
                        "byte_len": total,
                        "truncated": truncated,
                        "content": matches_text,
                    })
                } else if let Some(tb) = tail_bytes {
                    let mut start = total.saturating_sub(tb);
                    while start < total && !art.content.is_char_boundary(start) {
                        start += 1;
                    }
                    let slice = &art.content[start..total];
                    json!({
                        "artifact_id": art.artifact_id,
                        "byte_offset": start,
                        "byte_len": total,
                        "tail": true,
                        "truncated": start > 0,
                        "content": slice,
                    })
                } else {
                    let mut start = byte_offset.min(total);
                    while start < total && !art.content.is_char_boundary(start) {
                        start += 1;
                    }
                    let mut end = start.saturating_add(max_bytes).min(total);
                    while end > start && !art.content.is_char_boundary(end) {
                        end -= 1;
                    }
                    let slice = &art.content[start..end];
                    let truncated = end < total;
                    json!({
                        "artifact_id": art.artifact_id,
                        "byte_offset": start,
                        "byte_len": total,
                        "truncated": truncated,
                        "next_offset": if truncated { Some(end) } else { None },
                        "content": slice,
                    })
                };
                let raw_byte_len = out.to_string().len();
                ToolExecutionOutcome::Ok {
                    details: None,
                    content: out,
                    raw_byte_len,
                    profile_patch: None,
                    trust: if art.trusted {
                        TrustLevel::Trusted
                    } else {
                        TrustLevel::UntrustedExternal
                    },
                    attachments: Vec::new(),
                }
            }
            Ok(None) => ToolExecutionOutcome::Error {
                message: format!("artifact '{artifact_id}' not found"),
            },
            Err(e) => ToolExecutionOutcome::Error {
                message: e.to_string(),
            },
        }
    }
}

pub struct BorrilLoadSkillHandler {
    skills: Arc<HashMap<String, (String, Option<String>)>>,
    resources: Arc<HashMap<String, Vec<String>>>,
}

impl BorrilLoadSkillHandler {
    pub fn new(skills: HashMap<String, (String, Option<String>)>) -> Self {
        Self {
            skills: Arc::new(skills),
            resources: Arc::default(),
        }
    }

    /// Lists each skill's resource paths in the `resources` field of its `load_skill` result.
    ///
    /// Only the paths are listed. The model reads a file's content with `read_skill_resource`.
    pub fn with_resource_paths(mut self, resources: HashMap<String, Vec<String>>) -> Self {
        self.resources = Arc::new(resources);
        self
    }

    pub fn tool_spec() -> ToolSpec {
        ToolSpec {
            name: LOAD_SKILL_TOOL.into(),
            description:
                "Load the full instructions for an on-demand skill listed in <available_skills>."
                    .into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "skill_id": { "type": "string", "description": "Skill ID to load." }
                },
                "required": ["skill_id"]
            }),
            concurrency: ConcurrencyClass::ReadOnlyParallel,
            trust: TrustLevel::Trusted,
            deferred: false,
        }
    }
}

#[async_trait]
impl ToolHandler for BorrilLoadSkillHandler {
    async fn execute(
        &self,
        _ctx: &ActorContext,
        args: Value,
        _approved: bool,
    ) -> ToolExecutionOutcome {
        let Some(skill_id) = args.get("skill_id").and_then(|v| v.as_str()) else {
            return ToolExecutionOutcome::Error {
                message: "missing required `skill_id`".into(),
            };
        };
        let Some((summary, body)) = self.skills.get(skill_id) else {
            return ToolExecutionOutcome::Error {
                message: format!("skill '{skill_id}' is not available on this template"),
            };
        };
        let mut out = json!({
            "skill_id": skill_id,
            "summary": summary,
            "body_md": body.as_deref().unwrap_or(summary.as_str()),
        });
        if let Some(paths) = self.resources.get(skill_id).filter(|p| !p.is_empty()) {
            out["resources"] = json!(paths);
        }
        let raw_byte_len = out.to_string().len();
        ToolExecutionOutcome::Ok {
            details: None,
            content: out,
            raw_byte_len,
            profile_patch: None,
            trust: TrustLevel::Trusted,
            attachments: Vec::new(),
        }
    }
}

pub struct BorrilVaultRecallHandler {
    store: Arc<dyn BorrilStore>,
}

impl BorrilVaultRecallHandler {
    pub fn new(store: Arc<dyn BorrilStore>) -> Self {
        Self { store }
    }

    pub fn tool_spec() -> ToolSpec {
        ToolSpec {
            name: RECALL_VAULT_TOOL.into(),
            description:
                "Search this instance's isolated episodic Vault memory (0-LLM FTS5 recall).".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Keywords to search in episodic memory." },
                    "limit": { "type": "integer", "description": "Optional max entries to return (default 5)." }
                },
                "required": ["query"]
            }),
            concurrency: ConcurrencyClass::ReadOnlyParallel,
            trust: TrustLevel::Trusted,
            deferred: false,
        }
    }
}

#[async_trait]
impl ToolHandler for BorrilVaultRecallHandler {
    async fn execute(
        &self,
        ctx: &ActorContext,
        args: Value,
        _approved: bool,
    ) -> ToolExecutionOutcome {
        let Some(query) = args.get("query").and_then(|v| v.as_str()) else {
            return ToolExecutionOutcome::Error {
                message: "missing required `query`".into(),
            };
        };
        let limit = args
            .get("limit")
            .and_then(|v| v.as_u64())
            .unwrap_or(5)
            .clamp(1, 25) as usize;
        let namespace = format!("vault:{}", ctx.root_instance_id.canonical());
        match self.store.vault_recall(&namespace, query, limit).await {
            Ok(entries) => {
                let out = json!({ "entries": entries, "count": entries.len() });
                let raw_byte_len = out.to_string().len();
                ToolExecutionOutcome::Ok {
                    details: None,
                    content: out,
                    raw_byte_len,
                    profile_patch: None,
                    trust: TrustLevel::Trusted,
                    attachments: Vec::new(),
                }
            }
            Err(e) => ToolExecutionOutcome::Error {
                message: e.to_string(),
            },
        }
    }
}

/// Credentials the runtime learned while it ran, such as the values of a secret file a tool
/// read, which every later tool result masks. Clones share one set.
#[derive(Clone, Default)]
pub struct LearnedSecrets(Arc<std::sync::RwLock<Vec<String>>>);

impl std::fmt::Debug for LearnedSecrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("LearnedSecrets")
            .field(&self.values().len())
            .finish()
    }
}

impl LearnedSecrets {
    /// Adds `values`, ignoring those shorter than
    /// [`MIN_SECRET_CHARS`](borril_kernel::MIN_SECRET_CHARS), which would match ordinary text.
    pub fn add(&self, values: impl IntoIterator<Item = String>) {
        let mut known = self.0.write().unwrap_or_else(|e| e.into_inner());
        for value in values {
            if value.chars().count() >= borril_kernel::MIN_SECRET_CHARS && !known.contains(&value) {
                known.push(value);
            }
        }
        known.sort_by_key(|v| std::cmp::Reverse(v.len()));
    }

    fn values(&self) -> Vec<String> {
        self.0.read().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// What the runtime does to text before a model, the store or a client sees it: it masks
/// credentials as [`MASK`](borril_kernel::MASK) and spills large tool results to artifacts.
///
/// Tool results, tool errors, details and progress are masked in full: every value in
/// [`secret_values`](Self::secret_values) or [`learned`](Self::learned), and every credential
/// [`mask_text`](borril_kernel::mask_text) finds. Text the model or a person wrote, such as
/// tool arguments and messages, has only the values in `secret_values` replaced, so a call
/// runs with the arguments the model gave.
#[derive(Clone, Debug)]
pub struct OutputHygiene {
    /// Results larger than this many bytes are stored as artifacts and shown as a preview.
    pub max_inline_bytes: usize,
    /// Values masked everywhere, such as the credentials in the host's environment.
    pub secret_values: Vec<String>,
    /// Values learned while the runtime runs; the runtime adds every value a tool records with
    /// [`ToolCx::secrets`](crate::ToolCx::secrets).
    pub learned: LearnedSecrets,
}

impl Default for OutputHygiene {
    fn default() -> Self {
        Self {
            max_inline_bytes: 24 * 1024,
            secret_values: Vec::new(),
            learned: LearnedSecrets::default(),
        }
    }
}

fn replace_all(input: &str, values: &[String]) -> String {
    let mut out = input.to_string();
    for secret in values {
        if !secret.is_empty() && out.contains(secret.as_str()) {
            out = out.replace(secret.as_str(), borril_kernel::MASK);
        }
    }
    out
}

fn lossy_env_vars(
    vars: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> Vec<(String, String)> {
    vars.into_iter()
        .map(|(name, value)| {
            (
                name.to_string_lossy().into_owned(),
                value.to_string_lossy().into_owned(),
            )
        })
        .collect()
}

impl OutputHygiene {
    /// Returns the default hygiene with the credentials in this process's environment masked,
    /// as [`with_env`](Self::with_env) finds them.
    ///
    /// Environment variables whose names or values are not valid UTF-8 are read lossily.
    pub fn from_env() -> Self {
        Self::default().with_env(lossy_env_vars(std::env::vars_os()))
    }

    /// Adds the credentials among `vars`, environment variables as name and value, to
    /// [`secret_values`](Self::secret_values): each value
    /// [`secret_part`](borril_kernel::secret_part) calls one, or the password in a URL, at
    /// least [`MIN_SECRET_CHARS`](borril_kernel::MIN_SECRET_CHARS) long.
    ///
    /// # Examples
    ///
    /// ```
    /// use borril_runtime::OutputHygiene;
    ///
    /// let hygiene = OutputHygiene::default().with_env([
    ///     ("GITHUB_TOKEN".to_string(), "ghp_0123456789abcdefghijABCDEFGHIJ012345".to_string()),
    ///     ("MAX_TOKENS".to_string(), "4096".to_string()),
    /// ]);
    /// assert_eq!(hygiene.secret_values.len(), 1);
    /// ```
    pub fn with_env(mut self, vars: impl IntoIterator<Item = (String, String)>) -> Self {
        for (name, value) in vars {
            if let Some(part) = borril_kernel::secret_part(Some(&name), &value)
                && part.chars().count() >= borril_kernel::MIN_SECRET_CHARS
                && !self.secret_values.iter().any(|known| known == part)
            {
                self.secret_values.push(part.to_string());
            }
        }
        self.secret_values
            .sort_by_key(|v| std::cmp::Reverse(v.len()));
        self
    }

    /// Returns `input` with every value in [`secret_values`](Self::secret_values) replaced by
    /// [`MASK`](borril_kernel::MASK), for text the model or a person wrote.
    pub fn redact_str(&self, input: &str) -> String {
        replace_all(input, &self.secret_values)
    }

    /// Returns `value` with [`redact_str`](Self::redact_str) applied to every string and key.
    pub fn redact_value(&self, value: Value) -> Value {
        if self.secret_values.is_empty() {
            return value;
        }
        match value {
            Value::String(s) => Value::String(self.redact_str(&s)),
            Value::Array(arr) => Value::Array(
                arr.into_iter()
                    .map(|item| self.redact_value(item))
                    .collect(),
            ),
            Value::Object(map) => {
                let mut out = serde_json::Map::with_capacity(map.len());
                for (k, v) in map {
                    out.insert(self.redact_str(&k), self.redact_value(v));
                }
                Value::Object(out)
            }
            other => other,
        }
    }

    /// Returns a message as it is queued and stored: its payload, text attachments and the
    /// text a command adds before it masked as [`mask_value`](Self::mask_value) masks them.
    pub fn mask_envelope(&self, mut envelope: borril_kernel::Envelope) -> borril_kernel::Envelope {
        envelope.payload = self.mask_value(std::mem::take(&mut envelope.payload));
        for part in &mut envelope.attachments {
            if let borril_kernel::ContentPart::Text { text } = part {
                *text = self.mask_str(text);
            }
        }
        for preamble in &mut envelope.preamble {
            preamble.text = self.mask_str(&preamble.text);
        }
        envelope
    }

    pub(crate) fn known(&self) -> Vec<String> {
        let mut known = self.learned.values();
        known.extend(self.secret_values.iter().cloned());
        known.sort_by_key(|v| std::cmp::Reverse(v.len()));
        known
    }

    /// Returns tool output with every credential masked: the known values and what
    /// [`mask_text`](borril_kernel::mask_text) finds.
    pub fn mask_str(&self, input: &str) -> String {
        borril_kernel::mask_text(&replace_all(input, &self.known()))
    }

    /// Returns tool output with [`mask_str`](Self::mask_str) applied to every string, and the
    /// string value of every key that names a credential, such as `"password"`, masked whole.
    pub fn mask_value(&self, value: Value) -> Value {
        self.mask_with(value, &self.known(), None)
    }

    fn mask_with(&self, value: Value, known: &[String], secret_key: Option<&str>) -> Value {
        match value {
            Value::String(s) => {
                let masked = borril_kernel::mask_text(&replace_all(&s, known));
                Value::String(match secret_key {
                    Some(key) => borril_kernel::mask_value(Some(key), &masked),
                    None => masked,
                })
            }
            Value::Array(arr) => Value::Array(
                arr.into_iter()
                    .map(|item| self.mask_with(item, known, secret_key))
                    .collect(),
            ),
            Value::Object(map) => {
                let mut out = serde_json::Map::with_capacity(map.len());
                for (k, v) in map {
                    let nested_key = if borril_kernel::secret_name(&k) {
                        Some(k.as_str())
                    } else {
                        secret_key
                    };
                    let v = self.mask_with(v, known, nested_key);
                    out.insert(replace_all(&k, known), v);
                }
                Value::Object(out)
            }
            other => other,
        }
    }

    pub fn sanitize_error(&self, message: &str, max_bytes: usize) -> String {
        if let Some(fatal_body) = message.strip_prefix(FATAL_TOOL_ERROR_PREFIX) {
            let clean = self.mask_str(fatal_body);
            return format!(
                "{FATAL_TOOL_ERROR_PREFIX}{}",
                truncate_head_tail_utf8(&clean, max_bytes)
            );
        }
        let clean = self.mask_str(message);
        truncate_head_tail_utf8(&clean, max_bytes)
    }

    pub async fn sanitize_and_maybe_spill(
        &self,
        store: &dyn BorrilStore,
        ctx: &ActorContext,
        call_id: &str,
        value: Value,
        source_trust: TrustLevel,
        now_ms: u64,
    ) -> (Value, usize) {
        let known = self.known();
        let redacted_val = self.mask_with(value, &known, None);
        let raw_serialized = serde_json::to_string(&redacted_val).unwrap_or_default();
        let redacted_str = replace_all(&raw_serialized, &known);
        let byte_len = redacted_str.len();

        let final_val: Value = serde_json::from_str(&redacted_str)
            .unwrap_or_else(|_| Value::String(redacted_str.clone()));

        if byte_len <= self.max_inline_bytes {
            return (final_val, byte_len);
        }

        let mut hasher = Sha256::new();
        hasher.update(redacted_str.as_bytes());
        let sha256 = format!("{:x}", hasher.finalize());
        let artifact_id = format!("art_{}", Uuid::new_v4().simple());

        let spill_res = store
            .store_turn_artifact(&ArtifactRecord {
                artifact_id: artifact_id.clone(),
                instance_id: ctx.instance_id.canonical(),
                turn_id: ctx.turn_id.clone(),
                bookmark_key: None,
                content_type: "application/json".into(),
                byte_len,
                sha256,
                content: redacted_str.clone(),
                created_at_ms: now_ms,
                trusted: source_trust == TrustLevel::Trusted,
            })
            .await;

        let spill_res = spill_res.and_then(|stored| {
            stored
                .then_some(())
                .ok_or_else(|| crate::store::StoreError::Db("the turn no longer exists".into()))
        });
        let preview = match spill_res {
            Ok(()) => json!({
                "spilled_to_artifact": artifact_id,
                "call_id": call_id,
                "original_bytes": byte_len,
                "read_hint": format!("read_artifact(artifact_id=\"{artifact_id}\", query=\"...\") or byte_offset=0"),
                "shape": json_shape(&final_val, 2),
                "head_preview": safe_utf8_prefix(&redacted_str, 512),
                "tail_preview": safe_utf8_suffix(&redacted_str, 512),
            }),
            Err(err) => {
                tracing::warn!(
                    call_id = %call_id,
                    error = %err,
                    "failed to spill oversized tool output to artifact store; truncating inline"
                );
                json!({
                    "artifact_spill_failed": true,
                    "call_id": call_id,
                    "original_bytes": byte_len,
                    "shape": json_shape(&final_val, 2),
                    "head_preview": safe_utf8_prefix(&redacted_str, 512),
                    "tail_preview": safe_utf8_suffix(&redacted_str, 512),
                })
            }
        };
        (preview, byte_len)
    }

    pub async fn sanitize_details(
        &self,
        store: &dyn BorrilStore,
        ctx: &ActorContext,
        details: Option<Value>,
        source_trust: TrustLevel,
        now_ms: u64,
    ) -> Option<Value> {
        let details = details.filter(|d| !d.is_null())?;
        let known = self.known();
        let redacted = replace_all(
            &serde_json::to_string(&self.mask_with(details, &known, None)).ok()?,
            &known,
        );
        let byte_len = redacted.len();
        if byte_len <= borril_kernel::MAX_TOOL_DETAILS_BYTES {
            return Some(serde_json::from_str(&redacted).unwrap_or(Value::String(redacted)));
        }
        let mut hasher = Sha256::new();
        hasher.update(redacted.as_bytes());
        let artifact_id = format!("art_{}", Uuid::new_v4().simple());
        let stored = store
            .store_turn_artifact(&ArtifactRecord {
                artifact_id: artifact_id.clone(),
                instance_id: ctx.instance_id.canonical(),
                turn_id: ctx.turn_id.clone(),
                bookmark_key: None,
                content_type: "application/json".into(),
                byte_len,
                sha256: format!("{:x}", hasher.finalize()),
                content: redacted,
                created_at_ms: now_ms,
                trusted: source_trust == TrustLevel::Trusted,
            })
            .await
            .unwrap_or(false);
        Some(
            borril_kernel::ToolDetail::Truncated {
                original_bytes: byte_len as u64,
                artifact_id: stored.then_some(artifact_id),
            }
            .to_value(),
        )
    }
}

fn truncate_head_tail_utf8(s: &str, max_bytes: usize) -> String {
    if max_bytes == 0 || s.len() <= max_bytes {
        return s.to_string();
    }
    let marker = format!(
        "\n... [truncated {} bytes] ...\n",
        s.len().saturating_sub(max_bytes)
    );
    if max_bytes <= marker.len() + 16 {
        return safe_utf8_prefix(s, max_bytes).to_string();
    }
    let half = (max_bytes - marker.len()) / 2;
    let head = safe_utf8_prefix(s, half);
    let tail = safe_utf8_suffix(s, half);
    format!("{head}{marker}{tail}")
}

pub fn json_shape(val: &Value, max_depth: usize) -> Value {
    if max_depth == 0 {
        return Value::String(match val {
            Value::Null => "null".into(),
            Value::Bool(_) => "bool".into(),
            Value::Number(_) => "number".into(),
            Value::String(s) => format!("string({} bytes)", s.len()),
            Value::Array(a) => format!("array(len={})", a.len()),
            Value::Object(m) => format!("object(keys={})", m.len()),
        });
    }
    match val {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map.iter().take(16) {
                out.insert(k.clone(), json_shape(v, max_depth - 1));
            }
            if map.len() > 16 {
                out.insert(
                    "...".into(),
                    Value::String(format!("+{} more keys", map.len() - 16)),
                );
            }
            Value::Object(out)
        }
        Value::Array(arr) => {
            let sample = arr
                .first()
                .map(|first| json_shape(first, max_depth - 1))
                .unwrap_or(Value::Null);
            json!({ "array_len": arr.len(), "element_shape": sample })
        }
        other => json_shape(other, 0),
    }
}

fn safe_utf8_prefix(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn safe_utf8_suffix(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut start = s.len() - max_bytes;
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

const TOOL_CANCEL_GRACE: Duration = Duration::from_millis(350);

pub use borril_kernel::MAY_HAVE_RUN;

const NOT_STARTED: &str = "Not run: the turn was stopped before this call started.";

pub const DEFAULT_TOOL_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_MAX_TOOL_TIMEOUT: Duration = Duration::from_secs(30 * 60);
pub const DEFAULT_HOOK_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEFAULT_MAX_TOOL_ERROR_BYTES: usize = 16 * 1024;

#[derive(Clone)]
pub struct ToolBatchOptions {
    pub tool_timeout: Duration,
    pub max_tool_timeout: Duration,
    pub hook_timeout: Duration,
    pub max_error_bytes: usize,
    pub tool_specs: HashMap<String, ToolSpec>,
    /// Tools whose registered parameters no longer match the spec the model was shown, with
    /// the error each call returns instead of running.
    pub schema_conflicts: HashMap<String, String>,
    pub event_bus: Option<EventBus>,
    pub step_index: u32,
    /// The permissions each call is checked against right before it runs. `None` runs every
    /// call of the batch.
    pub live_permissions: Option<LivePermissions>,
    /// Records which calls reached their tool. Once it is stopped, no further one does.
    pub started: StartedCalls,
    /// Whether a fatal tool error ends the turn. With `false` it is an ordinary error for the
    /// model, as in a subagent.
    pub fatal_ends_turn: bool,
}

impl Default for ToolBatchOptions {
    fn default() -> Self {
        Self {
            tool_timeout: DEFAULT_TOOL_TIMEOUT,
            max_tool_timeout: DEFAULT_MAX_TOOL_TIMEOUT,
            hook_timeout: DEFAULT_HOOK_TIMEOUT,
            max_error_bytes: DEFAULT_MAX_TOOL_ERROR_BYTES,
            tool_specs: HashMap::new(),
            schema_conflicts: HashMap::new(),
            event_bus: None,
            step_index: 0,
            live_permissions: None,
            started: StartedCalls::default(),
            fatal_ends_turn: true,
        }
    }
}

pub(crate) async fn review_call(
    hook: &dyn HookHandler,
    input: BeforeToolInput,
    timeout: Duration,
    hygiene: &OutputHygiene,
) -> HookVerdict {
    let tool_name = input.tool_name.clone();
    let call_id = input.call_id.clone();
    match tokio::time::timeout(timeout, hook.before_tool(input)).await {
        Ok(BeforeToolDecision::Allow) => HookVerdict::Allow,
        Ok(BeforeToolDecision::EditArgs { args }) => HookVerdict::EditArgs { args },
        Ok(BeforeToolDecision::Deny { reason }) => HookVerdict::Deny {
            reason: hygiene.mask_str(&reason),
        },
        Ok(BeforeToolDecision::Suspend { interaction }) => HookVerdict::Suspend { interaction },
        Err(_) => {
            tracing::warn!(tool = %tool_name, call_id = %call_id, "before_tool hook timed out");
            HookVerdict::Deny {
                reason: hygiene.mask_str(&format!(
                    "before_tool hook timed out after {}ms",
                    timeout.as_millis()
                )),
            }
        }
    }
}

pub(crate) async fn review_tool_calls(
    hook: Option<Arc<dyn HookHandler>>,
    hygiene: &OutputHygiene,
    instance_id: String,
    turn_id: String,
    calls: Vec<ExecutableToolCall>,
    timeout: Duration,
) -> Vec<ToolCallReview> {
    let mut reviews = Vec::with_capacity(calls.len());
    for call in calls {
        let verdict = match hook.as_ref() {
            Some(hook) => {
                let input = BeforeToolInput {
                    instance_id: instance_id.clone(),
                    turn_id: turn_id.clone(),
                    call_id: call.call_id.clone(),
                    tool_name: call.tool_name.clone(),
                    args: call.args.clone(),
                    approved: call.approved,
                };
                AssertUnwindSafe(review_call(hook.as_ref(), input, timeout, hygiene))
                    .catch_unwind()
                    .await
                    .unwrap_or_else(|_| {
                        tracing::error!(tool = %call.tool_name, call_id = %call.call_id, "before_tool hook panicked; refusing the call");
                        HookVerdict::Deny {
                            reason: "the check on this call crashed, so the call was not run".into(),
                        }
                    })
            }
            None => HookVerdict::Allow,
        };
        reviews.push(ToolCallReview {
            call_id: call.call_id,
            verdict,
        });
    }
    reviews
}

type ResourceKeyLockMap = Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>;

#[allow(clippy::too_many_arguments)]
pub async fn execute_tool_batch_with_options(
    registry: &ScopedToolRegistry,
    store: Arc<dyn BorrilStore>,
    hygiene: Arc<OutputHygiene>,
    hooks: Option<Arc<dyn HookHandler>>,
    telemetry: Option<TelemetryExporter>,
    ctx: ActorContext,
    calls: Vec<ExecutableToolCall>,
    now_ms: u64,
    options: ToolBatchOptions,
) -> Vec<(String, ToolExecutionOutcome)> {
    let key_locks: ResourceKeyLockMap = Arc::new(Mutex::new(HashMap::new()));
    let opts = Arc::new(options);

    let mut results = Vec::with_capacity(calls.len());
    let mut parallel_segment: Vec<ExecutableToolCall> = Vec::new();

    for call in calls {
        if call.concurrency == ConcurrencyClass::Exclusive {
            if !parallel_segment.is_empty() {
                let seg = std::mem::take(&mut parallel_segment);
                let seg_res = run_parallel_segment(
                    registry, &store, &hygiene, &hooks, &telemetry, &ctx, &key_locks, seg, now_ms,
                    &opts,
                )
                .await;
                results.extend(seg_res);
            }
            let one = run_single_tool_call(
                lookup_handler(registry, &opts, &call.tool_name),
                store.clone(),
                hygiene.clone(),
                hooks.clone(),
                telemetry.clone(),
                ctx.clone(),
                key_locks.clone(),
                call,
                now_ms,
                opts.clone(),
            )
            .await;
            results.push(one);
        } else {
            parallel_segment.push(call);
        }
    }

    if !parallel_segment.is_empty() {
        let seg_res = run_parallel_segment(
            registry,
            &store,
            &hygiene,
            &hooks,
            &telemetry,
            &ctx,
            &key_locks,
            parallel_segment,
            now_ms,
            &opts,
        )
        .await;
        results.extend(seg_res);
    }

    results
}

#[allow(clippy::too_many_arguments)]
async fn run_parallel_segment(
    registry: &ScopedToolRegistry,
    store: &Arc<dyn BorrilStore>,
    hygiene: &Arc<OutputHygiene>,
    hooks: &Option<Arc<dyn HookHandler>>,
    telemetry: &Option<TelemetryExporter>,
    ctx: &ActorContext,
    key_locks: &ResourceKeyLockMap,
    calls: Vec<ExecutableToolCall>,
    now_ms: u64,
    opts: &Arc<ToolBatchOptions>,
) -> Vec<(String, ToolExecutionOutcome)> {
    let mut ordered = FuturesOrdered::new();
    for call in calls {
        let handler = lookup_handler(registry, opts, &call.tool_name);
        ordered.push_back(run_single_tool_call(
            handler,
            store.clone(),
            hygiene.clone(),
            hooks.clone(),
            telemetry.clone(),
            ctx.clone(),
            key_locks.clone(),
            call,
            now_ms,
            opts.clone(),
        ));
    }
    let mut out = Vec::new();
    while let Some(item) = ordered.next().await {
        out.push(item);
    }
    out
}

fn merge_after_tool(
    raw: &ToolExecutionOutcome,
    patched: ToolExecutionOutcome,
) -> ToolExecutionOutcome {
    match (raw, patched) {
        (
            ToolExecutionOutcome::Ok {
                trust: raw_trust,
                details: raw_details,
                ..
            },
            ToolExecutionOutcome::Ok {
                content,
                raw_byte_len,
                profile_patch,
                trust,
                details,
                attachments,
            },
        ) => ToolExecutionOutcome::Ok {
            details: details.or_else(|| raw_details.clone()),
            content,
            raw_byte_len,
            profile_patch,
            trust: if *raw_trust == TrustLevel::UntrustedExternal {
                TrustLevel::UntrustedExternal
            } else {
                trust
            },
            attachments,
        },
        (_, patched) => patched,
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_single_tool_call(
    handler: Result<Arc<dyn ToolHandler>, String>,
    store: Arc<dyn BorrilStore>,
    hygiene: Arc<OutputHygiene>,
    hooks: Option<Arc<dyn HookHandler>>,
    telemetry: Option<TelemetryExporter>,
    ctx: ActorContext,
    key_locks: ResourceKeyLockMap,
    call: ExecutableToolCall,
    now_ms: u64,
    opts: Arc<ToolBatchOptions>,
) -> (String, ToolExecutionOutcome) {
    let started = Instant::now();
    let start_ns = now_unix_nano();
    let call_id = call.call_id.clone();
    let tool_name = call.tool_name.clone();
    let receipts = ReceiptSink::new(store.clone(), hygiene.clone(), &ctx, &call_id, call.trust);
    let mut call_ctx = ctx.clone();
    call_ctx.receipts = receipts.clone();
    let run = AssertUnwindSafe(run_tool_call(
        handler,
        store,
        hygiene,
        hooks,
        telemetry.clone(),
        call_ctx,
        key_locks,
        call,
        now_ms,
        opts.clone(),
    ))
    .catch_unwind()
    .await;
    if let Ok(finished) = run {
        return finished;
    }
    tracing::error!(tool = %tool_name, call_id = %call_id, "tool call panicked");
    let outcome = receipts
        .settle(ToolExecutionOutcome::Error {
            message: format!("tool '{tool_name}' crashed. {MAY_HAVE_RUN}"),
        })
        .await;
    finish_tool_telemetry(
        telemetry.as_ref(),
        opts.event_bus.as_ref(),
        &ctx,
        &tool_name,
        &call_id,
        &format!("tool_{call_id}"),
        start_ns,
        started,
        &outcome,
    )
    .await;
    (call_id, outcome)
}

#[allow(clippy::too_many_arguments)]
async fn run_tool_call(
    handler: Result<Arc<dyn ToolHandler>, String>,
    store: Arc<dyn BorrilStore>,
    hygiene: Arc<OutputHygiene>,
    hooks: Option<Arc<dyn HookHandler>>,
    telemetry: Option<TelemetryExporter>,
    mut call_ctx: ActorContext,
    key_locks: ResourceKeyLockMap,
    call: ExecutableToolCall,
    now_ms: u64,
    opts: Arc<ToolBatchOptions>,
) -> (String, ToolExecutionOutcome) {
    let started = Instant::now();
    let start_ns = now_unix_nano();
    call_ctx.tool_call_id = Some(call.call_id.clone());
    call_ctx.plan_mode = call.plan_mode;
    call_ctx.approved_by_person = call.approved_by_person;
    let item_id = format!("tool_{}", call.call_id);

    let redacted_initial_args = hygiene.redact_value(call.args.clone());
    if let Some(ref bus) = opts.event_bus {
        bus.emit_agent_event(AgentEvent::ToolCallStarted {
            turn_id: call_ctx.turn_id.clone(),
            item_id: item_id.clone(),
            call_id: call.call_id.clone(),
            tool_name: call.tool_name.clone(),
            args: redacted_initial_args.clone(),
        });
    }

    let handler = match handler {
        Ok(handler) => handler,
        Err(message) => {
            finish_tool_telemetry(
                telemetry.as_ref(),
                opts.event_bus.as_ref(),
                &call_ctx,
                &call.tool_name,
                &call.call_id,
                &item_id,
                start_ns,
                started,
                &ToolExecutionOutcome::Error {
                    message: message.clone(),
                },
            )
            .await;
            return (call.call_id, ToolExecutionOutcome::Error { message });
        }
    };

    let schema_err = if let Some(conflict) = opts.schema_conflicts.get(&call.tool_name) {
        Some(conflict.clone())
    } else if let Some(spec) = opts.tool_specs.get(&call.tool_name) {
        validate_json_schema(&spec.params_schema, &call.args)
            .err()
            .map(|errs| format_validation_error(&call.tool_name, &errs, &call.args))
    } else if call.args.get("_truncated_raw").is_some() {
        Some(format_validation_error(
            &call.tool_name,
            &["malformed or truncated JSON arguments; please re-send valid JSON".into()],
            &call.args,
        ))
    } else {
        None
    };

    if let Some(message) = schema_err {
        let outcome = ToolExecutionOutcome::Error {
            message: hygiene.sanitize_error(&message, opts.max_error_bytes),
        };
        finish_tool_telemetry(
            telemetry.as_ref(),
            opts.event_bus.as_ref(),
            &call_ctx,
            &call.tool_name,
            &call.call_id,
            &item_id,
            start_ns,
            started,
            &outcome,
        )
        .await;
        return (call.call_id, outcome);
    }

    let _key_guard = if let ConcurrencyClass::ResourceKeyed(ref key) = call.concurrency {
        let key_mutex = {
            let mut map = key_locks.lock().await;
            map.entry(key.clone())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        Some(key_mutex.lock_owned().await)
    } else {
        None
    };

    let mut effective_args = call.args.clone();
    let pre_outcome = match hooks.as_ref() {
        Some(hook) if !call.reviewed => {
            let input = BeforeToolInput {
                instance_id: call_ctx.instance_id.canonical(),
                turn_id: call_ctx.turn_id.clone(),
                call_id: call.call_id.clone(),
                tool_name: call.tool_name.clone(),
                args: effective_args.clone(),
                approved: call.approved,
            };
            match review_call(hook.as_ref(), input, opts.hook_timeout, &hygiene).await {
                HookVerdict::Allow => None,
                HookVerdict::EditArgs { args } => {
                    effective_args = args;
                    None
                }
                HookVerdict::Deny { reason } => {
                    Some(ToolExecutionOutcome::Error { message: reason })
                }
                HookVerdict::Suspend { interaction } => {
                    Some(ToolExecutionOutcome::Suspend { interaction })
                }
            }
        }
        _ => None,
    };

    let pre_outcome = match (pre_outcome, opts.live_permissions.as_ref()) {
        (None, Some(permissions)) => match permissions.check(call.clone()).await {
            Ok(current) => {
                call_ctx.plan_mode = current.plan_mode;
                None
            }
            Err(message) => Some(ToolExecutionOutcome::Error { message }),
        },
        (decided, _) => decided,
    };

    let outcome = match pre_outcome {
        Some(intercepted) => intercepted,
        None if call_ctx.cancel.is_cancelled() || !opts.started.begin(&call.call_id) => {
            ToolExecutionOutcome::Error {
                message: NOT_STARTED.into(),
            }
        }
        None => {
            let limit = call_timeout(handler.as_ref(), opts.tool_timeout, opts.max_tool_timeout);
            let raw = run_cancellable_tool_with_timeout(
                handler,
                &call_ctx,
                effective_args.clone(),
                call.approved,
                &call.tool_name,
                limit,
            )
            .await;
            let raw = if opts.fatal_ends_turn {
                raw
            } else {
                without_fatal_mark(raw)
            };
            let raw = call_ctx.receipts.settle(raw).await;

            if let Some(ref hook) = hooks {
                let input = AfterToolInput {
                    instance_id: call_ctx.instance_id.canonical(),
                    turn_id: call_ctx.turn_id.clone(),
                    call_id: call.call_id.clone(),
                    tool_name: call.tool_name.clone(),
                    args: effective_args.clone(),
                };
                match tokio::time::timeout(opts.hook_timeout, hook.after_tool(input, raw.clone()))
                    .await
                {
                    Ok(patched) => merge_after_tool(&raw, patched),
                    Err(_) => {
                        tracing::warn!(
                            tool = %call.tool_name,
                            call_id = %call.call_id,
                            "after_tool hook timed out; keeping original tool result"
                        );
                        raw
                    }
                }
            } else {
                raw
            }
        }
    };

    let sanitized = match outcome {
        ToolExecutionOutcome::Ok {
            content,
            profile_patch,
            trust,
            details,
            attachments,
            ..
        } => {
            let source_trust = crate::policy::stricter_trust(trust, call.trust);
            let (clean_val, byte_len) = hygiene
                .sanitize_and_maybe_spill(
                    store.as_ref(),
                    &call_ctx,
                    &call.call_id,
                    content,
                    source_trust,
                    now_ms,
                )
                .await;
            let details = hygiene
                .sanitize_details(store.as_ref(), &call_ctx, details, source_trust, now_ms)
                .await;
            let details = note_spill(details, &clean_val);
            ToolExecutionOutcome::Ok {
                details,
                content: clean_val,
                raw_byte_len: byte_len,
                profile_patch,
                trust,
                attachments,
            }
        }
        ToolExecutionOutcome::Error { message } => ToolExecutionOutcome::Error {
            message: hygiene.sanitize_error(&message, opts.max_error_bytes),
        },
        suspend @ ToolExecutionOutcome::Suspend { .. } => suspend,
    };

    finish_tool_telemetry(
        telemetry.as_ref(),
        opts.event_bus.as_ref(),
        &call_ctx,
        &call.tool_name,
        &call.call_id,
        &item_id,
        start_ns,
        started,
        &sanitized,
    )
    .await;

    (call.call_id, sanitized)
}

#[allow(clippy::too_many_arguments)]
async fn finish_tool_telemetry(
    telemetry: Option<&TelemetryExporter>,
    event_bus: Option<&EventBus>,
    ctx: &ActorContext,
    tool_name: &str,
    call_id: &str,
    item_id: &str,
    start_ns: u64,
    started: Instant,
    outcome: &ToolExecutionOutcome,
) {
    let duration_ms = started.elapsed().as_millis() as u64;
    let details = match outcome {
        ToolExecutionOutcome::Ok { details, .. } => {
            borril_kernel::cap_tool_details(details.clone())
        }
        _ => None,
    };
    let (is_error, error_message, result_val) = match outcome {
        ToolExecutionOutcome::Ok { content, .. } => (false, None, content.clone()),
        ToolExecutionOutcome::Error { message } => {
            let clean = message
                .strip_prefix(FATAL_TOOL_ERROR_PREFIX)
                .unwrap_or(message);
            (true, Some(clean.to_string()), json!({ "error": clean }))
        }
        ToolExecutionOutcome::Suspend { interaction } => (
            false,
            None,
            json!({ "suspended": interaction.interaction_id }),
        ),
    };

    if let Some(bus) = event_bus
        && !matches!(outcome, ToolExecutionOutcome::Suspend { .. })
    {
        bus.emit_agent_event(AgentEvent::ToolCallFinished {
            turn_id: ctx.turn_id.clone(),
            item_id: item_id.to_string(),
            call_id: call_id.to_string(),
            tool_name: tool_name.to_string(),
            result: result_val,
            is_error,
            duration_ms,
            details,
        });
    }

    emit_tool_span(
        telemetry,
        ctx,
        tool_name,
        call_id,
        start_ns,
        is_error,
        error_message,
    );
}

fn emit_tool_span(
    telemetry: Option<&TelemetryExporter>,
    ctx: &ActorContext,
    tool_name: &str,
    call_id: &str,
    start_ns: u64,
    is_error: bool,
    error_message: Option<String>,
) {
    let Some(exporter) = telemetry else {
        return;
    };
    exporter.emit(GenAiSpan {
        tool_name: Some(tool_name.to_string()),
        tool_call_id: Some(call_id.to_string()),
        is_error,
        error_message,
        ..GenAiSpan::for_turn(
            &ctx.root_turn_id,
            format!("execute_tool {tool_name}"),
            "execute_tool",
            ctx.instance_id.canonical(),
            ctx.turn_id.clone(),
            start_ns,
        )
    });
}

pub async fn run_cancellable_tool(
    handler: Arc<dyn ToolHandler>,
    ctx: &ActorContext,
    args: Value,
    approved: bool,
) -> ToolExecutionOutcome {
    run_cancellable_tool_with_timeout(handler, ctx, args, approved, "tool", DEFAULT_TOOL_TIMEOUT)
        .await
}

pub async fn run_cancellable_tool_with_timeout(
    handler: Arc<dyn ToolHandler>,
    ctx: &ActorContext,
    args: Value,
    approved: bool,
    tool_name: &str,
    tool_timeout: Duration,
) -> ToolExecutionOutcome {
    let call_cancel = ctx.cancel.child_token();
    let mut call_ctx = ctx.clone();
    call_ctx.cancel = call_cancel.clone();

    let fut = handler.execute(&call_ctx, args, approved);
    tokio::pin!(fut);

    let timer = tokio::time::sleep(tool_timeout);
    tokio::pin!(timer);

    tokio::select! {
        biased;
        res = &mut fut => res,
        () = ctx.cancel.cancelled() => {
            call_cancel.cancel();
            match tokio::time::timeout(TOOL_CANCEL_GRACE, &mut fut).await {
                Ok(res) => res,
                Err(_) => ToolExecutionOutcome::Error {
                    message: format!("Cancelled during execution. {MAY_HAVE_RUN}"),
                },
            }
        }
        () = &mut timer => {
            call_cancel.cancel();
            match tokio::time::timeout(TOOL_CANCEL_GRACE, &mut fut).await {
                Ok(res) => res,
                Err(_) => ToolExecutionOutcome::Error {
                    message: format!(
                        "tool '{tool_name}' timed out after {}ms. {MAY_HAVE_RUN}",
                        tool_timeout.as_millis()
                    ),
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(content: &str, trust: TrustLevel) -> ToolExecutionOutcome {
        ToolExecutionOutcome::Ok {
            details: None,
            content: json!(content),
            raw_byte_len: content.len(),
            profile_patch: None,
            trust,
            attachments: Vec::new(),
        }
    }

    #[test]
    fn an_after_tool_hook_cannot_make_an_untrusted_result_trusted() {
        let raw = ok("injected", TrustLevel::UntrustedExternal);
        let rewritten = merge_after_tool(&raw, ok("redacted", TrustLevel::Trusted));
        assert_eq!(rewritten, ok("redacted", TrustLevel::UntrustedExternal));
        let clean = merge_after_tool(
            &ok("fine", TrustLevel::Trusted),
            ok("edited", TrustLevel::Trusted),
        );
        assert_eq!(clean, ok("edited", TrustLevel::Trusted));
    }

    #[test]
    fn an_after_tool_hook_that_leaves_out_details_keeps_the_tools_own() {
        let with_details = |content: &str, details: Value| match ok(content, TrustLevel::Trusted) {
            ToolExecutionOutcome::Ok {
                content,
                raw_byte_len,
                profile_patch,
                trust,
                attachments,
                ..
            } => ToolExecutionOutcome::Ok {
                details: Some(details),
                content,
                raw_byte_len,
                profile_patch,
                trust,
                attachments,
            },
            other => other,
        };
        let raw = with_details("fine", json!({"type": "diff", "diff": "+1"}));
        assert_eq!(
            merge_after_tool(&raw, ok("edited", TrustLevel::Trusted)),
            with_details("edited", json!({"type": "diff", "diff": "+1"}))
        );
        assert_eq!(
            merge_after_tool(&raw, with_details("edited", json!({"type": "masked"}))),
            with_details("edited", json!({"type": "masked"}))
        );
    }

    fn deferred(name: &str, description: &str) -> ToolSpec {
        ToolSpec {
            name: name.into(),
            description: description.into(),
            params_schema: json!({"type": "object", "properties": {"id": {"type": "integer"}}}),
            concurrency: ConcurrencyClass::ReadOnlyParallel,
            trust: TrustLevel::Trusted,
            deferred: true,
        }
    }

    fn handler() -> BorrilToolSearchHandler {
        BorrilToolSearchHandler::new(vec![
            deferred("calendar_create_event", "Create a calendar event"),
            deferred("crm_update_deal", "Change the stage of a sales deal"),
            deferred("crm_lookup", "Read a deal and its notes"),
            deferred("send_email", "Send an email to a contact"),
            deferred("archive_query", "Query cold archive records"),
        ])
    }

    fn names(out: &Value) -> Vec<String> {
        out["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn search_ranks_name_word_hits_above_description_hits() {
        let out = handler().search("update deal", 8);
        let found = names(&out);
        assert_eq!(found[0], "crm_update_deal");
        assert!(found.contains(&"crm_lookup".to_string()));
        assert!(!found.contains(&"send_email".to_string()));
        assert!(out["tools"][0]["parameters"]["properties"]["id"].is_object());
        assert!(out["usage"].as_str().unwrap().contains("call_tool"));
    }

    #[test]
    fn search_treats_separators_as_word_breaks() {
        assert_eq!(names(&handler().search("send-email", 8))[0], "send_email");
        assert_eq!(names(&handler().search("crm_lookup", 8))[0], "crm_lookup");
        assert_eq!(
            names(&handler().search("Calendar", 8))[0],
            "calendar_create_event"
        );
    }

    #[test]
    fn search_respects_limit_and_reports_more_matches() {
        let out = handler().search("crm", 1);
        assert_eq!(names(&out), vec!["crm_lookup"]);
        assert_eq!(out["more_matches"], 1);
        assert_eq!(names(&handler().search("", 2)).len(), 2);
    }

    #[test]
    fn select_fetches_exact_tools_and_flags_unknown_names() {
        let out = handler().search("select:send_email, crm_lookpu", 8);
        assert_eq!(names(&out), vec!["send_email"]);
        assert_eq!(out["not_found"][0], "crm_lookpu (did you mean crm_lookup?)");
    }

    #[test]
    fn search_without_matches_lists_some_deferred_tools() {
        let out = handler().search("kubernetes", 8);
        assert_eq!(out["count"], 0);
        let message = out["message"].as_str().unwrap();
        assert!(
            message.starts_with("No deferred tool matches 'kubernetes'."),
            "{message}"
        );
        assert!(
            message.contains("archive_query, calendar_create_event"),
            "{message}"
        );
    }

    #[test]
    fn unknown_tool_message_suggests_and_lists_tools() {
        let registry = ScopedToolRegistry {
            handlers: Arc::new(HashMap::new()),
        };
        let mut specs = HashMap::new();
        for spec in [
            deferred("send_email", "Send an email"),
            ToolSpec {
                deferred: false,
                ..deferred("read_file", "Read a file")
            },
            ToolSpec {
                deferred: false,
                ..deferred("write_file", "Write a file")
            },
        ] {
            specs.insert(spec.name.clone(), spec);
        }
        assert_eq!(
            unknown_tool_message("read_flie", &registry, &specs),
            "Tool 'read_flie' does not exist. Did you mean 'read_file'? Available tools: read_file, write_file. More tools can be found with search_tools."
        );
        assert_eq!(
            unknown_tool_message("deploy", &registry, &HashMap::new()),
            "Tool 'deploy' does not exist."
        );
    }

    #[test]
    fn mask_value_carries_credential_names_into_nested_values() {
        let hygiene = OutputHygiene::default();
        let masked = hygiene.mask_value(json!({
            "password": {"value": "hunter2"},
            "token": ["abc", {"nested": "deep-secret"}],
            "record": {"api_key": ["keyvalue"], "name": "visible"},
            "list": [{"secret": {"value": "hidden"}}],
            "safe": "visible"
        }));
        assert_eq!(masked["password"]["value"], "***");
        assert_eq!(masked["token"][0], "***");
        assert_eq!(masked["token"][1]["nested"], "***");
        assert_eq!(masked["record"]["api_key"][0], "***");
        assert_eq!(masked["record"]["name"], "visible");
        assert_eq!(masked["list"][0]["secret"]["value"], "***");
        assert_eq!(masked["safe"], "visible");
    }

    #[cfg(unix)]
    #[test]
    fn env_vars_that_are_not_utf8_are_read_lossily() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        let pairs = lossy_env_vars([
            (
                OsString::from("GITHUB_TOKEN"),
                OsString::from_vec(b"ghp_0123456789abcdefghijABCDEFGHIJ012345\xff".to_vec()),
            ),
            (
                OsString::from_vec(b"BAD\xff".to_vec()),
                OsString::from_vec(b"value\xfe".to_vec()),
            ),
        ]);
        let hygiene = OutputHygiene::default().with_env(pairs.clone());
        assert!(pairs[0].1.contains('\u{fffd}'));
        assert!(pairs[1].0.contains('\u{fffd}'));
        assert!(pairs[1].1.contains('\u{fffd}'));
        assert!(
            hygiene
                .secret_values
                .iter()
                .any(|secret| secret.starts_with("ghp_0123456789abcdefghijABCDEFGHIJ012345")),
            "{:?}",
            hygiene.secret_values
        );
    }
}
