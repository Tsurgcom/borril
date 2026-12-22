//! The terminal screen: a scrollable transcript above an input box, menu and status bar that
//! stay pinned to the bottom, drawn on the alternate screen; or appended plain text.

mod full;
mod input_box;
mod layout;
mod line;
mod paint;
mod plain;
mod scrollback;
mod selection;
#[cfg(test)]
mod tests;
mod wrap;

pub use layout::Block;
pub use line::{Flow, Line, Row, Span, Tone};
pub(crate) use paint::Painter;

use crate::terminfo::Capabilities;
use crate::theme::Theme;
use base64::Engine;
use full::FullScreen;
use plain::PlainLog;
use std::io::Write;

const WHEEL_ROWS: isize = 3;

/// What is drawn around the transcript and redrawn on every change.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Live {
    /// The end of the transcript that is still changing, such as the reply being streamed and
    /// running tool calls; it scrolls with the transcript.
    pub tail: Vec<Line>,
    /// Lines pinned just above the input box, such as the busy line and a dialog.
    pub dock: Block,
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
    pub menu: Block,
    /// The status bar under the input box.
    pub status: Option<Line>,
    /// A word or two in the top border of the input box, in place of how many rows are below.
    pub note: Option<String>,
    /// The approval mode, drawn at the right just above the input box.
    pub mode: Option<Span>,
}

/// How the screen writes to the terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Output {
    /// Draws the full-screen view, in colour.
    Full,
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

enum View {
    Full(Box<FullScreen>),
    Plain(PlainLog),
}

/// Draws the conversation full screen: a transcript that scrolls above an input box, a menu
/// and a status bar pinned to the bottom.
///
/// New output never moves what a scrolled-up reader is looking at, and a resize keeps the text
/// at the top of the view. Each line's height at the current width is kept, so a frame wraps
/// only the lines it shows. Changes are written together by [`Screen::frame`] inside one
/// synchronized update, rewriting only the rows that changed. Plain output appends text
/// instead, and has nothing to scroll or select.
pub struct Screen<W: Write> {
    out: W,
    cols: usize,
    rows: usize,
    live: Live,
    view: View,
}

impl<W: Write> Screen<W> {
    /// Draws on `out`, `cols` columns wide and `rows` high.
    pub fn new(out: W, cols: usize, rows: usize, output: Output, theme: Theme) -> Self {
        let cols = if cols == 0 { 80 } else { cols };
        let rows = if rows == 0 { 24 } else { rows };
        let painter = Painter {
            theme,
            caps: Capabilities::default(),
        };
        Self {
            out,
            cols,
            rows,
            live: Live::default(),
            view: match output {
                Output::Full => View::Full(Box::new(FullScreen::new(painter, cols))),
                Output::Plain => View::Plain(PlainLog::default()),
            },
        }
    }

    fn full(&mut self) -> Option<&mut FullScreen> {
        match &mut self.view {
            View::Full(full) => Some(full),
            View::Plain(_) => None,
        }
    }

    /// Shares the screen state with the terminal guard, so restoring the terminal resets the
    /// title and leaves the alternate screen only when this screen changed them.
    pub fn set_state(&mut self, state: crate::terminal::ScreenState) {
        if let Some(full) = self.full() {
            full.state = state;
        }
    }

    /// Sets what the terminal can draw: its character set, colour depth and background.
    pub fn set_capabilities(&mut self, caps: Capabilities) {
        if let Some(full) = self.full()
            && full.painter.caps != caps
        {
            full.painter.caps = caps;
            full.invalidate();
        }
    }

    /// Replaces the theme and makes the next frame redraw every row, the transcript included.
    pub fn set_theme(&mut self, theme: Theme) {
        if let Some(full) = self.full()
            && full.painter.theme != theme
        {
            full.painter.theme = theme;
            full.invalidate();
        }
    }

    /// Sets the terminal title to `sequence`, an OSC sequence from [`crate::terminal`].
    pub fn set_title(&mut self, sequence: String) {
        if let Some(full) = self.full() {
            full.set_title(sequence);
        }
    }

