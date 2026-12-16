use crate::theme::{Hue, Style, Theme};
use crossterm::cursor::{MoveDown, MoveToColumn, MoveUp};
use crossterm::queue;
use crossterm::style::{Attribute, Print, SetAttribute, SetForegroundColor};
use crossterm::terminal::{Clear, ClearType};
use std::io::Write;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const BEGIN_SYNC: &str = "\u{1b}[?2026h";
const END_SYNC: &str = "\u{1b}[?2026l";

/// How a whole line of text is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    /// Default colours.
    Plain,
    /// Secondary text: reasoning, status, host output.
    Dim,
    /// Errors.
    Error,
    /// Tool calls.
    Tool,
    /// The prompt.
    Prompt,
    /// Warnings and questions.
    Notice,
}

impl Tone {
    /// The style a line of this tone is drawn in.
    pub fn style(self) -> Style {
        match self {
            Tone::Plain => Style::default(),
            Tone::Dim => Style::hue(Hue::Muted).dim(),
            Tone::Error => Style::hue(Hue::Error),
            Tone::Tool => Style::hue(Hue::Tool),
            Tone::Prompt => Style::hue(Hue::Accent).bold(),
            Tone::Notice => Style::hue(Hue::Warn),
        }
    }
}

/// A run of text in one style.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Span {
    /// The text, already cleaned of control characters.
    pub text: String,
    /// How it is drawn.
    pub style: Style,
}

impl Span {
    /// Makes a span.
    pub fn new(text: impl Into<String>, style: Style) -> Self {
        Self {
            text: text.into(),
            style,
        }
    }
}

/// One logical line: wraps over as many rows as the terminal width needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    /// The text without styling, already cleaned of control characters.
    pub text: String,
    /// How a line without spans is drawn.
    pub tone: Tone,
    /// Styled pieces of `text`, or empty when the whole line is drawn in `tone`.
    pub spans: Vec<Span>,
}

impl Line {
    /// Makes a line drawn in one tone.
    pub fn new(text: impl Into<String>, tone: Tone) -> Self {
        Self {
            text: text.into(),
            tone,
            spans: Vec::new(),
        }
    }

    /// Makes a line of styled spans.
    pub fn styled(spans: Vec<Span>) -> Self {
        Self {
            text: spans.iter().map(|s| s.text.as_str()).collect(),
            tone: Tone::Plain,
            spans,
        }
    }

    /// An empty line.
    pub fn blank() -> Self {
        Self::new("", Tone::Plain)
    }

    /// The line's spans, one for a line drawn in a single tone.
    pub fn spans(&self) -> Vec<Span> {
        if self.spans.is_empty() {
            vec![Span::new(self.text.clone(), self.tone.style())]
        } else {
            self.spans.clone()
        }
    }
}

/// The bottom of the screen that is redrawn on every change: streaming text, running tools,
/// the input, the menu and the status bar.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Live {
    /// Lines above the input, such as the reply still being streamed.
    pub above: Vec<Line>,
    /// The prompt before the input.
    pub prompt: String,
    /// The input as typed, with newlines.
    pub input: String,
    /// The cursor's position in `input`, in characters.
    pub cursor: usize,
    /// Lines below the input, such as the menu and the status bar.
    pub below: Vec<Line>,
}

/// One terminal row of styled text.
pub type Row = Vec<Span>;

/// The rows of a live region and where its cursor goes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Layout {
    /// Every row, top to bottom, none wider than the terminal.
    pub rows: Vec<Row>,
    /// The cursor's row.
    pub cursor_row: usize,
    /// The cursor's column.
    pub cursor_col: usize,
}

fn push_char(row: &mut Row, c: char, style: Style) {
    match row.last_mut() {
        Some(span) if span.style == style => span.text.push(c),
        _ => row.push(Span::new(c.to_string(), style)),
    }
}

