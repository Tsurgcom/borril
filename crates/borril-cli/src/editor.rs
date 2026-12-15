use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

/// Typing this at the start of a line queues it as the next message instead of steering
/// the running turn.
pub const QUEUE_PREFIX: &str = ">>";

const MENU_ROWS: usize = 8;

/// A slash command as the `/` menu shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuItem {
    /// Name without the `/`.
    pub name: String,
    /// Placeholder for the arguments, if any.
    pub hint: Option<String>,
    /// One line for the menu.
    pub description: String,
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
    /// Ctrl-D on an empty line.
    Exit,
    /// Ctrl-L.
    ClearScreen,
}

/// A single-line editor with history and a `/` command menu, independent of the terminal.
#[derive(Debug, Default)]
pub struct Editor {
    buffer: Vec<char>,
    cursor: usize,
    history: Vec<String>,
    history_pos: Option<usize>,
    draft: Vec<char>,
    commands: Vec<MenuItem>,
    menu_selected: usize,
    menu_dismissed: bool,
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

    /// Returns the line being edited.
    pub fn text(&self) -> String {
        self.buffer.iter().collect()
    }

    /// Returns the cursor position, in characters.
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// Replaces the line and puts the cursor at its end.
    pub fn set_text(&mut self, text: &str) {
        self.buffer = text.chars().collect();
        self.cursor = self.buffer.len();
        self.menu_dismissed = false;
        self.menu_selected = 0;
    }

    /// Adds a line to the history that the arrow keys recall.
    pub fn remember(&mut self, line: &str) {
        if line.trim().is_empty() || self.history.last().map(String::as_str) == Some(line) {
            return;
        }
        self.history.push(line.to_string());
    }

    /// Returns the commands matching the typed `/` prefix and the selected row, when the
    /// menu is open.
    pub fn menu(&self) -> Option<(Vec<&MenuItem>, usize)> {
        if self.menu_dismissed || self.buffer.first() != Some(&'/') {
            return None;
        }
        if self.buffer[..self.cursor].iter().any(|c| c.is_whitespace())
            || self.buffer.contains(&'\n')
        {
            return None;
        }
        let token: String = self.buffer[1..]
            .iter()
            .take_while(|c| !c.is_whitespace())
            .collect();
        let items: Vec<&MenuItem> = self
            .commands
            .iter()
            .filter(|c| c.name.starts_with(&token))
            .collect();
        if items.is_empty() {
            return None;
        }
        let selected = self.menu_selected.min(items.len() - 1);
        let start = selected.saturating_sub(MENU_ROWS - 1);
        let shown = items.into_iter().skip(start).take(MENU_ROWS).collect();
        Some((shown, selected - start))
    }

    fn menu_choice(&self) -> Option<(String, bool)> {
        let (items, selected) = self.menu()?;
        let item = items.get(selected)?;
        let typed: String = self.buffer[1..]
            .iter()
            .take_while(|c| !c.is_whitespace())
            .collect();
        Some((item.name.clone(), typed == item.name))
    }

