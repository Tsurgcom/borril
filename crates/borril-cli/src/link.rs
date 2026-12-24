//! What the interface talks to: an agent this process runs, or one another process runs and
//! this one attached to.
//!
//! Both sides render from the same stream of [`AgentEvent`]s, so a turn looks the same in
//! every terminal whichever of them started it.

use crate::ui::Decision;
use borril_kernel::frame::FrameEntry;
use borril_kernel::{
    ContentPart, HostEvent, InstanceId, PendingInteraction, PermissionMode, ResumeDecision,
    RuleScope, TurnOutcome,
};
use borril_runtime::{
    AgentEvent, BorrilRuntime, CheckpointError, CommandInfo, CommandKind, CommandOutcome,
    ConfirmationRequired, DialogAnswer, InstanceInspection, NotebookDoc, NotebookEntry,
    RestorePlan, RestoreRequest, RuntimeError, Session, SessionInput, TurnInput,
};
use borrild::methods::{Method, Notification, method_spec_by_id};
use borrild::wire::{CONFIRMATION_REQUIRED, RpcError, WireFrame, read_frame, write_frame};
use futures::StreamExt;
use futures::stream::BoxStream;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

/// The process that runs agents, as the interface reaches it.
#[derive(Clone)]
pub enum Backend {
    /// This process runs the agents.
    Local(BorrilRuntime),
    /// Another process runs them, and this one is attached to it.
    Remote(Arc<Remote>),
}

/// What a request that may start a turn did.
pub enum Submitted {
    /// A turn started or was queued.
    Turn(String),
    /// The line was a command, and this is what it did.
    Command(CommandOutcome),
    /// The command waits for the person to confirm it; nothing was done.
    Confirm(ConfirmationRequired),
}

fn confirmation(e: &RpcError) -> Option<ConfirmationRequired> {
    (e.code == CONFIRMATION_REQUIRED)
        .then(|| e.data.clone())
        .flatten()
        .and_then(|d| serde_json::from_value(d).ok())
}

fn method_name(method: Method) -> &'static str {
    method_spec_by_id(method).name
}

/// What a dry run or a restore of files found; `None` when the turn had no checkpoint.
pub type Restore = Result<Option<RestorePlan>, String>;

impl Backend {
    /// The commands the agent's definition offers.
    ///
    /// # Errors
    ///
    /// Returns a description when the agent is not registered.
    pub async fn commands(&self, template_id: &str) -> Result<Vec<CommandInfo>, String> {
        match self {
            Self::Local(rt) => rt.commands(template_id).await.map_err(|e| e.to_string()),
            Self::Remote(remote) => {
                let reply = remote
                    .call(
                        method_name(Method::CommandList),
                        json!({ "template_id": template_id }),
                    )
                    .await?;
                decode(reply.get("commands").cloned().unwrap_or(Value::Null))
            }
        }
    }

    /// Opens `user`'s conversation with the agent `template_id`.
    pub fn session(&self, template_id: &str, user: String) -> Link {
        match self {
            Self::Local(rt) => {
                let label = terminal_label(&user);
                let session = rt.session(template_id, user).with_label(label.clone());
                Link {
                    id: session.instance_id().clone(),
                    label,
                    inner: Inner::Local(rt.clone(), session),
                }
            }
            Self::Remote(remote) => Link {
                id: InstanceId::new(template_id, user),
                label: remote.label.clone(),
                inner: Inner::Remote(remote.clone()),
            },
        }
    }

    /// The attached process, when another process runs the agents.
    pub fn remote(&self) -> Option<&Arc<Remote>> {
        match self {
            Self::Local(_) => None,
            Self::Remote(remote) => Some(remote),
        }
    }
}

/// One user's conversation with one agent.
#[derive(Clone)]
pub struct Link {
    id: InstanceId,
    label: String,
    inner: Inner,
}

#[derive(Clone)]
enum Inner {
    Local(BorrilRuntime, Session),
    Remote(Arc<Remote>),
}

fn decode<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, String> {
    serde_json::from_value(value).map_err(|e| format!("unexpected reply: {e}"))
}

fn bare_model_args(args: &Value) -> bool {
    let empty = |key: &str| {
        args.get(key).is_none_or(|value| {
            value.is_null() || value.as_str().is_some_and(|text| text.trim().is_empty())
        })
    };
    empty("model") && empty("effort") && args.get("confirm").is_none_or(Value::is_null)
}

impl Link {
    /// The conversation's instance.
    pub fn instance_id(&self) -> &InstanceId {
        &self.id
    }

    /// The name other terminals see when this one answers a question.
    pub fn label(&self) -> &str {
        &self.label
    }

