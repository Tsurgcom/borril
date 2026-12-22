//! The conversation as the terminal draws it, built the same way from live events and from
//! stored history.
//!
//! [`Transcript`] turns the pieces of a turn into lines: streamed Markdown, tool calls as
//! compact blocks with their diffs, and user messages. The interface feeds it live events,
//! and [`Transcript::replay`] feeds it stored entries through the same calls, so a terminal
//! that opens, attaches or resynchronises later draws the same blocks.

mod output;

use self::output::output_parts;
use crate::diff::{self, DiffCode};
use crate::highlight::Highlighter;
use crate::history::user_text;
use crate::markdown::Markdown;
use crate::sanitize::{clean, clean_line, truncate};
use crate::screen::{Line, Span, Tone};
use crate::status::duration_ms;
use crate::theme::{Back, Hue, Style};
use borril_kernel::frame::{FrameEntry, FrameEntryKind, HiddenRanges};
use borril_kernel::{ContentPart, DenialSource};
use serde_json::Value;
use std::collections::{HashSet, VecDeque};
use std::sync::Arc;

const KEY_ARGS: &[&str] = &[
    "path",
    "file_path",
    "file",
    "command",
    "cmd",
    "pattern",
    "query",
    "url",
    "target",
    "name",
];
const COLLAPSED_OUTPUT: usize = 3;
const COLLAPSED_ERROR: usize = 6;
const COLLAPSED_DIFF: usize = 14;
const EXPANDED_MAX: usize = 2_000;
const RUNNING_TAIL: usize = 3;
const KEPT_BLOCKS: usize = 100;
pub(crate) const KEY_ARG_CHARS: usize = 80;
const LIST_ITEM_LIMIT: usize = 20;

/// Where a tool call stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolStatus {
    /// The model is still writing its arguments.
    Streaming,
    /// The tool is running.
    Running,
    /// The call waits for the user's approval.
    Waiting,
    /// The tool finished.
    Done,
    /// The tool failed or was refused.
    Failed,
    /// The turn ended before the tool did.
    Interrupted,
    /// The user refused the call.
    Refused,
    /// The model moved on without a result being shown, such as after invalid arguments.
    NoResult,
}

/// One tool call as a block: a header line and its output or diff.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolBlock {
    /// The call.
    pub call_id: String,
    /// The tool's name, cleaned.
    pub name: String,
    /// The complete arguments, once the call started.
    pub args: Value,
    /// The argument text streamed so far, before the call started.
    pub args_text: String,
    /// Where the call stands.
    pub status: ToolStatus,
    /// How long it ran, when known.
    pub duration_ms: Option<u64>,
    /// What it returned.
    pub result: Option<Value>,
    /// Display details it attached, such as a diff.
    pub details: Option<Value>,
    /// The latest progress lines, cleaned.
    pub progress: VecDeque<String>,
}

impl ToolBlock {
    /// A block for a call that has just been named.
    pub fn new(call_id: impl Into<String>, name: &str) -> Self {
        Self {
            call_id: call_id.into(),
            name: clean_line(name),
            args: Value::Null,
            args_text: String::new(),
            status: ToolStatus::Streaming,
            duration_ms: None,
            result: None,
            details: None,
            progress: VecDeque::new(),
        }
    }
}

/// The argument that says what a call is about, such as its path or command.
pub fn key_arg(args: &Value) -> Option<String> {
    key_arg_text(args).map(|text| truncate(&clean_line(&text), KEY_ARG_CHARS))
}

/// The argument that says what a call is about, uncleaned and in full.
pub fn key_arg_text(args: &Value) -> Option<String> {
    let map = args.as_object()?;
    let value = KEY_ARGS
        .iter()
        .find_map(|k| map.get(*k).and_then(Value::as_str))
        .or_else(|| map.values().find_map(Value::as_str));
    let text = match value {
        Some(text) => text.to_string(),
        None if map.is_empty() => return None,
        None => serde_json::to_string(args).ok()?,
    };
    Some(text)
}

/// The key argument read from arguments still being streamed, such as the path of a file
/// being written.
pub fn partial_key_arg(text: &str) -> Option<String> {
    for key in KEY_ARGS {
        let needle = format!("\"{key}\"");
        let Some(at) = text.find(&needle) else {
            continue;
        };
        let rest = text[at + needle.len()..].trim_start();
        let Some(rest) = rest.strip_prefix(':') else {
            continue;
        };
        let Some(rest) = rest.trim_start().strip_prefix('"') else {
            continue;
        };
        let mut value = String::new();
        let mut chars = rest.chars();
        while let Some(c) = chars.next() {
            match c {
                '"' => break,
                '\\' => match chars.next() {
                    Some('n') => value.push(' '),
                    Some(other) => value.push(other),
                    None => break,
                },
                c => value.push(c),
            }
        }
        if !value.is_empty() {
            return Some(truncate(&clean_line(&value), KEY_ARG_CHARS));
        }
    }
    None
}

/// The details stored with a call: a list of them, or one alone.
fn details_list(details: &Option<Value>) -> &[Value] {
    match details {
        Some(Value::Array(items)) => items,
        Some(item @ Value::Object(_)) => std::slice::from_ref(item),
        _ => &[],
    }
}

fn details_of<'a>(details: &'a Option<Value>, kind: &str) -> impl Iterator<Item = &'a Value> {
    details_list(details)
        .iter()
        .filter(move |detail| detail.get("type").and_then(Value::as_str) == Some(kind))
}

fn tool_duration_ms(details: &Option<Value>, result: &Value) -> Option<u64> {
    details_of(details, "command")
        .chain(details_list(details))
        .chain([result])
        .find_map(|source| source.get("duration_ms")?.as_u64())
}

fn replay_status(result: &borril_kernel::state::ToolCallResult) -> ToolStatus {
    let map = result.content.as_object();
    if map.is_some_and(|map| map.contains_key("aborted")) {
        return ToolStatus::Interrupted;
    }
    if map.is_some_and(|map| map.contains_key("denied"))
        || (result.denial_source == Some(DenialSource::User) && result.is_error)
    {
        return ToolStatus::Refused;
    }
    if result.is_error {
        ToolStatus::Failed
    } else {
        ToolStatus::Done
    }
}

/// The diffs among a tool's details, as `(path, diff)`.
fn diffs(details: &Option<Value>) -> Vec<(String, &str)> {
    details_of(details, "diff")
        .filter_map(|detail| {
            let path = clean_line(detail.get("path")?.as_str()?);
            Some((path, detail.get("diff")?.as_str()?))
        })
        .collect()
}

const fn muted() -> Style {
    Style::hue(Hue::Muted).dim()
}

/// The header line of a tool block: name, key argument and status.
pub fn tool_header(block: &ToolBlock) -> Line {
    let (mark, hue) = match block.status {
        ToolStatus::Streaming | ToolStatus::Running => ("●", Hue::Accent),
        ToolStatus::Waiting => ("?", Hue::Warn),
        ToolStatus::Done => ("●", Hue::Success),
        ToolStatus::Failed => ("✗", Hue::Error),
        ToolStatus::Interrupted | ToolStatus::NoResult => ("●", Hue::Warn),
        ToolStatus::Refused => ("✗", Hue::Warn),
    };
    let mut spans = vec![
        Span::new(format!("{mark} "), Style::hue(hue)),
        Span::new(block.name.clone(), Style::hue(Hue::Tool).bold()),
    ];
    let key = match block.status {
        ToolStatus::Streaming => partial_key_arg(&block.args_text),
        _ => key_arg(&block.args),
    };
    if let Some(key) = key {
        spans.push(Span::new(format!(" {key}"), Style::default()));
    }
    let mut note = |note: Vec<Span>| {
        spans.push(Span::new(" · ", muted()));
        spans.extend(note);
    };
    let status = match block.status {
        ToolStatus::Streaming => {
            let written = crate::status::size(block.args_text.len() as u64);
            Some(format!("writing {written}"))
        }
        ToolStatus::Running => Some("running".into()),
        ToolStatus::Waiting => Some("waiting for approval".into()),
        ToolStatus::Failed => Some("error".into()),
        ToolStatus::Interrupted => Some("interrupted".into()),
        ToolStatus::Refused => Some("refused".into()),
        ToolStatus::NoResult => Some("no result".into()),
        ToolStatus::Done => None,
    };
    if let Some(status) = status {
        note(vec![Span::new(status, muted())]);
    }
    for (text, style) in command_notes(block) {
        note(vec![Span::new(text, style)]);
    }
    let (added, removed) = diffs(&block.details).iter().fold((0, 0), |(a, r), (_, d)| {
        let (da, dr) = diff::stats(d);
        (a + da, r + dr)
    });
    if added + removed > 0 {
        note(vec![
            Span::new(format!("+{added}"), Style::hue(Hue::Added)),
            Span::new(" ", Style::default()),
            Span::new(format!("-{removed}"), Style::hue(Hue::Removed)),
        ]);
    }
    if let Some(ms) = block.duration_ms {
        note(vec![Span::new(duration_ms(ms), muted())]);
    }
    Line::styled(spans)
}

