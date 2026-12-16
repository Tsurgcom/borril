use super::paths::Project;
use borril_runtime::ToolError;
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;

pub(crate) const DEFAULT_READ_LINES: usize = 2000;
pub(crate) const MAX_READ_BYTES: usize = 16 * 1024;
const MAX_LINE_CHARS: usize = 2000;
const SNIFF_BYTES: usize = 8192;
const MAX_EDIT_BYTES: u64 = 16 * 1024 * 1024;
pub(crate) const MAX_ENTRIES: usize = 1000;

fn io_error(project: &Project, path: &Path, err: std::io::Error) -> ToolError {
    ToolError::model(format!("{}: {err}", project.show(path)))
}

pub(crate) fn looks_binary(bytes: &[u8]) -> bool {
    bytes[..bytes.len().min(SNIFF_BYTES)].contains(&0)
}

pub(crate) fn read(
    project: &Project,
    raw: &str,
    offset: Option<usize>,
    limit: Option<usize>,
) -> Result<Value, ToolError> {
    let resolved = project.resolve(raw)?;
    let path = &resolved.real;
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
    let reader = BufReader::new(std::io::Cursor::new(head).chain(file));
    let mut content = String::new();
    let mut total = 0usize;
    let mut last = start.saturating_sub(1);
    let mut cut_short = false;
    let mut used = 0usize;
    for line in reader.split(b'\n') {
        let line = line.map_err(|e| io_error(project, path, e))?;
        total += 1;
        if total < start || total >= start + limit || cut_short {
            continue;
        }
        let text = String::from_utf8_lossy(&line);
        let text = text.strip_suffix('\r').unwrap_or(&text);
        let shown: String = if text.chars().count() > MAX_LINE_CHARS {
            let kept: String = text.chars().take(MAX_LINE_CHARS).collect();
            format!("{kept}… [line cut at {MAX_LINE_CHARS} characters]")
        } else {
            text.to_string()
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
    Ok(result)
}

fn read_text(project: &Project, path: &Path) -> Result<String, ToolError> {
    let meta = std::fs::metadata(path).map_err(|e| io_error(project, path, e))?;
    if !meta.is_file() {
        return Err(ToolError::model(format!(
            "{} is not a regular file",
            project.show(path)
        )));
    }
    if meta.len() > MAX_EDIT_BYTES {
        return Err(ToolError::model(format!(
            "{} is larger than {} MiB; change it with bash instead",
            project.show(path),
            MAX_EDIT_BYTES >> 20
        )));
    }
    let bytes = std::fs::read(path).map_err(|e| io_error(project, path, e))?;
    if looks_binary(&bytes) {
        return Err(ToolError::model(format!(
            "{} is a binary file; it can't be edited as text",
            project.show(path)
        )));
    }
    String::from_utf8(bytes)
        .map_err(|_| ToolError::model(format!("{} is not UTF-8 text", project.show(path))))
}

fn write_atomically(project: &Project, path: &Path, content: &str) -> Result<bool, ToolError> {
    let existed = path.exists();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| io_error(project, parent, e))?;
    }
    let parent = path.parent().unwrap_or(Path::new("/"));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temp = parent.join(format!(".{name}.borril-{}.tmp", std::process::id()));
    let result = (|| {
        let mut file = std::fs::File::create(&temp)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        if let Ok(meta) = std::fs::metadata(path) {
            std::fs::set_permissions(&temp, meta.permissions())?;
        }
        std::fs::rename(&temp, path)
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_file(&temp);
        return Err(io_error(project, path, e));
    }
    Ok(!existed)
}

pub(crate) fn write(project: &Project, raw: &str, content: &str) -> Result<Value, ToolError> {
    let resolved = project.resolve_for_write(raw)?;
    if resolved.real.is_dir() {
        return Err(ToolError::model(format!(
            "{} is a directory",
            project.show(&resolved.real)
        )));
    }
    let created = write_atomically(project, &resolved.real, content)?;
    Ok(json!({
        "path": project.show(&resolved.real),
        "bytes_written": content.len(),
        "created": created,
    }))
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
    let count = text.matches(&edit.old_string).count();
    match count {
        0 => Err(ToolError::model(format!(
            "{label}old_string was not found in {shown}. Read the file again and copy the \
             text exactly, including whitespace."
        ))),
        1 => Ok((text.replacen(&edit.old_string, &edit.new_string, 1), 1)),
        n if edit.replace_all => Ok((text.replace(&edit.old_string, &edit.new_string), n)),
        n => Err(ToolError::model(format!(
            "{label}old_string occurs {n} times in {shown}. Include more surrounding text so \
             it matches once, or set replace_all to replace every occurrence."
        ))),
    }
}

pub(crate) fn edit(project: &Project, raw: &str, edit: &Replacement) -> Result<Value, ToolError> {
    let resolved = project.resolve_for_write(raw)?;
    let shown = project.show(&resolved.real);
    let text = read_text(project, &resolved.real)?;
    let (updated, replaced) = apply(&text, edit, &shown, None)?;
    write_atomically(project, &resolved.real, &updated)?;
    Ok(json!({ "path": shown, "replacements": replaced }))
}

pub(crate) fn multi_edit(
    project: &Project,
    raw: &str,
    edits: &[Replacement],
) -> Result<Value, ToolError> {
    if edits.is_empty() {
        return Err(ToolError::model("edits is empty; give at least one edit"));
    }
    let resolved = project.resolve_for_write(raw)?;
    let shown = project.show(&resolved.real);
    let mut text = read_text(project, &resolved.real)?;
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
    write_atomically(project, &resolved.real, &text)?;
    Ok(json!({ "path": shown, "edits": edits.len(), "replacements": replaced }))
}

pub(crate) fn list(project: &Project, raw: &str, depth: usize) -> Result<Value, ToolError> {
    let resolved = project.resolve(raw)?;
    let base = &resolved.real;
    if !base.is_dir() {
        return Err(ToolError::model(format!(
            "{} is not a directory",
            project.show(base)
        )));
    }
    let mut entries = Vec::new();
    let mut truncated = false;
    let walker = super::search::walker(base)
        .max_depth(Some(depth.max(1)))
        .sort_by_file_path(|a, b| a.cmp(b))
        .build();
    for entry in walker {
        let Ok(entry) = entry else { continue };
        if entry.depth() == 0 {
            continue;
        }
        if entries.len() >= MAX_ENTRIES {
            truncated = true;
            break;
        }
        let rel = entry
            .path()
            .strip_prefix(base)
            .unwrap_or(entry.path())
            .display()
            .to_string();
        let kind = entry.file_type();
        entries.push(match kind {
            Some(k) if k.is_symlink() => format!("{rel}@"),
            Some(k) if k.is_dir() => format!("{rel}/"),
            _ => rel,
        });
    }
    Ok(json!({ "path": project.show(base), "entries": entries, "truncated": truncated }))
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
    fn binary_files_are_recognised_by_a_nul_byte() {
        assert!(looks_binary(b"\x7fELF\0\0"));
        assert!(!looks_binary("plain text é".as_bytes()));
    }
}
