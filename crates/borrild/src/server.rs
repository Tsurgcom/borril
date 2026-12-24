use crate::agent_wire::{AgentDelivery, format_agent_event};
use crate::bridge::{
    EphemeralSendStatus, HookErrorPolicy, OwnerHookRegistration, OwnerRef, PeerConnection,
    PeerRpcHub, RemoteHostGate, RemoteHostHooks, RemoteHostTool, SequencedFrame, VALID_HOOK_NAMES,
};
pub use crate::methods::PeerRole;
use crate::methods::{Method, Notification};
use crate::pool::PoolItem;
use crate::wire::{
    ALREADY_ANSWERED_CODE, DEFAULT_FRAME_BODY_TIMEOUT, IDEMPOTENCY_CONFLICT_CODE,
    INTERACTION_NOT_PENDING_CODE, MAX_FRAME_BYTES, MIN_PROTOCOL_VERSION, OUT_OF_SCOPE_CODE,
    PROTOCOL_VERSION, ROLE_FORBIDDEN_CODE, RpcError, WireError, WireFrame,
    negotiate_protocol_version, parse_instance_id, parse_params, read_message_with_timeout,
    version_at_least, write_frame, write_message,
};
use borril_kernel::{
    ActiveHours, Answerer, BudgetPolicy, CancelScope, ConcurrencyClass, ContentPart,
    CoreProfileSchema, DenialSource, DialogAnswer, HostEvent, InstanceId, Limit, ModelPolicy,
    ModelRef, PermissionRule, PortSpec, ProactiveSettings, ReasoningEffort, Recovery,
    ResumeDecision, RuleScope, SkillSummary, StreamMode, TemplateSpec, TimeSettings, ToolSpec,
    TrustLevel, TurnOutcome,
};
use borril_providers::{
    AnthropicConfig, AnthropicMessagesProvider, ModelCatalog, ModelPricing, ModelProvider,
    OpenAiCompatConfig, OpenAiCompatProvider, OpenAiResponsesConfig, OpenAiResponsesProvider,
    ScriptedProvider, ScriptedTurn,
};
pub use borril_providers::{DEFAULT_ALLOWED_API_KEY_BASE_URLS, DEFAULT_ALLOWED_API_KEY_ENVS};
use borril_runtime::event_channel;
use borril_runtime::events::host_event_turn_id;
use borril_runtime::skills::{
    Resources, SkillResources, add_resource_hint, skill_resources_from_text,
};
use borril_runtime::{
    AgentEvent, BorrilRuntime, Command, CommandKind, CommandOutcome, CommandSet, CommandSource,
    Confirmation, EventSubscription, InstanceListQuery, KeyScope, MetricsQuery, NewSchedule,
    NotReady, Origin, ParsedInput, Permission, PermissionMode, Plugin, PluginRegistrar,
    ProactiveEvent, ProactiveEventRecord, ProactiveOutcome, PromptSettings, ReceiptError,
    RuntimeError, SequencedAgentEvent, SequencedHostEvent, StoreError, TextDeltaEvent, ToolHandler,
    TraceQuery, VaultEntry, canonical_timezone, is_proactive_turn, is_scheduled_turn,
    scheduling_tool_specs, subagent_tool_specs,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Mutex, Notify, RwLock, Semaphore, mpsc};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

pub const MAX_LIST_LIMIT: usize = 1000;

pub const MAX_ARTIFACT_CHUNK_BYTES: usize = 4 * 1024 * 1024;

pub const DEFAULT_MAX_CONNECTIONS: usize = 128;

pub const DEFAULT_MAX_INFLIGHT_REQUESTS: usize = 64;

const OVERLOAD_VERSION: &str = "0.16";
const OVERLOAD_RETRY_AFTER_MS: u64 = 100;
const LEASED_RETRY_MS: u64 = 1_000;

const OUTBOX_CATCH_UP_INTERVAL: Duration = Duration::from_millis(250);
const OUTBOX_PAGE_SIZE: usize = 500;

#[derive(Clone, Debug)]
pub struct EnvPolicy {
    pub allowed_api_key_envs: HashSet<String>,
    pub allowed_api_key_base_urls: Vec<String>,
}

impl Default for EnvPolicy {
    fn default() -> Self {
        Self {
            allowed_api_key_envs: DEFAULT_ALLOWED_API_KEY_ENVS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            allowed_api_key_base_urls: DEFAULT_ALLOWED_API_KEY_BASE_URLS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
        }
    }
}

impl EnvPolicy {
    pub fn from_env() -> Self {
        let mut policy = Self::default();
        if let Ok(extra_envs) = std::env::var("BORRIL_ALLOWED_API_KEY_ENVS") {
            for item in extra_envs
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                policy.allowed_api_key_envs.insert(item.to_string());
            }
        }
        if let Ok(extra_urls) = std::env::var("BORRIL_ALLOWED_API_KEY_BASE_URLS") {
            for item in extra_urls
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                policy.allowed_api_key_base_urls.push(item.to_string());
            }
        }
        policy
    }

    pub fn is_env_allowed(&self, env_name: &str) -> bool {
        self.allowed_api_key_envs.contains(env_name)
    }

    pub fn is_base_url_allowed(&self, url: &str) -> bool {
        let Some(candidate_origin) = extract_url_origin(url) else {
            return false;
        };
        self.allowed_api_key_base_urls.iter().any(|allowed| {
            extract_url_origin(allowed).is_some_and(|allowed_origin| {
                allowed_origin.eq_ignore_ascii_case(&candidate_origin)
            })
        })
    }
}

fn extract_url_origin(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let (scheme, rest) = trimmed.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("http") {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    Some(format!("{}://{}", scheme.to_ascii_lowercase(), authority))
}

#[derive(Clone, Debug)]
pub struct DaemonConfig {
    pub max_connections: usize,
    pub max_inflight_requests_per_conn: usize,
    pub frame_body_timeout: Duration,
    pub allowed_uids: Vec<u32>,
    pub env_policy: EnvPolicy,
    /// WebAssembly plugin files to load when the daemon starts.
    pub wasm_plugins: Vec<std::path::PathBuf>,
    /// Limits for WebAssembly plugins that a load request doesn't override.
    pub wasm_limits: borril_plugins::WasmLimits,
    /// Directory of the built-in sandbox's workspaces, which `sandbox.workspace` reports.
    /// `None` when the daemon offers no sandbox.
    pub sandbox_root: Option<std::path::PathBuf>,
    /// The attach socket to serve beside the host's connection, so other processes can join
    /// the agents of the database this daemon holds. `None` serves none.
    pub attach_socket: Option<std::path::PathBuf>,
    /// Counts the processes joined through the attach socket.
    pub attached_clients: crate::attach::AttachedClients,
    /// Where provider API keys come from, for the catalog's providers and for a host that
    /// registers a provider by naming its key's variable.
    pub credentials: crate::ProviderCredentials,
    /// The TCP listener to serve beside the Unix socket, with its TLS and auth token.
    /// `None` listens on no TCP port.
    pub tcp: Option<Arc<crate::tcp::TcpEndpoint>>,
    /// How often the tokens of open client connections are checked against the store, to
    /// notice one that another daemon revoked.
    pub client_recheck_interval: Duration,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            max_connections: DEFAULT_MAX_CONNECTIONS,
            max_inflight_requests_per_conn: DEFAULT_MAX_INFLIGHT_REQUESTS,
            frame_body_timeout: DEFAULT_FRAME_BODY_TIMEOUT,
            allowed_uids: Vec::new(),
            env_policy: EnvPolicy::from_env(),
            wasm_plugins: Vec::new(),
            wasm_limits: borril_plugins::WasmLimits::default(),
            sandbox_root: None,
            attach_socket: None,
            attached_clients: crate::attach::AttachedClients::default(),
            credentials: crate::ProviderCredentials::default(),
            tcp: None,
            client_recheck_interval: crate::client_auth::DEFAULT_CLIENT_RECHECK_INTERVAL,
        }
    }
}

#[derive(Debug)]
struct RegisteredSkill {
    id: String,
    version: String,
    summary: String,
    body_md: String,
    sha256: String,
    digest: String,
    resources: Resources,
}

impl RegisteredSkill {
    fn summary(&self) -> SkillSummary {
        let mut summary = SkillSummary {
            id: self.id.clone(),
            summary: self.summary.clone(),
            body_md: Some(self.body_md.clone()),
        };
        if !self.resources.is_empty() {
            add_resource_hint(&mut summary);
        }
        summary
    }
}

fn skill_digest(
    version: &str,
    summary: &str,
    body_md: &str,
    sha256: &str,
    resources: &Resources,
) -> String {
    let resources: std::collections::BTreeMap<&String, &str> =
        resources.iter().map(|(k, v)| (k, v.as_ref())).collect();
    let canonical = json!({
        "version": version,
        "summary": summary,
        "body_sha256": sha256,
        "body_len": body_md.len(),
        "resources": resources,
    });
    format!("{:x}", Sha256::digest(canonical.to_string().as_bytes()))
}

struct ResolvedSkills {
    pinned: Vec<SkillSummary>,
    available: Vec<SkillSummary>,
    resources: SkillResources,
}

#[derive(Clone, Copy)]
struct HostToolSettings {
    timeout_ms: u64,
    max_wall_ms: u64,
    permission: Permission,
    recovery: Recovery,
}

#[derive(Clone)]
struct HostPluginRecord {
    fingerprint: Value,
    tools: Vec<String>,
}

struct HostPlugin {
    name: String,
    description: String,
    tools: Vec<(ToolSpec, Arc<dyn ToolHandler>, HostToolSettings)>,
    skills: Vec<SkillSummary>,
    pinned_skills: Vec<SkillSummary>,
    resources: SkillResources,
    instructions: String,
}

impl Plugin for HostPlugin {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn register(&self, plugin: &mut PluginRegistrar) {
        for (spec, handler, settings) in &self.tools {
            plugin.raw_tool_with_settings(
                spec.clone(),
                handler.clone(),
                settings.permission,
                settings.recovery,
            );
        }
        for skill in &self.skills {
            plugin.skill(skill.clone());
        }
        for skill in &self.pinned_skills {
            plugin.pinned_skill(skill.clone());
        }
        for (id, files) in &self.resources {
            plugin.skill_resources(id, files.iter().map(|(k, v)| (k.clone(), v.to_string())));
        }
        plugin.instructions(self.instructions.clone());
    }
}

#[derive(Clone)]
struct RegisteredMount {
    client: borril_runtime::McpClient,
}

#[derive(Clone, Debug)]
struct RegisteredProviderMeta {
    kind: String,
    base_url: Option<String>,
    has_api_key: bool,
}

#[derive(Clone, Debug)]
pub enum FanoutEvent {
    Delta {
        instance_id: String,
        turn_id: String,
        stream_gen: u64,
        is_reasoning: bool,
        delta: String,
        stream_seq: u64,
        event_seq: u64,
    },
    Host {
        instance_id: String,
        turn_id: String,
        event: HostEvent,
        stream_seq: u64,
        event_seq: u64,
    },
    Agent {
        instance_id: String,
        turn_id: String,
        event: AgentEvent,
        stream_seq: u64,
        event_seq: u64,
    },
    Gap {
        instance_id: String,
        turn_id: Option<String>,
        kind: &'static str,
        skipped: u64,
        event_seq: u64,
    },
    Rich {
        instance_id: String,
        event: AgentEvent,
        stream_seq: u64,
    },
    StreamLost {
        instance_id: String,
        turn_id: Option<String>,
        resume_from_seq: u64,
    },
}

/// The live events of each instance someone is following, fed by one pump per instance.
pub struct InstanceStreamHub {
    channels: RwLock<HashMap<String, event_channel::Sender<FanoutEvent>>>,
}

impl Default for InstanceStreamHub {
    fn default() -> Self {
        Self::new()
    }
}

impl InstanceStreamHub {
    pub fn new() -> Self {
        Self {
            channels: RwLock::new(HashMap::new()),
        }
    }

    /// The channel of an instance someone follows, to inject events into in tests.
    #[doc(hidden)]
    pub async fn sender(&self, instance_id: &str) -> Option<event_channel::Sender<FanoutEvent>> {
        self.channels.read().await.get(instance_id).cloned()
    }

    async fn retire(&self, instance_id: &str, tx: &event_channel::Sender<FanoutEvent>) -> bool {
        if tx.receiver_count() > 0 {
            return false;
        }
        let mut map = self.channels.write().await;
        if tx.receiver_count() > 0 {
            return false;
        }
        if map.get(instance_id).is_some_and(|t| t.same_channel(tx)) {
            map.remove(instance_id);
        }
        true
    }
}

pub struct DaemonState {
    pub runtime: BorrilRuntime,
    pub hub: Arc<PeerRpcHub>,
    pub stream_hub: Arc<InstanceStreamHub>,
    pub config: DaemonConfig,
    pub reaped_orphans: Vec<String>,
    pub started_at: Instant,
    pub tasks: TaskTracker,
    pub daemon_shutdown: CancellationToken,
    providers_meta: RwLock<HashMap<String, RegisteredProviderMeta>>,
    skills: RwLock<HashMap<String, Arc<RegisteredSkill>>>,
    tool_specs: RwLock<HashMap<String, (ToolSpec, HostToolSettings)>>,
    host_tool_handlers: RwLock<HashMap<String, Arc<dyn ToolHandler>>>,
    host_plugins: RwLock<HashMap<String, HostPluginRecord>>,
    pub(crate) wasm_plugins: crate::wasm::WasmPluginRegistry,
    mounts: RwLock<HashMap<String, RegisteredMount>>,
    subscriptions: RwLock<HashMap<String, (u64, CancellationToken)>>,
    pub(crate) open_clients: Arc<crate::client_auth::OpenClients>,
    registry_writes: Mutex<()>,
    proactive_deliveries: StdMutex<HashMap<String, Arc<TemplateDelivery>>>,
    proactive_wake: Notify,
    #[doc(hidden)]
    pub registry_write_pause: crate::bridge::TestPause,
}

impl DaemonState {
    /// Closes the connections of every registered MCP mount.
    pub async fn close_mounts(&self) {
        for mount in self.mounts.write().await.drain().map(|(_, m)| m) {
            mount.client.close();
        }
    }

    pub fn new(runtime: BorrilRuntime, reaped_orphans: Vec<String>) -> Self {
        Self::with_config(runtime, reaped_orphans, DaemonConfig::default())
    }

    pub fn with_config(
        runtime: BorrilRuntime,
        reaped_orphans: Vec<String>,
        config: DaemonConfig,
    ) -> Self {
        Self {
            runtime,
            hub: Arc::new(PeerRpcHub::new()),
            stream_hub: Arc::new(InstanceStreamHub::new()),
            config,
            reaped_orphans,
            started_at: Instant::now(),
            tasks: TaskTracker::new(),
            daemon_shutdown: CancellationToken::new(),
            providers_meta: RwLock::new(HashMap::new()),
            skills: RwLock::new(HashMap::new()),
            tool_specs: RwLock::new(HashMap::new()),
            host_tool_handlers: RwLock::new(HashMap::new()),
            host_plugins: RwLock::new(HashMap::new()),
            wasm_plugins: Default::default(),
            mounts: RwLock::new(HashMap::new()),
            subscriptions: RwLock::new(HashMap::new()),
            open_clients: Default::default(),
            registry_writes: Mutex::new(()),
            proactive_deliveries: StdMutex::new(HashMap::new()),
            proactive_wake: Notify::new(),
            registry_write_pause: Default::default(),
        }
    }

    /// Follows an instance's live events, starting its pump when nobody followed it yet.
    pub(crate) async fn follow(
        self: &Arc<Self>,
        instance_id: &InstanceId,
    ) -> event_channel::Receiver<FanoutEvent> {
        let key = instance_id.canonical();
        if let Some(tx) = self.stream_hub.channels.read().await.get(&key) {
            return tx.subscribe();
        }
        let mut map = self.stream_hub.channels.write().await;
        if let Some(tx) = map.get(&key) {
            return tx.subscribe();
        }
        let (tx, rx) = event_channel::channel(512);
        map.insert(key.clone(), tx.clone());
        drop(map);
        let events = self.runtime.subscribe_instance(instance_id);
        let initial_durable_seq = self
            .runtime
            .inspect(instance_id)
            .await
            .ok()
            .flatten()
            .map(|i| i.latest_event_seq)
            .unwrap_or(0);
        spawn_instance_pump(self.clone(), key, tx, initial_durable_seq, events);
        rx
    }

    async fn follow_with_durable_seq(
        self: &Arc<Self>,
        instance_id: &InstanceId,
    ) -> (event_channel::Receiver<FanoutEvent>, u64) {
        let initial_durable_seq = self
            .runtime
            .inspect(instance_id)
            .await
            .ok()
            .flatten()
            .map(|i| i.latest_event_seq)
            .unwrap_or(0);
        let fanout_rx = self.follow(instance_id).await;
        (fanout_rx, initial_durable_seq)
    }

    async fn follow_and_inspect(
        self: &Arc<Self>,
        instance_id: &InstanceId,
    ) -> (event_channel::Receiver<FanoutEvent>, InstanceInspectSummary) {
        let fanout_rx = self.follow(instance_id).await;
        let info = self.runtime.inspect(instance_id).await.ok().flatten();
        let summary = InstanceInspectSummary {
            latest_seq: info.as_ref().map(|i| i.latest_event_seq).unwrap_or(0),
            active_turn_id: info
                .as_ref()
                .and_then(|i| i.active_turn.as_ref().map(|t| t.turn_id.clone())),
            active_turn: info.as_ref().and_then(|i| i.active_turn.clone()),
            suspended_interaction: info.and_then(|i| i.suspended_interaction),
        };
        (fanout_rx, summary)
    }

    async fn register_subscription(
        &self,
        conn_id: u64,
        prefix: &str,
        cancel: CancellationToken,
    ) -> String {
        let subscription_id = format!("{prefix}_{}", Uuid::new_v4().simple());
        self.subscriptions
            .write()
            .await
            .insert(subscription_id.clone(), (conn_id, cancel));
        subscription_id
    }

    pub async fn install_hook_router(&self) {
        self.runtime
            .register_hooks(Arc::new(RemoteHostHooks::new(self.hub.clone())))
            .await;
    }

    async fn owner_for_conn(&self, conn_id: u64) -> OwnerRef {
        let host_id = self
            .hub
            .host_id_for_conn(conn_id)
            .await
            .unwrap_or_else(|| format!("conn_{conn_id}"));
        OwnerRef { conn_id, host_id }
    }

    async fn find_terminal_event_for_turn(
        &self,
        id: &InstanceId,
        turn_id: &str,
    ) -> Option<(u64, HostEvent)> {
        let latest_seq = self
            .runtime
            .inspect(id)
            .await
            .ok()
            .flatten()
            .map(|info| info.latest_event_seq)
            .unwrap_or(0);

        let tail_start = latest_seq.saturating_sub(OUTBOX_PAGE_SIZE as u64);
        if let Some(found) = self.last_terminal_event(id, turn_id, tail_start).await {
            return Some(found);
        }
        if tail_start == 0 {
            return None;
        }
        self.last_terminal_event(id, turn_id, 0).await
    }

    async fn last_terminal_event(
        &self,
        id: &InstanceId,
        turn_id: &str,
        after_seq: u64,
    ) -> Option<(u64, HostEvent)> {
        let mut cursor = after_seq;
        let mut found = None;
        loop {
            let page = self
                .runtime
                .events_since(id, cursor, OUTBOX_PAGE_SIZE)
                .await
                .ok()?;
            let full = page.len() == OUTBOX_PAGE_SIZE;
            for rec in page {
                cursor = rec.event_seq;
                if rec.turn_id != turn_id {
                    continue;
                }
                match rec.event {
                    HostEvent::TurnFinished { .. } => return Some((rec.event_seq, rec.event)),
                    HostEvent::TurnSuspended { .. } => found = Some((rec.event_seq, rec.event)),
                    HostEvent::InteractionAnswered { .. } => found = None,
                    _ => {}
                }
            }
            if !full {
                return found;
            }
        }
    }

    async fn turn_went_on(&self, id: &InstanceId, turn_id: &str, suspended_seq: u64) -> bool {
        let mut cursor = suspended_seq;
        while let Ok(page) = self
            .runtime
            .events_since(id, cursor, OUTBOX_PAGE_SIZE)
            .await
        {
            if page.iter().any(|rec| {
                rec.turn_id == turn_id
                    && (is_terminal_host_event(&rec.event)
                        || matches!(rec.event, HostEvent::InteractionAnswered { .. }))
            }) {
                return true;
            }
            match page.last() {
                Some(last) if page.len() == OUTBOX_PAGE_SIZE => cursor = last.event_seq,
                _ => break,
            }
        }
        false
    }

    async fn remove_subscriptions_for_conn(&self, conn_id: u64) {
        let mut map = self.subscriptions.write().await;
        let to_remove: Vec<String> = map
            .iter()
            .filter(|(_, (cid, _))| *cid == conn_id)
            .map(|(k, _)| k.clone())
            .collect();
        for key in to_remove {
            if let Some((_, tok)) = map.remove(&key) {
                tok.cancel();
            }
        }
    }
}

struct InstanceInspectSummary {
    latest_seq: u64,
    active_turn_id: Option<String>,
    active_turn: Option<borril_runtime::LiveTurnStatus>,
    suspended_interaction: Option<borril_kernel::PendingInteraction>,
}

struct ConnSession {
    conn_id: u64,
    hello_done: AtomicBool,
    role: std::sync::atomic::AtomicU8,
    ceiling: PeerRole,
    label: StdMutex<Option<String>>,
    ordered_requests: AtomicBool,
    protocol_version: Arc<StdMutex<String>>,
    scope: StdMutex<Option<KeyScope>>,
}

impl ConnSession {
    fn new(conn_id: u64, ceiling: PeerRole) -> Self {
        Self {
            conn_id,
            hello_done: AtomicBool::new(false),
            role: std::sync::atomic::AtomicU8::new(PeerRole::Observer as u8),
            ceiling,
            label: StdMutex::new(None),
            ordered_requests: AtomicBool::new(false),
            protocol_version: Arc::new(StdMutex::new(MIN_PROTOCOL_VERSION.to_string())),
            scope: StdMutex::new(None),
        }
    }

    fn scope(&self) -> Option<KeyScope> {
        self.scope.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    async fn reaped_orphans(&self, state: &DaemonState) -> Vec<String> {
        if !self.hello_done.load(Ordering::Acquire) {
            return Vec::new();
        }
        let Some(scope) = self.scope() else {
            return state.reaped_orphans.clone();
        };
        let mut admitted = Vec::new();
        for canonical in &state.reaped_orphans {
            if let Ok(id) = parse_instance_id(canonical)
                && let Ok(key) = state.runtime.session_key(&id).await
                && scope.admits(&key)
            {
                admitted.push(canonical.clone());
            }
        }
        admitted
    }

    fn listed_url(&self, url: &str) -> String {
        if self.role() == PeerRole::Host {
            url.to_string()
        } else {
            url_origin(url)
        }
    }

    fn origin(&self, principal: Option<String>) -> Origin {
        Origin {
            by: self.answered_by(),
            principal,
            client: self.role() == PeerRole::Client,
        }
    }

    fn answerer(&self, principal: Option<String>, idempotency_key: Option<String>) -> Answerer {
        Answerer {
            by: self.answered_by(),
            principal,
            idempotency_key,
        }
    }

    fn speaks(&self, floor: &str) -> bool {
        version_at_least(
            &self
                .protocol_version
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
            floor,
        )
    }

    fn role(&self) -> PeerRole {
        PeerRole::from_u8(self.role.load(Ordering::Acquire))
    }

    fn set_role(&self, role: PeerRole) {
        self.role.store(role as u8, Ordering::Release);
    }

    fn answered_by(&self) -> Option<String> {
        let label = self.label.lock().unwrap_or_else(|e| e.into_inner()).clone();
        match (label, self.role()) {
            (Some(label), _) => Some(label),
            (None, PeerRole::Client) => Some(format!("client {}", self.conn_id)),
            (None, _) => None,
        }
    }
}

enum PostReplyForward {
    Watch {
        conn_id: u64,
        watch_id: String,
        instance_id: String,
        fanout_rx: event_channel::Receiver<FanoutEvent>,
        cancel: CancellationToken,
        previous_shapes: bool,
    },
    Live {
        conn_id: u64,
        stream_id: Option<String>,
        instance_id: String,
        template_id: String,
        filter_turn_id: Option<String>,
        subscribe_deltas: bool,
        fanout_rx: event_channel::Receiver<FanoutEvent>,
        initial_durable_seq: u64,
    },
    ReplayTerminal {
        conn_id: u64,
        stream_id: Option<String>,
        instance_id: String,
        template_id: String,
        event_seq: u64,
        event: HostEvent,
    },
    Subscribe {
        conn_id: u64,
        stream_id: Option<String>,
        subscription_id: String,
        instance_id: String,
        template_id: String,
        after_seq: u64,
        filter_turn_id: Option<String>,
        subscribe_deltas: bool,
        until_terminal: bool,
        fanout_rx: event_channel::Receiver<FanoutEvent>,
        sub_cancel: CancellationToken,
        check_cursor: bool,
    },
}

impl PostReplyForward {
    fn live(
        conn_id: u64,
        stream_id: Option<String>,
        id: &InstanceId,
        filter_turn_id: Option<String>,
        subscribe_deltas: bool,
        fanout_rx: event_channel::Receiver<FanoutEvent>,
        initial_durable_seq: u64,
    ) -> Self {
        Self::Live {
            conn_id,
            stream_id,
            instance_id: id.canonical(),
            template_id: id.template_id.clone(),
            filter_turn_id,
            subscribe_deltas,
            fanout_rx,
            initial_durable_seq,
        }
    }
}

fn url_origin(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once(':') else {
        return String::new();
    };
    let rest = rest.trim_start_matches(['/', '\\']);
    let authority = rest.split(['/', '\\', '?', '#']).next().unwrap_or_default();
    let host = authority.rfind('@').map_or(0, |at| at + 1);
    format!("{scheme}://{}", &authority[host..])
}

async fn write_frame_safe<W: AsyncWrite + Unpin>(
    writer: &mut W,
    hub: &PeerRpcHub,
    conn_id: u64,
    frame: WireFrame,
) -> Result<(), ()> {
    let message = frame.into_rpc_message();
    let len = match write_message(writer, &message).await {
        Ok(()) => return Ok(()),
        Err(WireError::FrameTooLarge(len)) => len,
        Err(_) => return Err(()),
    };
    let fallback = match (message.id, message.method) {
        (Some(id), None) => WireFrame::err_response(
            id,
            RpcError::response_too_large(format!(
                "serialized response ({len} bytes) exceeds max frame size ({MAX_FRAME_BYTES} bytes)"
            )),
        ),
        (None, Some(method)) => {
            let params = message.params.unwrap_or_default();
            let mut compact = serde_json::Map::new();
            for key in [
                "instance_id",
                "turn_id",
                "event_seq",
                "stream_seq",
                "durable",
            ] {
                if let Some(v) = params.get(key) {
                    compact.insert(key.into(), v.clone());
                }
            }
            compact.insert("truncated".into(), json!(true));
            compact.insert("original_bytes".into(), json!(len));
            compact.insert(
                "error".into(),
                json!(
                    "notification payload exceeded max frame size; query artifacts or events_since"
                ),
            );
            WireFrame::notification(method, Value::Object(compact))
        }
        (id, _) => {
            tracing::warn!(
                bytes = len,
                "outbound callback request exceeded the max frame size"
            );
            if let Some(id) = id {
                hub.complete_callback(
                    conn_id,
                    &id,
                    Err(RpcError::response_too_large(format!(
                        "callback request ({len} bytes) exceeds max frame size \
                         ({MAX_FRAME_BYTES} bytes)"
                    ))),
                );
            }
            return Ok(());
        }
    };
    write_frame(writer, fallback).await.map_err(|_| ())
}

pub async fn serve_connection<R, W>(
    reader: R,
    writer: W,
    state: Arc<DaemonState>,
    conn_shutdown: CancellationToken,
) where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    serve_connection_as(reader, writer, state, conn_shutdown, PeerRole::Host).await;
}

async fn next_frames(
    reliable: &mut mpsc::Receiver<SequencedFrame>,
    ephemeral: impl Future<Output = Option<SequencedFrame>>,
) -> (Option<SequencedFrame>, Option<SequencedFrame>) {
    tokio::select! {
        biased;
        rel = reliable.recv() => (rel, None),
        eph = ephemeral => match eph {
            Some(eph) => (reliable.try_recv().ok(), Some(eph)),
            None => (reliable.recv().await, None),
        },
    }
}