/// How a shell command ended, from its result or else from the details stored with it.
fn command_notes(block: &ToolBlock) -> Vec<(String, Style)> {
    let detail = details_of(&block.details, "command").next();
    if detail.is_none() && block.name != "bash" {
        return Vec::new();
    }
    let sources = [block.result.as_ref(), detail];
    let field = |key: &str| {
        let mut values = sources
            .iter()
            .flatten()
            .filter_map(|source| source.get(key));
        values.find(|value| value.is_boolean() || value.is_i64())
    };
    let is = |key: &str| field(key).and_then(Value::as_bool);
    let mut notes = Vec::new();
    if let Some(code) = field("exit_code").and_then(Value::as_i64)
        && code != 0
    {
        notes.push((format!("exit {code}"), Style::hue(Hue::Error)));
    }
    if is("timed_out") == Some(true) {
        notes.push(("timed out".into(), Style::hue(Hue::Error)));
    }
    if is("cancelled") == Some(true) {
        notes.push(("cancelled".into(), Style::hue(Hue::Warn)));
    }
    if let Some(sandboxed) = is("sandboxed") {
        let text = if sandboxed {
            "sandboxed"
        } else {
            "unsandboxed"
        };
        notes.push((text.into(), muted()));
    }
    notes
}

/// A tool block's lines, collapsed to a few lines of output or a short diff, or expanded
/// to all of it. A diff's code is highlighted when a highlighter is given.
fn tool_lines(block: &ToolBlock, expanded: bool, highlighter: Option<&Highlighter>) -> Vec<Line> {
    let hint = if expanded { "" } else { " · ctrl+o expands" };
    let diffs = diffs(&block.details);
    let failed = block.status == ToolStatus::Failed;
    let mut inner = if matches!(block.status, ToolStatus::Running | ToolStatus::Streaming) {
        let progress = block.progress.iter();
        progress.map(|text| Line::in_style(text, muted())).collect()
    } else if !diffs.is_empty() && !failed {
        let max = if expanded {
            EXPANDED_MAX
        } else {
            COLLAPSED_DIFF
        };
        diff_lines(&diffs, max, hint, highlighter)
    } else if let Some(result) = &block.result {
        let (max, items) = match (expanded, failed) {
            (true, _) => (EXPANDED_MAX, EXPANDED_MAX),
            (false, true) => (COLLAPSED_ERROR, LIST_ITEM_LIMIT),
            (false, false) => (COLLAPSED_OUTPUT, LIST_ITEM_LIMIT),
        };
        let (text, notes) = output_parts(result, items);
        let all: Vec<&str> = text.lines().collect();
        let hidden = all.len().saturating_sub(max);
        let shown = if failed && !expanded {
            &all[hidden..]
        } else {
            &all[..all.len() - hidden]
        };
        let style = if failed {
            Style::hue(Hue::Error)
        } else {
            muted()
        };
        let shown = shown.iter().map(|text| Line::in_style(*text, style));
        let more = (hidden > 0).then(|| diff::more_lines(hidden, hint));
        let notes = notes.into_iter().map(|note| Line::in_style(note, style));
        shown.chain(more).chain(notes).collect()
    } else {
        Vec::new()
    };
    inner.extend(details_of(&block.details, "truncated").filter_map(cut_note));
    let mut lines = vec![tool_header(block)];
    lines.extend(inner.into_iter().enumerate().map(|(i, line)| {
        let lead = if i == 0 { "  ⎿ " } else { "    " };
        line.led_by(Span::new(lead, muted()))
    }));
    lines
}

fn diff_lines(
    diffs: &[(String, &str)],
    max: usize,
    hint: &str,
    highlighter: Option<&Highlighter>,
) -> Vec<Line> {
    let mut lines = Vec::new();
    for (path, diff) in diffs {
        if diffs.len() > 1 && !path.trim().is_empty() {
            lines.push(Line::in_style(path, Style::hue(Hue::Tool).bold()));
        }
        let code = DiffCode::new(highlighter, path);
        lines.extend(diff::render_rows(diff::parsed(diff), code, max, hint));
    }
    lines
}

fn cut_note(detail: &Value) -> Option<Line> {
    let bytes = detail.get("original_bytes")?.as_u64()?;
    let mut text = format!("output cut from {}", crate::status::size(bytes));
    if let Some(id) = detail.get("artifact_id").and_then(Value::as_str)
        && !id.trim().is_empty()
    {
        text.push_str(&format!(" · read artifact {}", clean_line(id)));
    }
    Some(Line::in_style(text, muted()))
}

fn reasoning_line(text: &str) -> Line {
    Line::new(clean_line(text), Tone::Dim).prose(0)
}

/// The lines of a user message: the prompt mark, its text, its attachments and, for a
/// message another client sent, who sent it.
pub fn user_lines(text: &str, attachments: &[String], from: Option<&str>) -> Vec<Line> {
    let mut lines: Vec<Line> = text
        .split('\n')
        .enumerate()
        .map(|(i, part)| {
            let lead = if i == 0 { "› " } else { "  " };
            Line::styled(vec![
                Span::new(lead, Style::hue(Hue::Accent).bold().on(Back::User)),
                Span::new(clean_line(part), Style::default().bold().on(Back::User)),
            ])
            .prose(2)
        })
        .collect();
    let note = |text: String| Line::in_style(text, Style::hue(Hue::Muted).on(Back::User));
    if !attachments.is_empty() {
        let names: Vec<String> = attachments.iter().map(|a| clean_line(a)).collect();
        lines.push(note(format!("  + {}", names.join(", "))));
    }
    if let Some(from) = from {
        lines.push(note(format!("  from {}", clean_line(from))));
    }
    lines
}

fn steer_line(text: &str, from: Option<&str>) -> Line {
    let mut spans = vec![
        Span::new("↳ ", Style::hue(Hue::Accent).bold().on(Back::User)),
        Span::new(clean_line(text), Style::default().on(Back::User)),
    ];
    if let Some(from) = from {
        spans.push(Span::new(
            format!(" (from {})", clean_line(from)),
            Style::hue(Hue::Muted).on(Back::User),
        ));
    }
    Line::styled(spans).prose(2)
}

/// What the transcript drew last, which decides whether an empty row comes before the next.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Drawn {
    #[default]
    Nothing,
    User,
    Reasoning,
    Text,
    EndedText,
    /// A tool call of one line.
    Call,
    /// A tool call with output or a diff below its header.
    TallCall,
    Note,
    Report,
}

impl Drawn {
    fn parts_from(self, next: Self) -> bool {
        match (self, next) {
            (_, Drawn::User) => true,
            (Drawn::Nothing, _) => false,
            (Drawn::Call, Drawn::Call | Drawn::TallCall) => false,
            (Drawn::Reasoning, Drawn::Reasoning)
            | (Drawn::Text, Drawn::Text)
            | (Drawn::Note, Drawn::Note) => false,
            _ => true,
        }
    }

    /// Adds `lines` of the kind `next` to `out`, after an empty row where one belongs.
    fn draw(&mut self, next: Self, lines: Vec<Line>, out: &mut Vec<Line>) {
        let Some(first) = lines.first() else {
            return;
        };
        if self.parts_from(next) && !first.text.is_empty() {
            out.push(Line::blank());
        }
        out.extend(lines);
        *self = next;
    }

    fn draw_call(&mut self, lines: Vec<Line>, out: &mut Vec<Line>) {
        let kind = if lines.len() > 1 {
            Drawn::TallCall
        } else {
            Drawn::Call
        };
        self.draw(kind, lines, out);
    }
}

/// The name an attachment is shown by: a mentioned file's path, a file name or its kind.
pub fn attachment_name(part: &ContentPart) -> String {
    match part {
        ContentPart::Text { text } => {
            crate::mention::mentioned_path(text).unwrap_or_else(|| "text".to_string())
        }
        ContentPart::Image { media_type, .. } => media_type.clone(),
        ContentPart::Document {
            filename,
            media_type,
            ..
        } => filename.clone().unwrap_or_else(|| media_type.clone()),
        ContentPart::Audio { media_type, .. } => media_type.clone(),
    }
}

