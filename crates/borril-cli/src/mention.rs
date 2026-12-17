//! `@` file mentions: completing project paths and attaching the files a message names.
//!
//! A mentioned text file is attached as a text part that wraps its contents in a
//! `<file path="…">` element, and an image as an image part. Text parts reach every model
//! provider, and keeping the contents out of the message keeps the message as the user typed
//! it in the history, while the attachment still travels with it.

use base64::Engine;
use borril_kernel::ContentPart;
use std::path::{Path, PathBuf};

/// The most files the completion menu indexes.
pub const MAX_FILES: usize = 20_000;
/// The largest text file a mention attaches.
pub const MAX_TEXT_BYTES: u64 = 256 * 1024;
/// The largest image a mention attaches.
pub const MAX_IMAGE_BYTES: u64 = 5 * 1024 * 1024;
/// The most a message's attachments may add up to, well under the wire's frame limit.
pub const MAX_TOTAL_BYTES: u64 = 8 * 1024 * 1024;

const IMAGES: &[(&str, &str)] = &[
    ("png", "image/png"),
    ("jpg", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("gif", "image/gif"),
    ("webp", "image/webp"),
];

fn masked(path: &Path, text: &str) -> String {
    let real = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    borril_kernel::mask_file(&real.to_string_lossy(), text)
}

/// Wraps a mentioned file's contents for the model.
pub fn file_part(path: &str, contents: &str) -> String {
    let path = path.replace('"', "'");
    format!("<file path=\"{path}\">\n{contents}\n</file>")
}

/// The path a text part made by [`file_part`] wraps.
pub fn mentioned_path(text: &str) -> Option<String> {
    let rest = text.strip_prefix("<file path=\"")?;
    let (path, _) = rest.split_once("\">")?;
    Some(path.to_string())
}

/// The media type of an image path, by its extension.
pub fn image_type(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    IMAGES.iter().find(|(e, _)| *e == ext).map(|(_, t)| *t)
}

/// The `@` token the cursor is in: where it starts, in characters, and what follows the `@`.
pub fn token_at(text: &[char], cursor: usize) -> Option<(usize, String)> {
    let cursor = cursor.min(text.len());
    let start = text[..cursor]
        .iter()
        .rposition(|c| c.is_whitespace())
        .map_or(0, |i| i + 1);
    if text.get(start) != Some(&'@') {
        return None;
    }
    let end = text[start..]
        .iter()
        .position(|c| c.is_whitespace())
        .map_or(text.len(), |i| start + i);
    if end != cursor && cursor < end {
        return None;
    }
    Some((start, text[start + 1..cursor].iter().collect()))
}

fn score(query: &str, path: &str) -> Option<i64> {
    if query.is_empty() {
        return Some(-(path.len() as i64));
    }
    let lower = path.to_lowercase();
    let query = query.to_lowercase();
    let name_start = lower.rfind('/').map_or(0, |i| i + 1);
    let chars: Vec<char> = lower.chars().collect();
    let mut score = 0i64;
    let mut at = 0;
    let mut previous: Option<usize> = None;
    for q in query.chars() {
        let found = chars[at..].iter().position(|c| *c == q)? + at;
        let byte = chars[..found].iter().map(|c| c.len_utf8()).sum::<usize>();
        score += 1;
        if previous == Some(found.wrapping_sub(1)) {
            score += 5;
        }
        if found == 0 || matches!(chars[found - 1], '/' | '_' | '-' | '.') {
            score += 3;
        }
        if byte >= name_start {
            score += 2;
        }
        previous = Some(found);
        at = found + 1;
    }
    if lower[name_start..].starts_with(&query) {
        score += 20;
    } else if lower.contains(&query) {
        score += 10;
    }
    Some(score * 1_000 - path.len() as i64)
}

/// The paths that fuzzily match `query`, best first, at most `limit` of them.
///
/// Every character of the query must appear in order. Matches in the file name, at the start
/// of a path segment or in a run score higher, and among equals the shorter path wins.
pub fn rank<'a>(query: &str, paths: &'a [String], limit: usize) -> Vec<&'a str> {
    let mut scored: Vec<(i64, &str)> = paths
        .iter()
        .filter_map(|p| score(query, p).map(|s| (s, p.as_str())))
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(b.1)));
    scored.into_iter().take(limit).map(|(_, p)| p).collect()
}

