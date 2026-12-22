//! The full-screen view: draws the transcript and what is pinned below it, in frames.

use super::input_box::Places;
use super::layout::chrome;
use super::line::{Line, Row, Tone, push_spaces, row_width};
use super::paint::Painter;
use super::scrollback::Scrollback;
use super::{Hit, Live};
use crate::graphemes::width;
use crate::terminal::{ScreenState, title_reset_sequence};
use crate::theme::Style;
use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::queue;
use crossterm::style::Print;
use crossterm::terminal::{Clear, ClearType};
use std::io::Write;

pub(super) const BEGIN_SYNC: &str = "\u{1b}[?2026h";
pub(super) const END_SYNC: &str = "\u{1b}[?2026l";
const EXIT_LINES: usize = 2_000;

/// What the terminal shows after a frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Frame {
    pub rows: Vec<Row>,
    /// The cursor's row and column.
    pub cursor: (usize, usize),
    transcript_rows: usize,
    menu_lines: Vec<usize>,
    menu_from: usize,
    input_from: usize,
    places: Places,
}

/// The view, and what the terminal shows of it.
///
/// Whether the terminal is on the alternate screen and has a title is kept in the state shared
/// with the terminal guard, so a frame enters the view again whoever left it.
pub(super) struct FullScreen {
    pub painter: Painter,
    pub scrollback: Scrollback,
    pub state: ScreenState,
    title: Option<String>,
    sent_title: Option<String>,
    drawn: Option<Frame>,
}

impl FullScreen {
    pub fn new(painter: Painter, cols: usize) -> Self {
        Self {
            painter,
            scrollback: Scrollback::new(text_cols(cols)),
            state: ScreenState::new(),
            title: None,
            sent_title: None,
            drawn: None,
        }
    }

    /// Makes the next frame draw every row.
    pub fn invalidate(&mut self) {
        self.drawn = None;
    }

    pub fn set_title(&mut self, sequence: String) {
        self.title = Some(sequence);
    }

    pub fn hit(&self, row: usize) -> Hit {
        match &self.drawn {
            Some(frame) if row < frame.transcript_rows => Hit::Transcript,
            Some(frame) => row
                .checked_sub(frame.menu_from)
                .and_then(|row| frame.menu_lines.get(row))
                .map_or(Hit::Other, |line| Hit::Menu(*line)),
            None => Hit::Other,
        }
    }

    pub fn input_at(&self, row: usize, col: usize) -> Option<usize> {
        let frame = self.drawn.as_ref()?;
        frame
            .places
            .char_at(row.checked_sub(frame.input_from)?, col)
    }

    pub fn compose(&mut self, live: &Live, cols: usize, rows: usize) -> Frame {
        let text_cols = text_cols(cols);
        let mut chrome = chrome(live, text_cols, rows);
        self.scrollback.set_cols(text_cols);
        let mut shown = self.scrollback.view(chrome.transcript_rows);
        let below = self.scrollback.rows_below();
        if let Some(note) = &live.note {
            chrome.input.set_label(note);
        } else if !self.scrollback.following() && below > 0 {
            chrome.input.set_label(&format!("↓ {below} more"));
        }
        shown.extend(std::iter::repeat_n(Row::new(), chrome.gap));
        shown.extend(chrome.dock);
        let menu_from = shown.len();
        let (menu_lines, menu): (Vec<usize>, Vec<Row>) = chrome.menu.into_iter().unzip();
        shown.extend(menu);
        if let Some(mode) = live.mode.as_ref().filter(|_| chrome.gap > 0)
            && let Some(above) = shown.last_mut()
        {
            let taken = row_width(above) + width(&mode.text);
            if taken < text_cols {
                push_spaces(above, text_cols - taken, Style::default());
                above.push(mode.clone());
            }
        }
        let input_from = shown.len();
        let cursor = (
            shown.len() + chrome.input.cursor_row,
            chrome.input.cursor_col.min(cols - 1),
        );
        shown.extend(chrome.input.rows);
        shown.extend(chrome.status);
        Frame {
            rows: shown,
            cursor,
            transcript_rows: chrome.transcript_rows,
            menu_lines,
            menu_from,
            input_from,
            places: chrome.input.places,
        }
    }

    /// Draws the rows that differ from the last frame, inside one synchronized update, and
    /// enters the alternate screen first when the terminal is not on it.
    pub fn frame(
        &mut self,
        out: &mut impl Write,
        live: &Live,
        (cols, rows): (usize, usize),
    ) -> std::io::Result<()> {
        let next = self.compose(live, cols, rows);
        let entering = !self.state.is_alternate();
        if entering {
            self.drawn = None;
        }
        let new_title = self.title != self.sent_title || !self.state.is_title_set();
        let title = self.title.as_ref().filter(|_| new_title);
        if title.is_none() && self.drawn.as_ref() == Some(&next) {
            return Ok(());
        }
        let mut frame = Vec::new();
        if let Some(title) = title {
            frame.extend(self.painter.caps.charset.encode_title(title));
            self.state.set_title(true);
            self.sent_title = self.title.clone();
        }
        queue!(frame, Print(BEGIN_SYNC))?;
        if entering {
            queue!(frame, Print(self.state.enter_sequence()))?;
            self.state.set_alternate(true);
            frame.extend(self.painter.caps.charset.setup());
            queue!(frame, Clear(ClearType::All))?;
        }
        queue!(frame, Hide)?;
        let drawn = self.drawn.as_ref().map_or(&[][..], |drawn| &drawn.rows);
        for (index, row) in next.rows.iter().enumerate() {
            if drawn.get(index) != Some(row) {
                queue!(frame, MoveTo(0, index as u16))?;
                self.painter.row(&mut frame, row)?;
                queue!(frame, Clear(ClearType::UntilNewLine))?;
            }
        }
        let (row, col) = next.cursor;
        queue!(frame, MoveTo(col as u16, row as u16), Show, Print(END_SYNC))?;
        self.drawn = Some(next);
        out.write_all(&frame)?;
        out.flush()
    }

    /// Leaves the alternate screen; the next frame enters it again.
    pub fn leave(&mut self, out: &mut impl Write) -> std::io::Result<()> {
        if self.state.is_alternate() {
            queue!(out, Print(self.state.leave_sequence()))?;
            self.state.set_alternate(false);
        }
        out.flush()
    }

    /// Leaves the view and prints the end of the transcript to the normal screen.
    pub fn finish(&mut self, out: &mut impl Write) -> std::io::Result<()> {
        self.scrollback.finish_tail();
        self.leave(out)?;
        if self.state.is_title_set() {
            queue!(out, Print(title_reset_sequence()))?;
            self.state.set_title(false);
        }
        let (lines, dropped) = self.scrollback.conversation();
        let skipped = lines.len().saturating_sub(EXIT_LINES);
        let earlier = dropped + skipped;
        if earlier > 0 {
            let noun = if earlier == 1 { "line" } else { "lines" };
            let note = Line::new(format!("┄ {earlier} earlier {noun} ┄"), Tone::Dim);
            self.painter.line(out, &note)?;
            queue!(out, Print("\r\n"))?;
        }
        for line in lines.skip(skipped) {
            self.painter.line(out, line)?;
            queue!(out, Print("\r\n"))?;
        }
        out.flush()
    }
}

/// The columns text and the box take on a terminal `cols` wide: all but the last.
pub(super) fn text_cols(cols: usize) -> usize {
    cols.saturating_sub(1).max(1)
}
