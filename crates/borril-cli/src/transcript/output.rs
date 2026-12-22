//! What a tool returned, as the text a person reads.

use crate::sanitize::{clean, clean_line, truncate};
use serde_json::Value;

const LIST_DETAIL_LIMIT: usize = 4;

/// The text of a tool's result, its output field when it has one, else its JSON, and what the
/// result says about it, such as that a list was cut.
pub(super) fn output_parts(result: &Value, list_limit: usize) -> (String, Vec<String>) {
    let meta = result.as_object().map(list_meta_lines).unwrap_or_default();
    let text = match result {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Object(map) => {
            if is_spilled(map) {
                spilled_text(map)
            } else if is_background(map) {
                background_text(map)
            } else if is_read(map) {
                read_text(map)
            } else if let Some(shape) = shape_text(map) {
                shape
            } else if map.contains_key("result") && map.contains_key("output") {
                let mut text = python_text(map);
                append_stderr(map, &mut text);
                text
            } else {
                let main = [
                    "output", "stdout", "content", "text", "result", "error", "message",
                ]
                .iter()
                .find_map(|k| map.get(*k).and_then(Value::as_str));
                let answers = map.get("answers").and_then(Value::as_array);
                match main {
                    Some(main) => {
                        let mut text = main.to_string();
                        append_stderr(map, &mut text);
                        text
                    }
                    None if answers.is_some() => answers
                        .into_iter()
                        .flatten()
                        .map(answer_line)
                        .collect::<Vec<_>>()
                        .join("\n"),
                    None => match list_field(map) {
                        Some(items) => list_text(items, list_limit),
                        None => serde_json::to_string_pretty(result).unwrap_or_default(),
                    },
                }
            }
        }
        other => serde_json::to_string(other).unwrap_or_default(),
    };
    (clean(text.trim_end()), meta)
}

fn shape_text(map: &serde_json::Map<String, Value>) -> Option<String> {
    if let Some(reason) = map.get("denied") {
        return Some(format!("denied: {}", scalar_text(reason)));
    }
    if let Some(reason) = map.get("aborted") {
        return Some(format!("aborted: {}", scalar_text(reason)));
    }
    if let Some(reason) = map.get("guardrail_refused") {
        return Some(format!("guardrail refused: {}", scalar_text(reason)));
    }
    if map.get("deduplicated").and_then(Value::as_bool) == Some(true) {
        let prior = map
            .get("identical_to_call_id")
            .and_then(Value::as_str)
            .map(clean_line)
            .unwrap_or_else(|| "an earlier call".into());
        let bytes = map
            .get("original_bytes")
            .and_then(Value::as_u64)
            .map(|bytes| format!(" · {}", crate::status::size(bytes)))
            .unwrap_or_default();
        return Some(format!("duplicate result of {prior}{bytes}"));
    }
    None
}

fn list_meta_lines(map: &serde_json::Map<String, Value>) -> Vec<String> {
    if list_field(map).is_none() {
        return Vec::new();
    }
    let mut lines = Vec::new();
    if map.get("truncated").and_then(Value::as_bool) == Some(true) {
        lines.push("… truncated: more results were not shown".to_string());
    }
    if let Some(protected) = map.get("protected").filter(|value| !value_is_empty(value)) {
        let shown = match protected {
            Value::String(text) => clean_line(text),
            Value::Array(items) => items
                .iter()
                .map(scalar_text)
                .filter(|text| !text.trim().is_empty())
                .collect::<Vec<_>>()
                .join(", "),
            other => scalar_text(other),
        };
        if !shown.trim().is_empty() {
            lines.push(format!("protected: {shown}"));
        }
    }
    if let Some(note) = map
        .get("protected_note")
        .and_then(Value::as_str)
        .map(clean_line)
        .filter(|note| !note.trim().is_empty())
    {
        lines.push(format!("note: {note}"));
    }
    if let Some(skipped) = map
        .get("skipped_protected_files")
        .filter(|value| !value_is_empty(value))
    {
        let shown = match skipped {
            Value::Number(number) if number.as_u64() == Some(0) => None,
            Value::Array(items) => {
                let names: Vec<String> = items
                    .iter()
                    .map(scalar_text)
                    .filter(|text| !text.trim().is_empty())
                    .collect();
                (!names.is_empty()).then(|| names.join(", "))
            }
            Value::Bool(true) => Some("some files were skipped".into()),
            Value::Bool(false) => None,
            other => Some(scalar_text(other)),
        };
        if let Some(shown) = shown {
            lines.push(format!("skipped protected files: {shown}"));
        }
    }
    lines
}

fn append_stderr(map: &serde_json::Map<String, Value>, text: &mut String) {
    if let Some(err) = map.get("stderr").and_then(Value::as_str)
        && !err.trim().is_empty()
    {
        text.push('\n');
        text.push_str(err);
    }
}

fn value_is_empty(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(s) => s.trim().is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(m) => m.is_empty(),
        _ => false,
    }
}

fn value_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

fn python_text(map: &serde_json::Map<String, Value>) -> String {
    let output = map.get("output").map(value_text).unwrap_or_default();
    let result = map
        .get("result")
        .filter(|value| !value_is_empty(value))
        .map(|value| match value {
            Value::String(text) => text.trim_end().to_string(),
            other => serde_json::to_string(other).unwrap_or_default(),
        });
    let Some(result) = result else {
        return output;
    };
    let mut text = String::new();
    if !output.trim().is_empty() {
        text.push_str(output.trim_end());
        text.push('\n');
    }
    text.push_str("result: ");
    text.push_str(&result);
    text
}

fn is_read(map: &serde_json::Map<String, Value>) -> bool {
    map.get("content").is_some_and(Value::is_string)
        && ["first_line", "last_line", "total_lines", "next_offset"]
            .iter()
            .any(|k| map.get(*k).is_some_and(Value::is_number))
}

