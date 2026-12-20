use super::paths::Project;
pub(crate) use crate::filetools::looks_binary;
use crate::filetools::{
    self, ListCollector, MAX_LIST_ENTRIES, ReplaceError, SNIFF_BYTES, TextReadOptions,
};
use borril_runtime::{ToolDetail, ToolError, ToolOutput};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

pub(crate) type RevKey = [u8; 32];

pub(crate) fn new_rev_key() -> RevKey {
    let mut key = [0u8; 32];
    key[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    key[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    key
}

struct RevHasher {
    plain: Sha256,
    keyed: Sha256,
}

impl RevHasher {
    fn new(key: &RevKey) -> Self {
        let mut keyed = Sha256::new();
        keyed.update(key);
        Self {
            plain: Sha256::new(),
            keyed,
        }
    }

    fn update(&mut self, bytes: &[u8]) {
        self.plain.update(bytes);
        self.keyed.update(bytes);
    }

    fn finish(self, hidden: bool) -> String {
        let digest = if hidden { self.keyed } else { self.plain }.finalize();
        format!(
            "{:02x}{:02x}{:02x}{:02x}",
            digest[0], digest[1], digest[2], digest[3]
        )
    }
}

struct LineMasking<'a> {
    lines: borril_kernel::LineMasker,
    known: &'a [String],
    hidden: bool,
}

impl<'a> LineMasking<'a> {
    fn new(path: &Path, secret: bool, known: &'a [String]) -> Self {
        Self {
            lines: borril_kernel::LineMasker::for_file(&path.to_string_lossy(), secret),
            known,
            hidden: secret || known.iter().any(|value| value.contains('\n')),
        }
    }

    fn line(&mut self, text: &str) -> String {
        let masked = self.lines.mask_line(&replace_known(text, self.known));
        self.hidden |= masked != text;
        masked
    }
}

pub(crate) fn masked_lines(path: &Path, secret: bool, known: &[String], text: &str) -> Vec<String> {
    let mut masking = LineMasking::new(path, secret, known);
    text.lines().map(|line| masking.line(line)).collect()
}

fn file_rev(project: &Project, path: &Path, secret: bool, known: &[String], text: &str) -> String {
    let mut masking = LineMasking::new(path, secret, known);
    for line in text.split_inclusive('\n') {
        if masking.hidden {
            break;
        }
        let line = line.strip_suffix('\n').unwrap_or(line);
        masking.line(line.strip_suffix('\r').unwrap_or(line));
    }
    let mut hasher = RevHasher::new(&project.rev_key);
    hasher.update(text.as_bytes());
    hasher.finish(masking.hidden)
}

struct HashingReader<R> {
    inner: R,
    hasher: RevHasher,
}

impl<R> HashingReader<R> {
    fn new(key: &RevKey, inner: R) -> Self {
        Self {
            inner,
            hasher: RevHasher::new(key),
        }
    }
}

impl<R: Read> Read for HashingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.hasher.update(&buf[..n]);
        }
        Ok(n)
    }
}

pub(crate) const DEFAULT_READ_LINES: usize = 2000;
pub(crate) const MAX_READ_BYTES: usize = 16 * 1024;
const MAX_LINE_CHARS: usize = 2000;
const MAX_EDIT_BYTES: u64 = 16 * 1024 * 1024;
const MAX_VIEW_IMAGE_BYTES: u64 = 5 * 1024 * 1024;
pub(crate) const MAX_ENTRIES: usize = MAX_LIST_ENTRIES;
pub(crate) const MAX_DIFF_BYTES: usize = 48 * 1024;
const DIFF_DEADLINE: std::time::Duration = std::time::Duration::from_secs(1);

pub(crate) fn unified_diff(shown: &str, old: &str, new: &str) -> String {
    let diff = similar::TextDiff::configure()
        .timeout(DIFF_DEADLINE)
        .diff_lines(old, new);
    diff.unified_diff()
        .context_radius(3)
        .header(&format!("a/{shown}"), &format!("b/{shown}"))
        .to_string()
}

pub(crate) fn with_diff(content: Value, shown: &str, old: &str, new: &str) -> ToolOutput {
    let diff = unified_diff(shown, old, new);
    let out = ToolOutput::json(content);
    let escaped = |text: &str| serde_json::to_string(text).map_or(text.len(), |j| j.len() - 2);
    if escaped(&diff) <= MAX_DIFF_BYTES {
        return out.with_detail(ToolDetail::Diff {
            path: shown.to_string(),
            diff,
        });
    }
    let mut cut = 0;
    let mut used = 0;
    for line in diff.split_inclusive('\n') {
        used += escaped(line);
        if used > MAX_DIFF_BYTES {
            break;
        }
        cut += line.len();
    }
    out.with_detail(ToolDetail::Diff {
        path: shown.to_string(),
        diff: diff[..cut].to_string(),
    })
    .with_detail(ToolDetail::Truncated {
        original_bytes: diff.len() as u64,
        artifact_id: None,
    })
}

fn io_error(project: &Project, path: &Path, err: std::io::Error) -> ToolError {
    ToolError::model(format!("{}: {err}", project.show(path)))
}

pub(crate) type SecretCheck<'a> = &'a dyn Fn(&Path) -> bool;

pub(crate) const MASKED_WRITE: &str = "*** in this file's content as you read it stands for a \
     secret value that is masked from you, and writing *** would destroy the value. Leave the \
     lines that show *** unchanged, edit only the other lines, and ask the person to change a \
     secret value themselves.";

fn masker(path: &Path, secret: bool) -> fn(&str) -> String {
    let config = borril_kernel::config_file(&path.to_string_lossy());
    if secret && config {
        borril_kernel::mask_secret_config_file
    } else if secret {
        borril_kernel::mask_secret_file
    } else if config {
        borril_kernel::mask_config_file
    } else {
        borril_kernel::mask_text
    }
}

fn replace_known(input: &str, known: &[String]) -> String {
    let mut out = input.to_string();
    let mut values: Vec<&String> = known.iter().filter(|value| !value.is_empty()).collect();
    values.sort_by_key(|value| std::cmp::Reverse(value.len()));
    for secret in values {
        if out.contains(secret.as_str()) {
            out = out.replace(secret.as_str(), borril_kernel::MASK);
        }
    }
    out
}

