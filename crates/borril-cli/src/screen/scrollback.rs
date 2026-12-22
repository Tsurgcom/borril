//! The transcript: its lines, the part of it in view, and the selection.

use super::line::{Line, Row};
use super::selection::{Drag, Piece, Place, covered, invert, word_at};
use super::wrap::{WrappedRow, row_count, wrap};
use std::collections::{HashMap, VecDeque};

/// The most lines kept.
pub(super) const HISTORY_LINES: usize = 50_000;
/// How many of the oldest lines are dropped once more than [`HISTORY_LINES`] are kept.
pub(super) const HISTORY_DROP: usize = 5_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scroll {
    Follow,
    At(Place),
}

struct TailLine {
    line: Line,
    rows: Vec<WrappedRow>,
    start: usize,
}

/// The lines of the conversation and what part of them the view shows.
///
/// Lines and rows are numbered from the start of the session, so dropping old lines moves
/// nothing. The lines that are still changing, the tail, are numbered on from the finished
/// ones, so a line keeps its number when it is finished. Only the height of a finished line is
/// kept; its rows are built while it is in view.
pub(super) struct Scrollback {
    cols: usize,
    lines: VecDeque<Line>,
    starts: VecDeque<usize>,
    first_line: usize,
    first_row: usize,
    end_row: usize,
    tail: Vec<TailLine>,
    tail_rows: usize,
    in_view: HashMap<usize, Vec<WrappedRow>>,
    opening: usize,
    fresh_from: usize,
    scroll: Scroll,
    top: usize,
    height: usize,
    drag: Option<Drag>,
}

impl Scrollback {
    pub fn new(cols: usize) -> Self {
        Self {
            cols,
            lines: VecDeque::new(),
            starts: VecDeque::new(),
            first_line: 0,
            first_row: 0,
            end_row: 0,
            tail: Vec::new(),
            tail_rows: 0,
            in_view: HashMap::new(),
            opening: 0,
            fresh_from: 0,
            scroll: Scroll::Follow,
            top: 0,
            height: 0,
            drag: None,
        }
    }

    /// Adds a finished line, dropping the oldest ones past the limit.
    pub fn push(&mut self, line: Line) {
        self.starts.push_back(self.end_row);
        self.end_row += row_count(&line, self.cols);
        self.lines.push_back(line);
        if self.lines.len() > HISTORY_LINES {
            self.first_row = self.starts[HISTORY_DROP];
            self.first_line += HISTORY_DROP;
            self.lines.drain(..HISTORY_DROP);
            self.starts.drain(..HISTORY_DROP);
        }
    }

    /// Replaces the lines that are still changing, wrapping only those that differ.
    pub fn set_tail(&mut self, lines: Vec<Line>) {
        let mut old = std::mem::take(&mut self.tail).into_iter();
        self.tail_rows = 0;
        for line in lines.into_iter().flat_map(Line::split_newlines) {
            let rows = match old.next() {
                Some(same) if same.line == line => same.rows,
                _ => wrap(&line, self.cols),
            };
            let start = self.tail_rows;
            self.tail_rows += rows.len();
            self.tail.push(TailLine { line, rows, start });
        }
    }

    /// Makes the lines that were still changing finished ones.
    pub fn finish_tail(&mut self) {
        self.tail_rows = 0;
        for tail in std::mem::take(&mut self.tail) {
            self.push(tail.line);
        }
    }

    /// Wraps everything again when the width changed.
    pub fn set_cols(&mut self, cols: usize) {
        if self.cols == cols {
            return;
        }
        self.cols = cols;
        self.in_view.clear();
        self.end_row = self.first_row;
        for (line, start) in self.lines.iter().zip(&mut self.starts) {
            *start = self.end_row;
            self.end_row += row_count(line, cols);
        }
        self.tail_rows = 0;
        for tail in &mut self.tail {
            tail.rows = wrap(&tail.line, cols);
            tail.start = self.tail_rows;
            self.tail_rows += tail.rows.len();
        }
    }

    /// Starts an empty view below everything so far, which scrolling up still reaches.
    pub fn start_afresh(&mut self) {
        self.fresh_from = self.end_line();
        self.scroll = Scroll::Follow;
        self.drag = None;
    }

    /// Marks every line so far as decoration that is not part of the conversation.
    pub fn end_opening(&mut self) {
        self.opening = self.end_line();
    }

    /// The finished lines of the conversation, oldest first, and how many were dropped before
    /// them.
    pub fn conversation(&self) -> (impl ExactSizeIterator<Item = &Line>, usize) {
        (
            self.lines
                .iter()
                .skip(self.opening.saturating_sub(self.first_line)),
            self.first_line.saturating_sub(self.opening),
        )
    }

    /// Whether the view follows new output at the bottom.
    pub fn following(&self) -> bool {
        self.scroll == Scroll::Follow
    }

