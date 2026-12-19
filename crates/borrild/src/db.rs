use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use borril_runtime::{
    BorrilStore, SchemaStatus, SqliteOptions, SqliteStore, UpgradePolicy, UpgradeReport,
};

use crate::sys::{ExclusiveFileLock, acquire_db_lock};

/// Where the daemon keeps its state, parsed from `--db` or `BORRIL_DB`.
#[derive(Clone, PartialEq, Eq)]
pub enum StoreLocation {
    /// An in-memory SQLite database that is gone when the daemon exits: `:memory:`.
    Memory,
    /// A SQLite database file: a plain path or `sqlite://PATH`.
    Sqlite(PathBuf),
    /// A PostgreSQL database: `postgres://…` or `postgresql://…`.
    Postgres {
        /// The connection URL.
        url: String,
        /// The schema that holds the tables, created when missing, or `None` for the first
        /// schema on the connection's `search_path`.
        schema: Option<String>,
    },
}

/// Checks a `--db-schema` name: 1 to 63 lowercase ASCII letters, digits and underscores,
/// starting with a letter or underscore, and not starting with `pg_`.
///
/// # Errors
///
/// Returns a message naming what is wrong with `name`.
pub fn check_schema_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("--db-schema needs a schema name".into());
    }
    let valid = name.len() <= 63
        && name.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        && !name.starts_with("pg_");
    if valid {
        Ok(())
    } else {
        Err(format!(
            "invalid --db-schema '{name}': use up to 63 lowercase letters, digits and underscores, starting with a letter or underscore and not with pg_"
        ))
    }
}

/// Another process holds the lock of the SQLite database at `path`.
///
/// [`StoreLocation::open`] and [`launch`](crate::launch::launch) fail with this error, so a
/// caller can attach to the holder instead.
#[derive(Debug)]
pub struct DatabaseHeld {
    /// The database file.
    pub path: PathBuf,
    /// The lock error.
    pub source: std::io::Error,
}

impl fmt::Display for DatabaseHeld {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.path.display(), self.source)
    }
}

impl std::error::Error for DatabaseHeld {}