fn masked(mask: fn(&str) -> String, known: &[String], text: &str) -> String {
    mask(&replace_known(text, known))
}

fn hidden_spans(old: &str, masked: &str) -> Vec<std::ops::Range<usize>> {
    let token = borril_kernel::MASK;
    if masked == old {
        return Vec::new();
    }
    let mut spans = Vec::new();
    let mut cursor = 0;
    let mut parts = masked.split(token);
    let Some(prefix) = parts.next() else {
        return Vec::new();
    };
    if !old[cursor..].starts_with(prefix) {
        spans.push(0..old.len());
        return spans;
    }
    cursor += prefix.len();
    for part in parts {
        if part.is_empty() {
            continue;
        }
        match old[cursor..].find(part) {
            Some(at) => {
                let end = cursor + at;
                if end > cursor && &old[cursor..end] != token {
                    spans.push(cursor..end);
                }
                cursor = end + part.len();
            }
            None => {
                if cursor < old.len() && &old[cursor..] != token {
                    spans.push(cursor..old.len());
                }
                cursor = old.len();
                break;
            }
        }
    }
    if cursor < old.len() && &old[cursor..] != token {
        spans.push(cursor..old.len());
    }
    spans
}

fn replaced_by_stars(old: &str, new: &str, span: &std::ops::Range<usize>) -> bool {
    let token = borril_kernel::MASK;
    let line_start = old[..span.start].rfind('\n').map_or(0, |i| i + 1);
    let line_end = old[span.end..]
        .find('\n')
        .map_or(old.len(), |i| span.end + i);
    let replaced = format!(
        "{}{token}{}",
        &old[line_start..span.start],
        &old[span.end..line_end]
    );
    let trimmed = replaced.trim();
    !trimmed.is_empty() && trimmed != token && new.contains(trimmed)
}

fn credential_placeholder_line(line: &str) -> bool {
    let token = borril_kernel::MASK;
    let Some(at) = line.find(token) else {
        return false;
    };
    let before = &line[..at];
    let Some(sep) = before.rfind(['=', ':']) else {
        return false;
    };
    let key = before[..sep]
        .trim()
        .trim_start_matches("export ")
        .trim()
        .trim_matches(['"', '\'', '-', ' ']);
    !key.is_empty() && !key.contains(char::is_whitespace) && borril_kernel::secret_name(key)
}

fn placeholder_lines(text: &str) -> usize {
    let token = borril_kernel::MASK;
    text.lines()
        .filter(|line| line.contains(token) && credential_placeholder_line(line))
        .count()
}

fn check_masked_write(
    shown: &str,
    old: &str,
    new: &str,
    mask: fn(&str) -> String,
    known: &[String],
) -> Result<(), ToolError> {
    let token = borril_kernel::MASK;
    let masked_old = masked(mask, known, old);
    let spans = hidden_spans(old, &masked_old);
    if spans.is_empty() {
        return Ok(());
    }
    let lost: Vec<_> = spans
        .into_iter()
        .filter(|span| {
            let secret = &old[span.clone()];
            new.matches(secret).count() < old.matches(secret).count()
        })
        .collect();
    let replaced = lost.iter().any(|span| replaced_by_stars(old, new, span));
    let added_placeholders = new.matches(token).count() > old.matches(token).count()
        && placeholder_lines(new) > placeholder_lines(old);
    if replaced || added_placeholders {
        return Err(ToolError::model(format!(
            "Not written to {shown}: {MASKED_WRITE}"
        )));
    }
    Ok(())
}

pub(crate) fn read(
    project: &Project,
    raw: &str,
    offset: Option<usize>,
    limit: Option<usize>,
    secret: SecretCheck<'_>,
    known: &[String],
) -> Result<ToolOutput, ToolError> {
    let resolved = project.resolve(raw)?;
    let path = &resolved.real;
    let mut masking = LineMasking::new(path, secret(path), known);
    let meta = std::fs::metadata(path).map_err(|e| io_error(project, path, e))?;
    if meta.is_dir() {
        return Err(ToolError::model(format!(
            "{} is a directory; use list to see what it holds",
            project.show(path)
        )));
    }
    if !meta.is_file() {
        return Err(ToolError::model(format!(
            "{} is not a regular file",
            project.show(path)
        )));
    }
    let mut file = std::fs::File::open(path).map_err(|e| io_error(project, path, e))?;
    let mut head = vec![0u8; SNIFF_BYTES];
    let mut filled = 0;
    while filled < head.len() {
        match file.read(&mut head[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) => return Err(io_error(project, path, e)),
        }
    }
    head.truncate(filled);
    if looks_binary(&head) {
        return Err(ToolError::model(format!(
            "{} is a binary file of {} bytes, so it isn't shown",
            project.show(path),
            meta.len()
        )));
    }
    let start = offset.unwrap_or(1).max(1);
    let limit = limit.unwrap_or(DEFAULT_READ_LINES).max(1);
    let end = start.saturating_add(limit);
    let mut reader = BufReader::new(HashingReader::new(
        &project.rev_key,
        std::io::Cursor::new(head).chain(file),
    ));
    let mut content = String::new();
    let mut total = 0usize;
    let mut last = start.saturating_sub(1);
    let mut cut_short = false;
    let mut used = 0usize;
    let mut raw_line = Vec::new();
    loop {
        raw_line.clear();
        let n = reader
            .read_until(b'\n', &mut raw_line)
            .map_err(|e| io_error(project, path, e))?;
        if n == 0 {
            break;
        }
        if raw_line.last() == Some(&b'\n') {
            raw_line.pop();
        }
        total += 1;
        let text = String::from_utf8_lossy(&raw_line);
        let text = text.strip_suffix('\r').unwrap_or(&text);
        let masked = if total < start || (total < end && !cut_short) || !masking.hidden {
            masking.line(text)
        } else {
            String::new()
        };
        if total < start || total >= end || cut_short {
            continue;
        }
        let shown: String = if masked.chars().count() > MAX_LINE_CHARS {
            let kept: String = masked.chars().take(MAX_LINE_CHARS).collect();
            format!("{kept}… [line cut at {MAX_LINE_CHARS} characters]")
        } else {
            masked
        };
        let numbered = format!("{total:>6}\t{shown}\n");
        let cost = serde_json::to_string(&numbered).map_or(numbered.len(), |j| j.len());
        if !content.is_empty() && used + cost > MAX_READ_BYTES {
            cut_short = true;
            continue;
        }
        content.push_str(&numbered);
        used += cost;
        last = total;
    }
    let rev = reader.into_inner().hasher.finish(masking.hidden);
    if total > 0 && start > total {
        return Err(ToolError::model(format!(
            "offset {start} is past the end of {}, which has {total} lines",
            project.show(path)
        )));
    }
    let mut result = json!({
        "path": project.show(path),
        "rev": rev,
        "content": content,
        "first_line": start,
        "last_line": last,
        "total_lines": total,
    });
    if last < total {
        result["next_offset"] = json!(last + 1);
    }
    let detail = ToolDetail::File {
        path: project.show(path),
        start_line: (last >= start).then_some(start as u64),
        end_line: (last >= start).then_some(last as u64),
    };
    Ok(ToolOutput::json(result).with_detail(detail))
}

