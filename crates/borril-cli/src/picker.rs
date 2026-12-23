//! A list to choose from with the arrow keys or by typing, drawn in place on the normal
//! screen. It leaves nothing behind when it closes.

use crate::graphemes::width;
use crate::sanitize::truncate_width;
use crate::screen::{Line, Painter, Span};
use crate::terminfo::Capabilities;
use crate::theme::{Hue, Style, Theme};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, read};
use std::io::{IsTerminal, Write};

const PAGE: isize = 8;
const HELP: &str = "↑↓ move · Enter select · Esc cancel";

/// One choice of a [`Picker`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Item {
    /// The heading it is listed under, or empty for none. Items of one group must follow each
    /// other.
    pub group: String,
    /// What it is called.
    pub name: String,
    /// Its id, found by typing too, and shown when it differs from the name.
    pub id: String,
    /// What is set up for it already, shown with a check mark.
    pub done: String,
    /// Anything else to know about it.
    pub detail: String,
}

/// What a key did to a [`Picker`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Picked {
    /// The item at this index was chosen.
    Item(usize),
    /// The person cancelled.
    Cancelled,
}

/// The state of a list being chosen from.
#[derive(Clone, Debug)]
pub struct Picker {
    title: String,
    items: Vec<Item>,
    search: bool,
    query: String,
    start: usize,
    cursor: usize,
}

impl Picker {
    /// Lists `items` under `title` with the cursor on `start`. With `search`, typing narrows
    /// the list.
    pub fn new(title: impl Into<String>, items: Vec<Item>, start: usize, search: bool) -> Self {
        let start = start.min(items.len().saturating_sub(1));
        Self {
            title: title.into(),
            items,
            search,
            query: String::new(),
            start,
            cursor: start,
        }
    }

    fn matches(&self) -> Vec<usize> {
        let query = self.query.trim().to_lowercase();
        (0..self.items.len())
            .filter(|&i| {
                let item = &self.items[i];
                item.id.to_lowercase().contains(&query) || item.name.to_lowercase().contains(&query)
            })
            .collect()
    }

    fn search_changed(&mut self) {
        let query = self.query.trim().to_lowercase();
        if query.is_empty() {
            self.cursor = self.start;
            return;
        }
        let rank = |i: &usize| {
            let names = [&self.items[*i].id, &self.items[*i].name].map(|n| n.to_lowercase());
            if names.contains(&query) {
                0
            } else if names.iter().any(|name| name.starts_with(&query)) {
                1
            } else {
                2
            }
        };
        if let Some(best) = self.matches().into_iter().min_by_key(rank) {
            self.cursor = best;
        }
    }

    fn step(&mut self, by: isize, wrap: bool) {
        let matches = self.matches();
        let Some(last) = matches.len().checked_sub(1) else {
            return;
        };
        let at = matches.iter().position(|&i| i == self.cursor).unwrap_or(0);
        let to = at as isize + by;
        self.cursor = matches[if wrap {
            to.rem_euclid(matches.len() as isize) as usize
        } else {
            to.clamp(0, last as isize) as usize
        }];
    }

    /// Types `text` into the search.
    pub fn paste(&mut self, text: &str) {
        if self.search {
            self.query.extend(text.chars().filter(|c| !c.is_control()));
            self.search_changed();
        }
    }