    /// Every event of the conversation from now on, whatever started it.
    ///
    /// # Errors
    ///
    /// Returns a description when the attached process refuses.
    pub async fn events(&self) -> Result<BoxStream<'static, AgentEvent>, String> {
        match &self.inner {
            Inner::Local(_, session) => Ok(session.events().into_stream()),
            Inner::Remote(remote) => {
                let events = remote
                    .events
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                    .ok_or("this connection follows one conversation already")?;
                remote
                    .call(
                        method_name(Method::InstanceWatch),
                        json!({ "instance_id": self.id.canonical() }),
                    )
                    .await?;
                Ok(tokio_stream_of(events))
            }
        }
    }

    /// Every later event of the conversation when this process runs it, or `None` when it is
    /// attached to another process, whose one event stream the interface already follows.
    pub fn local_events(&self) -> Option<BoxStream<'static, AgentEvent>> {
        match &self.inner {
            Inner::Local(_, session) => Some(session.events().into_stream()),
            Inner::Remote(_) => None,
        }
    }

    /// The conversation's stored state, or `None` when nothing is stored yet.
    ///
    /// # Errors
    ///
    /// Returns a description when it can't be read.
    pub async fn inspect(&self) -> Result<Option<InstanceInspection>, String> {
        match &self.inner {
            Inner::Local(rt, _) => rt.inspect(&self.id).await.map_err(|e| e.to_string()),
            Inner::Remote(remote) => {
                let reply = remote
                    .call(
                        method_name(Method::InstanceInspect),
                        json!({ "instance_id": self.id.canonical() }),
                    )
                    .await?;
                decode(reply.get("instance").cloned().unwrap_or(Value::Null))
            }
        }
    }

    /// The conversation's stored entries after `after`, at most `limit` of them.
    ///
    /// # Errors
    ///
    /// Returns a description when they can't be read.
    pub async fn entries(&self, after: u64, limit: usize) -> Result<Vec<FrameEntry>, String> {
        match &self.inner {
            Inner::Local(rt, _) => rt
                .list_frame_entries(&self.id, after, limit)
                .await
                .map_err(|e| e.to_string()),
            Inner::Remote(remote) => {
                let reply = remote
                    .call(
                        method_name(Method::InstanceHistory),
                        json!({
                            "instance_id": self.id.canonical(),
                            "after_seq": after,
                            "limit": limit,
                        }),
                    )
                    .await?;
                decode(reply.get("entries").cloned().unwrap_or(Value::Null))
            }
        }
    }

    /// Sends a line: a message that starts or queues a turn, or a slash command.
    ///
    /// # Errors
    ///
    /// Returns a description when the line is refused.
    pub async fn submit(&self, text: &str) -> Result<Submitted, String> {
        self.submit_with_attachments(text, Vec::new()).await
    }

    /// Sends a line as [`submit`](Self::submit) does, with `attachments`, such as files a
    /// prompt command's arguments mention, sent along with the message it becomes.
    ///
    /// # Errors
    ///
    /// Returns a description when the line is refused.
    pub async fn submit_with_attachments(
        &self,
        text: &str,
        attachments: Vec<ContentPart>,
    ) -> Result<Submitted, String> {
        match &self.inner {
            Inner::Local(_, session) => {
                match session.submit_with_attachments(text, attachments).await {
                    Ok(SessionInput::Turn(stream)) => Ok(Submitted::Turn(stream.turn_id().into())),
                    Ok(SessionInput::Command(outcome)) => Ok(Submitted::Command(outcome)),
                    Err(RuntimeError::ConfirmationRequired(required)) => {
                        Ok(Submitted::Confirm(*required))
                    }
                    Err(e) => Err(e.to_string()),
                }
            }
            Inner::Remote(remote) => {
                let reply = match remote
                    .request(
                        method_name(Method::InstanceDispatch),
                        json!({
                            "instance_id": self.id.canonical(),
                            "payload": { "message": text },
                            "attachments": attachments,
                            "parse_commands": true,
                            "subscribe_deltas": false,
                        }),
                    )
                    .await
                {
                    Ok(reply) => reply,
                    Err(e) => return confirmation(&e).map(Submitted::Confirm).ok_or(e.message),
                };
                match (
                    reply.get("turn_id").and_then(Value::as_str),
                    reply.get("command"),
                ) {
                    (Some(turn), _) => Ok(Submitted::Turn(turn.to_string())),
                    (None, Some(outcome)) => decode(outcome.clone()).map(Submitted::Command),
                    (None, None) => Err(format!("unexpected reply: {reply}")),
                }
            }
        }
    }

    /// Sends a message with attachments, such as mentioned files; it is never read as a
    /// command. Returns the turn it started or queued.
    ///
    /// # Errors
    ///
    /// Returns a description when the message is refused.
    pub async fn send(&self, text: &str, attachments: Vec<ContentPart>) -> Result<String, String> {
        match &self.inner {
            Inner::Local(_, session) => session
                .send(TurnInput::text(text).with_attachments(attachments))
                .await
                .map(|stream| stream.turn_id().to_string())
                .map_err(|e| e.to_string()),
            Inner::Remote(remote) => {
                let reply = remote
                    .call(
                        method_name(Method::InstanceDispatch),
                        json!({
                            "instance_id": self.id.canonical(),
                            "payload": { "message": text },
                            "attachments": attachments,
                            "subscribe_deltas": false,
                        }),
                    )
                    .await?;
                reply
                    .get("turn_id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .ok_or_else(|| format!("unexpected reply: {reply}"))
            }
        }
    }

    /// How the conversation's latest finished turn ended, read from the stored event log, so
    /// a terminal that opens after the turn ended still learns of it. `None` when something
    /// other than failed proactive checks came after it.
    ///
    /// # Errors
    ///
    /// Returns a description when the log can't be read.
    pub async fn last_outcome(&self) -> Result<Option<(String, TurnOutcome)>, String> {
        let Some(info) = self.inspect().await? else {
            return Ok(None);
        };
        for after in (0..info.latest_event_seq).rev() {
            match self.event_after(after).await? {
                Latest::Finished(turn_id, outcome) => return Ok(Some((turn_id, outcome))),
                Latest::CheckFailed => {}
                Latest::Other => break,
            }
        }
        Ok(None)
    }

    async fn event_after(&self, after: u64) -> Result<Latest, String> {
        match &self.inner {
            Inner::Local(rt, _) => {
                let records = rt
                    .events_since(&self.id, after, 1)
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(match records.into_iter().next().map(|r| r.event) {
                    Some(HostEvent::TurnFinished {
                        turn_id, outcome, ..
                    }) => {
                        Latest::Finished(turn_id, outcome)
                    }
                    Some(HostEvent::ProactiveCheckFailed { .. }) => Latest::CheckFailed,
                    _ => Latest::Other,
                })
            }
            Inner::Remote(remote) => {
                let reply = remote
                    .call(
                        method_name(Method::InstanceEventsSince),
                        json!({ "instance_id": self.id.canonical(), "after_seq": after, "limit": 1 }),
                    )
                    .await?;
                Ok(latest_event(&reply))
            }
        }
    }

    /// Adds `text` to the running turn; `false` when the turn can't take it now.
    ///
    /// # Errors
    ///
    /// Returns a description when the request fails.
    pub async fn steer(&self, text: String) -> Result<bool, String> {
        match &self.inner {
            Inner::Local(_, session) => session.steer(text).await.map_err(|e| e.to_string()),
            Inner::Remote(remote) => {
                let reply = remote
                    .call(
                        method_name(Method::InstanceSteer),
                        json!({ "instance_id": self.id.canonical(), "content": text }),
                    )
                    .await?;
                Ok(reply.get("applied").and_then(Value::as_bool) == Some(true))
            }
        }
    }

    /// Cancels the running turn.
    pub async fn cancel(&self) {
        match &self.inner {
            Inner::Local(_, session) => session.cancel().await,
            Inner::Remote(remote) => {
                let _ = remote
                    .call(
                        method_name(Method::InstanceCancel),
                        json!({ "instance_id": self.id.canonical(), "scope": "turn" }),
                    )
                    .await;
            }
        }
    }

    /// Answers the question the turn waits on.
    ///
    /// # Errors
    ///
    /// Returns a description when the answer is refused, such as when another terminal
    /// answered first.
    pub async fn answer(
        &self,
        interaction: &PendingInteraction,
        decision: Decision,
    ) -> Result<(), String> {
        let id = interaction.interaction_id.clone();
        let rule = match decision {
            Decision::ApproveAlways => self.suggested_rule(interaction).await,
            _ => None,
        };
        match &self.inner {
            Inner::Local(_, session) => {
                let answered = match (decision, rule) {
                    (Decision::Reject(reason), _) => session.reject(id, reason).await,
                    (_, Some(rule)) => {
                        session
                            .approve_with_rule(id, RuleScope::Conversation, rule)
                            .await
                    }
                    _ => session.resume(id, ResumeDecision::Approve).await,
                };
                answered.map(drop).map_err(|e| e.to_string())
            }
            Inner::Remote(remote) => {
                let rule_params = rule.map(|rule| {
                    json!({
                        "template_id": self.id.template_id,
                        "key": self.id.key,
                        "scope": "conversation",
                        "rule": rule.to_string(),
                    })
                });
                let mut added = false;
                if let Some(params) = &rule_params {
                    let reply = remote
                        .call(
                            method_name(Method::InstanceAddPermissionRule),
                            params.clone(),
                        )
                        .await?;
                    added = reply.get("added").and_then(Value::as_bool) == Some(true);
                }
                let decision = match decision {
                    Decision::Reject(reason) => json!({ "kind": "reject", "reason": reason }),
                    _ => json!({ "kind": "approve" }),
                };
                let resumed = remote
                    .call(
                        method_name(Method::InstanceResume),
                        json!({
                            "instance_id": self.id.canonical(),
                            "interaction_id": id,
                            "decision": decision,
                            "subscribe_deltas": false,
                        }),
                    )
                    .await
                    .map(drop);
                if resumed.is_err()
                    && added
                    && let Some(params) = rule_params
                {
                    let _ = remote
                        .call(method_name(Method::InstanceRemovePermissionRule), params)
                        .await;
                }
                resumed
            }
        }
    }

    /// The permission rule that answering "always" would add for `interaction`, if any.
    pub async fn suggested_rule(
        &self,
        interaction: &PendingInteraction,
    ) -> Option<borril_kernel::PermissionRule> {
        match &self.inner {
            Inner::Local(_, session) => session.suggested_rule(interaction).await,
            Inner::Remote(remote) => {
                let reply = remote
                    .call(
                        method_name(Method::InstanceSuggestRule),
                        json!({
                            "template_id": self.id.template_id,
                            "key": self.id.key,
                            "interaction_id": interaction.interaction_id,
                            "tool_name": interaction.payload.get("tool_name").cloned().unwrap_or(Value::Null),
                            "args": interaction.payload.get("args").cloned().unwrap_or(Value::Null),
                        }),
                    )
                    .await
                    .ok()?;
                reply.get("rule")?.as_str()?.parse().ok()
            }
        }
    }

    /// The session's model and the models its agent allows.
    ///
    /// This reads the runtime directly, so a host command that overrides `/model` runs only
    /// when a person types `/model`.
    ///
    /// # Errors
    ///
    /// Returns a description when the model status cannot be read.
    pub async fn model_status(&self) -> Result<borril_runtime::ModelStatus, String> {
        match &self.inner {
            Inner::Local(rt, _) => rt.model_status(&self.id).await.map_err(|e| e.to_string()),
            Inner::Remote(remote) => {
                let reply = remote
                    .call(
                        method_name(Method::InstanceModel),
                        json!({ "template_id": self.id.template_id, "key": self.id.key }),
                    )
                    .await?;
                decode(reply)
            }
        }
    }

    /// Everything stored for the conversation, or `null` when nothing is stored.
    ///
    /// # Errors
    ///
    /// Returns a description when the session cannot be read.
    pub async fn export_session(&self) -> Result<Value, String> {
        match &self.inner {
            Inner::Local(_, session) => session
                .export()
                .await
                .map(|export| serde_json::to_value(export).unwrap_or(Value::Null))
                .map_err(|e| e.to_string()),
            Inner::Remote(remote) => {
                let reply = remote
                    .call(
                        method_name(Method::InstanceExport),
                        json!({ "template_id": self.id.template_id, "key": self.id.key }),
                    )
                    .await?;
                Ok(reply.get("export").cloned().unwrap_or(Value::Null))
            }
        }
    }

    /// The turns whose files can be restored, oldest first.
    ///
    /// # Errors
    ///
    /// Returns a description when the session cannot list checkpoints.
    pub async fn checkpoints(&self) -> Result<Value, String> {
        match &self.inner {
            Inner::Local(_, session) => session
                .checkpoints()
                .await
                .map(|list| serde_json::to_value(list).unwrap_or_else(|_| json!([])))
                .map_err(|e| e.to_string()),
            Inner::Remote(remote) => {
                let reply = remote
                    .call(
                        method_name(Method::InstanceCheckpoints),
                        json!({ "instance_id": self.id.canonical() }),
                    )
                    .await?;
                Ok(reply
                    .get("checkpoints")
                    .cloned()
                    .unwrap_or_else(|| json!([])))
            }
        }
    }

    /// Deletes everything stored for this conversation and its subagents.
    ///
    /// This does not run a host command named `/delete`.
    ///
    /// # Errors
    ///
    /// Returns a description when the session cannot be deleted.
    pub async fn delete_session(&self) -> Result<Value, String> {
        match &self.inner {
            Inner::Local(_, session) => session
                .delete()
                .await
                .map(|deletion| serde_json::to_value(deletion).unwrap_or(Value::Null))
                .map_err(|e| e.to_string()),
            Inner::Remote(remote) => {
                let reply = remote
                    .call(
                        method_name(Method::InstanceDelete),
                        json!({ "template_id": self.id.template_id, "key": self.id.key }),
                    )
                    .await?;
                Ok(reply)
            }
        }
    }

    /// Lists notebook document metadata for this session in path order.
    ///
    /// # Errors
    ///
    /// Returns a description when the notebook cannot be read.
    pub async fn notebook_list(&self, prefix: Option<&str>) -> Result<Vec<NotebookEntry>, String> {
        match &self.inner {
            Inner::Local(_, session) => session
                .notebook_list(prefix)
                .await
                .map_err(|e| e.to_string()),
            Inner::Remote(remote) => {
                let mut params = json!({ "instance_id": self.id.canonical() });
                if let Some(prefix) = prefix {
                    params["prefix"] = json!(prefix);
                }
                let reply = remote
                    .call(method_name(Method::NotebookList), params)
                    .await?;
                let entries = reply.get("entries").cloned().unwrap_or_else(|| json!([]));
                decode(entries)
            }
        }
    }

    /// Reads one notebook document for this session, or `None` when absent.
    ///
    /// # Errors
    ///
    /// Returns a description when the path is invalid or the notebook cannot be read.
    pub async fn notebook_get(&self, path: &str) -> Result<Option<NotebookDoc>, String> {
        match &self.inner {
            Inner::Local(_, session) => session.notebook_get(path).await.map_err(|e| e.to_string()),
            Inner::Remote(remote) => {
                let reply = remote
                    .call(
                        method_name(Method::NotebookGet),
                        json!({ "instance_id": self.id.canonical(), "path": path }),
                    )
                    .await?;
                if !reply.get("found").and_then(Value::as_bool).unwrap_or(false) {
                    return Ok(None);
                }
                let doc = reply.get("doc").cloned().unwrap_or(Value::Null);
                decode(doc).map(Some)
            }
        }
    }

    /// Pins or unpins a notebook document of this session, given as it was last read, and
    /// returns it as stored, or `None` when it was deleted since.
    ///
    /// When the document changed since it was read, its current content is kept.
    ///
    /// # Errors
    ///
    /// Returns a description when the change is rejected or fails.
    pub async fn notebook_pin(
        &self,
        mut doc: NotebookDoc,
        pinned: bool,
    ) -> Result<Option<NotebookDoc>, String> {
        loop {
            let error = match self.notebook_repin(&doc, pinned).await {
                Ok(stored) => return Ok(Some(stored)),
                Err(error) => error,
            };
            match self.notebook_get(&doc.path).await? {
                None => return Ok(None),
                Some(current) if current.rev == doc.rev => return Err(error),
                Some(current) => doc = current,
            }
        }
    }

    async fn notebook_repin(&self, doc: &NotebookDoc, pinned: bool) -> Result<NotebookDoc, String> {
        match &self.inner {
            Inner::Local(_, session) => session
                .notebook_put_if_rev(&doc.path, &doc.content, pinned, &doc.rev)
                .await
                .map_err(|e| e.to_string()),
            Inner::Remote(remote) => {
                let reply = remote
                    .call(
                        method_name(Method::NotebookPut),
                        json!({
                            "instance_id": self.id.canonical(),
                            "path": doc.path,
                            "content": doc.content,
                            "pinned": pinned,
                            "expected_rev": doc.rev,
                        }),
                    )
                    .await?;
                let doc = reply.get("doc").cloned().unwrap_or(Value::Null);
                decode(doc)
            }
        }
    }

    /// Deletes one notebook document for this session, returning whether it existed.
    ///
    /// # Errors
    ///
    /// Returns a description when the path is invalid or deletion fails.
    pub async fn notebook_delete(&self, path: &str) -> Result<bool, String> {
        match &self.inner {
            Inner::Local(_, session) => session
                .notebook_delete(path)
                .await
                .map_err(|e| e.to_string()),
            Inner::Remote(remote) => {
                let reply = remote
                    .call(
                        method_name(Method::NotebookDelete),
                        json!({ "instance_id": self.id.canonical(), "path": path }),
                    )
                    .await?;
                Ok(reply
                    .get("deleted")
                    .and_then(Value::as_bool)
                    .unwrap_or(false))
            }
        }
    }

    pub(crate) async fn read_command(&self, name: &str) -> Result<CommandOutcome, String> {
        match name {
            "model" => {
                let result =
                    serde_json::to_value(self.model_status().await?).map_err(|e| e.to_string())?;
                Ok(CommandOutcome {
                    name: "model".into(),
                    kind: CommandKind::Session,
                    result,
                    switch_to: None,
                    is_error: false,
                })
            }
            "export" => Ok(CommandOutcome {
                name: "export".into(),
                kind: CommandKind::Session,
                result: self.export_session().await?,
                switch_to: None,
                is_error: false,
            }),
            "checkpoints" => Ok(CommandOutcome {
                name: "checkpoints".into(),
                kind: CommandKind::Handler,
                result: self.checkpoints().await?,
                switch_to: None,
                is_error: false,
            }),
            other => Err(format!("unknown read command /{other}")),
        }
    }

    pub(crate) async fn clear_command(&self) -> Result<CommandOutcome, String> {
        Ok(CommandOutcome {
            name: "delete".into(),
            kind: CommandKind::Session,
            result: self.delete_session().await?,
            switch_to: None,
            is_error: false,
        })
    }

    /// Runs the command `name` with `args`.
    ///
    /// # Errors
    ///
    /// Returns a description when the command is unknown or refused.
    pub async fn invoke_command(&self, name: &str, args: Value) -> Result<Submitted, String> {
        match &self.inner {
            Inner::Local(_, session) => match session.invoke_command(name, args).await {
                Ok(outcome) => Ok(Submitted::Command(outcome)),
                Err(RuntimeError::ConfirmationRequired(required)) => {
                    Ok(Submitted::Confirm(*required))
                }
                Err(e) => Err(e.to_string()),
            },
            Inner::Remote(remote) => {
                if name == "model" && bare_model_args(&args) {
                    let result = serde_json::to_value(self.model_status().await?)
                        .map_err(|e| e.to_string())?;
                    return Ok(Submitted::Command(CommandOutcome {
                        name: "model".into(),
                        kind: CommandKind::Session,
                        result,
                        switch_to: None,
                        is_error: false,
                    }));
                }
                if name == "export" {
                    let result = self.export_session().await?;
                    return Ok(Submitted::Command(CommandOutcome {
                        name: "export".into(),
                        kind: CommandKind::Session,
                        result,
                        switch_to: None,
                        is_error: false,
                    }));
                }
                if name == "checkpoints" {
                    let result = self.checkpoints().await?;
                    return Ok(Submitted::Command(CommandOutcome {
                        name: "checkpoints".into(),
                        kind: CommandKind::Handler,
                        result,
                        switch_to: None,
                        is_error: false,
                    }));
                }
                match remote
                    .request(
                        method_name(Method::CommandInvoke),
                        json!({ "instance_id": self.id.canonical(), "name": name, "args": args }),
                    )
                    .await
                {
                    Ok(outcome) => decode(outcome).map(Submitted::Command),
                    Err(e) => confirmation(&e).map(Submitted::Confirm).ok_or(e.message),
                }
            }
        }
    }

    /// Answers the dialog the turn waits on, such as a question the model asked.
    ///
    /// # Errors
    ///
    /// Returns a description when the answer is refused, such as when another terminal
    /// answered first.
    pub async fn answer_dialog(
        &self,
        interaction: &PendingInteraction,
        answers: Vec<DialogAnswer>,
    ) -> Result<(), String> {
        let id = interaction.interaction_id.clone();
        match &self.inner {
            Inner::Local(_, session) => session
                .answer(id, answers)
                .await
                .map(drop)
                .map_err(|e| e.to_string()),
            Inner::Remote(remote) => remote
                .call(
                    method_name(Method::InstanceResume),
                    json!({
                        "instance_id": self.id.canonical(),
                        "interaction_id": id,
                        "decision": { "kind": "answer", "answers": answers },
                        "subscribe_deltas": false,
                    }),
                )
                .await
                .map(drop),
        }
    }

    /// Plans or carries out a restore of the files a turn changed.
    pub async fn restore_files(&self, request: RestoreRequest) -> Restore {
        match &self.inner {
            Inner::Local(_, session) => match session.restore_files(request).await {
                Ok(plan) => Ok(Some(plan)),
                Err(RuntimeError::Checkpoint(CheckpointError::NotFound(_))) => Ok(None),
                Err(e) => Err(e.to_string()),
            },
            Inner::Remote(remote) => {
                let mut params = serde_json::to_value(&request).map_err(|e| e.to_string())?;
                params["instance_id"] = json!(self.id.canonical());
                match remote
                    .request(method_name(Method::InstanceRestoreFiles), params)
                    .await
                {
                    Ok(plan) => decode(plan).map(Some),
                    Err(e)
                        if e.data.as_ref().and_then(|d| d.get("checkpoint"))
                            == Some(&json!("not_found")) =>
                    {
                        Ok(None)
                    }
                    Err(e) => Err(e.message),
                }
            }
        }
    }

    /// The conversation's permission mode.
    ///
    /// # Errors
    ///
    /// Returns a description when it can't be read.
    pub async fn permission_mode(&self) -> Result<PermissionMode, String> {
        match &self.inner {
            Inner::Local(_, session) => session.permission_mode().await.map_err(|e| e.to_string()),
            Inner::Remote(remote) => {
                let reply = remote
                    .call(
                        method_name(Method::InstancePermissionMode),
                        json!({ "template_id": self.id.template_id, "key": self.id.key }),
                    )
                    .await?;
                decode(reply.get("mode").cloned().unwrap_or(Value::Null))
            }
        }
    }

    /// Sets the conversation's permission mode; `None` returns to the definition's.
    ///
    /// # Errors
    ///
    /// Returns a description when the mode is refused.
    pub async fn set_permission_mode(&self, mode: Option<PermissionMode>) -> Result<(), String> {
        match &self.inner {
            Inner::Local(_, session) => session
                .set_permission_mode(mode)
                .await
                .map_err(|e| e.to_string()),
            Inner::Remote(remote) => remote
                .call(
                    method_name(Method::InstanceSetPermissionMode),
                    json!({ "template_id": self.id.template_id, "key": self.id.key, "mode": mode }),
                )
                .await
                .map(drop),
        }
    }
}

