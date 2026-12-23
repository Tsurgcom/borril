//! Shared pure text-editing and unified-diff primitives used by `notebook`, `coding`, and
//! `sandbox` tools.

use crate::typed_tool::{ToolError, ToolOutput};
use borril_kernel::ToolDetail;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::ops::Range;
use std::time::Duration;

/// Leading bytes inspected to detect binary files by the presence of a NUL byte.
pub const SNIFF_BYTES: usize = 8192;

/// Maximum JSON-escaped byte length of a unified diff attached as a tool detail.
pub const MAX_DIFF_BYTES: usize = 48 * 1024;

/// Maximum number of line ranges accepted in a single multi-range `read` call.
pub const MAX_READ_RANGES: usize = 20;

const MAX_OUTLINE_LINE_CHARS: usize = 160;

const DIFF_DEADLINE: Duration = Duration::from_secs(1);

/// Returns whether `bytes` contains a NUL byte within its first [`SNIFF_BYTES`].
pub fn looks_binary(bytes: &[u8]) -> bool {
    bytes[..bytes.len().min(SNIFF_BYTES)].contains(&0)
}

/// Returns the byte length of `text` after JSON string escaping (excluding surrounding quotes).
pub fn json_escaped_len(text: &str) -> usize {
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

/// Formats the first 4 bytes of a digest as an 8-character lowercase hex revision token.
pub fn format_rev(digest: &[u8]) -> String {
    format!(
        "{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3]
    )
}

/// Computes an unkeyed 8-character lowercase hex revision token from the SHA-256 of `bytes`.
pub fn plain_rev(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    format_rev(&digest)
}

/// Builds a unified diff with 3 lines of context and `a/<shown>` / `b/<shown>` headers.
pub fn unified_diff(shown: &str, old: &str, new: &str) -> String {
    let diff = similar::TextDiff::configure()
        .timeout(DIFF_DEADLINE)
        .diff_lines(old, new);
    diff.unified_diff()
        .context_radius(3)
        .header(&format!("a/{shown}"), &format!("b/{shown}"))
        .to_string()
}

/// Attaches a unified diff between `old` and `new` as a [`ToolDetail::Diff`], truncating on a
/// line boundary when its JSON-escaped size exceeds [`MAX_DIFF_BYTES`].
pub fn with_diff(content: Value, shown: &str, old: &str, new: &str) -> ToolOutput {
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

/// Why an exact-text replacement could not be applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplaceError {
    /// The search text did not appear in the document.
    NotFound,
    /// The search text appeared more than once and `replace_all` was false.
    Multiple(usize),
}

/// Replaces `old` with `new` in `text` in a single pass, returning the updated text and number
/// of replacements made.
///
/// # Errors
///
/// Returns [`ReplaceError::NotFound`] when `old` does not appear, or
/// [`ReplaceError::Multiple`] when `old` appears more than once and `replace_all` is false.
pub fn replace_text(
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

/// Gives `new` CRLF line endings when every line of `text` ends in CRLF and `new` uses LF.
pub fn match_line_endings<'a>(text: &str, new: &'a str) -> Cow<'a, str> {
    let crlf = text.matches("\r\n").count();
    if crlf > 0 && crlf == text.matches('\n').count() && new.contains('\n') && !new.contains('\r') {
        Cow::Owned(new.replace('\n', "\r\n"))
    } else {
        Cow::Borrowed(new)
    }
}