    /// Records a new terminal size; the next frame redraws every row and, when the width
    /// changed, rewraps the transcript once, keeping the text at the top of the view.
    pub fn resize(&mut self, cols: usize, rows: usize) {
        let (cols, rows) = (cols.max(1), rows.max(1));
        if (self.cols, self.rows) == (cols, rows) {
            return;
        }
        (self.cols, self.rows) = (cols, rows);
        if let Some(full) = self.full() {
            full.invalidate();
        }
    }

    /// Forgets what is drawn, after something else wrote to the terminal.
    pub fn invalidate(&mut self) {
        match &mut self.view {
            View::Full(full) => full.invalidate(),
            View::Plain(log) => log.invalidate(),
        }
    }

    /// The terminal width.
    pub fn cols(&self) -> usize {
        self.cols
    }

    /// The terminal height.
    pub fn rows(&self) -> usize {
        self.rows
    }

    /// Replaces what is drawn around the transcript, on the next frame.
    pub fn set_live(&mut self, mut live: Live) {
        if let Some(full) = self.full() {
            full.scrollback.set_tail(std::mem::take(&mut live.tail));
        }
        self.live = live;
    }

    #[cfg(test)]
    pub(crate) fn live(&self) -> &Live {
        &self.live
    }

    /// Adds lines to the transcript, where they stay.
    pub fn print(&mut self, lines: impl IntoIterator<Item = Line>) {
        for line in lines {
            match &mut self.view {
                View::Full(full) => {
                    for line in line.split_newlines() {
                        full.scrollback.push(line);
                    }
                }
                View::Plain(log) => log.push(line),
            }
        }
    }

    /// Whether the terminal is high enough for a row between the transcript and the input box,
    /// where the approval mode is drawn.
    pub fn has_gap(&self) -> bool {
        self.rows >= layout::MIN_ROWS_FOR_BORDERS
    }

    /// The position in the input, in characters, that a cell of the input box showed in the
    /// last frame, or `None` outside its text rows.
    pub fn input_at(&self, col: u16, row: u16) -> Option<usize> {
        match &self.view {
            View::Full(full) => full.input_at(row.into(), col.into()),
            View::Plain(_) => None,
        }
    }

    /// How many rows `lines` take in the transcript.
    pub fn rows_of(&self, lines: &[Line]) -> usize {
        lines
            .iter()
            .map(|line| wrap::row_count(line, full::text_cols(self.cols)))
            .sum()
    }

    /// Adds lines the transcript opens with that are only decoration, so [`Screen::finish`]
    /// leaves them out. Plain output has none.
    pub fn print_opening(&mut self, lines: Vec<Line>) {
        if let Some(full) = self.full() {
            for line in lines {
                full.scrollback.push(line);
            }
            full.scrollback.end_opening();
        }
    }

    /// Whether the view follows new output at the bottom of the transcript.
    pub fn following(&self) -> bool {
        match &self.view {
            View::Full(full) => full.scrollback.following(),
            View::Plain(_) => true,
        }
    }

    /// Returns to the bottom of the transcript and follows new output again.
    pub fn follow(&mut self) {
        if let Some(full) = self.full() {
            full.scrollback.follow();
        }
    }

    /// Scrolls the transcript by `delta` rows, up when negative; reaching the bottom follows
    /// new output again.
    pub fn scroll(&mut self, delta: isize) {
        if let Some(full) = self.full() {
            full.scrollback.scroll(delta);
        }
    }

    /// Scrolls by the mouse wheel, a few rows at a time.
    pub fn wheel(&mut self, down: bool) {
        self.scroll(if down { WHEEL_ROWS } else { -WHEEL_ROWS });
    }

    /// Scrolls the transcript by a page, keeping one row of the last page in view.
    pub fn page(&mut self, down: bool) {
        if let Some(full) = self.full() {
            full.scrollback.page(down);
        }
    }

    /// Scrolls to the first row of the transcript that is still kept.
    pub fn scroll_to_top(&mut self) {
        if let Some(full) = self.full() {
            full.scrollback.scroll_to_top();
        }
    }

    /// What the terminal row `row` showed in the last frame.
    pub fn hit(&self, row: u16) -> Hit {
        match &self.view {
            View::Full(full) => full.hit(usize::from(row)),
            View::Plain(_) => Hit::Other,
        }
    }

