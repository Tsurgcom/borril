use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use borril_runtime::{BorrilStore, SqliteStore};

use crate::sys::{ExclusiveFileLock, acquire_db_lock};

/// Where the daemon keeps its state, parsed from `--db` or `BORRIL_DB`.
#[derive(Clone, PartialEq, Eq)]
pub enum StoreLocation {
    /// An in-memory SQLite database that is gone when the daemon exits: `:memory:`.
    Memory,
    /// A SQLite database file: a plain path or `sqlite://PATH`.
    Sqlite(PathBuf),
    /// A PostgreSQL database: `postgres://…` or `postgresql://…`.
    Postgres(String),
}

/// A store opened by [`StoreLocation::open`], holding the daemon's exclusive claim on it.
pub struct OpenStore {
    /// The opened store.
    pub store: Arc<dyn BorrilStore>,
    _lock: Option<ExclusiveFileLock>,
}

impl StoreLocation {
    /// Parses a `--db` value.
    ///
    /// # Errors
    ///
    /// Returns a message when the value is empty or names a scheme the daemon doesn't know.
    pub fn parse(value: &str) -> Result<Self, String> {
        if value.is_empty() {
            return Err("--db needs a path, :memory: or a database URL".into());
        }
        if value == ":memory:" {
            return Ok(Self::Memory);
        }
        let Some((scheme, rest)) = value.split_once("://") else {
            return Ok(Self::Sqlite(PathBuf::from(value)));
        };
        let is_scheme = scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
        if !is_scheme {
            return Ok(Self::Sqlite(PathBuf::from(value)));
        }
        match scheme.to_ascii_lowercase().as_str() {
            "sqlite" if rest.is_empty() => Err("sqlite:// needs a file path".into()),
            "sqlite" if rest == ":memory:" => Ok(Self::Memory),
            "sqlite" => Ok(Self::Sqlite(PathBuf::from(rest))),
            "postgres" | "postgresql" => Ok(Self::Postgres(value.to_string())),
            other => Err(format!(
                "unsupported --db scheme '{other}': use a file path, sqlite://PATH, :memory: or postgres://"
            )),
        }
    }

    /// Returns the sandbox root used when `--sandbox-root` isn't given, and whether it is
    /// temporary and removed on exit.
    ///
    /// # Errors
    ///
    /// Returns a message when the location has no file to put the sandbox next to and the
    /// sandbox must outlive the daemon.
    pub fn default_sandbox_root(&self) -> Result<(PathBuf, bool), String> {
        match self {
            Self::Memory => Ok((
                std::env::temp_dir().join(format!("borril-sandbox-{}", std::process::id())),
                true,
            )),
            Self::Sqlite(path) => {
                let mut root = path.clone().into_os_string();
                root.push(".sandbox");
                Ok((PathBuf::from(root), false))
            }
            Self::Postgres(_) => {
                Err("--sandbox-root is required when --db is a PostgreSQL database".into())
            }
        }
    }

    /// Opens the store and claims it for this daemon alone.
    ///
    /// # Errors
    ///
    /// Returns an error when another daemon holds the store, when it can't be opened, or when
    /// this build has no backend for the location.
    pub fn open(&self) -> Result<OpenStore, Box<dyn std::error::Error>> {
        match self {
            Self::Memory => Ok(OpenStore {
                store: Arc::new(SqliteStore::open_in_memory()?),
                _lock: None,
            }),
            Self::Sqlite(path) => {
                let lock = acquire_db_lock(path)?;
                Ok(OpenStore {
                    store: Arc::new(SqliteStore::open_file(path)?),
                    _lock: Some(lock),
                })
            }
            Self::Postgres(_) => {
                Err(format!("{self}: this borrild has no PostgreSQL support").into())
            }
        }
    }
}

