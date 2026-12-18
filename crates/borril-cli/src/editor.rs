use crate::mention;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

/// Typing this at the start of a line queues it as the next message instead of steering
/// the running turn.
pub const QUEUE_PREFIX: &str = ">>";

const MENU_ROWS: usize = 8;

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
    /// Slash commands, at the start of the line.
    Command,
    /// Project files, after an `@`.
    File,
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

/// A multi-line editor with history, a `/` command menu and `@` file completion,
/// independent of the terminal.
#[derive(Debug, Default)]
pub struct Editor {
    buffer: Vec<char>,
    cursor: usize,
    history: Vec<String>,
    history_pos: Option<usize>,
    draft: Vec<char>,
    commands: Vec<MenuItem>,
    files: Option<Vec<String>>,
    menu_selected: usize,
    menu_dismissed: bool,
    busy: bool,
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

impl Editor {
    /// Starts with an empty line and no history.
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces the commands the `/` menu offers.
    pub fn set_commands(&mut self, mut commands: Vec<MenuItem>) {
        commands.sort_by(|a, b| a.name.cmp(&b.name));
        self.commands = commands;
        self.menu_selected = 0;
    }

    /// Returns the commands the menu offers.
    pub fn commands(&self) -> &[MenuItem] {
        &self.commands
    }

    /// Gives the `@` menu the project's files.
    pub fn set_files(&mut self, files: Vec<String>) {
        self.files = Some(files);
    }

    /// Whether an `@` is being typed and the project's files are not listed yet.
    pub fn wants_files(&self) -> bool {
        self.files.is_none() && mention::token_at(&self.buffer, self.cursor).is_some()
    }

    /// Tells the editor whether a turn is running, which makes Alt+Enter and Tab queue the
    /// line instead of adding a newline or doing nothing.
    pub fn set_busy(&mut self, busy: bool) {
        self.busy = busy;
    }

    /// Returns the text being edited.
    pub fn text(&self) -> String {
        self.buffer.iter().collect()
    }

    /// Returns the cursor position, in characters.
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// Replaces the text and puts the cursor at its end.
    pub fn set_text(&mut self, text: &str) {
        self.buffer = text
            .chars()
            .filter(|c| !c.is_control() || *c == '\n')
            .collect();
        self.cursor = self.buffer.len();
        self.menu_dismissed = false;
        self.menu_selected = 0;
    }

    /// Adds a line to the history that the arrow keys recall.
    pub fn remember(&mut self, line: &str) {
        if line.trim().is_empty() || self.history.last().map(String::as_str) == Some(line) {
            return;
        }
        if line
            .trim_start()
            .strip_prefix("/connect")
            .is_some_and(|rest| rest.starts_with(char::is_whitespace) && !rest.trim().is_empty())
        {
            return;
        }
        self.history.push(line.to_string());
    }

    fn command_token(&self) -> Option<String> {
        if self.buffer.first() != Some(&'/') || self.buffer.contains(&'\n') {
            return None;
        }
        if self.buffer[..self.cursor].iter().any(|c| c.is_whitespace()) {
            return None;
        }
        Some(
            self.buffer[1..]
                .iter()
                .take_while(|c| !c.is_whitespace())
                .collect(),
        )
    }

    fn all_items(&self) -> Option<(MenuKind, Vec<MenuItem>)> {
        if self.menu_dismissed {
            return None;
        }
        if let Some(token) = self.command_token() {
            let items: Vec<MenuItem> = self
                .commands
                .iter()
                .filter(|c| c.name.starts_with(&token))
                .cloned()
                .collect();
            return (!items.is_empty()).then_some((MenuKind::Command, items));
        }
        let (_, query) = mention::token_at(&self.buffer, self.cursor)?;
        let files = self.files.as_ref()?;
        let items: Vec<MenuItem> = mention::rank(&query, files, MENU_ROWS * 4)
            .into_iter()
            .map(|path| MenuItem {
                name: path.to_string(),
                hint: None,
                description: String::new(),
            })
            .collect();
        (!items.is_empty()).then_some((MenuKind::File, items))
    }