    /// Returns to the bottom and follows new output again.
    pub fn follow(&mut self) {
        self.scroll = Scroll::Follow;
    }

    /// The rows of a view `height` rows high, with the selection inverted.
    pub fn view(&mut self, height: usize) -> Vec<Row> {
        self.height = height;
        let bottom = self.bottom_top();
        self.top = match self.scroll {
            Scroll::Follow => bottom,
            Scroll::At(place) => self.row_of(place).clamp(self.first_row, bottom),
        };
        if self.top == bottom && self.drag.is_none() {
            self.scroll = Scroll::Follow;
        }
        let selected = self.drag.as_ref().and_then(Drag::selected);
        let cols = self.cols;
        let mut rows = Vec::with_capacity(height);
        let mut shown = self.end_line()..0;
        for row in self.top..self.top + height {
            let Some((number, index)) = self.locate(row) else {
                rows.push(Row::new());
                continue;
            };
            shown = shown.start.min(number)..number + 1;
            let (line, wrapped) = self.wrapped(number);
            let row = &wrapped[index];
            let covered = selected
                .and_then(|selected| covered(selected, number, &line.text))
                .map(|bytes| {
                    row.column_of(&line.text, bytes.start, cols)
                        ..row.column_of(&line.text, bytes.end, cols)
                })
                .filter(|cells| !cells.is_empty());
            rows.push(match covered {
                Some(cells) => invert(&row.spans, cells),
                None => row.spans.clone(),
            });
        }
        self.in_view.retain(|number, _| shown.contains(number));
        rows
    }

    /// How many rows of the transcript are below the view.
    pub fn rows_below(&self) -> usize {
        self.shown_rows().saturating_sub(self.top + self.height)
    }

    /// Scrolls by `delta` rows, up when negative; reaching the bottom follows new output again.
    pub fn scroll(&mut self, delta: isize) {
        let from = match self.scroll {
            Scroll::Follow => self.bottom_top(),
            Scroll::At(_) => self.top,
        };
        self.scroll_to(from.saturating_add_signed(delta));
    }

    /// Scrolls by a page, keeping one row of the last page in view.
    pub fn page(&mut self, down: bool) {
        let rows = self.height.saturating_sub(1).max(1) as isize;
        self.scroll(if down { rows } else { -rows });
    }

    /// Scrolls to the first row still kept.
    pub fn scroll_to_top(&mut self) {
        self.scroll_to(self.first_row);
    }

    fn scroll_to(&mut self, row: usize) {
        let bottom = self.bottom_top();
        self.top = row.clamp(self.first_row, bottom);
        let at_bottom = self.top == bottom;
        self.scroll = match &mut self.drag {
            Some(drag) => {
                drag.follows = at_bottom;
                Scroll::At(self.place_of(self.top))
            }
            None if at_bottom => Scroll::Follow,
            None => Scroll::At(self.place_of(self.top)),
        };
    }

    /// Begins a drag at a cell of the view, holding the text under the pointer still until it
    /// ends; with `word` it begins by selecting the word there.
    pub fn begin_drag(&mut self, col: usize, row: usize, word: bool) {
        self.end_drag();
        let mut piece = self.piece_at(col, row);
        if word
            && let Some(line) = self.line(piece.line)
            && let Some(bytes) = word_at(&line.text, piece.bytes.start)
        {
            piece.bytes = bytes;
        }
        let follows = self.following();
        self.scroll = Scroll::At(self.place_of(self.top));
        self.drag = Some(Drag {
            head: piece.clone(),
            selects: word && !piece.bytes.is_empty(),
            anchor: piece,
            pointer: (col, row),
            follows,
        });
    }

    /// Moves the drag's pointer to a cell, scrolling a row when it is past an edge.
    pub fn drag_to(&mut self, col: usize, row: usize) {
        if let Some(drag) = &mut self.drag {
            drag.pointer = (col, row);
            self.drag_on();
        }
    }

    /// Scrolls a row when the pointer is past an edge of the view and selects up to it.
    pub fn drag_on(&mut self) {
        let step = self.drag_step();
        if step != 0 {
            self.scroll(step);
        }
        let Some(drag) = &self.drag else {
            return;
        };
        let (col, row) = drag.pointer;
        let head = self.piece_at(col, row);
        if let Some(drag) = &mut self.drag {
            drag.selects |= head != drag.anchor;
            drag.head = head;
        }
    }

    /// Whether a drag is going on.
    pub fn dragging(&self) -> bool {
        self.drag.is_some()
    }

    /// Whether the drag's pointer rests past an edge that has more rows beyond it.
    pub fn drag_scrolls(&mut self) -> bool {
        self.drag_step() != 0
    }

