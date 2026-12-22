//! Wraps styled text into rows no wider than the terminal.

use super::line::{Line, Row, Span, push_char};
use crate::theme::{Back, Style};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub(super) const TAB_COLUMNS: usize = 4;

fn mark_position(
    rows: &mut Vec<Row>,
    width: &mut usize,
    cols: usize,
    mark: Option<usize>,
    index: usize,
) -> Option<(usize, usize)> {
    if mark != Some(index) {
        return None;
    }
    if *width >= cols {
        rows.push(Row::new());
        *width = 0;
    }
    Some((rows.len() - 1, *width))
}

/// Splits styled text into rows at most `cols` wide, and finds the row and column of the
/// character at `mark`, counted in characters from the start.
pub(super) fn wrap_marked(
    spans: &[Span],
    cols: usize,
    mark: Option<usize>,
) -> (Vec<Row>, (usize, usize)) {
    let cols = cols.max(1);
    let mut rows = vec![Row::new()];
    let mut width = 0;
    let mut at = (0, 0);
    let mut index = 0;
    for span in spans {
        for c in span.text.chars() {
            if c == '\t' {
                for k in 0..TAB_COLUMNS {
                    if width + 1 > cols && width > 0 {
                        rows.push(Row::new());
                        width = 0;
                    }
                    if k == 0
                        && let Some(position) =
                            mark_position(&mut rows, &mut width, cols, mark, index)
                    {
                        at = position;
                    }
                    push_char(rows.last_mut().expect("a row"), ' ', span.style);
                    width += 1;
                }
                index += 1;
                continue;
            }
            if c.is_control() {
                if let Some(position) = mark_position(&mut rows, &mut width, cols, mark, index) {
                    at = position;
                }
                index += 1;
                continue;
            }
            let w = c.width().unwrap_or(0);
            if w > cols {
                if let Some(position) = mark_position(&mut rows, &mut width, cols, mark, index) {
                    at = position;
                }
                index += 1;
                continue;
            }
            if width + w > cols && width > 0 {
                rows.push(Row::new());
                width = 0;
            }
            if let Some(position) = mark_position(&mut rows, &mut width, cols, mark, index) {
                at = position;
            }
            push_char(rows.last_mut().expect("a row"), c, span.style);
            width += w;
            index += 1;
        }
    }
    if mark.is_some_and(|m| m >= index) {
        if width >= cols {
            rows.push(Row::new());
            at = (rows.len() - 1, 0);
        } else {
            at = (rows.len() - 1, width);
        }
    }
    (rows, at)
}

pub(super) fn row_width(row: &Row) -> usize {
    row.iter().map(|s| s.text.width()).sum()
}

/// Splits a line into rows at most `cols` wide.
///
/// When the line ends in text on a background, such as an added diff line, its last row is
/// filled with that background to the full width.
pub(super) fn wrap(line: &Line, cols: usize) -> Vec<Row> {
    let spans = line.spans();
    let mut rows = wrap_marked(&spans, cols, None).0;
    if let Some(style) = spans
        .last()
        .map(|s| s.style)
        .filter(|s| s.back != Back::None)
        && let Some(last) = rows.last_mut()
    {
        let fill = Style::default().on(style.back);
        for _ in row_width(last)..cols {
            push_char(last, ' ', fill);
        }
    }
    rows
}
