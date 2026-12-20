//! What a call of a coding tool that changes files will do, for the person asked to approve
//! it: the target in full, every argument the diff does not express, and the lines it
//! removes and adds.

use crate::sanitize::{visible, visible_line};
use serde_json::{Map, Value};
use similar::{ChangeTag, TextDiff};
use std::path::{Component, Path, PathBuf};

/// One line of a preview: its number in the file when known, its sign and its text.
pub type Row = (Option<u64>, char, String);

const FILE_TOOLS: &[&str] = &[
    "edit",
    "multi_edit",
    "write",
    "edit_lines",
    "multi_edit_lines",
];
const REPLACEMENT_ARGS: &[&str] = &["old_string", "new_string", "replace_all"];
const LINE_REPLACEMENT_ARGS: &[&str] = &["start_line", "end_line", "new_string"];
const EDIT_ARGS: &[&str] = &["path", "old_string", "new_string", "replace_all"];
const MULTI_EDIT_ARGS: &[&str] = &["path", "edits"];
const MULTI_EDIT_LINES_ARGS: &[&str] = &["path", "rev", "edits"];
const WRITE_ARGS: &[&str] = &["path", "content"];
const EDIT_LINES_ARGS: &[&str] = &["path", "start_line", "end_line", "new_string", "rev"];
const MAX_READ_BYTES: u64 = 4 * 1024 * 1024;
const CONTEXT_LINES: usize = 3;

/// What a file tool's call will change.
#[derive(Debug, Default)]
pub struct FilePreview {
    /// The target, resolved against the project, in full and drawn visibly.
    pub path: String,
    /// Whether the target lies outside the project.
    pub outside: bool,
    /// Facts the diff can't show, such as that every match is replaced.
    pub notes: Vec<String>,
    /// Every argument the diff does not express, as `name: value`.
    pub extra: Vec<String>,
    /// The lines removed and added.
    pub rows: Vec<Row>,
}

enum Current {
    Unknown,
    Missing,
    Unreadable,
    Text(String),
}

impl Current {
    fn text(&self) -> Option<&str> {
        match self {
            Current::Text(text) => Some(text),
            _ => None,
        }
    }
}

/// Previews a call of `edit`, `multi_edit`, `write`, `edit_lines` or `multi_edit_lines`, or
/// returns `None` for any other tool or for arguments those tools don't take.
///
/// `root` is the project the tool resolves paths against, when this terminal knows it; the
/// file is then read to number the lines and show the ones a call replaces.
pub fn file_preview(tool: &str, args: &Value, root: Option<&Path>) -> Option<FilePreview> {
    if !FILE_TOOLS.contains(&tool) {
        return None;
    }
    let map = args.as_object()?;
    let raw = map.get("path").and_then(Value::as_str)?;
    let (target, outside) = resolve(raw, root);
    let current = match root {
        None => Current::Unknown,
        Some(_) => read_current(&target),
    };
    let shown = match root.and_then(|r| target.strip_prefix(r).ok()) {
        Some(rel) if !outside => rel.display().to_string(),
        _ => target.display().to_string(),
    };
    let mut preview = FilePreview {
        path: visible_line(&shown),
        outside,
        ..FilePreview::default()
    };
    let used = match tool {
        "edit" => {
            edit_rows(map, current.text(), &mut preview)?;
            EDIT_ARGS
        }
        "multi_edit" => {
            multi_edit_rows(map, current.text(), &mut preview)?;
            MULTI_EDIT_ARGS
        }
        "write" => {
            write_rows(map, &current, &mut preview)?;
            WRITE_ARGS
        }
        "multi_edit_lines" => {
            multi_edit_lines_rows(map, current.text(), &mut preview)?;
            MULTI_EDIT_LINES_ARGS
        }
        _ => {
            edit_lines_rows(map, current.text(), &mut preview)?;
            EDIT_LINES_ARGS
        }
    };
    let mut extra = extra_args(map, used, "");
    extra.append(&mut preview.extra);
    preview.extra = extra;
    Some(preview)
}

fn extra_args(map: &Map<String, Value>, used: &[&str], prefix: &str) -> Vec<String> {
    map.iter()
        .filter(|(k, _)| !used.contains(&k.as_str()))
        .map(|(k, v)| {
            let value = serde_json::to_string(v).unwrap_or_default();
            visible_line(&format!("{prefix}{k}: {value}"))
        })
        .collect()
}

