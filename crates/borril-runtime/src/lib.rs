#![doc = include_str!("../README.md")]

pub mod actor;
pub mod agent_def;
pub mod ask;
mod blocked;
pub mod builder;
pub mod builtins;
mod checkpoints;
mod client_token;
pub mod commands;
pub mod compaction;
pub mod config_file;
pub mod context;
mod erasure;
pub mod event_channel;
pub mod events;
pub mod fn_tool;
mod held_lease;
pub mod hooks;
mod judge;
mod live_permissions;
pub mod mcp;
pub mod models;
pub mod notebook;
pub mod paths;
pub mod permissions;
pub mod plan;
pub mod plugin;
mod policy;
pub mod prelude;
pub mod proactive;
mod production;
pub mod profile;
pub mod prompts;
mod receipt;
pub mod runtime;
pub mod schedules;
pub mod schema;
pub mod search;
pub mod session;
pub mod skills;
pub mod spend;
mod spend_gate;
pub mod store;
pub mod stream;
pub mod subagent;
pub mod telemetry;
pub mod text_edit;
pub mod time;
pub mod tools;
pub mod typed_tool;
mod watch;

pub use actor::{
    AgentEventSubscription, EventBus, EventSubscription, LiveStreamEvent, LiveStreamItem,
    SequencedHostEvent, TextDeltaEvent, TurnEventSubscription,
};
pub use agent_def::{AgentDef, DEFAULT_PORT_ID};
pub use ask::ASK_USER_TOOL;
pub use blocked::{Blocked, BlockedAgent, BlockedReason, NotReady, RecoveryStatus};
pub use borril_kernel::{
    ASK_USER_KIND, Dialog, DialogAnswer, DialogOption, DialogQuestion, interaction_dialog,
};
pub use borril_kernel::{
    ActiveHours, ClockTime, HeadMoveRefusal, HeadMoveReport, HostNotice, JudgeDecision,
    JudgeVerdict, Limit, MAX_HOST_NOTICE_BYTES, MAX_TOOL_DETAILS_BYTES, PLAN_MODE_OFF_NOTICE,
    PLAN_MODE_ON_NOTICE, PLAN_MODE_REFUSAL, PermissionMode, PermissionRule, ProactiveSettings,
    ReasoningEffort, Recovery, RuleAction, RuleScope, RuleSubject, ScopedRule, TimeSettings,
    ToolDetail, ToolExecutionOutcome, TurnCost, UndoneSideEffect,
};
pub use builder::RuntimeBuilder;
pub use checkpoints::{
    CheckpointError, CheckpointInfo, CheckpointSide, CheckpointTarget, FileChange, FileChangeKind,
    FileCheckpoints, RestorePlan, RestoreRequest, SkipReason, SkippedPath,
};
pub use client_token::{
    CLIENT_TOKEN_PREFIX, ClientDetail, ClientGrant, ClientPermission, ClientToken,
    ClientTokenOptions, DEFAULT_CLIENT_TOKEN_TTL, MAX_CLIENT_HOST_TRUTH_BYTES,
    MAX_CLIENT_TOKEN_TTL, MIN_CLIENT_TOKEN_TTL, StoredClientToken, client_token_id, same_digest,
};
pub use commands::{
    Command, CommandInfo, CommandKind, CommandOutcome, CommandSet, CommandSource, ParsedInput,
    Submitted, builtin_command_names,
};
pub use compaction::{
    CompactionReport, CompactionStatus, CompactionSummaryOutput, deterministic_fallback_digest,
    run_compaction_summary,
};
pub use config_file::{
    CONFIG_ENV, ConfigError, ConfigFile, ConfigMcpServer, PROFILE_ENV, resolve_profile,
};
pub use context::ActorContext;
pub use events::{
    AgentEvent, AttachmentSummary, GapChannel, MessageSource, Origin, SequencedAgentEvent,
    ToolProgress,
};
pub use fn_tool::{FnTool, tool_fn};
pub use hooks::{
    AfterCompactInput, AfterToolInput, AfterTurnInput, BeforeCompactDecision, BeforeCompactInput,
    BeforeProviderRequestInput, BeforeToolDecision, BeforeToolInput, ComposedHooks, HeadMoveInput,
    HeadMoveKind, HookHandler, OnYieldDecision, OnYieldInput, SuspendInput,
};
pub use live_permissions::LivePermissions;
pub use mcp::{McpClient, McpError, McpServerConfig, McpToolPolicy, McpTransport};
pub use models::{
    AllowedModel, Confirmation, ConfirmationRequired, KEEP_OPTION, ModelStatus, ModelSwitch,
    SWITCH_OPTION,
};
pub use notebook::{
    FileRoot, FileRootContent, NotebookConfig, NotebookGrep, NotebookGrepMode, NotebookHandle,
    is_notebook_path,
};
pub use permissions::TemplatePermissions;
pub use plan::{MAX_PLAN_BYTES, PLAN_APPROVAL_KIND, PROPOSE_PLAN_TOOL};
pub use plugin::{Plugin, PluginInfo, PluginRegistrar};
pub use proactive::{
    MAX_PROACTIVE_CONTEXT_CHARS, PROACTIVE_CHECK_MAX_OUTPUT_TOKENS, ProactiveEvent,
    ProactiveOutcome, ProactiveSkip, ProactiveSubscription, is_proactive_turn,
};
pub use profile::{
    DEFAULT_LIMITS, EffectiveLimits, LimitKind, LimitName, LimitOverrides, LimitSource, Profile,
    format_usd, fraction_to_permille, usd_to_micro,
};
pub use prompts::{BasePrompt, EnvironmentPrompt, ProjectInstructions, PromptSettings};
pub use receipt::{ReceiptError, ReceiptSink, StartedCalls};
pub use runtime::{
    BorrilRuntime, DispatchHandle, EditHandle, ProviderSummary, ResumeHandle, RuntimeConfig,
    RuntimeError,
};
pub use schedules::{
    CANCEL_SCHEDULE_TOOL, LIST_SCHEDULES_TOOL, NewSchedule, SCHEDULE_WAKEUP_TOOL, ScheduleAt,
    is_reserved_idempotency_key, is_scheduled_turn, scheduling_tool_specs,
};
pub use schema::{format_validation_error, validate_json_schema};
pub use session::{Session, SessionInput, TurnInput, TurnResult, TurnStream};
pub use spend::{DAILY_WINDOW_MS, DailySpend};
#[cfg(feature = "postgres")]
pub use store::postgres::{PostgresOptions, PostgresOwnerLock, PostgresStore};
pub use store::sqlite::SqliteStore;
pub use store::upgrade::{SchemaStatus, UpgradeReport};
pub use store::{
    ArtifactRecord, ArtifactSummary, BorrilStore, DueIdleCompaction, DueSchedule,
    DurableEventRecord, EnqueueResult, ExportedInstanceState, ExportedMessage, ExportedSubagent,
    GcStats, HydratedInstance, InstanceDeletion, InstanceExport, InstanceInspection,
    InstanceListQuery, KeyScope, LastModelCall, LiveToolCall, LiveTurnStatus, MetricsGroup,
    MetricsQuery, MetricsSummary, NotebookDoc, NotebookEntry, NotebookUsage, NotebookWriter,
    ProactiveEventRecord, RetentionPolicy, Schedule, ScheduleCreator, ScheduleKind, SqliteOptions,
    SqliteSynchronous, StoreError, SubagentRecord, SubagentSeed, SubagentStatus, TraceQuery,
    TraceRecord, TurnSpend, UpgradePolicy, VaultEntry,
};
pub use stream::{FenceScrubber, RunawayStreamWatch};
pub use subagent::{
    DISCARD_SUBAGENT_TOOL, LIST_SUBAGENTS_TOOL, MAX_LISTED_SUBAGENTS, MAX_SUBAGENT_MESSAGE_CHARS,
    RESUME_SUBAGENT_TOOL, SubagentRequest, SubagentResult, WarmForkSnapshot, subagent_tool_specs,
};
pub use telemetry::{
    GenAiSpan, TelemetryConfig, TelemetryExporter, format_otlp_json, new_span_id, new_trace_id,
    now_unix_nano, trace_id_from_seed,
};
pub use time::canonical_timezone;
pub use tools::{
    DEFAULT_HOOK_TIMEOUT, DEFAULT_MAX_TOOL_ERROR_BYTES, DEFAULT_MAX_TOOL_TIMEOUT,
    DEFAULT_TOOL_TIMEOUT, LearnedSecrets, OutputHygiene, ScopedToolRegistry, ToolBatchOptions,
    ToolHandler, VerifierGateHandler, execute_tool_batch_with_options, json_shape,
    run_cancellable_tool, run_cancellable_tool_with_timeout,
};
pub use typed_tool::{
    IntoToolOutput, NoticeSink, Permission, ProgressSink, Tool, ToolCx, ToolEffect, ToolError,
    ToolOutput, ToolProgressCallback, ToolRegistrationMeta, TypedToolAdapter, args_schema,
    tool_spec_of,
};
pub use watch::InstanceEvents;
