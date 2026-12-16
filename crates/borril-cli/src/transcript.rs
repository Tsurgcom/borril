//! The conversation as the terminal draws it, built the same way from live events and from
//! stored history.
//!
//! [`Transcript`] turns the pieces of a turn into lines: streamed Markdown, tool calls as
//! compact blocks with their diffs, and user messages. The interface feeds it live events,
//! and [`Transcript::replay`] feeds it stored entries through the same calls, so a terminal
//! that opens, attaches or resynchronises later draws the same blocks.

use crate::diff;
use crate::highlight::Highlighter;
use crate::markdown::Markdown;
use crate::sanitize::{clean, clean_line, truncate};
use crate::screen::{Line, Span, Tone};
use crate::status::duration_ms;
use crate::theme::{Hue, Style};
use borril_kernel::ContentPart;
use borril_kernel::frame::{FrameEntry, FrameEntryKind, HiddenRanges};
use serde_json::Value;
use std::collections::VecDeque;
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
const KEY_ARG_CHARS: usize = 80;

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
    Some(truncate(&clean_line(&text), KEY_ARG_CHARS))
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

/// The text a tool's result reads as: its output field when it has one, else its JSON.
pub fn output_text(result: &Value) -> String {
    let text = match result {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Object(map) => {
            let main = [
                "output", "stdout", "content", "text", "result", "error", "message",
            ]
            .iter()
            .find_map(|k| map.get(*k).and_then(Value::as_str));
            let answers = map.get("answers").and_then(Value::as_array);
            match main {
                None if answers.is_some() => answers
                    .into_iter()
                    .flatten()
                    .map(answer_line)
                    .collect::<Vec<_>>()
                    .join("\n"),
                Some(main) => {
                    let mut text = main.to_string();
                    if let Some(err) = map.get("stderr").and_then(Value::as_str)
                        && !err.trim().is_empty()
                    {
                        text.push('\n');
                        text.push_str(err);
                    }
                    text
                }
                None => serde_json::to_string(result).unwrap_or_default(),
            }
        }
        other => serde_json::to_string(other).unwrap_or_default(),
    };
    clean(text.trim_end())
}

fn answer_line(answer: &Value) -> String {
    let mut parts: Vec<String> = answer
        .get("selected")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|o| o.get("label").and_then(Value::as_str))
        .map(str::to_string)
        .collect();
    if let Some(text) = answer.get("text").and_then(Value::as_str) {
        parts.push(format!("“{text}”"));
    }
    let question = answer
        .get("question")
        .and_then(Value::as_str)
        .unwrap_or_default();
    format!("{question} → {}", parts.join(", "))
}

fn details_list(details: &Option<Value>) -> Vec<Value> {
    match details {
        Some(Value::Array(items)) => items.clone(),
        Some(item @ Value::Object(_)) => vec![item.clone()],
        _ => Vec::new(),
    }
}

/// The diffs among a tool's details, as `(path, diff)`.
pub fn diffs(details: &Option<Value>) -> Vec<(String, String)> {
    details_list(details)
        .into_iter()
        .filter(|d| d.get("type").and_then(Value::as_str) == Some("diff"))
        .filter_map(|d| {
            Some((
                clean_line(d.get("path")?.as_str()?),
                d.get("diff")?.as_str()?.to_string(),
            ))
        })
        .collect()
}

fn muted() -> Style {
    Style::hue(Hue::Muted).dim()
}

