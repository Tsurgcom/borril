//! Markdown rendered for the terminal as it streams.
//!
//! The renderer consumes whole lines only. A block of prose is kept until it ends and then
//! rendered with pulldown-cmark; a code block is highlighted line by line as each arrives.
//! Because nothing depends on where the text was split, feeding it in pieces renders exactly
//! what feeding it whole does, and the unfinished block is shown by [`Markdown::preview`].

use crate::highlight::{CodeState, Highlighter};
use crate::sanitize::clean;
use crate::screen::{Line, Span};
use crate::theme::{Hue, Style};
use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use std::sync::Arc;
use unicode_width::UnicodeWidthStr;

const RULE_WIDTH: usize = 40;

struct Fence {
    marker: char,
    len: usize,
    indent: usize,
    code: Option<CodeState>,
}

/// Renders a stream of Markdown text into terminal lines.
pub struct Markdown {
    highlighter: Option<Arc<Highlighter>>,
    partial: String,
    block: Vec<String>,
    fence: Option<Fence>,
    blank_pending: bool,
    started: bool,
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

impl Markdown {
    /// Starts a stream; code is highlighted when a highlighter is given.
    pub fn new(highlighter: Option<Arc<Highlighter>>) -> Self {
        Self {
            highlighter,
            partial: String::new(),
            block: Vec::new(),
            fence: None,
            blank_pending: false,
            started: false,
        }
    }

    /// Whether nothing has been fed since the last [`Markdown::finish`].
    pub fn is_empty(&self) -> bool {
        !self.started && self.partial.is_empty() && self.block.is_empty()
    }

    /// Feeds more text and returns the lines it completed.
    pub fn push(&mut self, text: &str) -> Vec<Line> {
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
        let mut out = Vec::new();
        if !self.partial.is_empty() {
            let line = clean(&std::mem::take(&mut self.partial));
            self.line(&line, &mut out);
        }
        self.flush_block(&mut out);
        self.fence = None;
        self.blank_pending = false;
        self.started = false;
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
        let partial = clean(&self.partial);
        if let Some(fence) = &self.fence {
            if partial.is_empty() {
                return Vec::new();
            }
            let mut code = fence.code.clone();
            return vec![self.code_line(&mut code, fence.indent, &partial)];
        }
        let mut lines: Vec<&str> = self.block.iter().map(String::as_str).collect();
        if !partial.trim().is_empty() {
            lines.push(&partial);
        }
        if lines.is_empty() {
            return Vec::new();
        }
        render_block(&lines.join("\n"))
    }

    fn emit(&mut self, out: &mut Vec<Line>, lines: Vec<Line>) {
        if lines.is_empty() {
            return;
        }
        if self.blank_pending && self.started {
            out.push(Line::blank());
        }
        self.blank_pending = false;
        self.started = true;
        out.extend(lines);
    }

    fn flush_block(&mut self, out: &mut Vec<Line>) {
        if self.block.is_empty() {
            return;
        }
        let text = std::mem::take(&mut self.block).join("\n");
        let lines = render_block(&text);
        self.emit(out, lines);
    }

    fn code_line(&self, code: &mut Option<CodeState>, indent: usize, line: &str) -> Line {
        let strip = line.len() - line.trim_start_matches(' ').len();
        let line = &line[strip.min(indent)..];
        match (code, &self.highlighter) {
            (Some(state), Some(hl)) => Line::styled(hl.line(state, line)),
            _ => Line::styled(vec![Span::new(line, Style::hue(Hue::Code))]),
        }
    }

