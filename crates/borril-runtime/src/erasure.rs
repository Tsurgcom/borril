use crate::actor::ActorControlCommand;
use crate::runtime::{BorrilRuntime, RuntimeError, RuntimeInner};
use crate::store::{
    AgentDeletion, EnqueueResult, InstanceDeletion, InstanceExport, StoreError, StoredInstanceId,
};
use crate::time::now_epoch_ms;
use borril_kernel::{CancelReason, Envelope, InstanceId};
use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;
use std::time::Duration;

const STOP_TIMEOUT: Duration = Duration::from_secs(30);
const STOP_ATTEMPTS: usize = 3;
const LEASE_GRACE: Duration = Duration::from_secs(1);
const LEASE_POLL: Duration = Duration::from_millis(100);
const AGENT_ROUNDS: usize = 8;

fn owner_of(instance_id: &str, known: &BTreeSet<String>) -> Option<String> {
    let mut owners = known.iter().filter(|template| {
        instance_id.len() > template.len() + 1
            && instance_id.starts_with(template.as_str())
            && instance_id.as_bytes()[template.len()] == b':'
    });
    match (owners.next(), owners.next()) {
        (Some(owner), None) => Some(owner.clone()),
        (None, None) if instance_id.matches(':').count() == 1 => instance_id
            .split_once(':')
            .map(|(template, _)| template.to_string()),
        _ => None,
    }
}

pub(crate) struct DeletingGuard<'a> {
    inner: &'a RuntimeInner,
    key: String,
}

impl Drop for DeletingGuard<'_> {
    fn drop(&mut self) {
        let mut deleting = self
            .inner
            .deleting
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(count) = deleting.get_mut(&self.key) {
            *count -= 1;
            if *count == 0 {
                deleting.remove(&self.key);
            }
        }
    }
}

pub(crate) struct AgentDeletingGuard<'a> {
    inner: &'a RuntimeInner,
    agent: String,
}

impl Drop for AgentDeletingGuard<'_> {
    fn drop(&mut self) {
        let mut deleting = self
            .inner
            .deleting_agents
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(count) = deleting.get_mut(&self.agent) {
            *count -= 1;
            if *count == 0 {
                deleting.remove(&self.agent);
            }
        }
    }
}

impl RuntimeInner {
    pub(crate) fn is_deleting(&self, instance_id: &InstanceId) -> bool {
        self.deleting_canonical(&instance_id.canonical())
            || self
                .deleting_agents
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(&instance_id.template_id)
    }