/// Replaces `old` with `new` in `text`, giving `new` the line endings of `text` and retrying
/// with CRLF line endings when `text` uses CRLF
/// and `old` uses LF.
///
/// # Errors
///
/// Returns [`ReplaceError::NotFound`] or [`ReplaceError::Multiple`] from [`replace_text`].
pub fn replace_text_crlf(
    text: &str,
    old: &str,
    new: &str,
    replace_all: bool,
) -> Result<(String, usize), ReplaceError> {
    let found = replace_text(text, old, &match_line_endings(text, new), replace_all);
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

/// Returns a short diagnostic hint when `old_string` failed to match `text`, locating a
/// whitespace-trimmed block match or up to three anchor lines.
pub fn near_match_hint(text: &str, old_string: &str) -> String {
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

/// One exact-text replacement in a document.
#[derive(Clone, Debug, Deserialize, schemars::JsonSchema)]
pub struct TextReplacement {
    /// Exact verbatim text to replace.
    pub old_string: String,
    /// Replacement text (empty string deletes the matched text).
    pub new_string: String,
    /// Replace every occurrence of `old_string` (default false).
    #[serde(default)]
    pub replace_all: bool,
}

/// One 1-based inclusive line range to read in a multi-range `read` call.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
pub struct LineRange {
    /// 1-based start line (inclusive).
    pub start_line: usize,
    /// 1-based end line (inclusive); defaults to `start_line`.
    #[serde(default)]
    pub end_line: Option<usize>,
}

/// Validated mode for a file or notebook `read` call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadMode {
    /// Contiguous slice starting at 1-based `start` for up to `limit` lines.
    Slice { start: usize, limit: usize },
    /// Last `lines` lines of the file, ending at EOF.
    Tail(usize),
    /// Sorted, merged 1-based inclusive line ranges.
    Ranges(Vec<(usize, usize)>),
    /// Structural outline (headings, types, functions, sections) with line numbers.
    Outline,
}

/// Validates and normalizes `offset`, `limit`, `tail`, `ranges`, and `outline` arguments for
/// `read`.
///
/// # Errors
///
/// Returns [`ToolError::Model`] when mutually exclusive options are combined or any argument is
/// out of range.
pub fn validate_read_mode(
    offset: Option<usize>,
    limit: Option<usize>,
    tail: Option<usize>,
    ranges: Option<&[LineRange]>,
    outline: bool,
    default_limit: usize,
) -> Result<ReadMode, ToolError> {
    if outline {
        if ranges.is_some() {
            return Err(ToolError::model(
                "cannot combine 'outline' with 'ranges'; pass one or the other",
            ));
        }
        if tail.is_some() {
            return Err(ToolError::model("cannot combine 'outline' with 'tail'"));
        }
        if offset.is_some() || limit.is_some() {
            return Err(ToolError::model(
                "cannot combine 'outline' with 'offset' or 'limit'",
            ));
        }
        return Ok(ReadMode::Outline);
    }
    if let Some(tail_lines) = tail {
        if ranges.is_some() {
            return Err(ToolError::model("cannot combine 'tail' with 'ranges'"));
        }
        if offset.is_some() || limit.is_some() {
            return Err(ToolError::model(
                "cannot combine 'tail' with 'offset' or 'limit'",
            ));
        }
        if tail_lines == 0 {
            return Err(ToolError::model("tail must be at least 1"));
        }
        return Ok(ReadMode::Tail(tail_lines));
    }
    if let Some(raw_ranges) = ranges {
        if offset.is_some() || limit.is_some() {
            return Err(ToolError::model(
                "cannot combine 'ranges' with 'offset' or 'limit'",
            ));
        }
        return Ok(ReadMode::Ranges(validate_and_merge_ranges(raw_ranges)?));
    }
    Ok(ReadMode::Slice {
        start: offset.unwrap_or(1).max(1),
        limit: limit.unwrap_or(default_limit).max(1),
    })
}

fn validate_and_merge_ranges(ranges: &[LineRange]) -> Result<Vec<(usize, usize)>, ToolError> {
    if ranges.is_empty() {
        return Err(ToolError::model(
            "ranges must contain at least one line range",
        ));
    }
    if ranges.len() > MAX_READ_RANGES {
        return Err(ToolError::model(format!(
            "ranges has {} entries, over the limit of {MAX_READ_RANGES}",
            ranges.len()
        )));
    }
    let mut normalized = Vec::with_capacity(ranges.len());
    for (idx, r) in ranges.iter().enumerate() {
        if r.start_line == 0 {
            return Err(ToolError::model(format!(
                "range {}: start_line must be at least 1",
                idx + 1
            )));
        }
        let end = r.end_line.unwrap_or(r.start_line);
        if end < r.start_line {
            return Err(ToolError::model(format!(
                "range {}: end_line ({end}) is before start_line ({})",
                idx + 1,
                r.start_line
            )));
        }
        normalized.push((r.start_line, end));
    }
    normalized.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(normalized.len());
    for (s, e) in normalized {
        if let Some(last) = merged.last_mut()
            && s <= last.1.saturating_add(1)
        {
            last.1 = last.1.max(e);
            continue;
        }
        merged.push((s, e));
    }
    Ok(merged)
}

#[derive(Clone, Copy)]
enum OutlineLang {
    Markdown,
    Rust,
    Python,
    JsTs,
    Go,
    CStyle,
    Ruby,
    Shell,
    Sql,
    TomlIni,
    Yaml,
    Json,
    Generic,
}

impl OutlineLang {
    fn from_path(path: &str) -> Self {
        let ext = path
            .rsplit('/')
            .next()
            .unwrap_or(path)
            .rsplit_once('.')
            .map(|(_, e)| e.to_ascii_lowercase())
            .unwrap_or_default();
        match ext.as_str() {
            "md" | "mdx" | "markdown" => Self::Markdown,
            "rs" => Self::Rust,
            "py" | "pyi" => Self::Python,
            "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs" => Self::JsTs,
            "go" => Self::Go,
            "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "hh" | "java" | "cs" | "kt" | "kts"
            | "swift" | "zig" | "dart" | "scala" => Self::CStyle,
            "rb" => Self::Ruby,
            "sh" | "bash" | "zsh" => Self::Shell,
            "sql" => Self::Sql,
            "toml" | "ini" | "cfg" => Self::TomlIni,
            "yml" | "yaml" => Self::Yaml,
            "json" | "jsonc" => Self::Json,
            _ => Self::Generic,
        }
    }
}

/// Line-by-line structural outline extractor supporting code, Markdown, config, and generic text.
pub struct OutlineScanner {
    lang: OutlineLang,
    in_fence: Option<char>,
    in_block_comment: bool,
    in_py_docstring: Option<&'static str>,
}

impl OutlineScanner {
    /// Creates an outline scanner tailored to `path`'s extension.
    pub fn for_path(path: &str) -> Self {
        Self {
            lang: OutlineLang::from_path(path),
            in_fence: None,
            in_block_comment: false,
            in_py_docstring: None,
        }
    }

    /// Inspects one line (without trailing newline) and returns a compact signature when it
    /// introduces a structural anchor (heading, symbol, function, class, or config section).
    pub fn inspect_line(&mut self, line: &str) -> Option<String> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return None;
        }
        let indent = leading_indent(line);
        let matched = match self.lang {
            OutlineLang::Markdown => self.check_markdown(trimmed),
            OutlineLang::Rust => self.check_rust(trimmed, indent),
            OutlineLang::Python => self.check_python(trimmed, indent),
            OutlineLang::JsTs => self.check_jsts(trimmed, indent),
            OutlineLang::Go => self.check_go(trimmed, indent),
            OutlineLang::CStyle => self.check_cstyle(trimmed, indent),
            OutlineLang::Ruby => self.check_ruby(trimmed, indent),
            OutlineLang::Shell => self.check_shell(trimmed, indent),
            OutlineLang::Sql => self.check_sql(trimmed),
            OutlineLang::TomlIni => self.check_toml(trimmed),
            OutlineLang::Yaml => self.check_yaml(trimmed, indent),
            OutlineLang::Json => self.check_json(trimmed, indent),
            OutlineLang::Generic => self.check_generic(trimmed, indent),
        };
        if !matched {
            return None;
        }
        let prefix =
            if indent > 0 && !matches!(self.lang, OutlineLang::Markdown | OutlineLang::Json) {
                "  "
            } else {
                ""
            };
        Some(clamp_outline_line(prefix, trimmed))
    }

    fn toggle_markdown_fence(&mut self, trimmed: &str) -> bool {
        let first = trimmed.as_bytes()[0];
        if (first == b'`' && trimmed.starts_with("```"))
            || (first == b'~' && trimmed.starts_with("~~~"))
        {
            let marker = first as char;
            match self.in_fence {
                Some(open) if open == marker => self.in_fence = None,
                None => self.in_fence = Some(marker),
                _ => {}
            }
            return true;
        }
        false
    }

    fn update_block_comment(&mut self, trimmed: &str) -> bool {
        if self.in_block_comment {
            if trimmed.contains("*/") {
                self.in_block_comment = false;
            }
            return true;
        }
        if trimmed.starts_with("//") {
            return true;
        }
        if let Some(after) = trimmed.strip_prefix("/*") {
            if !after.contains("*/") {
                self.in_block_comment = true;
            }
            return true;
        }
        false
    }

    fn check_markdown(&mut self, trimmed: &str) -> bool {
        if self.toggle_markdown_fence(trimmed) || self.in_fence.is_some() {
            return false;
        }
        is_atx_heading(trimmed)
    }

    fn check_rust(&mut self, trimmed: &str, indent: usize) -> bool {
        if self.update_block_comment(trimmed) || indent > 4 {
            return false;
        }
        let s = strip_rust_visibility(trimmed);
        let s = s.strip_prefix("default ").unwrap_or(s);
        let s = s.strip_prefix("const ").unwrap_or(s);
        let s = s.strip_prefix("async ").unwrap_or(s);
        let s = s.strip_prefix("unsafe ").unwrap_or(s);
        let s = strip_rust_extern(s);
        if starts_with_keyword(s, "fn")
            || starts_with_keyword(s, "struct")
            || starts_with_keyword(s, "enum")
            || starts_with_keyword(s, "trait")
            || starts_with_keyword(s, "union")
            || starts_with_keyword(s, "mod")
            || starts_with_keyword(s, "type")
            || trimmed.starts_with("macro_rules!")
        {
            return true;
        }
        if s.starts_with("impl")
            && s.as_bytes()
                .get(4)
                .is_some_and(|b| matches!(b, b' ' | b'<' | b'\t'))
        {
            return true;
        }
        indent == 0
            && (starts_with_keyword(strip_rust_visibility(trimmed), "const")
                || starts_with_keyword(strip_rust_visibility(trimmed), "static"))
    }

    fn check_python(&mut self, trimmed: &str, _indent: usize) -> bool {
        if let Some(delim) = self.in_py_docstring {
            if trimmed.contains(delim) {
                self.in_py_docstring = None;
            }
            return false;
        }
        if trimmed.starts_with('#') {
            return false;
        }
        for delim in ["\"\"\"", "'''"] {
            if let Some(rest) = trimmed.strip_prefix(delim) {
                if !rest.contains(delim) {
                    self.in_py_docstring = Some(delim);
                }
                return false;
            }
        }
        starts_with_keyword(trimmed, "class")
            || starts_with_keyword(trimmed, "def")
            || trimmed
                .strip_prefix("async ")
                .is_some_and(|r| starts_with_keyword(r, "def"))
    }

    fn check_jsts(&mut self, trimmed: &str, indent: usize) -> bool {
        if self.update_block_comment(trimmed) || indent > 4 {
            return false;
        }
        let s = trimmed.strip_prefix("export ").unwrap_or(trimmed);
        let s = s.strip_prefix("default ").unwrap_or(s);
        let s = s.strip_prefix("declare ").unwrap_or(s);
        let s = s.strip_prefix("abstract ").unwrap_or(s);
        let s = s.strip_prefix("async ").unwrap_or(s);
        if starts_with_keyword(s, "function")
            || starts_with_keyword(s, "class")
            || starts_with_keyword(s, "interface")
            || starts_with_keyword(s, "type")
            || starts_with_keyword(s, "enum")
            || starts_with_keyword(s, "namespace")
        {
            return true;
        }
        if indent == 0
            && (starts_with_keyword(s, "const")
                || starts_with_keyword(s, "let")
                || starts_with_keyword(s, "var"))
            && (s.contains("=>") || s.contains("function(") || s.contains("function ("))
        {
            return true;
        }
        indent > 0 && looks_like_method_header(s)
    }

    fn check_go(&mut self, trimmed: &str, indent: usize) -> bool {
        if self.update_block_comment(trimmed) || indent > 0 {
            return false;
        }
        starts_with_keyword(trimmed, "package")
            || starts_with_keyword(trimmed, "func")
            || starts_with_keyword(trimmed, "type")
    }

    fn check_cstyle(&mut self, trimmed: &str, indent: usize) -> bool {
        if self.update_block_comment(trimmed) || indent > 4 {
            return false;
        }
        if trimmed.starts_with('#') {
            return false;
        }
        for kw in [
            "class",
            "struct",
            "enum",
            "interface",
            "trait",
            "protocol",
            "extension",
            "namespace",
            "object",
            "record",
            "fun",
            "func",
            "fn",
        ] {
            if has_decl_keyword(trimmed, kw) {
                return true;
            }
        }
        looks_like_c_func_header(trimmed)
    }

    fn check_ruby(&mut self, trimmed: &str, indent: usize) -> bool {
        if trimmed.starts_with('#') || indent > 4 {
            return false;
        }
        starts_with_keyword(trimmed, "module")
            || starts_with_keyword(trimmed, "class")
            || starts_with_keyword(trimmed, "def")
    }

    fn check_shell(&mut self, trimmed: &str, indent: usize) -> bool {
        if trimmed.starts_with('#') || indent > 2 {
            return false;
        }
        if starts_with_keyword(trimmed, "function") {
            return true;
        }
        if let Some((name, rest)) = trimmed.split_once("()") {
            let name = name.trim();
            return !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                && rest.trim_start().starts_with('{');
        }
        false
    }

    fn check_sql(&mut self, trimmed: &str) -> bool {
        if trimmed.starts_with("--") {
            return false;
        }
        let upper = trimmed.to_ascii_uppercase();
        let Some(rest) = upper.strip_prefix("CREATE ") else {
            return false;
        };
        let rest = rest.trim_start();
        let rest = rest
            .strip_prefix("OR REPLACE ")
            .unwrap_or(rest)
            .trim_start();
        let rest = rest
            .strip_prefix("TEMPORARY ")
            .or_else(|| rest.strip_prefix("TEMP "))
            .or_else(|| rest.strip_prefix("UNIQUE "))
            .or_else(|| rest.strip_prefix("MATERIALIZED "))
            .unwrap_or(rest)
            .trim_start();
        [
            "TABLE ",
            "VIEW ",
            "INDEX ",
            "FUNCTION ",
            "PROCEDURE ",
            "TRIGGER ",
            "TYPE ",
            "SCHEMA ",
        ]
        .iter()
        .any(|kw| rest.starts_with(kw))
    }

    fn check_toml(&mut self, trimmed: &str) -> bool {
        trimmed.starts_with('[') && trimmed.ends_with(']') && trimmed.len() >= 3
    }

    fn check_yaml(&mut self, trimmed: &str, indent: usize) -> bool {
        if indent > 0 || trimmed.starts_with('#') || trimmed.starts_with('-') || trimmed == "---" {
            return false;
        }
        trimmed.split_once(':').is_some_and(|(k, _)| {
            let k = k.trim();
            !k.is_empty() && !k.contains(' ')
        })
    }

    fn check_json(&mut self, trimmed: &str, indent: usize) -> bool {
        (indent == 2 || indent == 1) && trimmed.starts_with('"') && trimmed.contains("\":")
    }

    fn check_generic(&mut self, trimmed: &str, indent: usize) -> bool {
        if self.toggle_markdown_fence(trimmed) || self.in_fence.is_some() {
            return false;
        }
        if is_atx_heading(trimmed) || self.check_toml(trimmed) {
            return true;
        }
        indent == 0
            && [
                "fn",
                "def",
                "class",
                "struct",
                "enum",
                "trait",
                "impl",
                "interface",
                "function",
                "func",
            ]
            .iter()
            .any(|kw| starts_with_keyword(trimmed, kw))
    }
}

