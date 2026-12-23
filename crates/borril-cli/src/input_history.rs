//! The input history kept between sessions of one conversation.
//!
//! Each line is stored as one JSON string, so a multi-line prompt or a line with unusual
//! characters round-trips without splitting the file. A first record that is a JSON object
//! names the user the file belongs to. The file is private to the user and
//! never holds a `/connect` line that carries a key.

use crate::sanitize::clean;
use std::fs::{File, Metadata, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// The most lines a history keeps in memory and reloads.
pub const MAX_LINES: usize = 500;

/// The longest line a history keeps, in characters.
pub const MAX_LINE_CHARS: usize = 8_000;

const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
const TAIL_BYTES: u64 = 128 * 1024;
const O_NOFOLLOW: i32 = nofollow_flag();
const HEADER_KEY: &str = "history_user";
const MAX_HEADER_BYTES: u64 = 64 * 1024;

const fn nofollow_flag() -> i32 {
    if cfg!(any(target_os = "linux", target_os = "android")) {
        0o400000
    } else if cfg!(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    )) {
        0x0100
    } else {
        0
    }
}

/// The lines loaded from a history file and any problem cleaning it up on disk.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LoadedHistory {
    /// The valid lines, oldest first, cleaned for the terminal.
    pub lines: Vec<String>,
    /// Why a legacy private record or malformed content could not be removed from disk,
    /// even though it is already hidden from `lines`.
    pub cleanup_error: Option<String>,
}

/// Whether a line must stay out of the history file, such as `/connect` with an argument,
/// with or without a `>>` queue prefix.
pub fn is_private(line: &str) -> bool {
    let line = line.trim_start();
    let line = match line.strip_prefix(crate::editor::QUEUE_PREFIX) {
        Some(rest) => rest.trim_start(),
        None => line,
    };
    let Some(rest) = line.strip_prefix('/') else {
        return false;
    };
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    rest[..end].eq_ignore_ascii_case("connect") && !rest[end..].trim().is_empty()
}

fn normalize_path(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    if let Ok(canonical) = std::fs::canonicalize(&absolute) {
        return canonical;
    }
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cursor = absolute.as_path();
    while let Some(name) = cursor.file_name() {
        tail.push(name.to_os_string());
        let Some(parent) = cursor.parent() else {
            break;
        };
        if let Ok(mut base) = std::fs::canonicalize(parent) {
            for part in tail.iter().rev() {
                base.push(part);
            }
            return lexical_normalize(&base);
        }
        cursor = parent;
    }
    lexical_normalize(&absolute)
}

fn lexical_normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => out.push(component.as_os_str()),
            },
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn split_schema(db: &str) -> (&str, Option<&str>) {
    let Some(rest) = db.strip_suffix(')') else {
        return (db, None);
    };
    match rest.rsplit_once(" (schema ") {
        Some((url, schema)) if !schema.is_empty() => (url, Some(schema)),
        _ => (db, None),
    }
}

fn postgres_identity(url: &str, schema: Option<&str>) -> String {
    let (scheme, rest) = match url.split_once("://") {
        Some((scheme, rest)) => (scheme.to_ascii_lowercase(), rest),
        None => ("postgres".to_string(), url),
    };
    let scheme = if scheme == "postgresql" {
        "postgres".to_string()
    } else {
        scheme
    };
    let query_at = rest.find(['?', '#']).unwrap_or(rest.len());
    let (user, rest) = match rest[..query_at].rfind('@') {
        Some(at) => {
            let userinfo = &rest[..at];
            let user = userinfo.split_once(':').map_or(userinfo, |(user, _)| user);
            (Some(user).filter(|u| !u.is_empty()), &rest[at + 1..])
        }
        None => (None, rest),
    };
    let at = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (host, tail) = rest.split_at(at);
    let authority = match user {
        Some(user) => format!("{user}@{host}"),
        None => host.to_string(),
    };
    let tail = match tail.split_once('?') {
        Some((path, query)) => {
            let query: Vec<&str> = query
                .split('&')
                .filter(|pair| {
                    let key = pair.split_once('=').map_or(*pair, |(key, _)| key);
                    !borrild::db::is_secret_url_key(key)
                })
                .collect();
            if query.is_empty() {
                path.to_string()
            } else {
                format!("{path}?{}", query.join("&"))
            }
        }
        None => tail.to_string(),
    };
    match schema {
        Some(schema) => format!("{scheme}://{authority}{tail} (schema {schema})"),
        None => format!("{scheme}://{authority}{tail}"),
    }
}

fn database_key(db: &str) -> String {
    let (raw, schema) = split_schema(db.trim());
    match borrild::StoreLocation::parse(raw) {
        Ok(borrild::StoreLocation::Sqlite(path)) => {
            normalize_path(&path).to_string_lossy().into_owned()
        }
        Ok(borrild::StoreLocation::Memory) => ":memory:".to_string(),
        Ok(borrild::StoreLocation::Postgres { url, schema: named }) => {
            postgres_identity(&url, named.as_deref().or(schema))
        }
        Err(_) => db.trim().to_string(),
    }
}

/// The database name shown in headers and stored in history keys: paths and `:memory:` as
/// written, PostgreSQL URLs with credentials redacted and passwords removed, plus any schema.
pub fn display_db(db: &str) -> String {
    let (raw, schema) = split_schema(db.trim());
    match borrild::StoreLocation::parse(raw) {
        Ok(borrild::StoreLocation::Sqlite(path)) => path.to_string_lossy().into_owned(),
        Ok(borrild::StoreLocation::Memory) => ":memory:".to_string(),
        Ok(borrild::StoreLocation::Postgres { url, schema: named }) => {
            postgres_identity(&url, named.as_deref().or(schema))
        }
        Err(_) if raw.contains("://") => postgres_identity(raw, schema),
        Err(_) => db.trim().to_string(),
    }
}

