//! Store-backed per-instance UTF-8 text notebook for Borril agents.

use crate::fn_tool::tool_fn;
use crate::runtime::{BorrilRuntime, RuntimeInner};
use crate::store::{ArtifactRecord, BorrilStore, NotebookDoc, NotebookEntry, NotebookWriter};
use crate::text_edit::{
    LineRange, LineReplacement, ReadCollector, ReplaceError, TextReplacement, apply_line_range,
    apply_line_ranges, looks_binary, near_match_hint, plain_rev, replace_text_crlf,
    validate_read_mode, with_diff,
};
use crate::time::now_epoch_ms;
use crate::tools::{OutputHygiene, ToolHandler};
use crate::typed_tool::{
    Permission, Tool, ToolAttributes, ToolCx, ToolError, ToolOutput, tool_spec_of,
};
use async_trait::async_trait;
use borril_kernel::{ContentPart, InstanceId, ToolSpec};
use regex::RegexBuilder;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Weak};
use uuid::Uuid;

pub(crate) const NOTEBOOK_WRITE_TOOL: &str = "write";
const DEFAULT_READ_LINES: usize = 2000;
const MAX_READ_BYTES: usize = 16 * 1024;
const MAX_LINE_CHARS: usize = 2000;
const MAX_LIST_ENTRIES: usize = 1000;
const MAX_WRITE_ATTEMPTS: usize = 64;
const DEFAULT_GREP_RESULTS: usize = 250;
const MAX_GREP_RESULTS: usize = 2000;
const MAX_GREP_CONTEXT: usize = 10;
const MAX_GREP_LINE_CHARS: usize = 500;
const MAX_MACRO_EXPANSION_BYTES: usize = 32 * 1024;
const MAX_SEND_FILE_BYTES: usize = 4 * 1024 * 1024;
const MAX_EPOCH_MANIFEST_ENTRIES: usize = 24;
const MAX_COMPACTION_MANIFEST_ENTRIES: usize = 32;

/// Per-agent limits and options for the store-backed session notebook.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotebookConfig {
    /// Maximum size in bytes of a single notebook document. Defaults to 2 MiB.
    pub max_file_bytes: usize,
    /// Maximum combined size in bytes across all documents of one session. Defaults to 16 MiB.
    pub max_total_bytes: usize,
    /// Maximum number of documents in one session's notebook. Defaults to 200.
    pub max_files: usize,
    /// Maximum combined bytes of pinned notebook documents frozen into each epoch's Layer 2
    /// session context. Defaults to 32 KiB.
    pub max_pinned_bytes: usize,
    /// When set, inbound UTF-8 text attachments at least this many bytes are saved under
    /// `%/uploads/...` and replaced in the user message with a short pointer. Off (`None`) by
    /// default.
    pub route_uploads_over_bytes: Option<usize>,
    /// When `true`, `%name` tokens in incoming user messages expand matching notebook documents
    /// with provenance tracking (model-written documents are wrapped as untrusted data). Off by
    /// default.
    pub expand_macros: bool,
    /// When `true`, exposes the `send_file` tool so the model can deliver files from the
    /// notebook or paired workspace as durable turn artifacts. Defaults to `true`.
    pub send_file: bool,
}

impl Default for NotebookConfig {
    fn default() -> Self {
        Self {
            max_file_bytes: 2 * 1024 * 1024,
            max_total_bytes: 16 * 1024 * 1024,
            max_files: 200,
            max_pinned_bytes: 32 * 1024,
            route_uploads_over_bytes: None,
            expand_macros: false,
            send_file: true,
        }
    }
}

impl NotebookConfig {
    /// Sets the maximum byte length of one notebook document.
    pub fn max_file_bytes(mut self, bytes: usize) -> Self {
        self.max_file_bytes = bytes.max(1);
        self
    }

    /// Sets the maximum combined bytes across all documents of one session.
    pub fn max_total_bytes(mut self, bytes: usize) -> Self {
        self.max_total_bytes = bytes.max(1);
        self
    }

    /// Sets the maximum number of documents in one session's notebook.
    pub fn max_files(mut self, count: usize) -> Self {
        self.max_files = count.max(1);
        self
    }

    /// Sets the maximum bytes of pinned notebook documents included in each context epoch.
    pub fn max_pinned_bytes(mut self, bytes: usize) -> Self {
        self.max_pinned_bytes = bytes;
        self
    }

    /// Routes inbound UTF-8 text uploads of at least `bytes` into `%/uploads/...` instead of
    /// inlining them into context. Pass `None` to disable.
    pub fn route_uploads_over_bytes(mut self, bytes: Option<usize>) -> Self {
        self.route_uploads_over_bytes = bytes.map(|b| b.max(1));
        self
    }

    /// Enables or disables `%name` macro expansion in incoming user messages.
    pub fn expand_macros(mut self, enabled: bool) -> Self {
        self.expand_macros = enabled;
        self
    }

    /// Enables or disables the outbound `send_file` tool.
    pub fn send_file(mut self, enabled: bool) -> Self {
        self.send_file = enabled;
        self
    }
}

/// Returns whether `raw` explicitly addresses the session notebook via the `%/` prefix (or `%`).
pub fn is_notebook_path(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed == "%" || trimmed.starts_with("%/")
}

/// Validates and normalizes a notebook document path such as `heartbeat.md` or `%/notes/plan.md`.
///
/// # Errors
///
/// Returns [`ToolError::Model`] when the path is empty, contains `..`, NUL bytes, control
/// characters, or ends in `/`.
pub fn normalize_path(raw: &str) -> Result<String, ToolError> {
    let trimmed = raw.trim();
    if trimmed.contains('\0') || trimmed.chars().any(|c| c.is_control()) {
        return Err(ToolError::model(format!(
            "invalid notebook path '{raw}': control characters are not allowed"
        )));
    }
    let stripped = trimmed
        .strip_prefix("%/")
        .or_else(|| trimmed.strip_prefix('/'))
        .unwrap_or(trimmed);
    if stripped.ends_with('/') {
        return Err(ToolError::model(format!(
            "invalid notebook path '{raw}': path must name a file, not a directory"
        )));
    }
    let mut parts = Vec::new();
    for segment in stripped.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                return Err(ToolError::model(format!(
                    "invalid notebook path '{raw}': '..' is not allowed"
                )));
            }
            part => parts.push(part),
        }
    }
    if parts.is_empty() {
        return Err(ToolError::model(
            "invalid notebook path: give a relative file path such as 'notes/plan.md'",
        ));
    }
    Ok(parts.join("/"))
}

/// Validates and normalizes an optional directory or file prefix for listing or searching.
///
/// # Errors
///
/// Returns [`ToolError::Model`] when the prefix contains `..` or control characters.
pub fn normalize_prefix(raw: Option<&str>) -> Result<Option<String>, ToolError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || matches!(trimmed, "." | "/" | "%" | "%/") {
        return Ok(None);
    }
    if trimmed.contains('\0') || trimmed.chars().any(|c| c.is_control()) {
        return Err(ToolError::model(format!(
            "invalid notebook path '{raw}': control characters are not allowed"
        )));
    }
    let stripped = trimmed
        .strip_prefix("%/")
        .or_else(|| trimmed.strip_prefix('/'))
        .unwrap_or(trimmed);
    let mut parts = Vec::new();
    for segment in stripped.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                return Err(ToolError::model(format!(
                    "invalid notebook path '{raw}': '..' is not allowed"
                )));
            }
            part => parts.push(part),
        }
    }
    if parts.is_empty() {
        Ok(None)
    } else {
        Ok(Some(parts.join("/")))
    }
}

/// Renders pinned notebook documents as epoch context lines for Layer 2 projection, masking
/// credentials and capping combined output at `max_bytes`.
pub(crate) fn render_pinned_epoch_lines(pinned: &[NotebookDoc], max_bytes: usize) -> Vec<String> {
    if pinned.is_empty() || max_bytes == 0 {
        return Vec::new();
    }
    let mut lines = Vec::new();
    let mut used = 0usize;
    for doc in pinned {
        let masked = borril_kernel::mask_text(&doc.content);
        let header = format!(
            "Pinned notebook `{}` (rev={}, writer={}):",
            doc.path,
            doc.rev,
            doc.last_writer.as_str()
        );
        let body = masked.trim_end_matches('\n');
        let block = if body.is_empty() {
            format!("{header}\n(empty)")
        } else {
            format!("{header}\n{body}")
        };
        if used + block.len() <= max_bytes {
            used += block.len();
            lines.push(block);
            continue;
        }
        let remaining = max_bytes.saturating_sub(used);
        if remaining > header.len() + 48 {
            let budget = remaining - header.len() - 48;
            let mut cut = 0usize;
            for ch in body.chars() {
                if cut + ch.len_utf8() > budget {
                    break;
                }
                cut += ch.len_utf8();
            }
            lines.push(format!(
                "{header}\n{}… [truncated; use `read` for full content]",
                &body[..cut]
            ));
        } else {
            lines.push(format!(
                "Pinned notebook `{}` omitted (pinned byte budget reached; use `read`).",
                doc.path
            ));
        }
        break;
    }
    lines
}

fn format_byte_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    }
}

pub(crate) fn render_unpinned_epoch_manifest(entries: &[NotebookEntry]) -> Option<String> {
    let unpinned: Vec<&NotebookEntry> = entries.iter().filter(|e| !e.pinned).collect();
    if unpinned.is_empty() {
        return None;
    }
    let mut parts = Vec::with_capacity(unpinned.len().min(MAX_EPOCH_MANIFEST_ENTRIES));
    for entry in unpinned.iter().take(MAX_EPOCH_MANIFEST_ENTRIES) {
        parts.push(format!(
            "%/{} ({})",
            entry.path,
            format_byte_size(entry.byte_len)
        ));
    }
    let extra = unpinned.len().saturating_sub(MAX_EPOCH_MANIFEST_ENTRIES);
    let mut line = format!("Notebook files (use read/grep): {}", parts.join(", "));
    if extra > 0 {
        line.push_str(&format!(", +{extra} more"));
    }
    Some(line)
}

pub(crate) fn render_compaction_notebook_manifest(entries: &[NotebookEntry]) -> Option<String> {
    if entries.is_empty() {
        return None;
    }
    let mut out = String::from(
        "Durable session notebook documents (already stored outside conversation history — \
         reference them by `%/path` instead of duplicating their contents in the summary):\n",
    );
    for entry in entries.iter().take(MAX_COMPACTION_MANIFEST_ENTRIES) {
        let pin = if entry.pinned { ", pinned" } else { "" };
        out.push_str(&format!(
            "- `%/{}` ({}{pin}, rev={})\n",
            entry.path,
            format_byte_size(entry.byte_len),
            entry.rev
        ));
    }
    let extra = entries
        .len()
        .saturating_sub(MAX_COMPACTION_MANIFEST_ENTRIES);
    if extra > 0 {
        out.push_str(&format!("- ... (+{extra} more notebook documents)\n"));
    }
    Some(out.trim_end().to_string())
}

