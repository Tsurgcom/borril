//! The input line: editing, history, undo and the completion menu.

use crate::graphemes::{clusters, columns, width};
use crate::mention;
use crate::sanitize::clean_line;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::collections::HashMap;
use std::ops::Range;

/// Typing this at the start of a line queues it as the next message instead of steering
/// the running turn.
pub const QUEUE_PREFIX: &str = ">>";

const MENU_ROWS: usize = 8;
const HISTORY_LIMIT: usize = 500;
const UNDO_LIMIT: usize = 100;
const UNDO_CHARS: usize = 2_000_000;

/// A slash command or a file as a menu shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuItem {
    /// Name without the `/`, or the file's path.
    pub name: String,
    /// Placeholder for the arguments, if any.
    pub hint: Option<String>,
    /// One line for the menu.
    pub description: String,
}

/// What a menu completes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuKind {
    /// Slash commands, after a `/` token.
    Command,
    /// Project files, after an `@`.
    File,
    /// Notebook documents, after a `%`.
    Note,
    /// Command argument values, after a `/command `.
    Argument,
}

/// The completion menu below the input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Menu {
    /// What it completes.
    pub kind: MenuKind,
    /// The rows shown.
    pub items: Vec<MenuItem>,
    /// The selected row among `items`.
    pub selected: usize,
    /// How many rows match in total, before scrolling.
    pub total: usize,
    /// How many matching rows come before the first shown row.
    pub offset: usize,
    /// Display width of the widest cleaned name in the complete list.
    pub name_width: usize,
    /// Display width of the widest cleaned hint in the complete list.
    pub hint_width: usize,
}

/// A slash command followed by a space, and where each of its arguments is.
struct CommandLine {
    command: String,
    from: usize,
    arguments: Vec<Range<usize>>,
}

/// The argument at the cursor: which one it is, where, and what is typed of it.
struct ArgumentContext {
    key: String,
    at: Range<usize>,
    token: String,
}

/// What a key press asks the interface to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Nothing beyond redrawing.
    None,
    /// The user pressed Enter on a line: send it, or steer the running turn with it.
    Submit(String),
    /// The user asked for the line to wait until the running turn ends.
    Queue(String),
    /// Ctrl-C: cancel the running turn, or clear the line.
    Interrupt,
    /// Esc with no menu open: interrupt the running turn.
    Escape,
    /// Ctrl-D on an empty line.
    Exit,
    /// Ctrl-L.
    ClearScreen,
    /// Ctrl-G: edit the input in an external editor.
    ExternalEditor,
    /// Ctrl-O: show the latest tool block in full.
    Expand,
}

/// A multi-line editor with history, a `/` command menu, and `@` file and `%` notebook
/// completion, independent of the terminal.
#[derive(Debug, Default)]
pub struct Editor {
    buffer: Vec<char>,
    cursor: usize,
    history: Vec<String>,
    history_pos: Option<usize>,
    draft: Vec<char>,
    commands: Vec<MenuItem>,
    arguments: HashMap<String, Vec<MenuItem>>,
    files: Option<Vec<String>>,
    files_stale: bool,
    notes: Option<Vec<String>>,
    notes_stale: bool,
    menu_selected: usize,
    menu_offset: usize,
    menu_rows: Option<usize>,
    menu_dismissed: bool,
    busy: bool,
    undo: Vec<(Vec<char>, usize)>,
    redo: Vec<(Vec<char>, usize)>,
    inserting: bool,
    completion: bool,
    modal: bool,
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn widest<'a>(texts: impl Iterator<Item = &'a str>) -> usize {
    texts
        .map(|text| width(&clean_line(text)))
        .max()
        .unwrap_or(0)
}

fn clean_input(text: &str) -> String {
    let mut normalized = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            normalized.push('\n');
        } else {
            normalized.push(c);
        }
    }
    normalized
        .split('\t')
        .map(crate::sanitize::clean)
        .collect::<Vec<_>>()
        .join("\t")
}

impl Editor {
    /// Starts with an empty line and no history.
    pub fn new() -> Self {
        Self {
            completion: true,
            ..Self::default()
        }
    }

    /// Turns the completion menu on or off, such as off for plain append-only output.
    pub fn set_completion(&mut self, on: bool) {
        self.completion = on;
        if !on {
            self.menu_dismissed = true;
        }
    }

    /// Marks the line as an answer to a dialog rather than a chat message: Enter submits it
    /// as typed, without `>>` queueing, a trailing `\` continuation or the completion menu,
    /// and it is not added to the history.
    pub fn set_modal(&mut self, on: bool) {
        self.modal = on;
        self.reset_menu();
    }

    /// Replaces the commands the `/` menu offers.
    pub fn set_commands(&mut self, mut commands: Vec<MenuItem>) {
        commands.sort_by(|a, b| {
            a.name
                .to_lowercase()
                .cmp(&b.name.to_lowercase())
                .then_with(|| a.name.cmp(&b.name))
        });
        self.commands = commands;
        self.reset_menu();
    }

    /// Returns the commands the menu offers.
    pub fn commands(&self) -> &[MenuItem] {
        &self.commands
    }

    /// Replaces the argument option lists, keyed by `"{command}:{index}"`, preserving each
    /// list's order.
    pub fn set_argument_items(&mut self, items: HashMap<String, Vec<MenuItem>>) {
        self.arguments = items
            .into_iter()
            .filter(|(_, list)| !list.is_empty())
            .collect();
        self.reset_menu();
    }

    /// Caps the number of rows the menu shows, such as for a short terminal.
    pub fn set_menu_rows(&mut self, rows: usize) {
        self.menu_rows = Some(rows.min(MENU_ROWS));
    }

    fn visible_menu_rows(&self) -> usize {
        self.menu_rows.unwrap_or(MENU_ROWS).min(MENU_ROWS)
    }

    /// Shows the argument menu for `command` with its current choice highlighted.
    ///
    /// Returns false without changing the text when the menu is unavailable or has no
    /// choices for the command.
    pub fn open_selector(&mut self, command: &str, current: Option<&str>) -> bool {
        let key = format!("{command}:0");
        if !self.completion
            || self.visible_menu_rows() == 0
            || self
                .arguments
                .get(&key)
                .is_none_or(|items| items.is_empty())
        {
            return false;
        }
        self.set_text(&format!("/{command} "));
        if let Some(name) = current {
            self.select_menu_named(name);
        }
        self.menu().is_some()
    }

    /// Gives the `@` menu the project's files.
    pub fn set_files(&mut self, files: Vec<String>) {
        self.files = Some(files);
        self.files_stale = false;
        self.reset_menu();
    }

    /// Marks the listed files and notebook documents as possibly out of date, such as after a
    /// turn whose tools may have changed them, so the next `@` or `%` lists them again; the
    /// old list shows meanwhile.
    pub fn files_changed(&mut self) {
        self.files_stale = true;
        self.notes_stale = true;
    }

    /// Gives the `%` menu the notebook's documents.
    pub fn set_notes(&mut self, notes: Vec<String>) {
        self.notes = Some(notes);
        self.notes_stale = false;
        self.reset_menu();
    }

    /// Whether a `%` is being typed and the notebook's documents are not listed yet, or may
    /// have changed since they were.
    pub fn wants_notes(&self) -> bool {
        (self.notes.is_none() || self.notes_stale)
            && mention::note_token_at(&self.buffer, self.cursor).is_some()
    }

    /// Moves the cursor to `at`, in characters, as a click in the text does.
    pub fn click(&mut self, at: usize) {
        self.move_to(at.min(self.buffer.len()));
    }

    /// Whether an `@` is being typed and the project's files are not listed yet, or may have
    /// changed since they were.
    pub fn wants_files(&self) -> bool {
        (self.files.is_none() || self.files_stale)
            && mention::token_at(&self.buffer, self.cursor).is_some()
    }

    /// Tells the editor whether a turn is running, which makes Alt+Enter and Tab queue the
    /// line instead of adding a newline or doing nothing.
    pub fn set_busy(&mut self, busy: bool) {
        self.busy = busy;
    }

    #[cfg(test)]
    pub(crate) fn is_busy(&self) -> bool {
        self.busy
    }

    /// Returns the hint for a known command with only whitespace after its name.
    pub fn placeholder(&self) -> Option<String> {
        let line = self.command_line()?;
        let begun = !line.arguments.is_empty() || self.cursor != self.buffer.len();
        if begun || self.buffer.contains(&'\n') {
            return None;
        }
        self.commands
            .iter()
            .find(|item| item.name == line.command)
            .and_then(|item| item.hint.as_deref())
            .map(|hint| clean_line(hint).trim().to_string())
            .filter(|hint| !hint.is_empty())
    }

    /// Returns the text being edited.
    pub fn text(&self) -> String {
        self.buffer.iter().collect()
    }

    /// The text being edited when it is a slash command.
    pub(crate) fn command_text(&self) -> Option<String> {
        let first = self.buffer.iter().find(|c| !c.is_whitespace())?;
        (*first == '/').then(|| self.text())
    }

    /// Whether nothing is typed.
    pub fn is_empty(&self) -> bool {
        self.buffer.is_empty()
    }

    /// Returns the cursor position, in characters.
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// Replaces the text and puts the cursor at its end.
    pub fn set_text(&mut self, text: &str) {
        let clean = clean_input(text);
        self.buffer = clean.chars().collect();
        self.cursor = self.buffer.len();
        self.edited();
        self.forget_edits();
    }

    /// Adds lines loaded from an earlier session, oldest first.
    pub fn load_history(&mut self, lines: impl IntoIterator<Item = String>) {
        for line in lines {
            self.remember(&line);
        }
    }

    /// Returns the lines the arrow keys recall, oldest first.
    pub fn history(&self) -> &[String] {
        &self.history
    }

    /// Clears the lines the arrow keys recall.
    pub fn clear_history(&mut self) {
        self.history.clear();
        self.history_pos = None;
    }