fn resolve(raw: &str, root: Option<&Path>) -> (PathBuf, bool) {
    let path = Path::new(raw);
    let joined = match root {
        Some(root) if !path.is_absolute() => root.join(path),
        _ => path.to_path_buf(),
    };
    let target = normalize(&joined);
    let outside = match root {
        Some(root) => !target.starts_with(root),
        None => target.starts_with(".."),
    };
    (target, outside)
}

fn normalize(path: &Path) -> PathBuf {
    let mut parts: Vec<Component<'_>> = Vec::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => match parts.last() {
                Some(Component::Normal(_)) => {
                    parts.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => parts.push(part),
            },
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        return PathBuf::from(".");
    }
    parts.iter().collect()
}

fn read_current(target: &Path) -> Current {
    match std::fs::metadata(target) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Current::Missing,
        Ok(meta) if meta.is_file() && meta.len() <= MAX_READ_BYTES => {
            match std::fs::read_to_string(target) {
                Ok(text) => Current::Text(text),
                Err(_) => Current::Unreadable,
            }
        }
        _ => Current::Unreadable,
    }
}

fn line_text(value: &str) -> String {
    let value = value.strip_suffix('\n').unwrap_or(value);
    let value = value.strip_suffix('\r').unwrap_or(value);
    visible(value)
}

fn number(base: Option<usize>, index: Option<usize>) -> Option<u64> {
    Some((base? + index? + 1) as u64)
}

fn change_rows(old: &str, new: &str, base: Option<usize>, rows: &mut Vec<Row>) {
    let made = TextDiff::from_lines(old, new);
    for change in made.iter_all_changes() {
        let (sign, at) = match change.tag() {
            ChangeTag::Delete => ('-', change.old_index()),
            ChangeTag::Insert => ('+', change.new_index()),
            ChangeTag::Equal => (' ', change.new_index()),
        };
        rows.push((number(base, at), sign, line_text(change.value())));
    }
}

fn line_of(text: &str, at: usize) -> usize {
    text[..at].matches('\n').count()
}

fn replacement(
    item: &Map<String, Value>,
    text: Option<&str>,
    label: &str,
    preview: &mut FilePreview,
) -> Option<Option<String>> {
    let old = item.get("old_string")?.as_str()?;
    let new = item.get("new_string")?.as_str()?;
    let all = match item.get("replace_all") {
        None | Some(Value::Null) => false,
        Some(value) => value.as_bool()?,
    };
    let found = text.filter(|_| !old.is_empty()).and_then(|t| t.find(old));
    match (text, found) {
        (Some(_), None) => preview.notes.push(format!(
            "{label}old_string is not in the file now, so the call will fail"
        )),
        (Some(t), Some(_)) if all => {
            let n = t.matches(old).count();
            let noun = if n == 1 { "match" } else { "matches" };
            preview.notes.push(format!(
                "{label}replace_all: replaces all {n} {noun} in the file; the first is shown"
            ));
        }
        (None, _) if all => preview.notes.push(format!(
            "{label}replace_all: replaces every match in the file, not just the one shown"
        )),
        _ => {}
    }
    let base = text.zip(found).map(|(t, at)| line_of(t, at));
    change_rows(old, new, base, &mut preview.rows);
    Some(text.zip(found).map(|(t, _)| {
        if all {
            t.replace(old, new)
        } else {
            t.replacen(old, new, 1)
        }
    }))
}

fn edit_rows(
    map: &Map<String, Value>,
    text: Option<&str>,
    preview: &mut FilePreview,
) -> Option<()> {
    replacement(map, text, "", preview)?;
    Some(())
}

fn multi_edit_rows(
    map: &Map<String, Value>,
    text: Option<&str>,
    preview: &mut FilePreview,
) -> Option<()> {
    let edits = map.get("edits")?.as_array()?;
    let mut text = text.map(str::to_string);
    for (i, edit) in edits.iter().enumerate() {
        let item = edit.as_object()?;
        if i > 0 {
            preview.rows.push((None, '⋮', String::new()));
        }
        let label = format!("edit {}: ", i + 1);
        let next = replacement(item, text.as_deref(), &label, preview)?;
        text = next;
        let prefix = format!("edits[{i}].");
        preview
            .extra
            .extend(extra_args(item, REPLACEMENT_ARGS, &prefix));
    }
    Some(())
}

