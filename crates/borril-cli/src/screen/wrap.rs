//! Breaks text into rows no wider than the terminal, and finds which text a cell shows.
//!
//! Rows are ranges of the text itself, so a place in the text stays valid when the width
//! changes, and what is copied is the text and not what was drawn.

use super::line::{Flow, Line, Row, push_spaces, push_text, row_width};
use crate::graphemes::{clusters, columns};
use crate::theme::{Back, Style};
use std::borrow::Cow;
use std::ops::Range;

pub(super) const TAB_COLUMNS: usize = 4;

fn is_plain(text: &str) -> bool {
    text.bytes().all(|byte| matches!(byte, b' '..=b'~'))
}

fn drawn_columns(cluster: &str, cols: usize) -> usize {
    if cluster == "\t" {
        return TAB_COLUMNS.min(cols);
    }
    let columns = columns(cluster);
    if columns > cols { 0 } else { columns }
}

fn drawn(text: &str, cols: usize) -> Cow<'_, str> {
    if cols > 1 && !text.contains(char::is_control) {
        return Cow::Borrowed(text);
    }
    let mut shown = String::new();
    for cluster in clusters(text) {
        match drawn_columns(cluster, cols) {
            0 => {}
            columns if cluster == "\t" => shown.push_str(&" ".repeat(columns)),
            _ => shown.push_str(cluster),
        }
    }
    Cow::Owned(shown)
}

fn hang_of(flow: Flow, cols: usize) -> usize {
    match flow {
        Flow::Words { hang } if hang * 2 < cols => hang,
        _ => 0,
    }
}

/// The parts of `text` its rows show, at most `cols` columns each.
///
/// Text that flows by words breaks after spaces and beside wide characters, and only inside a
/// word that is longer than a row; the spaces at a break stay at the end of their row, where
/// they are not drawn. A character wider than a row is not drawn either.
pub(super) fn row_ranges(text: &str, flow: Flow, cols: usize) -> Vec<Range<usize>> {
    let cols = cols.max(1);
    if text.len() <= cols && is_plain(text) {
        return std::iter::once(0..text.len()).collect();
    }
    let words = matches!(flow, Flow::Words { .. });
    let hang = hang_of(flow, cols);
    let mut rows = Vec::new();
    let mut start = 0;
    let mut at = 0;
    let mut used = 0;
    let mut gap: Option<(usize, usize)> = None;
    for cluster in clusters(text) {
        let columns = drawn_columns(cluster, cols);
        let space = words && cluster == " ";
        let breaks_beside = words && columns > 1;
        if breaks_beside && used > hang {
            gap = Some((at, used));
        }
        while !space && columns > 0 && used + columns > cols && at > start {
            let (split, before) = gap.take().unwrap_or((at, used));
            rows.push(start..split);
            start = split;
            used = hang + (used - before);
        }
        at += cluster.len();
        used += columns;
        if (space || breaks_beside) && used > hang {
            gap = Some((at, used));
        }
    }
    rows.push(start..text.len());
    rows
}

/// How many rows a line takes, without building them.
pub(super) fn row_count(line: &Line, cols: usize) -> usize {
    if line.flow == Flow::Exact && is_plain(&line.text) {
        line.text.len().div_ceil(cols.max(1)).max(1)
    } else {
        row_ranges(&line.text, line.flow, cols).len()
    }
}

/// How many columns a part of `text` takes in rows `cols` wide.
pub(super) fn columns_between(text: &str, part: Range<usize>, cols: usize) -> usize {
    clusters(&text[part])
        .map(|cluster| drawn_columns(cluster, cols))
        .sum()
}

/// One row of a wrapped line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct WrappedRow {
    /// What is drawn.
    pub spans: Row,
    /// The part of the line's text the row shows.
    pub text: Range<usize>,
    indent: usize,
}

impl WrappedRow {
    /// The column at which the character at byte `at` of the line's `text` is drawn.
    pub fn column_of(&self, text: &str, at: usize, cols: usize) -> usize {
        let before = self.text.start..at.clamp(self.text.start, self.text.end);
        self.indent + columns_between(text, before, cols)
    }

    /// The bytes of the character the cell at column `col` shows, or the empty end of the row
    /// past its last character.
    pub fn character_at(&self, text: &str, col: usize, cols: usize) -> Range<usize> {
        let mut left = col.saturating_sub(self.indent);
        let mut at = self.text.start;
        for cluster in clusters(&text[self.text.clone()]) {
            let end = at + cluster.len();
            let columns = drawn_columns(cluster, cols);
            if left < columns {
                return at..end;
            }
            left -= columns;
            at = end;
        }
        at..at
    }
}

/// Builds the rows that show `ranges`, in order, of the text the styled `pieces` make up.
pub(super) fn build_rows(
    pieces: &[(&str, Style)],
    ranges: &[Range<usize>],
    flow: Flow,
    cols: usize,
) -> Vec<WrappedRow> {
    let words = matches!(flow, Flow::Words { .. });
    let back = pieces.last().map_or(Back::None, |(_, style)| style.back);
    let mut rows = Vec::with_capacity(ranges.len());
    let mut pieces = pieces.iter();
    let mut piece = pieces.next();
    let mut piece_start = 0;
    for range in ranges {
        let indent = if range.start == 0 {
            0
        } else {
            hang_of(flow, cols)
        };
        let mut spans = Row::new();
        push_spaces(&mut spans, indent, Style::default().on(back));
        while let Some((text, style)) = piece {
            let piece_end = piece_start + text.len();
            let from = range.start.max(piece_start);
            let to = range.end.min(piece_end);
            if from < to {
                let shown = drawn(&text[from - piece_start..to - piece_start], cols);
                push_text(&mut spans, &shown, *style);
            }
            if piece_end > range.end {
                break;
            }
            piece = pieces.next();
            piece_start = piece_end;
        }
        if words && let Some(last) = spans.last_mut() {
            last.text.truncate(last.text.trim_end_matches(' ').len());
        }
        rows.push(WrappedRow {
            spans,
            text: range.clone(),
            indent,
        });
    }
    rows
}

/// Wraps a line into rows at most `cols` wide.
///
/// When the line ends in text on a background, such as an added diff line, its rows are filled
/// with that background to the full width.
pub(super) fn wrap(line: &Line, cols: usize) -> Vec<WrappedRow> {
    let pieces = line.pieces();
    let ranges = row_ranges(&line.text, line.flow, cols);
    let mut rows = build_rows(&pieces, &ranges, line.flow, cols);
    if let Some((_, style)) = pieces.last()
        && style.back != Back::None
    {
        for row in &mut rows {
            let gap = cols.saturating_sub(row_width(&row.spans));
            push_spaces(&mut row.spans, gap, Style::default().on(style.back));
        }
    }
    rows
}
