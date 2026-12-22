//! The mouse selection over the transcript.

use super::line::{Row, push_char};
use unicode_width::UnicodeWidthChar;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Selection {
    pub(super) anchor: (usize, usize),
    pub(super) head: (usize, usize),
}

impl Selection {
    pub(super) fn ordered(&self) -> ((usize, usize), (usize, usize)) {
        if self.anchor <= self.head {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }

    pub(super) fn columns(&self, row: usize) -> Option<(usize, usize)> {
        let (start, end) = self.ordered();
        if row < start.0 || row > end.0 {
            return None;
        }
        let from = if row == start.0 { start.1 } else { 0 };
        let to = if row == end.0 { end.1 + 1 } else { usize::MAX };
        Some((from, to))
    }
}

pub(super) fn invert(row: &Row, from: usize, to: usize) -> Row {
    let mut out = Row::new();
    let mut col = 0;
    for span in row {
        for c in span.text.chars() {
            let style = if col >= from && col < to {
                span.style.inverse()
            } else {
                span.style
            };
            push_char(&mut out, c, style);
            col += c.width().unwrap_or(0);
        }
    }
    out
}

pub(super) fn row_text(row: &Row, from: usize, to: usize) -> String {
    let mut out = String::new();
    let mut col = 0;
    for span in row {
        for c in span.text.chars() {
            if col >= from && col < to {
                out.push(c);
            }
            col += c.width().unwrap_or(0);
        }
    }
    out
}
