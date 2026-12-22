//! How a pending approval reads: the call and its change, the prompt, and the words that
//! answer it.

use crate::dialog::{DialogView, check_answer_text};
use crate::diff::{self, DiffCode};
use crate::highlight::Highlighter;
use crate::markdown::Markdown;
use crate::preview::file_preview;
use crate::sanitize::{clean_line, truncate, visible, visible_line};
use crate::screen::{Line, Span, Tone};
use crate::theme::{Hue, Style};
use crate::transcript::{KEY_ARG_CHARS, key_arg_text};
use borril_kernel::{
    Dialog, DialogAnswer, PendingInteraction, PermissionMode, REJECT_OPTION, interaction_dialog,
    is_approval_kind,
};
use serde_json::Value;
use std::path::Path;

const APPROVAL_DIFF_LINES: usize = 40;
const APPROVAL_ARG_LINES: usize = 12;

/// An answer to a suspended turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Run the call once.
    Approve,
    /// Run the call, and add the rule the runtime suggests for it to the conversation, such
    /// as `bash(git status*)`, so matching calls run without asking. A call no rule describes
    /// safely, such as a compound shell command, runs once.
    ApproveAlways,
    /// Refuse, telling the model why.
    Reject(String),
}

pub(super) fn is_plan_approval(interaction: &PendingInteraction) -> bool {
    interaction.kind == borril_runtime::PLAN_APPROVAL_KIND
}