fn leading_indent(line: &str) -> usize {
    let mut count = 0usize;
    for b in line.bytes() {
        match b {
            b' ' => count += 1,
            b'\t' => count += 2,
            _ => break,
        }
    }
    count
}

fn is_atx_heading(trimmed: &str) -> bool {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    (1..=6).contains(&hashes) && trimmed.as_bytes().get(hashes) == Some(&b' ')
}

fn starts_with_keyword(s: &str, kw: &str) -> bool {
    s.strip_prefix(kw)
        .is_some_and(|rest| rest.starts_with(' ') || rest.starts_with('\t'))
}

fn strip_rust_visibility(s: &str) -> &str {
    let Some(rest) = s.strip_prefix("pub") else {
        return s;
    };
    if let Some(after) = rest.strip_prefix('(')
        && let Some((_, tail)) = after.split_once(')')
    {
        return tail.trim_start();
    }
    if rest.starts_with(' ') || rest.starts_with('\t') {
        return rest.trim_start();
    }
    s
}

fn strip_rust_extern(s: &str) -> &str {
    let Some(rest) = s.strip_prefix("extern") else {
        return s;
    };
    let rest = rest.trim_start();
    if let Some(after_quote) = rest.strip_prefix('"')
        && let Some((_, tail)) = after_quote.split_once('"')
    {
        return tail.trim_start();
    }
    if rest.starts_with("fn ") {
        return rest;
    }
    s
}

