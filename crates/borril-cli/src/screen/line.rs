//! Styled text before it is wrapped: tones, spans and logical lines, and the rows they become.

use crate::graphemes::width;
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

/// Where a line that is wider than the terminal continues on the next row.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Flow {
    /// Anywhere, so nothing moves: code, diffs, tables and tool output.
    #[default]
    Exact,
    /// Between words, with the rows after the first indented by `hang` columns: prose.
    Words {
        /// The indent of the rows after the first, such as the width of a list marker.
        hang: usize,
    },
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
    /// How it wraps.
    pub flow: Flow,
}

impl Line {
    /// Makes a line drawn in one tone.
    pub fn new(text: impl Into<String>, tone: Tone) -> Self {
        Self {
            text: text.into(),
            tone,
            spans: Vec::new(),
            flow: Flow::Exact,
        }
    }

    /// Makes a line of styled spans.
    pub fn styled(spans: Vec<Span>) -> Self {
        Self {
            text: spans.iter().map(|s| s.text.as_str()).collect(),
            tone: Tone::Plain,
            spans,
            flow: Flow::Exact,
        }
    }

    /// Makes a line drawn in one style.
    pub fn in_style(text: impl Into<String>, style: Style) -> Self {
        Self::styled(vec![Span::new(text, style)])
    }

    /// An empty line.
    pub fn blank() -> Self {
        Self::new("", Tone::Plain)
    }

    /// Makes the line wrap between words, with later rows indented by `hang` columns.
    pub fn prose(mut self, hang: usize) -> Self {
        self.flow = Flow::Words { hang };
        self
    }

    /// Puts `lead` before the line, which keeps wrapping as it did, to the right of it.
    pub fn led_by(mut self, lead: Span) -> Self {
        if self.spans.is_empty() {
            let style = self.tone.style();
            self.spans.push(Span::new(self.text, style));
        }
        let flow = match self.flow {
            Flow::Exact => Flow::Exact,
            Flow::Words { hang } => Flow::Words {
                hang: hang + width(&lead.text),
            },
        };
        self.spans.insert(0, lead);
        Self {
            flow,
            ..Self::styled(self.spans)
        }
    }

    /// The text in runs of one style.
    pub(crate) fn pieces(&self) -> Vec<(&str, Style)> {
        if self.spans.is_empty() {
            vec![(self.text.as_str(), self.tone.style())]
        } else {
            self.spans
                .iter()
                .map(|span| (span.text.as_str(), span.style))
                .collect()
        }
    }

    pub(super) fn split_newlines(self) -> Vec<Line> {
        if !self.text.contains('\n') {
            return vec![self];
        }
        self.text
            .split('\n')
            .map(|part| Line {
                flow: self.flow,
                ..Line::new(part, self.tone)
            })
            .collect()
    }
}

/// One terminal row of styled text.
pub type Row = Vec<Span>;

pub(super) fn push_text(row: &mut Row, text: &str, style: Style) {
    match row.last_mut() {
        _ if text.is_empty() => {}
        Some(span) if span.style == style => span.text.push_str(text),
        _ => row.push(Span::new(text, style)),
    }
}

pub(super) fn push_spaces(row: &mut Row, count: usize, style: Style) {
    push_text(row, &" ".repeat(count), style);
}

pub(super) fn row_width(row: &Row) -> usize {
    row.iter().map(|span| width(&span.text)).sum()
}
