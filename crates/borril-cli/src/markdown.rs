//! Markdown rendered for the terminal as it streams.
//!
//! The renderer consumes whole lines only. A block of prose is kept until it ends and then
//! rendered with pulldown-cmark; a code block is highlighted line by line as each arrives.
//! Because nothing depends on where the text was split, feeding it in pieces renders exactly
//! what feeding it whole does, and the unfinished block is shown by [`Markdown::preview`].

use crate::graphemes::width;
use crate::highlight::{CodeState, Highlighter};
use crate::sanitize::clean;
use crate::screen::{Line, Span};
use crate::theme::{Hue, Style};
use pulldown_cmark::{
    BrokenLink, CowStr, Event, HeadingLevel, LinkType, Options, Parser, Tag, TagEnd,
};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

const RULE_WIDTH: usize = 40;

struct Fence {
    marker: char,
    len: usize,
    indent: usize,
    code: Option<CodeState>,
    diff: Option<Vec<String>>,
}

/// Renders a stream of Markdown text into terminal lines.
pub struct Markdown {
    highlighter: Option<Arc<Highlighter>>,
    partial: String,
    block: Vec<String>,
    fence: Option<Fence>,
    held_blank: bool,
    blank_pending: bool,
    started: bool,
    defs: HashMap<String, String>,
    held: Vec<Held>,
    preview_cache: RefCell<Option<Vec<Line>>>,
}

enum Held {
    Lines(Vec<Line>),
    Block { text: String, blank: bool },
}

struct Rendered {
    lines: Vec<Line>,
    defs: Vec<(String, String)>,
    unresolved: bool,
}