    /// Starts selecting transcript text at a cell of the transcript, or with `word` selects the
    /// word there. The text under the pointer stays where it is until the selection ends.
    pub fn select_start(&mut self, col: u16, row: u16, word: bool) {
        if let Some(full) = self.full() {
            full.scrollback.begin_drag(col.into(), row.into(), word);
        }
    }

    /// Extends the selection to a cell, scrolling a row when the pointer is past the
    /// transcript's top or bottom.
    pub fn select_extend(&mut self, col: u16, row: u16) {
        if let Some(full) = self.full() {
            full.scrollback.drag_to(col.into(), row.into());
        }
    }

    /// Whether text is being selected.
    pub fn selecting(&self) -> bool {
        match &self.view {
            View::Full(full) => full.scrollback.dragging(),
            View::Plain(_) => false,
        }
    }

    /// Whether the pointer rests past an edge of the transcript, so that
    /// [`Screen::select_on`] would scroll and select more.
    pub fn select_scrolls(&mut self) -> bool {
        self.full()
            .is_some_and(|full| full.scrollback.drag_scrolls())
    }

    /// Scrolls a row towards a pointer that rests past an edge and selects up to it.
    pub fn select_on(&mut self) {
        if let Some(full) = self.full() {
            full.scrollback.drag_on();
        }
    }

    /// Clears the selection.
    pub fn clear_selection(&mut self) {
        if let Some(full) = self.full() {
            full.scrollback.end_drag();
        }
    }

    /// The selected transcript text, ending the selection, or `None` when nothing is selected.
    ///
    /// Rows a long line wrapped over join without a break, and trailing spaces are dropped.
    pub fn selected_text(&mut self) -> Option<String> {
        self.full()?.scrollback.take_selected()
    }

    /// Asks the terminal to put `text` on the clipboard with OSC 52.
    ///
    /// # Errors
    ///
    /// Returns an error if the terminal cannot be written.
    pub fn copy(&mut self, text: &str) -> std::io::Result<()> {
        if self.full().is_none() {
            return Ok(());
        }
        let encoded = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
        write!(self.out, "\u{1b}]52;c;{encoded}\u{7}")?;
        self.out.flush()
    }

    /// Draws the rows that changed since the last frame, entering the alternate screen on the
    /// first one.
    ///
    /// # Errors
    ///
    /// Returns an error if the terminal cannot be written.
    pub fn frame(&mut self) -> std::io::Result<()> {
        let Self {
            out,
            cols,
            rows,
            live,
            view,
        } = self;
        match view {
            View::Full(full) => full.frame(out, live, (*cols, *rows)),
            View::Plain(log) => log.frame(out, &live.prompt, &live.input, *cols),
        }
    }

    /// Starts the view afresh below everything printed so far, which stays reachable by
    /// scrolling up.
    ///
    /// # Errors
    ///
    /// Returns an error if the terminal cannot be written.
    pub fn clear(&mut self) -> std::io::Result<()> {
        match &mut self.view {
            View::Full(full) => full.scrollback.start_afresh(),
            View::Plain(log) => log.erase(&mut self.out, self.cols)?,
        }
        self.invalidate();
        self.frame()
    }

    /// Leaves the alternate screen so another program can use the terminal; the next frame
    /// enters it again and redraws everything.
    ///
    /// # Errors
    ///
    /// Returns an error if the terminal cannot be written.
    pub fn suspend(&mut self) -> std::io::Result<()> {
        match &mut self.view {
            View::Full(full) => full.leave(&mut self.out),
            View::Plain(log) => {
                log.flush(&mut self.out, self.cols)?;
                self.out.flush()
            }
        }
    }

    /// Leaves the full-screen view and prints the end of the transcript, at most its last
    /// 2000 lines, into the terminal's normal screen, so what was shown stays in its
    /// scrollback.
    ///
    /// # Errors
    ///
    /// Returns an error if the terminal cannot be written.
    pub fn finish(&mut self) -> std::io::Result<()> {
        self.live = Live::default();
        match &mut self.view {
            View::Full(full) => full.finish(&mut self.out),
            View::Plain(_) => self.suspend(),
        }
    }
}