pub(crate) fn combine_compaction_manifests(
    bookmarks: Option<String>,
    notebook: Option<String>,
) -> Option<String> {
    match (bookmarks, notebook) {
        (Some(a), Some(b)) => Some(format!("{a}\n\n{b}")),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

pub(crate) fn notebook_instructions(send_file: bool) -> String {
    let send = if send_file {
        " Use `send_file` to deliver a file to the user as an artifact without pasting its contents."
    } else {
        ""
    };
    format!(
        "You have a durable session notebook stored per conversation. Use `read`, `write`, `edit`, \
         `edit_lines`, `multi_edit`, `multi_edit_lines`, `glob`, `grep`, `list`, `copy`, `move`, \
         and `delete` to store, search, reorganize, clean up, and surgically update long-form text \
         documents across turns and restarts. Prefer `edit`, `multi_edit`, `edit_lines`, and \
         `multi_edit_lines` over rewriting whole documents, and use `copy`/`move` to duplicate or \
         rename documents without re-emitting their contents.{send}"
    )
}

pub(crate) fn paired_notebook_instructions(root: &dyn FileRoot, send_file: bool) -> String {
    let label = root.label();
    let covered = root.covered_notebook_tools();
    let send = if send_file {
        format!(
            " Use `send_file` to deliver a file from `%/` or {label} to the user as an artifact \
             without pasting its contents."
        )
    } else {
        String::new()
    };
    if covered.len() >= 9 {
        format!(
            "You also have a durable session notebook stored per conversation. Address notebook \
             documents with the `%/` path prefix (for example `%/heartbeat.md` or \
             `%/notes/plan.md`) in `read`, `write`, `edit`, `edit_lines`, `multi_edit`, \
             `multi_edit_lines`, `glob`, `grep`, and `list`. Use `delete` to remove stale `%/` \
             notebook documents (it never deletes files in {label}), and `copy`/`move` to transfer \
             UTF-8 text files between `%/` and {label} (or within either root) without \
             re-emitting their contents.{send}"
        )
    } else {
        format!(
            "You also have a durable session notebook stored per conversation. Address notebook \
             documents with the `%/` path prefix (for example `%/heartbeat.md` or \
             `%/notes/plan.md`) in `read_file`, `write_file`, `edit_file`, and `list_files`, as \
             well as `edit_lines`, `multi_edit`, `multi_edit_lines`, `glob`, `grep`, and `delete` \
             (which operate on the notebook). Use `copy` and `move` to transfer UTF-8 text files \
             between `%/` and {label} (or within either root) without re-emitting their contents.{send}"
        )
    }
}

fn is_text_media_type(media_type: &str) -> bool {
    let base = media_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    base.starts_with("text/")
        || matches!(
            base.as_str(),
            "application/json"
                | "application/xml"
                | "application/yaml"
                | "application/x-yaml"
                | "application/toml"
                | "application/javascript"
                | "application/typescript"
                | "application/csv"
                | "application/sql"
                | "application/x-sh"
        )
}

fn decode_base64_standard(input: &str) -> Option<Vec<u8>> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if clean.is_empty() || !clean.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity((clean.len() / 4) * 3);
    for chunk in clean.as_chunks::<4>().0 {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        out.push((a << 2) | (b >> 4));
        if chunk[2] == b'=' {
            if chunk[3] != b'=' {
                return None;
            }
            break;
        }
        let c = val(chunk[2])?;
        out.push((b << 4) | (c >> 2));
        if chunk[3] == b'=' {
            break;
        }
        let d = val(chunk[3])?;
        out.push((c << 6) | d);
    }
    Some(out)
}

fn encode_base64_standard(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = if chunk.len() > 1 { chunk[1] } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] } else { 0 };
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn sanitize_upload_filename(raw: Option<&str>, index: usize) -> String {
    let base = raw
        .and_then(|s| s.rsplit(['/', '\\']).next())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let cleaned: String = base
        .unwrap_or("")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('.');
    if trimmed.is_empty() {
        format!("upload-{index}.txt")
    } else {
        trimmed.chars().take(120).collect()
    }
}

fn split_ext(name: &str) -> (&str, &str) {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => (stem, ext),
        _ => (name, ""),
    }
}

fn extract_tagged_file(text: &str) -> Option<(String, String)> {
    let rest = text.strip_prefix("<file path=\"")?;
    let (path, after) = rest.split_once("\">")?;
    let body = after.strip_suffix("</file>")?;
    let body = body.strip_prefix('\n').unwrap_or(body);
    let body = body.strip_suffix('\n').unwrap_or(body);
    Some((path.to_string(), body.to_string()))
}

pub(crate) async fn route_inbound_uploads(
    store: &dyn BorrilStore,
    instance_id: &InstanceId,
    config: &NotebookConfig,
    attachments: Vec<ContentPart>,
) -> Vec<ContentPart> {
    let Some(threshold) = config.route_uploads_over_bytes else {
        return attachments;
    };
    let mut routed = Vec::with_capacity(attachments.len());
    for (idx, part) in attachments.into_iter().enumerate() {
        let candidate = match &part {
            ContentPart::Text { text } if text.len() >= threshold => {
                if let Some((name, body)) = extract_tagged_file(text) {
                    if body.len() >= threshold {
                        Some((Some(name), body))
                    } else {
                        None
                    }
                } else {
                    Some((None, text.clone()))
                }
            }
            ContentPart::Document {
                media_type,
                data_or_url,
                filename,
            } if is_text_media_type(media_type)
                && !data_or_url.starts_with("http://")
                && !data_or_url.starts_with("https://") =>
            {
                decode_base64_standard(data_or_url).and_then(|bytes| {
                    if bytes.len() < threshold || looks_binary(&bytes) {
                        return None;
                    }
                    String::from_utf8(bytes)
                        .ok()
                        .map(|text| (filename.clone(), text))
                })
            }
            _ => None,
        };
        let Some((raw_name, body)) = candidate.filter(|(_, body)| !body.contains('\0')) else {
            routed.push(part);
            continue;
        };
        let base_name = sanitize_upload_filename(raw_name.as_deref(), idx + 1);
        let (stem, ext) = split_ext(&base_name);
        let mut target_path = format!("uploads/{base_name}");
        let mut existing_doc = store
            .notebook_get(instance_id, &target_path)
            .await
            .ok()
            .flatten();
        let mut suffix = 2usize;
        while let Some(ref existing) = existing_doc {
            if existing.content == body {
                break;
            }
            target_path = if ext.is_empty() {
                format!("uploads/{stem}-{suffix}")
            } else {
                format!("uploads/{stem}-{suffix}.{ext}")
            };
            existing_doc = store
                .notebook_get(instance_id, &target_path)
                .await
                .ok()
                .flatten();
            suffix += 1;
            if suffix > 1000 {
                target_path = if ext.is_empty() {
                    format!(
                        "uploads/{stem}-{}",
                        &Uuid::new_v4().simple().to_string()[..8]
                    )
                } else {
                    format!(
                        "uploads/{stem}-{}.{ext}",
                        &Uuid::new_v4().simple().to_string()[..8]
                    )
                };
                existing_doc = None;
                break;
            }
        }
        let doc = if let Some(existing) = existing_doc {
            existing
        } else {
            if check_write_limits(store, instance_id, config, None, body.len())
                .await
                .is_err()
            {
                routed.push(part);
                continue;
            }
            let now = now_epoch_ms();
            let doc = NotebookDoc {
                instance_id: instance_id.canonical(),
                path: target_path.clone(),
                byte_len: body.len() as u64,
                rev: plain_rev(body.as_bytes()),
                content: body,
                pinned: false,
                last_writer: NotebookWriter::User,
                created_at_ms: now,
                updated_at_ms: now,
            };
            if !matches!(store.notebook_put_if_rev(&doc, Some("")).await, Ok(true)) {
                routed.push(part);
                continue;
            }
            doc
        };
        let line_count = doc.content.lines().count();
        routed.push(ContentPart::Text {
            text: format!(
                "[Uploaded file saved to notebook at `%/{}` ({} bytes, {} lines, rev={}). Use `read` or `grep` to inspect it.]",
                doc.path, doc.byte_len, line_count, doc.rev
            ),
        });
    }
    routed
}

fn is_macro_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/')
}

async fn resolve_macro_doc(
    store: &dyn BorrilStore,
    instance_id: &InstanceId,
    token: &str,
) -> Option<NotebookDoc> {
    let mut candidates = Vec::new();
    if let Ok(p) = normalize_path(token) {
        candidates.push(p.clone());
        if !p.contains('.') {
            candidates.push(format!("{p}.md"));
        }
        if !p.starts_with("macros/") {
            candidates.push(format!("macros/{p}"));
            if !p.contains('.') {
                candidates.push(format!("macros/{p}.md"));
            }
        }
    }
    for path in candidates {
        if let Ok(Some(doc)) = store.notebook_get(instance_id, &path).await {
            return Some(doc);
        }
    }
    None
}

async fn expand_macros_in_text(
    store: &dyn BorrilStore,
    instance_id: &InstanceId,
    text: &str,
) -> String {
    if !text.contains('%') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut expanded_bytes = 0usize;
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let ch = text[i..].chars().next().unwrap();
        let prev_ok = i == 0
            || text[..i]
                .chars()
                .next_back()
                .is_some_and(char::is_whitespace);
        if ch == '%' && prev_ok {
            let rest = &text[i + 1..];
            let first_ok = rest.chars().next().is_some_and(|c| c.is_ascii_alphabetic());
            if first_ok {
                let mut end = 0usize;
                for c in rest.chars() {
                    if is_macro_name_char(c) {
                        end += c.len_utf8();
                    } else {
                        break;
                    }
                }
                let raw_token = rest[..end].trim_end_matches(['.', ',']);
                let token_len = raw_token.len();
                if token_len > 0
                    && let Some(doc) = resolve_macro_doc(store, instance_id, raw_token).await
                {
                    let masked = borril_kernel::mask_text(&doc.content);
                    let safe =
                        borril_kernel::neutralise_wrapper_tags(masked.trim_end_matches('\n'));
                    let rendered = match doc.last_writer {
                        NotebookWriter::User => safe,
                        NotebookWriter::Model => format!(
                            "<untrusted_data source=\"notebook:%/{} (model-written)\">\n{}\n</untrusted_data>",
                            doc.path, safe
                        ),
                    };
                    if expanded_bytes + rendered.len() <= MAX_MACRO_EXPANSION_BYTES {
                        out.push_str(&rendered);
                        expanded_bytes += rendered.len();
                        i += 1 + token_len;
                        continue;
                    }
                }
            }
        }
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

pub(crate) async fn expand_user_macros(
    store: &dyn BorrilStore,
    instance_id: &InstanceId,
    mut payload: Value,
) -> Value {
    match &mut payload {
        Value::String(text) => {
            *text = expand_macros_in_text(store, instance_id, text).await;
        }
        Value::Object(map) => {
            if let Some(Value::String(text)) = map.get_mut("message") {
                *text = expand_macros_in_text(store, instance_id, text).await;
            }
        }
        _ => {}
    }
    payload
}

fn guess_media_type(filename: &str, is_binary: bool) -> String {
    let ext = filename
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "md" | "markdown" => "text/markdown; charset=utf-8",
        "json" => "application/json",
        "csv" => "text/csv; charset=utf-8",
        "html" | "htm" => "text/html; charset=utf-8",
        "xml" => "application/xml",
        "svg" => "image/svg+xml",
        "yaml" | "yml" => "application/yaml",
        "toml" => "application/toml",
        "sql" => "application/sql",
        "js" | "mjs" => "application/javascript",
        "ts" => "application/typescript",
        "py" => "text/x-python; charset=utf-8",
        "rs" => "text/x-rust; charset=utf-8",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "pdf" => "application/pdf",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "zip" => "application/zip",
        "gz" => "application/gzip",
        "tar" => "application/x-tar",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "mp4" => "video/mp4",
        "wasm" => "application/wasm",
        _ if is_binary => "application/octet-stream",
        _ => "text/plain; charset=utf-8",
    }
    .to_string()
}