    /// Handles a key and returns the outcome once there is one.
    pub fn key(&mut self, key: KeyEvent) -> Option<Picked> {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => return Some(Picked::Cancelled),
            KeyCode::Char('c' | 'd') if control => return Some(Picked::Cancelled),
            KeyCode::Enter => {
                return self
                    .matches()
                    .contains(&self.cursor)
                    .then_some(Picked::Item(self.cursor));
            }
            KeyCode::Up | KeyCode::BackTab => self.step(-1, true),
            KeyCode::Down | KeyCode::Tab => self.step(1, true),
            KeyCode::Char('p') if control => self.step(-1, true),
            KeyCode::Char('n') if control => self.step(1, true),
            KeyCode::PageUp => self.step(-PAGE, false),
            KeyCode::PageDown => self.step(PAGE, false),
            KeyCode::Home => self.step(isize::MIN / 2, false),
            KeyCode::End => self.step(isize::MAX / 2, false),
            KeyCode::Char('u') if control => {
                self.query.clear();
                self.search_changed();
            }
            KeyCode::Backspace => {
                self.query.pop();
                self.search_changed();
            }
            KeyCode::Char(c)
                if !key.modifiers.intersects(
                    KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
                ) =>
            {
                self.paste(c.encode_utf8(&mut [0; 4]));
            }
            _ => {}
        }
        None
    }

    fn row(&self, index: usize, names: usize, ids: usize) -> Vec<Span> {
        let item = &self.items[index];
        let chosen = index == self.cursor;
        let muted = Style::hue(Hue::Muted);
        let name = if chosen {
            Style::hue(Hue::Accent).bold()
        } else {
            Style::default()
        };
        let pad = |text: &str, to: usize| " ".repeat(to.saturating_sub(width(text)));
        let id = shown_id(item);
        let mut row = vec![
            Span::new(if chosen { "❯ " } else { "  " }, name),
            Span::new(item.name.clone(), name),
            Span::new(pad(&item.name, names), Style::default()),
        ];
        if ids > 0 {
            row.push(Span::new(format!("  {id}{}", pad(id, ids)), muted));
        }
        if !item.done.is_empty() {
            row.push(Span::new(
                format!("  ✓ {}", item.done),
                Style::hue(Hue::Success),
            ));
        }
        if !item.detail.is_empty() {
            row.push(Span::new(format!("  {}", item.detail), muted));
        }
        row
    }

    /// The rows that show the list in at most `cols` columns and, where it fits, `rows` rows.
    pub fn lines(&self, cols: usize, rows: usize) -> Vec<Line> {
        let muted = Style::hue(Hue::Muted);
        let mut top = Vec::new();
        if !self.title.is_empty() {
            top.push(vec![Span::new(self.title.clone(), Style::default().bold())]);
        }
        if self.search {
            top.push(if self.query.is_empty() {
                vec![Span::new("Type to search", muted)]
            } else {
                vec![
                    Span::new("Search: ", muted),
                    Span::new(self.query.clone(), Style::default()),
                ]
            });
        }
        let matches = self.matches();
        let aligned = |item: &&Item| {
            !(shown_id(item).is_empty() && item.done.is_empty() && item.detail.is_empty())
        };
        let widest = |text: fn(&Item) -> &str| {
            let rows = self.items.iter().filter(aligned);
            rows.map(|item| width(text(item))).max().unwrap_or(0)
        };
        let (names, ids) = (widest(|item| &item.name), widest(shown_id));
        let mut body = Vec::new();
        let mut at = 0;
        let mut group = "";
        for &index in &matches {
            let item = &self.items[index];
            if item.group != group {
                group = &item.group;
                body.push(Vec::new());
                if !group.is_empty() {
                    body.push(vec![Span::new(group, muted)]);
                }
            } else if body.is_empty() {
                body.push(Vec::new());
            }
            if index == self.cursor {
                at = body.len();
            }
            body.push(self.row(index, names, ids));
        }
        if matches.is_empty() {
            body = vec![Vec::new(), vec![Span::new("  Nothing matches", muted)]];
        }
        let room = rows.saturating_sub(top.len() + 2).max(1);
        if body.len() > room {
            let first = at.saturating_sub(room / 2).min(body.len() - room);
            body = body.split_off(first);
            body.truncate(room);
        }
        top.into_iter()
            .chain(body)
            .chain([Vec::new(), vec![Span::new(HELP, muted)]])
            .map(|spans| Line::styled(fit(spans, cols)))
            .collect()
    }
}

fn shown_id(item: &Item) -> &str {
    if item.id.eq_ignore_ascii_case(&item.name) {
        ""
    } else {
        &item.id
    }
}

fn fit(spans: Vec<Span>, cols: usize) -> Vec<Span> {
    let mut left = cols;
    let mut out = Vec::new();
    for span in spans {
        let wide = width(&span.text);
        if wide > left {
            out.push(Span::new(truncate_width(&span.text, left), span.style));
            break;
        }
        left -= wide;
        out.push(span);
    }
    out
}

/// Whether this process can draw a picker: stdin and stderr are a terminal that moves its
/// cursor.
pub fn available() -> bool {
    std::io::stdin().is_terminal()
        && std::io::stderr().is_terminal()
        && std::env::var("TERM").is_ok_and(|term| !term.is_empty() && term != "dumb")
}

struct Raw;

