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
use borril_kernel::{Dialog, DialogAnswer, DialogQuestion};

/// What answering a question did to a dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// The question was answered and the next one is shown.
    Next,
    /// Every question is answered.
    Done(Vec<DialogAnswer>),
}

/// A dialog being answered: the question shown, the highlighted option and the choices made.
#[derive(Clone, Debug)]
pub struct DialogView {
    dialog: Dialog,
    question: usize,
    cursor: usize,
    toggled: Vec<String>,
    answers: Vec<DialogAnswer>,
    moved: bool,
}

fn recommended_index(q: &DialogQuestion) -> usize {
    q.recommended
        .as_ref()
        .and_then(|r| q.options.iter().position(|o| &o.id == r))
        .unwrap_or(0)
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
            moved: false,
        }
    }

    /// The dialog being answered.
    pub fn dialog(&self) -> &Dialog {
        &self.dialog
    }

    /// The answers given so far, before the last question is answered.
    pub fn answered(&self) -> &[DialogAnswer] {
        &self.answers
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

    /// The question being answered with its numbered options. `cursor` marks the highlighted
    /// option, for a terminal that takes arrow keys.
    pub fn question_lines(&self, cursor: bool) -> Vec<Line> {
        let q = self.current();
        let count = self.dialog.questions.len();
        let mut lines = Vec::new();
        let number = if count > 1 {
            format!("({}/{count}) ", self.question + 1)
        } else {
            String::new()
        };
        lines.push(Line::new(
            format!("  {number}{}", clean_line(&q.text)),
            Tone::Plain,
        ));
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

    /// The prompt shown while the question waits, saying what to type.
    pub fn prompt(&self) -> String {
        let q = self.current();
        let n = q.options.len();
        let mut how = if q.multi_select {
            format!("choose 1-{n}, several with commas")
        } else {
            format!("choose 1-{n}")
        };
        if q.allow_free_text {
            how.push_str(", or type an answer");
        }
        format!("{how} › ")
    }

    /// Whether the person has moved the highlight, so an Enter on its own chooses what they
    /// picked rather than what the dialog started on.
    pub fn moved(&self) -> bool {
        self.moved
    }

    /// Moves the highlight up or down, wrapping around.
    pub fn move_cursor(&mut self, down: bool) {
        self.moved = true;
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

    /// Answers the question with a typed line, or with the highlight when the line is empty.
    ///
    /// A line of option numbers or ids, separated by commas or spaces, chooses them; any other
    /// line is the person's own words when the question allows them.
    ///
    /// # Errors
    ///
    /// Returns a hint when the line chooses nothing the question accepts.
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
                _ if q.allow_free_text => DialogAnswer::choose(q.id.clone(), self.toggled.clone())
                    .with_text(line.to_string()),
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
    use borril_kernel::DialogOption;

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
        assert_eq!(view.prompt(), "choose 1-2, or type an answer › ");
    }

    #[test]
    fn arrows_numbers_toggles_and_free_text_answer_every_question() {
        let mut view = DialogView::new(dialog());
        assert!(!view.moved());
        view.move_cursor(true);
        assert!(view.moved());
        assert_eq!(text(&view.question_lines(true))[1], "  ▸ 1. SQLite");
        assert!(view.submit("1,2").is_err(), "a single-select takes one");
        assert_eq!(view.submit(""), Ok(Step::Next));
        assert_eq!(view.prompt(), "choose 1-3, several with commas › ");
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
}