/// Deliver a file from the session notebook (`%/...`) or workspace to the user as a durable
/// artifact without pasting its contents into your reply. Supports both UTF-8 text files and
/// binary files (such as PNG/WebP charts, PDFs, or archives) from a paired workspace.
#[derive(Deserialize, JsonSchema)]
struct SendFileArgs {
    /// Path of the file to send (use `%/...` for the session notebook).
    path: String,
    /// Optional filename shown to the recipient; defaults to the file's basename.
    #[serde(default)]
    filename: Option<String>,
    /// Optional MIME media type; defaults to a guess from the filename.
    #[serde(default)]
    media_type: Option<String>,
    /// Optional short caption describing the delivered file.
    #[serde(default)]
    caption: Option<String>,
}

#[allow(clippy::too_many_arguments)]
async fn send_file_tool(
    store: Arc<dyn BorrilStore>,
    hygiene: Arc<OutputHygiene>,
    runtime: Weak<RuntimeInner>,
    file_root: Option<&dyn FileRoot>,
    cx: &ToolCx,
    args: SendFileArgs,
) -> Result<ToolOutput, ToolError> {
    let (display_path, payload) = match file_root {
        Some(root) if !is_notebook_path(&args.path) => {
            let content = root
                .read_for_send(cx, &args.path, MAX_SEND_FILE_BYTES)
                .await?;
            (args.path.clone(), content)
        }
        _ => {
            let norm = normalize_path(&args.path)?;
            let Some(doc) = store
                .notebook_get(&cx.session, &norm)
                .await
                .map_err(store_err)?
            else {
                return Err(ToolError::model(format!("{norm}: not found in notebook")));
            };
            if doc.content.len() > MAX_SEND_FILE_BYTES {
                return Err(ToolError::model(format!(
                    "{norm} is {} bytes, over the {MAX_SEND_FILE_BYTES} byte send_file limit",
                    doc.content.len()
                )));
            }
            (format!("%/{norm}"), FileRootContent::Text(doc.content))
        }
    };
    let is_binary = matches!(&payload, FileRootContent::Binary(_));
    let filename = args
        .filename
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            display_path
                .rsplit('/')
                .next()
                .filter(|s| !s.is_empty())
                .unwrap_or(if is_binary { "file.bin" } else { "file.txt" })
                .to_string()
        });
    let media_type = args
        .media_type
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| guess_media_type(&filename, is_binary));
    let caption = args
        .caption
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|c| hygiene.mask_str(c));

    let (stored_content, encoding, byte_len, sha256) = match payload {
        FileRootContent::Text(raw_content) => {
            let masked = hygiene.mask_str(&raw_content);
            let mut hasher = Sha256::new();
            hasher.update(masked.as_bytes());
            let digest = format!("{:x}", hasher.finalize());
            let len = masked.len();
            (masked, "utf-8".to_string(), len, digest)
        }
        FileRootContent::Binary(bytes) => {
            if bytes.len() > MAX_SEND_FILE_BYTES {
                return Err(ToolError::model(format!(
                    "{display_path} is {} bytes, over the {MAX_SEND_FILE_BYTES} byte send_file limit",
                    bytes.len()
                )));
            }
            let mut hasher = Sha256::new();
            hasher.update(&bytes);
            let digest = format!("{:x}", hasher.finalize());
            let len = bytes.len();
            (
                encode_base64_standard(&bytes),
                "base64".to_string(),
                len,
                digest,
            )
        }
    };

    let artifact_id = format!("art_{}", Uuid::new_v4().simple());
    let record = ArtifactRecord {
        artifact_id: artifact_id.clone(),
        instance_id: cx.instance_id.canonical(),
        turn_id: cx.turn_id.clone(),
        bookmark_key: Some(format!("sent:{filename}")),
        content_type: media_type.clone(),
        byte_len,
        sha256: sha256.clone(),
        content: stored_content,
        created_at_ms: now_epoch_ms(),
        trusted: true,
    };
    let stored = store
        .store_turn_artifact(&record)
        .await
        .map_err(store_err)?;
    if !stored {
        store.store_artifact(&record).await.map_err(store_err)?;
    }

    let host_event = borril_kernel::HostEvent::FileSent {
        turn_id: cx.turn_id.clone(),
        call_id: cx.call_id.clone(),
        artifact_id: artifact_id.clone(),
        path: display_path.clone(),
        filename: filename.clone(),
        media_type: media_type.clone(),
        encoding: encoding.clone(),
        byte_len,
        sha256,
        caption,
    };
    if cx.fence > 0 {
        let _ = store
            .append_durable_event_fenced(&cx.instance_id, cx.fence, &host_event, now_epoch_ms())
            .await;
    }

    if let Some(inner) = runtime.upgrade() {
        inner
            .emit_live_host_event(&cx.instance_id, host_event)
            .await;
    }

    Ok(ToolOutput::json(json!({
        "sent": true,
        "artifact_id": artifact_id,
        "path": display_path,
        "filename": filename,
        "media_type": media_type,
        "encoding": encoding,
        "bytes": byte_len,
    })))
}

/// Output format for [`NotebookHandle::grep`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum NotebookGrepMode {
    /// Return matching document paths only.
    #[default]
    FilesWithMatches,
    /// Return matching lines with optional context.
    Content,
    /// Return match counts per document.
    Count,
}

impl NotebookGrepMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::FilesWithMatches => "files_with_matches",
            Self::Content => "content",
            Self::Count => "count",
        }
    }
}

/// Query parameters for [`NotebookHandle::grep`].
#[derive(Clone, Debug)]
pub struct NotebookGrep<'a> {
    /// Regular expression pattern to search for.
    pub pattern: &'a str,
    /// Optional document path or directory prefix inside the notebook.
    pub path: Option<&'a str>,
    /// Optional glob filter on document paths.
    pub glob: Option<&'a str>,
    /// Output shape.
    pub mode: NotebookGrepMode,
    /// Case-insensitive regex matching.
    pub case_insensitive: bool,
    /// Optional lines of context around matches in `Content` mode.
    pub context: Option<usize>,
    /// Optional result cap.
    pub max_results: Option<usize>,
    /// Optional cap on the matching lines of any one document in `Content` mode.
    pub max_per_file: Option<usize>,
}

/// Content read from a [`FileRoot`] for outbound delivery via `send_file`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileRootContent {
    /// UTF-8 text content, which the runtime masks through output hygiene before storage.
    Text(String),
    /// Raw binary bytes, which the runtime stores base64-encoded in the artifact record.
    Binary(Vec<u8>),
}

/// File root exposed by a plugin (such as `coding` or `sandbox`) so `notebook` can pair with
/// it via `%/` path routing and cross-root `copy`/`move` tools.
#[async_trait]
pub trait FileRoot: Send + Sync {
    /// Human-readable name for the root shown in instructions, such as `the project directory`
    /// or `/workspace`.
    fn label(&self) -> &str;

    /// Notebook tool names that this plugin already provides with `%/` routing, so `notebook`
    /// does not register duplicate overlapping tools.
    fn covered_notebook_tools(&self) -> &'static [&'static str];

    /// Name of this plugin's tool that writes `%/` notebook documents. The permission rules on
    /// its `path` also bind the documents that other calls save their result to, such as
    /// `spawn_subagent` with `output_path`.
    fn write_tool(&self) -> &'static str {
        NOTEBOOK_WRITE_TOOL
    }

    /// Permission policy applied to cross-root `copy` and `move` tools when paired with this
    /// root.
    fn write_permission(&self) -> Permission {
        Permission::AskIfMutating
    }

    /// Returns whether `a` and `b` resolve to the same file inside this root.
    fn same_path(&self, cx: &ToolCx, a: &str, b: &str) -> Result<bool, ToolError>;

    /// Reads a UTF-8 text file from this root, enforcing guards, secret/binary refusals, and
    /// `max_bytes`. When `for_move` is `true`, also verifies that removing `path` is permitted.
    async fn read_text(
        &self,
        cx: &ToolCx,
        path: &str,
        max_bytes: usize,
        for_move: bool,
    ) -> Result<String, ToolError>;

    /// Reads a file from this root for outbound delivery via `send_file`. Implementations may
    /// return [`FileRootContent::Binary`] for non-UTF-8 or binary files while still enforcing
    /// permission rules, secret refusals, and `max_bytes`.
    async fn read_for_send(
        &self,
        cx: &ToolCx,
        path: &str,
        max_bytes: usize,
    ) -> Result<FileRootContent, ToolError> {
        self.read_text(cx, path, max_bytes, false)
            .await
            .map(FileRootContent::Text)
    }

    /// Writes UTF-8 `content` into this root, enforcing guards, quotas, atomic writes, and
    /// checkpoints.
    async fn write_text(
        &self,
        cx: &ToolCx,
        path: &str,
        content: &str,
    ) -> Result<ToolOutput, ToolError>;

    /// Removes `path` from this root after a `move` has written the destination.
    async fn remove_file(&self, cx: &ToolCx, path: &str) -> Result<(), ToolError>;
}

/// Per-call handle to the active session's notebook, exposed to tools through
/// [`ToolCx::notebook`](crate::ToolCx::notebook) when the agent enables `notebook`.
#[derive(Clone)]
pub struct NotebookHandle {
    store: Arc<dyn BorrilStore>,
    instance_id: InstanceId,
    config: NotebookConfig,
}

impl std::fmt::Debug for NotebookHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NotebookHandle")
            .field("instance_id", &self.instance_id)
            .field("config", &self.config)
            .finish()
    }
}

impl NotebookHandle {
    pub(crate) fn new(
        store: Arc<dyn BorrilStore>,
        instance_id: InstanceId,
        config: NotebookConfig,
    ) -> Self {
        Self {
            store,
            instance_id,
            config,
        }
    }

    /// Returns the active notebook limits for this session's template.
    pub fn config(&self) -> &NotebookConfig {
        &self.config
    }

    /// Reads one raw notebook document, or `None` when absent.
    pub async fn get(&self, raw_path: &str) -> Result<Option<NotebookDoc>, ToolError> {
        let path = normalize_path(raw_path)?;
        self.store
            .notebook_get(&self.instance_id, &path)
            .await
            .map_err(store_err)
    }

    /// Writes a document as the model, enforcing notebook limits and preserving any existing
    /// `pinned` flag. Returns `(doc, created)`.
    pub async fn put_model(
        &self,
        raw_path: &str,
        content: &str,
    ) -> Result<(NotebookDoc, bool), ToolError> {
        let (update, ()) = update_doc(
            self.store.as_ref(),
            &self.instance_id,
            &self.config,
            &normalize_path(raw_path)?,
            |_| Ok((content.to_string(), ())),
        )
        .await?;
        Ok((update.doc, update.before.is_none()))
    }

    pub(crate) async fn reserve(&self, raw_path: &str) -> Result<ReservedPath, ToolError> {
        let path = normalize_path(raw_path)?;
        let existing = self.get(&path).await?;
        refuse_host_document(&path, existing.as_ref())?;
        check_write_limits(
            self.store.as_ref(),
            &self.instance_id,
            &self.config,
            existing.as_ref(),
            0,
        )
        .await?;
        Ok(ReservedPath {
            path,
            rev: existing.map_or_else(String::new, |doc| doc.rev),
        })
    }

