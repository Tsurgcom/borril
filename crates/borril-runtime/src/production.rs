use crate::profile::{LimitName, Profile};
use crate::runtime::{BorrilRuntime, RuntimeError, RuntimeInner};
use borril_kernel::{ModelRef, PermissionMode, TemplateSpec};

fn refused(message: String) -> RuntimeError {
    RuntimeError::Validation(format!("production profile: {message}"))
}

impl RuntimeInner {
    pub(crate) fn permitted_mode(&self, mode: PermissionMode) -> PermissionMode {
        let config = self.config_snapshot();
        if mode == PermissionMode::AllowAll
            && config.limits.profile() == Profile::Production
            && !config.allow_all_confirmed
        {
            return PermissionMode::Ask;
        }
        mode
    }
}

impl BorrilRuntime {
    pub(crate) fn in_production(&self) -> bool {
        self.limits().profile() == Profile::Production
    }

    async fn check_production_model(
        &self,
        agent: &str,
        role: &str,
        model: &ModelRef,
        spend_capped: bool,
    ) -> Result<(), RuntimeError> {
        let name = format!("{}/{}", model.provider, model.model);
        let catalog = self.catalog();
        if !self
            .inner()
            .providers
            .read()
            .await
            .contains_key(&model.provider)
        {
            let remedy = self.inner().provider_remedy(&model.provider).or_else(|| {
                catalog
                    .provider(&model.provider)
                    .map(|info| info.api_key_env)
                    .filter(|env| !env.is_empty())
                    .map(|env| format!("set {}", env.join(" or ")))
            });
            return Err(refused(match remedy {
                Some(remedy) => format!(
                    "agent '{agent}' uses provider '{}' for its {role}, which has no credentials: {remedy}",
                    model.provider,
                ),
                None => format!(
                    "agent '{agent}' uses provider '{}' for its {role}, which is not registered",
                    model.provider
                ),
            }));
        }
        if !catalog
            .resolve_model(Some(&model.provider), &model.model)
            .known
        {
            return Err(refused(format!(
                "agent '{agent}' uses model '{name}' for its {role}, which the model catalog does not know; add it to the catalog"
            )));
        }
        if spend_capped
            && self
                .inner()
                .pricing
                .lookup(&model.provider, &model.model)
                .is_none()
        {
            return Err(refused(format!(
                "agent '{agent}' has a spend cap, but its {role} '{name}' has no price, so the cap could never fire; add pricing for it to the catalog, register it in code (RuntimeBuilder::pricing, BorrilRuntime::register_pricing or the Python SDK's pricing) before the agent, or set the spend limits to unlimited"
            )));
        }
        Ok(())
    }

    pub(crate) async fn check_production_template(
        &self,
        template: &TemplateSpec,
    ) -> Result<(), RuntimeError> {
        if !self.in_production() {
            return Ok(());
        }
        let limits = self.limits();
        let spend_capped = template
            .budget_policy
            .max_turn_spend_microdollars
            .value()
            .is_some()
            || limits.get(LimitName::DailySpend).value().is_some();
        let agent = template.id.as_str();
        self.check_production_model(
            agent,
            "main model",
            &template.model_policy.primary,
            spend_capped,
        )
        .await?;
        if let Some(fallback) = &template.model_policy.fallback {
            self.check_production_model(agent, "fallback model", fallback, spend_capped)
                .await?;
        }
        if let Some(utility) = &template.model_policy.utility {
            self.check_production_model(agent, "utility model", utility, spend_capped)
                .await?;
        }
        let policy = &template.model_policy;
        for model in &policy.switchable {
            if crate::models::same_model(model, &policy.primary)
                || policy
                    .fallback
                    .as_ref()
                    .is_some_and(|fallback| crate::models::same_model(model, fallback))
            {
                continue;
            }
            self.check_production_model(agent, "switchable model", model, false)
                .await?;
            if self
                .inner()
                .pricing
                .lookup(&model.provider, &model.model)
                .is_none()
            {
                return Err(refused(format!(
                    "agent '{agent}' can be switched to '{}/{}', which has no price, so neither spend limits nor the cost of a switch can be counted; add pricing for it to the catalog, register it in code (RuntimeBuilder::pricing, BorrilRuntime::register_pricing or the Python SDK's pricing) before the agent, or remove it from the switchable models",
                    model.provider, model.model
                )));
            }
        }
        if let Some(judge) = self.template_permissions(agent).judge {
            self.check_production_judge(agent, &judge, spend_capped)
                .await?;
        }
        Ok(())
    }

    pub(crate) async fn check_production_judge(
        &self,
        agent: &str,
        judge: &ModelRef,
        spend_capped: bool,
    ) -> Result<(), RuntimeError> {
        self.check_production_model(agent, "permission judge", judge, spend_capped)
            .await
    }

    /// Checks a template's permission settings against the active profile without applying
    /// them, so a host can validate them before it registers the template.
    ///
    /// # Errors
    ///
    /// Under the production profile, returns [`RuntimeError::Validation`] for an unconfirmed
    /// [`PermissionMode::AllowAll`] or a judge model that cannot be resolved.
    pub async fn check_template_permissions(
        &self,
        template_id: &str,
        mode: Option<PermissionMode>,
        judge: Option<&ModelRef>,
    ) -> Result<(), RuntimeError> {
        if let Some(mode) = mode {
            self.check_production_mode(mode)?;
        }
        if let Some(model) = judge
            && self.in_production()
        {
            let limits = self.limits();
            let spend_capped = [LimitName::TurnSpend, LimitName::DailySpend]
                .into_iter()
                .any(|name| limits.get(name).value().is_some());
            self.check_production_judge(template_id, model, spend_capped)
                .await?;
        }
        Ok(())
    }

    pub(crate) fn check_production_mode(&self, mode: PermissionMode) -> Result<(), RuntimeError> {
        if mode == PermissionMode::AllowAll && self.in_production() && !self.allow_all_confirmed() {
            return Err(refused(
                "the allow_all permission mode runs every tool call without asking or judging; confirm it with --confirm-allow-all, confirm_allow_all = true in [daemon], or RuntimeBuilder::confirm_allow_all"
                    .into(),
            ));
        }
        Ok(())
    }
}