fn has_decl_keyword(trimmed: &str, kw: &str) -> bool {
    let mut rest = trimmed;
    for _ in 0..4 {
        if starts_with_keyword(rest, kw) {
            return true;
        }
        let Some((word, tail)) = rest.split_once(' ') else {
            break;
        };
        if !matches!(
            word,
            "pub"
                | "public"
                | "private"
                | "protected"
                | "internal"
                | "static"
                | "final"
                | "abstract"
                | "open"
                | "sealed"
                | "data"
                | "async"
                | "export"
                | "const"
                | "inline"
                | "virtual"
                | "override"
                | "extern"
        ) {
            break;
        }
        rest = tail.trim_start();
    }
    false
}

fn looks_like_method_header(s: &str) -> bool {
    let s = s
        .strip_prefix("public ")
        .or_else(|| s.strip_prefix("private "))
        .or_else(|| s.strip_prefix("protected "))
        .unwrap_or(s);
    let s = s.strip_prefix("static ").unwrap_or(s);
    let s = s.strip_prefix("readonly ").unwrap_or(s);
    let s = s.strip_prefix("async ").unwrap_or(s);
    let s = s
        .strip_prefix("get ")
        .or_else(|| s.strip_prefix("set "))
        .unwrap_or(s);
    let Some((name, rest)) = s.split_once('(') else {
        return false;
    };
    let name = name.trim();
    if name.is_empty()
        || matches!(
            name,
            "if" | "for" | "while" | "switch" | "catch" | "return" | "throw" | "await" | "new"
        )
    {
        return false;
    }
    let valid_name = name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$' | b'*'));
    valid_name && (rest.ends_with('{') || rest.contains("): "))
}

