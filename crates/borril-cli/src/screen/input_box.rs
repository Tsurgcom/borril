//! Lays out the input box: the name cell, the draft and the cursor.

use super::Live;
use super::line::{Row, Span};
use super::wrap::{row_width, wrap_marked};
use crate::theme::{Hue, Style};
use unicode_width::UnicodeWidthStr;

fn spaces(n: usize) -> Span {
    Span::new(" ".repeat(n), Style::default())
}

fn rule(n: usize) -> String {
    "─".repeat(n)
}

/// The input box's rows and where its cursor goes, relative to the box.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct InputBox {
    /// Every row of the box, top to bottom, none wider than the width it was laid out in.
    pub rows: Vec<Row>,
    /// The cursor's row.
    pub cursor_row: usize,
    /// The cursor's column.
    pub cursor_col: usize,
}

/// Lays out the input box `width` columns wide with at most `max_text` rows of text.
///
/// With `borders` the box is the outline of a name cell and a text cell, joined where the `:`
/// after the name sits; continuation rows line up under the text. A name that leaves no room
/// for text is shortened, then dropped. The text scrolls inside the box to keep the cursor
/// visible. `newer`, when given, is set into the right of the top border. Without borders the
/// box is its text rows only, led by the name and `:`.
pub(super) fn input_box(
    live: &Live,
    width: usize,
    max_text: usize,
    borders: bool,
    newer: Option<&str>,
) -> InputBox {
    let width = width.max(1);
    let border = Style::hue(Hue::Border);
    let borders = borders && width >= 5;
    let frame = if borders { 4 } else { 0 };
    let mut name = live.name.clone();
    if !name.is_empty() && width < frame + name.width() + 3 + 8 {
        let room = width.saturating_sub(frame + 3 + 8);
        name = if room >= 4 {
            crate::identity::shorten_middle(&name, room)
        } else {
            String::new()
        };
    }
    let name_width = name.width();
    let lead_width = if name.is_empty() { 0 } else { name_width + 3 };
    let text_width = width.saturating_sub(frame + lead_width).max(1);
    let total = live.input.chars().count();
    let placeholder = (live.cursor == total)
        .then_some(live.placeholder.as_deref())
        .flatten()
        .filter(|text| !text.is_empty());
    let mut parts = live.input.split('\n').peekable();
    let mut text_rows: Vec<Row> = Vec::new();
    let mut cursor = None;
    let mut start = 0;
    while let Some(part) = parts.next() {
        let last = parts.peek().is_none();
        let len = part.chars().count();
        let here = cursor.is_none() && live.cursor <= start + len;
        let mark = here.then(|| live.cursor - start);
        let mut spans = vec![Span::new(part, Style::default())];
        if last && let Some(text) = placeholder {
            spans.push(Span::new(text, border));
        }
        let (rows, at) = wrap_marked(&spans, text_width, mark);
        if here {
            cursor = Some((text_rows.len() + at.0, at.1));
        }
        start += len + 1;
        text_rows.extend(rows);
    }
    let cursor = cursor.unwrap_or((text_rows.len().saturating_sub(1), 0));
    let visible = text_rows.len().min(max_text.max(1));
    let first = cursor
        .0
        .saturating_sub(visible - 1)
        .min(text_rows.len() - visible);
    let joint = 2 + name_width + 1;
    let mut rows = Vec::new();
    if borders {
        let right = if name.is_empty() {
            width - 2
        } else {
            width - joint - 2
        };
        let mut top = vec![Span::new("┌", border)];
        if !name.is_empty() {
            top.push(Span::new(rule(joint - 1), border));
            top.push(Span::new("┬", border));
        }
        match newer.filter(|label| label.width() + 4 <= right) {
            Some(label) => {
                top.push(Span::new(rule(right - label.width() - 3), border));
                top.push(Span::new(" ", border));
                top.push(Span::new(label, Style::hue(Hue::Accent)));
                top.push(Span::new(" ─", border));
            }
            None => top.push(Span::new(rule(right), border)),
        }
        top.push(Span::new("┐", border));
        rows.push(top);
    }
    for (i, text) in text_rows[first..first + visible].iter().enumerate() {
        let mut row = Vec::new();
        if borders {
            row.push(Span::new("│", border));
            row.push(spaces(1));
        }
        if !name.is_empty() {
            if i == 0 {
                row.push(Span::new(name.clone(), Style::default()));
                row.push(spaces(1));
                row.push(Span::new(":", border));
            } else {
                row.push(spaces(name_width + 2));
            }
            row.push(spaces(1));
        }
        let used = row_width(text);
        row.extend(text.iter().cloned());
        if borders {
            row.push(spaces(text_width.saturating_sub(used) + 1));
            row.push(Span::new("│", border));
        }
        rows.push(row);
    }
    if borders {
        let mut bottom = vec![Span::new("└", border)];
        if name.is_empty() {
            bottom.push(Span::new(rule(width - 2), border));
        } else {
            bottom.push(Span::new(rule(joint - 1), border));
            bottom.push(Span::new("┴", border));
            bottom.push(Span::new(rule(width - joint - 2), border));
        }
        bottom.push(Span::new("┘", border));
        rows.push(bottom);
    }
    let lead = usize::from(borders) * 2 + lead_width;
    InputBox {
        rows,
        cursor_row: usize::from(borders) + cursor.0 - first,
        cursor_col: lead + cursor.1,
    }
}
