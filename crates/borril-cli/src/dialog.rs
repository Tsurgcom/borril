//! Draws a [`Dialog`] and turns keys and typed lines into its answers, independent of the
//! terminal.
//!
//! One renderer serves every question a person answers by choosing: a tool or plan approval,
//! a question the model asked with `ask_user`, and a confirmation a command needs. Every
//! label is text another party wrote, often the model, so each is cleaned before it is drawn.

use crate::markdown::Markdown;
use crate::sanitize::clean_line;
use crate::screen::{Line, Span, Tone};
use crate::theme::{Hue, Style};
use borril_kernel::dialog::MAX_ANSWER_TEXT_CHARS;
use borril_kernel::{
    ALWAYS_OPTION, APPROVE_OPTION, Dialog, DialogAnswer, DialogOption, DialogQuestion,
    REJECT_OPTION,
};

/// What answering a question did to a dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// The question was answered and the next one is shown.
    Next,
    /// Every question is answered.
    Done(Vec<DialogAnswer>),
}

/// What a typed line at a tool or plan approval asks to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApprovalSubmission {
    /// Show the call's full arguments and suggested rule; the approval stays waiting.
    Explain,
    /// Answer the approval with this choice.
    Answer(DialogAnswer),
}

/// A dialog being answered: the question shown, the highlighted option and the choices made.
#[derive(Clone, Debug)]
pub struct DialogView {
    dialog: Dialog,
    question: usize,
    cursor: usize,
    toggled: Vec<String>,
    answers: Vec<DialogAnswer>,
}

fn recommended_index(q: &DialogQuestion) -> usize {
    q.recommended
        .as_ref()
        .and_then(|r| q.options.iter().position(|o| &o.id == r))
        .unwrap_or(0)
}

fn approval_hint(q: &DialogQuestion) -> String {
    if q.options.iter().any(|o| o.id == ALWAYS_OPTION) {
        format!(
            "answer y, n [reason], a (always), e (explain), or 1-{}",
            q.options.len()
        )
    } else {
        format!(
            "answer y, n [feedback], 1 (approve) or {} (keep planning)",
            q.options.len()
        )
    }
}

fn approval_label_choice<'a>(q: &DialogQuestion, line: &'a str) -> Option<(String, &'a str)> {
    let lower = line.to_ascii_lowercase();
    let mut options: Vec<&DialogOption> = q.options.iter().collect();
    options.sort_by_key(|o| std::cmp::Reverse(o.label.len()));
    for o in options {
        let label = o.label.trim().to_ascii_lowercase();
        if label.is_empty() || !lower.starts_with(&label) {
            continue;
        }
        let boundary = lower
            .as_bytes()
            .get(label.len())
            .is_none_or(|b| b.is_ascii_whitespace() || *b == b',');
        if !boundary {
            continue;
        }
        let Some(rest) = line.get(label.len()..) else {
            continue;
        };
        let rest = rest
            .trim_start_matches(|c: char| c.is_whitespace() || c == ',')
            .trim_end();
        return Some((o.id.clone(), rest));
    }
    None
}

pub(crate) fn check_answer_text(text: &str) -> Result<(), String> {
    let n = text.chars().count();
    if n > MAX_ANSWER_TEXT_CHARS {
        return Err(format!(
            "the answer is {n} characters; the most is {MAX_ANSWER_TEXT_CHARS}. Shorten it."
        ));
    }
    Ok(())
}

impl DialogView {
    /// Starts answering `dialog` at its first question, with its recommended option
    /// highlighted.
    pub fn new(dialog: Dialog) -> Self {
        let cursor = dialog.questions.first().map_or(0, recommended_index);
        Self {
            dialog,
            question: 0,
            cursor,
            toggled: Vec::new(),
            answers: Vec::new(),
        }
    }