/// The history file for one agent, user and database under `data_dir`.
pub fn path(data_dir: &Path, template: &str, user: &str, db: &str) -> PathBuf {
    let key = format!("{template}\0{user}\0{}", database_key(db));
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in key.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    data_dir
        .join("history")
        .join(format!("{}-{:016x}.jsonl", safe_name(user), hash))
}

fn safe_name(raw: &str) -> String {
    let mut out: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(24)
        .collect();
    if out.is_empty() {
        out.push_str("user");
    }
    out
}

fn valid_line(line: &str) -> bool {
    !line.trim().is_empty() && line.chars().count() <= MAX_LINE_CHARS && !is_private(line)
}

fn record_bytes(line: &str) -> usize {
    serde_json::to_string(line).map_or(usize::MAX, |encoded| encoded.len() + 1)
}

/// Removes the history file at `path`, ignoring one that is already missing.
///
/// # Errors
///
/// Returns an error when the file exists but is not a regular file or cannot be removed.
pub fn remove_file(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => {
            check_owner(&meta, path)?;
            std::fs::remove_file(path)
        }
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Removes the history file for one agent, user and database under `data_dir`.
///
/// # Errors
///
/// Returns an error when the file exists but cannot be removed.
pub fn remove(data_dir: &Path, template: &str, user: &str, db: &str) -> std::io::Result<()> {
    remove_file(&path(data_dir, template, user, db))
}

/// The users who have a history file for `template` in `db` under `data_dir`, sorted. A file
/// names its user in its first record; an older file without one is found only when the
/// user's name appears unchanged in the file name.
pub fn stored_users(data_dir: &Path, template: &str, db: &str) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(data_dir.join("history")) else {
        return Vec::new();
    };
    let mut users: Vec<String> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let (named, _) = name.strip_suffix(".jsonl")?.rsplit_once('-')?;
            let user = match read_header(&entry.path()) {
                Some(user) => user,
                None if safe_name(named) == named => named.to_string(),
                None => return None,
            };
            (path(data_dir, template, &user, db) == entry.path()).then_some(user)
        })
        .collect();
    users.sort();
    users.dedup();
    users
}

fn current_uid() -> Option<u32> {
    if cfg!(target_os = "linux") {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        let line = status.lines().find(|line| line.starts_with("Uid:"))?;
        line.split_whitespace().nth(2)?.parse().ok()
    } else {
        None
    }
}

fn check_owner(meta: &Metadata, path: &Path) -> io::Result<()> {
    if let Some(uid) = current_uid()
        && meta.uid() != uid
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} is not owned by you", path.display()),
        ));
    }
    Ok(())
}

fn secure_dir(dir: &Path, create: bool) -> io::Result<()> {
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    let meta = match std::fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound && create => {
            borril_plugins::fsutil::create_private_dir(dir)?;
            std::fs::symlink_metadata(dir)?
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a private history directory", dir.display()),
        ));
    }
    let owned = current_uid().is_none_or(|uid| meta.uid() == uid);
    let history_dir = dir.file_name().is_some_and(|name| name == "history");
    if history_dir && !owned {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} is not owned by you", dir.display()),
        ));
    }
    if history_dir && owned && meta.permissions().mode() & 0o077 != 0 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn acquire_lock(path: &Path) -> io::Result<File> {
    let lock = borril_plugins::fsutil::lock_path(path);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(O_NOFOLLOW)
        .open(&lock)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular lock file", lock.display()),
        ));
    }
    check_owner(&meta, &lock)?;
    tighten_permissions(&file)?;
    file.lock()?;
    Ok(file)
}

fn tighten_permissions(file: &File) -> io::Result<()> {
    let mode = file.metadata()?.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

fn open_read_nofollow(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ));
    }
    check_owner(&meta, path)?;
    Ok(file)
}

fn header_record(user: &str) -> io::Result<String> {
    let mut header = serde_json::Map::new();
    header.insert(HEADER_KEY.to_string(), serde_json::Value::from(user));
    serde_json::to_string(&serde_json::Value::Object(header)).map_err(io::Error::other)
}

fn parse_header(line: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    let object = value.as_object()?;
    if object.len() != 1 {
        return None;
    }
    object.get(HEADER_KEY)?.as_str().map(str::to_owned)
}

fn read_first_header(file: &mut File) -> io::Result<Option<String>> {
    file.seek(SeekFrom::Start(0))?;
    let mut head = Vec::new();
    file.take(MAX_HEADER_BYTES).read_to_end(&mut head)?;
    let Some(end) = head.iter().position(|b| *b == b'\n') else {
        return Ok(None);
    };
    Ok(std::str::from_utf8(&head[..end])
        .ok()
        .and_then(parse_header))
}

fn read_header(path: &Path) -> Option<String> {
    let mut file = open_read_nofollow(path).ok()?;
    read_first_header(&mut file).ok().flatten()
}

