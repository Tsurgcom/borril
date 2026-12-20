use crate::theme::{Hue, Style, Theme};
use crossterm::cursor::{MoveDown, MoveToColumn, MoveUp};
use crossterm::queue;
use crossterm::style::{Attribute, Print, SetAttribute, SetForegroundColor};
use crossterm::terminal::{Clear, ClearType};
use std::io::Write;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const BEGIN_SYNC: &str = "\u{1b}[?2026h";
const END_SYNC: &str = "\u{1b}[?2026l";
const TAB_COLUMNS: usize = 4;

/// How a whole line of text is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    /// Default colours.
    Plain,
    /// Secondary text: reasoning, status, host output.
    Dim,
    /// Errors.
    Error,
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
    /// Indices in `above` of lines layout keeps first when rows are short, such as a
    /// dialog's selected option and its question.
    pub above_keep: Vec<usize>,
    /// The prompt before the input.
    pub prompt: String,
    /// The input as typed, with newlines.
    pub input: String,
    /// A placeholder shown dim after the input while the cursor is at its end.
    pub placeholder: Option<String>,
    /// The cursor's position in `input`, in characters.
    pub cursor: usize,
    /// Lines below the input, such as the menu and the status bar.
    pub below: Vec<Line>,
    /// The index in `below` of the selected row, such as the highlighted menu item, which
    /// layout keeps when the terminal is short.
    pub below_selected: Option<usize>,
}

/// One terminal row of styled text.
pub type Row = Vec<Span>;

