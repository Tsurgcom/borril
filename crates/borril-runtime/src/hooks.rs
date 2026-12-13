use async_trait::async_trait;
use borril_kernel::{CompactionReason, PendingInteraction, ToolExecutionOutcome};
use borril_providers::ProviderRequestOverrides;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BeforeProviderRequestInput {
    pub instance_id: String,
    pub turn_id: String,
    pub step_index: u32,
    pub provider: String,
    pub model: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BeforeToolInput {
    pub instance_id: String,
    pub turn_id: String,
    pub call_id: String,
    pub tool_name: String,
    pub args: Value,
    #[serde(default)]
    pub approved: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum BeforeToolDecision {
    Allow,
    EditArgs { args: Value },
    Deny { reason: String },
    Suspend { interaction: PendingInteraction },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AfterToolInput {
    pub instance_id: String,
    pub turn_id: String,
    pub call_id: String,
    pub tool_name: String,
    pub args: Value,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnYieldInput {
    pub instance_id: String,
    pub turn_id: String,
    pub output: Value,
    #[serde(default)]
    pub yield_count: u8,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum OnYieldDecision {
    Finish,
    Continue { message: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BeforeCompactInput {
    pub instance_id: String,
    pub turn_id: String,
    pub reason: CompactionReason,
    pub entries_count: usize,
    pub new_checkpoint_seq: u64,
    #[serde(default)]
    pub previous_summary: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum BeforeCompactDecision {
    Proceed,
    Decline,
    CustomSummary { summary: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AfterCompactInput {
    pub instance_id: String,
    pub turn_id: String,
    pub reason: CompactionReason,
    pub new_checkpoint_seq: u64,
    pub summary_chars: usize,
}

#[async_trait]
pub trait HookHandler: Send + Sync {
    async fn before_provider_request(
        &self,
        _input: BeforeProviderRequestInput,
    ) -> Option<ProviderRequestOverrides> {
        None
    }

    async fn before_tool(&self, _input: BeforeToolInput) -> BeforeToolDecision {
        BeforeToolDecision::Allow
    }

    async fn after_tool(
        &self,
        _input: AfterToolInput,
        outcome: ToolExecutionOutcome,
    ) -> ToolExecutionOutcome {
        outcome
    }

    async fn on_yield(&self, _input: OnYieldInput) -> OnYieldDecision {
        OnYieldDecision::Finish
    }

    async fn before_compact(&self, _input: BeforeCompactInput) -> BeforeCompactDecision {
        BeforeCompactDecision::Proceed
    }

    async fn after_compact(&self, _input: AfterCompactInput) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use borril_kernel::OnSteerPolicy;
    use serde_json::json;

    #[test]
    fn hook_decisions_roundtrip_with_action_tags() {
        let allow = serde_json::to_value(BeforeToolDecision::Allow).unwrap();
        assert_eq!(allow, json!({ "action": "allow" }));

        let edit = serde_json::to_value(BeforeToolDecision::EditArgs {
            args: json!({ "x": 1 }),
        })
        .unwrap();
        assert_eq!(edit, json!({ "action": "edit_args", "args": { "x": 1 } }));

        let deny = serde_json::to_value(BeforeToolDecision::Deny {
            reason: "blocked".into(),
        })
        .unwrap();
        assert_eq!(deny, json!({ "action": "deny", "reason": "blocked" }));

        let susp = BeforeToolDecision::Suspend {
            interaction: PendingInteraction {
                interaction_id: "i1".into(),
                kind: "approval".into(),
                prompt: "Approve?".into(),
                payload: json!({}),
                on_steer: OnSteerPolicy::Keep,
            },
        };
        let susp_json = serde_json::to_value(&susp).unwrap();
        assert_eq!(susp_json["action"], "suspend");
        let back: BeforeToolDecision = serde_json::from_value(susp_json).unwrap();
        assert_eq!(back, susp);

        let cont = serde_json::to_value(OnYieldDecision::Continue {
            message: "keep going".into(),
        })
        .unwrap();
        assert_eq!(
            cont,
            json!({ "action": "continue", "message": "keep going" })
        );

        let custom = serde_json::to_value(BeforeCompactDecision::CustomSummary {
            summary: "condensed".into(),
        })
        .unwrap();
        assert_eq!(
            custom,
            json!({ "action": "custom_summary", "summary": "condensed" })
        );
    }
}