    /// Returns the argument at `index` of `command` on the current command line.
    pub(crate) fn command_argument(&self, command: &str, index: usize) -> Option<String> {
        let line = self.command_line()?;
        (line.command == command).then_some(())?;
        line.arguments.get(index).map(|at| self.slice(at.clone()))
    }

    /// The command the cursor's line gives arguments to, when nothing comes before that line.
    fn command_line(&self) -> Option<CommandLine> {
        let mut at = self.buffer.iter().position(|c| !c.is_whitespace())?;
        let end = self.line_end();
        if !(self.line_start()..end).contains(&at) || self.buffer[at] != '/' {
            return None;
        }
        let mut words = Vec::new();
        while at < end {
            let word = self.buffer[at..end]
                .iter()
                .position(|c| c.is_whitespace())
                .map_or(end, |len| at + len);
            words.push(at..word);
            at = self.buffer[word..end]
                .iter()
                .position(|c| !c.is_whitespace())
                .map_or(end, |len| word + len);
        }
        let command = words.remove(0);
        (command.len() > 1 && command.end < end).then(|| CommandLine {
            command: self.slice(command.start + 1..command.end),
            from: command.end,
            arguments: words,
        })
    }

    /// Adds a line to the history that the arrow keys recall.
    pub fn remember(&mut self, line: &str) {
        if line.trim().is_empty()
            || line.chars().count() > crate::input_history::MAX_LINE_CHARS
            || self.history.last().map(String::as_str) == Some(line)
            || crate::input_history::is_private(line)
        {
            return;
        }
        self.history.push(line.to_string());
        if self.history.len() > HISTORY_LIMIT {
            let drop = self.history.len() - HISTORY_LIMIT;
            self.history.drain(..drop);
        }
    }

    fn names_command(&self, word: &str) -> bool {
        word.strip_prefix('/')
            .is_some_and(|name| self.commands.iter().any(|item| item.name == name))
    }

    fn command_token(&self) -> Option<(usize, usize, String)> {
        let start = self.buffer[..self.cursor]
            .iter()
            .rposition(|c| c.is_whitespace())
            .map_or(0, |i| i + 1);
        let opens = self
            .slice(0..start)
            .split_whitespace()
            .all(|word| self.names_command(word));
        if !opens || self.buffer.get(start) != Some(&'/') {
            return None;
        }
        let end = self.buffer[start..]
            .iter()
            .position(|c| c.is_whitespace())
            .map_or(self.buffer.len(), |i| start + i);
        Some((start, end, self.slice(start + 1..end)))
    }

    fn command_items(&self, token: &str) -> Vec<MenuItem> {
        if token.is_empty() {
            return self.commands.clone();
        }
        let query = token.to_lowercase();
        let mut scored: Vec<(i64, usize, MenuItem)> = self
            .commands
            .iter()
            .enumerate()
            .filter_map(|(index, item)| {
                let name = item.name.to_lowercase();
                let score = if name == query {
                    10_000
                } else if name.starts_with(&query) {
                    5_000
                } else if name
                    .split([':', '_', '-'])
                    .skip(1)
                    .any(|part| part.starts_with(&query))
                {
                    4_500
                } else if name.contains(&query) {
                    1_000
                } else {
                    return None;
                };
                Some((score, index, item.clone()))
            })
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        scored.into_iter().map(|(_, _, item)| item).collect()
    }

    fn argument_context(&self) -> Option<ArgumentContext> {
        let line = self.command_line()?;
        let at_cursor = |word: &Range<usize>| (word.start..=word.end).contains(&self.cursor);
        let (index, at) = match line.arguments.iter().position(at_cursor) {
            Some(index) => (index, line.arguments[index].clone()),
            None => {
                let past_all = line
                    .arguments
                    .last()
                    .is_none_or(|word| word.end < self.cursor);
                (self.cursor > line.from && past_all).then_some(())?;
                (line.arguments.len(), self.cursor..self.cursor)
            }
        };
        Some(ArgumentContext {
            key: format!("{}:{index}", line.command),
            token: self.slice(at.clone()),
            at,
        })
    }

    fn argument_items(&self) -> Option<Vec<MenuItem>> {
        let context = self.argument_context()?;
        let options = self.arguments.get(&context.key)?;
        let query = context.token.to_lowercase();
        let items: Vec<MenuItem> = options
            .iter()
            .filter(|item| query.is_empty() || item.name.to_lowercase().contains(&query))
            .cloned()
            .collect();
        (!items.is_empty()).then_some(items)
    }

    fn all_items(&self) -> Option<(MenuKind, Vec<MenuItem>)> {
        if !self.completion || self.menu_dismissed || self.modal {
            return None;
        }
        if let Some((_, _, token)) = self.command_token() {
            let items = self.command_items(&token);
            return (!items.is_empty()).then_some((MenuKind::Command, items));
        }
        if let Some(items) = self.argument_items() {
            return Some((MenuKind::Argument, items));
        }
        let (kind, query, paths) =
            if let Some((_, query)) = mention::token_at(&self.buffer, self.cursor) {
                (MenuKind::File, query, self.files.as_ref()?)
            } else {
                let (_, query) = mention::note_token_at(&self.buffer, self.cursor)?;
                (MenuKind::Note, query, self.notes.as_ref()?)
            };
        let items: Vec<MenuItem> = mention::rank(&query, paths, MENU_ROWS * 4)
            .into_iter()
            .map(|path| MenuItem {
                name: path.to_string(),
                hint: None,
                description: String::new(),
            })
            .collect();
        (!items.is_empty()).then_some((kind, items))
    }

    fn widths(items: &[MenuItem]) -> (usize, usize) {
        let names = items.iter().map(|item| item.name.as_str());
        let hints = items.iter().filter_map(|item| item.hint.as_deref());
        (widest(names), widest(hints))
    }

    fn menu_widths(&self, kind: MenuKind) -> (usize, usize) {
        match kind {
            MenuKind::Command => Self::widths(&self.commands),
            MenuKind::Argument => self
                .argument_context()
                .and_then(|context| self.arguments.get(&context.key))
                .map_or((0, 0), |items| Self::widths(items)),
            MenuKind::File | MenuKind::Note => (0, 0),
        }
    }

    /// Returns the open menu: matching commands, command arguments or `@` files.
    pub fn menu(&self) -> Option<Menu> {
        let rows = self.visible_menu_rows();
        if rows == 0 {
            return None;
        }
        let (kind, items) = self.all_items()?;
        let total = items.len();
        let selected = self.menu_selected.min(total - 1);
        let max_offset = total.saturating_sub(rows);
        let offset = self.menu_offset.min(max_offset);
        let offset = if selected < offset {
            selected
        } else if selected >= offset + rows {
            selected.saturating_sub(rows - 1).min(max_offset)
        } else {
            offset
        };
        let (name_width, hint_width) = self.menu_widths(kind);
        Some(Menu {
            kind,
            items: items.into_iter().skip(offset).take(rows).collect(),
            selected: selected - offset,
            total,
            offset,
            name_width,
            hint_width,
        })
    }

    /// Highlights a visible row of the completion menu without editing the text.
    pub fn select_menu_row(&mut self, row: usize) -> bool {
        let Some(menu) = self.menu() else {
            return false;
        };
        if row >= menu.items.len() {
            return false;
        }
        self.menu_offset = menu.offset;
        self.menu_selected = menu.offset + row;
        true
    }

    /// Accepts a visible row of the completion menu into the input without submitting.
    pub fn accept_menu_row(&mut self, row: usize) -> bool {
        let Some(menu) = self.menu() else {
            return false;
        };
        let Some(item) = menu.items.get(row) else {
            return false;
        };
        let kind = menu.kind;
        let name = item.name.clone();
        self.menu_offset = menu.offset;
        self.menu_selected = menu.offset + row;
        self.accept_menu(kind, &name);
        true
    }

    /// Moves the completion menu selection one row, wrapping at the ends.
    pub fn scroll_menu(&mut self, down: bool) -> bool {
        let Some(menu) = self.menu() else {
            return false;
        };
        let Some((_, items)) = self.all_items() else {
            return false;
        };
        let count = items.len();
        if count == 0 {
            return false;
        }
        let current = menu.offset + menu.selected;
        let next = if down {
            if current + 1 >= count { 0 } else { current + 1 }
        } else {
            current.checked_sub(1).unwrap_or(count - 1)
        };
        let rows = self.visible_menu_rows();
        let max_offset = count.saturating_sub(rows);
        let offset = if next < menu.offset {
            next
        } else if next >= menu.offset + rows {
            next + 1 - rows
        } else {
            menu.offset
        };
        self.menu_selected = next;
        self.menu_offset = offset.min(max_offset);
        true
    }

    /// Selects the completion item with this exact name in the full item list.
    pub fn select_menu_named(&mut self, name: &str) -> bool {
        if self.visible_menu_rows() == 0 {
            return false;
        }
        let Some((_, items)) = self.all_items() else {
            return false;
        };
        let Some(index) = items.iter().position(|item| item.name == name) else {
            return false;
        };
        let rows = self.visible_menu_rows();
        self.menu_selected = index;
        self.menu_offset = index
            .saturating_sub(rows.saturating_sub(1))
            .min(items.len().saturating_sub(rows));
        true
    }

    fn menu_choice(&self) -> Option<(MenuKind, String, bool)> {
        let menu = self.menu()?;
        let item = menu.items.get(menu.selected)?;
        let exact = match menu.kind {
            MenuKind::Command => self
                .command_token()
                .is_some_and(|(_, _, token)| token == item.name),
            MenuKind::Argument => self.argument_context().is_some_and(|context| {
                context.token == item.name
                    || item
                        .name
                        .split_once('/')
                        .is_some_and(|(_, bare)| !context.token.is_empty() && bare == context.token)
            }),
            MenuKind::File => mention::token_at(&self.buffer, self.cursor)
                .is_some_and(|(_, query)| query == item.name),
            MenuKind::Note => mention::note_token_at(&self.buffer, self.cursor)
                .is_some_and(|(_, query)| query == item.name),
        };
        Some((menu.kind, item.name.clone(), exact))
    }