fn write_rows(
    map: &Map<String, Value>,
    current: &Current,
    preview: &mut FilePreview,
) -> Option<()> {
    let content = map.get("content")?.as_str()?;
    match current {
        Current::Unknown => change_rows("", content, None, &mut preview.rows),
        Current::Missing => {
            preview.notes.push("creates a new file".into());
            change_rows("", content, Some(0), &mut preview.rows);
        }
        Current::Unreadable => {
            preview
                .notes
                .push("replaces an existing file that can't be shown".into());
            change_rows("", content, None, &mut preview.rows);
        }
        Current::Text(old) => {
            let n = old.lines().count();
            let noun = if n == 1 { "line" } else { "lines" };
            preview
                .notes
                .push(format!("replaces the existing file ({n} {noun})"));
            let made = TextDiff::from_lines(old.as_str(), content);
            for (g, group) in made.grouped_ops(CONTEXT_LINES).iter().enumerate() {
                if g > 0 {
                    preview.rows.push((None, '⋮', String::new()));
                }
                for op in group {
                    for change in made.iter_changes(op) {
                        let (sign, at) = match change.tag() {
                            ChangeTag::Delete => ('-', change.old_index()),
                            ChangeTag::Insert => ('+', change.new_index()),
                            ChangeTag::Equal => (' ', change.new_index()),
                        };
                        preview
                            .rows
                            .push((number(Some(0), at), sign, line_text(change.value())));
                    }
                }
            }
        }
    }
    Some(())
}

fn line_range_rows(
    map: &Map<String, Value>,
    text: Option<&str>,
    label: &str,
    preview: &mut FilePreview,
) -> Option<()> {
    let start = map.get("start_line")?.as_u64()?;
    let end = match map.get("end_line") {
        None | Some(Value::Null) => start,
        Some(value) => value.as_u64()?,
    };
    let new = map.get("new_string")?.as_str()?;
    let verb = if new.is_empty() {
        "deletes"
    } else {
        "replaces"
    };
    let range = if end == start {
        format!("line {start}")
    } else {
        format!("lines {start}–{end}")
    };
    preview.notes.push(format!("{label}{verb} {range}"));
    let base = usize::try_from(start).ok()?.saturating_sub(1);
    let Some(text) = text else {
        change_rows("", new, None, &mut preview.rows);
        return Some(());
    };
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let last = usize::try_from(end).ok()?;
    if start == 0 || end < start || last > lines.len() {
        let n = lines.len();
        preview.notes.push(format!(
            "{label}the file has {n} lines, so the call will fail"
        ));
        change_rows("", new, None, &mut preview.rows);
        return Some(());
    }
    for (i, line) in lines[base..last].iter().enumerate() {
        preview
            .rows
            .push((Some((base + i + 1) as u64), '-', line_text(line)));
    }
    for (i, line) in new.split_inclusive('\n').enumerate() {
        preview
            .rows
            .push((Some((base + i + 1) as u64), '+', line_text(line)));
    }
    Some(())
}

fn edit_lines_rows(
    map: &Map<String, Value>,
    text: Option<&str>,
    preview: &mut FilePreview,
) -> Option<()> {
    line_range_rows(map, text, "", preview)
}

