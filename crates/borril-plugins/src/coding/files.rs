use super::paths::Project;
use crate::filetools::{
    self, ListCollector, MAX_LIST_ENTRIES, ReplaceError, SNIFF_BYTES, TextReadOptions, format_rev,
    with_diff,
};
pub(crate) use crate::filetools::{LineReplacement, looks_binary};
#[cfg(test)]
use crate::filetools::{MAX_DIFF_BYTES, unified_diff};
use borril_runtime::text_edit::match_line_endings;
use borril_runtime::{ToolDetail, ToolError, ToolOutput};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::io::{BufRead, BufReader, Read};
use std::ops::Range;
use std::path::Path;

pub(crate) type RevKey = [u8; 32];

pub(crate) fn new_rev_key() -> RevKey {
    let mut key = [0u8; 32];
    key[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    key[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    key
}

fn sorted_known(known: &[String]) -> Vec<&str> {
    let mut values: Vec<&str> = known
        .iter()
        .map(String::as_str)
        .filter(|value| !value.is_empty())
        .collect();
    values.sort_by_key(|value| std::cmp::Reverse(value.len()));
    values
}

fn replace_known_sorted<'a>(input: &'a str, sorted: &[&str]) -> Cow<'a, str> {
    if sorted.is_empty() {
        return Cow::Borrowed(input);
    }
    let mut out: Option<String> = None;
    for &secret in sorted {
        let current = out.as_deref().unwrap_or(input);
        if current.contains(secret) {
            out = Some(current.replace(secret, borril_kernel::MASK));
        }
    }
    match out {
        Some(replaced) => Cow::Owned(replaced),
        None => Cow::Borrowed(input),
    }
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
        format_rev(&digest)
    }
}

struct LineMasking<'a> {
    lines: borril_kernel::LineMasker,
    known: Vec<&'a str>,
    hidden: bool,
}

impl<'a> LineMasking<'a> {
    fn new(path: &Path, secret: bool, known: &'a [String]) -> Self {
        let sorted = sorted_known(known);
        let hidden = secret || sorted.iter().any(|value| value.contains('\n'));
        Self {
            lines: borril_kernel::LineMasker::for_file(&path.to_string_lossy(), secret),
            known: sorted,
            hidden,
        }
    }

    fn line(&mut self, text: &str) -> String {
        let replaced = replace_known_sorted(text, &self.known);
        let masked = self.lines.mask_line(&replaced);
        self.hidden |= masked != text;
        masked
    }
}

pub(crate) fn masked_lines(path: &Path, secret: bool, known: &[String], text: &str) -> Vec<String> {
    let mut masking = LineMasking::new(path, secret, known);
    text.lines().map(|line| masking.line(line)).collect()
}

fn masked_text(path: &Path, secret: bool, sorted: &[&str], text: &str) -> String {
    let replaced = replace_known_sorted(text, sorted);
    borril_kernel::LineMasker::for_file(&path.to_string_lossy(), secret).mask_str(&replaced)
}

fn has_hidden_line(path: &Path, secret: bool, sorted: &[&str], text: &str) -> bool {
    if secret || sorted.iter().any(|value| value.contains('\n')) {
        return true;
    }
    let mut lines = borril_kernel::LineMasker::for_file(&path.to_string_lossy(), secret);
    for line in text.split_inclusive('\n') {
        let line = line.strip_suffix('\n').unwrap_or(line);
        let line = line.strip_suffix('\r').unwrap_or(line);
        let replaced = replace_known_sorted(line, sorted);
        if lines.mask_line(&replaced) != line {
            return true;
        }
    }
    false
}

