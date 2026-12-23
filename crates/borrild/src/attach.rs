//! The attach socket: how a second process finds and joins the one that holds a database.
//!
//! The process that holds a SQLite database's lock also listens on an owner-only Unix socket
//! whose name is derived from the database's canonical path. A process that opens the same
//! database tries that socket first and, when it answers, works as a client of the holder
//! instead of failing on the lock.

use crate::methods::PeerRole;
use crate::server::{DaemonState, serve_connection_as};
use crate::sys;
use sha2::{Digest, Sha256};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::net::UnixStream;
use tokio_util::sync::CancellationToken;

/// The directory that holds attach sockets: `$XDG_RUNTIME_DIR/borril`, else
/// `/tmp/borril-UID`.
pub fn default_dir() -> PathBuf {
    match std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        Some(runtime) => PathBuf::from(runtime).join("borril"),
        None => PathBuf::from("/tmp").join(format!("borril-{}", sys::current_euid())),
    }
}

/// The attach socket of the database at `db`, in `dir`.
///
/// The name is a hash of the database's canonical path, so every spelling of the path finds
/// the same socket and the socket path stays short.
///
/// # Errors
///
/// Returns an error when `db` does not exist.
pub fn socket_path_in(dir: &Path, db: &Path) -> io::Result<PathBuf> {
    let canonical = std::fs::canonicalize(db)?;
    let digest = Sha256::digest(canonical.as_os_str().as_encoded_bytes());
    let name: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    Ok(dir.join(format!("attach-{name}.sock")))
}

/// The attach socket of the database at `db`, in [`default_dir`].
///
/// # Errors
///
/// Returns an error when `db` does not exist.
pub fn socket_path(db: &Path) -> io::Result<PathBuf> {
    socket_path_in(&default_dir(), db)
}

/// How many processes are attached to the one that serves an attach socket.
#[derive(Clone, Debug, Default)]
pub struct AttachedClients(Arc<AtomicUsize>);

impl AttachedClients {
    /// The number of connections open now.
    pub fn count(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }

    fn joined(&self) -> AttachedClient {
        self.0.fetch_add(1, Ordering::SeqCst);
        AttachedClient(self.0.clone())
    }
}

struct AttachedClient(Arc<AtomicUsize>);

impl Drop for AttachedClient {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Creates `dir` private to this user, or checks that it already is.
///
/// The directory must be a real directory, not a link, owned by this user and closed to
/// everyone else, because the sockets in it give control of agents.
///
/// # Errors
///
/// Returns an error when the directory can't be created or is not private.
pub fn prepare_dir(dir: &Path) -> io::Result<()> {
    if std::fs::symlink_metadata(dir).is_err() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
    }
    let meta = std::fs::symlink_metadata(dir)?;
    let private = meta.file_type().is_dir()
        && meta.uid() == sys::current_euid()
        && meta.permissions().mode() & 0o077 == 0;
    if !private {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "refusing the attach directory {}: it must be a directory owned by uid {} with \
                 mode 0700",
                dir.display(),
                sys::current_euid()
            ),
        ));
    }
    Ok(())
}

/// Whether a peer with `peer_uid` may attach: only the user the owner runs as.
///
/// The daemon's `--allow-uid` list does not apply here: attaching shares one user's agents
/// between that user's own terminals.
pub fn peer_permitted(peer_uid: u32, own_uid: u32) -> bool {
    peer_uid == own_uid
}

/// Listens on the attach socket at `socket` and serves each permitted peer as a client of
/// `state` until `shutdown` is cancelled, then removes the socket.
///
/// The caller must hold the database's lock: whatever is at `socket` is then stale and is
/// replaced.
///
/// # Errors
///
/// Returns an error when the directory is not private or the socket can't be bound.
pub fn serve(
    state: Arc<DaemonState>,
    socket: &Path,
    shutdown: CancellationToken,
) -> io::Result<tokio::task::JoinHandle<()>> {
    if let Some(dir) = socket.parent() {
        prepare_dir(dir)?;
    }
    match std::fs::remove_file(socket) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let listener = sys::bind_private_unix_listener(socket)?;
    let socket = socket.to_path_buf();
    let own = sys::current_euid();
    let tasks = state.tasks.clone();
    Ok(tokio::spawn(async move {
        let connections = CancellationToken::new();
        let mut backoff = crate::AcceptBackoff::default();
        loop {
            let accepted = tokio::select! {
                biased;
                () = shutdown.cancelled() => break,
                accepted = listener.accept() => accepted,
            };
            let stream = match accepted {
                Ok((stream, _)) => {
                    backoff.succeeded();
                    stream
                }
                Err(e) => {
                    if backoff.failed() {
                        tracing::error!(error = %e, "attach socket accept failed; retrying until it succeeds");
                    }
                    backoff.pause(&shutdown).await;
                    continue;
                }
            };
            let permitted = stream
                .peer_cred()
                .is_ok_and(|cred| peer_permitted(cred.uid(), own));
            if !permitted {
                tracing::warn!("refused an attach connection from another user");
                continue;
            }
            let (reader, writer) = stream.into_split();
            let client = state.config.attached_clients.joined();
            let serving = serve_connection_as(
                reader,
                writer,
                state.clone(),
                connections.clone(),
                PeerRole::Client,
            );
            tasks.spawn(async move {
                serving.await;
                drop(client);
            });
        }
        drop(listener);
        let _ = std::fs::remove_file(&socket);
        connections.cancel();
    }))
}

