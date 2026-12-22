//! Scrolling keys, the mouse, pastes, and the project files and notebook documents that `@`
//! and `%` complete.

use super::Ui;
use crate::mention;
use crate::screen::{Hit, Output};
use crate::tmux;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use std::io::Write;
use std::time::{Duration, Instant};

const DOUBLE_CLICK: Duration = Duration::from_millis(400);
const NOTE_SHOWN: Duration = Duration::from_millis(1_500);

/// How a key moves the transcript, when it is one of the scrolling keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ScrollKey {
    PageUp,
    PageDown,
    Top,
    Bottom,
}

pub(super) fn scroll_key(key: &KeyEvent) -> Option<ScrollKey> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::PageUp => Some(ScrollKey::PageUp),
        KeyCode::PageDown => Some(ScrollKey::PageDown),
        KeyCode::Home if ctrl => Some(ScrollKey::Top),
        KeyCode::End if ctrl => Some(ScrollKey::Bottom),
        _ => None,
    }
}

impl<W: Write> Ui<W> {
    pub(super) fn on_scroll_key(&mut self, key: ScrollKey) {
        match key {
            ScrollKey::PageUp => self.screen.page(false),
            ScrollKey::PageDown => self.screen.page(true),
            ScrollKey::Top => self.screen.scroll_to_top(),
            ScrollKey::Bottom => self.screen.follow(),
        }
    }

    /// Handles the mouse, and returns whether there may be something to draw.
    ///
    /// A selection being dragged keeps the mouse until the button is released, wherever the
    /// pointer goes; otherwise the menu takes what happens over it, and a click in the input
    /// box moves its cursor.
    pub(super) fn on_mouse(&mut self, mouse: MouseEvent) -> std::io::Result<bool> {
        if self.opts.output == Output::Plain {
            return Ok(false);
        }
        let selecting = self.screen.selecting();
        let hit = self.screen.hit(mouse.row);
        match (mouse.kind, hit) {
            (MouseEventKind::Drag(MouseButton::Left), _) if selecting => {
                self.screen.select_extend(mouse.column, mouse.row);
            }
            (MouseEventKind::Up(MouseButton::Left), _) if selecting => self.copy_selection()?,
            (kind, Hit::Menu(row)) => return Ok(self.on_menu_mouse(kind, row)),
            (MouseEventKind::ScrollUp, _) => self.screen.wheel(false),
            (MouseEventKind::ScrollDown, _) => self.screen.wheel(true),
            (MouseEventKind::Down(MouseButton::Left), Hit::Transcript) => {
                let word = self.is_double_click(mouse.column, mouse.row);
                self.screen.select_start(mouse.column, mouse.row, word);
            }
            (MouseEventKind::Down(button), _) => {
                if selecting {
                    self.screen.clear_selection();
                }
                let clicked = (button == MouseButton::Left)
                    .then(|| self.screen.input_at(mouse.column, mouse.row))
                    .flatten();
                if let Some(at) = clicked {
                    self.editor.click(at);
                }
                return Ok(selecting || clicked.is_some());
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn is_double_click(&mut self, col: u16, row: u16) -> bool {
        let now = Instant::now();
        let again = self.last_click.take().is_some_and(|(at, c, r)| {
            (c, r) == (col, row) && now.duration_since(at) < DOUBLE_CLICK
        });
        self.last_click = (!again).then_some((now, col, row));
        again
    }

    fn copy_selection(&mut self) -> std::io::Result<()> {
        let Some(text) = self.screen.selected_text() else {
            return Ok(());
        };
        if !(self.opts.tmux && tmux::copy(&text).unwrap_or(false)) {
            self.screen.copy(&text)?;
        }
        self.note = Some(("copied", Instant::now() + NOTE_SHOWN));
        Ok(())
    }

    fn on_menu_mouse(&mut self, kind: MouseEventKind, row: usize) -> bool {
        match kind {
            MouseEventKind::Moved | MouseEventKind::Drag(MouseButton::Left) => {
                let selected = self.editor.menu().map(|menu| menu.selected);
                selected != Some(row) && self.editor.select_menu_row(row)
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let accepted = self.editor.accept_menu_row(row);
                if accepted {
                    self.sync_completions();
                }
                accepted
            }
            MouseEventKind::ScrollDown => self.editor.scroll_menu(true),
            MouseEventKind::ScrollUp => self.editor.scroll_menu(false),
            _ => false,
        }
    }

    pub(super) fn on_paste(&mut self, text: &str) {
        self.editor.paste(text);
        self.sync_completions();
        self.list_mentions();
    }

    /// Lists what the mention being typed completes from: files after `@`, notebook documents
    /// after `%`.
    pub(super) fn list_mentions(&mut self) {
        self.list_files();
        self.list_notes();
    }

    pub(super) fn notes_listed(&mut self, notes: Vec<String>) {
        self.listing_notes = false;
        self.editor.set_notes(notes);
    }

    fn list_notes(&mut self) {
        if self.listing_notes || !self.editor.wants_notes() {
            return;
        }
        let Some(session) = self.session.clone() else {
            return;
        };
        self.listing_notes = true;
        let notes = self.notes.clone();
        tokio::spawn(async move {
            let entries = session.notebook_list(None).await.unwrap_or_default();
            let _ = notes.send(entries.into_iter().map(|entry| entry.path).collect());
        });
    }

    pub(super) fn files_listed(&mut self, files: Vec<String>) {
        self.listing_files = false;
        self.editor.set_files(files);
    }

    fn list_files(&mut self) {
        if self.listing_files || !self.editor.wants_files() {
            return;
        }
        self.listing_files = true;
        let files = self.files.clone();
        tokio::task::spawn_blocking(move || {
            let root = std::env::current_dir().unwrap_or_default();
            let _ = files.send(mention::list_files(&root, mention::MAX_FILES));
        });
    }
}
