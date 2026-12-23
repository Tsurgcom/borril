mod approvals;
mod conversation;
mod dialogs;
mod input;
mod opening;
mod reports;
mod selectors;

use super::approval::{
    ApprovalWord, Decision, approval_choices, approval_explain_lines, approval_lines,
    approval_prompt, approval_view, approval_word, confirm_view, parse_approval_mode,
};
use super::files::write_export;
use super::help::help_lines;
use super::input::{ScrollKey, scroll_key};
use super::jobs::{Done, Job, repeat_of, run_job};
use super::live::busy_line_for;
use super::menu::menu_block;
use super::mode::Mode;
use super::reports::{
    checkpoint_lines, effort_choices, head_move_lines, model_lines, restore_answer,
    restore_plan_lines, restore_prompt, restore_target, restored_lines,
};
use super::{AcceptEdits, HandOff, TrustPrompt, Ui, UiOptions};
use crate::dialog::{ApprovalSubmission, Step};
use crate::editor::{Action, Editor, Menu, MenuItem, MenuKind};
use crate::screen::{Line, Output, Screen, Tone};
use crate::theme::{Style, Theme};
use borril_kernel::{
    ASK_USER_KIND, ApprovalChoice, Dialog, DialogAnswer, DialogOption, DialogQuestion,
    OnSteerPolicy, PendingInteraction, PermissionMode, approval_choice,
};
use borril_runtime::{
    CommandInfo, CommandKind, CommandOutcome, CommandSource, FileChangeKind, RestorePlan,
};
use serde_json::json;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use unicode_width::UnicodeWidthStr;

fn plan_approval() -> PendingInteraction {
    PendingInteraction {
        interaction_id: "plan_p1".into(),
        kind: borril_runtime::PLAN_APPROVAL_KIND.into(),
        prompt: "Approve this plan and leave plan mode?".into(),
        payload: json!({ "plan": "1. Edit main.rs\n2. Run the tests" }),
        on_steer: OnSteerPolicy::Keep,
    }
}

fn tool_approval(args: serde_json::Value) -> PendingInteraction {
    PendingInteraction {
        interaction_id: "i1".into(),
        kind: "tool_approval".into(),
        prompt: "Approve edit?".into(),
        payload: json!({ "tool_name": "edit", "call_id": "c1", "args": args }),
        on_steer: OnSteerPolicy::Keep,
    }
}

fn ask_interaction(dialog: Dialog) -> PendingInteraction {
    PendingInteraction {
        interaction_id: dialog.id.clone(),
        kind: ASK_USER_KIND.into(),
        prompt: dialog.title.clone(),
        payload: json!({ "dialog": dialog }),
        on_steer: OnSteerPolicy::Keep,
    }
}

fn trust_dialog() -> Dialog {
    Dialog {
        id: "trust_hooks_test".into(),
        title: "Run this project's hooks?".into(),
        body: "echo ran >> hook-ran".into(),
        questions: vec![DialogQuestion {
            id: "trust".into(),
            text: "Trust these hooks? Any change to them or the files they name asks again.".into(),
            options: vec![
                DialogOption {
                    id: "skip".into(),
                    label: "Skip them".into(),
                    description: None,
                },
                DialogOption {
                    id: "trust".into(),
                    label: "Trust and run them".into(),
                    description: None,
                },
            ],
            multi_select: false,
            allow_free_text: false,
            recommended: Some("skip".into()),
        }],
    }
}

fn trust_prompt(
    dialog: Dialog,
    trusted: Arc<std::sync::atomic::AtomicBool>,
    answered: Arc<std::sync::atomic::AtomicBool>,
) -> TrustPrompt {
    TrustPrompt {
        dialog,
        confirm_option: "trust".into(),
        trusted,
        on_answer: Arc::new(move |_| {
            answered.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }),
    }
}

fn simple_question(
    id: &str,
    text: &str,
    options: &[(&str, &str)],
    multi_select: bool,
    allow_free_text: bool,
) -> DialogQuestion {
    DialogQuestion {
        id: id.into(),
        text: text.into(),
        options: options
            .iter()
            .map(|(id, label)| DialogOption {
                id: (*id).into(),
                label: (*label).into(),
                description: None,
            })
            .collect(),
        multi_select,
        allow_free_text,
        recommended: None,
    }
}

fn approval_answer(view: &crate::dialog::DialogView, line: &str) -> DialogAnswer {
    match view.approval_answer(line) {
        Ok(ApprovalSubmission::Answer(answer)) => answer,
        other => panic!("expected an answer, got {other:?}"),
    }
}