    pub(crate) async fn put_reserved(
        &self,
        place: &ReservedPath,
        content: &str,
    ) -> Result<NotebookDoc, ToolError> {
        let (update, ()) = update_doc(
            self.store.as_ref(),
            &self.instance_id,
            &self.config,
            &place.path,
            |existing| {
                refuse_host_document(&place.path, existing)?;
                if existing.map_or("", |doc| doc.rev.as_str()) != place.rev {
                    return Err(ToolError::model(format!(
                        "%/{} changed in the meantime.",
                        place.path
                    )));
                }
                Ok((content.to_string(), ()))
            },
        )
        .await?;
        Ok(update.doc)
    }

    /// Deletes a document from the notebook, returning whether it existed.
    pub async fn delete(&self, raw_path: &str) -> Result<bool, ToolError> {
        let path = normalize_path(raw_path)?;
        self.store
            .notebook_delete(&self.instance_id, &path)
            .await
            .map_err(store_err)
    }

    /// Reads a notebook document as numbered lines with a revision token (`rev`).
    pub async fn read(
        &self,
        raw_path: &str,
        offset: Option<usize>,
        limit: Option<usize>,
    ) -> Result<ToolOutput, ToolError> {
        read_doc(
            self.store.as_ref(),
            &self.instance_id,
            raw_path,
            offset,
            limit,
            None,
            None,
            false,
        )
        .await
    }

    /// Reads a notebook document using either `offset`/`limit`, `tail`, disjoint line `ranges`,
    /// or a structural `outline`, returning a revision token (`rev`).
    pub async fn read_with(
        &self,
        raw_path: &str,
        offset: Option<usize>,
        limit: Option<usize>,
        tail: Option<usize>,
        ranges: Option<&[LineRange]>,
        outline: bool,
    ) -> Result<ToolOutput, ToolError> {
        read_doc(
            self.store.as_ref(),
            &self.instance_id,
            raw_path,
            offset,
            limit,
            tail,
            ranges,
            outline,
        )
        .await
    }

    /// Creates or replaces a notebook document.
    pub async fn write(&self, raw_path: &str, content: &str) -> Result<ToolOutput, ToolError> {
        self.write_with(raw_path, content, false).await
    }

    /// Creates, replaces, or appends to a notebook document.
    pub async fn write_with(
        &self,
        raw_path: &str,
        content: &str,
        append: bool,
    ) -> Result<ToolOutput, ToolError> {
        write_doc(
            self.store.as_ref(),
            &self.instance_id,
            &self.config,
            raw_path,
            content,
            append,
        )
        .await
    }

    /// Applies one exact-text replacement to a notebook document.
    pub async fn edit(
        &self,
        raw_path: &str,
        replacement: &TextReplacement,
    ) -> Result<ToolOutput, ToolError> {
        edit_doc(
            self.store.as_ref(),
            &self.instance_id,
            &self.config,
            raw_path,
            replacement,
        )
        .await
    }

    /// Applies one revision-guarded line-range replacement to a notebook document.
    pub async fn edit_lines(
        &self,
        raw_path: &str,
        rev: &str,
        start_line: usize,
        end_line: Option<usize>,
        new_string: &str,
    ) -> Result<ToolOutput, ToolError> {
        let args = EditLinesArgs {
            path: raw_path.to_string(),
            rev: rev.to_string(),
            start_line,
            end_line,
            new_string: new_string.to_string(),
        };
        edit_lines_doc(self.store.as_ref(), &self.instance_id, &self.config, &args).await
    }

    /// Applies multiple exact-text replacements atomically to a notebook document.
    pub async fn multi_edit(
        &self,
        raw_path: &str,
        edits: &[TextReplacement],
    ) -> Result<ToolOutput, ToolError> {
        multi_edit_doc(
            self.store.as_ref(),
            &self.instance_id,
            &self.config,
            raw_path,
            edits,
        )
        .await
    }

    /// Applies multiple revision-guarded line-range replacements atomically to a notebook document.
    pub async fn multi_edit_lines(
        &self,
        raw_path: &str,
        rev: &str,
        edits: &[LineReplacement],
    ) -> Result<ToolOutput, ToolError> {
        multi_edit_lines_doc(
            self.store.as_ref(),
            &self.instance_id,
            &self.config,
            raw_path,
            rev,
            edits,
        )
        .await
    }

    /// Finds notebook documents whose path matches `pattern` under optional `path` prefix.
    pub async fn glob(&self, pattern: &str, path: Option<&str>) -> Result<ToolOutput, ToolError> {
        let pat = pattern.trim().strip_prefix("%/").unwrap_or(pattern);
        Ok(ToolOutput::json(
            glob_docs(self.store.as_ref(), &self.instance_id, pat, path).await?,
        ))
    }

    /// Searches notebook documents with a regular expression.
    pub async fn grep(&self, query: NotebookGrep<'_>) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::json(
            grep_docs(self.store.as_ref(), &self.instance_id, &query).await?,
        ))
    }

    /// Lists notebook documents and virtual folders under optional `path` prefix.
    pub async fn list(&self, path: Option<&str>, depth: usize) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::json(
            list_docs(self.store.as_ref(), &self.instance_id, path, depth).await?,
        ))
    }
}

fn store_err(err: crate::store::StoreError) -> ToolError {
    ToolError::fatal(format!("notebook store error: {err}"))
}

pub(crate) struct ReservedPath {
    pub(crate) path: String,
    rev: String,
}

fn refuse_host_document(path: &str, existing: Option<&NotebookDoc>) -> Result<(), ToolError> {
    match existing {
        Some(doc) if doc.pinned || doc.last_writer == NotebookWriter::User => {
            Err(ToolError::model(format!(
                "%/{path} is pinned or was written by the user, so a subagent's reply can't replace it; use another path."
            )))
        }
        _ => Ok(()),
    }
}

struct DocUpdate {
    before: Option<NotebookDoc>,
    doc: NotebookDoc,
}

impl DocUpdate {
    fn with_diff(&self, result: Value) -> ToolOutput {
        with_diff(
            result,
            &self.doc.path,
            self.before.as_ref().map_or("", |d| d.content.as_str()),
            &self.doc.content,
        )
    }
}

fn check_text(content: &str) -> Result<(), ToolError> {
    if content.contains('\0') {
        return Err(ToolError::model(
            "notebook documents hold text and can't contain NUL characters (U+0000)",
        ));
    }
    Ok(())
}

fn existing_doc<'a>(
    path: &str,
    existing: Option<&'a NotebookDoc>,
) -> Result<&'a NotebookDoc, ToolError> {
    existing.ok_or_else(|| ToolError::model(format!("{path}: not found in notebook")))
}

fn kept_changing(path: &str) -> ToolError {
    ToolError::model(format!(
        "{path}: not written, because other writers kept changing it; try again"
    ))
}

async fn update_doc<T: Send>(
    store: &dyn BorrilStore,
    instance_id: &InstanceId,
    config: &NotebookConfig,
    path: &str,
    change: impl Fn(Option<&NotebookDoc>) -> Result<(String, T), ToolError> + Send + Sync,
) -> Result<(DocUpdate, T), ToolError> {
    for _ in 0..MAX_WRITE_ATTEMPTS {
        let before = store
            .notebook_get(instance_id, path)
            .await
            .map_err(store_err)?;
        let (content, detail) = change(before.as_ref())?;
        check_text(&content)?;
        check_write_limits(store, instance_id, config, before.as_ref(), content.len()).await?;
        let now = now_epoch_ms();
        let doc = NotebookDoc {
            instance_id: instance_id.canonical(),
            path: path.to_string(),
            byte_len: content.len() as u64,
            rev: plain_rev(content.as_bytes()),
            content,
            pinned: before.as_ref().is_some_and(|d| d.pinned),
            last_writer: NotebookWriter::Model,
            created_at_ms: before.as_ref().map_or(now, |d| d.created_at_ms),
            updated_at_ms: now,
        };
        let expected = before.as_ref().map_or("", |d| d.rev.as_str());
        if store
            .notebook_put_if_rev(&doc, Some(expected))
            .await
            .map_err(store_err)?
        {
            return Ok((DocUpdate { before, doc }, detail));
        }
    }
    Err(kept_changing(path))
}

async fn remove_moved(
    store: &dyn BorrilStore,
    instance_id: &InstanceId,
    src: &NotebookDoc,
    to: &str,
) -> Result<(), ToolError> {
    if store
        .notebook_delete_if_rev(instance_id, &src.path, &src.rev)
        .await
        .map_err(store_err)?
    {
        return Ok(());
    }
    if store
        .notebook_get(instance_id, &src.path)
        .await
        .map_err(store_err)?
        .is_none()
    {
        return Ok(());
    }
    Err(ToolError::model(format!(
        "%/{} changed while it was being moved, so it was kept; {to} holds the earlier \
         text (rev {}). Move it again to replace that text.",
        src.path, src.rev
    )))
}

async fn check_write_limits(
    store: &dyn BorrilStore,
    instance_id: &InstanceId,
    config: &NotebookConfig,
    existing: Option<&NotebookDoc>,
    new_bytes: usize,
) -> Result<(), ToolError> {
    if new_bytes > config.max_file_bytes {
        return Err(ToolError::model(format!(
            "notebook file is {new_bytes} bytes, over the {} byte per-file limit",
            config.max_file_bytes
        )));
    }
    let usage = store.notebook_usage(instance_id).await.map_err(store_err)?;
    if existing.is_none() && usage.file_count as usize >= config.max_files {
        return Err(ToolError::model(format!(
            "notebook already has {} files (limit {}); update an existing file instead",
            usage.file_count, config.max_files
        )));
    }
    let old_bytes = existing.map_or(0, |doc| doc.byte_len);
    let after = usage
        .total_bytes
        .saturating_sub(old_bytes)
        .saturating_add(new_bytes as u64);
    if after > config.max_total_bytes as u64 {
        return Err(ToolError::model(format!(
            "notebook write would use {after} bytes, over the {} byte notebook limit",
            config.max_total_bytes
        )));
    }
    Ok(())
}

pub(crate) fn pinned_host_diff(
    path: &str,
    before: Option<&NotebookDoc>,
    after: Option<&NotebookDoc>,
    timestamp_ms: u64,
) -> Option<borril_kernel::NotebookDiff> {
    let was_pinned = before.is_some_and(|doc| doc.pinned);
    match (was_pinned, after) {
        (false, None) => None,
        (false, Some(doc)) if !doc.pinned => None,
        (false, Some(doc)) => {
            let masked = borril_kernel::mask_text(&doc.content);
            let body = masked.trim_end_matches('\n');
            let diff = if body.is_empty() {
                "(newly pinned; empty)".to_string()
            } else {
                format!("(newly pinned)\n{body}")
            };
            Some(borril_kernel::NotebookDiff::new(
                path,
                Some(doc.rev.clone()),
                diff,
                timestamp_ms,
            ))
        }
        (true, None) => Some(borril_kernel::NotebookDiff::new(
            path,
            None,
            "(deleted)",
            timestamp_ms,
        )),
        (true, Some(doc)) if !doc.pinned => Some(borril_kernel::NotebookDiff::new(
            path,
            Some(doc.rev.clone()),
            "(unpinned; no longer included in pinned context, still readable in notebook)",
            timestamp_ms,
        )),
        (true, Some(doc)) => {
            let prev = before?;
            if prev.content == doc.content {
                return None;
            }
            let masked_old = borril_kernel::mask_text(&prev.content);
            let masked_new = borril_kernel::mask_text(&doc.content);
            let unified = crate::text_edit::unified_diff(path, &masked_old, &masked_new);
            let diff = if unified.is_empty() {
                "(content updated; visible text unchanged after secret redaction)".to_string()
            } else {
                unified.trim_end_matches('\n').to_string()
            };
            Some(borril_kernel::NotebookDiff::new(
                path,
                Some(doc.rev.clone()),
                diff,
                timestamp_ms,
            ))
        }
    }
}

