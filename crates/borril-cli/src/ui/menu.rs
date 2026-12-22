//! Draws the completion and selector menu.

use crate::editor::{Menu, MenuItem, MenuKind};
use crate::graphemes::width;
use crate::sanitize::{clean_line, truncate_width};
use crate::screen::{Block, Line, Span, Tone};
use crate::theme::{Hue, Style};

const MIN_DESCRIPTION_COLUMNS: usize = 8;

/// The menu's items, one line each, and the line of key hints that stays below them.
pub(super) fn menu_block(menu: &Menu, cols: usize) -> Block {
    let cols = cols.max(1);
    let mut lines: Vec<Line> = menu
        .items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let line = item_line(menu, item, index == menu.selected, cols);
            if width(&line.text) > cols {
                Line::new(truncate_width(&line.text, cols), Tone::Plain)
            } else {
                line
            }
        })
        .collect();
    let footer = if menu.total > menu.items.len() {
        let position = menu.offset + menu.selected + 1;
        let total = menu.total;
        format!("{position}/{total} · ↑↓ move · Tab complete · Enter select · Esc")
    } else {
        "↑↓ move · Tab complete · Enter select · Esc close".to_string()
    };
    lines.push(Line::new(truncate_width(&footer, cols), Tone::Dim));
    Block {
        focus: (!menu.items.is_empty()).then_some(menu.selected),
        keep: Some(lines.len() - 1),
        lines,
    }
}

fn item_line(menu: &Menu, item: &MenuItem, selected: bool, cols: usize) -> Line {
    let accent = Style::hue(Hue::Accent);
    let muted = Style::hue(Hue::Muted).dim();
    let (marker, name_style, description_style) = if selected {
        (Span::new("▸ ", accent), accent.bold(), Style::default())
    } else {
        (Span::new("  ", muted), Style::default().bold(), muted)
    };
    let name = clean_line(&item.name);
    if matches!(menu.kind, MenuKind::File | MenuKind::Note) {
        let file = name.rfind('/').map_or(0, |slash| slash + 1);
        let root = if menu.kind == MenuKind::Note {
            "%/"
        } else {
            ""
        };
        return Line::styled(vec![
            marker,
            Span::new(format!("{root}{}", &name[..file]), muted),
            Span::new(&name[file..], name_style),
        ]);
    }
    let slash = if menu.kind == MenuKind::Command {
        "/"
    } else {
        ""
    };
    let padded = |text: &str, column: usize| " ".repeat(column.saturating_sub(width(text)) + 2);
    let mut spans = vec![
        marker,
        Span::new(format!("{slash}{name}"), name_style),
        Span::new(padded(&name, menu.name_width), Style::default()),
    ];
    if menu.hint_width > 0 {
        let hint = item.hint.as_deref().map(clean_line).unwrap_or_default();
        let padding = padded(&hint, menu.hint_width);
        spans.push(Span::new(hint, muted));
        spans.push(Span::new(padding, Style::default()));
    }
    let used: usize = spans.iter().map(|span| width(&span.text)).sum();
    let room = cols.saturating_sub(used);
    let description = clean_line(&item.description);
    if room >= MIN_DESCRIPTION_COLUMNS && !description.is_empty() {
        spans.push(Span::new(
            truncate_width(&description, room),
            description_style,
        ));
    }
    Line::styled(spans)
}
