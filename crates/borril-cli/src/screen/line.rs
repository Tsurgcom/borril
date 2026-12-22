//! Styled text before it is wrapped: tones, spans and logical lines, and the rows they become.

use crate::theme::{Hue, Style};

/// How a whole line of text is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    /// Default colours.
    Plain,
    /// Secondary text: reasoning, status, host output.
    Dim,
    /// Errors.
    Error,
    /// The prompt.
    Prompt,
    /// Warnings and questions.
    Notice,
}

impl Tone {
    /// The style a line of this tone is drawn in.
    pub fn style(self) -> Style {
        match self {
            Tone::Plain => Style::default(),
            Tone::Dim => Style::hue(Hue::Muted).dim(),
            Tone::Error => Style::hue(Hue::Error),
            Tone::Prompt => Style::hue(Hue::Accent).bold(),
            Tone::Notice => Style::hue(Hue::Warn),
        }
    }
}

/// A run of text in one style.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Span {
    /// The text, already cleaned of control characters.
    pub text: String,
    /// How it is drawn.
    pub style: Style,
}

impl Span {
    /// Makes a span.
    pub fn new(text: impl Into<String>, style: Style) -> Self {
        Self {
            text: text.into(),
            style,
        }
    }
}

/// One logical line: wraps over as many rows as the terminal width needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    /// The text without styling, already cleaned of control characters.
    pub text: String,
    /// How a line without spans is drawn.
    pub tone: Tone,
    /// Styled pieces of `text`, or empty when the whole line is drawn in `tone`.
    pub spans: Vec<Span>,
}

impl Line {
    /// Makes a line drawn in one tone.
    pub fn new(text: impl Into<String>, tone: Tone) -> Self {
        Self {
            text: text.into(),
            tone,
            spans: Vec::new(),
        }
    }

    /// Makes a line of styled spans.
    pub fn styled(spans: Vec<Span>) -> Self {
        Self {
            text: spans.iter().map(|s| s.text.as_str()).collect(),
            tone: Tone::Plain,
            spans,
        }
    }

    /// An empty line.
    pub fn blank() -> Self {
        Self::new("", Tone::Plain)
    }

    /// The line's spans, one for a line drawn in a single tone.
    pub fn spans(&self) -> Vec<Span> {
        if self.spans.is_empty() {
            vec![Span::new(self.text.clone(), self.tone.style())]
        } else {
            self.spans.clone()
        }
    }
}

pub(super) fn line_parts(line: &Line) -> Vec<Line> {
    if line.text.contains('\n') {
        line.text
            .split('\n')
            .map(|part| Line::new(part, line.tone))
            .collect()
    } else {
        vec![line.clone()]
    }
}

/// One terminal row of styled text.
pub type Row = Vec<Span>;

pub(super) fn push_char(row: &mut Row, c: char, style: Style) {
    match row.last_mut() {
        Some(span) if span.style == style => span.text.push(c),
        _ => row.push(Span::new(c.to_string(), style)),
    }
}

pub(super) fn coalesce(row: Row) -> Row {
    let mut out: Row = Vec::with_capacity(row.len());
    for span in row {
        match out.last_mut() {
            Some(last) if last.style == span.style => last.text.push_str(&span.text),
            _ if span.text.is_empty() => {}
            _ => out.push(span),
        }
    }
    out
}
