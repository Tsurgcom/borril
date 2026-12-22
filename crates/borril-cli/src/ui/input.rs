//! Scrolling keys, the mouse, pastes and the project files `@` completes.

use super::Ui;
use super::menu::hit_menu_row;
use crate::mention;
use crate::screen::{Hit, Output};
use crossterm::event::{MouseButton, MouseEventKind};
use std::io::Write;

/// How a key moves the transcript, when it is one of the scrolling keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ScrollKey {
    PageUp,
    PageDown,
    Top,
    Bottom,
}

pub(super) fn scroll_key(key: &crossterm::event::KeyEvent) -> Option<ScrollKey> {
    use crossterm::event::{KeyCode, KeyModifiers};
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

    pub(super) fn on_mouse(
        &mut self,
        mouse: crossterm::event::MouseEvent,
    ) -> std::io::Result<bool> {
        if self.opts.output == Output::Plain {
            return Ok(false);
        }
        let hit = self.screen.hit(mouse.row);
        if let Hit::Menu(row) = hit {
            self.editor.set_menu_rows(self.menu_rows());
            if let Some(menu) = self.editor.menu() {
                let index = hit_menu_row(Some(row), menu.items.len());
                match mouse.kind {
                    MouseEventKind::Moved | MouseEventKind::Drag(MouseButton::Left) => {
                        return Ok(index.is_some_and(|i| self.editor.select_menu_row(i)));
                    }
                    MouseEventKind::Down(MouseButton::Left) => {
                        let Some(index) = index else {
                            return Ok(false);
                        };
                        let before = self.editor.text();
                        if !self.editor.accept_menu_row(index) {
                            return Ok(false);
                        }
                        if self.editor.text() != before {
                            self.sync_completions();
                        }
                        return Ok(true);
                    }
                    MouseEventKind::ScrollDown => return Ok(self.editor.scroll_menu(true)),
                    MouseEventKind::ScrollUp => return Ok(self.editor.scroll_menu(false)),
                    _ => return Ok(false),
                }
            }
        }
        match mouse.kind {
            MouseEventKind::ScrollUp => self.screen.wheel(false),
            MouseEventKind::ScrollDown => self.screen.wheel(true),
            MouseEventKind::Down(MouseButton::Left) if hit == Hit::Transcript => {
                self.screen.select_start(mouse.column, mouse.row);
            }
            MouseEventKind::Down(_) => self.screen.clear_selection(),
            MouseEventKind::Drag(MouseButton::Left) => {
                self.screen.select_extend(mouse.column, mouse.row);
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if let Some(text) = self.screen.selected_text() {
                    self.screen.copy(&text)?;
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    pub(super) fn on_paste(&mut self, text: &str) {
        let before = self.editor.text();
        self.editor.paste(text);
        if self.editor.text() != before {
            self.sync_completions();
        }
        self.list_files();
    }

    pub(super) fn files_listed(&mut self, files: Vec<String>) {
        self.listing_files = false;
        self.editor.set_files(files);
    }

    pub(super) fn list_files(&mut self) {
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