fn tokio_stream_of(mut rx: mpsc::UnboundedReceiver<AgentEvent>) -> BoxStream<'static, AgentEvent> {
    futures::stream::poll_fn(move |cx| rx.poll_recv(cx)).boxed()
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, RpcError>>>>>;

/// A connection to the process that holds a database, made through its attach socket.
pub struct Remote {
    requests: mpsc::UnboundedSender<WireFrame>,
    pending: Pending,
    next_id: std::sync::atomic::AtomicU64,
    events: Mutex<Option<mpsc::UnboundedReceiver<AgentEvent>>>,
    gone: CancellationToken,
    label: String,
}

impl Remote {
    /// Connects to the attach socket at `socket` as a `client`, or as an `observer` when
    /// `read_only`, naming this terminal `label`.
    ///
    /// # Errors
    ///
    /// Returns the connection error, or the process's refusal.
    pub async fn connect(
        socket: &Path,
        read_only: bool,
        label: String,
    ) -> std::io::Result<Arc<Self>> {
        let stream = borrild::attach::connect(socket).await?;
        let (mut reader, mut writer) = stream.into_split();
        let (requests, mut outgoing) = mpsc::unbounded_channel::<WireFrame>();
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let pending: Pending = Arc::default();
        let gone = CancellationToken::new();
        tokio::spawn({
            let gone = gone.clone();
            async move {
                while let Some(frame) = outgoing.recv().await {
                    if write_frame(&mut writer, frame).await.is_err() {
                        break;
                    }
                }
                gone.cancel();
            }
        });
        tokio::spawn({
            let pending = pending.clone();
            let gone = gone.clone();
            async move {
                while let Ok(frame) = read_frame(&mut reader).await {
                    match frame {
                        WireFrame::Response { id, result } => {
                            let waiter = id.as_u64().and_then(|id| {
                                pending
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .remove(&id)
                            });
                            if let Some(waiter) = waiter {
                                let _ = waiter.send(result);
                            }
                        }
                        WireFrame::Notification { method, params } => {
                            if method == Notification::AgentEvent.name()
                                && let Ok(event) = serde_json::from_value(params["event"].clone())
                            {
                                let _ = events_tx.send(event);
                            }
                        }
                        _ => {}
                    }
                }
                gone.cancel();
                pending.lock().unwrap_or_else(|e| e.into_inner()).clear();
            }
        });
        let remote = Arc::new(Self {
            requests,
            pending,
            next_id: std::sync::atomic::AtomicU64::new(0),
            events: Mutex::new(Some(events_rx)),
            gone,
            label: label.clone(),
        });
        remote
            .call(
                method_name(Method::HostHello),
                json!({
                    "protocol_version": borrild::wire::PROTOCOL_VERSION,
                    "host_id": format!("terminal-{}", uuid::Uuid::new_v4().simple()),
                    "role": if read_only { "observer" } else { "client" },
                    "label": label,
                }),
            )
            .await
            .map_err(|e| {
                if remote.gone.is_cancelled() {
                    std::io::Error::new(std::io::ErrorKind::ConnectionAborted, e)
                } else {
                    std::io::Error::other(AttachRefused(e))
                }
            })?;
        Ok(remote)
    }

