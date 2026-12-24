//! What the holder of a client token may do, decided from the stored grant at each use.

use crate::server::{DaemonState, runtime_rpc_error};
use crate::wire::RpcError;
use borril_kernel::{InstanceId, TOOL_APPROVAL_KIND};
use borril_runtime::time::now_epoch_ms;
use borril_runtime::{
    ASK_USER_KIND, ClientDetail, ClientGrant, ClientPermission, ClientTokenOptions, client_token_id,
};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use thiserror::Error;
use tokio_util::sync::CancellationToken;

/// How often a daemon checks the tokens of its open client connections against the store by
/// default, which bounds how long a token revoked through another daemon keeps one open.
pub const DEFAULT_CLIENT_RECHECK_INTERVAL: Duration = Duration::from_secs(15);

/// What a client asks for with its token. The token names the session, so no request does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClientRequest<'a> {
    /// Read the conversation or follow it.
    Read,
    /// Send a message.
    Send,
    /// Answer the question or approval the session waits on.
    Answer {
        interaction_id: &'a str,
        answer: ClientAnswer,
    },
}

/// The kinds of answer a client may give. No others exist for it, so it can't approve a call
/// for good, change its arguments or accept a plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClientAnswer {
    /// An answer to a question the agent asked.
    Reply,
    /// A tool call may run once.
    Approve,
    /// A tool call must not run.
    Reject,
}

/// Why a client's request was refused, without anything the client doesn't know already.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum ClientRefusal {
    /// Unknown, forged, expired and revoked tokens all look the same.
    #[error("the client token is not valid")]
    TokenInvalid,
    #[error("the client token does not allow this")]
    NotAllowed,
    /// The session doesn't wait on this interaction.
    #[error("nothing with this ID waits for an answer")]
    NotPending,
    /// The store could not be read.
    #[error("the request could not be checked; try again")]
    Unavailable,
}

#[derive(Default)]
pub(crate) struct OpenClients(Mutex<OpenState>);

#[derive(Default)]
struct OpenState {
    next_id: u64,
    watched: bool,
    clients: HashMap<u64, (String, CancellationToken)>,
}

impl OpenClients {
    fn lock(&self) -> std::sync::MutexGuard<'_, OpenState> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn open(self: &Arc<Self>, token_id: &str) -> (Registration, bool) {
        let mut state = self.lock();
        let id = state.next_id;
        state.next_id += 1;
        let revoked = CancellationToken::new();
        state
            .clients
            .insert(id, (token_id.to_string(), revoked.clone()));
        let start_watching = !std::mem::replace(&mut state.watched, true);
        let registration = Registration {
            clients: self.clone(),
            id,
            revoked,
        };
        (registration, start_watching)
    }

    fn token_ids(&self) -> Vec<String> {
        let state = self.lock();
        let ids: HashSet<&String> = state.clients.values().map(|(id, _)| id).collect();
        ids.into_iter().cloned().collect()
    }

    fn close(&self, token_ids: &HashSet<String>) {
        for (token_id, revoked) in self.lock().clients.values() {
            if token_ids.contains(token_id) {
                revoked.cancel();
            }
        }
    }

    fn stop_watching_when_idle(&self) -> bool {
        let mut state = self.lock();
        state.watched = !state.clients.is_empty();
        !state.watched
    }
}

struct Registration {
    clients: Arc<OpenClients>,
    id: u64,
    revoked: CancellationToken,
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.clients.lock().clients.remove(&self.id);
    }
}

/// A connection held open for one client token. Drop it when the connection ends.
pub struct OpenClient {
    grant: ClientGrant,
    registration: Registration,
}

impl OpenClient {
    /// What the token granted when the connection opened.
    pub fn grant(&self) -> &ClientGrant {
        &self.grant
    }

    /// Returns once the token no longer works, so the connection has to end: it expired, was
    /// revoked, its session is being deleted, or the store can't tell any more.
    pub async fn closed(&self) {
        let left = self.grant.expires_at_ms.saturating_sub(now_epoch_ms());
        tokio::select! {
            () = self.registration.revoked.cancelled() => {}
            () = tokio::time::sleep(Duration::from_millis(left)) => {}
        }
    }
}

impl DaemonState {
    async fn client_grant(&self, token: &str) -> Result<ClientGrant, ClientRefusal> {
        match self.runtime.client_grant(token).await {
            Ok(Some(grant)) => Ok(grant),
            Ok(None) => Err(ClientRefusal::TokenInvalid),
            Err(error) => {
                tracing::warn!(%error, "a client token could not be checked");
                Err(ClientRefusal::Unavailable)
            }
        }
    }

    /// Decides whether the holder of `token` may do what `request` asks, and returns the grant,
    /// whose session is the only one the request may touch.
    ///
    /// Reads the store each time. Don't keep the grant for a later request.
    ///
    /// # Errors
    ///
    /// Returns why the request is refused.
    pub async fn authorize_client(
        &self,
        token: &str,
        request: ClientRequest<'_>,
    ) -> Result<ClientGrant, ClientRefusal> {
        let grant = self.client_grant(token).await?;
        let needed = match request {
            ClientRequest::Read => ClientPermission::Read,
            ClientRequest::Send
            | ClientRequest::Answer {
                answer: ClientAnswer::Reply,
                ..
            } => ClientPermission::Send,
            ClientRequest::Answer { .. } => ClientPermission::Approve,
        };
        if !grant.allow.contains(&needed) {
            return Err(ClientRefusal::NotAllowed);
        }
        if let ClientRequest::Answer {
            interaction_id,
            answer,
        } = request
        {
            let waiting = self
                .runtime
                .inspect(&grant.instance_id)
                .await
                .map_err(|error| {
                    tracing::warn!(%error, "a client's answer could not be checked");
                    ClientRefusal::Unavailable
                })?
                .and_then(|session| session.suspended_interaction)
                .filter(|interaction| interaction.interaction_id == interaction_id)
                .ok_or(ClientRefusal::NotPending)?;
            let answerable = match answer {
                ClientAnswer::Reply => ASK_USER_KIND,
                ClientAnswer::Approve | ClientAnswer::Reject => TOOL_APPROVAL_KIND,
            };
            if waiting.kind != answerable {
                return Err(ClientRefusal::NotAllowed);
            }
        }
        Ok(grant)
    }

