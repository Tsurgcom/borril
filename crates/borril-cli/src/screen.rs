use crossterm::cursor::{MoveToColumn, MoveUp};
use crossterm::queue;
use crossterm::style::{Attribute, Color, Print, ResetColor, SetAttribute, SetForegroundColor};
use crossterm::terminal::{Clear, ClearType};
use std::io::Write;
use unicode_width::UnicodeWidthStr;

/// How a piece of text is drawn.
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

/// One logical line: wraps over as many rows as the terminal width needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    /// The text, already cleaned of control characters.
    pub text: String,
    /// How it is drawn.
    pub tone: Tone,
}

impl Line {
    /// Makes a line.
    pub fn new(text: impl Into<String>, tone: Tone) -> Self {
        Self {
            text: text.into(),
            tone,
        }
    }
}

/// The bottom of the screen that is redrawn on every change: streaming text, the busy
/// indicator, the input line and the `/` menu.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Live {
    /// Lines above the input, such as the reply still being streamed.
    pub above: Vec<Line>,
    /// The prompt before the input.
    pub prompt: String,
    /// The input as displayed.
    pub input: String,
    /// The cursor's position in `input`, in characters.
    pub cursor: usize,
    /// Lines below the input, such as the menu.
    pub below: Vec<Line>,
}

fn usable_cols(cols: usize) -> usize {
    if cols == 0 { 80 } else { cols }
}

/// Rows a line of `width` columns takes on a terminal `cols` wide.
pub fn rows(width: usize, cols: usize) -> usize {
    let cols = cols.max(1);
    if width == 0 { 1 } else { width.div_ceil(cols) }
}

/// Returns the rows each line of the live region takes and the cursor's row and column.
pub fn layout(live: &Live, cols: usize) -> (Vec<usize>, usize, usize) {
    let cols = cols.max(1);
    let mut heights: Vec<usize> = live
        .above
        .iter()
        .map(|l| rows(l.text.width(), cols))
        .collect();
    let input_width = live.prompt.width() + live.input.width();
    let mut input_rows = rows(input_width, cols);
    if input_width > 0 && input_width.is_multiple_of(cols) {
        input_rows += 1;
    }
    let before: usize = heights.iter().sum();
    let prefix: String = live.input.chars().take(live.cursor).collect();
    let position = live.prompt.width() + prefix.width();
    heights.push(input_rows);
    heights.extend(live.below.iter().map(|l| rows(l.text.width(), cols)));
    (heights, before + position / cols, position % cols)
}

/// Draws permanent output above a live region that is redrawn in place.
pub struct Screen<W: Write> {
    out: W,
    cols: usize,
    cursor_row: usize,
    color: bool,
    live: Live,
}

impl<W: Write> Screen<W> {
    /// Draws on `out`, `cols` columns wide, with colours unless `color` is false.
    pub fn new(out: W, cols: usize, color: bool) -> Self {
        Self {
            out,
            cols: usable_cols(cols),
            cursor_row: 0,
            color,
            live: Live::default(),
        }
    }

    /// Records a new terminal width.
    pub fn resize(&mut self, cols: usize) {
        self.cols = usable_cols(cols);
    }

    fn styled(&mut self, line: &Line) -> std::io::Result<()> {
        if self.color {
            match line.tone {
                Tone::Plain => {}
                Tone::Dim => queue!(self.out, SetAttribute(Attribute::Dim))?,
                Tone::Error => queue!(self.out, SetForegroundColor(Color::Red))?,
                Tone::Tool => queue!(self.out, SetForegroundColor(Color::Blue))?,
                Tone::Prompt => queue!(
                    self.out,
                    SetAttribute(Attribute::Bold),
                    SetForegroundColor(Color::Cyan)
                )?,
                Tone::Notice => queue!(self.out, SetForegroundColor(Color::Yellow))?,
            }
        }
        queue!(self.out, Print(&line.text))?;
        if self.color && line.tone != Tone::Plain {
            queue!(self.out, SetAttribute(Attribute::Reset), ResetColor)?;
        }
        Ok(())
    }