fn approval_of(tool: &str, args: serde_json::Value) -> PendingInteraction {
    PendingInteraction {
        interaction_id: "i1".into(),
        kind: "tool_approval".into(),
        prompt: format!("Approve tool '{tool}'?"),
        payload: json!({ "tool_name": tool, "call_id": "c1", "args": args }),
        on_steer: OnSteerPolicy::Keep,
    }
}

fn plan(changes: &[(&str, FileChangeKind)], conflicts: &[&str]) -> RestorePlan {
    RestorePlan {
        target: borril_runtime::CheckpointTarget::before("t1"),
        changes: changes
            .iter()
            .map(|(path, kind)| borril_runtime::FileChange {
                path: (*path).into(),
                kind: *kind,
            })
            .collect(),
        conflicts: conflicts.iter().map(|p| (*p).into()).collect(),
        skipped: Vec::new(),
        applied: false,
    }
}

fn command(name: &str, description: &str, kind: CommandKind) -> CommandInfo {
    CommandInfo {
        name: name.into(),
        description: description.into(),
        kind,
        source: CommandSource::Builtin,
        plugin: None,
        args_schema: json!({ "type": "object", "properties": {} }),
        arg_hint: None,
    }
}

#[derive(Clone, Default)]
struct SharedWriter(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for SharedWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl SharedWriter {
    /// What was written, without the sequences that set colours and attributes.
    fn text(&self) -> String {
        let written = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();
        let mut parts = written.split("\u{1b}[");
        let mut text = parts.next().unwrap_or_default().to_string();
        for part in parts {
            let digits = part.trim_start_matches(|c: char| c.is_ascii_digit() || c == ';');
            match digits.strip_prefix('m') {
                Some(rest) => text.push_str(rest),
                None => {
                    text.push_str("\u{1b}[");
                    text.push_str(part);
                }
            }
        }
        text
    }
}

/// A runtime with the agent `chat` on a scripted provider that never answers.
async fn chat_runtime() -> borril_runtime::BorrilRuntime {
    borril_runtime::BorrilRuntime::builder()
        .provider(Arc::new(borril_providers::ScriptedProvider::new(
            "mock",
            Vec::new(),
        )))
        .agent(borril_runtime::AgentDef::new("chat").model("mock/demo"))
        .build()
        .await
        .unwrap()
}

fn ada(writable: bool) -> crate::identity::Who {
    crate::identity::Who {
        user: "ada".into(),
        source: "test".into(),
        writable,
        foreign: false,
    }
}

fn ready(runtime: &borril_runtime::BorrilRuntime, writable: bool) -> super::Ready {
    super::Ready {
        backend: crate::link::Backend::Local(runtime.clone()),
        clients: Default::default(),
        template_id: "chat".into(),
        who: ada(writable),
        db: ":memory:".into(),
    }
}

fn test_ui(output: Output, rows: usize) -> (Ui<SharedWriter>, SharedWriter) {
    let (ui, writer, _) = test_ui_with_jobs(output, rows);
    (ui, writer)
}

fn test_ui_with_jobs(
    output: Output,
    rows: usize,
) -> (
    Ui<SharedWriter>,
    SharedWriter,
    tokio::sync::mpsc::UnboundedReceiver<Job>,
) {
    let writer = SharedWriter::default();
    let screen = Screen::new(writer.clone(), 80, rows, output, Theme::default());
    let (jobs, jobs_rx) = tokio::sync::mpsc::unbounded_channel::<Job>();
    let (files, _) = tokio::sync::mpsc::unbounded_channel::<Vec<String>>();
    let (notes, _) = tokio::sync::mpsc::unbounded_channel::<Vec<String>>();
    let opts = UiOptions {
        reasoning: false,
        tools: false,
        output,
        theme: Theme::default(),
        label: String::new(),
        notices: Vec::new(),
        mode_name: None,
        trust: None,
        project_root: None,
        accept_edits: None,
        secrets: crate::mention::SecretFiles::default(),
        hand_off: HandOff::new(),
        opened: super::Opened::default(),
        draft: super::Draft::default(),
        capabilities: crate::terminfo::Capabilities::default(),
        tmux: false,
        shell_keys: crate::shell_keys::ShellKeys::default(),
    };
    let mut ui = Ui::new(screen, opts, jobs, files, notes);
    ui.editor.set_menu_rows(rows.saturating_sub(4));
    (ui, writer, jobs_rx)
}
