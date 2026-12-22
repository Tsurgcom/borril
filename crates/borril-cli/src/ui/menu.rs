//! Draws the completion and selector menu, and finds which item a menu row shows.

use crate::editor::MenuKind;
use crate::sanitize::{clean_line, truncate_width};
use crate::screen::{Line, Span, Tone};
use crate::theme::{Hue, Style};
use unicode_width::UnicodeWidthStr;

pub(super) fn hit_menu_row(below_row: Option<usize>, item_count: usize) -> Option<usize> {
    below_row.filter(|row| *row < item_count)
}

pub(super) fn menu_lines(menu: &crate::editor::Menu, cols: usize) -> Vec<Line> {
    let width = cols.max(1);
    let accent = Style::hue(Hue::Accent);
    let muted = Style::hue(Hue::Muted).dim();
    let name_width = menu.name_width;
    let hint_width = menu.hint_width;
    let mut lines = Vec::new();
    for (i, item) in menu.items.iter().enumerate() {
        let selected = i == menu.selected;
        let marker = if selected { "▸ " } else { "  " };
        let mut spans = vec![Span::new(marker, if selected { accent } else { muted })];
        match menu.kind {
            MenuKind::Command | MenuKind::Argument => {
                let name = clean_line(&item.name);
                let is_command = menu.kind == MenuKind::Command;
                let label = if is_command {
                    format!("/{name}")
                } else {
                    name.clone()
                };
                spans.push(Span::new(
                    label,
                    if selected {
                        accent.bold()
                    } else {
                        Style::default().bold()
                    },
                ));
                let pad = name_width.saturating_sub(name.width()) + 2;
                let mut used = 2 + usize::from(is_command) + name.width() + pad;
                spans.push(Span::new(" ".repeat(pad), Style::default()));
                if hint_width > 0 {
                    let hint = item.hint.as_deref().map(clean_line).unwrap_or_default();
                    spans.push(Span::new(hint.clone(), muted));
                    spans.push(Span::new(
                        " ".repeat(hint_width.saturating_sub(hint.width()) + 2),
                        Style::default(),
                    ));
                    used += hint_width + 2;
                }
                let desc = clean_line(&item.description);
                let room = width.saturating_sub(used);
                if room >= 8 && !desc.is_empty() {
                    spans.push(Span::new(
                        truncate_width(&desc, room),
                        if selected { Style::default() } else { muted },
                    ));
                }
            }
            MenuKind::File => {
                let path = clean_line(&item.name);
                if let Some((dir, file)) = path.rsplit_once('/') {
                    spans.push(Span::new(format!("{dir}/"), muted));
                    spans.push(Span::new(
                        file.to_string(),
                        if selected {
                            accent.bold()
                        } else {
                            Style::default().bold()
                        },
                    ));
                } else {
                    spans.push(Span::new(
                        path,
                        if selected {
                            accent.bold()
                        } else {
                            Style::default().bold()
                        },
                    ));
                }
            }
        }
        let line = Line::styled(spans);
        if line.text.width() > width {
            lines.push(Line::new(truncate_width(&line.text, width), Tone::Plain));
        } else {
            lines.push(line);
        }
    }
    let position = menu.offset + menu.selected + 1;
    let footer = if menu.total > menu.items.len() {
        format!(
            "{position}/{} · ↑↓ move · Tab complete · Enter select · Esc",
            menu.total
        )
    } else {
        "↑↓ move · Tab complete · Enter select · Esc close".to_string()
    };
    lines.push(Line::new(truncate_width(&footer, width), Tone::Dim));
    lines
}