    /// Cancelled when the attached process goes away.
    pub fn gone(&self) -> CancellationToken {
        self.gone.clone()
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, tx);
        let gone = || RpcError::internal("the process that holds this agent went away");
        if self
            .requests
            .send(WireFrame::request(json!(id), method, params))
            .is_err()
        {
            return Err(gone());
        }
        tokio::select! {
            reply = rx => reply.unwrap_or_else(|_| Err(gone())),
            () = self.gone.cancelled() => Err(gone()),
            () = tokio::time::sleep(Duration::from_secs(600)) => Err(RpcError::timeout(format!("{method} timed out"))),
        }
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        self.request(method, params).await.map_err(|e| e.message)
    }

    /// The agents of the attached process, most recently active first.
    ///
    /// # Errors
    ///
    /// Returns the process's refusal, or why it can't be reached.
    pub async fn instances(&self) -> Result<Vec<InstanceInspection>, String> {
        let reply = self
            .call(method_name(Method::InstanceList), json!({ "limit": 50 }))
            .await?;
        decode(reply.get("instances").cloned().unwrap_or(Value::Null))
    }
}

/// How long a terminal keeps trying to reach, or take over, an agent whose database another
/// process holds: long enough for an exiting owner to let go.
pub const HELD_PATIENCE: Duration = Duration::from_secs(20);

