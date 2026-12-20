//! Store-backed per-instance UTF-8 text notebook for Borril agents.

use crate::fn_tool::tool_fn;
use crate::runtime::BorrilRuntime;
use crate::store::{BorrilStore, NotebookDoc, NotebookEntry, NotebookWriter};
use crate::text_edit::{
    LineReplacement, ReplaceError, TextReplacement, apply_line_range, apply_line_ranges,
    json_escaped_len, near_match_hint, plain_rev, replace_text_crlf, with_diff,
};
use crate::time::now_epoch_ms;
use crate::tools::ToolHandler;
use crate::typed_tool::{
    Permission, Tool, ToolAttributes, ToolCx, ToolError, ToolOutput, tool_spec_of,
};
use borril_kernel::{InstanceId, ToolDetail, ToolSpec};
use regex::RegexBuilder;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

const DEFAULT_READ_LINES: usize = 2000;
const MAX_READ_BYTES: usize = 16 * 1024;
const MAX_LINE_CHARS: usize = 2000;
const MAX_LIST_ENTRIES: usize = 1000;
const DEFAULT_GREP_RESULTS: usize = 250;
const MAX_GREP_RESULTS: usize = 2000;
const MAX_GREP_CONTEXT: usize = 10;

/// Per-agent limits for the store-backed session notebook.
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
}

