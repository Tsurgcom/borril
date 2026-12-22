//! What the input is for right now: a message, or the answer to a question that waits.

use super::approval::{approval_prompt, is_plan_approval};
use super::options::TrustPrompt;
use super::reports::restore_prompt;
use super::{PROMPT, Ui};
use crate::dialog::DialogView;
use crate::sanitize::clean_line;
use crate::screen::Output;
use borril_kernel::{ASK_USER_KIND, PendingInteraction};
use borril_runtime::RestorePlan;
use serde_json::Value;
use std::io::Write;
use std::time::Instant;

pub(super) enum Mode {
    Normal,
    Approve(PendingInteraction, Option<DialogView>),
    Confirm {
        name: String,
        args: Value,
        confirm_option: String,
        view: DialogView,
    },
    ConfirmDelete,
    ConfirmRestore(RestorePlan),
    Trust(TrustPrompt, DialogView),
    Recover,
}

impl<W: Write> Ui<W> {
    pub(super) fn prompt(&self) -> String {
        let selector = self.opts.output != Output::Plain;
        match &self.mode {
            Mode::Normal if self.plan => format!("plan {PROMPT}"),
            Mode::Normal => PROMPT.to_string(),
            Mode::Approve(interaction, Some(view)) if interaction.kind == ASK_USER_KIND => {
                view.prompt(selector).replace(" › ", " · Esc declines › ")
            }
            Mode::Approve(interaction, Some(_)) => approval_prompt(interaction, selector),
            Mode::Approve(interaction, None) => {
                if is_plan_approval(interaction) {
                    "approve plan? y / n [feedback] › ".to_string()
                } else {
                    "approve? y / n [reason] / a / e › ".to_string()
                }
            }
            Mode::Confirm { view, .. } | Mode::Trust(_, view) => view.prompt(selector),
            Mode::ConfirmDelete => format!(
                "clear this agent's conversation and memory for {}? [y/N] › ",
                clean_line(&self.user())
            ),
            Mode::ConfirmRestore(plan) => restore_prompt(plan),
            Mode::Recover => {
                "continue the interrupted turn? [c]ontinue / [d]ismiss, or type a message › "
                    .to_string()
            }
        }
    }

    pub(super) fn set_mode(&mut self, mode: Mode) {
        let was_modal = !matches!(self.mode, Mode::Normal);
        let modal = !matches!(mode, Mode::Normal);
        if modal && !was_modal {
            let draft = self.editor.text();
            self.interrupted = (!draft.is_empty()).then(Instant::now);
            self.dialog_draft = Some(draft);
            self.editor.set_text("");
        } else if modal && was_modal {
            self.editor.set_text("");
        } else if !modal && was_modal {
            self.restore_draft();
        }
        self.editor
            .set_modal(!matches!(mode, Mode::Normal | Mode::Recover));
        self.mode = mode;
    }

    pub(super) fn take_mode(&mut self) -> Mode {
        let modal = !matches!(self.mode, Mode::Normal);
        let mode = std::mem::replace(&mut self.mode, Mode::Normal);
        if modal {
            self.restore_draft();
        }
        self.editor.set_modal(false);
        mode
    }

    fn restore_draft(&mut self) {
        let draft = self.dialog_draft.take();
        self.editor.set_modal(false);
        self.editor.set_text(draft.as_deref().unwrap_or(""));
        self.sync_completions();
    }
}
