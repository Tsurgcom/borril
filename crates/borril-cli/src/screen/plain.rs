//! The input row of plain output, kept on one terminal row.

use super::wrap::TAB_COLUMNS;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub(super) fn plain_row(prompt: &str, input: &str, cols: usize) -> String {
    let cols = cols.max(1);
    let shown = input
        .replace('\n', "↵")
        .replace('\t', &" ".repeat(TAB_COLUMNS));
    let raw: String = format!("{prompt}{shown}")
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    if raw.width() <= cols {
        return raw;
    }
    let limit = cols.saturating_sub(1);
    let mut tail = Vec::new();
    let mut width = 0;
    for c in raw.chars().rev() {
        let w = c.width().unwrap_or(0);
        if w == 0 {
            tail.push(c);
            continue;
        }
        if w > cols || width + w > limit {
            break;
        }
        tail.push(c);
        width += w;
    }
    let mut out = String::from("…");
    out.extend(tail.into_iter().rev());
    out
}
