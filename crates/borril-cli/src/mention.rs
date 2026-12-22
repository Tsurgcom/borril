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

/// The files a mention treats as secret, as the coding agent's `read` tool does.
#[derive(Clone, Debug)]
pub struct SecretFiles {
    patterns: Vec<String>,
    reads: borril_agent::SecretReads,
}

impl Default for SecretFiles {
    fn default() -> Self {
        Self::from_config(&borril_agent::AgentConfig::default())
    }
}

impl SecretFiles {
    /// The secret files of the agent `config` describes.
    pub fn from_config(config: &borril_agent::AgentConfig) -> Self {
        Self {
            patterns: config.secret_paths.clone(),
            reads: config.secret_reads,
        }
    }

    fn check(&self, real: &Path) -> Secrecy {
        let home = borril_agent::home_dir();
        let matching: Vec<&String> = self
            .patterns
            .iter()
            .filter(|pattern| {
                borril_agent::is_secret_path_against(
                    real,
                    home.as_deref(),
                    std::slice::from_ref(*pattern),
                )
            })
            .collect();
        if matching.is_empty() {
            Secrecy::Public
        } else if self.reads == borril_agent::SecretReads::Mask
            && matching
                .iter()
                .all(|pattern| borril_agent::maskable(pattern))
        {
            Secrecy::Masked
        } else {
            Secrecy::Refused
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Secrecy {
    Public,
    Masked,
    Refused,
}

fn masked(real: &Path, secrecy: Secrecy, text: &str) -> String {
    if secrecy == Secrecy::Masked {
        borril_kernel::mask_secret_file(text)
    } else {
        borril_kernel::mask_file(&real.to_string_lossy(), text)
    }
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

/// The media type an image path's extension claims; [`collect`] sends the one its bytes show.
pub fn image_type(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    IMAGES.iter().find(|(e, _)| *e == ext).map(|(_, t)| *t)
}

fn opens_quote(text: &[char], start: usize, at: usize) -> bool {
    let looks_like_path = matches!(text.get(at + 1), Some('/' | '~'));
    matches!(text[at], '\'' | '"')
        && ((at == start && looks_like_path) || (at == start + 1 && text[start] == '@'))
}

fn spans(text: &[char], open_quote_runs_on: bool) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < text.len() {
        if text[at].is_whitespace() {
            at += 1;
            continue;
        }
        let start = at;
        while at < text.len() && !text[at].is_whitespace() {
            if opens_quote(text, start, at) {
                let quote = text[at];
                at = match text[at + 1..].iter().position(|c| *c == quote) {
                    Some(len) => at + len + 2,
                    None if open_quote_runs_on => text.len(),
                    None => at + 1,
                };
            } else if text[at] == '\\' {
                at = (at + 2).min(text.len());
            } else {
                at += 1;
            }
        }
        out.push((start, at));
    }
    out
}

fn unquote(text: &[char]) -> String {
    let mut out = String::new();
    let mut at = 0;
    while at < text.len() {
        if opens_quote(text, 0, at) {
            let quote = text[at];
            match text[at + 1..].iter().position(|c| *c == quote) {
                Some(len) => {
                    out.extend(&text[at + 1..at + 1 + len]);
                    at += len + 2;
                }
                None => {
                    out.extend(&text[at + 1..]);
                    at = text.len();
                }
            }
        } else if text[at] == '\\' && at + 1 < text.len() {
            out.push(text[at + 1]);
            at += 2;
        } else {
            out.push(text[at]);
            at += 1;
        }
    }
    out
}

fn words(line: &str) -> Vec<String> {
    let text: Vec<char> = line.chars().collect();
    spans(&text, false)
        .into_iter()
        .map(|(start, end)| unquote(&text[start..end]))
        .collect()
}

/// Writes `path` as an `@` mention that [`collect`] reads back as one path: quoted when it
/// holds whitespace, a quote or a backslash.
pub fn mention_of(path: &str) -> String {
    if !path.contains(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '\\')) {
        format!("@{path}")
    } else if !path.contains('"') {
        format!("@\"{path}\"")
    } else {
        let mut out = String::from("@");
        for c in path.chars() {
            if c.is_whitespace() || matches!(c, '"' | '\'' | '\\') {
                out.push('\\');
            }
            out.push(c);
        }
        out
    }
}

/// The media type of an image, by its leading bytes: PNG, JPEG, GIF or WebP.
pub fn sniffed_image_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        Some("image/png")
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF8") {
        Some("image/gif")
    } else if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// The `@` token the cursor ends: where it starts, in characters, and the path it names so
/// far, with its quotes and escapes taken off.
pub fn token_at(text: &[char], cursor: usize) -> Option<(usize, String)> {
    let cursor = cursor.min(text.len());
    if !text[..cursor].contains(&'@') {
        return None;
    }
    let (start, _) = spans(text, true)
        .into_iter()
        .find(|(start, end)| *start < cursor && *end == cursor)?;
    if text[start] != '@' {
        return None;
    }
    let word = unquote(&text[start..cursor]);
    Some((start, word.strip_prefix('@').unwrap_or(&word).to_string()))
}

/// The `%` token the cursor ends: where it starts, in characters, and the notebook path it
/// names so far.
pub fn note_token_at(text: &[char], cursor: usize) -> Option<(usize, String)> {
    let cursor = cursor.min(text.len());
    if text.get(cursor).is_some_and(|c| !c.is_whitespace()) {
        return None;
    }
    let start = text[..cursor]
        .iter()
        .rposition(|c| c.is_whitespace())
        .map_or(0, |at| at + 1);
    let word: String = text[start..cursor].iter().collect();
    let path = word.strip_prefix('%')?;
    Some((start, path.strip_prefix('/').unwrap_or(path).to_string()))
}

/// The notebook paths a message names with `%path` or `%/path`, each once.
pub fn notes_named(line: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for word in line.split_whitespace() {
        let Some(path) = word.strip_prefix('%') else {
            continue;
        };
        let path = path
            .strip_prefix('/')
            .unwrap_or(path)
            .trim_end_matches([',', '.', ';', ':', ')', '!', '?']);
        if !path.is_empty() && !names.iter().any(|name| name == path) {
            names.push(path.to_string());
        }
    }
    names
}

/// The document `name` stands for among `paths`: that path, or the one that adds `.md` to it.
pub fn note_path<'a>(name: &str, paths: &'a [String]) -> Option<&'a str> {
    let with_extension = format!("{name}.md");
    [name, &with_extension]
        .into_iter()
        .find_map(|name| paths.iter().find(|path| *path == name))
        .map(String::as_str)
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

