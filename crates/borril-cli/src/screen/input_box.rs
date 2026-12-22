//! Lays out the input box: the name cell, the draft and the cursor.

use super::Live;
use super::line::{Flow, Row, Span, push_spaces, row_width};
use super::wrap::{build_rows, columns_between, row_ranges};
use crate::graphemes::{clusters, width};
use crate::identity::shorten_middle;
use crate::theme::{Hue, Style};
use std::ops::Range;

const DRAFT: Flow = Flow::Words { hang: 0 };
const BORDER: Style = Style::hue(Hue::Border);
const MIN_TEXT_COLUMNS: usize = 8;

/// The input box's rows and where its cursor goes, relative to the box.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct InputBox {
    /// Every row of the box, top to bottom, none wider than the width it was laid out in.
    pub rows: Vec<Row>,
    /// The cursor's row.
    pub cursor_row: usize,
    /// The cursor's column.
    pub cursor_col: usize,
    /// Where each character of the draft is drawn.
    pub places: Places,
    label_room: usize,
}

/// A row of the draft: the first character it shows, its text, and whether the same line goes
/// on in the next row.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Cell {
    from: usize,
    text: String,
    goes_on: bool,
}

/// Where the characters of the draft are drawn, relative to the box.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Places {
    first_row: usize,
    left: usize,
    cols: usize,
    cells: Vec<Cell>,
}

impl Places {
    /// The position in the draft, in characters, a click at a cell of the box puts the cursor
    /// at, or `None` on its outline.
    pub fn char_at(&self, row: usize, col: usize) -> Option<usize> {
        let cell = self.cells.get(row.checked_sub(self.first_row)?)?;
        let mut left = col.saturating_sub(self.left);
        let mut at = cell.from;
        let mut last = at;
        for cluster in clusters(&cell.text) {
            let columns = columns_between(cluster, 0..cluster.len(), self.cols);
            if left < columns {
                return Some(at);
            }
            left -= columns;
            last = at;
            at += cluster.chars().count();
        }
        Some(if cell.goes_on { last } else { at })
    }
}

impl InputBox {
    /// Sets a few words into the right of the top border, when there is one with room.
    pub fn set_label(&mut self, label: &str) {
        let taken = width(label) + 3;
        if taken >= self.label_room {
            return;
        }
        let top = &mut self.rows[0];
        let right = "─┐";
        let covered = "─".repeat(taken) + "┐";
        if let Some(edge) = top.last_mut() {
            edge.text.truncate(edge.text.len() - covered.len());
        }
        top.push(Span::new(format!(" {label} "), Style::hue(Hue::Accent)));
        top.push(Span::new(right, BORDER));
    }
}

/// Lays out the input box `cols` columns wide with at most `max_text` rows of text.
///
/// With `borders` the box is the outline of a name cell and a text cell, joined where the `:`
/// after the name sits while the text takes one row, and a plain outline once it takes more;
/// continuation rows line up under the text. A name that leaves no room
/// for text is shortened, then dropped. The text scrolls inside the box to keep the cursor
/// visible. Without borders the box is its text rows only, led by the name and `:`.
pub(super) fn input_box(live: &Live, cols: usize, max_text: usize, borders: bool) -> InputBox {
    let cols = cols.max(1);
    let borders = borders && cols >= 5;
    let frame = if borders { 4 } else { 0 };
    let name = fitting_name(&live.name, cols.saturating_sub(frame));
    let joint = (!name.is_empty()).then(|| width(&name) + 2);
    let lead = joint.map_or(0, |joint| joint + 1);
    let text_cols = cols.saturating_sub(frame + lead).max(1);
    let draft = draft(live, text_cols, max_text.max(1));

    let edge = |left: &str, joint_mark: &str, right: &str| {
        let name_cell = joint.map_or(String::new(), |joint| "─".repeat(joint) + joint_mark);
        let text_cell = "─".repeat(cols - 2 - lead);
        vec![Span::new(
            format!("{left}{name_cell}{text_cell}{right}"),
            BORDER,
        )]
    };
    let (above, below) = if draft.rows.len() > 1 {
        ("─", "─")
    } else {
        ("┬", "┴")
    };
    let mut rows = Vec::with_capacity(draft.rows.len() + 2);
    if borders {
        rows.push(edge("┌", above, "┐"));
    }
    for (index, text) in draft.rows.into_iter().enumerate() {
        let mut row = Row::new();
        if borders {
            row.push(Span::new("│", BORDER));
            push_spaces(&mut row, 1, Style::default());
        }
        if joint.is_some() && index == 0 {
            row.push(Span::new(format!("{name} "), Style::default()));
            row.push(Span::new(":", BORDER));
            push_spaces(&mut row, 1, Style::default());
        } else {
            push_spaces(&mut row, lead, Style::default());
        }
        let padding = text_cols.saturating_sub(row_width(&text)) + 1;
        row.extend(text);
        if borders {
            push_spaces(&mut row, padding, Style::default());
            row.push(Span::new("│", BORDER));
        }
        rows.push(row);
    }
    if borders {
        rows.push(edge("└", below, "┘"));
    }
    InputBox {
        rows,
        cursor_row: usize::from(borders) + draft.cursor.0,
        cursor_col: frame / 2 + lead + draft.cursor.1,
        places: Places {
            first_row: usize::from(borders),
            left: frame / 2 + lead,
            cols: text_cols,
            cells: draft.cells,
        },
        label_room: if borders { cols - 2 - lead } else { 0 },
    }
}