    /// Starts answering `dialog` with `choice` highlighted when it has that option, else
    /// with the recommended option or the first.
    pub fn with_choice(dialog: Dialog, choice: &str) -> Self {
        let mut view = Self::new(dialog);
        if let Some(q) = view.dialog.questions.first()
            && let Some(index) = q.options.iter().position(|o| o.id == choice)
        {
            view.cursor = index;
        }
        view
    }

    /// The dialog being answered.
    pub fn dialog(&self) -> &Dialog {
        &self.dialog
    }

    /// The answers given so far, before the last question is answered.
    pub fn answered(&self) -> &[DialogAnswer] {
        &self.answers
    }

    /// The index of the highlighted option of the current question.
    pub fn selected_option(&self) -> usize {
        self.cursor
    }

    /// Whether the current question takes several choices.
    pub fn multi_select(&self) -> bool {
        self.current().multi_select
    }

    fn current(&self) -> &DialogQuestion {
        &self.dialog.questions[self.question.min(self.dialog.questions.len() - 1)]
    }

    /// The title and body, printed once when the dialog is shown.
    pub fn header(&self) -> Vec<Line> {
        let mut lines = vec![Line::new(
            format!("? {}", clean_line(&self.dialog.title)),
            Tone::Notice,
        )];
        if !self.dialog.body.trim().is_empty() {
            for line in Markdown::render(&self.dialog.body, None) {
                let mut spans = vec![Span::new("  ", Style::default())];
                spans.extend(line.spans());
                lines.push(Line::styled(spans));
            }
        }
        lines
    }

    /// The question being answered's numbered options. `cursor` marks the highlighted
    /// option, for a terminal that takes arrow keys.
    pub fn option_lines(&self, cursor: bool) -> Vec<Line> {
        self.option_lines_at(self.question, cursor)
    }

    fn option_lines_at(&self, index: usize, cursor: bool) -> Vec<Line> {
        let q = &self.dialog.questions[index.min(self.dialog.questions.len() - 1)];
        let mut lines = Vec::new();
        for (i, o) in q.options.iter().enumerate() {
            let here = cursor && i == self.cursor;
            let mark = if q.multi_select {
                if self.toggled.contains(&o.id) {
                    "[x] "
                } else {
                    "[ ] "
                }
            } else {
                ""
            };
            let mut spans = vec![
                Span::new(if here { "  ▸ " } else { "    " }, Style::hue(Hue::Accent)),
                Span::new(
                    format!("{}. {mark}{}", i + 1, clean_line(&o.label)),
                    if here {
                        Style::hue(Hue::Accent).bold()
                    } else {
                        Style::default()
                    },
                ),
            ];
            if q.recommended.as_deref() == Some(o.id.as_str()) {
                spans.push(Span::new(" (recommended)", Style::hue(Hue::Accent)));
            }
            if let Some(d) = o.description.as_deref().filter(|d| !d.trim().is_empty()) {
                spans.push(Span::new(
                    format!(" · {}", clean_line(d)),
                    Style::hue(Hue::Muted).dim(),
                ));
            }
            lines.push(Line::styled(spans));
        }
        lines
    }

    /// The question being answered with its numbered options. `cursor` marks the highlighted
    /// option, for a terminal that takes arrow keys.
    pub fn question_lines(&self, cursor: bool) -> Vec<Line> {
        self.question_lines_at(self.question, cursor)
    }

    fn question_lines_at(&self, index: usize, cursor: bool) -> Vec<Line> {
        let index = index.min(self.dialog.questions.len() - 1);
        let q = &self.dialog.questions[index];
        let count = self.dialog.questions.len();
        let number = if count > 1 {
            format!("({}/{count}) ", index + 1)
        } else {
            String::new()
        };
        let mut lines = vec![Line::new(
            format!("  {number}{}", clean_line(&q.text)),
            Tone::Plain,
        )];
        lines.extend(self.option_lines_at(index, cursor && index == self.question));
        lines
    }

