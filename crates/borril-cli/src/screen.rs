//! The terminal screen: a scrollable transcript above an input box, menu and status bar that
//! stay pinned to the bottom, drawn on the alternate screen; or appended plain text.

mod input_box;
mod line;
mod plain;
mod selection;
#[cfg(test)]
mod tests;
mod wrap;

pub use line::{Line, Row, Span, Tone};

use crate::terminfo::{Capabilities, Charset};
use crate::theme::{Style, Theme};
use base64::Engine;
use crossterm::cursor::{MoveTo, Show};
use crossterm::queue;
use crossterm::style::{Attribute, Print, SetAttribute, SetBackgroundColor, SetForegroundColor};
use crossterm::terminal::{Clear, ClearType};
use input_box::input_box;
use line::{coalesce, line_parts};
use plain::plain_row;
use selection::{Selection, invert, row_text};
use std::collections::{HashMap, VecDeque};
use std::io::Write;
use unicode_width::UnicodeWidthStr;
use wrap::wrap;

const BEGIN_SYNC: &str = "\u{1b}[?2026h";
const END_SYNC: &str = "\u{1b}[?2026l";
const ENTER_ALTERNATE: &str = "\u{1b}[?1049h";
const LEAVE_ALTERNATE: &str = "\u{1b}[?1049l";
const HISTORY_LINES: usize = 50_000;
const HISTORY_DROP: usize = 5_000;
const CACHED_LINES: usize = 4_096;
const EXIT_LINES: usize = 2_000;
const WHEEL_ROWS: usize = 3;

/// What is drawn around the transcript and redrawn on every change.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Live {
    /// The end of the transcript that is still changing, such as the reply being streamed and
    /// running tool calls; it scrolls with the transcript.
    pub tail: Vec<Line>,
    /// Lines pinned just above the input box, such as the busy line and a dialog.
    pub dock: Vec<Line>,
    /// Indices in `dock` that layout keeps first when rows are short, such as a dialog's
    /// selected option and its question.
    pub dock_keep: Vec<usize>,
    /// The prompt before the input in plain output.
    pub prompt: String,
    /// The name in the input box's first cell, already shortened.
    pub name: String,
    /// The input as typed, with newlines.
    pub input: String,
    /// A placeholder shown after the input while the cursor is at its end.
    pub placeholder: Option<String>,
    /// The cursor's position in `input`, in characters.
    pub cursor: usize,
    /// The completion or selector menu, drawn just above the input box.
    pub menu: Vec<Line>,
    /// The index in `menu` of the highlighted item, which layout keeps when rows are short.
    pub menu_selected: Option<usize>,
    /// The status bar under the input box.
    pub status: Option<Line>,
}

fn fit(heights: &[usize], priority: &[usize], budget: usize) -> Vec<usize> {
    let mut take = vec![0; heights.len()];
    let mut left = budget;
    for &index in priority {
        if left == 0 {
            break;
        }
        if index >= heights.len() || take[index] > 0 {
            continue;
        }
        take[index] = heights[index].min(left);
        left -= take[index];
    }
    take
}

fn nearest_first(selected: usize, len: usize) -> Vec<usize> {
    let mut order = Vec::new();
    if selected < len {
        order.push(selected);
    }
    for distance in 1..len {
        if selected + distance < len {
            order.push(selected + distance);
        }
        if selected >= distance && selected - distance < len {
            order.push(selected - distance);
        }
    }
    order
}

/// How the screen writes to the terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Output {
    /// Draws the full-screen view, with colours when `color` is set.
    Rich {
        /// Whether to use colours and attributes.
        color: bool,
    },
    /// Appends text only: no colours and no cursor movement.
    Plain,
}

/// What a terminal row showed in the last frame, for the mouse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hit {
    /// The transcript.
    Transcript,
    /// A row of the menu, drawn from the menu line at this index.
    Menu(usize),
    /// Anything else, such as the input box or the status bar.
    Other,
}

