use crate::policy::ToolPolicies;
use crate::runtime::{BorrilRuntime, RuntimeError, RuntimeInner};
use borril_kernel::{
    InstanceId, ModelRef, PendingInteraction, PermissionMode, PermissionRule, PermissionSettings,
    RuleScope, RuleSubject, RuleVerdict, SavedDocument, ScopedRule,
};
use std::collections::{BTreeMap, BTreeSet};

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
        drop(map);
        self.inner().bump_registry_generation();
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
    /// host set one, else its template's. Under the production profile without
    /// [`set_allow_all_confirmed`](Self::set_allow_all_confirmed), a stored
    /// [`PermissionMode::AllowAll`] is reported and enforced as [`PermissionMode::Ask`].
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
        let mode = own.unwrap_or_else(|| self.template_permission_mode(&instance_id.template_id));
        Ok(self.inner().permitted_mode(mode))
    }
}

#[derive(Default)]
pub(crate) struct ScopedPermissionInputs {
    pub(crate) rules: Vec<ScopedRule>,
    pub(crate) session_grants: BTreeSet<String>,
    pub(crate) saves: BTreeMap<String, SavedDocument>,
    pub(crate) secrets: BTreeMap<String, String>,
}

pub(crate) fn permission_settings(
    mode: PermissionMode,
    policies: &ToolPolicies,
    judge_available: bool,
    review_calls: bool,
    inputs: ScopedPermissionInputs,
) -> PermissionSettings {
    let ScopedPermissionInputs {
        rules,
        session_grants,
        saves,
        secrets,
    } = inputs;
    PermissionSettings {
        mode,
        tools: policies
            .permissions
            .iter()
            .map(|(name, permission)| (name.clone(), *permission))
            .collect(),
        session_grants,
        judge_available,
        review_calls,
        rules,
        subjects: policies
            .subjects
            .iter()
            .map(|(name, subject)| (name.clone(), subject.clone()))
            .collect(),
        home: home_dir(),
        plan_safe: policies.plan_safe.iter().cloned().collect(),
        egress: policies.egress.iter().cloned().collect(),
        recovery: policies
            .recovery
            .iter()
            .map(|(name, recovery)| (name.clone(), *recovery))
            .collect(),
        saves,
        secrets,
    }
}

impl RuntimeInner {
    pub(crate) fn record_secrets(&self, session: &InstanceId, source: &str, values: Vec<String>) {
        self.hygiene.learned.add(values.iter().cloned());
        let mut flow = self.secret_flow.lock().unwrap_or_else(|e| e.into_inner());
        let known = flow.entry(session.canonical()).or_default();
        let before = known.len();
        for value in values {
            known.entry(value).or_insert_with(|| source.to_string());
        }
        let grew = known.len() != before;
        drop(flow);
        if grew {
            self.bump_registry_generation();
        }
    }