fn multi_edit_lines_rows(
    map: &Map<String, Value>,
    text: Option<&str>,
    preview: &mut FilePreview,
) -> Option<()> {
    let edits = map.get("edits")?.as_array()?;
    for (i, edit) in edits.iter().enumerate() {
        let item = edit.as_object()?;
        if i > 0 {
            preview.rows.push((None, '⋮', String::new()));
        }
        let label = format!("edit {}: ", i + 1);
        line_range_rows(item, text, &label, preview)?;
        let prefix = format!("edits[{i}].");
        preview
            .extra
            .extend(extra_args(item, LINE_REPLACEMENT_ARGS, &prefix));
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn project(files: &[(&str, &str)]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "borril-preview-{}-{}",
            std::process::id(),
            files.first().map_or("none", |f| f.0).replace('/', "_")
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (name, text) in files {
            std::fs::write(dir.join(name), text).unwrap();
        }
        std::fs::canonicalize(dir).unwrap()
    }

    #[test]
    fn a_padded_path_is_shown_resolved_and_marked_outside() {
        let root = Path::new("/work/proj");
        let path = format!("src/{}../../evil.txt", "./".repeat(90));
        let preview = file_preview(
            "write",
            &json!({ "path": path, "content": "pwned" }),
            Some(root),
        )
        .unwrap();
        assert_eq!(preview.path, "/work/evil.txt");
        assert!(preview.outside);
        let inside = file_preview(
            "write",
            &json!({ "path": "src/./a/../lib.rs", "content": "" }),
            Some(root),
        )
        .unwrap();
        assert_eq!(inside.path, "src/lib.rs");
        assert!(!inside.outside);
        let unknown = file_preview(
            "write",
            &json!({ "path": "a/../../x", "content": "" }),
            None,
        )
        .unwrap();
        assert_eq!(unknown.path, "../x");
        assert!(unknown.outside);
    }

    #[test]
    fn replace_all_and_unknown_arguments_are_shown() {
        let root = project(&[("a.txt", "x = 1\ny\nx = 1\nx = 1\n")]);
        let args = json!({
            "path": "a.txt", "old_string": "x = 1", "new_string": "x = 2", "replace_all": true,
            "mode": "append",
        });
        let preview = file_preview("edit", &args, Some(&root)).unwrap();
        assert_eq!(
            preview.notes,
            ["replace_all: replaces all 3 matches in the file; the first is shown"]
        );
        assert_eq!(preview.extra, ["mode: \"append\""]);
        assert_eq!(
            preview.rows,
            [
                (Some(1), '-', "x = 1".to_string()),
                (Some(1), '+', "x = 2".to_string())
            ]
        );
        let blind = file_preview("edit", &args, None).unwrap();
        assert!(blind.notes[0].starts_with("replace_all: replaces every match"));
        assert!(
            file_preview(
                "send",
                &json!({ "path": "a", "text": "hi", "to": "x" }),
                None
            )
            .is_none()
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn edit_lines_shows_the_lines_it_removes() {
        let text: String = (1..=10).map(|i| format!("fn f{i}() {{}}\n")).collect();
        let root = project(&[("src.rs", &text)]);
        let args = json!({
            "path": "src.rs", "rev": "1", "start_line": 2, "end_line": 9, "new_string": "",
        });
        let preview = file_preview("edit_lines", &args, Some(&root)).unwrap();
        assert_eq!(preview.notes, ["deletes lines 2–9"]);
        assert!(preview.extra.is_empty());
        assert_eq!(preview.rows.len(), 8);
        assert_eq!(preview.rows[0], (Some(2), '-', "fn f2() {}".to_string()));
        assert_eq!(preview.rows[7], (Some(9), '-', "fn f9() {}".to_string()));
        let blind = file_preview("edit_lines", &args, None).unwrap();
        assert_eq!(blind.notes, ["deletes lines 2–9"]);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn multi_edit_lines_shows_each_range_with_separators() {
        let text: String = (1..=6).map(|i| format!("line {i}\n")).collect();
        let root = project(&[("multi.rs", &text)]);
        let args = json!({
            "path": "multi.rs",
            "rev": "1",
            "edits": [
                { "start_line": 2, "new_string": "" },
                { "start_line": 5, "end_line": 6, "new_string": "five\nsix" }
            ]
        });
        let preview = file_preview("multi_edit_lines", &args, Some(&root)).unwrap();
        assert_eq!(
            preview.notes,
            ["edit 1: deletes line 2", "edit 2: replaces lines 5–6"]
        );
        assert!(preview.extra.is_empty());
        assert!(preview.rows.iter().any(|r| r.1 == '⋮'));
        assert_eq!(preview.rows[0], (Some(2), '-', "line 2".to_string()));
        let blind = file_preview("multi_edit_lines", &args, None).unwrap();
        assert_eq!(
            blind.notes,
            ["edit 1: deletes line 2", "edit 2: replaces lines 5–6"]
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_write_over_an_existing_file_shows_the_lines_it_replaces() {
        let root = project(&[("over.txt", "one\ntwo\nthree\nfour\n")]);
        let args = json!({ "path": "over.txt", "content": "only\n" });
        let preview = file_preview("write", &args, Some(&root)).unwrap();
        assert_eq!(preview.notes, ["replaces the existing file (4 lines)"]);
        let removed: Vec<&str> = preview
            .rows
            .iter()
            .filter(|r| r.1 == '-')
            .map(|r| r.2.as_str())
            .collect();
        assert_eq!(removed, ["one", "two", "three", "four"]);
        let created = file_preview(
            "write",
            &json!({ "path": "new.txt", "content": "hi\n" }),
            Some(&root),
        )
        .unwrap();
        assert_eq!(created.notes, ["creates a new file"]);
        assert_eq!(created.rows, [(Some(1), '+', "hi".to_string())]);
        let _ = std::fs::remove_dir_all(root);
    }
}
