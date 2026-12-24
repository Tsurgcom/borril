use async_trait::async_trait;
use borril_kernel::{
    CompactionReason, InstanceId, PendingInteraction, ToolExecutionOutcome, TurnOutcome,
};
use borril_providers::ProviderRequestOverrides;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;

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

/// A turn that ended, passed to [`HookHandler::after_turn`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AfterTurnInput {
    /// The instance whose turn ended.
    pub instance_id: String,
    /// The turn that ended.
    pub turn_id: String,
    /// How it ended: completed, failed, cancelled or out of budget, never suspended.
    pub outcome: TurnOutcome,
}

/// A turn that stopped to wait for an answer, or is about to go on after one, passed to
/// [`HookHandler::after_suspend`] and [`HookHandler::before_resume`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuspendInput {
    /// The instance whose turn waits.
    pub instance_id: String,
    /// The turn.
    pub turn_id: String,
}

/// Which operation moved a conversation's head.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HeadMoveKind {
    /// Turns were taken back.
    Undo,
    /// Turns an undo took back were brought back.
    Redo,
    /// Turns were hidden so an edited message can run in their place.
    Edit,
}

/// A head move that was committed, passed to [`HookHandler::after_head_move`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeadMoveInput {
    /// The instance whose head moved.
    pub instance_id: String,
    /// Undo, redo or edit.
    pub kind: HeadMoveKind,
    /// The turns undone, redone or hidden by the edit, oldest first.
    pub turn_ids: Vec<String>,
    /// The last turn still visible after the move, or `None` when none is.
    pub head_turn_id: Option<String>,
    /// For an edit, the turn the edited message runs as.
    pub new_turn_id: Option<String>,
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

    /// Runs after a turn ends and is stored, whatever its outcome, but not when it suspends.
    ///
    /// The next turn of the instance waits for it, up to the hook timeout.
    async fn after_turn(&self, _input: AfterTurnInput) {}

    /// Runs after undo, redo or an edit moves the conversation's head and the move is stored.
    ///
    /// The caller of the head move gets its result after this returns, up to the hook
    /// timeout. It never runs for a refused move.
    async fn after_head_move(&self, _input: HeadMoveInput) {}

    /// Runs after a turn suspends to wait for an approval or another answer, once the
    /// suspension is stored.
    async fn after_suspend(&self, _input: SuspendInput) {}

    /// Runs when an answer arrives for a suspended turn, before the turn goes on.
    async fn before_resume(&self, _input: SuspendInput) {}
}

/// The hooks that apply to one instance: the host's hooks and those of its template's plugins.
///
/// The host slot is shared by the whole runtime and read on every use, so hooks the host
/// registers later still apply. Plugin hooks are fixed when the instance is loaded.
#[derive(Clone, Default)]
pub struct HookSlot {
    host: Arc<RwLock<Option<Arc<dyn HookHandler>>>>,
    plugins: Option<Arc<dyn HookHandler>>,
}

impl HookSlot {
    pub(crate) fn new(
        host: Arc<RwLock<Option<Arc<dyn HookHandler>>>>,
        plugins: Option<Arc<dyn HookHandler>>,
    ) -> Self {
        Self { host, plugins }
    }

    /// Returns the hooks to run now, or `None` when neither the host nor a plugin has any.
    pub async fn snapshot(&self) -> Option<Arc<dyn HookHandler>> {
        let host = self.host.read().await.clone();
        match (host, &self.plugins) {
            (None, None) => None,
            (Some(host), None) => Some(host),
            (None, Some(plugins)) => Some(plugins.clone()),
            (Some(host), Some(plugins)) => {
                Some(Arc::new(ComposedHooks::new(vec![host, plugins.clone()])))
            }
        }
    }
}

pub(crate) async fn run_after_turn_hook(
    hooks: &HookSlot,
    hook_timeout: Duration,
    instance_id: &InstanceId,
    turn_id: &str,
    outcome: &TurnOutcome,
) {
    if matches!(outcome, TurnOutcome::Suspended { .. }) {
        return;
    }
    let Some(hook) = hooks.snapshot().await else {
        return;
    };
    let input = AfterTurnInput {
        instance_id: instance_id.canonical(),
        turn_id: turn_id.to_string(),
        outcome: outcome.clone(),
    };
    if tokio::time::timeout(hook_timeout, hook.after_turn(input))
        .await
        .is_err()
    {
        tracing::warn!(instance_id = %instance_id.canonical(), "after_turn hook timed out");
    }
}

