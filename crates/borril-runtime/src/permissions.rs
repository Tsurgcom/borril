use crate::actor::ActorCommand;
use crate::runtime::{BorrilRuntime, RuntimeError};
use borril_kernel::{InstanceId, ModelRef, PermissionMode};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::oneshot;

/// The permission settings a host gives a template: its sessions' default mode and the model
/// that judges calls in [`PermissionMode::Auto`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TemplatePermissions {
    /// The mode a session of the template runs in unless the host set one for that session.
    pub mode: PermissionMode,
    /// The model that judges calls, or `None` to use the template's utility model.
    pub judge: Option<ModelRef>,
}

impl BorrilRuntime {
    /// Sets the permission mode a template's sessions run in unless a session has its own.
    ///
    /// Loaded sessions pick the new default up at their next model step. Only the host can set
    /// a mode: nothing a model, tool, wake or bus message sends can change it.
    ///
    /// # Examples
    ///
    /// ```
    /// # use borril_runtime::BorrilRuntime;
    /// # use borril_kernel::PermissionMode;
    /// # fn demo(rt: &BorrilRuntime) {
    /// rt.set_template_permission_mode("assistant", PermissionMode::Ask).unwrap();
    /// assert_eq!(rt.template_permission_mode("assistant"), PermissionMode::Ask);
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Validation`] for [`PermissionMode::AllowAll`] under the
    /// production profile unless the host confirmed it with
    /// [`set_allow_all_confirmed`](Self::set_allow_all_confirmed).
    pub fn set_template_permission_mode(
        &self,
        template_id: &str,
        mode: PermissionMode,
    ) -> Result<(), RuntimeError> {
        self.check_production_mode(mode)?;
        self.update_template_permissions(template_id, |p| p.mode = mode);
        Ok(())
    }

    /// Returns the permission mode a template's sessions default to, [`PermissionMode::Auto`]
    /// unless the host set another.
    pub fn template_permission_mode(&self, template_id: &str) -> PermissionMode {
        self.inner().template_permissions(template_id).mode
    }

    /// Returns the permission settings the host gave a template.
    pub fn template_permissions(&self, template_id: &str) -> TemplatePermissions {
        self.inner().template_permissions(template_id)
    }

    /// Sets the model that judges a template's calls in [`PermissionMode::Auto`], or `None` to
    /// use the template's utility model.
    ///
    /// Without a judge model and without a utility model, auto mode asks a person instead.
    ///
    /// # Errors
    ///
    /// Under the production profile, returns [`RuntimeError::Validation`] when the judge model
    /// cannot be resolved: its provider has no credentials, the catalog does not know it, or
    /// it has no price while a spend cap is set.
    pub async fn set_template_judge_model(
        &self,
        template_id: &str,
        judge: Option<ModelRef>,
    ) -> Result<(), RuntimeError> {
        self.check_template_permissions(template_id, None, judge.as_ref())
            .await?;
        self.update_template_permissions(template_id, |p| p.judge = judge);
        Ok(())
    }

    fn update_template_permissions(
        &self,
        template_id: &str,
        f: impl FnOnce(&mut TemplatePermissions),
    ) {
        let mut map = self
            .inner()
            .template_permissions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        f(map.entry(template_id.to_string()).or_default());
    }

    /// Sets the permission mode one session runs in, or `None` to follow its template.
    ///
    /// The session does not need to exist yet. Undo, redo and edit never change it.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::UnknownTemplate`] if the session's template is not registered,
    /// [`RuntimeError::Deleting`] while the session is being deleted, and
    /// [`RuntimeError::Store`] if the store rejects the write.
    pub async fn set_permission_mode(
        &self,
        instance_id: &InstanceId,
        mode: Option<PermissionMode>,
    ) -> Result<(), RuntimeError> {
        if let Some(mode) = mode {
            self.check_production_mode(mode)?;
        }
        if self
            .default_port_for_template(&instance_id.template_id)
            .await
            .is_none()
        {
            return Err(RuntimeError::UnknownTemplate(
                instance_id.template_id.clone(),
            ));
        }
        self.inner()
            .store_instance_permission_mode(instance_id, mode)
            .await
    }

    /// Returns the permission mode the session's next call is decided in: its own mode if the
    /// host set one, else its template's.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Store`] if the store cannot be read.
    pub async fn permission_mode(
        &self,
        instance_id: &InstanceId,
    ) -> Result<PermissionMode, RuntimeError> {
        let own = self
            .store()
            .inspect_instance(instance_id)
            .await?
            .and_then(|inspection| inspection.permission_mode);
        Ok(own.unwrap_or_else(|| self.template_permission_mode(&instance_id.template_id)))
    }

    /// Clears the session's taint: the untrusted input it has read so far stops counting, so
    /// mutating calls stop asking or being judged because of it.
    ///
    /// Only the host can clear taint. Untrusted input read afterwards taints the session again,
    /// and undo never lowers taint.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::UnknownTemplate`] if the session's template is not registered,
    /// and [`RuntimeError::Store`] if the store rejects the write.
    pub async fn clear_taint(&self, instance_id: &InstanceId) -> Result<(), RuntimeError> {
        let (tx, rx) = oneshot::channel();
        let reply = Arc::new(StdMutex::new(Some(tx)));
        self.inner()
            .send_command_with_retry(instance_id, move |guard| ActorCommand::ClearTaint {
                reply: reply.clone(),
                _residency_guard: guard,
            })
            .await?;
        match rx.await {
            Ok(result) => Ok(result?),
            Err(_) => Err(RuntimeError::Validation(format!(
                "instance '{}' was unloaded before its taint was cleared",
                instance_id.canonical()
            ))),
        }
    }
}
