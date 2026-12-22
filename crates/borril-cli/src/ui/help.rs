//! The `/help` page: commands, keys and their descriptions in columns.

use crate::sanitize::{clean_line, truncate_width};
use crate::screen::{Line, Span};
use crate::theme::{Hue, Style};
use borril_runtime::{CommandInfo, CommandKind};
use unicode_width::UnicodeWidthStr;

fn wrap_hanging(
    lead: Vec<Span>,
    indent: usize,
    text: &str,
    cols: usize,
    style: Style,
) -> Vec<Line> {
    let cols = cols.max(1);
    let mut rows = Vec::new();
    let mut current = lead;
    let mut width: usize = current.iter().map(|s| s.text.width()).sum();
    let mut has_text = false;
    let mut first = true;
    for word in text.split_whitespace() {
        let w = word.width();
        if has_text && width + 1 + w > cols {
            rows.push(Line::styled(std::mem::take(&mut current)));
            current = if indent > 0 {
                vec![Span::new(" ".repeat(indent), Style::default())]
            } else {
                Vec::new()
            };
            width = indent.min(cols);
            has_text = false;
        }
        if !has_text && !first && width > indent {
            current.push(Span::new(" ", style));
            width += 1;
        }
        if has_text {
            current.push(Span::new(" ", style));
            width += 1;
        }
        current.push(Span::new(word, style));
        width += w;
        has_text = true;
        first = false;
    }
    if !current.is_empty() {
        rows.push(Line::styled(current));
    }
    rows
}

fn help_section(lines: &mut Vec<Line>, title: &str, commands: &mut Vec<&CommandInfo>, cols: usize) {
    if commands.is_empty() {
        return;
    }
    commands.sort_by(|a, b| a.name.cmp(&b.name));
    lines.push(Line::styled(vec![Span::new(
        title,
        Style::hue(Hue::Accent).bold(),
    )]));
    let accent = Style::hue(Hue::Accent).bold();
    let muted = Style::hue(Hue::Muted).dim();
    for command in commands {
        let name = if command.name == "exit" {
            "exit, quit".to_string()
        } else {
            clean_line(&command.name)
        };
        let hint = command
            .arg_hint
            .as_deref()
            .map(clean_line)
            .filter(|hint| !hint.trim().is_empty());
        let prefix_width = 3 + name.width() + hint.as_ref().map_or(0, |h| 1 + h.width());
        let wide = prefix_width > cols.saturating_sub(12).max(12);
        let mut lead = vec![Span::new("  /", muted), Span::new(name.clone(), accent)];
        if let Some(hint) = hint.filter(|_| !wide) {
            lead.push(Span::new(format!(" {hint}"), muted));
        }
        let description = clean_line(&command.description);
        let description = if command.name == "exit" {
            format!("{description} (also /quit)")
        } else {
            description
        };
        if wide {
            lines.push(Line::styled(lead));
            let description = if let Some(hint) = command.arg_hint.as_deref().map(clean_line) {
                format!("{} {description}", hint.trim())
            } else {
                description
            };
            lines.extend(wrap_hanging(
                vec![Span::new("    ", Style::default())],
                4,
                &description,
                cols,
                Style::default(),
            ));
        } else {
            let column = prefix_width
                .max(26)
                .min(cols.saturating_sub(16).max(prefix_width));
            let pad = column.saturating_sub(prefix_width).max(2);
            lead.push(Span::new(" ".repeat(pad), Style::default()));
            lines.extend(wrap_hanging(
                lead,
                column.min(cols.saturating_sub(8)),
                &description,
                cols,
                Style::default(),
            ));
        }
    }
    lines.push(Line::blank());
}

/// Builds the `/help` page for `commands` in at most `cols` columns.
pub(super) fn help_lines(commands: &[CommandInfo], cols: usize) -> Vec<Line> {
    let mut lines = Vec::new();
    let mut core: Vec<&CommandInfo> = commands
        .iter()
        .filter(|c| matches!(c.kind, CommandKind::Ui | CommandKind::Session))
        .collect();
    let mut agent: Vec<&CommandInfo> = commands
        .iter()
        .filter(|c| !matches!(c.kind, CommandKind::Ui | CommandKind::Session))
        .collect();
    help_section(&mut lines, "Commands", &mut core, cols);
    help_section(&mut lines, "Agent commands", &mut agent, cols);

    lines.push(Line::styled(vec![Span::new(
        "Keys",
        Style::hue(Hue::Accent).bold(),
    )]));
    let keys = [
        ("Enter", "Send; steer the running turn"),
        (
            "Shift+Enter, Ctrl+J",
            "New line (a trailing \\ also continues the line)",
        ),
        (
            "Alt+Enter",
            "New line when idle; queue after the running turn",
        ),
        (
            "Tab",
            "Complete the selected menu choice; queue when busy with no menu",
        ),
        ("Esc", "Interrupt, close a menu, or decline a question"),
        ("Ctrl+C", "Interrupt; clear the input; press twice to exit"),
        ("Ctrl+D", "Exit when the input is empty"),
        ("Ctrl+G", "Edit the input in $VISUAL or $EDITOR"),
        ("Ctrl+O", "Expand the latest tool output"),
        ("Ctrl+Z / Ctrl+Y", "Undo / redo the input"),
        ("Ctrl+L", "Clear the screen"),
        ("↑/↓, Ctrl+P/N", "Move lines; recall earlier messages"),
        ("PgUp/PgDn, wheel", "Scroll the conversation"),
        ("Ctrl+Home/End", "Go to the start; follow the end"),
        ("Drag", "Select and copy; Shift+drag for the terminal's own"),
        ("/, @", "Command menu; attach or complete a project file"),
        (">>", "Queue the message for after the running turn"),
    ];
    let key_width = keys
        .iter()
        .map(|(k, _)| k.width())
        .max()
        .unwrap_or(0)
        .min(20);
    let accent = Style::hue(Hue::Accent).bold();
    let muted = Style::hue(Hue::Muted).dim();
    for (key, description) in keys {
        let key = clean_line(key);
        let column = (key_width + 4).min(cols.saturating_sub(20).max(key.width() + 3));
        let pad = column.saturating_sub(2 + key.width()).max(2);
        let lead = vec![
            Span::new("  ", Style::default()),
            Span::new(key, accent),
            Span::new(" ".repeat(pad), Style::default()),
        ];
        lines.extend(wrap_hanging(
            lead,
            column.min(cols.saturating_sub(8)),
            description,
            cols,
            Style::default(),
        ));
    }
    lines.push(Line::blank());
    lines.extend(wrap_hanging(
        vec![Span::new("Tip: ", muted)],
        5,
        "type / for commands, @ for files, and /theme to change the colours.",
        cols,
        Style::default(),
    ));
    lines
        .into_iter()
        .map(|line| {
            if line.text.width() > cols {
                let style = line
                    .spans
                    .first()
                    .map_or(Style::default(), |span| span.style);
                Line::styled(vec![Span::new(truncate_width(&line.text, cols), style)])
            } else {
                line
            }
        })
        .collect()
}