impl Mentions {
    /// Attaches the notebook document at `path`, with secrets in it masked.
    pub fn attach_note(&mut self, path: &str, content: &str) {
        let name = format!("%/{path}");
        let size = content.len() as u64;
        if size > MAX_TEXT_BYTES {
            self.problems.push(format!(
                "{name} is too large to attach ({}, at most {})",
                crate::status::size(size),
                crate::status::size(MAX_TEXT_BYTES)
            ));
            return;
        }
        self.attachments.push(ContentPart::Text {
            text: file_part(&name, &borril_kernel::mask_text(content)),
        });
        self.names.push(name);
    }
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
    words(line)
        .iter()
        .filter_map(|word| {
            let (word, mentioned) = match word.strip_prefix('@') {
                Some(rest) => (rest, true),
                None => (word.as_str(), false),
            };
            let word = word.trim_matches(|c| c == '\'' || c == '"');
            (!word.is_empty()).then(|| (word.to_string(), mentioned))
        })
        .collect()
}

/// Finds the files a message mentions with `@path`, and image files it names by path, such
/// as one dropped into the terminal, and reads them as attachments.
///
/// A file `secrets` marks is masked when its secret rules show it masked and refused
/// otherwise, as the coding agent's `read` tool treats it.
pub fn collect(line: &str, cwd: &Path, secrets: &SecretFiles) -> Mentions {
    let mut found = Mentions::default();
    let mut total = 0;
    for (word, mentioned) in candidates(line) {
        let trimmed = word.trim_end_matches([',', '.', ';', ':', ')', '!', '?']);
        let path = [word.as_str(), trimmed]
            .into_iter()
            .map(|w| (w, resolve(w, cwd)))
            .find(|(_, p)| p.is_file());
        let Some((shown, path)) = path else {
            if mentioned && trimmed.contains(['/', '.']) {
                found
                    .problems
                    .push(format!("{trimmed} names no file and was not attached"));
            }
            continue;
        };
        let image = image_type(&path);
        if !mentioned && image.is_none() {
            continue;
        }
        if found.names.iter().any(|n| n == shown) {
            continue;
        }
        let real = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        let secrecy = secrets.check(&real);
        if secrecy == Secrecy::Refused || (secrecy == Secrecy::Masked && image.is_some()) {
            found
                .problems
                .push(format!("{shown} is a secret file and was not attached"));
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
            Some(_) => match sniffed_image_type(&bytes) {
                Some(media_type) => ContentPart::Image {
                    media_type: media_type.into(),
                    data_or_url: base64::engine::general_purpose::STANDARD.encode(&bytes),
                },
                None => {
                    found
                        .problems
                        .push(format!("{shown} is not a png, jpeg, gif or webp image"));
                    continue;
                }
            },
            None => match String::from_utf8(bytes) {
                Ok(text) => ContentPart::Text {
                    text: file_part(shown, &masked(&real, secrecy, &text)),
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
            &SecretFiles::default(),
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
            [
                "blob.bin is not text or a supported image",
                "missing.rs names no file and was not attached",
            ]
        );
        assert_eq!(
            mentioned_path(&file_part("src/a.rs", "x")),
            Some("src/a.rs".into())
        );
        std::fs::write(dir.join(".env"), "db_password=abc\nPORT=1\n").unwrap();
        std::fs::write(dir.join("cfg.sh"), "export GITHUB_TOKEN=x1y2z3\n").unwrap();
        let found = collect("@.env @cfg.sh", &dir, &SecretFiles::default());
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

    #[test]
    fn images_are_labelled_by_their_bytes_not_their_name() {
        let dir = std::env::temp_dir().join(format!("borril-mention-sniff-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("photo.jpg"), b"\x89PNG\r\n\x1a\n").unwrap();
        std::fs::write(dir.join("anim.png"), b"GIF89a").unwrap();
        std::fs::write(dir.join("x.png"), b"not an image").unwrap();
        let found = collect("photo.jpg anim.png x.png", &dir, &SecretFiles::default());
        let types: Vec<&str> = found
            .attachments
            .iter()
            .map(|part| match part {
                ContentPart::Image { media_type, .. } => media_type.as_str(),
                _ => panic!("expected an image"),
            })
            .collect();
        assert_eq!(types, ["image/png", "image/gif"]);
        assert_eq!(
            found.problems,
            ["x.png is not a png, jpeg, gif or webp image"]
        );
        assert_eq!(sniffed_image_type(b"\xff\xd8\xff\xe0"), Some("image/jpeg"));
        assert_eq!(
            sniffed_image_type(b"RIFF\0\0\0\0WEBPVP8 "),
            Some("image/webp")
        );
        assert_eq!(sniffed_image_type(b"RIFF\0\0\0\0WAVE"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn paths_with_spaces_are_read_quoted_or_escaped() {
        let dir =
            std::env::temp_dir().join(format!("borril-mention-spaces-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("my notes.txt"), "hello").unwrap();
        std::fs::write(dir.join("my pic.png"), [0x89, b'P', b'N', b'G']).unwrap();
        let pic = dir.join("my pic.png").to_string_lossy().into_owned();
        let secrets = SecretFiles::default();
        for line in [
            "read @\"my notes.txt\" now".to_string(),
            "read @'my notes.txt', now".to_string(),
            "read @my\\ notes.txt now".to_string(),
            format!("read {} now", mention_of("my notes.txt")),
        ] {
            let found = collect(&line, &dir, &secrets);
            assert_eq!(found.names, ["my notes.txt"], "{line}");
            assert!(found.problems.is_empty(), "{line}");
        }
        for line in [format!("'{pic}'"), pic.replace(' ', "\\ ")] {
            let found = collect(&line, &dir, &secrets);
            assert_eq!(found.names, [pic.as_str()], "{line}");
        }
        let found = collect("explain \"why @my\\ notes.txt fails\"", &dir, &secrets);
        assert_eq!(found.names, ["my notes.txt"]);
        let found = collect("don't @my\\ nope.txt", &dir, &secrets);
        assert!(found.attachments.is_empty());
        assert_eq!(
            found.problems,
            ["my nope.txt names no file and was not attached"]
        );
        assert_eq!(mention_of("src/a.rs"), "@src/a.rs");
        assert_eq!(mention_of("a \"b\".txt"), "@a\\ \\\"b\\\".txt");
        let typing: Vec<char> = "see @\"my no".chars().collect();
        assert_eq!(token_at(&typing, typing.len()), Some((4, "my no".into())));
        let escaped: Vec<char> = "see @my\\ no".chars().collect();
        assert_eq!(token_at(&escaped, escaped.len()), Some((4, "my no".into())));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn secret_files_are_masked_or_refused_as_the_read_tool_treats_them() {
        let dir =
            std::env::temp_dir().join(format!("borril-mention-secret-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".env"), "db_password=abc\nPORT=1\n").unwrap();
        std::fs::write(dir.join("id.key"), "plain words\n").unwrap();
        std::fs::write(
            dir.join("auth.json"),
            "{\"auth\": \"Ym9iOmh1bnRlcjJwYXNz\"}\n",
        )
        .unwrap();
        let mut config = borril_agent::AgentConfig::default();
        let real = std::fs::canonicalize(&dir).unwrap();
        config
            .secret_paths
            .push(real.join("auth.json").to_string_lossy().into_owned());
        let secrets = SecretFiles::from_config(&config);
        let found = collect("@.env @id.key @auth.json", &dir, &secrets);
        assert_eq!(found.names, [".env"]);
        assert_eq!(
            found.attachments,
            [ContentPart::Text {
                text: "<file path=\".env\">\ndb_password=***\nPORT=1\n\n</file>".into()
            }]
        );
        assert_eq!(
            found.problems,
            [
                "id.key is a secret file and was not attached",
                "auth.json is a secret file and was not attached",
            ]
        );
        config.secret_reads = borril_agent::SecretReads::Deny;
        let found = collect("@.env", &dir, &SecretFiles::from_config(&config));
        assert!(found.attachments.is_empty());
        assert_eq!(
            found.problems,
            [".env is a secret file and was not attached"]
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
        let found = collect("@notes.txt @settings.txt", &dir, &SecretFiles::default());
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
    fn a_message_names_notebook_documents_with_a_percent_sign() {
        assert_eq!(
            notes_named("compare %poem, %/plans/q3.md and %poem! It rose 40% or 5%x"),
            ["poem", "plans/q3.md"]
        );
        let stored = paths(&["plans/q3.md", "poem.md", "todo"]);
        assert_eq!(note_path("poem", &stored), Some("poem.md"));
        assert_eq!(note_path("todo", &stored), Some("todo"));
        assert_eq!(note_path("q3.md", &stored), None);
    }

    #[test]
    fn an_attached_document_is_masked_and_limited_in_size() {
        let mut found = Mentions::default();
        let secret = "sk-proj-ABCDEFGHIJKLMNOPQRSTUVWXYZ1234567890";
        found.attach_note("keys.md", &format!("Token: {secret}\n"));
        assert_eq!(found.names, ["%/keys.md"]);
        let [ContentPart::Text { text }] = found.attachments.as_slice() else {
            panic!("expected one text part, got {:?}", found.attachments);
        };
        assert!(text.starts_with("<file path=\"%/keys.md\">"), "{text}");
        assert!(!text.contains(secret), "{text}");

        found.attach_note("big.md", &"x".repeat(MAX_TEXT_BYTES as usize + 1));
        assert_eq!(found.attachments.len(), 1);
        assert!(found.problems[0].starts_with("%/big.md is too large"));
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