pub(crate) async fn put_host_doc(
    store: &dyn BorrilStore,
    instance_id: &InstanceId,
    config: Option<&NotebookConfig>,
    raw_path: &str,
    content: &str,
    pinned: bool,
    expected_rev: Option<&str>,
) -> Result<(NotebookDoc, Option<NotebookDoc>), crate::runtime::RuntimeError> {
    let path = normalize_path(raw_path)
        .map_err(|e| crate::runtime::RuntimeError::Validation(e.to_string()))?;
    check_text(content).map_err(|e| crate::runtime::RuntimeError::Validation(e.to_string()))?;
    let existing = store.notebook_get(instance_id, &path).await?;
    if let Some(cfg) = config {
        check_write_limits(store, instance_id, cfg, existing.as_ref(), content.len())
            .await
            .map_err(|e| crate::runtime::RuntimeError::Validation(e.to_string()))?;
    }
    let now = now_epoch_ms();
    let doc = NotebookDoc {
        instance_id: instance_id.canonical(),
        path: path.clone(),
        byte_len: content.len() as u64,
        rev: plain_rev(content.as_bytes()),
        content: content.to_string(),
        pinned,
        last_writer: NotebookWriter::User,
        created_at_ms: existing.as_ref().map_or(now, |d| d.created_at_ms),
        updated_at_ms: now,
    };
    let written = match store.notebook_put_if_rev(&doc, expected_rev).await {
        Err(crate::store::StoreError::InstanceNotFound { instance_id }) => {
            return Err(crate::runtime::RuntimeError::Deleting(instance_id));
        }
        written => written?,
    };
    if !written {
        let current = store.notebook_get(instance_id, &path).await?;
        let detail = match (expected_rev, current) {
            (Some(""), Some(cur)) => format!(
                "notebook conflict on '{path}': document already exists (current rev '{}')",
                cur.rev
            ),
            (Some(exp), Some(cur)) => format!(
                "notebook conflict on '{path}': expected rev '{exp}', current rev '{}'",
                cur.rev
            ),
            (Some(exp), None) => format!(
                "notebook conflict on '{path}': expected rev '{exp}', but document does not exist"
            ),
            (None, _) => format!("notebook conflict on '{path}'"),
        };
        return Err(crate::runtime::RuntimeError::Validation(detail));
    }
    Ok((doc, existing))
}

#[allow(clippy::too_many_arguments)]
async fn read_doc(
    store: &dyn BorrilStore,
    instance_id: &InstanceId,
    raw_path: &str,
    offset: Option<usize>,
    limit: Option<usize>,
    tail: Option<usize>,
    ranges: Option<&[LineRange]>,
    outline: bool,
) -> Result<ToolOutput, ToolError> {
    let mode = validate_read_mode(offset, limit, tail, ranges, outline, DEFAULT_READ_LINES)?;
    let path = normalize_path(raw_path)?;
    let Some(doc) = store
        .notebook_get(instance_id, &path)
        .await
        .map_err(store_err)?
    else {
        return Err(ToolError::model(format!("{path}: not found in notebook")));
    };
    let mut collector = ReadCollector::new(mode, &path, MAX_READ_BYTES, MAX_LINE_CHARS, true);
    let mut total = 0usize;
    for raw_line in doc.content.split_inclusive('\n') {
        total += 1;
        if !collector.wants_line(total) {
            continue;
        }
        let line = raw_line.strip_suffix('\n').unwrap_or(raw_line);
        let line = line.strip_suffix('\r').unwrap_or(line);
        collector.push_line(total, line);
    }
    collector.finish(path, total, Some(doc.rev))
}

async fn write_doc(
    store: &dyn BorrilStore,
    instance_id: &InstanceId,
    config: &NotebookConfig,
    raw_path: &str,
    content: &str,
    append: bool,
) -> Result<ToolOutput, ToolError> {
    let path = normalize_path(raw_path)?;
    let (update, ()) = update_doc(store, instance_id, config, &path, |existing| {
        let kept = existing
            .filter(|_| append)
            .map_or("", |doc| doc.content.as_str());
        Ok(([kept, content].concat(), ()))
    })
    .await?;
    let mut result = json!({
        "path": path,
        "rev": update.doc.rev,
        "bytes_written": content.len(),
        "created": update.before.is_none(),
    });
    if append {
        result["appended"] = json!(true);
        result["total_bytes"] = json!(update.doc.byte_len);
    }
    Ok(update.with_diff(result))
}

fn apply_exact(
    text: &str,
    edit: &TextReplacement,
    shown: &str,
    which: Option<usize>,
) -> Result<(String, usize), ToolError> {
    let label = which.map_or(String::new(), |i| format!("edit {}: ", i + 1));
    if edit.old_string.is_empty() {
        return Err(ToolError::model(format!(
            "{label}old_string is empty; use write to create or replace a whole document"
        )));
    }
    if edit.old_string == edit.new_string {
        return Err(ToolError::model(format!(
            "{label}old_string and new_string are the same, so nothing would change"
        )));
    }
    match replace_text_crlf(text, &edit.old_string, &edit.new_string, edit.replace_all) {
        Ok(result) => Ok(result),
        Err(ReplaceError::NotFound) => {
            let hint = near_match_hint(text, &edit.old_string);
            Err(ToolError::model(format!(
                "{label}old_string was not found in {shown}.{hint} Read the target lines \
                 and copy the text verbatim, or use edit_lines with rev."
            )))
        }
        Err(ReplaceError::Multiple(n)) => Err(ToolError::model(format!(
            "{label}old_string occurs {n} times in {shown}. Include more surrounding text \
             so it matches once, set replace_all, or use edit_lines with rev."
        ))),
    }
}

fn check_rev(shown: &str, actual: &str, expected: &str) -> Result<(), ToolError> {
    if expected.trim() != actual {
        return Err(ToolError::model(format!(
            "revision mismatch for {shown}: expected {}, current is {actual}. \
             Re-read the target lines before editing.",
            expected.trim()
        )));
    }
    Ok(())
}

async fn edit_doc(
    store: &dyn BorrilStore,
    instance_id: &InstanceId,
    config: &NotebookConfig,
    raw_path: &str,
    edit: &TextReplacement,
) -> Result<ToolOutput, ToolError> {
    let path = normalize_path(raw_path)?;
    let (update, replaced) = update_doc(store, instance_id, config, &path, |existing| {
        apply_exact(&existing_doc(&path, existing)?.content, edit, &path, None)
    })
    .await?;
    Ok(update.with_diff(json!({
        "path": path,
        "rev": update.doc.rev,
        "replacements": replaced,
    })))
}

async fn edit_lines_doc(
    store: &dyn BorrilStore,
    instance_id: &InstanceId,
    config: &NotebookConfig,
    args: &EditLinesArgs,
) -> Result<ToolOutput, ToolError> {
    let path = normalize_path(&args.path)?;
    let end_line = args.end_line.unwrap_or(args.start_line);
    let (update, _) = update_doc(store, instance_id, config, &path, |existing| {
        let doc = existing_doc(&path, existing)?;
        check_rev(&path, &doc.rev, &args.rev)?;
        apply_line_range(
            &doc.content,
            args.start_line,
            end_line,
            &args.new_string,
            &path,
            "",
        )
    })
    .await?;
    Ok(update.with_diff(json!({
        "path": path,
        "rev": update.doc.rev,
        "start_line": args.start_line,
        "end_line": end_line,
    })))
}

async fn multi_edit_doc(
    store: &dyn BorrilStore,
    instance_id: &InstanceId,
    config: &NotebookConfig,
    raw_path: &str,
    edits: &[TextReplacement],
) -> Result<ToolOutput, ToolError> {
    if edits.is_empty() {
        return Err(ToolError::model("edits is empty; give at least one edit"));
    }
    let path = normalize_path(raw_path)?;
    let (update, replaced) = update_doc(store, instance_id, config, &path, |existing| {
        let mut text = existing_doc(&path, existing)?.content.clone();
        let mut replaced = 0usize;
        for (i, one) in edits.iter().enumerate() {
            let (updated, n) = apply_exact(&text, one, &path, Some(i)).map_err(|e| match e {
                ToolError::Model(msg) => {
                    ToolError::model(format!("{msg} No edit was made: the file is unchanged."))
                }
                other => other,
            })?;
            text = updated;
            replaced += n;
        }
        Ok((text, replaced))
    })
    .await?;
    Ok(update.with_diff(json!({
        "path": path,
        "rev": update.doc.rev,
        "edits": edits.len(),
        "replacements": replaced,
    })))
}

async fn multi_edit_lines_doc(
    store: &dyn BorrilStore,
    instance_id: &InstanceId,
    config: &NotebookConfig,
    raw_path: &str,
    rev: &str,
    edits: &[LineReplacement],
) -> Result<ToolOutput, ToolError> {
    if edits.is_empty() {
        return Err(ToolError::model("edits is empty; give at least one edit"));
    }
    let path = normalize_path(raw_path)?;
    let (update, _) = update_doc(store, instance_id, config, &path, |existing| {
        let doc = existing_doc(&path, existing)?;
        check_rev(&path, &doc.rev, rev)?;
        apply_line_ranges(&doc.content, edits, &path)
    })
    .await?;
    Ok(update.with_diff(json!({
        "path": path,
        "rev": update.doc.rev,
        "edits": edits.len(),
    })))
}

async fn list_docs(
    store: &dyn BorrilStore,
    instance_id: &InstanceId,
    raw_path: Option<&str>,
    depth: usize,
) -> Result<Value, ToolError> {
    let prefix = normalize_prefix(raw_path)?;
    let entries = store
        .notebook_list(instance_id, prefix.as_deref())
        .await
        .map_err(store_err)?;
    let max_depth = depth.clamp(1, 5);
    let mut shown = BTreeSet::new();
    let prefix_slash = prefix.as_deref().map(|p| format!("{p}/"));
    for entry in entries {
        let rel = match prefix_slash.as_deref() {
            Some(p) => match entry.path.strip_prefix(p) {
                Some(rest) => rest,
                None => continue,
            },
            None => entry.path.as_str(),
        };
        let parts: Vec<&str> = rel.split('/').collect();
        let dir_count = parts.len().saturating_sub(1);
        for d in 1..=dir_count.min(max_depth) {
            shown.insert(format!("{}/", parts[..d].join("/")));
        }
        if parts.len() <= max_depth {
            shown.insert(rel.to_string());
        }
    }
    let truncated = shown.len() > MAX_LIST_ENTRIES;
    let listed: Vec<String> = shown.into_iter().take(MAX_LIST_ENTRIES).collect();
    Ok(json!({
        "path": prefix.unwrap_or_else(|| ".".into()),
        "entries": listed,
        "truncated": truncated,
    }))
}

