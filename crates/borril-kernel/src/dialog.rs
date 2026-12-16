//! Multiple-choice questions to a person, in one shape for every client.
//!
//! A [`Dialog`] asks one to four questions, each with two to six options. The same shape
//! carries a question the model asks with `ask_user`, the choices of a tool or plan approval,
//! and a confirmation a command needs before it acts. The model can write a dialog, so every
//! length is capped here and an answer is checked against the dialog it answers.

use crate::types::{PendingInteraction, ResumeDecision};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The [`PendingInteraction::kind`] of a question the model asked with `ask_user`. Its
/// payload holds the [`Dialog`] under `dialog`.
pub const ASK_USER_KIND: &str = "ask_user";

/// The [`PendingInteraction::kind`] of a plan the model presented with `propose_plan`. Its
/// payload holds the `plan` text.
///
/// Approving it ends plan mode; rejecting it keeps plan mode and returns the reason to the
/// model.
pub const PLAN_APPROVAL_KIND: &str = "plan_approval";

/// The [`PendingInteraction::kind`] of an ordinary tool approval.
pub const TOOL_APPROVAL_KIND: &str = "tool_approval";

/// The [`PendingInteraction::kind`] of an approval of a side-effecting call while the
/// instance holds untrusted input.
pub const TAINTED_TOOL_APPROVAL_KIND: &str = "tainted_tool_approval";

/// The question id of the single question an approval dialog asks.
pub const APPROVAL_QUESTION: &str = "decision";
/// The option of an approval dialog that runs the call, or approves the plan, once.
pub const APPROVE_OPTION: &str = "approve";
/// The option of a tool approval dialog that runs the call and adds the suggested rule to the
/// conversation, so matching calls run without asking.
pub const ALWAYS_OPTION: &str = "always";
/// The option of an approval dialog that refuses the call or the plan. Free text is the reason.
pub const REJECT_OPTION: &str = "reject";

/// Most characters in a dialog's id, a question's id or an option's id.
pub const MAX_DIALOG_ID_CHARS: usize = 64;
/// Most characters in a dialog's title.
pub const MAX_DIALOG_TITLE_CHARS: usize = 120;
/// Most characters in a dialog's markdown body.
pub const MAX_DIALOG_BODY_CHARS: usize = 8_000;
/// Most characters in a question's text.
pub const MAX_QUESTION_TEXT_CHARS: usize = 500;
/// Most characters in an option's label.
pub const MAX_OPTION_LABEL_CHARS: usize = 80;
/// Most characters in an option's description.
pub const MAX_OPTION_DESCRIPTION_CHARS: usize = 300;
/// Most characters of free text in one answer.
pub const MAX_ANSWER_TEXT_CHARS: usize = 4_000;
/// Fewest and most questions in a dialog.
pub const DIALOG_QUESTIONS: (usize, usize) = (1, 4);
/// Fewest and most options in a question.
pub const QUESTION_OPTIONS: (usize, usize) = (2, 6);

/// A set of multiple-choice questions for a person.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dialog {
    /// Identifies the dialog. An in-turn dialog uses its interaction's id; a confirmation
    /// uses an id derived from what it confirms, so a repeated command is checked against
    /// what was shown.
    pub id: String,
    /// One line that says what is asked.
    pub title: String,
    /// Markdown shown under the title. May be empty.
    #[serde(default)]
    pub body: String,
    /// One to four questions, answered together.
    pub questions: Vec<DialogQuestion>,
}

/// One question of a [`Dialog`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DialogQuestion {
    /// Identifies the question within its dialog.
    pub id: String,
    /// The question as the person reads it.
    pub text: String,
    /// Two to six options.
    pub options: Vec<DialogOption>,
    /// Whether the person may choose more than one option.
    #[serde(default)]
    pub multi_select: bool,
    /// Whether the person may answer in their own words, with or without an option.
    #[serde(default)]
    pub allow_free_text: bool,
    /// The id of the option the asker recommends, which clients mark.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recommended: Option<String>,
}

/// One option of a [`DialogQuestion`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DialogOption {
    /// Identifies the option within its question.
    pub id: String,
    /// A short label.
    pub label: String,
    /// What choosing it means, when the label alone does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// A person's answer to one question of a [`Dialog`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DialogAnswer {
    /// The question answered.
    pub question_id: String,
    /// The ids of the chosen options: at most one for a single-select question.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub selected: Vec<String>,
    /// The person's own words, when the question allows them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