impl fmt::Debug for StoreLocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Memory => f.write_str("Memory"),
            Self::Sqlite(path) => f.debug_tuple("Sqlite").field(path).finish(),
            Self::Postgres(url) => f.debug_tuple("Postgres").field(&redact_url(url)).finish(),
        }
    }
}

impl fmt::Display for StoreLocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Memory => f.write_str(":memory:"),
            Self::Sqlite(path) => write!(f, "{}", path.display()),
            Self::Postgres(url) => f.write_str(&redact_url(url)),
        }
    }
}

fn redact_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let (authority, tail) = match rest.find(['/', '?', '#']) {
        Some(at) => rest.split_at(at),
        None => (rest, ""),
    };
    let authority = match authority.rsplit_once('@') {
        Some((userinfo, host)) => match userinfo.split_once(':') {
            Some((user, _)) => format!("{user}:***@{host}"),
            None => format!("{userinfo}@{host}"),
        },
        None => authority.to_string(),
    };
    let tail = match tail.split_once('?') {
        Some((path, query)) => {
            let query: Vec<String> = query
                .split('&')
                .map(|pair| match pair.split_once('=') {
                    Some((key, _)) if key.eq_ignore_ascii_case("password") => format!("{key}=***"),
                    _ => pair.to_string(),
                })
                .collect();
            format!("{path}?{}", query.join("&"))
        }
        None => tail.to_string(),
    };
    format!("{scheme}://{authority}{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn db_values_parse_to_their_backend() {
        assert_eq!(StoreLocation::parse(":memory:"), Ok(StoreLocation::Memory));
        assert_eq!(
            StoreLocation::parse("sqlite://:memory:"),
            Ok(StoreLocation::Memory)
        );
        assert_eq!(
            StoreLocation::parse("borril.db"),
            Ok(StoreLocation::Sqlite("borril.db".into()))
        );
        assert_eq!(
            StoreLocation::parse("sqlite:///var/lib/borril.db"),
            Ok(StoreLocation::Sqlite("/var/lib/borril.db".into()))
        );
        assert_eq!(
            StoreLocation::parse("./odd://name.db"),
            Ok(StoreLocation::Sqlite("./odd://name.db".into()))
        );
        assert_eq!(
            StoreLocation::parse("postgresql://u:p@h/db"),
            Ok(StoreLocation::Postgres("postgresql://u:p@h/db".into()))
        );
        assert!(StoreLocation::parse("").is_err());
        assert!(StoreLocation::parse("sqlite://").is_err());
        assert!(StoreLocation::parse("mysql://h/db").is_err());
    }

    #[test]
    fn postgres_urls_are_shown_without_passwords() {
        let shown = |url: &str| StoreLocation::Postgres(url.into()).to_string();
        assert_eq!(
            shown("postgres://app:s3cr3t@db.internal:5432/borril?sslmode=require&password=x"),
            "postgres://app:***@db.internal:5432/borril?sslmode=require&password=***"
        );
        assert_eq!(
            shown("postgres://app@db/borril"),
            "postgres://app@db/borril"
        );
        assert_eq!(shown("postgres://db/borril"), "postgres://db/borril");
        assert_eq!(shown("postgres://a:b:c@d@host"), "postgres://a:***@host");
    }

    #[test]
    fn a_postgres_location_is_refused_and_needs_a_sandbox_root() {
        let location = StoreLocation::Postgres("postgres://app:s3cr3t@db/borril".into());
        let error = location.open().err().unwrap().to_string();
        assert!(error.contains("PostgreSQL"));
        assert!(!error.contains("s3cr3t"));
        assert!(!format!("{location:?}").contains("s3cr3t"));
        assert!(location.default_sandbox_root().is_err());
        assert_eq!(
            StoreLocation::Sqlite("/data/borril.db".into()).default_sandbox_root(),
            Ok(("/data/borril.db.sandbox".into(), false))
        );
        assert!(StoreLocation::Memory.default_sandbox_root().unwrap().1);
    }
}