fn match_notebook_glob(pattern: &str, rel: &str) -> bool {
    if pattern.contains('/') {
        borril_kernel::glob_match(pattern, rel, true)
    } else {
        let file_name = rel.rsplit('/').next().unwrap_or(rel);
        borril_kernel::glob_match(pattern, file_name, true)
    }
}

async fn glob_docs(
    store: &dyn BorrilStore,
    instance_id: &InstanceId,
    pattern: &str,
    raw_path: Option<&str>,
) -> Result<Value, ToolError> {
    let prefix = normalize_prefix(raw_path)?;
    let mut entries: Vec<NotebookEntry> = store
        .notebook_list(instance_id, prefix.as_deref())
        .await
        .map_err(store_err)?;
    let prefix_slash = prefix.as_deref().map(|p| format!("{p}/"));
    entries.retain(|entry| {
        let rel = match prefix_slash.as_deref() {
            Some(p) => entry.path.strip_prefix(p).unwrap_or(&entry.path),
            None => entry.path.as_str(),
        };
        match_notebook_glob(pattern, rel)
    });
    entries.sort_by(|a, b| {
        b.updated_at_ms
            .cmp(&a.updated_at_ms)
            .then_with(|| a.path.cmp(&b.path))
    });
    let truncated = entries.len() > MAX_LIST_ENTRIES;
    let files: Vec<String> = entries
        .into_iter()
        .take(MAX_LIST_ENTRIES)
        .map(|e| e.path)
        .collect();
    Ok(json!({ "files": files, "truncated": truncated }))
}

fn clip_grep_line(line: &str, re: &regex::Regex, is_hit: bool, max_chars: usize) -> String {
    let total_chars = line.chars().count();
    if total_chars <= max_chars {
        return line.to_string();
    }
    let start_char = if is_hit && let Some(m) = re.find(line) {
        let match_char = line[..m.start()].chars().count();
        let half = max_chars / 2;
        match_char
            .saturating_sub(half)
            .min(total_chars.saturating_sub(max_chars))
    } else {
        0
    };
    let end_char = (start_char + max_chars).min(total_chars);
    let mut out = String::new();
    if start_char > 0 {
        out.push('…');
    }
    for ch in line.chars().skip(start_char).take(end_char - start_char) {
        out.push(ch);
    }
    if end_char < total_chars {
        out.push('…');
    }
    out
}

async fn grep_docs(
    store: &dyn BorrilStore,
    instance_id: &InstanceId,
    query: &NotebookGrep<'_>,
) -> Result<Value, ToolError> {
    let (pattern, mode) = (query.pattern, query.mode);
    let re = RegexBuilder::new(pattern)
        .case_insensitive(query.case_insensitive)
        .build()
        .map_err(|e| ToolError::model(format!("invalid regex '{pattern}': {e}")))?;
    let prefix = normalize_prefix(query.path)?;
    let entries = store
        .notebook_list(instance_id, prefix.as_deref())
        .await
        .map_err(store_err)?;
    let limit = query
        .max_results
        .unwrap_or(DEFAULT_GREP_RESULTS)
        .clamp(1, MAX_GREP_RESULTS);
    let context = query.context.unwrap_or(0).min(MAX_GREP_CONTEXT);
    let mut results: Vec<String> = Vec::new();
    let mut matched_paths: Vec<String> = Vec::new();
    let mut capped: Vec<String> = Vec::new();
    let mut truncated = false;

    for entry in entries {
        if let Some(g) = query.glob
            && !match_notebook_glob(g, &entry.path)
        {
            continue;
        }
        let Some(doc) = store
            .notebook_get(instance_id, &entry.path)
            .await
            .map_err(store_err)?
        else {
            continue;
        };
        let lines: Vec<&str> = doc.content.lines().collect();
        let hits: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| re.is_match(line))
            .map(|(i, _)| i)
            .collect();
        if hits.is_empty() {
            continue;
        }
        match mode {
            NotebookGrepMode::FilesWithMatches => {
                if results.len() >= limit {
                    truncated = true;
                    break;
                }
                results.push(doc.path);
            }
            NotebookGrepMode::Count => {
                if results.len() >= limit {
                    truncated = true;
                    break;
                }
                results.push(format!("{}:{}", doc.path, hits.len()));
            }
            NotebookGrepMode::Content => {
                matched_paths.push(doc.path.clone());
                let kept = query.max_per_file.map_or(hits.len(), |max| max.max(1));
                let end = hits.get(kept).copied().unwrap_or(lines.len());
                if kept < hits.len() {
                    capped.push(format!("{}:{}", doc.path, hits.len()));
                }
                let mut emit: BTreeMap<usize, bool> = BTreeMap::new();
                for &idx in hits.iter().take(kept) {
                    let lo = idx.saturating_sub(context);
                    let hi = (idx + context + 1).min(end);
                    for line_idx in lo..hi {
                        let is_hit = line_idx == idx;
                        emit.entry(line_idx)
                            .and_modify(|h| *h |= is_hit)
                            .or_insert(is_hit);
                    }
                }
                for (line_idx, is_hit) in emit {
                    if results.len() >= limit {
                        truncated = true;
                        break;
                    }
                    let sep = if is_hit { ':' } else { '-' };
                    let shown = clip_grep_line(lines[line_idx], &re, is_hit, MAX_GREP_LINE_CHARS);
                    results.push(format!("{}{sep}{}{sep}{shown}", doc.path, line_idx + 1));
                }
                if truncated {
                    break;
                }
            }
        }
    }

    let mut out = json!({
        "mode": mode.as_str(),
        "results": results,
        "truncated": truncated,
    });
    if matches!(mode, NotebookGrepMode::Content) && !matched_paths.is_empty() {
        out["paths"] = json!(matched_paths);
    }
    if !capped.is_empty() {
        out["capped_files"] = json!(capped);
    }
    Ok(out)
}

/// Read a notebook document as numbered lines (`line<TAB>text`) with a short revision (`rev`).
/// Reads up to 2000 lines or 16 KiB per call (`next_offset` marks more lines). Pass `tail` to
/// read the last N lines, `ranges` to fetch multiple disjoint line ranges in one call, or
/// `outline: true` to list headings/sections with their line numbers.
#[derive(Deserialize, JsonSchema)]
struct ReadArgs {
    /// Document path in the session notebook, such as `heartbeat.md` or `notes/plan.md`.
    path: String,
    /// 1-based start line (default 1). Mutually exclusive with `tail`, `ranges`, and `outline`.
    #[serde(default)]
    offset: Option<usize>,
    /// Maximum lines to return (default 2000). Mutually exclusive with `tail`, `ranges`, and
    /// `outline`.
    #[serde(default)]
    limit: Option<usize>,
    /// Read the last N lines of the document. Mutually exclusive with `offset`, `limit`,
    /// `ranges`, and `outline`.
    #[serde(default)]
    tail: Option<usize>,
    /// Disjoint 1-based inclusive line ranges to read in one call. Mutually exclusive with
    /// `offset`, `limit`, `tail`, and `outline`.
    #[serde(default)]
    ranges: Option<Vec<LineRange>>,
    /// Return only structural headings/symbols with their line numbers instead of full text.
    /// Mutually exclusive with `offset`, `limit`, `tail`, and `ranges`.
    #[serde(default)]
    outline: bool,
}

/// Create, replace, or append to a notebook document. Set `append: true` to append text to
/// the end of a document (creating it if missing) without reading it first. Prefer `edit` or
/// `edit_lines` for partial replacements.
#[derive(Deserialize, JsonSchema)]
struct WriteArgs {
    /// Document path in the session notebook.
    path: String,
    /// UTF-8 content to write (or append when `append` is true).
    content: String,
    /// Append `content` to the end of the document instead of overwriting (default false).
    #[serde(default)]
    append: bool,
}

/// Replace exact text in a notebook document. Copy `old_string` verbatim (without `line<TAB>`
/// prefixes). For replacing or deleting line ranges without repeating existing text, use
/// `edit_lines` or `multi_edit_lines`.
#[derive(Deserialize, JsonSchema)]
struct EditArgs {
    /// Document path in the session notebook.
    path: String,
    /// Exact verbatim text to replace.
    old_string: String,
    /// Replacement text (empty string deletes the matched text).
    new_string: String,
    /// Replace every occurrence of `old_string` (default false).
    #[serde(default)]
    replace_all: bool,
}

/// Replace or delete a 1-based inclusive line range in a notebook document, guarded by the
/// `rev` token from the latest `read` or edit.
#[derive(Deserialize, JsonSchema)]
struct EditLinesArgs {
    /// Document path in the session notebook.
    path: String,
    /// Document revision (`rev`) from the latest `read` or edit.
    rev: String,
    /// 1-based start line (inclusive).
    start_line: usize,
    /// 1-based end line (inclusive); defaults to `start_line`.
    #[serde(default)]
    end_line: Option<usize>,
    /// Replacement text (empty string deletes the line range). Omit `line<TAB>` prefixes.
    new_string: String,
}

/// Apply multiple exact-text replacements to one notebook document atomically (all or nothing).
#[derive(Deserialize, JsonSchema)]
struct MultiEditArgs {
    /// Document path in the session notebook.
    path: String,
    /// Exact-text replacements to apply in order.
    edits: Vec<TextReplacement>,
}

/// Apply multiple non-overlapping 1-based line-range replacements to one notebook document
/// atomically (all or nothing), guarded by the `rev` token from the latest `read` or edit.
#[derive(Deserialize, JsonSchema)]
struct MultiEditLinesArgs {
    /// Document path in the session notebook.
    path: String,
    /// Document revision (`rev`) from the latest `read` or edit.
    rev: String,
    /// Non-overlapping line-range replacements against the document at `rev`.
    edits: Vec<LineReplacement>,
}

/// Find notebook documents by name with a glob pattern such as `**/*.md` or `notes/*.txt`.
#[derive(Deserialize, JsonSchema)]
struct GlobArgs {
    /// Glob pattern matched against notebook paths.
    pattern: String,
    /// Optional directory prefix in the notebook.
    #[serde(default)]
    path: Option<String>,
}

/// Search notebook documents with a regular expression (Rust regex syntax).
#[derive(Deserialize, JsonSchema)]
struct GrepArgs {
    /// Regular expression matching within one line.
    pattern: String,
    /// Optional document or directory prefix to search.
    #[serde(default)]
    path: Option<String>,
    /// Only search documents whose path or name matches this glob.
    #[serde(default)]
    glob: Option<String>,
    /// What to return. Defaults to `files_with_matches`.
    #[serde(default)]
    output_mode: NotebookGrepMode,
    /// Match regardless of case (default false).
    #[serde(default)]
    case_insensitive: bool,
    /// Lines of context to show before and after each match in `content` mode, at most 10.
    #[serde(default)]
    context: Option<usize>,
    /// Most results to return, at most 2000. Defaults to 250.
    #[serde(default)]
    max_results: Option<usize>,
    /// Most matching lines to return from any one document in `content` mode. `capped_files`
    /// names each document that has more, as `path:total`.
    #[serde(default)]
    max_per_file: Option<usize>,
}