    pub(crate) async fn reseed_secrets(&self, history: &InstanceId, into: &InstanceId) {
        const PAGE: usize = 500;
        let sources = match self.templates.read().await.get(&history.template_id) {
            Some(entry) if !entry.secret_sources.is_empty() => entry.secret_sources.clone(),
            _ => return,
        };
        let mut calls: Vec<(String, String, serde_json::Value)> = Vec::new();
        let mut succeeded: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut after = 0;
        loop {
            let page = match self.store.list_frame_entries(history, after, PAGE).await {
                Ok(page) => page,
                Err(error) => {
                    tracing::warn!(%error, instance = %history.canonical(), "secret values not reloaded");
                    return;
                }
            };
            for entry in &page {
                match &entry.kind {
                    borril_kernel::FrameEntryKind::AssistantToolCalls { calls: made, .. } => {
                        calls.extend(
                            made.iter()
                                .map(|c| (c.call_id.clone(), c.tool_name.clone(), c.args.clone())),
                        );
                    }
                    borril_kernel::FrameEntryKind::ToolResult(result) if !result.is_error => {
                        succeeded.insert(result.call_id.clone());
                    }
                    _ => {}
                }
            }
            match page.last() {
                Some(last) if page.len() == PAGE => after = last.seq,
                _ => break,
            }
        }
        let calls: Vec<(String, serde_json::Value)> = calls
            .into_iter()
            .filter(|(id, ..)| succeeded.contains(id))
            .map(|(_, name, args)| (name, args))
            .collect();
        if calls.is_empty() {
            return;
        }
        let found = tokio::task::spawn_blocking(move || {
            sources
                .iter()
                .flat_map(|source| source(&calls))
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();
        for (source, value) in found {
            self.record_secrets(into, &source, vec![value]);
        }
    }

    pub(crate) fn secrets_of(&self, session: &InstanceId) -> BTreeMap<String, String> {
        let mut known = self
            .host_secrets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(flow) = self
            .secret_flow
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&session.canonical())
        {
            known.extend(flow.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
        known
    }

    pub(crate) fn permission_scope(
        &self,
        scope: &InstanceId,
        policies: &ToolPolicies,
    ) -> ScopedPermissionInputs {
        ScopedPermissionInputs {
            rules: self.rules_now(scope),
            session_grants: policies
                .granted(&self.session_grants_for(scope))
                .into_iter()
                .collect(),
            saves: self.saved_replies(&policies.template.id),
            secrets: self.secrets_of(scope),
        }
    }

    fn saved_replies(&self, template_id: &str) -> BTreeMap<String, SavedDocument> {
        let write_tool = self
            .notebook_write_tools
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(template_id)
            .copied()
            .unwrap_or(crate::notebook::NOTEBOOK_WRITE_TOOL);
        crate::subagent::saved_replies(write_tool)
    }

    pub(crate) async fn effective_rules(&self, session: &InstanceId) -> Vec<ScopedRule> {
        self.rules_now(session)
    }

    pub(crate) fn rules_now(&self, session: &InstanceId) -> Vec<ScopedRule> {
        let mut out: Vec<ScopedRule> = self
            .conversation_rules
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&session.canonical())
            .into_iter()
            .flatten()
            .map(|rule| ScopedRule {
                scope: RuleScope::Conversation,
                rule: rule.clone(),
            })
            .collect();
        out.extend(
            self.config_rules
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .map(|rule| ScopedRule {
                    scope: RuleScope::Developer,
                    rule: rule.clone(),
                }),
        );
        out
    }

    pub(crate) async fn interaction_template(
        &self,
        instance_id: &InstanceId,
        interaction_id: &str,
    ) -> String {
        if !interaction_id.is_empty() {
            let key = (instance_id.canonical(), interaction_id.to_string());
            if let Some(template_id) = self
                .proxied_interactions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&key)
                .map(|entry| entry.template_id.clone())
            {
                return template_id;
            }
            let own_match = self
                .store
                .inspect_instance(instance_id)
                .await
                .ok()
                .flatten()
                .and_then(|info| info.suspended_interaction)
                .is_some_and(|pending| pending.interaction_id == interaction_id);
            if own_match {
                return instance_id.template_id.clone();
            }
            if let Ok(tree) = self.store.subagent_tree(instance_id).await {
                for sub_id in tree {
                    if sub_id == *instance_id {
                        continue;
                    }
                    if let Ok(Some(record)) = self.store.subagent(&sub_id.key).await
                        && record.status == crate::store::SubagentStatus::Waiting
                        && matches!(
                            &record.outcome,
                            Some(borril_kernel::TurnOutcome::Suspended { interaction, .. })
                                if interaction.interaction_id == interaction_id
                        )
                    {
                        return record.template_id;
                    }
                }
            }
        }
        instance_id.template_id.clone()
    }

    pub(crate) async fn save_verdict(
        &self,
        session: &InstanceId,
        template_id: &str,
        tool_name: &str,
        args: &serde_json::Value,
    ) -> Option<(String, RuleVerdict)> {
        let saved = self.saved_replies(template_id).remove(tool_name)?;
        let subject = self
            .rule_subject_for(template_id, &saved.write_tool)
            .await
            .flatten();
        saved.rule_verdict(
            &self.rules_now(session),
            args,
            subject.as_ref(),
            home_dir().as_deref(),
        )
    }

    pub(crate) async fn rule_subject_for(
        &self,
        template_id: &str,
        tool_name: &str,
    ) -> Option<Option<RuleSubject>> {
        let entry = self.templates.read().await.get(template_id).cloned()?;
        if let Some(meta) = entry.plugin_tool_meta.get(tool_name) {
            let subject = match &meta.rule_subject {
                Some(subject) => Some(subject.clone()),
                None => self
                    .tools
                    .read()
                    .await
                    .meta
                    .get(tool_name)
                    .and_then(|m| m.rule_subject.clone()),
            };
            return Some(subject);
        }
        entry.spec.tool(tool_name)?;
        let subject = self
            .tools
            .read()
            .await
            .meta
            .get(tool_name)
            .and_then(|m| m.rule_subject.clone());
        Some(subject)
    }
}

pub(crate) fn home_dir() -> Option<String> {
    crate::paths::home_dir(|name| std::env::var(name).ok())
        .and_then(|path| path.into_os_string().into_string().ok())
}

impl BorrilRuntime {
    /// Adds a permission rule to a conversation or to the developer's rules, and returns
    /// whether it was new.
    ///
    /// A [`RuleScope::Conversation`] rule applies to `instance_id`'s conversation until the
    /// runtime stops or the conversation is deleted. A [`RuleScope::Developer`] rule applies
    /// to every conversation in the runtime, after the config file's rules. Rules live in
    /// memory and are never written to the store. They apply from the next call the model
    /// makes. Only the host can add rules: nothing a model, tool, steer, wake or bus message
    /// sends can.
    ///
    /// # Examples
    ///
    /// ```
    /// # use borril_runtime::BorrilRuntime;
    /// # use borril_kernel::{InstanceId, RuleScope};
    /// # async fn demo(rt: &BorrilRuntime) -> Result<(), Box<dyn std::error::Error>> {
    /// let id = InstanceId::new("coder", "alice");
    /// rt.add_permission_rule(&id, RuleScope::Developer, "read(~/.ssh/**)=deny".parse()?)
    ///     .await?;
    /// rt.add_permission_rule(&id, RuleScope::Conversation, "bash(cargo test*)".parse()?)
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Never fails today; the `Result` leaves room for scopes that are checked.
    pub async fn add_permission_rule(
        &self,
        instance_id: &InstanceId,
        scope: RuleScope,
        rule: PermissionRule,
    ) -> Result<bool, RuntimeError> {
        let added = {
            let mut conversations;
            let mut developer;
            let rules = match scope {
                RuleScope::Conversation => {
                    conversations = self
                        .inner()
                        .conversation_rules
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    conversations.entry(instance_id.canonical()).or_default()
                }
                RuleScope::Developer => {
                    developer = self
                        .inner()
                        .config_rules
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    &mut *developer
                }
            };
            if rules.contains(&rule) {
                false
            } else {
                rules.push(rule);
                true
            }
        };
        self.inner().bump_registry_generation();
        Ok(added)
    }