impl DialogAnswer {
    /// An answer that chooses `options` for `question_id`.
    pub fn choose<I, S>(question_id: impl Into<String>, options: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            question_id: question_id.into(),
            selected: options.into_iter().map(Into::into).collect(),
            text: None,
        }
    }

    /// Adds free text to the answer.
    #[must_use]
    pub fn with_text(mut self, text: impl Into<String>) -> Self {
        self.text = Some(text.into());
        self
    }
}

/// How a tool or plan approval dialog was answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApprovalChoice {
    /// Run the call, or approve the plan, once.
    Approve,
    /// Run the call and add the suggested rule to the conversation.
    ApproveAlways,
    /// Refuse, with the person's reason or feedback.
    Reject(String),
}

fn check_len(what: &str, value: &str, max: usize) -> Result<(), String> {
    let n = value.chars().count();
    if n > max {
        return Err(format!(
            "{what} is {n} characters; the most is {max}. Shorten it."
        ));
    }
    Ok(())
}

fn check_id(what: &str, id: &str) -> Result<(), String> {
    if id.trim().is_empty() {
        return Err(format!("{what} is empty"));
    }
    if id.chars().any(char::is_control) {
        return Err(format!("{what} '{id}' holds control characters"));
    }
    check_len(what, id, MAX_DIALOG_ID_CHARS)
}

fn check_text(what: &str, value: &str, max: usize) -> Result<(), String> {
    if value.trim().is_empty() {
        return Err(format!("{what} is empty"));
    }
    check_len(what, value, max)
}

impl Dialog {
    /// Checks the dialog's counts, ids and lengths.
    ///
    /// # Errors
    ///
    /// Returns a message for the first problem: too few or many questions or options, an
    /// empty or repeated id, a recommended option that does not exist, or text over its cap.
    pub fn validate(&self) -> Result<(), String> {
        check_id("the dialog id", &self.id)?;
        check_text("the title", &self.title, MAX_DIALOG_TITLE_CHARS)?;
        check_len("the body", &self.body, MAX_DIALOG_BODY_CHARS)?;
        let (min_q, max_q) = DIALOG_QUESTIONS;
        if self.questions.len() < min_q || self.questions.len() > max_q {
            return Err(format!(
                "a dialog asks {min_q} to {max_q} questions, not {}",
                self.questions.len()
            ));
        }
        for (i, q) in self.questions.iter().enumerate() {
            check_id("a question id", &q.id)?;
            if self.questions[..i].iter().any(|o| o.id == q.id) {
                return Err(format!("question id '{}' is used twice", q.id));
            }
            check_text(
                &format!("the text of question '{}'", q.id),
                &q.text,
                MAX_QUESTION_TEXT_CHARS,
            )?;
            let (min_o, max_o) = QUESTION_OPTIONS;
            if q.options.len() < min_o || q.options.len() > max_o {
                return Err(format!(
                    "question '{}' has {} options; give {min_o} to {max_o}",
                    q.id,
                    q.options.len()
                ));
            }
            for (j, o) in q.options.iter().enumerate() {
                check_id("an option id", &o.id)?;
                if q.options[..j].iter().any(|p| p.id == o.id) {
                    return Err(format!(
                        "option id '{}' is used twice in question '{}'",
                        o.id, q.id
                    ));
                }
                check_text(
                    &format!("the label of option '{}'", o.id),
                    &o.label,
                    MAX_OPTION_LABEL_CHARS,
                )?;
                if let Some(d) = &o.description {
                    check_len(
                        &format!("the description of option '{}'", o.id),
                        d,
                        MAX_OPTION_DESCRIPTION_CHARS,
                    )?;
                }
            }
            if let Some(r) = &q.recommended
                && !q.options.iter().any(|o| &o.id == r)
            {
                return Err(format!(
                    "question '{}' recommends '{r}', which is not one of its options",
                    q.id
                ));
            }
        }
        Ok(())
    }

    /// Returns the question with id `id`.
    pub fn question(&self, id: &str) -> Option<&DialogQuestion> {
        self.questions.iter().find(|q| q.id == id)
    }