    /// Returns the open menu: the commands matching the typed `/` prefix, or the files
    /// matching the typed `@` mention.
    pub fn menu(&self) -> Option<Menu> {
        let (kind, items) = self.all_items()?;
        let selected = self.menu_selected.min(items.len() - 1);
        let start = selected.saturating_sub(MENU_ROWS - 1);
        Some(Menu {
            kind,
            items: items.into_iter().skip(start).take(MENU_ROWS).collect(),
            selected: selected - start,
        })
    }

    fn menu_choice(&self) -> Option<(MenuKind, String, bool)> {
        let menu = self.menu()?;
        let item = menu.items.get(menu.selected)?;
        let exact = match menu.kind {
            MenuKind::Command => self.command_token().as_deref() == Some(item.name.as_str()),
            MenuKind::File => false,
        };
        Some((menu.kind, item.name.clone(), exact))
    }

    fn accept_menu(&mut self, kind: MenuKind, name: &str) {
        match kind {
            MenuKind::Command => {
                let rest: String = self
                    .buffer
                    .iter()
                    .skip(1)
                    .skip_while(|c| !c.is_whitespace())
                    .collect();
                let rest = rest.trim_start();
                let text = if rest.is_empty() {
                    format!("/{name} ")
                } else {
                    format!("/{name} {rest}")
                };
                self.buffer = text.chars().collect();
                self.cursor = name.chars().count() + 2;
            }
            MenuKind::File => {
                let Some((start, _)) = mention::token_at(&self.buffer, self.cursor) else {
                    return;
                };
                let end = self.buffer[start..]
                    .iter()
                    .position(|c| c.is_whitespace())
                    .map_or(self.buffer.len(), |i| start + i);
                let insert: Vec<char> = format!("@{name} ").chars().collect();
                let len = insert.len();
                self.buffer.splice(start..end, insert);
                if self.buffer.get(start + len) == Some(&' ') {
                    self.buffer.remove(start + len);
                }
                self.cursor = start + len;
            }
        }
        self.menu_dismissed = true;
    }

    fn edited(&mut self) {
        self.menu_dismissed = false;
        self.menu_selected = 0;
        self.history_pos = None;
    }

    fn insert(&mut self, text: &str) {
        for c in text.chars() {
            let c = if c == '\r' { '\n' } else { c };
            if c.is_control() && c != '\n' {
                continue;
            }
            self.buffer.insert(self.cursor, c);
            self.cursor += 1;
        }
        self.edited();
    }

    fn take_line(&mut self) -> String {
        let line: String = self.buffer.drain(..).collect();
        self.cursor = 0;
        self.history_pos = None;
        self.menu_dismissed = false;
        self.menu_selected = 0;
        self.remember(&line);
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

    fn move_line(&mut self, up: bool) -> bool {
        let start = self.line_start();
        let column = self.cursor - start;
        if up {
            if start == 0 {
                return false;
            }
            let prev_start = self.buffer[..start - 1]
                .iter()
                .rposition(|c| *c == '\n')
                .map_or(0, |i| i + 1);
            self.cursor = (prev_start + column).min(start - 1);
        } else {
            let end = self.line_end();
            if end == self.buffer.len() {
                return false;
            }
            let next_end = self.buffer[end + 1..]
                .iter()
                .position(|c| *c == '\n')
                .map_or(self.buffer.len(), |i| end + 1 + i);
            self.cursor = (end + 1 + column).min(next_end);
        }
        true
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
            self.buffer.drain(from..to);
            self.cursor = from;
            self.edited();
        }
    }

    /// Inserts pasted text at the cursor as one block, newlines included.
    pub fn paste(&mut self, text: &str) {
        self.insert(&text.replace("\r\n", "\n"));
    }

