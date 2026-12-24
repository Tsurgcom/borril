use crate::runtime::{BorrilRuntime, RuntimeError, RuntimeInner};
use crate::store::StoreError;
use borril_kernel::InstanceId;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

const WARN_AFTER: Duration = Duration::from_secs(10);

/// What keeps a session's stored messages from running.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockedReason {
    /// No registered agent has the session's template ID.
    AgentNotRegistered,
    /// The agent is registered, but not every tool it lists.
    ToolsMissing,
    /// The agent is registered, but the verifier gate of one of its ports is not.
    GateMissing,
    /// Loading the session failed for another reason, which the detail names.
    LoadFailed,
}

/// Why a session with stored messages can't run them.
///
/// It is worked out from what is registered now and never stored. The messages stay queued,
/// and run once the reason is gone.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Blocked {
    /// The kind of reason.
    pub reason: BlockedReason,
    /// The names of what is missing: the agent, tools or ports.
    #[serde(default)]
    pub missing: Vec<String>,
    /// The reason in words.
    pub detail: String,
}

/// The sessions of one agent that are blocked for the same reason.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockedAgent {
    /// The agent's template ID.
    pub agent: String,
    /// How many of its sessions are blocked for this reason.
    pub sessions: u64,
    /// Why; for [`BlockedReason::LoadFailed`], the detail is one session's.
    #[serde(flatten)]
    pub blocked: Blocked,
}

/// What the last recovery sweep found.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryStatus {
    /// How many sessions have stored messages that can't run.
    pub blocked_sessions: u64,
    /// The same by agent and reason.
    pub blocked: Vec<BlockedAgent>,
}

/// Why a runtime is not ready to serve its agents, from [`BorrilRuntime::not_ready`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NotReady {
    /// It is shutting down.
    Draining,
    /// The first recovery sweep has not finished.
    Starting,
    /// No agent is registered.
    NoAgents,
    /// Registered agents that miss a tool or a gate.
    Incomplete(Vec<Blocked>),
}

