use crate::receipt::ReceiptSink;
use borril_kernel::{ExecutionTreeBudget, InstanceId};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug)]
pub struct ActorContext {
    pub instance_id: InstanceId,
    pub root_instance_id: InstanceId,
    pub fence: u64,
    pub turn_id: String,
    pub root_turn_id: String,
    pub depth: u8,
    pub tool_call_id: Option<String>,
    pub tree_budget: Arc<ExecutionTreeBudget>,
    pub cancel: CancellationToken,
    /// The generation of the template registration this call runs under, or 0 when unknown.
    ///
    /// See [`BorrilRuntime::template_generation`](crate::BorrilRuntime::template_generation).
    pub template_generation: u64,
    /// Whether the call runs in plan mode, where a tool declared with
    /// [`FnTool::runs_in_plan_mode`](crate::FnTool::runs_in_plan_mode) must change nothing.
    pub plan_mode: bool,
    /// Whether a person or the host approved this specific call, rather than the judge, a
    /// grant or a permission rule.
    pub approved_by_person: bool,
    /// Whether the host started the root turn this call serves, so a subagent started from it
    /// can ask a person to approve its calls.
    pub attended: bool,
    /// Records what the call has done, for a call that is then cut off.
    pub receipts: ReceiptSink,
}

impl ActorContext {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        instance_id: InstanceId,
        root_instance_id: InstanceId,
        fence: u64,
        turn_id: String,
        root_turn_id: String,
        depth: u8,
        template_generation: u64,
        tool_call_id: Option<String>,
        tree_budget: Arc<ExecutionTreeBudget>,
        cancel: CancellationToken,
        plan_mode: bool,
        approved_by_person: bool,
    ) -> Self {
        Self {
            instance_id,
            root_instance_id,
            fence,
            turn_id,
            root_turn_id,
            depth,
            tool_call_id,
            tree_budget,
            cancel,
            template_generation,
            plan_mode,
            approved_by_person,
            attended: false,
            receipts: ReceiptSink::default(),
        }
    }
}