fn looks_like_c_func_header(trimmed: &str) -> bool {
    if trimmed.ends_with(';') || !trimmed.contains('(') || !trimmed.ends_with('{') {
        return false;
    }
    let head = trimmed.split('(').next().unwrap_or("").trim();
    let first = head.split_whitespace().next().unwrap_or("");
    !matches!(
        first,
        "if" | "else" | "for" | "while" | "switch" | "catch" | "return" | "sizeof" | "do"
    ) && head.contains(' ')
}

fn clamp_outline_line(prefix: &str, trimmed: &str) -> String {
    let budget = MAX_OUTLINE_LINE_CHARS.saturating_sub(prefix.len());
    if trimmed.chars().count() <= budget {
        format!("{prefix}{trimmed}")
    } else {
        let kept: String = trimmed.chars().take(budget.saturating_sub(1)).collect();
        format!("{prefix}{kept}…")
    }
}

/// Streaming collector for `read` / `read_file` supporting contiguous slices, tail reads,
/// multi-range reads, and structural outlines within a byte budget.
pub struct ReadCollector {
    mode: ReadMode,
    max_bytes: usize,
    max_line_chars: usize,
    use_json_cost: bool,
    content: String,
    used: usize,
    cut_short: bool,
    slice_last: usize,
    tail_buf: std::collections::VecDeque<(usize, String, usize)>,
    range_idx: usize,
    emitted_ranges: Vec<[usize; 2]>,
    scanner: Option<OutlineScanner>,
    symbols: usize,
}