    fn begin_deleting_agent(&self, agent: &str) -> AgentDeletingGuard<'_> {
        *self
            .deleting_agents
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(agent.to_string())
            .or_default() += 1;
        AgentDeletingGuard {
            inner: self,
            agent: agent.to_string(),
        }
    }

    pub(crate) fn deleting_canonical(&self, canonical: &str) -> bool {
        self.deleting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(canonical)
    }

    pub(crate) fn reject_if_deleting(&self, instance_id: &InstanceId) -> Result<(), RuntimeError> {
        if self.is_deleting(instance_id) {
            return Err(RuntimeError::Deleting(instance_id.canonical()));
        }
        Ok(())
    }

    fn begin_deleting(&self, instance_id: &InstanceId) -> DeletingGuard<'_> {
        let key = instance_id.canonical();
        *self
            .deleting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(key.clone())
            .or_default() += 1;
        DeletingGuard { inner: self, key }
    }

    pub(crate) async fn admitted<T, F, Fut>(
        &self,
        instance_id: &InstanceId,
        write: F,
    ) -> Result<T, RuntimeError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<T, RuntimeError>>,
    {
        let _lock = self.acquire_instance_lock(instance_id).await;
        self.reject_if_deleting(instance_id)?;
        write().await
    }

    pub(crate) async fn enqueue_admitted(
        &self,
        instance_id: &InstanceId,
        envelope: &Envelope,
        idempotency_key: Option<&str>,
    ) -> Result<EnqueueResult, RuntimeError> {
        let retry = match idempotency_key {
            Some(key) => self.store.has_idempotency_key(instance_id, key).await?,
            None => false,
        };
        if !retry {
            self.check_daily_spend(instance_id, crate::time::now_epoch_ms())
                .await?;
        }
        let envelope = &self.hygiene.mask_envelope(envelope.clone());
        self.admitted(instance_id, || async {
            Ok(self
                .store
                .enqueue_mailbox(instance_id, envelope, idempotency_key)
                .await?)
        })
        .await
    }

    async fn stop_resident(&self, instance_id: &InstanceId) -> Result<(), RuntimeError> {
        let resident = {
            let map = self.residents.read().await;
            map.get(&instance_id.canonical())
                .map(|entry| (entry.ctrl_tx.clone(), entry.stopped.clone()))
        };
        let Some((ctrl_tx, stopped)) = resident else {
            return Ok(());
        };
        let _ = ctrl_tx.send(ActorControlCommand::Cancel {
            reason: CancelReason::DaemonHandoff,
        });
        tokio::time::timeout(STOP_TIMEOUT, stopped.cancelled())
            .await
            .map_err(|_| {
                RuntimeError::Validation(format!(
                    "instance '{}' did not stop within {}s; nothing was deleted",
                    instance_id.canonical(),
                    STOP_TIMEOUT.as_secs()
                ))
            })
    }

    async fn stop_subagents(
        &self,
        instance_id: &InstanceId,
        tree: &[InstanceId],
    ) -> Result<(), RuntimeError> {
        let mut doomed: HashSet<String> = tree.iter().map(InstanceId::canonical).collect();
        doomed.insert(instance_id.canonical());
        let deadline = tokio::time::Instant::now() + STOP_TIMEOUT;
        loop {
            let live: Vec<_> = self
                .active_subagents
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .filter(|(key, entry)| {
                    doomed.contains(key.as_str())
                        || doomed.contains(&entry.parent_canonical)
                        || doomed.contains(&entry.root_canonical)
                })
                .map(|(_, entry)| entry.cancel.clone())
                .collect();
            if live.is_empty() {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(RuntimeError::Validation(format!(
                    "subagents of instance '{}' did not stop within {}s; nothing was deleted",
                    instance_id.canonical(),
                    STOP_TIMEOUT.as_secs()
                )));
            }
            for cancel in live {
                cancel.cancel();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn run_plugin_cleanup(&self, instances: &[InstanceId]) -> Result<(), RuntimeError> {
        let mut plugins: Vec<_> = self.plugins.read().await.values().cloned().collect();
        plugins.sort_by(|a, b| a.info.name.cmp(&b.info.name));
        for loaded in plugins {
            for instance_id in instances {
                let plugin = loaded.plugin.clone();
                let instance = instance_id.clone();
                let outcome = tokio::task::spawn_blocking(move || {
                    plugin
                        .on_instance_deleted(&instance)
                        .map_err(|e| e.to_string())
                })
                .await
                .unwrap_or_else(|e| Err(e.to_string()));
                if let Err(message) = outcome {
                    tracing::warn!(
                        plugin = %loaded.info.name,
                        instance_id = %instance_id.canonical(),
                        %message,
                        "plugin could not remove a deleted instance's data"
                    );
                    return Err(RuntimeError::PluginCleanup {
                        plugin: loaded.info.name.clone(),
                        instance_id: instance_id.canonical(),
                        message,
                    });
                }
            }
        }
        Ok(())
    }

    async fn mark_for_deletion(
        &self,
        instance_id: &InstanceId,
        wait_for_lease: bool,
    ) -> Result<Vec<InstanceId>, RuntimeError> {
        let config = self.config_snapshot();
        let lease_ms = config.lease_ms;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(lease_ms) + LEASE_GRACE;
        loop {
            match self
                .store
                .begin_deletion(
                    instance_id,
                    &self.boot_id,
                    lease_ms,
                    now_epoch_ms(),
                    config.exclusive_store,
                )
                .await
            {
                Ok(tree) => return Ok(tree),
                Err(StoreError::AlreadyLeased { .. })
                    if wait_for_lease && tokio::time::Instant::now() < deadline =>
                {
                    tokio::time::sleep(LEASE_POLL).await;
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    pub(crate) async fn delete_instance(
        self: &Arc<Self>,
        instance_id: &InstanceId,
        wait_for_lease: bool,
    ) -> Result<InstanceDeletion, RuntimeError> {
        if self.is_shutting_down() {
            return Err(RuntimeError::Draining);
        }
        let _deleting = self.begin_deleting(instance_id);
        let running = self.store.subagent_tree(instance_id).await?;
        let _deleting_running: Vec<_> = running.iter().map(|id| self.begin_deleting(id)).collect();
        self.stop_resident(instance_id).await?;
        self.stop_subagents(instance_id, &running).await?;
        for child in &running {
            self.stop_resident(child).await?;
        }
        let tree = self.mark_for_deletion(instance_id, wait_for_lease).await?;
        let _deleting_tree: Vec<_> = tree.iter().map(|id| self.begin_deleting(id)).collect();
        for child in tree.iter().filter(|id| !running.contains(id)) {
            self.stop_resident(child).await?;
        }
        let mut doomed = vec![instance_id.clone()];
        doomed.extend(tree);
        let mut attempts = 0;
        let deletion = loop {
            attempts += 1;
            self.stop_resident(instance_id).await?;
            let lock = self.acquire_instance_lock(instance_id).await;
            let resident = self
                .residents
                .read()
                .await
                .contains_key(&instance_id.canonical());
            if resident {
                drop(lock);
                if attempts >= STOP_ATTEMPTS {
                    return Err(RuntimeError::Validation(format!(
                        "instance '{}' kept restarting; it stays marked for deletion, which is retried",
                        instance_id.canonical()
                    )));
                }
                continue;
            }
            self.run_plugin_cleanup(&doomed).await?;
            let deletion = self
                .store
                .delete_instance(instance_id, &self.boot_id, now_epoch_ms())
                .await?;
            for id in &doomed {
                self.forget_instance_state(id).await;
            }
            drop(lock);
            break deletion;
        };
        self.prune_instance_lock(instance_id).await;
        Ok(deletion)
    }

    async fn all_known_templates(&self) -> Result<BTreeSet<String>, RuntimeError> {
        let mut known: BTreeSet<String> = self.store.known_templates().await?.into_iter().collect();
        known.extend(self.templates.read().await.keys().cloned());
        Ok(known)
    }

    async fn owned_by(
        &self,
        instance_id: &InstanceId,
        known: &BTreeSet<String>,
    ) -> Result<bool, RuntimeError> {
        let canonical = instance_id.canonical();
        if canonical.matches(':').count() == 1 {
            return Ok(true);
        }
        let row = self
            .store
            .instances_with_template(&instance_id.template_id)
            .await?
            .into_iter()
            .find(|stored| stored.instance_id == canonical)
            .and_then(|stored| stored.template_id);
        if let Some(template) = row {
            return Ok(template == instance_id.template_id);
        }
        Ok(owner_of(&canonical, known).as_deref() == Some(instance_id.template_id.as_str()))
    }

    fn resolve_template_instances(
        agent: &str,
        stored: Vec<StoredInstanceId>,
        known: &BTreeSet<String>,
    ) -> (Vec<InstanceId>, Vec<String>) {
        let mut owned = Vec::new();
        let mut ambiguous = Vec::new();
        for candidate in stored {
            let key = &candidate.instance_id[agent.len() + 1..];
            let owner = match candidate.template_id {
                Some(template) => Some(template),
                None => owner_of(&candidate.instance_id, known),
            };
            match owner {
                Some(owner) if owner == agent => owned.push(InstanceId::new(agent, key)),
                Some(_) => {}
                None => ambiguous.push(candidate.instance_id),
            }
        }
        (owned, ambiguous)
    }

    async fn templates_registered(&self, instances: &[InstanceId]) -> bool {
        let templates = self.templates.read().await;
        instances
            .iter()
            .all(|id| templates.contains_key(&id.template_id))
    }

    pub(crate) async fn finish_pending_deletions(self: &Arc<Self>) -> Result<(), RuntimeError> {
        let exclusive = self.config_snapshot().exclusive_store;
        let pending = self
            .store
            .pending_deletions(&self.boot_id, now_epoch_ms(), exclusive)
            .await?;
        for instance_id in pending {
            if self.is_deleting(&instance_id) || self.is_shutting_down() {
                continue;
            }
            let mut owners = self.store.subagent_tree(&instance_id).await?;
            owners.push(instance_id.clone());
            if !self.templates_registered(&owners).await {
                continue;
            }
            if let Err(error) = self.delete_instance(&instance_id, false).await {
                tracing::warn!(
                    instance_id = %instance_id.canonical(),
                    %error,
                    "could not finish an interrupted deletion"
                );
            }
        }
        Ok(())
    }
}

impl BorrilRuntime {
    /// Deletes everything stored for an instance, so the agent forgets that conversation.
    ///
    /// Stops the instance and every subagent below it first, ending running turns without a
    /// result, and marks them in the store as being deleted. Then every registered plugin
    /// removes what it keeps for each of them through
    /// [`Plugin::on_instance_deleted`](crate::Plugin::on_instance_deleted), such as a sandbox
    /// workspace. Last, one store transaction removes their history, mailbox, pending
    /// approvals, schedules (proactive ones too), vault memories and their search index, core
    /// profile, events, artifacts, traces and subagent records, including subagents that are
    /// suspended or stopped, at any depth.
    ///
    /// While the deletion runs, dispatches, resumes, subagent runs and schedule firings for
    /// the instance fail with [`RuntimeError::Deleting`], and schedule firings already under
    /// way are dropped, so nothing brings the deleted data back, not even a restart. A
    /// deletion that fails or is cut off after the mark keeps the instance refused and is
    /// finished in the background once its lease expires, after a restart too. When another
    /// process holds a lease on the instance, the deletion waits up to one lease duration for
    /// it to expire; with [`set_exclusive_store`](Self::set_exclusive_store) a lease left by
    /// an earlier boot is taken over at once. A dispatch after the deletion starts a new,
    /// empty conversation. Forks made with [`fork`](Self::fork) are independent copies and
    /// are not deleted. Deleting an instance with nothing stored succeeds with
    /// [`InstanceDeletion::existed`] set to `false`.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Draining`] during shutdown, [`RuntimeError::Validation`] if the
    /// instance or a subagent does not stop in time, in which case nothing is marked,
    /// [`RuntimeError::Store`] if the store fails or another process keeps a lease on one of
    /// them, and [`RuntimeError::PluginCleanup`] if a plugin can't remove its data, in which
    /// case the store keeps the data and the mark and the deletion is retried. Deletion is
    /// idempotent, so it is safe to retry after an error.
    ///
    /// # Examples
    ///
    /// ```
    /// use borril_runtime::prelude::*;
    /// use borril_providers::{ProviderEvent, ScriptedProvider};
    ///
    /// # #[tokio::main]
    /// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let reply = vec![
    /// #     ProviderEvent::TextDelta("Noted.".into()),
    /// #     ProviderEvent::Completed {
    /// #         stop_reason: borril_kernel::StopReason::EndTurn,
    /// #         usage: Default::default(),
    /// #     },
    /// # ];
    /// # let provider = std::sync::Arc::new(ScriptedProvider::new("mock", vec![reply]));
    /// let rt = BorrilRuntime::builder()
    /// #   .provider(provider)
    ///     .agent(AgentDef::new("assistant").model("mock/demo-1"))
    ///     .build()
    ///     .await?;
    /// let session = rt.session("assistant", "user-42");
    /// session.run("My name is Ada.").await?;
    ///
    /// let deleted = rt.delete_instance(session.instance_id()).await?;
    /// assert!(deleted.existed);
    /// assert!(rt.export_instance(session.instance_id()).await?.is_none());
    /// # Ok(())
    /// # }
    /// ```
    pub async fn delete_instance(
        &self,
        instance_id: &InstanceId,
    ) -> Result<InstanceDeletion, RuntimeError> {
        self.inner().delete_instance(instance_id, true).await
    }

    /// Deletes everything stored under `key` in every agent, such as all of one user's data.
    ///
    /// Runs [`delete_instance`](Self::delete_instance) for the instance with that key in each
    /// registered agent and in each agent the store still holds data for. Instances under
    /// other keys are not touched, including forks and sessions copied to a new key. The
    /// host's daily spend cap for the key is removed last.
    ///
    /// Returns the deletions of the instances that had data stored, ordered by instance ID.
    ///
    /// # Errors
    ///
    /// The same as [`delete_instance`](Self::delete_instance), from the first instance that
    /// fails. Instances before it are already deleted; retry to finish.
    pub async fn delete_key(&self, key: &str) -> Result<Vec<InstanceDeletion>, RuntimeError> {
        let mut instances: BTreeSet<(String, String)> = self
            .inner()
            .templates
            .read()
            .await
            .keys()
            .map(|template_id| (template_id.clone(), key.to_string()))
            .collect();
        for id in self.inner().store.instances_with_key(key).await? {
            instances.insert((id.template_id, id.key));
        }
        let known = self.inner().all_known_templates().await?;
        let mut deleted = Vec::new();
        for (template_id, key) in instances {
            let instance_id = InstanceId::new(template_id, key);
            if !self.inner().owned_by(&instance_id, &known).await? {
                tracing::warn!(
                    instance_id = %instance_id.canonical(),
                    "left data alone that may belong to another agent whose name extends this one"
                );
                continue;
            }
            let deletion = self.delete_instance(&instance_id).await?;
            if deletion.existed {
                deleted.push(deletion);
            }
        }
        self.inner()
            .store
            .set_daily_spend_cap(key, None, crate::time::now_epoch_ms())
            .await?;
        Ok(deleted)
    }

    /// Deletes everything stored under an agent name, for every user: the whole agent's memory.
    ///
    /// Runs [`delete_instance`](Self::delete_instance) for each instance of the agent the
    /// store holds data for, whether or not the agent is registered in this runtime. Each
    /// takes its subagents with it, whatever agent they run as, and forks made under this
    /// agent's name are instances of it and go too. Subagents that another agent's session
    /// spawned from this agent's definition are deleted as well, and that session keeps its
    /// own history and stays usable, without the subagent. The agent's
    /// definition is not touched: a registered agent stays registered, and a dispatch after
    /// the deletion starts a new, empty conversation. Per-user daily spend caps are kept,
    /// since they span agents, but the deleted traces no longer count toward them.
    ///
    /// Running turns are cancelled without a result, as with `delete_instance`. From the
    /// start of the deletion until it returns, dispatches, resumes and schedule firings for
    /// any instance of the agent in this runtime, including users it has never met, fail
    /// with [`RuntimeError::Deleting`]. Instances that appear while it runs, such as from a
    /// dispatch admitted just before it started, are listed again and deleted too. Another
    /// process sharing the store is not held back, so stop other hosts of the agent first.
    ///
    /// An agent's name may be the start of another's, such as `support` and `support:vip`, so
    /// `support:vip:ada` may be user `vip:ada` of one or user `ada` of the other. An instance
    /// with an `instances` row is resolved by its row. One without a row, such as a queued
    /// message or a trace alone, belongs to the only agent the store or this runtime knows
    /// whose name and a colon begin it; when there is no such agent and the key has no colon,
    /// to this agent. Otherwise it is left alone and listed in
    /// [`AgentDeletion::skipped_ambiguous`], rather than risk deleting another agent's data.
    ///
    /// Returns the deletions of the instances that had data stored, ordered by instance ID.
    /// The runtime lists the agent again after each round and stops once a round finds
    /// nothing left.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Draining`] during shutdown. Otherwise
    /// [`RuntimeError::AgentDeletionIncomplete`] carries the deletions already done and the
    /// error that stopped the rest, which is one of [`delete_instance`](Self::delete_instance)'s,
    /// a [`RuntimeError::Store`] from listing, or [`RuntimeError::Validation`] when the agent
    /// still gained data after eight rounds. An interrupted instance stays marked; retry to
    /// finish. A marked instance of an agent that is not registered is only finished by a
    /// retry, not in the background.
    ///
    /// # Examples
    ///
    /// ```
    /// use borril_runtime::prelude::*;
    /// use borril_providers::{ProviderEvent, ScriptedProvider};
    ///
    /// # #[tokio::main]
    /// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let reply = || vec![
    /// #     ProviderEvent::TextDelta("Noted.".into()),
    /// #     ProviderEvent::Completed {
    /// #         stop_reason: borril_kernel::StopReason::EndTurn,
    /// #         usage: Default::default(),
    /// #     },
    /// # ];
    /// # let provider = std::sync::Arc::new(ScriptedProvider::new("mock", vec![reply(), reply()]));
    /// let rt = BorrilRuntime::builder()
    /// #   .provider(provider)
    ///     .agent(AgentDef::new("assistant").model("mock/demo-1"))
    ///     .build()
    ///     .await?;
    /// rt.session("assistant", "ada").run("My name is Ada.").await?;
    /// rt.session("assistant", "bob").run("My name is Bob.").await?;
    ///
    /// let deleted = rt.delete_agent("assistant").await?;
    /// assert_eq!(deleted.deleted.len(), 2);
    /// assert!(deleted.skipped_ambiguous.is_empty());
    /// let query = borril_runtime::InstanceListQuery { limit: 10, ..Default::default() };
    /// let left = rt.list_instances(&query, false).await?;
    /// assert!(left.is_empty());
    /// # Ok(())
    /// # }
    /// ```
    pub async fn delete_agent(&self, agent: &str) -> Result<AgentDeletion, RuntimeError> {
        let inner = self.inner();
        if inner.is_shutting_down() {
            return Err(RuntimeError::Draining);
        }
        let _deleting = inner.begin_deleting_agent(agent);
        let mut result = AgentDeletion::default();
        let incomplete = |deleted: Vec<InstanceDeletion>, source: RuntimeError| {
            RuntimeError::AgentDeletionIncomplete {
                agent: agent.to_string(),
                deleted,
                source: Box::new(source),
            }
        };
        let mut rounds = 0;
        loop {
            rounds += 1;
            let listed = async {
                let mut known = inner.all_known_templates().await?;
                known.insert(agent.to_string());
                let stored = inner.store.instances_with_template(agent).await?;
                Ok::<_, RuntimeError>(RuntimeInner::resolve_template_instances(
                    agent, stored, &known,
                ))
            }
            .await;
            let (pending, ambiguous) = match listed {
                Ok(listed) => listed,
                Err(error) => return Err(incomplete(result.deleted, error)),
            };
            result.skipped_ambiguous = ambiguous;
            let mut existed = false;
            for instance_id in pending {
                match inner.delete_instance(&instance_id, true).await {
                    Ok(deletion) if deletion.existed => {
                        existed = true;
                        result.deleted.push(deletion);
                    }
                    Ok(_) => {}
                    Err(error) => return Err(incomplete(result.deleted, error)),
                }
            }
            if !existed {
                break;
            }
            if rounds >= AGENT_ROUNDS {
                return Err(incomplete(
                    result.deleted,
                    RuntimeError::Validation(format!(
                        "agent '{agent}' kept gaining data after {AGENT_ROUNDS} rounds of deletion"
                    )),
                ));
            }
        }
        result
            .deleted
            .sort_by(|a, b| a.instance_id.cmp(&b.instance_id));
        Ok(result)
    }

    /// Returns everything stored for an instance, for a user's data request, or `None` when
    /// nothing is stored.
    ///
    /// The export holds the instance's state and core profile, its full history, mailbox
    /// messages, durable events, vault memories, every schedule including cancelled and
    /// proactive ones, artifacts with their content, and traces. Each subagent it spawned is
    /// in [`InstanceExport::subagents`] with its record and the same data, recursively. It
    /// serializes to JSON. Files a plugin keeps outside the store, such as a sandbox
    /// workspace, are not included.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Store`] if the store cannot be read.
    pub async fn export_instance(
        &self,
        instance_id: &InstanceId,
    ) -> Result<Option<InstanceExport>, RuntimeError> {
        Ok(self
            .inner()
            .store
            .export_instance(instance_id, now_epoch_ms())
            .await?)
    }
}