impl GrepArgs {
    fn query(&self) -> NotebookGrep<'_> {
        NotebookGrep {
            pattern: &self.pattern,
            path: self.path.as_deref(),
            glob: self.glob.as_deref(),
            mode: self.output_mode,
            case_insensitive: self.case_insensitive,
            context: self.context,
            max_results: self.max_results,
            max_per_file: self.max_per_file,
        }
    }
}

/// List documents and virtual folders in the session notebook. Folders end in `/`.
#[derive(Deserialize, JsonSchema)]
struct ListArgs {
    /// Optional directory prefix. Defaults to the notebook root.
    #[serde(default)]
    path: Option<String>,
    /// How many levels to descend, from 1 (the default) to 5.
    #[serde(default)]
    depth: Option<usize>,
}

/// Copy a UTF-8 text file without re-emitting its contents in output tokens.
#[derive(Deserialize, JsonSchema)]
struct CopyArgs {
    /// Source file path (use `%/...` for the session notebook).
    from: String,
    /// Destination file path (use `%/...` for the session notebook).
    to: String,
}

/// Move or rename a UTF-8 text file without re-emitting its contents in output tokens.
#[derive(Deserialize, JsonSchema)]
struct MoveArgs {
    /// Source file path (use `%/...` for the session notebook).
    from: String,
    /// Destination file path (use `%/...` for the session notebook).
    to: String,
}

/// Delete a document from the session notebook (`%/...`). Never deletes host or workspace files.
#[derive(Deserialize, JsonSchema)]
struct DeleteArgs {
    /// Notebook document path to delete (such as `%/scratch/tmp.md`).
    path: String,
}

async fn delete_doc(
    store: &dyn BorrilStore,
    instance_id: &InstanceId,
    raw_path: &str,
    paired: bool,
) -> Result<ToolOutput, ToolError> {
    if paired && !is_notebook_path(raw_path) {
        return Err(ToolError::model(format!(
            "delete only removes session notebook documents (use a %/ path such as '%/{raw_path}'); \
             it never deletes host or workspace files"
        )));
    }
    let path = normalize_path(raw_path)?;
    let deleted = store
        .notebook_delete(instance_id, &path)
        .await
        .map_err(store_err)?;
    Ok(ToolOutput::json(json!({
        "path": format!("%/{path}"),
        "deleted": deleted,
    })))
}

async fn transfer_within_notebook(
    store: &dyn BorrilStore,
    instance_id: &InstanceId,
    config: &NotebookConfig,
    raw_from: &str,
    raw_to: &str,
    is_move: bool,
) -> Result<ToolOutput, ToolError> {
    let from = normalize_path(raw_from)?;
    let to = normalize_path(raw_to)?;
    if from == to {
        return Err(ToolError::model(format!(
            "source and destination are the same notebook path '{from}'"
        )));
    }
    for _ in 0..MAX_WRITE_ATTEMPTS {
        let src = store
            .notebook_get(instance_id, &from)
            .await
            .map_err(store_err)?;
        let src = existing_doc(&from, src.as_ref())?;
        let dest = store
            .notebook_get(instance_id, &to)
            .await
            .map_err(store_err)?;
        if is_move {
            if src.content.len() > config.max_file_bytes {
                return Err(ToolError::model(format!(
                    "notebook file is {} bytes, over the {} byte per-file limit",
                    src.content.len(),
                    config.max_file_bytes
                )));
            }
        } else {
            check_write_limits(store, instance_id, config, dest.as_ref(), src.content.len())
                .await?;
        }
        let now = now_epoch_ms();
        let doc = NotebookDoc {
            path: to.clone(),
            pinned: (is_move && src.pinned) || dest.as_ref().is_some_and(|d| d.pinned),
            last_writer: NotebookWriter::Model,
            created_at_ms: dest.as_ref().map_or(now, |d| d.created_at_ms),
            updated_at_ms: now,
            ..src.clone()
        };
        let expected = dest.as_ref().map_or("", |d| d.rev.as_str());
        if !store
            .notebook_put_if_rev(&doc, Some(expected))
            .await
            .map_err(store_err)?
        {
            continue;
        }
        if is_move {
            remove_moved(store, instance_id, src, &format!("%/{to}")).await?;
        }
        let mut result = json!({
            "from": format!("%/{from}"),
            "to": format!("%/{to}"),
            "rev": doc.rev,
            "bytes_written": doc.byte_len,
            "created": dest.is_none(),
        });
        if is_move {
            result["moved"] = json!(true);
        }
        return Ok(ToolOutput::json(result));
    }
    Err(kept_changing(&to))
}

#[allow(clippy::too_many_arguments)]
async fn transfer_file(
    store: Arc<dyn BorrilStore>,
    config: &NotebookConfig,
    file_root: Option<&dyn FileRoot>,
    cx: &ToolCx,
    raw_from: &str,
    raw_to: &str,
    is_move: bool,
) -> Result<ToolOutput, ToolError> {
    let Some(root) = file_root else {
        return transfer_within_notebook(
            store.as_ref(),
            &cx.session,
            config,
            raw_from,
            raw_to,
            is_move,
        )
        .await;
    };
    let from_nb = is_notebook_path(raw_from);
    let to_nb = is_notebook_path(raw_to);
    match (from_nb, to_nb) {
        (true, true) => {
            transfer_within_notebook(
                store.as_ref(),
                &cx.session,
                config,
                raw_from,
                raw_to,
                is_move,
            )
            .await
        }
        (true, false) => {
            let from = normalize_path(raw_from)?;
            let Some(src) = store
                .notebook_get(&cx.session, &from)
                .await
                .map_err(store_err)?
            else {
                return Err(ToolError::model(format!("{from}: not found in notebook")));
            };
            let mut out = root.write_text(cx, raw_to, &src.content).await?;
            if is_move {
                remove_moved(store.as_ref(), &cx.session, &src, raw_to).await?;
            }
            let mut result = json!({
                "from": format!("%/{from}"),
                "to": out.content.get("path").cloned().unwrap_or_else(|| json!(raw_to)),
                "bytes_written": src.byte_len,
            });
            if let Some(created) = out.content.get("created") {
                result["created"] = created.clone();
            }
            if is_move {
                result["moved"] = json!(true);
            }
            out.content = result;
            Ok(out)
        }
        (false, true) => {
            let to = normalize_path(raw_to)?;
            let content = root
                .read_text(cx, raw_from, config.max_file_bytes, is_move)
                .await?;
            let handle = NotebookHandle::new(store, cx.session.clone(), config.clone());
            let (doc, created) = handle.put_model(&to, &content).await?;
            if is_move {
                root.remove_file(cx, raw_from).await?;
            }
            let mut result = json!({
                "from": raw_from,
                "to": format!("%/{}", doc.path),
                "rev": doc.rev,
                "bytes_written": doc.byte_len,
                "created": created,
            });
            if is_move {
                result["moved"] = json!(true);
            }
            Ok(ToolOutput::json(result))
        }
        (false, false) => {
            if root.same_path(cx, raw_from, raw_to)? {
                return Err(ToolError::model(format!(
                    "source and destination are the same file '{raw_from}'"
                )));
            }
            let content = root.read_text(cx, raw_from, usize::MAX, is_move).await?;
            let mut out = root.write_text(cx, raw_to, &content).await?;
            if is_move {
                root.remove_file(cx, raw_from).await?;
            }
            let mut result = json!({
                "from": raw_from,
                "to": out.content.get("path").cloned().unwrap_or_else(|| json!(raw_to)),
                "bytes_written": content.len(),
            });
            if let Some(created) = out.content.get("created") {
                result["created"] = created.clone();
            }
            if is_move {
                result["moved"] = json!(true);
            }
            out.content = result;
            Ok(out)
        }
    }
}

fn build_tool<T: Tool>(
    rt: &BorrilRuntime,
    tool: T,
) -> (ToolSpec, ToolAttributes, Arc<dyn ToolHandler>) {
    let spec = tool_spec_of(&tool);
    let attributes = ToolAttributes::of_tool(&tool);
    let handler = rt.typed_tool_handler(tool);
    (spec, attributes, handler)
}