#[derive(Clone, Debug, Default)]
struct View {
    top: usize,
    height: usize,
    menu: Vec<(usize, usize)>,
}

/// Draws the conversation full screen: a transcript that scrolls above an input box, a menu
/// and a status bar pinned to the bottom.
///
/// Rows are numbered from the start of the session, so new output never moves what a
/// scrolled-up reader is looking at. Each line's height at the current width is kept, so a
/// frame wraps only the lines it shows and a resize rewraps once. Changes are written together
/// by [`Screen::frame`] inside one synchronized update, rewriting only the rows that changed.
/// Plain output appends text instead.
pub struct Screen<W: Write> {
    out: W,
    cols: usize,
    rows: usize,
    output: Output,
    theme: Theme,
    caps: Capabilities,
    live: Live,
    pending: Vec<Line>,
    plain_input: Option<String>,
    history: VecDeque<Line>,
    starts: VecDeque<usize>,
    first_line: usize,
    base: usize,
    end: usize,
    wrap_cols: usize,
    rewrap: bool,
    cache: HashMap<usize, Vec<Row>>,
    tail_rows: Vec<Row>,
    tail_starts: Vec<bool>,
    follow: bool,
    top: usize,
    floor_line: Option<usize>,
    view: View,
    selection: Option<Selection>,
    drawn: Vec<Row>,
    drawn_cursor: (usize, usize),
    entered: bool,
    title: Option<String>,
    title_shown: bool,
    state: crate::terminal::ScreenState,
}

impl<W: Write> Screen<W> {
    /// Draws on `out`, `cols` columns wide and `rows` high.
    pub fn new(out: W, cols: usize, rows: usize, output: Output, theme: Theme) -> Self {
        let cols = if cols == 0 { 80 } else { cols };
        Self {
            out,
            cols,
            rows: if rows == 0 { 24 } else { rows },
            output,
            theme,
            caps: Capabilities::default(),
            live: Live::default(),
            pending: Vec::new(),
            plain_input: None,
            history: VecDeque::new(),
            starts: VecDeque::new(),
            first_line: 0,
            base: 0,
            end: 0,
            wrap_cols: cols.saturating_sub(1).max(1),
            rewrap: false,
            cache: HashMap::new(),
            tail_rows: Vec::new(),
            tail_starts: Vec::new(),
            follow: true,
            top: 0,
            floor_line: None,
            view: View::default(),
            selection: None,
            drawn: Vec::new(),
            drawn_cursor: (0, 0),
            entered: false,
            title: None,
            title_shown: false,
            state: crate::terminal::ScreenState::new(),
        }
    }

    /// Shares the screen state with the terminal guard, so restoring the terminal resets the
    /// title and leaves the alternate screen only when this screen changed them.
    pub fn set_state(&mut self, state: crate::terminal::ScreenState) {
        self.state = state;
    }

    /// Sets what the terminal can draw: its character set, colour depth and background.
    pub fn set_capabilities(&mut self, caps: Capabilities) {
        if self.caps != caps {
            self.caps = caps;
            self.drawn.clear();
        }
    }

    /// Sets the terminal title to `sequence`, an OSC sequence from [`crate::terminal`].
    pub fn set_title(&mut self, sequence: String) {
        if self.output != Output::Plain && self.title.as_deref() != Some(sequence.as_str()) {
            self.title = Some(sequence);
            self.title_shown = false;
        }
    }

    /// Records a new terminal size; the next frame redraws every row and, when the width
    /// changed, rewraps the transcript once, keeping the line at the top of the view.
    pub fn resize(&mut self, cols: usize, rows: usize) {
        let cols = cols.max(1);
        let rows = rows.max(1);
        if self.cols == cols && self.rows == rows {
            return;
        }
        if self.output != Output::Plain {
            self.drawn.clear();
            if cols.saturating_sub(1).max(1) != self.wrap_cols {
                self.rewrap = true;
            }
        }
        self.cols = cols;
        self.rows = rows;
    }

