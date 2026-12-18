//! Lock-file and atomic-write helpers shared by Borril's plugins and agent.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// The suffix appended to a lock file's path.
pub const LOCK_SUFFIX: &str = ".lock";

/// How an atomic write sets the permissions of the file it replaces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AtomicPermissions {
    /// Keep the permissions of an existing target; new files get the process default.
    Preserve,
    /// Give the file owner read and write permission only (0600).
    Private,
}

/// Creates `path` and its parents with owner-only permissions (0700).
///
/// Parent directories that already exist keep their permissions.
///
/// # Errors
///
/// Returns the error from creating any directory.
pub fn create_private_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

/// Returns the lock file path for `path`: `path` with [`LOCK_SUFFIX`] appended.
pub fn lock_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(LOCK_SUFFIX);
    PathBuf::from(name)
}

/// Opens or creates the lock file at `path` with owner-only permissions (0600).
///
/// Returns the open file and whether this call created it. The file is opened without
/// truncation and is not locked; use [`File::lock_shared`] or [`File::lock`] on it.
///
/// # Errors
///
/// Returns the error from opening or creating the lock file.
pub fn open_lock(path: &Path) -> io::Result<(File, bool)> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut options = OpenOptions::new();
    options.read(true).write(true).mode(0o600);
    loop {
        match options.clone().create_new(true).open(path) {
            Ok(file) => return Ok((file, true)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        match options.open(path) {
            Ok(file) => return Ok((file, false)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
}

/// Replaces `path` with `bytes` atomically by writing a temporary file in the same directory,
/// syncing it, and renaming it over `path`.
///
/// The temporary file is created exclusively with a mode of 0600 until its final
/// permissions are set. It is removed when the write fails.
///
/// # Errors
///
/// Returns the error from creating, writing, syncing or renaming the temporary file.
pub fn write_atomic(path: &Path, bytes: &[u8], permissions: AtomicPermissions) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    for attempt in 0..1000 {
        let temp = dir.join(format!(".{file_name}.tmp.{}.{attempt}", std::process::id()));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        if permissions == AtomicPermissions::Private {
            options.mode(0o600);
        }
        let mut file = match options.open(&temp) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };
        let result = (|| {
            file.write_all(bytes)?;
            file.sync_all()?;
            if permissions == AtomicPermissions::Preserve
                && let Ok(meta) = std::fs::metadata(path)
            {
                std::fs::set_permissions(&temp, meta.permissions())?;
            }
            drop(file);
            std::fs::rename(&temp, path)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        return result;
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!(
            "could not create a temporary file next to {}",
            path.display()
        ),
    ))
}