fn load_unlocked(path: &Path) -> io::Result<(Vec<String>, bool)> {
    let mut file = open_read_nofollow(path)?;
    tighten_permissions(&file)?;
    let len = file.metadata()?.len();
    let truncated = len > MAX_FILE_BYTES;
    if truncated {
        file.seek(SeekFrom::Start(len - MAX_FILE_BYTES))?;
    }
    let limit = if truncated {
        MAX_FILE_BYTES + 1
    } else {
        MAX_FILE_BYTES
    };
    let mut bytes = Vec::new();
    (&mut file).take(limit).read_to_end(&mut bytes)?;
    let overflow = bytes.len() as u64 > MAX_FILE_BYTES;
    let text = String::from_utf8_lossy(&bytes);
    let text = if truncated {
        text.split_once('\n').map_or("", |(_, rest)| rest)
    } else {
        text.as_ref()
    };
    let mut needs_rewrite = truncated || overflow;
    let mut valid = Vec::new();
    for (index, line) in text.lines().enumerate() {
        if index == 0 && !truncated && parse_header(line).is_some() {
            continue;
        }
        let Some(parsed) = serde_json::from_str::<String>(line).ok() else {
            needs_rewrite = true;
            continue;
        };
        let cleaned = clean(&parsed);
        if !valid_line(&cleaned) {
            needs_rewrite = true;
            continue;
        }
        valid.push(cleaned);
    }
    let mut kept = Vec::new();
    let mut bytes = 0usize;
    for line in valid.into_iter().rev() {
        if kept.len() >= MAX_LINES {
            needs_rewrite = true;
            break;
        }
        let size = record_bytes(&line);
        if size > MAX_FILE_BYTES as usize || bytes.saturating_add(size) > MAX_FILE_BYTES as usize {
            needs_rewrite = true;
            break;
        }
        bytes += size;
        kept.push(line);
    }
    kept.reverse();
    Ok((kept, needs_rewrite))
}

fn rewrite_locked(path: &Path) -> io::Result<()> {
    let _lock = acquire_lock(path)?;
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
        Ok(_) => {}
    }
    let header = read_header(path);
    let (kept, _) = load_unlocked(path)?;
    let body = serialize_records(header.as_deref(), &kept)?;
    borril_plugins::fsutil::write_atomic(
        path,
        &body,
        borril_plugins::fsutil::AtomicPermissions::Private,
    )
}

fn history_problem(path: &Path, e: impl std::fmt::Display) -> LoadedHistory {
    LoadedHistory {
        lines: Vec::new(),
        cleanup_error: Some(format!(
            "saved input history {} could not be opened safely: {e}",
            path.display()
        )),
    }
}

/// Reads the history saved at `path`, newest last, dropping blank, private and malformed
/// lines, and reports when a cleanup on disk failed.
pub fn load_checked(path: &Path) -> LoadedHistory {
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if let Err(e) = secure_dir(dir, false) {
        return history_problem(path, e);
    }
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return LoadedHistory::default(),
        Err(e) => return history_problem(path, e),
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
            return history_problem(path, "not a regular file");
        }
        Ok(meta) => {
            if let Err(e) = check_owner(&meta, path) {
                return history_problem(path, e);
            }
        }
    }
    let (kept, needs_rewrite) = match load_unlocked(path) {
        Ok(loaded) => loaded,
        Err(e) => return history_problem(path, e),
    };
    let cleanup_error = if needs_rewrite {
        rewrite_locked(path).err().map(|e| {
            format!(
                "the legacy or private entries in saved input history {} were hidden here but \
                 could not be removed from disk: {e}",
                path.display()
            )
        })
    } else {
        None
    };
    LoadedHistory {
        lines: kept,
        cleanup_error,
    }
}

/// Reads the history saved at `path`, newest last, dropping blank, private and malformed lines.
pub fn load(path: &Path) -> Vec<String> {
    load_checked(path).lines
}

fn append_match(file: &mut File, comparable: &str) -> io::Result<bool> {
    let len = file.metadata()?.len();
    if len == 0 {
        return Ok(false);
    }
    let start = len.saturating_sub(TAIL_BYTES);
    file.seek(SeekFrom::Start(start))?;
    let mut tail = Vec::new();
    file.take(len - start).read_to_end(&mut tail)?;
    let text = String::from_utf8_lossy(&tail);
    let mut lines: Vec<&str> = text.lines().collect();
    if start > 0 && !lines.is_empty() {
        lines.remove(0);
    }
    for line in lines.into_iter().rev() {
        if let Ok(parsed) = serde_json::from_str::<String>(line) {
            return Ok(clean(&parsed) == comparable);
        }
    }
    Ok(false)
}

fn count_lines(file: &mut File) -> io::Result<(usize, bool)> {
    file.seek(SeekFrom::Start(0))?;
    let mut buffer = [0u8; 8192];
    let mut newlines = 0usize;
    let mut last = None;
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        newlines += buffer[..n].iter().filter(|b| **b == b'\n').count();
        last = Some(buffer[n - 1]);
    }
    let ends_newline = match last {
        None => true,
        Some(b) => b == b'\n',
    };
    let lines = newlines + usize::from(!ends_newline && last.is_some());
    Ok((lines, ends_newline))
}

/// Appends `line` to the history at `path`, creating a private folder and file when needed.
///
/// # Errors
///
/// Returns an error when the folder or file cannot be written, is a symlink, or is not
/// owned by the current user.
pub fn append(path: &Path, line: &str) -> std::io::Result<()> {
    append_entry(path, None, line)
}

/// Appends `line` to the history of `user` at `path`, recording the user's name in the
/// file so `stored_users` finds it whatever the name is.
///
/// # Errors
///
/// Returns an error when the folder or file cannot be written, is a symlink, or is not
/// owned by the current user.
pub fn append_for(path: &Path, user: &str, line: &str) -> std::io::Result<()> {
    append_entry(path, Some(user), line)
}