impl Raw {
    fn enter() -> std::io::Result<Self> {
        crossterm::terminal::enable_raw_mode()?;
        Ok(Self)
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        let _ = std::io::stderr().write_all(b"\x1b[?25h");
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

fn erase(rows: usize) -> String {
    match rows {
        0 | 1 => "\r\u{1b}[J".into(),
        n => format!("\u{1b}[{}A\r\u{1b}[J", n - 1),
    }
}

/// Shows `picker` on stderr and returns the index chosen, or `None` when it was cancelled.
///
/// # Errors
///
/// Returns an error when the terminal can't be read or written.
pub fn pick(mut picker: Picker, theme: Theme) -> std::io::Result<Option<usize>> {
    let theme = if std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()) {
        Theme::named("mono").unwrap_or(theme)
    } else {
        theme
    };
    let painter = Painter {
        theme,
        caps: Capabilities::current(),
    };
    let mut err = std::io::stderr();
    let _raw = Raw::enter()?;
    err.write_all(b"\x1b[?25l")?;
    err.write_all(&painter.caps.charset.setup())?;
    let mut drawn = 0;
    loop {
        let (cols, rows) = crossterm::terminal::size()
            .ok()
            .filter(|(cols, rows)| *cols > 1 && *rows > 1)
            .unwrap_or((80, 24));
        let lines = picker.lines(usize::from(cols) - 1, usize::from(rows) - 1);
        let mut frame = erase(drawn).into_bytes();
        for (i, line) in lines.iter().enumerate() {
            if i > 0 {
                frame.extend_from_slice(b"\r\n");
            }
            painter.line(&mut frame, line)?;
        }
        drawn = lines.len();
        err.write_all(&frame)?;
        err.flush()?;
        let outcome = match read()? {
            Event::Key(key) if key.kind != KeyEventKind::Release => picker.key(key),
            Event::Paste(text) => {
                picker.paste(&text);
                None
            }
            _ => None,
        };
        if let Some(outcome) = outcome {
            err.write_all(erase(drawn).as_bytes())?;
            err.flush()?;
            return Ok(match outcome {
                Picked::Item(index) => Some(index),
                Picked::Cancelled => None,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(group: &str, name: &str, id: &str, done: &str) -> Item {
        Item {
            group: group.into(),
            name: name.into(),
            id: id.into(),
            done: done.into(),
            detail: String::new(),
        }
    }

    fn providers(start: usize) -> Picker {
        let items = vec![
            item("Ready", "Codex Proxy", "codex", "key stored"),
            item("Needs a key", "Anthropic", "anthropic", ""),
            item("Needs a key", "OpenRouter", "openrouter", ""),
            item("Needs a key", "OpenAI", "openai", ""),
        ];
        Picker::new("Choose", items, start, true)
    }

    fn press(picker: &mut Picker, code: KeyCode) -> Option<Picked> {
        picker.key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn shown(picker: &Picker, cols: usize, rows: usize) -> Vec<String> {
        let lines = picker.lines(cols, rows);
        let text = |line: &Line| {
            line.pieces()
                .into_iter()
                .map(|(text, _)| text)
                .collect::<String>()
        };
        lines.iter().map(|l| text(l).trim_end().into()).collect()
    }

    #[test]
    fn choices_are_grouped_and_aligned_with_the_cursor_on_the_suggested_one() {
        assert_eq!(
            shown(&providers(1), 60, 30),
            [
                "Choose",
                "Type to search",
                "",
                "Ready",
                "  Codex Proxy  codex  ✓ key stored",
                "",
                "Needs a key",
                "❯ Anthropic",
                "  OpenRouter",
                "  OpenAI",
                "",
                HELP,
            ]
        );
    }

    #[test]
    fn a_long_choice_without_a_group_or_details_leaves_the_columns_alone() {
        let long = "Something longer than any provider's name";
        let items = vec![
            item("Needs a key", "Anthropic", "claude", ""),
            item("Needs a key", "Groq", "gq", ""),
            item("", long, long, ""),
        ];
        let rows = shown(&Picker::new("Choose", items, 0, false), 60, 30);
        assert_eq!(
            rows[..7],
            [
                "Choose",
                "",
                "Needs a key",
                "❯ Anthropic  claude",
                "  Groq       gq",
                "",
                "  Something longer than any provider's name",
            ]
        );
    }

    #[test]
    fn arrows_wrap_around_and_enter_chooses() {
        let mut picker = providers(0);
        press(&mut picker, KeyCode::Up);
        assert_eq!(press(&mut picker, KeyCode::Enter), Some(Picked::Item(3)));
        press(&mut picker, KeyCode::Down);
        assert_eq!(press(&mut picker, KeyCode::Enter), Some(Picked::Item(0)));
        press(&mut picker, KeyCode::End);
        assert_eq!(press(&mut picker, KeyCode::Enter), Some(Picked::Item(3)));
        assert_eq!(press(&mut picker, KeyCode::Esc), Some(Picked::Cancelled));
    }

    #[test]
    fn typing_narrows_the_list_and_prefers_the_closest_name() {
        let mut picker = providers(0);
        picker.paste("open");
        assert_eq!(press(&mut picker, KeyCode::Enter), Some(Picked::Item(2)));
        picker.paste("ai");
        assert_eq!(press(&mut picker, KeyCode::Enter), Some(Picked::Item(3)));
        picker.paste("zzz");
        assert_eq!(press(&mut picker, KeyCode::Enter), None);
        assert!(shown(&picker, 60, 30).contains(&"  Nothing matches".into()));
        picker.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(press(&mut picker, KeyCode::Enter), Some(Picked::Item(0)));
    }

    #[test]
    fn a_small_terminal_scrolls_to_the_cursor_and_never_wraps() {
        for start in 0..4 {
            let picker = providers(start);
            let rows = shown(&picker, 12, 7);
            assert!(rows.len() <= 7, "{rows:?}");
            assert!(rows.iter().any(|row| row.starts_with('❯')), "{rows:?}");
            assert!(rows.iter().all(|row| width(row) <= 12), "{rows:?}");
        }
    }
}
