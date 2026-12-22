//! The `/help` page: commands, keys and their descriptions in columns.

use crate::graphemes::width;
use crate::sanitize::{clean_line, truncate_width};
use crate::screen::{Line, Span};
use crate::theme::{Hue, Style};
use borril_runtime::{CommandInfo, CommandKind};

const TITLE: Style = Style::hue(Hue::Accent).bold();
const MUTED: Style = Style::hue(Hue::Muted).dim();
const COMMAND_COLUMN: usize = 26;

const KEYS: [(&str, &str); 17] = [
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
    (
        "Drag, double click",
        "Copy text, a word; Shift+drag for the terminal's own selection",
    ),
    ("/, @", "Command menu; attach or complete a project file"),
    (">>", "Queue the message for after the running turn"),
];

/// Sets `text` after `lead`, with the rows after the first indented by `indent` columns.
fn hanging(lead: Vec<Span>, indent: usize, text: &str, cols: usize) -> Vec<Line> {
    let mut rows = Vec::new();
    let mut row = lead;
    let mut taken: usize = row.iter().map(|span| width(&span.text)).sum();
    let mut has_text = false;
    for word in text.split_whitespace() {
        let word_width = width(word);
        if has_text && taken + 1 + word_width > cols {
            rows.push(Line::styled(row));
            row = vec![Span::new(" ".repeat(indent), Style::default())];
            taken = indent;
        } else if has_text {
            row.push(Span::new(" ", Style::default()));
            taken += 1;
        }
        row.push(Span::new(word, Style::default()));
        taken += word_width;
        has_text = true;
    }
    rows.push(Line::styled(row));
    rows
}

fn command_lines(command: &CommandInfo, cols: usize) -> Vec<Line> {
    let mut name = clean_line(&command.name);
    let mut description = clean_line(&command.description);
    if name == "exit" {
        name.push_str(", quit");
        description.push_str(" (also /quit)");
    }
    let hint = command.arg_hint.as_deref().map(clean_line);
    let hint = hint.filter(|hint| !hint.trim().is_empty());
    let taken = 3 + width(&name) + hint.as_ref().map_or(0, |hint| 1 + width(hint));
    let mut lead = vec![Span::new("  /", MUTED), Span::new(name, TITLE)];
    if taken > cols.saturating_sub(12).max(12) {
        if let Some(hint) = hint {
            description = format!("{} {description}", hint.trim());
        }
        let indent = vec![Span::new("    ", Style::default())];
        let mut lines = vec![Line::styled(lead)];
        lines.extend(hanging(indent, 4, &description, cols));
        return lines;
    }
    if let Some(hint) = hint {
        lead.push(Span::new(format!(" {hint}"), MUTED));
    }
    let widest = cols.saturating_sub(16).max(taken);
    let column = COMMAND_COLUMN.clamp(taken, widest);
    let pad = (column - taken).max(2);
    lead.push(Span::new(" ".repeat(pad), Style::default()));
    let indent = column.min(cols.saturating_sub(8));
    hanging(lead, indent, &description, cols)
}

fn key_lines(key: &str, description: &str, cols: usize) -> Vec<Line> {
    let widest = KEYS.iter().map(|(key, _)| width(key)).max().unwrap_or(0);
    let taken = 2 + width(key);
    let column = (widest + 4).min(cols.saturating_sub(20).max(taken + 1));
    let pad = column.saturating_sub(taken).max(2);
    let lead = vec![
        Span::new("  ", Style::default()),
        Span::new(key, TITLE),
        Span::new(" ".repeat(pad), Style::default()),
    ];
    let indent = column.min(cols.saturating_sub(8));
    hanging(lead, indent, description, cols)
}

fn fit(line: Line, cols: usize) -> Line {
    if width(&line.text) <= cols {
        return line;
    }
    let style = line.spans.first().map_or(Style::default(), |s| s.style);
    Line::in_style(truncate_width(&line.text, cols), style)
}

/// The part of the `/help` page that lists `commands`, sorted by name: the terminal's own
/// first, then the agent's.
pub(super) fn command_help(commands: &[&CommandInfo], cols: usize) -> Vec<Line> {
    let (mut core, mut agent): (Vec<&CommandInfo>, Vec<&CommandInfo>) = commands
        .iter()
        .partition(|c| matches!(c.kind, CommandKind::Ui | CommandKind::Session));
    let mut lines = Vec::new();
    for (title, commands) in [("Commands", &mut core), ("Agent commands", &mut agent)] {
        if commands.is_empty() {
            continue;
        }
        commands.sort_by(|a, b| a.name.cmp(&b.name));
        lines.push(Line::in_style(title, TITLE));
        lines.extend(commands.iter().flat_map(|c| command_lines(c, cols)));
        lines.push(Line::blank());
    }
    lines.into_iter().map(|line| fit(line, cols)).collect()
}

/// Builds the `/help` page for `commands` in at most `cols` columns.
pub(super) fn help_lines(commands: &[CommandInfo], cols: usize) -> Vec<Line> {
    let mut lines = command_help(&commands.iter().collect::<Vec<_>>(), cols);
    lines.push(Line::in_style("Keys", TITLE));
    lines.extend(
        KEYS.iter()
            .flat_map(|(key, description)| key_lines(key, description, cols)),
    );
    lines.into_iter().map(|line| fit(line, cols)).collect()
}