/// A store opened by [`StoreLocation::open`], holding the daemon's exclusive claim on it.
pub struct OpenStore {
    /// The opened store.
    pub store: Arc<dyn BorrilStore>,
    _lock: Option<ExclusiveFileLock>,
    _owner: Option<OwnerWatchdog>,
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
            "postgres" | "postgresql" => Ok(Self::Postgres {
                url: value.to_string(),
                schema: None,
            }),
            other => Err(format!(
                "unsupported --db scheme '{other}': use a file path, sqlite://PATH, :memory: or postgres://"
            )),
        }
    }

    /// Puts a PostgreSQL store's tables in `schema`, created when missing.
    ///
    /// # Errors
    ///
    /// Returns a message when `schema` is not a valid name or the location is not a
    /// PostgreSQL database.
    pub fn with_schema(self, schema: Option<String>) -> Result<Self, String> {
        let Some(name) = schema else {
            return Ok(self);
        };
        check_schema_name(&name)?;
        match self {
            Self::Postgres { url, .. } => Ok(Self::Postgres {
                url,
                schema: Some(name),
            }),
            other => Err(format!(
                "--db-schema needs a postgres:// database, but the database is {other}"
            )),
        }
    }

    #[cfg(feature = "postgres")]
    fn postgres_options(schema: &Option<String>) -> borril_runtime::PostgresOptions {
        borril_runtime::PostgresOptions {
            schema: schema.clone(),
            ..borril_runtime::PostgresOptions::default()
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
            Self::Postgres { .. } => {
                Err("--sandbox-root is required when --db is a PostgreSQL database".into())
            }
        }
    }

    /// Returns where the `coding` plugin keeps file checkpoints when no directory is given:
    /// next to a SQLite file, made absolute against the working directory, in a per-process temporary directory for `:memory:`, and
    /// nowhere for PostgreSQL, whose daemons may run on several hosts.
    pub fn default_checkpoints_dir(&self) -> Option<PathBuf> {
        match self {
            Self::Memory => Some(
                std::env::temp_dir().join(format!("borril-checkpoints-{}", std::process::id())),
            ),
            Self::Sqlite(path) => {
                let mut dir = std::path::absolute(path)
                    .unwrap_or_else(|_| path.clone())
                    .into_os_string();
                dir.push(".checkpoints");
                Some(PathBuf::from(dir))
            }
            Self::Postgres { .. } => None,
        }
    }

    /// Reads the store's schema version without changing anything.
    ///
    /// # Errors
    ///
    /// Returns an error for `:memory:`, a missing file or an unreachable server.
    pub async fn schema_status(&self) -> Result<SchemaStatus, String> {
        match self {
            Self::Memory => Err("an in-memory database has nothing to upgrade".into()),
            Self::Sqlite(path) => SqliteStore::schema_status(path).map_err(|e| e.to_string()),
            #[cfg(feature = "postgres")]
            Self::Postgres { url, schema } => {
                borril_runtime::PostgresStore::schema_status(url, &Self::postgres_options(schema))
                    .await
                    .map_err(|e| format!("{self}: {e}"))
            }
            #[cfg(not(feature = "postgres"))]
            Self::Postgres { .. } => Err(format!(
                "{self}: this borrild was built without PostgreSQL support"
            )),
        }
    }

    /// Upgrades the store to this build's schema, holding the daemon's lock on a SQLite file
    /// so no daemon serves it meanwhile.
    ///
    /// # Errors
    ///
    /// Returns an error when a daemon holds the store, or when the upgrade or its checks fail.
    pub async fn upgrade(&self) -> Result<UpgradeReport, String> {
        match self {
            Self::Memory => Err("an in-memory database has nothing to upgrade".into()),
            Self::Sqlite(path) => {
                let _lock = acquire_db_lock(path).map_err(|e| e.to_string())?;
                SqliteStore::upgrade_file(path).map_err(|e| e.to_string())
            }
            #[cfg(feature = "postgres")]
            Self::Postgres { url, schema } => {
                borril_runtime::PostgresStore::upgrade(url, &Self::postgres_options(schema))
                    .await
                    .map_err(|e| format!("{self}: {e}"))
            }
            #[cfg(not(feature = "postgres"))]
            Self::Postgres { .. } => Err(format!(
                "{self}: this borrild was built without PostgreSQL support"
            )),
        }
    }

    /// Opens the store for reading only, without locking, migrating or writing it.
    ///
    /// A PostgreSQL store is checked for this build's schema version without creating or
    /// upgrading anything. A missing SQLite file opens as an empty temporary store and
    /// creates no file.
    ///
    /// # Errors
    ///
    /// Returns an error when the store cannot be read, has another schema version, or this
    /// build has no backend for the location.
    pub async fn open_read_only(&self) -> Result<OpenStore, Box<dyn std::error::Error>> {
        match self {
            Self::Memory => Ok(OpenStore {
                store: Arc::new(SqliteStore::open_in_memory()?),
                _lock: None,
                _owner: None,
            }),
            Self::Sqlite(path) => {
                let store = if path.is_file() {
                    Arc::new(SqliteStore::open_file_read_only(path)?) as Arc<dyn BorrilStore>
                } else {
                    Arc::new(SqliteStore::open_in_memory()?) as Arc<dyn BorrilStore>
                };
                Ok(OpenStore {
                    store,
                    _lock: None,
                    _owner: None,
                })
            }
            #[cfg(feature = "postgres")]
            Self::Postgres { url, schema } => {
                let store = borril_runtime::PostgresStore::connect_read_only(
                    url,
                    borril_runtime::PostgresOptions {
                        upgrade: UpgradePolicy::Explicit,
                        ..Self::postgres_options(schema)
                    },
                )
                .await
                .map_err(|e| format!("{self}: {e}"))?;
                Ok(OpenStore {
                    store: Arc::new(store),
                    _lock: None,
                    _owner: None,
                })
            }
            #[cfg(not(feature = "postgres"))]
            Self::Postgres { .. } => Err(format!(
                "{self}: this borrild was built without PostgreSQL support (cargo feature `postgres`)"
            )
            .into()),
        }
    }

    /// Opens the store and claims it for this daemon alone.
    ///
    /// # Errors
    ///
    /// Returns an error when another daemon holds the store, when it can't be opened, or when
    /// this build has no backend for the location.
    pub async fn open(
        &self,
        upgrade: UpgradePolicy,
    ) -> Result<OpenStore, Box<dyn std::error::Error>> {
        match self {
            Self::Memory => Ok(OpenStore {
                store: Arc::new(SqliteStore::open_in_memory()?),
                _lock: None,
                _owner: None,
            }),
            Self::Sqlite(path) => {
                let lock = acquire_db_lock(path).map_err(|source| {
                    if source.kind() == std::io::ErrorKind::AddrInUse {
                        Box::new(DatabaseHeld {
                            path: path.clone(),
                            source,
                        }) as Box<dyn std::error::Error>
                    } else {
                        Box::new(source)
                    }
                })?;
                Ok(OpenStore {
                    store: Arc::new(SqliteStore::open_file_with_options(
                        path,
                        SqliteOptions {
                            upgrade,
                            ..SqliteOptions::default()
                        },
                    )?),
                    _lock: Some(lock),
                    _owner: None,
                })
            }
            #[cfg(feature = "postgres")]
            Self::Postgres { url, schema } => {
                let store = borril_runtime::PostgresStore::connect_with_options(
                    url,
                    borril_runtime::PostgresOptions {
                        upgrade,
                        ..Self::postgres_options(schema)
                    },
                )
                .await
                    .map_err(|e| format!("{self}: {e}"))?;
                let lock = store.lock_exclusive().await.map_err(|e| match e {
                    borril_runtime::StoreError::AlreadyLeased { .. } => {
                        format!("{self}: another borrild is using this database schema")
                    }
                    other => format!("{self}: {other}"),
                })?;
                let shown = self.to_string();
                let watchdog = tokio::spawn(async move {
                    lock.lost().await;
                    tracing::error!(
                        "{shown}: lost the connection that holds this daemon's claim on the store"
                    );
                    std::process::exit(1);
                });
                Ok(OpenStore {
                    store: Arc::new(store),
                    _lock: None,
                    _owner: Some(OwnerWatchdog(watchdog)),
                })
            }
            #[cfg(not(feature = "postgres"))]
            Self::Postgres { .. } => Err(format!(
                "{self}: this borrild was built without PostgreSQL support (cargo feature `postgres`)"
            )
            .into()),
        }
    }
}