/// Builds the lines of a conversation from what streams in.
pub struct Transcript {
    highlighter: Option<Arc<Highlighter>>,
    /// Whether tool blocks are drawn.
    pub show_tools: bool,
    text: Markdown,
    reasoning: String,
    open: Vec<ToolBlock>,
    done: VecDeque<ToolBlock>,
    replied: HashSet<String>,
    last: Drawn,
}

impl Transcript {
    /// An empty transcript; code is highlighted when a highlighter is given.
    pub fn new(highlighter: Option<Arc<Highlighter>>, show_tools: bool) -> Self {
        Self {
            text: Markdown::new(highlighter.clone()),
            highlighter,
            show_tools,
            reasoning: String::new(),
            open: Vec::new(),
            done: VecDeque::new(),
            replied: HashSet::new(),
            last: Drawn::Nothing,
        }
    }

    /// Draws a message the user or another client sent, highlighted and set apart.
    pub fn user(&mut self, text: &str, attachments: &[String], from: Option<&str>) -> Vec<Line> {
        let mut out = Vec::new();
        let lines = user_lines(text, attachments, from);
        self.last.draw(Drawn::User, lines, &mut out);
        out
    }

    /// Draws a message that joined the running turn.
    pub fn steer(&mut self, text: &str, from: Option<&str>) -> Vec<Line> {
        let mut out = Vec::new();
        let lines = vec![steer_line(text, from)];
        self.last.draw(Drawn::User, lines, &mut out);
        out
    }

    /// Draws a line of the interface itself; such lines stay together.
    pub fn note(&mut self, line: Line) -> Vec<Line> {
        let mut out = Vec::new();
        self.last.draw(Drawn::Note, vec![line], &mut out);
        out
    }

    /// Draws lines of the interface that stand on their own, such as the answer to a command.
    pub fn report(&mut self, lines: Vec<Line>) -> Vec<Line> {
        let mut out = Vec::new();
        self.last.draw(Drawn::Report, lines, &mut out);
        out
    }

    fn draw_text(&mut self, lines: Vec<Line>, ended: bool, out: &mut Vec<Line>) {
        self.last.draw(Drawn::Text, lines, out);
        if ended && self.last == Drawn::Text {
            self.last = Drawn::EndedText;
        }
    }

    /// What code is highlighted with.
    pub(crate) fn highlighter(&self) -> Option<&Highlighter> {
        self.highlighter.as_deref()
    }

    /// Feeds a piece of the reply.
    pub fn message_delta(&mut self, delta: &str) -> Vec<Line> {
        let mut out = self.flush_reasoning();
        let lines = self.text.push(delta);
        self.draw_text(lines, false, &mut out);
        out
    }

    /// Ends the reply, rendering `text` first when it did not stream.
    pub fn message_end(&mut self, text: Option<&str>) -> Vec<Line> {
        let mut out = self.flush_reasoning();
        let mut lines = text.map_or_else(Vec::new, |text| self.text.push(text));
        lines.extend(self.text.finish());
        self.draw_text(lines, true, &mut out);
        out
    }

    /// Starts the model's next step: calls of the last step still open without a result,
    /// such as one whose arguments were invalid, end as having none.
    pub fn next_step(&mut self) -> Vec<Line> {
        for block in &mut self.open {
            let open = match block.status {
                ToolStatus::Running | ToolStatus::Waiting => true,
                ToolStatus::Streaming => self.replied.contains(&block.call_id),
                _ => false,
            };
            if open {
                block.status = ToolStatus::NoResult;
            }
        }
        self.commit_ready()
    }

    /// Ends the model's reply: calls whose arguments it streamed either start next or, at
    /// the next step, end as having no result.
    pub fn reply_end(&mut self) {
        for block in &self.open {
            if block.status == ToolStatus::Streaming {
                self.replied.insert(block.call_id.clone());
            }
        }
    }

    /// Marks a call the user refused.
    pub fn tool_refused(&mut self, call_id: &str) -> Vec<Line> {
        if let Some(block) = self.open.iter_mut().find(|b| b.call_id == call_id) {
            block.status = ToolStatus::Refused;
        }
        self.commit_ready()
    }

    fn commit_ready(&mut self) -> Vec<Line> {
        let mut out = Vec::new();
        while self.open.first().is_some_and(|b| {
            !matches!(
                b.status,
                ToolStatus::Streaming | ToolStatus::Running | ToolStatus::Waiting
            )
        }) {
            let block = self.open.remove(0);
            out.extend(self.commit(block));
        }
        out
    }

    fn finished(&self, call_id: &str) -> bool {
        self.done.iter().any(|b| b.call_id == call_id)
    }

    /// Feeds a piece of the model's reasoning, drawn dimmed.
    pub fn reasoning_delta(&mut self, delta: &str) -> Vec<Line> {
        let mut out = Vec::new();
        let text = self.text.finish();
        self.draw_text(text, true, &mut out);
        self.reasoning.push_str(delta);
        while let Some(pos) = self.reasoning.find('\n') {
            let line: String = self.reasoning.drain(..=pos).collect();
            let line = reasoning_line(line.trim_end_matches(['\n', '\r']));
            self.last.draw(Drawn::Reasoning, vec![line], &mut out);
        }
        out
    }

    fn flush_reasoning(&mut self) -> Vec<Line> {
        if self.reasoning.is_empty() {
            return Vec::new();
        }
        let line = reasoning_line(&std::mem::take(&mut self.reasoning));
        let mut out = Vec::new();
        self.last.draw(Drawn::Reasoning, vec![line], &mut out);
        out
    }

    /// Ends any text still streaming.
    pub fn flush(&mut self) -> Vec<Line> {
        let mut out = self.flush_reasoning();
        let lines = self.text.finish();
        self.draw_text(lines, true, &mut out);
        out
    }

    fn block(&mut self, call_id: &str, name: &str) -> &mut ToolBlock {
        let at = match self.open.iter().position(|b| b.call_id == call_id) {
            Some(at) => at,
            None => {
                self.open.push(ToolBlock::new(call_id, name));
                self.open.len() - 1
            }
        };
        &mut self.open[at]
    }

    /// Feeds a piece of a tool call's arguments as the model writes them.
    pub fn tool_args(&mut self, call_id: &str, name: &str, delta: &str) -> Vec<Line> {
        if self.finished(call_id) {
            return Vec::new();
        }
        let mut out = self.flush();
        if !self.open.iter().any(|b| b.call_id == call_id) {
            out.extend(self.next_step());
        }
        let block = self.block(call_id, name);
        if block.status == ToolStatus::Streaming {
            block.args_text.push_str(delta);
        }
        out
    }

    /// Records that a tool call started with its complete arguments.
    pub fn tool_started(&mut self, call_id: &str, name: &str, args: &Value) -> Vec<Line> {
        if self.finished(call_id) {
            return Vec::new();
        }
        let out = self.flush();
        let block = self.block(call_id, name);
        block.args = args.clone();
        block.args_text.clear();
        if matches!(block.status, ToolStatus::Streaming | ToolStatus::Waiting) {
            block.status = ToolStatus::Running;
        }
        out
    }

    /// Marks a call as waiting for the user's approval.
    pub fn tool_waiting(&mut self, call_id: &str, name: &str, args: &Value) -> Vec<Line> {
        let out = self.flush();
        let block = self.block(call_id, name);
        block.args = args.clone();
        block.args_text.clear();
        block.status = ToolStatus::Waiting;
        out
    }

    /// Records a progress message of a running tool.
    pub fn tool_progress(&mut self, call_id: &str, text: &str) {
        if let Some(block) = self.open.iter_mut().find(|b| b.call_id == call_id) {
            for line in clean(text).lines().filter(|l| !l.trim().is_empty()) {
                block.progress.push_back(truncate(line, 200));
            }
            while block.progress.len() > RUNNING_TAIL {
                block.progress.pop_front();
            }
        }
    }

    /// Records a finished tool call, and returns the blocks that can now be printed in the
    /// order the calls were made.
    pub fn tool_finished(
        &mut self,
        call_id: &str,
        name: &str,
        result: &Value,
        is_error: bool,
        duration_ms: Option<u64>,
        details: Option<Value>,
    ) -> Vec<Line> {
        let status = if is_error {
            ToolStatus::Failed
        } else {
            ToolStatus::Done
        };
        self.tool_settled(call_id, name, result, status, duration_ms, details)
    }

