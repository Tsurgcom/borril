//! The daemon's JSON-RPC and notification contract in one table.

use crate::wire::version_at_least;

/// Protocol version that introduced rich client events, the client role and `instance.watch`.
pub const RICH_EVENTS_PROTOCOL: &str = "0.13";

/// Protocol version from which tool permissions are sent explicitly instead of the legacy
/// approval flag.
pub const LEGACY_TOOL_PERMISSIONS_PROTOCOL: &str = "0.15";

/// Protocol version that introduced the structured agent notifications.
pub const STRUCTURED_NOTIFICATIONS_PROTOCOL: &str = "0.8";

/// What a connection may do, from reading to registering the agent's tools.
///
/// A listener caps the role its connections can take: the attach socket of a process that
/// holds a database accepts clients and observers, never a second host.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum PeerRole {
    /// Reads state, history and events, and changes nothing.
    Observer,
    /// Talks to agents the host registered: sends, steers and cancels, answers approvals,
    /// undoes and redoes, switches the model and permission mode and runs commands. It can't
    /// register or replace tools, templates, plugins, hooks or configuration.
    Client,
    /// Registers the agents, their tools and hooks, and serves the tools' calls.
    Host,
}

impl PeerRole {
    pub(crate) fn from_u8(value: u8) -> Self {
        match value {
            2 => Self::Host,
            1 => Self::Client,
            _ => Self::Observer,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Observer => "observer",
            Self::Client => "client",
            Self::Host => "host",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Roles(u8);

impl Roles {
    const HOST: Self = Self(1);
    const CLIENT: Self = Self(2);
    const OBSERVER: Self = Self(4);
    pub const ALL: Self = Self(7);
    pub const CLIENT_AND_OBSERVER: Self = Self(6);
    pub const CLIENT_ONLY: Self = Self(2);

    pub const fn contains(self, role: PeerRole) -> bool {
        let bit = match role {
            PeerRole::Host => Self::HOST.0,
            PeerRole::Client => Self::CLIENT.0,
            PeerRole::Observer => Self::OBSERVER.0,
        };
        self.0 & bit != 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Method {
    HostHello,
    DaemonHealth,
    DaemonStats,
    RegistryRegisterProvider,
    RegistryRegisterPricing,
    RegistryRegisterSkill,
    RegistryRegisterTool,
    RegistryRegisterMount,
    RegistryRegisterPlugin,
    RegistryLoadWasmPlugin,
    RegistryRegisterTemplate,
    TemplateUpsert,
    RegistryRegisterHooks,
    RegistryList,
    InstancePrewarm,
    InstanceDispatch,
    InstanceSteer,
    InstanceCancel,
    InstanceResume,
    InstanceWatch,
    InstanceSubscribe,
    InstanceUnsubscribe,
    InstanceFork,
    InstanceEventsSince,
    InstanceInspect,
    InstanceList,
    InstanceHistory,
    TraceQuery,
    MetricsSummary,
    ArtifactGet,
    ArtifactList,
    BusSend,
    VaultInsert,
    VaultRecall,
    VaultRecordCitation,
    ScheduleCreate,
    ScheduleList,
    ScheduleCancel,
    InstanceSetTimezone,
    InstanceSetPermissionMode,
    InstancePermissionMode,
    InstanceClearTaint,
    InstanceAddPermissionRule,
    InstanceRemovePermissionRule,
    InstancePermissionRules,
    InstanceSuggestRule,
    InstanceModel,
    InstanceSwitchModel,
    InstanceSetReasoningEffort,
    InstanceResetModel,
    TemplateSetPermissionMode,
    TemplatePermissionMode,
    InstanceDelete,
    InstanceDeleteKey,
    UserDailySpend,
    UserSetDailySpendCap,
    InstanceExport,
    InstanceCompact,
    CommandList,
    CommandInvoke,
    InstanceUndo,
    InstanceRedo,
    InstanceCheckpoints,
    InstanceRestoreFiles,
    InstanceEdit,
    ProactiveCheck,
    SandboxWorkspace,
    SubagentList,
    SubagentResume,
    SubagentAnswer,
    SubagentStop,
    SubagentDiscard,
}

#[derive(Clone, Copy, Debug)]
pub struct MethodSpec {
    pub method: Method,
    pub name: &'static str,
    pub roles: Roles,
    pub pre_hello: bool,
    pub registry_write: bool,
    pub unordered_wait: bool,
    pub dispatch_runs_command: bool,
    pub conversation_scoped_client: bool,
}

const fn entry(method: Method, name: &'static str, roles: Roles) -> MethodSpec {
    MethodSpec {
        method,
        name,
        roles,
        pre_hello: false,
        registry_write: false,
        unordered_wait: false,
        dispatch_runs_command: false,
        conversation_scoped_client: false,
    }
}

const fn host(method: Method, name: &'static str) -> MethodSpec {
    entry(method, name, Roles::HOST)
}

const fn any(method: Method, name: &'static str) -> MethodSpec {
    entry(method, name, Roles::ALL)
}

const fn client(method: Method, name: &'static str) -> MethodSpec {
    entry(method, name, Roles::CLIENT_ONLY)
}

const fn registry_write(mut spec: MethodSpec) -> MethodSpec {
    spec.registry_write = true;
    spec
}

const fn unordered_wait(mut spec: MethodSpec) -> MethodSpec {
    spec.unordered_wait = true;
    spec
}

const fn pre_hello(mut spec: MethodSpec) -> MethodSpec {
    spec.pre_hello = true;
    spec
}

const fn mark_dispatch_runs_command(mut spec: MethodSpec) -> MethodSpec {
    spec.dispatch_runs_command = true;
    spec
}

const fn conversation_scoped_client(mut spec: MethodSpec) -> MethodSpec {
    spec.conversation_scoped_client = true;
    spec
}

pub const METHODS: &[MethodSpec] = &[
    pre_hello(any(Method::HostHello, "host.hello")),
    pre_hello(any(Method::DaemonHealth, "daemon.health")),
    any(Method::DaemonStats, "daemon.stats"),
    registry_write(host(
        Method::RegistryRegisterProvider,
        "registry.register_provider",
    )),
    host(Method::RegistryRegisterPricing, "registry.register_pricing"),
    registry_write(host(
        Method::RegistryRegisterSkill,
        "registry.register_skill",
    )),
    registry_write(host(Method::RegistryRegisterTool, "registry.register_tool")),
    registry_write(host(
        Method::RegistryRegisterMount,
        "registry.register_mount",
    )),
    registry_write(host(
        Method::RegistryRegisterPlugin,
        "registry.register_plugin",
    )),
    host(Method::RegistryLoadWasmPlugin, "registry.load_wasm_plugin"),
    registry_write(host(
        Method::RegistryRegisterTemplate,
        "registry.register_template",
    )),
    registry_write(host(Method::TemplateUpsert, "template.upsert")),
    host(Method::RegistryRegisterHooks, "registry.register_hooks"),
    any(Method::RegistryList, "registry.list"),
    client(Method::InstancePrewarm, "instance.prewarm"),
    mark_dispatch_runs_command(client(Method::InstanceDispatch, "instance.dispatch")),
    client(Method::InstanceSteer, "instance.steer"),
    client(Method::InstanceCancel, "instance.cancel"),
    client(Method::InstanceResume, "instance.resume"),
    any(Method::InstanceWatch, "instance.watch"),
    any(Method::InstanceSubscribe, "instance.subscribe"),
    any(Method::InstanceUnsubscribe, "instance.unsubscribe"),
    host(Method::InstanceFork, "instance.fork"),
    any(Method::InstanceEventsSince, "instance.events_since"),
    any(Method::InstanceInspect, "instance.inspect"),
    any(Method::InstanceList, "instance.list"),
    any(Method::InstanceHistory, "instance.history"),
    any(Method::TraceQuery, "trace.query"),
    any(Method::MetricsSummary, "metrics.summary"),
    any(Method::ArtifactGet, "artifact.get"),
    any(Method::ArtifactList, "artifact.list"),
    host(Method::BusSend, "bus.send"),
    host(Method::VaultInsert, "vault.insert"),
    any(Method::VaultRecall, "vault.recall"),
    host(Method::VaultRecordCitation, "vault.record_citation"),
    host(Method::ScheduleCreate, "schedule.create"),
    any(Method::ScheduleList, "schedule.list"),
    host(Method::ScheduleCancel, "schedule.cancel"),
    host(Method::InstanceSetTimezone, "instance.set_timezone"),
    client(
        Method::InstanceSetPermissionMode,
        "instance.set_permission_mode",
    ),
    any(Method::InstancePermissionMode, "instance.permission_mode"),
    client(Method::InstanceClearTaint, "instance.clear_taint"),
    conversation_scoped_client(client(
        Method::InstanceAddPermissionRule,
        "instance.add_permission_rule",
    )),
    host(
        Method::InstanceRemovePermissionRule,
        "instance.remove_permission_rule",
    ),
    any(Method::InstancePermissionRules, "instance.permission_rules"),
    client(Method::InstanceSuggestRule, "instance.suggest_rule"),
    any(Method::InstanceModel, "instance.model"),
    unordered_wait(client(Method::InstanceSwitchModel, "instance.switch_model")),
    unordered_wait(client(
        Method::InstanceSetReasoningEffort,
        "instance.set_reasoning_effort",
    )),
    unordered_wait(client(Method::InstanceResetModel, "instance.reset_model")),
    host(
        Method::TemplateSetPermissionMode,
        "template.set_permission_mode",
    ),
    host(Method::TemplatePermissionMode, "template.permission_mode"),
    host(Method::InstanceDelete, "instance.delete"),
    host(Method::InstanceDeleteKey, "instance.delete_key"),
    any(Method::UserDailySpend, "user.daily_spend"),
    host(Method::UserSetDailySpendCap, "user.set_daily_spend_cap"),
    client(Method::InstanceExport, "instance.export"),
    unordered_wait(client(Method::InstanceCompact, "instance.compact")),
    any(Method::CommandList, "command.list"),
    unordered_wait(client(Method::CommandInvoke, "command.invoke")),
    client(Method::InstanceUndo, "instance.undo"),
    client(Method::InstanceRedo, "instance.redo"),
    any(Method::InstanceCheckpoints, "instance.checkpoints"),
    client(Method::InstanceRestoreFiles, "instance.restore_files"),
    client(Method::InstanceEdit, "instance.edit"),
    host(Method::ProactiveCheck, "proactive.check"),
    host(Method::SandboxWorkspace, "sandbox.workspace"),
    any(Method::SubagentList, "subagent.list"),
    host(Method::SubagentResume, "subagent.resume"),
    client(Method::SubagentAnswer, "subagent.answer"),
    host(Method::SubagentStop, "subagent.stop"),
    host(Method::SubagentDiscard, "subagent.discard"),
];

pub fn method_spec(method: &str) -> Option<&'static MethodSpec> {
    METHODS.iter().find(|spec| spec.name == method)
}

pub fn method_spec_by_id(method: Method) -> &'static MethodSpec {
    METHODS
        .iter()
        .find(|spec| spec.method == method)
        .expect("every Method has a spec")
}

pub fn is_pre_hello_allowed(method: &str) -> bool {
    method_spec(method).is_some_and(|spec| spec.pre_hello)
}

pub fn is_unordered_wait(method: &str) -> bool {
    method_spec(method).is_some_and(|spec| spec.unordered_wait)
}

pub fn dispatch_runs_command(method: &str) -> bool {
    method_spec(method).is_some_and(|spec| spec.dispatch_runs_command)
}

pub fn allows_role(role: PeerRole, method: &str, params: &serde_json::Value) -> bool {
    if role == PeerRole::Host {
        return true;
    }
    let Some(spec) = method_spec(method) else {
        return false;
    };
    if !spec.roles.contains(role) {
        return false;
    }
    if role == PeerRole::Client
        && spec.conversation_scoped_client
        && params.get("scope").and_then(serde_json::Value::as_str) != Some("conversation")
    {
        return false;
    }
    true
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Notification {
    AgentEvent,
    ToolArgsDelta,
    ToolProgress,
    ModelUsage,
    TurnRetrying,
    CompactionStarted,
    CompactionFinished,
    CompactionFailed,
    TurnsUndone,
    TurnsRedone,
    ToolFinished,
    ToolJudged,
    ProactiveCheckFailed,
    ProactiveCheckFailedLive,
    TurnStarted,
    StreamFlushBarrier,
    StreamReset,
    ToolStarted,
    SubagentProgress,
    GateRetrying,
    TurnSuspended,
    TurnCompleted,
    TurnGateFailed,
    TurnFailed,
    StreamDelta,
    StreamReasoningDelta,
    StreamGap,
    ProactiveTurnStarted,
    ProactiveTurnSuspended,
    ProactiveTurnFinished,
    ScheduleTurnSuspended,
    ScheduleTurnFinished,
    HostCancel,
    HostCancelTool,
}

#[derive(Clone, Copy, Debug)]
pub struct NotificationSpec {
    pub notification: Notification,
    pub name: &'static str,
    pub since: &'static str,
}

const fn notify(notification: Notification, name: &'static str) -> NotificationSpec {
    NotificationSpec {
        notification,
        name,
        since: crate::wire::MIN_PROTOCOL_VERSION,
    }
}

const fn notify_since(
    notification: Notification,
    name: &'static str,
    since: &'static str,
) -> NotificationSpec {
    NotificationSpec {
        notification,
        name,
        since,
    }
}

pub const NOTIFICATIONS: &[NotificationSpec] = &[
    notify_since(
        Notification::AgentEvent,
        "agent.event",
        RICH_EVENTS_PROTOCOL,
    ),
    notify_since(
        Notification::ToolArgsDelta,
        "tool.args_delta",
        STRUCTURED_NOTIFICATIONS_PROTOCOL,
    ),
    notify_since(
        Notification::ToolProgress,
        "tool.progress",
        STRUCTURED_NOTIFICATIONS_PROTOCOL,
    ),
    notify_since(
        Notification::ModelUsage,
        "model.usage",
        STRUCTURED_NOTIFICATIONS_PROTOCOL,
    ),
    notify_since(
        Notification::TurnRetrying,
        "turn.retrying",
        STRUCTURED_NOTIFICATIONS_PROTOCOL,
    ),
    notify_since(
        Notification::CompactionStarted,
        "compaction.started",
        STRUCTURED_NOTIFICATIONS_PROTOCOL,
    ),
    notify_since(
        Notification::CompactionFinished,
        "compaction.finished",
        STRUCTURED_NOTIFICATIONS_PROTOCOL,
    ),
    notify_since(
        Notification::CompactionFailed,
        "compaction.failed",
        STRUCTURED_NOTIFICATIONS_PROTOCOL,
    ),
    notify(Notification::TurnsUndone, "turns.undone"),
    notify(Notification::TurnsRedone, "turns.redone"),
    notify(Notification::ToolFinished, "tool.finished"),
    notify(Notification::ToolJudged, "tool.judged"),
    notify(Notification::ProactiveCheckFailed, "proactive_check.failed"),
    notify(
        Notification::ProactiveCheckFailedLive,
        "proactive.check_failed",
    ),
    notify(Notification::TurnStarted, "turn.started"),
    notify(Notification::StreamFlushBarrier, "stream.flush_barrier"),
    notify(Notification::StreamReset, "stream.reset"),
    notify(Notification::ToolStarted, "tool.started"),
    notify(Notification::SubagentProgress, "subagent.progress"),
    notify(Notification::GateRetrying, "gate.retrying"),
    notify(Notification::TurnSuspended, "turn.suspended"),
    notify(Notification::TurnCompleted, "turn.completed"),
    notify(Notification::TurnGateFailed, "turn.gate_failed"),
    notify(Notification::TurnFailed, "turn.failed"),
    notify(Notification::StreamDelta, "stream.delta"),
    notify(Notification::StreamReasoningDelta, "stream.reasoning_delta"),
    notify(Notification::StreamGap, "stream.gap"),
    notify(Notification::ProactiveTurnStarted, "proactive.turn_started"),
    notify(
        Notification::ProactiveTurnSuspended,
        "proactive.turn_suspended",
    ),
    notify(
        Notification::ProactiveTurnFinished,
        "proactive.turn_finished",
    ),
    notify(
        Notification::ScheduleTurnSuspended,
        "schedule.turn_suspended",
    ),
    notify(Notification::ScheduleTurnFinished, "schedule.turn_finished"),
    notify(Notification::HostCancel, "host.cancel"),
    notify(Notification::HostCancelTool, "host.cancel_tool"),
];

impl Notification {
    pub fn spec(self) -> &'static NotificationSpec {
        NOTIFICATIONS
            .iter()
            .find(|spec| spec.notification == self)
            .expect("every Notification has a spec")
    }

    pub fn name(self) -> &'static str {
        self.spec().name
    }

    pub fn since(self) -> &'static str {
        self.spec().since
    }
}

pub fn notifications_hidden_before(protocol_version: &str) -> Vec<String> {
    NOTIFICATIONS
        .iter()
        .filter(|spec| !version_at_least(protocol_version, spec.since))
        .map(|spec| spec.name.to_string())
        .collect()
}