    /// Checks that `answers` answer every question once, with options the question has.
    ///
    /// # Errors
    ///
    /// Returns a message when a question is unanswered, answered twice or unknown, when an
    /// answer is empty, chooses an unknown option, chooses more than one option of a
    /// single-select question, or gives free text a question does not allow.
    pub fn check_answers(&self, answers: &[DialogAnswer]) -> Result<(), String> {
        for (i, a) in answers.iter().enumerate() {
            let Some(q) = self.question(&a.question_id) else {
                return Err(format!("the dialog has no question '{}'", a.question_id));
            };
            if answers[..i].iter().any(|b| b.question_id == a.question_id) {
                return Err(format!("question '{}' is answered twice", q.id));
            }
            for (j, s) in a.selected.iter().enumerate() {
                if !q.options.iter().any(|o| &o.id == s) {
                    return Err(format!("question '{}' has no option '{s}'", q.id));
                }
                if a.selected[..j].contains(s) {
                    return Err(format!("option '{s}' is chosen twice"));
                }
            }
            if !q.multi_select && a.selected.len() > 1 {
                return Err(format!("question '{}' takes one option", q.id));
            }
            let text = a.text.as_deref().map(str::trim).filter(|t| !t.is_empty());
            if let Some(t) = text {
                if !q.allow_free_text {
                    return Err(format!("question '{}' takes no free text", q.id));
                }
                check_len("the answer", t, MAX_ANSWER_TEXT_CHARS)?;
            }
            if a.selected.is_empty() && text.is_none() {
                return Err(format!("the answer to question '{}' is empty", q.id));
            }
        }
        if let Some(q) = self
            .questions
            .iter()
            .find(|q| !answers.iter().any(|a| a.question_id == q.id))
        {
            return Err(format!("question '{}' is not answered", q.id));
        }
        Ok(())
    }

    /// The answers as the model reads them: each question with the labels chosen and any
    /// free text.
    pub fn answers_for_model(&self, answers: &[DialogAnswer]) -> Value {
        let items: Vec<Value> = self
            .questions
            .iter()
            .filter_map(|q| {
                let a = answers.iter().find(|a| a.question_id == q.id)?;
                let chosen: Vec<Value> = a
                    .selected
                    .iter()
                    .filter_map(|s| q.options.iter().find(|o| &o.id == s))
                    .map(|o| json!({ "id": o.id, "label": o.label }))
                    .collect();
                let mut item =
                    json!({ "question_id": q.id, "question": q.text, "selected": chosen });
                if let Some(t) = a.text.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
                    item["text"] = Value::String(t.to_string());
                }
                Some(item)
            })
            .collect();
        json!({ "answers": items })
    }
}