    fn tool_settled(
        &mut self,
        call_id: &str,
        name: &str,
        result: &Value,
        status: ToolStatus,
        duration_ms: Option<u64>,
        details: Option<Value>,
    ) -> Vec<Line> {
        if self.finished(call_id) {
            return Vec::new();
        }
        let mut out = self.flush();
        let block = self.block(call_id, name);
        block.status = status;
        block.result = Some(result.clone());
        block.duration_ms = duration_ms;
        block.details = details;
        block.progress.clear();
        out.extend(self.commit_ready());
        out
    }

    fn commit(&mut self, block: ToolBlock) -> Vec<Line> {
        self.replied.remove(&block.call_id);
        let lines = if self.show_tools {
            tool_lines(&block, false, self.highlighter())
        } else {
            Vec::new()
        };
        self.done.push_back(block);
        while self.done.len() > KEPT_BLOCKS {
            self.done.pop_front();
        }
        let mut out = Vec::new();
        self.last.draw_call(lines, &mut out);
        out
    }

    /// Ends the turn: text still streaming is printed and calls still open are printed as
    /// interrupted, or dropped when `drop_open` is set, such as after a stream reset.
    pub fn end_turn(&mut self, drop_open: bool) -> Vec<Line> {
        let mut out = self.flush();
        for mut block in std::mem::take(&mut self.open) {
            if drop_open || block.status == ToolStatus::Streaming {
                continue;
            }
            if matches!(block.status, ToolStatus::Running | ToolStatus::Waiting) {
                block.status = ToolStatus::Interrupted;
            }
            out.extend(self.commit(block));
        }
        out
    }

    /// Forgets everything drawn so far, so stored history can be replayed from scratch.
    pub fn reset(&mut self) {
        self.reset_stream();
        self.open.clear();
        self.done.clear();
        self.replied.clear();
        self.last = Drawn::Nothing;
    }

    /// Drops the reply and calls that a restarted model stream replaces.
    pub fn reset_stream(&mut self) {
        self.text = Markdown::new(self.highlighter.clone());
        self.reasoning.clear();
        self.open.retain(|b| b.status != ToolStatus::Streaming);
    }

    /// The lines still changing: the unfinished Markdown block and the open calls other than
    /// one waiting for approval, which the approval shows itself.
    pub fn live(&self) -> Vec<Line> {
        let mut lines = Vec::new();
        let mut last = self.last;
        if !self.reasoning.is_empty() {
            let line = reasoning_line(&self.reasoning);
            last.draw(Drawn::Reasoning, vec![line], &mut lines);
        }
        last.draw(Drawn::Text, self.text.preview(), &mut lines);
        if self.show_tools {
            for block in &self.open {
                if block.status != ToolStatus::Waiting {
                    last.draw_call(tool_lines(block, false, self.highlighter()), &mut lines);
                }
            }
        }
        lines
    }

    /// The finished block `back` blocks before the latest, counted from 1, fully expanded.
    pub fn expand(&self, back: usize) -> Option<Vec<Line>> {
        let index = self.done.len().checked_sub(back.max(1))?;
        Some(tool_lines(&self.done[index], true, self.highlighter()))
    }

    /// Rebuilds the lines of stored entries, the same way live events draw them.
    ///
    /// Calls with no stored result are drawn as interrupted unless `turn_running` says the
    /// turn is still going.
    pub fn replay(&mut self, entries: &[FrameEntry], turn_running: bool) -> Vec<Line> {
        self.replay_with_label(entries, turn_running, None)
    }