    /// Every question with its numbered options, in order. `cursor` marks the highlighted
    /// option of the current question.
    pub fn all_question_lines(&self, cursor: bool) -> Vec<Line> {
        (0..self.dialog.questions.len())
            .flat_map(|index| self.question_lines_at(index, cursor && index == self.question))
            .collect()
    }

    /// The prompt shown while the question waits, saying what to type and, when `selector`
    /// is true, that arrows move the highlight and Enter chooses it.
    pub fn prompt(&self, selector: bool) -> String {
        let q = self.current();
        let n = q.options.len();
        let mut how = if q.multi_select {
            if selector {
                format!("choose 1-{n}, several with commas, space toggles")
            } else {
                format!("choose 1-{n}, several with commas")
            }
        } else {
            format!("choose 1-{n}")
        };
        if q.allow_free_text {
            how.push_str(", or type an answer");
        }
        if selector {
            format!("{how} · ↑↓/Enter › ")
        } else {
            format!("{how} › ")
        }
    }

    /// Moves the highlight up or down, wrapping around.
    pub fn move_cursor(&mut self, down: bool) {
        let n = self.current().options.len();
        self.cursor = if down {
            (self.cursor + 1) % n
        } else {
            (self.cursor + n - 1) % n
        };
    }

    /// Ticks or unticks the highlighted option of a multi-select question.
    pub fn toggle(&mut self) {
        let q = self.current();
        if !q.multi_select {
            return;
        }
        let id = q.options[self.cursor].id.clone();
        if let Some(at) = self.toggled.iter().position(|t| *t == id) {
            self.toggled.remove(at);
        } else {
            self.toggled.push(id);
        }
    }

    fn option_of(q: &DialogQuestion, token: &str) -> Option<String> {
        if let Ok(n) = token.parse::<usize>() {
            return q.options.get(n.checked_sub(1)?).map(|o| o.id.clone());
        }
        q.options
            .iter()
            .find(|o| o.id.eq_ignore_ascii_case(token))
            .map(|o| o.id.clone())
    }

    /// Reads a typed answer to a tool or plan approval dialog.
    ///
    /// An empty line chooses the highlighted option. Other lines take `y`/`yes`, `n`/`no`
    /// with an optional reason or feedback, `a`/`always` for tool approvals, `e`/`explain`,
    /// option numbers or ids, or an option label such as `Keep planning`. A reject option
    /// takes the remaining words as the reason or feedback; approve options take none.
    ///
    /// # Errors
    ///
    /// Returns a hint when the line names no option, adds words to an approve choice,
    /// asks to always allow a plan, or gives feedback longer than the kernel allows.
    pub fn approval_answer(&self, line: &str) -> Result<ApprovalSubmission, String> {
        let q = self.current();
        let line = line.trim();
        if line.is_empty() {
            let option = q.options.get(self.cursor).or_else(|| q.options.first());
            let Some(option) = option else {
                return Err("this approval offers no options".to_string());
            };
            return Ok(ApprovalSubmission::Answer(DialogAnswer::choose(
                q.id.clone(),
                [option.id.clone()],
            )));
        }
        let hint = approval_hint(q);
        let (token, rest) = match line.find(|c: char| c.is_whitespace() || c == ',') {
            Some(at) => (
                &line[..at],
                line[at..]
                    .trim_start_matches(|c: char| c.is_whitespace() || c == ',')
                    .trim_end(),
            ),
            None => (line, ""),
        };
        let word = token.to_ascii_lowercase();
        if matches!(word.as_str(), "e" | "explain") {
            return if rest.is_empty() {
                Ok(ApprovalSubmission::Explain)
            } else {
                Err(hint)
            };
        }
        let has_always = q.options.iter().any(|o| o.id == ALWAYS_OPTION);
        let shortcut = match word.as_str() {
            "y" | "yes" => Some(APPROVE_OPTION),
            "n" | "no" => Some(REJECT_OPTION),
            "a" | "always" => {
                if !has_always {
                    return Err(format!("a/always is only for tool approvals; {hint}"));
                }
                Some(ALWAYS_OPTION)
            }
            _ => None,
        };
        let (chosen, text) = if let Some(id) = shortcut {
            if !q.options.iter().any(|o| o.id == id) {
                return Err(hint);
            }
            (id.to_string(), rest)
        } else if let Some((id, rest)) = approval_label_choice(q, line) {
            (id, rest)
        } else if let Some(id) = Self::option_of(q, token) {
            (id, rest)
        } else {
            return Err(hint);
        };
        let answer = DialogAnswer::choose(q.id.clone(), [chosen.clone()]);
        if chosen == REJECT_OPTION {
            if !text.is_empty() {
                check_answer_text(text)?;
            }
            return Ok(ApprovalSubmission::Answer(if text.is_empty() {
                answer
            } else {
                answer.with_text(text.to_string())
            }));
        }
        if !text.is_empty() {
            let label = if chosen == ALWAYS_OPTION {
                "always"
            } else {
                "approve"
            };
            let error = if has_always {
                format!("{label} takes no reason; answer n REASON or 3 REASON to reject")
            } else {
                format!("{label} takes no feedback; answer n FEEDBACK or Keep planning FEEDBACK")
            };
            return Err(error);
        }
        Ok(ApprovalSubmission::Answer(answer))
    }