/// The project's files under `root`, relative to it, skipping what `.gitignore` and hidden
/// files leave out, at most `max` of them.
pub fn list_files(root: &Path, max: usize) -> Vec<String> {
    let mut files = Vec::new();
    for entry in ignore::WalkBuilder::new(root).build().flatten() {
        if files.len() >= max {
            break;
        }
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        if let Ok(rel) = entry.path().strip_prefix(root) {
            files.push(rel.to_string_lossy().into_owned());
        }
    }
    files.sort();
    files
}

/// What the mentions of a message attach.
#[derive(Debug, Default)]
pub struct Mentions {
    /// The parts to send with the message.
    pub attachments: Vec<ContentPart>,
    /// The paths attached, as the user wrote them.
    pub names: Vec<String>,
    /// Why some mentions were not attached.
    pub problems: Vec<String>,
}

fn resolve(token: &str, cwd: &Path) -> PathBuf {
    match token.strip_prefix("~/") {
        Some(rest) => std::env::var_os("HOME").map_or_else(
            || PathBuf::from(token),
            |home| PathBuf::from(home).join(rest),
        ),
        None => cwd.join(token),
    }
}

fn candidates(line: &str) -> Vec<(String, bool)> {
    line.split_whitespace()
        .filter_map(|word| {
            let (word, mentioned) = match word.strip_prefix('@') {
                Some(rest) => (rest, true),
                None => (word, false),
            };
            let word = word.trim_matches(|c| c == '\'' || c == '"');
            (!word.is_empty()).then(|| (word.to_string(), mentioned))
        })
        .collect()
}