fn append_entry(path: &Path, user: Option<&str>, line: &str) -> std::io::Result<()> {
    let comparable = clean(line);
    if !valid_line(line) || !valid_line(&comparable) {
        return Ok(());
    }
    let mut record = serde_json::to_string(line).map_err(std::io::Error::other)?;
    record.push('\n');
    if record.len() > MAX_FILE_BYTES as usize {
        return Ok(());
    }
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    secure_dir(dir, true)?;
    let _lock = acquire_lock(path)?;
    let existing = match OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(O_NOFOLLOW)
        .open(path)
    {
        Ok(file) => {
            let meta = file.metadata()?;
            if !meta.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{} is not a regular file", path.display()),
                ));
            }
            check_owner(&meta, path)?;
            tighten_permissions(&file)?;
            Some(file)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let mut file = match existing {
        Some(file) => file,
        None => {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(O_NOFOLLOW)
                .open(path)?;
            let meta = file.metadata()?;
            check_owner(&meta, path)?;
            file
        }
    };
    if append_match(&mut file, &comparable)? {
        return Ok(());
    }
    let header = read_first_header(&mut file)?;
    let (lines, ends_newline) = count_lines(&mut file)?;
    let records = lines.saturating_sub(usize::from(header.is_some()));
    let len = file.metadata()?.len();
    let over_bytes = len.saturating_add(record.len() as u64) > MAX_FILE_BYTES;
    let needs_header = user.is_some() && header.is_none() && len > 0;
    if records >= MAX_LINES || over_bytes || needs_header {
        let owner = user.map(str::to_owned).or(header);
        let (mut kept, _) = load_unlocked(path)?;
        if kept.len() >= MAX_LINES {
            kept.drain(..kept.len() - (MAX_LINES - 1));
        }
        kept.push(line.to_owned());
        trim_to_file_cap(&mut kept);
        let body = serialize_records(owner.as_deref(), &kept)?;
        return borril_plugins::fsutil::write_atomic(
            path,
            &body,
            borril_plugins::fsutil::AtomicPermissions::Private,
        );
    }
    file.seek(SeekFrom::End(0))?;
    if !ends_newline {
        file.write_all(b"\n")?;
    }
    if len == 0
        && let Some(user) = user
    {
        let mut first = header_record(user)?;
        first.push('\n');
        first.push_str(&record);
        return file.write_all(first.as_bytes());
    }
    file.write_all(record.as_bytes())
}

fn trim_to_file_cap(lines: &mut Vec<String>) {
    let mut total: usize = lines.iter().map(|line| record_bytes(line)).sum();
    let mut drop_count = 0usize;
    while total > MAX_FILE_BYTES as usize && drop_count < lines.len() {
        total = total.saturating_sub(record_bytes(&lines[drop_count]));
        drop_count += 1;
    }
    lines.drain(..drop_count);
}

