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
}
