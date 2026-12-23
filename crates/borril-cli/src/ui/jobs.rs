//! Requests to the agent that run off the interface's own task, one after another.

use super::approval::Decision;
use super::commands::command_spec;
use crate::link::{Link, Restore, Submitted};
use crate::shell_keys::ShellKeys;
use crate::soup::Unavailable;
use borril_kernel::{ContentPart, DialogAnswer, PendingInteraction};
use borril_providers::ModelCatalog;
use borril_runtime::{
    AgentEvent, CheckpointTarget, CommandOutcome, ConfirmationRequired, RestorePlan, RestoreRequest,
};
use futures::StreamExt;
use serde_json::{Value, json};
use std::time::Duration;

const ALLOWED_PATIENCE: Duration = Duration::from_secs(8);

pub(super) enum Job {
    Submit(Link, String),
    Prompt(Link, String, Vec<ContentPart>),
    Send(Link, String, Vec<ContentPart>),
    AfterTurn(Link, String),
    AfterTurnRead(Link, String),
    Read(Link, String),
    Clear(Link),
    Invoke(Link, String, Value),
    Explain(Link, PendingInteraction),
    Resume(Link, PendingInteraction, Decision),
    Answer(Link, PendingInteraction, Vec<DialogAnswer>),
    PlanRestore(Link, CheckpointTarget),
    Restore(Link, RestorePlan),
    Switch(Link, String),
    PrepareSoup(ModelCatalog, ShellKeys),
}

impl Job {
    /// Whether the jobs after this one need not wait for it.
    pub(super) fn is_aside(&self) -> bool {
        matches!(self, Self::PrepareSoup(..))
    }
}

pub(super) enum Done {
    Turn(String),
    Command(CommandOutcome),
    Confirm(Option<(String, Value)>, ConfirmationRequired),
    Explain(PendingInteraction, Option<String>),
    Answered,
    Prepared(Vec<Unavailable>),
    RestorePlan(Restore),
    Restored(Restore),
    Failed(String),
}

async fn wait_until_settled(link: &Link) {
    let mut events = link.local_events();
    loop {
        match link.inspect().await {
            Ok(Some(info))
                if info.suspended_interaction.is_none()
                    && (info.active_turn.is_some()
                        || info.mailbox_queued > 0
                        || info.mailbox_claimed > 0) => {}
            _ => return,
        }
        let poll = Duration::from_millis(50);
        match events.as_mut() {
            Some(stream) => {
                let settling = async {
                    loop {
                        match stream.next().await {
                            Some(
                                AgentEvent::TurnFinished { .. }
                                | AgentEvent::Suspended { .. }
                                | AgentEvent::Gap { .. },
                            ) => return true,
                            Some(_) => {}
                            None => return false,
                        }
                    }
                };
                let ended = matches!(tokio::time::timeout(poll, settling).await, Ok(false));
                if ended {
                    events = None;
                }
            }
            None => tokio::time::sleep(poll).await,
        }
    }
}

/// Waits while the agent takes up the models of a provider connected a moment ago, for as long
/// as that can take.
async fn wait_until_allowed(link: &Link, model: &str) {
    let deadline = tokio::time::Instant::now() + ALLOWED_PATIENCE;
    while tokio::time::Instant::now() < deadline {
        let status = link.model_status().await;
        if status.is_ok_and(|status| {
            let mut allowed = status.allowed.iter();
            allowed.any(|m| format!("{}/{}", m.provider, m.model) == model)
        }) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn submitted(
    result: Result<Submitted, String>,
    repeat: Option<(String, Value)>,
) -> Result<Done, String> {
    result.map(|input| match input {
        Submitted::Turn(turn_id) => Done::Turn(turn_id),
        Submitted::Command(outcome) => Done::Command(outcome),
        Submitted::Confirm(required) => Done::Confirm(repeat, required),
    })
}

/// The command a typed line runs, as it is repeated once the person confirms it.
pub(super) fn repeat_of(line: &str) -> Option<(String, Value)> {
    let command = line.trim().strip_prefix('/')?;
    let end = command.find(char::is_whitespace).unwrap_or(command.len());
    let name = &command[..end];
    let rest = command[end..].trim();
    let spec = command_spec(name)?;
    spec.repeat
        .then(|| (name.to_string(), json!({ "model": rest })))
}

pub(super) async fn run_job(job: Job) -> Done {
    let result: Result<Done, String> = match job {
        Job::Submit(link, text) => submitted(link.submit(&text).await, repeat_of(&text)),
        Job::Prompt(link, text, attachments) => submitted(
            link.submit_with_attachments(&text, attachments).await,
            repeat_of(&text),
        ),
        Job::Send(link, text, attachments) => link.send(&text, attachments).await.map(Done::Turn),
        Job::AfterTurn(link, text) => {
            wait_until_settled(&link).await;
            submitted(link.submit(&text).await, repeat_of(&text))
        }
        Job::AfterTurnRead(link, name) => {
            wait_until_settled(&link).await;
            link.read_command(&name).await.map(Done::Command)
        }
        Job::Read(link, name) => link.read_command(&name).await.map(Done::Command),
        Job::Clear(link) => link.clear_command().await.map(Done::Command),
        Job::Invoke(link, name, args) => {
            let repeat = Some((name.clone(), args.clone()));
            submitted(link.invoke_command(&name, args).await, repeat)
        }
        Job::Explain(link, interaction) => {
            let rule = link
                .suggested_rule(&interaction)
                .await
                .map(|rule| rule.to_string());
            Ok(Done::Explain(interaction, rule))
        }
        Job::Resume(link, interaction, decision) => link
            .answer(&interaction, decision)
            .await
            .map(|()| Done::Answered),
        Job::Answer(link, interaction, answers) => link
            .answer_dialog(&interaction, answers)
            .await
            .map(|()| Done::Answered),
        Job::PlanRestore(link, target) => Ok(Done::RestorePlan(
            link.restore_files(RestoreRequest {
                to: Some(target),
                dry_run: true,
                force: Vec::new(),
            })
            .await,
        )),
        Job::Switch(link, model) => {
            wait_until_allowed(&link, &model).await;
            let line = format!("/model {model}");
            submitted(link.submit(&line).await, repeat_of(&line))
        }
        Job::PrepareSoup(catalog, keys) => crate::soup::prepare(catalog, &keys)
            .await
            .map(Done::Prepared),
        Job::Restore(link, plan) => Ok(Done::Restored(
            link.restore_files(RestoreRequest {
                to: Some(plan.target),
                dry_run: false,
                force: plan.conflicts,
            })
            .await,
        )),
    };
    result.unwrap_or_else(Done::Failed)
}