/// The rows of a live region and where its cursor goes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Layout {
    /// Every row, top to bottom, none wider than the terminal.
    pub rows: Vec<Row>,
    /// The index in `rows` where the below rows begin after any dropping or truncation.
    pub below_start: usize,
    /// For each row from `below_start` on, the index in `Live::below` it was wrapped from.
    pub below_map: Vec<usize>,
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
pub fn wrap_marked(spans: &[Span], cols: usize, mark: Option<usize>) -> (Vec<Row>, (usize, usize)) {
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

/// Splits a line into rows at most `cols` wide.
pub fn wrap(line: &Line, cols: usize) -> Vec<Row> {
    wrap_marked(&line.spans(), cols, None).0
}

/// Lays out the live region `cols` wide in at most `max_rows` rows, dropping the oldest
/// lines above the input first and then unselected below lines, keeping the selected and last
/// below rows and the focused above lines when possible.
pub fn layout(live: &Live, cols: usize, max_rows: usize) -> Layout {
    let cols = cols.max(1);
    let above_groups: Vec<(usize, Vec<Row>)> = live
        .above
        .iter()
        .enumerate()
        .map(|(index, line)| (index, wrap(line, cols)))
        .collect();
    let above_heights: Vec<usize> = above_groups.iter().map(|(_, rows)| rows.len()).collect();
    let below_groups: Vec<(usize, Vec<Row>)> = live
        .below
        .iter()
        .enumerate()
        .map(|(index, line)| (index, wrap(line, cols)))
        .collect();
    let below_heights: Vec<usize> = below_groups.iter().map(|(_, rows)| rows.len()).collect();
    let below_total: usize = below_heights.iter().sum();
    let indent = " ".repeat(live.prompt.width().min(cols / 2));
    let total = live.input.chars().count();
    let placeholder = (live.cursor == total)
        .then_some(live.placeholder.as_deref())
        .flatten()
        .filter(|text| !text.is_empty());
    let mut parts = live.input.split('\n').peekable();
    let mut input = Vec::new();
    let mut cursor = None;
    let mut start = 0;
    let mut i = 0;
    while let Some(part) = parts.next() {
        let last = parts.peek().is_none();
        let lead = if i == 0 {
            Span::new(live.prompt.clone(), Tone::Prompt.style())
        } else {
            Span::new(indent.clone(), Style::default())
        };
        let lead_chars = lead.text.chars().count();
        let len = part.chars().count();
        let here = cursor.is_none() && live.cursor <= start + len;
        let mark = here.then(|| lead_chars + live.cursor - start);
        let mut spans = vec![lead, Span::new(part, Style::default())];
        if last && let Some(text) = placeholder {
            spans.push(Span::new(text, Style::hue(Hue::Muted).dim()));
        }
        let (rows, at) = wrap_marked(&spans, cols, mark);
        if here {
            cursor = Some((input.len() + at.0, at.1));
        }
        start += len + 1;
        input.extend(rows);
        i += 1;
    }
    let mut cursor = cursor.unwrap_or((input.len().saturating_sub(1), 0));
    let max_rows = max_rows.max(1);
    let last_below = live.below.len().checked_sub(1);
    let selected_below = live
        .below_selected
        .filter(|index| *index < live.below.len());
    let mut focus = Vec::new();
    for &index in &live.above_keep {
        if index < above_heights.len() && !focus.contains(&index) {
            focus.push(index);
        }
    }
    let mut below_protected = last_below.map_or(0, |index| below_heights[index]);
    if let Some(index) = selected_below
        && Some(index) != last_below
    {
        below_protected += below_heights[index];
    }
    let above_protected: usize = focus.iter().map(|&index| above_heights[index]).sum();
    let footer = usize::from(below_total > 0);
    let reserve = (below_protected + above_protected)
        .max(footer)
        .min(max_rows.saturating_sub(1));
    let input_limit = max_rows.saturating_sub(reserve).max(1);
    if input.len() > input_limit {
        let first = cursor.0.saturating_sub(input_limit - 1);
        input = input.split_off(first);
        input.truncate(input_limit);
        cursor.0 -= first;
    }
    let mut remaining = max_rows.saturating_sub(input.len());
    let mut below_keep = vec![0usize; below_groups.len()];
    if let Some(last) = last_below
        && remaining > 0
    {
        if let Some(selected) = selected_below
            && selected != last
        {
            if remaining >= 2 {
                below_keep[last] = 1.min(below_heights[last]);
                remaining -= below_keep[last];
                below_keep[selected] = 1.min(below_heights[selected]);
                remaining -= below_keep[selected];
                let extra = (below_heights[selected] - below_keep[selected]).min(remaining);
                below_keep[selected] += extra;
                remaining -= extra;
                let extra = (below_heights[last] - below_keep[last]).min(remaining);
                below_keep[last] += extra;
                remaining -= extra;
            } else {
                below_keep[last] = 1.min(below_heights[last]);
                remaining -= below_keep[last];
            }
        } else {
            let take = below_heights[last].min(remaining);
            below_keep[last] = take;
            remaining -= take;
        }
    }
    let mut above_spans: Vec<Option<(usize, usize)>> = vec![None; above_groups.len()];
    for &index in &focus {
        if remaining == 0 {
            break;
        }
        if above_spans[index].is_some() {
            continue;
        }
        let take = above_heights[index].min(remaining);
        if take > 0 {
            above_spans[index] = Some((0, take));
            remaining -= take;
        }
    }
    for index in (0..below_groups.len()).rev() {
        if remaining == 0 {
            break;
        }
        if below_keep[index] > 0 {
            continue;
        }
        let take = below_heights[index].min(remaining);
        below_keep[index] = take;
        remaining -= take;
    }
    if remaining > 0 {
        for index in (0..above_groups.len()).rev() {
            if remaining == 0 {
                break;
            }
            if above_spans[index].is_some() {
                continue;
            }
            let height = above_heights[index];
            let take = height.min(remaining);
            if take == 0 {
                continue;
            }
            above_spans[index] = Some((height - take, height));
            remaining -= take;
        }
    }
    let mut above = Vec::new();
    for ((_, rows), span) in above_groups.into_iter().zip(above_spans) {
        if let Some((start, end)) = span {
            above.extend(rows.into_iter().skip(start).take(end - start));
        }
    }
    let mut below = Vec::new();
    let mut below_map = Vec::new();
    for ((index, rows), count) in below_groups.into_iter().zip(below_keep) {
        for row in rows.into_iter().take(count) {
            below.push(row);
            below_map.push(index);
        }
    }
    let cursor_row = above.len() + cursor.0;
    let below_start = above.len() + input.len();
    let mut rows = above;
    rows.extend(input);
    rows.extend(below);
    Layout {
        rows,
        below_start,
        below_map,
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

fn break_line(row: &mut usize, col: &mut usize, top: &mut usize, rows: usize) {
    *col = 0;
    if *row + 1 >= rows {
        *row = rows.saturating_sub(1);
        *top = top.saturating_sub(1);
    } else {
        *row += 1;
    }
}

fn plain_row(prompt: &str, input: &str, cols: usize) -> String {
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

fn write_text_width(
    text: &str,
    row: &mut usize,
    col: &mut usize,
    top: &mut usize,
    cols: usize,
    rows: usize,
) {
    for c in text.chars() {
        if c.is_control() {
            continue;
        }
        let w = c.width().unwrap_or(0);
        if w == 0 || w > cols {
            continue;
        }
        if *col > 0 && *col + w > cols {
            break_line(row, col, top, rows);
        }
        *col += w;
    }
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
    below_start: usize,
    below_map: Vec<usize>,
    live_top: usize,
    plain_input: Option<String>,
    title: Option<String>,
    title_shown: bool,
    title_state: crate::terminal::TitleState,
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
            below_start: 0,
            below_map: Vec::new(),
            live_top: 0,
            plain_input: None,
            title: None,
            title_shown: false,
            title_state: crate::terminal::TitleState::new(),
        }
    }

    /// Shares the terminal title state with the terminal guard so restoring the terminal
    /// resets the title only when this screen set it.
    pub fn set_title_state(&mut self, state: crate::terminal::TitleState) {
        self.title_state = state;
    }

    /// Sets the terminal title to `sequence`, an OSC sequence from [`crate::terminal`].
    pub fn set_title(&mut self, sequence: String) {
        if self.output != Output::Plain && self.title.as_deref() != Some(sequence.as_str()) {
            self.title = Some(sequence);
            self.title_shown = false;
        }
    }

    /// Records a new terminal size; the next frame redraws the whole live region.
    pub fn resize(&mut self, cols: usize, rows: usize) {
        let cols = cols.max(1);
        let rows = rows.max(2);
        if self.cols == cols && self.rows == rows {
            return;
        }
        if self.output != Output::Plain {
            let _ = self.erase();
        } else {
            self.drawn.clear();
            self.cursor_row = 0;
            self.cursor_col = 0;
            self.below_start = 0;
            self.below_map.clear();
            self.live_top = 0;
        }
        self.cols = cols;
        self.rows = rows;
    }

    /// Forgets what is drawn, after something else wrote to the terminal.
    ///
    /// The mouse mapping and live-region anchor are reset until [`Screen::anchor_cursor`]
    /// sets them again or the next frame draws.
    pub fn invalidate(&mut self) {
        self.drawn.clear();
        self.cursor_row = 0;
        self.cursor_col = 0;
        self.below_start = 0;
        self.below_map.clear();
        self.live_top = 0;
        self.plain_input = None;
    }

    /// Anchors the screen so its current cursor row sits at absolute terminal row `row`.
    pub fn anchor_cursor(&mut self, row: u16) {
        self.live_top = usize::from(row).saturating_sub(self.cursor_row);
    }

    /// Returns the 0-based index in the last frame's `below` lines for the row at absolute
    /// terminal row `row`.
    ///
    /// Every row of a wrapped below line maps to that line's index. Returns `None` for plain
    /// output, when nothing is drawn, after [`Screen::invalidate`] until
    /// [`Screen::anchor_cursor`] or [`Screen::frame`], or when `row` is not a below row.
    pub fn below_row_at(&self, row: u16) -> Option<usize> {
        if self.output == Output::Plain || self.drawn.is_empty() {
            return None;
        }
        let offset = usize::from(row).checked_sub(self.live_top)?;
        if offset < self.below_start || offset >= self.drawn.len() {
            return None;
        }
        self.below_map.get(offset - self.below_start).copied()
    }

    /// The terminal width.
    pub fn cols(&self) -> usize {
        self.cols
    }

    /// The terminal height.
    pub fn rows(&self) -> usize {
        self.rows
    }

    /// Replaces the theme and makes the next frame redraw every live row.
    pub fn set_theme(&mut self, theme: Theme) {
        if self.theme != theme {
            self.theme = theme;
            self.drawn.clear();
        }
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
        self.cursor_col = 0;
        self.below_start = 0;
        self.below_map.clear();
        self.live_top = 0;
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
        let title_changed = self.title.is_some() && !self.title_shown;
        let unchanged = self.pending.is_empty()
            && !title_changed
            && !self.drawn.is_empty()
            && next.rows == self.drawn
            && (next.cursor_row, next.cursor_col) == (self.cursor_row, self.cursor_col);
        if unchanged {
            return Ok(());
        }
        if let Some(title) = &self.title
            && !self.title_shown
        {
            queue!(self.out, Print(title))?;
            self.title_shown = true;
            self.title_state.set(true);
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
        let pending = std::mem::take(&mut self.pending);
        let mut row = self.live_top.saturating_add(start);
        let mut col = 0;
        let mut top = self.live_top;
        if !pending.is_empty() {
            for line in &pending {
                if line.text.contains('\n') {
                    for part in line.text.split('\n') {
                        write_text_width(part, &mut row, &mut col, &mut top, self.cols, self.rows);
                        break_line(&mut row, &mut col, &mut top, self.rows);
                    }
                } else {
                    for span in line.spans() {
                        write_text_width(
                            &span.text, &mut row, &mut col, &mut top, self.cols, self.rows,
                        );
                    }
                    break_line(&mut row, &mut col, &mut top, self.rows);
                }
            }
            top = row;
        }
        for (i, drawn_row) in next.rows[start..].iter().enumerate() {
            if i > 0 {
                break_line(&mut row, &mut col, &mut top, self.rows);
            }
            for span in drawn_row {
                write_text_width(
                    &span.text, &mut row, &mut col, &mut top, self.cols, self.rows,
                );
            }
        }
        for line in &pending {
            self.write_line(line)?;
        }
        for (i, drawn_row) in next.rows[start..].iter().enumerate() {
            if i > 0 {
                queue!(self.out, Print("\r\n"))?;
            }
            for span in drawn_row {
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
        self.below_start = next.below_start;
        self.below_map = next.below_map;
        self.cursor_row = next.cursor_row;
        self.cursor_col = next.cursor_col;
        self.live_top = top;
        self.out.flush()
    }

    /// Clears the whole screen and redraws the live region at the top.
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
        queue!(
            self.out,
            Clear(ClearType::All),
            crossterm::cursor::MoveTo(0, 0)
        )?;
        self.invalidate();
        self.live_top = 0;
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
            self.plain_erase()?;
            for line in std::mem::take(&mut self.pending) {
                self.write_plain_line(&line)?;
            }
            return self.out.flush();
        }
        self.frame()?;
        self.erase()?;
        if self.title_shown {
            queue!(self.out, Print(crate::terminal::title_reset_sequence()))?;
            self.title_shown = false;
            self.title_state.set(false);
        }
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
            assert_eq!(screen.below_row_at(0), None);
            screen.set_live(live("> ", "h", 1));
            screen.frame().unwrap();
            screen.finish().unwrap();
        }
        let text = String::from_utf8(out).unwrap();
        assert!(!text.contains('\u{1b}'), "{text:?}");
        assert!(text.starts_with("bold\r\n> hi"), "{text:?}");
    }

    #[test]
    fn a_footer_survives_a_tall_menu_in_a_short_terminal() {
        let mut l = live("> ", "ask", 3);
        l.above = vec![Line::new("history", Tone::Plain)];
        l.below = vec![
            Line::new("menu one", Tone::Dim),
            Line::new("menu two", Tone::Dim),
            Line::new("menu three", Tone::Dim),
            Line::new("status row", Tone::Plain),
        ];
        let laid = layout(&l, 40, 5);
        assert_eq!(laid.rows.len(), 5);
        let shown = texts(&laid);
        assert_eq!(shown.last().unwrap(), "status row");
        assert!(shown.iter().any(|t| t == "> ask"));
        assert!(laid.cursor_row < laid.rows.len());

        let one = layout(&l, 40, 1);
        assert_eq!(one.rows.len(), 1);
        assert_eq!(texts(&one), ["> ask"]);
        assert_eq!((one.cursor_row, one.cursor_col), (0, 5));

        let mut overflow_below = live("> ", "hi", 2);
        overflow_below.below = vec![
            Line::new("menu one", Tone::Dim),
            Line::new("menu two", Tone::Dim),
            Line::new("menu three", Tone::Dim),
            Line::new("status row", Tone::Plain),
        ];
        let tight = layout(&overflow_below, 40, 3);
        let shown = texts(&tight);
        assert_eq!(shown.len(), 3);
        assert_eq!(shown.last().unwrap(), "status row");
        assert_eq!(shown.first().unwrap(), "> hi");
    }

    #[test]
    fn the_title_is_set_updated_and_restored() {
        let mut out = Vec::new();
        {
            let mut screen = rich(&mut out, true);
            screen.set_title(crate::terminal::title_sequence("one", None));
            screen.set_live(live("> ", "", 0));
            screen.frame().unwrap();
            screen.set_title(crate::terminal::title_sequence("two", Some("working")));
            screen.frame().unwrap();
            screen.finish().unwrap();
        }
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("\u{1b}]2;one\u{7}"), "{text:?}");
        assert!(text.contains("\u{1b}]2;two · working\u{7}"), "{text:?}");
        assert!(
            text.ends_with(crate::terminal::title_reset_sequence()),
            "{text:?}"
        );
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

    #[test]
    fn a_placeholder_is_drawn_dim_after_the_input_at_the_end() {
        let mut l = live("> ", "hi", 2);
        l.placeholder = Some("type".into());
        let laid = layout(&l, 20, 10);
        assert_eq!(texts(&laid), ["> hitype"]);
        assert_eq!((laid.cursor_row, laid.cursor_col), (0, 4));
        assert_eq!(
            laid.rows[0].last().map(|s| (s.text.as_str(), s.style)),
            Some(("type", Style::hue(Hue::Muted).dim()))
        );
        l.cursor = 1;
        assert_eq!(texts(&layout(&l, 20, 10)), ["> hi"]);
        let mut empty = live("> ", "", 0);
        empty.placeholder = Some("ask".into());
        let laid = layout(&empty, 20, 10);
        assert_eq!(texts(&laid), ["> ask"]);
        assert_eq!((laid.cursor_row, laid.cursor_col), (0, 2));
        empty.placeholder = Some(String::new());
        assert_eq!(texts(&layout(&empty, 20, 10)), ["> "]);
        empty.placeholder = Some("ask".into());
        let narrow = layout(&empty, 3, 10);
        assert_eq!(texts(&narrow), ["> a", "sk"]);
        assert_eq!((narrow.cursor_row, narrow.cursor_col), (0, 2));
        let mut multi = live("> ", "one\n", 4);
        multi.placeholder = Some("more".into());
        let laid = layout(&multi, 20, 10);
        assert_eq!(texts(&laid), ["> one", "  more"]);
        assert_eq!((laid.cursor_row, laid.cursor_col), (1, 2));
    }

    #[test]
    fn plain_output_ignores_the_placeholder() {
        let mut out = Vec::new();
        {
            let mut screen = Screen::new(&mut out, 40, 20, Output::Plain, Theme::default());
            let mut l = live("> ", "hi", 2);
            l.placeholder = Some("type".into());
            screen.set_live(l);
            screen.frame().unwrap();
            screen.finish().unwrap();
        }
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("> hi"), "{text:?}");
        assert!(!text.contains("type"), "{text:?}");
    }

    #[test]
    fn focused_dialog_lines_keep_the_selected_option_and_its_question() {
        let mut l = live("> ", "", 0);
        l.above = vec![
            Line::new("Which colour?", Tone::Plain),
            Line::new("  1. Red", Tone::Plain),
            Line::new("  2. Blue", Tone::Plain),
        ];
        l.above_keep = vec![2, 0];
        l.below = vec![Line::new("status", Tone::Plain)];
        let laid = layout(&l, 40, 4);
        assert_eq!(texts(&laid), ["Which colour?", "  2. Blue", "> ", "status"]);
        assert_eq!(laid.cursor_row, 2);
        let tight = layout(&l, 40, 3);
        assert_eq!(texts(&tight), ["  2. Blue", "> ", "status"]);
        assert_eq!(tight.cursor_row, 1);

        let mut approval = live("> ", "", 0);
        approval.above = vec![
            Line::new("    1. Approve", Tone::Plain),
            Line::new("    2. Allow", Tone::Plain),
            Line::new("  ▸ 3. Reject", Tone::Plain),
        ];
        approval.above_keep = vec![2, 1, 0];
        approval.below = vec![Line::new("status", Tone::Plain)];
        let laid = layout(&approval, 40, 4);
        assert_eq!(
            texts(&laid),
            ["    2. Allow", "  ▸ 3. Reject", "> ", "status"]
        );
        let tight = layout(&approval, 40, 3);
        assert_eq!(texts(&tight), ["  ▸ 3. Reject", "> ", "status"]);
    }

    #[test]
    fn selected_menu_row_survives_short_heights_and_keeps_its_mouse_mapping() {
        let mut l = live("> ", "", 0);
        l.below = vec![
            Line::new("menu one", Tone::Dim),
            Line::new("menu two", Tone::Dim),
            Line::new("status long row", Tone::Plain),
        ];
        l.below_selected = Some(1);
        let laid = layout(&l, 10, 3);
        assert_eq!(texts(&laid), ["> ", "menu two", "status lon"]);
        assert_eq!(laid.below_start, 1);
        assert_eq!(laid.below_map, [1, 2]);

        let mut out = Vec::new();
        let mut screen = Screen::new(
            &mut out,
            10,
            4,
            Output::Rich { color: false },
            Theme::default(),
        );
        screen.set_live(l);
        screen.anchor_cursor(0);
        screen.frame().unwrap();
        assert_eq!(screen.below_row_at(1), Some(1));
        assert_eq!(screen.below_row_at(2), Some(2));
        assert_eq!(screen.below_row_at(0), None);
        assert_eq!(screen.below_row_at(3), None);
    }

    #[test]
    fn selected_row_survives_when_the_last_below_line_wraps() {
        let mut l = live("> ", "", 0);
        l.below = vec![
            Line::new("menu one", Tone::Dim),
            Line::new("menu two", Tone::Dim),
            Line::new("status long row", Tone::Plain),
        ];
        l.below_selected = Some(1);
        let laid = layout(&l, 10, 4);
        assert_eq!(texts(&laid), ["> ", "menu two", "status lon", "g row"]);
        assert_eq!(laid.below_map, [1, 2, 2]);

        let tight = layout(&l, 10, 3);
        assert_eq!(texts(&tight), ["> ", "menu two", "status lon"]);
        assert_eq!(tight.below_map, [1, 2]);
    }

    #[test]
    fn below_start_marks_the_footer_rows_after_truncation() {
        let mut l = live("> ", "x", 1);
        l.above = vec![Line::new("history", Tone::Plain)];
        l.below = vec![Line::new("menu", Tone::Dim)];
        let laid = layout(&l, 40, 10);
        assert_eq!(laid.below_start, 2);
        assert_eq!(texts(&laid), ["history", "> x", "menu"]);
        let no_below = layout(&live("> ", "x", 1), 40, 10);
        assert_eq!(no_below.below_start, no_below.rows.len());
        let mut overflow = live("> ", "hi", 2);
        overflow.below = vec![
            Line::new("menu one", Tone::Dim),
            Line::new("menu two", Tone::Dim),
            Line::new("menu three", Tone::Dim),
            Line::new("status row", Tone::Plain),
        ];
        let tight = layout(&overflow, 40, 3);
        assert_eq!(tight.below_start, 1);
        assert_eq!(texts(&tight), ["> hi", "menu three", "status row"]);
    }

    #[test]
    fn the_live_region_anchor_maps_below_rows_to_terminal_rows() {
        let mut out = Vec::new();
        {
            let mut screen = rich(&mut out, false);
            let mut l = live("> ", "hi", 2);
            l.above = vec![Line::new("above", Tone::Plain)];
            l.below = vec![
                Line::new("menu", Tone::Dim),
                Line::new("status", Tone::Plain),
            ];
            screen.set_live(l);
            screen.anchor_cursor(9);
            screen.frame().unwrap();
            assert_eq!(screen.below_row_at(11), Some(0));
            assert_eq!(screen.below_row_at(12), Some(1));
            assert_eq!(screen.below_row_at(9), None);
            assert_eq!(screen.below_row_at(10), None);
            assert_eq!(screen.below_row_at(13), None);
            screen.anchor_cursor(10);
            screen.print(&[Line::new("done", Tone::Plain)]);
            screen.frame().unwrap();
            assert_eq!(screen.below_row_at(12), Some(0));
            assert_eq!(screen.below_row_at(13), Some(1));
            assert_eq!(screen.below_row_at(11), None);
            assert_eq!(screen.below_row_at(14), None);
            screen.invalidate();
            assert_eq!(screen.below_row_at(12), None);
            screen.anchor_cursor(9);
            screen.frame().unwrap();
            assert_eq!(screen.below_row_at(11), Some(0));
            assert_eq!(screen.below_row_at(12), Some(1));
        }
    }

    #[test]
    fn frame_tracks_live_top_after_wrapped_pending_lines() {
        let mut out = Vec::new();
        {
            let mut screen = Screen::new(
                &mut out,
                5,
                5,
                Output::Rich { color: false },
                Theme::default(),
            );
            let mut l = live("> ", "x", 1);
            l.below = vec![Line::new("m", Tone::Dim)];
            screen.set_live(l);
            screen.anchor_cursor(0);
            screen.print(&[Line::new("abcdefghij", Tone::Plain)]);
            screen.frame().unwrap();
            assert_eq!(screen.live_top, 2);
            assert_eq!(screen.below_row_at(3), Some(0));
            assert_eq!(screen.below_row_at(2), None);
            assert_eq!(screen.below_row_at(4), None);
        }
    }

    #[test]
    fn frame_tracks_live_top_when_writing_scrolls() {
        let mut out = Vec::new();
        {
            let mut screen = Screen::new(
                &mut out,
                10,
                4,
                Output::Rich { color: false },
                Theme::default(),
            );
            let mut l = live("> ", "hi", 2);
            l.below = vec![Line::new("m1", Tone::Dim), Line::new("m2", Tone::Dim)];
            screen.set_live(l);
            screen.anchor_cursor(0);
            let pending: Vec<Line> = (0..5).map(|_| Line::new("p", Tone::Plain)).collect();
            screen.print(&pending);
            screen.frame().unwrap();
            assert_eq!(screen.live_top, 1);
            assert_eq!(screen.below_row_at(2), Some(0));
            assert_eq!(screen.below_row_at(3), Some(1));
            assert_eq!(screen.below_row_at(1), None);
            assert_eq!(screen.below_row_at(0), None);
        }
    }

    #[test]
    fn below_truncation_keeps_the_selected_row_and_maps_wrapped_rows() {
        let mut l = live("> ", "hi", 2);
        l.below = vec![
            Line::new("one", Tone::Dim),
            Line::new("two", Tone::Dim),
            Line::new("three", Tone::Dim),
            Line::new("footer", Tone::Dim),
            Line::new("status", Tone::Plain),
        ];
        l.below_selected = Some(2);
        let laid = layout(&l, 40, 3);
        assert_eq!(texts(&laid), ["> hi", "three", "status"]);
        assert_eq!(laid.below_start, 1);
        assert_eq!(laid.below_map, [2, 4]);

        let mut wrapped = live("> ", "hi", 2);
        wrapped.below = vec![
            Line::new("menu one two three", Tone::Dim),
            Line::new("status", Tone::Plain),
        ];
        let laid = layout(&wrapped, 8, 10);
        assert!(laid.below_map.len() >= 2);
        assert!(
            laid.below_map[..laid.below_map.len() - 1]
                .iter()
                .all(|row| *row == 0)
        );
        assert_eq!(laid.below_map[laid.below_map.len() - 1], 1);

        let mut screen_out = Vec::new();
        let mut screen = Screen::new(
            &mut screen_out,
            8,
            10,
            Output::Rich { color: false },
            Theme::default(),
        );
        let mut live_region = live("> ", "hi", 2);
        live_region.below = wrapped.below;
        screen.set_live(live_region);
        screen.anchor_cursor(0);
        screen.frame().unwrap();
        let below_start = screen.below_start;
        assert!(
            (below_start..screen.drawn.len() - 1)
                .all(|row| screen.below_row_at(row as u16) == Some(0))
        );
        assert_eq!(
            screen.below_row_at((screen.drawn.len() - 1) as u16),
            Some(1)
        );
    }

    #[test]
    fn resize_and_invalidate_reset_the_anchor_and_mapping() {
        let mut out = Vec::new();
        {
            let mut screen = rich(&mut out, false);
            let mut l = live("> ", "hi", 2);
            l.below = vec![
                Line::new("menu", Tone::Dim),
                Line::new("status", Tone::Plain),
            ];
            screen.set_live(l.clone());
            screen.anchor_cursor(5);
            screen.frame().unwrap();
            assert_eq!(screen.below_row_at(6), Some(0));
            assert_eq!(screen.below_row_at(7), Some(1));

            screen.resize(30, 10);
            assert_eq!(screen.live_top, 0);
            assert_eq!(screen.below_row_at(6), None);
            screen.anchor_cursor(6);
            screen.frame().unwrap();
            assert_eq!(screen.below_row_at(7), Some(0));
            assert_eq!(screen.below_row_at(8), Some(1));

            screen.invalidate();
            assert_eq!(screen.live_top, 0);
            assert_eq!(screen.below_row_at(7), None);
            screen.frame().unwrap();
            assert_eq!(screen.below_row_at(1), Some(0));
            assert_eq!(screen.below_row_at(2), Some(1));
        }
    }

    #[test]
    fn marks_count_controls_and_wide_characters_never_overflow() {
        let controlled = layout(&live("> ", "a\r\rb", 3), 20, 10);
        assert_eq!(texts(&controlled), ["> ab"]);
        assert_eq!((controlled.cursor_row, controlled.cursor_col), (0, 3));

        let mut hinted = live("> ", "a\r\r", 3);
        hinted.placeholder = Some("xy".into());
        let laid = layout(&hinted, 20, 10);
        assert_eq!(texts(&laid), ["> axy"]);
        assert_eq!((laid.cursor_row, laid.cursor_col), (0, 3));

        let tabbed = layout(&live("> ", "a\tb", 2), 20, 10);
        assert_eq!(texts(&tabbed), ["> a    b"]);
        assert_eq!((tabbed.cursor_row, tabbed.cursor_col), (0, 7));
        assert_eq!(plain_row("> ", "a\tb", 20), "> a    b");

        let (rows, at) = wrap_marked(&[Span::new("日本", Style::default())], 1, Some(0));
        assert!(
            rows.iter()
                .all(|row| row.iter().map(|s| s.text.width()).sum::<usize>() <= 1)
        );
        assert_eq!(at, (0, 0));
        let laid = layout(&live("", "日", 1), 1, 5);
        assert!(
            laid.rows
                .iter()
                .all(|row| row.iter().map(|s| s.text.width()).sum::<usize>() <= 1)
        );
    }

    #[test]
    fn screen_title_state_tracks_frame_and_finish() {
        let mut out = Vec::new();
        let state = crate::terminal::TitleState::new();
        let mut screen = rich(&mut out, true);
        screen.set_title_state(state.clone());
        screen.set_title(crate::terminal::title_sequence("one", None));
        screen.set_live(live("> ", "", 0));
        screen.frame().unwrap();
        assert!(state.is_set());
        screen.finish().unwrap();
        assert!(!state.is_set());
    }

    #[test]
    fn plain_clear_replaces_the_input_once() {
        let mut out = Vec::new();
        {
            let mut screen = Screen::new(&mut out, 20, 20, Output::Plain, Theme::default());
            screen.set_live(live("> ", "hi", 2));
            screen.frame().unwrap();
            screen.clear().unwrap();
        }
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text, "> hi\r    \r> hi");
    }

    #[test]
    fn plain_input_stays_on_one_row_and_erase_clears_it_without_wrapping() {
        let mut out = Vec::new();
        {
            let mut screen = Screen::new(&mut out, 5, 20, Output::Plain, Theme::default());
            screen.set_live(live("> ", "abcdefgh", 9));
            screen.frame().unwrap();
            screen.set_live(live("> ", "a", 2));
            screen.frame().unwrap();
        }
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text, "…efgh\r     \r> a");
    }

    #[test]
    fn plain_resize_redraws_the_visible_row_and_never_erases_wrapped_rows() {
        let mut out = Vec::new();
        {
            let mut screen = Screen::new(&mut out, 20, 20, Output::Plain, Theme::default());
            screen.set_live(live("> ", "abcdefgh", 9));
            screen.frame().unwrap();
            screen.resize(5, 20);
            screen.frame().unwrap();
            screen.resize(20, 20);
            screen.frame().unwrap();
        }
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text, "> abcdefgh\r\n…efgh\r     \r> abcdefgh");
    }
}