const HELD_RETRY_FIRST: Duration = Duration::from_millis(25);

const HELD_RETRY_MAX: Duration = Duration::from_millis(200);

const REGISTER_PATIENCE: Duration = Duration::from_secs(5);

/// What [`open_or_attach_opt`] got: the database itself, or a connection to its holder.
pub enum Opened<T> {
    /// Nothing held the database, and this process opened it.
    Owner(T),
    /// Another process holds the database, and this one attached to it.
    Attached(Arc<Remote>),
}

/// Why [`open_or_attach_opt`] did not open or attach a database.
pub enum OpenFailure {
    /// Another process has the database, and this one can't join it.
    Held(String),
    /// Opening failed for a reason other than the database being held.
    Failed(String),
}

/// The holder of a database answered on its attach socket but refused this terminal, such as
/// for a protocol version it does not speak.
#[derive(Debug)]
pub struct AttachRefused(pub String);

impl std::fmt::Display for AttachRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0.contains("unsupported protocol_version") {
            return write!(
                f,
                "the process that holds this database speaks another protocol version than \
                 borril {} ({}); attach with the borril of the same release, such as \
                 `uv run borril` in the app's project, or upgrade this one with `borril upgrade`",
                env!("CARGO_PKG_VERSION"),
                self.0
            );
        }
        write!(
            f,
            "the process that holds this database refused to attach: {}",
            self.0
        )
    }
}