    fn submit(&mut self) -> Action {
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
        match key.code {
            KeyCode::Char('c') if ctrl => return Action::Interrupt,
            KeyCode::Char('d') if ctrl => {
                if self.buffer.is_empty() {
                    return Action::Exit;
                }
                self.delete(self.cursor, (self.cursor + 1).min(self.buffer.len()));
            }
            KeyCode::Char('l') if ctrl => return Action::ClearScreen,
            KeyCode::Char('g') if ctrl => return Action::ExternalEditor,
            KeyCode::Char('o') if ctrl => return Action::Expand,
            KeyCode::Char('a') if ctrl => self.cursor = self.line_start(),
            KeyCode::Char('e') if ctrl => self.cursor = self.line_end(),
            KeyCode::Char('b') if ctrl => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Char('f') if ctrl => self.cursor = (self.cursor + 1).min(self.buffer.len()),
            KeyCode::Char('b') if alt => self.cursor = self.word_left(),
            KeyCode::Char('f') if alt => self.cursor = self.word_right(),
            KeyCode::Char('d') if alt => self.delete(self.cursor, self.word_right()),
            KeyCode::Char('u') if ctrl => self.delete(self.line_start(), self.cursor),
            KeyCode::Char('k') if ctrl => {
                let end = self.line_end();
                let end = if end == self.cursor && end < self.buffer.len() {
                    end + 1
                } else {
                    end
                };
                self.delete(self.cursor, end);
            }
            KeyCode::Char('w') if ctrl => {
                let mut start = self.cursor;
                while start > 0 && self.buffer[start - 1].is_whitespace() {
                    start -= 1;
                }
                while start > 0 && !self.buffer[start - 1].is_whitespace() {
                    start -= 1;
                }
                self.delete(start, self.cursor);
            }
            KeyCode::Char('j') if ctrl => self.insert("\n"),
            KeyCode::Char(c) if !ctrl && !alt => self.insert(&c.to_string()),
            KeyCode::Backspace if alt || ctrl => self.delete(self.word_left(), self.cursor),
            KeyCode::Backspace => {
                if self.cursor > 0 {
                    self.delete(self.cursor - 1, self.cursor);
                }
            }
            KeyCode::Delete => self.delete(self.cursor, (self.cursor + 1).min(self.buffer.len())),
            KeyCode::Left if ctrl || alt => self.cursor = self.word_left(),
            KeyCode::Right if ctrl || alt => self.cursor = self.word_right(),
            KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right => self.cursor = (self.cursor + 1).min(self.buffer.len()),
            KeyCode::Home => self.cursor = self.line_start(),
            KeyCode::End => self.cursor = self.line_end(),
            KeyCode::Up | KeyCode::Down if self.menu().is_some() => {
                let count = self.all_items().map_or(0, |(_, items)| items.len());
                let current = self.menu_selected.min(count.saturating_sub(1));
                self.menu_selected = if key.code == KeyCode::Up {
                    current.checked_sub(1).unwrap_or(count.saturating_sub(1))
                } else if current + 1 >= count {
                    0
                } else {
                    current + 1
                };
            }
            KeyCode::Up => {
                if !self.move_line(true) {
                    self.recall(true);
                }
            }
            KeyCode::Down => {
                if !self.move_line(false) {
                    self.recall(false);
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
                } else if self.busy {
                    return self.queue();
                }
            }
            KeyCode::Enter if shift => self.insert("\n"),
            KeyCode::Enter if alt => {
                if self.busy {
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
        typed(&mut e, "fifth");
        assert_eq!(e.text(), "first\nsecond\nthird\n\nfifth");
        assert_eq!(
            e.handle(key(KeyCode::Enter)),
            Action::Submit("first\nsecond\nthird\n\nfifth".into())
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
        e.paste("\u{1b}[2J x\r\ny");
        assert_eq!(e.text(), "ello[2J x\ny");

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
}
