use crate::actor::{recheck_permissions, tighten_calls};
use crate::permissions::permission_settings;
use crate::policy::{PinnedTools, ToolPolicies};
use crate::runtime::RuntimeInner;
use borril_kernel::{ExecutableToolCall, InstanceId, PermissionMode, TemplateSpec};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex as StdMutex, Weak};

#[derive(Clone)]
pub(crate) enum LiveMode {
    Session(Arc<StdMutex<Option<PermissionMode>>>),
    Subagent {
        caller: InstanceId,
        ceiling: PermissionMode,
    },
}

/// A session's permissions as they are when a call starts, not when its batch was decided.
///
/// The runtime builds one for each batch it runs. A call that waited behind another is refused
/// if a rule, the permission mode or its tool's registration has changed so that it may no
/// longer run without asking.
#[derive(Clone)]
pub struct LivePermissions {
    pub(crate) runtime: Weak<RuntimeInner>,
    pub(crate) template_id: String,
    pub(crate) base: Arc<TemplateSpec>,
    pub(crate) pinned: PinnedTools,
    pub(crate) policies: Arc<ToolPolicies>,
    pub(crate) generation: u64,
    pub(crate) scope: InstanceId,
    pub(crate) mode: LiveMode,
    pub(crate) judge_available: bool,
    pub(crate) review_calls: bool,
}

impl LivePermissions {
    pub(crate) async fn check(
        &self,
        call: ExecutableToolCall,
    ) -> Result<ExecutableToolCall, String> {
        let Some(rt) = self.runtime.upgrade() else {
            return Ok(call);
        };
        let policies = if rt.registry_generation.load(Ordering::SeqCst) == self.generation {
            self.policies.clone()
        } else {
            Arc::new(rt.tool_policies_for(&self.base, &self.pinned).await)
        };
        let template_mode = rt.template_permissions(&self.template_id).mode;
        let inputs = rt.permission_scope(&self.scope, &policies);
        let (mode, session_grants) = match &self.mode {
            LiveMode::Session(own) => {
                let own = *own.lock().unwrap_or_else(|e| e.into_inner());
                (
                    rt.permitted_mode(own.unwrap_or(template_mode)),
                    inputs.session_grants,
                )
            }
            LiveMode::Subagent { caller, ceiling } => {
                let mode = match rt.live_caller_mode(caller).await {
                    Some(caller) => ceiling.stricter(template_mode).stricter(caller),
                    None => *ceiling,
                };
                (mode, Default::default())
            }
        };
        let settings = permission_settings(
            mode,
            &policies,
            self.judge_available,
            self.review_calls,
            inputs.rules,
            session_grants,
            inputs.secrets,
        );
        let (mut run, refused) =
            recheck_permissions(&settings, tighten_calls(vec![call], &policies));
        match refused.into_iter().next() {
            Some((_, message)) => Err(message),
            None => Ok(run.remove(0)),
        }
    }
}