impl std::error::Error for AttachRefused {}

fn attach_refusal(error: &std::io::Error) -> Option<String> {
    error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<AttachRefused>())
        .map(ToString::to_string)
}

/// The attach socket of the SQLite database `db` names, when it names an existing file.
pub fn attach_socket(db: &str) -> Option<std::path::PathBuf> {
    match borrild::StoreLocation::parse(db).ok()? {
        borrild::StoreLocation::Sqlite(path) if path.exists() => {
            borrild::attach::socket_path(&path).ok()
        }
        _ => None,
    }
}

/// Opens the database `db` with `open`, or, when another process holds it, attaches to that
/// process through its socket.
///
/// Each attempt connects to the socket first, then tries `open`. A database held by a
/// process that isn't answering yet, such as one starting or exiting, is tried again until
/// [`HELD_PATIENCE`] runs out. `db` may be `None` when opening does not name a database
/// that another process can hold.
///
/// # Errors
///
/// Returns [`OpenFailure::Failed`] with `open`'s error, or [`OpenFailure::Held`] when the
/// holder never answers.
pub async fn open_or_attach_opt<T, F, Fut>(
    db: Option<&str>,
    read_only: bool,
    label: &str,
    mut open: F,
) -> Result<Opened<T>, OpenFailure>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, Box<dyn std::error::Error>>>,
{
    let deadline = tokio::time::Instant::now() + HELD_PATIENCE;
    let mut retry = HELD_RETRY_FIRST;
    loop {
        if let Some(socket) = db.and_then(attach_socket) {
            match Remote::connect(&socket, read_only, label.to_string()).await {
                Ok(remote) => return Ok(Opened::Attached(remote)),
                Err(e) => {
                    if let Some(refusal) = attach_refusal(&e) {
                        return Err(OpenFailure::Failed(refusal));
                    }
                }
            }
        }
        let held = match open().await {
            Ok(opened) => return Ok(Opened::Owner(opened)),
            Err(e) if e.downcast_ref::<borrild::DatabaseHeld>().is_some() => e.to_string(),
            Err(e) => return Err(OpenFailure::Failed(e.to_string())),
        };
        if tokio::time::Instant::now() >= deadline {
            return Err(OpenFailure::Held(format!(
                "{held}, and that process does not answer on its attach socket"
            )));
        }
        tokio::time::sleep(retry).await;
        retry = (retry * 2).min(HELD_RETRY_MAX);
    }
}

