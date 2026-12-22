//! The terminal screen: a scrollable transcript above an input box, menu and status bar that
//! stay pinned to the bottom, drawn on the alternate screen; or appended plain text.

use crate::terminfo::{Capabilities, Charset};
use crate::theme::{Back, Hue, Style, Theme};
use base64::Engine;
use crossterm::cursor::{MoveTo, Show};
use crossterm::queue;
use crossterm::style::{Attribute, Print, SetAttribute, SetBackgroundColor, SetForegroundColor};
use crossterm::terminal::{Clear, ClearType};
use std::collections::{HashMap, VecDeque};
use std::io::Write;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const BEGIN_SYNC: &str = "\u{1b}[?2026h";
const END_SYNC: &str = "\u{1b}[?2026l";
const ENTER_ALTERNATE: &str = "\u{1b}[?1049h";
const LEAVE_ALTERNATE: &str = "\u{1b}[?1049l";
const TAB_COLUMNS: usize = 4;
const HISTORY_LINES: usize = 50_000;
const HISTORY_DROP: usize = 5_000;
const CACHED_LINES: usize = 4_096;
const EXIT_LINES: usize = 2_000;
const WHEEL_ROWS: usize = 3;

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

/// One terminal row of styled text.
pub type Row = Vec<Span>;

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

fn row_width(row: &Row) -> usize {
    row.iter().map(|s| s.text.width()).sum()
}

/// Splits a line into rows at most `cols` wide.
///
/// When the line ends in text on a background, such as an added diff line, its last row is
/// filled with that background to the full width.
pub fn wrap(line: &Line, cols: usize) -> Vec<Row> {
    let spans = line.spans();
    let mut rows = wrap_marked(&spans, cols, None).0;
    if let Some(style) = spans
        .last()
        .map(|s| s.style)
        .filter(|s| s.back != Back::None)
        && let Some(last) = rows.last_mut()
    {
        let fill = Style::default().on(style.back);
        for _ in row_width(last)..cols {
            push_char(last, ' ', fill);
        }
    }
    rows
}

fn line_parts(line: &Line) -> Vec<Line> {
    if line.text.contains('\n') {
        line.text
            .split('\n')
            .map(|part| Line::new(part, line.tone))
            .collect()
    } else {
        vec![line.clone()]
    }
}

fn spaces(n: usize) -> Span {
    Span::new(" ".repeat(n), Style::default())
}

fn rule(n: usize) -> String {
    "─".repeat(n)
}

/// The input box's rows and where its cursor goes, relative to the box.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InputBox {
    /// Every row of the box, top to bottom, none wider than the width it was laid out in.
    pub rows: Vec<Row>,
    /// The cursor's row.
    pub cursor_row: usize,
    /// The cursor's column.
    pub cursor_col: usize,
}