    /// Forgets what is drawn, after something else wrote to the terminal.
    pub fn invalidate(&mut self) {
        self.drawn.clear();
        self.plain_input = None;
    }

    /// The terminal width.
    pub fn cols(&self) -> usize {
        self.cols
    }

    /// The terminal height.
    pub fn rows(&self) -> usize {
        self.rows
    }

    /// Replaces the theme and makes the next frame redraw every row, the transcript included.
    pub fn set_theme(&mut self, theme: Theme) {
        if self.theme != theme {
            self.theme = theme;
            self.drawn.clear();
        }
    }

    /// Replaces what is drawn around the transcript, on the next frame.
    pub fn set_live(&mut self, live: Live) {
        self.live = live;
    }

    #[cfg(test)]
    pub(crate) fn live(&self) -> &Live {
        &self.live
    }

    /// Adds lines to the transcript, where they stay.
    pub fn print(&mut self, lines: &[Line]) {
        if self.output == Output::Plain {
            self.pending.extend_from_slice(lines);
            return;
        }
        for line in lines.iter().flat_map(line_parts) {
            let height = wrap(&line, self.wrap_cols).len();
            self.starts.push_back(self.end);
            self.end += height;
            self.history.push_back(line);
        }
        if self.history.len() > HISTORY_LINES {
            let drop = HISTORY_DROP.min(self.history.len());
            self.base = self.starts.get(drop).copied().unwrap_or(self.end);
            self.history.drain(..drop);
            self.starts.drain(..drop);
            self.first_line += drop;
            self.top = self.top.max(self.base);
            if self.selection.is_some_and(|s| s.ordered().0.0 < self.base) {
                self.selection = None;
            }
        }
    }

    /// Whether the view follows new output at the bottom of the transcript.
    pub fn following(&self) -> bool {
        self.follow
    }

    /// Returns to the bottom of the transcript and follows new output again.
    pub fn follow(&mut self) {
        self.follow = true;
    }

    fn floor(&self) -> usize {
        match self.floor_line {
            Some(line) => line
                .checked_sub(self.first_line)
                .and_then(|i| self.starts.get(i).copied())
                .unwrap_or(self.end),
            None => self.base,
        }
    }

    fn max_top(&self) -> usize {
        let total = self.end + self.tail_rows.len();
        total
            .saturating_sub(self.view.height)
            .max(self.floor().min(total))
            .max(self.base)
    }

    /// Scrolls the transcript by `delta` rows, up when negative; reaching the bottom follows
    /// new output again.
    pub fn scroll(&mut self, delta: isize) {
        if self.output == Output::Plain {
            return;
        }
        let max_top = self.max_top();
        let current = if self.follow { max_top } else { self.top };
        let next = if delta < 0 {
            current.saturating_sub(delta.unsigned_abs()).max(self.base)
        } else {
            current.saturating_add(delta.unsigned_abs())
        };
        if next >= max_top {
            self.follow = true;
        } else {
            self.follow = false;
            self.top = next;
        }
    }

    /// Scrolls by the mouse wheel, a few rows at a time.
    pub fn wheel(&mut self, down: bool) {
        let rows = WHEEL_ROWS as isize;
        self.scroll(if down { rows } else { -rows });
    }

    /// Scrolls the transcript by a page, keeping one row of the last page in view.
    pub fn page(&mut self, down: bool) {
        let rows = self.view.height.saturating_sub(1).max(1) as isize;
        self.scroll(if down { rows } else { -rows });
    }

    /// Scrolls to the first row of the transcript that is still kept.
    pub fn scroll_to_top(&mut self) {
        if self.output != Output::Plain && self.max_top() > self.base {
            self.follow = false;
            self.top = self.base;
        }
    }