/// Opens the database `db` with `open`, or, when another process holds it, attaches to that
/// process through its socket.
///
/// Each attempt connects to the socket first, then tries `open`. A database held by a
/// process that isn't answering yet, such as one starting or exiting, is tried again until
/// [`HELD_PATIENCE`] runs out.
///
/// # Errors
///
/// Returns `open`'s error, or a description when the holder never answers.
pub async fn open_or_attach<T, F, Fut>(
    db: &str,
    read_only: bool,
    label: &str,
    open: F,
) -> Result<Opened<T>, String>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, Box<dyn std::error::Error>>>,
{
    match open_or_attach_opt(Some(db), read_only, label, open).await {
        Ok(opened) => Ok(opened),
        Err(OpenFailure::Held(e) | OpenFailure::Failed(e)) => Err(e),
    }
}

/// The name this terminal gives itself when it attaches.
///
/// The label is the user's shown name, the one the input box shows, and this process, so
/// other terminals can show the same name for its messages. It stays within what the owner
/// shows other terminals, 64 characters with no control characters, so the terminal still
/// recognises its own messages when they come back.
pub fn terminal_label(user: &str) -> String {
    let suffix = format!(" in terminal {}", std::process::id());
    let room = 64usize.saturating_sub(suffix.chars().count());
    let name = crate::identity::shown_name(user);
    let user: String = crate::sanitize::printable(&name).take(room).collect();
    format!("{user}{suffix}")
}

/// Checks that the attached process runs the agent `template_id`. A process that just started
/// answers on its socket before it registers its agent, so it gets a few seconds for that.
///
/// # Errors
///
/// Returns a description naming the database when it doesn't.
pub async fn check_attached(
    remote: &Arc<Remote>,
    template_id: &str,
    db: &str,
) -> Result<(), String> {
    let backend = Backend::Remote(remote.clone());
    let gone = remote.gone();
    let deadline = tokio::time::Instant::now() + REGISTER_PATIENCE;
    loop {
        let Err(e) = backend.commands(template_id).await else {
            return Ok(());
        };
        let starting = e.contains("is not registered") && tokio::time::Instant::now() < deadline;
        if !starting || gone.is_cancelled() {
            return Err(format!(
                "another process holds {db} but does not run the agent {template_id:?}: {e}"
            ));
        }
        tokio::time::sleep(HELD_RETRY_MAX).await;
    }
}

/// Says that another process has the agent in the database `db`, which a command that needs it
/// alone can't share, and what to do about it.
pub async fn held_by_another(db: &str) -> String {
    let socket = attach_socket(db);
    let id = match &socket {
        Some(socket) if borrild::attach::connect(socket).await.is_ok() => {
            crate::background::id_of(socket)
        }
        _ => None,
    };
    match id {
        Some(id) => format!(
            "another process runs this agent now, and a single message can't join it. Send the \
             message there with `borril agents attach {id}`, or end that process with \
             `borril agents stop {id}` and try again; `borril agents running` shows what it is"
        ),
        None => "another process uses this agent now, such as a borril that answers a single \
                 message; try again when it has ended"
            .into(),
    }
}

#[derive(Debug, PartialEq)]
enum Latest {
    Finished(String, TurnOutcome),
    CheckFailed,
    Other,
}

fn latest_event(reply: &Value) -> Latest {
    let Some(record) = reply.pointer("/events/0") else {
        return Latest::Other;
    };
    if record.get("type").and_then(Value::as_str) == Some("proactive_check.failed") {
        return Latest::CheckFailed;
    }
    finished_turn(record).map_or(Latest::Other, |(turn_id, outcome)| {
        Latest::Finished(turn_id, outcome)
    })
}