/// Lays out the input box `width` columns wide with at most `max_text` rows of text.
///
/// With `borders` the box is the outline of a name cell and a text cell, joined where the `:`
/// after the name sits; continuation rows line up under the text. A name that leaves no room
/// for text is shortened, then dropped. The text scrolls inside the box to keep the cursor
/// visible. `newer`, when given, is set into the right of the top border. Without borders the
/// box is its text rows only, led by the name and `:`.
pub fn input_box(
    live: &Live,
    width: usize,
    max_text: usize,
    borders: bool,
    newer: Option<&str>,
) -> InputBox {
    let width = width.max(1);
    let border = Style::hue(Hue::Border);
    let borders = borders && width >= 5;
    let frame = if borders { 4 } else { 0 };
    let mut name = live.name.clone();
    if !name.is_empty() && width < frame + name.width() + 3 + 8 {
        let room = width.saturating_sub(frame + 3 + 8);
        name = if room >= 4 {
            crate::identity::shorten_middle(&name, room)
        } else {
            String::new()
        };
    }
    let name_width = name.width();
    let lead_width = if name.is_empty() { 0 } else { name_width + 3 };
    let text_width = width.saturating_sub(frame + lead_width).max(1);
    let total = live.input.chars().count();
    let placeholder = (live.cursor == total)
        .then_some(live.placeholder.as_deref())
        .flatten()
        .filter(|text| !text.is_empty());
    let mut parts = live.input.split('\n').peekable();
    let mut text_rows: Vec<Row> = Vec::new();
    let mut cursor = None;
    let mut start = 0;
    while let Some(part) = parts.next() {
        let last = parts.peek().is_none();
        let len = part.chars().count();
        let here = cursor.is_none() && live.cursor <= start + len;
        let mark = here.then(|| live.cursor - start);
        let mut spans = vec![Span::new(part, Style::default())];
        if last && let Some(text) = placeholder {
            spans.push(Span::new(text, border));
        }
        let (rows, at) = wrap_marked(&spans, text_width, mark);
        if here {
            cursor = Some((text_rows.len() + at.0, at.1));
        }
        start += len + 1;
        text_rows.extend(rows);
    }
    let cursor = cursor.unwrap_or((text_rows.len().saturating_sub(1), 0));
    let visible = text_rows.len().min(max_text.max(1));
    let first = cursor
        .0
        .saturating_sub(visible - 1)
        .min(text_rows.len() - visible);
    let joint = 2 + name_width + 1;
    let mut rows = Vec::new();
    if borders {
        let right = if name.is_empty() {
            width - 2
        } else {
            width - joint - 2
        };
        let mut top = vec![Span::new("┌", border)];
        if !name.is_empty() {
            top.push(Span::new(rule(joint - 1), border));
            top.push(Span::new("┬", border));
        }
        match newer.filter(|label| label.width() + 4 <= right) {
            Some(label) => {
                top.push(Span::new(rule(right - label.width() - 3), border));
                top.push(Span::new(" ", border));
                top.push(Span::new(label, Style::hue(Hue::Accent)));
                top.push(Span::new(" ─", border));
            }
            None => top.push(Span::new(rule(right), border)),
        }
        top.push(Span::new("┐", border));
        rows.push(top);
    }
    for (i, text) in text_rows[first..first + visible].iter().enumerate() {
        let mut row = Vec::new();
        if borders {
            row.push(Span::new("│", border));
            row.push(spaces(1));
        }
        if !name.is_empty() {
            if i == 0 {
                row.push(Span::new(name.clone(), Style::default()));
                row.push(spaces(1));
                row.push(Span::new(":", border));
            } else {
                row.push(spaces(name_width + 2));
            }
            row.push(spaces(1));
        }
        let used = row_width(text);
        row.extend(text.iter().cloned());
        if borders {
            row.push(spaces(text_width.saturating_sub(used) + 1));
            row.push(Span::new("│", border));
        }
        rows.push(row);
    }
    if borders {
        let mut bottom = vec![Span::new("└", border)];
        if name.is_empty() {
            bottom.push(Span::new(rule(width - 2), border));
        } else {
            bottom.push(Span::new(rule(joint - 1), border));
            bottom.push(Span::new("┴", border));
            bottom.push(Span::new(rule(width - joint - 2), border));
        }
        bottom.push(Span::new("┘", border));
        rows.push(bottom);
    }
    let lead = usize::from(borders) * 2 + lead_width;
    InputBox {
        rows,
        cursor_row: usize::from(borders) + cursor.0 - first,
        cursor_col: lead + cursor.1,
    }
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

fn coalesce(row: Row) -> Row {
    let mut out: Row = Vec::with_capacity(row.len());
    for span in row {
        match out.last_mut() {
            Some(last) if last.style == span.style => last.text.push_str(&span.text),
            _ if span.text.is_empty() => {}
            _ => out.push(span),
        }
    }
    out
}

fn invert(row: &Row, from: usize, to: usize) -> Row {
    let mut out = Row::new();
    let mut col = 0;
    for span in row {
        for c in span.text.chars() {
            let style = if col >= from && col < to {
                span.style.inverse()
            } else {
                span.style
            };
            push_char(&mut out, c, style);
            col += c.width().unwrap_or(0);
        }
    }
    out
}

fn row_text(row: &Row, from: usize, to: usize) -> String {
    let mut out = String::new();
    let mut col = 0;
    for span in row {
        for c in span.text.chars() {
            if col >= from && col < to {
                out.push(c);
            }
            col += c.width().unwrap_or(0);
        }
    }
    out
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Selection {
    anchor: (usize, usize),
    head: (usize, usize),
}

impl Selection {
    fn ordered(&self) -> ((usize, usize), (usize, usize)) {
        if self.anchor <= self.head {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }

    fn columns(&self, row: usize) -> Option<(usize, usize)> {
        let (start, end) = self.ordered();
        if row < start.0 || row > end.0 {
            return None;
        }
        let from = if row == start.0 { start.1 } else { 0 };
        let to = if row == end.0 { end.1 + 1 } else { usize::MAX };
        Some((from, to))
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminfo::{Charset, Terminfo};

    fn live(prompt: &str, input: &str, cursor: usize) -> Live {
        Live {
            prompt: prompt.into(),
            name: "ada".into(),
            input: input.into(),
            cursor,
            ..Live::default()
        }
    }

    fn texts(rows: &[Row]) -> Vec<String> {
        rows.iter()
            .map(|r| r.iter().map(|s| s.text.as_str()).collect::<String>())
            .collect()
    }

    fn rich(out: &mut Vec<u8>, cols: usize, rows: usize) -> Screen<&mut Vec<u8>> {
        Screen::new(
            out,
            cols,
            rows,
            Output::Rich { color: true },
            Theme::default(),
        )
    }

    fn screen_text(screen: &mut Screen<&mut Vec<u8>>) -> Vec<String> {
        let (rows, _) = screen.compose();
        texts(&rows)
            .into_iter()
            .map(|r| r.trim_end().to_string())
            .collect()
    }

    fn numbered(n: usize) -> Vec<Line> {
        (0..n)
            .map(|i| Line::new(format!("line {i}"), Tone::Plain))
            .collect()
    }

    #[test]
    fn the_box_takes_the_width_less_one_with_joints_on_the_colon() {
        let mut l = live("> ", "", 0);
        l.placeholder = Some("Send a message to coach".into());
        let laid = input_box(&l, 39, 5, true, None);
        assert_eq!(
            texts(&laid.rows),
            [
                "┌─────┬───────────────────────────────┐",
                "│ ada : Send a message to coach       │",
                "└─────┴───────────────────────────────┘",
            ]
        );
        for row in &laid.rows {
            assert_eq!(row_width(row), 39);
        }
        let top = texts(&laid.rows)[0].chars().position(|c| c == '┬');
        let colon = texts(&laid.rows)[1].chars().position(|c| c == ':');
        assert_eq!(top, colon);
        assert_eq!((laid.cursor_row, laid.cursor_col), (1, 8));
        let placeholder = laid.rows[1]
            .iter()
            .find(|s| s.text.starts_with("Send"))
            .unwrap();
        assert_eq!(placeholder.style, Style::hue(Hue::Border));
        assert!(
            laid.rows[0]
                .iter()
                .all(|s| s.style == Style::hue(Hue::Border))
        );
        let typed = input_box(&live("> ", "hi", 2), 39, 5, true, None);
        let text = typed.rows[1].iter().find(|s| s.text == "hi").unwrap();
        assert_eq!(text.style, Style::default());
    }

    #[test]
    fn multi_line_drafts_grow_align_under_the_text_and_scroll_to_the_cursor() {
        let laid = input_box(&live("> ", "one\ntwo", 7), 20, 5, true, None);
        assert_eq!(
            texts(&laid.rows),
            [
                "┌─────┬────────────┐",
                "│ ada : one        │",
                "│       two        │",
                "└─────┴────────────┘",
            ]
        );
        assert_eq!((laid.cursor_row, laid.cursor_col), (2, 11));
        let tall = "x\n".repeat(9) + "end";
        let laid = input_box(&live("> ", &tall, tall.chars().count()), 20, 3, true, None);
        assert_eq!(laid.rows.len(), 5);
        assert_eq!(texts(&laid.rows)[3], "│       end        │");
        assert_eq!(laid.cursor_row, 3);
        let laid = input_box(&live("> ", &tall, 0), 20, 3, true, None);
        assert_eq!(texts(&laid.rows)[1], "│ ada : x          │");
        assert_eq!((laid.cursor_row, laid.cursor_col), (1, 8));
        let wrapped = input_box(&live("> ", &"y".repeat(20), 20), 20, 5, true, None);
        assert_eq!(
            texts(&wrapped.rows)[1..4],
            [
                "│ ada : yyyyyyyyyy │",
                "│       yyyyyyyyyy │",
                "│                  │"
            ]
        );
        assert_eq!((wrapped.cursor_row, wrapped.cursor_col), (3, 8));
    }

    #[test]
    fn narrow_and_short_terminals_degrade_cleanly() {
        let mut l = live("> ", "hello", 5);
        l.name = "abcdefghijklmnopqrstuvwx".into();
        let laid = input_box(&l, 30, 3, true, None);
        assert!(
            texts(&laid.rows)[1].contains('…'),
            "{:?}",
            texts(&laid.rows)
        );
        for row in &laid.rows {
            assert_eq!(row_width(row), 30);
        }
        let tiny = input_box(&l, 12, 3, true, None);
        assert_eq!(texts(&tiny.rows)[1], "│ hello    │");
        assert_eq!(tiny.cursor_col, 7);
        let flat = input_box(&live("> ", "hi", 2), 20, 1, false, None);
        assert_eq!(texts(&flat.rows), ["ada : hi"]);
        assert_eq!((flat.cursor_row, flat.cursor_col), (0, 8));
        let sliver = input_box(&live("> ", "hi", 2), 3, 1, true, None);
        assert!(sliver.rows.iter().all(|r| row_width(r) <= 3));
        for (cols, rows) in [(80, 24), (40, 10), (20, 6), (10, 3), (4, 2), (1, 1)] {
            let mut out = Vec::new();
            let mut screen = rich(&mut out, cols, rows);
            screen.print(&numbered(50));
            let mut l = live("> ", "a long draft that wraps", 23);
            l.status = Some(Line::new("model", Tone::Dim));
            l.menu = vec![
                Line::new("/help", Tone::Plain),
                Line::new("footer", Tone::Dim),
            ];
            l.menu_selected = Some(0);
            screen.set_live(l);
            let (drawn, cursor) = screen.compose();
            assert_eq!(drawn.len(), rows, "{cols}x{rows}");
            assert!(
                drawn.iter().all(|r| row_width(r) < cols.max(2)),
                "{cols}x{rows}"
            );
            assert!(cursor.0 < rows && cursor.1 < cols.max(1), "{cols}x{rows}");
        }
    }

    #[test]
    fn the_box_and_status_stay_pinned_while_the_transcript_scrolls() {
        let mut out = Vec::new();
        let mut screen = rich(&mut out, 30, 10);
        let mut l = live("> ", "draft", 5);
        l.status = Some(Line::new("model", Tone::Dim));
        screen.set_live(l);
        screen.print(&numbered(40));
        let shown = screen_text(&mut screen);
        assert_eq!(shown[5], "line 39");
        assert_eq!(shown[7], "│ ada : draft               │");
        assert_eq!(shown[9], "model");
        screen.page(false);
        let shown = screen_text(&mut screen);
        assert!(!screen.following());
        assert_eq!(shown[0], "line 29");
        assert!(shown[6].contains("↓ 5 more"), "{shown:?}");
        assert_eq!(shown[7], "│ ada : draft               │");
        screen.print(&numbered(3));
        let shown = screen_text(&mut screen);
        assert_eq!(shown[0], "line 29", "new output must not move the view");
        assert!(shown[6].contains("↓ 8 more"), "{shown:?}");
        screen.wheel(true);
        screen.wheel(true);
        screen.wheel(true);
        let shown = screen_text(&mut screen);
        assert!(screen.following());
        assert_eq!(shown[5], "line 2");
        assert!(!shown[6].contains("more"));
        screen.scroll_to_top();
        assert_eq!(screen_text(&mut screen)[0], "line 0");
        screen.follow();
        assert_eq!(screen_text(&mut screen)[5], "line 2");
    }

    #[test]
    fn the_tail_scrolls_with_the_transcript_and_the_dock_stays_above_the_box() {
        let mut out = Vec::new();
        let mut screen = rich(&mut out, 30, 10);
        screen.print(&numbered(2));
        let mut l = live("> ", "", 0);
        l.tail = vec![Line::new("streaming", Tone::Plain)];
        l.dock = vec![Line::new("● working", Tone::Plain)];
        screen.set_live(l);
        let shown = screen_text(&mut screen);
        assert_eq!(shown[..3], ["line 0", "line 1", "streaming"]);
        assert_eq!(shown[6], "● working");
        assert!(shown[7].starts_with('┌'));
    }

    #[test]
    fn a_dialog_keeps_its_selected_option_and_a_menu_its_selection_when_rows_are_short() {
        let mut out = Vec::new();
        let mut screen = rich(&mut out, 30, 9);
        let mut l = live("> ", "", 0);
        l.dock = (0..8)
            .map(|i| Line::new(format!("option {i}"), Tone::Plain))
            .collect();
        l.dock_keep = vec![6, 0];
        l.status = Some(Line::new("model", Tone::Dim));
        screen.set_live(l);
        let shown = screen_text(&mut screen);
        assert!(shown.contains(&"option 6".to_string()), "{shown:?}");
        assert!(shown.contains(&"option 0".to_string()), "{shown:?}");
        assert_eq!(shown[8], "model");
        let mut l = live("> ", "/", 1);
        l.menu = (0..10)
            .map(|i| Line::new(format!("item {i}"), Tone::Plain))
            .collect();
        l.menu.push(Line::new("footer", Tone::Dim));
        l.menu_selected = Some(7);
        screen.set_live(l);
        let shown = screen_text(&mut screen);
        let at = shown.iter().position(|r| r == "item 7").unwrap();
        assert!(shown.contains(&"footer".to_string()), "{shown:?}");
        screen.drawn = vec![Row::new(); 9];
        assert_eq!(screen.hit(at as u16), Hit::Menu(7));
        assert_eq!(screen.hit(8), Hit::Other);
    }

    #[test]
    fn resizing_rewraps_once_and_keeps_the_line_at_the_top() {
        let mut out = Vec::new();
        let mut screen = rich(&mut out, 40, 10);
        screen.set_live(live("> ", "", 0));
        let long: Vec<Line> = (0..200)
            .map(|i| Line::new(format!("{i:03} {}", "w".repeat(30)), Tone::Plain))
            .collect();
        screen.print(&long);
        screen.compose();
        screen.scroll(-50);
        let before = screen_text(&mut screen)[0].clone();
        screen.resize(20, 10);
        screen.frame().unwrap();
        let after = screen_text(&mut screen);
        assert_eq!(after[0][..3], before[..3], "{after:?}");
        assert_eq!(screen.end, 400);
        assert!(screen.cache.len() <= 20);
    }

    #[test]
    fn many_lines_are_cheap_and_the_oldest_are_dropped_past_the_limit() {
        let mut out = Vec::new();
        let mut screen = rich(&mut out, 40, 10);
        screen.set_live(live("> ", "", 0));
        screen.print(&numbered(HISTORY_LINES + 10));
        assert_eq!(screen.history.len(), HISTORY_LINES + 10 - HISTORY_DROP);
        assert_eq!(screen.base, HISTORY_DROP);
        let shown = screen_text(&mut screen);
        assert_eq!(shown[6], format!("line {}", HISTORY_LINES + 9));
        assert!(screen.cache.len() <= 10);
        screen.scroll_to_top();
        assert_eq!(screen_text(&mut screen)[0], format!("line {HISTORY_DROP}"));
    }

    #[test]
    fn diff_rows_fill_their_background_and_write_it() {
        let line = Line::styled(vec![
            Span::new("+ ", Style::hue(Hue::Added).bold().on(Back::Added)),
            Span::new("let x = 1;", Style::default().on(Back::Added)),
        ]);
        let rows = wrap(&line, 20);
        assert_eq!(row_width(&rows[0]), 20);
        assert_eq!(
            rows[0].last().unwrap().style,
            Style::default().on(Back::Added)
        );
        let mut out = Vec::new();
        {
            let mut screen = rich(&mut out, 21, 10);
            screen.set_capabilities(Capabilities {
                light: Some(false),
                ..Capabilities::default()
            });
            screen.print(std::slice::from_ref(&line));
            screen.set_live(live("> ", "", 0));
            screen.frame().unwrap();
        }
        let text = String::from_utf8_lossy(&out).into_owned();
        assert!(text.contains("\u{1b}[48;5;22m"), "{text:?}");
        let mut out = Vec::new();
        {
            let mut screen = rich(&mut out, 21, 10);
            screen.set_capabilities(Capabilities {
                colors_256: false,
                ..Capabilities::default()
            });
            screen.print(&[line]);
            screen.set_live(live("> ", "", 0));
            screen.frame().unwrap();
        }
        let text = String::from_utf8_lossy(&out).into_owned();
        assert!(text.contains("\u{1b}[48;5;2m+ "), "{text:?}");
        assert!(!text.contains("\u{1b}[38;5;10m"), "{text:?}");
    }

    #[test]
    fn acs_terminals_get_line_drawing_through_smacs_and_rmacs() {
        let info = Terminfo {
            colors: Some(8),
            smacs: Some(b"\x1b(0".to_vec()),
            rmacs: Some(b"\x1b(B".to_vec()),
            acsc: Some(b"jjkkllmmqqxxwwvv~~".to_vec()),
            enacs: Some(b"\x1b)0".to_vec()),
        };
        let mut out = Vec::new();
        {
            let mut screen = rich(&mut out, 21, 10);
            screen.set_capabilities(Capabilities {
                charset: Charset::detect(false, Some(&info)),
                colors_256: false,
                light: None,
            });
            screen.set_live(live("> ", "", 0));
            screen.frame().unwrap();
        }
        let text = String::from_utf8_lossy(&out).into_owned();
        assert!(text.contains("\u{1b}[?1049h\u{1b})0"), "{text:?}");
        assert!(text.contains("\u{1b}(0lqqqqqw"), "{text:?}");
        assert!(text.contains("\u{1b}(0x\u{1b}(B"), "{text:?}");
        assert!(!text.contains('┌') && !text.contains('─'), "{text:?}");
        let mut out = Vec::new();
        {
            let mut screen = rich(&mut out, 21, 10);
            screen.set_capabilities(Capabilities {
                charset: Charset::Ascii,
                colors_256: false,
                light: None,
            });
            screen.set_live(live("> ", "", 0));
            screen.frame().unwrap();
        }
        let text = String::from_utf8_lossy(&out).into_owned();
        assert!(text.contains("+-----+"), "{text:?}");
        assert!(text.contains('|'), "{text:?}");
    }

    #[test]
    fn only_changed_rows_are_rewritten_inside_one_synchronized_update() {
        let mut out = Vec::new();
        {
            let mut screen = rich(&mut out, 30, 10);
            let mut l = live("> ", "", 0);
            l.tail = vec![
                Line::new("first", Tone::Plain),
                Line::new("second", Tone::Plain),
            ];
            screen.set_live(l.clone());
            screen.frame().unwrap();
            l.tail[1] = Line::new("second!", Tone::Plain);
            screen.set_live(l.clone());
            screen.frame().unwrap();
            screen.frame().unwrap();
        }
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text.matches(BEGIN_SYNC).count(), 2, "{text:?}");
        assert_eq!(text.matches(ENTER_ALTERNATE).count(), 1);
        let second = text.split(END_SYNC).nth(1).unwrap();
        assert!(
            !second.contains("first") && second.contains("second!"),
            "{second:?}"
        );
        assert!(!second.contains('┌'), "{second:?}");
    }

    #[test]
    fn dragging_selects_text_that_is_copied_with_osc_52() {
        let mut out = Vec::new();
        {
            let mut screen = rich(&mut out, 12, 10);
            screen.set_live(live("> ", "", 0));
            screen.print(&[
                Line::new("hello world again", Tone::Plain),
                Line::new("next", Tone::Plain),
            ]);
            screen.frame().unwrap();
            screen.select_start(6, 0);
            screen.select_extend(3, 2);
            let (rows, _) = screen.compose();
            assert!(rows[0].iter().any(|s| s.style.inverse && s.text == "world"));
            let text = screen.selected_text().unwrap();
            assert_eq!(text, "world again\nnext");
            screen.copy(&text).unwrap();
            screen.select_start(1, 0);
            assert_eq!(screen.selected_text(), None);
        }
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.ends_with("\u{1b}]52;c;d29ybGQgYWdhaW4KbmV4dA==\u{7}"),
            "{text:?}"
        );
    }

    #[test]
    fn finishing_leaves_the_alternate_screen_then_prints_the_transcript() {
        let mut out = Vec::new();
        let state = crate::terminal::ScreenState::new();
        {
            let mut screen = rich(&mut out, 30, 10);
            screen.set_state(state.clone());
            screen.set_title(crate::terminal::title_sequence("one", None));
            screen.print(&[Line::new("kept", Tone::Plain)]);
            screen.set_live(live("> ", "draft", 5));
            screen.frame().unwrap();
            assert!(state.is_title_set() && state.is_alternate());
            screen.finish().unwrap();
        }
        assert!(!state.is_title_set() && !state.is_alternate());
        let text = String::from_utf8(out).unwrap();
        let leave = text.rfind(LEAVE_ALTERNATE).unwrap();
        let title = text.rfind(crate::terminal::title_reset_sequence()).unwrap();
        let kept = text.rfind("kept\r\n").unwrap();
        assert!(leave < title && title < kept, "{text:?}");
        assert!(!text[leave..].contains("draft"), "{text:?}");
    }

    #[test]
    fn suspending_leaves_the_alternate_screen_and_the_next_frame_redraws() {
        let mut out = Vec::new();
        {
            let mut screen = rich(&mut out, 30, 10);
            screen.set_live(live("> ", "", 0));
            screen.frame().unwrap();
            screen.suspend().unwrap();
            screen.frame().unwrap();
        }
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text.matches(ENTER_ALTERNATE).count(), 2);
        assert_eq!(text.matches(LEAVE_ALTERNATE).count(), 1);
        assert_eq!(text.matches('┌').count(), 2);
    }

    #[test]
    fn clearing_starts_an_empty_view_that_can_scroll_back() {
        let mut out = Vec::new();
        let mut screen = rich(&mut out, 30, 10);
        screen.set_live(live("> ", "", 0));
        screen.print(&numbered(3));
        screen.clear().unwrap();
        assert!(screen_text(&mut screen)[0].is_empty());
        screen.print(&[Line::new("after", Tone::Plain)]);
        assert_eq!(screen_text(&mut screen)[0], "after");
        screen.scroll(-3);
        assert_eq!(screen_text(&mut screen)[0], "line 0");
    }

    #[test]
    fn control_characters_never_reach_the_terminal() {
        let mut out = Vec::new();
        {
            let mut screen = rich(&mut out, 40, 10);
            screen.print(&[Line::new("a\u{1b}]0;x\u{7}b", Tone::Plain)]);
            screen.frame().unwrap();
        }
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("a]0;xb"), "{text:?}");
        assert!(!text.contains("\u{1b}]0"), "{text:?}");
    }

    #[test]
    fn marks_count_controls_and_wide_characters_never_overflow() {
        let controlled = input_box(&live("> ", "a\r\rb", 3), 20, 3, false, None);
        assert_eq!(texts(&controlled.rows), ["ada : ab"]);
        assert_eq!(controlled.cursor_col, 7);
        let tabbed = input_box(&live("> ", "a\tb", 2), 20, 3, false, None);
        assert_eq!(texts(&tabbed.rows), ["ada : a    b"]);
        assert_eq!(tabbed.cursor_col, 11);
        assert_eq!(plain_row("> ", "a\tb", 20), "> a    b");
        let (rows, at) = wrap_marked(&[Span::new("日本", Style::default())], 1, Some(0));
        assert!(rows.iter().all(|row| row_width(row) <= 1));
        assert_eq!(at, (0, 0));
        let wide = input_box(&live("> ", "日本語", 3), 12, 3, true, None);
        assert!(wide.rows.iter().all(|row| row_width(row) == 12));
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
            assert_eq!(screen.hit(0), Hit::Other);
            screen.set_live(live("> ", "h", 1));
            screen.frame().unwrap();
            screen.finish().unwrap();
        }
        let text = String::from_utf8(out).unwrap();
        assert!(!text.contains('\u{1b}'), "{text:?}");
        assert!(text.starts_with("bold\r\n> hi"), "{text:?}");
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