impl ReadCollector {
    /// Creates a collector for `mode` on `path`.
    pub fn new(
        mode: ReadMode,
        path: &str,
        max_bytes: usize,
        max_line_chars: usize,
        use_json_cost: bool,
    ) -> Self {
        let slice_last = match &mode {
            ReadMode::Slice { start, .. } => start.saturating_sub(1),
            _ => 0,
        };
        let scanner = matches!(mode, ReadMode::Outline).then(|| OutlineScanner::for_path(path));
        Self {
            mode,
            max_bytes,
            max_line_chars,
            use_json_cost,
            content: String::new(),
            used: 0,
            cut_short: false,
            slice_last,
            tail_buf: std::collections::VecDeque::new(),
            range_idx: 0,
            emitted_ranges: Vec::new(),
            scanner,
            symbols: 0,
        }
    }

    /// Returns whether the collector still needs the text of 1-based `line_no` (or earlier lines
    /// to preserve line-masker state).
    pub fn wants_line(&self, line_no: usize) -> bool {
        match &self.mode {
            ReadMode::Slice { start, limit } => {
                line_no < *start || (line_no < start.saturating_add(*limit) && !self.cut_short)
            }
            ReadMode::Tail(_) => true,
            ReadMode::Ranges(ranges) => {
                !self.cut_short && ranges.last().is_some_and(|&(_, end)| line_no <= end)
            }
            ReadMode::Outline => true,
        }
    }

    /// Feeds one 1-based line (without trailing `\r` or `\n`) into the collector.
    pub fn push_line(&mut self, line_no: usize, line: &str) {
        match &self.mode {
            ReadMode::Slice { start, limit } => {
                let end = start.saturating_add(*limit);
                if line_no < *start || line_no >= end || self.cut_short {
                    return;
                }
                let shown = clamp_line(line, self.max_line_chars);
                let numbered = format!("{line_no}\t{shown}\n");
                let cost = self.line_cost(&numbered);
                if !self.content.is_empty() && self.used + cost > self.max_bytes {
                    self.cut_short = true;
                    return;
                }
                self.content.push_str(&numbered);
                self.used += cost;
                self.slice_last = line_no;
            }
            ReadMode::Tail(max_lines) => {
                let max_lines = *max_lines;
                let shown = clamp_line(line, self.max_line_chars);
                let numbered = format!("{line_no}\t{shown}\n");
                let cost = self.line_cost(&numbered);
                self.tail_buf.push_back((line_no, numbered, cost));
                self.used += cost;
                while self.tail_buf.len() > max_lines
                    || (self.tail_buf.len() > 1 && self.used > self.max_bytes)
                {
                    if let Some((_, _, dropped_cost)) = self.tail_buf.pop_front() {
                        self.used = self.used.saturating_sub(dropped_cost);
                    }
                }
            }
            ReadMode::Ranges(ranges) => {
                if self.cut_short {
                    return;
                }
                while self.range_idx < ranges.len() && line_no > ranges[self.range_idx].1 {
                    self.range_idx += 1;
                }
                let Some(&(r_start, r_end)) = ranges.get(self.range_idx) else {
                    return;
                };
                if line_no < r_start || line_no > r_end {
                    return;
                }
                let need_sep = self
                    .emitted_ranges
                    .last()
                    .is_some_and(|last| line_no > last[1].saturating_add(1));
                let shown = clamp_line(line, self.max_line_chars);
                let chunk = if need_sep {
                    format!("...\n{line_no}\t{shown}\n")
                } else {
                    format!("{line_no}\t{shown}\n")
                };
                let cost = self.line_cost(&chunk);
                if !self.content.is_empty() && self.used + cost > self.max_bytes {
                    self.cut_short = true;
                    return;
                }
                self.content.push_str(&chunk);
                self.used += cost;
                if let Some(last) = self.emitted_ranges.last_mut()
                    && line_no == last[1].saturating_add(1)
                {
                    last[1] = line_no;
                } else {
                    self.emitted_ranges.push([line_no, line_no]);
                }
            }
            ReadMode::Outline => {
                let Some(scanner) = self.scanner.as_mut() else {
                    return;
                };
                let Some(sig) = scanner.inspect_line(line) else {
                    return;
                };
                self.symbols += 1;
                if self.cut_short {
                    return;
                }
                let numbered = format!("{line_no}\t{sig}\n");
                let cost = self.line_cost(&numbered);
                if !self.content.is_empty() && self.used + cost > self.max_bytes {
                    self.cut_short = true;
                    return;
                }
                self.content.push_str(&numbered);
                self.used += cost;
            }
        }
    }

