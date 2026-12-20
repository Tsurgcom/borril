use borril_runtime::{ToolDetail, ToolError, ToolOutput};
use serde::Deserialize;
use serde_json::Value;
use std::ops::Range;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

pub(crate) const MAX_LIST_ENTRIES: usize = 1000;
pub(crate) const SNIFF_BYTES: usize = 8192;
pub(crate) const MAX_DIFF_BYTES: usize = 48 * 1024;
const DIFF_DEADLINE: Duration = Duration::from_secs(1);

pub(crate) fn looks_binary(bytes: &[u8]) -> bool {
    bytes[..bytes.len().min(SNIFF_BYTES)].contains(&0)
}

pub(crate) fn json_escaped_len(text: &str) -> usize {
    let mut extra = 0usize;
    for &b in text.as_bytes() {
        match b {
            b'"' | b'\\' | 0x08 | 0x0c | b'\n' | b'\r' | b'\t' => extra += 1,
            0x00..=0x1f => extra += 5,
            _ => {}
        }
    }
    text.len() + extra
}

pub(crate) fn format_rev(digest: &[u8]) -> String {
    format!(
        "{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3]
    )
}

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
    if json_escaped_len(&diff) <= MAX_DIFF_BYTES {
        return out.with_detail(ToolDetail::Diff {
            path: shown.to_string(),
            diff,
        });
    }
    let mut cut = 0;
    let mut used = 0;
    for line in diff.split_inclusive('\n') {
        used += json_escaped_len(line);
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

pub(crate) struct TextReadOptions<'a> {
    pub(crate) max_bytes: u64,
    pub(crate) too_large: &'a dyn Fn(&str) -> String,
    pub(crate) binary: Option<&'a dyn Fn(&str) -> String>,
}

pub(crate) fn read_text_with(
    path: &Path,
    is_file: bool,
    len: u64,
    show: impl Fn(&Path) -> String,
    read: impl FnOnce() -> Result<Vec<u8>, ToolError>,
    options: TextReadOptions<'_>,
) -> Result<String, ToolError> {
    let shown = show(path);
    if !is_file {
        return Err(ToolError::model(format!("{shown} is not a regular file")));
    }
    if len > options.max_bytes {
        return Err(ToolError::model((options.too_large)(&shown)));
    }
    let bytes = read()?;
    if let Some(binary) = options.binary
        && looks_binary(&bytes)
    {
        return Err(ToolError::model(binary(&shown)));
    }
    String::from_utf8(bytes).map_err(|_| ToolError::model(format!("{shown} is not UTF-8 text")))
}

pub(crate) fn write_text(
    content: &str,
    check: impl FnOnce(u64) -> Result<(), ToolError>,
    create_parents: impl FnOnce() -> Result<(), ToolError>,
    write: impl FnOnce() -> Result<(), ToolError>,
) -> Result<usize, ToolError> {
    check(content.len() as u64)?;
    create_parents()?;
    write()?;
    Ok(content.len())
}

pub(crate) enum ReplaceError {
    NotFound,
    Multiple(usize),
}

pub(crate) fn replace_text(
    text: &str,
    old: &str,
    new: &str,
    replace_all: bool,
) -> Result<(String, usize), ReplaceError> {
    let Some(first) = text.find(old) else {
        return Err(ReplaceError::NotFound);
    };
    let rest_start = first + old.len();
    let rest = &text[rest_start..];
    if !replace_all {
        if rest.find(old).is_some() {
            return Err(ReplaceError::Multiple(1 + rest.matches(old).count()));
        }
        let mut out = String::with_capacity(text.len() - old.len() + new.len());
        out.push_str(&text[..first]);
        out.push_str(new);
        out.push_str(rest);
        return Ok((out, 1));
    }
    let mut out = String::with_capacity(text.len());
    out.push_str(&text[..first]);
    out.push_str(new);
    let mut count = 1usize;
    let mut cursor = 0usize;
    for (idx, _) in rest.match_indices(old) {
        out.push_str(&rest[cursor..idx]);
        out.push_str(new);
        cursor = idx + old.len();
        count += 1;
    }
    out.push_str(&rest[cursor..]);
    Ok((out, count))
}

pub(crate) fn replace_text_crlf(
    text: &str,
    old: &str,
    new: &str,
    replace_all: bool,
) -> Result<(String, usize), ReplaceError> {
    let found = replace_text(text, old, new, replace_all);
    if matches!(found, Err(ReplaceError::NotFound))
        && text.contains("\r\n")
        && old.contains('\n')
        && !old.contains('\r')
    {
        let old_crlf = old.replace('\n', "\r\n");
        let new_crlf = if new.contains('\r') {
            new.to_string()
        } else {
            new.replace('\n', "\r\n")
        };
        return replace_text(text, &old_crlf, &new_crlf, replace_all);
    }
    found
}