    fn accept_menu(&mut self, kind: MenuKind, raw_name: &str) {
        let name = clean_line(raw_name);
        if name.trim().is_empty() {
            return;
        }
        let name = name.as_str();
        match kind {
            MenuKind::Command => {
                let Some((start, end, _)) = self.command_token() else {
                    return;
                };
                let followed = self.buffer.get(end).is_some_and(|c| c.is_whitespace());
                let text = if followed {
                    format!("/{name}")
                } else {
                    format!("/{name} ")
                };
                self.replace(start..end, &text);
            }
            MenuKind::Argument => {
                let Some(context) = self.argument_context() else {
                    return;
                };
                let ends_line = context.at.end == self.line_end();
                let followed = self
                    .buffer
                    .get(context.at.end)
                    .is_some_and(|c| c.is_whitespace());
                let text = if ends_line || !followed {
                    format!("{name} ")
                } else {
                    name.to_string()
                };
                self.replace(context.at, &text);
            }
            MenuKind::File | MenuKind::Note => {
                let (token, mention) = if kind == MenuKind::File {
                    let token = mention::token_at(&self.buffer, self.cursor);
                    (token, mention::mention_of(name))
                } else {
                    let token = mention::note_token_at(&self.buffer, self.cursor);
                    (token, format!("%/{name}"))
                };
                let Some((start, _)) = token else {
                    return;
                };
                self.replace(start..self.cursor, &format!("{mention} "));
                if self.buffer.get(self.cursor) == Some(&' ') {
                    self.buffer.remove(self.cursor);
                }
            }
        }
        self.menu_dismissed = true;
        self.reset_menu();
        if matches!(kind, MenuKind::Command | MenuKind::Argument)
            && self.cursor == self.buffer.len()
            && self.buffer.last() == Some(&' ')
        {
            self.menu_dismissed = false;
            if !self
                .menu()
                .is_some_and(|menu| menu.kind == MenuKind::Argument)
            {
                self.menu_dismissed = true;
            }
        }
    }

    fn edited(&mut self) {
        self.menu_dismissed = false;
        self.reset_menu();
        self.history_pos = None;
    }

    fn record_undo(&mut self, coalesce: bool) {
        if coalesce && self.inserting {
            self.redo.clear();
            return;
        }
        self.undo.push((self.buffer.clone(), self.cursor));
        let mut kept = 0;
        let steps = self.undo.iter().rev().take(UNDO_LIMIT);
        let fitting = steps
            .take_while(|(text, _)| {
                kept += text.len();
                kept <= UNDO_CHARS
            })
            .count();
        self.undo.drain(..self.undo.len() - fitting.max(1));
        self.redo.clear();
        self.inserting = coalesce;
    }

    fn restore(&mut self, snapshot: (Vec<char>, usize)) {
        self.buffer = snapshot.0;
        self.cursor = snapshot.1;
        self.inserting = false;
        self.edited();
    }

    fn undo(&mut self) {
        if let Some(previous) = self.undo.pop() {
            self.redo
                .push((std::mem::take(&mut self.buffer), self.cursor));
            self.restore(previous);
        }
    }

    fn redo(&mut self) {
        if let Some(next) = self.redo.pop() {
            self.undo
                .push((std::mem::take(&mut self.buffer), self.cursor));
            self.restore(next);
        }
    }

    fn forget_edits(&mut self) {
        self.undo.clear();
        self.redo.clear();
        self.inserting = false;
    }

    fn insert(&mut self, text: &str) {
        let cleaned = clean_input(text);
        let clean: Vec<char> = cleaned.chars().collect();
        if clean.is_empty() {
            return;
        }
        self.record_undo(clean.len() == 1);
        let end = self.cursor + clean.len();
        self.buffer.splice(self.cursor..self.cursor, clean);
        self.cursor = end;
        self.edited();
    }

    fn replace(&mut self, range: Range<usize>, text: &str) {
        self.record_undo(false);
        self.cursor = range.start + text.chars().count();
        self.buffer.splice(range, text.chars());
    }

    fn take_line(&mut self) -> String {
        let line: String = self.buffer.drain(..).collect();
        self.cursor = 0;
        self.edited();
        self.forget_edits();
        if !self.modal {
            self.remember(&line);
        }
        line
    }

    fn recall(&mut self, older: bool) {
        if self.history.is_empty() {
            return;
        }
        let next = match (self.history_pos, older) {
            (None, true) => {
                self.draft = self.buffer.clone();
                Some(self.history.len() - 1)
            }
            (None, false) => return,
            (Some(0), true) => Some(0),
            (Some(i), true) => Some(i - 1),
            (Some(i), false) if i + 1 < self.history.len() => Some(i + 1),
            (Some(_), false) => None,
        };
        self.history_pos = next;
        self.buffer = match next {
            Some(i) => self.history[i].chars().collect(),
            None => std::mem::take(&mut self.draft),
        };
        self.cursor = self.buffer.len();
        self.menu_dismissed = true;
        self.reset_menu();
        self.forget_edits();
    }

    fn line_start(&self) -> usize {
        self.buffer[..self.cursor]
            .iter()
            .rposition(|c| *c == '\n')
            .map_or(0, |i| i + 1)
    }

    fn line_end(&self) -> usize {
        self.buffer[self.cursor..]
            .iter()
            .position(|c| *c == '\n')
            .map_or(self.buffer.len(), |i| self.cursor + i)
    }

    fn slice(&self, range: Range<usize>) -> String {
        self.buffer[range].iter().collect()
    }

    /// Where the character before the cursor begins.
    fn previous(&self) -> usize {
        let before = self.slice(self.line_start()..self.cursor);
        match clusters(&before).last() {
            Some(cluster) => self.cursor - cluster.chars().count(),
            None => self.cursor.saturating_sub(1),
        }
    }

    /// Where the character at the cursor ends.
    fn next(&self) -> usize {
        let after = self.slice(self.cursor..self.line_end());
        match clusters(&after).next() {
            Some(cluster) => self.cursor + cluster.chars().count(),
            None => (self.cursor + 1).min(self.buffer.len()),
        }
    }

    /// The place in the line above or below nearest the cursor's column, if there is a line.
    fn in_next_line(&self, up: bool) -> Option<usize> {
        let (start, end) = (self.line_start(), self.line_end());
        let line = if up {
            let end = start.checked_sub(1)?;
            let newline = self.buffer[..end].iter().rposition(|c| *c == '\n');
            newline.map_or(0, |i| i + 1)..end
        } else {
            let start = end + 1;
            let newline = self.buffer.get(start..)?.iter().position(|c| *c == '\n');
            start..newline.map_or(self.buffer.len(), |i| start + i)
        };
        let mut left = width(&self.slice(start..self.cursor));
        let mut at = line.start;
        for cluster in clusters(&self.slice(line)) {
            let Some(rest) = left.checked_sub(columns(cluster)).filter(|_| left > 0) else {
                break;
            };
            left = rest;
            at += cluster.chars().count();
        }
        Some(at)
    }

    fn move_to(&mut self, at: usize) {
        self.cursor = at;
        self.inserting = false;
        self.reset_menu();
    }

    fn reset_menu(&mut self) {
        self.menu_selected = 0;
        self.menu_offset = 0;
    }

    fn word_left(&self) -> usize {
        let mut at = self.cursor;
        while at > 0 && !is_word(self.buffer[at - 1]) {
            at -= 1;
        }
        while at > 0 && is_word(self.buffer[at - 1]) {
            at -= 1;
        }
        at
    }

    fn word_right(&self) -> usize {
        let mut at = self.cursor;
        while at < self.buffer.len() && !is_word(self.buffer[at]) {
            at += 1;
        }
        while at < self.buffer.len() && is_word(self.buffer[at]) {
            at += 1;
        }
        at
    }

    fn delete(&mut self, from: usize, to: usize) {
        if from < to {
            self.record_undo(false);
            self.buffer.drain(from..to);
            self.cursor = from;
            self.edited();
        }
    }

    /// Inserts pasted text at the cursor as one block, newlines included.
    pub fn paste(&mut self, text: &str) {
        self.insert(text);
    }

    fn submit(&mut self) -> Action {
        if self.modal {
            let line = self.take_line();
            return if line.trim().is_empty() {
                Action::None
            } else {
                Action::Submit(line)
            };
        }
        if self.cursor == self.buffer.len() && self.buffer.last() == Some(&'\\') {
            self.buffer.pop();
            self.cursor -= 1;
            self.insert("\n");
            return Action::None;
        }
        let line = self.take_line();
        if line.trim().is_empty() {
            return Action::None;
        }
        if let Some(rest) = line.trim_start().strip_prefix(QUEUE_PREFIX) {
            let rest = rest.trim_start();
            return if rest.is_empty() {
                Action::None
            } else {
                Action::Queue(rest.to_string())
            };
        }
        Action::Submit(line)
    }

    fn queue(&mut self) -> Action {
        let line = self.take_line();
        if line.trim().is_empty() {
            Action::None
        } else {
            Action::Queue(line)
        }
    }