    fn drag_step(&mut self) -> isize {
        let Some(drag) = &self.drag else {
            return 0;
        };
        let (_, row) = drag.pointer;
        let anchor = drag.anchor.start();
        if row >= self.height && self.top < self.bottom_top() {
            1
        } else if row == 0 && self.top > self.first_row && self.row_of(anchor) > self.top {
            -1
        } else {
            0
        }
    }

    /// Ends the drag and returns the text it selected, without the spaces that end its lines.
    pub fn take_selected(&mut self) -> Option<String> {
        let selected = self.end_drag()?.selected()?;
        let (from, to) = selected;
        let lines: Vec<&str> = (from.line.max(self.first_line)..=to.line)
            .filter_map(|number| {
                let text = self.line(number)?.text.as_str();
                let bytes = covered(selected, number, text)?;
                Some(text[bytes].trim_end_matches(' '))
            })
            .collect();
        let text = lines.join("\n");
        (!text.is_empty()).then_some(text)
    }

    /// Ends the drag, if there is one, and follows new output again if the view did before.
    pub fn end_drag(&mut self) -> Option<Drag> {
        let drag = self.drag.take()?;
        if drag.follows {
            self.scroll = Scroll::Follow;
        }
        Some(drag)
    }

    fn end_line(&self) -> usize {
        self.first_line + self.lines.len()
    }

    fn total_rows(&self) -> usize {
        self.end_row + self.tail_rows
    }

    fn bottom_top(&self) -> usize {
        let fresh = self
            .fresh_from
            .checked_sub(self.first_line)
            .map_or(self.first_row, |index| {
                self.starts.get(index).copied().unwrap_or(self.end_row)
            });
        self.shown_rows().saturating_sub(self.height).max(fresh)
    }

    /// Where the rows end that are worth scrolling to, before any blank lines at the end.
    fn shown_rows(&self) -> usize {
        let blank = |line: &Line| line.text.trim_end().is_empty();
        if let Some(last) = self.tail.iter().rposition(|tail| !blank(&tail.line)) {
            let last = &self.tail[last];
            return self.end_row + last.start + last.rows.len();
        }
        let blanks = self
            .lines
            .iter()
            .rev()
            .take_while(|line| blank(line))
            .count();
        let end = self.lines.len() - blanks;
        self.starts.get(end).copied().unwrap_or(self.end_row)
    }

    fn line(&self, number: usize) -> Option<&Line> {
        match number.checked_sub(self.end_line()) {
            Some(index) => self.tail.get(index).map(|tail| &tail.line),
            None => self.lines.get(number.checked_sub(self.first_line)?),
        }
    }

    fn wrapped(&mut self, number: usize) -> (&Line, &[WrappedRow]) {
        if let Some(index) = number.checked_sub(self.end_line()) {
            let tail = &self.tail[index];
            return (&tail.line, &tail.rows);
        }
        let line = &self.lines[number - self.first_line];
        let rows = self
            .in_view
            .entry(number)
            .or_insert_with(|| wrap(line, self.cols));
        (line, rows)
    }

    fn locate(&self, row: usize) -> Option<(usize, usize)> {
        if row < self.first_row || row >= self.total_rows() {
            return None;
        }
        if let Some(row) = row.checked_sub(self.end_row) {
            let index = self.tail.partition_point(|tail| tail.start <= row) - 1;
            return Some((self.end_line() + index, row - self.tail[index].start));
        }
        let index = self.starts.partition_point(|start| *start <= row) - 1;
        Some((self.first_line + index, row - self.starts[index]))
    }

    fn row_of(&mut self, place: Place) -> usize {
        if place.line < self.first_line {
            return self.first_row;
        }
        if self.line(place.line).is_none() {
            return self.total_rows();
        }
        let start = match place.line.checked_sub(self.end_line()) {
            Some(index) => self.end_row + self.tail[index].start,
            None => self.starts[place.line - self.first_line],
        };
        let (_, rows) = self.wrapped(place.line);
        start + rows.partition_point(|row| row.text.start <= place.byte) - 1
    }

    fn place_of(&mut self, row: usize) -> Place {
        match self.locate(row) {
            Some((line, index)) => Place {
                line,
                byte: self.wrapped(line).1[index].text.start,
            },
            None => Place {
                line: self.end_line() + self.tail.len(),
                byte: 0,
            },
        }
    }

    fn piece_at(&mut self, col: usize, row: usize) -> Piece {
        let cols = self.cols;
        let row = self.top + row.min(self.height.saturating_sub(1));
        if let Some((number, index)) = self.locate(row) {
            let (line, rows) = self.wrapped(number);
            return Piece {
                line: number,
                bytes: rows[index].character_at(&line.text, col, cols),
            };
        }
        let last = (self.end_line() + self.tail.len()).saturating_sub(1);
        let end = self.line(last).map_or(0, |line| line.text.len());
        Piece {
            line: last,
            bytes: end..end,
        }
    }
}