fn read_text(map: &serde_json::Map<String, Value>) -> String {
    let mut text = map
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if let Some(next) = map.get("next_offset").and_then(Value::as_u64) {
        let mut trimmed = text.trim_end().to_string();
        if !trimmed.is_empty() {
            trimmed.push('\n');
        }
        trimmed.push_str(&format!("… more at offset {next}"));
        text = trimmed;
    }
    append_stderr(map, &mut text);
    text
}

fn is_spilled(map: &serde_json::Map<String, Value>) -> bool {
    map.contains_key("spilled_to_artifact")
        || map
            .get("artifact_spill_failed")
            .and_then(Value::as_bool)
            .is_some_and(|failed| failed)
}

fn spilled_text(map: &serde_json::Map<String, Value>) -> String {
    let mut lines = Vec::new();
    if let Some(id) = map.get("spilled_to_artifact").and_then(Value::as_str) {
        let mut head = format!("spilled to artifact {}", clean_line(id));
        if let Some(bytes) = map.get("original_bytes").and_then(Value::as_u64) {
            head.push_str(&format!(" · {}", crate::status::size(bytes)));
        }
        lines.push(head);
    } else {
        let mut head = "output not shown inline".to_string();
        if let Some(bytes) = map.get("original_bytes").and_then(Value::as_u64) {
            head.push_str(&format!(" · {}", crate::status::size(bytes)));
        }
        lines.push(head);
    }
    if let Some(shape) = map.get("shape")
        && !shape.is_null()
    {
        let shape = match shape {
            Value::String(text) => clean_line(text),
            other => serde_json::to_string(other).unwrap_or_default(),
        };
        lines.push(format!("shape: {shape}"));
    }
    if let Some(hint) = map.get("read_hint").and_then(Value::as_str)
        && !hint.trim().is_empty()
    {
        lines.push(format!("read: {}", hint.trim_end()));
    }
    if let Some(head) = map.get("head_preview").and_then(Value::as_str)
        && !head.trim().is_empty()
    {
        lines.push("head:".to_string());
        lines.extend(head.trim_end().lines().map(str::to_string));
    }
    if let Some(tail) = map.get("tail_preview").and_then(Value::as_str)
        && !tail.trim().is_empty()
    {
        lines.push("tail:".to_string());
        lines.extend(tail.trim_end().lines().map(str::to_string));
    }
    lines.join("\n")
}

fn is_background(map: &serde_json::Map<String, Value>) -> bool {
    map.get("background_id").is_some_and(Value::is_string)
}

fn background_text(map: &serde_json::Map<String, Value>) -> String {
    let id = map
        .get("background_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut head = format!("background {}", clean_line(id));
    if let Some(status) = map.get("status").and_then(Value::as_str)
        && !status.trim().is_empty()
    {
        head.push_str(&format!(" · {}", clean_line(status)));
    }
    let mut lines = vec![head];
    if let Some(note) = map.get("note").and_then(Value::as_str)
        && !note.trim().is_empty()
    {
        lines.push(note.trim_end().to_string());
    }
    lines.join("\n")
}

fn list_field(map: &serde_json::Map<String, Value>) -> Option<&Vec<Value>> {
    ["files", "entries", "results"].iter().find_map(|key| {
        map.get(*key)
            .and_then(Value::as_array)
            .filter(|items| !items.is_empty())
    })
}

fn list_text(items: &[Value], limit: usize) -> String {
    let mut lines: Vec<String> = items
        .iter()
        .take(limit)
        .map(summarize_list_item)
        .filter(|line| !line.trim().is_empty())
        .collect();
    if items.len() > limit {
        lines.push(format!("… {} more", items.len() - limit));
    }
    lines.join("\n")
}

fn summarize_list_item(item: &Value) -> String {
    match item {
        Value::String(s) => clean_line(s),
        Value::Object(map) => summarize_list_object(map),
        other => clean_line(&serde_json::to_string(other).unwrap_or_default()),
    }
}

fn summarize_list_object(map: &serde_json::Map<String, Value>) -> String {
    const PRIMARY: &[&str] = &[
        "path",
        "file",
        "file_path",
        "name",
        "title",
        "url",
        "id",
        "key",
        "label",
    ];
    let primary = PRIMARY.iter().find_map(|key| {
        map.get(*key)
            .filter(|v| !value_is_empty(v) && !scalar_text(v).trim().is_empty())
            .map(|v| (*key, v))
    });
    let mut parts = Vec::new();
    if let Some((_, value)) = primary {
        parts.push(truncate(&scalar_text(value), 160));
    }
    let mut details = 0;
    for (key, value) in map {
        if let Some((primary_key, _)) = primary
            && primary_key == key.as_str()
        {
            continue;
        }
        if details >= LIST_DETAIL_LIMIT || value.is_null() {
            continue;
        }
        let text = match value {
            Value::String(s) => {
                let cleaned = clean_line(s);
                if cleaned.trim().is_empty() {
                    continue;
                }
                cleaned
            }
            Value::Bool(_) | Value::Number(_) => serde_json::to_string(value).unwrap_or_default(),
            _ => continue,
        };
        let key = clean_line(key);
        if key.trim().is_empty() {
            continue;
        }
        parts.push(format!("{key}={}", truncate(&text, 80)));
        details += 1;
    }
    if parts.is_empty() {
        clean_line(&serde_json::to_string(&Value::Object(map.clone())).unwrap_or_default())
    } else {
        parts.join(" · ")
    }
}

fn scalar_text(value: &Value) -> String {
    match value {
        Value::String(s) => clean_line(s),
        other => clean_line(&serde_json::to_string(other).unwrap_or_default()),
    }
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