pub(crate) fn near_match_hint(text: &str, old_string: &str) -> String {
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

/// One 1-based inclusive line-range replacement in a file.
#[derive(Clone, Debug, Deserialize, schemars::JsonSchema)]
pub(crate) struct LineReplacement {
    /// 1-based start line (inclusive).
    pub(crate) start_line: usize,
    /// 1-based end line (inclusive); defaults to `start_line`.
    #[serde(default)]
    pub(crate) end_line: Option<usize>,
    /// Replacement text (empty string deletes the line range). Omit `line<TAB>` prefixes.
    pub(crate) new_string: String,
}

pub(crate) fn line_byte_spans(text: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut offset = 0usize;
    for chunk in text.split_inclusive('\n') {
        let end = offset + chunk.len();
        spans.push((offset, end));
        offset = end;
    }
    spans
}

fn normalize_line_replacement(replaced_slice: &str, new_string: &str) -> String {
    let crlf = replaced_slice.ends_with("\r\n") && !new_string.contains('\r');
    if new_string.is_empty() {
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
    }
}

pub(crate) fn apply_line_range(
    text: &str,
    start_line: usize,
    end_line: usize,
    new_string: &str,
    shown: &str,
    label: &str,
) -> Result<(String, Range<usize>), ToolError> {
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
    let replacement = normalize_line_replacement(replaced_slice, new_string);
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

pub(crate) fn apply_line_ranges(
    text: &str,
    edits: &[LineReplacement],
    shown: &str,
) -> Result<(String, Vec<Range<usize>>), ToolError> {
    if edits.is_empty() {
        return Err(ToolError::model("edits is empty; give at least one edit"));
    }
    let spans = line_byte_spans(text);
    if spans.is_empty() {
        return Err(ToolError::model(format!(
            "{shown} is empty; use write to add content"
        )));
    }
    struct PreparedEdit {
        index: usize,
        start_line: usize,
        end_line: usize,
        byte_start: usize,
        byte_end: usize,
        replacement: String,
    }
    let mut prepared = Vec::with_capacity(edits.len());
    for (i, edit) in edits.iter().enumerate() {
        let label = format!("edit {}: ", i + 1);
        let start_line = edit.start_line;
        let end_line = edit.end_line.unwrap_or(start_line);
        if start_line == 0 || start_line > spans.len() {
            return Err(ToolError::model(format!(
                "{label}start_line {start_line} is out of bounds for {shown} ({} lines). \
                 No edit was made: the file is unchanged.",
                spans.len()
            )));
        }
        if end_line < start_line || end_line > spans.len() {
            return Err(ToolError::model(format!(
                "{label}end_line {end_line} is invalid for start_line {start_line} in {shown} ({} lines). \
                 No edit was made: the file is unchanged.",
                spans.len()
            )));
        }
        let byte_start = spans[start_line - 1].0;
        let byte_end = spans[end_line - 1].1;
        let replaced_slice = &text[byte_start..byte_end];
        let replacement = normalize_line_replacement(replaced_slice, &edit.new_string);
        if replacement == replaced_slice {
            return Err(ToolError::model(format!(
                "{label}replacement matches existing lines {start_line}-{end_line}, so nothing would change. \
                 No edit was made: the file is unchanged."
            )));
        }
        prepared.push(PreparedEdit {
            index: i + 1,
            start_line,
            end_line,
            byte_start,
            byte_end,
            replacement,
        });
    }
    prepared.sort_by_key(|e| (e.start_line, e.end_line, e.index));
    for pair in prepared.windows(2) {
        let (prev, curr) = (&pair[0], &pair[1]);
        if curr.start_line <= prev.end_line {
            return Err(ToolError::model(format!(
                "edit {} (lines {}-{}) overlaps edit {} (lines {}-{}). \
                 Give non-overlapping line ranges against the current file. \
                 No edit was made: the file is unchanged.",
                prev.index,
                prev.start_line,
                prev.end_line,
                curr.index,
                curr.start_line,
                curr.end_line
            )));
        }
    }
    let removed_bytes: usize = prepared.iter().map(|e| e.byte_end - e.byte_start).sum();
    let added_bytes: usize = prepared.iter().map(|e| e.replacement.len()).sum();
    let mut out = String::with_capacity(text.len() - removed_bytes + added_bytes);
    let mut touched = Vec::with_capacity(prepared.len());
    let mut cursor = 0usize;
    for edit in prepared {
        out.push_str(&text[cursor..edit.byte_start]);
        out.push_str(&edit.replacement);
        cursor = edit.byte_end;
        touched.push(edit.byte_start..edit.byte_end);
    }
    out.push_str(&text[cursor..]);
    Ok((out, touched))
}

pub(crate) struct ListCollector {
    entries: Vec<String>,
    max: usize,
    truncated: bool,
}

impl ListCollector {
    pub(crate) fn new(max: usize) -> Self {
        Self {
            entries: Vec::new(),
            max,
            truncated: false,
        }
    }

    pub(crate) fn push(&mut self, name: &str, is_dir: bool, is_symlink: bool) -> bool {
        if self.entries.len() >= self.max {
            self.truncated = true;
            return false;
        }
        let shown = if is_symlink {
            format!("{name}@")
        } else if is_dir {
            format!("{name}/")
        } else {
            name.to_owned()
        };
        self.entries.push(shown);
        true
    }

    pub(crate) fn mark_truncated(&mut self) {
        self.truncated = true;
    }

    pub(crate) fn is_full(&self) -> bool {
        self.entries.len() >= self.max
    }

    pub(crate) fn finish(self) -> (Vec<String>, bool) {
        (self.entries, self.truncated)
    }
}

pub(crate) fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::from("/");
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(part) => out.push(part),
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
        }
    }
    out
}