    /// Rebuilds the lines of stored entries, leaving out `from` lines whose sender matches
    /// `own_label`, as the terminal that sent them leaves them out live, or who is the same
    /// person at an earlier terminal, and naming other senders as
    /// [`crate::identity::sender_name`] does.
    pub fn replay_with_label(
        &mut self,
        entries: &[FrameEntry],
        turn_running: bool,
        own_label: Option<&str>,
    ) -> Vec<Line> {
        let hidden = HiddenRanges::from_markers(entries);
        let mut out = Vec::new();
        for entry in entries.iter().filter(|e| !hidden.hides(e)) {
            let sender_name = entry
                .metadata
                .sender
                .as_deref()
                .map(str::trim)
                .filter(|sender| !sender.is_empty())
                .filter(|sender| Some(*sender) != own_label)
                .map(|sender| crate::identity::sender_name(sender, own_label))
                .filter(|name| name != crate::identity::SAME_USER);
            let sender = sender_name.as_deref();
            match &entry.kind {
                FrameEntryKind::UserInput {
                    payload,
                    attachments,
                    ..
                } => {
                    out.extend(self.end_turn(false));
                    let Some(text) = user_text(payload) else {
                        continue;
                    };
                    if entry.metadata.is_steer {
                        out.extend(self.steer(&text, sender));
                        continue;
                    }
                    let names: Vec<String> = attachments.iter().map(attachment_name).collect();
                    out.extend(self.user(text.trim(), &names, sender));
                }
                FrameEntryKind::SystemNotice { text } if entry.metadata.is_steer => {
                    out.extend(self.steer(text, sender));
                }
                FrameEntryKind::AssistantText { text, .. } => {
                    out.extend(self.message_end(Some(text.trim())));
                }
                FrameEntryKind::AssistantToolCalls { text, calls, .. } => {
                    if let Some(text) = text
                        && !text.trim().is_empty()
                    {
                        out.extend(self.message_end(Some(text.trim())));
                    }
                    for call in calls {
                        out.extend(self.tool_started(&call.call_id, &call.tool_name, &call.args));
                    }
                }
                FrameEntryKind::ToolResult(result) => {
                    let details = entry
                        .metadata
                        .tool_details
                        .clone()
                        .or(result.details.clone());
                    let duration = tool_duration_ms(&details, &result.content);
                    let status = replay_status(result);
                    out.extend(self.tool_settled(
                        &result.call_id,
                        &result.tool_name,
                        &result.content,
                        status,
                        duration,
                        details,
                    ));
                }
                _ => {}
            }
        }
        if !turn_running {
            out.extend(self.end_turn(false));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use borril_kernel::frame::EntryMetadata;
    use borril_kernel::state::{PendingToolCall, ToolCallResult};
    use serde_json::json;

    fn texts(lines: &[Line]) -> Vec<String> {
        lines.iter().map(|l| l.text.clone()).collect()
    }

    fn tool_lines(block: &ToolBlock, expanded: bool) -> Vec<Line> {
        super::tool_lines(block, expanded, None)
    }

    fn output_text(result: &Value) -> String {
        let (body, meta) = output_parts(result, LIST_ITEM_LIMIT);
        let body = (!body.is_empty()).then_some(body);
        body.into_iter().chain(meta).collect::<Vec<_>>().join("\n")
    }

    const DIFF: &str = "@@ -1,2 +1,2 @@\n fn a() {}\n-fn b() {}\n+fn b() -> u8 { 1 }\n";

    fn edit_result() -> (Value, Value) {
        (
            json!({ "path": "src/lib.rs", "replacements": 1 }),
            json!([{ "type": "diff", "path": "src/lib.rs", "diff": DIFF }]),
        )
    }

    #[test]
    fn an_answered_question_reads_as_its_choices() {
        let result = json!({"answers": [
            {"question_id": "c", "question": "Which colour?",
             "selected": [{"id": "blue", "label": "Blue"}], "text": "navy"}
        ]});
        assert_eq!(output_text(&result), "Which colour? → Blue, “navy”");
    }

    #[test]
    fn a_collapsed_block_shows_the_header_and_a_few_lines() {
        let mut block = ToolBlock::new("c1", "bash");
        block.args = json!({ "command": "cargo test", "timeout": 60 });
        block.status = ToolStatus::Done;
        block.duration_ms = Some(3_400);
        block.result = Some(json!({ "exit_code": 1, "output": "l1\nl2\nl3\nl4\nl5" }));
        block.details = Some(json!({ "type": "command", "command": "cargo test", "exit_code": 1 }));
        assert_eq!(
            texts(&tool_lines(&block, false)),
            [
                "● bash cargo test · exit 1 · 3.4s",
                "  ⎿ l1",
                "    l2",
                "    l3",
                "    … 2 more lines · ctrl+o expands",
            ]
        );
        assert_eq!(tool_lines(&block, true).len(), 6);
        block.status = ToolStatus::Failed;
        block.result = Some(json!({ "exit_code": 1, "output": "boom\u{1b}[2J" }));
        assert_eq!(
            texts(&tool_lines(&block, false)),
            ["✗ bash cargo test · error · exit 1 · 3.4s", "  ⎿ boom"]
        );
    }

    #[test]
    fn an_edit_shows_its_diff_and_a_running_call_its_progress() {
        let (result, details) = edit_result();
        let mut block = ToolBlock::new("c1", "edit");
        block.args = json!({ "path": "src/lib.rs", "old_string": "x", "new_string": "y" });
        block.status = ToolStatus::Done;
        block.result = Some(result);
        block.details = Some(details);
        assert_eq!(
            texts(&tool_lines(&block, false)),
            [
                "● edit src/lib.rs · +1 -1",
                "  ⎿ 1   fn a() {}",
                "    2 - fn b() {}",
                "    2 + fn b() -> u8 { 1 }",
            ]
        );
        let mut running = ToolBlock::new("c2", "write");
        running.args_text = "{\"path\":\"src/ma".into();
        assert_eq!(
            texts(&tool_lines(&running, false)),
            ["● write src/ma · writing 15 B"]
        );
        running.status = ToolStatus::Running;
        running.args = json!({ "path": "src/main.rs" });
        running.progress = VecDeque::from(vec!["compiling".to_string()]);
        assert_eq!(
            texts(&tool_lines(&running, false)),
            ["● write src/main.rs · running", "  ⎿ compiling"]
        );
    }

    #[test]
    fn key_arguments_come_from_known_fields_or_streamed_json() {
        assert_eq!(
            key_arg(&json!({ "seconds": 2 })),
            Some("{\"seconds\":2}".into())
        );
        assert_eq!(key_arg(&json!({ "x": "a\u{1b}[2Jb" })), Some("ab".into()));
        assert_eq!(key_arg(&json!({})), None);
        assert_eq!(
            partial_key_arg("{\"content\":\"x\",\"path\": \"a\\\"b.rs"),
            Some("a\"b.rs".into())
        );
        assert_eq!(partial_key_arg("{\"path\":"), None);
    }

    #[test]
    fn parallel_calls_print_in_the_order_they_were_made() {
        let mut t = Transcript::new(None, true);
        t.tool_started("a", "read", &json!({ "path": "a" }));
        t.tool_started("b", "read", &json!({ "path": "b" }));
        let early = t.tool_finished("b", "read", &json!("B"), false, Some(5), None);
        assert!(early.is_empty());
        assert_eq!(texts(&t.live()).len(), 3);
        let both = t.tool_finished("a", "read", &json!("A"), false, Some(7), None);
        assert_eq!(
            texts(&both),
            ["● read a · 7ms", "  ⎿ A", "", "● read b · 5ms", "  ⎿ B"]
        );
        assert_eq!(texts(&t.expand(2).unwrap())[0], "● read a · 7ms");
        assert!(t.expand(3).is_none());
        assert!(
            t.tool_finished("a", "read", &json!("A"), false, Some(7), None)
                .is_empty()
        );
        assert!(
            t.tool_started("a", "read", &json!({ "path": "a" }))
                .is_empty()
        );
    }

    #[test]
    fn calls_without_a_result_do_not_hold_back_later_ones() {
        let mut t = Transcript::new(None, true);
        t.tool_waiting("a", "rm", &json!({ "path": "x" }));
        t.tool_started("b", "read", &json!({ "path": "b" }));
        assert!(
            t.tool_finished("b", "read", &json!("B"), false, None, None)
                .is_empty()
        );
        assert_eq!(
            texts(&t.tool_refused("a")),
            ["✗ rm x · refused", "● read b", "  ⎿ B"]
        );
        t.tool_started("c", "bad", &json!({}));
        let next = t.tool_args("d", "read", "{");
        assert_eq!(texts(&next), ["", "● bad · no result"]);
        assert_eq!(texts(&t.live()), ["● read · writing 1 B"]);
    }

    #[test]
    fn a_new_step_settles_calls_whose_arguments_never_finished() {
        let mut t = Transcript::new(None, true);
        t.tool_args("a", "read", "{\"pa");
        assert!(t.tool_args("b", "read", "{").is_empty());
        assert!(t.next_step().is_empty());
        t.reply_end();
        assert_eq!(
            texts(&t.next_step()),
            ["● read · no result", "● read · no result"]
        );
        assert!(texts(&t.live()).is_empty());
        t.tool_started("c", "read", &json!({ "path": "c" }));
        assert_eq!(
            texts(&t.tool_finished("c", "read", &json!("C"), false, None, None)),
            ["● read c", "  ⎿ C"]
        );
    }

    #[test]
    fn text_after_a_call_in_the_same_reply_leaves_the_call_open() {
        let mut t = Transcript::new(None, true);
        t.tool_args("x", "read", "{");
        t.reply_end();
        assert_eq!(
            texts(&t.tool_args("y", "read", "{")),
            ["● read · no result"]
        );
        t.message_delta("then text");
        assert!(t.next_step().is_empty());
        t.reply_end();
        t.tool_started("y", "read", &json!({ "path": "y" }));
        assert_eq!(
            texts(&t.tool_finished("y", "read", &json!("Y"), false, None, None)),
            ["", "● read y", "  ⎿ Y"]
        );
    }

    #[test]
    fn reasoning_lines_end_without_a_trailing_space() {
        let mut t = Transcript::new(None, true);
        assert_eq!(texts(&t.reasoning_delta("first\r\nsec")), ["first"]);
        assert_eq!(texts(&t.reasoning_delta("ond\n")), ["second"]);
    }

    #[test]
    fn a_call_waiting_for_approval_is_left_to_the_approval_view() {
        let mut t = Transcript::new(None, true);
        t.tool_waiting("a", "edit", &json!({ "path": "x" }));
        assert!(texts(&t.live()).is_empty());
        t.tool_started("a", "edit", &json!({ "path": "x" }));
        assert_eq!(texts(&t.live()), ["● edit x · running"]);
    }

    fn entry(seq: u64, kind: FrameEntryKind, details: Option<Value>) -> FrameEntry {
        FrameEntry {
            seq,
            turn_id: "t1".into(),
            kind,
            metadata: EntryMetadata {
                tool_details: details,
                ..EntryMetadata::default()
            },
        }
    }

    #[test]
    fn a_replayed_turn_draws_what_the_live_turn_drew() {
        let (result, details) = edit_result();
        let args = json!({ "path": "src/lib.rs", "old_string": "x", "new_string": "y" });
        let mut live = Transcript::new(None, true);
        let mut drawn = live.user("fix it", &["notes.md".to_string()], None);
        drawn.extend(live.message_delta("I'll **fix** it.\n\n```rust\nfn"));
        drawn.extend(live.message_delta(" b() {}\n```"));
        drawn.extend(live.tool_args("c1", "edit", "{\"path\":"));
        drawn.extend(live.tool_started("c1", "edit", &args));
        drawn.extend(live.tool_finished("c1", "edit", &result, false, None, Some(details.clone())));
        drawn.extend(live.message_delta("Done."));
        drawn.extend(live.message_end(None));
        drawn.extend(live.end_turn(false));

        let entries = vec![
            entry(
                1,
                FrameEntryKind::UserInput {
                    port_id: "chat".into(),
                    payload: json!({ "message": "fix it" }),
                    attachments: vec![ContentPart::Text {
                        text: crate::mention::file_part("notes.md", "hello"),
                    }],
                },
                None,
            ),
            entry(
                2,
                FrameEntryKind::AssistantToolCalls {
                    text: Some("I'll **fix** it.\n\n```rust\nfn b() {}\n```".into()),
                    calls: vec![PendingToolCall {
                        call_id: "c1".into(),
                        tool_name: "edit".into(),
                        args: args.clone(),
                        approved: true,
                        approved_by_person: false,
                        args_error: None,
                        reviewed: false,
                        reviewed_args: None,
                    }],
                    reasoning_blocks: Vec::new(),
                },
                None,
            ),
            entry(
                3,
                FrameEntryKind::ToolResult(ToolCallResult {
                    call_id: "c1".into(),
                    tool_name: "edit".into(),
                    content: result,
                    is_error: false,
                    trust: borril_kernel::TrustLevel::Trusted,
                    denial_source: None,
                    raw_byte_len: 0,
                    details: None,
                    attachments: Vec::new(),
                }),
                Some(details),
            ),
            entry(
                4,
                FrameEntryKind::AssistantText {
                    text: "Done.".into(),
                    reasoning_blocks: Vec::new(),
                },
                None,
            ),
        ];
        let replayed = Transcript::new(None, true).replay(&entries, false);
        assert_eq!(replayed, drawn);
        assert!(texts(&replayed).contains(&"  + notes.md".to_string()));

        let dangling = Transcript::new(None, true).replay(&entries[..2], false);
        assert_eq!(
            texts(&dangling).last().unwrap(),
            "● edit src/lib.rs · interrupted"
        );
    }

    #[test]
    fn a_rebuild_draws_blocks_already_drawn_live() {
        let mut t = Transcript::new(None, true);
        t.tool_started("c1", "read", &json!({ "path": "a" }));
        let live = t.tool_finished("c1", "read", &json!("A"), false, None, None);
        t.tool_started("c2", "read", &json!({ "path": "b" }));
        let calls = |ids: &[&str]| FrameEntryKind::AssistantToolCalls {
            text: None,
            calls: ids
                .iter()
                .map(|id| PendingToolCall {
                    call_id: (*id).into(),
                    tool_name: "read".into(),
                    args: json!({ "path": if *id == "c1" { "a" } else { "b" } }),
                    approved: true,
                    approved_by_person: false,
                    args_error: None,
                    reviewed: false,
                    reviewed_args: None,
                })
                .collect(),
            reasoning_blocks: Vec::new(),
        };
        let result = FrameEntryKind::ToolResult(ToolCallResult {
            call_id: "c1".into(),
            tool_name: "read".into(),
            content: json!("A"),
            is_error: false,
            trust: borril_kernel::TrustLevel::Trusted,
            denial_source: None,
            raw_byte_len: 0,
            details: None,
            attachments: Vec::new(),
        });
        let entries = vec![entry(1, calls(&["c1", "c2"]), None), entry(2, result, None)];
        assert!(
            t.replay(&entries, true).is_empty(),
            "drawn blocks are skipped"
        );
        t.reset();
        assert_eq!(t.replay(&entries, true), live);
        assert_eq!(texts(&t.live()), ["", "● read b · running"]);
    }

    #[test]
    fn different_kinds_of_blocks_are_set_apart_and_the_same_kind_stays_together() {
        let mut t = Transcript::new(None, true);
        let mut shown = t.note(Line::new("model demo", Tone::Dim));
        shown.extend(t.note(Line::new("mode auto", Tone::Dim)));
        shown.extend(t.user("hi", &[], None));
        shown.extend(t.message_delta("Hello.\n\nMore"));
        shown.extend(t.message_end(None));
        for call in ["a", "b"] {
            t.tool_started(call, "read", &json!({ "path": call }));
            shown.extend(t.tool_finished(call, "read", &Value::Null, false, None, None));
        }
        shown.extend(t.note(Line::new("session $0.01", Tone::Dim)));
        shown.extend(t.report(vec![Line::new("Model  demo", Tone::Plain)]));
        assert_eq!(
            texts(&shown),
            [
                "model demo",
                "mode auto",
                "",
                "› hi",
                "",
                "Hello.",
                "",
                "More",
                "",
                "● read a",
                "● read b",
                "",
                "session $0.01",
                "",
                "Model  demo",
            ]
        );
        assert!(shown[3].spans.iter().all(|s| s.style.back == Back::User));
    }

    #[test]
    fn result_shapes_read_as_lines_not_compact_json() {
        assert_eq!(
            output_text(&json!({ "files": ["a.rs", { "path": "src/b.rs", "line": 4 }] })),
            "a.rs\nsrc/b.rs · line=4"
        );
        assert_eq!(
            output_text(&json!({ "entries": [{ "name": "alpha", "count": 2 }], "count": 1 })),
            "alpha · count=2"
        );
        assert_eq!(
            output_text(
                &json!({ "query": "x", "results": ["one", { "url": "https://e", "title": "E" }] })
            ),
            "one\nE · url=https://e"
        );
        let many: Vec<Value> = (0..LIST_ITEM_LIMIT + 2)
            .map(|i| json!(format!("f{i}")))
            .collect();
        let text = output_text(&json!({ "files": many }));
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), LIST_ITEM_LIMIT + 1);
        assert_eq!(lines[0], "f0");
        assert_eq!(lines[LIST_ITEM_LIMIT], "… 2 more");

        assert_eq!(
            output_text(&json!({ "output": "hi\n", "result": 42 })),
            "hi\nresult: 42"
        );
        assert_eq!(
            output_text(&json!({ "output": "", "result": "done" })),
            "result: done"
        );
        assert_eq!(
            output_text(&json!({ "output": null, "result": "done" })),
            "result: done"
        );
        assert_eq!(
            output_text(&json!({ "output": "printed\n", "result": null })),
            "printed"
        );

        let read = json!({
            "content": "one\ntwo\n",
            "first_line": 1,
            "last_line": 2,
            "total_lines": 9,
            "next_offset": 3
        });
        assert_eq!(output_text(&read), "one\ntwo\n… more at offset 3");
        assert_eq!(output_text(&json!({ "content": "plain" })), "plain");
        assert_eq!(
            output_text(&json!({
                "content": "only",
                "first_line": 1,
                "last_line": 1,
                "total_lines": 1
            })),
            "only"
        );

        let spilled = json!({
            "spilled_to_artifact": "art_1",
            "original_bytes": 5 * 1024 * 1024,
            "shape": { "output": "string(5242880 bytes)" },
            "read_hint": "read_artifact(artifact_id=\"art_1\", query=\"...\")",
            "head_preview": "head one\nhead two\n",
            "tail_preview": "tail one"
        });
        assert_eq!(
            output_text(&spilled),
            "spilled to artifact art_1 · 5.0 MiB\n\
             shape: {\"output\":\"string(5242880 bytes)\"}\n\
             read: read_artifact(artifact_id=\"art_1\", query=\"...\")\n\
             head:\nhead one\nhead two\n\
             tail:\ntail one"
        );

        let background = json!({
            "background_id": "bg_7",
            "status": "running",
            "note": "Read it with bash_output."
        });
        assert_eq!(
            output_text(&background),
            "background bg_7 · running\nRead it with bash_output."
        );

        assert_eq!(
            output_text(&json!({ "path": "a", "replacements": 1 })),
            "{\n  \"path\": \"a\",\n  \"replacements\": 1\n}"
        );
        assert_eq!(output_text(&json!([1, 2])), "[1,2]");
    }