pub(crate) async fn run_after_suspend_hook(
    hooks: &HookSlot,
    hook_timeout: Duration,
    instance_id: &InstanceId,
    turn_id: &str,
) {
    let Some(hook) = hooks.snapshot().await else {
        return;
    };
    let input = SuspendInput {
        instance_id: instance_id.canonical(),
        turn_id: turn_id.to_string(),
    };
    if tokio::time::timeout(hook_timeout, hook.after_suspend(input))
        .await
        .is_err()
    {
        tracing::warn!(instance_id = %instance_id.canonical(), "after_suspend hook timed out");
    }
}

pub(crate) async fn run_before_resume_hook(
    hooks: &HookSlot,
    hook_timeout: Duration,
    instance_id: &InstanceId,
    turn_id: &str,
) {
    let Some(hook) = hooks.snapshot().await else {
        return;
    };
    let input = SuspendInput {
        instance_id: instance_id.canonical(),
        turn_id: turn_id.to_string(),
    };
    if tokio::time::timeout(hook_timeout, hook.before_resume(input))
        .await
        .is_err()
    {
        tracing::warn!(instance_id = %instance_id.canonical(), "before_resume hook timed out");
    }
}

/// Runs several hook handlers as one, in order.
///
/// `before_tool` stops at the first handler that denies or suspends, and passes edited
/// arguments on to the next. `after_tool` passes each handler's outcome to the next.
/// `on_yield` and `before_compact` take the first decision other than the default.
/// `before_provider_request` merges overrides, later handlers winning on conflicts.
/// `after_compact`, `after_turn`, `after_head_move`, `after_suspend` and `before_resume` run
/// every handler.
pub struct ComposedHooks {
    handlers: Vec<Arc<dyn HookHandler>>,
}

impl ComposedHooks {
    /// Combines handlers that run in the given order.
    pub fn new(handlers: Vec<Arc<dyn HookHandler>>) -> Self {
        Self { handlers }
    }
}

#[async_trait]
impl HookHandler for ComposedHooks {
    async fn before_provider_request(
        &self,
        input: BeforeProviderRequestInput,
    ) -> Option<ProviderRequestOverrides> {
        let mut merged: Option<ProviderRequestOverrides> = None;
        for handler in &self.handlers {
            if let Some(next) = handler.before_provider_request(input.clone()).await {
                let acc = merged.get_or_insert_with(ProviderRequestOverrides::default);
                acc.extra_body.extend(next.extra_body);
                acc.extra_headers.extend(next.extra_headers);
                if next.reasoning_effort.is_some() {
                    acc.reasoning_effort = next.reasoning_effort;
                }
                if next.max_output_tokens.is_some() {
                    acc.max_output_tokens = next.max_output_tokens;
                }
            }
        }
        merged
    }

    async fn before_tool(&self, mut input: BeforeToolInput) -> BeforeToolDecision {
        let mut edited = false;
        for handler in &self.handlers {
            match handler.before_tool(input.clone()).await {
                BeforeToolDecision::Allow => {}
                BeforeToolDecision::EditArgs { args } => {
                    input.args = args;
                    edited = true;
                }
                decision => return decision,
            }
        }
        if edited {
            BeforeToolDecision::EditArgs { args: input.args }
        } else {
            BeforeToolDecision::Allow
        }
    }

    async fn after_tool(
        &self,
        input: AfterToolInput,
        mut outcome: ToolExecutionOutcome,
    ) -> ToolExecutionOutcome {
        for handler in &self.handlers {
            outcome = handler.after_tool(input.clone(), outcome).await;
        }
        outcome
    }

    async fn on_yield(&self, input: OnYieldInput) -> OnYieldDecision {
        for handler in &self.handlers {
            if let decision @ OnYieldDecision::Continue { .. } =
                handler.on_yield(input.clone()).await
            {
                return decision;
            }
        }
        OnYieldDecision::Finish
    }

    async fn before_compact(&self, input: BeforeCompactInput) -> BeforeCompactDecision {
        for handler in &self.handlers {
            match handler.before_compact(input.clone()).await {
                BeforeCompactDecision::Proceed => {}
                decision => return decision,
            }
        }
        BeforeCompactDecision::Proceed
    }

    async fn after_compact(&self, input: AfterCompactInput) {
        for handler in &self.handlers {
            handler.after_compact(input.clone()).await;
        }
    }

    async fn after_turn(&self, input: AfterTurnInput) {
        for handler in &self.handlers {
            handler.after_turn(input.clone()).await;
        }
    }

    async fn after_head_move(&self, input: HeadMoveInput) {
        for handler in &self.handlers {
            handler.after_head_move(input.clone()).await;
        }
    }

    async fn after_suspend(&self, input: SuspendInput) {
        for handler in &self.handlers {
            handler.after_suspend(input.clone()).await;
        }
    }

    async fn before_resume(&self, input: SuspendInput) {
        for handler in &self.handlers {
            handler.before_resume(input.clone()).await;
        }
    }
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