fn label_key(label: &str) -> String {
    label
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn fence_open(line: &str) -> Option<(char, usize, usize, String)> {
    let trimmed = line.trim_start_matches(' ');
    let indent = line.len() - trimmed.len();
    let marker = trimmed.chars().next().filter(|c| *c == '`' || *c == '~')?;
    let len = trimmed.chars().take_while(|c| *c == marker).count();
    if len < 3 {
        return None;
    }
    let info = trimmed[len..].trim();
    if marker == '`' && info.contains('`') {
        return None;
    }
    let lang = info.split_whitespace().next().unwrap_or("").to_lowercase();
    Some((marker, len, indent, lang))
}

fn closes(fence: &Fence, line: &str) -> bool {
    let trimmed = line.trim_start_matches(' ');
    let len = trimmed.chars().take_while(|c| *c == fence.marker).count();
    len >= fence.len && trimmed[len * fence.marker.len_utf8()..].trim().is_empty()
}

fn is_heading(line: &str) -> bool {
    let trimmed = line.trim_start_matches(' ');
    if line.len() - trimmed.len() > 3 {
        return false;
    }
    let hashes = trimmed.chars().take_while(|c| *c == '#').count();
    (1..=6).contains(&hashes) && trimmed[hashes..].chars().next().is_none_or(|c| c == ' ')
}

fn is_list_item(line: &str) -> bool {
    let trimmed = line.trim_start_matches(' ');
    if line.len() - trimmed.len() > 3 {
        return false;
    }
    let after_marker = match trimmed.chars().next() {
        Some('-' | '*' | '+') => &trimmed[1..],
        Some(c) if c.is_ascii_digit() => {
            let digits = trimmed.chars().take_while(char::is_ascii_digit).count();
            match trimmed[digits..].strip_prefix(['.', ')']) {
                Some(rest) if digits <= 9 => rest,
                _ => return false,
            }
        }
        _ => return false,
    };
    after_marker.is_empty() || after_marker.starts_with([' ', '\t'])
}

fn continues_item(line: &str) -> bool {
    line.starts_with("  ") || line.starts_with('\t')
}

impl Markdown {
    /// Starts a stream; code is highlighted when a highlighter is given.
    pub fn new(highlighter: Option<Arc<Highlighter>>) -> Self {
        Self {
            highlighter,
            partial: String::new(),
            block: Vec::new(),
            fence: None,
            held_blank: false,
            blank_pending: false,
            started: false,
            defs: HashMap::new(),
            held: Vec::new(),
            preview_cache: RefCell::new(None),
        }
    }

    /// Whether nothing has been fed since the last [`Markdown::finish`].
    pub fn is_empty(&self) -> bool {
        !self.started && self.partial.is_empty() && self.block.is_empty()
    }

    /// Feeds more text and returns the lines it completed.
    pub fn push(&mut self, text: &str) -> Vec<Line> {
        *self.preview_cache.get_mut() = None;
        self.partial.push_str(text);
        let mut out = Vec::new();
        while let Some(pos) = self.partial.find('\n') {
            let line = clean(&self.partial[..pos]);
            self.partial.drain(..=pos);
            self.line(&line, &mut out);
        }
        out
    }

    /// Ends the stream and returns the lines still held back.
    pub fn finish(&mut self) -> Vec<Line> {
        *self.preview_cache.get_mut() = None;
        let mut out = Vec::new();
        if !self.partial.is_empty() {
            let line = clean(&std::mem::take(&mut self.partial));
            self.line(&line, &mut out);
        }
        self.flush_block(&mut out);
        if let Some(fence) = self.fence.take()
            && let Some(diff) = fence.diff
        {
            let rendered = crate::diff::render(&diff.join("\n"), usize::MAX);
            self.emit(&mut out, rendered);
        }
        self.release(&mut out, true);
        self.held_blank = false;
        self.blank_pending = false;
        self.started = false;
        self.defs.clear();
        out
    }

    /// Renders the whole of `text` at once.
    pub fn render(text: &str, highlighter: Option<Arc<Highlighter>>) -> Vec<Line> {
        let mut md = Self::new(highlighter);
        let mut lines = md.push(text);
        lines.extend(md.finish());
        lines
    }

    /// The lines the unfinished block would render as now.
    pub fn preview(&self) -> Vec<Line> {
        let cached = {
            let cache = self.preview_cache.borrow();
            (*cache).clone()
        };
        if let Some(lines) = cached {
            return lines;
        }
        let lines = self.preview_lines();
        *self.preview_cache.borrow_mut() = Some(lines.clone());
        lines
    }

    fn preview_lines(&self) -> Vec<Line> {
        let mut shown = Vec::new();
        for held in &self.held {
            match held {
                Held::Lines(lines) => shown.extend(lines.iter().cloned()),
                Held::Block { text, blank } => {
                    if *blank {
                        shown.push(Line::blank());
                    }
                    shown.extend(render_with(text, &self.defs).lines);
                }
            }
        }
        shown.extend(self.pending_lines());
        shown
    }

    fn pending_lines(&self) -> Vec<Line> {
        let render = |text: &str| render_with(text, &self.defs).lines;
        let partial = clean(&self.partial);
        if let Some(fence) = &self.fence {
            if let Some(diff) = &fence.diff {
                let mut lines = diff.clone();
                if !partial.is_empty() {
                    let strip = partial.len() - partial.trim_start_matches(' ').len();
                    lines.push(partial[strip.min(fence.indent)..].to_string());
                }
                if lines.is_empty() {
                    return Vec::new();
                }
                return crate::diff::render(&lines.join("\n"), usize::MAX);
            }
            if partial.is_empty() {
                return Vec::new();
            }
            let mut code = fence.code.clone();
            return vec![self.code_line(&mut code, fence.indent, &partial)];
        }
        let mut lines: Vec<&str> = self.block.iter().map(String::as_str).collect();
        if self.held_blank && !partial.trim().is_empty() && !continues_item(&partial) {
            let mut shown = render(&lines.join("\n"));
            shown.push(Line::blank());
            shown.extend(render(&partial));
            return shown;
        }
        if !partial.trim().is_empty() && (!self.held_blank || continues_item(&partial)) {
            if self.held_blank {
                lines.push("");
            }
            lines.push(&partial);
        }
        if lines.is_empty() {
            return Vec::new();
        }
        render(&lines.join("\n"))
    }

    fn take_blank(&mut self) -> bool {
        let blank = self.blank_pending && self.started;
        self.blank_pending = false;
        self.started = true;
        blank
    }

    fn emit(&mut self, out: &mut Vec<Line>, lines: Vec<Line>) {
        if lines.is_empty() {
            return;
        }
        let mut chunk = Vec::with_capacity(lines.len() + 1);
        if self.take_blank() {
            chunk.push(Line::blank());
        }
        chunk.extend(lines);
        if self.held.is_empty() {
            out.extend(chunk);
        } else {
            self.held.push(Held::Lines(chunk));
        }
    }

    fn emit_block(&mut self, out: &mut Vec<Line>, text: String) {
        let rendered = render_with(&text, &self.defs);
        let learned = !rendered.defs.is_empty();
        for (label, dest) in rendered.defs {
            self.defs.entry(label).or_insert(dest);
        }
        if rendered.unresolved {
            let blank = self.take_blank();
            self.held.push(Held::Block { text, blank });
        } else {
            let mut lines = rendered.lines;
            if lines.is_empty() {
                lines = text
                    .lines()
                    .map(|l| Line::styled(vec![Span::new(l.trim(), Style::hue(Hue::Muted).dim())]))
                    .collect();
            }
            self.emit(out, lines);
        }
        if learned {
            self.release(out, false);
        }
    }

    fn release(&mut self, out: &mut Vec<Line>, force: bool) {
        while let Some(first) = self.held.first() {
            if let Held::Block { text, .. } = first
                && !force
                && render_with(text, &self.defs).unresolved
            {
                return;
            }
            match self.held.remove(0) {
                Held::Lines(lines) => out.extend(lines),
                Held::Block { text, blank } => {
                    if blank {
                        out.push(Line::blank());
                    }
                    out.extend(render_with(&text, &self.defs).lines);
                }
            }
        }
    }

    fn flush_block(&mut self, out: &mut Vec<Line>) {
        if self.block.is_empty() {
            return;
        }
        let text = std::mem::take(&mut self.block).join("\n");
        self.emit_block(out, text);
    }

    fn code_line(&self, code: &mut Option<CodeState>, indent: usize, line: &str) -> Line {
        let strip = line.len() - line.trim_start_matches(' ').len();
        let line = &line[strip.min(indent)..];
        match (code, &self.highlighter) {
            (Some(state), Some(hl)) => Line::styled(hl.line(state, line)),
            _ => Line::styled(vec![Span::new(line, Style::default())]),
        }
    }

    fn line(&mut self, line: &str, out: &mut Vec<Line>) {
        if let Some(mut fence) = self.fence.take() {
            if closes(&fence, line) {
                if let Some(diff) = &fence.diff {
                    let rendered = crate::diff::render(&diff.join("\n"), usize::MAX);
                    self.emit(out, rendered);
                }
                let mark = Line::styled(vec![Span::new(line.trim(), Style::hue(Hue::Muted).dim())]);
                self.emit(out, vec![mark]);
                return;
            }
            let indent = fence.indent;
            if let Some(diff) = &mut fence.diff {
                let strip = line.len() - line.trim_start_matches(' ').len();
                diff.push(line[strip.min(indent)..].to_string());
                self.fence = Some(fence);
                return;
            }
            let rendered = self.code_line(&mut fence.code, indent, line);
            self.fence = Some(fence);
            self.emit(out, vec![rendered]);
            return;
        }
        if let Some((marker, len, indent, lang)) = fence_open(line) {
            self.release_blank(out);
            self.flush_block(out);
            let is_diff = lang == "diff";
            let code = if is_diff {
                None
            } else {
                self.highlighter.as_ref().and_then(|hl| hl.start(&lang))
            };
            self.fence = Some(Fence {
                marker,
                len,
                indent,
                code,
                diff: is_diff.then(Vec::new),
            });
            let mark = Line::styled(vec![Span::new(line.trim(), Style::hue(Hue::Muted).dim())]);
            self.emit(out, vec![mark]);
            return;
        }
        if line.trim().is_empty() {
            if self.block.iter().any(|l| is_list_item(l)) {
                self.held_blank = true;
            } else {
                self.flush_block(out);
                self.blank_pending = true;
            }
            return;
        }
        if is_heading(line) {
            self.release_blank(out);
            self.flush_block(out);
            let lines = render_with(line, &self.defs).lines;
            self.emit(out, lines);
            return;
        }
        if self.held_blank && continues_item(line) {
            self.held_blank = false;
            self.block.push(String::new());
        }
        self.release_blank(out);
        self.block.push(line.to_string());
    }

    fn release_blank(&mut self, out: &mut Vec<Line>) {
        if std::mem::take(&mut self.held_blank) {
            self.flush_block(out);
            self.blank_pending = true;
        }
    }
}

fn columns(spans: &[Span]) -> usize {
    spans.iter().map(|span| width(&span.text)).sum()
}

#[derive(Default)]
struct Table {
    rows: Vec<Vec<Vec<Span>>>,
    row: Vec<Vec<Span>>,
    cell: Vec<Span>,
    head: usize,
}

#[derive(Default)]
struct Writer {
    lines: Vec<Line>,
    current: Vec<Span>,
    bold: usize,
    italic: usize,
    strike: usize,
    heading: Option<HeadingLevel>,
    link: Option<(String, String)>,
    lists: Vec<Option<u64>>,
    items: Vec<usize>,
    marker: Option<String>,
    quote: usize,
    code: bool,
    table: Option<Table>,
}

impl Writer {
    fn style(&self) -> Style {
        let mut style = Style::default();
        if let Some(level) = self.heading {
            style = match level {
                HeadingLevel::H1 => Style::hue(Hue::Accent).bold().underline(),
                HeadingLevel::H2 => Style::hue(Hue::Accent).bold(),
                _ => Style::default().bold(),
            };
        }
        if self.link.is_some() {
            style = Style::hue(Hue::Link).underline();
        }
        if self.code {
            style = Style::hue(Hue::Code);
        }
        style.bold |= self.bold > 0;
        style.italic |= self.italic > 0;
        style.strike |= self.strike > 0;
        style
    }

    fn push(&mut self, text: &str, style: Style) {
        let text = clean(text).replace('\n', " ");
        if text.is_empty() {
            return;
        }
        if let Some((_, shown)) = &mut self.link {
            shown.push_str(&text);
        }
        let target = match &mut self.table {
            Some(table) => &mut table.cell,
            None => &mut self.current,
        };
        match target.last_mut() {
            Some(last) if last.style == style => last.text.push_str(&text),
            _ => target.push(Span::new(text, style)),
        }
    }

    fn text(&mut self, text: &str) {
        let style = self.style();
        let mut parts = text.split('\n').peekable();
        while let Some(part) = parts.next() {
            self.push(part, style);
            if parts.peek().is_some() && (self.code || self.table.is_none()) {
                self.newline(true);
            }
        }
    }

    fn newline(&mut self, force: bool) {
        if self.current.is_empty() && self.marker.is_none() && !force {
            return;
        }
        let (line, lead) = self.take_line();
        self.lines
            .push(if self.code { line } else { line.prose(lead) });
    }

    /// The current line and the width of what leads it: quote bars, indent and list marker.
    fn take_line(&mut self) -> (Line, usize) {
        let mut spans = Vec::new();
        if self.quote > 0 {
            spans.push(Span::new(
                "│ ".repeat(self.quote),
                Style::hue(Hue::Muted).dim(),
            ));
        }
        let outer: usize = match self.marker {
            Some(_) => self.items.iter().rev().skip(1).sum(),
            None => self.items.iter().sum(),
        };
        if outer > 0 {
            spans.push(Span::new(" ".repeat(outer), Style::default()));
        }
        if let Some(marker) = self.marker.take() {
            spans.push(Span::new(marker, Style::hue(Hue::Accent)));
        }
        let lead = columns(&spans);
        spans.append(&mut self.current);
        (Line::styled(spans), lead)
    }

    fn table_line(&mut self, spans: Vec<Span>) {
        self.current = spans;
        let (line, _) = self.take_line();
        self.lines.push(line);
    }

    fn table_end(&mut self) {
        let Some(table) = self.table.take() else {
            return;
        };
        let cells = table.rows.iter().map(Vec::len).max().unwrap_or(0);
        let mut widths = vec![0; cells];
        for row in &table.rows {
            for (width, cell) in widths.iter_mut().zip(row) {
                *width = (*width).max(columns(cell));
            }
        }
        let bar = Style::hue(Hue::Muted).dim();
        for (r, row) in table.rows.into_iter().enumerate() {
            let mut row = row.into_iter();
            let mut spans = Vec::new();
            for (i, w) in widths.iter().enumerate() {
                if i > 0 {
                    spans.push(Span::new(" │ ", bar));
                }
                let cell = row.next().unwrap_or_default();
                let pad = w - columns(&cell);
                for mut span in cell {
                    span.style.bold |= r < table.head;
                    spans.push(span);
                }
                if pad > 0 && i + 1 < widths.len() {
                    spans.push(Span::new(" ".repeat(pad), Style::default()));
                }
            }
            self.table_line(spans);
            if r + 1 == table.head {
                let rule: Vec<String> = widths.iter().map(|w| "─".repeat(*w)).collect();
                self.table_line(vec![Span::new(rule.join("─┼─"), bar)]);
            }
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Heading { level, .. } => {
                self.newline(false);
                self.heading = Some(level);
            }
            Tag::BlockQuote(_) => {
                self.newline(false);
                self.quote += 1;
            }
            Tag::CodeBlock(_) => {
                self.newline(false);
                self.code = true;
            }
            Tag::List(start) => {
                self.newline(false);
                self.lists.push(start);
            }
            Tag::Item => {
                self.newline(false);
                let marker = match self.lists.last_mut() {
                    Some(Some(n)) => {
                        let marker = format!("{n}. ");
                        *n += 1;
                        marker
                    }
                    _ => "• ".to_string(),
                };
                self.items.push(width(&marker));
                self.marker = Some(marker);
            }
            Tag::Emphasis => self.italic += 1,
            Tag::Strong => self.bold += 1,
            Tag::Strikethrough => self.strike += 1,
            Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. } => {
                self.link = Some((clean(&dest_url).replace('\n', ""), String::new()));
            }
            Tag::Table(_) => {
                self.newline(false);
                self.table = Some(Table::default());
            }
            Tag::TableHead | Tag::TableRow | Tag::TableCell => {}
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => self.newline(false),
            TagEnd::Heading(_) => {
                self.newline(false);
                self.heading = None;
            }
            TagEnd::BlockQuote(_) => {
                self.newline(false);
                self.quote = self.quote.saturating_sub(1);
            }
            TagEnd::CodeBlock => {
                self.newline(false);
                self.code = false;
            }
            TagEnd::List(_) => {
                self.newline(false);
                self.lists.pop();
            }
            TagEnd::Item => {
                self.newline(false);
                self.items.pop();
            }
            TagEnd::Emphasis => self.italic = self.italic.saturating_sub(1),
            TagEnd::Strong => self.bold = self.bold.saturating_sub(1),
            TagEnd::Strikethrough => self.strike = self.strike.saturating_sub(1),
            TagEnd::Link | TagEnd::Image => {
                if let Some((url, shown)) = self.link.take()
                    && !url.is_empty()
                    && url != shown
                {
                    self.push(&format!(" ({url})"), Style::hue(Hue::Muted).dim());
                }
            }
            TagEnd::TableCell => {
                if let Some(table) = &mut self.table {
                    let cell = std::mem::take(&mut table.cell);
                    table.row.push(cell);
                }
            }
            TagEnd::TableHead | TagEnd::TableRow => {
                if let Some(table) = &mut self.table {
                    let row = std::mem::take(&mut table.row);
                    table.rows.push(row);
                    if tag == TagEnd::TableHead {
                        table.head = table.rows.len();
                    }
                }
            }
            TagEnd::Table => self.table_end(),
            _ => {}
        }
    }
}