/// Serves one connection whose `host.hello` may take any role up to `ceiling`.
///
/// The attach socket serves its connections with [`PeerRole::Client`], so a peer there can
/// talk to the agents but never register tools or take over as host.
pub async fn serve_connection_as<R, W>(
    mut reader: R,
    mut writer: W,
    state: Arc<DaemonState>,
    conn_shutdown: CancellationToken,
    ceiling: PeerRole,
) where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let conn_id = state.hub.alloc_conn_id();
    let (reliable_tx, mut reliable_rx) = mpsc::channel::<SequencedFrame>(512);
    let (ephemeral_tx, mut ephemeral_rx) = mpsc::channel::<SequencedFrame>(256);
    let session = Arc::new(ConnSession::new(conn_id, ceiling));

    state
        .hub
        .register_connection(PeerConnection {
            conn_id,
            reliable_tx: reliable_tx.clone(),
            ephemeral_tx: ephemeral_tx.clone(),
            next_stream_seq: Arc::new(AtomicU64::new(1)),
            closed: Arc::new(AtomicBool::new(false)),
            opt_out_notifications: Arc::new(RwLock::new(HashSet::new())),
            protocol_version: session.protocol_version.clone(),
            load: None,
        })
        .await;

    let hub = state.hub.clone();
    let writer_task = tokio::spawn(async move {
        let mut peeked_ephemeral: Option<SequencedFrame> = None;

        loop {
            let next_ephemeral = async {
                if let Some(p) = peeked_ephemeral.take() {
                    Some(p)
                } else {
                    ephemeral_rx.recv().await
                }
            };
            let rel = match next_frames(&mut reliable_rx, next_ephemeral).await {
                (Some(rel), None) => rel,
                (Some(rel), Some(eph)) => {
                    peeked_ephemeral = Some(eph);
                    rel
                }
                (None, Some(eph)) => {
                    if write_frame_safe(&mut writer, &hub, conn_id, eph.frame)
                        .await
                        .is_err()
                    {
                        break;
                    }
                    continue;
                }
                (None, None) => break,
            };

            if rel.seq > 0 {
                if let Some(p) = peeked_ephemeral.take() {
                    if p.seq < rel.seq {
                        if write_frame_safe(&mut writer, &hub, conn_id, p.frame)
                            .await
                            .is_err()
                        {
                            break;
                        }
                    } else {
                        peeked_ephemeral = Some(p);
                    }
                }
                if peeked_ephemeral.is_none() {
                    while let Ok(eph) = ephemeral_rx.try_recv() {
                        if eph.seq < rel.seq {
                            if write_frame_safe(&mut writer, &hub, conn_id, eph.frame)
                                .await
                                .is_err()
                            {
                                break;
                            }
                        } else {
                            peeked_ephemeral = Some(eph);
                            break;
                        }
                    }
                }
            }

            if write_frame_safe(&mut writer, &hub, conn_id, rel.frame)
                .await
                .is_err()
            {
                break;
            }
        }

        while let Ok(rel) = reliable_rx.try_recv() {
            if write_frame_safe(&mut writer, &hub, conn_id, rel.frame)
                .await
                .is_err()
            {
                break;
            }
        }
        let _ = writer.shutdown().await;
    });

    let req_tasks = TaskTracker::new();
    let peer_closed = CancellationToken::new();
    let max_inflight = state.config.max_inflight_requests_per_conn.max(1);
    let req_sem = Arc::new(Semaphore::new(max_inflight));
    let body_timeout = Some(state.config.frame_body_timeout);

    let (ordered_tx, mut ordered_rx) = mpsc::channel::<(
        Value,
        String,
        Value,
        Option<Value>,
        tokio::sync::OwnedSemaphorePermit,
    )>(max_inflight);
    let ordered_worker = {
        let st = state.clone();
        let reply_tx = reliable_tx.clone();
        let fwd_shutdown = conn_shutdown.clone();
        let fwd_peer_closed = peer_closed.clone();
        let sess = session.clone();
        tokio::spawn(async move {
            while let Some((id, method, params, principal, _permit)) = ordered_rx.recv().await {
                let (res, post_fwd) = handle_request(&st, &sess, &method, params, principal).await;
                let frame = match res {
                    Ok(val) => WireFrame::ok_response(id, val),
                    Err(err) => WireFrame::err_response(id, err),
                };
                let _ = reply_tx.send(SequencedFrame { seq: 0, frame }).await;
                if let Some(fwd) = post_fwd {
                    spawn_event_forwarder(
                        st.clone(),
                        fwd,
                        fwd_shutdown.clone(),
                        fwd_peer_closed.clone(),
                    );
                }
            }
        })
    };

    let (request_tx, mut request_rx) =
        mpsc::channel::<(Value, String, Value, Option<Value>)>(max_inflight);
    let dispatcher = {
        let st = state.clone();
        let reply_tx = reliable_tx.clone();
        let shutdown = conn_shutdown.clone();
        let fwd_peer_closed = peer_closed.clone();
        let sess = session.clone();
        let tasks = req_tasks.clone();
        let sem = req_sem.clone();
        tokio::spawn(async move {
            while let Some((id, method, params, principal)) = request_rx.recv().await {
                if method == crate::methods::method_spec_by_id(Method::HostHello).name {
                    let (res, _) = handle_request(&st, &sess, &method, params, principal).await;
                    let frame = match res {
                        Ok(val) => WireFrame::ok_response(id, val),
                        Err(err) => WireFrame::err_response(id, err),
                    };
                    let _ = reply_tx.send(SequencedFrame { seq: 0, frame }).await;
                    continue;
                }
                let permit = tokio::select! {
                    biased;
                    () = shutdown.cancelled() => break,
                    p = sem.clone().acquire_owned() => match p {
                        Ok(p) => p,
                        Err(_) => break,
                    }
                };
                if sess.ordered_requests.load(Ordering::Acquire)
                    && !crate::methods::is_unordered_wait(&method)
                    && !dispatch_runs_command(&st, &method, &params).await
                {
                    if ordered_tx
                        .send((id, method, params, principal, permit))
                        .await
                        .is_err()
                    {
                        break;
                    }
                } else {
                    let st = st.clone();
                    let reply_tx = reply_tx.clone();
                    let fwd_shutdown = shutdown.clone();
                    let fwd_peer_closed = fwd_peer_closed.clone();
                    let sess = sess.clone();
                    tasks.spawn(async move {
                        let _permit = permit;
                        let (res, post_fwd) =
                            handle_request(&st, &sess, &method, params, principal).await;
                        let frame = match res {
                            Ok(val) => WireFrame::ok_response(id, val),
                            Err(err) => WireFrame::err_response(id, err),
                        };
                        let _ = reply_tx.send(SequencedFrame { seq: 0, frame }).await;

                        if let Some(fwd) = post_fwd {
                            spawn_event_forwarder(st, fwd, fwd_shutdown, fwd_peer_closed);
                        }
                    });
                }
            }
        })
    };

    loop {
        let frame_res = tokio::select! {
            biased;
            () = conn_shutdown.cancelled() => break,
            res = read_message_with_timeout(&mut reader, body_timeout) => res,
        };
        let (frame_res, principal) = match frame_res {
            Ok(mut msg) => {
                let principal = msg.principal.take();
                (WireFrame::from_rpc_message(msg), principal)
            }
            Err(e) => (Err(e), None),
        };

        match frame_res {
            Ok(WireFrame::Response { id, result }) => {
                state.hub.complete_callback(conn_id, &id, result);
            }
            Ok(WireFrame::Notification { method, params }) => {
                handle_notification(&state, conn_id, &method, params);
            }
            Ok(WireFrame::Request { id, method, params }) => {
                match request_tx.try_send((id, method, params, principal)) {
                    Ok(()) => {}
                    Err(mpsc::error::TrySendError::Full((id, _, _, _))) => {
                        let message = format!(
                            "too many requests waiting on this connection (limit {max_inflight} in flight plus {max_inflight} queued)"
                        );
                        let err = if session.speaks(OVERLOAD_VERSION) {
                            RpcError::overloaded(
                                message,
                                json!({
                                    "retry_after_ms": OVERLOAD_RETRY_AFTER_MS,
                                    "max_inflight": max_inflight,
                                    "max_queued": max_inflight,
                                }),
                            )
                        } else {
                            RpcError::internal(message)
                        };
                        let _ = reliable_tx
                            .send(SequencedFrame {
                                seq: 0,
                                frame: WireFrame::err_response(id, err),
                            })
                            .await;
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => break,
                }
            }
            Err(WireError::Json(e)) => {
                let _ = reliable_tx
                    .send(SequencedFrame {
                        seq: 0,
                        frame: WireFrame::err_response(
                            Value::Null,
                            RpcError::parse_error(format!("invalid JSON frame: {e}")),
                        ),
                    })
                    .await;
            }
            Err(WireError::InvalidEnvelope(msg)) => {
                let _ = reliable_tx
                    .send(SequencedFrame {
                        seq: 0,
                        frame: WireFrame::err_response(Value::Null, RpcError::invalid_request(msg)),
                    })
                    .await;
            }
            Err(WireError::Eof) | Err(_) => break,
        }
    }

    peer_closed.cancel();
    state.remove_subscriptions_for_conn(conn_id).await;

    drop(request_tx);
    let _ = tokio::time::timeout(Duration::from_secs(2), dispatcher).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), ordered_worker).await;

    req_tasks.close();
    let _ = tokio::time::timeout(Duration::from_secs(2), req_tasks.wait()).await;

    state.hub.detach_peer(conn_id).await;
    drop(reliable_tx);
    drop(ephemeral_tx);
    let _ = tokio::time::timeout(Duration::from_secs(2), writer_task).await;
}

async fn dispatch_runs_command(state: &DaemonState, method: &str, params: &Value) -> bool {
    if !crate::methods::dispatch_runs_command(method)
        || params.get("parse_commands").and_then(Value::as_bool) != Some(true)
    {
        return false;
    }
    let Some(text) = dispatch_line_text(params.get("payload").unwrap_or(&Value::Null)) else {
        return false;
    };
    let Some(template_id) = params
        .get("instance_id")
        .and_then(Value::as_str)
        .and_then(|i| parse_instance_id(i).ok())
        .map(|id| id.template_id)
    else {
        return false;
    };
    matches!(
        state.runtime.parse_input(&template_id, &text).await,
        Ok(ParsedInput::Command { .. })
    )
}

fn dispatch_line_text(payload: &Value) -> Option<String> {
    match payload {
        Value::String(s) => Some(s.clone()),
        other => other
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string),
    }
}

