use crate::actor::EventBus;
use crate::context::ActorContext;
use crate::events::AgentEvent;
use crate::hooks::{AfterToolInput, BeforeToolDecision, BeforeToolInput, HookHandler};
use crate::runtime::RuntimeInner;
use crate::schema::{format_validation_error, validate_json_schema};
use crate::store::{ArtifactRecord, BorrilStore};
use crate::subagent::SubagentRequest;
use crate::telemetry::{
    GenAiSpan, TelemetryExporter, new_span_id, now_unix_nano, trace_id_from_seed,
};
use crate::typed_tool::{ApprovalPolicy, FATAL_TOOL_ERROR_PREFIX};
use async_trait::async_trait;
use borril_kernel::{
    ConcurrencyClass, ExecutableToolCall, GateVerdict, OnSteerPolicy, PendingInteraction,
    SpawnMode, TemplateSpec, ToolExecutionOutcome, ToolSpec, TrustLevel,
};
use futures::stream::{FuturesOrdered, StreamExt};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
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
    pub fn assemble(
        template: &TemplateSpec,
        global_tools: &HashMap<String, Arc<dyn ToolHandler>>,
    ) -> Result<Self, String> {
        let mut scoped = HashMap::with_capacity(template.tools.len());
        for spec in &template.tools {
            let handler = global_tools.get(&spec.name).ok_or_else(|| {
                format!(
                    "template '{}' references unregistered tool '{}'",
                    template.id, spec.name
                )
            })?;
            scoped.insert(spec.name.clone(), handler.clone());
        }
        Ok(Self {
            handlers: Arc::new(scoped),
        })
    }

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
            name: "borril_tool_search".into(),
            description: "Discover and load full parameter schemas for deferred tools listed in <deferred_tools>.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Substring or keyword to filter deferred tools (empty returns all deferred tools)."
                    }
                }
            }),
            concurrency: ConcurrencyClass::ReadOnlyParallel,
            trust: TrustLevel::Trusted,
            deferred: false,
        }
    }
}