/// The header line of a tool block: name, key argument and status.
pub fn tool_header(block: &ToolBlock) -> Line {
    let (mark, hue) = match block.status {
        ToolStatus::Streaming | ToolStatus::Running => ("⏺", Hue::Accent),
        ToolStatus::Waiting => ("?", Hue::Warn),
        ToolStatus::Done => ("⏺", Hue::Success),
        ToolStatus::Failed => ("✗", Hue::Error),
        ToolStatus::Interrupted | ToolStatus::NoResult => ("⏺", Hue::Warn),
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
    let mut notes = Vec::new();
    match block.status {
        ToolStatus::Streaming => notes.push(format!(
            "writing {}",
            crate::status::size(block.args_text.len() as u64)
        )),
        ToolStatus::Running => notes.push("running".to_string()),
        ToolStatus::Waiting => notes.push("waiting for approval".to_string()),
        ToolStatus::Failed => notes.push("error".to_string()),
        ToolStatus::Interrupted => notes.push("interrupted".to_string()),
        ToolStatus::Refused => notes.push("refused".to_string()),
        ToolStatus::NoResult => notes.push("no result".to_string()),
        ToolStatus::Done => {}
    }
    for detail in details_list(&block.details) {
        if detail.get("type").and_then(Value::as_str) == Some("command")
            && let Some(code) = detail.get("exit_code").and_then(Value::as_i64)
            && code != 0
        {
            notes.push(format!("exit {code}"));
        }
    }
    let (added, removed) = diffs(&block.details).iter().fold((0, 0), |(a, r), (_, d)| {
        let (da, dr) = diff::stats(d);
        (a + da, r + dr)
    });
    if added + removed > 0 {
        notes.push(format!("+{added} -{removed}"));
    }
    if let Some(ms) = block.duration_ms {
        notes.push(duration_ms(ms));
    }
    if !notes.is_empty() {
        spans.push(Span::new(format!(" · {}", notes.join(" · ")), muted()));
    }
    Line::styled(spans)
}

fn body(lines: Vec<Line>) -> Vec<Line> {
    lines
        .into_iter()
        .enumerate()
        .map(|(i, line)| {
            let lead = if i == 0 { "  ⎿ " } else { "    " };
            let mut spans = vec![Span::new(lead, muted())];
            spans.extend(line.spans());
            Line::styled(spans)
        })
        .collect()
}

/// A tool block's lines, collapsed to a few lines of output or a short diff, or expanded
/// to all of it.
pub fn tool_lines(block: &ToolBlock, expanded: bool) -> Vec<Line> {
    let mut lines = vec![tool_header(block)];
    let mut inner = Vec::new();
    let diffs = diffs(&block.details);
    let failed = block.status == ToolStatus::Failed;
    if matches!(block.status, ToolStatus::Running | ToolStatus::Streaming) {
        inner.extend(
            block
                .progress
                .iter()
                .map(|p| Line::styled(vec![Span::new(p.clone(), muted())])),
        );
    } else if !diffs.is_empty() && !failed {
        let max = if expanded {
            EXPANDED_MAX
        } else {
            COLLAPSED_DIFF
        };
        for (i, (path, diff)) in diffs.iter().enumerate() {
            if diffs.len() > 1 || i > 0 {
                inner.push(Line::styled(vec![Span::new(
                    path.clone(),
                    Style::default().bold(),
                )]));
            }
            inner.extend(diff::render(diff, max));
        }
    } else if let Some(result) = &block.result {
        let text = output_text(result);
        let all: Vec<&str> = if text.is_empty() {
            Vec::new()
        } else {
            text.lines().collect()
        };
        let keep = match (expanded, failed) {
            (true, _) => EXPANDED_MAX,
            (false, true) => COLLAPSED_ERROR,
            (false, false) => COLLAPSED_OUTPUT,
        };
        let style = if failed {
            Style::hue(Hue::Error)
        } else {
            muted()
        };
        inner.extend(
            all.iter()
                .take(keep)
                .map(|l| Line::styled(vec![Span::new(*l, style)])),
        );
        if all.len() > keep {
            let hint = if expanded { "" } else { " · ctrl+o expands" };
            inner.push(Line::styled(vec![Span::new(
                format!("… {} more lines{hint}", all.len() - keep),
                muted(),
            )]));
        }
    }
    for detail in details_list(&block.details) {
        if detail.get("type").and_then(Value::as_str) == Some("truncated")
            && let Some(bytes) = detail.get("original_bytes").and_then(Value::as_u64)
        {
            inner.push(Line::styled(vec![Span::new(
                format!("output cut from {}", crate::status::size(bytes)),
                muted(),
            )]));
        }
    }
    lines.extend(body(inner));
    lines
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
                Span::new(lead, Style::hue(Hue::Accent).bold()),
                Span::new(clean_line(part), Style::default().bold()),
            ])
        })
        .collect();
    if !attachments.is_empty() {
        let names: Vec<String> = attachments.iter().map(|a| clean_line(a)).collect();
        lines.push(Line::new(format!("  + {}", names.join(", ")), Tone::Dim));
    }
    if let Some(from) = from {
        lines.push(Line::new(format!("  from {}", clean_line(from)), Tone::Dim));
    }
    lines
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
    }
}