    /// What the terminal row `row` showed in the last frame.
    pub fn hit(&self, row: u16) -> Hit {
        let row = usize::from(row);
        if self.output == Output::Plain || self.drawn.is_empty() {
            return Hit::Other;
        }
        if row < self.view.height {
            return Hit::Transcript;
        }
        self.view
            .menu
            .iter()
            .find(|(at, _)| *at == row)
            .map_or(Hit::Other, |(_, index)| Hit::Menu(*index))
    }

    /// Starts selecting transcript text at a cell of the transcript.
    pub fn select_start(&mut self, col: u16, row: u16) {
        let at = (self.view.top + usize::from(row), usize::from(col));
        self.selection = Some(Selection {
            anchor: at,
            head: at,
        });
    }

    /// Extends the selection to a cell, scrolling a row when the pointer is past the
    /// transcript's top or bottom.
    pub fn select_extend(&mut self, col: u16, row: u16) {
        if self.selection.is_none() {
            return;
        }
        let row = usize::from(row);
        if row >= self.view.height {
            self.scroll(1);
        } else if row == 0 {
            self.scroll(-1);
        }
        let top = if self.follow {
            self.max_top()
        } else {
            self.top
        };
        let at = (
            top + row.min(self.view.height.saturating_sub(1)),
            usize::from(col),
        );
        if let Some(selection) = self.selection.as_mut() {
            selection.head = at;
        }
    }

    /// Clears the selection.
    pub fn clear_selection(&mut self) {
        self.selection = None;
    }

    fn line_index(&self, row: usize) -> Option<usize> {
        if row < self.base || row >= self.end {
            return None;
        }
        Some(self.starts.partition_point(|start| *start <= row) - 1)
    }

    fn content_row(&mut self, row: usize) -> Row {
        if let Some(index) = self.line_index(row) {
            let key = self.first_line + index;
            if self.cache.len() > CACHED_LINES && !self.cache.contains_key(&key) {
                self.cache.clear();
            }
            let cols = self.wrap_cols;
            let line = &self.history[index];
            let rows = self.cache.entry(key).or_insert_with(|| wrap(line, cols));
            return rows
                .get(row - self.starts[index])
                .cloned()
                .unwrap_or_default();
        }
        row.checked_sub(self.end)
            .and_then(|i| self.tail_rows.get(i).cloned())
            .unwrap_or_default()
    }

    fn starts_line(&self, row: usize) -> bool {
        if row < self.end {
            return self.line_index(row).is_some_and(|i| self.starts[i] == row);
        }
        self.tail_starts
            .get(row - self.end)
            .copied()
            .unwrap_or(true)
    }

    /// The selected transcript text, ending the selection, or `None` when nothing is selected.
    ///
    /// Rows a long line wrapped over join without a break, and trailing spaces are dropped.
    pub fn selected_text(&mut self) -> Option<String> {
        let selection = self.selection.take()?;
        let (start, end) = selection.ordered();
        if start == end {
            return None;
        }
        let mut text = String::new();
        for row in start.0..=end.0 {
            if row > start.0 && self.starts_line(row) {
                let kept = text.trim_end_matches(' ').len();
                text.truncate(kept);
                text.push('\n');
            }
            let (from, to) = selection.columns(row).unwrap_or((0, 0));
            let content = self.content_row(row);
            text.push_str(&row_text(&content, from, to));
        }
        let kept = text.trim_end_matches(' ').len();
        text.truncate(kept);
        (!text.is_empty()).then_some(text)
    }

    /// Asks the terminal to put `text` on the clipboard with OSC 52.
    ///
    /// # Errors
    ///
    /// Returns an error if the terminal cannot be written.
    pub fn copy(&mut self, text: &str) -> std::io::Result<()> {
        if self.output == Output::Plain {
            return Ok(());
        }
        let encoded = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
        write!(self.out, "\u{1b}]52;c;{encoded}\u{7}")?;
        self.out.flush()
    }