    fn erase(&mut self) -> std::io::Result<()> {
        queue!(self.out, MoveToColumn(0))?;
        if self.cursor_row > 0 {
            queue!(self.out, MoveUp(self.cursor_row as u16))?;
        }
        queue!(self.out, Clear(ClearType::FromCursorDown))?;
        self.cursor_row = 0;
        Ok(())
    }

    fn draw(&mut self) -> std::io::Result<()> {
        let live = self.live.clone();
        let (heights, row, col) = layout(&live, self.cols);
        let mut first = true;
        for line in &live.above {
            if !first {
                queue!(self.out, Print("\r\n"))?;
            }
            first = false;
            self.styled(line)?;
        }
        if !first {
            queue!(self.out, Print("\r\n"))?;
        }
        self.styled(&Line::new(live.prompt.clone(), Tone::Prompt))?;
        queue!(self.out, Print(&live.input))?;
        let input_width = live.prompt.width() + live.input.width();
        if input_width > 0 && input_width.is_multiple_of(self.cols) {
            queue!(self.out, Print("\r\n"))?;
        }
        for line in &live.below {
            queue!(self.out, Print("\r\n"))?;
            self.styled(line)?;
        }
        let total: usize = heights.iter().sum();
        let up = total.saturating_sub(1).saturating_sub(row);
        if up > 0 {
            queue!(self.out, MoveUp(up as u16))?;
        }
        queue!(self.out, MoveToColumn(col as u16))?;
        self.cursor_row = row;
        self.out.flush()
    }

    /// Replaces the live region and redraws it.
    ///
    /// # Errors
    ///
    /// Returns an error if the terminal cannot be written.
    pub fn set_live(&mut self, live: Live) -> std::io::Result<()> {
        if live == self.live {
            return Ok(());
        }
        self.erase()?;
        self.live = live;
        self.draw()
    }

    /// Prints lines above the live region, where they stay.
    ///
    /// # Errors
    ///
    /// Returns an error if the terminal cannot be written.
    pub fn print(&mut self, lines: &[Line]) -> std::io::Result<()> {
        if lines.is_empty() {
            return Ok(());
        }
        self.erase()?;
        for line in lines {
            for part in line.text.split('\n') {
                self.styled(&Line::new(part, line.tone))?;
                queue!(self.out, Print("\r\n"))?;
            }
        }
        self.draw()
    }

    /// Clears the whole screen and redraws the live region at the top.
    ///
    /// # Errors
    ///
    /// Returns an error if the terminal cannot be written.
    pub fn clear(&mut self) -> std::io::Result<()> {
        queue!(
            self.out,
            Clear(ClearType::All),
            crossterm::cursor::MoveTo(0, 0)
        )?;
        self.cursor_row = 0;
        self.draw()
    }

    /// Removes the live region and leaves the cursor at the start of an empty line.
    ///
    /// # Errors
    ///
    /// Returns an error if the terminal cannot be written.
    pub fn finish(&mut self) -> std::io::Result<()> {
        self.erase()?;
        self.live = Live::default();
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

    #[test]
    fn the_cursor_follows_wrapped_input() {
        assert_eq!(layout(&live("> ", "abc", 3), 10), (vec![1], 0, 5));
        assert_eq!(layout(&live("> ", "abcdefghij", 10), 10), (vec![2], 1, 2));
        assert_eq!(layout(&live("> ", "abcdefgh", 8), 10), (vec![2], 1, 0));
        let mut with_above = live("> ", "x", 0);
        with_above.above = vec![Line::new("a".repeat(25), Tone::Plain)];
        with_above.below = vec![Line::new("menu", Tone::Dim)];
        assert_eq!(layout(&with_above, 10), (vec![3, 1, 1], 3, 2));
        assert_eq!(layout(&live("> ", "日本", 2), 10), (vec![1], 0, 6));
    }

    #[test]
    fn printing_keeps_lines_above_the_redrawn_input() {
        let mut out = Vec::new();
        {
            let mut screen = Screen::new(&mut out, 40, false);
            screen.set_live(live("> ", "hi", 2)).unwrap();
            screen.print(&[Line::new("done", Tone::Plain)]).unwrap();
        }
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("done\r\n> hi"), "{text:?}");
    }
}