impl Default for NotebookConfig {
    fn default() -> Self {
        Self {
            max_file_bytes: 2 * 1024 * 1024,
            max_total_bytes: 16 * 1024 * 1024,
            max_files: 200,
            max_pinned_bytes: 32 * 1024,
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

pub(crate) fn notebook_instructions() -> String {
    "You have a durable session notebook stored per conversation. Use `read`, `write`, `edit`, \
     `edit_lines`, `multi_edit`, `multi_edit_lines`, `glob`, `grep`, and `list` to store, \
     search, and surgically update long-form text documents across turns and restarts. Prefer \
     `edit`, `multi_edit`, `edit_lines`, and `multi_edit_lines` over rewriting whole documents."
        .to_string()
}

fn store_err(err: crate::store::StoreError) -> ToolError {
    ToolError::fatal(format!("notebook store error: {err}"))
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

pub(crate) async fn put_host_doc(
    store: &dyn BorrilStore,
    instance_id: &InstanceId,
    config: Option<&NotebookConfig>,
    raw_path: &str,
    content: &str,
    pinned: bool,
) -> Result<NotebookDoc, crate::runtime::RuntimeError> {
    let path = normalize_path(raw_path)
        .map_err(|e| crate::runtime::RuntimeError::Validation(e.to_string()))?;
    let existing = store.notebook_get(instance_id, &path).await?;
    if let Some(cfg) = config {
        check_write_limits(store, instance_id, cfg, existing.as_ref(), content.len())
            .await
            .map_err(|e| crate::runtime::RuntimeError::Validation(e.to_string()))?;
    }
    let now = now_epoch_ms();
    let doc = NotebookDoc {
        instance_id: instance_id.canonical(),
        path,
        byte_len: content.len() as u64,
        rev: plain_rev(content.as_bytes()),
        content: content.to_string(),
        pinned,
        last_writer: NotebookWriter::User,
        created_at_ms: existing.as_ref().map_or(now, |d| d.created_at_ms),
        updated_at_ms: now,
    };
    store.notebook_put(&doc).await?;
    Ok(doc)
}

async fn read_doc(
    store: &dyn BorrilStore,
    instance_id: &InstanceId,
    raw_path: &str,
    offset: Option<usize>,
    limit: Option<usize>,
) -> Result<ToolOutput, ToolError> {
    let path = normalize_path(raw_path)?;
    let Some(doc) = store
        .notebook_get(instance_id, &path)
        .await
        .map_err(store_err)?
    else {
        return Err(ToolError::model(format!("{path}: not found in notebook")));
    };
    let start = offset.unwrap_or(1).max(1);
    let limit = limit.unwrap_or(DEFAULT_READ_LINES).max(1);
    let end = start.saturating_add(limit);
    let mut content = String::new();
    let mut total = 0usize;
    let mut last = start.saturating_sub(1);
    let mut used = 0usize;
    let mut cut_short = false;
    for raw_line in doc.content.split_inclusive('\n') {
        total += 1;
        if total < start || total >= end || cut_short {
            continue;
        }
        let line = raw_line.strip_suffix('\n').unwrap_or(raw_line);
        let line = line.strip_suffix('\r').unwrap_or(line);
        let shown: Cow<'_, str> = if line.chars().count() > MAX_LINE_CHARS {
            let kept: String = line.chars().take(MAX_LINE_CHARS).collect();
            Cow::Owned(format!("{kept}… [line cut at {MAX_LINE_CHARS} characters]"))
        } else {
            Cow::Borrowed(line)
        };
        let numbered = format!("{total:>6}\t{shown}\n");
        let cost = json_escaped_len(&numbered) + 2;
        if !content.is_empty() && used + cost > MAX_READ_BYTES {
            cut_short = true;
            continue;
        }
        content.push_str(&numbered);
        used += cost;
        last = total;
    }
    if total > 0 && start > total {
        return Err(ToolError::model(format!(
            "offset {start} is past the end of {path}, which has {total} lines"
        )));
    }
    let mut result = json!({
        "path": path,
        "rev": doc.rev,
        "content": content,
        "first_line": start,
        "last_line": last,
        "total_lines": total,
    });
    if last < total {
        result["next_offset"] = json!(last + 1);
    }
    let detail = ToolDetail::File {
        path,
        start_line: (last >= start).then_some(start as u64),
        end_line: (last >= start).then_some(last as u64),
    };
    Ok(ToolOutput::json(result).with_detail(detail))
}

async fn write_doc(
    store: &dyn BorrilStore,
    instance_id: &InstanceId,
    config: &NotebookConfig,
    raw_path: &str,
    content: &str,
) -> Result<ToolOutput, ToolError> {
    let path = normalize_path(raw_path)?;
    let existing = store
        .notebook_get(instance_id, &path)
        .await
        .map_err(store_err)?;
    check_write_limits(store, instance_id, config, existing.as_ref(), content.len()).await?;
    let now = now_epoch_ms();
    let created = existing.is_none();
    let rev = plain_rev(content.as_bytes());
    let doc = NotebookDoc {
        instance_id: instance_id.canonical(),
        path: path.clone(),
        content: content.to_string(),
        byte_len: content.len() as u64,
        rev: rev.clone(),
        pinned: existing.as_ref().is_some_and(|d| d.pinned),
        last_writer: NotebookWriter::Model,
        created_at_ms: existing.as_ref().map_or(now, |d| d.created_at_ms),
        updated_at_ms: now,
    };
    store.notebook_put(&doc).await.map_err(store_err)?;
    let result = json!({
        "path": path,
        "rev": rev,
        "bytes_written": content.len(),
        "created": created,
    });
    Ok(with_diff(
        result,
        &path,
        existing.as_ref().map_or("", |d| d.content.as_str()),
        content,
    ))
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
    let Some(existing) = store
        .notebook_get(instance_id, &path)
        .await
        .map_err(store_err)?
    else {
        return Err(ToolError::model(format!("{path}: not found in notebook")));
    };
    let (updated, replaced) = apply_exact(&existing.content, edit, &path, None)?;
    check_write_limits(store, instance_id, config, Some(&existing), updated.len()).await?;
    let rev = plain_rev(updated.as_bytes());
    let doc = NotebookDoc {
        content: updated.clone(),
        byte_len: updated.len() as u64,
        rev: rev.clone(),
        last_writer: NotebookWriter::Model,
        updated_at_ms: now_epoch_ms(),
        ..existing.clone()
    };
    store.notebook_put(&doc).await.map_err(store_err)?;
    let result = json!({ "path": path, "rev": rev, "replacements": replaced });
    Ok(with_diff(result, &path, &existing.content, &updated))
}

async fn edit_lines_doc(
    store: &dyn BorrilStore,
    instance_id: &InstanceId,
    config: &NotebookConfig,
    args: &EditLinesArgs,
) -> Result<ToolOutput, ToolError> {
    let path = normalize_path(&args.path)?;
    let Some(existing) = store
        .notebook_get(instance_id, &path)
        .await
        .map_err(store_err)?
    else {
        return Err(ToolError::model(format!("{path}: not found in notebook")));
    };
    check_rev(&path, &existing.rev, &args.rev)?;
    let end_line = args.end_line.unwrap_or(args.start_line);
    let (updated, _) = apply_line_range(
        &existing.content,
        args.start_line,
        end_line,
        &args.new_string,
        &path,
        "",
    )?;
    check_write_limits(store, instance_id, config, Some(&existing), updated.len()).await?;
    let next_rev = plain_rev(updated.as_bytes());
    let doc = NotebookDoc {
        content: updated.clone(),
        byte_len: updated.len() as u64,
        rev: next_rev.clone(),
        last_writer: NotebookWriter::Model,
        updated_at_ms: now_epoch_ms(),
        ..existing.clone()
    };
    store.notebook_put(&doc).await.map_err(store_err)?;
    let result = json!({
        "path": path,
        "rev": next_rev,
        "start_line": args.start_line,
        "end_line": end_line,
    });
    Ok(with_diff(result, &path, &existing.content, &updated))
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
    let Some(existing) = store
        .notebook_get(instance_id, &path)
        .await
        .map_err(store_err)?
    else {
        return Err(ToolError::model(format!("{path}: not found in notebook")));
    };
    let mut text: Cow<'_, str> = Cow::Borrowed(&existing.content);
    let mut replaced = 0usize;
    for (i, one) in edits.iter().enumerate() {
        let (updated, n) = apply_exact(&text, one, &path, Some(i)).map_err(|e| match e {
            ToolError::Model(msg) => {
                ToolError::model(format!("{msg} No edit was made: the file is unchanged."))
            }
            other => other,
        })?;
        text = Cow::Owned(updated);
        replaced += n;
    }
    let updated = text.into_owned();
    check_write_limits(store, instance_id, config, Some(&existing), updated.len()).await?;
    let rev = plain_rev(updated.as_bytes());
    let doc = NotebookDoc {
        content: updated.clone(),
        byte_len: updated.len() as u64,
        rev: rev.clone(),
        last_writer: NotebookWriter::Model,
        updated_at_ms: now_epoch_ms(),
        ..existing.clone()
    };
    store.notebook_put(&doc).await.map_err(store_err)?;
    let result =
        json!({ "path": path, "rev": rev, "edits": edits.len(), "replacements": replaced });
    Ok(with_diff(result, &path, &existing.content, &updated))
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
    let Some(existing) = store
        .notebook_get(instance_id, &path)
        .await
        .map_err(store_err)?
    else {
        return Err(ToolError::model(format!("{path}: not found in notebook")));
    };
    check_rev(&path, &existing.rev, rev)?;
    let (updated, _) = apply_line_ranges(&existing.content, edits, &path)?;
    check_write_limits(store, instance_id, config, Some(&existing), updated.len()).await?;
    let next_rev = plain_rev(updated.as_bytes());
    let doc = NotebookDoc {
        content: updated.clone(),
        byte_len: updated.len() as u64,
        rev: next_rev.clone(),
        last_writer: NotebookWriter::Model,
        updated_at_ms: now_epoch_ms(),
        ..existing.clone()
    };
    store.notebook_put(&doc).await.map_err(store_err)?;
    let result = json!({
        "path": path,
        "rev": next_rev,
        "edits": edits.len(),
    });
    Ok(with_diff(result, &path, &existing.content, &updated))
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

#[derive(Clone, Copy, Debug, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum OutputMode {
    #[default]
    FilesWithMatches,
    Content,
    Count,
}

impl OutputMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::FilesWithMatches => "files_with_matches",
            Self::Content => "content",
            Self::Count => "count",
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn grep_docs(
    store: &dyn BorrilStore,
    instance_id: &InstanceId,
    pattern: &str,
    raw_path: Option<&str>,
    glob: Option<&str>,
    mode: OutputMode,
    case_insensitive: bool,
    context: Option<usize>,
    max_results: Option<usize>,
) -> Result<Value, ToolError> {
    let re = RegexBuilder::new(pattern)
        .case_insensitive(case_insensitive)
        .build()
        .map_err(|e| ToolError::model(format!("invalid regex '{pattern}': {e}")))?;
    let prefix = normalize_prefix(raw_path)?;
    let entries = store
        .notebook_list(instance_id, prefix.as_deref())
        .await
        .map_err(store_err)?;
    let limit = max_results
        .unwrap_or(DEFAULT_GREP_RESULTS)
        .clamp(1, MAX_GREP_RESULTS);
    let context = context.unwrap_or(0).min(MAX_GREP_CONTEXT);
    let mut results: Vec<String> = Vec::new();
    let mut matched_paths: Vec<String> = Vec::new();
    let mut truncated = false;

    for entry in entries {
        if let Some(g) = glob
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
            OutputMode::FilesWithMatches => {
                if results.len() >= limit {
                    truncated = true;
                    break;
                }
                results.push(doc.path);
            }
            OutputMode::Count => {
                if results.len() >= limit {
                    truncated = true;
                    break;
                }
                results.push(format!("{}:{}", doc.path, hits.len()));
            }
            OutputMode::Content => {
                matched_paths.push(doc.path.clone());
                let mut emit: BTreeMap<usize, bool> = BTreeMap::new();
                for &idx in &hits {
                    let lo = idx.saturating_sub(context);
                    let hi = (idx + context).min(lines.len().saturating_sub(1));
                    for line_idx in lo..=hi {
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
                    results.push(format!(
                        "{}{sep}{}{sep}{}",
                        doc.path,
                        line_idx + 1,
                        lines[line_idx]
                    ));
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
    if matches!(mode, OutputMode::Content) && !matched_paths.is_empty() {
        out["paths"] = json!(matched_paths);
    }
    Ok(out)
}

/// Read a notebook document as numbered lines (`line<TAB>text`) with a short revision (`rev`).
/// Reads up to 2000 lines or 16 KiB per call (`next_offset` marks more lines).
#[derive(Deserialize, JsonSchema)]
struct ReadArgs {
    /// Document path in the session notebook, such as `heartbeat.md` or `notes/plan.md`.
    path: String,
    /// 1-based start line (default 1).
    #[serde(default)]
    offset: Option<usize>,
    /// Maximum lines to return (default 2000).
    #[serde(default)]
    limit: Option<usize>,
}

/// Create or replace a whole notebook document. Prefer `edit` or `edit_lines` for partial changes.
#[derive(Deserialize, JsonSchema)]
struct WriteArgs {
    /// Document path in the session notebook.
    path: String,
    /// Full new UTF-8 document content.
    content: String,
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
    output_mode: OutputMode,
    /// Match regardless of case (default false).
    #[serde(default)]
    case_insensitive: bool,
    /// Lines of context to show before and after each match in `content` mode, at most 10.
    #[serde(default)]
    context: Option<usize>,
    /// Most results to return, at most 2000. Defaults to 250.
    #[serde(default)]
    max_results: Option<usize>,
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
) -> Vec<(ToolSpec, ToolAttributes, Arc<dyn ToolHandler>)> {
    let s = store.clone();
    let read = build_tool(
        rt,
        tool_fn("read", move |args: ReadArgs, cx: ToolCx| {
            let store = s.clone();
            async move {
                read_doc(
                    store.as_ref(),
                    &cx.instance_id,
                    &args.path,
                    args.offset,
                    args.limit,
                )
                .await
            }
        })
        .read_only(),
    );

    let s = store.clone();
    let c = config.clone();
    let write = build_tool(
        rt,
        tool_fn("write", move |args: WriteArgs, cx: ToolCx| {
            let store = s.clone();
            let cfg = c.clone();
            async move {
                write_doc(
                    store.as_ref(),
                    &cx.instance_id,
                    &cfg,
                    &args.path,
                    &args.content,
                )
                .await
            }
        })
        .mutating()
        .permission(Permission::Allow),
    );

    let s = store.clone();
    let c = config.clone();
    let edit = build_tool(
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
                edit_doc(store.as_ref(), &cx.instance_id, &cfg, &args.path, &rep).await
            }
        })
        .mutating()
        .permission(Permission::Allow),
    );

    let s = store.clone();
    let c = config.clone();
    let edit_lines = build_tool(
        rt,
        tool_fn("edit_lines", move |args: EditLinesArgs, cx: ToolCx| {
            let store = s.clone();
            let cfg = c.clone();
            async move { edit_lines_doc(store.as_ref(), &cx.instance_id, &cfg, &args).await }
        })
        .mutating()
        .permission(Permission::Allow),
    );

    let s = store.clone();
    let c = config.clone();
    let multi_edit = build_tool(
        rt,
        tool_fn("multi_edit", move |args: MultiEditArgs, cx: ToolCx| {
            let store = s.clone();
            let cfg = c.clone();
            async move {
                multi_edit_doc(
                    store.as_ref(),
                    &cx.instance_id,
                    &cfg,
                    &args.path,
                    &args.edits,
                )
                .await
            }
        })
        .mutating()
        .permission(Permission::Allow),
    );

    let s = store.clone();
    let c = config;
    let multi_edit_lines = build_tool(
        rt,
        tool_fn(
            "multi_edit_lines",
            move |args: MultiEditLinesArgs, cx: ToolCx| {
                let store = s.clone();
                let cfg = c.clone();
                async move {
                    multi_edit_lines_doc(
                        store.as_ref(),
                        &cx.instance_id,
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
    );

    let s = store.clone();
    let glob = build_tool(
        rt,
        tool_fn("glob", move |args: GlobArgs, cx: ToolCx| {
            let store = s.clone();
            async move {
                glob_docs(
                    store.as_ref(),
                    &cx.instance_id,
                    &args.pattern,
                    args.path.as_deref(),
                )
                .await
            }
        })
        .read_only(),
    );

    let s = store.clone();
    let grep = build_tool(
        rt,
        tool_fn("grep", move |args: GrepArgs, cx: ToolCx| {
            let store = s.clone();
            async move {
                grep_docs(
                    store.as_ref(),
                    &cx.instance_id,
                    &args.pattern,
                    args.path.as_deref(),
                    args.glob.as_deref(),
                    args.output_mode,
                    args.case_insensitive,
                    args.context,
                    args.max_results,
                )
                .await
            }
        })
        .read_only(),
    );

    let list = build_tool(
        rt,
        tool_fn("list", move |args: ListArgs, cx: ToolCx| {
            let store = store.clone();
            async move {
                let depth = args.depth.unwrap_or(1);
                list_docs(store.as_ref(), &cx.instance_id, args.path.as_deref(), depth).await
            }
        })
        .read_only(),
    );

    vec![
        read,
        write,
        edit,
        edit_lines,
        multi_edit,
        multi_edit_lines,
        glob,
        grep,
        list,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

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