pub(super) fn tool_name(interaction: &PendingInteraction) -> Option<String> {
    interaction
        .payload
        .get("tool_name")
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn indent(lines: Vec<Line>, by: &str) -> Vec<Line> {
    lines
        .into_iter()
        .map(|line| line.led_by(Span::new(by, Style::default())))
        .collect()
}

/// Describes a pending approval: the question, the tool with its key argument, and the
/// change for an edit or the arguments otherwise. A plan is rendered as Markdown.
///
/// `root` is the project the coding tools resolve paths in, when known: an edit's target is
/// then shown against it, and the file is read to show the lines a call replaces.
pub fn approval_lines(interaction: &PendingInteraction, root: Option<&Path>) -> Vec<Line> {
    approval_lines_inner(interaction, true, root, None)
}

pub(super) fn approval_lines_inner(
    interaction: &PendingInteraction,
    expand: bool,
    root: Option<&Path>,
    highlighter: Option<&Highlighter>,
) -> Vec<Line> {
    let question = format!("? {}", clean_line(&interaction.prompt));
    let mut lines = vec![Line::new(question, Tone::Notice).prose(2)];
    if is_plan_approval(interaction) {
        let plan = interaction
            .payload
            .get("plan")
            .and_then(Value::as_str)
            .unwrap_or_default();
        lines.extend(indent(Markdown::render(plan, None), "  "));
        return lines;
    }
    let Some(name) = tool_name(interaction) else {
        return lines;
    };
    let args = interaction
        .payload
        .get("args")
        .cloned()
        .unwrap_or(Value::Null);
    let mut header = vec![
        Span::new("  ⏺ ", Style::hue(Hue::Warn)),
        Span::new(clean_line(&name), Style::hue(Hue::Tool).bold()),
    ];
    if let Some(preview) = file_preview(&name, &args, root) {
        header.push(Span::new(format!(" {}", preview.path), Style::default()));
        if preview.outside {
            header.push(Span::new(
                " · outside the project",
                Style::hue(Hue::Warn).bold(),
            ));
        }
        lines.push(Line::styled(header));
        for note in &preview.notes {
            lines.push(Line::new(format!("    {note}"), Tone::Notice).prose(4));
        }
        for extra in &preview.extra {
            lines.push(Line::new(format!("    {extra}"), Tone::Dim));
        }
        let code = DiffCode::new(highlighter, &preview.path);
        let change = diff::render_rows(preview.rows, code, APPROVAL_DIFF_LINES, "");
        lines.extend(indent(change, "    "));
        return lines;
    }
    if let Some(key) = key_arg_text(&args) {
        let key = truncate(&visible_line(&key), KEY_ARG_CHARS);
        header.push(Span::new(format!(" {key}"), Style::default()));
    }
    lines.push(Line::styled(header));
    let pretty = serde_json::to_string_pretty(&args).unwrap_or_default();
    let all: Vec<String> = visible(&pretty).lines().map(str::to_string).collect();
    let limit = if expand {
        APPROVAL_ARG_LINES
    } else {
        all.len()
    };
    for line in all.iter().take(limit) {
        lines.push(Line::new(format!("    {line}"), Tone::Dim));
    }
    if expand && all.len() > APPROVAL_ARG_LINES {
        let hidden = all.len() - APPROVAL_ARG_LINES;
        let noun = if hidden == 1 { "line" } else { "lines" };
        lines.push(Line::new(
            format!("    … {hidden} more {noun} · e shows them"),
            Tone::Dim,
        ));
    }
    lines
}

pub(super) fn approval_view(interaction: &PendingInteraction) -> Option<DialogView> {
    let dialog = interaction_dialog(interaction)?;
    Some(if is_approval_kind(&interaction.kind) {
        DialogView::with_choice(dialog, REJECT_OPTION)
    } else {
        DialogView::new(dialog)
    })
}

pub(super) fn confirm_view(dialog: Dialog, confirm_option: &str) -> DialogView {
    let cancel = dialog.questions.first().and_then(|q| {
        q.options
            .iter()
            .find(|o| o.id != confirm_option)
            .map(|o| o.id.clone())
    });
    match cancel {
        Some(id) => DialogView::with_choice(dialog, &id),
        None => DialogView::new(dialog),
    }
}

pub(super) fn approval_prompt(interaction: &PendingInteraction, selector: bool) -> String {
    let base = if is_plan_approval(interaction) {
        "approve plan? y / n [feedback] · 1-2"
    } else {
        "approve? y / n [reason] / a / e · 1-3"
    };
    if selector {
        format!("{base} or ↑↓/Enter › ")
    } else {
        format!("{base} › ")
    }
}

pub(super) fn approval_explain_args(interaction: &PendingInteraction) -> Vec<Line> {
    let args = interaction
        .payload
        .get("args")
        .cloned()
        .unwrap_or(Value::Null);
    let pretty = serde_json::to_string_pretty(&args).unwrap_or_default();
    let mut lines = vec![Line::new("  the call's full arguments:", Tone::Dim)];
    lines.extend(
        visible(&pretty)
            .lines()
            .map(|l| Line::new(format!("    {l}"), Tone::Dim)),
    );
    lines
}

pub(super) fn approval_explain_rule(rule: Option<&str>) -> Line {
    let rule = match rule {
        Some(rule) => format!(
            "  always (a or 2) approves and adds the rule {}",
            visible_line(rule)
        ),
        None => {
            "  always (a or 2) approves this call once: no rule describes it safely".to_string()
        }
    };
    Line::new(rule, Tone::Dim)
}

pub(super) fn approval_explain_lines(
    interaction: &PendingInteraction,
    rule: Option<&str>,
) -> Vec<Line> {
    let mut lines = approval_explain_args(interaction);
    lines.push(approval_explain_rule(rule));
    lines
}

pub(super) enum ApprovalWord {
    Decision(Decision),
    Explain,
}

pub(super) fn approval_word(
    interaction: &PendingInteraction,
    answer: &str,
) -> Result<ApprovalWord, String> {
    let answer = answer.trim();
    let (word, rest) = match answer.find(char::is_whitespace) {
        Some(at) => (&answer[..at], answer[at..].trim()),
        None => (answer, ""),
    };
    let hint = if is_plan_approval(interaction) {
        "answer y or n [feedback]"
    } else {
        "answer y, n [reason], a (always) or e (explain)"
    };
    match word.to_ascii_lowercase().as_str() {
        "y" | "yes" if rest.is_empty() => Ok(ApprovalWord::Decision(Decision::Approve)),
        "a" | "always" if is_plan_approval(interaction) => {
            Err(format!("a/always is only for tool approvals; {hint}"))
        }
        "a" | "always" if rest.is_empty() => {
            Ok(ApprovalWord::Decision(match tool_name(interaction) {
                Some(_) => Decision::ApproveAlways,
                None => Decision::Approve,
            }))
        }
        "n" | "no" => {
            if !rest.is_empty() {
                check_answer_text(rest)?;
            }
            Ok(ApprovalWord::Decision(Decision::Reject(
                if rest.is_empty() {
                    "denied by user".to_string()
                } else {
                    rest.to_string()
                },
            )))
        }
        "e" | "explain" if rest.is_empty() => Ok(ApprovalWord::Explain),
        _ => Err(hint.to_string()),
    }
}

pub(super) fn before_answer(before: &DialogView, after: &DialogView) -> Option<DialogAnswer> {
    after.answered().get(before.answered().len()).cloned()
}

pub(super) fn parse_approval_mode(arg: &str) -> Option<PermissionMode> {
    match arg.trim().to_ascii_lowercase().as_str() {
        "ask" => Some(PermissionMode::Ask),
        "auto" => Some(PermissionMode::Auto),
        "allow-all" => Some(PermissionMode::AllowAll),
        _ => None,
    }
}

pub(super) fn approval_choices(current: Option<&str>, accept_edits: bool) -> String {
    let choices = if accept_edits {
        "ask, accept-edits, auto or allow-all"
    } else {
        "ask, auto or allow-all"
    };
    match current {
        Some(mode) => format!("approvals {mode} · choose {choices}"),
        None => format!("approvals: choose {choices}"),
    }
}