struct OwnerWatchdog(tokio::task::JoinHandle<()>);

impl Drop for OwnerWatchdog {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl fmt::Debug for StoreLocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Memory => f.write_str("Memory"),
            Self::Sqlite(path) => f.debug_tuple("Sqlite").field(path).finish(),
            Self::Postgres { url, schema } => f
                .debug_struct("Postgres")
                .field("url", &redact_url(url))
                .field("schema", schema)
                .finish(),
        }
    }
}

impl fmt::Display for StoreLocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Memory => f.write_str(":memory:"),
            Self::Sqlite(path) => write!(f, "{}", path.display()),
            Self::Postgres {
                url,
                schema: Some(schema),
            } => write!(f, "{} (schema {schema})", redact_url(url)),
            Self::Postgres { url, schema: None } => f.write_str(&redact_url(url)),
        }
    }
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let hex = |b: u8| char::from(b).to_digit(16);
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(high), Some(low)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
        {
            out.push(u8::try_from(high * 16 + low).unwrap_or(b'%'));
            i += 3;
            continue;
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Whether `key`, a query parameter name from a database URL, names a password once it is
/// percent-decoded, so the parameter's value must never be shown.
pub fn is_secret_url_key(key: &str) -> bool {
    let key = percent_decode(key);
    let key = key.trim();
    ["password", "sslpassword"]
        .iter()
        .any(|secret| key.eq_ignore_ascii_case(secret))
}

fn redact_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let query_at = rest.find(['?', '#']).unwrap_or(rest.len());
    let (userinfo, rest) = match rest[..query_at].rfind('@') {
        Some(at) => (Some(&rest[..at]), &rest[at + 1..]),
        None => (None, rest),
    };
    let (host, tail) = rest.split_at(rest.find(['/', '?', '#']).unwrap_or(rest.len()));
    let authority = match userinfo {
        Some(userinfo) => match userinfo.split_once(':') {
            Some((user, _)) => format!("{user}:***@{host}"),
            None => format!("{userinfo}@{host}"),
        },
        None => host.to_string(),
    };
    let tail = match tail.split_once('?') {
        Some((path, query)) => {
            let query: Vec<String> = query
                .split('&')
                .map(|pair| match pair.split_once('=') {
                    Some((key, _)) if is_secret_url_key(key) => format!("{key}=***"),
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
            Ok(postgres("postgresql://u:p@h/db"))
        );
        assert!(StoreLocation::parse("").is_err());
        assert!(StoreLocation::parse("sqlite://").is_err());
        assert!(StoreLocation::parse("mysql://h/db").is_err());
    }

    fn postgres(url: &str) -> StoreLocation {
        StoreLocation::Postgres {
            url: url.into(),
            schema: None,
        }
    }

    #[test]
    fn a_schema_is_kept_for_postgres_and_refused_elsewhere() {
        let located = postgres("postgres://app:s3cr3t@db/borril")
            .with_schema(Some("support_desk".into()))
            .unwrap();
        assert_eq!(
            located,
            StoreLocation::Postgres {
                url: "postgres://app:s3cr3t@db/borril".into(),
                schema: Some("support_desk".into()),
            }
        );
        assert_eq!(
            located.to_string(),
            "postgres://app:***@db/borril (schema support_desk)"
        );
        assert_eq!(
            postgres("postgres://db/borril").with_schema(None),
            Ok(postgres("postgres://db/borril"))
        );
        let sqlite = StoreLocation::Sqlite("borril.db".into())
            .with_schema(Some("support".into()))
            .unwrap_err();
        assert!(sqlite.contains("needs a postgres:// database"), "{sqlite}");
        assert!(
            StoreLocation::Memory
                .with_schema(Some("support".into()))
                .is_err()
        );
        for bad in [
            "",
            "Support",
            "9lives",
            "pg_temp",
            "a-b",
            "a\"b",
            "a b",
            &"x".repeat(64),
        ] {
            assert!(
                postgres("postgres://db/borril")
                    .with_schema(Some(bad.to_string()))
                    .is_err(),
                "{bad}"
            );
        }
        for good in ["_private", "tenant_7", &"x".repeat(63)] {
            assert!(check_schema_name(good).is_ok(), "{good}");
        }
    }

    #[test]
    fn postgres_urls_are_shown_without_passwords() {
        let shown = |url: &str| postgres(url).to_string();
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
        assert_eq!(
            shown("postgres://app:s3/cr@et@db/borril?pass%77ord=s3&SSLPASSWORD=s3"),
            "postgres://app:***@db/borril?pass%77ord=***&SSLPASSWORD=***"
        );
        assert!(is_secret_url_key("%70assword"));
        assert!(!is_secret_url_key("passwor%2"));
        assert_eq!(percent_decode("pass%77ord%2+x"), "password%2 x");
    }

    #[cfg(not(feature = "postgres"))]
    #[tokio::test]
    async fn a_postgres_location_is_refused_without_the_feature() {
        let location = postgres("postgres://app:s3cr3t@db/borril");
        let error = location
            .open(UpgradePolicy::Automatic)
            .await
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("PostgreSQL"));
        assert!(!error.contains("s3cr3t"));
    }

    #[cfg(feature = "postgres")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_postgres_location_opens_once_and_hides_its_password() {
        let Ok(url) = std::env::var("BORRIL_TEST_POSTGRES_URL") else {
            eprintln!("skipped: BORRIL_TEST_POSTGRES_URL is not set");
            return;
        };
        let schema = format!("borrild_t_{}", uuid::Uuid::new_v4().simple());
        let _created = borril_runtime::PostgresStore::connect_with_options(
            &url,
            borril_runtime::PostgresOptions {
                schema: Some(schema.clone()),
                max_connections: 1,
                ..borril_runtime::PostgresOptions::default()
            },
        )
        .await
        .unwrap();
        let separator = if url.contains('?') { '&' } else { '?' };
        let scoped = format!("{url}{separator}options=-c%20search_path%3D{schema}");
        let location = StoreLocation::parse(&scoped).unwrap();
        let opened = location.open(UpgradePolicy::Automatic).await.unwrap();
        let again = location
            .open(UpgradePolicy::Automatic)
            .await
            .err()
            .unwrap()
            .to_string();
        assert!(again.contains("another borrild"), "{again}");
        drop(opened);
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let reopened = location.open(UpgradePolicy::Automatic).await.unwrap();
        drop(reopened);

        let secret = "hunter2-not-the-password";
        if let Some((_, host)) = url.split_once('@') {
            let wrong =
                StoreLocation::parse(&format!("postgres://borril:{secret}@{host}")).unwrap();
            let error = wrong
                .open(UpgradePolicy::Automatic)
                .await
                .err()
                .unwrap()
                .to_string();
            assert!(!error.contains(secret), "{error}");
            assert!(error.contains("***"), "{error}");
        }
        borril_runtime::store::postgres::drop_schema(&url, &schema)
            .await
            .unwrap();
    }

    #[test]
    fn a_postgres_location_hides_its_password_and_needs_a_sandbox_root() {
        let location = postgres("postgres://app:s3cr3t@db/borril");
        assert!(!format!("{location:?}").contains("s3cr3t"));
        assert!(location.default_sandbox_root().is_err());
        assert_eq!(
            StoreLocation::Sqlite("/data/borril.db".into()).default_sandbox_root(),
            Ok(("/data/borril.db.sandbox".into(), false))
        );
        assert!(StoreLocation::Memory.default_sandbox_root().unwrap().1);
    }
}