fn serialize_records(user: Option<&str>, lines: &[String]) -> std::io::Result<Vec<u8>> {
    let mut body = Vec::new();
    if let Some(user) = user {
        body.extend_from_slice(header_record(user)?.as_bytes());
        body.push(b'\n');
    }
    for line in lines {
        let encoded = serde_json::to_string(line).map_err(std::io::Error::other)?;
        body.extend_from_slice(encoded.as_bytes());
        body.push(b'\n');
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_round_trips_multiline_and_unicode_lines_and_skips_private_ones() {
        let dir = std::env::temp_dir().join(format!("borril-history-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = path(&dir, "agent", "ada", "/db/chat.db");
        append(&path, "first").unwrap();
        append(&path, "two\nlines").unwrap();
        append(&path, "héllo").unwrap();
        append(&path, "/connect sk-secret-123").unwrap();
        append(&path, "/connect").unwrap();
        append(&path, "   ").unwrap();
        assert_eq!(load(&path), ["first", "two\nlines", "héllo", "/connect"]);
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777
        };
        assert_eq!(mode, 0o600);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_keeps_the_newest_lines_and_rewrites_away_bad_records() {
        let dir = std::env::temp_dir().join(format!("borril-history-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = path(&dir, "agent", "bob", "db");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut body = String::from("\"broken\n");
        for i in 0..MAX_LINES {
            body.push_str(&format!("\"line {i}\"\n"));
        }
        std::fs::write(&path, body).unwrap();
        let loaded = load(&path);
        assert_eq!(loaded.len(), MAX_LINES);
        assert_eq!(loaded.first().unwrap(), "line 0");
        assert_eq!(loaded.last().unwrap(), &format!("line {}", MAX_LINES - 1));
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("broken"), "{raw:.200}");
        assert_eq!(raw.lines().count(), MAX_LINES);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn one_conversation_has_one_path_and_other_ones_differ() {
        let dir = Path::new("/data");
        let a = path(dir, "agent", "ada", "/p/a.db");
        assert_eq!(a, path(dir, "agent", "ada", "/p/a.db"));
        assert_ne!(a, path(dir, "agent", "ada", "/p/b.db"));
        assert_ne!(a, path(dir, "agent", "bob", "/p/a.db"));
        assert!(a.starts_with("/data/history"));
    }

    #[test]
    fn history_path_normalizes_relative_absolute_and_sqlite_aliases() {
        let dir = Path::new("/data");
        let cwd = std::env::current_dir().unwrap();
        let relative = "history-alias.db";
        let absolute = cwd.join(relative);
        let absolute_text = absolute.to_string_lossy().into_owned();
        let canonical = path(dir, "agent", "ada", relative);
        assert_eq!(canonical, path(dir, "agent", "ada", &absolute_text));
        assert_eq!(
            canonical,
            path(dir, "agent", "ada", &format!("./{relative}"))
        );
        assert_eq!(
            canonical,
            path(dir, "agent", "ada", &format!("nested/../{relative}"))
        );
        assert_eq!(
            canonical,
            path(dir, "agent", "ada", &format!("sqlite://{relative}"))
        );
        assert_eq!(
            canonical,
            path(dir, "agent", "ada", &format!("sqlite://{absolute_text}"))
        );
        assert_eq!(
            canonical,
            path(dir, "agent", "ada", &format!("SQLITE://{absolute_text}"))
        );
        assert_eq!(
            path(dir, "agent", "ada", ":memory:"),
            path(dir, "agent", "ada", "sqlite://:memory:")
        );
    }

    #[cfg(unix)]
    #[test]
    fn history_path_canonicalizes_symlinked_directories_and_files() {
        let dir =
            std::env::temp_dir().join(format!("borril-history-symlink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let real = dir.join("real");
        let alias = dir.join("alias");
        std::fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let data = Path::new("/data");
        let real_db = real.join("chat.db");
        let alias_db = alias.join("chat.db");
        let real_text = real_db.to_string_lossy().into_owned();
        let alias_text = alias_db.to_string_lossy().into_owned();
        assert_eq!(
            path(data, "agent", "ada", &real_text),
            path(data, "agent", "ada", &alias_text),
            "a symlinked parent folder must share one history"
        );

        std::fs::write(&real_db, b"").unwrap();
        let leaf = dir.join("chat-link.db");
        std::os::unix::fs::symlink(&real_db, &leaf).unwrap();
        let leaf_text = leaf.to_string_lossy().into_owned();
        assert_eq!(
            path(data, "agent", "ada", &real_text),
            path(data, "agent", "ada", &leaf_text),
            "a symlinked database file must share one history"
        );
        assert_eq!(
            path(data, "agent", "ada", &real_text),
            path(data, "agent", "ada", &format!("sqlite://{alias_text}"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn append_rotates_on_byte_cap_and_keeps_newest_under_limit() {
        let dir = std::env::temp_dir().join(format!("borril-history-bytes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = path(&dir, "agent", "bytecap", "db");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut body = String::new();
        for i in 0..300 {
            let line = format!("old-{i:04}-{}", "x".repeat(7_900));
            body.push_str(&serde_json::to_string(&line).unwrap());
            body.push('\n');
        }
        std::fs::write(&path, body).unwrap();
        assert!(std::fs::metadata(&path).unwrap().len() > MAX_FILE_BYTES);
        append(&path, "newest").unwrap();
        let size = std::fs::metadata(&path).unwrap().len();
        assert!(size <= MAX_FILE_BYTES, "{size} exceeds {MAX_FILE_BYTES}");
        let loaded = load(&path);
        assert_eq!(loaded.last().unwrap(), "newest");
        assert!(loaded.iter().any(|line| line.starts_with("old-0299-")));
        assert!(!loaded.iter().any(|line| line.starts_with("old-0000-")));
        assert!(loaded.len() < 300);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_drops_oldest_lines_to_stay_under_byte_cap() {
        let dir =
            std::env::temp_dir().join(format!("borril-history-loadbytes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = path(&dir, "agent", "loadbytes", "db");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut body = String::new();
        for i in 0..300 {
            let line = format!("old-{i:04}-{}", "y".repeat(7_900));
            body.push_str(&serde_json::to_string(&line).unwrap());
            body.push('\n');
        }
        std::fs::write(&path, body).unwrap();
        let loaded = load(&path);
        let bytes: usize = loaded.iter().map(|line| record_bytes(line)).sum();
        assert!(bytes <= MAX_FILE_BYTES as usize);
        assert!(loaded.last().unwrap().starts_with("old-0299-"));
        assert!(!loaded.iter().any(|line| line.starts_with("old-0000-")));
        assert!(loaded.len() < 300);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn append_rotates_at_line_cap_and_keeps_newest() {
        let dir = std::env::temp_dir().join(format!("borril-history-lines-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = path(&dir, "agent", "linecap", "db");
        for i in 0..MAX_LINES {
            append(&path, &format!("line {i}")).unwrap();
        }
        append(&path, "newest").unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert_eq!(raw.lines().count(), MAX_LINES);
        let loaded = load(&path);
        assert_eq!(loaded.len(), MAX_LINES);
        assert_eq!(loaded.first().unwrap(), "line 1");
        assert_eq!(loaded.last().unwrap(), "newest");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn append_repairs_loose_file_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("borril-history-mode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = path(&dir, "agent", "mode", "db");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        append(&path, "secret").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(load(&path), ["secret"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn malformed_trailing_line_is_ignored() {
        let dir =
            std::env::temp_dir().join(format!("borril-history-malformed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = path(&dir, "agent", "malformed", "db");
        append(&path, "good").unwrap();
        {
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            file.write_all(b"\"unterminated\n").unwrap();
        }
        assert_eq!(load(&path), ["good"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn private_connect_variants_stay_out_of_history() {
        let dir =
            std::env::temp_dir().join(format!("borril-history-private-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = path(&dir, "agent", "private", "db");
        assert!(is_private("  /connect sk-secret"));
        assert!(is_private("\t/connect\tkey"));
        assert!(is_private("/connect \tsecret"));
        assert!(is_private("  /CONNECT sk-secret"));
        assert!(is_private("/Connect\tkey"));
        assert!(is_private("\t/CONNECT \tsecret"));
        assert!(is_private(">> /connect sk-secret"));
        assert!(is_private("  >>  /CONNECT key"));
        assert!(!is_private("/connect"));
        assert!(!is_private("  /connect"));
        assert!(!is_private("/CONNECT"));
        assert!(!is_private("  /CONNECT"));
        assert!(!is_private("/connected sk-secret"));
        append(&path, "  /connect sk-secret").unwrap();
        append(&path, "\t/connect\tkey").unwrap();
        append(&path, "/connect \tsecret").unwrap();
        append(&path, "  /CONNECT sk-secret").unwrap();
        append(&path, "/Connect\tkey").unwrap();
        append(&path, "/connect").unwrap();
        append(&path, "  /connect").unwrap();
        append(&path, "  /CONNECT").unwrap();
        append(&path, ">> /connect sk-secret").unwrap();
        assert_eq!(load(&path), ["/connect", "  /connect", "  /CONNECT"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn appending_after_a_missing_newline_keeps_both_records_readable() {
        let dir =
            std::env::temp_dir().join(format!("borril-history-no-newline-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = path(&dir, "agent", "newline", "db");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "\"old record\"").unwrap();
        append(&path, "new record").unwrap();
        assert_eq!(load(&path), ["old record", "new record"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn append_skips_the_same_line_as_the_newest_record() {
        let dir =
            std::env::temp_dir().join(format!("borril-history-dedupe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = path(&dir, "agent", "dedupe", "db");
        append(&path, "first").unwrap();
        append(&path, "first").unwrap();
        append(&path, "second").unwrap();
        append(&path, "first").unwrap();
        assert_eq!(load(&path), ["first", "second", "first"]);
        append(&path, "first").unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert_eq!(raw.lines().count(), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn append_dedupes_the_newest_record_when_rotating() {
        let dir =
            std::env::temp_dir().join(format!("borril-history-dedupe-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = path(&dir, "agent", "dedupecap", "db");
        for i in 0..MAX_LINES {
            append(&path, &format!("line {i}")).unwrap();
        }
        let before = std::fs::read(&path).unwrap();
        append(&path, &format!("line {}", MAX_LINES - 1)).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let loaded = load(&path);
        assert_eq!(loaded.len(), MAX_LINES);
        assert_eq!(loaded.last().unwrap(), &format!("line {}", MAX_LINES - 1));

        let mut body = String::new();
        for i in 0..300 {
            let line = format!("old-{i:04}-{}", "z".repeat(7_900));
            body.push_str(&serde_json::to_string(&line).unwrap());
            body.push('\n');
        }
        std::fs::write(&path, body).unwrap();
        let newest = format!("old-0299-{}", "z".repeat(7_900));
        let before = std::fs::read(&path).unwrap();
        append(&path, &newest).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(load(&path).last(), Some(&newest));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_cleans_control_and_bidi_characters_from_stored_records() {
        let dir = std::env::temp_dir().join(format!("borril-history-clean-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = path(&dir, "agent", "clean", "db");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut body = String::new();
        for line in [
            "two\nlines",
            "héllo",
            "\u{1b}[31mred\u{1b}[0m \u{202e}flipped\u{2066} \u{7}bell",
        ] {
            body.push_str(&serde_json::to_string(line).unwrap());
            body.push('\n');
        }
        std::fs::write(&path, body).unwrap();
        assert_eq!(load(&path), ["two\nlines", "héllo", "red flipped bell"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_drops_the_history_file_and_ignores_a_missing_one() {
        let dir =
            std::env::temp_dir().join(format!("borril-history-remove-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = path(&dir, "agent", "remove", "db");
        append(&path, "hello").unwrap();
        assert!(path.is_file());
        remove(&dir, "agent", "remove", "db").unwrap();
        assert!(!path.exists());
        remove(&dir, "agent", "remove", "db").unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_removes_legacy_private_records_from_disk() {
        let dir =
            std::env::temp_dir().join(format!("borril-history-legacy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = path(&dir, "agent", "legacy", "db");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let secret = serde_json::to_string("/CONNECT sk-legacy-secret").unwrap();
        let kept = serde_json::to_string("hello").unwrap();
        std::fs::write(&path, format!("{secret}\n{kept}\n")).unwrap();
        assert_eq!(load(&path), ["hello"]);
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("sk-legacy-secret"), "{raw}");
        assert_eq!(raw, "\"hello\"\n");
        append(&path, "next").unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("sk-legacy-secret"), "{raw}");
        assert_eq!(load(&path), ["hello", "next"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_repairs_loose_permissions_without_rewriting_content() {
        use std::os::unix::fs::PermissionsExt;
        let dir =
            std::env::temp_dir().join(format!("borril-history-loadmode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = path(&dir, "agent", "loadmode", "db");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let body = "\"secret\"\n";
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(load(&path), ["secret"]);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), body);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn append_repairs_loose_permissions_even_for_a_duplicate_last_line() {
        use std::os::unix::fs::PermissionsExt;
        let dir =
            std::env::temp_dir().join(format!("borril-history-mode-dupe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = path(&dir, "agent", "modedupe", "db");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "\"secret\"\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        append(&path, "secret").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "\"secret\"\n");
        assert_eq!(load(&path), ["secret"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn repeated_appends_keep_complete_json_lines() {
        let dir =
            std::env::temp_dir().join(format!("borril-history-append-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = path(&dir, "agent", "append", "db");
        for i in 0..200 {
            let line = format!("line {i}\nsecond \"quoted\" \\ tab\t é");
            append(&path, &line).unwrap();
        }
        let raw = std::fs::read_to_string(&path).unwrap();
        let records: Vec<&str> = raw.lines().collect();
        assert_eq!(records.len(), 200);
        for (i, record) in records.iter().enumerate() {
            let parsed: String = serde_json::from_str(record).unwrap();
            assert_eq!(parsed, format!("line {i}\nsecond \"quoted\" \\ tab\t é"));
        }
        assert_eq!(load(&path).len(), 200);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_appends_keep_every_record() {
        let dir =
            std::env::temp_dir().join(format!("borril-history-concurrent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = path(&dir, "agent", "concurrent", "db");
        let handles: Vec<_> = (0..4)
            .map(|thread| {
                let path = path.clone();
                std::thread::spawn(move || {
                    for i in 0..20 {
                        append(&path, &format!("t{thread}-{i}")).unwrap();
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        let loaded = load(&path);
        assert_eq!(loaded.len(), 80);
        for thread in 0..4 {
            for i in 0..20 {
                assert!(
                    loaded.contains(&format!("t{thread}-{i}")),
                    "missing t{thread}-{i}"
                );
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn history_symlinks_are_refused_and_not_followed() {
        use std::os::unix::fs::symlink;
        let dir =
            std::env::temp_dir().join(format!("borril-history-nofollow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = path(&dir, "agent", "link", "db");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let target = dir.join("target.jsonl");
        std::fs::write(&target, "\"secret\"\n").unwrap();
        symlink(&target, &path).unwrap();
        let loaded = load_checked(&path);
        assert!(loaded.lines.is_empty());
        assert!(
            loaded
                .cleanup_error
                .as_deref()
                .is_some_and(|e| e.contains("regular file") || e.contains("safely")),
            "{:?}",
            loaded.cleanup_error
        );
        assert!(append(&path, "new").is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "\"secret\"\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn history_dir_is_tightened_and_cleanup_failure_is_reported() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("borril-history-dir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let first = path(&dir, "agent", "cleanup", "db");
        let parent = first.parent().unwrap();
        std::fs::create_dir_all(parent).unwrap();
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o755)).unwrap();
        let secret = serde_json::to_string("/CONNECT sk-legacy-secret").unwrap();
        std::fs::write(&first, format!("{secret}\n\"hello\"\n")).unwrap();
        assert_eq!(load(&first), ["hello"]);
        let mode = std::fs::metadata(parent).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        let raw = std::fs::read_to_string(&first).unwrap();
        assert!(!raw.contains("sk-legacy-secret"), "{raw}");

        let path2 = path(&dir, "agent", "blocked", "db");
        let parent2 = path2.parent().unwrap();
        std::fs::create_dir_all(parent2).unwrap();
        std::fs::write(&path2, format!("{secret}\n\"hello\"\n")).unwrap();
        std::fs::set_permissions(parent2, std::fs::Permissions::from_mode(0o500)).unwrap();
        let loaded = load_checked(&path2);
        assert_eq!(loaded.lines, ["hello"]);
        if current_uid() != Some(0) {
            assert!(
                loaded
                    .cleanup_error
                    .as_deref()
                    .is_some_and(|e| e.contains("could not be removed from disk")),
                "{:?}",
                loaded.cleanup_error
            );
            assert!(
                std::fs::read_to_string(&path2)
                    .unwrap()
                    .contains("sk-legacy-secret")
            );
        }
        std::fs::set_permissions(parent2, std::fs::Permissions::from_mode(0o700)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_shared_parent_directory_keeps_its_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir =
            std::env::temp_dir().join(format!("borril-history-shared-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o1777)).unwrap();
        let file = dir.join("history.jsonl");
        append(&file, "hello").unwrap();
        assert_eq!(load(&file), ["hello"]);
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o1777);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn postgres_identities_redact_passwords_and_match_local_and_attached_names() {
        let dir = Path::new("/data");
        let raw = path(dir, "agent", "ada", "postgres://ada:secret@db.local/app");
        let redacted = path(dir, "agent", "ada", "postgres://ada:***@db.local/app");
        let no_password = path(dir, "agent", "ada", "postgresql://ada@db.local/app");
        assert_eq!(raw, redacted);
        assert_eq!(raw, no_password);
        let query = path(
            dir,
            "agent",
            "ada",
            "postgres://ada:secret@db.local/app?sslmode=require&password=secret",
        );
        let query_redacted = path(
            dir,
            "agent",
            "ada",
            "postgres://ada:***@db.local/app?sslmode=require&password=***",
        );
        let query_plain = path(
            dir,
            "agent",
            "ada",
            "postgres://ada@db.local/app?sslmode=require",
        );
        assert_eq!(query, query_redacted);
        assert_eq!(query, query_plain);
        let schema = path(
            dir,
            "agent",
            "ada",
            "postgres://ada:***@db.local/app (schema tenant)",
        );
        let schema_other = path(
            dir,
            "agent",
            "ada",
            "postgres://ada:secret@db.local/app (schema tenant)",
        );
        assert_eq!(schema, schema_other);
        assert_ne!(raw, schema);
        assert_eq!(
            display_db("postgres://ada:secret@db.local/app?password=secret&sslmode=require"),
            "postgres://ada@db.local/app?sslmode=require"
        );
        assert_eq!(
            display_db("postgres://ada:***@db.local/app (schema tenant)"),
            "postgres://ada@db.local/app (schema tenant)"
        );
    }

    #[test]
    fn display_db_hides_encoded_query_passwords_and_userinfo_with_slashes() {
        for (raw, shown) in [
            (
                "postgres://ada@db.local/app?pass%77ord=s3cret&sslmode=require",
                "postgres://ada@db.local/app?sslmode=require",
            ),
            (
                "postgres://db.local/app?PASSWORD=s3cret",
                "postgres://db.local/app",
            ),
            (
                "postgres://db.local/app?sslpassword=s3cret&%70assword=s3cret",
                "postgres://db.local/app",
            ),
            (
                "postgresql://ada:s3/cr@et@db.local:5432/app",
                "postgres://ada@db.local:5432/app",
            ),
            (
                "mysql://ada:s3cret@db.local/app",
                "mysql://ada@db.local/app",
            ),
        ] {
            let got = display_db(raw);
            assert_eq!(got, shown, "{raw}");
            assert!(!got.contains("s3"), "{got}");
        }
    }

    #[test]
    fn stored_users_finds_history_files_of_one_agent_and_database() {
        let dir = std::env::temp_dir().join(format!("borril-history-users-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        append(&path(&dir, "agent", "ada", "db"), "hi").unwrap();
        append(&path(&dir, "agent", "bob-2", "db"), "hi").unwrap();
        append(&path(&dir, "agent", "cy", "other.db"), "hi").unwrap();
        append(&path(&dir, "other", "dee", "db"), "hi").unwrap();
        assert_eq!(stored_users(&dir, "agent", "db"), ["ada", "bob-2"]);
        remove(&dir, "agent", "ada", "db").unwrap();
        assert_eq!(stored_users(&dir, "agent", "db"), ["bob-2"]);
        assert!(stored_users(&dir.join("missing"), "agent", "db").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stored_users_recovers_long_and_unicode_names_from_the_header() {
        let dir =
            std::env::temp_dir().join(format!("borril-history-header-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let long = "a-very-long-user-name-that-is-over-twenty-four-characters";
        let unicode = "zoë: ünïcode/name";
        let long_path = path(&dir, "agent", long, "db");
        append_for(&long_path, long, "first").unwrap();
        append_for(&long_path, long, "second").unwrap();
        append_for(&path(&dir, "agent", unicode, "db"), unicode, "hi").unwrap();
        append_for(&path(&dir, "agent", "ada", "db"), "ada", "hi").unwrap();
        assert_eq!(stored_users(&dir, "agent", "db"), [long, "ada", unicode]);
        assert_eq!(load(&long_path), ["first", "second"]);
        let raw = std::fs::read_to_string(&long_path).unwrap();
        assert_eq!(raw.lines().count(), 3, "{raw}");
        assert_eq!(
            parse_header(raw.lines().next().unwrap()).as_deref(),
            Some(long)
        );
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(&long_path).unwrap().permissions().mode() & 0o777
        };
        assert_eq!(mode, 0o600);
        remove(&dir, "agent", unicode, "db").unwrap();
        assert_eq!(stored_users(&dir, "agent", "db"), [long, "ada"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_files_without_a_header_stay_readable_and_gain_one_on_append() {
        let dir =
            std::env::temp_dir().join(format!("borril-history-headerless-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let user = "a-legacy-user-name-longer-than-the-file-name";
        let legacy = path(&dir, "agent", user, "db");
        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        std::fs::write(&legacy, "\"old one\"\n\"old two\"\n").unwrap();
        let short = path(&dir, "agent", "bob", "db");
        std::fs::write(&short, "\"hi\"\n").unwrap();
        assert_eq!(load(&legacy), ["old one", "old two"]);
        assert_eq!(stored_users(&dir, "agent", "db"), ["bob"]);
        append_for(&legacy, user, "new").unwrap();
        assert_eq!(load(&legacy), ["old one", "old two", "new"]);
        assert_eq!(stored_users(&dir, "agent", "db"), [user, "bob"]);
        let raw = std::fs::read_to_string(&legacy).unwrap();
        assert_eq!(
            parse_header(raw.lines().next().unwrap()).as_deref(),
            Some(user)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_header_survives_rotation_and_cleanup_rewrites() {
        let dir =
            std::env::temp_dir().join(format!("borril-history-rotate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let user = "someone with spaces and a rather long name";
        let file = path(&dir, "agent", user, "db");
        for i in 0..=MAX_LINES {
            append_for(&file, user, &format!("line {i}")).unwrap();
        }
        let loaded = load(&file);
        assert_eq!(loaded.len(), MAX_LINES);
        assert_eq!(loaded.last().unwrap(), &format!("line {MAX_LINES}"));
        let raw = std::fs::read_to_string(&file).unwrap();
        assert_eq!(raw.lines().count(), MAX_LINES + 1);
        let mut body = raw.clone();
        body.push_str("\"broken\n");
        std::fs::write(&file, body).unwrap();
        assert_eq!(load(&file).len(), MAX_LINES);
        let raw = std::fs::read_to_string(&file).unwrap();
        assert!(!raw.contains("broken"));
        assert_eq!(
            parse_header(raw.lines().next().unwrap()).as_deref(),
            Some(user)
        );
        assert_eq!(stored_users(&dir, "agent", "db"), [user]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