    #[test]
    fn a_failed_result_shows_the_tail_of_long_output() {
        let output = (1..=10)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut block = ToolBlock::new("c1", "bash");
        block.args = json!({ "command": "cargo test" });
        block.status = ToolStatus::Failed;
        block.result = Some(json!({ "exit_code": 1, "output": output }));
        block.details = Some(json!({ "type": "command", "exit_code": 1 }));
        assert_eq!(
            texts(&tool_lines(&block, false)),
            [
                "✗ bash cargo test · error · exit 1",
                "  ⎿ line 5",
                "    line 6",
                "    line 7",
                "    line 8",
                "    line 9",
                "    line 10",
                "    … 4 more lines · ctrl+o expands",
            ]
        );
        let expanded = texts(&tool_lines(&block, true));
        assert_eq!(expanded.len(), 11);
        assert_eq!(expanded[1], "  ⎿ line 1");
        assert_eq!(expanded[10], "    line 10");
    }

    #[test]
    fn an_expanded_failed_result_starts_at_the_beginning_when_it_exceeds_the_limit() {
        let output = (1..=2005)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut block = ToolBlock::new("c1", "bash");
        block.args = json!({ "command": "cargo test" });
        block.status = ToolStatus::Failed;
        block.result = Some(json!({ "exit_code": 1, "output": output }));
        block.details = Some(json!({ "type": "command", "exit_code": 1 }));
        let expanded = texts(&tool_lines(&block, true));
        assert_eq!(expanded.len(), 2002);
        assert_eq!(expanded[1], "  ⎿ line 1");
        assert_eq!(expanded[2], "    line 2");
        assert_eq!(expanded[2000], "    line 2000");
        assert!(expanded[2001].contains("5 more lines"));
    }