    /// Applies a key press and returns what the interface should do.
    pub fn handle(&mut self, key: KeyEvent) -> Action {
        if key.kind == KeyEventKind::Release {
            return Action::None;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let super_key = key
            .modifiers
            .intersects(KeyModifiers::SUPER | KeyModifiers::HYPER | KeyModifiers::META);
        let altgr = ctrl && alt && !super_key && !matches!(key.code, KeyCode::Char('u' | 'U'));
        match key.code {
            KeyCode::Char('c') if ctrl && !altgr => return Action::Interrupt,
            KeyCode::Char('d') if ctrl && !altgr => {
                if self.buffer.is_empty() {
                    return Action::Exit;
                }
                self.delete(self.cursor, self.next());
            }
            KeyCode::Char('l') if ctrl && !altgr => return Action::ClearScreen,
            KeyCode::Char('g') if ctrl && !altgr => return Action::ExternalEditor,
            KeyCode::Char('o') if ctrl && !altgr => return Action::Expand,
            KeyCode::Char('z' | 'Z') if ctrl && !altgr && shift => self.redo(),
            KeyCode::Char('z' | 'Z') if ctrl && !altgr => self.undo(),
            KeyCode::Char('y') if ctrl && !altgr => self.redo(),
            KeyCode::Char('p') if ctrl && !altgr => {
                self.inserting = false;
                self.recall(true);
            }
            KeyCode::Char('n') if ctrl && !altgr => {
                self.inserting = false;
                self.recall(false);
            }
            KeyCode::Char('a') if ctrl && !altgr => self.move_to(self.line_start()),
            KeyCode::Char('e') if ctrl && !altgr => self.move_to(self.line_end()),
            KeyCode::Char('b') if ctrl && !altgr => self.move_to(self.previous()),
            KeyCode::Char('f') if ctrl && !altgr => self.move_to(self.next()),
            KeyCode::Char('b') if alt && !ctrl => self.move_to(self.word_left()),
            KeyCode::Char('f') if alt && !ctrl => self.move_to(self.word_right()),
            KeyCode::Char('d') if alt && !ctrl => self.delete(self.cursor, self.word_right()),
            KeyCode::Char('u') if ctrl && !altgr => self.delete(self.line_start(), self.cursor),
            KeyCode::Char('k') if ctrl && !altgr => {
                let end = self.line_end();
                let end = if end == self.cursor && end < self.buffer.len() {
                    end + 1
                } else {
                    end
                };
                self.delete(self.cursor, end);
            }
            KeyCode::Char('w') if ctrl && !altgr => {
                let mut start = self.cursor;
                while start > 0 && self.buffer[start - 1].is_whitespace() {
                    start -= 1;
                }
                while start > 0 && !self.buffer[start - 1].is_whitespace() {
                    start -= 1;
                }
                self.delete(start, self.cursor);
            }
            KeyCode::Char('j') if ctrl && !altgr => self.insert("\n"),
            KeyCode::Char(c) if (!ctrl && !alt && !super_key) || altgr => {
                self.insert(&c.to_string());
            }
            KeyCode::Backspace if alt || ctrl => self.delete(self.word_left(), self.cursor),
            KeyCode::Backspace => self.delete(self.previous(), self.cursor),
            KeyCode::Delete => self.delete(self.cursor, self.next()),
            KeyCode::Left if ctrl || alt => self.move_to(self.word_left()),
            KeyCode::Right if ctrl || alt => self.move_to(self.word_right()),
            KeyCode::Left => self.move_to(self.previous()),
            KeyCode::Right => self.move_to(self.next()),
            KeyCode::Home => self.move_to(self.line_start()),
            KeyCode::End => self.move_to(self.line_end()),
            KeyCode::Up | KeyCode::Down if self.menu().is_some() => {
                self.scroll_menu(key.code == KeyCode::Down);
            }
            KeyCode::Up | KeyCode::Down => {
                let up = key.code == KeyCode::Up;
                match self.in_next_line(up) {
                    Some(at) => self.move_to(at),
                    None => {
                        self.inserting = false;
                        self.reset_menu();
                        self.recall(up);
                    }
                }
            }
            KeyCode::Esc => {
                if self.menu().is_some() {
                    self.menu_dismissed = true;
                } else {
                    return Action::Escape;
                }
            }
            KeyCode::Tab => {
                if let Some((kind, name, _)) = self.menu_choice() {
                    self.accept_menu(kind, &name);
                } else if self.busy && !self.modal {
                    return self.queue();
                }
            }
            KeyCode::Enter if ctrl && !altgr => self.insert("\n"),
            KeyCode::Enter if shift => self.insert("\n"),
            KeyCode::Enter if alt => {
                if self.busy && !self.modal {
                    return self.queue();
                }
                self.insert("\n");
            }
            KeyCode::Enter => {
                if let Some((kind, name, exact)) = self.menu_choice()
                    && !exact
                {
                    self.accept_menu(kind, &name);
                    return Action::None;
                }
                return self.submit();
            }
            _ => {}
        }
        Action::None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn with(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    fn typed(editor: &mut Editor, text: &str) {
        for c in text.chars() {
            editor.handle(key(KeyCode::Char(c)));
        }
    }

    fn item(name: &str) -> MenuItem {
        MenuItem {
            name: name.into(),
            hint: None,
            description: String::new(),
        }
    }

    fn editor() -> Editor {
        let mut e = Editor::new();
        e.set_commands(vec![
            item("compact"),
            item("commit"),
            item("exit"),
            item("help"),
        ]);
        e
    }

    fn names(menu: &Menu) -> Vec<&str> {
        menu.items.iter().map(|i| &i.name[..]).collect()
    }

    #[test]
    fn keys_move_over_and_delete_whole_characters() {
        let family = "👨\u{200d}👩\u{200d}👧";
        let mut e = editor();
        e.set_text(&format!("e\u{301}{family}x"));
        e.handle(key(KeyCode::Left));
        e.handle(key(KeyCode::Backspace));
        assert_eq!(e.text(), "e\u{301}x");
        e.handle(key(KeyCode::Left));
        assert_eq!(e.cursor(), 0);
        e.handle(key(KeyCode::Right));
        assert_eq!(e.cursor(), 2);
        e.handle(key(KeyCode::Home));
        e.handle(key(KeyCode::Delete));
        assert_eq!(e.text(), "x");
        e.set_text(&format!("a{family}"));
        e.handle(key(KeyCode::Home));
        e.handle(with(KeyCode::Char('f'), KeyModifiers::CONTROL));
        e.handle(with(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert_eq!(e.text(), "a");
    }

    #[test]
    fn moving_between_lines_keeps_the_screen_column() {
        let mut e = editor();
        e.set_text("日本語 text\ncafe\u{301} and more");
        e.cursor = "日本語".chars().count();
        e.handle(key(KeyCode::Down));
        let moved: String = e.text().chars().skip(e.cursor()).collect();
        assert_eq!(moved, "nd more");
        e.handle(key(KeyCode::Up));
        assert_eq!(e.cursor(), 3);
        e.handle(key(KeyCode::Right));
        e.handle(key(KeyCode::Left));
        e.handle(key(KeyCode::Left));
        e.handle(key(KeyCode::Down));
        let moved: String = e.text().chars().skip(e.cursor()).collect();
        assert_eq!(
            moved, " and more",
            "the accent is not split from its letter"
        );
    }

    #[test]
    fn undo_keeps_a_bounded_amount_of_text() {
        let mut e = editor();
        e.paste(&"x".repeat(UNDO_CHARS / 2));
        for _ in 0..10 {
            e.handle(key(KeyCode::Backspace));
        }
        assert!(e.undo.len() <= 3, "{}", e.undo.len());
        e.handle(with(KeyCode::Char('z'), KeyModifiers::CONTROL));
        assert_eq!(e.cursor(), UNDO_CHARS / 2 - 9);
    }

    #[test]
    fn slash_opens_a_filtered_menu_that_tab_and_enter_accept() {
        let mut e = editor();
        typed(&mut e, "/");
        assert_eq!(e.menu().unwrap().items.len(), 4);
        typed(&mut e, "co");
        let menu = e.menu().unwrap();
        assert_eq!(names(&menu), ["commit", "compact"]);
        assert_eq!((menu.kind, menu.selected), (MenuKind::Command, 0));
        e.handle(key(KeyCode::Down));
        assert_eq!(e.menu().unwrap().selected, 1);
        assert_eq!(e.handle(key(KeyCode::Enter)), Action::None);
        assert_eq!(e.text(), "/compact ");
        assert!(e.menu().is_none());
        assert_eq!(
            e.handle(key(KeyCode::Enter)),
            Action::Submit("/compact ".into())
        );

        typed(&mut e, "/he");
        e.handle(key(KeyCode::Tab));
        assert_eq!(e.text(), "/help ");
        e.set_text("/exit");
        assert_eq!(
            e.handle(key(KeyCode::Enter)),
            Action::Submit("/exit".into())
        );
    }

    #[test]
    fn escape_closes_the_menu_then_interrupts_and_arrows_recall_history() {
        let mut e = editor();
        typed(&mut e, "first");
        e.handle(key(KeyCode::Enter));
        typed(&mut e, "/c");
        assert!(e.menu().is_some());
        assert_eq!(e.handle(key(KeyCode::Esc)), Action::None);
        assert!(e.menu().is_none());
        assert_eq!(e.handle(key(KeyCode::Esc)), Action::Escape);
        e.handle(key(KeyCode::Up));
        assert_eq!(e.text(), "first");
        e.handle(key(KeyCode::Down));
        assert_eq!(e.text(), "/c");
        typed(&mut e, "x");
        assert!(e.menu().is_none());
    }

    #[test]
    fn a_key_typed_after_connect_never_reaches_the_history() {
        let mut e = editor();
        typed(&mut e, "first");
        e.handle(key(KeyCode::Enter));
        e.set_text("/connect sk-ant-typed-0123456789");
        e.handle(key(KeyCode::Enter));
        e.set_text("/connect");
        e.handle(key(KeyCode::Enter));
        e.handle(key(KeyCode::Up));
        assert_eq!(e.text(), "/connect");
        e.handle(key(KeyCode::Up));
        assert_eq!(e.text(), "first");
    }

    #[test]
    fn a_path_or_text_after_the_name_closes_the_menu() {
        let mut e = editor();
        typed(&mut e, "/compact keep");
        assert!(e.menu().is_none());
        e.set_text("/etc/hosts");
        assert!(e.menu().is_none());
    }

    #[test]
    fn newlines_come_from_shift_enter_ctrl_j_a_trailing_backslash_and_idle_alt_enter() {
        let mut e = editor();
        typed(&mut e, "first");
        assert_eq!(
            e.handle(with(KeyCode::Enter, KeyModifiers::SHIFT)),
            Action::None
        );
        typed(&mut e, "second\\");
        assert_eq!(e.handle(key(KeyCode::Enter)), Action::None);
        typed(&mut e, "third");
        e.handle(with(KeyCode::Enter, KeyModifiers::ALT));
        e.handle(with(KeyCode::Char('j'), KeyModifiers::CONTROL));
        typed(&mut e, "fourth");
        e.handle(with(KeyCode::Enter, KeyModifiers::CONTROL));
        typed(&mut e, "fifth");
        assert_eq!(e.text(), "first\nsecond\nthird\n\nfourth\nfifth");
        assert_eq!(
            e.handle(key(KeyCode::Enter)),
            Action::Submit("first\nsecond\nthird\n\nfourth\nfifth".into())
        );
    }

    #[test]
    fn while_busy_the_queue_prefix_alt_enter_and_tab_queue_the_line() {
        let mut e = editor();
        e.set_busy(true);
        typed(&mut e, ">> later please");
        assert_eq!(
            e.handle(key(KeyCode::Enter)),
            Action::Queue("later please".into())
        );
        typed(&mut e, "next");
        assert_eq!(
            e.handle(with(KeyCode::Enter, KeyModifiers::ALT)),
            Action::Queue("next".into())
        );
        typed(&mut e, "after");
        assert_eq!(e.handle(key(KeyCode::Tab)), Action::Queue("after".into()));
        assert_eq!(e.handle(key(KeyCode::Enter)), Action::None);
        typed(&mut e, "steer");
        assert_eq!(
            e.handle(key(KeyCode::Enter)),
            Action::Submit("steer".into())
        );
    }

    #[test]
    fn editing_keys_move_and_delete_by_line_and_word() {
        let mut e = editor();
        typed(&mut e, "hello world");
        e.handle(with(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(e.text(), "hello ");
        e.handle(key(KeyCode::Home));
        e.handle(key(KeyCode::Delete));
        assert_eq!(e.text(), "ello ");
        e.handle(key(KeyCode::End));
        e.handle(key(KeyCode::Backspace));
        assert_eq!(e.text(), "ello");
        e.paste("\u{1b}[2J x\r\ny\tz");
        assert_eq!(e.text(), "ello x\ny\tz");
        e.set_text("a\u{1b}[31mb");
        assert_eq!(e.text(), "ab");

        e.set_text("one two\nthree four");
        e.handle(with(KeyCode::Char('a'), KeyModifiers::CONTROL));
        assert_eq!(e.cursor(), 8);
        e.handle(with(KeyCode::Char('f'), KeyModifiers::ALT));
        assert_eq!(e.cursor(), 13);
        e.handle(with(KeyCode::Char('k'), KeyModifiers::CONTROL));
        assert_eq!(e.text(), "one two\nthree");
        e.handle(key(KeyCode::Up));
        assert_eq!(e.cursor(), 5);
        e.handle(with(KeyCode::Left, KeyModifiers::CONTROL));
        assert_eq!(e.cursor(), 4);
        e.handle(with(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(e.text(), "two\nthree");
        e.handle(with(KeyCode::Char('e'), KeyModifiers::CONTROL));
        assert_eq!(e.cursor(), 3);
        e.handle(key(KeyCode::Down));
        assert_eq!(e.cursor(), 7);
        e.handle(with(KeyCode::Backspace, KeyModifiers::ALT));
        assert_eq!(e.text(), "two\nee");

        assert_eq!(
            e.handle(with(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Action::Interrupt
        );
        assert_eq!(
            e.handle(with(KeyCode::Char('g'), KeyModifiers::CONTROL)),
            Action::ExternalEditor
        );
        assert_eq!(
            e.handle(with(KeyCode::Char('o'), KeyModifiers::CONTROL)),
            Action::Expand
        );
        e.set_text("");
        assert_eq!(
            e.handle(with(KeyCode::Char('d'), KeyModifiers::CONTROL)),
            Action::Exit
        );
    }

    #[test]
    fn undo_and_redo_group_typing_and_restore_pastes_as_one_step() {
        let mut e = Editor::new();
        typed(&mut e, "hello");
        e.handle(with(KeyCode::Char('z'), KeyModifiers::CONTROL));
        assert_eq!(e.text(), "");
        e.handle(with(KeyCode::Char('y'), KeyModifiers::CONTROL));
        assert_eq!(e.text(), "hello");
        e.handle(key(KeyCode::Backspace));
        e.handle(key(KeyCode::Backspace));
        e.handle(with(KeyCode::Char('z'), KeyModifiers::CONTROL));
        assert_eq!(e.text(), "hell");
        e.handle(with(KeyCode::Char('z'), KeyModifiers::CONTROL));
        assert_eq!(e.text(), "hello");
        e.handle(with(KeyCode::Char('z'), KeyModifiers::CONTROL));
        assert_eq!(e.text(), "");
        e.handle(key(KeyCode::Char('x')));
        assert_eq!(e.text(), "x");
        e.handle(with(KeyCode::Char('z'), KeyModifiers::CONTROL));
        assert_eq!(e.text(), "");
        e.paste("one\ntwo");
        e.handle(with(KeyCode::Char('z'), KeyModifiers::CONTROL));
        assert_eq!(e.text(), "");
        e.handle(with(
            KeyCode::Char('z'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ));
        assert_eq!(e.text(), "one\ntwo");
        e.handle(key(KeyCode::Enter));
        assert_eq!(e.text(), "");
        e.handle(with(KeyCode::Char('z'), KeyModifiers::CONTROL));
        assert_eq!(e.text(), "");
    }

    #[test]
    fn paste_normalizes_cr_and_crlf_to_newlines_and_single_unicode_chars_coalesce() {
        let mut e = Editor::new();
        e.paste("one\rtwo\r\nthree\nfour");
        assert_eq!(e.text(), "one\ntwo\nthree\nfour");
        e.set_text("a\rb\r\nc");
        assert_eq!(e.text(), "a\nb\nc");
        let mut e = Editor::new();
        e.paste("all:\n\tgo build\nname\tqty\u{1b}[31m\u{200c}");
        assert_eq!(e.text(), "all:\n\tgo build\nname\tqty\u{200c}");
        e.set_text("a\tb");
        assert_eq!(e.text(), "a\tb");
        let mut e = Editor::new();
        typed(&mut e, "éé");
        e.handle(with(KeyCode::Char('z'), KeyModifiers::CONTROL));
        assert_eq!(e.text(), "");
    }

    #[test]
    fn cursor_movement_starts_a_new_undo_group() {
        let moves = [
            with(KeyCode::Char('a'), KeyModifiers::CONTROL),
            with(KeyCode::Char('e'), KeyModifiers::CONTROL),
            with(KeyCode::Char('b'), KeyModifiers::CONTROL),
            with(KeyCode::Char('f'), KeyModifiers::CONTROL),
            with(KeyCode::Char('b'), KeyModifiers::ALT),
            with(KeyCode::Char('f'), KeyModifiers::ALT),
        ];
        for movement in moves {
            let mut e = Editor::new();
            typed(&mut e, "hello");
            e.handle(movement);
            typed(&mut e, "X");
            e.handle(with(KeyCode::Char('z'), KeyModifiers::CONTROL));
            assert_eq!(e.text(), "hello", "{movement:?}");
        }
    }

    #[test]
    fn history_loads_older_lines_in_order_and_keeps_its_cap() {
        let mut e = Editor::new();
        e.load_history(["first", "second", "first"].into_iter().map(str::to_string));
        assert_eq!(e.history(), ["first", "second", "first"]);
        for i in 0..HISTORY_LIMIT + 20 {
            e.remember(&format!("line {i}"));
        }
        assert_eq!(e.history().len(), HISTORY_LIMIT);
        assert_eq!(
            e.history().last().unwrap(),
            &format!("line {}", HISTORY_LIMIT + 19)
        );
    }

    #[test]
    fn set_text_ends_history_recall_so_down_keeps_the_edited_buffer() {
        let mut e = Editor::new();
        e.load_history(["one", "two"].into_iter().map(str::to_string));
        typed(&mut e, "draft");
        e.handle(key(KeyCode::Up));
        assert_eq!(e.text(), "two");
        e.set_text("edited externally");
        e.handle(key(KeyCode::Down));
        assert_eq!(e.text(), "edited externally");
        e.handle(key(KeyCode::Up));
        assert_eq!(e.text(), "two");
        e.handle(key(KeyCode::Up));
        assert_eq!(e.text(), "one");
        e.handle(key(KeyCode::Down));
        assert_eq!(e.text(), "two");
        e.handle(key(KeyCode::Down));
        assert_eq!(e.text(), "edited externally");
    }

    #[test]
    fn altgr_shortcut_chars_insert_instead_of_running_shortcuts() {
        let modifiers = KeyModifiers::CONTROL | KeyModifiers::ALT;
        for c in [
            'c', 'd', 'l', 'g', 'o', 'z', 'y', 'p', 'n', 'a', 'e', 'b', 'f', 'k', 'w', 'j',
        ] {
            let mut e = Editor::new();
            e.set_text("line");
            assert_eq!(e.handle(with(KeyCode::Char(c), modifiers)), Action::None);
            assert_eq!(e.text(), format!("line{c}"));
        }
        let mut e = Editor::new();
        e.set_text("line");
        e.handle(with(KeyCode::Char('u'), modifiers));
        assert_eq!(e.text(), "");
    }

    #[test]
    fn mixed_case_choices_complete_to_the_canonical_text_before_submitting() {
        let mut e = editor();
        e.set_text("/EXIT");
        let menu = e.menu().unwrap();
        assert_eq!((menu.kind, names(&menu)), (MenuKind::Command, vec!["exit"]));
        assert_eq!(e.handle(key(KeyCode::Enter)), Action::None);
        assert_eq!(e.text(), "/exit ");
        assert_eq!(
            e.handle(key(KeyCode::Enter)),
            Action::Submit("/exit ".into())
        );

        let mut e = Editor::new();
        let mut options = HashMap::new();
        options.insert("model:0".to_string(), vec![item("sonnet"), item("opus")]);
        e.set_argument_items(options);
        e.set_text("/model SONNET");
        let menu = e.menu().unwrap();
        assert_eq!(
            (menu.kind, names(&menu)),
            (MenuKind::Argument, vec!["sonnet"])
        );
        assert_eq!(e.handle(key(KeyCode::Enter)), Action::None);
        assert_eq!(e.text(), "/model sonnet ");
        assert_eq!(
            e.handle(key(KeyCode::Enter)),
            Action::Submit("/model sonnet ".into())
        );

        e.set_files(vec!["README.md".into()]);
        e.set_text("read @readme.MD");
        let menu = e.menu().unwrap();
        assert_eq!(menu.kind, MenuKind::File);
        assert_eq!(e.handle(key(KeyCode::Enter)), Action::None);
        assert_eq!(e.text(), "read @README.md ");
        assert_eq!(
            e.handle(key(KeyCode::Enter)),
            Action::Submit("read @README.md ".into())
        );
    }

    #[test]
    fn menu_selection_resets_on_cursor_movement_and_argument_replacement() {
        let mut e = Editor::new();
        e.set_commands(vec![item("model-one"), item("model-two")]);
        e.set_text("/model-");
        e.handle(key(KeyCode::Down));
        assert_eq!(e.menu().unwrap().selected, 1);
        e.handle(key(KeyCode::Left));
        assert_eq!(e.menu().unwrap().selected, 0);
        e.handle(key(KeyCode::Down));
        e.handle(key(KeyCode::Right));
        assert_eq!(e.menu().unwrap().selected, 0);
        e.handle(key(KeyCode::Down));
        e.handle(key(KeyCode::Home));
        assert_eq!(e.menu().unwrap().selected, 0);
        e.handle(key(KeyCode::Down));
        e.handle(key(KeyCode::End));
        assert_eq!(e.menu().unwrap().selected, 0);
        e.handle(key(KeyCode::Home));
        e.handle(key(KeyCode::Down));
        e.handle(with(KeyCode::Right, KeyModifiers::CONTROL));
        assert_eq!(e.menu().unwrap().selected, 0);
        e.handle(key(KeyCode::Down));
        e.handle(with(KeyCode::Char('b'), KeyModifiers::ALT));
        assert_eq!(e.menu().unwrap().selected, 0);
        e.handle(key(KeyCode::Down));
        e.handle(with(KeyCode::Char('f'), KeyModifiers::ALT));
        assert_eq!(e.menu().unwrap().selected, 0);

        let mut options = HashMap::new();
        options.insert("model:0".to_string(), vec![item("alpha"), item("alps")]);
        options.insert("model:1".to_string(), vec![item("high"), item("low")]);
        e.set_argument_items(options);
        e.set_text("/model a ");
        assert_eq!(names(&e.menu().unwrap()), ["high", "low"]);
        e.handle(key(KeyCode::Down));
        assert_eq!(e.menu().unwrap().selected, 1);
        e.handle(key(KeyCode::Left));
        let menu = e.menu().unwrap();
        assert_eq!(menu.selected, 0);
        assert_eq!(names(&menu), ["alpha", "alps"]);

        let mut replacement = HashMap::new();
        replacement.insert("pick:0".to_string(), vec![item("alpha"), item("beta")]);
        e.set_argument_items(replacement);
        e.set_text("/pick ");
        e.handle(key(KeyCode::Down));
        assert_eq!(e.menu().unwrap().selected, 1);
        e.set_argument_items(HashMap::from([(
            "pick:0".to_string(),
            vec![item("alpha"), item("beta")],
        )]));
        let menu = e.menu().unwrap();
        assert_eq!(menu.selected, 0);
        assert_eq!(names(&menu), ["alpha", "beta"]);
    }

    #[test]
    fn argument_completion_and_placeholder_follow_command_line_rules() {
        let mut e = Editor::new();
        e.set_commands(vec![
            MenuItem {
                name: "model".into(),
                hint: Some("[model [effort]]".into()),
                description: String::new(),
            },
            item("other"),
        ]);
        let mut options = HashMap::new();
        options.insert("model:0".to_string(), vec![item("sonnet"), item("opus")]);
        e.set_argument_items(options);

        e.set_text("  /model ");
        let menu = e.menu().unwrap();
        assert_eq!(menu.kind, MenuKind::Argument);
        assert_eq!(names(&menu), ["sonnet", "opus"]);
        assert_eq!(e.placeholder().as_deref(), Some("[model [effort]]"));
        e.set_text("  /model so");
        assert_eq!(e.handle(key(KeyCode::Enter)), Action::None);
        assert_eq!(e.text(), "  /model sonnet ");
        assert_eq!(
            e.handle(key(KeyCode::Enter)),
            Action::Submit("  /model sonnet ".into())
        );

        e.set_text("say /model ");
        assert!(e.menu().is_none());
        assert_eq!(e.placeholder(), None);

        e.set_text("first\n/model ");
        assert!(e.menu().is_none());
        assert_eq!(e.placeholder(), None);

        e.set_text("\n  /model ");
        assert_eq!(e.menu().unwrap().kind, MenuKind::Argument);
        assert_eq!(e.placeholder(), None);
    }

    #[test]
    fn placeholder_sanitizes_and_trims_hints() {
        let mut e = Editor::new();
        e.set_commands(vec![
            MenuItem {
                name: "model".into(),
                hint: Some("  [\u{1b}[31mmodel\u{1b}[0m]\n ".into()),
                description: String::new(),
            },
            MenuItem {
                name: "blank".into(),
                hint: Some(" \t\n ".into()),
                description: String::new(),
            },
            MenuItem {
                name: "left".into(),
                hint: Some("\u{202e}abc".into()),
                description: String::new(),
            },
        ]);
        e.set_text("/model ");
        assert_eq!(e.placeholder().as_deref(), Some("[model]"));
        e.set_text("/blank ");
        assert_eq!(e.placeholder(), None);
        e.set_text("/left ");
        assert_eq!(e.placeholder().as_deref(), Some("abc"));
    }

    #[test]
    fn commands_sort_case_insensitively_then_by_case() {
        let mut e = Editor::new();
        e.set_commands(vec![
            item("zeta"),
            item("Beta"),
            item("alpha"),
            item("beta"),
            item("Alpha"),
        ]);
        let names: Vec<&str> = e.commands().iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, ["Alpha", "alpha", "Beta", "beta", "zeta"]);
    }

    #[test]
    fn fuzzy_commands_altgr_super_and_completion_undo_behave() {
        let mut e = Editor::new();
        e.set_commands(vec![
            item("compact"),
            item("commit"),
            MenuItem {
                name: "git:checkout".into(),
                hint: None,
                description: "Switch branches".into(),
            },
        ]);
        typed(&mut e, "/ch");
        assert_eq!(names(&e.menu().unwrap())[0], "git:checkout");
        e.set_text("/co");
        let menu = e.menu().unwrap();
        assert_eq!(names(&menu), ["commit", "compact"]);
        assert_eq!(menu.total, 2);
        e.handle(key(KeyCode::Enter));
        assert_eq!(e.text(), "/commit ");
        e.handle(with(KeyCode::Char('z'), KeyModifiers::CONTROL));
        assert_eq!(e.text(), "/co");

        e.set_text("");
        e.handle(with(
            KeyCode::Char('@'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        ));
        assert_eq!(e.text(), "@");
        e.handle(with(KeyCode::Char('c'), KeyModifiers::SUPER));
        assert_eq!(e.text(), "@");
        e.set_text("line");
        e.handle(with(
            KeyCode::Char('u'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        ));
        assert_eq!(e.text(), "");

        let mut plain = Editor::new();
        plain.set_commands(vec![item("commit")]);
        plain.set_completion(false);
        typed(&mut plain, "/co");
        assert!(plain.menu().is_none());
        assert_eq!(
            plain.handle(key(KeyCode::Enter)),
            Action::Submit("/co".into())
        );
    }

    #[test]
    fn an_exact_at_mention_submits_with_one_enter() {
        let mut e = Editor::new();
        e.set_files(vec!["notes.md".into(), "src/main.rs".into()]);
        typed(&mut e, "read @notes.md");
        assert_eq!(e.menu().unwrap().kind, MenuKind::File);
        assert_eq!(
            e.handle(key(KeyCode::Enter)),
            Action::Submit("read @notes.md".into())
        );
        e.set_text("read @not");
        assert_eq!(e.handle(key(KeyCode::Enter)), Action::None);
        assert_eq!(e.text(), "read @notes.md ");
        assert_eq!(
            e.handle(key(KeyCode::Enter)),
            Action::Submit("read @notes.md ".into())
        );
        e.set_text("read @notes.md and reply");
        assert_eq!(
            e.handle(key(KeyCode::Enter)),
            Action::Submit("read @notes.md and reply".into())
        );
    }

    #[test]
    fn an_at_mention_completes_project_files() {
        let mut e = editor();
        typed(&mut e, "look at @ma");
        assert!(e.wants_files());
        assert!(e.menu().is_none());
        e.set_files(vec![
            "README.md".into(),
            "src/main.rs".into(),
            "src/markdown.rs".into(),
        ]);
        assert!(!e.wants_files());
        let menu = e.menu().unwrap();
        assert_eq!(menu.kind, MenuKind::File);
        assert_eq!(names(&menu)[0], "src/main.rs");
        e.handle(key(KeyCode::Down));
        assert_eq!(e.handle(key(KeyCode::Enter)), Action::None);
        assert_eq!(e.text(), "look at @src/markdown.rs ");
        assert!(e.menu().is_none());
        typed(&mut e, "please");
        assert_eq!(
            e.handle(key(KeyCode::Enter)),
            Action::Submit("look at @src/markdown.rs please".into())
        );
    }

    #[test]
    fn inline_command_completion_replaces_only_the_token_at_the_cursor() {
        let mut e = Editor::new();
        e.set_commands(vec![item("skill-a"), item("skill-b"), item("prompt-c")]);
        typed(&mut e, "/skill-a /sk");
        let menu = e.menu().unwrap();
        assert_eq!(menu.kind, MenuKind::Command);
        assert_eq!(names(&menu), ["skill-a", "skill-b"]);
        e.handle(key(KeyCode::Down));
        assert_eq!(e.handle(key(KeyCode::Enter)), Action::None);
        assert_eq!(e.text(), "/skill-a /skill-b ");
        assert_eq!(e.cursor(), e.text().chars().count());

        e.set_text("/skill-a /sk tail");
        for _ in 0..5 {
            e.handle(key(KeyCode::Left));
        }
        assert!(e.accept_menu_row(1));
        assert_eq!(e.text(), "/skill-a /skill-b tail");
        assert_eq!(e.cursor(), "/skill-a /skill-b".chars().count());
        assert!(e.menu().is_none());

        e.set_text("word/sk");
        assert!(e.menu().is_none());
    }

    #[test]
    fn hints_open_only_for_a_word_of_their_own_that_matches() {
        let mut e = Editor::new();
        e.set_commands(vec![item("compact"), item("clear")]);
        e.set_files(vec!["src/lib.rs".into()]);
        for text in ["/", "  /cl", "/clear /co"] {
            e.set_text(text);
            assert_eq!(e.menu().unwrap().kind, MenuKind::Command, "{text}");
        }
        for text in ["/nosuch", "/tmp/x", "see /cl", "a/cl", "/nosuch /cl"] {
            e.set_text(text);
            assert!(e.menu().is_none(), "{text}");
        }

        e.set_text("read %");
        assert!(e.wants_notes() && e.menu().is_none());
        e.set_notes(vec!["plans/poem.md".into(), "todo.md".into()]);
        assert!(!e.wants_notes());
        assert_eq!(e.menu().unwrap().total, 2);
        for text in ["100%", "a%po", "%nosuch", "me@src"] {
            e.set_text(text);
            assert!(e.menu().is_none(), "{text}");
        }
        for text in ["read %po", "read %/po"] {
            e.set_text(text);
            assert_eq!(e.menu().unwrap().kind, MenuKind::Note);
            assert_eq!(e.handle(key(KeyCode::Tab)), Action::None);
            assert_eq!(e.text(), "read %/plans/poem.md ");
        }
        e.files_changed();
        e.set_text("%");
        assert!(e.wants_notes() && e.menu().is_some());
    }

    #[test]
    fn a_click_moves_the_cursor_within_the_text() {
        let mut e = Editor::new();
        e.set_text("héllo");
        e.click(2);
        typed(&mut e, "X");
        assert_eq!(e.text(), "héXllo");
        e.click(99);
        assert_eq!(e.cursor(), 6);
    }

    #[test]
    fn multiple_leading_commands_complete_independently() {
        let mut e = Editor::new();
        e.set_commands(vec![item("skill-a"), item("skill-b"), item("prompt-c")]);
        typed(&mut e, "/skill-a /sk");
        assert!(e.accept_menu_row(1));
        assert_eq!(e.text(), "/skill-a /skill-b ");
        typed(&mut e, "/pr");
        let menu = e.menu().unwrap();
        assert_eq!(menu.kind, MenuKind::Command);
        assert_eq!(names(&menu), ["prompt-c"]);
        assert_eq!(e.handle(key(KeyCode::Tab)), Action::None);
        assert_eq!(e.text(), "/skill-a /skill-b /prompt-c ");
        assert_eq!(e.cursor(), e.text().chars().count());
    }

    #[test]
    fn argument_completion_filters_keeps_order_accepts_and_enter_submits_exact() {
        let mut e = Editor::new();
        let mut options = std::collections::HashMap::new();
        options.insert(
            "model:0".to_string(),
            vec![item("Opus"), item("haiku"), item("sonata"), item("sonnet")],
        );
        options.insert("model:1".to_string(), vec![item("low"), item("high")]);
        options.insert("empty:0".to_string(), Vec::new());
        e.set_argument_items(options);

        typed(&mut e, "/model ");
        let menu = e.menu().unwrap();
        assert_eq!(menu.kind, MenuKind::Argument);
        assert_eq!(names(&menu), ["Opus", "haiku", "sonata", "sonnet"]);
        assert_eq!(menu.total, 4);

        typed(&mut e, "SO");
        let menu = e.menu().unwrap();
        assert_eq!(names(&menu), ["sonata", "sonnet"]);
        assert_eq!(e.handle(key(KeyCode::Enter)), Action::None);
        assert_eq!(e.text(), "/model sonata ");
        assert_eq!(e.cursor(), e.text().chars().count());
        let follow = e.menu().expect("the next argument menu stays open");
        assert_eq!(follow.kind, MenuKind::Argument);
        assert_eq!(names(&follow), ["low", "high"]);

        e.set_text("/model sonnet");
        let menu = e.menu().unwrap();
        assert_eq!(menu.kind, MenuKind::Argument);
        assert_eq!(names(&menu), ["sonnet"]);
        assert_eq!(
            e.handle(key(KeyCode::Enter)),
            Action::Submit("/model sonnet".into())
        );

        e.set_text("/model so tail");
        for _ in 0..5 {
            e.handle(key(KeyCode::Left));
        }
        assert!(e.accept_menu_row(0));
        assert_eq!(e.text(), "/model sonata tail");
        assert_eq!(e.cursor(), "/model sonata".chars().count());

        e.set_text("/model sonnet ");
        let menu = e.menu().unwrap();
        assert_eq!(menu.kind, MenuKind::Argument);
        assert_eq!(names(&menu), ["low", "high"]);
        assert_eq!(e.handle(key(KeyCode::Tab)), Action::None);
        assert_eq!(e.text(), "/model sonnet low ");
        assert_eq!(e.cursor(), e.text().chars().count());

        e.set_text("/model @ma");
        e.set_files(vec!["README.md".into(), "src/main.rs".into()]);
        assert_eq!(e.menu().unwrap().kind, MenuKind::File);
    }

    #[test]
    fn placeholder_shows_a_known_command_hint_until_arguments_begin() {
        let mut e = Editor::new();
        e.set_commands(vec![
            MenuItem {
                name: "model".into(),
                hint: Some("[model [effort]]".into()),
                description: String::new(),
            },
            item("plain"),
            MenuItem {
                name: "empty".into(),
                hint: Some(String::new()),
                description: String::new(),
            },
        ]);
        assert_eq!(e.placeholder(), None);
        typed(&mut e, "/model");
        assert_eq!(e.placeholder(), None);
        typed(&mut e, " ");
        assert_eq!(e.placeholder().as_deref(), Some("[model [effort]]"));
        typed(&mut e, "  ");
        assert_eq!(e.placeholder().as_deref(), Some("[model [effort]]"));
        e.set_text("/model x");
        assert_eq!(e.placeholder(), None);
        e.set_text("/model ");
        e.handle(key(KeyCode::Left));
        assert_eq!(e.placeholder(), None);
        e.set_text("/model \n");
        assert_eq!(e.placeholder(), None);
        e.set_text("/plain ");
        assert_eq!(e.placeholder(), None);
        e.set_text("/empty ");
        assert_eq!(e.placeholder(), None);
        e.set_text("/unknown ");
        assert_eq!(e.placeholder(), None);
    }

    #[test]
    fn menu_widths_cover_complete_lists_without_capping() {
        let mut e = Editor::new();
        e.set_commands(vec![
            MenuItem {
                name: "a".into(),
                hint: Some("[x]".into()),
                description: String::new(),
            },
            MenuItem {
                name: "this-is-a-very-long-command-name".into(),
                hint: Some("[a very long hint string]".into()),
                description: String::new(),
            },
            item("b"),
        ]);
        typed(&mut e, "/b");
        let menu = e.menu().unwrap();
        assert_eq!(names(&menu), ["b"]);
        assert_eq!(menu.name_width, 32);
        assert_eq!(menu.hint_width, 25);

        let mut options = std::collections::HashMap::new();
        options.insert(
            "model:0".to_string(),
            vec![
                MenuItem {
                    name: "alpha".into(),
                    hint: Some("[a]".into()),
                    description: String::new(),
                },
                MenuItem {
                    name: "extremely-long-option-name".into(),
                    hint: Some("[an extremely long option hint]".into()),
                    description: String::new(),
                },
            ],
        );
        e.set_argument_items(options);
        e.set_text("/model al");
        let menu = e.menu().unwrap();
        assert_eq!(menu.kind, MenuKind::Argument);
        assert_eq!(names(&menu), ["alpha"]);
        assert_eq!(menu.name_width, 26);
        assert_eq!(menu.hint_width, 31);

        e.set_commands(vec![MenuItem {
            name: "approvals".into(),
            hint: Some("[ask|auto|allow-all]".into()),
            description: String::new(),
        }]);
        e.set_text("/app");
        assert_eq!(e.menu().unwrap().hint_width, 20);

        e.set_text("look @ma");
        e.set_files(vec!["README.md".into(), "src/main.rs".into()]);
        let menu = e.menu().unwrap();
        assert_eq!(menu.kind, MenuKind::File);
        assert_eq!((menu.name_width, menu.hint_width), (0, 0));
    }

    #[test]
    fn mouse_selection_scroll_and_accept_use_visible_rows_and_named_items() {
        let mut e = Editor::new();
        let commands: Vec<MenuItem> = (0..12).map(|i| item(&format!("cmd{i:02}"))).collect();
        e.set_commands(commands);
        typed(&mut e, "/");
        let menu = e.menu().unwrap();
        assert_eq!(menu.items.len(), MENU_ROWS);
        assert_eq!((menu.selected, menu.offset), (0, 0));
        assert!(!e.select_menu_row(MENU_ROWS));
        assert!(e.select_menu_row(2));
        let menu = e.menu().unwrap();
        assert_eq!((menu.selected, menu.offset), (2, 0));
        assert_eq!(names(&menu)[2], "cmd02");
        assert_eq!(e.text(), "/");

        assert!(e.select_menu_named("cmd11"));
        let menu = e.menu().unwrap();
        assert_eq!(names(&menu).last(), Some(&"cmd11"));
        assert_eq!((menu.selected, menu.offset), (7, 4));
        assert!(!e.select_menu_named("missing"));

        assert!(e.scroll_menu(true));
        let menu = e.menu().unwrap();
        assert_eq!((menu.selected, menu.offset), (0, 0));
        assert_eq!(names(&menu)[0], "cmd00");
        assert!(e.scroll_menu(false));
        let menu = e.menu().unwrap();
        assert_eq!((menu.selected, menu.offset), (7, 4));
        assert_eq!(names(&menu)[7], "cmd11");

        assert!(e.accept_menu_row(2));
        assert_eq!(e.text(), "/cmd06 ");
        assert!(e.menu().is_none());
        assert!(!e.scroll_menu(true));
        assert!(!e.select_menu_row(0));
        assert!(!e.accept_menu_row(0));
        assert!(!e.select_menu_named("cmd06"));

        e.set_text("look at @");
        e.set_files(vec!["README.md".into(), "src/main.rs".into()]);
        assert_eq!(e.menu().unwrap().kind, MenuKind::File);
        assert!(e.accept_menu_row(0));
        assert_eq!(e.text(), "look at @README.md ");

        e.set_text("look at @");
        assert!(!e.wants_files());
        e.files_changed();
        assert!(e.wants_files());
        assert_eq!(e.menu().unwrap().kind, MenuKind::File);
        e.set_files(vec!["README.md".into(), "new.rs".into()]);
        assert!(!e.wants_files());
        assert_eq!(names(&e.menu().unwrap()), ["new.rs", "README.md"]);

        e.set_text("look at @\"my no");
        e.set_files(vec!["my notes.txt".into()]);
        assert_eq!(e.menu().unwrap().kind, MenuKind::File);
        assert!(e.accept_menu_row(0));
        assert_eq!(e.text(), "look at @\"my notes.txt\" ");

        let mut options = std::collections::HashMap::new();
        options.insert("pick:0".to_string(), vec![item("one"), item("two")]);
        e.set_argument_items(options);
        e.set_text("/pick ");
        assert_eq!(e.menu().unwrap().kind, MenuKind::Argument);
        assert!(e.accept_menu_row(1));
        assert_eq!(e.text(), "/pick two ");
        assert!(e.menu().is_none());
    }

    #[test]
    fn hover_and_click_keep_a_scrolled_menu_window_fixed() {
        let mut e = Editor::new();
        let commands: Vec<MenuItem> = (0..12).map(|i| item(&format!("cmd{i:02}"))).collect();
        e.set_commands(commands);
        typed(&mut e, "/");

        assert!(e.select_menu_named("cmd11"));
        let menu = e.menu().unwrap();
        assert_eq!((menu.selected, menu.offset), (7, 4));
        assert_eq!(names(&menu)[0], "cmd04");

        assert!(e.select_menu_row(0));
        let menu = e.menu().unwrap();
        assert_eq!((menu.selected, menu.offset), (0, 4));
        assert_eq!(names(&menu)[0], "cmd04");
        assert!(e.accept_menu_row(0));
        assert_eq!(e.text(), "/cmd04 ");

        e.set_text("/");
        assert!(e.select_menu_named("cmd11"));
        assert!(e.select_menu_row(3));
        let menu = e.menu().unwrap();
        assert_eq!((menu.selected, menu.offset), (3, 4));
        assert_eq!(names(&menu)[3], "cmd07");
        assert!(e.accept_menu_row(3));
        assert_eq!(e.text(), "/cmd07 ");
    }

    #[test]
    fn short_menu_uses_only_its_rendered_rows_and_can_hide_everything() {
        let mut e = Editor::new();
        let commands: Vec<MenuItem> = (0..12).map(|i| item(&format!("cmd{i:02}"))).collect();
        e.set_commands(commands);
        typed(&mut e, "/");
        e.set_menu_rows(2);
        let menu = e.menu().unwrap();
        assert_eq!(names(&menu), ["cmd00", "cmd01"]);
        assert!(!e.accept_menu_row(2));

        assert!(e.select_menu_named("cmd11"));
        let menu = e.menu().unwrap();
        assert_eq!(names(&menu), ["cmd10", "cmd11"]);
        assert_eq!((menu.selected, menu.offset), (1, 10));

        e.set_menu_rows(0);
        assert!(e.menu().is_none());
        assert!(!e.select_menu_row(0));
        assert!(!e.accept_menu_row(0));
        assert!(!e.scroll_menu(true));
        assert!(!e.select_menu_named("cmd11"));
    }

    #[test]
    fn opening_a_selector_needs_an_available_menu_and_leaves_text_alone_otherwise() {
        let mut options = std::collections::HashMap::new();
        options.insert("theme:0".to_string(), vec![item("ansi"), item("borril")]);
        let mut e = Editor::new();
        e.set_argument_items(options);
        e.set_text("draft");

        e.set_menu_rows(0);
        assert!(!e.open_selector("theme", Some("ansi")));
        assert_eq!(e.text(), "draft");

        e.set_menu_rows(MENU_ROWS);
        e.set_completion(false);
        assert!(!e.open_selector("theme", Some("ansi")));
        assert_eq!(e.text(), "draft");

        e.set_completion(true);
        assert!(e.open_selector("theme", Some("borril")));
        assert_eq!(e.text(), "/theme ");
        let menu = e.menu().unwrap();
        assert_eq!(
            (menu.kind, menu.selected, menu.total),
            (MenuKind::Argument, 1, 2)
        );
    }

    #[test]
    fn accepted_names_are_sanitized_before_they_enter_the_input() {
        let mut e = Editor::new();
        e.set_files(vec!["bad\n\u{202e}name\u{1b}[31m.txt".into()]);
        e.set_text("read @");
        assert!(e.menu().is_some());
        assert!(e.accept_menu_row(0));
        assert_eq!(e.text(), "read @\"bad name.txt\" ");
        assert!(
            !e.text()
                .chars()
                .any(|c| c.is_control() || c == '\u{202e}' || c == '\u{1b}')
        );

        let mut options = HashMap::new();
        options.insert(
            "pick:0".to_string(),
            vec![item("\u{202e}evil\nvalue\u{1b}[2J")],
        );
        e.set_argument_items(options);
        e.set_text("/pick ");
        assert!(e.accept_menu_row(0));
        assert_eq!(e.text(), "/pick evil value ");
        assert!(!e.text().chars().any(|c| c.is_control() || c == '\u{202e}'));
    }

    #[test]
    fn command_completion_opens_the_argument_menu_and_arrows_navigate_it() {
        let mut e = Editor::new();
        e.set_commands(vec![item("model")]);
        let mut options = HashMap::new();
        options.insert("model:0".to_string(), vec![item("alpha"), item("beta")]);
        e.set_argument_items(options);
        e.set_text("/mo");
        assert_eq!(e.menu().unwrap().kind, MenuKind::Command);
        assert!(e.accept_menu_row(0));
        assert_eq!(e.text(), "/model ");
        let menu = e.menu().expect("argument menu follows the command");
        assert_eq!(menu.kind, MenuKind::Argument);
        assert_eq!(names(&menu), ["alpha", "beta"]);
        e.handle(key(KeyCode::Down));
        assert_eq!(e.menu().unwrap().selected, 1);
        e.handle(key(KeyCode::Up));
        assert_eq!(e.menu().unwrap().selected, 0);
    }

    #[test]
    fn argument_completion_opens_the_next_argument_menu_for_arrows() {
        let mut e = Editor::new();
        let mut options = HashMap::new();
        options.insert("model:0".to_string(), vec![item("alpha"), item("beta")]);
        options.insert("model:1".to_string(), vec![item("low"), item("high")]);
        e.set_argument_items(options);
        e.set_text("/model ");
        assert!(e.accept_menu_row(0));
        assert_eq!(e.text(), "/model alpha ");
        let menu = e.menu().expect("next argument menu stays open");
        assert_eq!(menu.kind, MenuKind::Argument);
        assert_eq!(names(&menu), ["low", "high"]);
        e.handle(key(KeyCode::Down));
        assert_eq!(names(&e.menu().unwrap()), ["low", "high"]);
        assert_eq!(e.menu().unwrap().selected, 1);
        e.handle(key(KeyCode::Up));
        assert_eq!(e.menu().unwrap().selected, 0);
    }

    #[test]
    fn recall_resets_undo_and_memory_caps_stay_bounded() {
        let mut e = Editor::new();
        e.load_history(["one", "two"].into_iter().map(str::to_string));
        typed(&mut e, "draft");
        e.handle(key(KeyCode::Up));
        assert_eq!(e.text(), "two");
        e.handle(with(KeyCode::Char('z'), KeyModifiers::CONTROL));
        assert_eq!(e.text(), "two");
        e.remember(&"x".repeat(crate::input_history::MAX_LINE_CHARS + 1));
        e.remember(">> /connect sk-secret");
        assert_eq!(e.history(), ["one", "two"]);
        for i in 0..UNDO_LIMIT + 20 {
            e.paste(&format!("x{i}"));
        }
        assert!(e.undo.len() <= UNDO_LIMIT);
        assert!(e.undo.len() > 1);
    }

    #[test]
    fn enter_submits_a_bare_model_name_its_provider_completion_matches() {
        let mut e = Editor::new();
        e.set_argument_items(HashMap::from([(
            "model:0".to_string(),
            vec![item("mock/opus"), item("mock/opus-max")],
        )]));
        e.set_text("/model opus");
        assert_eq!(
            e.handle(key(KeyCode::Enter)),
            Action::Submit("/model opus".into())
        );
        e.set_text("/model opu");
        assert_eq!(e.handle(key(KeyCode::Enter)), Action::None);
        assert_eq!(e.text(), "/model mock/opus ");
    }
}