fn render_with(text: &str, known: &HashMap<String, String>) -> Rendered {
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let mut unresolved = false;
    let parser = Parser::new_with_broken_link_callback(
        text,
        options,
        Some(
            |link: BrokenLink<'_>| match known.get(&label_key(&link.reference)) {
                Some(dest) => Some((CowStr::from(dest.clone()), CowStr::from(""))),
                None => {
                    unresolved |=
                        matches!(link.link_type, LinkType::Reference | LinkType::Collapsed);
                    None
                }
            },
        ),
    );
    let defs: Vec<(String, String)> = parser
        .reference_definitions()
        .iter()
        .map(|(label, def)| (label_key(label), def.dest.to_string()))
        .collect();
    let mut w = Writer::default();
    for event in parser {
        match event {
            Event::Start(tag) => w.start(tag),
            Event::End(tag) => w.end(tag),
            Event::Text(text) => w.text(&text),
            Event::Code(code) => w.push(&code, Style::hue(Hue::Code)),
            Event::Html(html) | Event::InlineHtml(html) => w.text(html.trim_end_matches('\n')),
            Event::SoftBreak | Event::HardBreak => w.newline(true),
            Event::Rule => {
                w.newline(false);
                w.current = vec![Span::new("─".repeat(RULE_WIDTH), Style::hue(Hue::Muted))];
                w.newline(true);
            }
            Event::TaskListMarker(done) => {
                let (marker, hue) = if done {
                    ("[x] ", Hue::Success)
                } else {
                    ("[ ] ", Hue::Muted)
                };
                w.push(marker, Style::hue(hue))
            }
            Event::FootnoteReference(name) => w.push(&format!("[{name}]"), Style::default()),
            Event::InlineMath(m) | Event::DisplayMath(m) => w.push(&m, Style::hue(Hue::Code)),
        }
    }
    w.newline(false);
    Rendered {
        lines: w.lines,
        defs,
        unresolved,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::screen::Flow;

    const DOC: &str = concat!(
        "# Title\r\n",
        "Some *emphasis*, **bold**, `code` and [a link](https://example.com/x).\n",
        "Second line of the paragraph.\n",
        "\n",
        "- one\n",
        "- two with `code`\n",
        "  - nested\n",
        "\n",
        "3. third\n",
        "4. fourth\n",
        "\n",
        "> quoted *text*\n",
        "\n",
        "| name | value |\n",
        "|------|------:|\n",
        "| a    | 1     |\n",
        "| bee  | 22    |\n",
        "\n",
        "```rust\n",
        "fn main() {\n",
        "    println!(\"hi\");\n",
        "}\n",
        "```\n",
        "\n",
        "---\n",
        "\n",
        "- [x] done\n",
        "* list then fence:\n",
        "  ```\n",
        "  indented code\n",
        "  ```\n",
        "\n",
        "```python\n",
        "x = 1  # unclosed fence at the end\n",
    );

    fn texts(lines: &[Line]) -> Vec<String> {
        lines.iter().map(|l| l.text.clone()).collect()
    }

    fn streamed(text: &str, cuts: &[usize], hl: &Option<Arc<Highlighter>>) -> Vec<Line> {
        let mut md = Markdown::new(hl.clone());
        let mut lines = Vec::new();
        let mut at = 0;
        for &cut in cuts {
            lines.extend(md.push(&text[at..cut]));
            let _ = md.preview();
            at = cut;
        }
        lines.extend(md.push(&text[at..]));
        lines.extend(md.finish());
        lines
    }

    #[test]
    fn streaming_split_anywhere_renders_what_whole_text_does() {
        let hl = Some(Arc::new(Highlighter::new()));
        let whole = Markdown::render(DOC, hl.clone());
        let boundaries: Vec<usize> = (1..DOC.len())
            .filter(|i| DOC.is_char_boundary(*i))
            .collect();
        for &cut in &boundaries {
            assert_eq!(streamed(DOC, &[cut], &hl), whole, "split at {cut}");
        }
        assert_eq!(
            streamed(DOC, &boundaries, &hl),
            whole,
            "one character at a time"
        );
    }

    const LOOSE: &str = concat!(
        "1. First item\n",
        "\n",
        "    - nested after blank\n",
        "    - second nested\n",
        "\n",
        "2. Second item\n",
        "\n",
        "   Continued paragraph of item two.\n",
        "\n",
        "See the [guide][1].\n",
        "\n",
        "[1]: https://r.example\n",
    );

    #[test]
    fn loose_lists_keep_their_nesting_across_blank_lines() {
        let lines = Markdown::render(LOOSE, None);
        assert_eq!(
            texts(&lines),
            [
                "1. First item",
                "   • nested after blank",
                "   • second nested",
                "",
                "2. Second item",
                "   Continued paragraph of item two.",
                "",
                "See the guide (https://r.example).",
                "",
                "[1]: https://r.example",
            ]
        );
        let nested = lines
            .iter()
            .find(|l| l.text.contains("nested after"))
            .unwrap();
        assert!(nested.spans.iter().all(|s| s.style.hue != Hue::Code));
        let hl = Some(Arc::new(Highlighter::new()));
        let whole = Markdown::render(LOOSE, hl.clone());
        for cut in (1..LOOSE.len()).filter(|i| LOOSE.is_char_boundary(*i)) {
            assert_eq!(streamed(LOOSE, &[cut], &hl), whole, "split at {cut}");
        }
    }

    const REFS: &str = concat!(
        "[Docs]: https://d.example\n",
        "\n",
        "Read [docs][] and [Docs] first.\n",
        "\n",
        "Then the [API][api ref], *later*.\n",
        "\n",
        "## Notes\n",
        "\n",
        "[api   REF]: https://a.example\n",
        "\n",
        "Plain [x] stays and [y][nowhere] too.\n",
    );

    #[test]
    fn reference_links_resolve_across_the_message_even_when_defined_later() {
        let lines = Markdown::render(REFS, None);
        assert_eq!(
            texts(&lines),
            [
                "[Docs]: https://d.example",
                "",
                "Read docs (https://d.example) and Docs (https://d.example) first.",
                "",
                "Then the API (https://a.example), later.",
                "",
                "Notes",
                "",
                "[api   REF]: https://a.example",
                "",
                "Plain [x] stays and [y][nowhere] too.",
            ]
        );
        let hl = Some(Arc::new(Highlighter::new()));
        let whole = Markdown::render(REFS, hl.clone());
        for cut in (1..REFS.len()).filter(|i| REFS.is_char_boundary(*i)) {
            assert_eq!(streamed(REFS, &[cut], &hl), whole, "split at {cut}");
        }
        let mut md = Markdown::new(None);
        let mut out = md.push("Use [it][r].\n\nMore text.\n\n");
        assert!(out.is_empty(), "{:?}", texts(&out));
        assert_eq!(texts(&md.preview()), ["Use [it][r].", "", "More text."]);
        out.extend(md.push("[r]: https://r.example\n\n"));
        assert_eq!(
            texts(&out),
            [
                "Use it (https://r.example).",
                "",
                "More text.",
                "",
                "[r]: https://r.example"
            ]
        );
    }

    #[test]
    fn the_preview_shows_text_streaming_after_a_list() {
        let mut md = Markdown::new(None);
        assert!(md.push("- a\n\nNext par").is_empty());
        assert_eq!(texts(&md.preview()), ["• a", "", "Next par"]);
    }

    #[test]
    fn blocks_render_readably() {
        let lines = texts(&Markdown::render(DOC, None));
        let expected = [
            "Title",
            "Some emphasis, bold, code and a link (https://example.com/x).",
            "Second line of the paragraph.",
            "",
            "• one",
            "• two with code",
            "  • nested",
            "",
            "3. third",
            "4. fourth",
            "",
            "│ quoted text",
            "",
            "name │ value",
            "─────┼──────",
            "a    │ 1",
            "bee  │ 22",
            "",
            "```rust",
            "fn main() {",
            "    println!(\"hi\");",
            "}",
            "```",
            "",
            "────────────────────────────────────────",
            "",
            "• [x] done",
            "• list then fence:",
            "```",
            "indented code",
            "```",
            "",
            "```python",
            "x = 1  # unclosed fence at the end",
        ];
        assert_eq!(lines, expected);
    }

    #[test]
    fn prose_wraps_between_words_under_its_marker_and_code_stays_exact() {
        let text = "Words.\n\n- item\n  1. nested\n\n> quote\n\n`span` text\n\n\
                    | a |\n|---|\n| b |\n\n```\ncode\n```\n\n    indented\n";
        let flow_of = |text: &str| {
            let lines = Markdown::render(text, None);
            lines
                .into_iter()
                .map(|line| (line.text, line.flow))
                .collect::<HashMap<_, _>>()
        };
        let flows = flow_of(text);
        for (line, flow) in [
            ("Words.", Flow::Words { hang: 0 }),
            ("• item", Flow::Words { hang: 2 }),
            ("  1. nested", Flow::Words { hang: 5 }),
            ("│ quote", Flow::Words { hang: 2 }),
            ("span text", Flow::Words { hang: 0 }),
            ("a", Flow::Exact),
            ("b", Flow::Exact),
            ("code", Flow::Exact),
            ("indented", Flow::Exact),
        ] {
            assert_eq!(flows.get(line), Some(&flow), "{line}");
        }
    }

    #[test]
    fn styles_follow_the_markup() {
        let lines = Markdown::render("A **b** *c* `d` [e](https://f)", None);
        let spans = &lines[0].spans;
        let find = |t: &str| spans.iter().find(|s| s.text == t).unwrap().style;
        assert!(find("b").bold);
        assert!(find("c").italic);
        assert_eq!(find("d").hue, Hue::Code);
        assert_eq!(find("e").hue, Hue::Link);
        assert_eq!(find(" (https://f)").hue, Hue::Muted);
        let same = Markdown::render("<https://g.example>", None);
        assert_eq!(same[0].text, "https://g.example");
    }

    #[test]
    fn hostile_text_and_entities_never_carry_controls() {
        let hostile = "a\u{1b}[2Jb &#27;[31m &#x9b;2J &#x202e;rev &#7;\n\
[x](javascript:\u{1b}]0;t\u{7}) `\u{1b}[1m`\n\
```\u{1b}[31m\n\u{1b}]8;;http://evil\u{1b}\\code\n```\n";
        let hl = Some(Arc::new(Highlighter::new()));
        for line in Markdown::render(hostile, hl) {
            assert!(
                !line.text.chars().any(|c| c.is_control()
                    || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')),
                "{:?}",
                line.text
            );
        }
        let mut md = Markdown::new(None);
        let mut lines = md.push("x\u{1b}");
        lines.extend(md.push("[31my\n"));
        lines.extend(md.finish());
        assert_eq!(texts(&lines), ["xy"]);
    }

    #[test]
    fn the_preview_shows_the_unfinished_block() {
        let mut md = Markdown::new(None);
        assert!(md.push("Hello **wor").is_empty());
        assert_eq!(texts(&md.preview()), ["Hello **wor"]);
        assert!(md.push("ld**\nmore").is_empty());
        assert_eq!(texts(&md.preview()), ["Hello world", "more"]);
        assert_eq!(
            texts(&md.push("\n\n```sh\nls")),
            ["Hello world", "more", "", "```sh"]
        );
        assert_eq!(texts(&md.preview()), ["ls"]);
        assert_eq!(texts(&md.finish()), ["ls"]);
        assert!(md.is_empty());
    }

    #[test]
    fn preview_cache_stays_correct_as_the_block_changes() {
        let mut md = Markdown::new(None);
        assert!(md.preview().is_empty());
        assert!(md.preview_cache.borrow().is_some());
        assert!(md.push("Hello **wor").is_empty());
        assert!(md.preview_cache.borrow().is_none());
        let first = md.preview();
        assert_eq!(texts(&first), ["Hello **wor"]);
        assert_eq!(md.preview(), first);
        assert!(md.push("ld**\nmore").is_empty());
        assert!(md.preview_cache.borrow().is_none());
        let second = md.preview();
        assert_eq!(texts(&second), ["Hello world", "more"]);
        assert_eq!(texts(&md.finish()), ["Hello world", "more"]);
        assert!(md.preview_cache.borrow().is_none());
        assert!(md.preview().is_empty());
        assert!(md.is_empty());
    }

    #[test]
    fn headings_tasks_quotes_and_rules_keep_a_readable_hierarchy() {
        let lines = Markdown::render(
            "# One\n## Two\n### Three\n\n> quoted\n\n---\n\n- [x] done\n- [ ] todo\n",
            None,
        );
        let rule = "────────────────────────────────────────";
        assert_eq!(
            texts(&lines),
            [
                "One",
                "Two",
                "Three",
                "",
                "│ quoted",
                "",
                rule,
                "",
                "• [x] done",
                "• [ ] todo"
            ]
        );
        let span = |line: &str, text: &str| {
            lines
                .iter()
                .find(|l| l.text == line)
                .unwrap()
                .spans
                .iter()
                .find(|s| s.text == text)
                .unwrap()
                .style
        };
        assert_eq!(
            span("One", "One"),
            Style::hue(Hue::Accent).bold().underline()
        );
        assert_eq!(span("Two", "Two"), Style::hue(Hue::Accent).bold());
        assert_eq!(span("Three", "Three"), Style::default().bold());
        assert_eq!(span("│ quoted", "quoted").hue, Hue::Default);
        assert_eq!(span(rule, rule).hue, Hue::Muted);
        assert_eq!(span("• [x] done", "[x] ").hue, Hue::Success);
        assert_eq!(span("• [ ] todo", "[ ] ").hue, Hue::Muted);
    }

    #[test]
    fn unknown_and_missing_code_languages_use_the_default_hue() {
        let hl = Some(Arc::new(Highlighter::new()));
        let lines = Markdown::render("```nosuchlang\nplain\n```\n\n```\nbare\n```\n", hl);
        assert_eq!(
            texts(&lines),
            ["```nosuchlang", "plain", "```", "", "```", "bare", "```"]
        );
        for text in ["plain", "bare"] {
            let line = lines.iter().find(|l| l.text == text).unwrap();
            assert_eq!(line.spans.len(), 1);
            assert_eq!(line.spans[0].text, text);
            assert_eq!(line.spans[0].style, Style::default());
        }
        for fence in lines.iter().filter(|l| l.text.starts_with("```")) {
            assert_eq!(fence.spans[0].style, Style::hue(Hue::Muted).dim());
        }
    }

    #[test]
    fn diff_fences_colour_added_and_removed_lines() {
        let doc = "```diff\n@@ -1,2 +1,2 @@\n-old\n+new\n same\n```\n";
        let lines = Markdown::render(doc, None);
        assert_eq!(
            texts(&lines),
            ["```diff", "1 - old", "1 + new", "2   same", "```"]
        );
        assert_eq!(lines[1].spans[1].style.hue, Hue::Removed);
        assert_eq!(lines[2].spans[1].style.hue, Hue::Added);
        assert_eq!(lines[1].spans[2].style.back, crate::theme::Back::Removed);
        assert_eq!(lines[2].spans[2].style.back, crate::theme::Back::Added);
        assert_eq!(lines[3].spans[2].style, Style::default());
        assert_eq!(lines[0].spans[0].style, Style::hue(Hue::Muted).dim());
        assert_eq!(lines[4].spans[0].style, Style::hue(Hue::Muted).dim());
        assert_eq!(
            texts(&Markdown::render("```diff\n-old\n+new", None)),
            ["```diff", "- old", "+ new"]
        );
        let hl: Option<Arc<Highlighter>> = None;
        for cut in (1..doc.len()).filter(|i| doc.is_char_boundary(*i)) {
            assert_eq!(streamed(doc, &[cut], &hl), lines, "split at {cut}");
        }
    }

    #[test]
    fn diff_fence_preview_shows_its_pending_lines() {
        let mut md = Markdown::new(None);
        assert_eq!(
            texts(&md.push("```diff\n@@ -1 +1 @@\n-old\n+ne")),
            ["```diff"]
        );
        assert_eq!(texts(&md.preview()), ["1 - old", "1 + ne"]);
        assert_eq!(texts(&md.push("w\n```\n")), ["1 - old", "1 + new", "```"]);
        assert!(md.preview().is_empty());
    }
}