impl std::fmt::Display for NotReady {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Draining => f.write_str("it is shutting down"),
            Self::Starting => f.write_str("it is still recovering stored work"),
            Self::NoAgents => f.write_str("no agent is registered"),
            Self::Incomplete(agents) => {
                let details: Vec<&str> = agents.iter().map(|b| b.detail.as_str()).collect();
                f.write_str(&details.join("; "))
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct RecoveryReport {
    swept: bool,
    status: RecoveryStatus,
    failures: HashMap<String, Blocked>,
    seen: HashMap<(String, BlockedReason), Seen>,
}

struct Seen {
    since: Instant,
    warned: bool,
}

#[derive(Default)]
pub(crate) struct Sweep {
    agents: BTreeMap<(String, BlockedReason), BlockedAgent>,
    failures: HashMap<String, Blocked>,
}

impl Sweep {
    pub(crate) fn blocked(&mut self, id: &InstanceId, blocked: &Blocked) {
        self.agents
            .entry((id.template_id.clone(), blocked.reason))
            .or_insert_with(|| BlockedAgent {
                agent: id.template_id.clone(),
                sessions: 0,
                blocked: blocked.clone(),
            })
            .sessions += 1;
    }

    pub(crate) fn failed(&mut self, id: &InstanceId, error: &RuntimeError) {
        let Some(blocked) = Blocked::by_wake_error(error) else {
            return;
        };
        self.failure(id, blocked);
    }

    pub(crate) fn lease_stuck(&mut self, id: &InstanceId, error: &str) {
        let detail = format!("the session's lease can't be released: {error}");
        self.failure(
            id,
            Blocked::new(BlockedReason::LoadFailed, Vec::new(), detail),
        );
    }

    fn failure(&mut self, id: &InstanceId, blocked: Blocked) {
        self.blocked(id, &blocked);
        self.failures.insert(id.canonical(), blocked);
    }
}

impl RecoveryReport {
    fn update(&mut self, sweep: Sweep, now: Instant) {
        self.swept = true;
        self.seen.retain(|key, _| sweep.agents.contains_key(key));
        for (key, agent) in &sweep.agents {
            let seen = self.seen.entry(key.clone()).or_insert(Seen {
                since: now,
                warned: false,
            });
            let waited = now.duration_since(seen.since) >= WARN_AFTER;
            if !seen.warned && (waited || agent.blocked.reason == BlockedReason::LoadFailed) {
                seen.warned = true;
                tracing::warn!(
                    agent = %agent.agent,
                    sessions = agent.sessions,
                    "stored messages can't run: {}",
                    agent.blocked.detail
                );
            }
        }
        self.failures = sweep.failures;
        let blocked: Vec<BlockedAgent> = sweep.agents.into_values().collect();
        self.status = RecoveryStatus {
            blocked_sessions: blocked.iter().map(|agent| agent.sessions).sum(),
            blocked,
        };
    }
}

impl Blocked {
    fn new(reason: BlockedReason, missing: Vec<String>, detail: String) -> Self {
        Self {
            reason,
            missing,
            detail,
        }
    }

    pub(crate) fn agent_not_registered(template_id: &str) -> Self {
        Self::new(
            BlockedReason::AgentNotRegistered,
            vec![template_id.to_string()],
            format!("agent '{template_id}' is not registered"),
        )
    }

    fn by_wake_error(error: &RuntimeError) -> Option<Self> {
        match error {
            RuntimeError::Draining
            | RuntimeError::Deleting(_)
            | RuntimeError::Store(StoreError::AlreadyLeased { .. })
            | RuntimeError::Store(StoreError::FenceLost { .. }) => None,
            _ => Some(Self::new(
                BlockedReason::LoadFailed,
                Vec::new(),
                error.to_string(),
            )),
        }
    }
}

impl RuntimeInner {
    pub(crate) async fn missing_bindings(&self) -> HashMap<String, Option<Blocked>> {
        let templates = self.templates.read().await;
        let tools = self.tools.read().await;
        let gates = self.gates.read().await;
        templates
            .values()
            .map(|template| {
                let id = &template.spec.id;
                let missing_tools: Vec<String> = template
                    .spec
                    .tools
                    .iter()
                    .filter(|tool| {
                        !template.builtins.contains_key(&tool.name)
                            && !tools.handlers.contains_key(&tool.name)
                    })
                    .map(|tool| tool.name.clone())
                    .collect();
                let missing_gates: Vec<String> = template
                    .spec
                    .ports
                    .iter()
                    .filter(|port| {
                        port.has_verifier_gate
                            && !gates.contains_key(&port.id)
                            && !gates.contains_key(&format!("{id}:{}", port.id))
                    })
                    .map(|port| port.id.clone())
                    .collect();
                let blocked = if !missing_tools.is_empty() {
                    let detail = format!(
                        "agent '{id}' lists tools that are not registered: {}",
                        missing_tools.join(", ")
                    );
                    Some(Blocked::new(
                        BlockedReason::ToolsMissing,
                        missing_tools,
                        detail,
                    ))
                } else if !missing_gates.is_empty() {
                    let detail = format!(
                        "agent '{id}' has ports whose gate is not registered: {}",
                        missing_gates.join(", ")
                    );
                    Some(Blocked::new(
                        BlockedReason::GateMissing,
                        missing_gates,
                        detail,
                    ))
                } else {
                    None
                };
                (id.clone(), blocked)
            })
            .collect()
    }

    pub(crate) fn finish_sweep(&self, sweep: Sweep) {
        self.recovery_report
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .update(sweep, Instant::now());
    }
}

impl BorrilRuntime {
    /// Returns which sessions with stored messages can't run them, and why, as the last
    /// recovery sweep found.
    ///
    /// The runtime sweeps every second. A session that another process runs is not blocked.
    pub fn recovery_status(&self) -> RecoveryStatus {
        self.inner()
            .recovery_report
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .status
            .clone()
    }

    /// Returns why the runtime is not ready to serve its agents, or `None` when it is.
    ///
    /// It is ready once stored work was recovered, at least one agent is registered, and every
    /// registered agent has its tools and its gates.
    pub async fn not_ready(&self) -> Option<NotReady> {
        if self.is_draining() {
            return Some(NotReady::Draining);
        }
        let inner = self.inner();
        let swept = inner
            .recovery_report
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .swept;
        if !swept {
            return Some(NotReady::Starting);
        }
        let bindings = inner.missing_bindings().await;
        if bindings.is_empty() {
            return Some(NotReady::NoAgents);
        }
        let incomplete: BTreeMap<String, Blocked> = bindings
            .into_iter()
            .filter_map(|(agent, blocked)| Some((agent, blocked?)))
            .collect();
        if incomplete.is_empty() {
            return None;
        }
        Some(NotReady::Incomplete(incomplete.into_values().collect()))
    }

    /// Returns why a session's stored messages can't run, or `None` when it has none or
    /// nothing keeps them from running.
    ///
    /// It also answers for a session that has only a stored message, which
    /// [`inspect`](Self::inspect) does not know yet.
    ///
    /// # Errors
    ///
    /// Fails when the store cannot be read.
    pub async fn blocked(&self, instance_id: &InstanceId) -> Result<Option<Blocked>, RuntimeError> {
        if self.is_resident(instance_id).await || self.pending_messages(instance_id).await? == 0 {
            return Ok(None);
        }
        let template_id = &instance_id.template_id;
        Ok(
            match self.inner().missing_bindings().await.remove(template_id) {
                None => Some(Blocked::agent_not_registered(template_id)),
                Some(Some(blocked)) => Some(blocked),
                Some(None) => self
                    .inner()
                    .recovery_report
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .failures
                    .get(&instance_id.canonical())
                    .cloned(),
            },
        )
    }

    /// Returns how many of a session's messages are stored and not finished, the one a
    /// running turn answers included.
    ///
    /// # Errors
    ///
    /// Fails when the store cannot be read.
    pub async fn pending_messages(&self, instance_id: &InstanceId) -> Result<u64, RuntimeError> {
        Ok(self
            .inner()
            .store
            .pending_mailbox_count(instance_id)
            .await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sweep(blocked: &Blocked) -> Sweep {
        let mut sweep = Sweep::default();
        for key in ["ada", "bob"] {
            sweep.blocked(&InstanceId::new("support", key), blocked);
        }
        sweep
    }

    #[test]
    fn a_missing_agent_is_warned_about_once_and_only_after_a_while() {
        let blocked = Blocked::agent_not_registered("support");
        let key = ("support".to_string(), BlockedReason::AgentNotRegistered);
        let mut report = RecoveryReport::default();
        let start = Instant::now();
        report.update(sweep(&blocked), start);
        assert_eq!(report.status.blocked_sessions, 2);
        assert!(!report.seen[&key].warned);
        report.update(sweep(&blocked), start + WARN_AFTER);
        assert!(report.seen[&key].warned);
        report.update(Sweep::default(), start + WARN_AFTER * 2);
        assert_eq!(report.status, RecoveryStatus::default());
        assert!(report.seen.is_empty());
    }

    #[test]
    fn only_errors_that_need_someone_block_a_session() {
        let leased = RuntimeError::Store(StoreError::AlreadyLeased {
            instance_id: "support:ada".into(),
        });
        assert_eq!(Blocked::by_wake_error(&leased), None);
        assert_eq!(Blocked::by_wake_error(&RuntimeError::Draining), None);
        let broken = RuntimeError::Store(StoreError::Db("disk full".into()));
        let blocked = Blocked::by_wake_error(&broken).unwrap();
        assert_eq!(blocked.reason, BlockedReason::LoadFailed);
        assert!(blocked.detail.contains("disk full"), "{blocked:?}");
    }
}