    /// Answers the question with a typed line, or with the highlight when the line is empty.
    ///
    /// A line of option numbers or ids, separated by commas or spaces, chooses them; any other
    /// line is the person's own words when the question allows them.
    ///
    /// # Errors
    ///
    /// Returns a hint when the line chooses nothing the question accepts or free text is
    /// longer than the kernel allows.
    pub fn submit(&mut self, line: &str) -> Result<Step, String> {
        let q = self.current().clone();
        let line = line.trim();
        let answer = if line.is_empty() {
            let selected = if q.multi_select && !self.toggled.is_empty() {
                q.options
                    .iter()
                    .filter(|o| self.toggled.contains(&o.id))
                    .map(|o| o.id.clone())
                    .collect()
            } else {
                vec![q.options[self.cursor].id.clone()]
            };
            DialogAnswer::choose(q.id.clone(), selected)
        } else {
            let tokens: Vec<&str> = line
                .split(|c: char| c == ',' || c.is_whitespace())
                .filter(|t| !t.is_empty())
                .collect();
            let chosen: Option<Vec<String>> =
                tokens.iter().map(|t| Self::option_of(&q, t)).collect();
            match chosen {
                Some(ids) if !ids.is_empty() => {
                    let ids = ids.iter().fold(Vec::<String>::new(), |mut seen, id| {
                        if !seen.contains(id) {
                            seen.push(id.clone());
                        }
                        seen
                    });
                    if !q.multi_select && ids.len() > 1 {
                        return Err(format!("choose one option, 1-{}", q.options.len()));
                    }
                    DialogAnswer::choose(q.id.clone(), ids)
                }
                _ if q.allow_free_text => {
                    check_answer_text(line)?;
                    DialogAnswer::choose(q.id.clone(), self.toggled.clone())
                        .with_text(line.to_string())
                }
                _ => {
                    return Err(format!(
                        "choose {} by number",
                        if q.multi_select {
                            "one or more options"
                        } else {
                            "an option"
                        }
                    ));
                }
            }
        };
        self.answers.push(answer);
        self.question += 1;
        self.toggled.clear();
        if self.question >= self.dialog.questions.len() {
            self.question = self.dialog.questions.len() - 1;
            return Ok(Step::Done(std::mem::take(&mut self.answers)));
        }
        self.cursor = recommended_index(self.current());
        Ok(Step::Next)
    }

