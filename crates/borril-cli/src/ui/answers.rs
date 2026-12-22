//! Showing a question that waits and taking its answer from keys or a typed line.

use super::Ui;
use super::approval::{
    Decision, approval_explain_args, approval_explain_lines, approval_lines_inner, approval_view,
    before_answer, confirm_view, is_plan_approval, tool_name,
};
use super::jobs::Job;
use super::mode::Mode;
use super::options::TrustPrompt;
use crate::dialog::{ApprovalSubmission, DialogView, Step};
use crate::editor::Action;
use crate::sanitize::clean_line;
use crate::screen::{Line, Output, Tone};
use borril_kernel::{ASK_USER_KIND, DialogAnswer, PendingInteraction, is_approval_kind};
use serde_json::Value;
use std::io::Write;
use std::time::Duration;

const TYPING_GRACE: Duration = Duration::from_millis(700);

impl<W: Write> Ui<W> {
    fn mark_waiting(&mut self, interaction: &PendingInteraction) -> Vec<Line> {
        match (
            interaction.payload.get("call_id").and_then(Value::as_str),
            tool_name(interaction),
        ) {
            (Some(call_id), Some(name)) => {
                self.waiting
                    .insert(interaction.interaction_id.clone(), call_id.to_string());
                self.transcript.tool_waiting(
                    call_id,
                    &name,
                    interaction.payload.get("args").unwrap_or(&Value::Null),
                )
            }
            _ => self.transcript.flush(),
        }
    }

    pub(super) fn await_answer(&mut self, interaction: PendingInteraction) {
        let lines = self.mark_waiting(&interaction);
        self.print(lines);
        let view = approval_view(&interaction);
        let lines = match &view {
            Some(view) if interaction.kind == ASK_USER_KIND => view.header(),
            _ => approval_lines_inner(
                &interaction,
                self.writable(),
                self.opts.project_root.as_deref(),
                self.transcript.highlighter(),
            ),
        };
        self.report(lines);
        if let Some(view) = &view {
            let approval = is_approval_kind(&interaction.kind);
            if !self.writable() {
                let lines = if approval {
                    view.option_lines(false)
                } else {
                    view.all_question_lines(false)
                };
                self.print(lines);
            } else if self.opts.output == Output::Plain {
                let lines = if approval {
                    view.option_lines(false)
                } else {
                    view.question_lines(false)
                };
                self.print(lines);
            }
        }
        if self.writable() {
            self.set_mode(Mode::Approve(interaction, view));
        }
    }

    /// Declines the question the model asked, telling it why when `reason` says.
    pub(super) fn decline_question(&mut self, reason: Option<&str>) {
        let Mode::Approve(interaction, _) = self.take_mode() else {
            return;
        };
        let reason = reason
            .filter(|r| !r.is_empty())
            .unwrap_or("declined by user")
            .to_string();
        self.say(format!("  ✗ declined: {}", clean_line(&reason)), Tone::Dim);
        if let Some(session) = self.session.clone() {
            self.queue_job(Job::Resume(session, interaction, Decision::Reject(reason)));
        }
    }

    pub(super) fn dialog_view(&self) -> Option<&DialogView> {
        match &self.mode {
            Mode::Approve(_, view) => view.as_ref(),
            Mode::Confirm { view, .. } | Mode::Trust(_, view) => Some(view),
            _ => None,
        }
    }

