//! Plain output: finished lines are appended, and the input stays on the last row.

use super::line::Line;
use super::wrap::TAB_COLUMNS;
use crate::graphemes::{clusters, columns, width};
use crossterm::queue;
use crossterm::style::Print;
use std::io::Write;

/// The lines not written yet and the input row on the terminal.
#[derive(Default)]
pub(super) struct PlainLog {
    pending: Vec<Line>,
    shown: Option<String>,
}

impl PlainLog {
    /// Adds a finished line, written with the next frame.
    pub fn push(&mut self, line: Line) {
        self.pending.push(line);
    }

    /// Forgets the input row, after something else wrote to the terminal.
    pub fn invalidate(&mut self) {
        self.shown = None;
    }

    /// Writes the finished lines and the input row, when either changed.
    pub fn frame(
        &mut self,
        out: &mut impl Write,
        prompt: &str,
        input: &str,
        cols: usize,
    ) -> std::io::Result<()> {
        let row = input_row(prompt, input, cols);
        if self.pending.is_empty() && self.shown.as_deref() == Some(row.as_str()) {
            return Ok(());
        }
        self.flush(out, cols)?;
        queue!(out, Print(&row))?;
        self.shown = Some(row);
        out.flush()
    }

    /// Erases the input row and writes the finished lines.
    pub fn flush(&mut self, out: &mut impl Write, cols: usize) -> std::io::Result<()> {
        self.erase(out, cols)?;
        for line in self.pending.drain(..) {
            for part in line.text.split('\n') {
                let part: String = part.chars().filter(|c| !c.is_control()).collect();
                queue!(out, Print(part), Print("\r\n"))?;
            }
        }
        Ok(())
    }

    /// Erases the input row, or leaves it behind when it wrapped after a resize.
    pub fn erase(&mut self, out: &mut impl Write, cols: usize) -> std::io::Result<()> {
        let Some(shown) = self.shown.take() else {
            return Ok(());
        };
        match width(&shown) {
            0 => queue!(out, Print("\r")),
            width if width > cols => queue!(out, Print("\r\n")),
            width => queue!(out, Print(format!("\r{}\r", " ".repeat(width)))),
        }
    }
}

/// The prompt and input on one row, cut at the start when they are wider than the terminal.
pub(super) fn input_row(prompt: &str, input: &str, cols: usize) -> String {
    let cols = cols.max(1);
    let shown = input
        .replace('\n', "↵")
        .replace('\t', &" ".repeat(TAB_COLUMNS));
    let row: String = format!("{prompt}{shown}")
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    let mut cut = width(&row);
    if cut <= cols {
        return row;
    }
    cut -= cols - 1;
    let mut start = 0;
    for cluster in clusters(&row) {
        if cut == 0 {
            break;
        }
        cut = cut.saturating_sub(columns(cluster));
        start += cluster.len();
    }
    format!("…{}", &row[start..])
}