#[async_trait]
impl ToolHandler for BorrilToolSearchHandler {
    async fn execute(
        &self,
        _ctx: &ActorContext,
        args: Value,
        _approved: bool,
    ) -> ToolExecutionOutcome {
        let q = args
            .get("query")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let matches: Vec<Value> = self
            .deferred_specs
            .iter()
            .filter(|t| {
                q.is_empty()
                    || t.name.to_ascii_lowercase().contains(&q)
                    || t.description.to_ascii_lowercase().contains(&q)
            })
            .map(|t| {
                json!({
                    "name": t.name,
                    "description": t.description,
                    "parameters": t.params_schema,
                })
            })
            .collect();
        let out = json!({ "tools": matches, "count": matches.len() });
        let raw_byte_len = out.to_string().len();
        ToolExecutionOutcome::Ok {
            content: out,
            raw_byte_len,
            profile_patch: None,
        }
    }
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
            name: "spawn_subagent".into(),
            description: format!(
                "Delegate a scoped task to an isolated ephemeral subagent (allowed templates: {}).",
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
                        "description": "If true, share parent conversation prefix via O(1) WarmFork for KV-cache hits."
                    }
                },
                "required": ["template_id", "brief"]
            }),
            concurrency: ConcurrencyClass::Exclusive,
            trust: TrustLevel::Trusted,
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
        let port_id = match args.get("port_id").and_then(|v| v.as_str()) {
            Some(p) if !p.is_empty() => p.to_string(),
            _ => match rt.default_port_for_template(template_id).await {
                Some(p) => p,
                None => {
                    return ToolExecutionOutcome::Error {
                        message: format!(
                            "subagent template '{template_id}' is not registered or has no ports"
                        ),
                    };
                }
            },
        };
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
        match rt.spawn_subagent_internal(ctx, req).await {
            Ok(res) => {
                let out = json!({
                    "subagent_id": res.subagent_id,
                    "template_id": res.template_id,
                    "outcome": res.outcome,
                });
                let raw_byte_len = out.to_string().len();
                ToolExecutionOutcome::Ok {
                    content: out,
                    raw_byte_len,
                    profile_patch: None,
                }
            }
            Err(e) => ToolExecutionOutcome::Error {
                message: e.to_string(),
            },
        }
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
            name: "borril_read_artifact".into(),
            description:
                "Read a chunk of a spilled artifact (`art_...` handle) from the Artifact store."
                    .into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "artifact_id": { "type": "string", "description": "The `art_...` artifact ID to read." },
                    "byte_offset": { "type": "integer", "description": "Optional starting UTF-8 byte offset (default 0)." },
                    "max_bytes": { "type": "integer", "description": "Optional max bytes to read (default 16384)." }
                },
                "required": ["artifact_id"]
            }),
            concurrency: ConcurrencyClass::ReadOnlyParallel,
            trust: TrustLevel::Trusted,
            deferred: false,
        }
    }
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
        let byte_offset = args
            .get("byte_offset")
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as usize;
        let max_bytes = args
            .get("max_bytes")
            .and_then(|v| v.as_u64())
            .unwrap_or(16_384)
            .clamp(4, 256 * 1024) as usize;
        match self.store.load_artifact(artifact_id).await {
            Ok(Some(art)) => {
                if art.instance_id != ctx.instance_id.canonical()
                    && art.instance_id != ctx.root_instance_id.canonical()
                {
                    return ToolExecutionOutcome::Error {
                        message: format!(
                            "artifact '{artifact_id}' does not belong to this instance"
                        ),
                    };
                }
                let total = art.content.len();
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
                let out = json!({
                    "artifact_id": art.artifact_id,
                    "byte_offset": start,
                    "byte_len": total,
                    "truncated": truncated,
                    "next_offset": if truncated { Some(end) } else { None },
                    "content": slice,
                });
                let raw_byte_len = out.to_string().len();
                ToolExecutionOutcome::Ok {
                    content: out,
                    raw_byte_len,
                    profile_patch: None,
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
}

impl BorrilLoadSkillHandler {
    pub fn new(skills: HashMap<String, (String, Option<String>)>) -> Self {
        Self {
            skills: Arc::new(skills),
        }
    }

    pub fn tool_spec() -> ToolSpec {
        ToolSpec {
            name: "borril_load_skill".into(),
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
        let out = json!({
            "skill_id": skill_id,
            "summary": summary,
            "body_md": body.as_deref().unwrap_or(summary.as_str()),
        });
        let raw_byte_len = out.to_string().len();
        ToolExecutionOutcome::Ok {
            content: out,
            raw_byte_len,
            profile_patch: None,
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
            name: "borril_vault_recall".into(),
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
                    content: out,
                    raw_byte_len,
                    profile_patch: None,
                }
            }
            Err(e) => ToolExecutionOutcome::Error {
                message: e.to_string(),
            },
        }
    }
}

#[derive(Clone, Debug)]
pub struct OutputHygiene {
    pub max_inline_bytes: usize,
    pub secret_values: Vec<String>,
}

impl Default for OutputHygiene {
    fn default() -> Self {
        Self {
            max_inline_bytes: 24 * 1024,
            secret_values: Vec::new(),
        }
    }
}

impl OutputHygiene {
    pub fn redact_str(&self, input: &str) -> String {
        if self.secret_values.is_empty() {
            return input.to_string();
        }
        let mut out = input.to_string();
        for secret in &self.secret_values {
            if !secret.is_empty() {
                out = out.replace(secret, "[REDACTED]");
            }
        }
        out
    }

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

    pub fn sanitize_error(&self, message: &str, max_bytes: usize) -> String {
        if let Some(fatal_body) = message.strip_prefix(FATAL_TOOL_ERROR_PREFIX) {
            let clean = self.redact_str(fatal_body);
            return format!(
                "{FATAL_TOOL_ERROR_PREFIX}{}",
                truncate_head_tail_utf8(&clean, max_bytes)
            );
        }
        let clean = self.redact_str(message);
        truncate_head_tail_utf8(&clean, max_bytes)
    }

    pub async fn sanitize_and_maybe_spill(
        &self,
        store: &dyn BorrilStore,
        ctx: &ActorContext,
        call_id: &str,
        value: Value,
        now_ms: u64,
    ) -> (Value, usize) {
        let redacted_val = self.redact_value(value);
        let raw_serialized = serde_json::to_string(&redacted_val).unwrap_or_default();
        let redacted_str = self.redact_str(&raw_serialized);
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
            .store_artifact(&ArtifactRecord {
                artifact_id: artifact_id.clone(),
                instance_id: ctx.instance_id.canonical(),
                turn_id: ctx.turn_id.clone(),
                bookmark_key: None,
                content_type: "application/json".into(),
                byte_len,
                sha256,
                content: redacted_str.clone(),
                created_at_ms: now_ms,
            })
            .await;

        let preview = match spill_res {
            Ok(()) => json!({
                "spilled_to_artifact": artifact_id,
                "call_id": call_id,
                "original_bytes": byte_len,
                "read_hint": format!("borril_read_artifact(artifact_id=\"{artifact_id}\", byte_offset=0)"),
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

pub const DEFAULT_TOOL_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_HOOK_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEFAULT_MAX_TOOL_ERROR_BYTES: usize = 16 * 1024;

#[derive(Clone)]
pub struct ToolBatchOptions {
    pub tool_timeout: Duration,
    pub hook_timeout: Duration,
    pub max_error_bytes: usize,
    pub tool_specs: HashMap<String, ToolSpec>,
    pub approval_policies: HashMap<String, ApprovalPolicy>,
    pub session_approved_tools: HashSet<String>,
    pub event_bus: Option<EventBus>,
    pub step_index: u32,
}

impl Default for ToolBatchOptions {
    fn default() -> Self {
        Self {
            tool_timeout: DEFAULT_TOOL_TIMEOUT,
            hook_timeout: DEFAULT_HOOK_TIMEOUT,
            max_error_bytes: DEFAULT_MAX_TOOL_ERROR_BYTES,
            tool_specs: HashMap::new(),
            approval_policies: HashMap::new(),
            session_approved_tools: HashSet::new(),
            event_bus: None,
            step_index: 0,
        }
    }
}

type ResourceKeyLockMap = Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>;

pub async fn execute_tool_batch(
    registry: &ScopedToolRegistry,
    store: Arc<dyn BorrilStore>,
    hygiene: Arc<OutputHygiene>,
    ctx: ActorContext,
    calls: Vec<ExecutableToolCall>,
    now_ms: u64,
) -> Vec<(String, ToolExecutionOutcome)> {
    execute_tool_batch_with_hooks(registry, store, hygiene, None, None, ctx, calls, now_ms).await
}

#[allow(clippy::too_many_arguments)]
pub async fn execute_tool_batch_with_hooks(
    registry: &ScopedToolRegistry,
    store: Arc<dyn BorrilStore>,
    hygiene: Arc<OutputHygiene>,
    hooks: Option<Arc<dyn HookHandler>>,
    telemetry: Option<TelemetryExporter>,
    ctx: ActorContext,
    calls: Vec<ExecutableToolCall>,
    now_ms: u64,
) -> Vec<(String, ToolExecutionOutcome)> {
    execute_tool_batch_with_options(
        registry,
        store,
        hygiene,
        hooks,
        telemetry,
        ctx,
        calls,
        now_ms,
        ToolBatchOptions::default(),
    )
    .await
}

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
                registry.get(&call.tool_name).cloned(),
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
        let handler = registry.get(&call.tool_name).cloned();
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

#[allow(clippy::too_many_arguments)]
async fn run_single_tool_call(
    handler: Option<Arc<dyn ToolHandler>>,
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

    let Some(handler) = handler else {
        let message = format!(
            "tool '{}' is not permitted in this Instance's ScopedToolRegistry",
            call.tool_name
        );
        finish_tool_telemetry(
            &store,
            telemetry.as_ref(),
            opts.event_bus.as_ref(),
            &hygiene,
            &call_ctx,
            &call.tool_name,
            &call.call_id,
            &item_id,
            &redacted_initial_args,
            opts.step_index,
            start_ns,
            started,
            now_ms,
            &ToolExecutionOutcome::Error {
                message: message.clone(),
            },
        )
        .await;
        return (call.call_id, ToolExecutionOutcome::Error { message });
    };

    let schema_err = if let Some(spec) = opts.tool_specs.get(&call.tool_name) {
        validate_json_schema(&spec.params_schema, &call.args)
            .err()
            .map(|errs| format_validation_error(&call.tool_name, &errs))
    } else if call.args.get("_truncated_raw").is_some() {
        Some(format_validation_error(
            &call.tool_name,
            &["malformed or truncated JSON arguments; please re-send valid JSON".into()],
        ))
    } else {
        None
    };

    if let Some(message) = schema_err {
        let outcome = ToolExecutionOutcome::Error {
            message: hygiene.sanitize_error(&message, opts.max_error_bytes),
        };
        finish_tool_telemetry(
            &store,
            telemetry.as_ref(),
            opts.event_bus.as_ref(),
            &hygiene,
            &call_ctx,
            &call.tool_name,
            &call.call_id,
            &item_id,
            &redacted_initial_args,
            opts.step_index,
            start_ns,
            started,
            now_ms,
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

    let policy = opts
        .approval_policies
        .get(&call.tool_name)
        .copied()
        .unwrap_or(ApprovalPolicy::Never);
    let session_approved = opts.session_approved_tools.contains(&call.tool_name);
    let needs_approval = !call.approved
        && !session_approved
        && match policy {
            ApprovalPolicy::Never => false,
            ApprovalPolicy::OnRequest => call.concurrency.is_mutating(),
            ApprovalPolicy::Always => true,
        };
    if needs_approval {
        let interaction = PendingInteraction {
            interaction_id: format!("approve_{}", call.call_id),
            kind: "tool_approval".into(),
            prompt: format!("Approve tool '{}'?", call.tool_name),
            payload: json!({
                "tool_name": call.tool_name,
                "call_id": call.call_id,
                "args": redacted_initial_args,
            }),
            on_steer: OnSteerPolicy::Keep,
        };
        let outcome = ToolExecutionOutcome::Suspend { interaction };
        return (call.call_id, outcome);
    }

    let mut effective_args = call.args.clone();
    let pre_outcome = if let Some(ref hook) = hooks {
        let input = BeforeToolInput {
            instance_id: call_ctx.instance_id.canonical(),
            turn_id: call_ctx.turn_id.clone(),
            call_id: call.call_id.clone(),
            tool_name: call.tool_name.clone(),
            args: effective_args.clone(),
            approved: call.approved || session_approved,
        };
        match tokio::time::timeout(opts.hook_timeout, hook.before_tool(input)).await {
            Ok(BeforeToolDecision::Allow) => None,
            Ok(BeforeToolDecision::EditArgs { args }) => {
                effective_args = args;
                None
            }
            Ok(BeforeToolDecision::Deny { reason }) => {
                Some(ToolExecutionOutcome::Error { message: reason })
            }
            Ok(BeforeToolDecision::Suspend { interaction }) => {
                Some(ToolExecutionOutcome::Suspend { interaction })
            }
            Err(_) => {
                tracing::warn!(
                    tool = %call.tool_name,
                    call_id = %call.call_id,
                    "before_tool hook timed out"
                );
                Some(ToolExecutionOutcome::Error {
                    message: format!(
                        "before_tool hook timed out after {}ms",
                        opts.hook_timeout.as_millis()
                    ),
                })
            }
        }
    } else {
        None
    };

    let outcome = match pre_outcome {
        Some(intercepted) => intercepted,
        None => {
            let raw = run_cancellable_tool_with_timeout(
                handler,
                &call_ctx,
                effective_args.clone(),
                call.approved || session_approved,
                &call.tool_name,
                opts.tool_timeout,
            )
            .await;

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
                    Ok(patched) => patched,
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
            ..
        } => {
            let (clean_val, byte_len) = hygiene
                .sanitize_and_maybe_spill(store.as_ref(), &call_ctx, &call.call_id, content, now_ms)
                .await;
            ToolExecutionOutcome::Ok {
                content: clean_val,
                raw_byte_len: byte_len,
                profile_patch,
            }
        }
        ToolExecutionOutcome::Error { message } => ToolExecutionOutcome::Error {
            message: hygiene.sanitize_error(&message, opts.max_error_bytes),
        },
        suspend @ ToolExecutionOutcome::Suspend { .. } => suspend,
    };

    let redacted_effective_args = hygiene.redact_value(effective_args);
    finish_tool_telemetry(
        &store,
        telemetry.as_ref(),
        opts.event_bus.as_ref(),
        &hygiene,
        &call_ctx,
        &call.tool_name,
        &call.call_id,
        &item_id,
        &redacted_effective_args,
        opts.step_index,
        start_ns,
        started,
        now_ms,
        &sanitized,
    )
    .await;

    (call.call_id, sanitized)
}

#[allow(clippy::too_many_arguments)]
async fn finish_tool_telemetry(
    store: &Arc<dyn BorrilStore>,
    telemetry: Option<&TelemetryExporter>,
    event_bus: Option<&EventBus>,
    hygiene: &OutputHygiene,
    ctx: &ActorContext,
    tool_name: &str,
    call_id: &str,
    item_id: &str,
    redacted_args: &Value,
    step_index: u32,
    start_ns: u64,
    started: Instant,
    now_ms: u64,
    outcome: &ToolExecutionOutcome,
) {
    let duration_ms = started.elapsed().as_millis() as u64;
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

    let _ = (store, hygiene, redacted_args, step_index, now_ms);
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
        trace_id: trace_id_from_seed(&ctx.root_turn_id),
        span_id: new_span_id(),
        parent_span_id: None,
        name: format!("execute_tool {tool_name}"),
        operation_name: "execute_tool".into(),
        provider_name: None,
        request_model: None,
        finish_reasons: Vec::new(),
        input_tokens: None,
        output_tokens: None,
        cache_read_tokens: None,
        cache_write_tokens: None,
        tool_name: Some(tool_name.to_string()),
        tool_call_id: Some(call_id.to_string()),
        conversation_id: Some(ctx.instance_id.canonical()),
        turn_id: Some(ctx.turn_id.clone()),
        cost_usd: None,
        is_error,
        error_message,
        start_time_unix_nano: start_ns,
        end_time_unix_nano: now_unix_nano(),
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
                    message: "Cancelled during execution".into(),
                },
            }
        }
        () = &mut timer => {
            call_cancel.cancel();
            match tokio::time::timeout(TOOL_CANCEL_GRACE, &mut fut).await {
                Ok(res) => res,
                Err(_) => ToolExecutionOutcome::Error {
                    message: format!(
                        "tool '{tool_name}' timed out after {}ms",
                        tool_timeout.as_millis()
                    ),
                },
            }
        }
    }
}