fn pool_item(method: Method, params: &Value) -> Option<PoolItem> {
    let named = |field: &str| {
        params
            .get(field)
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    match method {
        Method::RegistryRegisterTool => named("name").map(PoolItem::Tool),
        Method::RegistryRegisterTemplate | Method::TemplateUpsert => {
            named("id").map(PoolItem::Template)
        }
        Method::RegistryRegisterHooks => Some(PoolItem::Hooks),
        _ => None,
    }
}

fn role_allows(session: &ConnSession, method: &str, params: &Value) -> Result<(), RpcError> {
    let role = session.role();
    if crate::methods::allows_role(role, method, params) {
        return Ok(());
    }
    let refused = RpcError::validation(format!(
        "method '{method}' is not permitted on a '{}' connection{}",
        role.as_str(),
        match role {
            PeerRole::Observer => " (read-only)",
            PeerRole::Client =>
                "; only the host that registered the agent can change its tools, templates, \
                 plugins, hooks or configuration",
            PeerRole::Host => "",
        }
    ));
    if session.speaks("0.16") {
        return Err(RpcError::with_code(
            ROLE_FORBIDDEN_CODE,
            refused.message,
            json!({ "method": method, "role": role.as_str() }),
        ));
    }
    Err(refused)
}

async fn scope_allows(
    state: &DaemonState,
    session: &ConnSession,
    spec: &crate::methods::MethodSpec,
    params: &Value,
) -> Result<(), RpcError> {
    use crate::methods::ScopeTarget;
    let Some(scope) = session.scope() else {
        return Ok(());
    };
    let method = spec.name;
    let refuse = |target: Value| {
        RpcError::with_code(
            OUT_OF_SCOPE_CODE,
            format!("method '{method}' names a session outside this connection's scope"),
            target,
        )
    };
    let str_of = |name: &str| params.get(name).and_then(Value::as_str);
    let present = |name: &str| params.get(name).is_some_and(|v| !v.is_null());
    let mut instances: Vec<(&str, String)> = Vec::new();
    let mut keys: Vec<String> = Vec::new();
    match spec.scope {
        ScopeTarget::Neutral | ScopeTarget::Filtered => return Ok(()),
        ScopeTarget::Unscoped => return Err(refuse(json!({ "method": method }))),
        ScopeTarget::Instances(fields) => {
            for &field in fields {
                let Some(canonical) = str_of(field) else {
                    return Err(refuse(json!({ "method": method, "missing": field })));
                };
                instances.push((field, canonical.to_string()));
            }
        }
        ScopeTarget::InstanceIfGiven => {}
        ScopeTarget::TemplateKey => {
            let (Some(template_id), Some(key)) = (str_of("template_id"), str_of("key")) else {
                return Err(refuse(json!({ "method": method })));
            };
            let id = schedule_instance(template_id, key)
                .map_err(|_| refuse(json!({ "method": method, "key": key })))?;
            instances.push(("template_id", id.canonical()));
        }
        ScopeTarget::Key => {
            let Some(key) = str_of("key") else {
                return Err(refuse(json!({ "method": method })));
            };
            keys.push(key.to_string());
        }
        ScopeTarget::ArtifactOwner => {
            let Some(artifact_id) = str_of("artifact_id") else {
                return Err(refuse(json!({ "method": method })));
            };
            match state.runtime.load_artifact(artifact_id).await {
                Ok(Some(art)) => instances.push(("artifact_id", art.instance_id)),
                Ok(None) => {}
                Err(e) => return Err(RpcError::internal(e.to_string())),
            }
        }
    }
    for &field in crate::methods::SESSION_NAMING_PARAMS {
        if present(field) && !instances.iter().any(|(f, _)| *f == field) {
            let Some(canonical) = str_of(field) else {
                return Err(refuse(json!({ "method": method, field: params[field] })));
            };
            instances.push((field, canonical.to_string()));
        }
    }
    let key_named = matches!(spec.scope, ScopeTarget::TemplateKey | ScopeTarget::Key);
    if !key_named && present("key") {
        let Some(key) = str_of("key") else {
            return Err(refuse(json!({ "method": method })));
        };
        keys.push(key.to_string());
    }
    for (field, canonical) in instances {
        let target = json!({ "method": method, field: canonical });
        let Ok(id) = parse_instance_id(&canonical) else {
            return Err(refuse(target));
        };
        let key = state
            .runtime
            .session_key(&id)
            .await
            .map_err(runtime_rpc_error)?;
        if !scope.admits(&key) {
            return Err(refuse(target));
        }
    }
    for key in keys {
        if !scope.admits(&key) {
            return Err(refuse(json!({ "method": method, "key": key })));
        }
    }
    Ok(())
}

fn consistent_session_params(params: &Value) -> Result<(), RpcError> {
    let Some(canonical) = params.get("instance_id").and_then(Value::as_str) else {
        return Ok(());
    };
    let Ok(id) = parse_instance_id(canonical) else {
        return Ok(());
    };
    let disagrees = |name: &str, value: &str| {
        params
            .get(name)
            .and_then(Value::as_str)
            .is_some_and(|given| given != value)
    };
    if disagrees("template_id", &id.template_id) || disagrees("key", &id.key) {
        return Err(RpcError::invalid_params(format!(
            "'instance_id' {canonical} disagrees with the 'template_id' or 'key' also given"
        )));
    }
    Ok(())
}

fn handle_notification(state: &DaemonState, conn_id: u64, method: &str, params: Value) {
    if method == "host.tool_heartbeat"
        && let Some(call_id) = params.get("call_id").and_then(|v| v.as_str())
    {
        let progress_text = params
            .get("progress_text")
            .and_then(Value::as_str)
            .map(str::to_string);
        state
            .hub
            .record_tool_heartbeat(conn_id, call_id, progress_text);
    }
}

async fn handle_request(
    state: &Arc<DaemonState>,
    session: &ConnSession,
    method: &str,
    params: Value,
    principal: Option<Value>,
) -> (Result<Value, RpcError>, Option<PostReplyForward>) {
    if !session.hello_done.load(Ordering::Acquire) && !crate::methods::is_pre_hello_allowed(method)
    {
        return (
            Err(RpcError::unauthorized(format!(
                "must complete 'host.hello' handshake before calling '{method}'"
            ))),
            None,
        );
    }

    let principal = match crate::wire::parse_principal(principal) {
        Ok(principal) => principal,
        Err(refused) => return (Err(refused), None),
    };

    let Some(spec) = crate::methods::method_spec(method) else {
        return (Err(RpcError::method_not_found(method)), None);
    };
    if let Err(refused) = role_allows(session, method, &params) {
        return (Err(refused), None);
    }

    let conn_id = session.conn_id;
    if let Err(refused) = consistent_session_params(&params) {
        return (Err(refused), None);
    }
    if let Err(refused) = scope_allows(state, session, spec, &params).await {
        return (Err(refused), None);
    }
    let pool_item = pool_item(spec.method, &params).filter(|_| state.hub.in_pool(conn_id));
    let _registry_write = if spec.registry_write || pool_item.is_some() {
        Some(state.registry_writes.lock().await)
    } else {
        None
    };
    let pooled = match pool_item {
        Some(item) => match state.hub.check_pool_definition(conn_id, &item, &params) {
            Ok(()) => Some((item, params.clone())),
            Err(refused) => return (Err(refused), None),
        },
        None => None,
    };
    let pooled = |result: Result<Value, RpcError>| {
        if result.is_ok()
            && let Some((item, definition)) = pooled
        {
            state.hub.record_pool_definition(conn_id, item, definition);
        }
        result
    };
    match spec.method {
        Method::HostHello => (handle_hello(state, session, params).await, None),
        Method::DaemonHealth | Method::DaemonStats => {
            (handle_daemon_stats(state, session).await, None)
        }
        Method::RegistryRegisterProvider => (handle_register_provider(state, params).await, None),
        Method::RegistryRegisterPricing => (handle_register_pricing(state, params), None),
        Method::RegistryRegisterSkill => (handle_register_skill(state, params).await, None),
        Method::RegistryRegisterTool => (
            pooled(handle_register_tool(state, session, params).await),
            None,
        ),
        Method::RegistryRegisterMount => (handle_register_mount(state, params).await, None),
        Method::RegistryRegisterPlugin => (handle_register_plugin(state, params).await, None),
        Method::RegistryLoadWasmPlugin => (
            crate::wasm::handle_load_wasm_plugin(state, params).await,
            None,
        ),
        Method::RegistryRegisterTemplate => (
            pooled(handle_register_template(state, conn_id, params).await),
            None,
        ),
        Method::TemplateUpsert => (
            pooled(handle_upsert_template(state, conn_id, params).await),
            None,
        ),
        Method::RegistryRegisterHooks => (
            pooled(handle_register_hooks(state, conn_id, params).await),
            None,
        ),
        Method::RegistryList => (handle_registry_list(state, session, params).await, None),
        Method::InstancePrewarm => (handle_prewarm(state, params).await, None),
        Method::InstanceDispatch => handle_dispatch(state, session, principal, params).await,
        Method::InstanceSteer => (handle_steer(state, session, principal, params).await, None),
        Method::InstanceCancel => (handle_cancel(state, session, params).await, None),
        Method::InstanceResume => handle_resume(state, session, principal, params).await,
        Method::InstanceWatch => handle_watch(state, session, params).await,
        Method::InstanceSubscribe => handle_subscribe(state, session, params).await,
        Method::InstanceUnsubscribe => (handle_unsubscribe(state, conn_id, params).await, None),
        Method::InstanceFork => (handle_fork(state, params).await, None),
        Method::InstanceEventsSince => (handle_events_since(state, session, params).await, None),
        Method::InstanceInspect => (handle_inspect(state, params).await, None),
        Method::InstanceList => (handle_instance_list(state, session, params).await, None),
        Method::InstanceHistory => (handle_instance_history(state, session, params).await, None),
        Method::TraceQuery => (handle_trace_query(state, params).await, None),
        Method::MetricsSummary => (handle_metrics_summary(state, params).await, None),
        Method::ArtifactGet => (handle_artifact_get(state, params).await, None),
        Method::ArtifactList => (handle_artifact_list(state, params).await, None),
        Method::BusSend => (handle_bus_send(state, params).await, None),
        Method::VaultInsert => (handle_vault_insert(state, params).await, None),
        Method::VaultRecall => (handle_vault_recall(state, params).await, None),
        Method::VaultRecordCitation => (handle_vault_record_citation(state, params).await, None),
        Method::ScheduleCreate => (handle_schedule_create(state, params).await, None),
        Method::ScheduleList => (handle_schedule_list(state, params).await, None),
        Method::ScheduleCancel => (handle_schedule_cancel(state, params).await, None),
        Method::InstanceSetTimezone => (handle_set_timezone(state, params).await, None),
        Method::InstanceSetPermissionMode => {
            (handle_set_permission_mode(state, params).await, None)
        }
        Method::InstancePermissionMode => (handle_permission_mode(state, params).await, None),
        Method::InstanceAddPermissionRule => {
            (handle_add_permission_rule(state, params).await, None)
        }
        Method::InstanceRemovePermissionRule => {
            (handle_remove_permission_rule(state, params).await, None)
        }
        Method::InstancePermissionRules => (handle_permission_rules(state, params).await, None),
        Method::InstanceSuggestRule => (handle_suggest_rule(state, params).await, None),
        Method::InstanceModel => (handle_model_status(state, params).await, None),
        Method::InstanceSwitchModel => (handle_switch_model(state, params).await, None),
        Method::InstanceSetReasoningEffort => {
            (handle_set_reasoning_effort(state, params).await, None)
        }
        Method::InstanceResetModel => (handle_reset_model(state, params).await, None),
        Method::TemplateSetPermissionMode => (
            handle_set_template_permission_mode(state, params).await,
            None,
        ),
        Method::TemplatePermissionMode => (handle_template_permission_mode(state, params), None),
        Method::InstanceDelete => (handle_instance_delete(state, session, params).await, None),
        Method::InstanceDeleteKey => (handle_instance_delete_key(state, params).await, None),
        Method::AgentDelete => (handle_agent_delete(state, params).await, None),
        Method::UserDailySpend => (handle_user_daily_spend(state, params).await, None),
        Method::UserSetDailySpendCap => {
            (handle_user_set_daily_spend_cap(state, params).await, None)
        }
        Method::InstanceExport => (handle_instance_export(state, session, params).await, None),
        Method::InstanceCompact => (handle_instance_compact(state, params).await, None),
        Method::CommandList => (handle_command_list(state, params).await, None),
        Method::CommandInvoke => (handle_command_invoke(state, session, params).await, None),
        Method::InstanceUndo => (handle_instance_undo(state, params).await, None),
        Method::InstanceRedo => (handle_instance_redo(state, params).await, None),
        Method::InstanceCheckpoints => (handle_instance_checkpoints(state, params).await, None),
        Method::InstanceRestoreFiles => (handle_instance_restore_files(state, params).await, None),
        Method::InstanceEdit => handle_instance_edit(state, session, principal, params).await,
        Method::ProactiveCheck => (handle_proactive_check(state, params).await, None),
        Method::SandboxWorkspace => (handle_sandbox_workspace(state, params).await, None),
        Method::SubagentList => (handle_subagent_list(state, params).await, None),
        Method::SubagentResume => (handle_subagent_resume(state, params).await, None),
        Method::SubagentAnswer => (
            handle_subagent_answer(state, session, principal, params).await,
            None,
        ),
        Method::SubagentStop => (handle_subagent_stop(state, params).await, None),
        Method::SubagentDiscard => (handle_subagent_discard(state, params).await, None),
        Method::NotebookGet => (handle_notebook_get(state, params).await, None),
        Method::NotebookPut => (handle_notebook_put(state, params).await, None),
        Method::NotebookDelete => (handle_notebook_delete(state, params).await, None),
        Method::NotebookList => (handle_notebook_list(state, params).await, None),
        Method::NotebookPinned => (handle_notebook_pinned(state, params).await, None),
        Method::NotebookUsage => (handle_notebook_usage(state, params).await, None),
        Method::ToolReceipt => (handle_tool_receipt(state, conn_id, params).await, None),
        Method::ClientTokenIssue => (
            crate::client_auth::handle_issue(state, principal, params).await,
            None,
        ),
        Method::ClientTokenList => (crate::client_auth::handle_list(state, params).await, None),
        Method::ClientTokenRevoke => (crate::client_auth::handle_revoke(state, params).await, None),
    }
}

#[derive(Deserialize, Default)]
struct ClientCapabilities {
    #[serde(default)]
    ordered_requests: bool,
    #[serde(default)]
    opt_out_notifications: Vec<String>,
}

#[derive(Deserialize)]
struct HelloParams {
    protocol_version: String,
    #[serde(default)]
    min_protocol_version: Option<String>,
    #[serde(default)]
    max_protocol_version: Option<String>,
    host_id: String,
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    observer: Option<bool>,
    #[serde(default)]
    takeover: bool,
    #[serde(default)]
    pool: Option<String>,
    #[serde(default)]
    capabilities: ClientCapabilities,
    #[serde(default)]
    proactive_cursors: HashMap<String, u64>,
    #[serde(default)]
    event_log: Option<String>,
    #[serde(default)]
    scope: Option<WireScope>,
}

#[derive(Deserialize, Serialize, Clone)]
#[serde(deny_unknown_fields)]
struct WireScope {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    keys: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    key_prefix: Option<String>,
}

impl WireScope {
    fn into_scope(self) -> Result<KeyScope, RpcError> {
        match (self.keys, self.key_prefix) {
            (Some(keys), None) if keys.is_empty() || keys.iter().any(String::is_empty) => Err(
                RpcError::invalid_params("'scope.keys' must list at least one non-empty key"),
            ),
            (None, Some(prefix)) if prefix.is_empty() => Err(RpcError::invalid_params(
                "'scope.key_prefix' must be non-empty",
            )),
            (Some(keys), None) => Ok(KeyScope::Keys(keys)),
            (None, Some(prefix)) => Ok(KeyScope::KeyPrefix(prefix)),
            _ => Err(RpcError::invalid_params(
                "'scope' takes exactly one of 'keys' or 'key_prefix'",
            )),
        }
    }
}

async fn handle_hello(
    state: &DaemonState,
    session: &ConnSession,
    params: Value,
) -> Result<Value, RpcError> {
    if session.hello_done.load(Ordering::Acquire) {
        return Err(RpcError::invalid_request(
            "'host.hello' was already completed on this connection; open a new connection \
             to change role or scope",
        ));
    }
    let p: HelloParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;

    let negotiated = negotiate_protocol_version(
        &p.protocol_version,
        p.min_protocol_version.as_deref(),
        p.max_protocol_version.as_deref(),
    )?;
    let echoed_scope = p.scope.clone();
    let scope = match p.scope {
        Some(_) if !crate::wire::version_at_least(&negotiated, "0.16") => {
            return Err(RpcError::invalid_params(format!(
                "'scope' needs protocol 0.16; this connection negotiated {negotiated}"
            )));
        }
        Some(scope) => Some(scope.into_scope()?),
        None => None,
    };

    let effective_role = match (p.role.as_deref(), p.observer) {
        (Some(r), _) => r,
        (None, Some(true)) => "observer",
        (None, Some(false)) | (None, None) => "host",
    };

    let requested = match effective_role {
        "host" => PeerRole::Host,
        "client" => PeerRole::Client,
        "observer" => PeerRole::Observer,
        other => {
            return Err(RpcError::invalid_params(format!(
                "unknown role '{other}' (expected 'host', 'client' or 'observer')"
            )));
        }
    };
    if requested > session.ceiling {
        return Err(RpcError::unauthorized(format!(
            "this connection can't be a '{}': the process that holds the database is the \
             host, and its attach socket takes 'client' or 'observer' connections",
            requested.as_str()
        )));
    }
    if requested == PeerRole::Host && scope.is_some() {
        return Err(RpcError::invalid_params(
            "'scope' is for 'client' and 'observer' connections; a host serves every session",
        ));
    }
    let pool = match p.pool {
        Some(_) if requested != PeerRole::Host => {
            return Err(RpcError::invalid_params(
                "'pool' is for 'host' connections; a client or observer joins no pool",
            ));
        }
        Some(name) if name.trim().is_empty() || name.len() > 128 => {
            return Err(RpcError::invalid_params(
                "'pool' must be a non-empty name of at most 128 bytes",
            ));
        }
        other => other,
    };
    let host_id = pool.clone().unwrap_or(p.host_id);
    let role = match requested {
        PeerRole::Host => {
            let cursors = match &pool {
                Some(name) if state.hub.is_live_pool(name) => HashMap::new(),
                _ => p.proactive_cursors,
            };
            let rewinds =
                accepted_proactive_cursors(state, cursors, p.event_log.as_deref()).await?;
            let deliveries: Vec<_> = rewinds
                .into_iter()
                .map(|(template_id, cursor)| {
                    let delivery = template_delivery(state, &template_id);
                    delivery.request_rewind(session.conn_id, cursor);
                    (delivery, cursor)
                })
                .collect();
            let promoted = match &pool {
                Some(name) => {
                    state
                        .hub
                        .promote_pool_member(session.conn_id, name, p.takeover)
                        .await
                }
                None => {
                    state
                        .hub
                        .promote_host_peer(session.conn_id, host_id.clone(), p.takeover)
                        .await
                }
            };
            if let Err(error) = promoted {
                for (delivery, cursor) in &deliveries {
                    delivery.cancel_rewind(session.conn_id, *cursor);
                }
                return Err(error);
            }
            if !deliveries.is_empty() {
                state.proactive_wake.notify_one();
            }
            PeerRole::Host
        }
        other => other,
    };
    session.set_role(role);
    *session
        .protocol_version
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = negotiated.clone();
    *session.scope.lock().unwrap_or_else(|e| e.into_inner()) = scope;
    *session.label.lock().unwrap_or_else(|e| e.into_inner()) = p
        .label
        .map(|label| crate::agent_wire::clean_label(&label))
        .filter(|label| !label.trim().is_empty());
    let role = role.as_str();

    session
        .ordered_requests
        .store(p.capabilities.ordered_requests, Ordering::Release);
    negotiated.clone_into(
        &mut session
            .protocol_version
            .lock()
            .unwrap_or_else(|e| e.into_inner()),
    );
    let opt_out: HashSet<String> = p.capabilities.opt_out_notifications.into_iter().collect();
    if !opt_out.is_empty() {
        state
            .hub
            .set_opt_out_notifications(session.conn_id, opt_out)
            .await;
    }
    session.hello_done.store(true, Ordering::Release);

    let mut reply = json!({
        "protocol_version": negotiated,
        "server_protocol_version": PROTOCOL_VERSION,
        "min_protocol_version": MIN_PROTOCOL_VERSION,
        "host_id": host_id,
        "role": role,
        "conn_id": session.conn_id,
        "daemon_boot_id": state.runtime.boot_id(),
        "event_log": state.runtime.event_log_id().await.ok(),
        "reaped_orphans": session.reaped_orphans(state).await,
        "max_inflight_requests": state.config.max_inflight_requests_per_conn.max(1),
        "capabilities": {
            "subscribe": true,
            "event_seq": true,
            "host_cancel": true,
            "ordered_requests": true,
            "opt_out_notifications": true,
            "template_upsert": true,
            "fail_closed_hooks": true,
            "ownership_routing": true,
            "stdio": true,
            "schedules": true,
            "proactive": true,
            "subagents": true,
            "watch": true,
            "host_pool": true,
            "roles": ["host", "client", "observer"],
        },
    });
    if let Some(pool) = pool {
        reply["pool"] = json!(pool);
    }
    if session.speaks("0.16") {
        reply["capabilities"]["principal"] = json!(true);
        reply["capabilities"]["scope"] = json!(true);
    }
    if session.speaks("0.19") {
        reply["capabilities"]["client_tokens"] = json!(true);
    }
    if let Some(scope) = echoed_scope {
        reply["scope"] = json!(scope);
    }
    Ok(reply)
}

async fn handle_daemon_stats(
    state: &DaemonState,
    session: &ConnSession,
) -> Result<Value, RpcError> {
    let status = if state.runtime.is_draining() {
        "draining"
    } else {
        "ok"
    };
    let providers_count = state.runtime.list_providers().await.len();
    let templates_count = state.runtime.list_templates().await.len();
    let skills_count = state.skills.read().await.len();
    let tools_count = state.tool_specs.read().await.len();
    let mounts_count = state.mounts.read().await.len();
    let pricing_count = state.runtime.list_pricing().len();
    let active_hooks = state.hub.active_hook_names().await;

    let named = session.hello_done.load(Ordering::Acquire) && session.scope().is_none();
    let not_ready = state.runtime.not_ready().await;
    let limits = state.runtime.limits();
    Ok(json!({
        "status": status,
        "ready": not_ready.is_none(),
        "not_ready": not_ready.map(|reason| match reason {
            NotReady::Incomplete(_) if !named => {
                "a registered agent misses a tool or a gate".to_string()
            }
            reason => reason.to_string(),
        }),
        "recovery": named.then(|| state.runtime.recovery_status()),
        "profile": limits.profile().as_str(),
        "version": env!("CARGO_PKG_VERSION"),
        "protocol_version": PROTOCOL_VERSION,
        "daemon_boot_id": state.runtime.boot_id(),
        "pid": std::process::id(),
        "uptime_ms": state.started_at.elapsed().as_millis() as u64,
        "connected_peers": state.hub.connected_peer_count().await,
        "callback_peer_id": state.hub.callback_peer_id().await,
        "host_pools": state.hub.pool_stats(),
        "resident_instances": state.runtime.resident_count().await,
        "active_turns": state.runtime.active_turn_count().await,
        "active_subagents": state.runtime.active_subagent_count(),
        "pending_host_callbacks": state.hub.pending_callback_count(),
        "max_inflight_requests": state.config.max_inflight_requests_per_conn.max(1),
        "reaped_orphans": session.reaped_orphans(state).await,
        "active_hooks": active_hooks,
        "registered_counts": {
            "providers": providers_count,
            "skills": skills_count,
            "tools": tools_count,
            "mounts": mounts_count,
            "templates": templates_count,
            "pricing": pricing_count,
            "hooks": active_hooks.len(),
        },
    }))
}

#[derive(Deserialize)]
struct RegisterProviderParams {
    id: String,
    kind: String,
    #[serde(default)]
    base_url: Option<String>,
    #[serde(default)]
    api_key: Option<String>,
    #[serde(default)]
    api_key_env: Option<String>,
    #[serde(default)]
    max_tokens: Option<u32>,
    #[serde(default)]
    extra_headers: Vec<(String, String)>,
    #[serde(default)]
    extra_body: serde_json::Map<String, Value>,
    #[serde(default)]
    pricing: HashMap<String, ModelPricing>,
    #[serde(default)]
    replies: Vec<ScriptedReply>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScriptedReply {
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    tool_calls: Vec<ScriptedToolCall>,
    #[serde(default)]
    crash: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScriptedToolCall {
    name: String,
    #[serde(default)]
    args: Value,
}

fn scripted_provider(id: &str, replies: Vec<ScriptedReply>) -> Result<ScriptedProvider, RpcError> {
    let mut script: Vec<ScriptedTurn> = Vec::with_capacity(replies.len());
    for reply in replies {
        match (reply.text, reply.tool_calls.is_empty(), reply.crash) {
            (None, true, true) => script.push(ScriptedTurn::Dynamic(Arc::new(|_| {
                tracing::error!("a scripted reply crashed the daemon, as the test asked");
                std::process::abort()
            }))),
            (Some(text), true, false) => script.push(ScriptedProvider::text(text).into()),
            (None, false, false) => script.push(
                ScriptedProvider::tool_calls(reply.tool_calls.into_iter().map(|call| {
                    let args = if call.args.is_null() {
                        json!({})
                    } else {
                        call.args
                    };
                    (call.name, args)
                }))
                .into(),
            ),
            _ => {
                return Err(RpcError::validation(
                    "each scripted reply needs exactly one of `text`, `tool_calls` or `crash`",
                ));
            }
        }
    }
    Ok(ScriptedProvider::from_turns(id, script))
}

fn builtin_provider_base_url(id: &str) -> Option<String> {
    ModelCatalog::builtin_shared()
        .provider(id)
        .map(|provider| provider.base_url)
        .filter(|url| !url.trim().is_empty())
}

async fn handle_register_provider(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let mut p: RegisterProviderParams = parse_params(params)?;

    let resolved_key = match (p.api_key, p.api_key_env) {
        (Some(k), _) => Some(k),
        (None, Some(env_name)) => {
            if !state.config.env_policy.is_env_allowed(&env_name) {
                return Err(RpcError::validation(format!(
                    "api_key_env '{env_name}' is not in the daemon's allowed provider env allowlist"
                )));
            }
            if let Some(ref url) = p.base_url
                && !state.config.env_policy.is_base_url_allowed(url)
            {
                return Err(RpcError::validation(format!(
                    "api_key_env '{env_name}' cannot be paired with non-allowlisted base_url '{url}'"
                )));
            }
            if p.kind == "openai_compat" && p.base_url.is_none() {
                return Err(RpcError::validation(
                    "openai_compat provider requires an allowlisted `base_url` when using `api_key_env`",
                ));
            }
            let key = state
                .config
                .credentials
                .key_for_env(
                    &state.runtime.catalog().providers(),
                    &env_name,
                    &p.kind,
                    p.base_url.as_deref(),
                )
                .filter(|key| !key.trim().is_empty());
            if key.is_none() {
                if matches!(
                    p.kind.as_str(),
                    "openai_chat" | "gemini" | "deepseek" | "openrouter"
                ) {
                    return Err(RpcError::validation(format!(
                        "api_key_env '{env_name}' names no key the daemon can use for a '{}' provider",
                        p.kind
                    )));
                }
                tracing::warn!(
                    provider = %p.id,
                    kind = %p.kind,
                    "registered without an API key: api_key_env '{env_name}' names no key \
                     the daemon can use here"
                );
            }
            key
        }
        (None, None) => None,
    };
    let has_api_key = resolved_key.as_ref().is_some_and(|k| !k.is_empty());

    let (provider, effective_base): (Arc<dyn ModelProvider>, Option<String>) = match p.kind.as_str()
    {
        "anthropic" => {
            let api_key = resolved_key.ok_or_else(|| {
                RpcError::validation("anthropic provider requires `api_key` or `api_key_env`")
            })?;
            let mut cfg = AnthropicConfig::new(api_key);
            cfg.id = p.id.clone();
            if let Some(url) = p.base_url {
                cfg.base_url = url;
            }
            if let Some(max_tok) = p.max_tokens {
                cfg.max_tokens = max_tok;
            }
            cfg.extra_headers = p.extra_headers;
            cfg.extra_body = p.extra_body;
            let base = cfg.base_url.clone();
            (Arc::new(AnthropicMessagesProvider::new(cfg)), Some(base))
        }
        "openai" | "openai_responses" => {
            let api_key = resolved_key.ok_or_else(|| {
                RpcError::validation("openai provider requires `api_key` or `api_key_env`")
            })?;
            let mut cfg = OpenAiResponsesConfig::new(api_key);
            cfg.id = p.id.clone();
            if let Some(url) = p.base_url {
                cfg.base_url = url;
            }
            if let Some(max_tok) = p.max_tokens {
                cfg.max_output_tokens = Some(max_tok);
            }
            cfg.extra_headers = p.extra_headers;
            cfg.extra_body = p.extra_body;
            let base = cfg.base_url.clone();
            (Arc::new(OpenAiResponsesProvider::new(cfg)), Some(base))
        }
        "openai_chat" | "gemini" | "deepseek" | "openrouter" | "llama_cpp" | "ollama"
        | "openai_compat" => {
            let mut cfg = match p.kind.as_str() {
                "openai_chat" => OpenAiCompatConfig::openai(resolved_key.unwrap_or_default()),
                "gemini" => OpenAiCompatConfig::gemini(resolved_key.unwrap_or_default()),
                "deepseek" => OpenAiCompatConfig::deepseek(resolved_key.unwrap_or_default()),
                "openrouter" => OpenAiCompatConfig::openrouter(resolved_key.unwrap_or_default()),
                "llama_cpp" => OpenAiCompatConfig {
                    api_key: resolved_key,
                    ..OpenAiCompatConfig::llama_cpp(
                        p.base_url
                            .clone()
                            .or_else(|| builtin_provider_base_url("llama_cpp"))
                            .unwrap_or_default(),
                    )
                },
                "ollama" => OpenAiCompatConfig {
                    api_key: resolved_key,
                    ..OpenAiCompatConfig::ollama(
                        p.base_url
                            .clone()
                            .or_else(|| builtin_provider_base_url("ollama"))
                            .unwrap_or_default(),
                    )
                },
                _ => {
                    let base = p.base_url.clone().ok_or_else(|| {
                        RpcError::validation("openai_compat provider requires `base_url`")
                    })?;
                    let mut c = OpenAiCompatConfig::openai(resolved_key.unwrap_or_default());
                    c.base_url = base;
                    c.send_prompt_cache_key = false;
                    c.use_max_completion_tokens = false;
                    c
                }
            };
            cfg.id = p.id.clone();
            if let Some(url) = p.base_url {
                cfg.base_url = url;
            }
            if let Some(max_tok) = p.max_tokens {
                cfg.max_tokens = Some(max_tok);
            }
            cfg.extra_headers = p.extra_headers;
            cfg.extra_body = p.extra_body;
            let base = cfg.base_url.clone();
            (Arc::new(OpenAiCompatProvider::new(cfg)), Some(base))
        }
        "scripted" => (
            Arc::new(scripted_provider(&p.id, std::mem::take(&mut p.replies))?),
            None,
        ),
        other => {
            return Err(RpcError::invalid_params(format!(
                "unknown provider kind '{other}' (expected anthropic, openai, openai_responses, openai_chat, gemini, deepseek, openrouter, llama_cpp, ollama, openai_compat, or scripted)"
            )));
        }
    };

    for (pattern, pricing) in p.pricing {
        state.runtime.register_pricing(pattern, pricing);
    }

    state.providers_meta.write().await.insert(
        p.id.clone(),
        RegisteredProviderMeta {
            kind: p.kind.clone(),
            base_url: effective_base,
            has_api_key,
        },
    );
    state.runtime.register_provider(provider).await;
    Ok(json!({ "ok": true, "id": p.id, "kind": p.kind }))
}

#[derive(Deserialize)]
struct RegisterPricingParams {
    model_pattern: String,
    pricing: ModelPricing,
}

fn handle_register_pricing(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let p: RegisterPricingParams = parse_params(params)?;
    state
        .runtime
        .register_pricing(p.model_pattern.clone(), p.pricing);
    Ok(json!({ "ok": true, "model_pattern": p.model_pattern }))
}

#[derive(Deserialize)]
struct RegisterSkillParams {
    id: String,
    version: String,
    summary: String,
    body_md: String,
    #[serde(default)]
    sha256: Option<String>,
    #[serde(default)]
    resources: std::collections::BTreeMap<String, String>,
}

async fn handle_register_skill(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let p: RegisterSkillParams = parse_params(params)?;

    let mut hasher = Sha256::new();
    hasher.update(p.body_md.as_bytes());
    let computed = format!("{:x}", hasher.finalize());

    if let Some(expected) = &p.sha256
        && *expected != computed
    {
        return Err(RpcError::validation(format!(
            "skill '{}' sha256 mismatch: expected {expected}, computed {computed}",
            p.id
        )));
    }

    let resources = skill_resources_from_text(&p.id, p.resources)
        .map_err(|e| RpcError::validation(e.to_string()))?;
    let digest = skill_digest(&p.version, &p.summary, &p.body_md, &computed, &resources);

    let mut skills = state.skills.write().await;
    let changed = skills
        .get(&p.id)
        .is_none_or(|existing| existing.digest != digest);
    if changed {
        skills.insert(
            p.id.clone(),
            Arc::new(RegisteredSkill {
                id: p.id.clone(),
                version: p.version,
                summary: p.summary,
                body_md: p.body_md,
                sha256: computed.clone(),
                digest: digest.clone(),
                resources,
            }),
        );
    }
    Ok(json!({
        "ok": true,
        "id": p.id,
        "sha256": computed,
        "digest": digest,
        "changed": changed,
    }))
}

#[derive(Deserialize)]
struct RegisterToolParams {
    name: String,
    description: String,
    #[serde(default = "default_obj_schema")]
    params_schema: Value,
    concurrency: WireConcurrency,
    trust: WireTrust,
    #[serde(default)]
    deferred: bool,
    #[serde(default = "default_tool_timeout_ms")]
    timeout_ms: u64,
    #[serde(default)]
    max_wall_ms: Option<u64>,
    #[serde(default)]
    approval: Option<bool>,
    #[serde(default)]
    permission: Option<Permission>,
    #[serde(default)]
    recovery: Recovery,
}

fn default_obj_schema() -> Value {
    json!({ "type": "object" })
}

fn default_tool_timeout_ms() -> u64 {
    60_000
}

#[derive(Deserialize)]
#[serde(untagged)]
enum WireConcurrency {
    Simple(String),
    Tagged { resource_keyed: String },
}

impl WireConcurrency {
    fn into_kernel(self) -> Result<ConcurrencyClass, RpcError> {
        match self {
            Self::Simple(s) => match s.as_str() {
                "read_only_parallel" | "ReadOnlyParallel" => Ok(ConcurrencyClass::ReadOnlyParallel),
                "exclusive" | "Exclusive" => Ok(ConcurrencyClass::Exclusive),
                other => Err(RpcError::invalid_params(format!(
                    "unknown concurrency '{other}'"
                ))),
            },
            Self::Tagged { resource_keyed } => Ok(ConcurrencyClass::ResourceKeyed(resource_keyed)),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum WireTrust {
    Trusted,
    UntrustedExternal,
}

impl From<WireTrust> for TrustLevel {
    fn from(value: WireTrust) -> Self {
        match value {
            WireTrust::Trusted => TrustLevel::Trusted,
            WireTrust::UntrustedExternal => TrustLevel::UntrustedExternal,
        }
    }
}

async fn handle_register_tool(
    state: &DaemonState,
    session: &ConnSession,
    params: Value,
) -> Result<Value, RpcError> {
    let p: RegisterToolParams = parse_params(params)?;
    let conn_id = session.conn_id;

    let spec = ToolSpec {
        name: p.name.clone(),
        description: p.description,
        params_schema: p.params_schema,
        concurrency: p.concurrency.into_kernel()?,
        trust: p.trust.into(),
        deferred: p.deferred,
    };

    let mut tool = RemoteHostTool::new(p.name.clone(), p.timeout_ms, state.hub.clone());
    if let Some(mw) = p.max_wall_ms {
        tool.max_wall_ms = mw;
    }
    tool.progress = Some(state.runtime.tool_progress_callback());
    let permission = match p.permission {
        Some(permission) => permission,
        None => match p.approval {
            Some(true) => Permission::Ask,
            Some(false) => Permission::Allow,
            None => Permission::default(),
        },
    };
    let settings = HostToolSettings {
        timeout_ms: tool.timeout_ms,
        max_wall_ms: tool.max_wall_ms,
        permission,
        recovery: p.recovery,
    };
    state
        .tool_specs
        .write()
        .await
        .insert(p.name.clone(), (spec.clone(), settings));

    let owner = state.owner_for_conn(conn_id).await;
    state.hub.record_tool_owner(p.name.clone(), owner).await;
    state
        .hub
        .record_tool_timeout(p.name.clone(), tool.timeout_ms, tool.max_wall_ms);
    let handler: Arc<dyn ToolHandler> = Arc::new(tool);
    state
        .host_tool_handlers
        .write()
        .await
        .insert(p.name.clone(), handler.clone());
    state.registry_write_pause.point().await;
    state
        .runtime
        .register_tool_with_settings(spec, handler, permission, p.recovery)
        .await;

    Ok(json!({ "ok": true, "name": p.name }))
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum WireMountTransport {
    Stdio,
    Http,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum WireMountTool {
    Read,
    Ask,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RegisterMountParams {
    id: String,
    transport: WireMountTransport,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    headers: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    tools: std::collections::BTreeMap<String, WireMountTool>,
    trust: WireTrust,
    #[serde(default)]
    timeout_secs: Option<u64>,
}

impl RegisterMountParams {
    fn into_config(self) -> Result<borril_runtime::McpServerConfig, RpcError> {
        use borril_runtime::{McpServerConfig, McpToolPolicy};
        if self.id.is_empty()
            || self.id.len() > 32
            || !self
                .id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
        {
            return Err(RpcError::invalid_params(format!(
                "mount id '{}' must be 1 to 32 lowercase letters, digits, '-' or '_'",
                self.id
            )));
        }
        let mut config = match self.transport {
            WireMountTransport::Stdio => {
                let Some(command) = self.command.filter(|c| !c.is_empty()) else {
                    return Err(RpcError::invalid_params("a stdio mount needs command"));
                };
                if self.url.is_some() || !self.headers.is_empty() {
                    return Err(RpcError::invalid_params(
                        "url and headers only apply to an http mount",
                    ));
                }
                let mut config = McpServerConfig::stdio(&self.id, command);
                for arg in self.args {
                    config = config.arg(arg);
                }
                for (key, value) in self.env {
                    config = config.env(key, value);
                }
                if let Some(cwd) = self.cwd {
                    config = config.current_dir(cwd);
                }
                config
            }
            WireMountTransport::Http => {
                let Some(url) = self.url else {
                    return Err(RpcError::invalid_params("an http mount needs url"));
                };
                if self.command.is_some()
                    || !self.args.is_empty()
                    || !self.env.is_empty()
                    || self.cwd.is_some()
                {
                    return Err(RpcError::invalid_params(
                        "command, args, env and cwd only apply to a stdio mount",
                    ));
                }
                let mut config = McpServerConfig::http(&self.id, url);
                for (key, value) in self.headers {
                    config = config.header(key, value);
                }
                config
            }
        };
        for (name, tool) in self.tools {
            let policy = match tool {
                WireMountTool::Read => McpToolPolicy::read_only(),
                WireMountTool::Ask => McpToolPolicy::default(),
            };
            config = config.allow_tool(name, policy);
        }
        if let Some(secs) = self.timeout_secs {
            if secs == 0 {
                return Err(RpcError::invalid_params("timeout_secs must be positive"));
            }
            config = config.request_timeout(std::time::Duration::from_secs(secs));
        }
        Ok(config.trusted(matches!(self.trust, WireTrust::Trusted)))
    }
}

async fn handle_register_mount(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let p: RegisterMountParams = parse_params(params)?;
    let id = p.id.clone();
    let config = p.into_config()?;
    let unchanged = state
        .mounts
        .read()
        .await
        .get(&id)
        .is_some_and(|m| m.client.config() == &config && !m.client.is_closed());
    if unchanged {
        return Ok(json!({ "ok": true, "id": id, "changed": false }));
    }
    let client = borril_runtime::McpClient::connect(config)
        .await
        .map_err(|e| RpcError::validation(format!("mount '{id}': {e}")))?;
    let mut mounts = state.mounts.write().await;
    if state.daemon_shutdown.is_cancelled() {
        client.close();
        return Err(RpcError::validation(format!(
            "mount '{id}': the daemon is shutting down"
        )));
    }
    let loaded = if mounts.contains_key(&id) {
        state.runtime.replace_plugin(client.clone()).await
    } else {
        state.runtime.register_plugin(client.clone()).await
    };
    if let Err(error) = loaded {
        client.close();
        return Err(RpcError::validation(format!("mount '{id}': {error}")));
    }
    let tools: Vec<String> = client.tool_specs().into_iter().map(|s| s.name).collect();
    if let Some(old) = mounts.insert(id.clone(), RegisteredMount { client }) {
        old.client.close();
    }
    Ok(json!({ "ok": true, "id": id, "changed": true, "tools": tools }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RegisterTemplateParams {
    id: String,
    version: String,
    persona: String,
    model_policy: ModelPolicy,
    #[serde(default)]
    pinned_skills: Vec<String>,
    #[serde(default)]
    available_skills: Vec<String>,
    #[serde(default)]
    allowed_tools: Vec<String>,
    #[serde(default)]
    allowed_mounts: Vec<String>,
    #[serde(default)]
    allowed_subagents: Vec<String>,
    #[serde(default)]
    max_subagent_depth: Limit<u8>,
    #[serde(default)]
    manage_subagents: bool,
    #[serde(default)]
    core_profile_schema: CoreProfileSchema,
    #[serde(default)]
    budget_policy: BudgetPolicy,
    ports: Vec<PortSpec>,
    #[serde(default = "default_gate_timeout_ms")]
    gate_timeout_ms: u64,
    #[serde(default)]
    auto_recall_vault: bool,
    #[serde(default = "default_auto_recall_limit")]
    auto_recall_limit: usize,
    #[serde(default)]
    background_review: bool,
    #[serde(default)]
    time: Option<TimeParams>,
    #[serde(default)]
    plugins: Vec<String>,
    #[serde(default)]
    notebook: Option<WireNotebookConfig>,
    #[serde(default, rename = "seal_policy")]
    _seal_policy: Option<serde::de::IgnoredAny>,
    #[serde(flatten)]
    permissions: WireTemplatePermissions,
    #[serde(flatten)]
    commands: WireCommands,
    #[serde(flatten)]
    prompt: PromptSettings,
}

const TIME_FIELDS: [&str; 5] = [
    "scheduling",
    "timestamps",
    "timezone",
    "turn_budget_ms",
    "proactive",
];

fn reject_top_level_time_fields(params: &Value) -> Result<(), RpcError> {
    match TIME_FIELDS
        .iter()
        .find(|field| params.get(**field).is_some())
    {
        Some(field) => Err(RpcError::validation(format!(
            "template field '{field}' belongs to the time settings since protocol 0.3: send it as 'time.{field}', for example {{\"time\": {{\"{field}\": ...}}}}"
        ))),
        None => Ok(()),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TimeParams {
    #[serde(default)]
    scheduling: bool,
    #[serde(default = "default_true")]
    timestamps: bool,
    #[serde(default)]
    timezone: Option<String>,
    #[serde(default)]
    turn_budget_ms: Option<u64>,
    #[serde(default)]
    proactive: Option<ProactiveParams>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProactiveParams {
    #[serde(default)]
    every_ms: Option<u64>,
    #[serde(default)]
    instructions: String,
    #[serde(default)]
    active_hours: Option<ActiveHoursParams>,
    #[serde(default = "default_proactive_max_per_day")]
    max_per_day: u32,
    #[serde(default)]
    heartbeat_doc: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ActiveHoursParams {
    start: String,
    end: String,
}

fn default_proactive_max_per_day() -> u32 {
    borril_kernel::DEFAULT_PROACTIVE_MAX_PER_DAY
}

fn time_settings(params: Option<TimeParams>) -> Result<TimeSettings, RpcError> {
    let Some(p) = params else {
        return Ok(TimeSettings::default());
    };
    let timezone = p
        .timezone
        .as_deref()
        .map(canonical_timezone)
        .transpose()
        .map_err(|e| {
            let message = match e {
                RuntimeError::Validation(message) => message,
                other => other.to_string(),
            };
            RpcError::validation(format!("time.timezone: {message}"))
        })?;
    let proactive = match p.proactive {
        Some(pro) => {
            let active_hours = pro
                .active_hours
                .map(|h| ActiveHours::parse(&h.start, &h.end))
                .transpose()
                .map_err(|e| RpcError::validation(format!("time.proactive.active_hours: {e}")))?;
            let instructions = if pro.instructions.trim().is_empty()
                && let Some(doc) = pro
                    .heartbeat_doc
                    .as_deref()
                    .filter(|d| !d.trim().is_empty())
            {
                ProactiveSettings::default_heartbeat_instructions(doc)
            } else {
                pro.instructions
            };
            Some(ProactiveSettings {
                every: pro.every_ms.map(Duration::from_millis),
                instructions,
                active_hours,
                max_per_day: pro.max_per_day,
                heartbeat_doc: pro.heartbeat_doc,
            })
        }
        None => None,
    };
    let settings = TimeSettings {
        scheduling: p.scheduling,
        timestamps: p.timestamps,
        timezone,
        turn_budget: p.turn_budget_ms.map(Duration::from_millis),
        proactive,
    };
    settings.validate().map_err(RpcError::validation)?;
    Ok(settings)
}

fn default_gate_timeout_ms() -> u64 {
    30_000
}

fn default_auto_recall_limit() -> usize {
    5
}

#[derive(Deserialize)]
struct RegisterHooksParams {
    #[serde(default)]
    hooks: Vec<String>,
    #[serde(default = "default_hook_timeout_ms")]
    timeout_ms: u64,
    #[serde(default)]
    hook_timeouts_ms: HashMap<String, u64>,
    #[serde(default)]
    on_error: HashMap<String, HookErrorPolicy>,
}

fn default_hook_timeout_ms() -> u64 {
    15_000
}

const WIRE_HOOK_TIMEOUT_MARGIN: Duration = Duration::from_secs(1);

async fn handle_register_hooks(
    state: &DaemonState,
    conn_id: u64,
    params: Value,
) -> Result<Value, RpcError> {
    let p: RegisterHooksParams = parse_params(params)?;

    for name in &p.hooks {
        if !VALID_HOOK_NAMES.contains(&name.as_str()) {
            return Err(RpcError::invalid_params(format!(
                "unknown hook '{name}' (expected one of {})",
                VALID_HOOK_NAMES.join(", ")
            )));
        }
    }
    for name in p.on_error.keys() {
        if !VALID_HOOK_NAMES.contains(&name.as_str()) {
            return Err(RpcError::invalid_params(format!(
                "unknown hook '{name}' in on_error"
            )));
        }
    }
    for name in p.hook_timeouts_ms.keys() {
        if !VALID_HOOK_NAMES.contains(&name.as_str()) {
            return Err(RpcError::invalid_params(format!(
                "unknown hook '{name}' in hook_timeouts_ms"
            )));
        }
    }

    let mut hooks = p.hooks;
    hooks.sort();
    hooks.dedup();

    let owner = state.owner_for_conn(conn_id).await;
    if hooks.is_empty() {
        state.hub.set_owner_hooks(&owner, None).await;
    } else {
        let reg =
            OwnerHookRegistration::new(hooks.clone(), p.timeout_ms, p.hook_timeouts_ms, p.on_error);
        state.hub.set_owner_hooks(&owner, Some(reg)).await;
        state.install_hook_router().await;
    }
    let longest = Duration::from_millis(state.hub.longest_hook_timeout_ms().await);
    state.runtime.set_hook_timeout(
        borril_runtime::DEFAULT_HOOK_TIMEOUT.max(longest.saturating_add(WIRE_HOOK_TIMEOUT_MARGIN)),
    );

    Ok(json!({
        "ok": true,
        "hooks": hooks,
        "timeout_ms": p.timeout_ms,
    }))
}

async fn resolve_skills(
    state: &DaemonState,
    owner: &str,
    pinned: &[String],
    available: &[String],
) -> Result<ResolvedSkills, RpcError> {
    let current = state.skills.read().await;
    let pick = |ids: &[String], kind: &str| -> Result<Vec<Arc<RegisteredSkill>>, RpcError> {
        ids.iter()
            .map(|sid| {
                current.get(sid).cloned().ok_or_else(|| {
                    RpcError::validation(format!(
                        "{owner} references unregistered {kind}skill '{sid}'"
                    ))
                })
            })
            .collect()
    };
    let pinned = pick(pinned, "pinned ")?;
    let available = pick(available, "")?;
    drop(current);
    let resources = pinned
        .iter()
        .chain(&available)
        .filter(|sk| !sk.resources.is_empty())
        .map(|sk| (sk.id.clone(), sk.resources.clone()))
        .collect();
    Ok(ResolvedSkills {
        pinned: pinned.iter().map(|sk| sk.summary()).collect(),
        available: available.iter().map(|sk| sk.summary()).collect(),
        resources,
    })
}

#[derive(Deserialize)]
#[serde(untagged)]
enum WireNotebookConfig {
    Enabled(bool),
    Options(WireNotebookOptions),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireNotebookOptions {
    #[serde(default)]
    max_file_bytes: Option<usize>,
    #[serde(default)]
    max_total_bytes: Option<usize>,
    #[serde(default)]
    max_files: Option<usize>,
    #[serde(default)]
    max_pinned_bytes: Option<usize>,
    #[serde(default)]
    route_uploads_over_bytes: Option<usize>,
    #[serde(default)]
    expand_macros: Option<bool>,
    #[serde(default)]
    send_file: Option<bool>,
}

impl WireNotebookConfig {
    fn into_config(self) -> Option<borril_runtime::NotebookConfig> {
        match self {
            Self::Enabled(false) => None,
            Self::Enabled(true) => Some(borril_runtime::NotebookConfig::default()),
            Self::Options(opts) => {
                let mut cfg = borril_runtime::NotebookConfig::default();
                if let Some(v) = opts.max_file_bytes {
                    cfg = cfg.max_file_bytes(v);
                }
                if let Some(v) = opts.max_total_bytes {
                    cfg = cfg.max_total_bytes(v);
                }
                if let Some(v) = opts.max_files {
                    cfg = cfg.max_files(v);
                }
                if let Some(v) = opts.max_pinned_bytes {
                    cfg = cfg.max_pinned_bytes(v);
                }
                if opts.route_uploads_over_bytes.is_some() {
                    cfg = cfg.route_uploads_over_bytes(opts.route_uploads_over_bytes);
                }
                if let Some(v) = opts.expand_macros {
                    cfg = cfg.expand_macros(v);
                }
                if let Some(v) = opts.send_file {
                    cfg = cfg.send_file(v);
                }
                Some(cfg)
            }
        }
    }
}

async fn register_template_with_plugins(
    state: &DaemonState,
    template: TemplateSpec,
    resources: SkillResources,
    plugins: &[String],
    commands: CommandSet,
    notebook: Option<borril_runtime::NotebookConfig>,
) -> Result<Vec<String>, RpcError> {
    let offered = state.runtime.list_plugins().await;
    if let Some(withheld) = plugins
        .iter()
        .filter(|name| !offered.iter().any(|info| &info.name == *name))
        .find_map(|name| crate::withheld_plugin_error(name))
    {
        return Err(RpcError::validation(format!(
            "template '{}' enables {withheld}",
            template.id
        )));
    }
    state
        .runtime
        .register_template_with_notebook(template, plugins, resources, commands, notebook)
        .await
        .map_err(|e| RpcError::validation(e.to_string()))?;
    let host_plugins = state.host_plugins.read().await;
    Ok(plugins
        .iter()
        .filter_map(|name| host_plugins.get(name))
        .flat_map(|record| record.tools.iter().cloned())
        .collect())
}

#[derive(Deserialize)]
struct RegisterPluginParams {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    tools: Vec<String>,
    #[serde(default)]
    skills: Vec<String>,
    #[serde(default)]
    pinned_skills: Vec<String>,
    #[serde(default)]
    instructions: String,
}

async fn handle_register_plugin(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let p: RegisterPluginParams = parse_params(params)?;
    if let Some(reserved) = crate::reserved_plugin_error(&p.name) {
        return Err(RpcError::validation(reserved));
    }

    let mut tools = Vec::with_capacity(p.tools.len());
    let mut tool_settings = Vec::with_capacity(p.tools.len());
    {
        let specs = state.tool_specs.read().await;
        let handlers = state.host_tool_handlers.read().await;
        for name in &p.tools {
            match (specs.get(name), handlers.get(name)) {
                (Some((spec, settings)), Some(handler)) => {
                    tool_settings.push(json!({
                        "spec": spec,
                        "timeout_ms": settings.timeout_ms,
                        "max_wall_ms": settings.max_wall_ms,
                        "permission": settings.permission,
                        "recovery": settings.recovery,
                    }));
                    tools.push((spec.clone(), handler.clone(), *settings));
                }
                _ => {
                    return Err(RpcError::validation(format!(
                        "plugin '{}' references tool '{name}', which this daemon has no host tool for; register it with registry.register_tool first",
                        p.name
                    )));
                }
            }
        }
    }
    let ResolvedSkills {
        pinned: pinned_skills,
        available: skills,
        resources,
    } = resolve_skills(
        state,
        &format!("plugin '{}'", p.name),
        &p.pinned_skills,
        &p.skills,
    )
    .await?;
    let fingerprint = json!({
        "description": p.description,
        "tools": tool_settings,
        "skills": skills,
        "pinned_skills": pinned_skills,
        "resources": resources
            .iter()
            .map(|(id, files)| {
                let files: std::collections::BTreeMap<&String, &str> =
                    files.iter().map(|(k, v)| (k, v.as_ref())).collect();
                (id, files)
            })
            .collect::<std::collections::BTreeMap<_, _>>(),
        "instructions": p.instructions,
    });

    let mut host_plugins = state.host_plugins.write().await;
    let existing = host_plugins.get(&p.name);
    if existing.is_some_and(|record| record.fingerprint == fingerprint) {
        return Ok(json!({ "ok": true, "name": p.name, "changed": false }));
    }
    let plugin = HostPlugin {
        name: p.name.clone(),
        description: p.description,
        tools,
        skills,
        pinned_skills,
        resources,
        instructions: p.instructions,
    };
    let loaded = if existing.is_some() {
        state.runtime.replace_plugin(plugin).await
    } else {
        state.runtime.register_plugin(plugin).await
    };
    loaded.map_err(|e| RpcError::validation(e.to_string()))?;
    host_plugins.insert(
        p.name.clone(),
        HostPluginRecord {
            fingerprint,
            tools: p.tools,
        },
    );
    Ok(json!({ "ok": true, "name": p.name, "changed": true }))
}

async fn record_template_owner(
    state: &DaemonState,
    template_id: &str,
    tools: &[String],
    owner: OwnerRef,
) {
    let generation = state
        .runtime
        .template_generation(template_id)
        .await
        .unwrap_or(0);
    let live = state.runtime.live_template_generations(template_id).await;
    state
        .hub
        .record_template_owner(template_id.to_string(), generation, &live, tools, owner)
        .await;
    state.proactive_wake.notify_one();
}

async fn handle_register_template(
    state: &DaemonState,
    conn_id: u64,
    params: Value,
) -> Result<Value, RpcError> {
    reject_top_level_time_fields(&params)?;
    let p: RegisterTemplateParams = parse_params(params)?;

    let skills = resolve_skills(
        state,
        &format!("template '{}'", p.id),
        &p.pinned_skills,
        &p.available_skills,
    )
    .await?;
    let time = time_settings(p.time)?;
    let tools = resolve_template_tools(
        state,
        &p.id,
        &p.allowed_tools,
        &time,
        p.manage_subagents,
        &p.allowed_subagents,
    )
    .await?;

    let mounts_map = state.mounts.read().await;
    for mid in &p.allowed_mounts {
        if !mounts_map.contains_key(mid) {
            return Err(RpcError::validation(format!(
                "template '{}' references unregistered mount '{mid}'",
                p.id
            )));
        }
    }
    drop(mounts_map);
    let mut plugins = p.plugins.clone();
    for mid in &p.allowed_mounts {
        let name = format!("mcp-{mid}");
        if !plugins.contains(&name) {
            plugins.push(name);
        }
    }

    let gate_ports: Vec<(String, u64)> = p
        .ports
        .iter()
        .filter(|port| port.has_verifier_gate)
        .map(|port| (port.id.clone(), p.gate_timeout_ms))
        .collect();

    let template = TemplateSpec {
        id: p.id.clone(),
        version: p.version,
        persona: p.persona,
        model_policy: p.model_policy,
        pinned_skills: skills.pinned,
        available_skills: skills.available,
        tools,
        allowed_subagents: p.allowed_subagents,
        max_subagent_depth: p.max_subagent_depth,
        ports: p.ports,
        core_profile_schema: p.core_profile_schema,
        budget_policy: p.budget_policy,
        auto_recall_vault: p.auto_recall_vault,
        auto_recall_limit: p.auto_recall_limit,
        background_review: p.background_review,
        prompt: p.prompt.resolve(&time),
        time,
    };

    finalize_template_registration(
        state,
        conn_id,
        PendingTemplateRegistration {
            template,
            resources: skills.resources,
            plugins,
            commands: p.commands,
            permissions: p.permissions,
            owned_tools: p.allowed_tools,
            gate_ports,
            notebook: p.notebook.and_then(WireNotebookConfig::into_config),
        },
    )
    .await?;

    Ok(json!({ "ok": true, "id": p.id }))
}

fn present<'de, D: serde::Deserializer<'de>>(raw: D) -> Result<Option<Option<u32>>, D::Error> {
    Option::deserialize(raw).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpsertTemplateParams {
    id: String,
    model: String,
    #[serde(default)]
    instructions: String,
    #[serde(default)]
    tools: Vec<String>,
    #[serde(default)]
    pinned_skills: Vec<String>,
    #[serde(default)]
    available_skills: Vec<String>,
    #[serde(default)]
    fallback_model: Option<String>,
    #[serde(default)]
    utility_model: Option<String>,
    #[serde(default)]
    switchable_models: Vec<String>,
    #[serde(default)]
    reasoning_effort: Option<ReasoningEffort>,
    #[serde(default = "default_chat_port")]
    port_id: String,
    #[serde(default = "default_live_text_mode")]
    stream_mode: StreamMode,
    #[serde(default)]
    output_schema: Option<Value>,
    #[serde(default)]
    max_steps_per_turn: Limit<u32>,
    #[serde(default)]
    max_turn_spend_microdollars: Limit<u64>,
    #[serde(default)]
    max_turn_model_calls: Limit<u32>,
    #[serde(default)]
    wrap_up_warning_permille: Limit<u32>,
    #[serde(default)]
    wrap_up_allowance_microdollars: Limit<u64>,
    #[serde(default)]
    wrap_up_steps: Limit<u32>,
    #[serde(default)]
    wrap_up_notice_amounts: Option<bool>,
    #[serde(default)]
    max_subagent_depth: Limit<u8>,
    #[serde(default)]
    max_context_tokens: Option<u32>,
    #[serde(default, deserialize_with = "present")]
    compact_at_tokens: Option<Option<u32>>,
    #[serde(default)]
    idle_evict_ms: Option<u64>,
    #[serde(default = "default_template_version")]
    version: String,
    #[serde(default)]
    plugins: Vec<String>,
    #[serde(default)]
    notebook: Option<WireNotebookConfig>,
    #[serde(default)]
    time: Option<TimeParams>,
    #[serde(default)]
    subagents: Vec<String>,
    #[serde(default)]
    manage_subagents: bool,
    #[serde(flatten)]
    permissions: WireTemplatePermissions,
    #[serde(flatten)]
    commands: WireCommands,
    #[serde(flatten)]
    prompt: PromptSettings,
}

#[derive(Deserialize, Default)]
struct WireTemplatePermissions {
    #[serde(default)]
    permission_mode: Option<PermissionMode>,
    #[serde(default)]
    judge_model: Option<String>,
}

impl WireTemplatePermissions {
    fn judge(&self) -> Result<Option<ModelRef>, RpcError> {
        self.judge_model
            .as_deref()
            .map(|spec| parse_provider_model(spec, None))
            .transpose()
    }

    async fn check(&self, state: &DaemonState, template_id: &str) -> Result<(), RpcError> {
        state
            .runtime
            .check_template_permissions(template_id, self.permission_mode, self.judge()?.as_ref())
            .await
            .map_err(runtime_rpc_error)
    }

    async fn apply(self, state: &DaemonState, template_id: &str) -> Result<(), RpcError> {
        let judge = self.judge()?;
        if let Some(mode) = self.permission_mode {
            state
                .runtime
                .set_template_permission_mode(template_id, mode)
                .map_err(runtime_rpc_error)?;
        }
        if judge.is_some() {
            state
                .runtime
                .set_template_judge_model(template_id, judge)
                .await
                .map_err(runtime_rpc_error)?;
        }
        Ok(())
    }
}

#[derive(Deserialize, Default)]
struct WireCommands {
    #[serde(default)]
    commands: Vec<WireCommand>,
    #[serde(default)]
    disabled_commands: Vec<String>,
}

#[derive(Deserialize)]
struct WireCommand {
    name: String,
    #[serde(default)]
    description: String,
    kind: CommandKind,
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default)]
    tool: Option<String>,
    #[serde(default)]
    skill: Option<String>,
    #[serde(default)]
    args_schema: Option<Value>,
    #[serde(default)]
    arg_hint: Option<String>,
}

impl WireCommands {
    fn into_set(self) -> Result<(CommandSet, Vec<String>), RpcError> {
        let mut set = CommandSet::default();
        let mut tools = Vec::new();
        for c in self.commands {
            let missing = |field: &str| {
                RpcError::invalid_params(format!("command '/{}' needs '{field}'", c.name))
            };
            let mut command = match c.kind {
                CommandKind::Ui => Command::ui(&c.name, &c.description),
                CommandKind::Prompt => Command::prompt(
                    &c.name,
                    &c.description,
                    c.prompt.clone().ok_or_else(|| missing("prompt"))?,
                ),
                CommandKind::Skill => Command::skill(
                    &c.name,
                    &c.description,
                    c.skill.clone().ok_or_else(|| missing("skill"))?,
                ),
                CommandKind::Handler => {
                    let tool = c.tool.clone().ok_or_else(|| missing("tool"))?;
                    tools.push(tool.clone());
                    Command::host_tool(
                        &c.name,
                        &c.description,
                        tool,
                        c.args_schema
                            .clone()
                            .unwrap_or_else(|| json!({ "type": "object", "properties": {} })),
                    )
                }
                CommandKind::Session => {
                    return Err(RpcError::invalid_params(format!(
                        "command '/{}': session commands are built in",
                        c.name
                    )));
                }
            };
            if let Some(hint) = c.arg_hint {
                command = command.arg_hint(hint);
            }
            set.add(command);
        }
        for name in self.disabled_commands {
            set.disable(name);
        }
        Ok((set, tools))
    }
}

fn add_subagent_tools(
    template_id: &str,
    allowed: &[String],
    tools: &mut Vec<ToolSpec>,
) -> Result<(), RpcError> {
    if allowed.is_empty() {
        return Err(RpcError::validation(format!(
            "template '{template_id}' manages subagents but allows none"
        )));
    }
    for spec in subagent_tool_specs() {
        if !tools.iter().any(|t| t.name == spec.name) {
            tools.push(spec);
        }
    }
    Ok(())
}

fn add_scheduling_tools(tools: &mut Vec<ToolSpec>) {
    for spec in scheduling_tool_specs() {
        if !tools.iter().any(|t| t.name == spec.name) {
            tools.push(spec);
        }
    }
}

fn default_chat_port() -> String {
    "chat".into()
}

fn default_live_text_mode() -> StreamMode {
    StreamMode::LiveText
}

fn default_template_version() -> String {
    "0.1.0".into()
}

fn parse_provider_model(spec: &str, effort: Option<ReasoningEffort>) -> Result<ModelRef, RpcError> {
    borril_runtime::agent_def::parse_model_reference(spec, None, effort).map_err(|e| {
        RpcError::invalid_params(match e {
            RuntimeError::Validation(message) => message,
            other => other.to_string(),
        })
    })
}

async fn handle_upsert_template(
    state: &DaemonState,
    conn_id: u64,
    params: Value,
) -> Result<Value, RpcError> {
    reject_top_level_time_fields(&params)?;
    let p: UpsertTemplateParams = parse_params(params)?;
    borril_kernel::validate_agent_name(&p.id).map_err(RpcError::invalid_params)?;

    let primary = parse_provider_model(&p.model, p.reasoning_effort)?;
    let skills = resolve_skills(
        state,
        &format!("template '{}'", p.id),
        &p.pinned_skills,
        &p.available_skills,
    )
    .await?;
    let fallback = match p.fallback_model.as_deref() {
        Some(fb) => Some(parse_provider_model(fb, p.reasoning_effort)?),
        None => None,
    };
    let utility = p
        .utility_model
        .as_deref()
        .map(|spec| parse_provider_model(spec, None))
        .transpose()?;
    let mut switchable: Vec<ModelRef> = Vec::with_capacity(p.switchable_models.len());
    for spec in &p.switchable_models {
        let model = parse_provider_model(spec, None)?;
        if !switchable.contains(&model) {
            switchable.push(model);
        }
    }

    let time = time_settings(p.time)?;
    let tools = resolve_template_tools(
        state,
        &p.id,
        &p.tools,
        &time,
        p.manage_subagents,
        &p.subagents,
    )
    .await?;

    let mut budget = BudgetPolicy {
        max_steps_per_turn: p.max_steps_per_turn,
        max_turn_spend_microdollars: p.max_turn_spend_microdollars,
        max_turn_model_calls: p.max_turn_model_calls,
        wrap_up_warning_permille: p.wrap_up_warning_permille,
        wrap_up_allowance_microdollars: p.wrap_up_allowance_microdollars,
        wrap_up_steps: p.wrap_up_steps,
        wrap_up_notice_amounts: p.wrap_up_notice_amounts,
        ..BudgetPolicy::default()
    };
    if let Some(ctx_toks) = p.max_context_tokens {
        budget.max_context_tokens = ctx_toks;
        budget.compact_at_tokens = None;
    }
    if let Some(compact_at) = p.compact_at_tokens {
        budget.compact_at_tokens = compact_at;
    }
    if let Some(evict) = p.idle_evict_ms {
        budget.idle_evict_ms = evict;
    }

    let provider_id = primary.provider.clone();
    let model_name = primary.model.clone();

    let template = TemplateSpec {
        id: p.id.clone(),
        version: p.version,
        persona: p.instructions,
        model_policy: ModelPolicy {
            primary,
            utility,
            fallback,
            switchable,
        },
        pinned_skills: skills.pinned,
        available_skills: skills.available,
        tools,
        allowed_subagents: p.subagents,
        max_subagent_depth: p.max_subagent_depth,
        ports: vec![PortSpec {
            id: p.port_id.clone(),
            output_schema: p.output_schema,
            stream_mode: p.stream_mode,
            has_verifier_gate: false,
            max_gate_retries: 0,
            reasoning_effort: p.reasoning_effort,
        }],
        core_profile_schema: CoreProfileSchema::default(),
        budget_policy: budget,
        auto_recall_vault: false,
        auto_recall_limit: default_auto_recall_limit(),
        background_review: false,
        prompt: p.prompt.resolve(&time),
        time,
    };

    finalize_template_registration(
        state,
        conn_id,
        PendingTemplateRegistration {
            template,
            resources: skills.resources,
            plugins: p.plugins,
            commands: p.commands,
            permissions: p.permissions,
            owned_tools: p.tools,
            gate_ports: Vec::new(),
            notebook: p.notebook.and_then(WireNotebookConfig::into_config),
        },
    )
    .await?;

    Ok(json!({
        "ok": true,
        "id": p.id,
        "port_id": p.port_id,
        "provider": provider_id,
        "model": model_name,
    }))
}

struct PendingTemplateRegistration {
    template: TemplateSpec,
    resources: SkillResources,
    plugins: Vec<String>,
    commands: WireCommands,
    permissions: WireTemplatePermissions,
    owned_tools: Vec<String>,
    gate_ports: Vec<(String, u64)>,
    notebook: Option<borril_runtime::NotebookConfig>,
}

async fn finalize_template_registration(
    state: &DaemonState,
    conn_id: u64,
    pending: PendingTemplateRegistration,
) -> Result<(), RpcError> {
    let id = pending.template.id.clone();
    let (commands, command_tools) = pending.commands.into_set()?;
    pending.permissions.check(state, &id).await?;
    let plugin_tools = register_template_with_plugins(
        state,
        pending.template,
        pending.resources,
        &pending.plugins,
        commands,
        pending.notebook,
    )
    .await?;
    pending.permissions.apply(state, &id).await?;
    let mut owned_tools = pending.owned_tools;
    owned_tools.extend(plugin_tools);
    owned_tools.extend(command_tools);

    let owner = state.owner_for_conn(conn_id).await;
    record_template_owner(state, &id, &owned_tools, owner.clone()).await;

    for (port_id, timeout_ms) in pending.gate_ports {
        let gate_key = format!("{id}:{port_id}");
        state
            .hub
            .record_gate_owner(gate_key.clone(), owner.clone())
            .await;
        state
            .runtime
            .register_gate(
                gate_key,
                Arc::new(RemoteHostGate {
                    timeout_ms,
                    hub: state.hub.clone(),
                }),
            )
            .await;
    }
    Ok(())
}

async fn resolve_template_tools(
    state: &DaemonState,
    template_id: &str,
    tool_names: &[String],
    time: &TimeSettings,
    manage_subagents: bool,
    allowed_subagents: &[String],
) -> Result<Vec<ToolSpec>, RpcError> {
    let tools_map = state.tool_specs.read().await;
    let mut tools = Vec::with_capacity(tool_names.len());
    for tname in tool_names {
        if let Some((spec, _)) = tools_map.get(tname) {
            tools.push(spec.clone());
        } else if let Some(spec) = borril_runtime::builtins::tool_spec(tname) {
            tools.push(spec);
        } else {
            return Err(RpcError::validation(format!(
                "template '{template_id}' references unregistered tool '{tname}'"
            )));
        }
    }
    drop(tools_map);
    if time.scheduling {
        add_scheduling_tools(&mut tools);
    }
    if manage_subagents {
        add_subagent_tools(template_id, allowed_subagents, &mut tools)?;
    }
    Ok(tools)
}

const REGISTRY_SECTIONS: [&str; 9] = [
    "providers",
    "skills",
    "tools",
    "mounts",
    "templates",
    "plugins",
    "pricing",
    "hooks",
    "catalog",
];

#[derive(Deserialize)]
struct RegistryListParams {
    #[serde(default)]
    include: Option<Vec<String>>,
}

async fn handle_registry_list(
    state: &DaemonState,
    session: &ConnSession,
    params: Value,
) -> Result<Value, RpcError> {
    let p: RegistryListParams = optional_params(params)?;
    if let Some(unknown) = p
        .include
        .iter()
        .flatten()
        .find(|s| !REGISTRY_SECTIONS.contains(&s.as_str()))
    {
        return Err(RpcError::invalid_params(format!(
            "unknown registry.list section '{unknown}'; expected one of {}",
            REGISTRY_SECTIONS.join(", ")
        )));
    }
    let want = |section: &str| match &p.include {
        None => true,
        Some(list) => list.iter().any(|s| s == section),
    };

    let mut out = serde_json::Map::new();

    if want("providers") {
        let rt_provs = state.runtime.list_providers().await;
        let meta = state.providers_meta.read().await;
        let list: Vec<Value> = rt_provs
            .into_iter()
            .map(|ps| {
                let m = meta.get(&ps.id);
                json!({
                    "id": ps.id,
                    "kind": m.map(|x| x.kind.as_str()).unwrap_or("builtin_or_env"),
                    "base_url": m
                        .and_then(|x| x.base_url.as_deref())
                        .map(|url| session.listed_url(url)),
                    "has_api_key": m.map(|x| x.has_api_key).unwrap_or(true),
                    "capabilities": ps.capabilities,
                })
            })
            .collect();
        out.insert("providers".into(), Value::Array(list));
    }

    if want("skills") {
        let map = state.skills.read().await;
        let mut list: Vec<Value> = map
            .values()
            .map(|s| {
                json!({
                    "id": s.id,
                    "version": s.version,
                    "summary": s.summary,
                    "sha256": s.sha256,
                    "digest": s.digest,
                    "resources": s.resources.keys().collect::<Vec<_>>(),
                })
            })
            .collect();
        list.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
        out.insert("skills".into(), Value::Array(list));
    }

    if want("tools") {
        let map = state.tool_specs.read().await;
        let mut list: Vec<Value> = map
            .values()
            .map(|(spec, settings)| {
                json!({
                    "name": spec.name,
                    "description": spec.description,
                    "concurrency": spec.concurrency,
                    "trust": spec.trust,
                    "deferred": spec.deferred,
                    "approval": match settings.permission {
                        Permission::Allow => false,
                        Permission::AskIfMutating => spec.concurrency.is_mutating(),
                        Permission::Ask => true,
                    },
                    "permission": settings.permission,
                    "recovery": settings.recovery,
                    "timeout_ms": settings.timeout_ms,
                })
            })
            .collect();
        list.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        out.insert("tools".into(), Value::Array(list));
    }

    if want("mounts") {
        let map = state.mounts.read().await;
        let mut list: Vec<Value> = map
            .values()
            .map(|m| {
                let config = m.client.config();
                let (transport, target) = match &config.transport {
                    borril_runtime::McpTransport::Stdio { program, .. } => {
                        ("stdio", program.display().to_string())
                    }
                    borril_runtime::McpTransport::Http { url, .. } => {
                        ("http", session.listed_url(url))
                    }
                };
                json!({
                    "id": config.namespace,
                    "transport": transport,
                    "target": target,
                    "trusted": config.trusted,
                    "tools": m.client.tool_specs().into_iter().map(|s| s.name).collect::<Vec<_>>(),
                })
            })
            .collect();
        list.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
        out.insert("mounts".into(), Value::Array(list));
    }

    if want("templates") {
        let tpls = state.runtime.list_templates().await;
        let mut list = Vec::with_capacity(tpls.len());
        for tpl in tpls {
            let plugins = state
                .runtime
                .template_plugins(&tpl.id)
                .await
                .unwrap_or_default();
            let mut value = serde_json::to_value(tpl).unwrap_or(Value::Null);
            if let Value::Object(map) = &mut value {
                map.insert("plugins".into(), json!(plugins));
            }
            list.push(value);
        }
        out.insert("templates".into(), Value::Array(list));
    }

    if want("plugins") {
        let host_plugins = state.host_plugins.read().await;
        let wasm_plugins = state.wasm_plugins.names().await;
        let list: Vec<Value> = state
            .runtime
            .list_plugins()
            .await
            .into_iter()
            .map(|info| {
                let source = if host_plugins.contains_key(&info.name) {
                    "host"
                } else if wasm_plugins.contains(&info.name) {
                    "wasm"
                } else {
                    "builtin"
                };
                let mut value = serde_json::to_value(info).unwrap_or(Value::Null);
                if let Value::Object(map) = &mut value {
                    map.insert("source".into(), json!(source));
                }
                value
            })
            .collect();
        out.insert("plugins".into(), Value::Array(list));
    }

    if want("pricing") {
        let pricing = state.runtime.list_pricing();
        out.insert(
            "pricing".into(),
            serde_json::to_value(pricing).unwrap_or(Value::Array(vec![])),
        );
    }

    if want("hooks") {
        let hooks = state.hub.active_hook_names().await;
        out.insert("hooks".into(), json!(hooks));
    }

    if p.include
        .as_ref()
        .is_some_and(|list| list.iter().any(|s| s == "catalog"))
    {
        let registered: HashSet<String> = state
            .runtime
            .list_providers()
            .await
            .into_iter()
            .map(|ps| ps.id)
            .collect();
        let list: Vec<Value> = state
            .runtime
            .catalog()
            .providers()
            .into_iter()
            .map(|info| {
                json!({
                    "id": info.id,
                    "name": info.name,
                    "api": info.api,
                    "api_key_env": info.api_key_env,
                    "base_url_env": info.base_url_env,
                    "models": info.models.len(),
                    "registered": registered.contains(&info.id),
                })
            })
            .collect();
        out.insert("catalog".into(), Value::Array(list));
    }

    Ok(Value::Object(out))
}

#[derive(Deserialize)]
struct PrewarmParams {
    instance_id: String,
}

async fn handle_prewarm(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let p: PrewarmParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let id = parse_instance_id(&p.instance_id).map_err(RpcError::invalid_params)?;
    state
        .runtime
        .prewarm(&id)
        .await
        .map_err(runtime_rpc_error)?;
    Ok(json!({ "status": "ready" }))
}

#[derive(Deserialize)]
struct DispatchParams {
    instance_id: String,
    #[serde(default)]
    port_id: Option<String>,
    payload: Value,
    #[serde(default)]
    attachments: Vec<ContentPart>,
    #[serde(default)]
    host_truth: Option<Value>,
    #[serde(default)]
    idempotency_key: Option<String>,
    #[serde(default = "default_true")]
    subscribe_deltas: bool,
    #[serde(default)]
    stream_id: Option<String>,
    #[serde(default)]
    deliver: Option<Deliver>,
    #[serde(default)]
    parse_commands: bool,
}

fn default_true() -> bool {
    true
}

fn session_rpc_error(session: &ConnSession, e: RuntimeError) -> RpcError {
    if !session.speaks("0.16") {
        return match e {
            RuntimeError::AlreadyAnswered(_) | RuntimeError::InvalidResume { .. } => {
                RpcError::validation(e.to_string())
            }
            other => runtime_rpc_error(other),
        };
    }
    match &e {
        RuntimeError::AlreadyAnswered(winner) => RpcError::with_code(
            ALREADY_ANSWERED_CODE,
            e.to_string(),
            json!({
                "interaction_id": winner.interaction_id,
                "by": winner.by,
                "principal": winner.principal,
                "approved": winner.approved,
                "decision": winner.decision,
                "turn_id": winner.turn_id,
            }),
        ),
        RuntimeError::InvalidResume {
            interaction_id,
            pending_interaction_id,
            ..
        } => RpcError::with_code(
            INTERACTION_NOT_PENDING_CODE,
            e.to_string(),
            json!({
                "interaction_id": interaction_id,
                "pending_interaction_id": pending_interaction_id,
            }),
        ),
        RuntimeError::Store(StoreError::IdempotencyConflict {
            idempotency_key,
            turn_id,
            ..
        }) => RpcError::with_code(
            IDEMPOTENCY_CONFLICT_CODE,
            e.to_string(),
            json!({ "idempotency_key": idempotency_key, "turn_id": turn_id }),
        ),
        _ => runtime_rpc_error(e),
    }
}

/// The protocol version from which a turn's events go only where `deliver` sends them.
const DELIVERY_VERSION: &str = "0.16";

/// Where the events of a turn a request starts are sent.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Deliver {
    None,
    Caller,
}

fn delivers_to_caller(
    session: &ConnSession,
    deliver: Option<Deliver>,
    stream_id: Option<&str>,
) -> bool {
    if !session.speaks(DELIVERY_VERSION) {
        return true;
    }
    match deliver {
        Some(Deliver::Caller) => true,
        Some(Deliver::None) => false,
        None => stream_id.is_some(),
    }
}

pub(crate) fn runtime_rpc_error(e: RuntimeError) -> RpcError {
    match &e {
        RuntimeError::DailySpendLimitReached {
            key,
            spent_microdollars,
            cap_microdollars,
            resets_in_ms,
        } => RpcError::daily_spend_limit(
            e.to_string(),
            json!({
                "key": key,
                "spent_microdollars": spent_microdollars,
                "cap_microdollars": cap_microdollars,
                "resets_in_ms": resets_in_ms,
            }),
        ),
        RuntimeError::ConfirmationRequired(required) => RpcError::confirmation_required(
            e.to_string(),
            serde_json::to_value(required).unwrap_or(Value::Null),
        ),
        RuntimeError::HeadMoveRefused(refusal) => RpcError {
            data: serde_json::to_value(refusal)
                .ok()
                .map(|r| json!({ "refusal": r })),
            ..RpcError::validation(refusal.to_string())
        },
        RuntimeError::Checkpoint(error) => {
            let reason = match error {
                borril_runtime::CheckpointError::Unavailable(_) => "unavailable",
                borril_runtime::CheckpointError::NotFound(_) => "not_found",
                borril_runtime::CheckpointError::Failed(_) => "failed",
            };
            RpcError {
                data: Some(json!({ "checkpoint": reason })),
                ..RpcError::validation(e.to_string())
            }
        }
        RuntimeError::RestoreWhileBusy(_) => RpcError {
            data: Some(json!({ "checkpoint": "busy" })),
            ..RpcError::validation(e.to_string())
        },
        RuntimeError::AgentDeletionIncomplete { deleted, .. } => RpcError {
            data: Some(json!({ "deleted": deleted })),
            ..RpcError::internal(e.to_string())
        },
        RuntimeError::Validation(message) => RpcError::validation(message.clone()),
        RuntimeError::Store(StoreError::AlreadyLeased { .. }) => RpcError::overloaded(
            format!("{e}; nothing was changed, so try again when its lease ends"),
            json!({ "retry_after_ms": LEASED_RETRY_MS }),
        ),
        RuntimeError::NotFound(_)
        | RuntimeError::UnknownTemplate(_)
        | RuntimeError::UnknownProvider(_)
        | RuntimeError::ProviderNotSetUp { .. }
        | RuntimeError::Deleting(_)
        | RuntimeError::Draining
        | RuntimeError::InvalidResume { .. }
        | RuntimeError::SubagentNotAllowed { .. }
        | RuntimeError::SubagentDepthExceeded { .. }
        | RuntimeError::Store(StoreError::InvalidId(_))
        | RuntimeError::Store(StoreError::IdempotencyConflict { .. }) => {
            RpcError::validation(e.to_string())
        }
        _ => RpcError::internal(e.to_string()),
    }
}

#[derive(Deserialize)]
struct CommandListParams {
    #[serde(default)]
    template_id: Option<String>,
    #[serde(default)]
    instance_id: Option<String>,
}

async fn handle_command_list(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let p: CommandListParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let template_id = match (p.template_id, p.instance_id) {
        (Some(t), _) => t,
        (None, Some(i)) => {
            parse_instance_id(&i)
                .map_err(RpcError::invalid_params)?
                .template_id
        }
        (None, None) => {
            return Err(RpcError::invalid_params(
                "command.list needs template_id or instance_id",
            ));
        }
    };
    let commands = state
        .runtime
        .commands(&template_id)
        .await
        .map_err(runtime_rpc_error)?;
    Ok(json!({ "commands": commands }))
}

#[derive(Deserialize)]
struct CommandInvokeParams {
    instance_id: String,
    name: String,
    #[serde(default)]
    args: Option<Value>,
    #[serde(default, rename = "deliver")]
    _deliver: Option<Deliver>,
    #[serde(default, rename = "stream_id")]
    _stream_id: Option<String>,
}

fn refuse_client_off_attach(
    session: &ConnSession,
    what: &str,
    verb: &str,
    method: &str,
) -> Result<(), RpcError> {
    if session.role() != PeerRole::Client || session.ceiling == PeerRole::Client {
        return Ok(());
    }
    let message = format!(
        "{what} is not permitted on a 'client' connection; a client {verb} only through the \
         attach socket of the process that holds the database"
    );
    Err(if session.speaks("0.16") {
        RpcError::with_code(
            ROLE_FORBIDDEN_CODE,
            message,
            json!({ "method": method, "role": "client" }),
        )
    } else {
        RpcError::validation(message)
    })
}

async fn command_allowed(
    state: &DaemonState,
    session: &ConnSession,
    id: &InstanceId,
    name: &str,
    method: &str,
) -> Result<(), RpcError> {
    let Ok(commands) = state.runtime.commands(&id.template_id).await else {
        return Ok(());
    };
    let builtin = commands
        .iter()
        .any(|c| c.name == name && c.source == CommandSource::Builtin);
    match name {
        "delete" if builtin => {
            refuse_client_off_attach(session, "command '/delete'", "deletes", method)
        }
        "fork" if builtin => refuse_client_off_attach(session, "command '/fork'", "forks", method),
        _ => Ok(()),
    }
}

async fn handle_command_invoke(
    state: &DaemonState,
    session: &ConnSession,
    params: Value,
) -> Result<Value, RpcError> {
    let p: CommandInvokeParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let id = parse_instance_id(&p.instance_id).map_err(RpcError::invalid_params)?;
    command_allowed(state, session, &id, &p.name, "command.invoke").await?;
    let outcome = invoke_command_for(state, session, &id, &p.name, p.args.unwrap_or(json!({})))
        .await
        .map_err(runtime_rpc_error)?;
    serde_json::to_value(outcome).map_err(|e| RpcError::internal(e.to_string()))
}

async fn invoke_command_for(
    state: &DaemonState,
    session: &ConnSession,
    id: &InstanceId,
    name: &str,
    args: Value,
) -> Result<CommandOutcome, RuntimeError> {
    let mut outcome = state.runtime.invoke_command(id, name, args).await?;
    if session.role() != PeerRole::Host
        && outcome.kind == CommandKind::Session
        && outcome.name == "export"
        && !outcome.result.is_null()
    {
        let mut export = serde_json::from_value(outcome.result).map_err(StoreError::from)?;
        state.runtime.redact_export(&mut export);
        outcome.result = serde_json::to_value(export).map_err(StoreError::from)?;
    }
    Ok(outcome)
}

async fn handle_dispatch(
    state: &Arc<DaemonState>,
    session: &ConnSession,
    principal: Option<String>,
    params: Value,
) -> (Result<Value, RpcError>, Option<PostReplyForward>) {
    let conn_id = session.conn_id;
    let p: DispatchParams = match serde_json::from_value(params) {
        Ok(v) => v,
        Err(e) => return (Err(RpcError::invalid_params(e.to_string())), None),
    };
    let id = match parse_instance_id(&p.instance_id) {
        Ok(v) => v,
        Err(e) => return (Err(RpcError::invalid_params(e)), None),
    };
    if let Some(key) = &p.idempotency_key
        && borril_runtime::is_reserved_idempotency_key(key)
    {
        return (
            Err(RpcError::validation(format!(
                "the idempotency_key '{key}' is reserved: keys that start with 'sched:' or \
                 'proactive:' belong to schedules and proactive checks"
            ))),
            None,
        );
    }

    let mut payload = p.payload;
    let mut preamble = Vec::new();
    if p.parse_commands {
        let Some(text) = dispatch_line_text(&payload) else {
            return (
                Err(RpcError::invalid_params(
                    "parse_commands needs a text payload or one with a 'message'",
                )),
                None,
            );
        };
        match state.runtime.parse_input(&id.template_id, &text).await {
            Ok(ParsedInput::Command { name, args }) => {
                if let Err(e) =
                    command_allowed(state, session, &id, &name, "instance.dispatch").await
                {
                    return (Err(e), None);
                }
                return (
                    match invoke_command_for(state, session, &id, &name, args).await {
                        Ok(outcome) => Ok(json!({ "turn_id": null, "command": outcome })),
                        Err(e) => Err(runtime_rpc_error(e)),
                    },
                    None,
                );
            }
            Ok(ParsedInput::Message {
                text,
                preamble: parsed,
            }) => {
                preamble = parsed;
                match &mut payload {
                    Value::Object(map) => {
                        map.insert("message".into(), Value::String(text));
                    }
                    other => *other = json!({ "message": text }),
                }
            }
            Err(e) => return (Err(runtime_rpc_error(e)), None),
        }
    }

    let to_caller = delivers_to_caller(session, p.deliver, p.stream_id.as_deref());
    let followed = if to_caller {
        Some(state.follow_with_durable_seq(&id).await)
    } else {
        None
    };
    let port_id = match p.port_id {
        Some(port) => port,
        None => state
            .runtime
            .default_port_for_template(&id.template_id)
            .await
            .unwrap_or_else(|| borril_runtime::DEFAULT_PORT_ID.to_string()),
    };

    let handle = match state
        .runtime
        .dispatch_with_preamble(
            &id,
            port_id,
            payload,
            p.attachments,
            p.host_truth,
            p.idempotency_key.as_deref(),
            preamble,
            session.origin(principal),
        )
        .await
    {
        Ok(h) => h,
        Err(e) => return (Err(session_rpc_error(session, e)), None),
    };

    let reply = json!({
        "turn_id": handle.turn_id,
        "queued_position": handle.queued_position,
        "deduplicated": handle.deduplicated,
    });

    let Some((fanout_rx, initial_durable_seq)) = followed else {
        return (Ok(reply), None);
    };
    if handle.deduplicated
        && let Some((ev_seq, terminal_ev)) = state
            .find_terminal_event_for_turn(&id, &handle.turn_id)
            .await
    {
        return (
            Ok(reply),
            Some(PostReplyForward::ReplayTerminal {
                conn_id,
                stream_id: p.stream_id,
                instance_id: id.canonical(),
                template_id: id.template_id,
                event_seq: ev_seq,
                event: terminal_ev,
            }),
        );
    }

    let fwd = PostReplyForward::live(
        conn_id,
        p.stream_id,
        &id,
        Some(handle.turn_id),
        p.subscribe_deltas,
        fanout_rx,
        initial_durable_seq,
    );
    (Ok(reply), Some(fwd))
}

#[derive(Deserialize)]
struct ScheduleCreateParams {
    template_id: String,
    key: String,
    #[serde(default)]
    at_ms: Option<u64>,
    #[serde(default)]
    delay_ms: Option<u64>,
    #[serde(default)]
    every_ms: Option<u64>,
    #[serde(default)]
    port_id: Option<String>,
    message: Value,
}

#[derive(Deserialize)]
struct ScheduleTargetParams {
    template_id: String,
    key: String,
    #[serde(default)]
    schedule_id: Option<String>,
}

#[derive(Deserialize)]
struct SandboxWorkspaceParams {
    template_id: String,
    key: String,
}

async fn handle_sandbox_workspace(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let p: SandboxWorkspaceParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let id = schedule_instance(&p.template_id, &p.key)?;
    let root = state.config.sandbox_root.clone().ok_or_else(|| {
        RpcError::validation("this daemon has no built-in sandbox, so sessions have no workspace")
    })?;
    match state.runtime.template_plugins(&p.template_id).await {
        None => {
            return Err(RpcError::validation(format!(
                "unknown template '{}'",
                p.template_id
            )));
        }
        Some(plugins)
            if !plugins
                .iter()
                .any(|name| name == "sandbox" || name == "sandbox-net") =>
        {
            return Err(RpcError::validation(format!(
                "template '{}' does not use the sandbox plugin, so its sessions have no workspace",
                p.template_id
            )));
        }
        Some(_) => {}
    }
    let path = tokio::task::spawn_blocking(move || {
        borril_plugins::SandboxPlugin::new(root)
            .lease_workspace(&id)
            .map(|lease| lease.path().to_path_buf())
    })
    .await
    .map_err(|e| RpcError::internal(e.to_string()))?
    .map_err(|e| RpcError::internal(format!("workspace not created: {e}")))?;
    Ok(json!({ "path": path }))
}

fn schedule_instance(template_id: &str, key: &str) -> Result<InstanceId, RpcError> {
    InstanceId::try_new(template_id, key).map_err(RpcError::invalid_params)
}

async fn handle_schedule_create(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let p: ScheduleCreateParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let id = schedule_instance(&p.template_id, &p.key)?;
    let now = borril_runtime::time::now_epoch_ms();
    let first_fire_at_ms = match (p.at_ms, p.delay_ms, p.every_ms) {
        (Some(_), Some(_), _) => {
            return Err(RpcError::invalid_params(
                "give at most one of 'at_ms' and 'delay_ms'",
            ));
        }
        (Some(at), None, _) => at,
        (None, Some(delay), _) => now.saturating_add(delay),
        (None, None, Some(every)) => now.saturating_add(every),
        (None, None, None) => {
            return Err(RpcError::invalid_params(
                "give 'at_ms', 'delay_ms' or 'every_ms'",
            ));
        }
    };
    let payload = match p.message {
        Value::String(text) => json!({ "message": text }),
        Value::Null => return Err(RpcError::invalid_params("'message' is required")),
        other => other,
    };
    let schedule = state
        .runtime
        .create_schedule(
            &id,
            NewSchedule {
                first_fire_at_ms,
                interval: p.every_ms.map(Duration::from_millis),
                port_id: p.port_id,
                payload,
            },
        )
        .await
        .map_err(runtime_rpc_error)?;
    Ok(json!({
        "schedule_id": schedule.schedule_id,
        "next_fire_at_ms": schedule.next_fire_at_ms,
        "schedule": schedule,
    }))
}

async fn handle_schedule_list(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let p: ScheduleTargetParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let id = schedule_instance(&p.template_id, &p.key)?;
    let schedules = state
        .runtime
        .schedules(&id)
        .await
        .map_err(|e| RpcError::internal(e.to_string()))?;
    Ok(json!({ "schedules": schedules }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProactiveCheckParams {
    template_id: String,
    key: String,
    #[serde(default)]
    context: Option<String>,
    #[serde(default)]
    force: bool,
}

async fn handle_proactive_check(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let p: ProactiveCheckParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let id = schedule_instance(&p.template_id, &p.key)?;
    let outcome = state
        .runtime
        .check_proactive_with(&id, p.context.unwrap_or_default(), p.force)
        .await
        .map_err(runtime_rpc_error)?;
    let mut out = serde_json::to_value(&outcome).map_err(|e| RpcError::internal(e.to_string()))?;
    out["instance_id"] = json!(id.canonical());
    Ok(out)
}

async fn handle_schedule_cancel(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let p: ScheduleTargetParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let id = schedule_instance(&p.template_id, &p.key)?;
    let schedule_id = p
        .schedule_id
        .ok_or_else(|| RpcError::invalid_params("'schedule_id' is required"))?;
    let cancelled = state
        .runtime
        .cancel_schedule(&id, &schedule_id)
        .await
        .map_err(|e| RpcError::internal(e.to_string()))?;
    Ok(json!({ "schedule_id": schedule_id, "cancelled": cancelled }))
}

#[derive(Deserialize)]
struct SubagentParams {
    template_id: String,
    key: String,
    #[serde(default)]
    subagent_id: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

impl SubagentParams {
    fn parse(params: Value) -> Result<(Self, InstanceId), RpcError> {
        let p: Self =
            serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
        let id = schedule_instance(&p.template_id, &p.key)?;
        Ok((p, id))
    }

    fn subagent_id(&self) -> Result<&str, RpcError> {
        self.subagent_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| RpcError::invalid_params("'subagent_id' is required"))
    }
}

async fn handle_subagent_list(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let (_, id) = SubagentParams::parse(params)?;
    let subagents = state
        .runtime
        .subagents(&id)
        .await
        .map_err(runtime_rpc_error)?;
    Ok(json!({ "subagents": subagents }))
}

async fn handle_subagent_resume(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let (p, id) = SubagentParams::parse(params)?;
    let result = state
        .runtime
        .resume_subagent(&id, p.subagent_id()?, p.message.clone())
        .await
        .map_err(runtime_rpc_error)?;
    Ok(result.to_tool_json())
}

#[derive(Deserialize)]
struct SubagentAnswerParams {
    template_id: String,
    key: String,
    subagent_id: String,
    interaction_id: String,
    decision: WireResumeDecision,
}

async fn handle_subagent_answer(
    state: &DaemonState,
    session: &ConnSession,
    principal: Option<String>,
    params: Value,
) -> Result<Value, RpcError> {
    let p: SubagentAnswerParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    if matches!(
        p.decision,
        WireResumeDecision::Approve { for_session: true }
    ) {
        return Err(RpcError::invalid_params(
            "a subagent's approval can't grant a tool for the session",
        ));
    }
    let id = schedule_instance(&p.template_id, &p.key)?;
    let result = state
        .runtime
        .answer_subagent_with(
            &id,
            &p.subagent_id,
            &p.interaction_id,
            p.decision.into_kernel(),
            session.answerer(principal, None),
        )
        .await
        .map_err(|e| session_rpc_error(session, e))?;
    Ok(result.to_tool_json())
}

async fn handle_subagent_stop(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let (p, id) = SubagentParams::parse(params)?;
    let subagent_id = p.subagent_id()?;
    let stopped = state
        .runtime
        .stop_subagent(&id, subagent_id)
        .await
        .map_err(runtime_rpc_error)?;
    Ok(json!({ "subagent_id": subagent_id, "stopped": stopped }))
}

async fn handle_subagent_discard(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let (p, id) = SubagentParams::parse(params)?;
    let subagent_id = p.subagent_id()?;
    let discarded = state
        .runtime
        .discard_subagent(&id, subagent_id)
        .await
        .map_err(runtime_rpc_error)?;
    Ok(json!({ "subagent_id": subagent_id, "discarded": discarded }))
}

#[derive(Deserialize)]
struct SetTimezoneParams {
    template_id: String,
    key: String,
    timezone: Option<String>,
}

async fn handle_set_timezone(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let p: SetTimezoneParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let id = schedule_instance(&p.template_id, &p.key)?;
    let timezone = state
        .runtime
        .set_timezone(&id, p.timezone.as_deref())
        .await
        .map_err(runtime_rpc_error)?;
    Ok(json!({ "ok": true, "timezone": timezone }))
}

#[derive(Deserialize)]
struct SetPermissionModeParams {
    template_id: String,
    key: String,
    mode: Option<PermissionMode>,
}

async fn handle_set_permission_mode(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let p: SetPermissionModeParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let id = schedule_instance(&p.template_id, &p.key)?;
    state
        .runtime
        .set_permission_mode(&id, p.mode)
        .await
        .map_err(runtime_rpc_error)?;
    let mode = state
        .runtime
        .permission_mode(&id)
        .await
        .map_err(runtime_rpc_error)?;
    Ok(json!({ "ok": true, "mode": mode }))
}

async fn handle_permission_mode(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let id = InstanceKeyParams::parse(params)?;
    let mode = state
        .runtime
        .permission_mode(&id)
        .await
        .map_err(runtime_rpc_error)?;
    Ok(json!({ "mode": mode }))
}

#[derive(Deserialize)]
struct PermissionRuleParams {
    template_id: String,
    key: String,
    scope: RuleScope,
    rule: String,
}

impl PermissionRuleParams {
    fn parse(params: Value) -> Result<(InstanceId, RuleScope, PermissionRule), RpcError> {
        let p: Self =
            serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
        let id = schedule_instance(&p.template_id, &p.key)?;
        let rule = p.rule.parse().map_err(RpcError::invalid_params)?;
        Ok((id, p.scope, rule))
    }
}

async fn handle_add_permission_rule(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let (id, scope, rule) = PermissionRuleParams::parse(params)?;
    let shown = rule.to_string();
    let added = state
        .runtime
        .add_permission_rule(&id, scope, rule)
        .await
        .map_err(runtime_rpc_error)?;
    Ok(json!({ "ok": true, "added": added, "rule": shown }))
}

async fn handle_remove_permission_rule(
    state: &DaemonState,
    params: Value,
) -> Result<Value, RpcError> {
    let (id, scope, rule) = PermissionRuleParams::parse(params)?;
    let removed = state
        .runtime
        .remove_permission_rule(&id, scope, &rule)
        .await
        .map_err(runtime_rpc_error)?;
    Ok(json!({ "ok": true, "removed": removed }))
}

async fn handle_permission_rules(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let id = InstanceKeyParams::parse(params)?;
    let rules = state
        .runtime
        .permission_rules(&id)
        .await
        .map_err(runtime_rpc_error)?;
    Ok(json!({ "rules": rules }))
}

#[derive(Deserialize)]
struct SuggestRuleParams {
    template_id: String,
    key: String,
    tool_name: String,
    #[serde(default)]
    args: Value,
    #[serde(default)]
    interaction_id: Option<String>,
}

async fn handle_suggest_rule(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let p: SuggestRuleParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let id = schedule_instance(&p.template_id, &p.key)?;
    let interaction = borril_kernel::PendingInteraction {
        interaction_id: p.interaction_id.unwrap_or_default(),
        kind: "tool_approval".into(),
        prompt: String::new(),
        payload: json!({ "tool_name": p.tool_name, "args": p.args }),
        on_steer: borril_kernel::OnSteerPolicy::Keep,
    };
    let rule = state.runtime.suggested_rule(&id, &interaction).await;
    Ok(json!({ "rule": rule }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SwitchModelParams {
    template_id: String,
    key: String,
    model: String,
    #[serde(default)]
    effort: Option<ReasoningEffort>,
    #[serde(default)]
    confirm: Option<Confirmation>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResetModelParams {
    template_id: String,
    key: String,
    #[serde(default)]
    confirm: Option<Confirmation>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetReasoningEffortParams {
    template_id: String,
    key: String,
    effort: ReasoningEffort,
}

async fn handle_model_status(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let id = InstanceKeyParams::parse(params)?;
    let status = state
        .runtime
        .model_status(&id)
        .await
        .map_err(runtime_rpc_error)?;
    serde_json::to_value(status).map_err(|e| RpcError::internal(e.to_string()))
}

async fn handle_switch_model(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let p: SwitchModelParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let id = schedule_instance(&p.template_id, &p.key)?;
    let switch = match &p.confirm {
        Some(confirm) => {
            state
                .runtime
                .switch_model_confirmed(&id, &p.model, p.effort, confirm)
                .await
        }
        None => state.runtime.switch_model(&id, &p.model, p.effort).await,
    }
    .map_err(runtime_rpc_error)?;
    serde_json::to_value(switch).map_err(|e| RpcError::internal(e.to_string()))
}

async fn handle_set_reasoning_effort(
    state: &DaemonState,
    params: Value,
) -> Result<Value, RpcError> {
    let p: SetReasoningEffortParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let id = schedule_instance(&p.template_id, &p.key)?;
    let switch = state
        .runtime
        .set_reasoning_effort(&id, p.effort)
        .await
        .map_err(runtime_rpc_error)?;
    serde_json::to_value(switch).map_err(|e| RpcError::internal(e.to_string()))
}

async fn handle_reset_model(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let p: ResetModelParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let id = schedule_instance(&p.template_id, &p.key)?;
    let switch = match &p.confirm {
        Some(confirm) => state.runtime.reset_model_confirmed(&id, confirm).await,
        None => state.runtime.reset_model(&id).await,
    }
    .map_err(runtime_rpc_error)?;
    serde_json::to_value(switch).map_err(|e| RpcError::internal(e.to_string()))
}

#[derive(Deserialize)]
struct SetTemplatePermissionModeParams {
    template_id: String,
    mode: PermissionMode,
    #[serde(default)]
    judge_model: Option<String>,
}

async fn handle_set_template_permission_mode(
    state: &DaemonState,
    params: Value,
) -> Result<Value, RpcError> {
    let p: SetTemplatePermissionModeParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let judge = p
        .judge_model
        .as_deref()
        .map(|spec| parse_provider_model(spec, None))
        .transpose()?;
    state
        .runtime
        .check_template_permissions(&p.template_id, Some(p.mode), judge.as_ref())
        .await
        .map_err(runtime_rpc_error)?;
    state
        .runtime
        .set_template_permission_mode(&p.template_id, p.mode)
        .map_err(runtime_rpc_error)?;
    state
        .runtime
        .set_template_judge_model(&p.template_id, judge)
        .await
        .map_err(runtime_rpc_error)?;
    Ok(json!({ "ok": true, "mode": p.mode }))
}

#[derive(Deserialize)]
struct TemplateIdParams {
    template_id: String,
}

fn handle_template_permission_mode(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let p: TemplateIdParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let template = state.runtime.template_permissions(&p.template_id);
    Ok(json!({
        "mode": template.mode,
        "judge_model": template.judge.map(|m| format!("{}/{}", m.provider, m.model)),
    }))
}

#[derive(Deserialize)]
struct InstanceKeyParams {
    template_id: String,
    key: String,
}

impl InstanceKeyParams {
    fn parse(params: Value) -> Result<InstanceId, RpcError> {
        let p: Self =
            serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
        schedule_instance(&p.template_id, &p.key)
    }
}

async fn handle_instance_delete(
    state: &DaemonState,
    session: &ConnSession,
    params: Value,
) -> Result<Value, RpcError> {
    refuse_client_off_attach(
        session,
        "method 'instance.delete'",
        "deletes",
        "instance.delete",
    )?;
    let id = InstanceKeyParams::parse(params)?;
    let deletion = state
        .runtime
        .delete_instance(&id)
        .await
        .map_err(runtime_rpc_error)?;
    serde_json::to_value(&deletion).map_err(|e| RpcError::internal(e.to_string()))
}

#[derive(Deserialize)]
struct DeleteKeyParams {
    key: String,
}

async fn handle_instance_delete_key(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let p: DeleteKeyParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    if p.key.is_empty() {
        return Err(RpcError::invalid_params("'key' must be non-empty"));
    }
    let deleted = state
        .runtime
        .delete_key(&p.key)
        .await
        .map_err(runtime_rpc_error)?;
    Ok(json!({ "key": p.key, "deleted": deleted }))
}

#[derive(Deserialize)]
struct DeleteAgentParams {
    agent: String,
}

async fn handle_agent_delete(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let p: DeleteAgentParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    if p.agent.is_empty() {
        return Err(RpcError::invalid_params("'agent' must be non-empty"));
    }
    let deleted = state
        .runtime
        .delete_agent(&p.agent)
        .await
        .map_err(runtime_rpc_error)?;
    Ok(json!({ "agent": p.agent, "deleted": deleted }))
}

#[derive(Deserialize)]
struct DailySpendCapParams {
    key: String,
    cap_microdollars: Option<Limit<u64>>,
}

#[derive(Deserialize)]
struct UserDailySpendParams {
    key: String,
}

fn daily_spend_json(spend: borril_runtime::DailySpend) -> Value {
    json!({
        "key": spend.key,
        "spent_microdollars": spend.spent_microdollars,
        "cap_microdollars": spend.cap_microdollars,
        "cap_source": spend.cap_source.to_string(),
        "limit_reached": spend.limit_reached(),
        "resets_in_ms": spend.resets_in_ms,
    })
}

async fn handle_user_daily_spend(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let p: UserDailySpendParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let spend = state
        .runtime
        .daily_spend(&p.key)
        .await
        .map_err(runtime_rpc_error)?;
    Ok(daily_spend_json(spend))
}

async fn handle_user_set_daily_spend_cap(
    state: &DaemonState,
    params: Value,
) -> Result<Value, RpcError> {
    let p: DailySpendCapParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    state
        .runtime
        .set_daily_spend_cap(&p.key, p.cap_microdollars)
        .await
        .map_err(runtime_rpc_error)?;
    let spend = state
        .runtime
        .daily_spend(&p.key)
        .await
        .map_err(runtime_rpc_error)?;
    Ok(daily_spend_json(spend))
}

async fn handle_instance_export(
    state: &DaemonState,
    session: &ConnSession,
    params: Value,
) -> Result<Value, RpcError> {
    let id = InstanceKeyParams::parse(params)?;
    let mut export = state
        .runtime
        .export_instance(&id)
        .await
        .map_err(runtime_rpc_error)?;
    if session.role() != PeerRole::Host
        && let Some(export) = export.as_mut()
    {
        state.runtime.redact_export(export);
    }
    Ok(json!({ "instance_id": id.canonical(), "export": export }))
}

#[derive(Deserialize)]
struct SteerParams {
    instance_id: String,
    content: String,
    #[serde(default, rename = "deliver")]
    _deliver: Option<Deliver>,
    #[serde(default, rename = "stream_id")]
    _stream_id: Option<String>,
}

async fn handle_steer(
    state: &DaemonState,
    session: &ConnSession,
    principal: Option<String>,
    params: Value,
) -> Result<Value, RpcError> {
    let p: SteerParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let id = parse_instance_id(&p.instance_id).map_err(RpcError::invalid_params)?;
    let applied = state
        .runtime
        .steer_from(&id, p.content, session.origin(principal))
        .await
        .map_err(|e| RpcError::internal(e.to_string()))?;
    Ok(json!({
        "action": if applied { "queued" } else { "not_applied" },
        "applied": applied,
    }))
}

#[derive(Deserialize)]
struct CompactParams {
    template_id: String,
    key: String,
    #[serde(default)]
    instructions: Option<String>,
}

async fn handle_instance_compact(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let p: CompactParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let id = schedule_instance(&p.template_id, &p.key)?;
    let report = state
        .runtime
        .compact(&id, p.instructions)
        .await
        .map_err(runtime_rpc_error)?;
    serde_json::to_value(&report).map_err(|e| RpcError::internal(e.to_string()))
}

#[derive(Deserialize)]
struct UndoParams {
    instance_id: String,
    #[serde(default = "default_undo_turns")]
    turns: u32,
}

fn default_undo_turns() -> u32 {
    1
}

async fn handle_instance_undo(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let p: UndoParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let id = parse_instance_id(&p.instance_id).map_err(RpcError::invalid_params)?;
    let report = state
        .runtime
        .undo(&id, p.turns)
        .await
        .map_err(runtime_rpc_error)?;
    serde_json::to_value(&report).map_err(|e| RpcError::internal(e.to_string()))
}

async fn handle_instance_redo(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let id = InstanceIdParams::parse(params)?;
    let report = state.runtime.redo(&id).await.map_err(runtime_rpc_error)?;
    serde_json::to_value(&report).map_err(|e| RpcError::internal(e.to_string()))
}

async fn handle_instance_checkpoints(
    state: &DaemonState,
    params: Value,
) -> Result<Value, RpcError> {
    let id = InstanceIdParams::parse(params)?;
    let checkpoints = state
        .runtime
        .list_checkpoints(&id)
        .await
        .map_err(runtime_rpc_error)?;
    Ok(json!({ "checkpoints": checkpoints }))
}

#[derive(Deserialize)]
struct RestoreFilesParams {
    instance_id: String,
    #[serde(flatten)]
    request: borril_runtime::RestoreRequest,
}

async fn handle_instance_restore_files(
    state: &DaemonState,
    params: Value,
) -> Result<Value, RpcError> {
    let p: RestoreFilesParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let id = parse_instance_id(&p.instance_id).map_err(RpcError::invalid_params)?;
    let plan = state
        .runtime
        .restore_files(&id, p.request)
        .await
        .map_err(runtime_rpc_error)?;
    serde_json::to_value(&plan).map_err(|e| RpcError::internal(e.to_string()))
}

#[derive(Deserialize)]
struct InstanceIdParams {
    instance_id: String,
}

impl InstanceIdParams {
    fn parse(params: Value) -> Result<InstanceId, RpcError> {
        let p: Self =
            serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
        parse_instance_id(&p.instance_id).map_err(RpcError::invalid_params)
    }
}

#[derive(Deserialize)]
struct EditParams {
    instance_id: String,
    turn_id: String,
    port_id: String,
    payload: Value,
    #[serde(default)]
    attachments: Vec<ContentPart>,
    #[serde(default)]
    host_truth: Option<Value>,
    #[serde(default = "default_true")]
    subscribe_deltas: bool,
    #[serde(default)]
    stream_id: Option<String>,
    #[serde(default)]
    deliver: Option<Deliver>,
}

async fn handle_instance_edit(
    state: &Arc<DaemonState>,
    session: &ConnSession,
    principal: Option<String>,
    params: Value,
) -> (Result<Value, RpcError>, Option<PostReplyForward>) {
    let p: EditParams = match serde_json::from_value(params) {
        Ok(v) => v,
        Err(e) => return (Err(RpcError::invalid_params(e.to_string())), None),
    };
    let id = match parse_instance_id(&p.instance_id) {
        Ok(v) => v,
        Err(e) => return (Err(RpcError::invalid_params(e)), None),
    };
    let followed = if delivers_to_caller(session, p.deliver, p.stream_id.as_deref()) {
        Some(state.follow_with_durable_seq(&id).await)
    } else {
        None
    };
    let handle = match state
        .runtime
        .edit_from(
            &id,
            &p.turn_id,
            p.port_id,
            p.payload,
            p.attachments,
            p.host_truth,
            session.origin(principal),
        )
        .await
    {
        Ok(h) => h,
        Err(e) => return (Err(runtime_rpc_error(e)), None),
    };
    let reply = json!({
        "turn_id": handle.dispatch.turn_id,
        "undone": handle.undone,
    });
    let Some((fanout_rx, initial_durable_seq)) = followed else {
        return (Ok(reply), None);
    };
    let fwd = PostReplyForward::live(
        session.conn_id,
        p.stream_id,
        &id,
        Some(handle.dispatch.turn_id),
        p.subscribe_deltas,
        fanout_rx,
        initial_durable_seq,
    );
    (Ok(reply), Some(fwd))
}

#[derive(Deserialize)]
struct CancelParams {
    instance_id: String,
    #[serde(default)]
    scope: WireCancelScope,
    #[serde(default)]
    turn_id: Option<String>,
}

#[derive(Deserialize, Default, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum WireCancelScope {
    #[default]
    Turn,
    #[serde(alias = "Tree")]
    Tree,
}

async fn handle_cancel(
    state: &DaemonState,
    session: &ConnSession,
    params: Value,
) -> Result<Value, RpcError> {
    let p: CancelParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let id = parse_instance_id(&p.instance_id).map_err(RpcError::invalid_params)?;
    let scope = match p.scope {
        WireCancelScope::Tree => CancelScope::Tree,
        WireCancelScope::Turn => CancelScope::Turn,
    };
    if session.speaks("0.16") {
        let cancelled = match &p.turn_id {
            Some(turn_id) => {
                let cancelled = state
                    .runtime
                    .cancel_turn(&id, turn_id, scope)
                    .await
                    .map_err(runtime_rpc_error)?;
                if cancelled {
                    state.hub.cancel_hook_calls(&id.canonical(), Some(turn_id));
                }
                return Ok(json!({ "cancelled": cancelled, "turn_id": turn_id }));
            }
            None => state
                .runtime
                .inspect(&id)
                .await
                .map_err(runtime_rpc_error)?
                .and_then(|info| {
                    info.active_turn
                        .map(|turn| turn.turn_id)
                        .or_else(|| info.suspended_interaction.is_some().then(String::new))
                }),
        };
        state.hub.cancel_hook_calls(&id.canonical(), None);
        state.runtime.cancel(&id, scope).await;
        return Ok(json!({
            "cancelled": cancelled.is_some(),
            "turn_id": cancelled.filter(|turn| !turn.is_empty()),
        }));
    }
    state.hub.cancel_hook_calls(&id.canonical(), None);
    let was_resident = state.runtime.is_resident(&id).await;
    state.runtime.cancel(&id, scope).await;
    Ok(json!({
        "status": if was_resident { "cancelling" } else { "idle" }
    }))
}

#[derive(Deserialize)]
struct ResumeParams {
    instance_id: String,
    interaction_id: String,
    decision: WireResumeDecision,
    #[serde(default = "default_true")]
    subscribe_deltas: bool,
    #[serde(default)]
    stream_id: Option<String>,
    #[serde(default)]
    idempotency_key: Option<String>,
    #[serde(default)]
    deliver: Option<Deliver>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum WireResumeDecision {
    Approve {
        #[serde(default)]
        for_session: bool,
    },
    ApprovePlan {
        #[serde(default)]
        mode: Option<PermissionMode>,
    },
    Edit {
        edited_args: Value,
    },
    Reject {
        #[serde(default = "default_denial_source")]
        source: String,
        #[serde(default)]
        reason: String,
    },
    Answer {
        answers: Vec<DialogAnswer>,
    },
}

fn default_denial_source() -> String {
    "user".into()
}

impl WireResumeDecision {
    fn into_kernel(self) -> ResumeDecision {
        match self {
            Self::Approve { .. } | Self::ApprovePlan { .. } => ResumeDecision::Approve,
            Self::Edit { edited_args } => ResumeDecision::Edit {
                new_args: edited_args,
            },
            Self::Reject { source, reason } => ResumeDecision::Reject {
                source: if source.eq_ignore_ascii_case("policy") {
                    DenialSource::Policy
                } else {
                    DenialSource::User
                },
                reason,
            },
            Self::Answer { answers } => ResumeDecision::Answer { answers },
        }
    }
}

async fn handle_resume(
    state: &Arc<DaemonState>,
    session: &ConnSession,
    principal: Option<String>,
    params: Value,
) -> (Result<Value, RpcError>, Option<PostReplyForward>) {
    let conn_id = session.conn_id;
    let p: ResumeParams = match serde_json::from_value(params) {
        Ok(v) => v,
        Err(e) => return (Err(RpcError::invalid_params(e.to_string())), None),
    };
    let id = match parse_instance_id(&p.instance_id) {
        Ok(v) => v,
        Err(e) => return (Err(RpcError::invalid_params(e)), None),
    };
    let answerer = session.answerer(principal, p.idempotency_key.clone());
    let plan_mode = match &p.decision {
        WireResumeDecision::ApprovePlan { mode } => Some(*mode),
        _ => None,
    };
    let answers = match &p.decision {
        WireResumeDecision::Answer { answers } => Some(answers.clone()),
        _ => None,
    };
    let for_session = matches!(
        p.decision,
        WireResumeDecision::Approve { for_session: true }
    );
    let decision = p.decision.into_kernel();

    let followed = if delivers_to_caller(session, p.deliver, p.stream_id.as_deref()) {
        Some(state.follow_with_durable_seq(&id).await)
    } else {
        None
    };

    let resumed = match (answers, plan_mode) {
        (Some(answers), _) => {
            state
                .runtime
                .answer_with(&id, p.interaction_id, answers, answerer)
                .await
        }
        (None, Some(mode)) => {
            state
                .runtime
                .approve_plan_with(&id, p.interaction_id, mode, answerer)
                .await
        }
        (None, None) if for_session => {
            state
                .runtime
                .resume_for_session_with(&id, p.interaction_id, answerer)
                .await
        }
        (None, None) => {
            state
                .runtime
                .resume_with(&id, p.interaction_id, decision, answerer)
                .await
        }
    };
    let handle = match resumed {
        Ok(h) => h,
        Err(e) => return (Err(session_rpc_error(session, e)), None),
    };

    let filter = if handle.turn_id.is_empty() {
        None
    } else {
        Some(handle.turn_id.clone())
    };
    let reply = if session.speaks("0.16") {
        json!({ "turn_id": handle.turn_id, "replayed": handle.replayed })
    } else {
        json!({ "ok": true, "turn_id": handle.turn_id })
    };
    if handle.replayed {
        return (Ok(reply), None);
    }
    let Some((fanout_rx, initial_durable_seq)) = followed else {
        return (Ok(reply), None);
    };
    let fwd = PostReplyForward::live(
        conn_id,
        p.stream_id,
        &id,
        filter,
        p.subscribe_deltas,
        fanout_rx,
        initial_durable_seq,
    );
    (Ok(reply), Some(fwd))
}

#[derive(Deserialize)]
struct SubscribeParams {
    instance_id: String,
    #[serde(default)]
    after_seq: u64,
    #[serde(default)]
    turn_id: Option<String>,
    #[serde(default = "default_true")]
    subscribe_deltas: bool,
    #[serde(default)]
    until_terminal: bool,
    #[serde(default)]
    stream_id: Option<String>,
}

async fn handle_subscribe(
    state: &Arc<DaemonState>,
    session: &ConnSession,
    params: Value,
) -> (Result<Value, RpcError>, Option<PostReplyForward>) {
    let conn_id = session.conn_id;
    let p: SubscribeParams = match serde_json::from_value(params) {
        Ok(v) => v,
        Err(e) => return (Err(RpcError::invalid_params(e.to_string())), None),
    };
    let id = match parse_instance_id(&p.instance_id) {
        Ok(v) => v,
        Err(e) => return (Err(RpcError::invalid_params(e)), None),
    };

    let checked = session.speaks(CURSOR_VERSION);
    let bounds = if checked {
        let bounds = match CursorBounds::of(state, &id).await {
            Ok(bounds) => bounds,
            Err(e) => return (Err(e), None),
        };
        if let Err(e) = bounds.check(p.after_seq) {
            return (Err(e), None);
        }
        Some(bounds)
    } else {
        None
    };
    let (fanout_rx, info) = state.follow_and_inspect(&id).await;
    let latest_seq = info.latest_seq;
    let active_turn_id = info.active_turn_id;

    let sub_cancel = CancellationToken::new();
    let subscription_id = state
        .register_subscription(conn_id, "sub", sub_cancel.clone())
        .await;

    let mut reply = json!({
        "ok": true,
        "subscription_id": subscription_id,
        "instance_id": id.canonical(),
        "after_seq": p.after_seq,
        "latest_seq": latest_seq,
        "active_turn_id": active_turn_id,
    });
    if let Some(bounds) = bounds {
        reply["latest_seq"] = json!(latest_seq.max(bounds.latest_seq));
        reply["oldest_seq"] = json!(bounds.oldest_seq);
        reply["active_turn"] = info
            .active_turn
            .as_ref()
            .map_or(Value::Null, active_turn_snapshot);
    }

    let fwd = PostReplyForward::Subscribe {
        conn_id,
        stream_id: p.stream_id,
        subscription_id,
        instance_id: id.canonical(),
        template_id: id.template_id,
        after_seq: p.after_seq.min(MAX_STORED_SEQ),
        filter_turn_id: p.turn_id,
        subscribe_deltas: p.subscribe_deltas,
        until_terminal: p.until_terminal,
        fanout_rx,
        sub_cancel,
        check_cursor: checked,
    };
    (Ok(reply), Some(fwd))
}

#[derive(Deserialize)]
struct UnsubscribeParams {
    subscription_id: String,
}

async fn handle_unsubscribe(
    state: &DaemonState,
    conn_id: u64,
    params: Value,
) -> Result<Value, RpcError> {
    let p: UnsubscribeParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let mut map = state.subscriptions.write().await;
    let removed = if let Some((owner_cid, _)) = map.get(&p.subscription_id)
        && *owner_cid == conn_id
    {
        if let Some((_, tok)) = map.remove(&p.subscription_id) {
            tok.cancel();
        }
        true
    } else {
        false
    };
    Ok(json!({ "ok": true, "removed": removed }))
}

#[derive(Deserialize)]
struct WatchParams {
    instance_id: String,
}

async fn handle_watch(
    state: &Arc<DaemonState>,
    session: &ConnSession,
    params: Value,
) -> (Result<Value, RpcError>, Option<PostReplyForward>) {
    let p: WatchParams = match serde_json::from_value(params) {
        Ok(v) => v,
        Err(e) => return (Err(RpcError::invalid_params(e.to_string())), None),
    };
    let id = match parse_instance_id(&p.instance_id) {
        Ok(v) => v,
        Err(e) => return (Err(RpcError::invalid_params(e)), None),
    };
    let (fanout_rx, info) = state.follow_and_inspect(&id).await;
    let cancel = CancellationToken::new();
    let watch_id = state
        .register_subscription(session.conn_id, "watch", cancel.clone())
        .await;
    let reply = json!({
        "watch_id": watch_id,
        "instance_id": id.canonical(),
        "latest_seq": info.latest_seq,
        "active_turn_id": info.active_turn_id,
        "suspended_interaction": info.suspended_interaction,
    });
    (
        Ok(reply),
        Some(PostReplyForward::Watch {
            conn_id: session.conn_id,
            watch_id,
            instance_id: id.canonical(),
            fanout_rx,
            cancel,
            previous_shapes: !session.speaks("0.16"),
        }),
    )
}

#[derive(Deserialize)]
struct ForkParams {
    source_instance_id: String,
    target_instance_id: String,
}

async fn handle_fork(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let p: ForkParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let src = parse_instance_id(&p.source_instance_id).map_err(RpcError::invalid_params)?;
    let dst = parse_instance_id(&p.target_instance_id).map_err(RpcError::invalid_params)?;
    state
        .runtime
        .fork(&src, &dst)
        .await
        .map_err(runtime_rpc_error)?;
    Ok(json!({ "ok": true }))
}

#[derive(Deserialize)]
struct EventsSinceParams {
    instance_id: String,
    #[serde(default)]
    after_seq: u64,
    #[serde(default = "default_events_limit")]
    limit: usize,
}

fn default_events_limit() -> usize {
    100
}

/// The protocol version from which cursors are checked and replies report `oldest_seq`.
const CURSOR_VERSION: &str = "0.16";

/// The largest event number the stores can hold.
const MAX_STORED_SEQ: u64 = i64::MAX as u64;

/// Where an instance's stored events start and end, to check a cursor against.
struct CursorBounds {
    latest_seq: u64,
    oldest_seq: u64,
    first_seq: Option<u64>,
}

impl CursorBounds {
    async fn of(state: &DaemonState, id: &InstanceId) -> Result<Self, RpcError> {
        let info = state
            .runtime
            .inspect(id)
            .await
            .map_err(|e| RpcError::internal(e.to_string()))?;
        Ok(match info {
            Some(info) => Self {
                latest_seq: info.latest_event_seq,
                oldest_seq: info.oldest_event_seq.max(1),
                first_seq: Some(info.first_event_seq.max(1)),
            },
            None => Self {
                latest_seq: 0,
                oldest_seq: 1,
                first_seq: None,
            },
        })
    }

    fn pruned_after(&self, cursor: u64) -> bool {
        let next_seq = cursor.saturating_add(1);
        cursor > 0
            && self.first_seq.is_some_and(|first| first <= next_seq)
            && next_seq < self.oldest_seq
    }

    fn check(&self, after_seq: u64) -> Result<(), RpcError> {
        let data = json!({
            "after_seq": after_seq,
            "latest_seq": self.latest_seq,
            "oldest_seq": self.oldest_seq,
        });
        let next_seq = after_seq.saturating_add(1);
        let before_first = self.first_seq.is_none_or(|first| next_seq < first);
        if after_seq > 0 && (before_first || next_seq < self.oldest_seq) {
            return Err(RpcError::cursor_expired(
                format!(
                    "cursor {after_seq} is from events that are no longer stored; resync from history"
                ),
                data,
            ));
        }
        if after_seq > self.latest_seq {
            return Err(RpcError::cursor_invalid(
                format!(
                    "cursor {after_seq} is past the newest stored event {}",
                    self.latest_seq
                ),
                data,
            ));
        }
        Ok(())
    }
}

async fn handle_events_since(
    state: &DaemonState,
    session: &ConnSession,
    params: Value,
) -> Result<Value, RpcError> {
    let p: EventsSinceParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let id = parse_instance_id(&p.instance_id).map_err(RpcError::invalid_params)?;
    let limit = p.limit.clamp(1, MAX_LIST_LIMIT);
    let checked = session.speaks(CURSOR_VERSION);
    let bounds = if checked {
        let bounds = CursorBounds::of(state, &id).await?;
        bounds.check(p.after_seq)?;
        Some(bounds)
    } else {
        None
    };
    let events = state
        .runtime
        .events_since(&id, p.after_seq.min(MAX_STORED_SEQ), limit)
        .await
        .map_err(|e| RpcError::internal(e.to_string()))?;
    let bounds = match bounds {
        Some(_) => {
            let after_read = CursorBounds::of(state, &id).await?;
            after_read.check(p.after_seq)?;
            Some(after_read)
        }
        None => None,
    };
    let page_end = events.last().map(|e| e.event_seq).unwrap_or(p.after_seq);
    let events: Vec<Value> = if bounds.is_some() {
        let model_info = state.runtime.template_primary_model(&id.template_id).await;
        events
            .into_iter()
            .map(|record| durable_record(record, model_info.as_ref(), state.runtime.pricing()))
            .collect()
    } else {
        events
            .into_iter()
            .filter(|record| !matches!(record.event, HostEvent::InteractionAnswered { .. }))
            .map(|record| {
                let proactive = is_proactive_host_event(&record.event);
                let mut out = json!(record);
                if proactive {
                    out["proactive"] = json!(true);
                }
                out
            })
            .collect()
    };
    Ok(match bounds {
        Some(bounds) => json!({
            "events": events,
            "latest_seq": bounds.latest_seq.max(page_end),
            "oldest_seq": bounds.oldest_seq,
        }),
        None => json!({
            "events": events,
            "latest_seq": page_end,
        }),
    })
}

#[derive(Deserialize)]
struct InspectParams {
    instance_id: String,
}

async fn handle_inspect(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let p: InspectParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let id = parse_instance_id(&p.instance_id).map_err(RpcError::invalid_params)?;
    let info = state
        .runtime
        .inspect(&id)
        .await
        .map_err(|e| RpcError::internal(e.to_string()))?;
    let per_inst_subs = state.runtime.active_subagent_count_for(&id);
    let internal = |e: RuntimeError| RpcError::internal(e.to_string());
    Ok(json!({
        "found": info.is_some(),
        "instance": info,
        "active_subagents": per_inst_subs,
        "pending_messages": state.runtime.pending_messages(&id).await.map_err(internal)?,
        "blocked": state.runtime.blocked(&id).await.map_err(internal)?,
    }))
}

#[derive(Deserialize)]
struct InstanceListParams {
    #[serde(default)]
    template_id: Option<String>,
    #[serde(default)]
    lifecycle: Option<WireLifecycle>,
    #[serde(default)]
    resident_only: bool,
    #[serde(default = "default_events_limit")]
    limit: usize,
    #[serde(default)]
    offset: usize,
    #[serde(default)]
    key: Option<String>,
}

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum WireLifecycle {
    Active,
    Suspended,
    Hibernated,
    Deleting,
}

impl WireLifecycle {
    fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Suspended => "suspended",
            Self::Hibernated => "hibernated",
            Self::Deleting => "deleting",
        }
    }
}

fn optional_params<T: serde::de::DeserializeOwned>(params: Value) -> Result<T, RpcError> {
    let params = if params.is_null() { json!({}) } else { params };
    serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))
}

async fn handle_instance_list(
    state: &DaemonState,
    session: &ConnSession,
    params: Value,
) -> Result<Value, RpcError> {
    let p: InstanceListParams = optional_params(params)?;
    let limit = p.limit.clamp(1, MAX_LIST_LIMIT);
    let rows = state
        .runtime
        .list_instances(
            &InstanceListQuery {
                template_id: p.template_id,
                lifecycle: p.lifecycle.map(|l| l.as_str().to_string()),
                limit,
                offset: p.offset,
                key: p.key,
                scope: session.scope(),
            },
            p.resident_only,
        )
        .await
        .map_err(|e| RpcError::internal(e.to_string()))?;
    Ok(json!({ "instances": rows }))
}

#[derive(Deserialize)]
struct InstanceHistoryParams {
    instance_id: String,
    #[serde(default)]
    after_seq: u64,
    #[serde(default = "default_events_limit")]
    limit: usize,
}

async fn handle_instance_history(
    state: &DaemonState,
    session: &ConnSession,
    params: Value,
) -> Result<Value, RpcError> {
    let role = session.role();
    let p: InstanceHistoryParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let id = parse_instance_id(&p.instance_id).map_err(RpcError::invalid_params)?;
    let limit = p.limit.clamp(1, MAX_LIST_LIMIT);
    let mut entries = state
        .runtime
        .list_frame_entries(&id, p.after_seq.min(MAX_STORED_SEQ), limit)
        .await
        .map_err(|e| RpcError::internal(e.to_string()))?;
    if role != PeerRole::Host {
        state.runtime.redact_user_messages(&mut entries);
    }
    let latest_seq = entries.last().map(|e| e.seq).unwrap_or(p.after_seq);
    let mut entries =
        serde_json::to_value(entries).map_err(|e| RpcError::internal(e.to_string()))?;
    let current = session.speaks("0.16");
    for entry in entries.as_array_mut().into_iter().flatten() {
        if !current {
            if let Some(metadata) = entry.get_mut("metadata").and_then(Value::as_object_mut) {
                metadata.remove("principal");
            }
        } else if let Some(principal) = entry["metadata"].get("principal").cloned() {
            entry["principal"] = principal;
        }
    }
    Ok(json!({
        "entries": entries,
        "latest_seq": latest_seq,
    }))
}

#[derive(Deserialize, Default)]
struct TraceQueryParams {
    #[serde(default)]
    instance_id: Option<String>,
    #[serde(default)]
    root_turn_id: Option<String>,
    #[serde(default)]
    turn_id: Option<String>,
    #[serde(default)]
    event_type: Option<String>,
    #[serde(default)]
    since_ms: Option<u64>,
    #[serde(default)]
    until_ms: Option<u64>,
    #[serde(default)]
    after_id: Option<i64>,
    #[serde(default = "default_events_limit")]
    limit: usize,
}

async fn handle_trace_query(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let p: TraceQueryParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let limit = p.limit.clamp(1, MAX_LIST_LIMIT);
    let traces = state
        .runtime
        .query_traces(&TraceQuery {
            instance_id: p.instance_id,
            root_turn_id: p.root_turn_id,
            turn_id: p.turn_id,
            event_type: p.event_type,
            since_ms: p.since_ms,
            until_ms: p.until_ms,
            after_id: p.after_id,
            limit,
        })
        .await
        .map_err(|e| RpcError::internal(e.to_string()))?;
    let next_after_id = traces.last().map(|t| t.id);
    Ok(json!({
        "traces": traces,
        "next_after_id": next_after_id,
    }))
}

#[derive(Deserialize, Default)]
struct MetricsSummaryParams {
    #[serde(default)]
    instance_id: Option<String>,
    #[serde(default)]
    template_id: Option<String>,
    #[serde(default)]
    root_turn_id: Option<String>,
    #[serde(default)]
    since_ms: Option<u64>,
    #[serde(default)]
    until_ms: Option<u64>,
    #[serde(default)]
    group_by: Option<String>,
}

async fn handle_metrics_summary(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let p: MetricsSummaryParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let summary = state
        .runtime
        .metrics_summary(&MetricsQuery {
            instance_id: p.instance_id,
            template_id: p.template_id,
            root_turn_id: p.root_turn_id,
            since_ms: p.since_ms,
            until_ms: p.until_ms,
            group_by: p.group_by,
        })
        .await
        .map_err(|e| RpcError::internal(e.to_string()))?;
    serde_json::to_value(summary).map_err(|e| RpcError::internal(e.to_string()))
}

#[derive(Deserialize)]
struct ArtifactGetParams {
    artifact_id: String,
    #[serde(default)]
    byte_offset: usize,
    #[serde(default = "default_artifact_max_bytes")]
    max_bytes: usize,
}

fn default_artifact_max_bytes() -> usize {
    1024 * 1024
}

async fn handle_artifact_get(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let p: ArtifactGetParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let loaded = state
        .runtime
        .load_artifact(&p.artifact_id)
        .await
        .map_err(|e| RpcError::internal(e.to_string()))?;
    let Some(art) = loaded else {
        return Ok(json!({ "found": false, "artifact": null }));
    };

    let max_bytes = p.max_bytes.clamp(4, MAX_ARTIFACT_CHUNK_BYTES);
    let total = art.content.len();
    let mut start = p.byte_offset.min(total);
    while start < total && !art.content.is_char_boundary(start) {
        start += 1;
    }
    let mut end = start.saturating_add(max_bytes).min(total);
    while end > start && !art.content.is_char_boundary(end) {
        end -= 1;
    }
    let slice = &art.content[start..end];
    let truncated = end < total;
    Ok(json!({
        "found": true,
        "artifact": {
            "artifact_id": art.artifact_id,
            "instance_id": art.instance_id,
            "turn_id": art.turn_id,
            "bookmark_key": art.bookmark_key,
            "content_type": art.content_type,
            "byte_len": art.byte_len,
            "sha256": art.sha256,
            "content": slice,
            "byte_offset": start,
            "truncated": truncated,
            "next_offset": if truncated { Some(end) } else { None },
            "created_at_ms": art.created_at_ms,
        }
    }))
}

#[derive(Deserialize)]
struct ArtifactListParams {
    instance_id: String,
    #[serde(default)]
    turn_id: Option<String>,
    #[serde(default = "default_events_limit")]
    limit: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NotebookGetParams {
    instance_id: String,
    path: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NotebookPutParams {
    instance_id: String,
    path: String,
    content: String,
    #[serde(default)]
    pinned: bool,
    #[serde(default)]
    expected_rev: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NotebookDeleteParams {
    instance_id: String,
    path: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NotebookListParams {
    instance_id: String,
    #[serde(default)]
    prefix: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NotebookInstanceParams {
    instance_id: String,
}

fn notebook_doc_json(doc: &borril_runtime::NotebookDoc) -> Value {
    json!({
        "instance_id": doc.instance_id,
        "path": doc.path,
        "content": doc.content,
        "byte_len": doc.byte_len,
        "rev": doc.rev,
        "pinned": doc.pinned,
        "last_writer": doc.last_writer.as_str(),
        "created_at_ms": doc.created_at_ms,
        "updated_at_ms": doc.updated_at_ms,
    })
}

fn notebook_entry_json(entry: &borril_runtime::NotebookEntry) -> Value {
    json!({
        "path": entry.path,
        "byte_len": entry.byte_len,
        "rev": entry.rev,
        "pinned": entry.pinned,
        "last_writer": entry.last_writer.as_str(),
        "created_at_ms": entry.created_at_ms,
        "updated_at_ms": entry.updated_at_ms,
    })
}

async fn handle_notebook_get(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let p: NotebookGetParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let id = parse_instance_id(&p.instance_id).map_err(RpcError::invalid_params)?;
    let session = state.runtime.session(&id.template_id, &id.key);
    let doc = session
        .notebook_get(&p.path)
        .await
        .map_err(runtime_rpc_error)?;
    match doc {
        Some(doc) => Ok(json!({ "found": true, "doc": notebook_doc_json(&doc) })),
        None => Ok(json!({ "found": false, "doc": null })),
    }
}

async fn handle_notebook_put(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let p: NotebookPutParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let id = parse_instance_id(&p.instance_id).map_err(RpcError::invalid_params)?;
    let session = state.runtime.session(&id.template_id, &id.key);
    let doc = match p.expected_rev.as_deref() {
        Some(rev) => session
            .notebook_put_if_rev(&p.path, &p.content, p.pinned, rev)
            .await
            .map_err(runtime_rpc_error)?,
        None => session
            .notebook_put(&p.path, &p.content, p.pinned)
            .await
            .map_err(runtime_rpc_error)?,
    };
    Ok(json!({ "doc": notebook_doc_json(&doc) }))
}

async fn handle_notebook_delete(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let p: NotebookDeleteParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let id = parse_instance_id(&p.instance_id).map_err(RpcError::invalid_params)?;
    let session = state.runtime.session(&id.template_id, &id.key);
    let deleted = session
        .notebook_delete(&p.path)
        .await
        .map_err(runtime_rpc_error)?;
    Ok(json!({ "deleted": deleted }))
}

async fn handle_notebook_list(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let p: NotebookListParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let id = parse_instance_id(&p.instance_id).map_err(RpcError::invalid_params)?;
    let session = state.runtime.session(&id.template_id, &id.key);
    let entries = session
        .notebook_list(p.prefix.as_deref())
        .await
        .map_err(runtime_rpc_error)?;
    Ok(json!({
        "entries": entries.iter().map(notebook_entry_json).collect::<Vec<_>>(),
    }))
}

async fn handle_notebook_pinned(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let p: NotebookInstanceParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let id = parse_instance_id(&p.instance_id).map_err(RpcError::invalid_params)?;
    let session = state.runtime.session(&id.template_id, &id.key);
    let docs = session.notebook_pinned().await.map_err(runtime_rpc_error)?;
    Ok(json!({
        "docs": docs.iter().map(notebook_doc_json).collect::<Vec<_>>(),
    }))
}

async fn handle_notebook_usage(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let p: NotebookInstanceParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let id = parse_instance_id(&p.instance_id).map_err(RpcError::invalid_params)?;
    let session = state.runtime.session(&id.template_id, &id.key);
    let usage = session.notebook_usage().await.map_err(runtime_rpc_error)?;
    Ok(json!({
        "file_count": usage.file_count,
        "total_bytes": usage.total_bytes,
    }))
}

#[derive(Deserialize)]
struct ToolReceiptParams {
    call_id: String,
    content: Value,
}

async fn handle_tool_receipt(
    state: &DaemonState,
    conn_id: u64,
    params: Value,
) -> Result<Value, RpcError> {
    let p: ToolReceiptParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let receipts = state
        .hub
        .open_call_receipts(conn_id, &p.call_id)
        .ok_or_else(|| {
            RpcError::validation(format!(
                "this connection has no open tool call '{}': the call has ended, or another connection serves it",
                p.call_id
            ))
        })?;
    receipts.record(p.content).await.map_err(|e| match e {
        ReceiptError::CallEnded | ReceiptError::Cancelled => RpcError::validation(e.to_string()),
        ReceiptError::Store(_) => RpcError::internal(e.to_string()),
    })?;
    Ok(json!({ "ok": true }))
}

async fn handle_artifact_list(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let p: ArtifactListParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let id = parse_instance_id(&p.instance_id).map_err(RpcError::invalid_params)?;
    let limit = p.limit.clamp(1, MAX_LIST_LIMIT);
    let list = state
        .runtime
        .list_artifacts(&id, p.turn_id.as_deref(), limit)
        .await
        .map_err(|e| RpcError::internal(e.to_string()))?;
    Ok(json!({ "artifacts": list }))
}

#[derive(Deserialize)]
struct BusSendParams {
    from_instance_id: String,
    target_instance_id: String,
    port_id: String,
    payload: Value,
}

async fn handle_bus_send(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let p: BusSendParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let from = parse_instance_id(&p.from_instance_id).map_err(RpcError::invalid_params)?;
    let target = parse_instance_id(&p.target_instance_id).map_err(RpcError::invalid_params)?;
    let turn_id = state
        .runtime
        .send_bus_message(&from, &target, p.port_id, p.payload)
        .await
        .map_err(runtime_rpc_error)?;
    Ok(json!({ "turn_id": turn_id }))
}

#[derive(Deserialize)]
struct VaultRecallParams {
    instance_id: String,
    query: String,
    #[serde(default = "default_vault_limit")]
    limit: usize,
}

fn default_vault_limit() -> usize {
    10
}

async fn handle_vault_insert(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let entry: VaultEntry =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    state
        .runtime
        .vault_insert(&entry)
        .await
        .map_err(runtime_rpc_error)?;
    Ok(json!({ "ok": true, "id": entry.id }))
}

async fn handle_vault_recall(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let p: VaultRecallParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let id = parse_instance_id(&p.instance_id).map_err(RpcError::invalid_params)?;
    let limit = p.limit.clamp(1, MAX_LIST_LIMIT);
    let entries = state
        .runtime
        .vault_recall(&id, &p.query, limit)
        .await
        .map_err(|e| RpcError::internal(e.to_string()))?;
    Ok(json!({ "entries": entries }))
}

#[derive(Deserialize)]
struct VaultCitationParams {
    entry_id: String,
}

async fn handle_vault_record_citation(
    state: &DaemonState,
    params: Value,
) -> Result<Value, RpcError> {
    let p: VaultCitationParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    state
        .runtime
        .vault_record_citation(&p.entry_id)
        .await
        .map_err(|e| RpcError::internal(e.to_string()))?;
    Ok(json!({ "ok": true }))
}

enum RawStreamItem {
    Delta(TextDeltaEvent),
    Host(SequencedHostEvent),
    Agent(SequencedAgentEvent),
    DeltaLagged(u64),
    HostLagged(u64),
    AgentLagged(u64),
    Closed,
}

struct LagAwareReader {
    sub: EventSubscription,
    buffered_host: Option<SequencedHostEvent>,
    buffered_delta: Option<TextDeltaEvent>,
    buffered_agent: Option<SequencedAgentEvent>,
    host_closed: bool,
    delta_closed: bool,
    agent_closed: bool,
}

enum Arrival<T> {
    Item(T),
    Lagged(u64),
    Closed,
}

fn arrival<T: Clone>(res: Result<T, event_channel::RecvError>) -> Arrival<T> {
    match res {
        Ok(item) => Arrival::Item(item),
        Err(event_channel::RecvError::Lagged(skipped)) => Arrival::Lagged(skipped),
        Err(event_channel::RecvError::Closed) => Arrival::Closed,
    }
}

fn try_arrival<T: Clone>(rx: &mut event_channel::Receiver<T>) -> Option<Arrival<T>> {
    match rx.try_recv() {
        Ok(item) => Some(Arrival::Item(item)),
        Err(event_channel::TryRecvError::Lagged(skipped)) => Some(Arrival::Lagged(skipped)),
        Err(event_channel::TryRecvError::Closed) => Some(Arrival::Closed),
        Err(event_channel::TryRecvError::Empty) => None,
    }
}

impl LagAwareReader {
    fn new(sub: EventSubscription) -> Self {
        Self {
            sub,
            buffered_host: None,
            buffered_delta: None,
            buffered_agent: None,
            host_closed: false,
            delta_closed: false,
            agent_closed: false,
        }
    }

    fn accept_delta(&mut self, a: Arrival<TextDeltaEvent>) -> Option<RawStreamItem> {
        match a {
            Arrival::Item(d) => self.buffered_delta = Some(d),
            Arrival::Lagged(skipped) => return Some(RawStreamItem::DeltaLagged(skipped)),
            Arrival::Closed => self.delta_closed = true,
        }
        None
    }

    fn accept_host(&mut self, a: Arrival<SequencedHostEvent>) -> Option<RawStreamItem> {
        match a {
            Arrival::Item(h) => self.buffered_host = Some(h),
            Arrival::Lagged(skipped) => return Some(RawStreamItem::HostLagged(skipped)),
            Arrival::Closed => self.host_closed = true,
        }
        None
    }

    fn accept_agent(&mut self, a: Arrival<SequencedAgentEvent>) -> Option<RawStreamItem> {
        match a {
            Arrival::Item(e) => self.buffered_agent = Some(e),
            Arrival::Lagged(skipped) => return Some(RawStreamItem::AgentLagged(skipped)),
            Arrival::Closed => self.agent_closed = true,
        }
        None
    }

    fn pop_earliest(&mut self) -> Option<RawStreamItem> {
        let delta = self.buffered_delta.as_ref().map(|d| d.seq);
        let host = self.buffered_host.as_ref().map(|h| h.seq);
        let agent = self.buffered_agent.as_ref().map(|e| e.seq);
        let earliest = [delta, host, agent].into_iter().flatten().min()?;
        if delta == Some(earliest) {
            return self.buffered_delta.take().map(RawStreamItem::Delta);
        }
        if host == Some(earliest) {
            return self.buffered_host.take().map(RawStreamItem::Host);
        }
        self.buffered_agent.take().map(RawStreamItem::Agent)
    }

    async fn recv(&mut self) -> RawStreamItem {
        loop {
            if self.buffered_delta.is_none()
                && !self.delta_closed
                && let Some(a) = try_arrival(&mut self.sub.delta_rx)
                && let Some(item) = self.accept_delta(a)
            {
                return item;
            }
            if self.buffered_host.is_none()
                && !self.host_closed
                && let Some(a) = try_arrival(&mut self.sub.host_rx)
                && let Some(item) = self.accept_host(a)
            {
                return item;
            }
            if self.buffered_agent.is_none()
                && !self.agent_closed
                && let Some(a) = try_arrival(&mut self.sub.agent_rx)
                && let Some(item) = self.accept_agent(a)
            {
                return item;
            }
            if let Some(item) = self.pop_earliest() {
                return item;
            }
            if self.host_closed && self.delta_closed && self.agent_closed {
                return RawStreamItem::Closed;
            }
            let lagged = tokio::select! {
                biased;
                res = self.sub.delta_rx.recv(), if !self.delta_closed => {
                    let a = arrival(res);
                    self.accept_delta(a)
                }
                res = self.sub.host_rx.recv(), if !self.host_closed => {
                    let a = arrival(res);
                    self.accept_host(a)
                }
                res = self.sub.agent_rx.recv(), if !self.agent_closed => {
                    let a = arrival(res);
                    self.accept_agent(a)
                }
            };
            if let Some(item) = lagged {
                return item;
            }
        }
    }
}

const PUMP_IDLE_CHECK: Duration = Duration::from_secs(1);

fn spawn_instance_pump(
    state: Arc<DaemonState>,
    instance_id: String,
    tx: event_channel::Sender<FanoutEvent>,
    initial_durable_seq: u64,
    events: EventSubscription,
) {
    let tasks = state.tasks.clone();
    let shutdown = state.daemon_shutdown.clone();
    tasks.spawn(async move {
        let parsed_id = parse_instance_id(&instance_id).ok();
        let mut reader = LagAwareReader::new(events);
        let mut durable_seq = initial_durable_seq;
        let mut idle_check = tokio::time::interval(PUMP_IDLE_CHECK);
        idle_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            let item = tokio::select! {
                biased;
                () = shutdown.cancelled() => break,
                _ = idle_check.tick() => {
                    if state.stream_hub.retire(&instance_id, &tx).await {
                        return;
                    }
                    continue;
                }
                it = reader.recv() => it,
            };

            match item {
                RawStreamItem::Delta(d) => {
                    let _ = tx.send(FanoutEvent::Delta {
                        instance_id: instance_id.clone(),
                        turn_id: d.turn_id,
                        stream_gen: d.stream_gen,
                        is_reasoning: d.is_reasoning,
                        delta: d.delta,
                        stream_seq: d.seq,
                        event_seq: durable_seq,
                    });
                }
                RawStreamItem::Host(h) => {
                    let event_seq = match (stored_key(&h.event), &parsed_id) {
                        (Some(key), Some(id)) => {
                            let stored = stored_seq(&state, id, durable_seq, key).await;
                            durable_seq = durable_seq.max(stored);
                            stored
                        }
                        (Some(_), None) => 0,
                        (None, _) => durable_seq,
                    };
                    let _ = tx.send(FanoutEvent::Host {
                        instance_id: instance_id.clone(),
                        turn_id: host_event_turn_id(&h.event).to_string(),
                        event: h.event,
                        stream_seq: h.seq,
                        event_seq,
                    });
                }
                RawStreamItem::Agent(e) => {
                    let notify =
                        !e.from_host_event && crate::agent_wire::has_agent_notification(&e.event);
                    if notify {
                        let _ = tx.send(FanoutEvent::Rich {
                            instance_id: instance_id.clone(),
                            event: e.event.clone(),
                            stream_seq: e.seq,
                        });
                        let turn_id = e.event.turn_id().unwrap_or_default().to_string();
                        let _ = tx.send(FanoutEvent::Agent {
                            instance_id: instance_id.clone(),
                            turn_id,
                            event: e.event,
                            stream_seq: e.seq,
                            event_seq: durable_seq,
                        });
                    } else {
                        let _ = tx.send(FanoutEvent::Rich {
                            instance_id: instance_id.clone(),
                            event: e.event,
                            stream_seq: e.seq,
                        });
                    }
                }
                RawStreamItem::AgentLagged(skipped) => {
                    let _ = tx.send(FanoutEvent::Gap {
                        instance_id: instance_id.clone(),
                        turn_id: None,
                        kind: "events",
                        skipped,
                        event_seq: durable_seq,
                    });
                }
                RawStreamItem::DeltaLagged(skipped) => {
                    let _ = tx.send(FanoutEvent::Gap {
                        instance_id: instance_id.clone(),
                        turn_id: None,
                        kind: "delta",
                        skipped,
                        event_seq: durable_seq,
                    });
                }
                RawStreamItem::HostLagged(skipped) => {
                    let _ = tx.send(FanoutEvent::Gap {
                        instance_id: instance_id.clone(),
                        turn_id: None,
                        kind: "host",
                        skipped,
                        event_seq: durable_seq,
                    });
                    if let Some(ref id) = parsed_id
                        && let Ok(missed) = state.runtime.events_since(id, durable_seq, 500).await
                    {
                        for rec in missed {
                            durable_seq = durable_seq.max(rec.event_seq);
                            let _ = tx.send(FanoutEvent::Host {
                                instance_id: instance_id.clone(),
                                turn_id: rec.turn_id,
                                event: rec.event,
                                stream_seq: 0,
                                event_seq: rec.event_seq,
                            });
                        }
                    }
                }
                RawStreamItem::Closed => break,
            }
            if tx.receiver_count() == 0 && state.stream_hub.retire(&instance_id, &tx).await {
                return;
            }
        }

        state.stream_hub.channels.write().await.remove(&instance_id);
        let _ = tx.send(FanoutEvent::StreamLost {
            instance_id,
            turn_id: None,
            resume_from_seq: durable_seq,
        });
    });
}

fn spawn_event_forwarder(
    state: Arc<DaemonState>,
    fwd: PostReplyForward,
    conn_shutdown: CancellationToken,
    peer_closed: CancellationToken,
) {
    let tasks = state.tasks.clone();
    tasks.spawn(async move {
        match fwd {
            PostReplyForward::Watch {
                conn_id,
                watch_id,
                instance_id,
                fanout_rx,
                cancel,
                previous_shapes,
            } => {
                forward_rich_events(
                    &state,
                    conn_id,
                    &watch_id,
                    &instance_id,
                    previous_shapes,
                    fanout_rx,
                    forwarding_cancelled(&conn_shutdown, &peer_closed, Some(&cancel)),
                )
                .await;
                state.subscriptions.write().await.remove(&watch_id);
            }
            PostReplyForward::ReplayTerminal {
                conn_id,
                stream_id,
                instance_id,
                template_id,
                event_seq,
                event,
            } => {
                let peer = StreamPeer { conn_id, stream_id };
                let model_info = state.runtime.template_primary_model(&template_id).await;
                let (method, payload) = format_host_event(
                    &instance_id,
                    event,
                    event_seq,
                    0,
                    model_info.as_ref(),
                    state.runtime.pricing(),
                );
                peer.reliable(&state, method, payload, true).await;
            }
            PostReplyForward::Live {
                conn_id,
                stream_id,
                instance_id,
                template_id,
                filter_turn_id,
                subscribe_deltas,
                fanout_rx,
                initial_durable_seq,
            } => {
                forward_fanout_to_peer(
                    state,
                    StreamPeer { conn_id, stream_id },
                    instance_id,
                    template_id,
                    filter_turn_id,
                    subscribe_deltas,
                    true,
                    initial_durable_seq,
                    fanout_rx,
                    conn_shutdown,
                    peer_closed,
                    None,
                    false,
                )
                .await;
            }
            PostReplyForward::Subscribe {
                conn_id,
                stream_id,
                subscription_id,
                instance_id,
                template_id,
                after_seq,
                filter_turn_id,
                subscribe_deltas,
                until_terminal,
                fanout_rx,
                sub_cancel,
                check_cursor,
            } => {
                forward_fanout_to_peer(
                    state.clone(),
                    StreamPeer { conn_id, stream_id },
                    instance_id,
                    template_id,
                    filter_turn_id,
                    subscribe_deltas,
                    until_terminal,
                    after_seq,
                    fanout_rx,
                    conn_shutdown,
                    peer_closed,
                    Some(sub_cancel),
                    check_cursor,
                )
                .await;

                state.subscriptions.write().await.remove(&subscription_id);
            }
        }
    });
}

async fn replay_page_cancellable<F>(
    replay: &OutboxReplay<'_>,
    outbox_cursor: &mut u64,
    cancelled: F,
) -> Option<OutboxPage>
where
    F: std::future::Future<Output = ()>,
{
    tokio::select! {
        biased;
        () = cancelled => None,
        page = replay.next_page(outbox_cursor) => Some(page),
    }
}

async fn send_stream_gap(
    state: &DaemonState,
    peer: &StreamPeer,
    instance_id: &str,
    turn_id: &str,
    kind: &str,
    skipped: u64,
    event_seq: u64,
) {
    peer.reliable(
        state,
        Notification::StreamGap.name(),
        json!({
            "instance_id": instance_id,
            "turn_id": turn_id,
            "kind": kind,
            "skipped": skipped,
            "event_seq": event_seq,
        }),
        false,
    )
    .await;
}

async fn send_stream_lost(
    state: &DaemonState,
    peer: &StreamPeer,
    instance_id: &str,
    turn_id: &str,
    detail: &str,
    event_seq: u64,
) {
    peer.reliable(
        state,
        Notification::TurnFailed.name(),
        json!({
            "instance_id": instance_id,
            "turn_id": turn_id,
            "code": "stream_lost",
            "reason": "stream_lost",
            "detail": detail,
            "resume_from_seq": event_seq,
            "event_seq": event_seq,
        }),
        false,
    )
    .await;
}

async fn flush_dropped_deltas(
    state: &DaemonState,
    peer: &StreamPeer,
    instance_id: &str,
    turn_id: &str,
    dropped_deltas: &mut u64,
    event_seq: u64,
) {
    if *dropped_deltas == 0 {
        return;
    }
    send_stream_gap(
        state,
        peer,
        instance_id,
        turn_id,
        "delta",
        *dropped_deltas,
        event_seq,
    )
    .await;
    *dropped_deltas = 0;
}

#[allow(clippy::too_many_arguments)]
async fn forward_fanout_to_peer(
    state: Arc<DaemonState>,
    peer: StreamPeer,
    instance_id: String,
    template_id: String,
    filter_turn_id: Option<String>,
    subscribe_deltas: bool,
    stop_on_terminal: bool,
    initial_durable_seq: u64,
    mut fanout_rx: event_channel::Receiver<FanoutEvent>,
    conn_shutdown: CancellationToken,
    peer_closed: CancellationToken,
    sub_cancel: Option<CancellationToken>,
    check_cursor: bool,
) {
    let model_info = state.runtime.template_primary_model(&template_id).await;
    let parsed_id = parse_instance_id(&instance_id).ok();
    let explicit_subscription = sub_cancel.is_some();
    let mut outbox_cursor = initial_durable_seq;
    let mut last_durable_seq = initial_durable_seq;
    let mut catch_up = tokio::time::interval_at(
        tokio::time::Instant::now() + OUTBOX_CATCH_UP_INTERVAL,
        OUTBOX_CATCH_UP_INTERVAL,
    );
    catch_up.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let cancellation = || forwarding_cancelled(&conn_shutdown, &peer_closed, sub_cancel.as_ref());
    let replay = OutboxReplay {
        state: &state,
        peer: &peer,
        instance_id: &instance_id,
        parsed_id: parsed_id.as_ref(),
        filter_turn_id: filter_turn_id.as_deref(),
        until_terminal: stop_on_terminal,
        model_info: model_info.as_ref(),
        check_cursor,
    };

    if explicit_subscription {
        loop {
            let page = tokio::select! {
                biased;
                () = cancellation() => return,
                page = replay.page(
                    &mut outbox_cursor,
                    stop_on_terminal || filter_turn_id.is_some(),
                    false,
                ) => page,
            };
            match page {
                OutboxPage::Finished => return,
                OutboxPage::More => {}
                OutboxPage::Drained => break,
            }
        }
        last_durable_seq = outbox_cursor;
    }

    let mut dropped_deltas = 0u64;
    let mut saw_terminal = false;

    loop {
        let recv_res = tokio::select! {
            biased;
            () = cancellation() => break,
            _ = catch_up.tick(), if explicit_subscription => None,
            res = fanout_rx.recv() => Some(res),
        };

        let Some(recv_res) = recv_res else {
            let Some(page) =
                replay_page_cancellable(&replay, &mut outbox_cursor, cancellation()).await
            else {
                break;
            };
            last_durable_seq = last_durable_seq.max(outbox_cursor);
            if page == OutboxPage::Finished {
                break;
            }
            continue;
        };

        match recv_res {
            Ok(FanoutEvent::Rich { .. }) => {}
            Ok(FanoutEvent::Delta {
                instance_id: ev_inst,
                turn_id,
                stream_gen,
                is_reasoning,
                delta,
                stream_seq,
                event_seq,
            }) => {
                if let Some(ref want) = filter_turn_id
                    && *want != turn_id
                {
                    continue;
                }
                if !explicit_subscription {
                    last_durable_seq = last_durable_seq.max(event_seq);
                }
                if !subscribe_deltas {
                    continue;
                }
                flush_dropped_deltas(
                    &state,
                    &peer,
                    &ev_inst,
                    &turn_id,
                    &mut dropped_deltas,
                    last_durable_seq,
                )
                .await;
                let (method, payload) = if is_reasoning {
                    (
                        Notification::StreamReasoningDelta.name(),
                        json!({
                            "instance_id": ev_inst,
                            "turn_id": turn_id,
                            "stream_gen": stream_gen,
                            "reasoning_delta": delta,
                            "stream_seq": stream_seq,
                            "event_seq": last_durable_seq,
                        }),
                    )
                } else {
                    (
                        Notification::StreamDelta.name(),
                        json!({
                            "instance_id": ev_inst,
                            "turn_id": turn_id,
                            "stream_gen": stream_gen,
                            "text_delta": delta,
                            "stream_seq": stream_seq,
                            "event_seq": last_durable_seq,
                        }),
                    )
                };
                match peer.ephemeral(&state, method, payload).await {
                    EphemeralSendStatus::Sent => {}
                    EphemeralSendStatus::Dropped => {
                        dropped_deltas = dropped_deltas.saturating_add(1);
                    }
                    EphemeralSendStatus::Closed => break,
                }
            }
            Ok(FanoutEvent::Host {
                instance_id: ev_inst,
                turn_id,
                event,
                stream_seq,
                event_seq,
            }) => {
                if let Some(ref want) = filter_turn_id
                    && *want != turn_id
                {
                    continue;
                }
                let is_terminal = is_terminal_host_event(&event);
                let is_durable = event_seq > 0 && stored_key(&event).is_some();
                if is_durable {
                    if explicit_subscription {
                        if event_seq > outbox_cursor.saturating_add(1) {
                            let Some(page) = replay_page_cancellable(
                                &replay,
                                &mut outbox_cursor,
                                cancellation(),
                            )
                            .await
                            else {
                                break;
                            };
                            last_durable_seq = last_durable_seq.max(outbox_cursor);
                            if page == OutboxPage::Finished {
                                break;
                            }
                        }
                        if event_seq <= outbox_cursor || event_seq > outbox_cursor.saturating_add(1)
                        {
                            continue;
                        }
                        outbox_cursor = event_seq;
                    } else if event_seq <= last_durable_seq && !stop_on_terminal {
                        continue;
                    }
                }
                if !explicit_subscription || is_durable {
                    last_durable_seq = last_durable_seq.max(event_seq);
                }

                flush_dropped_deltas(
                    &state,
                    &peer,
                    &ev_inst,
                    &turn_id,
                    &mut dropped_deltas,
                    last_durable_seq,
                )
                .await;

                let (method, payload) = format_host_event(
                    &ev_inst,
                    event,
                    if is_durable {
                        event_seq
                    } else {
                        last_durable_seq
                    },
                    stream_seq,
                    model_info.as_ref(),
                    state.runtime.pricing(),
                );
                peer.reliable(&state, method, payload, is_durable).await;
                if is_terminal {
                    saw_terminal = true;
                    if stop_on_terminal {
                        break;
                    }
                }
            }
            Ok(FanoutEvent::Agent {
                instance_id: ev_inst,
                turn_id,
                event,
                stream_seq,
                event_seq,
            }) => {
                if let Some(ref want) = filter_turn_id
                    && !turn_id.is_empty()
                    && *want != turn_id
                {
                    continue;
                }
                let next_durable_seq = if explicit_subscription {
                    last_durable_seq
                } else {
                    last_durable_seq.max(event_seq)
                };
                let Some((method, payload, delivery)) = format_agent_event(
                    &ev_inst,
                    event,
                    next_durable_seq,
                    stream_seq,
                    state.runtime.pricing(),
                ) else {
                    continue;
                };
                last_durable_seq = next_durable_seq;
                match delivery {
                    AgentDelivery::Reliable => peer.reliable(&state, method, payload, false).await,
                    AgentDelivery::Delta if !subscribe_deltas => {}
                    AgentDelivery::Delta | AgentDelivery::Ephemeral => {
                        match peer.ephemeral(&state, method, payload).await {
                            EphemeralSendStatus::Sent => {}
                            EphemeralSendStatus::Dropped => {
                                if delivery == AgentDelivery::Delta {
                                    dropped_deltas = dropped_deltas.saturating_add(1);
                                }
                            }
                            EphemeralSendStatus::Closed => break,
                        }
                    }
                }
            }
            Ok(FanoutEvent::Gap {
                instance_id: ev_inst,
                turn_id,
                kind,
                skipped,
                event_seq,
            }) => {
                if let (Some(want), Some(tid)) = (filter_turn_id.as_deref(), turn_id.as_deref())
                    && want != tid
                {
                    continue;
                }
                if !explicit_subscription {
                    last_durable_seq = last_durable_seq.max(event_seq);
                }
                send_stream_gap(
                    &state,
                    &peer,
                    &ev_inst,
                    turn_id.as_deref().unwrap_or_default(),
                    kind,
                    skipped,
                    last_durable_seq,
                )
                .await;
            }
            Ok(FanoutEvent::StreamLost {
                instance_id: ev_inst,
                turn_id,
                resume_from_seq,
            }) => {
                if let (Some(want), Some(tid)) = (filter_turn_id.as_deref(), turn_id.as_deref())
                    && want != tid
                {
                    continue;
                }
                if explicit_subscription {
                    let Some(page) =
                        replay_page_cancellable(&replay, &mut outbox_cursor, cancellation()).await
                    else {
                        break;
                    };
                    last_durable_seq = last_durable_seq.max(outbox_cursor);
                    if page == OutboxPage::Finished {
                        break;
                    }
                } else {
                    last_durable_seq = last_durable_seq.max(resume_from_seq);
                }
                send_stream_lost(
                    &state,
                    &peer,
                    &ev_inst,
                    turn_id.as_deref().unwrap_or_default(),
                    "event subscription closed before terminal event",
                    last_durable_seq,
                )
                .await;
                saw_terminal = true;
                if stop_on_terminal {
                    break;
                }
            }
            Err(event_channel::RecvError::Lagged(skipped)) => {
                send_stream_gap(
                    &state,
                    &peer,
                    &instance_id,
                    filter_turn_id.as_deref().unwrap_or_default(),
                    "subscriber_lag",
                    skipped,
                    last_durable_seq,
                )
                .await;
                if !explicit_subscription {
                    outbox_cursor = last_durable_seq;
                }
                let Some(page) =
                    replay_page_cancellable(&replay, &mut outbox_cursor, cancellation()).await
                else {
                    break;
                };
                last_durable_seq = last_durable_seq.max(outbox_cursor);
                if page == OutboxPage::Finished {
                    break;
                }
            }

            Err(event_channel::RecvError::Closed) => {
                if !saw_terminal && stop_on_terminal {
                    send_stream_lost(
                        &state,
                        &peer,
                        &instance_id,
                        filter_turn_id.as_deref().unwrap_or_default(),
                        "event stream closed before terminal event",
                        last_durable_seq,
                    )
                    .await;
                }
                break;
            }
        }
    }
}

async fn forward_rich_events(
    state: &DaemonState,
    conn_id: u64,
    watch_id: &str,
    instance_id: &str,
    previous_shapes: bool,
    mut fanout_rx: event_channel::Receiver<FanoutEvent>,
    cancelled: impl std::future::Future<Output = ()>,
) {
    tokio::pin!(cancelled);
    loop {
        let event = tokio::select! {
            biased;
            () = &mut cancelled => return,
            received = fanout_rx.recv() => match received {
                Ok(FanoutEvent::Rich { event, .. }) => match crate::agent_wire::wire_agent_event(event) {
                    Some(event) => event,
                    None => continue,
                },
                Ok(FanoutEvent::StreamLost { .. }) | Err(event_channel::RecvError::Closed) => {
                    return;
                }
                Ok(_) => continue,
                Err(event_channel::RecvError::Lagged(missed)) => AgentEvent::Gap {
                    missed,
                    channel: borril_runtime::GapChannel::Events,
                },
            },
        };
        let event = if previous_shapes {
            crate::agent_wire::previous_agent_event(event)
        } else {
            event
        };
        let payload = json!({
            "instance_id": instance_id,
            "watch_id": watch_id,
            "event": event,
            "durable": false,
        });
        if !state
            .hub
            .notify_peer_reliable(conn_id, Notification::AgentEvent.name(), payload)
            .await
        {
            return;
        }
    }
}

async fn forwarding_cancelled(
    conn_shutdown: &CancellationToken,
    peer_closed: &CancellationToken,
    sub_cancel: Option<&CancellationToken>,
) {
    tokio::select! {
        () = conn_shutdown.cancelled() => {}
        () = peer_closed.cancelled() => {}
        () = async {
            match sub_cancel {
                Some(token) => token.cancelled().await,
                None => std::future::pending::<()>().await,
            }
        } => {}
    }
}

#[derive(PartialEq, Eq)]
enum OutboxPage {
    More,
    Drained,
    Finished,
}

struct StreamPeer {
    conn_id: u64,
    stream_id: Option<String>,
}

impl StreamPeer {
    fn tag(&self, mut payload: Value, durable: bool) -> Value {
        if let Some(fields) = payload.as_object_mut() {
            if let Some(stream_id) = &self.stream_id {
                fields.insert("stream_id".into(), json!(stream_id));
            }
            fields.insert("durable".into(), json!(durable));
        }
        payload
    }

    async fn reliable(&self, state: &DaemonState, method: &str, payload: Value, durable: bool) {
        state
            .hub
            .notify_peer_reliable(self.conn_id, method, self.tag(payload, durable))
            .await;
    }

    async fn ephemeral(
        &self,
        state: &DaemonState,
        method: &str,
        payload: Value,
    ) -> EphemeralSendStatus {
        state
            .hub
            .notify_peer_ephemeral(self.conn_id, method, self.tag(payload, false))
            .await
    }
}

struct OutboxReplay<'a> {
    state: &'a DaemonState,
    peer: &'a StreamPeer,
    instance_id: &'a str,
    parsed_id: Option<&'a InstanceId>,
    filter_turn_id: Option<&'a str>,
    until_terminal: bool,
    model_info: Option<&'a (String, String)>,
    check_cursor: bool,
}

impl OutboxReplay<'_> {
    async fn next_page(&self, cursor: &mut u64) -> OutboxPage {
        self.page(cursor, self.until_terminal, true).await
    }

    async fn page(&self, cursor: &mut u64, stop_at_ending: bool, catching_up: bool) -> OutboxPage {
        let Some(id) = self.parsed_id else {
            return OutboxPage::Drained;
        };
        let Ok(events) = self
            .state
            .runtime
            .events_since(id, *cursor, OUTBOX_PAGE_SIZE)
            .await
        else {
            return OutboxPage::Drained;
        };
        let skips = events.first().map_or(!catching_up, |event| {
            event.event_seq > cursor.saturating_add(1)
        });
        if self.check_cursor && skips {
            let Ok(bounds) = CursorBounds::of(self.state, id).await else {
                return OutboxPage::Drained;
            };
            let expired = if catching_up {
                bounds.pruned_after(*cursor)
            } else {
                bounds.check(*cursor).is_err()
            };
            if expired {
                send_stream_gap(
                    self.state,
                    self.peer,
                    self.instance_id,
                    "",
                    "events",
                    0,
                    *cursor,
                )
                .await;
                return OutboxPage::Finished;
            }
        }
        let starting_seq = *cursor;
        let has_more = events.len() == OUTBOX_PAGE_SIZE;
        for record in events {
            if record.event_seq <= *cursor {
                continue;
            }
            *cursor = record.event_seq;
            if self
                .filter_turn_id
                .is_some_and(|want| want != record.turn_id)
            {
                continue;
            }
            let ends = match &record.event {
                HostEvent::TurnSuspended { turn_id, .. } if self.until_terminal => {
                    if self.state.turn_went_on(id, turn_id, record.event_seq).await {
                        continue;
                    }
                    true
                }
                HostEvent::TurnFinished { .. } => stop_at_ending,
                _ => false,
            };
            let (method, payload) = format_host_event(
                self.instance_id,
                record.event,
                record.event_seq,
                0,
                self.model_info,
                self.state.runtime.pricing(),
            );
            self.peer.reliable(self.state, method, payload, true).await;
            if ends {
                return OutboxPage::Finished;
            }
        }

        if has_more && *cursor > starting_seq {
            OutboxPage::More
        } else {
            OutboxPage::Drained
        }
    }
}

fn durable_record(
    record: borril_runtime::DurableEventRecord,
    model_info: Option<&(String, String)>,
    pricing: &borril_providers::PricingRegistry,
) -> Value {
    let (kind, mut data) = format_host_event(
        &record.instance_id,
        record.event,
        record.event_seq,
        0,
        model_info,
        pricing,
    );
    if let Some(fields) = data.as_object_mut() {
        for envelope in ["instance_id", "event_seq", "stream_seq"] {
            fields.remove(envelope);
        }
        if kind != "interaction.answered" {
            fields.remove("turn_id");
        }
    }
    json!({
        "type": kind,
        "event_seq": record.event_seq,
        "turn_id": record.turn_id,
        "durable": true,
        "created_at_ms": record.created_at_ms,
        "data": data,
    })
}

fn active_turn_snapshot(turn: &borril_runtime::LiveTurnStatus) -> Value {
    json!({
        "turn_id": turn.turn_id,
        "state": turn.phase,
        "tool": turn.tool.as_ref().map(|tool| json!({"call_id": tool.call_id, "name": tool.name})),
        "text": turn.text,
        "stream_seq": turn.text_stream_seq,
    })
}

fn is_terminal_host_event(ev: &HostEvent) -> bool {
    matches!(
        ev,
        HostEvent::TurnFinished { .. } | HostEvent::TurnSuspended { .. }
    )
}

fn stored_key(ev: &HostEvent) -> Option<(&'static str, &str)> {
    match ev {
        HostEvent::TurnFinished { turn_id, .. } => Some(("finished", turn_id)),
        HostEvent::TurnSuspended { interaction, .. } => {
            Some(("suspended", &interaction.interaction_id))
        }
        HostEvent::InteractionAnswered { interaction_id, .. } => Some(("answered", interaction_id)),
        HostEvent::TurnsUndone(report) => Some(("undone", &report.op_id)),
        HostEvent::TurnsRedone(report) => Some(("redone", &report.op_id)),
        HostEvent::FileSent { artifact_id, .. } => Some(("file", artifact_id)),
        HostEvent::ProactiveCheckFailed { check_id, .. } => Some(("check", check_id)),
        HostEvent::TurnStarted { .. }
        | HostEvent::StreamFlushBarrier { .. }
        | HostEvent::StreamReset { .. }
        | HostEvent::ToolStarted { .. }
        | HostEvent::ToolFinished { .. }
        | HostEvent::ToolSettled { .. }
        | HostEvent::ToolJudged { .. }
        | HostEvent::SubagentProgress { .. }
        | HostEvent::GateRetrying { .. } => None,
    }
}

async fn stored_seq(
    state: &DaemonState,
    id: &InstanceId,
    after_seq: u64,
    key: (&'static str, &str),
) -> u64 {
    let mut cursor = after_seq;
    while let Ok(page) = state
        .runtime
        .events_since(id, cursor, OUTBOX_PAGE_SIZE)
        .await
    {
        if let Some(found) = page.iter().find(|rec| stored_key(&rec.event) == Some(key)) {
            return found.event_seq;
        }
        match page.last() {
            Some(last) if page.len() == OUTBOX_PAGE_SIZE => cursor = last.event_seq,
            _ => break,
        }
    }
    let recent = after_seq.saturating_sub(OUTBOX_PAGE_SIZE as u64);
    state
        .runtime
        .events_since(id, recent, OUTBOX_PAGE_SIZE)
        .await
        .ok()
        .and_then(|page| {
            page.iter()
                .rfind(|rec| stored_key(&rec.event) == Some(key))
                .map(|rec| rec.event_seq)
        })
        .unwrap_or(0)
}

fn is_proactive_host_event(ev: &HostEvent) -> bool {
    matches!(ev, HostEvent::ProactiveCheckFailed { .. })
        || is_proactive_turn(host_event_turn_id(ev))
}

fn format_host_event(
    instance_id: &str,
    ev: HostEvent,
    event_seq: u64,
    stream_seq: u64,
    model_info: Option<&(String, String)>,
    pricing: &borril_providers::PricingRegistry,
) -> (&'static str, Value) {
    let proactive = is_proactive_host_event(&ev);
    let (method, mut payload) =
        format_host_event_fields(instance_id, ev, event_seq, stream_seq, model_info, pricing);
    if proactive {
        payload["proactive"] = json!(true);
    }
    (method, payload)
}

fn head_move_payload(
    instance_id: &str,
    report: &borril_kernel::HeadMoveReport,
    event_seq: u64,
    stream_seq: u64,
) -> Value {
    let mut payload = serde_json::to_value(report).unwrap_or_else(|_| json!({}));
    payload["instance_id"] = json!(instance_id);
    payload["turn_id"] = json!(report.op_id);
    payload["event_seq"] = json!(event_seq);
    payload["stream_seq"] = json!(stream_seq);
    payload
}

fn format_turn_suspended_fields(
    instance_id: &str,
    turn_id: &str,
    interaction: &borril_kernel::PendingInteraction,
    event_seq: u64,
    stream_seq: u64,
) -> Value {
    json!({
        "instance_id": instance_id,
        "turn_id": turn_id,
        "interaction": interaction,
        "event_seq": event_seq,
        "stream_seq": stream_seq,
    })
}

fn format_turn_finished_fields(
    instance_id: &str,
    turn_id: &str,
    outcome: &TurnOutcome,
    event_seq: u64,
    stream_seq: u64,
    model_info: Option<&(String, String)>,
    pricing: &borril_providers::PricingRegistry,
) -> (Notification, &'static str, Value) {
    let compute_cost = |usage: &borril_kernel::TokenUsage| {
        model_info
            .map(|(prov, model)| pricing.calculate_sum(prov, model, usage))
            .unwrap_or_default()
    };
    match outcome {
        TurnOutcome::BudgetExhausted { output, usage } => (
            Notification::TurnCompleted,
            "completed",
            json!({
                "instance_id": instance_id,
                "turn_id": turn_id,
                "output": output,
                "usage": usage,
                "cost": compute_cost(usage),
                "stop": "budget_exhausted",
                "event_seq": event_seq,
                "stream_seq": stream_seq,
            }),
        ),
        TurnOutcome::Completed { output, usage } => (
            Notification::TurnCompleted,
            "completed",
            json!({
                "instance_id": instance_id,
                "turn_id": turn_id,
                "output": output,
                "usage": usage,
                "cost": compute_cost(usage),
                "event_seq": event_seq,
                "stream_seq": stream_seq,
            }),
        ),
        TurnOutcome::GateFailed {
            last_draft,
            diagnostics,
            usage,
        } => (
            Notification::TurnGateFailed,
            "gate_failed",
            json!({
                "instance_id": instance_id,
                "turn_id": turn_id,
                "last_draft": last_draft,
                "diagnostics": diagnostics,
                "usage": usage,
                "cost": compute_cost(usage),
                "event_seq": event_seq,
                "stream_seq": stream_seq,
            }),
        ),
        TurnOutcome::Failed {
            code,
            detail,
            usage,
        } => (
            Notification::TurnFailed,
            "failed",
            json!({
                "instance_id": instance_id,
                "turn_id": turn_id,
                "code": code,
                "detail": detail,
                "usage": usage,
                "cost": compute_cost(usage),
                "event_seq": event_seq,
                "stream_seq": stream_seq,
            }),
        ),
        TurnOutcome::Suspended { interaction, usage } => (
            Notification::TurnSuspended,
            "suspended",
            json!({
                "instance_id": instance_id,
                "turn_id": turn_id,
                "interaction": interaction,
                "usage": usage,
                "cost": compute_cost(usage),
                "event_seq": event_seq,
                "stream_seq": stream_seq,
            }),
        ),
    }
}

fn format_host_event_fields(
    instance_id: &str,
    ev: HostEvent,
    event_seq: u64,
    stream_seq: u64,
    model_info: Option<&(String, String)>,
    pricing: &borril_providers::PricingRegistry,
) -> (&'static str, Value) {
    match ev {
        HostEvent::TurnsUndone(report) => (
            Notification::TurnsUndone.name(),
            head_move_payload(instance_id, &report, event_seq, stream_seq),
        ),
        HostEvent::TurnsRedone(report) => (
            Notification::TurnsRedone.name(),
            head_move_payload(instance_id, &report, event_seq, stream_seq),
        ),
        HostEvent::InteractionAnswered {
            turn_id,
            interaction_id,
            approved,
            decision,
            by,
            principal,
            idempotency_key,
        } => (
            Notification::InteractionAnswered.name(),
            json!({
                "instance_id": instance_id,
                "turn_id": turn_id,
                "interaction_id": interaction_id,
                "approved": approved,
                "decision": decision,
                "by": by,
                "principal": principal,
                "idempotency_key": idempotency_key,
                "event_seq": event_seq,
                "stream_seq": stream_seq,
            }),
        ),
        HostEvent::FileSent {
            turn_id,
            call_id,
            artifact_id,
            path,
            filename,
            media_type,
            encoding,
            byte_len,
            sha256,
            caption,
        } => {
            let mut body = json!({
                "instance_id": instance_id,
                "turn_id": turn_id,
                "call_id": call_id,
                "artifact_id": artifact_id,
                "path": path,
                "filename": filename,
                "media_type": media_type,
                "encoding": encoding,
                "byte_len": byte_len,
                "sha256": sha256,
                "event_seq": event_seq,
                "stream_seq": stream_seq,
            });
            if let Some(caption) = caption {
                body["caption"] = json!(caption);
            }
            (Notification::FileSent.name(), body)
        }
        HostEvent::ToolSettled {
            turn_id,
            call_id,
            tool_name,
            result,
            is_error,
        } => (
            Notification::ToolFinished.name(),
            json!({
                "instance_id": instance_id,
                "turn_id": turn_id,
                "call_id": call_id,
                "tool_name": tool_name,
                "status": if is_error { "error" } else { "ok" },
                "is_error": is_error,
                "result": result,
                "event_seq": event_seq,
                "stream_seq": stream_seq,
            }),
        ),
        HostEvent::ToolJudged {
            turn_id,
            call_id,
            tool_name,
            decision,
        } => (
            Notification::ToolJudged.name(),
            json!({
                "instance_id": instance_id,
                "turn_id": turn_id,
                "call_id": call_id,
                "tool_name": tool_name,
                "verdict": decision.verdict,
                "reason": decision.reason,
                "event_seq": event_seq,
                "stream_seq": stream_seq,
            }),
        ),
        HostEvent::ProactiveCheckFailed { check_id, error } => (
            Notification::ProactiveCheckFailed.name(),
            json!({
                "instance_id": instance_id,
                "check_id": check_id,
                "error": error,
                "event_seq": event_seq,
                "stream_seq": stream_seq,
            }),
        ),
        HostEvent::TurnStarted { turn_id, port_id } => (
            Notification::TurnStarted.name(),
            json!({
                "instance_id": instance_id,
                "turn_id": turn_id,
                "port_id": port_id,
                "event_seq": event_seq,
                "stream_seq": stream_seq,
            }),
        ),
        HostEvent::StreamFlushBarrier {
            turn_id,
            stream_gen,
        } => (
            Notification::StreamFlushBarrier.name(),
            json!({
                "instance_id": instance_id,
                "turn_id": turn_id,
                "stream_gen": stream_gen,
                "event_seq": event_seq,
                "stream_seq": stream_seq,
            }),
        ),
        HostEvent::StreamReset {
            turn_id,
            stream_gen,
            reason,
        } => (
            Notification::StreamReset.name(),
            json!({
                "instance_id": instance_id,
                "turn_id": turn_id,
                "stream_gen": stream_gen,
                "reason": reason,
                "event_seq": event_seq,
                "stream_seq": stream_seq,
            }),
        ),
        HostEvent::ToolStarted {
            turn_id,
            call_id,
            tool_name,
            args,
        } => (
            Notification::ToolStarted.name(),
            json!({
                "instance_id": instance_id,
                "turn_id": turn_id,
                "call_id": call_id,
                "tool_name": tool_name,
                "args": args,
                "event_seq": event_seq,
                "stream_seq": stream_seq,
            }),
        ),
        HostEvent::ToolFinished {
            turn_id,
            call_id,
            tool_name,
            is_error,
            result,
            details,
        } => {
            let mut payload = json!({
                "instance_id": instance_id,
                "turn_id": turn_id,
                "call_id": call_id,
                "tool_name": tool_name,
                "status": if is_error { "error" } else { "ok" },
                "is_error": is_error,
                "result": result,
                "event_seq": event_seq,
                "stream_seq": stream_seq,
            });
            if let Some(details) = details {
                payload["details"] = details;
            }
            (Notification::ToolFinished.name(), payload)
        }
        HostEvent::SubagentProgress {
            turn_id,
            subagent_id,
            status,
        } => (
            Notification::SubagentProgress.name(),
            json!({
                "instance_id": instance_id,
                "turn_id": turn_id,
                "subagent_id": subagent_id,
                "status": status,
                "event_seq": event_seq,
                "stream_seq": stream_seq,
            }),
        ),
        HostEvent::GateRetrying {
            turn_id,
            attempt,
            diagnostics,
        } => (
            Notification::GateRetrying.name(),
            json!({
                "instance_id": instance_id,
                "turn_id": turn_id,
                "attempt": attempt,
                "diagnostics": diagnostics,
                "event_seq": event_seq,
                "stream_seq": stream_seq,
            }),
        ),
        HostEvent::TurnSuspended {
            turn_id,
            interaction,
        } => (
            Notification::TurnSuspended.name(),
            format_turn_suspended_fields(
                instance_id,
                &turn_id,
                &interaction,
                event_seq,
                stream_seq,
            ),
        ),
        HostEvent::TurnFinished { turn_id, outcome } => {
            let (notification, _, payload) = format_turn_finished_fields(
                instance_id,
                &turn_id,
                &outcome,
                event_seq,
                stream_seq,
                model_info,
                pricing,
            );
            (notification.name(), payload)
        }
    }
}

const PROACTIVE_PUMP_PAGE: usize = 256;
const PROACTIVE_PUMP_TICK: Duration = Duration::from_secs(1);
const PROACTIVE_SEND_TIMEOUT: Duration = Duration::from_secs(10);

const MEMORY_CHECK: Duration = Duration::from_secs(10);
const EVICTED_BEFORE_RELEASE: usize = 64;

#[derive(Default)]
struct EvictionWave {
    most_resident: usize,
}

impl EvictionWave {
    fn passed(&mut self, resident: usize) -> bool {
        self.most_resident = self.most_resident.max(resident);
        let evicted = self.most_resident - resident;
        let passed = evicted >= EVICTED_BEFORE_RELEASE && evicted >= self.most_resident / 2;
        if passed {
            self.most_resident = resident;
        }
        passed
    }
}

pub(crate) fn spawn_memory_release(state: &Arc<DaemonState>) {
    let runtime = state.runtime.clone();
    let shutdown = state.daemon_shutdown.clone();
    state.tasks.spawn(async move {
        let mut tick = tokio::time::interval(MEMORY_CHECK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut wave = EvictionWave::default();
        loop {
            tokio::select! {
                biased;
                () = shutdown.cancelled() => return,
                _ = tick.tick() => {}
            }
            if wave.passed(runtime.resident_count().await) {
                let _ = tokio::task::spawn_blocking(crate::sys::release_free_memory).await;
            }
        }
    });
}

#[cfg(test)]
mod eviction_wave_tests {
    use super::EvictionWave;

    #[test]
    fn memory_is_released_once_after_most_of_a_burst_was_evicted() {
        let mut wave = EvictionWave::default();
        let released: Vec<bool> = [0, 1_000, 900, 400, 390, 0, 0, 40, 0]
            .into_iter()
            .map(|resident| wave.passed(resident))
            .collect();
        assert_eq!(
            released,
            [false, false, false, true, false, true, false, false, false]
        );
    }
}

pub(crate) fn spawn_proactive_forwarder(state: &Arc<DaemonState>) {
    let mut feed = state.runtime.subscribe_proactive();
    let shutdown = state.daemon_shutdown.clone();
    let weak = Arc::downgrade(state);
    state.tasks.spawn(async move {
        loop {
            let event = tokio::select! {
                biased;
                () = shutdown.cancelled() => break,
                event = feed.recv() => event,
            };
            let Some(event) = event else {
                break;
            };
            let Some(state) = weak.upgrade() else {
                break;
            };
            let live = match event {
                ProactiveEvent::TurnStarted {
                    instance_id,
                    turn_id,
                } => Some((
                    instance_id,
                    Notification::ProactiveTurnStarted.name(),
                    json!({ "turn_id": turn_id }),
                )),
                ProactiveEvent::Checked {
                    instance_id,
                    outcome:
                        ProactiveOutcome::Failed {
                            error,
                            check_id: None,
                        },
                } => Some((
                    instance_id,
                    Notification::ProactiveCheckFailedLive.name(),
                    json!({ "error": error }),
                )),
                _ => None,
            };
            match live {
                Some((instance_id, method, payload)) => {
                    let state = state.clone();
                    state.tasks.clone().spawn(async move {
                        forward_live_proactive_event(&state, &instance_id, method, payload).await;
                    });
                }
                None => state.proactive_wake.notify_one(),
            }
        }
    });
    let shutdown = state.daemon_shutdown.clone();
    let weak = Arc::downgrade(state);
    state.tasks.spawn(async move {
        let mut last_head = None;
        loop {
            let Some(state) = weak.upgrade() else {
                break;
            };
            let woken = tokio::select! {
                biased;
                () = shutdown.cancelled() => break,
                () = state.proactive_wake.notified() => true,
                () = tokio::time::sleep(PROACTIVE_PUMP_TICK) => false,
            };
            let head = match state.runtime.event_log_head().await {
                Ok(head) => head,
                Err(error) => {
                    tracing::warn!(error = %error, "proactive events not read");
                    continue;
                }
            };
            if woken || last_head != Some(head) {
                for template_id in state.hub.owned_templates().await {
                    wake_template_delivery(&state, &template_id);
                }
                last_head = Some(head);
            }
        }
    });
}

pub(crate) struct TemplateDelivery {
    rewind: StdMutex<Option<(u64, u64)>>,
    wake: Notify,
    started: AtomicBool,
}

impl TemplateDelivery {
    fn request_rewind(&self, conn_id: u64, cursor: u64) {
        *self.rewind.lock().unwrap_or_else(|e| e.into_inner()) = Some((conn_id, cursor));
    }

    fn cancel_rewind(&self, conn_id: u64, cursor: u64) {
        let mut rewind = self.rewind.lock().unwrap_or_else(|e| e.into_inner());
        if *rewind == Some((conn_id, cursor)) {
            *rewind = None;
        }
    }

    fn rewind_pending_for(&self, conn_id: u64) -> bool {
        matches!(
            *self.rewind.lock().unwrap_or_else(|e| e.into_inner()),
            Some((pending, _)) if pending == conn_id
        )
    }

    fn take_rewind_for(&self, conn_id: u64) -> Option<u64> {
        let mut rewind = self.rewind.lock().unwrap_or_else(|e| e.into_inner());
        match *rewind {
            Some((pending, cursor)) if pending == conn_id => {
                *rewind = None;
                Some(cursor)
            }
            _ => None,
        }
    }
}

fn template_delivery(state: &DaemonState, template_id: &str) -> Arc<TemplateDelivery> {
    state
        .proactive_deliveries
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(template_id.to_string())
        .or_insert_with(|| {
            Arc::new(TemplateDelivery {
                rewind: StdMutex::new(None),
                wake: Notify::new(),
                started: AtomicBool::new(false),
            })
        })
        .clone()
}

fn wake_template_delivery(state: &Arc<DaemonState>, template_id: &str) {
    let delivery = template_delivery(state, template_id);
    if delivery.started.swap(true, Ordering::AcqRel) {
        delivery.wake.notify_one();
        return;
    }
    delivery.wake.notify_one();
    let shutdown = state.daemon_shutdown.clone();
    let weak = Arc::downgrade(state);
    let template_id = template_id.to_string();
    let task_delivery = delivery.clone();
    state.tasks.spawn(async move {
        let mut cursor = None;
        loop {
            tokio::select! {
                biased;
                () = shutdown.cancelled() => break,
                () = task_delivery.wake.notified() => {}
            }
            let Some(state) = weak.upgrade() else {
                break;
            };
            deliver_template_events(&state, &template_id, &task_delivery, &mut cursor).await;
        }
    });
}

async fn accepted_proactive_cursors(
    state: &DaemonState,
    cursors: HashMap<String, u64>,
    event_log: Option<&str>,
) -> Result<HashMap<String, u64>, RpcError> {
    if cursors.is_empty() {
        return Ok(cursors);
    }
    let current = state
        .runtime
        .event_log_id()
        .await
        .map_err(|e| RpcError::internal(e.to_string()))?;
    if event_log != Some(current.as_str()) {
        return Ok(HashMap::new());
    }
    let head = state
        .runtime
        .event_log_head()
        .await
        .map_err(|e| RpcError::internal(e.to_string()))?;
    if cursors.values().any(|&cursor| cursor > head) {
        state
            .runtime
            .renew_event_log_id()
            .await
            .map_err(|e| RpcError::internal(e.to_string()))?;
        return Ok(HashMap::new());
    }
    Ok(cursors)
}

async fn deliver_template_events(
    state: &Arc<DaemonState>,
    template_id: &str,
    delivery: &TemplateDelivery,
    cursor: &mut Option<u64>,
) {
    let mut position = match *cursor {
        Some(position) => position,
        None => match state.runtime.proactive_boot_cursor().await {
            Ok(boot) => boot,
            Err(error) => {
                tracing::warn!(error = %error, "proactive events not read");
                return;
            }
        },
    };
    'pass: loop {
        let Some(peer) = state.hub.resolve_template_owner_peer(template_id).await else {
            break;
        };
        if let Some(rewind) = delivery.take_rewind_for(peer.conn_id) {
            position = rewind;
        }
        let (head, event_log) = match (
            state.runtime.event_log_head().await,
            state.runtime.event_log_id().await,
        ) {
            (Ok(head), Ok(event_log)) => (head, event_log),
            (Err(error), _) | (_, Err(error)) => {
                tracing::warn!(error = %error, "proactive events not read");
                break;
            }
        };
        if position >= head {
            break;
        }
        loop {
            let page = match state
                .runtime
                .proactive_events_after(Some(template_id), position, PROACTIVE_PUMP_PAGE)
                .await
            {
                Ok(page) => page,
                Err(error) => {
                    tracing::warn!(error = %error, "proactive events not read");
                    break 'pass;
                }
            };
            let full = page.len() == PROACTIVE_PUMP_PAGE;
            for entry in page {
                if delivery.rewind_pending_for(peer.conn_id) {
                    continue 'pass;
                }
                let next = entry.cursor;
                if let Some((method, mut payload)) = proactive_notification(state, entry).await {
                    payload["event_log"] = json!(event_log);
                    let sent = tokio::time::timeout(
                        PROACTIVE_SEND_TIMEOUT,
                        state
                            .hub
                            .notify_peer_reliable(peer.conn_id, method, payload),
                    )
                    .await;
                    if !matches!(sent, Ok(true)) {
                        break 'pass;
                    }
                }
                position = next;
            }
            if !full {
                position = position.max(head);
                break 'pass;
            }
        }
    }
    *cursor = Some(position);
}

async fn proactive_notification(
    state: &DaemonState,
    entry: ProactiveEventRecord,
) -> Option<(&'static str, Value)> {
    let record = entry.record;
    let (template_id, key) = record.instance_id.split_once(':')?;
    let scheduled = is_scheduled_turn(&record.turn_id);
    let (notification, outcome, mut payload) = match record.event {
        HostEvent::ProactiveCheckFailed { check_id, error } => (
            Notification::ProactiveCheckFailedLive,
            None,
            json!({ "check_id": check_id, "error": error }),
        ),
        HostEvent::TurnSuspended {
            turn_id,
            interaction,
        } => {
            let mut fields = format_turn_suspended_fields(
                &record.instance_id,
                &turn_id,
                &interaction,
                record.event_seq,
                0,
            );
            if let Some(obj) = fields.as_object_mut() {
                obj.remove("stream_seq");
            }
            (
                if scheduled {
                    Notification::ScheduleTurnSuspended
                } else {
                    Notification::ProactiveTurnSuspended
                },
                None,
                fields,
            )
        }
        HostEvent::TurnFinished { turn_id, outcome } => {
            let model_info = state.runtime.template_primary_model(template_id).await;
            let (_, outcome_label, mut fields) = format_turn_finished_fields(
                &record.instance_id,
                &turn_id,
                &outcome,
                record.event_seq,
                0,
                model_info.as_ref(),
                state.runtime.pricing(),
            );
            if let Some(obj) = fields.as_object_mut() {
                obj.remove("stream_seq");
            }
            (
                if scheduled {
                    Notification::ScheduleTurnFinished
                } else {
                    Notification::ProactiveTurnFinished
                },
                Some(outcome_label),
                fields,
            )
        }
        _ => return None,
    };
    if let Some(outcome) = outcome {
        payload["outcome"] = json!(outcome);
    }
    payload["instance_id"] = json!(record.instance_id);
    payload["template_id"] = json!(template_id);
    payload["key"] = json!(key);
    payload["event_seq"] = json!(record.event_seq);
    payload["durable"] = json!(true);
    payload["cursor"] = json!(entry.cursor);
    payload["proactive"] = json!(!scheduled);
    payload["source"] = json!(if scheduled { "schedule" } else { "proactive" });
    Some((notification.name(), payload))
}

async fn forward_live_proactive_event(
    state: &DaemonState,
    instance_id: &InstanceId,
    method: &'static str,
    mut payload: Value,
) {
    let canonical = instance_id.canonical();
    payload["instance_id"] = json!(canonical);
    payload["template_id"] = json!(instance_id.template_id);
    payload["key"] = json!(instance_id.key);
    payload["proactive"] = json!(true);
    payload["durable"] = json!(false);
    let Ok(peer) = state
        .hub
        .resolve_template_peer(&instance_id.template_id)
        .await
    else {
        tracing::warn!(
            method = %method,
            instance_id = %canonical,
            "no host is connected to receive the notification"
        );
        return;
    };
    let _ = tokio::time::timeout(
        PROACTIVE_SEND_TIMEOUT,
        state
            .hub
            .notify_peer_reliable(peer.conn_id, method, payload),
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::read_frame;
    use borril_runtime::{OutputHygiene, SqliteStore};

    #[test]
    fn a_request_for_a_leased_session_is_refused_as_retryable() {
        let error = runtime_rpc_error(RuntimeError::Store(StoreError::AlreadyLeased {
            instance_id: "support:ada".into(),
        }));
        assert_eq!(error.code, crate::wire::OVERLOADED_CODE);
        assert!(error.data.unwrap()["retry_after_ms"].as_u64().unwrap() > 0);
    }

    #[test]
    fn every_stored_event_has_its_place_in_the_schema() {
        let schema: Value =
            serde_json::from_str(include_str!("../schema/durable-event.schema.json")).unwrap();
        let usage = borril_kernel::TokenUsage::default();
        let finished = |outcome| HostEvent::TurnFinished {
            turn_id: "t1".into(),
            outcome,
        };
        let moved = borril_kernel::HeadMoveReport {
            op_id: "op".into(),
            marker_seq: 1,
            from_seq: 1,
            to_seq: 2,
            turn_ids: Vec::new(),
            side_effects: Vec::new(),
        };
        let events = [
            finished(TurnOutcome::Completed {
                output: json!("done"),
                usage,
            }),
            finished(TurnOutcome::Failed {
                code: borril_kernel::FailureCode::Cancelled,
                detail: "stopped".into(),
                usage,
            }),
            finished(TurnOutcome::GateFailed {
                last_draft: json!("draft"),
                diagnostics: "wrong".into(),
                usage,
            }),
            HostEvent::TurnSuspended {
                turn_id: "t1".into(),
                interaction: borril_kernel::PendingInteraction {
                    interaction_id: "i1".into(),
                    kind: "ask".into(),
                    prompt: "?".into(),
                    payload: Value::Null,
                    on_steer: borril_kernel::OnSteerPolicy::Keep,
                },
            },
            HostEvent::InteractionAnswered {
                turn_id: "t1".into(),
                interaction_id: "i1".into(),
                approved: true,
                decision: ResumeDecision::Approve,
                by: None,
                principal: None,
                idempotency_key: None,
            },
            HostEvent::TurnsUndone(moved.clone()),
            HostEvent::TurnsRedone(moved),
            HostEvent::ProactiveCheckFailed {
                check_id: "c1".into(),
                error: "offline".into(),
            },
            HostEvent::FileSent {
                turn_id: "t1".into(),
                call_id: "c1".into(),
                artifact_id: "a1".into(),
                path: "%/r.md".into(),
                filename: "r.md".into(),
                media_type: "text/markdown".into(),
                encoding: "utf-8".into(),
                byte_len: 2,
                sha256: "00".into(),
                caption: Some("report".into()),
            },
        ];
        let mut kinds = HashSet::new();
        for event in events {
            assert!(stored_key(&event).is_some(), "{event:?}");
            let record = durable_record(
                borril_runtime::DurableEventRecord {
                    instance_id: "a:b".into(),
                    event_seq: 1,
                    turn_id: "t1".into(),
                    event,
                    created_at_ms: 1,
                },
                None,
                &borril_providers::PricingRegistry::default(),
            );
            let branch = schema["oneOf"]
                .as_array()
                .unwrap()
                .iter()
                .find(|branch| {
                    let kind = &branch["properties"]["type"];
                    kind["const"] == record["type"]
                        || kind["enum"]
                            .as_array()
                            .is_some_and(|kinds| kinds.contains(&record["type"]))
                })
                .unwrap_or_else(|| panic!("the schema has no {}", record["type"]));
            for field in branch["properties"]["data"]["required"].as_array().unwrap() {
                let field = field.as_str().unwrap();
                assert!(record["data"].get(field).is_some(), "{field} in {record}");
            }
            kinds.insert(record["type"].as_str().unwrap().to_string());
        }
        let named: HashSet<String> =
            serde_json::from_value(schema["properties"]["type"]["enum"].clone()).unwrap();
        assert_eq!(kinds, named);
    }

    #[tokio::test]
    async fn a_delta_never_overtakes_the_reliable_event_sent_before_it() {
        let frame = |seq, method: &str| SequencedFrame {
            seq,
            frame: WireFrame::notification(method, json!({})),
        };
        let (reliable_tx, mut reliable_rx) = mpsc::channel(4);
        let both_arrive_after_the_reliable_channel_was_polled = async {
            reliable_tx.try_send(frame(1, "stream.reset")).unwrap();
            Some(frame(2, "stream.delta"))
        };
        let (reliable, ephemeral) = next_frames(
            &mut reliable_rx,
            both_arrive_after_the_reliable_channel_was_polled,
        )
        .await;
        assert_eq!(reliable.expect("the reset comes too").seq, 1);
        assert_eq!(ephemeral.unwrap().seq, 2);
    }

    #[tokio::test]
    async fn a_frame_over_the_limit_is_replaced_by_a_small_one() {
        let huge = "A".repeat(MAX_FRAME_BYTES + 16);
        let hub = PeerRpcHub::new();
        let mut wire = Vec::new();
        for frame in [
            WireFrame::ok_response(json!(7), json!({ "blob": huge })),
            WireFrame::notification(
                "stream.delta",
                json!({ "instance_id": "a:b", "text": huge }),
            ),
            WireFrame::request(json!("cb"), "host.invoke_tool", json!({ "blob": huge })),
            WireFrame::notification("stream.end", json!({})),
        ] {
            write_frame_safe(&mut wire, &hub, 1, frame).await.unwrap();
        }
        let mut reader = wire.as_slice();
        let WireFrame::Response { id, result } = read_frame(&mut reader).await.unwrap() else {
            panic!("expected the response");
        };
        assert_eq!(id, json!(7));
        assert_eq!(
            result.unwrap_err().code,
            RpcError::response_too_large("").code
        );
        let WireFrame::Notification { method, params } = read_frame(&mut reader).await.unwrap()
        else {
            panic!("expected the notification");
        };
        assert_eq!(method, "stream.delta");
        assert_eq!(params["instance_id"], "a:b");
        assert_eq!(params["truncated"], true);
        assert!(params["original_bytes"].as_u64().unwrap() > MAX_FRAME_BYTES as u64);
        assert_eq!(
            read_frame(&mut reader).await.unwrap(),
            WireFrame::notification("stream.end", json!({}))
        );
        assert!(reader.is_empty());
    }

    #[tokio::test]
    async fn a_callback_over_the_frame_limit_fails_at_once() {
        let hub = PeerRpcHub::new();
        let (reliable_tx, mut reliable_rx) = mpsc::channel(8);
        let (ephemeral_tx, _ephemeral_rx) = mpsc::channel(8);
        let peer = PeerConnection {
            conn_id: 1,
            reliable_tx,
            ephemeral_tx,
            next_stream_seq: Arc::new(AtomicU64::new(1)),
            closed: Arc::new(AtomicBool::new(false)),
            opt_out_notifications: Arc::new(RwLock::new(HashSet::new())),
            protocol_version: Arc::new(StdMutex::new(PROTOCOL_VERSION.into())),
            load: None,
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let huge = json!({ "blob": "A".repeat(MAX_FRAME_BYTES + 16) });
        let (_, _, reply) = hub
            .call_peer_with_deadline(peer, "host.invoke_tool", huge, deadline)
            .await
            .unwrap();
        let sent = reliable_rx.recv().await.unwrap();
        let mut wire = Vec::new();
        write_frame_safe(&mut wire, &hub, 1, sent.frame)
            .await
            .unwrap();
        assert!(wire.is_empty());
        let refused = tokio::time::timeout(Duration::from_secs(1), reply)
            .await
            .expect("the caller must not wait for its timeout")
            .unwrap()
            .unwrap_err();
        assert_eq!(refused.code, RpcError::response_too_large("").code);
        assert_eq!(hub.pending_callback_count(), 0);
    }

    #[tokio::test]
    async fn events_pruned_past_a_subscriber_end_its_stream() {
        let script = vec![
            vec![
                borril_providers::ProviderEvent::TextDelta("hi".into()),
                borril_providers::ProviderEvent::Completed {
                    stop_reason: borril_kernel::StopReason::EndTurn,
                    usage: Default::default(),
                },
            ];
            3
        ];
        let provider = Arc::new(borril_providers::ScriptedProvider::new("mock", script));
        let runtime = BorrilRuntime::builder()
            .store(Arc::new(SqliteStore::open_in_memory().unwrap()))
            .provider(provider)
            .agent(borril_runtime::AgentDef::new("support").model("mock/m1"))
            .build()
            .await
            .unwrap();
        let state = DaemonState::new(runtime, Vec::new());
        let (reliable_tx, mut reliable_rx) = mpsc::channel(8);
        let (ephemeral_tx, _ephemeral_rx) = mpsc::channel(8);
        state
            .hub
            .register_connection(PeerConnection {
                conn_id: 1,
                reliable_tx,
                ephemeral_tx,
                next_stream_seq: Arc::new(AtomicU64::new(1)),
                closed: Arc::new(AtomicBool::new(false)),
                opt_out_notifications: Arc::new(RwLock::new(HashSet::new())),
                protocol_version: Arc::new(StdMutex::new(PROTOCOL_VERSION.into())),
                load: None,
            })
            .await;
        let session = state.runtime.session("support", "ada");
        session.run("one").await.unwrap();
        session.run("two").await.unwrap();
        state
            .runtime
            .gc(&borril_runtime::RetentionPolicy {
                prune_durable_events: true,
                ..Default::default()
            })
            .await
            .unwrap();
        session.run("three").await.unwrap();
        let id = session.instance_id().clone();
        let replay = OutboxReplay {
            state: &state,
            peer: &StreamPeer {
                conn_id: 1,
                stream_id: None,
            },
            instance_id: &id.canonical(),
            parsed_id: Some(&id),
            filter_turn_id: None,
            until_terminal: false,
            model_info: None,
            check_cursor: true,
        };
        for catching_up in [false, true] {
            let mut cursor = 1;
            let page = replay.page(&mut cursor, false, catching_up).await;
            assert!(page == OutboxPage::Finished);
            let WireFrame::Notification { method, params } =
                reliable_rx.recv().await.unwrap().frame
            else {
                panic!("expected a notification");
            };
            assert_eq!(method, "stream.gap");
            assert_eq!(params["kind"], "events");
            assert!(reliable_rx.try_recv().is_err());
        }
        let mut cursor = CursorBounds::of(&state, &id).await.unwrap().oldest_seq - 1;
        assert!(replay.page(&mut cursor, false, true).await == OutboxPage::Drained);
        assert_eq!(
            reliable_rx
                .recv()
                .await
                .map(|sent| matches!(sent.frame, WireFrame::Notification { .. })),
            Some(true)
        );
    }

    #[test]
    fn a_listed_url_shows_only_its_origin() {
        for (url, shown) in [
            ("https://host.example/v1", "https://host.example"),
            ("http://127.0.0.1:8080/mcp", "http://127.0.0.1:8080"),
            (
                "https://u:p@host.example/v1?key=k#f",
                "https://host.example",
            ),
            ("https://host.example?key=k@x", "https://host.example"),
            ("https://u:p@x@host.example", "https://host.example"),
            ("https:/u:p@host.example/v1", "https://host.example"),
            ("https:\\\\u:p@host.example/v1", "https://host.example"),
            ("https://host.example/s/t0ken/mcp", "https://host.example"),
            ("no-scheme/t0ken", ""),
        ] {
            assert_eq!(url_origin(url), shown, "{url}");
        }
    }

    fn host_session(conn_id: u64) -> ConnSession {
        let session = ConnSession::new(conn_id, PeerRole::Host);
        session.hello_done.store(true, Ordering::Release);
        session.set_role(PeerRole::Host);
        session
    }

    fn register(
        state: &Arc<DaemonState>,
        conn_id: u64,
        trust: &str,
    ) -> tokio::task::JoinHandle<Result<Value, RpcError>> {
        let state = state.clone();
        let params = json!({
            "name": "shared",
            "description": "Shared.",
            "concurrency": "exclusive",
            "trust": trust,
        });
        tokio::spawn(async move {
            handle_request(
                &state,
                &host_session(conn_id),
                "registry.register_tool",
                params,
                None,
            )
            .await
            .0
        })
    }

    #[tokio::test]
    async fn concurrent_tool_registrations_run_one_at_a_time() {
        let runtime = BorrilRuntime::new(
            Arc::new(SqliteStore::open_in_memory().unwrap()),
            OutputHygiene::default(),
        );
        let state = Arc::new(DaemonState::new(runtime, Vec::new()));
        let (mut arrived, permits) = state.registry_write_pause.arm();

        let first = register(&state, 1, "trusted");
        arrived.recv().await.unwrap();
        let second = register(&state, 2, "untrusted_external");
        assert!(
            tokio::time::timeout(Duration::from_millis(300), arrived.recv())
                .await
                .is_err(),
            "a second registration entered while the first was half written"
        );

        permits.add_permits(1);
        first.await.unwrap().unwrap();
        tokio::time::timeout(Duration::from_secs(2), arrived.recv())
            .await
            .expect("the second registration runs once the first is done")
            .unwrap();
        permits.add_permits(1);
        second.await.unwrap().unwrap();
        assert_eq!(
            state.tool_specs.read().await["shared"].0.trust,
            TrustLevel::UntrustedExternal
        );
    }
}
