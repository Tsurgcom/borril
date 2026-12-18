use super::paths::Project;
pub(crate) use crate::filetools::looks_binary;
use crate::filetools::{
    self, ListCollector, MAX_LIST_ENTRIES, ReplaceError, SNIFF_BYTES, TextReadOptions,
};
use borril_runtime::{ToolDetail, ToolError, ToolOutput};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

pub(crate) const DEFAULT_READ_LINES: usize = 2000;
pub(crate) const MAX_READ_BYTES: usize = 16 * 1024;
const MAX_LINE_CHARS: usize = 2000;
const MAX_EDIT_BYTES: u64 = 16 * 1024 * 1024;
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
    if secret {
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
    let is_secret = secret(path);
    let name = path.to_string_lossy();
    let mut line_masker = borril_kernel::LineMasker::for_file(&name, is_secret);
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
    let reader = BufReader::new(std::io::Cursor::new(head).chain(file));
    let mut content = String::new();
    let mut total = 0usize;
    let mut last = start.saturating_sub(1);
    let mut cut_short = false;
    let mut used = 0usize;
    for line in reader.split(b'\n') {
        let line = line.map_err(|e| io_error(project, path, e))?;
        total += 1;
        let text = String::from_utf8_lossy(&line);
        let text = text.strip_suffix('\r').unwrap_or(&text);
        let masked = if total < start || (total < end && !cut_short) {
            line_masker.mask_line(&replace_known(text, known))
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
    if total > 0 && start > total {
        return Err(ToolError::model(format!(
            "offset {start} is past the end of {}, which has {total} lines",
            project.show(path)
        )));
    }
    let mut result = json!({
        "path": project.show(path),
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
    let before = match std::fs::metadata(&resolved.real) {
        Ok(_) => Some(read_text(project, &resolved.real)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(io_error(project, &resolved.real, e)),
    };
    let mask = masker(&resolved.real, secret(&resolved.real));
    if let Some(old) = before.as_deref() {
        check_masked_write(&shown, old, content, mask, known)?;
    }
    let created = write_atomically(project, &resolved.real, content)?;
    let result = json!({
        "path": shown,
        "bytes_written": content.len(),
        "created": created,
    });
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

/// One exact replacement in a file.
#[derive(Clone, Debug, Deserialize, schemars::JsonSchema)]
pub(crate) struct Replacement {
    /// The exact text to replace, including whitespace and indentation. It must occur exactly
    /// once in the file unless `replace_all` is true.
    pub(crate) old_string: String,
    /// The text to put in its place. It must differ from `old_string`.
    pub(crate) new_string: String,
    /// Replace every occurrence instead of exactly one. Defaults to false.
    #[serde(default)]
    pub(crate) replace_all: bool,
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
    match filetools::replace_text(text, &edit.old_string, &edit.new_string, edit.replace_all) {
        Ok(result) => Ok(result),
        Err(ReplaceError::NotFound) if edit.old_string.contains(borril_kernel::MASK) => {
            Err(ToolError::model(format!(
                "{label}old_string was not found in {shown}. {MASKED_WRITE}"
            )))
        }
        Err(ReplaceError::NotFound) => {
            let hint = near_match_hint(text, &edit.old_string);
            Err(ToolError::model(format!(
                "{label}old_string was not found in {shown}.{hint} Read the target lines and copy \
                 the text verbatim, including whitespace and indentation."
            )))
        }
        Err(ReplaceError::Multiple(n)) => Err(ToolError::model(format!(
            "{label}old_string occurs {n} times in {shown}. Include more surrounding text so \
             it matches once, or set replace_all to replace every occurrence."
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
    let (updated, replaced) = apply(&text, edit, &shown, None)?;
    let mask = masker(&resolved.real, secret(&resolved.real));
    check_masked_write(&shown, &text, &updated, mask, known)?;
    write_atomically(project, &resolved.real, &updated)?;
    let result = json!({ "path": shown, "replacements": replaced });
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
    let mask = masker(&resolved.real, secret(&resolved.real));
    check_masked_write(&shown, &original, &text, mask, known)
        .map_err(|e| ToolError::model(format!("{e} No edit was made: the file is unchanged.")))?;
    write_atomically(project, &resolved.real, &text)?;
    let result = json!({ "path": shown, "edits": edits.len(), "replacements": replaced });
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
    let walker = super::search::walker(base)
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

    #[test]
    fn an_edit_needs_a_unique_match_unless_it_replaces_all() {
        let text = "a b a";
        assert!(apply(text, &rep("a", "x", false), "f", None).is_err());
        assert_eq!(
            apply(text, &rep("a", "x", true), "f", None).unwrap(),
            ("x b x".to_string(), 2)
        );
        assert_eq!(
            apply(text, &rep("b", "y", false), "f", None).unwrap(),
            ("a y a".to_string(), 1)
        );
        assert!(apply(text, &rep("z", "y", false), "f", None).is_err());
        assert!(apply(text, &rep("", "y", false), "f", None).is_err());
        assert!(apply(text, &rep("b", "b", false), "f", None).is_err());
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
    fn writing_an_existing_file_that_cannot_be_read_as_text_is_refused() {
        let (root, project) = temp_project("unreadable");
        let secret = |_: &Path| false;
        let invalid = root.join("invalid.txt");
        let invalid_bytes = b"value = \xff\xfe\n";
        std::fs::write(&invalid, invalid_bytes).unwrap();
        let err = write(&project, "invalid.txt", "replacement\n", &secret, &[]).unwrap_err();
        assert!(
            matches!(err, ToolError::Model(ref msg) if msg.contains("UTF-8")),
            "{err:?}"
        );
        assert_eq!(std::fs::read(&invalid).unwrap(), invalid_bytes);
        let binary = root.join("binary.dat");
        let binary_bytes = b"header\0payload";
        std::fs::write(&binary, binary_bytes).unwrap();
        let err = write(&project, "binary.dat", "replacement\n", &secret, &[]).unwrap_err();
        assert!(
            matches!(err, ToolError::Model(ref msg) if msg.contains("binary")),
            "{err:?}"
        );
        assert_eq!(std::fs::read(&binary).unwrap(), binary_bytes);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn writing_an_oversized_existing_file_is_refused() {
        let (root, project) = temp_project("oversized");
        let path = root.join("big.txt");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(MAX_EDIT_BYTES + 1).unwrap();
        let secret = |_: &Path| false;
        let err = write(&project, "big.txt", "replacement\n", &secret, &[]).unwrap_err();
        assert!(
            matches!(err, ToolError::Model(ref msg) if msg.contains("larger than")),
            "{err:?}"
        );
        assert_eq!(std::fs::metadata(&path).unwrap().len(), MAX_EDIT_BYTES + 1);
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
        let err = apply(
            text,
            &rep("  let alpha = 1;\n  let beta = 2;", "let gamma = 3;", false),
            "src/main.rs",
            None,
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("lines 2-3"), "{msg}");
        assert!(msg.contains("trimming whitespace"), "{msg}");

        let anchor_err = apply(
            text,
            &rep("let beta = 2;\nlet missing_line = 99;", "let x = 0;", false),
            "src/main.rs",
            None,
        )
        .unwrap_err();
        let anchor_msg = anchor_err.to_string();
        assert!(anchor_msg.contains("line 3"), "{anchor_msg}");
    }
}