fn finished_turn(record: &Value) -> Option<(String, TurnOutcome)> {
    let data = record.get("data")?;
    let usage = data.get("usage").cloned().unwrap_or(Value::Null);
    let outcome = match record.get("type")?.as_str()? {
        "turn.completed"
            if data.get("stop").and_then(Value::as_str) == Some("budget_exhausted") =>
        {
            json!({ "BudgetExhausted": { "output": data.get("output")?, "usage": usage } })
        }
        "turn.completed" => {
            json!({ "Completed": { "output": data.get("output")?, "usage": usage } })
        }
        "turn.failed" => json!({ "Failed": {
            "code": data.get("code")?, "detail": data.get("detail")?, "usage": usage,
        } }),
        "turn.gate_failed" => json!({ "GateFailed": {
            "last_draft": data.get("last_draft")?,
            "diagnostics": data.get("diagnostics")?,
            "usage": usage,
        } }),
        _ => return None,
    };
    let turn_id = record.get("turn_id")?.as_str()?.to_string();
    Some((turn_id, serde_json::from_value(outcome).ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use borril_kernel::{FailureCode, TokenUsage};
    use borril_runtime::BorrilStore;

    #[test]
    fn a_stored_turn_ending_reads_back_as_its_outcome() {
        let usage = TokenUsage {
            input_tokens: 12,
            output_tokens: 3,
            ..TokenUsage::default()
        };
        let cases = [
            (
                "turn.completed",
                TurnOutcome::Completed {
                    output: json!("done"),
                    usage,
                },
            ),
            (
                "turn.completed",
                TurnOutcome::BudgetExhausted {
                    output: json!("out of budget"),
                    usage,
                },
            ),
            (
                "turn.failed",
                TurnOutcome::Failed {
                    code: FailureCode::ModelFatal,
                    detail: "boom".into(),
                    usage,
                },
            ),
            (
                "turn.gate_failed",
                TurnOutcome::GateFailed {
                    last_draft: json!({"draft": 1}),
                    diagnostics: "bad".into(),
                    usage,
                },
            ),
        ];
        for (kind, outcome) in cases {
            let tagged = serde_json::to_value(&outcome).unwrap();
            let (tag, fields) = tagged.as_object().unwrap().iter().next().unwrap();
            let mut data = fields.clone();
            data["cost"] = json!({"total_microdollars": 0});
            if tag == "BudgetExhausted" {
                data["stop"] = json!("budget_exhausted");
            }
            let record = json!({
                "type": kind,
                "event_seq": 4,
                "turn_id": "t1",
                "durable": true,
                "data": data,
            });
            assert_eq!(finished_turn(&record), Some(("t1".to_string(), outcome)));
        }
        let other = json!({"type": "turns.undone", "turn_id": "op", "data": {}});
        assert_eq!(finished_turn(&other), None);
        assert_eq!(latest_event(&json!({"events": [other]})), Latest::Other);
        assert_eq!(latest_event(&json!({"events": []})), Latest::Other);
        let failed_check = json!({"type": "proactive_check.failed", "data": {"check_id": "c"}});
        assert_eq!(
            latest_event(&json!({"events": [failed_check]})),
            Latest::CheckFailed
        );
    }

    #[tokio::test]
    async fn a_failed_proactive_check_does_not_hide_how_the_last_turn_ended() {
        let store = Arc::new(borril_runtime::SqliteStore::open_in_memory().unwrap());
        let runtime = BorrilRuntime::builder()
            .store(store.clone())
            .build()
            .await
            .unwrap();
        let link = Backend::Local(runtime.clone()).session("assistant", "ada".into());
        assert_eq!(link.last_outcome().await.unwrap(), None);
        let lease = store
            .claim_and_hydrate(&link.id, "boot", 60_000, 1)
            .await
            .unwrap();
        let outcome = TurnOutcome::Failed {
            code: FailureCode::RecoveryRequired,
            detail: "interrupted".into(),
            usage: TokenUsage::default(),
        };
        let failed_check = HostEvent::ProactiveCheckFailed {
            check_id: "inbox".into(),
            error: "offline".into(),
        };
        let events = [
            HostEvent::TurnFinished {
                turn_id: "t1".into(),
                outcome: outcome.clone(),
            },
            failed_check.clone(),
            failed_check,
        ];
        for event in &events {
            store
                .append_durable_event_fenced(&link.id, lease.fence, event, 2)
                .await
                .unwrap();
        }
        assert_eq!(
            link.last_outcome().await.unwrap(),
            Some(("t1".to_string(), outcome))
        );
        runtime.shutdown().await;
    }

    #[tokio::test]
    async fn pinning_a_document_keeps_what_was_written_since_it_was_read() {
        let rt = BorrilRuntime::builder()
            .provider(Arc::new(borril_providers::ScriptedProvider::new(
                "mock",
                Vec::new(),
            )))
            .agent(
                borril_runtime::AgentDef::new("helper")
                    .model("mock/m1")
                    .with_notebook(),
            )
            .build()
            .await
            .unwrap();
        let link = Backend::Local(rt.clone()).session("helper", "ada".into());
        let session = rt.session("helper", "ada");
        session.notebook_put("plan.md", "A", false).await.unwrap();
        for (written, pinned) in [("B", true), ("C", false)] {
            let read = link.notebook_get("plan.md").await.unwrap().unwrap();
            session
                .notebook_put("plan.md", written, !pinned)
                .await
                .unwrap();
            let stored = link.notebook_pin(read, pinned).await.unwrap().unwrap();
            assert_eq!((stored.content.as_str(), stored.pinned), (written, pinned));
        }
        let read = link.notebook_get("plan.md").await.unwrap().unwrap();
        assert!(session.notebook_delete("plan.md").await.unwrap());
        assert_eq!(link.notebook_pin(read, true).await.unwrap(), None);
        assert_eq!(link.notebook_get("plan.md").await.unwrap(), None);
        rt.shutdown().await;
    }

    #[test]
    fn a_long_or_escaped_user_still_fits_the_label_the_owner_shows() {
        let user = format!("\u{1b}[31m{}", "u".repeat(200));
        let label = terminal_label(&user);
        assert!(label.chars().count() <= 64);
        assert!(label.chars().all(|c| !c.is_control()));
        let suffix = format!(" in terminal {}", std::process::id());
        assert_eq!(
            label.strip_suffix(&suffix),
            Some(crate::identity::shown_name(&user).as_str())
        );
        assert_eq!(terminal_label("ada"), format!("ada{suffix}"));
    }
}