fn encode_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

struct SniffedImage {
    media_type: &'static str,
    dims: Option<(u32, u32)>,
}

fn sniff_image(bytes: &[u8]) -> Result<SniffedImage, &'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        let dims = (bytes.len() >= 24 && &bytes[12..16] == b"IHDR").then(|| {
            let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
            let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
            (w, h)
        });
        return Ok(SniffedImage {
            media_type: "image/png",
            dims,
        });
    }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return Ok(SniffedImage {
            media_type: "image/jpeg",
            dims: None,
        });
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        let dims = (bytes.len() >= 10).then(|| {
            let w = u16::from_le_bytes([bytes[6], bytes[7]]) as u32;
            let h = u16::from_le_bytes([bytes[8], bytes[9]]) as u32;
            (w, h)
        });
        return Ok(SniffedImage {
            media_type: "image/gif",
            dims,
        });
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Ok(SniffedImage {
            media_type: "image/webp",
            dims: None,
        });
    }
    let head_text = std::str::from_utf8(&bytes[..bytes.len().min(512)])
        .unwrap_or("")
        .trim_start();
    if head_text.starts_with("<svg")
        || (head_text.starts_with("<?xml") && head_text.contains("<svg"))
    {
        return Err("SVG is XML text; use read to inspect it");
    }
    Err("unsupported image format (expected PNG, JPEG, GIF, or WebP)")
}

pub(crate) fn view_image(
    project: &Project,
    raw: &str,
    secret: SecretCheck<'_>,
) -> Result<ToolOutput, ToolError> {
    let resolved = project.resolve(raw)?;
    let path = &resolved.real;
    let shown = project.show(path);
    if secret(path) {
        return Err(ToolError::model(format!(
            "Refused to view {shown}: file matches secret rules"
        )));
    }
    let meta = std::fs::metadata(path).map_err(|e| io_error(project, path, e))?;
    if meta.is_dir() {
        return Err(ToolError::model(format!(
            "{shown} is a directory; use list to see what it holds"
        )));
    }
    if !meta.is_file() {
        return Err(ToolError::model(format!("{shown} is not a regular file")));
    }
    if meta.len() == 0 {
        return Err(ToolError::model(format!("{shown} is empty")));
    }
    if meta.len() > MAX_VIEW_IMAGE_BYTES {
        return Err(ToolError::model(format!(
            "{shown} is {} bytes, larger than the {} MiB view_image limit; resize or crop it first",
            meta.len(),
            MAX_VIEW_IMAGE_BYTES >> 20
        )));
    }
    let bytes = std::fs::read(path).map_err(|e| io_error(project, path, e))?;
    let sniffed =
        sniff_image(&bytes).map_err(|reason| ToolError::model(format!("{shown}: {reason}")))?;
    let mut result = json!({
        "path": shown,
        "media_type": sniffed.media_type,
        "bytes": bytes.len(),
    });
    if let Some((width, height)) = sniffed.dims {
        result["width"] = json!(width);
        result["height"] = json!(height);
    }
    let detail = ToolDetail::File {
        path: shown,
        start_line: None,
        end_line: None,
    };
    Ok(ToolOutput::json(result)
        .with_image(sniffed.media_type, encode_base64(&bytes))
        .with_detail(detail))
}

fn read_text(project: &Project, path: &Path) -> Result<String, ToolError> {
    let meta = std::fs::metadata(path).map_err(|e| io_error(project, path, e))?;
    let too_large = |shown: &str| {
        format!(
            "{shown} is larger than {} MiB; change it with bash instead",
            MAX_EDIT_BYTES >> 20
        )
    };
    let binary = |shown: &str| format!("{shown} is a binary file; it can't be edited as text");
    filetools::read_text_with(
        path,
        meta.is_file(),
        meta.len(),
        |path| project.show(path),
        || std::fs::read(path).map_err(|e| io_error(project, path, e)),
        TextReadOptions {
            max_bytes: MAX_EDIT_BYTES,
            too_large: &too_large,
            binary: Some(&binary),
        },
    )
}

fn write_atomically(project: &Project, path: &Path, content: &str) -> Result<bool, ToolError> {
    let existed = path.exists();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| io_error(project, parent, e))?;
    }
    crate::fsutil::write_atomic(
        path,
        content.as_bytes(),
        crate::fsutil::AtomicPermissions::Preserve,
    )
    .map_err(|e| io_error(project, path, e))?;
    Ok(!existed)
}