fn fitting_name(name: &str, cols: usize) -> String {
    let room = cols.saturating_sub(3 + MIN_TEXT_COLUMNS);
    if width(name) <= room {
        name.to_string()
    } else if room >= 4 {
        shorten_middle(name, room)
    } else {
        String::new()
    }
}

struct Draft {
    rows: Vec<Row>,
    cursor: (usize, usize),
    cells: Vec<Cell>,
}

struct DraftRow {
    line: usize,
    range: Range<usize>,
    typed: Range<usize>,
}

fn draft(live: &Live, cols: usize, max_rows: usize) -> Draft {
    let cursor = live
        .input
        .char_indices()
        .nth(live.cursor)
        .map_or(live.input.len(), |(at, _)| at);
    let placeholder = live
        .placeholder
        .as_deref()
        .filter(|_| cursor == live.input.len())
        .unwrap_or_default();
    let mut lines: Vec<&str> = live.input.split('\n').collect();
    let last = lines.len() - 1;
    let typed_last = lines[last];
    let last_line = format!("{typed_last}{placeholder}");
    lines[last] = &last_line;

    let mut rows: Vec<DraftRow> = Vec::new();
    let mut cursor_at = (0, 0);
    let mut start = 0;
    for (index, line) in lines.iter().enumerate() {
        let typed = if index == last { typed_last } else { line };
        let mut ranges = row_ranges(line, DRAFT, cols);
        if (start..=start + typed.len()).contains(&cursor) {
            let (row, column) = cursor_cell(line, &mut ranges, cursor - start, cols);
            cursor_at = (rows.len() + row, column);
        }
        rows.extend(ranges.into_iter().map(|range| DraftRow {
            line: index,
            typed: start + range.start.min(typed.len())..start + range.end.min(typed.len()),
            range,
        }));
        start += typed.len() + 1;
    }

    let visible = rows.len().min(max_rows);
    let first = cursor_at
        .0
        .saturating_sub(visible - 1)
        .min(rows.len() - visible);
    let cells = (first..first + visible)
        .map(|index| {
            let row = &rows[index];
            let next = rows.get(index + 1).filter(|next| next.line == row.line);
            Cell {
                from: live.input[..row.typed.start].chars().count(),
                text: live.input[row.typed.clone()].to_string(),
                goes_on: next.is_some_and(|next| !next.typed.is_empty()),
            }
        })
        .collect();
    let shown = rows[first..first + visible]
        .chunk_by(|a, b| a.line == b.line)
        .flat_map(|rows| {
            let ranges: Vec<Range<usize>> = rows.iter().map(|row| row.range.clone()).collect();
            let pieces = if rows[0].line == last {
                vec![(typed_last, Style::default()), (placeholder, BORDER)]
            } else {
                vec![(lines[rows[0].line], Style::default())]
            };
            build_rows(&pieces, &ranges, DRAFT, cols)
        })
        .map(|row| row.spans)
        .collect();
    Draft {
        rows: shown,
        cursor: (cursor_at.0 - first, cursor_at.1),
        cells,
    }
}

fn cursor_cell(
    line: &str,
    ranges: &mut Vec<Range<usize>>,
    at: usize,
    cols: usize,
) -> (usize, usize) {
    let row = ranges.partition_point(|range| range.start <= at) - 1;
    let column = columns_between(line, ranges[row].start..at, cols);
    if column >= cols && at == line.len() {
        ranges.push(at..at);
        return (row + 1, 0);
    }
    (row, column.min(cols))
}