    /// One line that records how a question was answered, for the transcript.
    pub fn answered_line(&self, answer: &DialogAnswer) -> Line {
        let Some(q) = self.dialog.question(&answer.question_id) else {
            return Line::new("  ✓ answered", Tone::Dim);
        };
        let mut parts: Vec<String> = answer
            .selected
            .iter()
            .filter_map(|s| q.options.iter().find(|o| &o.id == s))
            .map(|o| clean_line(&o.label))
            .collect();
        if let Some(t) = answer.text.as_deref().filter(|t| !t.trim().is_empty()) {
            parts.push(format!("“{}”", clean_line(t)));
        }
        Line::new(
            format!("  ✓ {} → {}", clean_line(&q.text), parts.join(", ")),
            Tone::Dim,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn option(id: &str, label: &str) -> DialogOption {
        DialogOption {
            id: id.into(),
            label: label.into(),
            description: None,
        }
    }

    fn dialog() -> Dialog {
        Dialog {
            id: "ask_c1".into(),
            title: "Set up \u{1b}[2Jstorage".into(),
            body: "We need **one** database.".into(),
            questions: vec![
                DialogQuestion {
                    id: "db".into(),
                    text: "Which database?".into(),
                    options: vec![option("sqlite", "SQLite"), option("pg", "Postgres\u{202e}")],
                    multi_select: false,
                    allow_free_text: true,
                    recommended: Some("pg".into()),
                },
                DialogQuestion {
                    id: "extras".into(),
                    text: "Which extras?".into(),
                    options: vec![
                        option("backups", "Backups"),
                        option("metrics", "Metrics"),
                        option("none", "Neither"),
                    ],
                    multi_select: true,
                    allow_free_text: false,
                    recommended: None,
                },
            ],
        }
    }

    fn text(lines: &[Line]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans().iter().map(|s| s.text.clone()).collect())
            .collect()
    }

    #[test]
    fn a_dialog_draws_numbered_options_with_the_recommended_one_marked_and_cleaned() {
        let view = DialogView::new(dialog());
        let header = text(&view.header());
        assert_eq!(header[0], "? Set up storage");
        assert!(header[1].contains("one"));
        let plain = text(&view.question_lines(false));
        assert_eq!(
            plain,
            vec![
                "  (1/2) Which database?",
                "    1. SQLite",
                "    2. Postgres (recommended)",
            ]
        );
        let live = text(&view.question_lines(true));
        assert_eq!(live[2], "  ▸ 2. Postgres (recommended)");
        assert_eq!(
            text(&view.option_lines(false)),
            vec!["    1. SQLite", "    2. Postgres (recommended)"]
        );
        assert_eq!(
            view.prompt(true),
            "choose 1-2, or type an answer · ↑↓/Enter › "
        );
        assert_eq!(view.prompt(false), "choose 1-2, or type an answer › ");
    }

    #[test]
    fn multi_select_plain_prompt_does_not_promise_space_toggling() {
        let mut view = DialogView::new(dialog());
        assert_eq!(view.submit("1"), Ok(Step::Next));
        assert_eq!(
            view.prompt(true),
            "choose 1-3, several with commas, space toggles · ↑↓/Enter › "
        );
        assert_eq!(view.prompt(false), "choose 1-3, several with commas › ");
    }

    #[test]
    fn answers_over_the_kernel_limit_leave_the_dialog_waiting() {
        let long = "x".repeat(MAX_ANSWER_TEXT_CHARS + 1);
        let mut view = DialogView::new(dialog());
        let before = text(&view.question_lines(true));
        let err = view.submit(&long).unwrap_err();
        assert!(err.contains("4001"), "{err}");
        assert!(err.contains("4000"), "{err}");
        assert!(view.answered().is_empty());
        assert_eq!(text(&view.question_lines(true)), before);
        assert_eq!(
            view.submit(&"x".repeat(MAX_ANSWER_TEXT_CHARS)),
            Ok(Step::Next)
        );

        let view = DialogView::with_choice(approval_dialog(false), REJECT_OPTION);
        let err = view.approval_answer(&format!("n {long}")).unwrap_err();
        assert!(err.contains("4001"), "{err}");
        let err = view.approval_answer(&format!("3 {long}")).unwrap_err();
        assert!(err.contains("4001"), "{err}");
        let answer = approval_answer(&view, &format!("n {}", "x".repeat(MAX_ANSWER_TEXT_CHARS)));
        assert_eq!(
            answer.text.as_deref().map(|t| t.chars().count()),
            Some(MAX_ANSWER_TEXT_CHARS)
        );
        let plan = DialogView::with_choice(approval_dialog(true), REJECT_OPTION);
        let err = plan.approval_answer(&format!("n {long}")).unwrap_err();
        assert!(err.contains("4001"), "{err}");
    }

    #[test]
    fn arrows_numbers_toggles_and_free_text_answer_every_question() {
        let mut view = DialogView::new(dialog());
        view.move_cursor(true);
        assert_eq!(text(&view.question_lines(true))[1], "  ▸ 1. SQLite");
        assert!(view.submit("1,2").is_err(), "a single-select takes one");
        assert_eq!(view.submit(""), Ok(Step::Next));
        assert_eq!(
            view.prompt(true),
            "choose 1-3, several with commas, space toggles · ↑↓/Enter › "
        );
        assert!(view.submit("a lot").is_err(), "no free text here");
        view.toggle();
        view.move_cursor(true);
        view.toggle();
        assert_eq!(
            text(&view.question_lines(true))[1..3],
            ["    1. [x] Backups", "  ▸ 2. [x] Metrics"]
        );
        let Ok(Step::Done(answers)) = view.submit("") else {
            panic!("both questions are answered");
        };
        assert_eq!(
            answers,
            vec![
                DialogAnswer::choose("db", ["sqlite"]),
                DialogAnswer::choose("extras", ["backups", "metrics"]),
            ]
        );
        dialog().check_answers(&answers).unwrap();

        let mut typed = DialogView::new(dialog());
        assert_eq!(typed.submit("use version 17"), Ok(Step::Next));
        let Ok(Step::Done(answers)) = typed.submit("3 metrics") else {
            panic!("done");
        };
        assert_eq!(
            answers[0],
            DialogAnswer::choose("db", Vec::<String>::new()).with_text("use version 17")
        );
        assert_eq!(answers[1].selected, vec!["none", "metrics"]);
        assert_eq!(
            text(&[typed.answered_line(&answers[0])])[0],
            "  ✓ Which database? → “use version 17”"
        );
    }

    fn approval_dialog(plan: bool) -> Dialog {
        let options = if plan {
            vec![
                DialogOption {
                    id: APPROVE_OPTION.into(),
                    label: "Approve".into(),
                    description: Some("Leave plan mode.".into()),
                },
                DialogOption {
                    id: REJECT_OPTION.into(),
                    label: "Keep planning".into(),
                    description: Some("Stay in plan mode.".into()),
                },
            ]
        } else {
            vec![
                DialogOption {
                    id: APPROVE_OPTION.into(),
                    label: "Approve".into(),
                    description: Some("Run this call once.".into()),
                },
                DialogOption {
                    id: ALWAYS_OPTION.into(),
                    label: "Approve and allow similar calls".into(),
                    description: Some("Run matching calls without asking.".into()),
                },
                DialogOption {
                    id: REJECT_OPTION.into(),
                    label: "Reject".into(),
                    description: Some("Tell the model why.".into()),
                },
            ]
        };
        Dialog {
            id: "approval".into(),
            title: "Approve?".into(),
            body: String::new(),
            questions: vec![DialogQuestion {
                id: "decision".into(),
                text: "Run it?".into(),
                options,
                multi_select: false,
                allow_free_text: true,
                recommended: None,
            }],
        }
    }

    fn approval_answer(view: &DialogView, line: &str) -> DialogAnswer {
        match view.approval_answer(line) {
            Ok(ApprovalSubmission::Answer(answer)) => answer,
            other => panic!("expected an answer, got {other:?}"),
        }
    }

    #[test]
    fn tool_approvals_parse_words_numbers_ids_and_reasons_on_one_path() {
        let view = DialogView::with_choice(approval_dialog(false), REJECT_OPTION);
        assert_eq!(
            text(&view.option_lines(true)),
            vec![
                "    1. Approve · Run this call once.",
                "    2. Approve and allow similar calls · Run matching calls without asking.",
                "  ▸ 3. Reject · Tell the model why.",
            ]
        );
        for line in ["y", "yes", "1", "approve", "Approve"] {
            let answer = approval_answer(&view, line);
            assert_eq!(answer.selected, vec!["approve"], "{line}");
            assert_eq!(answer.text, None, "{line}");
        }
        for line in ["a", "always", "2", "Approve and allow similar calls"] {
            let answer = approval_answer(&view, line);
            assert_eq!(answer.selected, vec!["always"], "{line}");
            assert_eq!(answer.text, None, "{line}");
        }
        for line in ["n", "no", "3", "reject"] {
            let answer = approval_answer(&view, line);
            assert_eq!(answer.selected, vec!["reject"], "{line}");
            assert_eq!(answer.text, None, "{line}");
        }
        for (line, reason) in [
            ("n too risky", "too risky"),
            ("no too risky", "too risky"),
            ("3 too risky", "too risky"),
            ("3, too risky", "too risky"),
            ("reject too risky", "too risky"),
        ] {
            let answer = approval_answer(&view, line);
            assert_eq!(answer.selected, vec!["reject"], "{line}");
            assert_eq!(answer.text.as_deref(), Some(reason), "{line}");
        }
        let empty = approval_answer(&view, "");
        assert_eq!(empty.selected, vec!["reject"]);
        assert_eq!(empty.text, None);
        for line in ["e", "explain"] {
            assert_eq!(view.approval_answer(line), Ok(ApprovalSubmission::Explain));
        }
        for line in ["maybe", "9", "y because", "always now", "e now"] {
            assert!(view.approval_answer(line).is_err(), "{line}");
        }
        let hint = view.approval_answer("maybe").unwrap_err();
        assert!(hint.contains("answer y"), "{hint}");
    }

    #[test]
    fn plan_approvals_take_feedback_by_word_number_or_label() {
        let view = DialogView::with_choice(approval_dialog(true), REJECT_OPTION);
        assert_eq!(
            text(&view.option_lines(true)),
            vec![
                "    1. Approve · Leave plan mode.",
                "  ▸ 2. Keep planning · Stay in plan mode.",
            ]
        );
        for line in ["y", "yes", "1", "approve"] {
            let answer = approval_answer(&view, line);
            assert_eq!(answer.selected, vec!["approve"], "{line}");
            assert_eq!(answer.text, None, "{line}");
        }
        for (line, feedback) in [
            ("n keep the API", "keep the API"),
            ("no keep the API", "keep the API"),
            ("2 keep the API", "keep the API"),
            ("reject keep the API", "keep the API"),
            ("keep planning keep the API", "keep the API"),
            ("Keep planning, keep the API", "keep the API"),
        ] {
            let answer = approval_answer(&view, line);
            assert_eq!(answer.selected, vec!["reject"], "{line}");
            assert_eq!(answer.text.as_deref(), Some(feedback), "{line}");
        }
        let empty = approval_answer(&view, "");
        assert_eq!(empty.selected, vec!["reject"]);
        assert_eq!(empty.text, None);
        for line in ["a", "always"] {
            let hint = view.approval_answer(line).unwrap_err();
            assert!(hint.contains("only for tool approvals"), "{hint}");
        }
        let hint = view.approval_answer("approve carry on").unwrap_err();
        assert!(hint.contains("takes no feedback"), "{hint}");
        let hint = view.approval_answer("maybe").unwrap_err();
        assert!(hint.contains("n [feedback]"), "{hint}");
    }
}
