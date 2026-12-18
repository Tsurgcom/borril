//! Names and specs of the runtime's built-in tools.

use borril_kernel::ToolSpec;

pub use borril_kernel::{CALL_TOOL_NAME, SEARCH_TOOLS_NAME};

/// Name of the built-in tool that reads a spilled artifact back from the store.
pub const READ_ARTIFACT_TOOL: &str = "read_artifact";
/// Name of the built-in tool that searches an instance's Vault memory.
pub const RECALL_VAULT_TOOL: &str = "recall_vault";
/// Name of the built-in tool that loads an on-demand skill.
pub const LOAD_SKILL_TOOL: &str = "load_skill";
/// Name of the built-in tool that spawns a subagent.
pub const SPAWN_SUBAGENT_TOOL: &str = "spawn_subagent";
/// Name of the built-in tool that lists the instance's subagents.
pub const LIST_SUBAGENTS_TOOL: &str = "list_subagents";
/// Name of the built-in tool that resumes a subagent.
pub const RESUME_SUBAGENT_TOOL: &str = "resume_subagent";
/// Name of the built-in tool that discards a subagent.
pub const DISCARD_SUBAGENT_TOOL: &str = "discard_subagent";
/// Name of the built-in tool that reads a skill's text resources.
pub const READ_SKILL_RESOURCE_TOOL: &str = "read_skill_resource";
/// Name of the built-in tool that searches a model's provider for native web search.
pub const WEB_SEARCH_TOOL: &str = "web_search";
/// Name of the built-in tool that presents a plan for approval.
pub const PROPOSE_PLAN_TOOL: &str = "propose_plan";
/// Name of the built-in tool that asks a person a multiple-choice question.
pub const ASK_USER_TOOL: &str = "ask_user";
/// Name of the built-in tool that schedules a wake-up message to the instance.
pub const SCHEDULE_WAKEUP_TOOL: &str = "schedule_wakeup";
/// Name of the built-in tool that lists the instance's schedules.
pub const LIST_SCHEDULES_TOOL: &str = "list_schedules";
/// Name of the built-in tool that cancels a schedule.
pub const CANCEL_SCHEDULE_TOOL: &str = "cancel_schedule";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BuiltinMetadata {
    pub(crate) builtin: bool,
    pub(crate) plan_safe: bool,
    pub(crate) sends_data: bool,
    pub(crate) host_listable: bool,
}

const fn metadata(plan_safe: bool, sends_data: bool, host_listable: bool) -> BuiltinMetadata {
    BuiltinMetadata {
        builtin: true,
        plan_safe,
        sends_data,
        host_listable,
    }
}

const BUILTIN_TOOLS: &[(&str, BuiltinMetadata)] = &[
    (READ_ARTIFACT_TOOL, metadata(false, false, true)),
    (RECALL_VAULT_TOOL, metadata(false, false, true)),
    (LOAD_SKILL_TOOL, metadata(false, false, true)),
    (SPAWN_SUBAGENT_TOOL, metadata(true, false, false)),
    (LIST_SUBAGENTS_TOOL, metadata(false, false, true)),
    (RESUME_SUBAGENT_TOOL, metadata(true, false, true)),
    (DISCARD_SUBAGENT_TOOL, metadata(false, false, true)),
    (READ_SKILL_RESOURCE_TOOL, metadata(false, false, false)),
    (WEB_SEARCH_TOOL, metadata(false, true, true)),
    (PROPOSE_PLAN_TOOL, metadata(false, false, true)),
    (ASK_USER_TOOL, metadata(false, false, true)),
    (SCHEDULE_WAKEUP_TOOL, metadata(false, false, true)),
    (LIST_SCHEDULES_TOOL, metadata(false, false, true)),
    (CANCEL_SCHEDULE_TOOL, metadata(false, false, true)),
    (SEARCH_TOOLS_NAME, metadata(false, false, false)),
    (CALL_TOOL_NAME, metadata(false, false, false)),
];

pub(crate) fn builtin_metadata(name: &str) -> Option<&'static BuiltinMetadata> {
    BUILTIN_TOOLS
        .iter()
        .find(|(tool, _)| *tool == name)
        .map(|(_, metadata)| metadata)
}

/// Returns the model-facing spec of the built-in tool named `name` when it takes no
/// template-specific configuration and the host may list it as a tool.
///
/// `spawn_subagent` is resolved separately by [`spawn_subagent_tool_spec`] because its enum of
/// allowed child templates comes from the template. Runtime-managed tools return `None`.
pub fn tool_spec(name: &str) -> Option<ToolSpec> {
    if !builtin_metadata(name).is_some_and(|metadata| metadata.host_listable) {
        return None;
    }
    match name {
        READ_ARTIFACT_TOOL => Some(crate::tools::BorrilReadArtifactHandler::tool_spec()),
        RECALL_VAULT_TOOL => Some(crate::tools::BorrilVaultRecallHandler::tool_spec()),
        LOAD_SKILL_TOOL => Some(crate::tools::BorrilLoadSkillHandler::tool_spec()),
        WEB_SEARCH_TOOL => Some(crate::search::tool_spec()),
        PROPOSE_PLAN_TOOL => Some(crate::plan::tool_spec()),
        ASK_USER_TOOL => Some(crate::ask::tool_spec()),
        LIST_SUBAGENTS_TOOL | RESUME_SUBAGENT_TOOL | DISCARD_SUBAGENT_TOOL => {
            crate::subagent::subagent_tool_specs()
                .into_iter()
                .find(|spec| spec.name == name)
        }
        SCHEDULE_WAKEUP_TOOL | LIST_SCHEDULES_TOOL | CANCEL_SCHEDULE_TOOL => {
            crate::schedules::scheduling_tool_specs()
                .into_iter()
                .find(|spec| spec.name == name)
        }
        _ => None,
    }
}

/// Returns the model-facing spec of `spawn_subagent` limited to `allowed` child templates.
pub fn spawn_subagent_tool_spec(allowed: &[String]) -> ToolSpec {
    crate::tools::BorrilSpawnSubagentHandler::tool_spec(allowed)
}