    /// Takes an empty Enter for confirmations and recovery, and in rich output the arrow
    /// keys and Space for a waiting dialog when the input is empty, so the highlight moves
    /// instead of the history. Approvals and confirmations start on the declining option, so
    /// Enter alone never approves or applies anything. An Enter meant for a draft that the
    /// question just interrupted does nothing.
    pub(super) fn dialog_key(&mut self, key: crossterm::event::KeyEvent) -> Option<Action> {
        use crossterm::event::{KeyCode, KeyModifiers};
        if !self.editor.text().is_empty() {
            return None;
        }
        let unmodified_enter = key.code == KeyCode::Enter && key.modifiers == KeyModifiers::NONE;
        if unmodified_enter
            && !matches!(self.mode, Mode::Normal)
            && self
                .interrupted
                .is_some_and(|at| at.elapsed() < TYPING_GRACE)
        {
            return Some(Action::None);
        }
        if unmodified_enter
            && matches!(
                self.mode,
                Mode::ConfirmDelete | Mode::ConfirmRestore(_) | Mode::Recover
            )
        {
            return Some(Action::Submit(String::new()));
        }
        if self.opts.output == Output::Plain {
            return None;
        }
        if unmodified_enter && self.dialog_view().is_some() {
            return Some(Action::Submit(String::new()));
        }
        let view = match &mut self.mode {
            Mode::Approve(_, Some(view)) => view,
            Mode::Confirm { view, .. } | Mode::Trust(_, view) => view,
            _ => return None,
        };
        match key.code {
            KeyCode::Up | KeyCode::Down => {
                view.move_cursor(key.code == KeyCode::Down);
                Some(Action::None)
            }
            KeyCode::Char(' ') if view.multi_select() => {
                view.toggle();
                Some(Action::None)
            }
            _ => None,
        }
    }

    /// Answers the waiting dialog with a typed line, or the highlight when it is empty.
    /// Returns the answers once every question is answered.
    pub(super) fn answer_line(&mut self, line: &str) -> Option<Vec<DialogAnswer>> {
        let plain = self.opts.output == Output::Plain;
        let view = match &mut self.mode {
            Mode::Approve(_, Some(view)) => view,
            Mode::Confirm { view, .. } | Mode::Trust(_, view) => view,
            _ => return None,
        };
        let before = view.clone();
        match view.submit(line) {
            Ok(Step::Next) => {
                let mut lines = Vec::new();
                if let Some(last) = before_answer(&before, view) {
                    lines.push(before.answered_line(&last));
                }
                if plain {
                    lines.extend(view.question_lines(false));
                }
                self.print(lines);
                None
            }
            Ok(Step::Done(answers)) => {
                if let Some(last) = answers.last() {
                    let line = before.answered_line(last);
                    self.print(vec![line]);
                }
                Some(answers)
            }
            Err(hint) => {
                self.say(hint, Tone::Notice);
                None
            }
        }
    }

    pub(super) fn explain_approval(&mut self, interaction: &PendingInteraction) {
        if is_plan_approval(interaction) {
            self.say(
                "the plan is already shown above; answer y, n [feedback], 1 or 2",
                Tone::Notice,
            );
            return;
        }
        match self.session.clone() {
            Some(session) => {
                self.print(approval_explain_args(interaction));
                self.queue_job(Job::Explain(session, interaction.clone()));
            }
            None => self.print(approval_explain_lines(interaction, None)),
        }
    }

    pub(super) async fn answer_approval(&mut self, line: &str) {
        let (interaction, submission, answered) = {
            let Mode::Approve(interaction, Some(view)) = &self.mode else {
                return;
            };
            let submission = view.approval_answer(line);
            let answered = match &submission {
                Ok(ApprovalSubmission::Answer(answer)) => Some(view.answered_line(answer)),
                _ => None,
            };
            (interaction.clone(), submission, answered)
        };
        match submission {
            Ok(ApprovalSubmission::Explain) => self.explain_approval(&interaction),
            Ok(ApprovalSubmission::Answer(answer)) => {
                if let Some(line) = answered {
                    self.print(vec![line]);
                }
                let Mode::Approve(_, _) = self.take_mode() else {
                    return;
                };
                if let Some(session) = self.session.clone() {
                    self.queue_job(Job::Answer(session, interaction, vec![answer]));
                }
            }
            Err(hint) => self.say(hint, Tone::Notice),
        }
    }

    pub(super) fn show_trust(&mut self, prompt: TrustPrompt) {
        if !self.writable() {
            return;
        }
        let view = confirm_view(prompt.dialog.clone(), &prompt.confirm_option);
        let mut lines = view.header();
        if self.opts.output == Output::Plain {
            lines.extend(view.question_lines(false));
        }
        self.print(lines);
        self.set_mode(Mode::Trust(prompt, view));
    }
}
