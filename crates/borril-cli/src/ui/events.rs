//! Applies what the agent reports: live events and the results of finished jobs.

use super::Ui;
use super::approval::{approval_explain_rule, confirm_view};
use super::commands::{OutcomeAction, command_spec};
use super::files::write_export;
use super::jobs::{Done, Job};
use super::mode::Mode;
use super::reports::{
    checkpoint_lines, compact_json, head_move_lines, model_lines, restore_plan_lines,
    restore_target, restored_lines, skipped_lines,
};
use crate::sanitize::{clean, clean_line};
use crate::screen::{Line, Output, Tone};
use crate::status::Meter;
use borril_kernel::{FailureCode, PermissionMode, TurnOutcome};
use borril_runtime::{AgentEvent, CommandOutcome, GapChannel, MessageSource};
use serde_json::Value;
use std::io::Write;

impl<W: Write> Ui<W> {
    fn show_head_move(&mut self, verb: &str, report: &borril_kernel::HeadMoveReport) {
        let report = serde_json::to_value(report).unwrap_or_default();
        for (text, warning) in head_move_lines(verb, &report) {
            self.say(text, if warning { Tone::Notice } else { Tone::Dim });
        }
    }

    pub(super) async fn render(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::TurnStarted { turn_id, .. } => {
                self.track(turn_id);
                self.activity = "thinking".into();
                self.meter.start_turn();
                if matches!(self.mode, Mode::Recover) {
                    self.set_mode(Mode::Normal);
                }
            }
            AgentEvent::ToolCallArgsDelta {
                call_id,
                tool_name,
                delta,
                ..
            } => {
                let lines = self.transcript.tool_args(&call_id, &tool_name, &delta);
                self.print(lines);
                self.activity = format!("writing {}", clean_line(&tool_name));
            }
            AgentEvent::ToolCallProgress {
                call_id, progress, ..
            } => {
                let text = progress
                    .message
                    .clone()
                    .unwrap_or_else(|| compact_json(&progress.data));
                self.transcript.tool_progress(&call_id, &text);
            }
            AgentEvent::Usage {
                cost_usd, context, ..
            } => {
                self.meter.record(cost_usd, context);
                self.transcript.reply_end();
            }
            AgentEvent::CompactionStarted { .. } => {
                self.activity = "compacting the history".into();
            }
            AgentEvent::CompactionFailed { detail, .. } => {
                self.say(
                    format!("⟲ compaction failed: {}", clean_line(&detail)),
                    Tone::Dim,
                );
            }
            AgentEvent::MessageStart { .. } => {
                self.joined = None;
                let lines = self.transcript.next_step();
                self.print(lines);
                self.activity = "writing".into();
            }
            AgentEvent::MessageDelta { item_id, delta, .. } => {
                self.joined = None;
                self.streamed.insert(item_id);
                let lines = self.transcript.message_delta(&delta);
                self.print(lines);
            }
            AgentEvent::MessageEnd { item_id, text, .. } => {
                self.joined = None;
                let unstreamed = !self.streamed.remove(&item_id) && !text.is_empty();
                let lines = self
                    .transcript
                    .message_end(unstreamed.then_some(text.as_str()));
                self.print(lines);
            }
            AgentEvent::ReasoningDelta { delta, .. } => {
                self.activity = "reasoning".into();
                if self.opts.reasoning {
                    let lines = self.transcript.reasoning_delta(&delta);
                    self.print(lines);
                }
            }
            AgentEvent::ToolCallStarted {
                call_id,
                tool_name,
                args,
                ..
            } => {
                let lines = self.transcript.tool_started(&call_id, &tool_name, &args);
                self.print(lines);
                self.activity = format!("running {}", clean_line(&tool_name));
            }
            AgentEvent::ToolCallFinished {
                call_id,
                tool_name,
                result,
                is_error,
                duration_ms,
                details,
                ..
            } => {
                let lines = self.transcript.tool_finished(
                    &call_id,
                    &tool_name,
                    &result,
                    is_error,
                    Some(duration_ms),
                    details,
                );
                self.print(lines);
                self.activity = "thinking".into();
            }
            AgentEvent::ToolJudged {
                tool_name,
                decision,
                ..
            } => {
                self.say(
                    format!(
                        "⚖ {} {:?}: {}",
                        clean_line(&tool_name),
                        decision.verdict,
                        clean_line(&decision.reason)
                    ),
                    Tone::Dim,
                );
            }
            AgentEvent::Retrying {
                attempt, reason, ..
            } => {
                self.say(
                    format!("↻ retrying (attempt {attempt}): {}", clean_line(&reason)),
                    Tone::Dim,
                );
            }
            AgentEvent::StreamReset { reason, .. } => {
                self.transcript.reset_stream();
                self.say(
                    format!("↻ the reply restarted: {}", clean_line(&reason)),
                    Tone::Dim,
                );
            }
            AgentEvent::Compaction { reason, .. } => {
                self.say(
                    format!("⟲ compacted the history ({reason:?})").to_lowercase(),
                    Tone::Dim,
                );
            }
            AgentEvent::SubagentProgress {
                subagent_id,
                status,
                ..
            } => self.say(
                format!(
                    "  ↳ subagent {} {}",
                    clean_line(&subagent_id),
                    clean_line(&status)
                ),
                Tone::Dim,
            ),
            AgentEvent::Suspended {
                turn_id,
                interaction,
            } => {
                self.settle(&turn_id);
                self.await_answer(interaction);
            }
            AgentEvent::TurnFinished {
                turn_id, outcome, ..
            } => {
                self.finished.insert(turn_id.clone());
                self.last_finished = Some(turn_id.clone());
                self.settle(&turn_id);
                self.editor.files_changed();
                self.show_missed_reply().await;
                let lines = self.transcript.end_turn(false);
                self.print(lines);
                match outcome {
                    TurnOutcome::Failed {
                        code: FailureCode::RecoveryRequired,
                        ..
                    } => self.show_recovery(),
                    TurnOutcome::Failed {
                        code: FailureCode::Cancelled,
                        detail,
                        ..
                    } if self.opts.output == Output::Full
                        && detail.starts_with("turn cancelled: ") =>
                    {
                        self.say("✗ interrupted", Tone::Notice);
                    }
                    TurnOutcome::Failed { code, detail, .. } => {
                        self.say(format!("✗ {code:?}: {}", clean_line(&detail)), Tone::Error)
                    }
                    TurnOutcome::GateFailed {
                        last_draft,
                        diagnostics,
                        ..
                    } => {
                        self.say(
                            format!(
                                "✗ the reply failed its checks: {}",
                                clean_line(&diagnostics)
                            ),
                            Tone::Error,
                        );
                        let draft = match &last_draft {
                            Value::Null => String::new(),
                            Value::String(text) => text.clone(),
                            other => serde_json::to_string(other).unwrap_or_default(),
                        };
                        let draft = clean(&draft);
                        for line in draft.trim_end().lines() {
                            self.say(format!("  draft: {}", clean_line(line)), Tone::Dim);
                        }
                    }
                    _ => {}
                }
                self.show_turn_summary().await;
            }
            AgentEvent::Gap {
                channel: GapChannel::Delta,
                ..
            } => {}
            AgentEvent::Gap { missed, .. } => {
                self.say(format!("(missed {missed} events)"), Tone::Dim);
                self.resync().await;
            }
            AgentEvent::TurnsUndone { report } => self.show_head_move("undid", &report),
            AgentEvent::TurnsRedone { report } => self.show_head_move("redid", &report),
            AgentEvent::InteractionAnswered {
                turn_id,
                interaction_id,
                approved,
                answers,
                by,
                ..
            } => {
                if matches!(&self.mode, Mode::Approve(i, _) if i.interaction_id == interaction_id) {
                    self.set_mode(Mode::Normal);
                }
                let answered = answers.is_some();
                if let Some(call_id) = self.waiting.remove(&interaction_id)
                    && !approved
                    && !answered
                {
                    let lines = self.transcript.tool_refused(&call_id);
                    self.print(lines);
                }
                self.track(turn_id);
                if let Some(by) = by
                    && Some(by.as_str()) != self.own_label()
                {
                    let verdict = match (answered, approved) {
                        (true, _) => "answered",
                        (false, true) => "approved",
                        (false, false) => "refused",
                    };
                    let by = crate::identity::sender_name(&by, self.own_label());
                    self.say(format!("✓ {verdict} by {by}"), Tone::Notice);
                }
            }
            AgentEvent::UserMessage {
                text,
                attachments,
                source,
                steer,
                ..
            } => {
                let who = match source {
                    MessageSource::Host { by: Some(by), .. }
                    | MessageSource::Client { by: Some(by), .. }
                        if Some(by.as_str()) == self.own_label() =>
                    {
                        return;
                    }
                    MessageSource::Host { by: Some(by), .. }
                    | MessageSource::Client { by: Some(by), .. } => {
                        crate::identity::sender_name(&by, self.own_label())
                    }
                    MessageSource::Host { by: None, .. } => "the host".into(),
                    MessageSource::Client { by: None, .. } => "a client".into(),
                    MessageSource::Schedule => "a schedule".into(),
                    MessageSource::Proactive => "a proactive check".into(),
                    MessageSource::Agent { from } => from,
                };
                if steer {
                    let lines = self.transcript.steer(&text, Some(&who));
                    self.print(lines);
                    return;
                }
                let names: Vec<String> = attachments
                    .iter()
                    .map(|a| {
                        a.filename
                            .clone()
                            .or_else(|| a.media_type.clone())
                            .unwrap_or_else(|| a.kind.clone())
                    })
                    .collect();
                let lines = self.transcript.user(&text, &names, Some(&who));
                self.print(lines);
            }
            AgentEvent::PermissionModeChanged { mode } => {
                let plan = mode == PermissionMode::Plan;
                if plan != self.plan {
                    self.say(
                        if plan {
                            "plan mode on"
                        } else {
                            "plan mode off"
                        },
                        Tone::Dim,
                    );
                }
                self.set_plan(plan);
                self.status.mode = Some(mode);
                self.sync_completions();
            }
            AgentEvent::FileSent {
                filename,
                artifact_id,
                byte_len,
                caption,
                ..
            } => {
                let extra = caption
                    .map(|c| format!(" — {}", clean_line(&c)))
                    .unwrap_or_default();
                self.say(
                    format!(
                        "sent {} ({byte_len} bytes, artifact {artifact_id}){extra}",
                        clean_line(&filename)
                    ),
                    Tone::Notice,
                );
            }
        }
    }

    pub(super) async fn on_done(&mut self, done: Done) {
        match done {
            Done::Turn(turn_id) => self.track(turn_id),
            Done::Answered => {}
            Done::Prepared(unavailable) => {
                self.unavailable = unavailable;
                self.load_model_status().await;
            }
            Done::Failed(error) => self.say(format!("✗ {}", clean_line(&error)), Tone::Error),
            Done::Command(outcome) => self.on_outcome(outcome).await,
            Done::Explain(_interaction, rule) => {
                self.print(vec![approval_explain_rule(rule.as_deref())]);
            }
            Done::Confirm(Some((name, args)), required) => {
                let view = confirm_view(required.dialog, &required.confirm_option);
                let mut lines = view.header();
                if self.opts.output == Output::Plain {
                    lines.extend(view.question_lines(false));
                }
                self.print(lines);
                self.set_mode(Mode::Confirm {
                    name,
                    args,
                    confirm_option: required.confirm_option,
                    view,
                });
            }
            Done::Confirm(None, required) => self.say(
                format!(
                    "✗ {} needs a confirmation",
                    clean_line(&required.dialog.title)
                ),
                Tone::Error,
            ),
            Done::RestorePlan(Ok(Some(plan)))
                if !plan.changes.is_empty() || !plan.conflicts.is_empty() =>
            {
                for (text, warning) in restore_plan_lines(&plan) {
                    self.say(text, if warning { Tone::Notice } else { Tone::Dim });
                }
                self.set_mode(Mode::ConfirmRestore(plan));
            }
            Done::RestorePlan(Ok(Some(plan))) if !plan.skipped.is_empty() => {
                for line in skipped_lines(&plan) {
                    self.say(line, Tone::Notice);
                }
            }
            Done::RestorePlan(Ok(_)) => {}
            Done::RestorePlan(Err(e)) => self.say(
                format!("files not checked: {}", clean_line(&e)),
                Tone::Notice,
            ),
            Done::Restored(Ok(None)) => self.say("✗ restore: no checkpoint", Tone::Error),
            Done::Restored(Ok(Some(plan))) => {
                for (text, warning) in restored_lines(&plan) {
                    self.say(text, if warning { Tone::Notice } else { Tone::Dim });
                }
            }
            Done::Restored(Err(e)) => {
                self.say(format!("✗ restore: {}", clean_line(&e)), Tone::Error)
            }
        }
        if !self.busy() {
            self.activity.clear();
        }
    }

    pub(super) async fn on_outcome(&mut self, outcome: CommandOutcome) {
        let tone = if outcome.is_error {
            Tone::Error
        } else {
            Tone::Dim
        };
        let action = command_spec(&outcome.name).and_then(|spec| spec.outcome);
        let refresh_models = matches!(outcome.name.as_str(), "model" | "effort");
        match action {
            Some(OutcomeAction::Export) if !outcome.is_error => {
                let key = self
                    .session
                    .as_ref()
                    .map(|s| s.instance_id().key.clone())
                    .unwrap_or_default();
                let dir = std::env::current_dir().unwrap_or_default();
                let stamp = borril_runtime::time::now_epoch_ms();
                match write_export(&dir, &key, stamp, &outcome.result) {
                    Ok(None) => self.say(
                        format!(
                            "nothing is stored for {} yet; nothing to export",
                            clean_line(&key)
                        ),
                        Tone::Dim,
                    ),
                    Ok(Some(path)) => self.say(
                        format!("exported to {}", clean_line(&path.display().to_string())),
                        Tone::Dim,
                    ),
                    Err(e) => self.say(format!("export: {e}"), Tone::Error),
                }
            }
            Some(OutcomeAction::HeadMove) if !outcome.is_error => {
                if self.commands.iter().any(|c| c.name == "checkpoints")
                    && let Some(session) = self.session.clone()
                    && let Some(target) = restore_target(&outcome.name, &outcome.result)
                {
                    self.queue_job(Job::PlanRestore(session, target));
                }
            }
            Some(OutcomeAction::Checkpoints) if !outcome.is_error => {
                for line in checkpoint_lines(&outcome.result) {
                    self.say(line, Tone::Dim);
                }
            }
            Some(OutcomeAction::Model) if !outcome.is_error => {
                for (text, notice) in model_lines(&outcome.result, &self.prices) {
                    self.say(text, if notice { Tone::Notice } else { Tone::Dim });
                }
                if outcome.result.get("allowed").is_some() {
                    self.say_unavailable();
                }
                if let Some(Ok(model)) = outcome
                    .result
                    .get("current")
                    .map(|m| serde_json::from_value(m.clone()))
                {
                    self.status.model = Some(model);
                }
            }
            Some(OutcomeAction::Compact) => {
                let status = outcome
                    .result
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("done");
                self.say(format!("⟲ compact: {}", clean_line(status)), tone);
                self.show_turn_summary().await;
            }
            Some(OutcomeAction::Fresh) if !outcome.is_error => {
                self.transcript.reset();
                self.status.context = None;
                self.status.total_usd = 0.0;
                self.status.turn_usd = None;
                self.last_finished = None;
                self.meter = Meter::default();
                let _ = self.screen.clear();
                self.say(
                    "new chat · the agent keeps its memory and notebook · /clear all erases them",
                    tone,
                );
            }
            Some(OutcomeAction::Clear) if !outcome.is_error => {
                self.reload_after_clear().await;
                let _ = self.screen.clear();
                let history_result = self
                    .history_path
                    .as_ref()
                    .map(|path| (path, crate::input_history::remove_file(path)));
                self.editor.clear_history();
                match history_result {
                    Some((path, Err(e))) => self.say(
                        format!(
                            "✗ removed {}'s conversation and memory, but could not remove saved \
                             input history {}: {}",
                            clean_line(&self.user()),
                            path.display(),
                            clean_line(&e.to_string())
                        ),
                        Tone::Error,
                    ),
                    _ => self.say(
                        format!(
                            "cleared {}'s conversation and memory; the agent continues empty",
                            clean_line(&self.user())
                        ),
                        tone,
                    ),
                }
            }
            Some(OutcomeAction::Clear) => {
                self.say(format!("clear: {}", compact_json(&outcome.result)), tone)
            }
            _ => {
                if !outcome.result.is_null() {
                    let text = match &outcome.result {
                        Value::String(s) => s.clone(),
                        other => serde_json::to_string_pretty(other).unwrap_or_default(),
                    };
                    self.report(
                        clean(&text)
                            .lines()
                            .map(|l| Line::new(l.to_string(), tone))
                            .collect(),
                    );
                }
            }
        }
        if refresh_models {
            self.load_model_status().await;
        } else {
            self.sync_completions();
        }
        self.reload_commands().await;
    }
}
