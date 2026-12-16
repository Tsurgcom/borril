use crate::context::ActorContext;
use crate::tools::ToolHandler;
use async_trait::async_trait;
use borril_kernel::{
    ConcurrencyClass, OnSteerPolicy, PendingInteraction, ToolExecutionOutcome, ToolSpec, TrustLevel,
};
use serde_json::{Value, json};

/// Name of the built-in tool that presents a plan to a person, who decides whether plan mode
/// ends. A template lists it by name.
pub const PROPOSE_PLAN_TOOL: &str = "propose_plan";

/// The [`PendingInteraction::kind`] of the question `propose_plan` asks. Its payload holds
/// the `plan` text.
///
/// Approving it ends plan mode, through
/// [`BorrilRuntime::approve_plan`](crate::BorrilRuntime::approve_plan) or an ordinary
/// approval; rejecting it keeps plan mode and returns the reason to the model.
pub const PLAN_APPROVAL_KIND: &str = "plan_approval";

/// Longest plan, in bytes, `propose_plan` accepts.
pub const MAX_PLAN_BYTES: usize = 64 * 1024;

/// The `propose_plan` tool as the model sees it.
pub fn tool_spec() -> ToolSpec {
    ToolSpec {
        name: PROPOSE_PLAN_TOOL.into(),
        description: "In plan mode, present your plan to the person and ask them to approve \
            it. Write the plan in markdown: what you found, the changes you would make, file by \
            file, and how you would check them. If they approve, plan mode ends and you carry \
            out the plan; if not, you get their feedback and stay in plan mode. Outside plan \
            mode there is nothing to approve."
            .into(),
        params_schema: json!({
            "type": "object",
            "properties": {
                "plan": {
                    "type": "string",
                    "description": "The plan, in markdown."
                }
            },
            "required": ["plan"],
            "additionalProperties": false
        }),
        concurrency: ConcurrencyClass::ReadOnlyParallel,
        trust: TrustLevel::Trusted,
        deferred: false,
    }
}

pub(crate) struct ProposePlanHandler;

fn error(message: &str) -> ToolExecutionOutcome {
    ToolExecutionOutcome::Error {
        message: message.into(),
    }
}

#[async_trait]
impl ToolHandler for ProposePlanHandler {
    async fn execute(
        &self,
        ctx: &ActorContext,
        args: Value,
        approved: bool,
    ) -> ToolExecutionOutcome {
        if ctx.depth > 0 {
            return error(
                "A subagent can't ask for its plan to be approved. Return the plan in your answer.",
            );
        }
        let Some(plan) = args
            .get("plan")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|p| !p.is_empty())
        else {
            return error("propose_plan needs the plan as non-empty text in `plan`.");
        };
        if plan.len() > MAX_PLAN_BYTES {
            return error("The plan is too long. Shorten it to the changes and how to check them.");
        }
        if !ctx.plan_mode {
            if approved {
                let content = json!({
                    "approved": true,
                    "note": "The person approved the plan and plan mode is off. Carry it out.",
                });
                return ToolExecutionOutcome::Ok {
                    raw_byte_len: content.to_string().len(),
                    content,
                    profile_patch: None,
                    trust: TrustLevel::Trusted,
                    details: None,
                };
            }
            return error(
                "Plan mode is off, so there is nothing to approve. Go ahead with the work.",
            );
        }
        let call_id = ctx.tool_call_id.clone().unwrap_or_default();
        ToolExecutionOutcome::Suspend {
            interaction: PendingInteraction {
                interaction_id: format!("plan_{call_id}"),
                kind: PLAN_APPROVAL_KIND.into(),
                prompt: "Approve this plan and leave plan mode?".into(),
                payload: json!({
                    "tool_name": PROPOSE_PLAN_TOOL,
                    "call_id": call_id,
                    "plan": plan,
                }),
                on_steer: OnSteerPolicy::Keep,
            },
        }
    }
}