    #[test]
    fn header_notes_are_styled_without_changing_text() {
        let (result, details) = edit_result();
        let mut edit = ToolBlock::new("c1", "edit");
        edit.args = json!({ "path": "src/lib.rs", "old_string": "x", "new_string": "y" });
        edit.status = ToolStatus::Done;
        edit.result = Some(result);
        edit.details = Some(details);
        let line = tool_header(&edit);
        assert_eq!(line.text, "● edit src/lib.rs · +1 -1");
        assert_eq!(
            line.spans
                .iter()
                .find(|s| s.text == "+1")
                .unwrap()
                .style
                .hue,
            Hue::Added
        );
        assert_eq!(
            line.spans
                .iter()
                .find(|s| s.text == "-1")
                .unwrap()
                .style
                .hue,
            Hue::Removed
        );
        let separator = line.spans.iter().find(|s| s.text == " · ").unwrap();
        assert_eq!(separator.style.hue, Hue::Muted);
        assert!(separator.style.dim);

        let mut command = ToolBlock::new("c2", "bash");
        command.args = json!({ "command": "cargo test" });
        command.status = ToolStatus::Failed;
        command.result = Some(json!({ "exit_code": 1, "output": "boom" }));
        command.details = Some(json!({
            "type": "command",
            "command": "cargo test",
            "exit_code": 1
        }));
        command.duration_ms = Some(3_400);
        let line = tool_header(&command);
        assert_eq!(line.text, "✗ bash cargo test · error · exit 1 · 3.4s");
        assert_eq!(
            line.spans
                .iter()
                .find(|s| s.text == "exit 1")
                .unwrap()
                .style
                .hue,
            Hue::Error
        );
        assert_eq!(
            texts(&tool_lines(&command, false)),
            ["✗ bash cargo test · error · exit 1 · 3.4s", "  ⎿ boom"]
        );
    }

    #[test]
    fn replayed_commands_take_duration_and_show_outcome_notes() {
        let calls = FrameEntryKind::AssistantToolCalls {
            text: None,
            calls: vec![PendingToolCall {
                call_id: "c1".into(),
                tool_name: "bash".into(),
                args: json!({ "command": "cargo test" }),
                approved: true,
                approved_by_person: false,
                args_error: None,
                reviewed: false,
                reviewed_args: None,
            }],
            reasoning_blocks: Vec::new(),
        };
        let result = FrameEntryKind::ToolResult(ToolCallResult {
            call_id: "c1".into(),
            tool_name: "bash".into(),
            content: json!({ "exit_code": 1, "sandboxed": true, "output": "out" }),
            is_error: false,
            trust: borril_kernel::TrustLevel::Trusted,
            denial_source: None,
            raw_byte_len: 0,
            details: None,
            attachments: Vec::new(),
        });
        let details = json!({
            "type": "command",
            "command": "cargo test",
            "exit_code": 1,
            "duration_ms": 2500
        });
        let entries = vec![entry(1, calls, None), entry(2, result, Some(details))];
        assert_eq!(
            texts(&Transcript::new(None, true).replay(&entries, false)),
            ["● bash cargo test · exit 1 · sandboxed · 2.5s", "  ⎿ out"]
        );

        let mut block = ToolBlock::new("c2", "bash");
        block.args = json!({ "command": "sleep 9" });
        block.status = ToolStatus::Done;
        block.result = Some(json!({
            "exit_code": null,
            "timed_out": true,
            "cancelled": true,
            "sandboxed": false,
            "output": ""
        }));
        block.details = Some(json!({
            "type": "command",
            "command": "sleep 9"
        }));
        assert_eq!(
            tool_header(&block).text,
            "● bash sleep 9 · timed out · cancelled · unsandboxed"
        );
        block.result = Some(json!({ "exit_code": 0, "sandboxed": true, "output": "" }));
        block.details = Some(json!({
            "type": "command",
            "command": "sleep 9",
            "exit_code": 0
        }));
        assert_eq!(tool_header(&block).text, "● bash sleep 9 · sandboxed");
        block.result = Some(json!({ "exit_code": 7, "output": "" }));
        block.details = Some(json!({
            "type": "command",
            "command": "sleep 9"
        }));
        assert_eq!(tool_header(&block).text, "● bash sleep 9 · exit 7");
        block.result = Some(json!({ "output": "" }));
        block.details = Some(json!({
            "type": "command",
            "command": "sleep 9",
            "exit_code": 2
        }));
        assert_eq!(tool_header(&block).text, "● bash sleep 9 · exit 2");
    }

    #[test]
    fn command_notes_ignore_other_tools_and_fall_back_to_stored_details() {
        let mut other = ToolBlock::new("c1", "lookup");
        other.args = json!({ "city": "Paris" });
        other.status = ToolStatus::Done;
        other.result = Some(json!({
            "sandboxed": false,
            "exit_code": 1,
            "timed_out": true,
            "cancelled": true
        }));
        other.details = Some(json!([{ "type": "diff", "path": "a.rs", "diff": DIFF }]));
        assert_eq!(tool_header(&other).text, "● lookup Paris · +1 -1");

        let mut plain_tool = ToolBlock::new("c2", "lookup");
        plain_tool.args = json!({ "city": "Paris" });
        plain_tool.status = ToolStatus::Done;
        plain_tool.result = Some(json!({ "sandboxed": false, "exit_code": 1 }));
        assert_eq!(tool_header(&plain_tool).text, "● lookup Paris");

        let mut old = ToolBlock::new("c3", "bash");
        old.args = json!({ "command": "sleep 9" });
        old.status = ToolStatus::Done;
        old.result = Some(json!({ "output": "" }));
        old.details = Some(json!({
            "type": "command",
            "command": "sleep 9",
            "exit_code": 1,
            "timed_out": true,
            "cancelled": true,
            "sandboxed": false
        }));
        assert_eq!(
            tool_header(&old).text,
            "● bash sleep 9 · exit 1 · timed out · cancelled · unsandboxed"
        );

        let mut bash = ToolBlock::new("c4", "bash");
        bash.args = json!({ "command": "sleep 9" });
        bash.status = ToolStatus::Done;
        bash.result = Some(json!({
            "exit_code": null,
            "timed_out": true,
            "cancelled": true,
            "sandboxed": false,
            "output": ""
        }));
        assert_eq!(
            tool_header(&bash).text,
            "● bash sleep 9 · timed out · cancelled · unsandboxed"
        );
    }

    #[test]
    fn collapsed_diffs_hint_expansion_and_list_multiple_files() {
        let long_diff = format!(
            "@@ -1,1 +1,30 @@\n{}",
            (1..=30).map(|i| format!("+line {i}\n")).collect::<String>()
        );
        let details = json!([
            { "type": "diff", "path": "a.rs", "diff": long_diff },
            { "type": "diff", "path": "b.rs", "diff": "@@ -1,1 +1,1 @@\n-x\n+y\n" },
            { "type": "truncated", "original_bytes": 5_242_880, "artifact_id": "art_123" }
        ]);
        let mut block = ToolBlock::new("c1", "edit");
        block.args = json!({ "path": "a.rs" });
        block.status = ToolStatus::Done;
        block.result = Some(json!({}));
        block.details = Some(details);
        let lines = texts(&tool_lines(&block, false));
        assert_eq!(lines[0], "● edit a.rs · +31 -1");
        assert_eq!(lines[1], "  ⎿ a.rs");
        assert!(lines.iter().any(|l| l == "    b.rs"));
        assert!(lines.iter().all(|l| !l.trim().is_empty()));
        assert!(
            lines
                .iter()
                .any(|l| l == "    … 16 more lines · ctrl+o expands")
        );
        assert_eq!(
            lines.last().unwrap(),
            "    output cut from 5.0 MiB · read artifact art_123"
        );
        let expanded = texts(&tool_lines(&block, true));
        assert!(!expanded.iter().any(|l| l.contains("ctrl+o expands")));
        assert!(!expanded.iter().any(|l| l.contains("more lines")));
        assert!(expanded.iter().any(|l| l == "    30 + line 30"));

        let huge_diff = format!("@@ -1,1 +1,2100 @@\n{}", "+x\n".repeat(2100));
        let mut huge = ToolBlock::new("c3", "edit");
        huge.args = json!({ "path": "huge.rs" });
        huge.status = ToolStatus::Done;
        huge.result = Some(json!({}));
        huge.details = Some(json!([{
            "type": "diff",
            "path": "huge.rs",
            "diff": huge_diff
        }]));
        let expanded = texts(&tool_lines(&huge, true));
        let note = expanded.iter().find(|l| l.contains("more lines")).unwrap();
        assert_eq!(note.trim_start(), "… 100 more lines");
        assert!(!note.contains("ctrl+o expands"));
    }