/// Finds the files a message mentions with `@path`, and image files it names by path, such
/// as one dropped into the terminal, and reads them as attachments.
pub fn collect(line: &str, cwd: &Path) -> Mentions {
    let mut found = Mentions::default();
    let mut total = 0;
    for (word, mentioned) in candidates(line) {
        let trimmed = word.trim_end_matches([',', '.', ';', ':', ')', '!', '?']);
        let path = [word.as_str(), trimmed]
            .into_iter()
            .map(|w| (w, resolve(w, cwd)))
            .find(|(_, p)| p.is_file());
        let Some((shown, path)) = path else {
            continue;
        };
        let image = image_type(&path);
        if !mentioned && image.is_none() {
            continue;
        }
        if found.names.iter().any(|n| n == shown) {
            continue;
        }
        let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let limit = if image.is_some() {
            MAX_IMAGE_BYTES
        } else {
            MAX_TEXT_BYTES
        };
        if size > limit || total + size > MAX_TOTAL_BYTES {
            found.problems.push(format!(
                "{shown} is too large to attach ({}, at most {})",
                crate::status::size(size),
                crate::status::size(limit.min(MAX_TOTAL_BYTES - total))
            ));
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            found.problems.push(format!("{shown} can't be read"));
            continue;
        };
        let part = match image {
            Some(media_type) => ContentPart::Image {
                media_type: media_type.into(),
                data_or_url: base64::engine::general_purpose::STANDARD.encode(&bytes),
            },
            None => match String::from_utf8(bytes) {
                Ok(text) => ContentPart::Text {
                    text: file_part(shown, &masked(&path, &text)),
                },
                Err(_) => {
                    found
                        .problems
                        .push(format!("{shown} is not text or a supported image"));
                    continue;
                }
            },
        };
        total += size;
        found.attachments.push(part);
        found.names.push(shown.to_string());
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn ranking_prefers_names_runs_and_short_paths() {
        let all = paths(&[
            "src/main.rs",
            "src/markdown.rs",
            "docs/maintenance/notes.md",
            "crates/borril-cli/src/main.rs",
            "README.md",
        ]);
        assert_eq!(
            rank("main", &all, 3),
            [
                "src/main.rs",
                "crates/borril-cli/src/main.rs",
                "docs/maintenance/notes.md"
            ]
        );
        assert_eq!(rank("mdrs", &all, 1), ["src/markdown.rs"]);
        assert_eq!(rank("readme", &all, 5), ["README.md"]);
        assert!(rank("zzz", &all, 5).is_empty());
        assert_eq!(rank("", &all, 2), ["README.md", "src/main.rs"]);
    }

    #[test]
    fn the_token_under_the_cursor_is_found() {
        let text: Vec<char> = "look at @src/ma now".chars().collect();
        assert_eq!(token_at(&text, 15), Some((8, "src/ma".into())));
        assert_eq!(token_at(&text, 9), None);
        assert_eq!(token_at(&text, 4), None);
        let end: Vec<char> = "@".chars().collect();
        assert_eq!(token_at(&end, 1), Some((0, String::new())));
    }

    #[test]
    fn mentions_attach_text_and_images_and_report_the_rest() {
        let dir = std::env::temp_dir().join(format!("borril-mention-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/a.rs"), "fn a() {}").unwrap();
        std::fs::write(dir.join("pic.png"), [0x89, b'P', b'N', b'G']).unwrap();
        std::fs::write(dir.join("blob.bin"), [0xff, 0xfe, 0x00]).unwrap();
        let found = collect(
            "see @src/a.rs, and pic.png plus @blob.bin @missing.rs @src/a.rs",
            &dir,
        );
        assert_eq!(found.names, ["src/a.rs", "pic.png"]);
        assert_eq!(
            found.attachments[0],
            ContentPart::Text {
                text: "<file path=\"src/a.rs\">\nfn a() {}\n</file>".into()
            }
        );
        assert!(
            matches!(&found.attachments[1], ContentPart::Image { media_type, data_or_url }
            if media_type == "image/png" && data_or_url == "iVBORw==")
        );
        assert_eq!(
            found.problems,
            ["blob.bin is not text or a supported image"]
        );
        assert_eq!(
            mentioned_path(&file_part("src/a.rs", "x")),
            Some("src/a.rs".into())
        );
        std::fs::write(dir.join(".env"), "db_password=abc\nPORT=1\n").unwrap();
        std::fs::write(dir.join("cfg.sh"), "export GITHUB_TOKEN=x1y2z3\n").unwrap();
        let found = collect("@.env @cfg.sh", &dir);
        assert_eq!(
            found.attachments,
            [
                ContentPart::Text {
                    text: "<file path=\".env\">\ndb_password=***\nPORT=1\n\n</file>".into()
                },
                ContentPart::Text {
                    text: "<file path=\"cfg.sh\">\nexport GITHUB_TOKEN=***\n\n</file>".into()
                },
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_mentions_are_masked_by_their_real_file_name() {
        let dir = std::env::temp_dir().join(format!("borril-mention-links-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".env"), "db_password=abc\nPORT=1\n").unwrap();
        std::fs::write(
            dir.join("config.json"),
            "{\n  \"password\": \"hunter2\",\n  \"name\": \"app\"\n}\n",
        )
        .unwrap();
        std::os::unix::fs::symlink(dir.join(".env"), dir.join("notes.txt")).unwrap();
        std::os::unix::fs::symlink(dir.join("config.json"), dir.join("settings.txt")).unwrap();
        let found = collect("@notes.txt @settings.txt", &dir);
        assert_eq!(
            found.attachments,
            [
                ContentPart::Text {
                    text: "<file path=\"notes.txt\">\ndb_password=***\nPORT=1\n\n</file>".into()
                },
                ContentPart::Text {
                    text: "<file path=\"settings.txt\">\n{\n  \"password\": \"***\",\n  \"name\": \"app\"\n}\n\n</file>".into()
                },
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_file_list_respects_gitignore() {
        let dir = std::env::temp_dir().join(format!("borril-files-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("target")).unwrap();
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(dir.join(".gitignore"), "target/\n").unwrap();
        std::fs::write(dir.join("target/out"), "").unwrap();
        std::fs::write(dir.join("kept.rs"), "").unwrap();
        assert_eq!(list_files(&dir, 100), ["kept.rs"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