    fn rewrap_history(&mut self) {
        let cols = self.cols.saturating_sub(1).max(1);
        let anchor = (!self.follow)
            .then(|| self.line_index(self.top))
            .flatten()
            .map(|index| (index, self.top - self.starts[index]));
        self.cache.clear();
        self.wrap_cols = cols;
        let mut at = self.base;
        for (index, line) in self.history.iter().enumerate() {
            self.starts[index] = at;
            at += wrap(line, cols).len();
        }
        self.end = at;
        if let Some((index, offset)) = anchor {
            let next = self.starts.get(index + 1).copied().unwrap_or(self.end);
            let height = next - self.starts[index];
            self.top = self.starts[index] + offset.min(height.saturating_sub(1));
        }
        self.selection = None;
        self.rewrap = false;
    }

    fn compose(&mut self) -> (Vec<Row>, (usize, usize)) {
        let width = self.wrap_cols;
        let rows = self.rows;
        self.tail_rows.clear();
        self.tail_starts.clear();
        for line in self.live.tail.iter().flat_map(line_parts) {
            for (i, row) in wrap(&line, width).into_iter().enumerate() {
                self.tail_rows.push(row);
                self.tail_starts.push(i == 0);
            }
        }
        let status: Vec<Row> = if rows >= 4 {
            self.live
                .status
                .as_ref()
                .map(|line| wrap(line, width).into_iter().take(1).collect())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let borders = rows >= 8;
        let room = rows
            .saturating_sub(status.len() + if borders { 2 } else { 0 })
            .max(1);
        let max_text = if borders {
            (rows * 2 / 5).saturating_sub(2).clamp(1, room)
        } else {
            (rows / 4).clamp(1, room)
        };
        let plain_box = input_box(&self.live, width, max_text, borders, None);
        let mut left = rows.saturating_sub(status.len() + plain_box.rows.len());
        let menu_groups: Vec<Vec<Row>> = self.live.menu.iter().map(|l| wrap(l, width)).collect();
        let menu_heights: Vec<usize> = menu_groups.iter().map(Vec::len).collect();
        let selected = self.live.menu_selected.filter(|s| *s < menu_groups.len());
        let mut menu_order: Vec<usize> = selected.into_iter().collect();
        menu_order.extend(menu_groups.len().checked_sub(1));
        menu_order.extend(nearest_first(selected.unwrap_or(0), menu_groups.len()));
        let menu_take = fit(&menu_heights, &menu_order, left);
        left -= menu_take.iter().sum::<usize>();
        let dock_groups: Vec<Vec<Row>> = self.live.dock.iter().map(|l| wrap(l, width)).collect();
        let dock_heights: Vec<usize> = dock_groups.iter().map(Vec::len).collect();
        let mut dock_order = self.live.dock_keep.clone();
        dock_order.extend((0..dock_groups.len()).rev());
        let dock_take = fit(&dock_heights, &dock_order, left);
        left -= dock_take.iter().sum::<usize>();
        self.view.height = left;
        let max_top = self.max_top();
        let top = if self.follow {
            max_top
        } else {
            self.top.clamp(self.base, max_top)
        };
        if top >= max_top {
            self.follow = true;
        }
        self.top = top;
        self.view.top = top;
        let total = self.end + self.tail_rows.len();
        let below = total.saturating_sub(top + left);
        let label = (!self.follow && below > 0).then(|| format!("↓ {below} more"));
        let input = match &label {
            Some(label) => input_box(&self.live, width, max_text, borders, Some(label)),
            None => plain_box,
        };
        let mut screen = Vec::with_capacity(rows);
        for offset in 0..left {
            let row = top + offset;
            let mut content = if row < total {
                self.content_row(row)
            } else {
                Row::new()
            };
            if let Some((from, to)) = self.selection.and_then(|s| s.columns(row)) {
                content = invert(&content, from, to);
            }
            screen.push(content);
        }
        for (group, take) in dock_groups.into_iter().zip(dock_take) {
            screen.extend(group.into_iter().take(take));
        }
        self.view.menu.clear();
        for (index, (group, take)) in menu_groups.into_iter().zip(menu_take).enumerate() {
            for row in group.into_iter().take(take) {
                self.view.menu.push((screen.len(), index));
                screen.push(row);
            }
        }
        let cursor = (screen.len() + input.cursor_row, input.cursor_col);
        screen.extend(input.rows);
        screen.extend(status);
        screen.truncate(rows);
        let screen: Vec<Row> = screen.into_iter().map(coalesce).collect();
        let cursor = (
            cursor.0.min(rows.saturating_sub(1)),
            cursor.1.min(self.cols.saturating_sub(1)),
        );
        (screen, cursor)
    }

    fn write_span(&mut self, span: &Span) -> std::io::Result<()> {
        let text: String = span.text.chars().filter(|c| !c.is_control()).collect();
        let style = span.style;
        let colored =
            matches!(self.output, Output::Rich { color: true }) && style != Style::default();
        if style.inverse {
            queue!(self.out, SetAttribute(Attribute::Reverse))?;
        }
        if colored {
            if style.bold {
                queue!(self.out, SetAttribute(Attribute::Bold))?;
            }
            if style.dim || self.theme.faint(style.hue) {
                queue!(self.out, SetAttribute(Attribute::Dim))?;
            }
            if style.italic {
                queue!(self.out, SetAttribute(Attribute::Italic))?;
            }
            if style.underline {
                queue!(self.out, SetAttribute(Attribute::Underlined))?;
            }
            if style.strike {
                queue!(self.out, SetAttribute(Attribute::CrossedOut))?;
            }
            let back = self
                .theme
                .background(style.back, self.caps.colors_256, self.caps.light);
            if let Some(back) = back {
                queue!(self.out, SetBackgroundColor(back))?;
            }
            if (back.is_none() || self.caps.colors_256)
                && let Some(color) = self.theme.color(style.hue)
            {
                queue!(self.out, SetForegroundColor(color))?;
            }
        }
        let bytes = self.caps.charset.encode(&text);
        self.out.write_all(&bytes)?;
        if colored || style.inverse {
            queue!(self.out, SetAttribute(Attribute::Reset))?;
        }
        Ok(())
    }

    fn write_plain_line(&mut self, line: &Line) -> std::io::Result<()> {
        for part in line.text.split('\n') {
            let part: String = part.chars().filter(|c| !c.is_control()).collect();
            queue!(self.out, Print(part), Print("\r\n"))?;
        }
        Ok(())
    }

    fn plain_erase(&mut self) -> std::io::Result<()> {
        let Some(shown) = self.plain_input.take() else {
            return Ok(());
        };
        let width = shown.width();
        if width > self.cols {
            queue!(self.out, Print("\r\n"))?;
            return Ok(());
        }
        if width == 0 {
            queue!(self.out, Print("\r"))?;
        } else {
            queue!(self.out, Print(format!("\r{}\r", " ".repeat(width))))?;
        }
        Ok(())
    }

    fn plain_frame(&mut self) -> std::io::Result<()> {
        let input = plain_row(&self.live.prompt, &self.live.input, self.cols);
        if self.pending.is_empty() && self.plain_input.as_deref() == Some(input.as_str()) {
            return Ok(());
        }
        self.plain_erase()?;
        for line in std::mem::take(&mut self.pending) {
            self.write_plain_line(&line)?;
        }
        queue!(self.out, Print(&input))?;
        self.plain_input = Some(input);
        self.out.flush()
    }

    /// Draws the rows that changed since the last frame, entering the alternate screen on the
    /// first one.
    ///
    /// # Errors
    ///
    /// Returns an error if the terminal cannot be written.
    pub fn frame(&mut self) -> std::io::Result<()> {
        if self.output == Output::Plain {
            return self.plain_frame();
        }
        if self.rewrap {
            self.rewrap_history();
        }
        let (next, cursor) = self.compose();
        let title_changed = self.title.is_some() && !self.title_shown;
        if self.entered
            && !title_changed
            && !self.drawn.is_empty()
            && next == self.drawn
            && cursor == self.drawn_cursor
        {
            return Ok(());
        }
        if let Some(title) = &self.title
            && !self.title_shown
        {
            let bytes = Charset::Ascii.encode_unless(&self.caps.charset, title);
            self.out.write_all(&bytes)?;
            self.title_shown = true;
            self.state.set_title(true);
        }
        queue!(self.out, Print(BEGIN_SYNC))?;
        if !self.entered {
            queue!(self.out, Print(ENTER_ALTERNATE))?;
            let setup = self.caps.charset.setup();
            self.out.write_all(&setup)?;
            queue!(self.out, Clear(ClearType::All))?;
            self.entered = true;
            self.state.set_alternate(true);
            self.drawn.clear();
        }
        for (index, row) in next.iter().enumerate() {
            if self.drawn.get(index) == Some(row) {
                continue;
            }
            queue!(self.out, MoveTo(0, index as u16))?;
            for span in row {
                self.write_span(span)?;
            }
            queue!(self.out, Clear(ClearType::UntilNewLine))?;
        }
        queue!(
            self.out,
            MoveTo(cursor.1 as u16, cursor.0 as u16),
            Show,
            Print(END_SYNC)
        )?;
        self.drawn = next;
        self.drawn_cursor = cursor;
        self.out.flush()
    }

    /// Starts the view afresh below everything printed so far, which stays reachable by
    /// scrolling up.
    ///
    /// # Errors
    ///
    /// Returns an error if the terminal cannot be written.
    pub fn clear(&mut self) -> std::io::Result<()> {
        if self.output == Output::Plain {
            self.plain_erase()?;
            self.invalidate();
            return self.frame();
        }
        self.floor_line = Some(self.first_line + self.history.len());
        self.follow = true;
        self.selection = None;
        self.drawn.clear();
        self.frame()
    }

    /// Leaves the alternate screen so another program can use the terminal; the next frame
    /// enters it again and redraws everything.
    ///
    /// # Errors
    ///
    /// Returns an error if the terminal cannot be written.
    pub fn suspend(&mut self) -> std::io::Result<()> {
        if self.output == Output::Plain {
            self.plain_erase()?;
            for line in std::mem::take(&mut self.pending) {
                self.write_plain_line(&line)?;
            }
            return self.out.flush();
        }
        if self.entered {
            queue!(self.out, Print(LEAVE_ALTERNATE))?;
            self.entered = false;
            self.state.set_alternate(false);
        }
        self.drawn.clear();
        self.out.flush()
    }

    /// Leaves the full-screen view and prints the end of the transcript, at most its last
    /// 2000 lines, into the terminal's normal screen, so what was shown stays in its
    /// scrollback.
    ///
    /// # Errors
    ///
    /// Returns an error if the terminal cannot be written.
    pub fn finish(&mut self) -> std::io::Result<()> {
        let tail = std::mem::take(&mut self.live.tail);
        self.live = Live::default();
        if self.output == Output::Plain {
            return self.suspend();
        }
        self.print(&tail);
        self.suspend()?;
        if self.title_shown {
            queue!(self.out, Print(crate::terminal::title_reset_sequence()))?;
            self.title_shown = false;
            self.state.set_title(false);
        }
        let skip = self.history.len().saturating_sub(EXIT_LINES);
        let earlier = skip + self.first_line;
        if earlier > 0 {
            let noun = if earlier == 1 { "line" } else { "lines" };
            let note = Line::new(format!("┄ {earlier} earlier {noun} ┄"), Tone::Dim);
            for span in note.spans() {
                self.write_span(&span)?;
            }
            queue!(self.out, Print("\r\n"))?;
        }
        let lines: Vec<Line> = self.history.iter().skip(skip).cloned().collect();
        for line in lines {
            for span in line.spans() {
                self.write_span(&span)?;
            }
            queue!(self.out, Print("\r\n"))?;
        }
        self.out.flush()
    }
}