fn user_text(payload: &Value) -> Option<String> {
    match payload {
        Value::String(s) => Some(s.clone()),
        Value::Object(map) => ["message", "text", "content"]
            .into_iter()
            .find_map(|k| map.get(k).and_then(Value::as_str))
            .map(str::to_string),
        _ => None,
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
        }
    }

    /// Feeds a piece of the reply.
    pub fn message_delta(&mut self, delta: &str) -> Vec<Line> {
        let mut out = self.flush_reasoning();
        out.extend(self.text.push(delta));
        out
    }

    /// Ends the reply, rendering `text` first when it did not stream.
    pub fn message_end(&mut self, text: Option<&str>) -> Vec<Line> {
        let mut out = self.flush_reasoning();
        if let Some(text) = text {
            out.extend(self.text.push(text));
        }
        out.extend(self.text.finish());
        out
    }

    /// Starts the model's next step: calls of the last step still open without a result,
    /// such as one whose arguments were invalid, end as having none.
    pub fn next_step(&mut self) -> Vec<Line> {
        for block in &mut self.open {
            if matches!(block.status, ToolStatus::Running | ToolStatus::Waiting) {
                block.status = ToolStatus::NoResult;
            }
        }
        self.commit_ready()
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
        let mut out = self.text.finish();
        self.reasoning.push_str(delta);
        while let Some(pos) = self.reasoning.find('\n') {
            let line: String = self.reasoning.drain(..=pos).collect();
            out.push(Line::new(clean_line(&line), Tone::Dim));
        }
        out
    }

    fn flush_reasoning(&mut self) -> Vec<Line> {
        if self.reasoning.is_empty() {
            return Vec::new();
        }
        let line = std::mem::take(&mut self.reasoning);
        vec![Line::new(clean_line(&line), Tone::Dim)]
    }

    /// Ends any text still streaming.
    pub fn flush(&mut self) -> Vec<Line> {
        let mut out = self.flush_reasoning();
        out.extend(self.text.finish());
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
        if self.finished(call_id) {
            return Vec::new();
        }
        let mut out = self.flush();
        let block = self.block(call_id, name);
        block.status = if is_error {
            ToolStatus::Failed
        } else {
            ToolStatus::Done
        };
        block.result = Some(result.clone());
        block.duration_ms = duration_ms;
        block.details = details;
        block.progress.clear();
        out.extend(self.commit_ready());
        out
    }

    fn commit(&mut self, block: ToolBlock) -> Vec<Line> {
        let lines = if self.show_tools {
            tool_lines(&block, false)
        } else {
            Vec::new()
        };
        self.done.push_back(block);
        while self.done.len() > KEPT_BLOCKS {
            self.done.pop_front();
        }
        lines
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
    }

    /// Drops the reply and calls that a restarted model stream replaces.
    pub fn reset_stream(&mut self) {
        self.text = Markdown::new(self.highlighter.clone());
        self.reasoning.clear();
        self.open.retain(|b| b.status != ToolStatus::Streaming);
    }

    /// The lines still changing: the unfinished Markdown block and the open calls.
    pub fn live(&self) -> Vec<Line> {
        let mut lines = Vec::new();
        if !self.reasoning.is_empty() {
            lines.push(Line::new(clean_line(&self.reasoning), Tone::Dim));
        }
        lines.extend(self.text.preview());
        if self.show_tools {
            for block in &self.open {
                lines.extend(tool_lines(block, false));
            }
        }
        lines
    }

    /// The finished block `back` blocks before the latest, counted from 1, fully expanded.
    pub fn expand(&self, back: usize) -> Option<Vec<Line>> {
        let index = self.done.len().checked_sub(back.max(1))?;
        Some(tool_lines(&self.done[index], true))
    }

    /// Rebuilds the lines of stored entries, the same way live events draw them.
    ///
    /// Calls with no stored result are drawn as interrupted unless `turn_running` says the
    /// turn is still going.
    pub fn replay(&mut self, entries: &[FrameEntry], turn_running: bool) -> Vec<Line> {
        let hidden = HiddenRanges::from_markers(entries);
        let mut out = Vec::new();
        for entry in entries.iter().filter(|e| !hidden.hides(e)) {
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
                        out.push(Line::new(format!("↳ {}", clean_line(&text)), Tone::Dim));
                        continue;
                    }
                    let names: Vec<String> = attachments.iter().map(attachment_name).collect();
                    out.extend(user_lines(text.trim(), &names, None));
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
                    out.extend(
                        self.tool_finished(
                            &result.call_id,
                            &result.tool_name,
                            &result.content,
                            result.is_error,
                            None,
                            entry
                                .metadata
                                .tool_details
                                .clone()
                                .or(result.details.clone()),
                        ),
                    );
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
        block.result = Some(json!({ "output": "l1\nl2\nl3\nl4\nl5" }));
        block.details = Some(json!({ "type": "command", "command": "cargo test", "exit_code": 1 }));
        assert_eq!(
            texts(&tool_lines(&block, false)),
            [
                "⏺ bash cargo test · exit 1 · 3.4s",
                "  ⎿ l1",
                "    l2",
                "    l3",
                "    … 2 more lines · ctrl+o expands",
            ]
        );
        assert_eq!(tool_lines(&block, true).len(), 6);
        block.status = ToolStatus::Failed;
        block.result = Some(json!("boom\u{1b}[2J"));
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
                "⏺ edit src/lib.rs · +1 -1",
                "  ⎿ 1   fn a() {}",
                "    2 - fn b() {}",
                "    2 + fn b() -> u8 { 1 }",
            ]
        );
        let mut running = ToolBlock::new("c2", "write");
        running.args_text = "{\"path\":\"src/ma".into();
        assert_eq!(
            texts(&tool_lines(&running, false)),
            ["⏺ write src/ma · writing 15 B"]
        );
        running.status = ToolStatus::Running;
        running.args = json!({ "path": "src/main.rs" });
        running.progress = VecDeque::from(vec!["compiling".to_string()]);
        assert_eq!(
            texts(&tool_lines(&running, false)),
            ["⏺ write src/main.rs · running", "  ⎿ compiling"]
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
            ["⏺ read a · 7ms", "  ⎿ A", "⏺ read b · 5ms", "  ⎿ B"]
        );
        assert_eq!(texts(&t.expand(2).unwrap())[0], "⏺ read a · 7ms");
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
            ["✗ rm x · refused", "⏺ read b", "  ⎿ B"]
        );
        t.tool_started("c", "bad", &json!({}));
        let next = t.tool_args("d", "read", "{");
        assert_eq!(texts(&next), ["⏺ bad · no result"]);
        assert_eq!(texts(&t.live()), ["⏺ read · writing 1 B"]);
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
        let mut drawn = user_lines("fix it", &["notes.md".to_string()], None);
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
            "⏺ edit src/lib.rs · interrupted"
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
        });
        let entries = vec![entry(1, calls(&["c1", "c2"]), None), entry(2, result, None)];
        assert!(
            t.replay(&entries, true).is_empty(),
            "drawn blocks are skipped"
        );
        t.reset();
        assert_eq!(t.replay(&entries, true), live);
        assert_eq!(texts(&t.live()), ["⏺ read b · running"]);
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
            for span in line.spans() {
                assert!(
                    !span.text.chars().any(|c| c.is_control()
                        || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')),
                    "{:?}",
                    span.text
                );
            }
        }
    }
}