pub(crate) fn write(
    project: &Project,
    raw: &str,
    content: &str,
    secret: SecretCheck<'_>,
    known: &[String],
) -> Result<ToolOutput, ToolError> {
    let resolved = project.resolve_for_write(raw)?;
    if resolved.real.is_dir() {
        return Err(ToolError::model(format!(
            "{} is a directory",
            project.show(&resolved.real)
        )));
    }
    let shown = project.show(&resolved.real);
    let is_secret = secret(&resolved.real);
    let mask = masker(&resolved.real, is_secret);
    let before = match std::fs::metadata(&resolved.real) {
        Ok(meta) if !meta.is_file() => {
            return Err(ToolError::model(format!("{shown} is not a regular file")));
        }
        Ok(meta) if meta.len() > MAX_EDIT_BYTES => None,
        Ok(_) => {
            let bytes =
                std::fs::read(&resolved.real).map_err(|e| io_error(project, &resolved.real, e))?;
            (!looks_binary(&bytes)).then(|| String::from_utf8_lossy(&bytes).into_owned())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(String::new()),
        Err(e) => return Err(io_error(project, &resolved.real, e)),
    };
    match before.as_deref() {
        Some(old) => check_masked_write(&shown, old, content, mask, known)?,
        None if (is_secret || !known.is_empty()) && content.contains(borril_kernel::MASK) => {
            return Err(ToolError::model(format!(
                "Not written to {shown}: {MASKED_WRITE}"
            )));
        }
        None => {}
    }
    let created = write_atomically(project, &resolved.real, content)?;
    let rev = file_rev(project, &resolved.real, is_secret, known, content);
    let mut result = json!({
        "path": shown,
        "rev": rev,
        "bytes_written": content.len(),
        "created": created,
    });
    if before.is_none() {
        result["note"] = json!("The replaced content was binary or too large to show a diff.");
    }
    let old_masked = before
        .as_deref()
        .map_or_else(String::new, |old| masked(mask, known, old));
    Ok(with_diff(
        result,
        &shown,
        &old_masked,
        &masked(mask, known, content),
    ))
}

/// One exact-text replacement in a file.
#[derive(Clone, Debug, Deserialize, schemars::JsonSchema)]
pub(crate) struct Replacement {
    /// Exact verbatim text to replace.
    pub(crate) old_string: String,
    /// Replacement text (empty string deletes the matched text).
    pub(crate) new_string: String,
    /// Replace every occurrence of `old_string` (default false).
    #[serde(default)]
    pub(crate) replace_all: bool,
}

fn line_byte_spans(text: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut offset = 0usize;
    for chunk in text.split_inclusive('\n') {
        let end = offset + chunk.len();
        spans.push((offset, end));
        offset = end;
    }
    spans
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

fn check_secret_range(
    shown: &str,
    text: &str,
    span: std::ops::Range<usize>,
    mask: fn(&str) -> String,
    known: &[String],
) -> Result<(), ToolError> {
    let masked_text = masked(mask, known, text);
    let spans = hidden_spans(text, &masked_text);
    if spans
        .iter()
        .any(|s| s.start < span.end && span.start < s.end)
    {
        return Err(ToolError::model(format!(
            "cannot replace lines containing masked secrets in {shown}. {MASKED_WRITE}"
        )));
    }
    Ok(())
}

fn apply_line_range(
    text: &str,
    start_line: usize,
    end_line: usize,
    new_string: &str,
    shown: &str,
    label: &str,
) -> Result<(String, std::ops::Range<usize>), ToolError> {
    let spans = line_byte_spans(text);
    if spans.is_empty() {
        return Err(ToolError::model(format!(
            "{label}{shown} is empty; use write to add content"
        )));
    }
    if start_line == 0 || start_line > spans.len() {
        return Err(ToolError::model(format!(
            "{label}start_line {start_line} is out of bounds for {shown} ({} lines)",
            spans.len()
        )));
    }
    if end_line < start_line || end_line > spans.len() {
        return Err(ToolError::model(format!(
            "{label}end_line {end_line} is invalid for start_line {start_line} in {shown} ({} lines)",
            spans.len()
        )));
    }
    let byte_start = spans[start_line - 1].0;
    let byte_end = spans[end_line - 1].1;
    let replaced_slice = &text[byte_start..byte_end];
    let crlf = replaced_slice.ends_with("\r\n") && !new_string.contains('\r');
    let replacement = if new_string.is_empty() {
        String::new()
    } else if crlf {
        let converted = new_string.replace('\n', "\r\n");
        if converted.ends_with('\n') {
            converted
        } else {
            format!("{converted}\r\n")
        }
    } else if replaced_slice.ends_with('\n') && !new_string.ends_with('\n') {
        format!("{new_string}\n")
    } else {
        new_string.to_string()
    };
    if replacement == replaced_slice {
        return Err(ToolError::model(format!(
            "{label}replacement matches existing lines {start_line}-{end_line}, so nothing would change"
        )));
    }
    let mut out = String::with_capacity(text.len() - replaced_slice.len() + replacement.len());
    out.push_str(&text[..byte_start]);
    out.push_str(&replacement);
    out.push_str(&text[byte_end..]);
    Ok((out, byte_start..byte_end))
}

fn near_match_hint(text: &str, old_string: &str) -> String {
    let needle_lines: Vec<&str> = old_string.lines().map(str::trim).collect();
    if needle_lines.is_empty() {
        return String::new();
    }
    let file_lines: Vec<&str> = text.lines().collect();
    let trimmed_file: Vec<&str> = file_lines.iter().map(|l| l.trim()).collect();
    if needle_lines.len() <= trimmed_file.len() {
        for start in 0..=trimmed_file.len() - needle_lines.len() {
            if trimmed_file[start..start + needle_lines.len()] == needle_lines[..] {
                let first = start + 1;
                let last = start + needle_lines.len();
                return if first == last {
                    format!(" A line matching after trimming whitespace appears at line {first}.")
                } else {
                    format!(
                        " A block matching after trimming whitespace appears at lines {first}-{last}."
                    )
                };
            }
        }
    }
    if let Some(anchor) = needle_lines.iter().copied().find(|l| l.len() >= 6) {
        let hits: Vec<usize> = trimmed_file
            .iter()
            .enumerate()
            .filter(|(_, line)| line.contains(anchor))
            .map(|(i, _)| i + 1)
            .take(3)
            .collect();
        if !hits.is_empty() {
            let locs = hits
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            return format!(" Closest anchor line appears near line {locs}.");
        }
    }
    String::new()
}

fn apply(
    text: &str,
    edit: &Replacement,
    shown: &str,
    which: Option<usize>,
) -> Result<(String, usize), ToolError> {
    let label = which.map_or(String::new(), |i| format!("edit {}: ", i + 1));
    if edit.old_string.is_empty() {
        return Err(ToolError::model(format!(
            "{label}old_string is empty; use write to create or replace a whole file"
        )));
    }
    if edit.old_string == edit.new_string {
        return Err(ToolError::model(format!(
            "{label}old_string and new_string are the same, so nothing would change"
        )));
    }
    let mut found =
        filetools::replace_text(text, &edit.old_string, &edit.new_string, edit.replace_all);
    if matches!(found, Err(ReplaceError::NotFound))
        && text.contains("\r\n")
        && edit.old_string.contains('\n')
        && !edit.old_string.contains('\r')
    {
        let new_string = if edit.new_string.contains('\r') {
            edit.new_string.clone()
        } else {
            edit.new_string.replace('\n', "\r\n")
        };
        found = filetools::replace_text(
            text,
            &edit.old_string.replace('\n', "\r\n"),
            &new_string,
            edit.replace_all,
        );
    }
    match found {
        Ok(result) => Ok(result),
        Err(ReplaceError::NotFound) if edit.old_string.contains(borril_kernel::MASK) => {
            Err(ToolError::model(format!(
                "{label}old_string was not found in {shown}. {MASKED_WRITE}"
            )))
        }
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

pub(crate) fn edit(
    project: &Project,
    raw: &str,
    edit: &Replacement,
    secret: SecretCheck<'_>,
    known: &[String],
) -> Result<ToolOutput, ToolError> {
    let resolved = project.resolve_for_write(raw)?;
    let shown = project.show(&resolved.real);
    let text = read_text(project, &resolved.real)?;
    let is_secret = secret(&resolved.real);
    let mask = masker(&resolved.real, is_secret);
    let (updated, replaced) = apply(&text, edit, &shown, None)?;
    check_masked_write(&shown, &text, &updated, mask, known)?;
    write_atomically(project, &resolved.real, &updated)?;
    let rev = file_rev(project, &resolved.real, is_secret, known, &updated);
    let result = json!({ "path": shown, "rev": rev, "replacements": replaced });
    Ok(with_diff(
        result,
        &shown,
        &masked(mask, known, &text),
        &masked(mask, known, &updated),
    ))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn edit_lines(
    project: &Project,
    raw: &str,
    rev: &str,
    start_line: usize,
    end_line: Option<usize>,
    new_string: &str,
    secret: SecretCheck<'_>,
    known: &[String],
) -> Result<ToolOutput, ToolError> {
    let resolved = project.resolve_for_write(raw)?;
    let shown = project.show(&resolved.real);
    let text = read_text(project, &resolved.real)?;
    let is_secret = secret(&resolved.real);
    check_rev(
        &shown,
        &file_rev(project, &resolved.real, is_secret, known, &text),
        rev,
    )?;
    let end_line = end_line.unwrap_or(start_line);
    let mask = masker(&resolved.real, is_secret);
    let (updated, span) = apply_line_range(&text, start_line, end_line, new_string, &shown, "")?;
    check_secret_range(&shown, &text, span, mask, known)?;
    check_masked_write(&shown, &text, &updated, mask, known)?;
    write_atomically(project, &resolved.real, &updated)?;
    let next_rev = file_rev(project, &resolved.real, is_secret, known, &updated);
    let result = json!({
        "path": shown,
        "rev": next_rev,
        "start_line": start_line,
        "end_line": end_line,
    });
    Ok(with_diff(
        result,
        &shown,
        &masked(mask, known, &text),
        &masked(mask, known, &updated),
    ))
}

pub(crate) fn multi_edit(
    project: &Project,
    raw: &str,
    edits: &[Replacement],
    secret: SecretCheck<'_>,
    known: &[String],
) -> Result<ToolOutput, ToolError> {
    if edits.is_empty() {
        return Err(ToolError::model("edits is empty; give at least one edit"));
    }
    let resolved = project.resolve_for_write(raw)?;
    let shown = project.show(&resolved.real);
    let original = read_text(project, &resolved.real)?;
    let is_secret = secret(&resolved.real);
    let mask = masker(&resolved.real, is_secret);
    let mut text = original.clone();
    let mut replaced = 0;
    for (i, one) in edits.iter().enumerate() {
        let (updated, n) = apply(&text, one, &shown, Some(i)).map_err(|e| match e {
            ToolError::Model(msg) => {
                ToolError::model(format!("{msg} No edit was made: the file is unchanged."))
            }
            other => other,
        })?;
        text = updated;
        replaced += n;
    }
    check_masked_write(&shown, &original, &text, mask, known)
        .map_err(|e| ToolError::model(format!("{e} No edit was made: the file is unchanged.")))?;
    write_atomically(project, &resolved.real, &text)?;
    let rev = file_rev(project, &resolved.real, is_secret, known, &text);
    let result =
        json!({ "path": shown, "rev": rev, "edits": edits.len(), "replacements": replaced });
    Ok(with_diff(
        result,
        &shown,
        &masked(mask, known, &original),
        &masked(mask, known, &text),
    ))
}

pub(crate) fn list(
    project: &Project,
    raw: &str,
    depth: usize,
    include_ignored: bool,
    protected: &dyn Fn(&Path) -> bool,
) -> Result<Value, ToolError> {
    let resolved = project.resolve(raw)?;
    let base = &resolved.real;
    if !base.is_dir() {
        return Err(ToolError::model(format!(
            "{} is not a directory",
            project.show(base)
        )));
    }
    let mut collector = ListCollector::new(MAX_ENTRIES);
    let mut marked = Vec::new();
    let walker = super::search::walker(base, include_ignored)
        .max_depth(Some(depth.max(1)))
        .sort_by_file_path(|a, b| a.cmp(b))
        .build();
    for entry in walker {
        let Ok(entry) = entry else { continue };
        if entry.depth() == 0 {
            continue;
        }
        if collector.is_full() {
            collector.mark_truncated();
            break;
        }
        let rel = entry
            .path()
            .strip_prefix(base)
            .unwrap_or(entry.path())
            .display()
            .to_string();
        let kind = entry.file_type();
        if kind.is_some_and(|k| k.is_file()) && protected(entry.path()) {
            marked.push(rel.clone());
        }
        collector.push(
            &rel,
            kind.is_some_and(|k| k.is_dir()),
            kind.is_some_and(|k| k.is_symlink()),
        );
    }
    let (entries, truncated) = collector.finish();
    let mut result =
        json!({ "path": project.show(base), "entries": entries, "truncated": truncated });
    if result["entries"].as_array().is_some_and(Vec::is_empty) && !include_ignored && raw != "." {
        let has_ignored = super::search::walker(base, true)
            .max_depth(Some(1))
            .build()
            .filter_map(Result::ok)
            .any(|e| e.depth() > 0);
        if has_ignored {
            result["ignored_hint"] = json!(
                "Entries in this directory are excluded by .gitignore/.ignore; pass include_ignored: true to list them."
            );
        }
    }
    if !marked.is_empty() {
        result["protected"] = json!(marked);
        result["protected_note"] = json!(super::search::PROTECTED_NOTE);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rep(old: &str, new: &str, all: bool) -> Replacement {
        Replacement {
            old_string: old.into(),
            new_string: new.into(),
            replace_all: all,
        }
    }

    fn apply_plain(
        text: &str,
        edit: &Replacement,
        shown: &str,
    ) -> Result<(String, usize), ToolError> {
        apply(text, edit, shown, None)
    }

    #[test]
    fn an_edit_needs_a_unique_match_unless_it_replaces_all() {
        let text = "a b a";
        assert!(apply_plain(text, &rep("a", "x", false), "f").is_err());
        assert_eq!(
            apply_plain(text, &rep("a", "x", true), "f").unwrap(),
            ("x b x".to_string(), 2)
        );
        assert_eq!(
            apply_plain(text, &rep("b", "y", false), "f").unwrap(),
            ("a y a".to_string(), 1)
        );
        assert!(apply_plain(text, &rep("z", "y", false), "f").is_err());
        assert!(apply_plain(text, &rep("", "y", false), "f").is_err());
        assert!(apply_plain(text, &rep("b", "b", false), "f").is_err());
    }

    #[test]
    fn a_diff_names_the_path_and_shows_the_changed_lines() {
        let diff = unified_diff("src/a.rs", "one\ntwo\nthree\n", "one\n2\nthree\n");
        assert!(
            diff.starts_with("--- a/src/a.rs\n+++ b/src/a.rs\n"),
            "{diff}"
        );
        assert!(diff.contains("-two\n+2\n"), "{diff}");
    }

    #[test]
    fn a_large_diff_is_cut_at_a_line_and_says_so() {
        let old: String = (0..20_000).map(|i| format!("line {i}\n")).collect();
        let new: String = (0..20_000).map(|i| format!("row {i}\n")).collect();
        let out = with_diff(json!({}), "big.txt", &old, &new);
        let details = out.details.as_array().expect("two details");
        let diff = details[0]["diff"].as_str().unwrap();
        assert!(diff.len() <= MAX_DIFF_BYTES && !diff.is_empty() && diff.ends_with('\n'));
        assert_eq!(details[1]["type"], "truncated");
        assert!(details[1]["original_bytes"].as_u64().unwrap() > MAX_DIFF_BYTES as u64);
        assert!(
            serde_json::to_string(&out.details).unwrap().len()
                <= borril_runtime::MAX_TOOL_DETAILS_BYTES
        );
    }

    #[test]
    fn binary_files_are_recognised_by_a_nul_byte() {
        assert!(looks_binary(b"\x7fELF\0\0"));
        assert!(!looks_binary("plain text é".as_bytes()));
    }

    fn temp_project(name: &str) -> (std::path::PathBuf, Project) {
        let root = std::env::temp_dir().join(format!("borril-files-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let canonical = std::fs::canonicalize(&root).unwrap();
        let project = Project {
            root: canonical,
            protected: Vec::new(),
            guarded: Vec::new(),
            sealed: std::sync::Arc::default(),
            guard: None,
            rev_key: new_rev_key(),
        };
        (root, project)
    }

    #[test]
    fn a_masked_write_cannot_replace_a_known_secret_with_stars() {
        let known = vec!["supersecret123".to_string()];
        let old = "value = \"supersecret123\"\n";
        assert!(
            check_masked_write(
                "src/client.py",
                old,
                "value = \"***\"\n",
                borril_kernel::mask_text,
                &known,
            )
            .is_err()
        );
        assert!(
            check_masked_write(
                "src/client.py",
                old,
                "value = \"supersecret123\"\n# edited\n",
                borril_kernel::mask_text,
                &known,
            )
            .is_ok()
        );
        assert!(
            check_masked_write(
                "src/client.py",
                old,
                "value = \"supersecret123\"\n\n***\n",
                borril_kernel::mask_text,
                &known,
            )
            .is_ok()
        );
        let with_rule = "***\nvalue = \"supersecret123\"\n";
        assert!(
            check_masked_write(
                "src/client.py",
                with_rule,
                "value = \"***\"\n",
                borril_kernel::mask_text,
                &known,
            )
            .is_err()
        );
    }

    #[test]
    fn a_masked_write_may_add_a_markdown_rule_beside_a_secret() {
        let old = "# Example\n\npostgres://app:s3cretpw@db.internal/app\n";
        let kept = "# Example\n\npostgres://app:s3cretpw@db.internal/app\n\n***\n";
        assert!(check_masked_write("README.md", old, kept, borril_kernel::mask_text, &[]).is_ok());
        let written_back = "# Example\n\npostgres://app:***@db.internal/app\n\n***\n";
        assert!(
            check_masked_write(
                "README.md",
                old,
                written_back,
                borril_kernel::mask_text,
                &[],
            )
            .is_err()
        );
        let old_rule = "***\n\npostgres://app:s3cretpw@db.internal/app\n";
        let more_rules = "***\n\n***\n\npostgres://app:s3cretpw@db.internal/app\n";
        assert!(
            check_masked_write(
                "README.md",
                old_rule,
                more_rules,
                borril_kernel::mask_text,
                &[]
            )
            .is_ok()
        );
        let literal_only = "alpha\n***\n";
        assert!(
            check_masked_write(
                "README.md",
                literal_only,
                "alpha\n***\n***\n",
                borril_kernel::mask_text,
                &[],
            )
            .is_ok()
        );
    }

    #[test]
    fn a_write_cannot_replace_a_learned_secret_with_stars() {
        let (root, project) = temp_project("learned-secret");
        let path = root.join("src/client.py");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = "value = \"supersecret123\"\n";
        std::fs::write(&path, original).unwrap();
        let known = vec!["supersecret123".to_string()];
        let secret = |_: &Path| false;
        let err = write(
            &project,
            "src/client.py",
            "value = \"***\"\n",
            &secret,
            &known,
        )
        .unwrap_err();
        assert!(
            matches!(err, ToolError::Model(ref msg) if msg.contains(MASKED_WRITE)),
            "{err:?}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        let updated = "value = \"supersecret123\"\n# edited\n";
        write(&project, "src/client.py", updated, &secret, &known).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), updated);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn writing_replaces_files_that_are_not_utf8_binary_or_oversized() {
        let (root, project) = temp_project("unreadable");
        let secret = |_: &Path| false;
        std::fs::write(root.join("latin1.txt"), b"caf\xe9\n").unwrap();
        std::fs::write(root.join("binary.dat"), b"header\0payload").unwrap();
        let file = std::fs::File::create(root.join("big.txt")).unwrap();
        file.set_len(MAX_EDIT_BYTES + 1).unwrap();
        for name in ["latin1.txt", "binary.dat", "big.txt"] {
            write(&project, name, "café\n", &secret, &[]).unwrap();
            assert_eq!(
                std::fs::read_to_string(root.join(name)).unwrap(),
                "café\n",
                "{name}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn writing_stars_over_an_unreadable_secret_file_is_refused() {
        let (root, project) = temp_project("opaque-secret");
        let secret = |_: &Path| true;
        let path = root.join("key.bin");
        let bytes = b"KEY=\0abc";
        std::fs::write(&path, bytes).unwrap();
        let err = write(&project, "key.bin", "KEY=***\n", &secret, &[]).unwrap_err();
        assert!(
            matches!(err, ToolError::Model(ref msg) if msg.contains("Not written")),
            "{err:?}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn writing_a_new_file_needs_no_existing_content() {
        let (root, project) = temp_project("new-file");
        let secret = |_: &Path| false;
        let out = write(&project, "nested/new.txt", "fresh\n", &secret, &[]).unwrap();
        assert_eq!(out.content["created"], true);
        assert_eq!(
            std::fs::read_to_string(root.join("nested/new.txt")).unwrap(),
            "fresh\n"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn reading_a_quoted_env_key_masks_body_lines_and_preserves_lines() {
        let (root, project) = temp_project("multiline-key");
        let env = "OTHER=1\nPRIVATE_KEY=\"-----BEGIN RSA PRIVATE KEY-----\n\
                   MIIEowIBAAKCAQEA1234\nAAAA5678BBBB\n-----END RSA PRIVATE KEY-----\"\n\
                   API_KEY=abc12345\n";
        std::fs::write(root.join(".env"), env).unwrap();
        let secret = |_: &Path| false;
        let out = read(&project, ".env", None, None, &secret, &[]).unwrap();
        let content = out.content["content"].as_str().unwrap();
        assert_eq!(
            content,
            "     1\tOTHER=1\n\
             \x20    2\tPRIVATE_KEY=\"-----BEGIN RSA PRIVATE KEY-----\n\
             \x20    3\t***\n\
             \x20    4\t***\n\
             \x20    5\t-----END RSA PRIVATE KEY-----\"\n\
             \x20    6\tAPI_KEY=***\n"
        );
        assert_eq!(out.content["total_lines"], 6);
        assert_eq!(out.content["first_line"], 1);
        assert_eq!(out.content["last_line"], 6);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn reading_from_an_offset_inside_a_private_key_keeps_masking_state() {
        let (root, project) = temp_project("offset-in-key");
        let env = "OTHER=1\nPRIVATE_KEY=\"-----BEGIN RSA PRIVATE KEY-----\n\
                   MIIEowIBAAKCAQEA1234\nAAAA5678BBBB\n-----END RSA PRIVATE KEY-----\"\n\
                   API_KEY=abc12345\n";
        std::fs::write(root.join(".env"), env).unwrap();
        let secret = |_: &Path| false;
        let out = read(&project, ".env", Some(4), Some(2), &secret, &[]).unwrap();
        assert_eq!(
            out.content["content"],
            "     4\t***\n     5\t-----END RSA PRIVATE KEY-----\"\n"
        );
        assert_eq!(out.content["first_line"], 4);
        assert_eq!(out.content["last_line"], 5);
        assert_eq!(out.content["total_lines"], 6);
        let out = read(&project, ".env", Some(3), Some(1), &secret, &[]).unwrap();
        assert_eq!(out.content["content"], "     3\t***\n");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn reading_a_source_file_masks_secrets_and_known_values() {
        let (root, project) = temp_project("source-masking");
        let known = vec!["knownsecretvalue".to_string()];
        let source = "API_KEY = \"sk-test/0123456789+abcdef\"\n\
                      value = \"knownsecretvalue\"\n\
                      -----BEGIN RSA PRIVATE KEY-----\n\
                      MIIEbodyline1234\n\
                      -----END RSA PRIVATE KEY-----\n";
        std::fs::write(root.join("app.py"), source).unwrap();
        let secret = |_: &Path| false;
        let out = read(&project, "app.py", None, None, &secret, &known).unwrap();
        let content = out.content["content"].as_str().unwrap();
        assert!(!content.contains("knownsecretvalue"), "{content}");
        assert!(!content.contains("sk-test/0123456789+abcdef"), "{content}");
        assert!(!content.contains("MIIEbodyline1234"), "{content}");
        assert!(content.contains("     2\tvalue = \"***\"\n"), "{content}");
        assert!(
            content.contains(
                "     3\t-----BEGIN RSA PRIVATE KEY-----\n\
                 \x20    4\t***\n\
                 \x20    5\t-----END RSA PRIVATE KEY-----\n"
            ),
            "{content}"
        );
        assert_eq!(out.content["total_lines"], 5);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn not_found_edit_reports_whitespace_range_and_anchor_line_hints() {
        let text = "fn main() {\n    let alpha = 1;\n    let beta = 2;\n    println!(\"{alpha} {beta}\");\n}\n";
        let err = apply_plain(
            text,
            &rep("  let alpha = 1;\n  let beta = 2;", "let gamma = 3;", false),
            "src/main.rs",
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("lines 2-3"), "{msg}");
        assert!(msg.contains("trimming whitespace"), "{msg}");

        let anchor_err = apply_plain(
            text,
            &rep("let beta = 2;\nlet missing_line = 99;", "let x = 0;", false),
            "src/main.rs",
        )
        .unwrap_err();
        let anchor_msg = anchor_err.to_string();
        assert!(anchor_msg.contains("line 3"), "{anchor_msg}");
    }

    #[test]
    fn rev_of_masked_file_is_keyed_and_still_detects_secret_changes() {
        let (root, project) = temp_project("rev-keyed");
        let raw = "DB_PASSWORD=summer2024\nPORT=3000\n";
        std::fs::write(root.join(".env"), raw).unwrap();
        let is_env = |p: &Path| p.file_name().is_some_and(|n| n == ".env");

        let out = read(&project, ".env", None, None, &is_env, &[]).unwrap();
        let rev = out.content["rev"].as_str().unwrap().to_string();
        assert!(!out.content.to_string().contains("summer2024"));
        let digest = Sha256::digest(raw.as_bytes());
        let unkeyed = format!(
            "{:02x}{:02x}{:02x}{:02x}",
            digest[0], digest[1], digest[2], digest[3]
        );
        assert_ne!(rev, unkeyed);

        let other = Project {
            rev_key: new_rev_key(),
            ..project.clone()
        };
        let other_rev = read(&other, ".env", None, None, &is_env, &[]).unwrap();
        assert_ne!(other_rev.content["rev"].as_str().unwrap(), rev);

        let again = read(&project, ".env", None, None, &is_env, &[]).unwrap();
        assert_eq!(again.content["rev"].as_str().unwrap(), rev);

        std::fs::write(root.join(".env"), "DB_PASSWORD=winter2025\nPORT=3000\n").unwrap();
        let stale =
            edit_lines(&project, ".env", &rev, 2, None, "PORT=8080", &is_env, &[]).unwrap_err();
        assert!(stale.to_string().contains("revision mismatch"), "{stale}");
    }

    #[test]
    fn rev_of_a_file_with_nothing_masked_is_the_same_after_a_restart() {
        let (root, project) = temp_project("rev-plain");
        let raw = "fn one() {}\nfn two() {}\n";
        std::fs::write(root.join("lib.rs"), raw).unwrap();
        let no_secret = |_: &Path| false;
        let restarted = Project {
            rev_key: new_rev_key(),
            ..project.clone()
        };

        let rev = read(&project, "lib.rs", None, None, &no_secret, &[])
            .unwrap()
            .content["rev"]
            .as_str()
            .unwrap()
            .to_string();
        let digest = Sha256::digest(raw.as_bytes());
        let plain = format!(
            "{:02x}{:02x}{:02x}{:02x}",
            digest[0], digest[1], digest[2], digest[3]
        );
        assert_eq!(rev, plain);

        let edited = edit_lines(
            &restarted,
            "lib.rs",
            &rev,
            2,
            None,
            "fn deux() {}",
            &no_secret,
            &[],
        )
        .unwrap();
        let after = read(&project, "lib.rs", None, None, &no_secret, &[]).unwrap();
        assert_eq!(edited.content["rev"], after.content["rev"]);
    }

    #[test]
    fn rev_is_keyed_when_a_known_secret_is_past_the_lines_read() {
        let (root, project) = temp_project("rev-known");
        std::fs::write(
            root.join("app.py"),
            "a = 1\nb = 2\ntoken = 'hunter2hunter2'\n",
        )
        .unwrap();
        let no_secret = |_: &Path| false;
        let known = vec!["hunter2hunter2".to_string()];
        let restarted = Project {
            rev_key: new_rev_key(),
            ..project.clone()
        };

        let first = read(&project, "app.py", None, Some(1), &no_secret, &known).unwrap();
        let rev = first.content["rev"].as_str().unwrap();
        let other = read(&restarted, "app.py", None, Some(1), &no_secret, &known).unwrap();
        assert_ne!(other.content["rev"].as_str().unwrap(), rev);

        let edited = edit_lines(
            &project, "app.py", rev, 1, None, "a = 3", &no_secret, &known,
        )
        .unwrap();
        let after = read(&project, "app.py", None, Some(1), &no_secret, &known).unwrap();
        assert_eq!(edited.content["rev"], after.content["rev"]);
    }

    #[test]
    fn edit_lines_requires_matching_rev_and_protects_secrets() {
        let (root, project) = temp_project("line-range-edit");
        let file_path = root.join("src.rs");
        std::fs::write(
            &file_path,
            "fn one() {}\nfn two() {}\nfn three() {}\nfn four() {}\n",
        )
        .unwrap();
        let no_secret = |_: &Path| false;

        let read_out = read(&project, "src.rs", None, None, &no_secret, &[]).unwrap();
        let rev = read_out.content["rev"].as_str().unwrap().to_string();
        assert_eq!(rev.len(), 8);

        let stale = edit_lines(
            &project,
            "src.rs",
            "deadbeef",
            2,
            Some(3),
            "fn updated() {}",
            &no_secret,
            &[],
        )
        .unwrap_err();
        assert!(stale.to_string().contains("revision mismatch"), "{stale}");

        let edited = edit_lines(
            &project,
            "src.rs",
            &rev,
            2,
            Some(3),
            "fn two_three() {}",
            &no_secret,
            &[],
        )
        .unwrap();
        let rev2 = edited.content["rev"].as_str().unwrap().to_string();
        assert_eq!(
            std::fs::read_to_string(&file_path).unwrap(),
            "fn one() {}\nfn two_three() {}\nfn four() {}\n"
        );

        let deleted = edit_lines(&project, "src.rs", &rev2, 3, None, "", &no_secret, &[]).unwrap();
        assert_ne!(deleted.content["rev"].as_str().unwrap(), rev2);
        assert_eq!(
            std::fs::read_to_string(&file_path).unwrap(),
            "fn one() {}\nfn two_three() {}\n"
        );

        let env_path = root.join(".env");
        std::fs::write(
            &env_path,
            "API_KEY=sk_live_secret_value_123456\nPORT=3000\n",
        )
        .unwrap();
        let is_env = |p: &Path| p.file_name().is_some_and(|n| n == ".env");
        let env_read = read(&project, ".env", None, None, &is_env, &[]).unwrap();
        let env_rev = env_read.content["rev"].as_str().unwrap().to_string();

        let blocked = edit_lines(
            &project,
            ".env",
            &env_rev,
            1,
            Some(1),
            "API_KEY=changed",
            &is_env,
            &[],
        )
        .unwrap_err();
        assert!(blocked.to_string().contains("masked secrets"), "{blocked}");

        edit_lines(
            &project,
            ".env",
            &env_rev,
            2,
            Some(2),
            "PORT=8080",
            &is_env,
            &[],
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&env_path).unwrap(),
            "API_KEY=sk_live_secret_value_123456\nPORT=8080\n"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
