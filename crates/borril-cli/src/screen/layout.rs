//! Shares the terminal's rows between what is pinned around the transcript.

use super::Live;
use super::input_box::{InputBox, input_box};
use super::line::{Line, Row};
use super::wrap::wrap;

const MIN_ROWS_FOR_STATUS: usize = 4;
pub(super) const MIN_ROWS_FOR_BORDERS: usize = 8;

/// Lines shown together, such as a dialog or a menu, and which of them stay visible when there
/// are too few rows for all.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Block {
    /// The lines, top to bottom.
    pub lines: Vec<Line>,
    /// The highlighted line, kept first of all, then the lines nearest to it. Without one the
    /// last lines are kept.
    pub focus: Option<usize>,
    /// A line kept right after the highlighted one, such as a dialog's question.
    pub keep: Option<usize>,
}

impl Block {
    fn by_importance(&self) -> Vec<usize> {
        let len = self.lines.len();
        let mut order = Vec::with_capacity(len + 2);
        match self.focus {
            Some(focus) => {
                order.push(focus);
                order.extend(self.keep);
                for distance in 1..len {
                    order.push(focus + distance);
                    order.extend(focus.checked_sub(distance));
                }
            }
            None => order.extend((0..len).rev()),
        }
        order.retain(|index| *index < len);
        order
    }

    /// The rows that fit in `budget`, each with the index of its line.
    fn fit(&self, cols: usize, budget: usize) -> Vec<(usize, Row)> {
        let mut wrapped: Vec<Vec<Row>> = self
            .lines
            .iter()
            .map(|line| wrap(line, cols).into_iter().map(|row| row.spans).collect())
            .collect();
        let mut taken = vec![0; wrapped.len()];
        let mut left = budget;
        for index in self.by_importance() {
            if taken[index] == 0 {
                taken[index] = wrapped[index].len().min(left);
                left -= taken[index];
            }
        }
        for (rows, taken) in wrapped.iter_mut().zip(taken) {
            rows.truncate(taken);
        }
        wrapped
            .into_iter()
            .enumerate()
            .flat_map(|(index, rows)| rows.into_iter().map(move |row| (index, row)))
            .collect()
    }
}

/// Everything pinned below the transcript, and the rows left for it.
pub(super) struct Chrome {
    pub transcript_rows: usize,
    /// How many empty rows part the transcript from what is pinned below it.
    pub gap: usize,
    pub dock: Vec<Row>,
    /// The menu's rows, each with the index of its line.
    pub menu: Vec<(usize, Row)>,
    pub input: InputBox,
    pub status: Option<Row>,
}

/// Lays out the chrome of a terminal `rows` high in `cols` columns.
///
/// The input box, the status bar and the gap come first, then the menu, then the dock; the
/// transcript gets what is left. A short terminal loses the gap, the outline of the box and
/// the status bar.
pub(super) fn chrome(live: &Live, cols: usize, rows: usize) -> Chrome {
    let status = live
        .status
        .as_ref()
        .filter(|_| rows >= MIN_ROWS_FOR_STATUS)
        .map(|line| wrap(line, cols).swap_remove(0).spans);
    let borders = rows >= MIN_ROWS_FOR_BORDERS;
    let max_text = if borders { rows * 2 / 5 - 2 } else { rows / 4 };
    let input = input_box(live, cols, max_text, borders);
    let gap = usize::from(borders);
    let mut left = rows.saturating_sub(input.rows.len() + usize::from(status.is_some()) + gap);
    let menu = live.menu.fit(cols, left);
    left -= menu.len();
    let dock: Vec<Row> = live
        .dock
        .fit(cols, left)
        .into_iter()
        .map(|(_, row)| row)
        .collect();
    Chrome {
        transcript_rows: left - dock.len(),
        gap,
        dock,
        menu,
        input,
        status,
    }
}