    fn accept_menu(&mut self, name: &str) {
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

    /// Inserts pasted text at the cursor.
    pub fn paste(&mut self, text: &str) {
        self.insert(&text.replace("\r\n", "\n"));
    }

    /// Applies a key press and returns what the interface should do.
    pub fn handle(&mut self, key: KeyEvent) -> Action {
        if key.kind == KeyEventKind::Release {
            return Action::None;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Char('c') if ctrl => return Action::Interrupt,
            KeyCode::Char('d') if ctrl => {
                if self.buffer.is_empty() {
                    return Action::Exit;
                }
                if self.cursor < self.buffer.len() {
                    self.buffer.remove(self.cursor);
                    self.edited();
                }
            }
            KeyCode::Char('l') if ctrl => return Action::ClearScreen,
            KeyCode::Char('a') if ctrl => self.cursor = 0,
            KeyCode::Char('e') if ctrl => self.cursor = self.buffer.len(),
            KeyCode::Char('b') if ctrl => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Char('f') if ctrl => self.cursor = (self.cursor + 1).min(self.buffer.len()),
            KeyCode::Char('u') if ctrl => {
                self.buffer.drain(..self.cursor);
                self.cursor = 0;
                self.edited();
            }
            KeyCode::Char('k') if ctrl => {
                self.buffer.truncate(self.cursor);
                self.edited();
            }
            KeyCode::Char('w') if ctrl => {
                let mut start = self.cursor;
                while start > 0 && self.buffer[start - 1].is_whitespace() {
                    start -= 1;
                }
                while start > 0 && !self.buffer[start - 1].is_whitespace() {
                    start -= 1;
                }
                self.buffer.drain(start..self.cursor);
                self.cursor = start;
                self.edited();
            }
            KeyCode::Char('j') if ctrl => self.insert("\n"),
            KeyCode::Char(c) if !ctrl => self.insert(&c.to_string()),
            KeyCode::Backspace => {
                if self.cursor > 0 {
                    self.cursor -= 1;
                    self.buffer.remove(self.cursor);
                    self.edited();
                }
            }
            KeyCode::Delete => {
                if self.cursor < self.buffer.len() {
                    self.buffer.remove(self.cursor);
                    self.edited();
                }
            }
            KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right => self.cursor = (self.cursor + 1).min(self.buffer.len()),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.buffer.len(),
            KeyCode::Up | KeyCode::Down if self.menu().is_some() => {
                let count = self
                    .commands
                    .iter()
                    .filter(|c| {
                        let token: String = self.buffer[1..]
                            .iter()
                            .take_while(|c| !c.is_whitespace())
                            .collect();
                        c.name.starts_with(&token)
                    })
                    .count();
                let current = self.menu_selected.min(count.saturating_sub(1));
                self.menu_selected = if key.code == KeyCode::Up {
                    current.checked_sub(1).unwrap_or(count.saturating_sub(1))
                } else if current + 1 >= count {
                    0
                } else {
                    current + 1
                };
            }
            KeyCode::Up => self.recall(true),
            KeyCode::Down => self.recall(false),
            KeyCode::Esc => self.menu_dismissed = true,
            KeyCode::Tab => {
                if let Some((name, _)) = self.menu_choice() {
                    self.accept_menu(&name);
                }
            }
            KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.insert("\n");
            }
            KeyCode::Enter => {
                if alt {
                    let line = self.take_line();
                    return if line.trim().is_empty() {
                        Action::None
                    } else {
                        Action::Queue(line)
                    };
                }
                if let Some((name, exact)) = self.menu_choice()
                    && !exact
                {
                    self.accept_menu(&name);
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
                return Action::Submit(line);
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

    #[test]
    fn slash_opens_a_filtered_menu_that_tab_and_enter_accept() {
        let mut e = editor();
        typed(&mut e, "/");
        assert_eq!(e.menu().unwrap().0.len(), 4);
        typed(&mut e, "co");
        let (items, selected) = e.menu().unwrap();
        assert_eq!(
            items.iter().map(|i| &i.name[..]).collect::<Vec<_>>(),
            ["commit", "compact"]
        );
        assert_eq!(selected, 0);
        e.handle(key(KeyCode::Down));
        assert_eq!(e.menu().unwrap().1, 1);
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
    fn escape_closes_the_menu_and_arrows_then_recall_history() {
        let mut e = editor();
        typed(&mut e, "first");
        e.handle(key(KeyCode::Enter));
        typed(&mut e, "/c");
        assert!(e.menu().is_some());
        e.handle(key(KeyCode::Esc));
        assert!(e.menu().is_none());
        e.handle(key(KeyCode::Up));
        assert_eq!(e.text(), "first");
        e.handle(key(KeyCode::Down));
        assert_eq!(e.text(), "/c");
        typed(&mut e, "x");
        assert!(e.menu().is_none());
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
    fn shift_enter_inserts_a_newline() {
        let mut e = editor();
        typed(&mut e, "first");
        assert_eq!(
            e.handle(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT)),
            Action::None
        );
        typed(&mut e, "second");
        assert_eq!(e.text(), "first\nsecond");
        assert_eq!(
            e.handle(key(KeyCode::Enter)),
            Action::Submit("first\nsecond".into())
        );
    }

    #[test]
    fn the_queue_prefix_and_alt_enter_queue_the_line() {
        let mut e = editor();
        typed(&mut e, ">> later please");
        assert_eq!(
            e.handle(key(KeyCode::Enter)),
            Action::Queue("later please".into())
        );
        typed(&mut e, "next");
        assert_eq!(
            e.handle(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT)),
            Action::Queue("next".into())
        );
        assert_eq!(e.handle(key(KeyCode::Enter)), Action::None);
    }

    #[test]
    fn editing_keys_move_and_delete() {
        let mut e = editor();
        typed(&mut e, "hello world");
        e.handle(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(e.text(), "hello ");
        e.handle(key(KeyCode::Home));
        e.handle(key(KeyCode::Delete));
        assert_eq!(e.text(), "ello ");
        e.handle(key(KeyCode::End));
        e.handle(key(KeyCode::Backspace));
        assert_eq!(e.text(), "ello");
        e.paste("\u{1b}[2J x\r\ny");
        assert_eq!(e.text(), "ello[2J x\ny");
        assert_eq!(
            e.handle(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Action::Interrupt
        );
        e.set_text("");
        assert_eq!(
            e.handle(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)),
            Action::Exit
        );
    }
}