fn rev_from_masked(
    project: &Project,
    path: &Path,
    secret: bool,
    sorted: &[&str],
    text: &str,
    masked: &str,
) -> String {
    let hidden = if secret || sorted.iter().any(|value| value.contains('\n')) {
        true
    } else if masked == text && !text.contains('\r') {
        false
    } else {
        has_hidden_line(path, secret, sorted, text)
    };
    let mut hasher = Sha256::new();
    if hidden {
        hasher.update(project.rev_key);
    }
    hasher.update(text.as_bytes());
    let digest = hasher.finalize();
    format_rev(&digest)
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

fn io_error(project: &Project, path: &Path, err: std::io::Error) -> ToolError {
    ToolError::model(format!("{}: {err}", project.show(path)))
}

pub(crate) type SecretCheck<'a> = &'a dyn Fn(&Path) -> bool;

pub(crate) const MASKED_WRITE: &str = "*** in this file's content as you read it stands for a \
     secret value that is masked from you, and writing *** would destroy the value. Leave the \
     lines that show *** unchanged, edit only the other lines, and ask the person to change a \
     secret value themselves.";

#[cfg(test)]
fn masked(mask: fn(&str) -> String, known: &[String], text: &str) -> String {
    let sorted = sorted_known(known);
    mask(&replace_known_sorted(text, &sorted))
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

fn check_masked_write_with(
    shown: &str,
    old: &str,
    masked_old: &str,
    new: &str,
) -> Result<(), ToolError> {
    let token = borril_kernel::MASK;
    let spans = hidden_spans(old, masked_old);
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

#[cfg(test)]
fn check_masked_write(
    shown: &str,
    old: &str,
    new: &str,
    mask: fn(&str) -> String,
    known: &[String],
) -> Result<(), ToolError> {
    let masked_old = masked(mask, known, old);
    check_masked_write_with(shown, old, &masked_old, new)
}

#[cfg(test)]
pub(crate) fn read(
    project: &Project,
    raw: &str,
    offset: Option<usize>,
    limit: Option<usize>,
    secret: SecretCheck<'_>,
    known: &[String],
) -> Result<ToolOutput, ToolError> {
    read_with(
        project, raw, offset, limit, None, None, false, secret, known,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn read_with(
    project: &Project,
    raw: &str,
    offset: Option<usize>,
    limit: Option<usize>,
    tail: Option<usize>,
    ranges: Option<&[crate::filetools::LineRange]>,
    outline: bool,
    secret: SecretCheck<'_>,
    known: &[String],
) -> Result<ToolOutput, ToolError> {
    let mode = crate::filetools::validate_read_mode(
        offset,
        limit,
        tail,
        ranges,
        outline,
        DEFAULT_READ_LINES,
    )?;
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
    let shown_path = project.show(path);
    let mut collector = crate::filetools::ReadCollector::new(
        mode,
        &shown_path,
        MAX_READ_BYTES,
        MAX_LINE_CHARS,
        true,
    );
    let mut reader = BufReader::new(HashingReader::new(
        &project.rev_key,
        std::io::Cursor::new(head).chain(file),
    ));
    let mut total = 0usize;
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
        let wants = collector.wants_line(total);
        let masked = if wants || !masking.hidden {
            masking.line(text)
        } else {
            String::new()
        };
        if wants {
            collector.push_line(total, &masked);
        }
    }
    let rev = reader.into_inner().hasher.finish(masking.hidden);
    collector.finish(shown_path, total, Some(rev))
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
    write_with(project, raw, content, false, secret, known)
}

pub(crate) fn write_with(
    project: &Project,
    raw: &str,
    content: &str,
    append: bool,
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
    let sorted = sorted_known(known);
    let before = match std::fs::metadata(&resolved.real) {
        Ok(meta) if !meta.is_file() => {
            return Err(ToolError::model(format!("{shown} is not a regular file")));
        }
        Ok(meta) if meta.len() > MAX_EDIT_BYTES => None,
        Ok(_) => {
            let bytes =
                std::fs::read(&resolved.real).map_err(|e| io_error(project, &resolved.real, e))?;
            (!looks_binary(&bytes) && !(append && std::str::from_utf8(&bytes).is_err()))
                .then(|| String::from_utf8_lossy(&bytes).into_owned())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(String::new()),
        Err(e) => return Err(io_error(project, &resolved.real, e)),
    };
    if append && before.is_none() {
        return Err(ToolError::model(format!(
            "Cannot append to {shown}: file is not UTF-8 text or exceeds the edit size limit"
        )));
    }
    let final_content: Cow<'_, str> = if append {
        match before.as_deref() {
            Some(old) if !old.is_empty() => {
                if old.len().saturating_add(content.len()) as u64 > MAX_EDIT_BYTES {
                    return Err(ToolError::model(format!(
                        "Cannot append to {shown}: resulting file would exceed the edit size limit"
                    )));
                }
                let added = match_line_endings(old, content);
                let mut combined = String::with_capacity(old.len() + added.len());
                combined.push_str(old);
                combined.push_str(&added);
                Cow::Owned(combined)
            }
            _ => Cow::Borrowed(content),
        }
    } else {
        Cow::Borrowed(content)
    };
    let old_masked = match before.as_deref() {
        Some(old) => {
            let masked_old = masked_text(&resolved.real, is_secret, &sorted, old);
            check_masked_write_with(&shown, old, &masked_old, final_content.as_ref())?;
            masked_old
        }
        None if (is_secret || !sorted.is_empty())
            && final_content.contains(borril_kernel::MASK) =>
        {
            return Err(ToolError::model(format!(
                "Not written to {shown}: {MASKED_WRITE}"
            )));
        }
        None => String::new(),
    };
    let created = write_atomically(project, &resolved.real, final_content.as_ref())?;
    let new_masked = masked_text(&resolved.real, is_secret, &sorted, final_content.as_ref());
    let rev = rev_from_masked(
        project,
        &resolved.real,
        is_secret,
        &sorted,
        final_content.as_ref(),
        &new_masked,
    );
    let mut result = json!({
        "path": shown,
        "rev": rev,
        "bytes_written": content.len(),
        "created": created,
    });
    if append {
        result["appended"] = json!(true);
        result["total_bytes"] = json!(final_content.len());
    }
    if before.is_none() {
        result["note"] = json!("The replaced content was binary or too large to show a diff.");
    }
    Ok(with_diff(result, &shown, &old_masked, &new_masked))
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

fn check_secret_ranges(
    shown: &str,
    text: &str,
    masked_text: &str,
    ranges: &[Range<usize>],
) -> Result<(), ToolError> {
    let spans = hidden_spans(text, masked_text);
    if spans
        .iter()
        .any(|s| ranges.iter().any(|r| s.start < r.end && r.start < s.end))
    {
        return Err(ToolError::model(format!(
            "cannot replace lines containing masked secrets in {shown}. {MASKED_WRITE}"
        )));
    }
    Ok(())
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
    match filetools::replace_text_crlf(text, &edit.old_string, &edit.new_string, edit.replace_all) {
        Ok(result) => Ok(result),
        Err(ReplaceError::NotFound) if edit.old_string.contains(borril_kernel::MASK) => {
            Err(ToolError::model(format!(
                "{label}old_string was not found in {shown}. {MASKED_WRITE}"
            )))
        }
        Err(ReplaceError::NotFound) => {
            let hint = filetools::near_match_hint(text, &edit.old_string);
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
    let sorted = sorted_known(known);
    let (updated, replaced) = apply(&text, edit, &shown, None)?;
    let old_masked = masked_text(&resolved.real, is_secret, &sorted, &text);
    check_masked_write_with(&shown, &text, &old_masked, &updated)?;
    write_atomically(project, &resolved.real, &updated)?;
    let new_masked = masked_text(&resolved.real, is_secret, &sorted, &updated);
    let rev = rev_from_masked(
        project,
        &resolved.real,
        is_secret,
        &sorted,
        &updated,
        &new_masked,
    );
    let result = json!({ "path": shown, "rev": rev, "replacements": replaced });
    Ok(with_diff(result, &shown, &old_masked, &new_masked))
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
    let sorted = sorted_known(known);
    let old_masked = masked_text(&resolved.real, is_secret, &sorted, &text);
    check_rev(
        &shown,
        &rev_from_masked(
            project,
            &resolved.real,
            is_secret,
            &sorted,
            &text,
            &old_masked,
        ),
        rev,
    )?;
    let end_line = end_line.unwrap_or(start_line);
    let (updated, span) =
        filetools::apply_line_range(&text, start_line, end_line, new_string, &shown, "")?;
    check_secret_ranges(&shown, &text, &old_masked, &[span])?;
    check_masked_write_with(&shown, &text, &old_masked, &updated)?;
    write_atomically(project, &resolved.real, &updated)?;
    let new_masked = masked_text(&resolved.real, is_secret, &sorted, &updated);
    let next_rev = rev_from_masked(
        project,
        &resolved.real,
        is_secret,
        &sorted,
        &updated,
        &new_masked,
    );
    let result = json!({
        "path": shown,
        "rev": next_rev,
        "start_line": start_line,
        "end_line": end_line,
    });
    Ok(with_diff(result, &shown, &old_masked, &new_masked))
}

pub(crate) fn multi_edit_lines(
    project: &Project,
    raw: &str,
    rev: &str,
    edits: &[LineReplacement],
    secret: SecretCheck<'_>,
    known: &[String],
) -> Result<ToolOutput, ToolError> {
    if edits.is_empty() {
        return Err(ToolError::model("edits is empty; give at least one edit"));
    }
    let resolved = project.resolve_for_write(raw)?;
    let shown = project.show(&resolved.real);
    let text = read_text(project, &resolved.real)?;
    let is_secret = secret(&resolved.real);
    let sorted = sorted_known(known);
    let old_masked = masked_text(&resolved.real, is_secret, &sorted, &text);
    check_rev(
        &shown,
        &rev_from_masked(
            project,
            &resolved.real,
            is_secret,
            &sorted,
            &text,
            &old_masked,
        ),
        rev,
    )?;
    let (updated, spans) = filetools::apply_line_ranges(&text, edits, &shown)?;
    check_secret_ranges(&shown, &text, &old_masked, &spans)
        .map_err(|e| ToolError::model(format!("{e} No edit was made: the file is unchanged.")))?;
    check_masked_write_with(&shown, &text, &old_masked, &updated)
        .map_err(|e| ToolError::model(format!("{e} No edit was made: the file is unchanged.")))?;
    write_atomically(project, &resolved.real, &updated)?;
    let new_masked = masked_text(&resolved.real, is_secret, &sorted, &updated);
    let next_rev = rev_from_masked(
        project,
        &resolved.real,
        is_secret,
        &sorted,
        &updated,
        &new_masked,
    );
    let result = json!({
        "path": shown,
        "rev": next_rev,
        "edits": edits.len(),
    });
    Ok(with_diff(result, &shown, &old_masked, &new_masked))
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
    let sorted = sorted_known(known);
    let mut text: Cow<'_, str> = Cow::Borrowed(&original);
    let mut replaced = 0;
    for (i, one) in edits.iter().enumerate() {
        let (updated, n) = apply(&text, one, &shown, Some(i)).map_err(|e| match e {
            ToolError::Model(msg) => {
                ToolError::model(format!("{msg} No edit was made: the file is unchanged."))
            }
            other => other,
        })?;
        text = Cow::Owned(updated);
        replaced += n;
    }
    let old_masked = masked_text(&resolved.real, is_secret, &sorted, &original);
    check_masked_write_with(&shown, &original, &old_masked, &text)
        .map_err(|e| ToolError::model(format!("{e} No edit was made: the file is unchanged.")))?;
    write_atomically(project, &resolved.real, &text)?;
    let new_masked = masked_text(&resolved.real, is_secret, &sorted, &text);
    let rev = rev_from_masked(
        project,
        &resolved.real,
        is_secret,
        &sorted,
        &text,
        &new_masked,
    );
    let result =
        json!({ "path": shown, "rev": rev, "edits": edits.len(), "replacements": replaced });
    Ok(with_diff(result, &shown, &old_masked, &new_masked))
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
            "1\tOTHER=1\n\
             2\tPRIVATE_KEY=\"-----BEGIN RSA PRIVATE KEY-----\n\
             3\t***\n\
             4\t***\n\
             5\t-----END RSA PRIVATE KEY-----\"\n\
             6\tAPI_KEY=***\n"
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
            "4\t***\n5\t-----END RSA PRIVATE KEY-----\"\n"
        );
        assert_eq!(out.content["first_line"], 4);
        assert_eq!(out.content["last_line"], 5);
        assert_eq!(out.content["total_lines"], 6);
        let out = read(&project, ".env", Some(3), Some(1), &secret, &[]).unwrap();
        assert_eq!(out.content["content"], "3\t***\n");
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
        assert!(content.contains("2\tvalue = \"***\"\n"), "{content}");
        assert!(
            content.contains(
                "3\t-----BEGIN RSA PRIVATE KEY-----\n\
                 4\t***\n\
                 5\t-----END RSA PRIVATE KEY-----\n"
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

    #[test]
    fn multi_edit_lines_applies_non_overlapping_ranges_atomically_and_guards_secrets() {
        let (root, project) = temp_project("multi-line-range-edit");
        let file_path = root.join("src.rs");
        std::fs::write(
            &file_path,
            "fn one() {}\nfn two() {}\nfn three() {}\nfn four() {}\nfn five() {}\n",
        )
        .unwrap();
        let no_secret = |_: &Path| false;

        let rev = read(&project, "src.rs", None, None, &no_secret, &[])
            .unwrap()
            .content["rev"]
            .as_str()
            .unwrap()
            .to_string();

        let overlap = multi_edit_lines(
            &project,
            "src.rs",
            &rev,
            &[
                LineReplacement {
                    start_line: 1,
                    end_line: Some(3),
                    new_string: "fn a() {}".into(),
                },
                LineReplacement {
                    start_line: 3,
                    end_line: Some(4),
                    new_string: "fn b() {}".into(),
                },
            ],
            &no_secret,
            &[],
        )
        .unwrap_err();
        assert!(overlap.to_string().contains("overlaps"), "{overlap}");
        assert!(
            overlap.to_string().contains("file is unchanged"),
            "{overlap}"
        );

        let edited = multi_edit_lines(
            &project,
            "src.rs",
            &rev,
            &[
                LineReplacement {
                    start_line: 4,
                    end_line: Some(5),
                    new_string: "fn quattro() {}\nfn cinque() {}\nfn sei() {}".into(),
                },
                LineReplacement {
                    start_line: 2,
                    end_line: None,
                    new_string: String::new(),
                },
            ],
            &no_secret,
            &[],
        )
        .unwrap();
        assert_eq!(edited.content["edits"], 2);
        assert_eq!(
            std::fs::read_to_string(&file_path).unwrap(),
            "fn one() {}\nfn three() {}\nfn quattro() {}\nfn cinque() {}\nfn sei() {}\n"
        );
        let after_rev = read(&project, "src.rs", None, None, &no_secret, &[])
            .unwrap()
            .content["rev"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(edited.content["rev"], after_rev);

        let env_path = root.join(".env");
        std::fs::write(
            &env_path,
            "PORT=3000\nAPI_KEY=sk_live_secret_value_123456\nHOST=localhost\n",
        )
        .unwrap();
        let is_env = |p: &Path| p.file_name().is_some_and(|n| n == ".env");
        let env_rev = read(&project, ".env", None, None, &is_env, &[])
            .unwrap()
            .content["rev"]
            .as_str()
            .unwrap()
            .to_string();

        let blocked = multi_edit_lines(
            &project,
            ".env",
            &env_rev,
            &[
                LineReplacement {
                    start_line: 1,
                    end_line: None,
                    new_string: "PORT=8080".into(),
                },
                LineReplacement {
                    start_line: 2,
                    end_line: None,
                    new_string: "API_KEY=changed".into(),
                },
            ],
            &is_env,
            &[],
        )
        .unwrap_err();
        assert!(blocked.to_string().contains("masked secrets"), "{blocked}");
        assert_eq!(
            std::fs::read_to_string(&env_path).unwrap(),
            "PORT=3000\nAPI_KEY=sk_live_secret_value_123456\nHOST=localhost\n"
        );

        multi_edit_lines(
            &project,
            ".env",
            &env_rev,
            &[
                LineReplacement {
                    start_line: 1,
                    end_line: None,
                    new_string: "PORT=8080".into(),
                },
                LineReplacement {
                    start_line: 3,
                    end_line: None,
                    new_string: "HOST=127.0.0.1".into(),
                },
            ],
            &is_env,
            &[],
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&env_path).unwrap(),
            "PORT=8080\nAPI_KEY=sk_live_secret_value_123456\nHOST=127.0.0.1\n"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn returned_rev_matches_read_across_all_edit_tools_and_file_shapes() {
        let (root, project) = temp_project("rev-parity");
        let is_env = |p: &Path| p.file_name().is_some_and(|n| n == ".env");
        let cases: &[(&str, &str, bool)] = &[
            ("plain.txt", "alpha\nbeta\ngamma\ndelta\n", false),
            (
                "masked.txt",
                "API_KEY=sk-test/0123456789+abcdef\nalpha\nbeta\ngamma\ndelta\n",
                false,
            ),
            (
                "orphan_pem.txt",
                "MIIEowIBAAKCAQEA1234567890abcd\n-----END RSA PRIVATE KEY-----\nalpha\nbeta\ngamma\ndelta\n",
                false,
            ),
            (
                ".env",
                "DB_PASSWORD=summer2024\r\nalpha\r\nbeta\r\ngamma\r\ndelta\r\n",
                true,
            ),
        ];

        for &(name, initial, secret_flag) in cases {
            let check: &dyn Fn(&Path) -> bool = if secret_flag {
                &is_env
            } else {
                &|_: &Path| false
            };

            let w = write(&project, name, initial, check, &[]).unwrap();
            let read_rev = read(&project, name, None, None, check, &[])
                .unwrap()
                .content["rev"]
                .as_str()
                .unwrap()
                .to_string();
            assert_eq!(
                w.content["rev"].as_str().unwrap(),
                read_rev,
                "write rev mismatch for {name}"
            );

            let e = edit(&project, name, &rep("alpha", "ALPHA", false), check, &[]).unwrap();
            let read_rev = read(&project, name, None, None, check, &[])
                .unwrap()
                .content["rev"]
                .as_str()
                .unwrap()
                .to_string();
            assert_eq!(
                e.content["rev"].as_str().unwrap(),
                read_rev,
                "edit rev mismatch for {name}"
            );

            let line_count = std::fs::read_to_string(root.join(name))
                .unwrap()
                .lines()
                .count();
            let el = edit_lines(
                &project,
                name,
                &read_rev,
                line_count,
                None,
                "DELTA",
                check,
                &[],
            )
            .unwrap();
            let read_rev = read(&project, name, None, None, check, &[])
                .unwrap()
                .content["rev"]
                .as_str()
                .unwrap()
                .to_string();
            assert_eq!(
                el.content["rev"].as_str().unwrap(),
                read_rev,
                "edit_lines rev mismatch for {name}"
            );

            let me = multi_edit(
                &project,
                name,
                &[rep("beta", "BETA", false), rep("gamma", "GAMMA", false)],
                check,
                &[],
            )
            .unwrap();
            let read_rev = read(&project, name, None, None, check, &[])
                .unwrap()
                .content["rev"]
                .as_str()
                .unwrap()
                .to_string();
            assert_eq!(
                me.content["rev"].as_str().unwrap(),
                read_rev,
                "multi_edit rev mismatch for {name}"
            );

            let mel = multi_edit_lines(
                &project,
                name,
                &read_rev,
                &[
                    LineReplacement {
                        start_line: line_count - 2,
                        end_line: None,
                        new_string: "beta2".into(),
                    },
                    LineReplacement {
                        start_line: line_count - 1,
                        end_line: None,
                        new_string: "gamma2".into(),
                    },
                ],
                check,
                &[],
            )
            .unwrap();
            let read_rev = read(&project, name, None, None, check, &[])
                .unwrap()
                .content["rev"]
                .as_str()
                .unwrap()
                .to_string();
            assert_eq!(
                mel.content["rev"].as_str().unwrap(),
                read_rev,
                "multi_edit_lines rev mismatch for {name}"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn read_outline_and_ranges_share_rev_and_mask_secrets() {
        let (root, project) = temp_project("outline-ranges-rev");
        let src = "pub struct Cfg {\n\
                   \x20   pub name: &'static str,\n\
                   }\n\
                   pub const API_KEY: &str = \"sk-secret-0123456789abcdef\";\n\
                   impl Cfg {\n\
                   \x20   pub fn ok(&self) -> bool {\n\
                   \x20       true\n\
                   \x20   }\n\
                   }\n";
        std::fs::write(root.join("cfg.rs"), src).unwrap();
        let no_secret = |_: &Path| false;

        let full = read(&project, "cfg.rs", None, None, &no_secret, &[]).unwrap();
        let outline = read_with(
            &project,
            "cfg.rs",
            None,
            None,
            None,
            None,
            true,
            &no_secret,
            &[],
        )
        .unwrap();
        let ranges = read_with(
            &project,
            "cfg.rs",
            None,
            None,
            None,
            Some(&[
                crate::filetools::LineRange {
                    start_line: 1,
                    end_line: Some(2),
                },
                crate::filetools::LineRange {
                    start_line: 6,
                    end_line: Some(8),
                },
            ]),
            false,
            &no_secret,
            &[],
        )
        .unwrap();

        let rev = full.content["rev"].as_str().unwrap();
        assert_eq!(outline.content["rev"], rev);
        assert_eq!(ranges.content["rev"], rev);
        assert!(
            !outline.content["content"]
                .as_str()
                .unwrap()
                .contains("sk-secret-"),
            "outline must mask credentials: {}",
            outline.content["content"]
        );

        let edited = edit_lines(
            &project,
            "cfg.rs",
            rev,
            7,
            Some(7),
            "        false",
            &no_secret,
            &[],
        )
        .unwrap();
        assert_ne!(edited.content["rev"], rev);
        let _ = std::fs::remove_dir_all(&root);
    }
}