pub(crate) fn real_path(path: &Path) -> PathBuf {
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    let mut current = path.to_path_buf();
    loop {
        if let Ok(found) = std::fs::canonicalize(&current) {
            let mut out = found;
            for part in rest.iter().rev() {
                out.push(part);
            }
            return out;
        }
        match (current.file_name(), current.parent()) {
            (Some(name), Some(parent)) => {
                rest.push(name.to_os_string());
                current = parent.to_path_buf();
            }
            _ => return path.to_path_buf(),
        }
    }
}

pub(crate) fn workspace_path(raw: &str) -> Result<PathBuf, ToolError> {
    let trimmed = raw.trim();
    let relative = match trimmed.strip_prefix("/workspace") {
        Some("") => "",
        Some(rest) if rest.starts_with('/') => rest.trim_start_matches('/'),
        _ => trimmed,
    };
    if relative.starts_with('/') {
        return Err(ToolError::model(format!(
            "'{raw}' is outside the workspace; use a relative path or one starting with /workspace/"
        )));
    }
    let path = Path::new(relative);
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(ToolError::model(format!(
            "'{raw}' uses '..'; paths must stay inside the workspace"
        )));
    }
    Ok(if relative.is_empty() {
        PathBuf::from(".")
    } else {
        path.to_path_buf()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_escaped_len_matches_serde_json() {
        let mut all_controls = String::new();
        for b in 0u8..=0x1f {
            all_controls.push(b as char);
        }
        for sample in [
            "",
            "plain ascii 123",
            "quotes \" and \\ backslash",
            "tabs\tand\nnewlines\r\n",
            "utf8 café 日本語 🚀",
            all_controls.as_str(),
        ] {
            let expected = serde_json::to_string(sample).unwrap().len() - 2;
            assert_eq!(json_escaped_len(sample), expected, "sample={sample:?}");
        }
    }

    #[test]
    fn single_pass_replace_text_handles_unique_multiple_and_all() {
        assert!(matches!(
            replace_text("hello", "world", "x", false),
            Err(ReplaceError::NotFound)
        ));
        assert_eq!(
            replace_text("alpha beta gamma", "beta", "B", false)
                .ok()
                .unwrap(),
            ("alpha B gamma".into(), 1)
        );
        assert!(matches!(
            replace_text("a b a b a", "a", "x", false),
            Err(ReplaceError::Multiple(3))
        ));
        assert_eq!(
            replace_text("aa-aa-a", "aa", "X", true).ok().unwrap(),
            ("X-X-a".into(), 2)
        );
    }

    #[test]
    fn apply_line_ranges_batches_out_of_order_and_rejects_overlaps() {
        let src = "one\ntwo\nthree\nfour\nfive\n";
        let edits = vec![
            LineReplacement {
                start_line: 4,
                end_line: Some(5),
                new_string: "FOUR\nFIVE\nSIX".into(),
            },
            LineReplacement {
                start_line: 2,
                end_line: None,
                new_string: String::new(),
            },
        ];
        let (out, spans) = apply_line_ranges(src, &edits, "demo.txt").unwrap();
        assert_eq!(out, "one\nthree\nFOUR\nFIVE\nSIX\n");
        assert_eq!(spans.len(), 2);

        let overlap = vec![
            LineReplacement {
                start_line: 1,
                end_line: Some(3),
                new_string: "A".into(),
            },
            LineReplacement {
                start_line: 3,
                end_line: Some(4),
                new_string: "B".into(),
            },
        ];
        let err = apply_line_ranges(src, &overlap, "demo.txt").unwrap_err();
        assert!(err.to_string().contains("overlaps"), "{err}");
    }
}