fn option(id: &str, label: &str, description: Option<&str>) -> DialogOption {
    DialogOption {
        id: id.into(),
        label: label.into(),
        description: description.map(str::to_string),
    }
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Returns the dialog a pending interaction asks, or `None` when it asks none a person
/// answers by choosing, such as a judge's wait or a host hook's own question.
///
/// A question from `ask_user` carries its dialog. A tool approval offers approve, approve
/// and always allow similar calls in this conversation, and reject with a reason; a plan
/// approval offers approve and reject with feedback.
pub fn interaction_dialog(interaction: &PendingInteraction) -> Option<Dialog> {
    let id = interaction.interaction_id.clone();
    let title = truncate_chars(&interaction.prompt, MAX_DIALOG_TITLE_CHARS);
    match interaction.kind.as_str() {
        ASK_USER_KIND => {
            let dialog: Dialog =
                serde_json::from_value(interaction.payload.get("dialog")?.clone()).ok()?;
            (dialog.id == id && dialog.validate().is_ok()).then_some(dialog)
        }
        TOOL_APPROVAL_KIND | TAINTED_TOOL_APPROVAL_KIND => {
            let tool = interaction
                .payload
                .get("tool_name")
                .and_then(Value::as_str)
                .unwrap_or("the tool");
            Some(Dialog {
                id,
                title,
                body: String::new(),
                questions: vec![DialogQuestion {
                    id: APPROVAL_QUESTION.into(),
                    text: truncate_chars(&format!("Run {tool}?"), MAX_QUESTION_TEXT_CHARS),
                    options: vec![
                        option(APPROVE_OPTION, "Approve", Some("Run this call once.")),
                        option(
                            ALWAYS_OPTION,
                            "Approve and allow similar calls",
                            Some(
                                "Run it, and run matching calls in this conversation without asking.",
                            ),
                        ),
                        option(
                            REJECT_OPTION,
                            "Reject",
                            Some("Don't run it. Your words, if any, tell the model why."),
                        ),
                    ],
                    multi_select: false,
                    allow_free_text: true,
                    recommended: None,
                }],
            })
        }
        PLAN_APPROVAL_KIND => {
            let plan = interaction
                .payload
                .get("plan")
                .and_then(Value::as_str)
                .unwrap_or_default();
            Some(Dialog {
                id,
                title,
                body: truncate_chars(plan, MAX_DIALOG_BODY_CHARS),
                questions: vec![DialogQuestion {
                    id: APPROVAL_QUESTION.into(),
                    text: "Approve this plan and leave plan mode?".into(),
                    options: vec![
                        option(
                            APPROVE_OPTION,
                            "Approve",
                            Some("Leave plan mode and carry out the plan."),
                        ),
                        option(
                            REJECT_OPTION,
                            "Keep planning",
                            Some(
                                "Stay in plan mode. Your words, if any, are feedback on the plan.",
                            ),
                        ),
                    ],
                    multi_select: false,
                    allow_free_text: true,
                    recommended: None,
                }],
            })
        }
        _ => None,
    }
}

/// Reads the answer to a tool or plan approval dialog as the decision it stands for.
///
/// Free text alone, or with reject, is the reason or feedback; free text with approve is
/// refused, so a person's words are never dropped.
///
/// # Errors
///
/// Returns a message when the interaction is not an approval or the answer does not fit its
/// dialog.
pub fn approval_choice(
    interaction: &PendingInteraction,
    answers: &[DialogAnswer],
) -> Result<ApprovalChoice, String> {
    if !is_approval_kind(&interaction.kind) {
        return Err(format!("'{}' is not an approval", interaction.kind));
    }
    let dialog = interaction_dialog(interaction).ok_or("the approval has no dialog")?;
    dialog.check_answers(answers)?;
    let answer = &answers[0];
    let text = answer
        .text
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty());
    match (answer.selected.first().map(String::as_str), text) {
        (Some(APPROVE_OPTION), None) => Ok(ApprovalChoice::Approve),
        (Some(ALWAYS_OPTION), None) => Ok(ApprovalChoice::ApproveAlways),
        (Some(APPROVE_OPTION | ALWAYS_OPTION), Some(_)) => {
            Err("free text goes with reject; approve without it".into())
        }
        (Some(_) | None, text) => Ok(ApprovalChoice::Reject(
            text.unwrap_or("denied by user").to_string(),
        )),
    }
}

/// Returns whether `kind` is a tool or plan approval, whose answer may run a call or end plan
/// mode.
pub fn is_approval_kind(kind: &str) -> bool {
    matches!(
        kind,
        TOOL_APPROVAL_KIND | TAINTED_TOOL_APPROVAL_KIND | PLAN_APPROVAL_KIND
    )
}

/// Checks that `decision` is one `interaction` takes.
///
/// A question from `ask_user` takes an answer that fits its dialog, or a rejection; never an
/// approval or an edit, because an answer is not permission to run anything. Every other
/// interaction takes approve, edit or reject; an answer to an approval dialog is read with
/// [`approval_choice`] into one of those first.
///
/// # Errors
///
/// Returns a message saying what the interaction takes instead.
pub fn check_resume(
    interaction: &PendingInteraction,
    decision: &ResumeDecision,
) -> Result<(), String> {
    match (interaction.kind.as_str(), decision) {
        (ASK_USER_KIND, ResumeDecision::Answer { answers }) => {
            interaction_dialog(interaction)
                .ok_or("the question's dialog can't be read")?
                .check_answers(answers)
        }
        (ASK_USER_KIND, ResumeDecision::Reject { .. }) => Ok(()),
        (ASK_USER_KIND, _) => Err(
            "this is a question for a person: answer it, or reject it to decline; it can't be approved"
                .into(),
        ),
        (_, ResumeDecision::Answer { .. }) => Err(format!(
            "a '{}' interaction is approved or rejected, not answered",
            interaction.kind
        )),
        _ => Ok(()),
    }
}