    fn line(&mut self, line: &str, out: &mut Vec<Line>) {
        if let Some(mut fence) = self.fence.take() {
            if closes(&fence, line) {
                let mark = Line::styled(vec![Span::new(line.trim(), Style::hue(Hue::Muted).dim())]);
                self.emit(out, vec![mark]);
                return;
            }
            let rendered = self.code_line(&mut fence.code, fence.indent, line);
            self.fence = Some(fence);
            self.emit(out, vec![rendered]);
            return;
        }
        if let Some((marker, len, indent, lang)) = fence_open(line) {
            self.flush_block(out);
            let code = self.highlighter.as_ref().and_then(|hl| hl.start(&lang));
            self.fence = Some(Fence {
                marker,
                len,
                indent,
                code,
            });
            let mark = Line::styled(vec![Span::new(line.trim(), Style::hue(Hue::Muted).dim())]);
            self.emit(out, vec![mark]);
            return;
        }
        if line.trim().is_empty() {
            self.flush_block(out);
            self.blank_pending = true;
            return;
        }
        if is_heading(line) {
            self.flush_block(out);
            let lines = render_block(line);
            self.emit(out, lines);
            return;
        }
        self.block.push(line.to_string());
    }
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
            style = Style::hue(Hue::Accent).bold();
            if level == HeadingLevel::H1 {
                style = style.underline();
            }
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
        spans.append(&mut self.current);
        self.lines.push(Line::styled(spans));
    }

    fn table_end(&mut self) {
        let Some(table) = self.table.take() else {
            return;
        };
        let width = |cell: &Vec<Span>| cell.iter().map(|s| s.text.width()).sum::<usize>();
        let columns = table.rows.iter().map(Vec::len).max().unwrap_or(0);
        let mut widths = vec![0; columns];
        for row in &table.rows {
            for (i, cell) in row.iter().enumerate() {
                widths[i] = widths[i].max(width(cell));
            }
        }
        let bar = Style::hue(Hue::Muted).dim();
        for (r, row) in table.rows.iter().enumerate() {
            let mut spans = Vec::new();
            for (i, w) in widths.iter().enumerate() {
                if i > 0 {
                    spans.push(Span::new(" │ ", bar));
                }
                let cell = row.get(i).cloned().unwrap_or_default();
                let pad = w - width(&cell);
                for mut span in cell {
                    span.style.bold |= r < table.head;
                    spans.push(span);
                }
                if pad > 0 && i + 1 < widths.len() {
                    spans.push(Span::new(" ".repeat(pad), Style::default()));
                }
            }
            self.current = spans;
            self.newline(true);
            if r + 1 == table.head {
                let rule: Vec<String> = widths.iter().map(|w| "─".repeat(*w)).collect();
                self.current = vec![Span::new(rule.join("─┼─"), bar)];
                self.newline(true);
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
                self.items.push(marker.width());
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

/// Renders one block of Markdown, such as a paragraph, a list or a table.
pub fn render_block(text: &str) -> Vec<Line> {
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let mut w = Writer::default();
    for event in Parser::new_ext(text, options) {
        match event {
            Event::Start(tag) => w.start(tag),
            Event::End(tag) => w.end(tag),
            Event::Text(text) => w.text(&text),
            Event::Code(code) => w.push(&code, Style::hue(Hue::Code)),
            Event::Html(html) | Event::InlineHtml(html) => w.text(html.trim_end_matches('\n')),
            Event::SoftBreak | Event::HardBreak => w.newline(true),
            Event::Rule => {
                w.newline(false);
                w.current = vec![Span::new(
                    "─".repeat(RULE_WIDTH),
                    Style::hue(Hue::Muted).dim(),
                )];
                w.newline(true);
            }
            Event::TaskListMarker(done) => {
                w.push(if done { "[x] " } else { "[ ] " }, Style::hue(Hue::Accent))
            }
            Event::FootnoteReference(name) => w.push(&format!("[{name}]"), Style::default()),
            Event::InlineMath(m) | Event::DisplayMath(m) => w.push(&m, Style::hue(Hue::Code)),
        }
    }
    w.newline(false);
    w.lines
}

#[cfg(test)]
mod tests {
    use super::*;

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
            for span in line.spans() {
                assert!(
                    !span.text.chars().any(|c| c.is_control()
                        || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')),
                    "{:?}",
                    span.text
                );
            }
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
}