    /// Opens a connection that lasts, such as an event stream, for the holder of `token`.
    ///
    /// The caller ends it when [`OpenClient::closed`] returns.
    ///
    /// # Errors
    ///
    /// Returns why the request is refused.
    pub async fn open_client(self: &Arc<Self>, token: &str) -> Result<OpenClient, ClientRefusal> {
        let token_id = client_token_id(token).ok_or(ClientRefusal::TokenInvalid)?;
        let (registration, start_watching) = self.open_clients.open(token_id);
        if start_watching {
            let revocations = self.runtime.client_token_revocations();
            self.tasks.spawn(watch_open_clients(
                self.clone(),
                self.open_clients.clone(),
                revocations,
            ));
        }
        let grant = self.authorize_client(token, ClientRequest::Read).await?;
        Ok(OpenClient {
            grant,
            registration,
        })
    }
}

async fn watch_open_clients(
    state: Arc<DaemonState>,
    clients: Arc<OpenClients>,
    mut revocations: tokio::sync::watch::Receiver<()>,
) {
    let interval = state.config.client_recheck_interval;
    revocations.mark_changed();
    while !clients.stop_watching_when_idle() {
        tokio::select! {
            () = state.daemon_shutdown.cancelled() => return,
            _ = tokio::time::timeout(interval, revocations.changed()) => {}
        }
        let token_ids = clients.token_ids();
        if token_ids.is_empty() {
            continue;
        }
        let checked =
            tokio::time::timeout(interval, state.runtime.live_client_tokens(&token_ids)).await;
        let mut gone: HashSet<String> = token_ids.into_iter().collect();
        match checked {
            Ok(Ok(live)) => {
                for token_id in live {
                    gone.remove(&token_id);
                }
            }
            Ok(Err(error)) => {
                tracing::warn!(%error, "closing client connections whose tokens can't be checked");
            }
            Err(_) => {
                tracing::warn!("closing client connections: the store did not answer in time");
            }
        }
        clients.close(&gone);
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IssueParams {
    template_id: String,
    key: String,
    #[serde(default)]
    allow: Option<BTreeSet<ClientPermission>>,
    #[serde(default)]
    show: BTreeSet<ClientDetail>,
    #[serde(default)]
    ttl_ms: Option<u64>,
    #[serde(default)]
    principal: Option<String>,
    #[serde(default)]
    host_truth: Option<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListParams {
    template_id: String,
    key: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RevokeParams {
    template_id: String,
    key: String,
    #[serde(default)]
    token_id: Option<String>,
}

fn parsed<T: DeserializeOwned>(params: Value) -> Result<T, RpcError> {
    serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))
}

fn session(template_id: String, key: String) -> Result<InstanceId, RpcError> {
    InstanceId::try_new(template_id, key).map_err(RpcError::invalid_params)
}

pub(crate) async fn handle_issue(
    state: &DaemonState,
    principal: Option<String>,
    params: Value,
) -> Result<Value, RpcError> {
    let p: IssueParams = parsed(params)?;
    let id = session(p.template_id, p.key)?;
    let defaults = ClientTokenOptions::default();
    let issued = state
        .runtime
        .issue_client_token(
            &id,
            ClientTokenOptions {
                allow: p.allow.unwrap_or(defaults.allow),
                show: p.show,
                ttl: p.ttl_ms.map_or(defaults.ttl, Duration::from_millis),
                principal: p.principal.or(principal),
                host_truth: p.host_truth,
            },
        )
        .await
        .map_err(runtime_rpc_error)?;
    Ok(json!({
        "token": issued.token,
        "token_id": issued.grant.token_id,
        "expires_at_ms": issued.grant.expires_at_ms,
    }))
}

pub(crate) async fn handle_list(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let p: ListParams = parsed(params)?;
    let id = session(p.template_id, p.key)?;
    let tokens: Vec<Value> = state
        .runtime
        .client_tokens(&id)
        .await
        .map_err(runtime_rpc_error)?
        .into_iter()
        .map(|grant| {
            json!({
                "token_id": grant.token_id,
                "principal": grant.principal,
                "allow": grant.allow,
                "show": grant.show,
                "created_at_ms": grant.created_at_ms,
                "expires_at_ms": grant.expires_at_ms,
            })
        })
        .collect();
    Ok(json!({ "tokens": tokens }))
}

pub(crate) async fn handle_revoke(state: &DaemonState, params: Value) -> Result<Value, RpcError> {
    let p: RevokeParams = parsed(params)?;
    let id = session(p.template_id, p.key)?;
    let revoked = state
        .runtime
        .revoke_client_tokens(&id, p.token_id.as_deref())
        .await
        .map_err(runtime_rpc_error)?;
    Ok(json!({ "revoked": revoked }))
}