    /// Removes a permission rule from a conversation or from the developer's rules, and
    /// returns whether it was there.
    ///
    /// # Errors
    ///
    /// Never fails today; the `Result` leaves room for scopes that are checked.
    pub async fn remove_permission_rule(
        &self,
        instance_id: &InstanceId,
        scope: RuleScope,
        rule: &PermissionRule,
    ) -> Result<bool, RuntimeError> {
        let removed = {
            let mut conversations;
            let mut developer;
            let rules = match scope {
                RuleScope::Conversation => {
                    conversations = self
                        .inner()
                        .conversation_rules
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    conversations.entry(instance_id.canonical()).or_default()
                }
                RuleScope::Developer => {
                    developer = self
                        .inner()
                        .config_rules
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    &mut *developer
                }
            };
            let before = rules.len();
            rules.retain(|r| r != rule);
            before != rules.len()
        };
        self.inner().bump_registry_generation();
        Ok(removed)
    }

    /// Replaces the developer's rules, which apply to every conversation after its own. The
    /// builder starts them from the active profile's `[permissions]` table in the config file.
    pub fn set_developer_permission_rules(&self, rules: Vec<PermissionRule>) {
        *self
            .inner()
            .config_rules
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = rules;
        self.inner().bump_registry_generation();
    }

    /// Returns the rules in effect for a conversation, in the order they are tried: the
    /// conversation's own, then the developer's, each oldest first. A deny rule wins wherever
    /// it is; otherwise the first rule that matches a call decides it.
    ///
    /// # Errors
    ///
    /// Never fails today; the `Result` leaves room for rules that must be loaded.
    pub async fn permission_rules(
        &self,
        instance_id: &InstanceId,
    ) -> Result<Vec<ScopedRule>, RuntimeError> {
        Ok(self.inner().effective_rules(instance_id).await)
    }

    /// Suggests the rule an "always allow" answer to an approval would add: the command's
    /// first two words for a shell tool, such as `bash(git status*)`, the exact path or value
    /// for other tools that declare a rule subject, or the bare tool name.
    ///
    /// Returns `None` when the interaction is not a tool approval, when the tool is not known
    /// to the template that made the call, for a shell command with several parts or one the
    /// rule parser can't vouch for, which no prefix rule describes safely, or for a call that
    /// saves its result to a notebook document a rule asks about, since a rule on the call
    /// would not stop that question.
    pub async fn suggested_rule(
        &self,
        instance_id: &InstanceId,
        interaction: &PendingInteraction,
    ) -> Option<PermissionRule> {
        let tool_name = interaction.payload.get("tool_name")?.as_str()?;
        let args = interaction
            .payload
            .get("args")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let template_id = self
            .inner()
            .interaction_template(instance_id, &interaction.interaction_id)
            .await;
        let subject = self
            .inner()
            .rule_subject_for(&template_id, tool_name)
            .await?;
        if matches!(
            self.inner()
                .save_verdict(instance_id, &template_id, tool_name, &args)
                .await,
            Some((_, RuleVerdict::Ask))
        ) {
            return None;
        }
        borril_kernel::suggest_rule(tool_name, &args, subject.as_ref(), home_dir().as_deref())
    }
}