/// Connects to the attach socket at `socket` and checks that the process behind it runs as
/// this user.
///
/// # Errors
///
/// Returns the connection error, or [`io::ErrorKind::PermissionDenied`] when another user
/// serves the socket.
pub async fn connect(socket: &Path) -> io::Result<UnixStream> {
    let stream = UnixStream::connect(socket).await?;
    let server = stream.peer_cred()?.uid();
    if server != sys::current_euid() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} is served by uid {server}, not this user",
                socket.display()
            ),
        ));
    }
    Ok(stream)
}

/// Where a coding agent keeps one conversation per user for the project at `project`.
///
/// The database lives outside the work tree, under `$BORRIL_HOME/projects`, else
/// `$XDG_DATA_HOME/borril/projects`, else `~/.local/share/borril/projects`, in a directory
/// named after the project and a hash of its canonical path. `var` reads the environment.
///
/// # Errors
///
/// Returns an error when `project` does not exist or no data directory can be found.
pub fn project_db_path(
    project: &Path,
    var: impl Fn(&str) -> Option<String>,
) -> Result<PathBuf, String> {
    let data = borril_runtime::paths::data_dir(&var)
        .ok_or_else(|| "no place for the project database; set BORRIL_HOME".to_string())?;
    let canonical = std::fs::canonicalize(project)
        .map_err(|e| format!("cannot resolve {}: {e}", project.display()))?;
    let digest = Sha256::digest(canonical.as_os_str().as_encoded_bytes());
    let hash: String = digest[..6].iter().map(|b| format!("{b:02x}")).collect();
    let name: String = canonical
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "root".into())
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .take(40)
        .collect();
    Ok(data
        .join("projects")
        .join(format!("{name}-{hash}"))
        .join("agent.borril.db"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "borrild_attach_{name}_{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn a_failing_accept_logs_once_per_burst_and_pauses() {
        let mut backoff = crate::AcceptBackoff::default();
        assert!(backoff.failed());
        assert!(!backoff.failed());
        assert!(!backoff.failed());
        backoff.succeeded();
        assert!(backoff.failed());

        let running = CancellationToken::new();
        let started = std::time::Instant::now();
        backoff.pause(&running).await;
        assert!(started.elapsed() >= std::time::Duration::from_millis(50));

        let stopped = CancellationToken::new();
        stopped.cancel();
        let started = std::time::Instant::now();
        backoff.pause(&stopped).await;
        assert!(started.elapsed() < std::time::Duration::from_millis(50));
    }

    #[test]
    fn only_the_same_user_may_attach() {
        assert!(peer_permitted(1000, 1000));
        assert!(!peer_permitted(1001, 1000));
        assert!(!peer_permitted(0, 1000));
    }

    #[test]
    fn every_spelling_of_a_database_finds_one_short_socket() {
        let dir = temp("names");
        let db = dir.join("agent.db");
        std::fs::write(&db, b"").unwrap();
        let sockets = dir.join("run");
        let plain = socket_path_in(&sockets, &db).unwrap();
        let dotted = socket_path_in(&sockets, &dir.join(".").join("agent.db")).unwrap();
        assert_eq!(plain, dotted);
        assert!(plain.file_name().unwrap().len() < 40);
        let other = dir.join("other.db");
        std::fs::write(&other, b"").unwrap();
        assert_ne!(plain, socket_path_in(&sockets, &other).unwrap());
        assert!(socket_path_in(&sockets, &dir.join("missing.db")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_socket_directory_must_be_private_and_not_a_link() {
        let dir = temp("private");
        let made = dir.join("run");
        prepare_dir(&made).unwrap();
        assert_eq!(
            std::fs::metadata(&made).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let open = dir.join("open");
        std::fs::create_dir(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(prepare_dir(&open).is_err());
        let link = dir.join("link");
        std::os::unix::fs::symlink(&made, &link).unwrap();
        assert!(prepare_dir(&link).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_project_database_lives_outside_the_project_and_follows_the_data_home() {
        let dir = temp("project");
        let project = dir.join("my app");
        std::fs::create_dir(&project).unwrap();
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == name)
                    .map(|(_, v)| v.to_string())
            }
        };
        let home =
            project_db_path(&project, env(&[("BORRIL_HOME", "/b"), ("HOME", "/h")])).unwrap();
        assert!(home.starts_with("/b/projects"));
        assert_eq!(home.file_name().unwrap(), "agent.borril.db");
        let dirname = home
            .parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy();
        assert!(dirname.starts_with("my_app-"), "{dirname}");
        let xdg =
            project_db_path(&project, env(&[("XDG_DATA_HOME", "/x"), ("HOME", "/h")])).unwrap();
        assert!(xdg.starts_with("/x/borril/projects"));
        let fallback = project_db_path(&project, env(&[("HOME", "/h")])).unwrap();
        assert!(fallback.starts_with("/h/.local/share/borril/projects"));
        assert_eq!(
            fallback.parent().unwrap().file_name(),
            xdg.parent().unwrap().file_name()
        );
        assert!(project_db_path(&project, env(&[])).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