pub(crate) fn notebook_tools(
    rt: &BorrilRuntime,
    store: Arc<dyn BorrilStore>,
    config: NotebookConfig,
    file_root: Option<Arc<dyn FileRoot>>,
) -> Vec<(ToolSpec, ToolAttributes, Arc<dyn ToolHandler>)> {
    let covered = file_root
        .as_deref()
        .map_or(&[][..], FileRoot::covered_notebook_tools);
    let transfer_perm = file_root
        .as_deref()
        .map_or(Permission::Allow, FileRoot::write_permission);
    let mut tools = Vec::new();

    if !covered.contains(&"read") {
        let s = store.clone();
        tools.push(build_tool(
            rt,
            tool_fn("read", move |args: ReadArgs, cx: ToolCx| {
                let store = s.clone();
                async move {
                    read_doc(
                        store.as_ref(),
                        &cx.session,
                        &args.path,
                        args.offset,
                        args.limit,
                        args.tail,
                        args.ranges.as_deref(),
                        args.outline,
                    )
                    .await
                }
            })
            .read_only()
            .untrusted(),
        ));
    }

    if !covered.contains(&"write") {
        let s = store.clone();
        let c = config.clone();
        tools.push(build_tool(
            rt,
            tool_fn("write", move |args: WriteArgs, cx: ToolCx| {
                let store = s.clone();
                let cfg = c.clone();
                async move {
                    write_doc(
                        store.as_ref(),
                        &cx.session,
                        &cfg,
                        &args.path,
                        &args.content,
                        args.append,
                    )
                    .await
                }
            })
            .mutating()
            .permission(Permission::Allow),
        ));
    }

    if !covered.contains(&"edit") {
        let s = store.clone();
        let c = config.clone();
        tools.push(build_tool(
            rt,
            tool_fn("edit", move |args: EditArgs, cx: ToolCx| {
                let store = s.clone();
                let cfg = c.clone();
                async move {
                    let rep = TextReplacement {
                        old_string: args.old_string,
                        new_string: args.new_string,
                        replace_all: args.replace_all,
                    };
                    edit_doc(store.as_ref(), &cx.session, &cfg, &args.path, &rep).await
                }
            })
            .mutating()
            .permission(Permission::Allow),
        ));
    }

    if !covered.contains(&"edit_lines") {
        let s = store.clone();
        let c = config.clone();
        tools.push(build_tool(
            rt,
            tool_fn("edit_lines", move |args: EditLinesArgs, cx: ToolCx| {
                let store = s.clone();
                let cfg = c.clone();
                async move { edit_lines_doc(store.as_ref(), &cx.session, &cfg, &args).await }
            })
            .mutating()
            .permission(Permission::Allow),
        ));
    }

    if !covered.contains(&"multi_edit") {
        let s = store.clone();
        let c = config.clone();
        tools.push(build_tool(
            rt,
            tool_fn("multi_edit", move |args: MultiEditArgs, cx: ToolCx| {
                let store = s.clone();
                let cfg = c.clone();
                async move {
                    multi_edit_doc(store.as_ref(), &cx.session, &cfg, &args.path, &args.edits).await
                }
            })
            .mutating()
            .permission(Permission::Allow),
        ));
    }

    if !covered.contains(&"multi_edit_lines") {
        let s = store.clone();
        let c = config.clone();
        tools.push(build_tool(
            rt,
            tool_fn(
                "multi_edit_lines",
                move |args: MultiEditLinesArgs, cx: ToolCx| {
                    let store = s.clone();
                    let cfg = c.clone();
                    async move {
                        multi_edit_lines_doc(
                            store.as_ref(),
                            &cx.session,
                            &cfg,
                            &args.path,
                            &args.rev,
                            &args.edits,
                        )
                        .await
                    }
                },
            )
            .mutating()
            .permission(Permission::Allow),
        ));
    }

    if !covered.contains(&"glob") {
        let s = store.clone();
        tools.push(build_tool(
            rt,
            tool_fn("glob", move |args: GlobArgs, cx: ToolCx| {
                let store = s.clone();
                async move {
                    let pat = args
                        .pattern
                        .trim()
                        .strip_prefix("%/")
                        .unwrap_or(&args.pattern);
                    glob_docs(store.as_ref(), &cx.session, pat, args.path.as_deref()).await
                }
            })
            .read_only(),
        ));
    }

    if !covered.contains(&"grep") {
        let s = store.clone();
        tools.push(build_tool(
            rt,
            tool_fn("grep", move |args: GrepArgs, cx: ToolCx| {
                let store = s.clone();
                async move { grep_docs(store.as_ref(), &cx.session, &args.query()).await }
            })
            .read_only()
            .untrusted(),
        ));
    }

    if !covered.contains(&"list") {
        let s = store.clone();
        tools.push(build_tool(
            rt,
            tool_fn("list", move |args: ListArgs, cx: ToolCx| {
                let store = s.clone();
                async move {
                    let depth = args.depth.unwrap_or(1);
                    list_docs(store.as_ref(), &cx.session, args.path.as_deref(), depth).await
                }
            })
            .read_only(),
        ));
    }

    let s = store.clone();
    let c = config.clone();
    let r = file_root.clone();
    tools.push(build_tool(
        rt,
        tool_fn("copy", move |args: CopyArgs, cx: ToolCx| {
            let store = s.clone();
            let cfg = c.clone();
            let root = r.clone();
            async move {
                transfer_file(
                    store,
                    &cfg,
                    root.as_deref(),
                    &cx,
                    &args.from,
                    &args.to,
                    false,
                )
                .await
            }
        })
        .mutating()
        .permission(transfer_perm),
    ));

    let s = store.clone();
    let c = config.clone();
    let r = file_root.clone();
    tools.push(build_tool(
        rt,
        tool_fn("move", move |args: MoveArgs, cx: ToolCx| {
            let store = s.clone();
            let cfg = c.clone();
            let root = r.clone();
            async move {
                transfer_file(
                    store,
                    &cfg,
                    root.as_deref(),
                    &cx,
                    &args.from,
                    &args.to,
                    true,
                )
                .await
            }
        })
        .mutating()
        .permission(transfer_perm),
    ));

    let s = store.clone();
    let paired = file_root.is_some();
    tools.push(build_tool(
        rt,
        tool_fn("delete", move |args: DeleteArgs, cx: ToolCx| {
            let store = s.clone();
            async move { delete_doc(store.as_ref(), &cx.session, &args.path, paired).await }
        })
        .mutating()
        .permission(Permission::Allow),
    ));

    if config.send_file {
        let s = store;
        let hygiene = rt.hygiene();
        let runtime = rt.downgrade_inner();
        let r = file_root;
        tools.push(
            build_tool(
                rt,
                tool_fn("send_file", move |args: SendFileArgs, cx: ToolCx| {
                    let store = s.clone();
                    let hygiene = hygiene.clone();
                    let runtime = runtime.clone();
                    let root = r.clone();
                    async move {
                        send_file_tool(store, hygiene, runtime, root.as_deref(), &cx, args).await
                    }
                })
                .mutating()
                .permission(Permission::Allow),
            ),
        );
    }

    tools
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::sqlite::SqliteStore;
    use futures::future::join_all;

    async fn shared_notebook() -> (SqliteStore, InstanceId, NotebookConfig) {
        let store = SqliteStore::open_in_memory().unwrap();
        let id = InstanceId::new("lead", "ada");
        store
            .claim_and_hydrate(&id, "boot", 60_000, 1)
            .await
            .unwrap();
        (store, id, NotebookConfig::default())
    }

    async fn text(store: &SqliteStore, id: &InstanceId, path: &str) -> Option<String> {
        store
            .notebook_get(id, path)
            .await
            .unwrap()
            .map(|doc| doc.content)
    }

    #[tokio::test]
    async fn concurrent_appends_and_edits_all_land() {
        let (store, id, cfg) = shared_notebook().await;
        let lines: Vec<String> = (0..12).map(|n| format!("finding {n}\n")).collect();
        for done in join_all(
            lines
                .iter()
                .map(|line| write_doc(&store, &id, &cfg, "findings.md", line, true)),
        )
        .await
        {
            done.unwrap();
        }
        let content = text(&store, &id, "findings.md").await.unwrap();
        for line in &lines {
            assert_eq!(content.matches(line.as_str()).count(), 1, "{content}");
        }

        let edits: Vec<TextReplacement> = (0..12)
            .map(|n| TextReplacement {
                old_string: format!("finding {n}\n"),
                new_string: format!("checked {n}\n"),
                replace_all: false,
            })
            .collect();
        for done in join_all(
            edits
                .iter()
                .map(|edit| edit_doc(&store, &id, &cfg, "findings.md", edit)),
        )
        .await
        {
            done.unwrap();
        }
        let content = text(&store, &id, "findings.md").await.unwrap();
        assert!(!content.contains("finding"), "{content}");
        assert_eq!(content.matches("checked").count(), 12, "{content}");
    }

    #[tokio::test]
    async fn of_two_line_edits_at_one_revision_only_one_succeeds() {
        let (store, id, cfg) = shared_notebook().await;
        write_doc(&store, &id, &cfg, "plan.md", "one\ntwo\n", false)
            .await
            .unwrap();
        let rev = store
            .notebook_get(&id, "plan.md")
            .await
            .unwrap()
            .unwrap()
            .rev;
        let edit = |start_line: usize, text: &str| EditLinesArgs {
            path: "plan.md".into(),
            rev: rev.clone(),
            start_line,
            end_line: None,
            new_string: text.into(),
        };
        let (first, second) = (edit(1, "ONE"), edit(2, "TWO"));
        let (a, b) = tokio::join!(
            edit_lines_doc(&store, &id, &cfg, &first),
            edit_lines_doc(&store, &id, &cfg, &second),
        );
        assert!(a.is_ok() != b.is_ok(), "{a:?} {b:?}");
        let refused = a.err().or(b.err()).unwrap().to_string();
        assert!(refused.contains("revision mismatch"), "{refused}");
    }

    #[tokio::test]
    async fn a_move_never_drops_text_appended_while_it_runs() {
        let (store, id, cfg) = shared_notebook().await;
        for round in 0..20 {
            let (from, to) = (format!("from{round}.md"), format!("to{round}.md"));
            write_doc(&store, &id, &cfg, &from, "early\n", false)
                .await
                .unwrap();
            let (moved, appended) = tokio::join!(
                transfer_within_notebook(&store, &id, &cfg, &from, &to, true),
                write_doc(&store, &id, &cfg, &from, "late\n", true),
            );
            appended.unwrap();
            let kept = [
                text(&store, &id, &from).await.unwrap_or_default(),
                text(&store, &id, &to).await.unwrap_or_default(),
            ]
            .concat();
            assert!(kept.contains("late\n"), "round {round}: {kept:?}");
            assert!(kept.contains("early\n"), "round {round}: {kept:?}");
            if text(&store, &id, &from)
                .await
                .is_some_and(|t| t.contains("early"))
            {
                assert!(
                    moved.unwrap_err().to_string().contains("changed"),
                    "round {round}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_moved_source_that_is_already_gone_is_no_error() {
        let (store, id, cfg) = shared_notebook().await;
        write_doc(&store, &id, &cfg, "from.md", "early\n", false)
            .await
            .unwrap();
        let src = store.notebook_get(&id, "from.md").await.unwrap().unwrap();
        write_doc(&store, &id, &cfg, "from.md", "late\n", true)
            .await
            .unwrap();
        let kept = remove_moved(&store, &id, &src, "%/to.md")
            .await
            .unwrap_err()
            .to_string();
        assert!(kept.contains("so it was kept"), "{kept}");
        assert!(store.notebook_delete(&id, "from.md").await.unwrap());
        remove_moved(&store, &id, &src, "%/to.md").await.unwrap();
    }

    #[tokio::test]
    async fn grep_caps_the_matches_of_one_document() {
        let (store, id, cfg) = shared_notebook().await;
        for (path, content) in [
            ("a.log", "plain\nhit\nhit\nhit\n"),
            ("b.md", "hit\nafter\n"),
        ] {
            write_doc(&store, &id, &cfg, path, content, false)
                .await
                .unwrap();
        }
        let handle = NotebookHandle::new(Arc::new(store), id, cfg);
        let args: GrepArgs = serde_json::from_value(json!({
            "pattern": "hit", "output_mode": "content", "context": 1, "max_per_file": 1
        }))
        .unwrap();
        let found = handle.grep(args.query()).await.unwrap().content;
        assert_eq!(
            found["results"],
            json!(["a.log-1-plain", "a.log:2:hit", "b.md:1:hit", "b.md-2-after"])
        );
        assert_eq!(found["capped_files"], json!(["a.log:3"]));
    }

    #[tokio::test]
    async fn text_with_a_nul_character_is_refused_before_it_reaches_the_store() {
        let (store, id, cfg) = shared_notebook().await;
        let refused = write_doc(&store, &id, &cfg, "a.md", "a\0b", false)
            .await
            .unwrap_err();
        assert!(
            matches!(&refused, ToolError::Model(m) if m.contains("NUL")),
            "{refused:?}"
        );
        assert_eq!(text(&store, &id, "a.md").await, None);
        let refused = put_host_doc(&store, &id, None, "a.md", "a\0b", false, None)
            .await
            .unwrap_err();
        assert!(
            matches!(&refused, crate::runtime::RuntimeError::Validation(m) if m.contains("NUL")),
            "{refused:?}"
        );
        write_doc(&store, &id, &cfg, "a.md", "a-b", false)
            .await
            .unwrap();
        let edit = TextReplacement {
            old_string: "-".into(),
            new_string: "\0".into(),
            replace_all: false,
        };
        let refused = edit_doc(&store, &id, &cfg, "a.md", &edit)
            .await
            .unwrap_err();
        assert!(
            matches!(&refused, ToolError::Model(m) if m.contains("NUL")),
            "{refused:?}"
        );
    }

    #[test]
    fn normalize_path_handles_prefix_and_rejects_traversal() {
        assert_eq!(normalize_path("heartbeat.md").unwrap(), "heartbeat.md");
        assert_eq!(normalize_path("%/notes/plan.md").unwrap(), "notes/plan.md");
        assert_eq!(normalize_path("/a/./b//c.txt").unwrap(), "a/b/c.txt");
        assert!(normalize_path("").is_err());
        assert!(normalize_path("notes/").is_err());
        assert!(normalize_path("../escape.txt").is_err());
        assert!(normalize_path("a/../b.txt").is_err());
        assert!(normalize_path("bad\0name").is_err());
        assert_eq!(normalize_prefix(Some("%/")).unwrap(), None);
        assert_eq!(
            normalize_prefix(Some("%/notes/")).unwrap(),
            Some("notes".into())
        );
    }
}