    #[test]
    fn singular_truncation_notes_say_one_more_line_and_keep_the_hint() {
        let long_diff = format!(
            "@@ -1,1 +1,15 @@\n{}",
            (1..=15).map(|i| format!("+line {i}\n")).collect::<String>()
        );
        let mut edit = ToolBlock::new("c1", "edit");
        edit.args = json!({ "path": "a.rs" });
        edit.status = ToolStatus::Done;
        edit.result = Some(json!({}));
        edit.details = Some(json!([{
            "type": "diff",
            "path": "a.rs",
            "diff": long_diff
        }]));
        let lines = texts(&tool_lines(&edit, false));
        assert!(
            lines
                .iter()
                .any(|l| l == "    … 1 more line · ctrl+o expands"),
            "{lines:?}"
        );

        let mut output = ToolBlock::new("c2", "bash");
        output.args = json!({ "command": "seq 4" });
        output.status = ToolStatus::Done;
        output.result = Some(json!({ "exit_code": 0, "output": "l1\nl2\nl3\nl4" }));
        let lines = texts(&tool_lines(&output, false));
        assert_eq!(
            lines,
            [
                "● bash seq 4",
                "  ⎿ l1",
                "    l2",
                "    l3",
                "    … 1 more line · ctrl+o expands",
            ]
        );
    }

    #[test]
    fn hostile_tool_output_never_carries_controls() {
        let mut block = ToolBlock::new("c\u{1b}[1m", "na\u{1b}]0;x\u{7}me");
        block.args = json!({ "path": "\u{9b}2Jp\u{202e}" });
        block.status = ToolStatus::Done;
        block.result = Some(json!({ "output": "\u{1b}[31mred\r\nline" }));
        block.details =
            Some(json!({ "type": "diff", "path": "\u{1b}[2J", "diff": "+\u{1b}]8;;x\u{7}y\n" }));
        let mut lines = tool_lines(&block, true);
        lines.extend(user_lines(
            "a\u{1b}[2Jb",
            &["\u{1b}[1mz".into()],
            Some("\u{202e}x"),
        ));
        for line in lines {
            assert!(
                !line.text.chars().any(|c| c.is_control()
                    || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')),
                "{:?}",
                line.text
            );
        }
    }

    #[test]
    fn replayed_steers_sender_and_attachment_names_are_preserved() {
        let mut entries = vec![
            FrameEntry {
                seq: 1,
                turn_id: "t1".into(),
                kind: FrameEntryKind::UserInput {
                    port_id: "chat".into(),
                    payload: json!({ "message": "from bob" }),
                    attachments: vec![ContentPart::Text {
                        text: crate::mention::file_part("notes.md", "hello"),
                    }],
                },
                metadata: EntryMetadata {
                    sender: Some("bob in terminal 7".into()),
                    ..EntryMetadata::default()
                },
            },
            FrameEntry {
                seq: 2,
                turn_id: "t1".into(),
                kind: FrameEntryKind::SystemNotice {
                    text: "redirect now".into(),
                },
                metadata: EntryMetadata {
                    is_steer: true,
                    sender: Some("ada in terminal 9".into()),
                    ..EntryMetadata::default()
                },
            },
        ];
        let lines = texts(&Transcript::new(None, true).replay(&entries, false));
        assert!(lines.contains(&"  + notes.md".to_string()), "{lines:?}");
        assert!(lines.contains(&"  from bob".to_string()), "{lines:?}");
        assert!(
            lines.contains(&"↳ redirect now (from ada)".to_string()),
            "{lines:?}"
        );
        let lines = texts(&Transcript::new(None, true).replay_with_label(
            &entries,
            false,
            Some("bob in terminal 7"),
        ));
        assert!(!lines.contains(&"  from bob".to_string()), "{lines:?}");
        let lines = texts(&Transcript::new(None, true).replay_with_label(
            &entries,
            false,
            Some("ada in terminal 12"),
        ));
        assert!(lines.contains(&"  from bob".to_string()), "{lines:?}");
        assert!(lines.contains(&"↳ redirect now".to_string()), "{lines:?}");
        entries.clear();
    }

    #[test]
    fn replayed_denied_aborted_guardrail_and_dedup_results_keep_their_shapes() {
        let call = |id: &str, name: &str, args: Value| PendingToolCall {
            call_id: id.into(),
            tool_name: name.into(),
            args,
            approved: true,
            approved_by_person: false,
            args_error: None,
            reviewed: false,
            reviewed_args: None,
        };
        let result = |call: &PendingToolCall, content: Value, is_error: bool, denial_source| {
            ToolCallResult {
                call_id: call.call_id.clone(),
                tool_name: call.tool_name.clone(),
                content,
                is_error,
                trust: borril_kernel::TrustLevel::Trusted,
                denial_source,
                raw_byte_len: 0,
                details: None,
                attachments: Vec::new(),
            }
        };
        let calls = vec![
            call("d", "rm", json!({ "path": "x" })),
            call("a", "bash", json!({ "command": "sleep 9" })),
            call("g", "write", json!({ "path": "x" })),
            call("u", "read", json!({ "path": "x" })),
        ];
        let entries = vec![
            entry(
                1,
                FrameEntryKind::AssistantToolCalls {
                    text: None,
                    calls: calls.clone(),
                    reasoning_blocks: Vec::new(),
                },
                None,
            ),
            entry(
                2,
                FrameEntryKind::ToolResult(result(
                    &calls[0],
                    json!({ "denied": "no" }),
                    true,
                    Some(DenialSource::User),
                )),
                None,
            ),
            entry(
                3,
                FrameEntryKind::ToolResult(result(
                    &calls[1],
                    json!({ "aborted": "cancelled" }),
                    true,
                    Some(DenialSource::User),
                )),
                None,
            ),
            entry(
                4,
                FrameEntryKind::ToolResult(result(
                    &calls[2],
                    json!({ "guardrail_refused": "too risky" }),
                    true,
                    Some(DenialSource::Policy),
                )),
                None,
            ),
            entry(
                5,
                FrameEntryKind::ToolResult(result(
                    &calls[3],
                    json!({ "deduplicated": true, "identical_to_call_id": "read_1", "original_bytes": 2048 }),
                    false,
                    None,
                )),
                Some(json!([{ "type": "file", "path": "x", "duration_ms": 1500 }])),
            ),
        ];
        let lines = texts(&Transcript::new(None, true).replay(&entries, false));
        assert!(
            lines.iter().any(|line| line == "✗ rm x · refused"),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(|line| line.contains("denied: no")),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("● bash") && line.contains("interrupted")),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(|line| line.contains("aborted: cancelled")),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("✗ write") && line.contains("error")),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("guardrail refused: too risky")),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(|line| line == "● read x · 1.5s"),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("duplicate result of read_1 · 2.0 KiB")),
            "{lines:?}"
        );
    }

    #[test]
    fn list_metadata_and_hostile_keys_appear_collapsed_and_expanded() {
        let many: Vec<Value> = (0..25)
            .map(|i| json!({ "path": format!("src/f{i}.rs") }))
            .collect();
        let result = json!({
            "files": many,
            "truncated": true,
            "protected": ["secrets/.env"],
            "protected_note": "secret files are masked",
            "skipped_protected_files": 2,
        });
        let text = output_text(&result);
        assert!(text.contains("truncated"), "{text}");
        assert!(text.contains("protected: secrets/.env"), "{text}");
        assert!(text.contains("note: secret files are masked"), "{text}");
        assert!(text.contains("skipped protected files: 2"), "{text}");

        let mut block = ToolBlock::new("c1", "glob");
        block.args = json!({ "pattern": "*" });
        block.status = ToolStatus::Done;
        block.result = Some(result);
        let collapsed = texts(&tool_lines(&block, false));
        assert!(
            collapsed.iter().any(|line| line.contains("truncated")),
            "{collapsed:?}"
        );
        assert!(
            collapsed
                .iter()
                .any(|line| line.contains("protected: secrets/.env")),
            "{collapsed:?}"
        );
        assert!(
            !collapsed.iter().any(|line| line.contains("f24.rs")),
            "{collapsed:?}"
        );
        let expanded = texts(&tool_lines(&block, true));
        assert!(
            expanded.iter().any(|line| line.contains("f24.rs")),
            "{expanded:?}"
        );
        assert!(
            expanded
                .iter()
                .any(|line| line.contains("skipped protected files: 2")),
            "{expanded:?}"
        );

        let hostile = output_text(&json!({
            "files": [{ "path": "", "name": "ok\u{1b}[2J", "\u{202e}bad\nkey": "v\n\u{1b}[31mx" }],
            "truncated": true,
        }));
        assert!(hostile.contains("ok"), "{hostile}");
        assert!(hostile.contains("bad key=v x"), "{hostile}");
        assert!(
            !hostile.contains('\u{1b}') && !hostile.contains('\u{202e}'),
            "{hostile}"
        );
    }
}
