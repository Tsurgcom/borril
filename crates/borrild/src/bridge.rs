use crate::pool::{HostPools, PoolItem, PoolLoad};
use crate::wire::{HOST_DISCONNECTED_CODE, RpcError, WireFrame};
use async_trait::async_trait;
use borril_kernel::{
    ContentPart, GateVerdict, OnSteerPolicy, PendingInteraction, ProfilePatch,
    ToolExecutionOutcome, TrustLevel,
};
use borril_providers::ProviderRequestOverrides;
use borril_runtime::tools::MAY_HAVE_RUN;
use borril_runtime::{
    ActorContext, AfterCompactInput, AfterToolInput, BeforeCompactDecision, BeforeCompactInput,
    BeforeProviderRequestInput, BeforeToolDecision, BeforeToolInput, HookHandler, OnYieldDecision,
    OnYieldInput, ReceiptSink, ToolHandler, ToolProgress, ToolProgressCallback,
    VerifierGateHandler,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::sync::{RwLock, mpsc, oneshot};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const CANCEL_GRACE_WINDOW: Duration = Duration::from_millis(250);

const DEFAULT_MAX_WALL_MS: u64 = 600_000;

#[derive(Clone, Debug)]
pub struct SequencedFrame {
    pub seq: u64,
    pub frame: WireFrame,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnerRef {
    pub conn_id: u64,
    pub host_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookErrorPolicy {
    Deny,
    Allow,
}

#[derive(Clone, Debug)]
pub struct OwnerHookRegistration {
    pub enabled_hooks: HashSet<String>,
    pub default_timeout_ms: u64,
    pub hook_timeouts_ms: HashMap<String, u64>,
    pub on_error: HashMap<String, HookErrorPolicy>,
}

impl OwnerHookRegistration {
    pub fn new(
        hooks: impl IntoIterator<Item = String>,
        default_timeout_ms: u64,
        hook_timeouts_ms: HashMap<String, u64>,
        on_error: HashMap<String, HookErrorPolicy>,
    ) -> Self {
        Self {
            enabled_hooks: hooks.into_iter().collect(),
            default_timeout_ms,
            hook_timeouts_ms,
            on_error,
        }
    }

    pub fn timeout_ms_for(&self, hook_name: &str) -> u64 {
        self.hook_timeouts_ms
            .get(hook_name)
            .copied()
            .unwrap_or(self.default_timeout_ms)
            .max(100)
    }

    pub fn longest_timeout_ms(&self) -> u64 {
        self.enabled_hooks
            .iter()
            .map(|name| self.timeout_ms_for(name))
            .max()
            .unwrap_or(0)
    }

    pub fn error_policy_for(&self, hook_name: &str) -> HookErrorPolicy {
        if let Some(p) = self.on_error.get(hook_name) {
            return *p;
        }
        if hook_name == "before_tool" {
            HookErrorPolicy::Deny
        } else {
            HookErrorPolicy::Allow
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EphemeralSendStatus {
    Sent,
    Dropped,
    Closed,
}

#[derive(Clone)]
pub struct PeerConnection {
    pub conn_id: u64,
    pub reliable_tx: mpsc::Sender<SequencedFrame>,
    pub ephemeral_tx: mpsc::Sender<SequencedFrame>,
    pub next_stream_seq: Arc<AtomicU64>,
    pub closed: Arc<AtomicBool>,
    pub opt_out_notifications: Arc<RwLock<HashSet<String>>>,
    pub protocol_version: Arc<StdMutex<String>>,
    pub(crate) load: Option<Arc<PoolLoad>>,
}

impl PeerConnection {
    pub fn next_seq(&self) -> u64 {
        self.next_stream_seq.fetch_add(1, Ordering::AcqRel)
    }

    fn marks_durable(&self) -> bool {
        crate::wire::version_at_least(
            &self
                .protocol_version
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
            DURABLE_MARKER_VERSION,
        )
    }
}

/// The protocol version from which every event notification says whether it is durable.
pub const DURABLE_MARKER_VERSION: &str = "0.16";

/// Shapes an event notification for a peer: a peer that speaks [`DURABLE_MARKER_VERSION`]
/// keeps `durable` and gets `event_seq` only on durable events; an older peer keeps
/// `event_seq` and never sees `durable`.
fn shape_event_for_peer(conn: &PeerConnection, mut params: Value) -> Value {
    if let Some(fields) = params.as_object_mut()
        && let Some(durable) = fields.get("durable").map(|d| d.as_bool() == Some(true))
    {
        if !conn.marks_durable() {
            fields.remove("durable");
        } else if !durable {
            fields.remove("event_seq");
        }
    }
    params
}

struct HookCancel {
    turn_id: String,
    token: CancellationToken,
}

struct PendingCallback {
    conn_id: u64,
    sender: oneshot::Sender<Result<Value, RpcError>>,
    _load: Option<Arc<PoolLoad>>,
}

struct OpenToolCall {
    conn_id: u64,
    heartbeats: mpsc::Sender<Option<String>>,
    receipts: ReceiptSink,
}

pub struct PeerRpcHub {
    next_conn_id: AtomicU64,
    next_cancel_id: AtomicU64,
    peers: RwLock<HashMap<u64, PeerConnection>>,
    host_peers: RwLock<HashMap<u64, String>>,
    callback_peer_id: RwLock<Option<u64>>,
    pending_callbacks: StdMutex<HashMap<String, PendingCallback>>,
    open_calls: StdMutex<HashMap<String, OpenToolCall>>,
    instance_cancels: StdMutex<HashMap<String, HashMap<u64, HookCancel>>>,
    tool_owners: RwLock<HashMap<String, OwnerRef>>,
    tool_timeouts: StdMutex<HashMap<String, (u64, u64)>>,
    template_owners: RwLock<HashMap<String, OwnerRef>>,
    template_tool_owners: RwLock<HashMap<String, TemplateToolOwners>>,
    gate_owners: RwLock<HashMap<String, OwnerRef>>,
    hooks: RwLock<HashMap<HookOwnerKey, OwnerHookRegistration>>,
    pools: Arc<StdMutex<HostPools>>,
    #[doc(hidden)]
    pub hook_owner_pause: TestPause,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum HookOwnerKey {
    Conn(u64),
    Host(String),
}

type TemplateToolOwners = std::collections::BTreeMap<u64, HashMap<String, OwnerRef>>;

/// A point where a test can hold a task to force an interleaving.
///
/// Unarmed, [`TestPause::point`] returns at once. Production code never arms it.
#[doc(hidden)]
#[derive(Clone, Default)]
pub struct TestPause {
    armed: Arc<StdMutex<Option<ArmedPause>>>,
}

type ArmedPause = (mpsc::UnboundedSender<()>, Arc<tokio::sync::Semaphore>);

impl TestPause {
    /// Makes every later [`point`](Self::point) report its arrival and wait for a permit.
    pub fn arm(&self) -> (mpsc::UnboundedReceiver<()>, Arc<tokio::sync::Semaphore>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let permits = Arc::new(tokio::sync::Semaphore::new(0));
        *self.armed.lock().unwrap_or_else(|e| e.into_inner()) = Some((tx, permits.clone()));
        (rx, permits)
    }

    /// Reports arrival and waits for a permit when armed.
    pub async fn point(&self) {
        let armed = self.armed.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some((arrived, permits)) = armed {
            let _ = arrived.send(());
            if let Ok(permit) = permits.acquire().await {
                permit.forget();
            }
        }
    }
}

impl Default for PeerRpcHub {
    fn default() -> Self {
        Self::new()
    }
}

impl PeerRpcHub {
    pub fn new() -> Self {
        Self {
            next_conn_id: AtomicU64::new(1),
            next_cancel_id: AtomicU64::new(1),
            peers: RwLock::new(HashMap::new()),
            host_peers: RwLock::new(HashMap::new()),
            callback_peer_id: RwLock::new(None),
            pending_callbacks: StdMutex::new(HashMap::new()),
            open_calls: StdMutex::new(HashMap::new()),
            instance_cancels: StdMutex::new(HashMap::new()),
            tool_owners: RwLock::new(HashMap::new()),
            tool_timeouts: StdMutex::new(HashMap::new()),
            template_owners: RwLock::new(HashMap::new()),
            template_tool_owners: RwLock::new(HashMap::new()),
            gate_owners: RwLock::new(HashMap::new()),
            hooks: RwLock::new(HashMap::new()),
            pools: Arc::new(StdMutex::new(HostPools::default())),
            hook_owner_pause: TestPause::default(),
        }
    }

    fn pools(&self) -> std::sync::MutexGuard<'_, HostPools> {
        self.pools.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn alloc_conn_id(&self) -> u64 {
        self.next_conn_id.fetch_add(1, Ordering::SeqCst)
    }

    pub async fn register_connection(&self, conn: PeerConnection) {
        self.peers.write().await.insert(conn.conn_id, conn);
    }

    pub async fn set_opt_out_notifications(&self, conn_id: u64, methods: HashSet<String>) {
        if let Some(peer) = self.peers.read().await.get(&conn_id).cloned() {
            *peer.opt_out_notifications.write().await = methods;
        }
    }

    pub async fn promote_host_peer(
        &self,
        conn_id: u64,
        host_id: String,
        takeover: bool,
    ) -> Result<(), RpcError> {
        self.promote(conn_id, host_id, takeover, None).await
    }

    /// Makes the connection a member of host pool `pool`, beside the pool's other members.
    ///
    /// Fails with a conflict while a host outside the pool is live, unless `takeover` is
    /// set; `takeover` also lets the member's definitions replace the pool's.
    pub async fn promote_pool_member(
        &self,
        conn_id: u64,
        pool: &str,
        takeover: bool,
    ) -> Result<(), RpcError> {
        self.promote(conn_id, pool.to_string(), takeover, Some(pool))
            .await
    }

    async fn promote(
        &self,
        conn_id: u64,
        host_id: String,
        takeover: bool,
        pool: Option<&str>,
    ) -> Result<(), RpcError> {
        let peers = self.peers.read().await;
        if !peers.contains_key(&conn_id) {
            return Err(RpcError::host_disconnected());
        }
        let mut hosts = self.host_peers.write().await;
        {
            let mut pools = self.pools();
            let mut others = hosts.keys().copied().filter(|&cid| cid != conn_id);
            match pool {
                Some(name) => {
                    if others.any(|cid| pools.pool_of(cid) != Some(name)) && !takeover {
                        return Err(RpcError::conflict(format!(
                            "another host connection outside host pool '{name}' is already \
                             active; stop it first, or join with takeover: true"
                        )));
                    }
                    pools.join(conn_id, name.to_string(), takeover);
                }
                None => {
                    if pools.is_live_pool(&host_id) {
                        return Err(RpcError::conflict(format!(
                            "host_id '{host_id}' names a live host pool; join it with \
                             pool: '{host_id}'"
                        )));
                    }
                    if others.next().is_some() && !takeover {
                        return Err(RpcError::conflict(
                            "another host connection is already active; pass takeover: true or connect with role: 'observer'",
                        ));
                    }
                }
            }
        }
        hosts.insert(conn_id, host_id);
        *self.callback_peer_id.write().await = Some(conn_id);
        Ok(())
    }

    /// Whether host pool `pool` has a live member.
    pub fn is_live_pool(&self, pool: &str) -> bool {
        self.pools().is_live_pool(pool)
    }

    /// Whether the connection is a host pool member.
    pub fn in_pool(&self, conn_id: u64) -> bool {
        self.pools().pool_of(conn_id).is_some()
    }

    /// Refuses a pool member's definition that differs from the one its pool runs.
    pub fn check_pool_definition(
        &self,
        conn_id: u64,
        item: &PoolItem,
        definition: &Value,
    ) -> Result<(), RpcError> {
        self.pools().check(conn_id, item, definition)
    }

    /// Records a definition a pool member registered.
    pub fn record_pool_definition(&self, conn_id: u64, item: PoolItem, definition: Value) {
        self.pools().record(conn_id, item, definition);
    }

    /// The host pools, their members and each member's registration digest.
    pub fn pool_stats(&self) -> Value {
        self.pools().stats()
    }

    async fn pool_peer(&self, pool: &str, needs: &[PoolItem]) -> Result<PeerConnection, RpcError> {
        let peers = self.peers.read().await;
        let live: BTreeSet<u64> = peers
            .iter()
            .filter(|(_, conn)| !conn.closed.load(Ordering::Acquire))
            .map(|(&cid, _)| cid)
            .collect();
        let chosen = {
            let mut pools = self.pools();
            match pools.choose(pool, &live, needs) {
                Some(chosen) => chosen,
                None if pools.is_serving(pool, &live) => {
                    return Err(RpcError::not_in_pool(pool, needs));
                }
                None => return Err(RpcError::host_disconnected()),
            }
        };
        let load = Arc::new(PoolLoad::new(self.pools.clone(), chosen));
        let mut peer = peers
            .get(&chosen)
            .cloned()
            .ok_or_else(RpcError::host_disconnected)?;
        peer.load = Some(load);
        Ok(peer)
    }

    pub async fn promote_callback_peer(&self, conn_id: u64) {
        let _ = self
            .promote_host_peer(conn_id, format!("host_{conn_id}"), true)
            .await;
    }

    pub async fn host_id_for_conn(&self, conn_id: u64) -> Option<String> {
        self.host_peers.read().await.get(&conn_id).cloned()
    }

    pub async fn record_tool_owner(&self, tool_name: String, owner: OwnerRef) {
        self.tool_owners.write().await.insert(tool_name, owner);
    }

    pub fn record_tool_timeout(&self, tool_name: String, timeout_ms: u64, max_wall_ms: u64) {
        self.tool_timeouts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(tool_name, (timeout_ms, max_wall_ms));
    }

    fn tool_timeout(&self, tool_name: &str) -> Option<(u64, u64)> {
        self.tool_timeouts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(tool_name)
            .copied()
    }

    pub async fn record_template_owner(
        &self,
        template_id: String,
        generation: u64,
        live_generations: &HashSet<u64>,
        tool_names: &[String],
        owner: OwnerRef,
    ) {
        self.template_owners
            .write()
            .await
            .insert(template_id.clone(), owner.clone());
        let mut tt = self.template_tool_owners.write().await;
        let tools = self.tool_owners.read().await;
        let mut owners = HashMap::new();
        for tname in tool_names {
            if let Some(t_owner) = tools.get(tname) {
                if t_owner.conn_id == owner.conn_id || t_owner.host_id == owner.host_id {
                    owners.insert(tname.clone(), owner.clone());
                } else {
                    owners.insert(tname.clone(), t_owner.clone());
                }
            }
        }
        let generations = tt.entry(template_id).or_default();
        generations.retain(|g, _| live_generations.contains(g));
        generations.insert(generation, owners);
    }

    pub async fn resolve_template_peer(
        &self,
        template_id: &str,
    ) -> Result<PeerConnection, RpcError> {
        let owner = self.template_owners.read().await.get(template_id).cloned();
        let needs = [PoolItem::Template(template_id.to_string())];
        if let Some(owner) = owner
            && let Ok(peer) = self.resolve_owner_peer(&owner, &needs).await
        {
            return Ok(peer);
        }
        self.resolve_default_host_peer().await
    }

    pub async fn owned_templates(&self) -> Vec<String> {
        self.template_owners.read().await.keys().cloned().collect()
    }

    pub async fn resolve_template_owner_peer(&self, template_id: &str) -> Option<PeerConnection> {
        let owner = self
            .template_owners
            .read()
            .await
            .get(template_id)
            .cloned()?;
        self.resolve_owner_peer(&owner, &[PoolItem::Template(template_id.to_string())])
            .await
            .ok()
    }

    pub async fn record_gate_owner(&self, gate_key: String, owner: OwnerRef) {
        self.gate_owners.write().await.insert(gate_key, owner);
    }

    pub async fn set_owner_hooks(&self, owner: &OwnerRef, reg: Option<OwnerHookRegistration>) {
        match reg {
            Some(registration) => {
                let mut hooks = self.hooks.write().await;
                hooks.insert(HookOwnerKey::Conn(owner.conn_id), registration.clone());
                hooks.insert(HookOwnerKey::Host(owner.host_id.clone()), registration);
            }
            None => {
                let host_shared = self
                    .host_peers
                    .read()
                    .await
                    .iter()
                    .any(|(conn_id, host_id)| {
                        *conn_id != owner.conn_id && host_id == &owner.host_id
                    });
                self.remove_owner_hooks(owner, host_shared).await;
            }
        }
    }

    async fn remove_owner_hooks(&self, owner: &OwnerRef, host_shared: bool) {
        let replacements: Vec<u64> = if host_shared {
            self.host_peers
                .read()
                .await
                .iter()
                .filter(|(conn_id, host_id)| {
                    **conn_id != owner.conn_id && *host_id == &owner.host_id
                })
                .map(|(conn_id, _)| *conn_id)
                .collect()
        } else {
            Vec::new()
        };
        let mut hooks = self.hooks.write().await;
        hooks.remove(&HookOwnerKey::Conn(owner.conn_id));
        hooks.remove(&HookOwnerKey::Host(owner.host_id.clone()));
        for conn_id in replacements {
            if let Some(reg) = hooks.get(&HookOwnerKey::Conn(conn_id)).cloned() {
                hooks.insert(HookOwnerKey::Host(owner.host_id.clone()), reg);
                break;
            }
        }
    }

    pub async fn longest_hook_timeout_ms(&self) -> u64 {
        self.hooks
            .read()
            .await
            .values()
            .map(OwnerHookRegistration::longest_timeout_ms)
            .max()
            .unwrap_or(0)
    }

    pub async fn active_hook_names(&self) -> Vec<String> {
        let hooks = self.hooks.read().await;
        let mut set: HashSet<String> = HashSet::new();
        for reg in hooks.values() {
            for h in &reg.enabled_hooks {
                set.insert(h.clone());
            }
        }
        let mut out: Vec<String> = set.into_iter().collect();
        out.sort();
        out
    }

    pub async fn detach_peer(&self, conn_id: u64) {
        if let Some(peer) = self.peers.write().await.remove(&conn_id) {
            let mut pending = self
                .pending_callbacks
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            peer.closed.store(true, Ordering::Release);

            let to_fail: Vec<String> = pending
                .iter()
                .filter(|(_, cb)| cb.conn_id == conn_id)
                .map(|(k, _)| k.clone())
                .collect();
            for key in to_fail {
                if let Some(cb) = pending.remove(&key) {
                    let _ = cb.sender.send(Err(RpcError::host_disconnected()));
                }
            }
        }

        self.pools().leave(conn_id);
        let detached_host = {
            let mut hosts = self.host_peers.write().await;
            let detached = hosts.remove(&conn_id);
            let mut cb_id = self.callback_peer_id.write().await;
            if *cb_id == Some(conn_id) {
                *cb_id = hosts.keys().next().copied();
            }
            detached
        };
        let survivors: Vec<u64> = match &detached_host {
            Some(host_id) => self
                .host_peers
                .read()
                .await
                .iter()
                .filter(|(_, remaining)| *remaining == host_id)
                .map(|(conn_id, _)| *conn_id)
                .collect(),
            None => Vec::new(),
        };
        let mut hooks = self.hooks.write().await;
        hooks.remove(&HookOwnerKey::Conn(conn_id));
        if let Some(host_id) = detached_host {
            let replacement = survivors
                .iter()
                .find_map(|survivor| hooks.get(&HookOwnerKey::Conn(*survivor)).cloned());
            if let Some(reg) = replacement {
                hooks.insert(HookOwnerKey::Host(host_id), reg);
            }
        }
    }

    pub async fn connected_peer_count(&self) -> usize {
        self.peers.read().await.len()
    }

    pub async fn callback_peer_id(&self) -> Option<u64> {
        *self.callback_peer_id.read().await
    }

    pub fn pending_callback_count(&self) -> usize {
        self.pending_callbacks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    pub fn complete_callback(
        &self,
        responding_conn_id: u64,
        id: &Value,
        result: Result<Value, RpcError>,
    ) -> bool {
        let key = match id {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        let cb = {
            let mut guard = self
                .pending_callbacks
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            match guard.get(&key) {
                Some(entry) if entry.conn_id == responding_conn_id => guard.remove(&key),
                _ => None,
            }
        };
        if let Some(entry) = cb {
            let _ = entry.sender.send(result);
            true
        } else {
            false
        }
    }

    pub fn record_tool_heartbeat(
        &self,
        conn_id: u64,
        call_id: &str,
        progress_text: Option<String>,
    ) -> bool {
        let guard = self.open_calls.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(call) = guard.get(call_id)
            && call.conn_id == conn_id
        {
            let _ = call.heartbeats.try_send(progress_text);
            return true;
        }
        false
    }

    pub fn open_call_receipts(&self, conn_id: u64, call_id: &str) -> Option<ReceiptSink> {
        self.open_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(call_id)
            .filter(|call| call.conn_id == conn_id)
            .map(|call| call.receipts.clone())
    }

    fn register_instance_cancel(
        &self,
        instance_id: &str,
        turn_id: &str,
    ) -> (u64, CancellationToken) {
        let cid = self.next_cancel_id.fetch_add(1, Ordering::SeqCst);
        let tok = CancellationToken::new();
        let mut map = self
            .instance_cancels
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.entry(instance_id.to_string()).or_default().insert(
            cid,
            HookCancel {
                turn_id: turn_id.to_string(),
                token: tok.clone(),
            },
        );
        (cid, tok)
    }

    fn remove_instance_cancel(&self, instance_id: &str, cid: u64) {
        let mut map = self
            .instance_cancels
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(inner) = map.get_mut(instance_id) {
            inner.remove(&cid);
            if inner.is_empty() {
                map.remove(instance_id);
            }
        }
    }

    /// Cancels the hook calls an instance waits for: those of `turn_id`, or all of them.
    pub fn cancel_hook_calls(&self, instance_id: &str, turn_id: Option<&str>) {
        let tokens: Vec<CancellationToken> = {
            let map = self
                .instance_cancels
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.get(instance_id)
                .into_iter()
                .flat_map(HashMap::values)
                .filter(|call| turn_id.is_none_or(|turn_id| call.turn_id == turn_id))
                .map(|call| call.token.clone())
                .collect()
        };
        for tok in tokens {
            tok.cancel();
        }
    }

    pub async fn notify_peer_reliable(
        &self,
        conn_id: u64,
        method: impl Into<String>,
        params: Value,
    ) -> bool {
        let method = method.into();
        let peer = self.peers.read().await.get(&conn_id).cloned();
        let Some(conn) = peer else {
            return false;
        };
        if conn.opt_out_notifications.read().await.contains(&method)
            || (method == crate::methods::Notification::InteractionAnswered.name()
                && !conn.marks_durable())
        {
            return true;
        }
        let params = shape_event_for_peer(&conn, params);
        let seq = conn.next_seq();
        conn.reliable_tx
            .send(SequencedFrame {
                seq,
                frame: WireFrame::notification(method, params),
            })
            .await
            .is_ok()
    }

    pub async fn notify_peer_ephemeral(
        &self,
        conn_id: u64,
        method: impl Into<String>,
        params: Value,
    ) -> EphemeralSendStatus {
        let method = method.into();
        let peer = self.peers.read().await.get(&conn_id).cloned();
        let Some(conn) = peer else {
            return EphemeralSendStatus::Closed;
        };
        if conn.opt_out_notifications.read().await.contains(&method) {
            return EphemeralSendStatus::Sent;
        }
        let params = shape_event_for_peer(&conn, params);
        let seq = conn.next_seq();
        match conn.ephemeral_tx.try_send(SequencedFrame {
            seq,
            frame: WireFrame::notification(method, params),
        }) {
            Ok(()) => EphemeralSendStatus::Sent,
            Err(mpsc::error::TrySendError::Full(_)) => EphemeralSendStatus::Dropped,
            Err(mpsc::error::TrySendError::Closed(_)) => EphemeralSendStatus::Closed,
        }
    }

    pub fn try_notify_peer_control(
        &self,
        peer: &PeerConnection,
        method: impl Into<String>,
        params: Value,
    ) {
        let _ = peer.reliable_tx.try_send(SequencedFrame {
            seq: 0,
            frame: WireFrame::notification(method, params),
        });
    }

    async fn resolve_owner_peer(
        &self,
        owner: &OwnerRef,
        needs: &[PoolItem],
    ) -> Result<PeerConnection, RpcError> {
        if self.is_live_pool(&owner.host_id) {
            return self.pool_peer(&owner.host_id, needs).await;
        }
        let peers = self.peers.read().await;
        if let Some(conn) = peers.get(&owner.conn_id)
            && !conn.closed.load(Ordering::Acquire)
        {
            return Ok(conn.clone());
        }
        let hosts = self.host_peers.read().await;
        for (&cid, hid) in hosts.iter() {
            if *hid == owner.host_id
                && let Some(conn) = peers.get(&cid)
                && !conn.closed.load(Ordering::Acquire)
            {
                return Ok(conn.clone());
            }
        }
        Err(RpcError::host_disconnected())
    }

    pub async fn resolve_tool_peer(
        &self,
        template_id: &str,
        generation: u64,
        tool_name: &str,
    ) -> Result<PeerConnection, RpcError> {
        let owner = {
            let tt = self.template_tool_owners.read().await;
            tt.get(template_id)
                .and_then(|generations| {
                    generations
                        .get(&generation)
                        .or_else(|| generations.values().next_back())
                })
                .and_then(|owners| owners.get(tool_name))
                .cloned()
        };
        let owner = match owner {
            Some(owner) => Some(owner),
            None => self.tool_owners.read().await.get(tool_name).cloned(),
        };
        let Some(owner) = owner else {
            return self.resolve_default_host_peer().await;
        };
        let tool = PoolItem::Tool(tool_name.to_string());
        let needs = if self.pools().has_definition(&owner.host_id, &tool) {
            tool
        } else {
            PoolItem::Template(template_id.to_string())
        };
        self.resolve_owner_peer(&owner, &[needs]).await
    }

    pub async fn resolve_gate_peer(
        &self,
        template_id: &str,
        port_id: &str,
    ) -> Result<PeerConnection, RpcError> {
        let gate_key = format!("{template_id}:{port_id}");
        let needs = [PoolItem::Template(template_id.to_string())];
        if let Some(owner) = self.gate_owners.read().await.get(&gate_key).cloned() {
            return self.resolve_owner_peer(&owner, &needs).await;
        }
        if let Some(owner) = self.template_owners.read().await.get(template_id).cloned() {
            return self.resolve_owner_peer(&owner, &needs).await;
        }
        self.resolve_default_host_peer().await
    }

    async fn resolve_hook_owner(
        &self,
        instance_id: &str,
    ) -> Option<(OwnerRef, OwnerHookRegistration)> {
        let template_id = instance_id.split(':').next().unwrap_or(instance_id);
        let owner = self.template_owners.read().await.get(template_id).cloned();

        if let Some(owner) = owner {
            let hooks = self.hooks.read().await;
            if let Some(reg) = hooks.get(&HookOwnerKey::Conn(owner.conn_id)).cloned() {
                return Some((owner, reg));
            }
            if let Some(reg) = hooks
                .get(&HookOwnerKey::Host(owner.host_id.clone()))
                .cloned()
            {
                return Some((owner, reg));
            }
            return None;
        }

        let cb_id = (*self.callback_peer_id.read().await)?;
        self.hook_owner_pause.point().await;
        let reg = self
            .hooks
            .read()
            .await
            .get(&HookOwnerKey::Conn(cb_id))
            .cloned()?;
        let host_id = self
            .host_peers
            .read()
            .await
            .get(&cb_id)
            .cloned()
            .unwrap_or_default();
        Some((
            OwnerRef {
                conn_id: cb_id,
                host_id,
            },
            reg,
        ))
    }

    async fn resolve_default_host_peer(&self) -> Result<PeerConnection, RpcError> {
        let cb_conn_id = self
            .callback_peer_id
            .read()
            .await
            .ok_or_else(RpcError::host_disconnected)?;
        let pool = self.pools().pool_of(cb_conn_id).map(str::to_string);
        if let Some(pool) = pool {
            return self.pool_peer(&pool, &[]).await;
        }
        self.peers
            .read()
            .await
            .get(&cb_conn_id)
            .cloned()
            .ok_or_else(RpcError::host_disconnected)
    }

    pub async fn call_peer_with_deadline(
        &self,
        mut peer: PeerConnection,
        method: impl Into<String>,
        params: Value,
        deadline: Instant,
    ) -> Result<
        (
            String,
            PeerConnection,
            oneshot::Receiver<Result<Value, RpcError>>,
        ),
        RpcError,
    > {
        let rpc_id = format!("cb_{}", Uuid::new_v4().simple());
        let (tx, rx) = oneshot::channel();

        {
            let mut pending = self
                .pending_callbacks
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if peer.closed.load(Ordering::Acquire) {
                return Err(RpcError::host_disconnected());
            }
            pending.insert(
                rpc_id.clone(),
                PendingCallback {
                    conn_id: peer.conn_id,
                    sender: tx,
                    _load: peer.load.take(),
                },
            );
        }

        let frame = SequencedFrame {
            seq: 0,
            frame: WireFrame::request(Value::String(rpc_id.clone()), method, params),
        };
        match tokio::time::timeout_at(deadline, peer.reliable_tx.send(frame)).await {
            Ok(Ok(())) => Ok((rpc_id, peer, rx)),
            Ok(Err(_)) => {
                self.cancel_pending(&rpc_id);
                Err(RpcError::host_disconnected())
            }
            Err(_) => {
                self.cancel_pending(&rpc_id);
                Err(RpcError::timeout(
                    "timed out enqueuing callback to stalled host connection",
                ))
            }
        }
    }

    pub fn cancel_pending(&self, rpc_id: &str) {
        self.pending_callbacks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(rpc_id);
    }

    fn open_call(
        &self,
        conn_id: u64,
        call_id: String,
        receipts: ReceiptSink,
    ) -> mpsc::Receiver<Option<String>> {
        let (heartbeats, rx) = mpsc::channel(16);
        self.open_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                call_id,
                OpenToolCall {
                    conn_id,
                    heartbeats,
                    receipts,
                },
            );
        rx
    }

    fn close_call(&self, call_id: &str) {
        self.open_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(call_id);
    }
}

struct OpenCallGuard {
    hub: Arc<PeerRpcHub>,
    call_id: String,
}

impl Drop for OpenCallGuard {
    fn drop(&mut self) {
        self.hub.close_call(&self.call_id);
    }
}

struct InstanceCancelGuard {
    hub: Arc<PeerRpcHub>,
    instance_id: String,
    cancel_id: u64,
}

impl Drop for InstanceCancelGuard {
    fn drop(&mut self) {
        self.hub
            .remove_instance_cancel(&self.instance_id, self.cancel_id);
    }
}

struct PendingCallbackGuard {
    hub: Arc<PeerRpcHub>,
    rpc_id: String,
    peer: PeerConnection,
    cancel_tool_call_id: Option<String>,
    settled: bool,
}

impl PendingCallbackGuard {
    fn mark_settled(&mut self) {
        self.settled = true;
    }

    fn send_cancel_notifications(&self) {
        self.hub.try_notify_peer_control(
            &self.peer,
            crate::methods::Notification::HostCancel.name(),
            json!({ "rpc_id": self.rpc_id }),
        );
        if let Some(ref call_id) = self.cancel_tool_call_id {
            self.hub.try_notify_peer_control(
                &self.peer,
                crate::methods::Notification::HostCancelTool.name(),
                json!({ "call_id": call_id, "rpc_id": self.rpc_id }),
            );
        }
    }

    fn cancel_and_notify(&mut self) {
        self.hub.cancel_pending(&self.rpc_id);
        self.send_cancel_notifications();
        self.mark_settled();
    }
}

impl Drop for PendingCallbackGuard {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        self.cancel_and_notify();
    }
}

pub struct RemoteHostTool {
    pub tool_name: String,
    pub timeout_ms: u64,
    pub max_wall_ms: u64,
    pub hub: Arc<PeerRpcHub>,
    pub progress: Option<ToolProgressCallback>,
}

impl RemoteHostTool {
    pub fn new(tool_name: String, timeout_ms: u64, hub: Arc<PeerRpcHub>) -> Self {
        Self {
            tool_name,
            timeout_ms,
            max_wall_ms: DEFAULT_MAX_WALL_MS.max(timeout_ms),
            hub,
            progress: None,
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum HostToolReply {
    Ok {
        content: Value,
        #[serde(default)]
        profile_patch: Option<ProfilePatch>,
        #[serde(default)]
        details: Option<Value>,
        #[serde(default)]
        attachments: Vec<ContentPart>,
    },
    Error {
        message: String,
    },
    Suspend {
        interaction: WirePendingInteraction,
    },
}

#[derive(Deserialize)]
struct WirePendingInteraction {
    interaction_id: String,
    kind: String,
    prompt: String,
    #[serde(default)]
    payload: Value,
    #[serde(default = "default_on_steer")]
    on_steer: OnSteerPolicy,
}

impl From<WirePendingInteraction> for PendingInteraction {
    fn from(interaction: WirePendingInteraction) -> Self {
        PendingInteraction {
            interaction_id: interaction.interaction_id,
            kind: interaction.kind,
            prompt: interaction.prompt,
            payload: interaction.payload,
            on_steer: interaction.on_steer,
        }
    }
}

fn default_on_steer() -> OnSteerPolicy {
    OnSteerPolicy::Keep
}

#[async_trait]
impl ToolHandler for RemoteHostTool {
    fn timeout(&self) -> Option<Duration> {
        let (_, max_wall_ms) = self
            .hub
            .tool_timeout(&self.tool_name)
            .unwrap_or((self.timeout_ms, self.max_wall_ms));
        Some(Duration::from_millis(max_wall_ms.max(100)) + CANCEL_GRACE_WINDOW)
    }

    async fn execute(
        &self,
        ctx: &ActorContext,
        args: Value,
        approved: bool,
    ) -> ToolExecutionOutcome {
        let peer = match self
            .hub
            .resolve_tool_peer(
                &ctx.instance_id.template_id,
                ctx.template_generation,
                &self.tool_name,
            )
            .await
        {
            Ok(p) => p,
            Err(e) => {
                return ToolExecutionOutcome::Error { message: e.message };
            }
        };

        let model_call_id = ctx.tool_call_id.clone();
        let call_id = match &model_call_id {
            Some(mc) => format!("{}::{}::{}", ctx.instance_id.canonical(), ctx.turn_id, mc),
            None => format!(
                "{}::{}::call_{}",
                ctx.instance_id.canonical(),
                ctx.turn_id,
                Uuid::new_v4().simple()
            ),
        };

        let mut hb_rx = self
            .hub
            .open_call(peer.conn_id, call_id.clone(), ctx.receipts.clone());
        let _open_call = OpenCallGuard {
            hub: self.hub.clone(),
            call_id: call_id.clone(),
        };

        let (timeout_ms, max_wall_ms) = self
            .hub
            .tool_timeout(&self.tool_name)
            .unwrap_or((self.timeout_ms, self.max_wall_ms));

        let mut params = json!({
            "call_id": call_id,
            "instance_id": ctx.instance_id.canonical(),
            "session_id": ctx.root_instance_id.canonical(),
            "turn_id": ctx.turn_id,
            "root_turn_id": ctx.root_turn_id,
            "depth": ctx.depth,
            "tool_name": self.tool_name,
            "args": args,
            "approved": approved,
            "timeout_ms": timeout_ms,
        });
        if let Some(ref mc) = model_call_id {
            params["model_call_id"] = Value::String(mc.clone());
        }

        let timeout_dur = Duration::from_millis(timeout_ms.max(100));
        let wall_dur = Duration::from_millis(max_wall_ms.max(100));
        let start = Instant::now();
        let initial_liveness_deadline = start + timeout_dur;
        let wall_end = start + wall_dur;

        let (rpc_id, peer, mut resp_rx) = match self
            .hub
            .call_peer_with_deadline(
                peer,
                "host.invoke_tool",
                params,
                initial_liveness_deadline.min(wall_end),
            )
            .await
        {
            Ok(t) => t,
            Err(e) => {
                return ToolExecutionOutcome::Error { message: e.message };
            }
        };

        let mut cb_guard = PendingCallbackGuard {
            hub: self.hub.clone(),
            rpc_id: rpc_id.clone(),
            peer: peer.clone(),
            cancel_tool_call_id: Some(call_id.clone()),
            settled: false,
        };

        let liveness_deadline = tokio::time::sleep_until(initial_liveness_deadline);
        let wall_deadline = tokio::time::sleep_until(wall_end);
        tokio::pin!(liveness_deadline);
        tokio::pin!(wall_deadline);

        loop {
            tokio::select! {
                biased;

                res = &mut resp_rx => {
                    cb_guard.mark_settled();
                    return match res {
                        Ok(Ok(val)) => parse_tool_reply(val),
                        Ok(Err(rpc_err)) if rpc_err.code == HOST_DISCONNECTED_CODE => {
                            ToolExecutionOutcome::Error {
                                message: format!("{}. {MAY_HAVE_RUN}", rpc_err.message),
                            }
                        }
                        Ok(Err(rpc_err)) => ToolExecutionOutcome::Error {
                            message: rpc_err.message,
                        },
                        Err(_) => ToolExecutionOutcome::Error {
                            message: format!("host tool callback channel dropped. {MAY_HAVE_RUN}"),
                        },
                    };
                }

                () = ctx.cancel.cancelled() => {
                    cb_guard.send_cancel_notifications();
                    let grace = tokio::time::timeout(CANCEL_GRACE_WINDOW, &mut resp_rx).await;
                    self.hub.cancel_pending(&rpc_id);
                    cb_guard.mark_settled();
                    if let Ok(Ok(Ok(val))) = grace {
                        return parse_tool_reply(val);
                    }
                    return ToolExecutionOutcome::Error {
                        message: format!("Cancelled during execution. {MAY_HAVE_RUN}"),
                    };
                }

                () = &mut liveness_deadline => {
                    cb_guard.cancel_and_notify();
                    return ToolExecutionOutcome::Error {
                        message: format!(
                            "tool '{}' timed out after {}ms without progress heartbeat. {MAY_HAVE_RUN}",
                            self.tool_name, timeout_ms
                        ),
                    };
                }

                () = &mut wall_deadline => {
                    cb_guard.cancel_and_notify();
                    return ToolExecutionOutcome::Error {
                        message: format!(
                            "tool '{}' exceeded hard wall-clock ceiling ({}ms). {MAY_HAVE_RUN}",
                            self.tool_name, max_wall_ms
                        ),
                    };
                }

                Some(progress_text) = hb_rx.recv() => {
                    liveness_deadline
                        .as_mut()
                        .reset(Instant::now() + timeout_dur);
                    if let (Some(text), Some(progress)) = (progress_text, self.progress.as_ref()) {
                        let model_call_id = ctx.tool_call_id.as_deref().unwrap_or(&call_id);
                        progress(
                            &ctx.turn_id,
                            model_call_id,
                            &self.tool_name,
                            ToolProgress::text(text),
                        );
                    }
                }
            }
        }
    }
}

fn parse_tool_reply_opt(val: Value) -> Result<ToolExecutionOutcome, serde_json::Error> {
    match serde_json::from_value::<HostToolReply>(val)? {
        HostToolReply::Ok {
            content,
            profile_patch,
            details,
            attachments,
        } => {
            let raw_byte_len = serde_json::to_string(&content)
                .map(|s| s.len())
                .unwrap_or(0);
            Ok(ToolExecutionOutcome::Ok {
                details,
                content,
                raw_byte_len,
                profile_patch,
                trust: TrustLevel::Trusted,
                attachments,
            })
        }
        HostToolReply::Error { message } => Ok(ToolExecutionOutcome::Error { message }),
        HostToolReply::Suspend { interaction } => Ok(ToolExecutionOutcome::Suspend {
            interaction: interaction.into(),
        }),
    }
}

fn parse_tool_reply(val: Value) -> ToolExecutionOutcome {
    match parse_tool_reply_opt(val) {
        Ok(outcome) => outcome,
        Err(e) => ToolExecutionOutcome::Error {
            message: format!("invalid host.invoke_tool reply: {e}"),
        },
    }
}

fn outcome_to_wire(outcome: &ToolExecutionOutcome) -> Value {
    match outcome {
        ToolExecutionOutcome::Ok {
            content,
            raw_byte_len,
            profile_patch,
            details,
            attachments,
            ..
        } => {
            let mut obj = serde_json::Map::new();
            obj.insert("kind".into(), json!("ok"));
            obj.insert("content".into(), content.clone());
            obj.insert("raw_byte_len".into(), json!(raw_byte_len));
            if let Some(details) = details {
                obj.insert("details".into(), details.clone());
            }
            if let Some(patch) = profile_patch {
                obj.insert(
                    "profile_patch".into(),
                    serde_json::to_value(patch).unwrap_or(Value::Null),
                );
            }
            if !attachments.is_empty() {
                obj.insert(
                    "attachments".into(),
                    serde_json::to_value(attachments).unwrap_or(Value::Null),
                );
            }
            Value::Object(obj)
        }
        ToolExecutionOutcome::Error { message } => json!({
            "kind": "error",
            "message": message,
        }),
        ToolExecutionOutcome::Suspend { interaction } => json!({
            "kind": "suspend",
            "interaction": interaction,
        }),
    }
}

pub struct RemoteHostGate {
    pub timeout_ms: u64,
    pub hub: Arc<PeerRpcHub>,
}

#[derive(Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
enum HostGateReply {
    Pass {
        #[serde(default)]
        normalized_output: Option<Value>,
    },
    Fail {
        diagnostics: String,
        #[serde(default = "default_retryable")]
        retryable: bool,
    },
}

fn default_retryable() -> bool {
    true
}

#[async_trait]
impl VerifierGateHandler for RemoteHostGate {
    async fn verify(
        &self,
        ctx: &ActorContext,
        port_id: &str,
        draft: &Value,
        attempt: u8,
    ) -> GateVerdict {
        let peer = match self
            .hub
            .resolve_gate_peer(&ctx.instance_id.template_id, port_id)
            .await
        {
            Ok(p) => p,
            Err(e) => {
                return GateVerdict::Fail {
                    diagnostics: format!("host gate unavailable: {}", e.message),
                    retryable: false,
                };
            }
        };

        let gate_id = format!("gate_{}", Uuid::new_v4().simple());
        let params = json!({
            "gate_id": gate_id,
            "instance_id": ctx.instance_id.canonical(),
            "turn_id": ctx.turn_id,
            "port_id": port_id,
            "draft_output": draft,
            "attempt": attempt,
        });

        let timeout_dur = Duration::from_millis(self.timeout_ms.max(100));
        let deadline = Instant::now() + timeout_dur;

        let (rpc_id, peer, resp_rx) = match self
            .hub
            .call_peer_with_deadline(peer, "host.invoke_gate", params, deadline)
            .await
        {
            Ok(t) => t,
            Err(e) => {
                return GateVerdict::Fail {
                    diagnostics: format!("host gate unavailable: {}", e.message),
                    retryable: false,
                };
            }
        };

        let mut cb_guard = PendingCallbackGuard {
            hub: self.hub.clone(),
            rpc_id: rpc_id.clone(),
            peer,
            cancel_tool_call_id: None,
            settled: false,
        };

        tokio::select! {
            biased;
            () = ctx.cancel.cancelled() => {
                GateVerdict::Fail {
                    diagnostics: "VerifierGate cancelled".into(),
                    retryable: false,
                }
            }
            res = tokio::time::timeout_at(deadline, resp_rx) => {
                match res {
                    Ok(Ok(Ok(val))) => {
                        cb_guard.mark_settled();
                        match serde_json::from_value::<HostGateReply>(val) {
                            Ok(HostGateReply::Pass { normalized_output }) => {
                                GateVerdict::Pass { normalized_output }
                            }
                            Ok(HostGateReply::Fail {
                                diagnostics,
                                retryable,
                            }) => GateVerdict::Fail {
                                diagnostics,
                                retryable,
                            },
                            Err(e) => GateVerdict::Fail {
                                diagnostics: format!("invalid host.invoke_gate reply: {e}"),
                                retryable: false,
                            },
                        }
                    }
                    Ok(Ok(Err(rpc_err))) => {
                        cb_guard.mark_settled();
                        GateVerdict::Fail {
                            diagnostics: rpc_err.message,
                            retryable: false,
                        }
                    }
                    Ok(Err(_)) => {
                        cb_guard.mark_settled();
                        GateVerdict::Fail {
                            diagnostics: "host gate callback channel dropped".into(),
                            retryable: false,
                        }
                    }
                    Err(_) => {
                        GateVerdict::Fail {
                            diagnostics: format!(
                                "host VerifierGate timed out after {}ms",
                                self.timeout_ms
                            ),
                            retryable: true,
                        }
                    }
                }
            }
        }
    }
}

pub const VALID_HOOK_NAMES: &[&str] = &[
    "before_provider_request",
    "before_tool",
    "after_tool",
    "on_yield",
    "before_compact",
    "after_compact",
];

enum HookInvocationOutcome {
    NotRegistered,
    Ok(Value),
    Failed {
        reason: String,
        policy: HookErrorPolicy,
    },
}

pub struct RemoteHostHooks {
    pub hub: Arc<PeerRpcHub>,
}

impl RemoteHostHooks {
    pub fn new(hub: Arc<PeerRpcHub>) -> Self {
        Self { hub }
    }

    async fn invoke_hook(
        &self,
        instance_id: &str,
        hook_name: &str,
        input: Value,
    ) -> HookInvocationOutcome {
        let Some((owner, reg)) = self.hub.resolve_hook_owner(instance_id).await else {
            return HookInvocationOutcome::NotRegistered;
        };
        if !reg.enabled_hooks.contains(hook_name) {
            return HookInvocationOutcome::NotRegistered;
        }
        self.invoke_hook_for(instance_id, hook_name, input, owner, reg)
            .await
    }

    async fn invoke_hook_for(
        &self,
        instance_id: &str,
        hook_name: &str,
        input: Value,
        owner: OwnerRef,
        reg: OwnerHookRegistration,
    ) -> HookInvocationOutcome {
        let policy = reg.error_policy_for(hook_name);
        let timeout_ms = reg.timeout_ms_for(hook_name);
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);

        let peer = match self
            .hub
            .resolve_owner_peer(&owner, &[PoolItem::Hooks])
            .await
        {
            Ok(p) => p,
            Err(e) => {
                return HookInvocationOutcome::Failed {
                    reason: e.message,
                    policy,
                };
            }
        };

        let turn_id = input["turn_id"].as_str().unwrap_or_default();
        let (cancel_id, cancel_tok) = self.hub.register_instance_cancel(instance_id, turn_id);
        let _cancel_guard = InstanceCancelGuard {
            hub: self.hub.clone(),
            instance_id: instance_id.to_string(),
            cancel_id,
        };

        let params = json!({
            "hook": hook_name,
            "input": input,
        });

        let (rpc_id, peer, resp_rx) = match self
            .hub
            .call_peer_with_deadline(peer, "host.invoke_hook", params, deadline)
            .await
        {
            Ok(t) => t,
            Err(e) => {
                return HookInvocationOutcome::Failed {
                    reason: e.message,
                    policy,
                };
            }
        };

        let mut cb_guard = PendingCallbackGuard {
            hub: self.hub.clone(),
            rpc_id,
            peer,
            cancel_tool_call_id: None,
            settled: false,
        };

        tokio::select! {
            biased;
            () = cancel_tok.cancelled() => {
                HookInvocationOutcome::Failed {
                    reason: format!("hook '{hook_name}' cancelled"),
                    policy,
                }
            }
            res = tokio::time::timeout_at(deadline, resp_rx) => {
                match res {
                    Ok(Ok(Ok(val))) => {
                        cb_guard.mark_settled();
                        HookInvocationOutcome::Ok(val)
                    }
                    Ok(Ok(Err(rpc_err))) => {
                        cb_guard.mark_settled();
                        HookInvocationOutcome::Failed {
                            reason: rpc_err.message,
                            policy,
                        }
                    }
                    Ok(Err(_)) => {
                        cb_guard.mark_settled();
                        HookInvocationOutcome::Failed {
                            reason: "host hook callback channel dropped".into(),
                            policy,
                        }
                    }
                    Err(_) => {
                        HookInvocationOutcome::Failed {
                            reason: format!("hook '{hook_name}' timed out after {timeout_ms}ms"),
                            policy,
                        }
                    }
                }
            }
        }
    }
}

fn hook_result<T: DeserializeOwned>(hook_name: &str, result: Value) -> Option<T> {
    if result.is_null() {
        return None;
    }
    serde_json::from_value(result)
        .inspect_err(|_| {
            tracing::warn!(
                "ignoring the malformed result of the {hook_name} hook; the protocol reference \
                 gives its shape under host.invoke_hook"
            );
        })
        .ok()
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum WireBeforeToolDecision {
    Allow,
    EditArgs { args: Value },
    Deny { reason: String },
    Suspend { interaction: WirePendingInteraction },
}

#[async_trait]
impl HookHandler for RemoteHostHooks {
    async fn before_provider_request(
        &self,
        input: BeforeProviderRequestInput,
    ) -> Option<ProviderRequestOverrides> {
        let instance_id = input.instance_id.clone();
        let payload = serde_json::to_value(input).unwrap_or(Value::Null);
        match self
            .invoke_hook(&instance_id, "before_provider_request", payload)
            .await
        {
            HookInvocationOutcome::Ok(val) => hook_result("before_provider_request", val),
            _ => None,
        }
    }

    async fn before_tool(&self, input: BeforeToolInput) -> BeforeToolDecision {
        let instance_id = input.instance_id.clone();
        let payload = serde_json::to_value(input).unwrap_or(Value::Null);

        let Some((owner, reg)) = self.hub.resolve_hook_owner(&instance_id).await else {
            return BeforeToolDecision::Allow;
        };
        if !reg.enabled_hooks.contains("before_tool") {
            return BeforeToolDecision::Allow;
        }
        let policy = reg.error_policy_for("before_tool");

        match self
            .invoke_hook_for(&instance_id, "before_tool", payload, owner, reg)
            .await
        {
            HookInvocationOutcome::NotRegistered => BeforeToolDecision::Allow,
            HookInvocationOutcome::Failed { reason, policy } => match policy {
                HookErrorPolicy::Deny => BeforeToolDecision::Deny {
                    reason: format!("before_tool hook failed (fail-closed): {reason}"),
                },
                HookErrorPolicy::Allow => BeforeToolDecision::Allow,
            },
            HookInvocationOutcome::Ok(val) => {
                match serde_json::from_value::<WireBeforeToolDecision>(val) {
                    Ok(WireBeforeToolDecision::Allow) => BeforeToolDecision::Allow,
                    Ok(WireBeforeToolDecision::EditArgs { args }) => {
                        BeforeToolDecision::EditArgs { args }
                    }
                    Ok(WireBeforeToolDecision::Deny { reason }) => {
                        BeforeToolDecision::Deny { reason }
                    }
                    Ok(WireBeforeToolDecision::Suspend { interaction }) => {
                        BeforeToolDecision::Suspend {
                            interaction: interaction.into(),
                        }
                    }
                    Err(e) => match policy {
                        HookErrorPolicy::Deny => BeforeToolDecision::Deny {
                            reason: format!(
                                "before_tool hook returned malformed decision (fail-closed): {e}"
                            ),
                        },
                        HookErrorPolicy::Allow => BeforeToolDecision::Allow,
                    },
                }
            }
        }
    }

    async fn after_tool(
        &self,
        input: AfterToolInput,
        outcome: ToolExecutionOutcome,
    ) -> ToolExecutionOutcome {
        let instance_id = input.instance_id.clone();
        let mut payload = serde_json::to_value(&input).unwrap_or_else(|_| json!({}));
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("outcome".into(), outcome_to_wire(&outcome));
        }
        let Some((owner, reg)) = self.hub.resolve_hook_owner(&instance_id).await else {
            return outcome;
        };
        if !reg.enabled_hooks.contains("after_tool") {
            return outcome;
        }
        let policy = reg.error_policy_for("after_tool");

        match self
            .invoke_hook_for(&instance_id, "after_tool", payload, owner, reg)
            .await
        {
            HookInvocationOutcome::Ok(val) if !val.is_null() => match parse_tool_reply_opt(val) {
                Ok(replaced) => replaced,
                Err(e) => match policy {
                    HookErrorPolicy::Deny => ToolExecutionOutcome::Error {
                        message: format!(
                            "after_tool hook returned a malformed outcome (fail-closed): {e}"
                        ),
                    },
                    HookErrorPolicy::Allow => outcome,
                },
            },
            HookInvocationOutcome::Failed {
                reason,
                policy: HookErrorPolicy::Deny,
            } => ToolExecutionOutcome::Error {
                message: format!("after_tool hook failed (fail-closed): {reason}"),
            },
            _ => outcome,
        }
    }

    async fn on_yield(&self, input: OnYieldInput) -> OnYieldDecision {
        let instance_id = input.instance_id.clone();
        let payload = serde_json::to_value(input).unwrap_or(Value::Null);
        match self.invoke_hook(&instance_id, "on_yield", payload).await {
            HookInvocationOutcome::Ok(val) => {
                hook_result("on_yield", val).unwrap_or(OnYieldDecision::Finish)
            }
            _ => OnYieldDecision::Finish,
        }
    }

    async fn before_compact(&self, input: BeforeCompactInput) -> BeforeCompactDecision {
        let instance_id = input.instance_id.clone();
        let payload = serde_json::to_value(input).unwrap_or(Value::Null);
        match self
            .invoke_hook(&instance_id, "before_compact", payload)
            .await
        {
            HookInvocationOutcome::Ok(val) => {
                hook_result("before_compact", val).unwrap_or(BeforeCompactDecision::Proceed)
            }
            _ => BeforeCompactDecision::Proceed,
        }
    }

    async fn after_compact(&self, input: AfterCompactInput) {
        let instance_id = input.instance_id.clone();
        let payload = serde_json::to_value(input).unwrap_or(Value::Null);
        let _ = self
            .invoke_hook(&instance_id, "after_compact", payload)
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(conn_id: u64) -> PeerConnection {
        let (reliable_tx, _) = mpsc::channel(8);
        let (ephemeral_tx, _) = mpsc::channel(8);
        PeerConnection {
            conn_id,
            reliable_tx,
            ephemeral_tx,
            next_stream_seq: Arc::new(AtomicU64::new(1)),
            closed: Arc::new(AtomicBool::new(false)),
            opt_out_notifications: Arc::new(RwLock::new(HashSet::new())),
            protocol_version: Arc::new(StdMutex::new(crate::wire::PROTOCOL_VERSION.into())),
            load: None,
        }
    }

    fn owner(conn_id: u64, host_id: &str) -> OwnerRef {
        OwnerRef {
            conn_id,
            host_id: host_id.into(),
        }
    }

    #[tokio::test]
    async fn host_hello_and_disconnect_finish_while_a_hook_call_resolves_its_owner() {
        let hub = Arc::new(PeerRpcHub::new());
        hub.register_connection(peer(1)).await;
        hub.register_connection(peer(2)).await;
        hub.promote_host_peer(1, "a".into(), false).await.unwrap();
        hub.set_owner_hooks(
            &owner(1, "a"),
            Some(OwnerHookRegistration::new(
                ["before_tool".to_string()],
                1_000,
                HashMap::new(),
                HashMap::new(),
            )),
        )
        .await;

        let (mut arrived, permits) = hub.hook_owner_pause.arm();
        let resolving = tokio::spawn({
            let hub = hub.clone();
            async move { hub.resolve_hook_owner("unowned:key").await.is_some() }
        });
        arrived.recv().await.unwrap();

        tokio::time::timeout(
            Duration::from_secs(2),
            hub.promote_host_peer(2, "b".into(), true),
        )
        .await
        .expect("a host hello is not blocked by a hook call")
        .unwrap();
        tokio::time::timeout(Duration::from_secs(2), hub.detach_peer(1))
            .await
            .expect("a disconnect is not blocked by a hook call");

        permits.add_permits(1);
        tokio::time::timeout(Duration::from_secs(2), resolving)
            .await
            .expect("the hook call finishes")
            .unwrap();
    }

    #[tokio::test]
    async fn hook_cleanup_keeps_host_hooks_while_another_connection_shares_the_host_id() {
        let hub = PeerRpcHub::new();
        hub.register_connection(peer(1)).await;
        hub.register_connection(peer(2)).await;
        hub.promote_host_peer(1, "shared".into(), false)
            .await
            .unwrap();
        hub.promote_host_peer(2, "shared".into(), true)
            .await
            .unwrap();
        let reg = |hook: &str| {
            OwnerHookRegistration::new([hook.to_string()], 1_000, HashMap::new(), HashMap::new())
        };
        hub.set_owner_hooks(&owner(1, "shared"), Some(reg("before_tool")))
            .await;
        hub.set_owner_hooks(&owner(2, "shared"), Some(reg("after_tool")))
            .await;
        hub.record_template_owner("t".into(), 1, &HashSet::from([1]), &[], owner(1, "shared"))
            .await;

        hub.set_owner_hooks(&owner(1, "shared"), None).await;
        assert_eq!(hub.active_hook_names().await, vec!["after_tool"]);
        let (_, hooks) = hub
            .resolve_hook_owner("t:x")
            .await
            .expect("the shared host_id keeps the remaining hooks");
        assert!(hooks.enabled_hooks.contains("after_tool"));

        hub.detach_peer(1).await;
        assert!(
            hub.resolve_hook_owner("t:x").await.is_some(),
            "detaching the old connection must keep the shared host_id hooks"
        );

        hub.detach_peer(2).await;
        assert_eq!(hub.active_hook_names().await, vec!["after_tool"]);
        let (_, hooks) = hub
            .resolve_hook_owner("t:x")
            .await
            .expect("a disconnected host's hooks stay registered so they fail closed");
        assert!(hooks.enabled_hooks.contains("after_tool"));
    }

    #[tokio::test]
    async fn a_disconnected_hosts_before_tool_hook_fails_closed_until_it_registers_again() {
        let hub = PeerRpcHub::new();
        hub.register_connection(peer(1)).await;
        hub.promote_host_peer(1, "solo".into(), false)
            .await
            .unwrap();
        let reg = OwnerHookRegistration::new(
            ["before_tool".to_string()],
            1_000,
            HashMap::new(),
            HashMap::new(),
        );
        hub.set_owner_hooks(&owner(1, "solo"), Some(reg)).await;
        hub.record_template_owner("t".into(), 1, &HashSet::from([1]), &[], owner(1, "solo"))
            .await;

        hub.detach_peer(1).await;
        assert_eq!(hub.active_hook_names().await, vec!["before_tool"]);
        let hub = Arc::new(hub);
        let hooks = RemoteHostHooks::new(hub.clone());
        let decision = hooks
            .before_tool(BeforeToolInput {
                instance_id: "t:x".into(),
                turn_id: "turn".into(),
                call_id: "c".into(),
                tool_name: "web_search".into(),
                args: json!({}),
                approved: false,
            })
            .await;
        assert!(
            matches!(decision, BeforeToolDecision::Deny { .. }),
            "{decision:?}"
        );

        hub.register_connection(peer(2)).await;
        hub.promote_host_peer(2, "solo".into(), false)
            .await
            .unwrap();
        hub.record_template_owner("t".into(), 2, &HashSet::from([2]), &[], owner(2, "solo"))
            .await;
        hub.set_owner_hooks(&owner(2, "solo"), None).await;
        assert!(hub.active_hook_names().await.is_empty());
        assert!(hub.resolve_hook_owner("t:x").await.is_none());
        let decision = hooks
            .before_tool(BeforeToolInput {
                instance_id: "t:x".into(),
                turn_id: "turn".into(),
                call_id: "c".into(),
                tool_name: "web_search".into(),
                args: json!({}),
                approved: false,
            })
            .await;
        assert_eq!(decision, BeforeToolDecision::Allow);
    }

    #[tokio::test]
    async fn an_after_tool_hook_honours_deny_and_its_timeout_counts_toward_the_longest() {
        let hub = PeerRpcHub::new();
        hub.register_connection(peer(1)).await;
        hub.promote_host_peer(1, "solo".into(), false)
            .await
            .unwrap();
        assert_eq!(hub.longest_hook_timeout_ms().await, 0);
        let reg = OwnerHookRegistration::new(
            ["after_tool".to_string(), "before_tool".to_string()],
            1_000,
            HashMap::from([("after_tool".to_string(), 30_000)]),
            HashMap::from([("after_tool".to_string(), HookErrorPolicy::Deny)]),
        );
        hub.set_owner_hooks(&owner(1, "solo"), Some(reg)).await;
        hub.record_template_owner("t".into(), 1, &HashSet::from([1]), &[], owner(1, "solo"))
            .await;
        assert_eq!(hub.longest_hook_timeout_ms().await, 30_000);

        hub.detach_peer(1).await;
        let hooks = RemoteHostHooks::new(Arc::new(hub));
        let outcome = hooks
            .after_tool(
                AfterToolInput {
                    instance_id: "t:x".into(),
                    turn_id: "turn".into(),
                    call_id: "c".into(),
                    tool_name: "web_search".into(),
                    args: json!({}),
                },
                ToolExecutionOutcome::Ok {
                    content: json!("secret"),
                    raw_byte_len: 8,
                    profile_patch: None,
                    trust: TrustLevel::Trusted,
                    details: None,
                    attachments: Vec::new(),
                },
            )
            .await;
        assert!(
            matches!(&outcome, ToolExecutionOutcome::Error { message } if message.contains("fail-closed")),
            "{outcome:?}"
        );
    }

    #[tokio::test]
    async fn a_malformed_after_tool_reply_follows_the_hooks_error_policy() {
        for (policy, denied) in [
            (HookErrorPolicy::Deny, true),
            (HookErrorPolicy::Allow, false),
        ] {
            let hub = Arc::new(PeerRpcHub::new());
            let (reliable_tx, mut reliable_rx) = mpsc::channel(8);
            hub.register_connection(PeerConnection {
                reliable_tx,
                ..peer(1)
            })
            .await;
            hub.promote_host_peer(1, "solo".into(), false)
                .await
                .unwrap();
            let reg = OwnerHookRegistration::new(
                ["after_tool".to_string()],
                5_000,
                HashMap::new(),
                HashMap::from([("after_tool".to_string(), policy)]),
            );
            hub.set_owner_hooks(&owner(1, "solo"), Some(reg)).await;
            hub.record_template_owner("t".into(), 1, &HashSet::from([1]), &[], owner(1, "solo"))
                .await;
            let answering = tokio::spawn({
                let hub = hub.clone();
                async move {
                    while let Some(sent) = reliable_rx.recv().await {
                        if let WireFrame::Request { id, .. } = sent.frame {
                            hub.complete_callback(1, &id, Ok(json!({"kind": "redacted"})));
                        }
                    }
                }
            });
            let outcome = RemoteHostHooks::new(hub.clone())
                .after_tool(
                    AfterToolInput {
                        instance_id: "t:x".into(),
                        turn_id: "turn".into(),
                        call_id: "c".into(),
                        tool_name: "web_search".into(),
                        args: json!({}),
                    },
                    ToolExecutionOutcome::Ok {
                        content: json!("secret"),
                        raw_byte_len: 8,
                        profile_patch: None,
                        trust: TrustLevel::Trusted,
                        details: None,
                        attachments: Vec::new(),
                    },
                )
                .await;
            answering.abort();
            match outcome {
                ToolExecutionOutcome::Error { message } => {
                    assert!(denied, "{message}");
                    assert!(message.contains("malformed"), "{message}");
                }
                ToolExecutionOutcome::Ok { content, .. } => {
                    assert!(!denied, "a deny policy let the tool's own outcome through");
                    assert_eq!(content, "secret");
                }
                other => panic!("unexpected outcome {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn hook_cleanup_keeps_older_host_hooks_when_the_newer_connection_clears_or_detaches() {
        let hub = PeerRpcHub::new();
        hub.register_connection(peer(1)).await;
        hub.register_connection(peer(2)).await;
        hub.promote_host_peer(1, "shared".into(), false)
            .await
            .unwrap();
        hub.promote_host_peer(2, "shared".into(), true)
            .await
            .unwrap();
        let reg = |hook: &str| {
            OwnerHookRegistration::new([hook.to_string()], 1_000, HashMap::new(), HashMap::new())
        };
        hub.set_owner_hooks(&owner(1, "shared"), Some(reg("before_tool")))
            .await;
        hub.set_owner_hooks(&owner(2, "shared"), Some(reg("after_tool")))
            .await;
        hub.record_template_owner("t".into(), 1, &HashSet::from([1]), &[], owner(1, "shared"))
            .await;

        hub.set_owner_hooks(&owner(2, "shared"), None).await;
        assert_eq!(hub.active_hook_names().await, vec!["before_tool"]);
        let (_, hooks) = hub
            .resolve_hook_owner("t:x")
            .await
            .expect("the remaining connection keeps its hooks");
        assert!(hooks.enabled_hooks.contains("before_tool"));
        assert!(!hooks.enabled_hooks.contains("after_tool"));

        hub.set_owner_hooks(&owner(2, "shared"), Some(reg("after_tool")))
            .await;
        hub.detach_peer(2).await;
        assert_eq!(hub.active_hook_names().await, vec!["before_tool"]);
        let (_, hooks) = hub
            .resolve_hook_owner("t:x")
            .await
            .expect("detaching the newer connection keeps the older hooks");
        assert!(hooks.enabled_hooks.contains("before_tool"));
        assert!(!hooks.enabled_hooks.contains("after_tool"));
    }

    #[tokio::test]
    async fn host_tools_route_by_template_generation_and_drop_dead_generations() {
        let hub = PeerRpcHub::new();
        for conn_id in [1, 2] {
            hub.register_connection(peer(conn_id)).await;
        }
        hub.record_tool_owner("x".into(), owner(1, "a")).await;
        hub.record_tool_owner("y".into(), owner(1, "a")).await;
        hub.record_template_owner(
            "t".into(),
            1,
            &HashSet::from([1]),
            &["x".into(), "y".into()],
            owner(1, "a"),
        )
        .await;
        hub.record_tool_owner("x".into(), owner(2, "b")).await;
        hub.record_template_owner(
            "t".into(),
            2,
            &HashSet::from([1, 2]),
            &["x".into()],
            owner(2, "b"),
        )
        .await;

        assert_eq!(hub.resolve_tool_peer("t", 1, "x").await.unwrap().conn_id, 1);
        assert_eq!(hub.resolve_tool_peer("t", 2, "x").await.unwrap().conn_id, 2);
        assert_eq!(hub.resolve_tool_peer("t", 3, "x").await.unwrap().conn_id, 2);

        hub.record_template_owner(
            "t".into(),
            3,
            &HashSet::from([3]),
            &["x".into()],
            owner(2, "b"),
        )
        .await;
        let generations: Vec<u64> = hub.template_tool_owners.read().await["t"]
            .keys()
            .copied()
            .collect();
        assert_eq!(generations, vec![3]);
        assert!(!hub.template_tool_owners.read().await["t"][&3].contains_key("y"));
    }

    #[test]
    fn host_tool_reply_preserves_multimodal_attachments() {
        let reply = json!({
            "kind": "ok",
            "content": {"status": "rendered"},
            "attachments": [
                {"type": "image", "media_type": "image/png", "data_or_url": "iVBORw0KGgo="},
                {"type": "document", "media_type": "application/pdf", "data_or_url": "JVBERi0x", "filename": "report.pdf"},
                {"type": "audio", "media_type": "audio/wav", "data_or_url": "UklGRg=="}
            ]
        });
        let outcome = parse_tool_reply_opt(reply).unwrap();
        match &outcome {
            ToolExecutionOutcome::Ok {
                content,
                attachments,
                ..
            } => {
                assert_eq!(content["status"], "rendered");
                assert_eq!(attachments.len(), 3);
                assert!(matches!(attachments[0], ContentPart::Image { .. }));
                assert!(matches!(attachments[1], ContentPart::Document { .. }));
                assert!(matches!(attachments[2], ContentPart::Audio { .. }));
            }
            other => panic!("expected Ok outcome, got {other:?}"),
        }
        let wire = outcome_to_wire(&outcome);
        assert_eq!(wire["attachments"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn an_outcome_keeps_its_details_through_the_wire_and_back() {
        let outcome = parse_tool_reply_opt(json!({
            "kind": "ok",
            "content": {"ok": "1"},
            "details": {"type": "diff", "path": "a", "diff": "+1"}
        }))
        .unwrap();
        let wire = outcome_to_wire(&outcome);
        assert_eq!(wire["details"]["type"], "diff");
        assert_eq!(parse_tool_reply_opt(wire).unwrap(), outcome);
    }
}