/// Splits styled text into rows at most `cols` wide, and finds the row and column of the
/// character at `mark`, counted in characters from the start.
pub fn wrap_marked(spans: &[Span], cols: usize, mark: Option<usize>) -> (Vec<Row>, (usize, usize)) {
    let cols = cols.max(1);
    let mut rows = vec![Row::new()];
    let mut width = 0;
    let mut at = (0, 0);
    let mut index = 0;
    for span in spans {
        for c in span.text.chars() {
            if c.is_control() {
                continue;
            }
            let w = c.width().unwrap_or(0);
            if width + w > cols && width > 0 {
                rows.push(Row::new());
                width = 0;
            }
            if mark == Some(index) {
                at = (rows.len() - 1, width);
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

/// Splits a line into rows at most `cols` wide.
pub fn wrap(line: &Line, cols: usize) -> Vec<Row> {
    wrap_marked(&line.spans(), cols, None).0
}

/// Lays out the live region `cols` wide in at most `max_rows` rows, dropping the oldest
/// lines above the input first.
pub fn layout(live: &Live, cols: usize, max_rows: usize) -> Layout {
    let cols = cols.max(1);
    let mut above: Vec<Row> = live.above.iter().flat_map(|l| wrap(l, cols)).collect();
    let mut below: Vec<Row> = live.below.iter().flat_map(|l| wrap(l, cols)).collect();
    let indent = " ".repeat(live.prompt.width().min(cols / 2));
    let mut input = Vec::new();
    let mut cursor = None;
    let mut start = 0;
    for (i, part) in live.input.split('\n').enumerate() {
        let lead = if i == 0 {
            Span::new(live.prompt.clone(), Tone::Prompt.style())
        } else {
            Span::new(indent.clone(), Style::default())
        };
        let lead_chars = lead.text.chars().count();
        let len = part.chars().count();
        let here = cursor.is_none() && live.cursor <= start + len;
        let mark = here.then(|| lead_chars + live.cursor - start);
        let (rows, at) = wrap_marked(&[lead, Span::new(part, Style::default())], cols, mark);
        if here {
            cursor = Some((input.len() + at.0, at.1));
        }
        start += len + 1;
        input.extend(rows);
    }
    let mut cursor = cursor.unwrap_or((input.len().saturating_sub(1), 0));
    let max_rows = max_rows.max(1);
    if input.len() > max_rows {
        let first = cursor.0.saturating_sub(max_rows - 1);
        input = input.split_off(first);
        input.truncate(max_rows);
        cursor.0 -= first;
    }
    let overflow = (above.len() + input.len() + below.len()).saturating_sub(max_rows);
    above.drain(..overflow.min(above.len()));
    let overflow = (above.len() + input.len() + below.len()).saturating_sub(max_rows);
    below.truncate(below.len().saturating_sub(overflow));
    let cursor_row = above.len() + cursor.0;
    let mut rows = above;
    rows.extend(input);
    rows.extend(below);
    Layout {
        rows,
        cursor_row,
        cursor_col: cursor.1,
    }
}

/// How the screen writes to the terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Output {
    /// Redraws the live region in place, with colours when `color` is set.
    Rich {
        /// Whether to use colours and attributes.
        color: bool,
    },
    /// Appends text only: no colours and no cursor movement.
    Plain,
}

/// Draws permanent output above a live region that is redrawn in place.
///
/// Printed lines and live changes are queued and written together by [`Screen::frame`],
/// inside one synchronized update, redrawing only the live rows that changed.
pub struct Screen<W: Write> {
    out: W,
    cols: usize,
    rows: usize,
    output: Output,
    theme: Theme,
    pending: Vec<Line>,
    live: Live,
    drawn: Vec<Row>,
    cursor_row: usize,
    cursor_col: usize,
    plain_input: Option<String>,
}

impl<W: Write> Screen<W> {
    /// Draws on `out`, `cols` columns wide and `rows` high.
    pub fn new(out: W, cols: usize, rows: usize, output: Output, theme: Theme) -> Self {
        Self {
            out,
            cols: if cols == 0 { 80 } else { cols },
            rows: if rows == 0 { 24 } else { rows },
            output,
            theme,
            pending: Vec::new(),
            live: Live::default(),
            drawn: Vec::new(),
            cursor_row: 0,
            cursor_col: 0,
            plain_input: None,
        }
    }

    /// Records a new terminal size; the next frame redraws the whole live region.
    pub fn resize(&mut self, cols: usize, rows: usize) {
        if self.output != Output::Plain {
            let _ = self.erase();
        }
        self.cols = cols.max(1);
        self.rows = rows.max(2);
    }

    /// Forgets what is drawn, after something else wrote to the terminal.
    pub fn invalidate(&mut self) {
        self.drawn.clear();
        self.cursor_row = 0;
        self.plain_input = None;
    }

    /// The terminal width.
    pub fn cols(&self) -> usize {
        self.cols
    }

    /// Replaces the live region, drawn on the next frame.
    pub fn set_live(&mut self, live: Live) {
        self.live = live;
    }

    /// Queues lines to print above the live region, where they stay.
    pub fn print(&mut self, lines: &[Line]) {
        self.pending.extend_from_slice(lines);
    }

    fn write_span(&mut self, span: &Span) -> std::io::Result<()> {
        let text: String = span.text.chars().filter(|c| !c.is_control()).collect();
        let styled =
            matches!(self.output, Output::Rich { color: true }) && span.style != Style::default();
        if styled {
            let style = span.style;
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
            if let Some(color) = self.theme.color(style.hue) {
                queue!(self.out, SetForegroundColor(color))?;
            }
        }
        queue!(self.out, Print(text))?;
        if styled {
            queue!(self.out, SetAttribute(Attribute::Reset))?;
        }
        Ok(())
    }

    fn write_line(&mut self, line: &Line) -> std::io::Result<()> {
        if line.text.contains('\n') {
            for part in line.text.split('\n') {
                self.write_span(&Span::new(part, line.tone.style()))?;
                queue!(self.out, Print("\r\n"))?;
            }
            return Ok(());
        }
        for span in line.spans() {
            self.write_span(&span)?;
        }
        queue!(self.out, Print("\r\n"))
    }

    fn erase(&mut self) -> std::io::Result<()> {
        queue!(self.out, MoveToColumn(0))?;
        if self.cursor_row > 0 {
            queue!(self.out, MoveUp(self.cursor_row as u16))?;
        }
        queue!(self.out, Clear(ClearType::FromCursorDown))?;
        self.drawn.clear();
        self.cursor_row = 0;
        Ok(())
    }

    fn plain_frame(&mut self) -> std::io::Result<()> {
        let input = format!("{}{}", self.live.prompt, self.live.input.replace('\n', "↵"));
        let input: String = input.chars().filter(|c| !c.is_control()).collect();
        if self.pending.is_empty() && self.plain_input.as_deref() == Some(input.as_str()) {
            return Ok(());
        }
        if let Some(shown) = self.plain_input.take() {
            let blank = " ".repeat(shown.width());
            queue!(self.out, Print(format!("\r{blank}\r")))?;
        }
        for line in std::mem::take(&mut self.pending) {
            for part in line.text.split('\n') {
                let part: String = part.chars().filter(|c| !c.is_control()).collect();
                queue!(self.out, Print(part), Print("\r\n"))?;
            }
        }
        queue!(self.out, Print(&input))?;
        self.plain_input = Some(input);
        self.out.flush()
    }

    /// Writes queued lines and the changed rows of the live region.
    ///
    /// # Errors
    ///
    /// Returns an error if the terminal cannot be written.
    pub fn frame(&mut self) -> std::io::Result<()> {
        if self.output == Output::Plain {
            return self.plain_frame();
        }
        let next = layout(&self.live, self.cols, self.rows.saturating_sub(1));
        let unchanged = self.pending.is_empty()
            && !self.drawn.is_empty()
            && next.rows == self.drawn
            && (next.cursor_row, next.cursor_col) == (self.cursor_row, self.cursor_col);
        if unchanged {
            return Ok(());
        }
        queue!(self.out, Print(BEGIN_SYNC))?;
        let start = if self.pending.is_empty() {
            next.rows
                .iter()
                .zip(&self.drawn)
                .take_while(|(a, b)| a == b)
                .count()
                .min(self.drawn.len().saturating_sub(1))
                .min(next.rows.len().saturating_sub(1))
        } else {
            0
        };
        if start < self.cursor_row {
            queue!(self.out, MoveUp((self.cursor_row - start) as u16))?;
        } else if start > self.cursor_row {
            queue!(self.out, MoveDown((start - self.cursor_row) as u16))?;
        }
        queue!(self.out, MoveToColumn(0), Clear(ClearType::FromCursorDown))?;
        for line in std::mem::take(&mut self.pending) {
            self.write_line(&line)?;
        }
        for (i, row) in next.rows[start..].iter().enumerate() {
            if i > 0 {
                queue!(self.out, Print("\r\n"))?;
            }
            for span in row {
                self.write_span(span)?;
            }
        }
        let last = next.rows.len().saturating_sub(1);
        if last > next.cursor_row {
            queue!(self.out, MoveUp((last - next.cursor_row) as u16))?;
        }
        queue!(
            self.out,
            MoveToColumn(next.cursor_col as u16),
            Print(END_SYNC)
        )?;
        self.drawn = next.rows;
        self.cursor_row = next.cursor_row;
        self.cursor_col = next.cursor_col;
        self.out.flush()
    }

    /// Clears the whole screen and redraws the live region at the top.
    ///
    /// # Errors
    ///
    /// Returns an error if the terminal cannot be written.
    pub fn clear(&mut self) -> std::io::Result<()> {
        if self.output != Output::Plain {
            queue!(
                self.out,
                Clear(ClearType::All),
                crossterm::cursor::MoveTo(0, 0)
            )?;
        }
        self.invalidate();
        self.frame()
    }

    /// Writes what is queued, removes the live region and leaves the cursor at the start of
    /// an empty line.
    ///
    /// # Errors
    ///
    /// Returns an error if the terminal cannot be written.
    pub fn finish(&mut self) -> std::io::Result<()> {
        self.live = Live::default();
        if self.output == Output::Plain {
            self.plain_frame()?;
            if let Some(shown) = self.plain_input.take() {
                let blank = " ".repeat(shown.width());
                queue!(self.out, Print(format!("\r{blank}\r")))?;
            }
            return self.out.flush();
        }
        self.frame()?;
        self.erase()?;
        self.out.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn live(prompt: &str, input: &str, cursor: usize) -> Live {
        Live {
            prompt: prompt.into(),
            input: input.into(),
            cursor,
            ..Live::default()
        }
    }

    fn texts(layout: &Layout) -> Vec<String> {
        layout
            .rows
            .iter()
            .map(|r| r.iter().map(|s| s.text.as_str()).collect())
            .collect()
    }

    fn rich(out: &mut Vec<u8>, color: bool) -> Screen<&mut Vec<u8>> {
        Screen::new(out, 40, 20, Output::Rich { color }, Theme::default())
    }

    #[test]
    fn the_cursor_follows_wrapped_and_multi_line_input() {
        let at = |l: &Layout| (l.rows.len(), l.cursor_row, l.cursor_col);
        assert_eq!(at(&layout(&live("> ", "abc", 3), 10, 50)), (1, 0, 5));
        assert_eq!(
            at(&layout(&live("> ", "abcdefghij", 10), 10, 50)),
            (2, 1, 2)
        );
        assert_eq!(at(&layout(&live("> ", "abcdefgh", 8), 10, 50)), (2, 1, 0));
        assert_eq!(at(&layout(&live("> ", "日本", 2), 10, 50)), (1, 0, 6));
        assert_eq!(at(&layout(&live("> ", "abcd日本", 6), 7, 50)), (2, 1, 4));
        assert_eq!(at(&layout(&live("> ", "abcde日", 6), 7, 50)), (2, 1, 2));
        let multi = layout(&live("> ", "one\ntwo", 5), 20, 50);
        assert_eq!(texts(&multi), ["> one", "  two"]);
        assert_eq!((multi.cursor_row, multi.cursor_col), (1, 3));
        let mut with_above = live("> ", "x", 0);
        with_above.above = vec![Line::new("a".repeat(25), Tone::Plain)];
        with_above.below = vec![Line::new("menu", Tone::Dim)];
        assert_eq!(at(&layout(&with_above, 10, 50)), (5, 3, 2));
        let tall = live("> ", &"x\n".repeat(50), 4);
        let windowed = layout(&tall, 10, 5);
        assert_eq!((windowed.rows.len(), windowed.cursor_row), (5, 2));
        let end = live("> ", &"x\n".repeat(50), 100);
        assert_eq!(layout(&end, 10, 5).cursor_row, 4);
        let capped = layout(&with_above, 10, 3);
        assert_eq!(texts(&capped), ["aaaaa", "> x", "menu"]);
        assert_eq!(capped.cursor_row, 1);
    }

    #[test]
    fn printing_keeps_lines_above_the_redrawn_input() {
        let mut out = Vec::new();
        {
            let mut screen = rich(&mut out, false);
            screen.set_live(live("> ", "hi", 2));
            screen.frame().unwrap();
            screen.print(&[Line::new("done", Tone::Plain)]);
            screen.frame().unwrap();
        }
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("done\r\n> hi"), "{text:?}");
        assert!(
            text.starts_with(BEGIN_SYNC) && text.ends_with(END_SYNC),
            "{text:?}"
        );
    }

    #[test]
    fn only_changed_rows_are_redrawn() {
        let mut out = Vec::new();
        {
            let mut screen = rich(&mut out, false);
            let mut l = live("> ", "", 0);
            l.above = vec![
                Line::new("first", Tone::Plain),
                Line::new("second", Tone::Plain),
            ];
            screen.set_live(l.clone());
            screen.frame().unwrap();
            l.above[1] = Line::new("second!", Tone::Plain);
            screen.set_live(l.clone());
            screen.frame().unwrap();
            screen.frame().unwrap();
        }
        let text = String::from_utf8(out).unwrap();
        let second = text.split(END_SYNC).nth(1).unwrap();
        assert!(
            !second.contains("first") && second.contains("second!"),
            "{second:?}"
        );
        assert_eq!(
            text.matches(BEGIN_SYNC).count(),
            2,
            "an unchanged frame writes nothing"
        );
    }

    #[test]
    fn a_shrinking_live_region_leaves_the_cursor_on_the_input() {
        let mut out = Vec::new();
        {
            let mut screen = rich(&mut out, false);
            let mut l = live("> ", "", 0);
            l.below = vec![Line::new("menu", Tone::Dim)];
            screen.set_live(l.clone());
            screen.frame().unwrap();
            l.below.clear();
            screen.set_live(l);
            screen.frame().unwrap();
        }
        let text = String::from_utf8(out).unwrap();
        let second = text.split(END_SYNC).nth(1).unwrap();
        assert!(second.contains("> "), "the last row is redrawn: {second:?}");
    }

    #[test]
    fn plain_output_has_no_escapes() {
        let mut out = Vec::new();
        {
            let mut screen = Screen::new(&mut out, 40, 20, Output::Plain, Theme::default());
            screen.set_live(live("> ", "hi", 2));
            screen.print(&[Line::styled(vec![Span::new(
                "bold",
                Style::default().bold(),
            )])]);
            screen.frame().unwrap();
            screen.set_live(live("> ", "h", 1));
            screen.frame().unwrap();
            screen.finish().unwrap();
        }
        let text = String::from_utf8(out).unwrap();
        assert!(!text.contains('\u{1b}'), "{text:?}");
        assert!(text.starts_with("bold\r\n> hi"), "{text:?}");
    }

    #[test]
    fn control_characters_never_reach_the_terminal() {
        let mut out = Vec::new();
        {
            let mut screen = rich(&mut out, true);
            screen.print(&[Line::new("a\u{1b}]0;x\u{7}b", Tone::Plain)]);
            screen.frame().unwrap();
        }
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("a]0;xb"), "{text:?}");
        assert!(!text.contains("\u{1b}]"), "{text:?}");
    }
}