    fn line_cost(&self, text: &str) -> usize {
        if self.use_json_cost {
            json_escaped_len(text) + 2
        } else {
            text.len()
        }
    }

    /// Finalizes the collected output into a [`ToolOutput`] with matching [`ToolDetail::File`].
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::Model`] when the requested `offset` or first range starts past EOF.
    pub fn finish(
        self,
        shown_path: String,
        total_lines: usize,
        rev: Option<String>,
    ) -> Result<ToolOutput, ToolError> {
        match self.mode {
            ReadMode::Slice { start, .. } => {
                if total_lines > 0 && start > total_lines {
                    return Err(ToolError::model(format!(
                        "offset {start} is past the end of {shown_path}, which has {total_lines} lines"
                    )));
                }
                let mut result = json!({
                    "path": shown_path,
                    "content": self.content,
                    "first_line": start,
                    "last_line": self.slice_last,
                    "total_lines": total_lines,
                });
                if let Some(rev) = rev {
                    result["rev"] = json!(rev);
                }
                if self.slice_last < total_lines {
                    result["next_offset"] = json!(self.slice_last + 1);
                }
                let detail = ToolDetail::File {
                    path: shown_path,
                    start_line: (self.slice_last >= start).then_some(start as u64),
                    end_line: (self.slice_last >= start).then_some(self.slice_last as u64),
                };
                Ok(ToolOutput::json(result).with_detail(detail))
            }
            ReadMode::Tail(_) => {
                let first = self.tail_buf.front().map_or(1, |(n, _, _)| *n);
                let last = self.tail_buf.back().map_or(0, |(n, _, _)| *n);
                let mut content = String::new();
                for (_, line, _) in self.tail_buf {
                    content.push_str(&line);
                }
                let mut result = json!({
                    "path": shown_path,
                    "content": content,
                    "first_line": first,
                    "last_line": last,
                    "total_lines": total_lines,
                });
                if let Some(rev) = rev {
                    result["rev"] = json!(rev);
                }
                let detail = ToolDetail::File {
                    path: shown_path,
                    start_line: (last >= first).then_some(first as u64),
                    end_line: (last >= first).then_some(last as u64),
                };
                Ok(ToolOutput::json(result).with_detail(detail))
            }
            ReadMode::Ranges(requested) => {
                if total_lines > 0 && requested[0].0 > total_lines {
                    return Err(ToolError::model(format!(
                        "range start {} is past the end of {shown_path}, which has {total_lines} lines",
                        requested[0].0
                    )));
                }
                let mut result = json!({
                    "path": shown_path,
                    "content": self.content,
                    "ranges": self.emitted_ranges,
                    "total_lines": total_lines,
                    "truncated": self.cut_short,
                });
                if let Some(rev) = rev {
                    result["rev"] = json!(rev);
                }
                let first = self.emitted_ranges.first().map(|r| r[0] as u64);
                let last = self.emitted_ranges.last().map(|r| r[1] as u64);
                let detail = ToolDetail::File {
                    path: shown_path,
                    start_line: first,
                    end_line: last,
                };
                Ok(ToolOutput::json(result).with_detail(detail))
            }
            ReadMode::Outline => {
                let mut result = json!({
                    "path": shown_path,
                    "content": self.content,
                    "outline": true,
                    "symbols": self.symbols,
                    "total_lines": total_lines,
                    "truncated": self.cut_short,
                });
                if let Some(rev) = rev {
                    result["rev"] = json!(rev);
                }
                let detail = ToolDetail::File {
                    path: shown_path,
                    start_line: (total_lines > 0).then_some(1),
                    end_line: (total_lines > 0).then_some(total_lines as u64),
                };
                Ok(ToolOutput::json(result).with_detail(detail))
            }
        }
    }
}

fn clamp_line(line: &str, max_chars: usize) -> Cow<'_, str> {
    if line.chars().count() > max_chars {
        let kept: String = line.chars().take(max_chars).collect();
        Cow::Owned(format!("{kept}… [line cut at {max_chars} characters]"))
    } else {
        Cow::Borrowed(line)
    }
}

/// One 1-based inclusive line-range replacement in a document.
#[derive(Clone, Debug, Deserialize, schemars::JsonSchema)]
pub struct LineReplacement {
    /// 1-based start line (inclusive).
    pub start_line: usize,
    /// 1-based end line (inclusive); defaults to `start_line`.
    #[serde(default)]
    pub end_line: Option<usize>,
    /// Replacement text (empty string deletes the line range). Omit `line<TAB>` prefixes.
    pub new_string: String,
}

/// Returns `(start, end)` byte offsets for every line in `text` (including trailing newlines).
pub fn line_byte_spans(text: &str) -> Vec<(usize, usize)> {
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

/// Replaces the 1-based inclusive range `start_line..=end_line` in `text`, returning the
/// updated document and the replaced byte span.
///
/// # Errors
///
/// Returns [`ToolError::Model`] when the document is empty, line numbers are out of bounds,
/// or the replacement would not change the document.
pub fn apply_line_range(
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

/// Applies multiple non-overlapping 1-based line-range edits against `text` in a single pass,
/// returning the updated document and the sorted replaced byte spans.
///
/// # Errors
///
/// Returns [`ToolError::Model`] when `edits` is empty, `text` is empty, any range is out of
/// bounds or a no-op, or two ranges overlap.
pub fn apply_line_ranges(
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_line_takes_the_line_endings_of_the_file() {
        let edit = |text: &str| {
            replace_text_crlf(text, "two", "two\nmore", false)
                .unwrap()
                .0
        };
        assert_eq!(edit("one\r\ntwo\r\n"), "one\r\ntwo\r\nmore\r\n");
        assert_eq!(edit("one\ntwo\n"), "one\ntwo\nmore\n");
        assert_eq!(edit("one\r\ntwo\n"), "one\r\ntwo\nmore\n");
        assert_eq!(edit("two"), "two\nmore");
    }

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

    #[test]
    fn validate_read_mode_merges_ranges_and_rejects_conflicts() {
        assert!(validate_read_mode(Some(1), None, None, None, true, 2000).is_err());
        assert!(validate_read_mode(None, None, Some(0), None, false, 2000).is_err());
        assert!(validate_read_mode(Some(1), None, Some(5), None, false, 2000).is_err());
        assert!(validate_read_mode(None, None, Some(5), None, true, 2000).is_err());
        assert_eq!(
            validate_read_mode(None, None, Some(10), None, false, 2000).unwrap(),
            ReadMode::Tail(10)
        );
        assert!(
            validate_read_mode(
                None,
                None,
                None,
                Some(&[LineRange {
                    start_line: 1,
                    end_line: Some(2),
                }]),
                true,
                2000,
            )
            .is_err()
        );
        assert!(
            validate_read_mode(
                Some(5),
                None,
                None,
                Some(&[LineRange {
                    start_line: 1,
                    end_line: Some(2),
                }]),
                false,
                2000,
            )
            .is_err()
        );
        let merged = validate_read_mode(
            None,
            None,
            None,
            Some(&[
                LineRange {
                    start_line: 10,
                    end_line: Some(15),
                },
                LineRange {
                    start_line: 2,
                    end_line: Some(4),
                },
                LineRange {
                    start_line: 5,
                    end_line: Some(6),
                },
                LineRange {
                    start_line: 12,
                    end_line: Some(20),
                },
            ]),
            false,
            2000,
        )
        .unwrap();
        assert_eq!(merged, ReadMode::Ranges(vec![(2, 6), (10, 20)]));
    }

    #[test]
    fn outline_scanner_extracts_symbols_across_languages() {
        let mut rs = OutlineScanner::for_path("src/server.rs");
        let rs_lines = [
            "use std::io;",
            "pub struct Server {",
            "    port: u16,",
            "}",
            "impl Server {",
            "    pub async fn run(&self) -> io::Result<()> {",
            "        let x = 1;",
            "        Ok(())",
            "    }",
            "}",
        ];
        let rs_hits: Vec<(usize, String)> = rs_lines
            .iter()
            .enumerate()
            .filter_map(|(i, l)| rs.inspect_line(l).map(|s| (i + 1, s)))
            .collect();
        assert_eq!(
            rs_hits,
            vec![
                (2, "pub struct Server {".into()),
                (5, "impl Server {".into()),
                (6, "  pub async fn run(&self) -> io::Result<()> {".into()),
            ]
        );

        let mut md = OutlineScanner::for_path("notes/plan.md");
        let md_lines = [
            "# Top",
            "body text",
            "```bash",
            "# not a heading inside fence",
            "```",
            "## Section Two",
        ];
        let md_hits: Vec<(usize, String)> = md_lines
            .iter()
            .enumerate()
            .filter_map(|(i, l)| md.inspect_line(l).map(|s| (i + 1, s)))
            .collect();
        assert_eq!(
            md_hits,
            vec![(1, "# Top".into()), (6, "## Section Two".into())]
        );

        let mut py = OutlineScanner::for_path("app.py");
        let py_lines = [
            "class Worker:",
            "    \"\"\"",
            "    def fake_inside_docstring():",
            "    \"\"\"",
            "    async def run(self):",
            "        return 1",
        ];
        let py_hits: Vec<(usize, String)> = py_lines
            .iter()
            .enumerate()
            .filter_map(|(i, l)| py.inspect_line(l).map(|s| (i + 1, s)))
            .collect();
        assert_eq!(
            py_hits,
            vec![
                (1, "class Worker:".into()),
                (5, "  async def run(self):".into()),
            ]
        );
    }
}
