mod erasure;
mod group_commit;

use crate::client_token::{ClientGrant, StoredClientToken};
use crate::store::{
    ArtifactRecord, ArtifactSummary, BorrilStore, DEFAULT_MAILBOX_MAX_ATTEMPTS, DueIdleCompaction,
    DueSchedule, DurableEventRecord, EnqueueResult, GcStats, HydratedInstance, InstanceDeletion,
    InstanceExport, InstanceInspection, InstanceListQuery, KeyScope, LastModelCall, MetricsQuery,
    MetricsSummary, NotebookDoc, NotebookEntry, NotebookUsage, ProactiveEventRecord,
    QueuedMailboxItem, RetentionPolicy, Schedule, SpendBucket, SqliteOptions, SqliteSynchronous,
    StoreError, SubagentRecord, SubagentSeed, SubagentStatus, TraceQuery, TraceRecord,
    UpgradePolicy, VaultEntry,
};
use async_trait::async_trait;
use borril_kernel::{
    CoreProfile, Envelope, FailureCode, FrameEntry, FrameEntryKind, HiddenRanges, HostEvent,
    InstanceId, Limit, ModelRef, PermissionMode, SteerMessage, SuspendedSnapshot, TokenUsage,
    ToolReceipt, TrustLevel, TurnCost, TurnOutcome,
};
use rusqlite::{
    Connection, ErrorCode, OpenFlags, OptionalExtension, TransactionBehavior, params,
    types::Value as SqlVal,
};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[cfg(test)]
use super::shared::TRACE_MODEL_CALL;
pub(super) use super::shared::{
    CLIENT_TOKEN_COLUMNS, EXPIRED_CLIENT_TOKENS_PER_INSERT, INSTANCE_DATA_TABLES, InterruptedTurn,
    LEASED_SNAPSHOTS, MODEL_CALL_EVENTS, NOTEBOOK_DOC_COLUMNS, NOTEBOOK_ENTRY_COLUMNS,
    RECEIPT_COLUMNS, RECEIPT_TURN_ENDED, SCHEDULE_COLUMNS, SCHEMA_VERSION, SENT_THE_CONVERSATION,
    SUBAGENT_COLUMNS, StoredRow, TRACE_CHAT_CLEARED, TRACE_COLUMNS, TURN_TOOL_ENTRIES_FILTER,
    answered_calls, artifact_from_row, artifact_summary_from_row, cap_from_sql, cap_to_sql,
    client_grant_from_row, crash_limit_outcome, event_turn_id, frame_from_row,
    interrupted_tool_outcome, interrupted_turn_of, model_override_text, next_interval_fire,
    notebook_doc_from_row, notebook_entry_from_row, parse_instance_ids, parse_leases,
    parse_model_override, parse_permission_mode, permission_mode_text, read_receipts,
    receipt_from_row, reported_lifecycle, resolve_mailbox_turn_id, schedule_from_row,
    split_canonical, split_judge_wait, subagent_from_row, summary_of, trace_from_row, usage_group,
    vault_from_row, waiting_instances,
};
use super::shared::{artifact_owned_elsewhere, vault_id_taken, waiting_turn_id, without_nul};

fn map_sql_err(e: rusqlite::Error) -> StoreError {
    if matches!(
        e.sqlite_error_code(),
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
    ) {
        StoreError::Busy(e.to_string())
    } else {
        StoreError::Db(e.to_string())
    }
}

const CACHED_STATEMENTS: usize = 128;

trait CachedSql {
    fn execute_cached(&self, sql: &str, params: impl rusqlite::Params) -> rusqlite::Result<usize>;

    fn query_row_cached<T>(
        &self,
        sql: &str,
        params: impl rusqlite::Params,
        read: impl FnOnce(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T>;
}

impl CachedSql for Connection {
    fn execute_cached(&self, sql: &str, params: impl rusqlite::Params) -> rusqlite::Result<usize> {
        self.prepare_cached(sql)?.execute(params)
    }

    fn query_row_cached<T>(
        &self,
        sql: &str,
        params: impl rusqlite::Params,
        read: impl FnOnce(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        self.prepare_cached(sql)?.query_row(params, read)
    }
}

impl StoredRow for rusqlite::Row<'_> {
    fn int(&self, idx: usize) -> Result<i64, StoreError> {
        self.get(idx).map_err(map_sql_err)
    }

    fn opt_int(&self, idx: usize) -> Result<Option<i64>, StoreError> {
        self.get(idx).map_err(map_sql_err)
    }

    fn text(&self, idx: usize) -> Result<String, StoreError> {
        self.get(idx).map_err(map_sql_err)
    }

    fn opt_text(&self, idx: usize) -> Result<Option<String>, StoreError> {
        self.get(idx).map_err(map_sql_err)
    }

    fn real(&self, idx: usize) -> Result<f64, StoreError> {
        self.get(idx).map_err(map_sql_err)
    }

    fn flag(&self, idx: usize) -> Result<bool, StoreError> {
        self.get(idx).map_err(map_sql_err)
    }

    fn content(&self, idx: usize) -> Result<String, StoreError> {
        self.get(idx).map_err(map_sql_err)
    }
}

fn decode_rows<T>(
    mut rows: rusqlite::Rows<'_>,
    decode: impl Fn(&rusqlite::Row<'_>) -> Result<T, StoreError>,
) -> Result<Vec<T>, StoreError> {
    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(map_sql_err)? {
        out.push(decode(row)?);
    }
    Ok(out)
}

fn decode_first<T>(
    mut rows: rusqlite::Rows<'_>,
    decode: impl Fn(&rusqlite::Row<'_>) -> Result<T, StoreError>,
) -> Result<Option<T>, StoreError> {
    rows.next().map_err(map_sql_err)?.map(decode).transpose()
}

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS instances (
    instance_id             TEXT PRIMARY KEY,
    template_id             TEXT NOT NULL,
    lifecycle               TEXT NOT NULL,
    fence                   INTEGER NOT NULL DEFAULT 0,
    owner_boot_id           TEXT,
    lease_expires_at_ms     INTEGER,
    history_version         INTEGER NOT NULL DEFAULT 0,
    checkpoint_seq          INTEGER NOT NULL DEFAULT 0,
    compaction_summary      TEXT,
    next_frame_seq          INTEGER NOT NULL DEFAULT 1,
    next_event_seq          INTEGER NOT NULL DEFAULT 1,
    first_event_seq         INTEGER NOT NULL DEFAULT 1,
    host_truth_baseline     TEXT NOT NULL DEFAULT '{}',
    core_profile_json       TEXT NOT NULL DEFAULT '{}',
    core_profile_baseline_json TEXT,
    thinking_floor_seq      INTEGER NOT NULL DEFAULT 0,
    suspended_state_json    TEXT,
    last_active_at_ms       INTEGER NOT NULL,
    idle_compaction_due_at_ms     INTEGER,
    idle_compaction_cache_expires_at_ms INTEGER,
    idle_compaction_port_id       TEXT,
    idle_compaction_use_fallback  INTEGER NOT NULL DEFAULT 0,
    timezone                TEXT,
    last_message_at_ms      INTEGER,
    permission_mode         TEXT,
    model_override          TEXT,
    updated_at_ms           INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_instances_idle_compaction ON instances (idle_compaction_due_at_ms) WHERE idle_compaction_due_at_ms IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_instances_lease ON instances (lease_expires_at_ms) WHERE lifecycle = 'active';

CREATE TABLE IF NOT EXISTS frame_entries (
    instance_id          TEXT NOT NULL REFERENCES instances(instance_id) ON DELETE CASCADE,
    seq                  INTEGER NOT NULL,
    turn_id              TEXT NOT NULL,
    kind_json            TEXT NOT NULL,
    metadata_json        TEXT NOT NULL DEFAULT '{}',
    created_at_ms        INTEGER NOT NULL,
    PRIMARY KEY (instance_id, seq)
);

CREATE INDEX IF NOT EXISTS idx_frame_turn ON frame_entries (instance_id, turn_id);

CREATE TABLE IF NOT EXISTS mailbox (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    instance_id     TEXT NOT NULL,
    turn_id         TEXT NOT NULL DEFAULT '',
    idempotency_key TEXT,
    envelope_json   TEXT NOT NULL,
    status          TEXT NOT NULL DEFAULT 'queued',
    attempts        INTEGER NOT NULL DEFAULT 0,
    max_attempts    INTEGER NOT NULL DEFAULT 5,
    tool_intent_recorded INTEGER NOT NULL DEFAULT 0,
    turn_started_at_ms INTEGER,
    created_at_ms   INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_mailbox_fifo ON mailbox (instance_id, status, id);
CREATE UNIQUE INDEX IF NOT EXISTS idx_mailbox_idemp ON mailbox (instance_id, idempotency_key) WHERE idempotency_key IS NOT NULL;

CREATE TABLE IF NOT EXISTS durable_events (
    cursor        INTEGER PRIMARY KEY AUTOINCREMENT,
    instance_id   TEXT NOT NULL,
    event_seq     INTEGER NOT NULL,
    turn_id       TEXT NOT NULL,
    event_json    TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    UNIQUE (instance_id, event_seq)
);

CREATE TABLE IF NOT EXISTS vault_entries (
    id               TEXT PRIMARY KEY,
    namespace        TEXT NOT NULL,
    category         TEXT NOT NULL,
    content          TEXT NOT NULL,
    source_turn_id   TEXT NOT NULL,
    confidence       REAL NOT NULL DEFAULT 1.0,
    citation_count   INTEGER NOT NULL DEFAULT 0,
    last_cited_at_ms INTEGER,
    created_at_ms    INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_vault_ns ON vault_entries (namespace);

CREATE VIRTUAL TABLE IF NOT EXISTS vault_fts USING fts5(
    content,
    content='vault_entries',
    content_rowid='rowid',
    tokenize='porter unicode61'
);

CREATE TRIGGER IF NOT EXISTS vault_entries_ai AFTER INSERT ON vault_entries BEGIN
    INSERT INTO vault_fts(rowid, content) VALUES (new.rowid, new.content);
END;

CREATE TRIGGER IF NOT EXISTS vault_entries_ad AFTER DELETE ON vault_entries BEGIN
    INSERT INTO vault_fts(vault_fts, rowid, content) VALUES('delete', old.rowid, old.content);
END;

CREATE TABLE IF NOT EXISTS artifacts (
    artifact_id   TEXT PRIMARY KEY,
    instance_id   TEXT NOT NULL,
    turn_id       TEXT NOT NULL,
    bookmark_key  TEXT,
    content_type  TEXT NOT NULL,
    byte_len      INTEGER NOT NULL,
    sha256        TEXT NOT NULL,
    content       TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    trusted       INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX IF NOT EXISTS idx_artifacts_inst ON artifacts (instance_id, created_at_ms DESC);
CREATE UNIQUE INDEX IF NOT EXISTS idx_artifacts_bookmark ON artifacts (instance_id, bookmark_key) WHERE bookmark_key IS NOT NULL;

CREATE TABLE IF NOT EXISTS traces (
    id                 INTEGER PRIMARY KEY AUTOINCREMENT,
    instance_id        TEXT NOT NULL,
    turn_id            TEXT NOT NULL,
    root_turn_id       TEXT NOT NULL,
    step_index         INTEGER NOT NULL,
    event_type         TEXT NOT NULL,
    provider           TEXT,
    model              TEXT,
    tokens_in          INTEGER NOT NULL DEFAULT 0,
    tokens_cached      INTEGER NOT NULL DEFAULT 0,
    tokens_cache_write INTEGER NOT NULL DEFAULT 0,
    tokens_out         INTEGER NOT NULL DEFAULT 0,
    tokens_reasoning   INTEGER NOT NULL DEFAULT 0,
    cost_microdollars  INTEGER NOT NULL DEFAULT 0,
    latency_ms         INTEGER NOT NULL DEFAULT 0,
    payload_json       TEXT NOT NULL,
    created_at_ms      INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_traces_instance ON traces (instance_id, id);
CREATE INDEX IF NOT EXISTS idx_traces_root     ON traces (root_turn_id);
"#;

const SCHEDULES_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS schedules (
    schedule_id       TEXT PRIMARY KEY,
    instance_id       TEXT NOT NULL,
    kind              TEXT NOT NULL CHECK (kind IN ('once', 'every')),
    next_fire_at_ms   INTEGER,
    interval_ms       INTEGER,
    port_id           TEXT NOT NULL,
    message           TEXT NOT NULL,
    created_by        TEXT NOT NULL CHECK (created_by IN ('host', 'agent')),
    fire_count        INTEGER NOT NULL DEFAULT 0,
    last_dispatch_id  TEXT,
    dispatch_pending  INTEGER NOT NULL DEFAULT 0,
    cancelled_at_ms   INTEGER,
    created_at_ms     INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_schedules_due ON schedules (next_fire_at_ms) WHERE next_fire_at_ms IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_schedules_pending ON schedules (schedule_id) WHERE dispatch_pending = 1;
CREATE INDEX IF NOT EXISTS idx_schedules_instance ON schedules (instance_id);
"#;

const SUBAGENTS_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS subagents (
    subagent_id        TEXT PRIMARY KEY,
    instance_id        TEXT NOT NULL UNIQUE,
    template_id        TEXT NOT NULL,
    parent_id          TEXT NOT NULL,
    root_id            TEXT NOT NULL,
    parent_turn_id     TEXT NOT NULL,
    parent_call_id     TEXT,
    depth              INTEGER NOT NULL,
    port_id            TEXT NOT NULL,
    task_json          TEXT NOT NULL,
    warm_fork          INTEGER NOT NULL DEFAULT 0,
    allowed_tools_json TEXT,
    max_steps          INTEGER NOT NULL,
    max_depth          INTEGER NOT NULL,
    prompt_cache_key   TEXT NOT NULL,
    seed_seq           INTEGER NOT NULL DEFAULT 0,
    status             TEXT NOT NULL CHECK (status IN ('running', 'waiting', 'stopped', 'completed', 'failed')),
    outcome_json       TEXT,
    runs               INTEGER NOT NULL DEFAULT 0,
    created_at_ms      INTEGER NOT NULL,
    updated_at_ms      INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_subagents_parent ON subagents (parent_id, created_at_ms);
"#;

#[derive(Clone)]
pub struct SqliteStore {
    executor: Arc<group_commit::Executor>,
    synchronous: SqliteSynchronous,
    default_max_attempts: u32,
}

impl SqliteStore {
    pub fn open_file(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        Self::open_file_with_options(path, SqliteOptions::default())
    }

    pub fn open_file_with_synchronous(
        path: impl AsRef<Path>,
        synchronous: SqliteSynchronous,
    ) -> Result<Self, StoreError> {
        Self::open_file_with_options(
            path,
            SqliteOptions {
                synchronous,
                ..Default::default()
            },
        )
    }

    pub fn open_file_with_options(
        path: impl AsRef<Path>,
        options: SqliteOptions,
    ) -> Result<Self, StoreError> {
        let path = path.as_ref();
        #[cfg(unix)]
        create_private_file_if_missing(path)?;
        let conn = Connection::open(path).map_err(map_sql_err)?;
        Self::init_connection(conn, options, Some(path))
    }

    /// Opens an existing database file for reading only, without locking or upgrading it.
    ///
    /// The connection cannot write, so it is safe to use while another process serves the
    /// database. Writes through the returned store fail.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Db`] when the file does not exist or cannot be opened, or when its
    /// schema version differs from the one this build uses; an older file's message says how
    /// to upgrade it.
    pub fn open_file_read_only(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let path = path.as_ref();
        if !path.is_file() {
            return Err(StoreError::Db(format!("no database at {}", path.display())));
        }
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(map_sql_err)?;
        conn.busy_timeout(std::time::Duration::from_millis(u64::from(
            SqliteOptions::default().busy_timeout_ms,
        )))
        .map_err(map_sql_err)?;
        let version: i32 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .map_err(map_sql_err)?;
        if version == 0 {
            return Err(StoreError::Db(crate::store::upgrade::empty_message(
                &path.display().to_string(),
            )));
        }
        if version < SCHEMA_VERSION {
            return Err(StoreError::Db(crate::store::upgrade::older_message(
                &path.display().to_string(),
                version,
            )));
        }
        if version > SCHEMA_VERSION {
            return Err(StoreError::Db(crate::store::upgrade::newer_message(
                &path.display().to_string(),
                version,
            )));
        }
        Ok(Self {
            executor: Arc::new(group_commit::Executor::start(conn, None)?),
            synchronous: SqliteSynchronous::default(),
            default_max_attempts: DEFAULT_MAILBOX_MAX_ATTEMPTS,
        })
    }

    pub fn open_in_memory() -> Result<Self, StoreError> {
        let conn = Connection::open_in_memory().map_err(map_sql_err)?;
        Self::init_connection(conn, SqliteOptions::default(), None)
    }

    pub fn with_max_attempts(mut self, max_attempts: u32) -> Self {
        self.default_max_attempts = max_attempts.max(1);
        self
    }

    pub async fn schema_version(&self) -> Result<i32, StoreError> {
        self.run_blocking(|conn| {
            conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i32>(0))
                .map_err(map_sql_err)
        })
        .await
    }

    /// How commits reach the disk, as the store was opened.
    pub fn synchronous(&self) -> SqliteSynchronous {
        self.synchronous
    }

    pub async fn enqueue_mailbox_with_max_attempts(
        &self,
        instance_id: &InstanceId,
        envelope: &Envelope,
        idempotency_key: Option<&str>,
        max_attempts: u32,
    ) -> Result<EnqueueResult, StoreError> {
        instance_id.validate().map_err(StoreError::InvalidId)?;
        let id_str = instance_id.canonical();
        let turn_id = envelope.turn_id.clone();
        let env_json = serde_json::to_string(envelope)?;
        let idemp = idempotency_key.map(String::from);
        let ts = envelope.timestamp_ms;
        let max_att = max_attempts.max(1) as i64;

        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;

            let inserted = tx
                .execute(
                    "INSERT OR IGNORE INTO mailbox
                     (instance_id, turn_id, idempotency_key, envelope_json, status, attempts, max_attempts, created_at_ms)
                     VALUES (?1, ?2, ?3, ?4, 'queued', 0, ?5, ?6)",
                    params![id_str, turn_id, idemp, env_json, max_att, ts as i64],
                )
                .map_err(map_sql_err)?;

            let (row_id, canonical_turn_id, deduplicated) = if inserted == 0 {
                let Some(ref key) = idemp else {
                    return Err(StoreError::Db(
                        "mailbox insert ignored without idempotency key".into(),
                    ));
                };
                let (existing_id, existing_turn, existing_env): (i64, String, String) = tx
                    .query_row(
                        "SELECT id, turn_id, envelope_json FROM mailbox
                         WHERE instance_id = ?1 AND idempotency_key = ?2",
                        params![id_str, key],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .map_err(map_sql_err)?;
                let prior: Envelope = serde_json::from_str(&existing_env)?;
                let retry: Envelope = serde_json::from_str(&env_json)?;
                if prior.port_id != retry.port_id
                    || prior.payload != retry.payload
                    || prior.attachments != retry.attachments
                    || prior.host_truth != retry.host_truth
                {
                    return Err(StoreError::IdempotencyConflict {
                        instance_id: id_str,
                        idempotency_key: key.clone(),
                        turn_id: if existing_turn.is_empty() { prior.turn_id } else { existing_turn },
                    });
                }
                let resolved_turn = if existing_turn.is_empty() { prior.turn_id } else { existing_turn };
                (existing_id, resolved_turn, true)
            } else {
                (tx.last_insert_rowid(), turn_id, false)
            };

            let queued_position: usize = tx
                .query_row(
                    "SELECT COUNT(*) FROM mailbox
                     WHERE instance_id = ?1 AND status = 'queued' AND id < ?2",
                    params![id_str, row_id],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap_or(0) as usize;

            tx.commit().map_err(map_sql_err)?;
            Ok(EnqueueResult {
                row_id,
                turn_id: canonical_turn_id,
                queued_position,
                deduplicated,
            })
        })
        .await
    }

    fn init_connection(
        mut conn: Connection,
        options: SqliteOptions,
        path: Option<&Path>,
    ) -> Result<Self, StoreError> {
        let pragmas = format!(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = {};
             PRAGMA fullfsync = ON;
             PRAGMA checkpoint_fullfsync = ON;
             PRAGMA foreign_keys = ON;
             PRAGMA secure_delete = ON;
             PRAGMA busy_timeout = {};
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -4000;
             PRAGMA mmap_size = 16777216;",
            options.synchronous.as_pragma_str(),
            options.busy_timeout_ms
        );
        conn.execute_batch(&pragmas).map_err(map_sql_err)?;
        let version = user_version(&conn)?;
        if version > 0 && version < SCHEMA_VERSION {
            let shown = path.map_or_else(|| "the database".into(), |p| p.display().to_string());
            match options.upgrade {
                UpgradePolicy::Explicit => {
                    return Err(StoreError::Db(crate::store::upgrade::explicit_message(
                        &shown, version,
                    )));
                }
                UpgradePolicy::Automatic => {
                    if let Some(path) = path {
                        let backup = backup_sqlite(&conn, path, version)?;
                        tracing::warn!(
                            database = %path.display(),
                            backup = %backup.display(),
                            from = version,
                            to = SCHEMA_VERSION,
                            "upgrading the database schema after backing it up"
                        );
                    }
                }
            }
        }
        migrate(&mut conn, None)?;
        conn.set_prepared_statement_cache_capacity(CACHED_STATEMENTS);
        ensure_vault_index_holds_only_stored_words(&mut conn)?;
        let journal: String = conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .map_err(map_sql_err)?;
        let sync_wal = path
            .filter(|_| options.synchronous == SqliteSynchronous::Full && journal == "wal")
            .map(wal_path);
        if sync_wal.is_some() {
            conn.execute_batch("PRAGMA synchronous = NORMAL;")
                .map_err(map_sql_err)?;
        }
        Ok(Self {
            executor: Arc::new(group_commit::Executor::start(conn, sync_wal)?),
            synchronous: options.synchronous,
            default_max_attempts: DEFAULT_MAILBOX_MAX_ATTEMPTS,
        })
    }

    async fn run_blocking<F, T>(&self, f: F) -> Result<T, StoreError>
    where
        F: FnOnce(&mut Connection) -> Result<T, StoreError> + Send + 'static,
        T: Send + 'static,
    {
        self.executor.run(f).await
    }
}

fn wal_path(path: &Path) -> PathBuf {
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    PathBuf::from(wal)
}

#[cfg(unix)]
fn create_private_file_if_missing(path: &Path) -> Result<(), StoreError> {
    use std::os::unix::fs::OpenOptionsExt;

    if path.as_os_str().is_empty() || path == Path::new(":memory:") {
        return Ok(());
    }
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(err) => Err(StoreError::Db(format!(
            "failed to create database file {}: {err}",
            path.display()
        ))),
    }
}

fn wal_checkpoint_truncate(conn: &Connection) -> Result<(), StoreError> {
    conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
        .map_err(map_sql_err)
}

const VAULT_INDEX_REBUILT: &str = "vault_index_rebuilt";

fn ensure_vault_index_holds_only_stored_words(conn: &mut Connection) -> Result<(), StoreError> {
    let (secure, rebuilt): (bool, bool) = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM vault_fts_config WHERE k = 'secure-delete' AND v = 1),
                    EXISTS (SELECT 1 FROM store_meta WHERE key = ?1)",
            params![VAULT_INDEX_REBUILT],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(map_sql_err)?;
    if secure && rebuilt {
        return Ok(());
    }
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(map_sql_err)?;
    if !secure {
        tx.execute(
            "INSERT INTO vault_fts(vault_fts, rank) VALUES('secure-delete', 1)",
            [],
        )
        .map_err(map_sql_err)?;
    }
    tx.execute("INSERT INTO vault_fts(vault_fts) VALUES('rebuild')", [])
        .map_err(map_sql_err)?;
    tx.execute(
        "INSERT OR IGNORE INTO store_meta (key, value) VALUES (?1, '1')",
        params![VAULT_INDEX_REBUILT],
    )
    .map_err(map_sql_err)?;
    tx.commit().map_err(map_sql_err)?;
    if !secure {
        conn.execute_batch("VACUUM;").map_err(map_sql_err)?;
    }
    wal_checkpoint_truncate(conn)
}

fn table_has_column(
    tx: &rusqlite::Transaction<'_>,
    table: &str,
    column: &str,
) -> Result<bool, StoreError> {
    let mut stmt = tx
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(map_sql_err)?;
    let mut rows = stmt.query([]).map_err(map_sql_err)?;
    while let Some(row) = rows.next().map_err(map_sql_err)? {
        let name: String = row.get(1).map_err(map_sql_err)?;
        if name == column {
            return Ok(true);
        }
    }
    Ok(false)
}

fn add_column_if_missing(
    tx: &rusqlite::Transaction<'_>,
    table: &str,
    column: &str,
    col_def: &str,
) -> Result<(), StoreError> {
    if !table_has_column(tx, table, column)? {
        tx.execute(
            &format!("ALTER TABLE {table} ADD COLUMN {column} {col_def}"),
            [],
        )
        .map_err(map_sql_err)?;
    }
    Ok(())
}

fn drop_column_if_present(
    tx: &rusqlite::Transaction<'_>,
    table: &str,
    column: &str,
) -> Result<(), StoreError> {
    if table_has_column(tx, table, column)? {
        tx.execute(&format!("ALTER TABLE {table} DROP COLUMN {column}"), [])
            .map_err(map_sql_err)?;
    }
    Ok(())
}

fn run_migrations(conn: &mut Connection) -> Result<(), StoreError> {
    migrate(conn, None)
}

fn user_version(conn: &Connection) -> Result<i32, StoreError> {
    conn.query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(map_sql_err)
}

fn migrate(conn: &mut Connection, injected_step: Option<&str>) -> Result<(), StoreError> {
    let current_version = user_version(conn)?;
    if current_version > SCHEMA_VERSION {
        return Err(StoreError::Db(crate::store::upgrade::newer_message(
            "the database",
            current_version,
        )));
    }
    if current_version == SCHEMA_VERSION {
        return Ok(());
    }

    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(map_sql_err)?;

    if current_version < 1 {
        tx.execute_batch(SCHEMA_SQL).map_err(map_sql_err)?;
        tx.execute_batch(SCHEDULES_SQL).map_err(map_sql_err)?;
        add_column_if_missing(&tx, "instances", "compaction_summary", "TEXT")?;
        add_column_if_missing(&tx, "mailbox", "turn_id", "TEXT NOT NULL DEFAULT ''")?;
        add_column_if_missing(&tx, "mailbox", "attempts", "INTEGER NOT NULL DEFAULT 0")?;
        add_column_if_missing(&tx, "mailbox", "max_attempts", "INTEGER NOT NULL DEFAULT 5")?;
        tx.execute(
            "CREATE INDEX IF NOT EXISTS idx_mailbox_turn ON mailbox (instance_id, turn_id)",
            [],
        )
        .map_err(map_sql_err)?;
        add_column_if_missing(
            &tx,
            "traces",
            "tokens_reasoning",
            "INTEGER NOT NULL DEFAULT 0",
        )?;
        add_column_if_missing(
            &tx,
            "traces",
            "cost_microdollars",
            "INTEGER NOT NULL DEFAULT 0",
        )?;
        tx.pragma_update(None, "user_version", 1)
            .map_err(map_sql_err)?;
    }

    if current_version < 2 {
        add_column_if_missing(&tx, "instances", "tainted", "INTEGER NOT NULL DEFAULT 0")?;
    }

    if current_version < 3 {
        add_column_if_missing(
            &tx,
            "mailbox",
            "tool_intent_recorded",
            "INTEGER NOT NULL DEFAULT 0",
        )?;
        tx.execute(
            "UPDATE mailbox SET tool_intent_recorded = 1
             WHERE status = 'claimed' OR (status = 'queued' AND attempts > 0)",
            [],
        )
        .map_err(map_sql_err)?;
        tx.execute(
            "CREATE INDEX IF NOT EXISTS idx_mailbox_recovery ON mailbox (instance_id)
             WHERE status = 'queued'",
            [],
        )
        .map_err(map_sql_err)?;
    }

    if current_version < 4 {
        add_column_if_missing(&tx, "instances", "core_profile_baseline_json", "TEXT")?;
        add_column_if_missing(
            &tx,
            "instances",
            "thinking_floor_seq",
            "INTEGER NOT NULL DEFAULT 0",
        )?;
    }

    if current_version < 5 {
        add_column_if_missing(&tx, "instances", "idle_compaction_due_at_ms", "INTEGER")?;
        add_column_if_missing(
            &tx,
            "instances",
            "idle_compaction_cache_expires_at_ms",
            "INTEGER",
        )?;
        add_column_if_missing(&tx, "instances", "idle_compaction_port_id", "TEXT")?;
        add_column_if_missing(
            &tx,
            "instances",
            "idle_compaction_use_fallback",
            "INTEGER NOT NULL DEFAULT 0",
        )?;
        tx.execute(
            "CREATE INDEX IF NOT EXISTS idx_instances_idle_compaction ON instances (idle_compaction_due_at_ms)
             WHERE idle_compaction_due_at_ms IS NOT NULL",
            [],
        )
        .map_err(map_sql_err)?;
    }

    if current_version < 6 {
        tx.execute("DROP INDEX IF EXISTS idx_instances_idle_seal", [])
            .map_err(map_sql_err)?;
        for (old, new) in [
            ("idle_seal_due_at_ms", "idle_compaction_due_at_ms"),
            (
                "idle_seal_cache_expires_at_ms",
                "idle_compaction_cache_expires_at_ms",
            ),
            ("idle_seal_port_id", "idle_compaction_port_id"),
            ("idle_seal_use_fallback", "idle_compaction_use_fallback"),
        ] {
            if table_has_column(&tx, "instances", old)? && !table_has_column(&tx, "instances", new)?
            {
                tx.execute(
                    &format!("ALTER TABLE instances RENAME COLUMN {old} TO {new}"),
                    [],
                )
                .map_err(map_sql_err)?;
            }
        }
        tx.execute(
            "CREATE INDEX IF NOT EXISTS idx_instances_idle_compaction
             ON instances (idle_compaction_due_at_ms)
             WHERE idle_compaction_due_at_ms IS NOT NULL",
            [],
        )
        .map_err(map_sql_err)?;
    }

    if current_version < 7 {
        tx.execute_batch(
            "DROP INDEX IF EXISTS idx_instances_wake;
             DROP INDEX IF EXISTS idx_instances_seal;
             DROP INDEX IF EXISTS idx_instances_lease;
             CREATE INDEX idx_instances_lease ON instances (lease_expires_at_ms)
                 WHERE lifecycle = 'active';",
        )
        .map_err(map_sql_err)?;
        for (table, column) in [
            ("instances", "owner_pid"),
            ("instances", "wake_at_ms"),
            ("instances", "seal_at_ms"),
            ("instances", "dirty_tokens"),
            ("instances", "dirty_turns"),
            ("frame_entries", "sealed"),
        ] {
            if table_has_column(&tx, table, column)? {
                tx.execute(&format!("ALTER TABLE {table} DROP COLUMN {column}"), [])
                    .map_err(map_sql_err)?;
            }
        }
    }

    if current_version < 8 {
        tx.execute_batch(SCHEDULES_SQL).map_err(map_sql_err)?;
    }

    if current_version < 9 {
        add_column_if_missing(&tx, "instances", "timezone", "TEXT")?;
        add_column_if_missing(&tx, "instances", "last_message_at_ms", "INTEGER")?;
        tx.execute(
            "UPDATE instances SET last_message_at_ms = (
                 SELECT MAX(CAST(json_extract(f.metadata_json, '$.timestamp_ms') AS INTEGER))
                 FROM frame_entries f
                 WHERE f.instance_id = instances.instance_id
                   AND json_extract(f.kind_json, '$.UserInput') IS NOT NULL
             )
             WHERE last_message_at_ms IS NULL",
            [],
        )
        .map_err(map_sql_err)?;
    }

    if current_version < 10 {
        add_column_if_missing(&tx, "mailbox", "turn_started_at_ms", "INTEGER")?;
    }

    if current_version < 11 {
        tx.execute_batch(SUBAGENTS_SQL).map_err(map_sql_err)?;
    }

    if current_version < 12 && !table_has_column(&tx, "durable_events", "cursor")? {
        tx.execute_batch(
            "CREATE TABLE durable_events_v12 (
                 cursor        INTEGER PRIMARY KEY AUTOINCREMENT,
                 instance_id   TEXT NOT NULL,
                 event_seq     INTEGER NOT NULL,
                 turn_id       TEXT NOT NULL,
                 event_json    TEXT NOT NULL,
                 created_at_ms INTEGER NOT NULL,
                 UNIQUE (instance_id, event_seq)
             );
             INSERT INTO durable_events_v12
                 (cursor, instance_id, event_seq, turn_id, event_json, created_at_ms)
             SELECT rowid, instance_id, event_seq, turn_id, event_json, created_at_ms
             FROM durable_events ORDER BY rowid;
             DROP TABLE durable_events;
             ALTER TABLE durable_events_v12 RENAME TO durable_events;",
        )
        .map_err(map_sql_err)?;
    }

    if current_version < 13 {
        erasure::remove_unrecorded_subagent_rows(&tx)?;
    }

    if current_version < 14 {
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS store_meta (
                 key   TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );
             INSERT OR IGNORE INTO store_meta (key, value)
             VALUES ('event_log_id', lower(hex(randomblob(16))));",
        )
        .map_err(map_sql_err)?;
    }

    if current_version < 15 {
        tx.execute_batch(PENDING_STEERS_SQL).map_err(map_sql_err)?;
    }

    if current_version < 16 {
        add_column_if_missing(&tx, "instances", "permission_mode", "TEXT")?;
        add_column_if_missing(
            &tx,
            "instances",
            "taint_cleared_through_seq",
            "INTEGER NOT NULL DEFAULT 0",
        )?;
    }

    if current_version < 17 {
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS spend_caps (
                 key                    TEXT PRIMARY KEY,
                 daily_cap_microdollars INTEGER,
                 updated_at_ms          INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_traces_spend ON traces (instance_id, created_at_ms);
             CREATE INDEX IF NOT EXISTS idx_subagents_root ON subagents (root_id);
             CREATE INDEX IF NOT EXISTS idx_instances_key
                 ON instances (substr(instance_id, length(template_id) + 2));",
        )
        .map_err(map_sql_err)?;
    }

    if current_version < 18 {
        add_column_if_missing(&tx, "artifacts", "trusted", "INTEGER NOT NULL DEFAULT 0")?;
        add_column_if_missing(&tx, "instances", "model_override", "TEXT")?;
    }

    if current_version < 19 {
        drop_column_if_present(&tx, "instances", "tainted")?;
        drop_column_if_present(&tx, "instances", "taint_cleared_through_seq")?;
        let suspended: Vec<(String, String)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT instance_id, suspended_state_json FROM instances
                     WHERE suspended_state_json IS NOT NULL",
                )
                .map_err(map_sql_err)?;
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(map_sql_err)?
                .collect::<Result<_, _>>()
                .map_err(map_sql_err)?
        };
        for (instance_id, stored) in suspended {
            if let Some(rewritten) = crate::store::upgrade::suspension_without_taint(&stored)? {
                tx.execute(
                    "UPDATE instances SET suspended_state_json = ?2 WHERE instance_id = ?1",
                    params![instance_id, rewritten],
                )
                .map_err(map_sql_err)?;
            }
        }
        for (select, update) in [
            (
                "SELECT subagent_id, outcome_json FROM subagents
                 WHERE outcome_json LIKE '%tainted_tool_approval%'",
                "UPDATE subagents SET outcome_json = ?2 WHERE subagent_id = ?1",
            ),
            (
                "SELECT cursor, event_json FROM durable_events
                 WHERE event_json LIKE '%tainted_tool_approval%'",
                "UPDATE durable_events SET event_json = ?2 WHERE cursor = ?1",
            ),
        ] {
            let rows: Vec<(rusqlite::types::Value, String)> = {
                let mut stmt = tx.prepare(select).map_err(map_sql_err)?;
                stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                    .map_err(map_sql_err)?
                    .collect::<Result<_, _>>()
                    .map_err(map_sql_err)?
            };
            for (key, stored) in rows {
                if let Some(rewritten) =
                    crate::store::upgrade::json_without_tainted_approvals(&stored)?
                {
                    tx.execute(update, params![key, rewritten])
                        .map_err(map_sql_err)?;
                }
            }
        }
    }

    if current_version < 20 {
        add_column_if_missing(
            &tx,
            "instances",
            "first_event_seq",
            "INTEGER NOT NULL DEFAULT 1",
        )?;
        tx.execute_batch(ANSWER_EVENT_INDEX_SQL)
            .map_err(map_sql_err)?;
    }

    if current_version < 21 {
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS spend_ledger (
                 key               TEXT NOT NULL,
                 at_ms             INTEGER NOT NULL,
                 cost_microdollars INTEGER NOT NULL,
                 PRIMARY KEY (key, at_ms)
             ) WITHOUT ROWID;",
        )
        .map_err(map_sql_err)?;
        let since = crate::time::now_epoch_ms().saturating_sub(crate::spend::DAILY_WINDOW_MS);
        tx.execute(
            "INSERT INTO spend_ledger (key, at_ms, cost_microdollars)
             SELECT substr(r.instance_id, length(r.template_id) + 2), t.created_at_ms,
                    SUM(t.cost_microdollars)
             FROM traces t
             JOIN instances r ON r.instance_id = COALESCE(
                 (SELECT s.root_id FROM subagents s WHERE s.instance_id = t.instance_id LIMIT 1),
                 t.instance_id)
             WHERE t.cost_microdollars > 0 AND t.created_at_ms >= ?1
             GROUP BY 1, 2
             ON CONFLICT (key, at_ms) DO NOTHING",
            params![since as i64],
        )
        .map_err(map_sql_err)?;
    }

    if current_version < 22 {
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS notebook_files (
                 instance_id   TEXT NOT NULL,
                 path          TEXT NOT NULL,
                 content       TEXT NOT NULL,
                 byte_len      INTEGER NOT NULL,
                 rev           TEXT NOT NULL,
                 pinned        INTEGER NOT NULL DEFAULT 0,
                 last_writer   TEXT NOT NULL DEFAULT 'model',
                 created_at_ms INTEGER NOT NULL,
                 updated_at_ms INTEGER NOT NULL,
                 PRIMARY KEY (instance_id, path)
             ) WITHOUT ROWID;
             CREATE INDEX IF NOT EXISTS idx_notebook_pinned
                 ON notebook_files (instance_id) WHERE pinned = 1;",
        )
        .map_err(map_sql_err)?;
    }

    if current_version < 23 {
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS tool_receipts (
                 instance_id   TEXT NOT NULL,
                 turn_id       TEXT NOT NULL,
                 call_id       TEXT NOT NULL,
                 content_json  TEXT NOT NULL,
                 trusted       INTEGER NOT NULL,
                 created_at_ms INTEGER NOT NULL,
                 PRIMARY KEY (instance_id, turn_id, call_id)
             ) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS client_tokens (
                 token_id        TEXT PRIMARY KEY,
                 secret_sha256   TEXT NOT NULL,
                 instance_id     TEXT NOT NULL,
                 principal       TEXT NOT NULL,
                 allow_json      TEXT NOT NULL,
                 show_json       TEXT NOT NULL,
                 host_truth_json TEXT,
                 created_at_ms   INTEGER NOT NULL,
                 expires_at_ms   INTEGER NOT NULL
             ) WITHOUT ROWID;
             CREATE INDEX IF NOT EXISTS idx_client_tokens_instance
                 ON client_tokens (instance_id);
             CREATE INDEX IF NOT EXISTS idx_client_tokens_expiry
                 ON client_tokens (expires_at_ms);",
        )
        .map_err(map_sql_err)?;
    }

    if let Some(step) = injected_step {
        tx.execute_batch(step).map_err(map_sql_err)?;
    }

    tx.pragma_update(None, "user_version", SCHEMA_VERSION)
        .map_err(map_sql_err)?;

    tx.commit().map_err(map_sql_err)?;
    Ok(())
}

const ANSWER_EVENT_INDEX_SQL: &str = "CREATE INDEX IF NOT EXISTS idx_events_answered
     ON durable_events (instance_id, json_extract(event_json, '$.InteractionAnswered.interaction_id'))
     WHERE substr(event_json, 1, 23) = '{\"InteractionAnswered\":'";

const ANSWER_EVENT_SQL: &str = "SELECT event_seq, turn_id, event_json, created_at_ms
     FROM durable_events
     WHERE instance_id = ?1
       AND substr(event_json, 1, 23) = '{\"InteractionAnswered\":'
       AND json_extract(event_json, '$.InteractionAnswered.interaction_id') = ?2
     ORDER BY event_seq DESC
     LIMIT 1";

pub(super) const SPEND_SINCE_SQL: &str = "SELECT (at_ms / 60000) * 60000, SUM(cost_microdollars)
     FROM spend_ledger
     WHERE key = ?1 AND at_ms >= ?2
     GROUP BY 1 ORDER BY 1";

const SPEND_LEDGER_SQL: &str = "INSERT INTO spend_ledger (key, at_ms, cost_microdollars)
     SELECT substr(r.instance_id, length(r.template_id) + 2), ?2, ?3
     FROM instances r
     WHERE r.instance_id = COALESCE(
         (SELECT s.root_id FROM subagents s WHERE s.instance_id = ?1 LIMIT 1), ?1)
     ON CONFLICT (key, at_ms) DO UPDATE SET
         cost_microdollars = spend_ledger.cost_microdollars + excluded.cost_microdollars
     RETURNING key";

/// Copies the database to `<path>.schema<version>.bak` with `VACUUM INTO` and checks that the copy
/// opens at the same version and passes an integrity check.
fn backup_sqlite(conn: &Connection, path: &Path, version: i32) -> Result<PathBuf, StoreError> {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".schema{version}.bak"));
    let backup = PathBuf::from(name);
    if backup.exists() {
        return Err(StoreError::Db(format!(
            "{} already exists, so the upgrade would overwrite an earlier backup; move it away and try again",
            backup.display()
        )));
    }
    conn.execute("VACUUM INTO ?1", params![backup.to_string_lossy()])
        .map_err(|e| StoreError::Db(format!("backing up to {}: {e}", backup.display())))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&backup, std::fs::Permissions::from_mode(0o600)).map_err(|e| {
            StoreError::Db(format!(
                "restricting permissions on backup {}: {e}",
                backup.display()
            ))
        })?;
    }
    let copy =
        Connection::open_with_flags(&backup, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(|e| {
            StoreError::Db(format!(
                "the backup {} does not open: {e}",
                backup.display()
            ))
        })?;
    let copied = user_version(&copy)?;
    let check: String = copy
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .map_err(map_sql_err)?;
    if copied != version || check != "ok" {
        return Err(StoreError::Db(format!(
            "the backup {} failed its check (version {copied}, integrity {check}); the database was not changed",
            backup.display()
        )));
    }
    Ok(backup)
}

/// The tables, columns, indexes and triggers of a SQLite database, one sorted line each, so
/// two databases can be compared.
pub(crate) fn sqlite_schema_shape(conn: &Connection) -> Result<Vec<String>, StoreError> {
    let mut shape = Vec::new();
    let objects: Vec<(String, String, String, Option<String>)> = {
        let mut stmt = conn
            .prepare("SELECT type, name, tbl_name, sql FROM sqlite_master WHERE name NOT LIKE 'sqlite_%'")
            .map_err(map_sql_err)?;
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .map_err(map_sql_err)?
            .collect::<Result<_, _>>()
            .map_err(map_sql_err)?
    };
    for (kind, name, table, sql) in objects {
        if kind == "table" {
            let mut stmt = conn
                .prepare(&format!("PRAGMA table_xinfo(\"{name}\")"))
                .map_err(map_sql_err)?;
            let columns = stmt
                .query_map([], |r| {
                    Ok(format!(
                        "column {name}.{} type={} notnull={} default={:?} pk={} hidden={}",
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, i64>(5)?,
                        r.get::<_, i64>(6)?,
                    ))
                })
                .map_err(map_sql_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(map_sql_err)?;
            shape.push(format!("table {name}"));
            shape.extend(columns);
        } else {
            let sql = sql
                .unwrap_or_default()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .replace("IF NOT EXISTS ", "");
            shape.push(format!("{kind} {name} on {table}: {sql}"));
        }
    }
    shape.sort();
    Ok(shape)
}

impl SqliteStore {
    /// Reads a database file's schema version without opening it as a store or changing it.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Db`] when the file does not exist or cannot be read.
    pub fn schema_status(
        path: impl AsRef<Path>,
    ) -> Result<crate::store::upgrade::SchemaStatus, StoreError> {
        let path = path.as_ref();
        if !path.is_file() {
            return Err(StoreError::Db(format!("no database at {}", path.display())));
        }
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(map_sql_err)?;
        Ok(crate::store::upgrade::SchemaStatus {
            current: user_version(&conn)?,
            target: SCHEMA_VERSION,
        })
    }

    /// Upgrades a database file to this build's schema, as `borrild upgrade` does.
    ///
    /// It copies the file to `<path>.schema<old>.bak` and checks the copy, runs every step in one
    /// transaction, then checks the result with `PRAGMA integrity_check`,
    /// `PRAGMA foreign_key_check` and against the shape of a freshly created database. A file
    /// already at this version is only checked.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Db`] when the file is newer than this build, the backup file
    /// already exists or fails its check, a step fails (the file is then unchanged), or the
    /// upgraded file fails a check.
    pub fn upgrade_file(
        path: impl AsRef<Path>,
    ) -> Result<crate::store::upgrade::UpgradeReport, StoreError> {
        Self::upgrade_file_with(path.as_ref(), None)
    }

    #[doc(hidden)]
    pub fn upgrade_file_with(
        path: &Path,
        injected_step: Option<&str>,
    ) -> Result<crate::store::upgrade::UpgradeReport, StoreError> {
        if !path.is_file() {
            return Err(StoreError::Db(format!("no database at {}", path.display())));
        }
        let mut conn = Connection::open(path).map_err(map_sql_err)?;
        conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000;")
            .map_err(map_sql_err)?;
        let from = user_version(&conn)?;
        if from > SCHEMA_VERSION {
            return Err(StoreError::Db(crate::store::upgrade::newer_message(
                &path.display().to_string(),
                from,
            )));
        }
        let backup = if from > 0 && from < SCHEMA_VERSION {
            Some(backup_sqlite(&conn, path, from)?)
        } else {
            None
        };
        migrate(&mut conn, injected_step)?;
        let integrity: String = conn
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .map_err(map_sql_err)?;
        if integrity != "ok" {
            return Err(StoreError::Db(format!(
                "the upgraded database failed PRAGMA integrity_check: {integrity}"
            )));
        }
        let broken_keys: i64 = conn
            .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| {
                r.get(0)
            })
            .map_err(map_sql_err)?;
        if broken_keys > 0 {
            return Err(StoreError::Db(format!(
                "the upgraded database failed PRAGMA foreign_key_check with {broken_keys} rows"
            )));
        }
        let mut fresh = Connection::open_in_memory().map_err(map_sql_err)?;
        run_migrations(&mut fresh)?;
        let expected = sqlite_schema_shape(&fresh)?;
        let actual = sqlite_schema_shape(&conn)?;
        if expected != actual {
            let missing: Vec<_> = expected.iter().filter(|l| !actual.contains(l)).collect();
            let extra: Vec<_> = actual.iter().filter(|l| !expected.contains(l)).collect();
            return Err(StoreError::Db(format!(
                "the upgraded schema differs from a new database: missing {missing:?}, unexpected {extra:?}"
            )));
        }
        Ok(crate::store::upgrade::UpgradeReport {
            from,
            to: SCHEMA_VERSION,
            backup,
            steps: crate::store::upgrade::steps_between(from, SCHEMA_VERSION),
        })
    }
}

fn load_subagent(
    conn: &Connection,
    subagent_id: &str,
) -> Result<Option<SubagentRecord>, StoreError> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {SUBAGENT_COLUMNS} FROM subagents WHERE subagent_id = ?1"
        ))
        .map_err(map_sql_err)?;
    let rows = stmt.query(params![subagent_id]).map_err(map_sql_err)?;
    decode_first(rows, |r| subagent_from_row(r))
}

fn record_subagent_outcome(
    tx: &rusqlite::Transaction<'_>,
    id_str: &str,
    outcome: &TurnOutcome,
    now_ms: u64,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE subagents SET status = ?2, outcome_json = ?3, updated_at_ms = ?4
         WHERE instance_id = ?1",
        params![
            id_str,
            SubagentStatus::from_outcome(outcome).as_str(),
            serde_json::to_string(outcome)?,
            now_ms as i64
        ],
    )
    .map_err(map_sql_err)?;
    Ok(())
}

const PENDING_STEERS_SQL: &str = "
CREATE TABLE IF NOT EXISTS pending_steers (
    seq           INTEGER PRIMARY KEY AUTOINCREMENT,
    instance_id   TEXT NOT NULL,
    turn_id       TEXT NOT NULL,
    content       TEXT NOT NULL,
    timestamp_ms  INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_pending_steers_instance ON pending_steers (instance_id, seq);
";

fn insert_vault_entry(
    tx: &rusqlite::Transaction<'_>,
    entry: &VaultEntry,
) -> Result<(), StoreError> {
    tx.execute(
        "DELETE FROM vault_entries WHERE id = ?1 AND namespace = ?2",
        params![entry.id, entry.namespace],
    )
    .map_err(map_sql_err)?;
    let written = tx
        .execute(
            "INSERT INTO vault_entries
         (id, namespace, category, content, source_turn_id, confidence, citation_count, last_cited_at_ms, created_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT (id) DO NOTHING",
        params![
            entry.id,
            entry.namespace,
            entry.category,
            entry.content,
            entry.source_turn_id,
            entry.confidence,
            entry.citation_count as i64,
            entry.last_cited_at_ms.map(|v| v as i64),
            entry.created_at_ms as i64,
        ],
    )
    .map_err(map_sql_err)?;
    if written == 0 {
        return Err(vault_id_taken(&entry.id));
    }
    Ok(())
}

fn insert_artifact(conn: &Connection, art: &ArtifactRecord) -> Result<(), StoreError> {
    let owner: Option<String> = conn
        .query_row(
            "SELECT instance_id FROM artifacts WHERE artifact_id = ?1",
            params![art.artifact_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(map_sql_err)?;
    if owner.is_some_and(|owner| owner != art.instance_id) {
        return Err(artifact_owned_elsewhere(&art.artifact_id));
    }
    conn.execute(
        "INSERT OR REPLACE INTO artifacts
         (artifact_id, instance_id, turn_id, bookmark_key, content_type, byte_len, sha256, content, created_at_ms, trusted)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            art.artifact_id,
            art.instance_id,
            art.turn_id,
            art.bookmark_key,
            art.content_type,
            art.byte_len as i64,
            art.sha256,
            art.content,
            art.created_at_ms as i64,
            art.trusted,
        ],
    )
    .map_err(map_sql_err)?;
    Ok(())
}

fn insert_trace(conn: &Connection, tr: &TraceRecord) -> Result<(), StoreError> {
    let payload_json = serde_json::to_string(&tr.payload)?;
    conn.execute(
        "INSERT INTO traces
         (instance_id, turn_id, root_turn_id, step_index, event_type, provider, model,
          tokens_in, tokens_cached, tokens_cache_write, tokens_out, tokens_reasoning,
          cost_microdollars, latency_ms, payload_json, created_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
        params![
            tr.instance_id,
            tr.turn_id,
            tr.root_turn_id,
            tr.step_index as i64,
            tr.event_type,
            tr.provider,
            tr.model,
            tr.tokens_in as i64,
            tr.tokens_cached as i64,
            tr.tokens_cache_write as i64,
            tr.tokens_out as i64,
            tr.tokens_reasoning as i64,
            tr.cost_microdollars,
            tr.latency_ms as i64,
            payload_json,
            tr.created_at_ms as i64,
        ],
    )
    .map_err(map_sql_err)?;
    if tr.cost_microdollars > 0 {
        let key: Option<String> = conn
            .query_row(
                SPEND_LEDGER_SQL,
                params![
                    tr.instance_id,
                    tr.created_at_ms as i64,
                    tr.cost_microdollars
                ],
                |r| r.get(0),
            )
            .optional()
            .map_err(map_sql_err)?;
        if let Some(key) = key {
            let expired = tr
                .created_at_ms
                .saturating_sub(crate::spend::DAILY_WINDOW_MS);
            conn.execute(
                "DELETE FROM spend_ledger WHERE key = ?1 AND at_ms < ?2",
                params![key, expired as i64],
            )
            .map_err(map_sql_err)?;
        }
    }
    Ok(())
}

fn reconcile_queued_tool_intents(
    tx: &rusqlite::Transaction<'_>,
    id_str: &str,
    mut next_event_seq: u64,
) -> Result<(), StoreError> {
    let mut stmt = tx
        .prepare(
            "SELECT id, turn_id, envelope_json FROM mailbox
             WHERE instance_id = ?1 AND status = 'queued' AND tool_intent_recorded = 1
             ORDER BY id ASC",
        )
        .map_err(map_sql_err)?;
    let rows = stmt
        .query_map(params![id_str], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(map_sql_err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(map_sql_err)?;
    drop(stmt);
    let mut events = Vec::new();
    for (row_id, turn_id, envelope) in rows {
        let turn_id = resolve_mailbox_turn_id(row_id, turn_id, &envelope);
        if interrupted_turn_in(tx, id_str, &turn_id)? != InterruptedTurn::RecoveryRequired {
            continue;
        }
        tx.execute(
            "UPDATE mailbox SET status = 'dead_letter' WHERE id = ?1",
            params![row_id],
        )
        .map_err(map_sql_err)?;
        events.push(HostEvent::TurnFinished {
            turn_id,
            outcome: interrupted_tool_outcome(),
            cost: None,
        });
    }
    if !events.is_empty() {
        let now_ms = crate::time::now_epoch_ms();
        insert_outbox_events(tx, id_str, &mut next_event_seq, &events, now_ms)?;
        tx.execute(
            "UPDATE instances SET next_event_seq = ?2 WHERE instance_id = ?1",
            params![id_str, next_event_seq as i64],
        )
        .map_err(map_sql_err)?;
    }
    Ok(())
}

fn interrupted_turn_in(
    tx: &rusqlite::Transaction<'_>,
    id_str: &str,
    turn_id: &str,
) -> Result<InterruptedTurn, StoreError> {
    let receipts = tx
        .prepare("SELECT call_id FROM tool_receipts WHERE instance_id = ?1 AND turn_id = ?2")
        .map_err(map_sql_err)?
        .query_map(params![id_str, turn_id], |r| r.get::<_, String>(0))
        .map_err(map_sql_err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(map_sql_err)?;
    let entries = turn_tool_entries(tx, id_str, turn_id);
    interrupted_turn_of(id_str, turn_id, entries, &receipts)
}

fn receipts_in(conn: &Connection, id_str: &str) -> Result<Vec<(ToolReceipt, bool)>, StoreError> {
    let mut stmt = conn
        .prepare_cached(&format!(
            "SELECT {RECEIPT_COLUMNS}, {RECEIPT_TURN_ENDED} FROM tool_receipts
             WHERE instance_id = ?1 ORDER BY created_at_ms, call_id"
        ))
        .map_err(map_sql_err)?;
    let rows = stmt.query(params![id_str]).map_err(map_sql_err)?;
    decode_rows(rows, |r| Ok((receipt_from_row(r)?, r.flag(5)?)))
}

fn drop_read_receipts(
    tx: &rusqlite::Transaction<'_>,
    id_str: &str,
    turn_id: &str,
) -> Result<(), StoreError> {
    let stored = tx
        .prepare_cached("SELECT turn_id, call_id FROM tool_receipts WHERE instance_id = ?1")
        .map_err(map_sql_err)?
        .query_map(params![id_str], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(map_sql_err)?
        .collect::<Result<Vec<(String, String)>, _>>()
        .map_err(map_sql_err)?;
    if stored.is_empty() {
        return Ok(());
    }
    let entries = turn_tool_entries(tx, id_str, turn_id);
    for (turn, call) in read_receipts(id_str, turn_id, entries, stored)? {
        tx.execute_cached(
            "DELETE FROM tool_receipts WHERE instance_id = ?1 AND turn_id = ?2 AND call_id = ?3",
            params![id_str, turn, call],
        )
        .map_err(map_sql_err)?;
    }
    Ok(())
}

fn turn_tool_entries(
    tx: &rusqlite::Transaction<'_>,
    id_str: &str,
    turn_id: &str,
) -> Result<Vec<FrameEntry>, StoreError> {
    let mut stmt = tx
        .prepare(&format!(
            "SELECT seq, turn_id, kind_json, metadata_json FROM frame_entries
             WHERE instance_id = ?1 AND turn_id = ?2 AND {TURN_TOOL_ENTRIES_FILTER}
             ORDER BY seq ASC"
        ))
        .map_err(map_sql_err)?;
    let rows = stmt.query(params![id_str, turn_id]).map_err(map_sql_err)?;
    decode_rows(rows, |r| frame_from_row(r))
}

fn reconcile_claimed_mailbox_rows(
    tx: &rusqlite::Transaction<'_>,
    id_str: &str,
    next_event_seq: &mut u64,
    now_ms: u64,
    counts_attempt: bool,
) -> Result<(), StoreError> {
    let mut mb_stmt = tx
        .prepare(
            "SELECT id, turn_id, envelope_json, attempts, max_attempts, tool_intent_recorded
             FROM mailbox
             WHERE instance_id = ?1 AND status = 'claimed'
             ORDER BY id ASC",
        )
        .map_err(map_sql_err)?;
    let claimed_rows = mb_stmt
        .query_map(params![id_str], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, bool>(5)?,
            ))
        })
        .map_err(map_sql_err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(map_sql_err)?;
    drop(mb_stmt);

    for (row_id, turn_id, env_json, attempts_raw, max_attempts_raw, tool_intent_recorded) in
        claimed_rows
    {
        let attempts = (attempts_raw.max(0) as u32).saturating_add(u32::from(counts_attempt));
        let max_attempts = max_attempts_raw.max(1) as u32;
        let turn_id = resolve_mailbox_turn_id(row_id, turn_id, &env_json);
        let verdict = if tool_intent_recorded {
            interrupted_turn_in(tx, id_str, &turn_id)?
        } else {
            InterruptedTurn::Resumable { open_calls: false }
        };
        let outcome = match verdict {
            InterruptedTurn::RecoveryRequired => Some(interrupted_tool_outcome()),
            InterruptedTurn::Resumable { open_calls }
                if counts_attempt && attempts >= max_attempts =>
            {
                Some(crash_limit_outcome(attempts, open_calls))
            }
            InterruptedTurn::Resumable { .. } => None,
        };
        if let Some(outcome) = outcome {
            tx.execute(
                "UPDATE mailbox SET status = 'dead_letter', attempts = ?2
                 WHERE id = ?1",
                params![row_id, attempts as i64],
            )
            .map_err(map_sql_err)?;
            let ev = HostEvent::TurnFinished {
                turn_id,
                outcome,
                cost: None,
            };
            insert_outbox_events(tx, id_str, next_event_seq, &[ev], now_ms)?;
        } else {
            tx.execute(
                "UPDATE mailbox SET status = 'queued', attempts = ?2
                 WHERE id = ?1",
                params![row_id, attempts as i64],
            )
            .map_err(map_sql_err)?;
        }
    }
    Ok(())
}

fn verify_active_fence(
    tx: &rusqlite::Transaction<'_>,
    id_str: &str,
    expected_fence: u64,
) -> Result<(u64, u64), StoreError> {
    let row: Option<(i64, String, i64, i64)> = tx
        .query_row_cached(
            "SELECT fence, lifecycle, next_event_seq, history_version
             FROM instances WHERE instance_id = ?1",
            params![id_str],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()
        .map_err(map_sql_err)?;

    match row {
        Some((observed, lifecycle, next_event_seq, history_version)) => {
            if observed as u64 != expected_fence || lifecycle != "active" {
                return Err(StoreError::FenceLost {
                    instance_id: id_str.to_string(),
                    expected: expected_fence,
                    observed: observed as u64,
                });
            }
            Ok((next_event_seq as u64, history_version as u64))
        }
        None => Err(StoreError::FenceLost {
            instance_id: id_str.to_string(),
            expected: expected_fence,
            observed: 0,
        }),
    }
}

fn hidden_ranges(conn: &Connection, id_str: &str) -> Result<HiddenRanges, StoreError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT seq, turn_id, kind_json, metadata_json FROM frame_entries
             WHERE instance_id = ?1
               AND (kind_json LIKE '{\"Rewind\":%' OR kind_json LIKE '{\"Redo\":%')
             ORDER BY seq ASC",
        )
        .map_err(map_sql_err)?;
    let rows = stmt.query(params![id_str]).map_err(map_sql_err)?;
    let markers = decode_rows(rows, |r| frame_from_row(r))?;
    Ok(HiddenRanges::from_markers(&markers))
}

fn hidden_turn_ids(
    conn: &Connection,
    id_str: &str,
) -> Result<std::collections::HashSet<String>, StoreError> {
    let ranges = hidden_ranges(conn, id_str)?;
    let mut hidden = std::collections::HashSet::new();
    if ranges.is_empty() {
        return Ok(hidden);
    }
    let mut stmt = conn
        .prepare_cached("SELECT seq, turn_id FROM frame_entries WHERE instance_id = ?1")
        .map_err(map_sql_err)?;
    let rows = stmt
        .query_map(params![id_str], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })
        .map_err(map_sql_err)?;
    let mut visible = std::collections::HashSet::new();
    for row in rows {
        let (seq, turn_id) = row.map_err(map_sql_err)?;
        if ranges.hides_seq(seq as u64) {
            hidden.insert(turn_id);
        } else {
            visible.insert(turn_id);
        }
    }
    hidden.retain(|t| !visible.contains(t));
    Ok(hidden)
}

fn pending_mailbox_rows(conn: &Connection, id_str: &str) -> Result<u64, StoreError> {
    conn.query_row(
        "SELECT COUNT(*) FROM mailbox
         WHERE instance_id = ?1 AND status IN ('queued', 'claimed')",
        params![id_str],
        |r| r.get::<_, i64>(0),
    )
    .map(|n| n.max(0) as u64)
    .map_err(map_sql_err)
}

fn insert_frame_rows(
    tx: &rusqlite::Transaction<'_>,
    id_str: &str,
    entries: &[FrameEntry],
    now_ms: u64,
    history_version: &mut u64,
) -> Result<u64, StoreError> {
    let mut max_seq = 0u64;
    for entry in entries {
        let kind_json = serde_json::to_string(&entry.kind)?;
        let meta_json = serde_json::to_string(&entry.metadata)?;
        tx.execute(
            "INSERT OR REPLACE INTO frame_entries
             (instance_id, seq, turn_id, kind_json, metadata_json, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                id_str,
                entry.seq as i64,
                entry.turn_id,
                kind_json,
                meta_json,
                now_ms as i64
            ],
        )
        .map_err(map_sql_err)?;
        if let Some(steer_seq) = entry.metadata.steer_seq {
            tx.execute(
                "DELETE FROM pending_steers WHERE instance_id = ?1 AND seq = ?2",
                params![id_str, steer_seq as i64],
            )
            .map_err(map_sql_err)?;
        }
        if matches!(&entry.kind, FrameEntryKind::AssistantToolCalls { .. }) {
            tx.execute(
                "UPDATE mailbox SET tool_intent_recorded = 1
                 WHERE instance_id = ?1 AND turn_id = ?2 AND status = 'claimed'",
                params![id_str, entry.turn_id],
            )
            .map_err(map_sql_err)?;
        }
        max_seq = max_seq.max(entry.seq);
        *history_version += 1;
    }
    Ok(max_seq)
}

fn extend_lease_if_due(
    tx: &rusqlite::Transaction<'_>,
    id_str: &str,
    expected_fence: u64,
    lease_ms: u64,
    now_ms: u64,
) -> Result<(), StoreError> {
    let renew_below = now_ms.saturating_add(lease_ms - lease_ms / 3);
    tx.execute(
        "UPDATE instances
         SET lease_expires_at_ms = ?2,
             updated_at_ms = ?3
         WHERE instance_id = ?1 AND fence = ?4 AND lifecycle = 'active'
           AND (lease_expires_at_ms IS NULL OR lease_expires_at_ms < ?5 OR lease_expires_at_ms > ?2)",
        params![
            id_str,
            now_ms.saturating_add(lease_ms) as i64,
            now_ms as i64,
            expected_fence as i64,
            renew_below as i64
        ],
    )
    .map_err(map_sql_err)?;
    Ok(())
}

fn start_event_seqs(conn: &Connection, instance_id: &str) -> Result<(), StoreError> {
    let issued: Option<i64> = conn
        .query_row(
            "SELECT seq FROM sqlite_sequence WHERE name = 'durable_events'",
            [],
            |r| r.get(0),
        )
        .optional()
        .map_err(map_sql_err)?;
    let Some(issued) = issued.filter(|seq| *seq > 0) else {
        return Ok(());
    };
    conn.execute(
        "UPDATE sqlite_sequence SET seq = ?1 WHERE name = 'durable_events'",
        params![issued + 1],
    )
    .map_err(map_sql_err)?;
    conn.execute(
        "UPDATE instances SET next_event_seq = ?2, first_event_seq = ?2 WHERE instance_id = ?1",
        params![instance_id, issued + 2],
    )
    .map_err(map_sql_err)?;
    Ok(())
}

fn insert_outbox_events(
    tx: &rusqlite::Transaction<'_>,
    id_str: &str,
    next_event_seq: &mut u64,
    events: &[HostEvent],
    now_ms: u64,
) -> Result<(), StoreError> {
    for ev in events {
        let turn_id = event_turn_id(ev);
        let ev_json = serde_json::to_string(ev)?;
        tx.execute(
            "INSERT INTO durable_events (instance_id, event_seq, turn_id, event_json, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id_str, *next_event_seq as i64, turn_id, ev_json, now_ms as i64],
        )
        .map_err(map_sql_err)?;
        *next_event_seq += 1;
    }
    Ok(())
}

fn query_last_model_call(
    conn: &Connection,
    id_str: &str,
) -> Result<Option<(String, LastModelCall)>, StoreError> {
    conn.query_row(
        &format!(
            "SELECT root_turn_id, COALESCE(provider, ''), COALESCE(model, ''),
                    MAX(created_at_ms - latency_ms, 0)
             FROM traces
             WHERE instance_id = ?1 AND {SENT_THE_CONVERSATION}
             ORDER BY id DESC LIMIT 1"
        ),
        params![id_str],
        |r| {
            Ok((
                r.get(0)?,
                LastModelCall {
                    provider: r.get(1)?,
                    model: r.get(2)?,
                    started_at_ms: r.get::<_, i64>(3)?.max(0) as u64,
                },
            ))
        },
    )
    .optional()
    .map_err(map_sql_err)
}

fn query_instance_metrics(
    conn: &Connection,
    id_str: &str,
    root_turn_id: Option<&str>,
    since_clear: bool,
) -> Result<MetricsSummary, StoreError> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {USAGE_COLUMNS}
             FROM traces
             WHERE instance_id = ?1 AND event_type IN {MODEL_CALL_EVENTS}
               AND (?2 IS NULL OR root_turn_id = ?2)
               AND (NOT ?3 OR id > COALESCE(
                    (SELECT MAX(id) FROM traces
                     WHERE instance_id = ?1 AND event_type = '{TRACE_CHAT_CLEARED}'), 0))"
        ))
        .map_err(map_sql_err)?;
    let mut rows = stmt
        .query(params![id_str, root_turn_id, since_clear])
        .map_err(map_sql_err)?;
    let row = rows
        .next()
        .map_err(map_sql_err)?
        .ok_or_else(|| map_sql_err(rusqlite::Error::QueryReturnedNoRows))?;
    Ok(summary_of(usage_group(row, 0, String::new())?, Vec::new()))
}

const USAGE_COLUMNS: &str = "COUNT(*),
     COALESCE(SUM(tokens_in), 0),
     COALESCE(SUM(tokens_cached), 0),
     COALESCE(SUM(tokens_cache_write), 0),
     COALESCE(SUM(tokens_out), 0),
     COALESCE(SUM(tokens_reasoning), 0),
     COALESCE(AVG(latency_ms), 0.0),
     COALESCE(SUM(cost_microdollars), 0)";

struct InspectionRow {
    id_str: String,
    template_id: String,
    lifecycle: String,
    fence: u64,
    history_version: u64,
    checkpoint_seq: u64,
    compaction_summary: Option<String>,
    profile_json: String,
    suspended_json: Option<String>,
    last_active_at_ms: u64,
    next_event_seq: u64,
}

fn load_inspection_for_row(
    conn: &Connection,
    row: InspectionRow,
) -> Result<InstanceInspection, StoreError> {
    let InspectionRow {
        id_str,
        template_id,
        lifecycle,
        fence,
        history_version,
        checkpoint_seq,
        compaction_summary,
        profile_json,
        suspended_json,
        last_active_at_ms,
        next_event_seq,
    } = row;
    let core_profile: CoreProfile = serde_json::from_str(&profile_json)?;
    let (suspended_interaction, awaiting_judge) = split_judge_wait(suspended_json.as_deref());
    let mailbox_queued: u64 = conn
        .query_row(
            "SELECT COUNT(*) FROM mailbox WHERE instance_id = ?1 AND status = 'queued'",
            params![id_str],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0) as u64;
    let mailbox_claimed: u64 = conn
        .query_row(
            "SELECT COUNT(*) FROM mailbox WHERE instance_id = ?1 AND status = 'claimed'",
            params![id_str],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0) as u64;
    let mailbox_dead_letter: u64 = conn
        .query_row(
            "SELECT COUNT(*) FROM mailbox WHERE instance_id = ?1 AND status = 'dead_letter'",
            params![id_str],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0) as u64;
    let frame_entry_count: u64 = conn
        .query_row(
            "SELECT COUNT(*) FROM frame_entries WHERE instance_id = ?1",
            params![id_str],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0) as u64;
    let usage_summary = query_instance_metrics(conn, &id_str, None, false)?;
    let chat_usage = query_instance_metrics(conn, &id_str, None, true)?;
    let last_call = query_last_model_call(conn, &id_str)?;
    let last_turn_usage = match &last_call {
        Some((root, _)) => Some(query_instance_metrics(conn, &id_str, Some(root), false)?),
        None => None,
    };
    #[allow(clippy::type_complexity)]
    let (
        idle_compaction_due_at_ms,
        idle_compaction_cache_expires_at_ms,
        permission_mode,
        model_override,
        first_event_seq,
        oldest_event_seq,
    ): (
        Option<i64>,
        Option<i64>,
        Option<String>,
        Option<String>,
        i64,
        i64,
    ) = conn
        .query_row(
            "SELECT idle_compaction_due_at_ms, idle_compaction_cache_expires_at_ms,
                    permission_mode, model_override, first_event_seq,
                    COALESCE((SELECT MIN(event_seq) FROM durable_events
                              WHERE durable_events.instance_id = instances.instance_id),
                             next_event_seq)
             FROM instances WHERE instance_id = ?1",
            params![id_str],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .map_err(map_sql_err)?;

    Ok(InstanceInspection {
        instance_id: id_str,
        template_id,
        lifecycle: reported_lifecycle(lifecycle, suspended_interaction.is_some()),
        resident: false,
        fence,
        history_version,
        checkpoint_seq,
        compaction_summary,
        core_profile,
        last_active_at_ms,
        mailbox_queued,
        mailbox_claimed,
        mailbox_dead_letter,
        latest_event_seq: next_event_seq.saturating_sub(1),
        first_event_seq: first_event_seq as u64,
        oldest_event_seq: oldest_event_seq as u64,
        frame_entry_count,
        suspended_interaction,
        active_turn: None,
        active_subagents: 0,
        usage_summary,
        chat_usage,
        last_turn_usage,
        last_turn_id: last_call.as_ref().map(|(root, _)| root.clone()),
        idle_compaction_due_at_ms: idle_compaction_due_at_ms.map(|v| v as u64),
        idle_compaction_cache_expires_at_ms: idle_compaction_cache_expires_at_ms.map(|v| v as u64),
        last_model_call_at_ms: last_call.as_ref().map(|(_, call)| call.started_at_ms),
        last_model_call: last_call.map(|(_, call)| call),
        prompt_cache_expires_at_ms: None,
        context: None,
        permission_mode: permission_mode.as_deref().and_then(parse_permission_mode),
        awaiting_judge,
        model_override: model_override.as_deref().and_then(parse_model_override),
        model: None,
    })
}

#[async_trait]
impl BorrilStore for SqliteStore {
    async fn claim_and_hydrate(
        &self,
        instance_id: &InstanceId,
        owner_boot_id: &str,
        lease_ms: u64,
        now_ms: u64,
    ) -> Result<HydratedInstance, StoreError> {
        instance_id.validate().map_err(StoreError::InvalidId)?;
        let id = instance_id.clone();
        let id_str = instance_id.canonical();
        let boot_id = owner_boot_id.to_string();

        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;

            let inserted = tx.execute_cached(
                "INSERT OR IGNORE INTO instances
                 (instance_id, template_id, lifecycle, fence, last_active_at_ms, updated_at_ms)
                 VALUES (?1, ?2, 'hibernated', 0, ?3, ?3)",
                params![id_str, id.template_id, now_ms as i64],
            )
            .map_err(map_sql_err)?;
            if inserted > 0 {
                start_event_seqs(&tx, &id_str)?;
            }

            let prev_state: (String, Option<i64>, Option<String>, i64) = tx
                .query_row_cached(
                    "SELECT lifecycle, lease_expires_at_ms, suspended_state_json, next_event_seq
                     FROM instances WHERE instance_id = ?1",
                    params![id_str],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .map_err(map_sql_err)?;
            let (prev_lifecycle, prev_lease_exp, prev_susp, prev_next_event_seq) = prev_state;
            let taking_over_expired_lease = prev_lifecycle == "active"
                && prev_lease_exp.is_none_or(|exp| exp < now_ms as i64);

            let mut next_event_seq = prev_next_event_seq.max(1) as u64;
            if taking_over_expired_lease && prev_susp.is_none() {
                reconcile_claimed_mailbox_rows(&tx, &id_str, &mut next_event_seq, now_ms, true)?;
            }

            let lease_exp = now_ms.saturating_add(lease_ms);
            let updated = tx
                .execute_cached(
                    "UPDATE instances
                     SET lifecycle = 'active',
                         fence = fence + 1,
                         owner_boot_id = ?2,
                         lease_expires_at_ms = ?3,
                         next_event_seq = ?5,
                         updated_at_ms = ?4
                     WHERE instance_id = ?1
                       AND lifecycle != 'deleting'
                       AND (lifecycle IN ('hibernated', 'suspended') OR lease_expires_at_ms IS NULL OR lease_expires_at_ms < ?4)",
                    params![
                        id_str,
                        boot_id,
                        lease_exp as i64,
                        now_ms as i64,
                        next_event_seq as i64
                    ],
                )
                .map_err(map_sql_err)?;

            if updated == 0 {
                return Err(StoreError::AlreadyLeased {
                    instance_id: id_str,
                });
            }

            let row = tx
                .query_row_cached(
                    "SELECT template_id, fence, history_version, checkpoint_seq, compaction_summary,
                            host_truth_baseline, core_profile_json, suspended_state_json,
                            core_profile_baseline_json, thinking_floor_seq,
                            timezone, last_message_at_ms, permission_mode, model_override
                     FROM instances WHERE instance_id = ?1",
                    params![id_str],
                    |r| {
                        Ok((
                            (
                                r.get::<_, String>(0)?,
                                r.get::<_, i64>(1)? as u64,
                                r.get::<_, i64>(2)? as u64,
                                r.get::<_, i64>(3)? as u64,
                                r.get::<_, Option<String>>(4)?,
                                r.get::<_, String>(5)?,
                                r.get::<_, String>(6)?,
                                r.get::<_, Option<String>>(7)?,
                            ),
                            r.get::<_, Option<String>>(8)?,
                            r.get::<_, i64>(9)? as u64,
                            r.get::<_, Option<String>>(10)?,
                            r.get::<_, Option<i64>>(11)?.map(|v| v as u64),
                            r.get::<_, Option<String>>(12)?,
                            r.get::<_, Option<String>>(13)?,
                        ))
                    },
                )
                .map_err(map_sql_err)?;

            let (
                (
                    template_id,
                    fence,
                    history_version,
                    checkpoint_seq,
                    compaction_summary,
                    host_truth_str,
                    core_profile_str,
                    suspended_str,
                ),
                core_profile_baseline_str,
                thinking_floor_seq,
                timezone,
                last_message_at_ms,
                permission_mode,
                model_override,
            ) = row;
            let last_model_call = query_last_model_call(&tx, &id_str)?.map(|(_, call)| call);

            let mut stmt = tx
                .prepare(
                    "SELECT seq, turn_id, kind_json, metadata_json
                     FROM frame_entries
                     WHERE instance_id = ?1 AND seq >= ?2
                     ORDER BY seq ASC",
                )
                .map_err(map_sql_err)?;

            let rows = stmt
                .query(params![id_str, checkpoint_seq as i64])
                .map_err(map_sql_err)?;
            let frame_entries = decode_rows(rows, |r| frame_from_row(r))?;
            drop(stmt);
            let receipts = receipts_in(&tx, &id_str)?;

            let host_truth_baseline: Value = serde_json::from_str(&host_truth_str)?;
            let core_profile: CoreProfile = serde_json::from_str(&core_profile_str)?;
            let core_profile_baseline: Option<CoreProfile> = core_profile_baseline_str
                .map(|raw| serde_json::from_str(&raw))
                .transpose()?;
            let suspended: Option<SuspendedSnapshot> = match suspended_str {
                Some(s) => Some(serde_json::from_str(&s)?),
                None => None,
            };
            tx.commit().map_err(map_sql_err)?;

            Ok(HydratedInstance {
                instance_id: id,
                template_id,
                fence,
                history_version,
                checkpoint_seq,
                compaction_summary,
                host_truth_baseline,
                core_profile,
                core_profile_baseline,
                thinking_floor_seq,
                last_model_call,
                suspended,
                frame_entries,
                timezone,
                last_message_at_ms,
                permission_mode: permission_mode.as_deref().and_then(parse_permission_mode),
                model_override: model_override.as_deref().and_then(parse_model_override),
                receipts,
            })
        })
        .await
    }

    async fn renew_lease_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        new_lease_expires_at_ms: u64,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        let id_str = instance_id.canonical();
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            let _ = verify_active_fence(&tx, &id_str, expected_fence)?;
            extend_lease_if_due(
                &tx,
                &id_str,
                expected_fence,
                new_lease_expires_at_ms.saturating_sub(now_ms),
                now_ms,
            )?;
            tx.commit().map_err(map_sql_err)?;
            Ok(())
        })
        .await
    }

    async fn enqueue_mailbox(
        &self,
        instance_id: &InstanceId,
        envelope: &Envelope,
        idempotency_key: Option<&str>,
    ) -> Result<EnqueueResult, StoreError> {
        self.enqueue_mailbox_with_max_attempts(
            instance_id,
            envelope,
            idempotency_key,
            self.default_max_attempts,
        )
        .await
    }

    async fn pop_mailbox_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
    ) -> Result<Option<QueuedMailboxItem>, StoreError> {
        let id_str = instance_id.canonical();
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            let (next_event_seq, _) = verify_active_fence(&tx, &id_str, expected_fence)?;
            reconcile_queued_tool_intents(&tx, &id_str, next_event_seq)?;

            let next: Option<(i64, String, i64, i64)> = tx
                .query_row_cached(
                    "SELECT id, envelope_json, attempts, max_attempts FROM mailbox
                     WHERE instance_id = ?1 AND status = 'queued'
                     ORDER BY id ASC LIMIT 1",
                    params![id_str],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()
                .map_err(map_sql_err)?;

            let Some((row_id, env_json, attempts, max_attempts)) = next else {
                tx.commit().map_err(map_sql_err)?;
                return Ok(None);
            };
            let turn_started_at_ms: i64 = tx
                .query_row_cached(
                    "UPDATE mailbox
                     SET status = 'claimed',
                         turn_started_at_ms = COALESCE(turn_started_at_ms, ?2)
                     WHERE id = ?1
                     RETURNING turn_started_at_ms",
                    params![row_id, crate::time::now_epoch_ms() as i64],
                    |r| r.get(0),
                )
                .map_err(map_sql_err)?;
            tx.commit().map_err(map_sql_err)?;
            let envelope: Envelope = serde_json::from_str(&env_json)?;
            Ok(Some(QueuedMailboxItem {
                row_id,
                envelope,
                attempts: attempts.max(0) as u32,
                max_attempts: max_attempts.max(0) as u32,
                turn_started_at_ms: Some(turn_started_at_ms.max(0) as u64),
            }))
        })
        .await
    }

    async fn set_mailbox_status_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        row_id: i64,
        status: &str,
    ) -> Result<(), StoreError> {
        let id_str = instance_id.canonical();
        let st = status.to_string();
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            let _ = verify_active_fence(&tx, &id_str, expected_fence)?;
            tx.execute_cached(
                "UPDATE mailbox SET status = ?2 WHERE id = ?1 AND instance_id = ?3",
                params![row_id, st, id_str],
            )
            .map_err(map_sql_err)?;
            tx.commit().map_err(map_sql_err)?;
            Ok(())
        })
        .await
    }

    async fn append_frame_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        entries: &[FrameEntry],
        events: &[HostEvent],
        host_truth_baseline: Option<&Value>,
        lease_ms: u64,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        let id_str = instance_id.canonical();
        let entries = entries.to_vec();
        let events = events.to_vec();
        let baseline_json = host_truth_baseline.map(serde_json::to_string).transpose()?;

        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            let (mut next_event_seq, mut history_version) =
                verify_active_fence(&tx, &id_str, expected_fence)?;

            let max_seq = insert_frame_rows(&tx, &id_str, &entries, now_ms, &mut history_version)?;
            let last_message_at_ms = entries
                .iter()
                .filter(|e| matches!(e.kind, FrameEntryKind::UserInput { .. }))
                .filter_map(|e| e.metadata.timestamp_ms)
                .max();
            if let Some(at) = last_message_at_ms {
                tx.execute_cached(
                    "UPDATE instances
                     SET last_message_at_ms = MAX(COALESCE(last_message_at_ms, 0), ?2)
                     WHERE instance_id = ?1",
                    params![id_str, at as i64],
                )
                .map_err(map_sql_err)?;
            }

            for call_id in answered_calls(&entries) {
                tx.execute_cached(
                    "DELETE FROM tool_receipts WHERE instance_id = ?1 AND call_id = ?2",
                    params![id_str, call_id],
                )
                .map_err(map_sql_err)?;
            }

            insert_outbox_events(&tx, &id_str, &mut next_event_seq, &events, now_ms)?;

            let next_frame_seq = max_seq + 1;
            tx.execute_cached(
                "UPDATE instances
                 SET next_frame_seq = MAX(next_frame_seq, ?2),
                     next_event_seq = ?3,
                     history_version = ?4,
                     host_truth_baseline = COALESCE(?5, host_truth_baseline),
                     last_active_at_ms = ?6,
                     updated_at_ms = ?6
                 WHERE instance_id = ?1 AND fence = ?7 AND lifecycle = 'active'",
                params![
                    id_str,
                    next_frame_seq as i64,
                    next_event_seq as i64,
                    history_version as i64,
                    baseline_json,
                    now_ms as i64,
                    expected_fence as i64
                ],
            )
            .map_err(map_sql_err)?;
            extend_lease_if_due(&tx, &id_str, expected_fence, lease_ms, now_ms)?;

            tx.commit().map_err(map_sql_err)?;
            Ok(())
        })
        .await
    }

    async fn pending_mailbox_count(&self, instance_id: &InstanceId) -> Result<u64, StoreError> {
        let id_str = instance_id.canonical();
        self.run_blocking(move |conn| pending_mailbox_rows(conn, &id_str))
            .await
    }

    async fn remove_queued_turn(
        &self,
        instance_id: &InstanceId,
        turn_id: &str,
    ) -> Result<bool, StoreError> {
        let id_str = instance_id.canonical();
        let turn_id = turn_id.to_string();
        self.run_blocking(move |conn| {
            let removed = conn
                .execute_cached(
                    "DELETE FROM mailbox
                     WHERE instance_id = ?1 AND turn_id = ?2 AND status = 'queued'",
                    params![id_str, turn_id],
                )
                .map_err(map_sql_err)?;
            Ok(removed > 0)
        })
        .await
    }

    async fn apply_head_move_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        entries: &[FrameEntry],
        event: &HostEvent,
        last_message_at_ms: Option<u64>,
        dispatch: Option<&Envelope>,
        lease_ms: u64,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        let id_str = instance_id.canonical();
        let entries = entries.to_vec();
        let event = event.clone();
        let dispatch = dispatch
            .map(|env| serde_json::to_string(env).map(|json| (env.turn_id.clone(), json)))
            .transpose()?;
        let max_attempts = self.default_max_attempts.max(1) as i64;
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            let (mut next_event_seq, mut history_version) =
                verify_active_fence(&tx, &id_str, expected_fence)?;
            let pending = pending_mailbox_rows(&tx, &id_str)?;
            if pending > 0 {
                return Err(StoreError::MailboxBusy {
                    instance_id: id_str,
                    pending,
                });
            }
            let max_seq =
                insert_frame_rows(&tx, &id_str, &entries, now_ms, &mut history_version)?;
            insert_outbox_events(
                &tx,
                &id_str,
                &mut next_event_seq,
                std::slice::from_ref(&event),
                now_ms,
            )?;
            if let Some((turn_id, env_json)) = dispatch {
                tx.execute_cached(
                    "INSERT INTO mailbox
                     (instance_id, turn_id, idempotency_key, envelope_json, status, attempts, max_attempts, created_at_ms)
                     VALUES (?1, ?2, NULL, ?3, 'queued', 0, ?4, ?5)",
                    params![id_str, turn_id, env_json, max_attempts, now_ms as i64],
                )
                .map_err(map_sql_err)?;
            }
            tx.execute_cached(
                "UPDATE instances
                 SET next_frame_seq = MAX(next_frame_seq, ?2),
                     next_event_seq = ?3,
                     history_version = ?4,
                     last_message_at_ms = ?5,
                     lease_expires_at_ms = ?6,
                     last_active_at_ms = ?7,
                     updated_at_ms = ?7
                 WHERE instance_id = ?1 AND fence = ?8 AND lifecycle = 'active'",
                params![
                    id_str,
                    (max_seq + 1) as i64,
                    next_event_seq as i64,
                    history_version as i64,
                    last_message_at_ms.map(|v| v as i64),
                    now_ms.saturating_add(lease_ms) as i64,
                    now_ms as i64,
                    expected_fence as i64
                ],
            )
            .map_err(map_sql_err)?;
            tx.commit().map_err(map_sql_err)?;
            Ok(())
        })
        .await
    }

    async fn persist_suspension_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        snapshot: &SuspendedSnapshot,
        events: &[HostEvent],
        now_ms: u64,
    ) -> Result<(), StoreError> {
        let id_str = instance_id.canonical();
        let snap_json = serde_json::to_string(snapshot)?;
        let suspended_interaction = snapshot.interaction.clone();
        let events = events.to_vec();

        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            let (mut next_event_seq, _) = verify_active_fence(&tx, &id_str, expected_fence)?;
            insert_outbox_events(&tx, &id_str, &mut next_event_seq, &events, now_ms)?;

            tx.execute_cached(
                "UPDATE instances
                 SET lifecycle = 'suspended',
                     fence = fence + 1,
                     owner_boot_id = NULL,
                     lease_expires_at_ms = NULL,
                     suspended_state_json = ?2,
                     next_event_seq = ?3,
                     updated_at_ms = ?4
                 WHERE instance_id = ?1 AND fence = ?5 AND lifecycle = 'active'",
                params![
                    id_str,
                    snap_json,
                    next_event_seq as i64,
                    now_ms as i64,
                    expected_fence as i64
                ],
            )
            .map_err(map_sql_err)?;
            record_subagent_outcome(
                &tx,
                &id_str,
                &TurnOutcome::Suspended {
                    interaction: suspended_interaction,
                    usage: TokenUsage::default(),
                },
                now_ms,
            )?;
            tx.commit().map_err(map_sql_err)?;
            Ok(())
        })
        .await
    }

    async fn persist_judge_wait_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        snapshot: &SuspendedSnapshot,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        let id_str = instance_id.canonical();
        let snap_json = serde_json::to_string(snapshot)?;
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            let _ = verify_active_fence(&tx, &id_str, expected_fence)?;
            tx.execute_cached(
                "UPDATE instances
                 SET suspended_state_json = ?2,
                     updated_at_ms = ?3
                 WHERE instance_id = ?1 AND fence = ?4 AND lifecycle = 'active'",
                params![id_str, snap_json, now_ms as i64, expected_fence as i64],
            )
            .map_err(map_sql_err)?;
            tx.commit().map_err(map_sql_err)?;
            Ok(())
        })
        .await
    }

    async fn clear_suspension_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        events: &[HostEvent],
        now_ms: u64,
    ) -> Result<(), StoreError> {
        let id_str = instance_id.canonical();
        let events = events.to_vec();
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            let (mut next_event_seq, _) = verify_active_fence(&tx, &id_str, expected_fence)?;
            if !events.is_empty() {
                insert_outbox_events(&tx, &id_str, &mut next_event_seq, &events, now_ms)?;
                tx.execute_cached(
                    "UPDATE instances SET next_event_seq = ?2 WHERE instance_id = ?1",
                    params![id_str, next_event_seq as i64],
                )
                .map_err(map_sql_err)?;
            }
            tx.execute_cached(
                "UPDATE instances
                 SET suspended_state_json = NULL,
                     updated_at_ms = ?2
                 WHERE instance_id = ?1 AND fence = ?3 AND lifecycle = 'active'",
                params![id_str, now_ms as i64, expected_fence as i64],
            )
            .map_err(map_sql_err)?;
            tx.execute_cached(
                "UPDATE subagents SET status = 'running', updated_at_ms = ?2
                 WHERE instance_id = ?1 AND status = 'waiting'",
                params![id_str, now_ms as i64],
            )
            .map_err(map_sql_err)?;
            tx.commit().map_err(map_sql_err)?;
            Ok(())
        })
        .await
    }

    async fn append_durable_event_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        event: &HostEvent,
        now_ms: u64,
    ) -> Result<u64, StoreError> {
        let id_str = instance_id.canonical();
        let event = event.clone();
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            let (mut next_event_seq, _) = verify_active_fence(&tx, &id_str, expected_fence)?;
            let assigned = next_event_seq;
            insert_outbox_events(&tx, &id_str, &mut next_event_seq, &[event], now_ms)?;
            tx.execute_cached(
                "UPDATE instances SET next_event_seq = ?2 WHERE instance_id = ?1",
                params![id_str, next_event_seq as i64],
            )
            .map_err(map_sql_err)?;
            tx.commit().map_err(map_sql_err)?;
            Ok(assigned)
        })
        .await
    }

    async fn commit_turn_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        turn_id: &str,
        outcome: &TurnOutcome,
        cost: &TurnCost,
        core_profile: &CoreProfile,
        core_profile_baseline: Option<&CoreProfile>,
        lease_ms: u64,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        let id_str = instance_id.canonical();
        let turn_id = turn_id.to_string();
        let outcome = outcome.clone();
        let cost = *cost;
        let profile_json = serde_json::to_string(core_profile)?;
        let baseline_json = core_profile_baseline
            .map(serde_json::to_string)
            .transpose()?;

        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            let (mut next_event_seq, _) = verify_active_fence(&tx, &id_str, expected_fence)?;
            let ev = HostEvent::TurnFinished {
                turn_id: turn_id.clone(),
                outcome: outcome.clone(),
                cost: Some(cost),
            };
            insert_outbox_events(&tx, &id_str, &mut next_event_seq, &[ev], now_ms)?;

            record_subagent_outcome(&tx, &id_str, &outcome, now_ms)?;

            let mb_status = match &outcome {
                TurnOutcome::Completed { .. } => "done",
                _ => "failed",
            };
            tx.execute_cached(
                "UPDATE mailbox SET status = ?3
                 WHERE instance_id = ?1 AND turn_id = ?2 AND status = 'claimed'",
                params![id_str, turn_id, mb_status],
            )
            .map_err(map_sql_err)?;
            drop_read_receipts(&tx, &id_str, &turn_id)?;

            tx.execute_cached(
                "UPDATE instances
                 SET core_profile_json = ?2,
                     core_profile_baseline_json = COALESCE(?6, core_profile_baseline_json),
                     suspended_state_json = NULL,
                     next_event_seq = ?3,
                     last_active_at_ms = ?4,
                     updated_at_ms = ?4
                 WHERE instance_id = ?1 AND fence = ?5 AND lifecycle = 'active'",
                params![
                    id_str,
                    profile_json,
                    next_event_seq as i64,
                    now_ms as i64,
                    expected_fence as i64,
                    baseline_json
                ],
            )
            .map_err(map_sql_err)?;
            extend_lease_if_due(&tx, &id_str, expected_fence, lease_ms, now_ms)?;
            tx.commit().map_err(map_sql_err)?;
            Ok(())
        })
        .await
    }

    async fn advance_checkpoint_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        new_checkpoint_seq: u64,
        summary: &str,
        core_profile_baseline: &CoreProfile,
        host_truth_baseline: &Value,
        thinking_floor_seq: u64,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        let id_str = instance_id.canonical();
        let summary_str = summary.to_string();
        let profile_baseline_json = serde_json::to_string(core_profile_baseline)?;
        let host_truth_json = serde_json::to_string(host_truth_baseline)?;
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            let _ = verify_active_fence(&tx, &id_str, expected_fence)?;
            tx.execute_cached(
                "UPDATE instances
                 SET checkpoint_seq = ?2,
                     compaction_summary = NULLIF(?3, ''),
                     core_profile_baseline_json = ?6,
                     host_truth_baseline = ?7,
                     thinking_floor_seq = ?8,
                     updated_at_ms = ?4
                 WHERE instance_id = ?1 AND fence = ?5 AND lifecycle = 'active'",
                params![
                    id_str,
                    new_checkpoint_seq as i64,
                    summary_str,
                    now_ms as i64,
                    expected_fence as i64,
                    profile_baseline_json,
                    host_truth_json,
                    thinking_floor_seq as i64
                ],
            )
            .map_err(map_sql_err)?;
            tx.commit().map_err(map_sql_err)?;
            Ok(())
        })
        .await
    }

    async fn release_lease_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        target_lifecycle: &str,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        let id_str = instance_id.canonical();
        let target = target_lifecycle.to_string();
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            let _ = verify_active_fence(&tx, &id_str, expected_fence)?;
            tx.execute_cached(
                "UPDATE instances
                 SET lifecycle = ?2,
                     fence = fence + 1,
                     owner_boot_id = NULL,
                     lease_expires_at_ms = NULL,
                     updated_at_ms = ?3
                 WHERE instance_id = ?1 AND fence = ?4 AND lifecycle = 'active'",
                params![id_str, target, now_ms as i64, expected_fence as i64],
            )
            .map_err(map_sql_err)?;
            if target == "hibernated" {
                tx.execute_cached(
                    "UPDATE mailbox SET status = 'queued'
                     WHERE instance_id = ?1 AND status = 'claimed'",
                    params![id_str],
                )
                .map_err(map_sql_err)?;
            }
            tx.commit().map_err(map_sql_err)?;
            Ok(())
        })
        .await
    }

    async fn events_since(
        &self,
        instance_id: &InstanceId,
        after_seq: u64,
        limit: usize,
    ) -> Result<Vec<DurableEventRecord>, StoreError> {
        let id_str = instance_id.canonical();
        self.run_blocking(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT event_seq, turn_id, event_json, created_at_ms
                     FROM durable_events
                     WHERE instance_id = ?1 AND event_seq > ?2
                     ORDER BY event_seq ASC
                     LIMIT ?3",
                )
                .map_err(map_sql_err)?;

            let rows = stmt
                .query_map(params![id_str, after_seq as i64, limit as i64], |r| {
                    let event_seq: i64 = r.get(0)?;
                    let turn_id: String = r.get(1)?;
                    let event_json: String = r.get(2)?;
                    let created_at_ms: i64 = r.get(3)?;
                    Ok((event_seq, turn_id, event_json, created_at_ms))
                })
                .map_err(map_sql_err)?;

            let mut out = Vec::new();
            for row in rows {
                let (event_seq, turn_id, event_json, created_at_ms) = row.map_err(map_sql_err)?;
                let event: HostEvent = serde_json::from_str(&event_json)?;
                out.push(DurableEventRecord {
                    instance_id: id_str.clone(),
                    event_seq: event_seq as u64,
                    turn_id,
                    event,
                    created_at_ms: created_at_ms as u64,
                });
            }
            Ok(out)
        })
        .await
    }

    async fn interaction_answer(
        &self,
        instance_id: &InstanceId,
        interaction_id: &str,
    ) -> Result<Option<DurableEventRecord>, StoreError> {
        let id_str = instance_id.canonical();
        let interaction_id = interaction_id.to_string();
        self.run_blocking(move |conn| {
            let row = conn
                .query_row_cached(ANSWER_EVENT_SQL, params![id_str, interaction_id], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)?,
                    ))
                })
                .optional()
                .map_err(map_sql_err)?;
            row.map(|(event_seq, turn_id, event_json, created_at_ms)| {
                Ok(DurableEventRecord {
                    instance_id: id_str.clone(),
                    event_seq: event_seq as u64,
                    turn_id,
                    event: serde_json::from_str(&event_json)?,
                    created_at_ms: created_at_ms as u64,
                })
            })
            .transpose()
        })
        .await
    }

    async fn suspended_turn_id(
        &self,
        instance_id: &InstanceId,
        interaction_id: &str,
    ) -> Result<Option<String>, StoreError> {
        let id_str = instance_id.canonical();
        let interaction_id = interaction_id.to_string();
        self.run_blocking(move |conn| {
            let snapshot: Option<String> = conn
                .query_row_cached(
                    "SELECT suspended_state_json FROM instances WHERE instance_id = ?1",
                    params![id_str],
                    |r| r.get(0),
                )
                .optional()
                .map_err(map_sql_err)?
                .flatten();
            Ok(waiting_turn_id(snapshot.as_deref(), &interaction_id))
        })
        .await
    }

    async fn reap_orphaned_leases(
        &self,
        current_boot_id: &str,
        now_ms: u64,
        exclusive: bool,
        limit: usize,
    ) -> Result<Vec<String>, StoreError> {
        let boot_id = current_boot_id.to_owned();
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            let mut stmt = tx
                .prepare(
                    "SELECT instance_id, suspended_state_json, next_event_seq FROM instances
                     WHERE lifecycle = 'active'
                       AND (?3 OR lease_expires_at_ms IS NULL OR lease_expires_at_ms < ?1)
                       AND (owner_boot_id IS NULL OR owner_boot_id != ?2)
                     ORDER BY instance_id
                     LIMIT ?4",
                )
                .map_err(map_sql_err)?;
            let orphaned: Vec<(String, Option<String>, i64)> = stmt
                .query_map(params![now_ms as i64, boot_id, exclusive, limit], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
                .map_err(map_sql_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(map_sql_err)?;
            drop(stmt);

            let mut reaped_ids = Vec::with_capacity(orphaned.len());
            for (id_str, susp_json, next_ev_raw) in orphaned {
                let target_lifecycle = if susp_json.is_some() {
                    "suspended"
                } else {
                    "hibernated"
                };
                let mut next_event_seq = next_ev_raw.max(1) as u64;

                if target_lifecycle == "hibernated" {
                    reconcile_claimed_mailbox_rows(
                        &tx,
                        &id_str,
                        &mut next_event_seq,
                        now_ms,
                        true,
                    )?;
                }

                tx.execute_cached(
                    "UPDATE instances
                     SET lifecycle = ?2,
                         fence = fence + 1,
                         owner_boot_id = NULL,
                         lease_expires_at_ms = NULL,
                         next_event_seq = ?3,
                         updated_at_ms = ?4
                     WHERE instance_id = ?1",
                    params![
                        id_str,
                        target_lifecycle,
                        next_event_seq as i64,
                        now_ms as i64
                    ],
                )
                .map_err(map_sql_err)?;
                reaped_ids.push(id_str);
            }
            tx.commit().map_err(map_sql_err)?;
            Ok(reaped_ids)
        })
        .await
    }

    async fn list_own_leases_page(
        &self,
        boot_id: &str,
        now_ms: u64,
        limit: usize,
        after_instance: Option<&InstanceId>,
    ) -> Result<Vec<(InstanceId, u64)>, StoreError> {
        let boot_id = boot_id.to_owned();
        let limit = limit.clamp(1, 1000) as i64;
        let after = after_instance
            .map(InstanceId::canonical)
            .unwrap_or_default();
        self.run_blocking(move |conn| {
            let rows = conn
                .prepare_cached(
                    "SELECT instance_id, fence FROM instances i
                     WHERE lifecycle = 'active' AND owner_boot_id = ?1 AND +instance_id > ?2
                       AND instr(instance_id, ':') > 0
                       AND (lease_expires_at_ms IS NULL OR lease_expires_at_ms < ?3
                            OR EXISTS (SELECT 1 FROM mailbox m
                                       WHERE m.instance_id = i.instance_id
                                         AND m.status = 'queued'))
                     ORDER BY +instance_id LIMIT ?4",
                )
                .map_err(map_sql_err)?
                .query_map(params![boot_id, after, now_ms as i64, limit], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64))
                })
                .map_err(map_sql_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(map_sql_err)?;
            Ok(parse_leases(rows))
        })
        .await
    }

    async fn list_recovery_queue_page(
        &self,
        limit: usize,
        after_instance: Option<&InstanceId>,
    ) -> Result<Vec<InstanceId>, StoreError> {
        let limit = limit.clamp(1, 1000) as i64;
        let after = after_instance
            .map(InstanceId::canonical)
            .unwrap_or_default();
        self.run_blocking(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT DISTINCT m.instance_id
                 FROM mailbox m LEFT JOIN instances i ON i.instance_id = m.instance_id
                 WHERE m.status = 'queued' AND m.instance_id > ?1
                   AND instr(m.instance_id, ':') > 0
                   AND (i.instance_id IS NULL OR i.lifecycle = 'hibernated')
                 ORDER BY m.instance_id LIMIT ?2",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params![after, limit], |row| row.get::<_, String>(0))
                .map_err(map_sql_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(map_sql_err)?;
            Ok(parse_instance_ids(rows))
        })
        .await
    }

    async fn checkpoint_wal(&self) -> Result<(), StoreError> {
        self.run_blocking(|conn| {
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
            Ok(())
        })
        .await
    }

    async fn vault_insert(&self, entry: &VaultEntry) -> Result<(), StoreError> {
        let entry = entry.clone();
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            insert_vault_entry(&tx, &entry)?;
            tx.commit().map_err(map_sql_err)
        })
        .await
    }

    async fn vault_insert_for_turn(
        &self,
        instance_id: &InstanceId,
        entry: &VaultEntry,
    ) -> Result<bool, StoreError> {
        let id_str = instance_id.canonical();
        let entry = entry.clone();
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            if !erasure::turn_alive(&tx, &id_str, &entry.source_turn_id)?
                || hidden_turn_ids(&tx, &id_str)?.contains(&entry.source_turn_id)
            {
                return Ok(false);
            }
            insert_vault_entry(&tx, &entry)?;
            tx.commit().map_err(map_sql_err)?;
            Ok(true)
        })
        .await
    }

    async fn vault_recall(
        &self,
        namespace: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<VaultEntry>, StoreError> {
        let ns = namespace.to_string();
        let safe_query: String = without_nul(query)
            .split_whitespace()
            .filter(|w| !w.is_empty())
            .map(|w| format!("\"{}\"", w.replace('"', "")))
            .collect::<Vec<_>>()
            .join(" OR ");
        if safe_query.is_empty() {
            return Ok(Vec::new());
        }

        self.run_blocking(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT v.id, v.namespace, v.category, v.content, v.source_turn_id,
                            v.confidence, v.citation_count, v.last_cited_at_ms, v.created_at_ms
                     FROM vault_fts f
                     JOIN vault_entries v ON v.rowid = f.rowid
                     WHERE v.namespace = ?1 AND vault_fts MATCH ?2
                     ORDER BY (bm25(vault_fts) - (v.citation_count * 0.5)) ASC
                     LIMIT ?3",
                )
                .map_err(map_sql_err)?;

            let hidden = match ns.strip_prefix("vault:") {
                Some(instance) => hidden_turn_ids(conn, instance)?,
                None => Default::default(),
            };
            let fetch = if hidden.is_empty() { limit as i64 } else { -1 };
            let mut rows = stmt
                .query(params![ns, safe_query, fetch])
                .map_err(map_sql_err)?;

            let mut out = Vec::new();
            while let Some(row) = rows.next().map_err(map_sql_err)? {
                let entry = vault_from_row(row)?;
                if hidden.contains(&entry.source_turn_id) {
                    continue;
                }
                out.push(entry);
                if out.len() >= limit {
                    break;
                }
            }
            Ok(out)
        })
        .await
    }

    async fn vault_record_citation(&self, entry_id: &str, now_ms: u64) -> Result<(), StoreError> {
        let id = entry_id.to_string();
        self.run_blocking(move |conn| {
            conn.execute_cached(
                "UPDATE vault_entries
                 SET citation_count = citation_count + 1,
                     last_cited_at_ms = ?2
                 WHERE id = ?1",
                params![id, now_ms as i64],
            )
            .map_err(map_sql_err)?;
            Ok(())
        })
        .await
    }

    async fn store_artifact(&self, artifact: &ArtifactRecord) -> Result<(), StoreError> {
        let art = artifact.clone();
        self.run_blocking(move |conn| insert_artifact(conn, &art))
            .await
    }

    async fn store_turn_artifact(&self, artifact: &ArtifactRecord) -> Result<bool, StoreError> {
        let art = artifact.clone();
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            if !erasure::turn_alive(&tx, &art.instance_id, &art.turn_id)? {
                return Ok(false);
            }
            insert_artifact(&tx, &art)?;
            tx.commit().map_err(map_sql_err)?;
            Ok(true)
        })
        .await
    }

    async fn load_artifact(&self, artifact_id: &str) -> Result<Option<ArtifactRecord>, StoreError> {
        let id = artifact_id.to_string();
        self.run_blocking(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT artifact_id, instance_id, turn_id, bookmark_key, content_type, byte_len, sha256, content, created_at_ms, trusted
                     FROM artifacts WHERE artifact_id = ?1",
                )
                .map_err(map_sql_err)?;
            let rows = stmt.query(params![id]).map_err(map_sql_err)?;
            decode_first(rows, |r| artifact_from_row(r))
        })
        .await
    }

    async fn list_artifacts(
        &self,
        instance_id: &InstanceId,
        turn_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ArtifactSummary>, StoreError> {
        let id_str = instance_id.canonical();
        let turn_filter = turn_id.map(String::from);
        let lim = limit.clamp(1, 500) as i64;
        self.run_blocking(move |conn| {
            let mut sql = String::from(
                "SELECT artifact_id, instance_id, turn_id, bookmark_key, content_type, byte_len, sha256, created_at_ms
                 FROM artifacts WHERE instance_id = ?1",
            );
            let mut vals: Vec<SqlVal> = vec![SqlVal::Text(id_str)];
            if let Some(tid) = turn_filter {
                sql.push_str(" AND turn_id = ?2");
                vals.push(SqlVal::Text(tid));
                sql.push_str(" ORDER BY created_at_ms DESC LIMIT ?3");
            } else {
                sql.push_str(" ORDER BY created_at_ms DESC LIMIT ?2");
            }
            vals.push(SqlVal::Integer(lim));

            let mut stmt = conn.prepare(&sql).map_err(map_sql_err)?;
            let rows = stmt
                .query(rusqlite::params_from_iter(vals))
                .map_err(map_sql_err)?;
            decode_rows(rows, |r| artifact_summary_from_row(r))
        })
        .await
    }

    async fn append_trace(&self, trace: &TraceRecord) -> Result<(), StoreError> {
        let tr = trace.clone();
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            insert_trace(&tx, &tr)?;
            tx.commit().map_err(map_sql_err)
        })
        .await
    }

    async fn append_turn_trace(&self, trace: &TraceRecord) -> Result<bool, StoreError> {
        let tr = trace.clone();
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            if !erasure::turn_alive(&tx, &tr.instance_id, &tr.turn_id)? {
                return Ok(false);
            }
            insert_trace(&tx, &tr)?;
            tx.commit().map_err(map_sql_err)?;
            Ok(true)
        })
        .await
    }

    async fn append_instance_trace(&self, trace: &TraceRecord) -> Result<bool, StoreError> {
        let tr = trace.clone();
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            if !erasure::instance_alive(&tx, &tr.instance_id)? {
                return Ok(false);
            }
            insert_trace(&tx, &tr)?;
            tx.commit().map_err(map_sql_err)?;
            Ok(true)
        })
        .await
    }

    async fn query_traces(&self, query: &TraceQuery) -> Result<Vec<TraceRecord>, StoreError> {
        let q = query.clone();
        let lim = if q.limit == 0 { 100 } else { q.limit.min(500) } as i64;
        self.run_blocking(move |conn| {
            let mut sql = format!("SELECT {TRACE_COLUMNS} FROM traces WHERE 1=1");
            let mut vals: Vec<SqlVal> = Vec::new();
            if let Some(ref inst) = q.instance_id {
                vals.push(SqlVal::Text(inst.clone()));
                sql.push_str(&format!(" AND instance_id = ?{}", vals.len()));
            }
            if let Some(ref root) = q.root_turn_id {
                vals.push(SqlVal::Text(root.clone()));
                sql.push_str(&format!(" AND root_turn_id = ?{}", vals.len()));
            }
            if let Some(ref tid) = q.turn_id {
                vals.push(SqlVal::Text(tid.clone()));
                sql.push_str(&format!(" AND turn_id = ?{}", vals.len()));
            }
            if let Some(ref ev) = q.event_type {
                vals.push(SqlVal::Text(ev.clone()));
                sql.push_str(&format!(" AND event_type = ?{}", vals.len()));
            }
            if let Some(since) = q.since_ms {
                vals.push(SqlVal::Integer(since as i64));
                sql.push_str(&format!(" AND created_at_ms >= ?{}", vals.len()));
            }
            if let Some(until) = q.until_ms {
                vals.push(SqlVal::Integer(until as i64));
                sql.push_str(&format!(" AND created_at_ms <= ?{}", vals.len()));
            }
            if let Some(after) = q.after_id {
                vals.push(SqlVal::Integer(after));
                sql.push_str(&format!(" AND id > ?{}", vals.len()));
            }
            vals.push(SqlVal::Integer(lim));
            sql.push_str(&format!(" ORDER BY id ASC LIMIT ?{}", vals.len()));

            let mut stmt = conn.prepare(&sql).map_err(map_sql_err)?;
            let rows = stmt
                .query(rusqlite::params_from_iter(vals))
                .map_err(map_sql_err)?;
            decode_rows(rows, |r| trace_from_row(r))
        })
        .await
    }

    async fn metrics_summary(&self, query: &MetricsQuery) -> Result<MetricsSummary, StoreError> {
        let q = query.clone();
        self.run_blocking(move |conn| {
            let mut where_clause = format!("WHERE event_type IN {MODEL_CALL_EVENTS}");
            let mut vals: Vec<SqlVal> = Vec::new();
            if let Some(ref inst) = q.instance_id {
                vals.push(SqlVal::Text(inst.clone()));
                where_clause.push_str(&format!(" AND instance_id = ?{}", vals.len()));
            }
            if let Some(ref tpl) = q.template_id {
                vals.push(SqlVal::Text(tpl.clone()));
                let idx = vals.len();
                where_clause.push_str(&format!(
                    " AND substr(instance_id, 1, length(?{idx}) + 1) = ?{idx} || ':'"
                ));
            }
            if let Some(ref root) = q.root_turn_id {
                vals.push(SqlVal::Text(root.clone()));
                where_clause.push_str(&format!(" AND root_turn_id = ?{}", vals.len()));
            }
            if let Some(since) = q.since_ms {
                vals.push(SqlVal::Integer(since as i64));
                where_clause.push_str(&format!(" AND created_at_ms >= ?{}", vals.len()));
            }
            if let Some(until) = q.until_ms {
                vals.push(SqlVal::Integer(until as i64));
                where_clause.push_str(&format!(" AND created_at_ms <= ?{}", vals.len()));
            }

            let totals = {
                let mut stmt = conn
                    .prepare(&format!(
                        "SELECT {USAGE_COLUMNS} FROM traces {where_clause}"
                    ))
                    .map_err(map_sql_err)?;
                let rows = stmt
                    .query(rusqlite::params_from_iter(vals.clone()))
                    .map_err(map_sql_err)?;
                decode_first(rows, |r| usage_group(r, 0, String::new()))?
                    .ok_or_else(|| map_sql_err(rusqlite::Error::QueryReturnedNoRows))?
            };

            let mut groups = Vec::new();
            if let Some(ref gb) = q.group_by {
                let col = match gb.as_str() {
                    "model" => Some("COALESCE(model, 'unknown')"),
                    "provider" => Some("COALESCE(provider, 'unknown')"),
                    "instance" => Some("instance_id"),
                    _ => None,
                };
                if let Some(group_col) = col {
                    let gsql = format!(
                        "SELECT {group_col} AS grp, {USAGE_COLUMNS}
                         FROM traces {where_clause}
                         GROUP BY grp
                         ORDER BY SUM(cost_microdollars) DESC, COUNT(*) DESC"
                    );
                    let mut stmt = conn.prepare(&gsql).map_err(map_sql_err)?;
                    let rows = stmt
                        .query(rusqlite::params_from_iter(vals))
                        .map_err(map_sql_err)?;
                    groups = decode_rows(rows, |r| usage_group(r, 1, r.text(0)?))?;
                }
            }

            Ok(summary_of(totals, groups))
        })
        .await
    }

    async fn inspect_instance(
        &self,
        instance_id: &InstanceId,
    ) -> Result<Option<InstanceInspection>, StoreError> {
        let id_str = instance_id.canonical();
        self.run_blocking(move |conn| {
            let row = conn
                .query_row_cached(
                    "SELECT template_id, lifecycle, fence, history_version, checkpoint_seq,
                            compaction_summary, core_profile_json, suspended_state_json,
                            last_active_at_ms, next_event_seq
                     FROM instances WHERE instance_id = ?1",
                    params![id_str],
                    |r| {
                        Ok(InspectionRow {
                            id_str: id_str.clone(),
                            template_id: r.get(0)?,
                            lifecycle: r.get(1)?,
                            fence: r.get::<_, i64>(2)? as u64,
                            history_version: r.get::<_, i64>(3)? as u64,
                            checkpoint_seq: r.get::<_, i64>(4)? as u64,
                            compaction_summary: r.get(5)?,
                            profile_json: r.get(6)?,
                            suspended_json: r.get(7)?,
                            last_active_at_ms: r.get::<_, i64>(8)? as u64,
                            next_event_seq: r.get::<_, i64>(9)? as u64,
                        })
                    },
                )
                .optional()
                .map_err(map_sql_err)?;

            let Some(row) = row else {
                return Ok(None);
            };
            Ok(Some(load_inspection_for_row(conn, row)?))
        })
        .await
    }

    async fn list_instances(
        &self,
        query: &InstanceListQuery,
    ) -> Result<Vec<InstanceInspection>, StoreError> {
        let q = query.clone();
        let lim = if q.limit == 0 { 100 } else { q.limit.min(500) } as i64;
        let off = q.offset as i64;
        self.run_blocking(move |conn| {
            let mut sql = String::from(
                "SELECT instance_id, template_id, lifecycle, fence, history_version,
                        checkpoint_seq, compaction_summary, core_profile_json,
                        suspended_state_json, last_active_at_ms, next_event_seq
                 FROM instances WHERE 1=1",
            );
            let mut vals: Vec<SqlVal> = Vec::new();
            if let Some(ref tpl) = q.template_id {
                vals.push(SqlVal::Text(tpl.clone()));
                sql.push_str(&format!(" AND template_id = ?{}", vals.len()));
            }
            if let Some(ref lc) = q.lifecycle {
                let mut stmt = conn.prepare_cached(LEASED_SNAPSHOTS).map_err(map_sql_err)?;
                let snapshots = stmt
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                    .map_err(map_sql_err)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(map_sql_err)?;
                vals.push(SqlVal::Text(serde_json::to_string(&waiting_instances(
                    snapshots,
                ))?));
                let waiting = vals.len();
                vals.push(SqlVal::Text(lc.clone()));
                sql.push_str(&format!(
                    " AND CASE WHEN instance_id IN (SELECT value FROM json_each(?{waiting}))
                               THEN 'suspended' ELSE lifecycle END = ?{}",
                    vals.len()
                ));
            }
            const KEY: &str = "substr(instance_id, length(template_id) + 2)";
            const SCOPE_KEY: &str = "COALESCE(
                (SELECT substr(s.root_id, instr(s.root_id, ':') + 1) FROM subagents s
                 WHERE s.instance_id = instances.instance_id),
                substr(instances.instance_id, length(instances.template_id) + 2))";
            if let Some(ref key) = q.key {
                vals.push(SqlVal::Text(key.clone()));
                sql.push_str(&format!(" AND {KEY} = ?{}", vals.len()));
            }
            match q.scope {
                Some(KeyScope::Keys(ref keys)) => {
                    let mut marks = Vec::with_capacity(keys.len());
                    for key in keys {
                        vals.push(SqlVal::Text(key.clone()));
                        marks.push(format!("?{}", vals.len()));
                    }
                    if marks.is_empty() {
                        sql.push_str(" AND 0");
                    } else {
                        sql.push_str(&format!(" AND {SCOPE_KEY} IN ({})", marks.join(", ")));
                    }
                }
                Some(KeyScope::KeyPrefix(ref prefix)) => {
                    vals.push(SqlVal::Text(prefix.clone()));
                    let n = vals.len();
                    sql.push_str(&format!(" AND substr({SCOPE_KEY}, 1, length(?{n})) = ?{n}"));
                }
                None => {}
            }
            vals.push(SqlVal::Integer(lim));
            sql.push_str(&format!(
                " ORDER BY last_active_at_ms DESC LIMIT ?{}",
                vals.len()
            ));
            vals.push(SqlVal::Integer(off));
            sql.push_str(&format!(" OFFSET ?{}", vals.len()));

            let mut stmt = conn.prepare(&sql).map_err(map_sql_err)?;
            let raw_rows: Vec<InspectionRow> = stmt
                .query_map(rusqlite::params_from_iter(vals), |r| {
                    Ok(InspectionRow {
                        id_str: r.get(0)?,
                        template_id: r.get(1)?,
                        lifecycle: r.get(2)?,
                        fence: r.get::<_, i64>(3)? as u64,
                        history_version: r.get::<_, i64>(4)? as u64,
                        checkpoint_seq: r.get::<_, i64>(5)? as u64,
                        compaction_summary: r.get(6)?,
                        profile_json: r.get(7)?,
                        suspended_json: r.get(8)?,
                        last_active_at_ms: r.get::<_, i64>(9)? as u64,
                        next_event_seq: r.get::<_, i64>(10)? as u64,
                    })
                })
                .map_err(map_sql_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(map_sql_err)?;
            drop(stmt);

            let mut out = Vec::with_capacity(raw_rows.len());
            for row in raw_rows {
                out.push(load_inspection_for_row(conn, row)?);
            }
            Ok(out)
        })
        .await
    }

    async fn list_frame_entries(
        &self,
        instance_id: &InstanceId,
        after_seq: u64,
        limit: usize,
    ) -> Result<Vec<FrameEntry>, StoreError> {
        let id_str = instance_id.canonical();
        let lim = if limit == 0 { 100 } else { limit.min(500) } as i64;
        self.run_blocking(move |conn| {
            let ranges = hidden_ranges(conn, &id_str)?;
            let mut stmt = conn
                .prepare(
                    "SELECT seq, turn_id, kind_json, metadata_json
                     FROM frame_entries
                     WHERE instance_id = ?1 AND seq > ?2
                     ORDER BY seq ASC",
                )
                .map_err(map_sql_err)?;
            let mut rows = stmt
                .query(params![id_str, after_seq as i64])
                .map_err(map_sql_err)?;
            let mut out = Vec::new();
            while out.len() < lim as usize
                && let Some(row) = rows.next().map_err(map_sql_err)?
            {
                let entry = frame_from_row(row)?;
                if !ranges.hides(&entry) {
                    out.push(entry);
                }
            }
            Ok(out)
        })
        .await
    }

    async fn fork_instance(
        &self,
        source: &InstanceId,
        target: &InstanceId,
        allow_idle_active: bool,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        let src_id = source.canonical();
        let dst_id = target.canonical();
        let dst_tpl = target.template_id.clone();

        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;

            let src_row = tx
                .query_row_cached(
                    "SELECT lifecycle, history_version, checkpoint_seq, compaction_summary,
                            next_frame_seq, host_truth_baseline, core_profile_json,
                            core_profile_baseline_json, thinking_floor_seq
                     FROM instances WHERE instance_id = ?1",
                    params![src_id],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, i64>(2)?,
                            r.get::<_, Option<String>>(3)?,
                            r.get::<_, i64>(4)?,
                            r.get::<_, String>(5)?,
                            r.get::<_, String>(6)?,
                            r.get::<_, Option<String>>(7)?,
                            r.get::<_, i64>(8)?,
                        ))
                    },
                )
                .optional()
                .map_err(map_sql_err)?
                .ok_or_else(|| StoreError::InstanceNotFound {
                    instance_id: src_id.clone(),
                })?;

            let target_exists = tx
                .query_row_cached(
                    "SELECT 1 FROM instances WHERE instance_id = ?1",
                    params![dst_id],
                    |_| Ok(()),
                )
                .optional()
                .map_err(map_sql_err)?
                .is_some();
            if target_exists {
                return Err(StoreError::InstanceExists {
                    instance_id: dst_id,
                });
            }

            let (
                lifecycle,
                history_version,
                checkpoint_seq,
                compaction_summary,
                next_frame_seq,
                host_truth,
                core_profile,
                core_profile_baseline,
                thinking_floor_seq,
            ) = src_row;

            if lifecycle == "deleting" {
                return Err(StoreError::Db(format!(
                    "source instance '{src_id}' is being deleted"
                )));
            }
            if lifecycle == "active" && !allow_idle_active {
                return Err(StoreError::AlreadyLeased {
                    instance_id: src_id,
                });
            }

            let mut stmt = tx
                .prepare(
                    "SELECT seq, turn_id, kind_json, metadata_json, created_at_ms
                     FROM frame_entries
                     WHERE instance_id = ?1 AND seq >= ?2
                     ORDER BY seq ASC",
                )
                .map_err(map_sql_err)?;
            let entries: Vec<(i64, String, String, String, i64)> = stmt
                .query_map(params![src_id, checkpoint_seq], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                })
                .map_err(map_sql_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(map_sql_err)?;
            drop(stmt);

            let inserted = tx.execute_cached(
                "INSERT INTO instances
                 (instance_id, template_id, lifecycle, fence, history_version, checkpoint_seq,
                  compaction_summary, next_frame_seq, next_event_seq, host_truth_baseline,
                  core_profile_json, last_active_at_ms, updated_at_ms, core_profile_baseline_json,
                  thinking_floor_seq)
                 VALUES (?1, ?2, 'hibernated', 0, ?3, ?4, ?5, ?6, 1, ?7, ?8, ?9, ?9, ?10, ?11)",
                params![
                    dst_id,
                    dst_tpl,
                    history_version,
                    checkpoint_seq,
                    compaction_summary,
                    next_frame_seq,
                    host_truth,
                    core_profile,
                    now_ms as i64,
                    core_profile_baseline,
                    thinking_floor_seq
                ],
            )
            .map_err(map_sql_err)?;
            if inserted > 0 {
                start_event_seqs(&tx, &dst_id)?;
            }
            tx.execute_cached(
                "UPDATE instances
                 SET (timezone, last_message_at_ms) =
                     (SELECT timezone, last_message_at_ms FROM instances WHERE instance_id = ?2)
                 WHERE instance_id = ?1",
                params![dst_id, src_id],
            )
            .map_err(map_sql_err)?;

            for (seq, turn_id, kind_json, metadata_json, created_at_ms) in entries {
                tx.execute_cached(
                    "INSERT INTO frame_entries (instance_id, seq, turn_id, kind_json, metadata_json, created_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![dst_id, seq, turn_id, kind_json, metadata_json, created_at_ms],
                )
                .map_err(map_sql_err)?;
            }

            tx.execute_cached(
                "INSERT INTO notebook_files
                 (instance_id, path, content, byte_len, rev, pinned, last_writer, created_at_ms, updated_at_ms)
                 SELECT ?1, path, content, byte_len, rev, pinned, last_writer, created_at_ms, updated_at_ms
                 FROM notebook_files
                 WHERE instance_id = ?2",
                params![dst_id, src_id],
            )
            .map_err(map_sql_err)?;

            tx.commit().map_err(map_sql_err)?;
            Ok(())
        })
        .await
    }

    async fn release_lease_on_crash_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        now_ms: u64,
        counts_attempt: bool,
    ) -> Result<(), StoreError> {
        let id_str = instance_id.canonical();
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            let (mut next_event_seq, _) = verify_active_fence(&tx, &id_str, expected_fence)?;
            let has_snapshot: bool = tx
                .query_row_cached(
                    "SELECT suspended_state_json IS NOT NULL FROM instances WHERE instance_id = ?1",
                    params![id_str],
                    |row| row.get(0),
                )
                .map_err(map_sql_err)?;
            let target = if has_snapshot {
                "suspended"
            } else {
                reconcile_claimed_mailbox_rows(
                    &tx,
                    &id_str,
                    &mut next_event_seq,
                    now_ms,
                    counts_attempt,
                )?;
                "hibernated"
            };
            tx.execute_cached(
                "UPDATE instances
                 SET lifecycle = ?5,
                     fence = fence + 1,
                     owner_boot_id = NULL,
                     lease_expires_at_ms = NULL,
                     next_event_seq = ?2,
                     updated_at_ms = ?3
                 WHERE instance_id = ?1 AND fence = ?4 AND lifecycle = 'active'",
                params![
                    id_str,
                    next_event_seq as i64,
                    now_ms as i64,
                    expected_fence as i64,
                    target,
                ],
            )
            .map_err(map_sql_err)?;
            tx.commit().map_err(map_sql_err)?;
            Ok(())
        })
        .await
    }

    async fn cancel_suspended_instance(
        &self,
        instance_id: &InstanceId,
        detail: &str,
        now_ms: u64,
    ) -> Result<bool, StoreError> {
        let id_str = instance_id.canonical();
        let detail = detail.to_string();
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            let row: Option<(String, Option<String>, i64)> = tx
                .query_row_cached(
                    "SELECT lifecycle, suspended_state_json, next_event_seq
                     FROM instances WHERE instance_id = ?1",
                    params![id_str],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
                .map_err(map_sql_err)?;
            let Some((lifecycle, susp_json, next_ev_raw)) = row else {
                return Ok(false);
            };
            if lifecycle != "suspended" {
                return Ok(false);
            }
            let (turn_id, usage, cost) = susp_json
                .as_deref()
                .and_then(|raw| serde_json::from_str::<SuspendedSnapshot>(raw).ok())
                .map(|s| (s.turn_id, s.usage, s.cost))
                .unwrap_or_else(|| (String::new(), TokenUsage::default(), None));

            if !turn_id.is_empty() {
                tx.execute_cached(
                    "UPDATE mailbox SET status = 'failed'
                     WHERE instance_id = ?1 AND turn_id = ?2 AND status = 'claimed'",
                    params![id_str, turn_id],
                )
                .map_err(map_sql_err)?;
            } else {
                tx.execute_cached(
                    "UPDATE mailbox SET status = 'failed'
                     WHERE instance_id = ?1 AND status = 'claimed'",
                    params![id_str],
                )
                .map_err(map_sql_err)?;
            }

            let mut next_event_seq = next_ev_raw.max(1) as u64;
            let ev = HostEvent::TurnFinished {
                turn_id,
                outcome: TurnOutcome::Failed {
                    code: FailureCode::Cancelled,
                    detail,
                    usage,
                },
                cost,
            };
            insert_outbox_events(&tx, &id_str, &mut next_event_seq, &[ev], now_ms)?;

            tx.execute_cached(
                "UPDATE instances
                 SET lifecycle = 'hibernated',
                     suspended_state_json = NULL,
                     fence = fence + 1,
                     owner_boot_id = NULL,
                     lease_expires_at_ms = NULL,
                     next_event_seq = ?2,
                     updated_at_ms = ?3
                 WHERE instance_id = ?1 AND lifecycle = 'suspended'",
                params![id_str, next_event_seq as i64, now_ms as i64],
            )
            .map_err(map_sql_err)?;
            tx.commit().map_err(map_sql_err)?;
            Ok(true)
        })
        .await
    }

    async fn insert_pending_steer_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        turn_id: &str,
        steer: &SteerMessage,
    ) -> Result<u64, StoreError> {
        let id_str = instance_id.canonical();
        let turn_id = turn_id.to_string();
        let steer = steer.clone();
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            let _ = verify_active_fence(&tx, &id_str, expected_fence)?;
            tx.execute_cached(
                "INSERT INTO pending_steers (instance_id, turn_id, content, timestamp_ms)
                 VALUES (?1, ?2, ?3, ?4)",
                params![id_str, turn_id, steer.content, steer.timestamp_ms as i64],
            )
            .map_err(map_sql_err)?;
            let seq = tx.last_insert_rowid() as u64;
            tx.commit().map_err(map_sql_err)?;
            Ok(seq)
        })
        .await
    }

    async fn load_pending_steers(
        &self,
        instance_id: &InstanceId,
    ) -> Result<Vec<(String, SteerMessage)>, StoreError> {
        let id_str = instance_id.canonical();
        self.run_blocking(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT seq, turn_id, content, timestamp_ms FROM pending_steers
                     WHERE instance_id = ?1 ORDER BY seq",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params![id_str], |r| {
                    Ok((
                        r.get::<_, String>(1)?,
                        SteerMessage {
                            seq: r.get::<_, i64>(0)? as u64,
                            content: r.get(2)?,
                            timestamp_ms: r.get::<_, i64>(3)? as u64,
                            sender: None,
                        },
                    ))
                })
                .map_err(map_sql_err)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(map_sql_err)
        })
        .await
    }

    async fn set_instance_model(
        &self,
        instance_id: &InstanceId,
        expected_fence: Option<u64>,
        model: Option<&ModelRef>,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        let id_str = instance_id.canonical();
        let template_id = instance_id.template_id.clone();
        let model = model_override_text(model);
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            match expected_fence {
                Some(fence) => {
                    let _ = verify_active_fence(&tx, &id_str, fence)?;
                    tx.execute_cached(
                        "UPDATE instances SET model_override = ?2, updated_at_ms = ?3
                         WHERE instance_id = ?1 AND fence = ?4 AND lifecycle = 'active'",
                        params![id_str, model, now_ms as i64, fence as i64],
                    )
                    .map_err(map_sql_err)?;
                }
                None => {
                    let inserted = tx.execute_cached(
                        "INSERT OR IGNORE INTO instances
                         (instance_id, template_id, lifecycle, fence, last_active_at_ms, updated_at_ms)
                         VALUES (?1, ?2, 'hibernated', 0, ?3, ?3)",
                        params![id_str, template_id, now_ms as i64],
                    )
                    .map_err(map_sql_err)?;
                    if inserted > 0 {
                        start_event_seqs(&tx, &id_str)?;
                    }
                    tx.execute_cached(
                        "UPDATE instances SET model_override = ?2, updated_at_ms = ?3
                         WHERE instance_id = ?1",
                        params![id_str, model, now_ms as i64],
                    )
                    .map_err(map_sql_err)?;
                }
            }
            tx.commit().map_err(map_sql_err)?;
            Ok(())
        })
        .await
    }

    async fn put_tool_receipt_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        receipt: &ToolReceipt,
    ) -> Result<(), StoreError> {
        let id_str = instance_id.canonical();
        let content = serde_json::to_string(&receipt.content)?;
        let receipt = receipt.clone();
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            let _ = verify_active_fence(&tx, &id_str, expected_fence)?;
            tx.execute_cached(
                "INSERT OR REPLACE INTO tool_receipts
                 (instance_id, turn_id, call_id, content_json, trusted, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    id_str,
                    receipt.turn_id,
                    receipt.call_id,
                    content,
                    receipt.trust == TrustLevel::Trusted,
                    receipt.created_at_ms as i64
                ],
            )
            .map_err(map_sql_err)?;
            tx.commit().map_err(map_sql_err)
        })
        .await
    }

    async fn load_tool_receipts(
        &self,
        instance_id: &InstanceId,
    ) -> Result<Vec<(ToolReceipt, bool)>, StoreError> {
        let id_str = instance_id.canonical();
        self.run_blocking(move |conn| receipts_in(conn, &id_str))
            .await
    }

    async fn set_instance_permission_mode(
        &self,
        instance_id: &InstanceId,
        mode: Option<PermissionMode>,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        let id_str = instance_id.canonical();
        let template_id = instance_id.template_id.clone();
        let mode = mode.map(permission_mode_text);
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            let inserted = tx
                .execute_cached(
                    "INSERT OR IGNORE INTO instances
                 (instance_id, template_id, lifecycle, fence, last_active_at_ms, updated_at_ms)
                 VALUES (?1, ?2, 'hibernated', 0, ?3, ?3)",
                    params![id_str, template_id, now_ms as i64],
                )
                .map_err(map_sql_err)?;
            if inserted > 0 {
                start_event_seqs(&tx, &id_str)?;
            }
            tx.execute_cached(
                "UPDATE instances SET permission_mode = ?2, updated_at_ms = ?3
                 WHERE instance_id = ?1",
                params![id_str, mode, now_ms as i64],
            )
            .map_err(map_sql_err)?;
            tx.commit().map_err(map_sql_err)?;
            Ok(())
        })
        .await
    }

    async fn arm_idle_compaction_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        due_at_ms: u64,
        cache_expires_at_ms: u64,
        port_id: &str,
        use_fallback: bool,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        let id_str = instance_id.canonical();
        let port_id = port_id.to_string();
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            let _ = verify_active_fence(&tx, &id_str, expected_fence)?;
            tx.execute_cached(
                "UPDATE instances
                 SET idle_compaction_due_at_ms = ?2,
                     idle_compaction_cache_expires_at_ms = ?3,
                     idle_compaction_port_id = ?4,
                     idle_compaction_use_fallback = ?5,
                     updated_at_ms = ?6
                 WHERE instance_id = ?1 AND fence = ?7 AND lifecycle = 'active'",
                params![
                    id_str,
                    due_at_ms as i64,
                    cache_expires_at_ms as i64,
                    port_id,
                    i64::from(use_fallback),
                    now_ms as i64,
                    expected_fence as i64
                ],
            )
            .map_err(map_sql_err)?;
            tx.commit().map_err(map_sql_err)?;
            Ok(())
        })
        .await
    }

    async fn clear_idle_compaction(&self, instance_id: &InstanceId) -> Result<(), StoreError> {
        let id_str = instance_id.canonical();
        self.run_blocking(move |conn| {
            conn.execute_cached(
                "UPDATE instances
                 SET idle_compaction_due_at_ms = NULL,
                     idle_compaction_cache_expires_at_ms = NULL,
                     idle_compaction_port_id = NULL,
                     idle_compaction_use_fallback = 0
                 WHERE instance_id = ?1 AND idle_compaction_due_at_ms IS NOT NULL",
                params![id_str],
            )
            .map_err(map_sql_err)?;
            Ok(())
        })
        .await
    }

    async fn take_due_idle_compactions(
        &self,
        now_ms: u64,
        limit: usize,
    ) -> Result<Vec<DueIdleCompaction>, StoreError> {
        let lim = limit.clamp(1, 1000) as i64;
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            let rows: Vec<(String, i64, Option<String>, i64)> = {
                let mut stmt = tx
                    .prepare(
                        "SELECT instance_id, idle_compaction_cache_expires_at_ms, idle_compaction_port_id,
                                idle_compaction_use_fallback
                         FROM instances
                         WHERE idle_compaction_due_at_ms IS NOT NULL
                           AND idle_compaction_due_at_ms <= ?1
                           AND lifecycle != 'suspended'
                         ORDER BY idle_compaction_due_at_ms ASC
                         LIMIT ?2",
                    )
                    .map_err(map_sql_err)?;
                stmt.query_map(params![now_ms as i64, lim], |r| {
                    Ok((
                        r.get(0)?,
                        r.get::<_, Option<i64>>(1)?.unwrap_or(0),
                        r.get(2)?,
                        r.get(3)?,
                    ))
                })
                .map_err(map_sql_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(map_sql_err)?
            };
            let mut out = Vec::with_capacity(rows.len());
            for (canonical, expires, port_id, use_fallback) in rows {
                tx.execute_cached(
                    "UPDATE instances
                     SET idle_compaction_due_at_ms = NULL,
                         idle_compaction_cache_expires_at_ms = NULL,
                         idle_compaction_port_id = NULL,
                         idle_compaction_use_fallback = 0
                     WHERE instance_id = ?1",
                    params![canonical],
                )
                .map_err(map_sql_err)?;
                let Some((tpl, key)) = canonical.split_once(':') else {
                    continue;
                };
                out.push(DueIdleCompaction {
                    instance_id: InstanceId::new(tpl, key),
                    cache_expires_at_ms: expires.max(0) as u64,
                    port_id: port_id.unwrap_or_default(),
                    use_fallback: use_fallback != 0,
                });
            }
            tx.commit().map_err(map_sql_err)?;
            Ok(out)
        })
        .await
    }

    async fn create_schedule(
        &self,
        schedule: &Schedule,
        expected_fence: Option<u64>,
        max_active: Option<usize>,
    ) -> Result<(), StoreError> {
        let out_of_range = |v: Option<u64>| v.is_some_and(|v| v > i64::MAX as u64);
        if out_of_range(schedule.next_fire_at_ms) || out_of_range(schedule.interval_ms) {
            return Err(StoreError::Db("schedule time out of range".into()));
        }
        let schedule = schedule.clone();
        let message = serde_json::to_string(&schedule.message)?;
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            if let Some(fence) = expected_fence {
                let _ = verify_active_fence(&tx, &schedule.instance_id, fence)?;
            }
            if let Some(limit) = max_active {
                let active: i64 = tx
                    .query_row_cached(
                        "SELECT COUNT(*) FROM schedules
                         WHERE instance_id = ?1 AND created_by = ?2 AND cancelled_at_ms IS NULL
                           AND (next_fire_at_ms IS NOT NULL OR dispatch_pending = 1)",
                        params![schedule.instance_id, schedule.created_by.as_str()],
                        |r| r.get(0),
                    )
                    .map_err(map_sql_err)?;
                if active.max(0) as usize >= limit {
                    return Err(StoreError::ScheduleLimit {
                        instance_id: schedule.instance_id.clone(),
                        limit,
                    });
                }
            }
            tx.execute_cached(
                "INSERT INTO schedules
                 (schedule_id, instance_id, kind, next_fire_at_ms, interval_ms, port_id, message,
                  created_by, fire_count, last_dispatch_id, dispatch_pending, cancelled_at_ms,
                  created_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 0, ?11, ?12)",
                params![
                    schedule.schedule_id,
                    schedule.instance_id,
                    schedule.kind.as_str(),
                    schedule.next_fire_at_ms.map(|v| v as i64),
                    schedule.interval_ms.map(|v| v as i64),
                    schedule.port_id,
                    message,
                    schedule.created_by.as_str(),
                    schedule.fire_count as i64,
                    schedule.last_dispatch_id,
                    schedule.cancelled_at_ms.map(|v| v as i64),
                    schedule.created_at_ms as i64,
                ],
            )
            .map_err(map_sql_err)?;
            tx.commit().map_err(map_sql_err)?;
            Ok(())
        })
        .await
    }

    async fn list_schedules(&self, instance_id: &InstanceId) -> Result<Vec<Schedule>, StoreError> {
        let id_str = instance_id.canonical();
        self.run_blocking(move |conn| {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {SCHEDULE_COLUMNS} FROM schedules
                     WHERE instance_id = ?1 AND cancelled_at_ms IS NULL
                       AND next_fire_at_ms IS NOT NULL
                     ORDER BY next_fire_at_ms ASC, created_at_ms ASC"
                ))
                .map_err(map_sql_err)?;
            let rows = stmt.query(params![id_str]).map_err(map_sql_err)?;
            decode_rows(rows, |r| schedule_from_row(r))
        })
        .await
    }

    async fn cancel_schedule(
        &self,
        instance_id: &InstanceId,
        schedule_id: &str,
        expected_fence: Option<u64>,
        now_ms: u64,
    ) -> Result<bool, StoreError> {
        let id_str = instance_id.canonical();
        let schedule_id = schedule_id.to_string();
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            if let Some(fence) = expected_fence {
                let _ = verify_active_fence(&tx, &id_str, fence)?;
            }
            let changed = tx
                .execute_cached(
                    "UPDATE schedules
                     SET cancelled_at_ms = ?3, next_fire_at_ms = NULL, dispatch_pending = 0
                     WHERE schedule_id = ?1 AND instance_id = ?2 AND cancelled_at_ms IS NULL
                       AND (next_fire_at_ms IS NOT NULL OR dispatch_pending = 1)",
                    params![schedule_id, id_str, now_ms as i64],
                )
                .map_err(map_sql_err)?;
            tx.commit().map_err(map_sql_err)?;
            Ok(changed > 0)
        })
        .await
    }

    async fn take_due_schedules(
        &self,
        now_ms: u64,
        limit: usize,
    ) -> Result<Vec<DueSchedule>, StoreError> {
        let lim = limit.clamp(1, 1000) as i64;
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            let mut out = Vec::new();
            {
                let mut pending = tx
                    .prepare(
                        "SELECT schedule_id, instance_id, port_id, message, fire_count, last_dispatch_id
                         FROM schedules
                         WHERE dispatch_pending = 1 AND last_dispatch_id IS NOT NULL
                         ORDER BY schedule_id
                         LIMIT ?1",
                    )
                    .map_err(map_sql_err)?;
                let rows = pending
                    .query_map(params![lim], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, i64>(4)?,
                            r.get::<_, String>(5)?,
                        ))
                    })
                    .map_err(map_sql_err)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(map_sql_err)?;
                for (schedule_id, canonical, port_id, message, fire_count, dispatch_id) in rows {
                    let Some(instance_id) = split_canonical(&canonical) else {
                        continue;
                    };
                    out.push(DueSchedule {
                        schedule_id,
                        instance_id,
                        port_id,
                        message: serde_json::from_str(&message)?,
                        dispatch_id,
                        fire_count: fire_count.max(0) as u64,
                    });
                }
            }
            let due = {
                let mut stmt = tx
                    .prepare(
                        "SELECT schedule_id, instance_id, kind, next_fire_at_ms, interval_ms, port_id,
                                message, fire_count, last_dispatch_id
                         FROM schedules
                         WHERE next_fire_at_ms IS NOT NULL AND next_fire_at_ms <= ?1
                           AND cancelled_at_ms IS NULL AND dispatch_pending = 0
                         ORDER BY next_fire_at_ms ASC
                         LIMIT ?2",
                    )
                    .map_err(map_sql_err)?;
                stmt.query_map(params![now_ms as i64, lim], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, Option<i64>>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, String>(6)?,
                        r.get::<_, i64>(7)?,
                        r.get::<_, Option<String>>(8)?,
                    ))
                })
                .map_err(map_sql_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(map_sql_err)?
            };
            for (
                schedule_id,
                canonical,
                kind,
                due_at,
                interval,
                port_id,
                message,
                fire_count,
                last_dispatch_id,
            ) in due
            {
                let next_fire_at = match (kind.as_str(), interval) {
                    ("every", Some(interval)) if interval > 0 => Some(next_interval_fire(
                        due_at.max(0) as u64,
                        interval as u64,
                        now_ms,
                    ) as i64),
                    _ => None,
                };
                if next_fire_at.is_some()
                    && let Some(previous) = last_dispatch_id.as_deref()
                {
                    let previous_pending: bool = tx
                        .query_row_cached(
                            "SELECT EXISTS (SELECT 1 FROM mailbox
                             WHERE instance_id = ?1 AND idempotency_key = ?2
                               AND status IN ('queued', 'claimed'))",
                            params![canonical, previous],
                            |r| r.get(0),
                        )
                        .map_err(map_sql_err)?;
                    if previous_pending {
                        tx.execute_cached(
                            "UPDATE schedules SET next_fire_at_ms = ?2 WHERE schedule_id = ?1",
                            params![schedule_id, next_fire_at],
                        )
                        .map_err(map_sql_err)?;
                        continue;
                    }
                }
                let fire_count = fire_count.max(0) as u64 + 1;
                let dispatch_id = format!("sched:{schedule_id}:{fire_count}");
                tx.execute_cached(
                    "UPDATE schedules
                     SET fire_count = ?2, last_dispatch_id = ?3, dispatch_pending = 1,
                         next_fire_at_ms = ?4
                     WHERE schedule_id = ?1",
                    params![schedule_id, fire_count as i64, dispatch_id, next_fire_at],
                )
                .map_err(map_sql_err)?;
                let Some(instance_id) = split_canonical(&canonical) else {
                    continue;
                };
                out.push(DueSchedule {
                    schedule_id,
                    instance_id,
                    port_id,
                    message: serde_json::from_str(&message)?,
                    dispatch_id,
                    fire_count,
                });
            }
            tx.commit().map_err(map_sql_err)?;
            Ok(out)
        })
        .await
    }

    async fn ack_schedule_dispatch(
        &self,
        schedule_id: &str,
        dispatch_id: &str,
    ) -> Result<(), StoreError> {
        let schedule_id = schedule_id.to_string();
        let dispatch_id = dispatch_id.to_string();
        self.run_blocking(move |conn| {
            conn.execute_cached(
                "UPDATE schedules SET dispatch_pending = 0
                 WHERE schedule_id = ?1 AND last_dispatch_id = ?2",
                params![schedule_id, dispatch_id],
            )
            .map_err(map_sql_err)?;
            Ok(())
        })
        .await
    }

    async fn set_instance_timezone(
        &self,
        instance_id: &InstanceId,
        timezone: Option<&str>,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        let id_str = instance_id.canonical();
        let template_id = instance_id.template_id.clone();
        let timezone = timezone.map(str::to_string);
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            let inserted = tx
                .execute_cached(
                    "INSERT OR IGNORE INTO instances
                 (instance_id, template_id, lifecycle, fence, last_active_at_ms, updated_at_ms)
                 VALUES (?1, ?2, 'hibernated', 0, ?3, ?3)",
                    params![id_str, template_id, now_ms as i64],
                )
                .map_err(map_sql_err)?;
            if inserted > 0 {
                start_event_seqs(&tx, &id_str)?;
            }
            tx.execute_cached(
                "UPDATE instances SET timezone = ?2, updated_at_ms = ?3 WHERE instance_id = ?1",
                params![id_str, timezone, now_ms as i64],
            )
            .map_err(map_sql_err)?;
            tx.commit().map_err(map_sql_err)?;
            Ok(())
        })
        .await
    }

    async fn durable_event_cursor(&self) -> Result<u64, StoreError> {
        self.run_blocking(|conn| {
            conn.query_row_cached(
                "SELECT MAX(
                     COALESCE((SELECT seq FROM sqlite_sequence WHERE name = 'durable_events'), 0),
                     COALESCE((SELECT MAX(cursor) FROM durable_events), 0)
                 )",
                [],
                |r| r.get::<_, i64>(0),
            )
            .map(|cursor| cursor.max(0) as u64)
            .map_err(map_sql_err)
        })
        .await
    }

    async fn event_log_id(&self) -> Result<String, StoreError> {
        self.run_blocking(|conn| {
            conn.query_row_cached(
                "SELECT value FROM store_meta WHERE key = 'event_log_id'",
                [],
                |r| r.get::<_, String>(0),
            )
            .map_err(map_sql_err)
        })
        .await
    }

    async fn renew_event_log_id(&self) -> Result<String, StoreError> {
        self.run_blocking(|conn| {
            conn.query_row_cached(
                "INSERT INTO store_meta (key, value)
                 VALUES ('event_log_id', lower(hex(randomblob(16))))
                 ON CONFLICT (key) DO UPDATE SET value = excluded.value
                 RETURNING value",
                [],
                |r| r.get::<_, String>(0),
            )
            .map_err(map_sql_err)
        })
        .await
    }

    async fn proactive_events_after(
        &self,
        template_id: Option<&str>,
        after_cursor: u64,
        limit: usize,
    ) -> Result<Vec<ProactiveEventRecord>, StoreError> {
        let template_id = template_id.map(str::to_string);
        let after = after_cursor.min(i64::MAX as u64) as i64;
        let limit = limit.clamp(1, 1000) as i64;
        self.run_blocking(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT cursor, instance_id, event_seq, turn_id, event_json, created_at_ms
                     FROM durable_events
                     WHERE cursor > ?1
                       AND (?2 IS NULL OR substr(instance_id, 1, length(?2) + 1) = ?2 || ':')
                       AND (((turn_id LIKE 'turn\\_proactive\\_%' ESCAPE '\\'
                              OR turn_id LIKE 'turn\\_sched\\_%' ESCAPE '\\')
                             AND (event_json LIKE '{\"TurnFinished\"%'
                                  OR event_json LIKE '{\"TurnSuspended\"%'))
                            OR event_json LIKE '{\"ProactiveCheckFailed\"%')
                     ORDER BY cursor ASC
                     LIMIT ?3",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params![after, template_id, limit], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, i64>(5)?,
                    ))
                })
                .map_err(map_sql_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(map_sql_err)?;
            let mut out = Vec::with_capacity(rows.len());
            for (cursor, instance_id, event_seq, turn_id, event_json, created_at_ms) in rows {
                out.push(ProactiveEventRecord {
                    cursor: cursor.max(0) as u64,
                    record: DurableEventRecord {
                        instance_id,
                        event_seq: event_seq.max(0) as u64,
                        turn_id,
                        event: serde_json::from_str(&event_json)?,
                        created_at_ms: created_at_ms.max(0) as u64,
                    },
                });
            }
            Ok(out)
        })
        .await
    }

    async fn instance_timezone(
        &self,
        instance_id: &InstanceId,
    ) -> Result<Option<String>, StoreError> {
        let id_str = instance_id.canonical();
        self.run_blocking(move |conn| {
            Ok(conn
                .query_row_cached(
                    "SELECT timezone FROM instances WHERE instance_id = ?1",
                    params![id_str],
                    |r| r.get::<_, Option<String>>(0),
                )
                .optional()
                .map_err(map_sql_err)?
                .flatten())
        })
        .await
    }

    async fn arm_schedule(&self, schedule: &Schedule) -> Result<(), StoreError> {
        let out_of_range = |v: Option<u64>| v.is_some_and(|v| v > i64::MAX as u64);
        if out_of_range(schedule.next_fire_at_ms) || out_of_range(schedule.interval_ms) {
            return Err(StoreError::Db("schedule time out of range".into()));
        }
        let schedule = schedule.clone();
        let message = serde_json::to_string(&schedule.message)?;
        self.run_blocking(move |conn| {
            conn.execute_cached(
                "INSERT INTO schedules
                 (schedule_id, instance_id, kind, next_fire_at_ms, interval_ms, port_id, message,
                  created_by, fire_count, last_dispatch_id, dispatch_pending, cancelled_at_ms,
                  created_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, NULL, 0, NULL, ?9)
                 ON CONFLICT(schedule_id) DO UPDATE SET
                    interval_ms = excluded.interval_ms,
                    port_id = excluded.port_id,
                    next_fire_at_ms = CASE
                        WHEN excluded.next_fire_at_ms IS NULL THEN NULL
                        WHEN schedules.cancelled_at_ms IS NOT NULL
                             OR schedules.next_fire_at_ms IS NULL
                        THEN excluded.next_fire_at_ms
                        ELSE schedules.next_fire_at_ms
                    END,
                    cancelled_at_ms = NULL
                 WHERE schedules.instance_id = excluded.instance_id
                   AND (schedules.cancelled_at_ms IS NOT NULL
                        OR schedules.next_fire_at_ms IS NULL
                        OR schedules.interval_ms IS NOT excluded.interval_ms
                        OR schedules.port_id IS NOT excluded.port_id)",
                params![
                    schedule.schedule_id,
                    schedule.instance_id,
                    schedule.kind.as_str(),
                    schedule.next_fire_at_ms.map(|v| v as i64),
                    schedule.interval_ms.map(|v| v as i64),
                    schedule.port_id,
                    message,
                    schedule.created_by.as_str(),
                    schedule.created_at_ms as i64,
                ],
            )
            .map_err(map_sql_err)?;
            Ok(())
        })
        .await
    }

    async fn delete_instance(
        &self,
        instance_id: &InstanceId,
        owner_boot_id: &str,
        now_ms: u64,
    ) -> Result<InstanceDeletion, StoreError> {
        let id_str = instance_id.canonical();
        let owner_boot_id = owner_boot_id.to_string();
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            let deletion = erasure::delete_instance(&tx, &id_str, &owner_boot_id, now_ms)?;
            tx.commit().map_err(map_sql_err)?;
            if deletion.existed {
                wal_checkpoint_truncate(conn)?;
            }
            Ok(deletion)
        })
        .await
    }

    async fn export_instance(
        &self,
        instance_id: &InstanceId,
        now_ms: u64,
    ) -> Result<Option<InstanceExport>, StoreError> {
        let id = instance_id.clone();
        self.run_blocking(move |conn| {
            let tx = conn.transaction().map_err(map_sql_err)?;
            let export = erasure::export_instance(&tx, &id, now_ms)?;
            tx.commit().map_err(map_sql_err)?;
            Ok(export)
        })
        .await
    }

    async fn has_idempotency_key(
        &self,
        instance_id: &InstanceId,
        idempotency_key: &str,
    ) -> Result<bool, StoreError> {
        let id = instance_id.canonical();
        let key = idempotency_key.to_string();
        self.run_blocking(move |conn| {
            conn.query_row_cached(
                "SELECT EXISTS (SELECT 1 FROM mailbox WHERE instance_id = ?1 AND idempotency_key = ?2)",
                params![id, key],
                |r| r.get::<_, bool>(0),
            )
            .map_err(map_sql_err)
        })
        .await
    }

    async fn spend_since(&self, key: &str, since_ms: u64) -> Result<Vec<SpendBucket>, StoreError> {
        let key = key.to_string();
        let since = i64::try_from(since_ms).unwrap_or(i64::MAX);
        self.run_blocking(move |conn| {
            let mut stmt = conn.prepare_cached(SPEND_SINCE_SQL).map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params![key, since], |r| {
                    Ok(SpendBucket {
                        start_ms: u64::try_from(r.get::<_, i64>(0)?).unwrap_or(0),
                        cost_microdollars: u64::try_from(r.get::<_, i64>(1)?).unwrap_or(0),
                    })
                })
                .map_err(map_sql_err)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(map_sql_err)
        })
        .await
    }

    async fn daily_spend_cap(&self, key: &str) -> Result<Option<Limit<u64>>, StoreError> {
        let key = key.to_string();
        self.run_blocking(move |conn| {
            conn.query_row_cached(
                "SELECT daily_cap_microdollars FROM spend_caps WHERE key = ?1",
                params![key],
                |r| r.get::<_, Option<i64>>(0),
            )
            .optional()
            .map(|row| row.map(cap_from_sql))
            .map_err(map_sql_err)
        })
        .await
    }

    async fn set_daily_spend_cap(
        &self,
        key: &str,
        cap: Option<Limit<u64>>,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        let key = key.to_string();
        let now = i64::try_from(now_ms).unwrap_or(i64::MAX);
        self.run_blocking(move |conn| {
            let deleted = match cap {
                None | Some(Limit::Unset) => conn
                    .execute_cached("DELETE FROM spend_caps WHERE key = ?1", params![key])
                    .map_err(map_sql_err)?,
                Some(cap) => {
                    conn.execute_cached(
                        "INSERT INTO spend_caps (key, daily_cap_microdollars, updated_at_ms)
                         VALUES (?1, ?2, ?3)
                         ON CONFLICT (key) DO UPDATE SET
                             daily_cap_microdollars = excluded.daily_cap_microdollars,
                             updated_at_ms = excluded.updated_at_ms",
                        params![key, cap_to_sql(cap), now],
                    )
                    .map_err(map_sql_err)?;
                    0
                }
            };
            if deleted > 0 {
                wal_checkpoint_truncate(conn)?;
            }
            Ok(())
        })
        .await
    }

    async fn forget_spend(&self, key: &str) -> Result<(), StoreError> {
        let key = key.to_string();
        self.run_blocking(move |conn| {
            let removed = conn
                .execute_cached("DELETE FROM spend_ledger WHERE key = ?1", params![key])
                .map_err(map_sql_err)?;
            if removed > 0 {
                wal_checkpoint_truncate(conn)?;
            }
            Ok(())
        })
        .await
    }

    async fn instances_with_key(&self, key: &str) -> Result<Vec<InstanceId>, StoreError> {
        let key = key.to_string();
        self.run_blocking(move |conn| erasure::instances_with_key(conn, &key))
            .await
    }

    async fn instances_with_template(
        &self,
        template_id: &str,
    ) -> Result<Vec<InstanceId>, StoreError> {
        let template_id = template_id.to_string();
        self.run_blocking(move |conn| erasure::instances_with_template(conn, &template_id))
            .await
    }

    async fn subagent_tree(&self, instance_id: &InstanceId) -> Result<Vec<InstanceId>, StoreError> {
        let id_str = instance_id.canonical();
        self.run_blocking(move |conn| {
            Ok(erasure::parse_ids(erasure::subagent_tree(conn, &id_str)?))
        })
        .await
    }

    async fn begin_deletion(
        &self,
        instance_id: &InstanceId,
        owner_boot_id: &str,
        lease_ms: u64,
        now_ms: u64,
        take_over: bool,
    ) -> Result<Vec<InstanceId>, StoreError> {
        let id = instance_id.clone();
        let owner_boot_id = owner_boot_id.to_string();
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            let tree =
                erasure::begin_deletion(&tx, &id, &owner_boot_id, lease_ms, now_ms, take_over)?;
            tx.commit().map_err(map_sql_err)?;
            Ok(tree)
        })
        .await
    }

    async fn pending_deletions(
        &self,
        owner_boot_id: &str,
        now_ms: u64,
        take_over: bool,
    ) -> Result<Vec<InstanceId>, StoreError> {
        let owner_boot_id = owner_boot_id.to_string();
        self.run_blocking(move |conn| {
            erasure::pending_deletions(conn, &owner_boot_id, now_ms, take_over)
        })
        .await
    }

    async fn instance_exists(&self, instance_id: &InstanceId) -> Result<bool, StoreError> {
        let id_str = instance_id.canonical();
        self.run_blocking(move |conn| erasure::instance_exists(conn, &id_str))
            .await
    }

    async fn get_schedule(&self, schedule_id: &str) -> Result<Option<Schedule>, StoreError> {
        let schedule_id = schedule_id.to_string();
        self.run_blocking(move |conn| {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {SCHEDULE_COLUMNS} FROM schedules WHERE schedule_id = ?1"
                ))
                .map_err(map_sql_err)?;
            let rows = stmt.query(params![schedule_id]).map_err(map_sql_err)?;
            decode_first(rows, |r| schedule_from_row(r))
        })
        .await
    }

    async fn record_schedule_use(
        &self,
        schedule_id: &str,
        period: i64,
        limit: u32,
    ) -> Result<bool, StoreError> {
        let schedule_id = schedule_id.to_string();
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            let Some(raw) = tx
                .query_row_cached(
                    "SELECT message FROM schedules WHERE schedule_id = ?1",
                    params![schedule_id],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .map_err(map_sql_err)?
            else {
                return Ok(false);
            };
            let mut message: Value = serde_json::from_str(&raw)?;
            let used = match (
                message.get("period").and_then(Value::as_i64),
                message.get("uses").and_then(Value::as_u64),
            ) {
                (Some(p), Some(uses)) if p == period => uses,
                _ => 0,
            };
            if used >= u64::from(limit) {
                return Ok(false);
            }
            if !message.is_object() {
                message = Value::Object(Default::default());
            }
            message["period"] = Value::from(period);
            message["uses"] = Value::from(used + 1);
            tx.execute_cached(
                "UPDATE schedules SET message = ?2 WHERE schedule_id = ?1",
                params![schedule_id, serde_json::to_string(&message)?],
            )
            .map_err(map_sql_err)?;
            tx.commit().map_err(map_sql_err)?;
            Ok(true)
        })
        .await
    }

    async fn rearm_failed_schedule(
        &self,
        schedule_id: &str,
        dispatch_id: &str,
        next_fire_at_ms: u64,
        max_fire_count: u64,
    ) -> Result<bool, StoreError> {
        let schedule_id = schedule_id.to_string();
        let dispatch_id = dispatch_id.to_string();
        let next = next_fire_at_ms.min(i64::MAX as u64) as i64;
        let max = max_fire_count.min(i64::MAX as u64) as i64;
        self.run_blocking(move |conn| {
            let changed = conn
                .execute_cached(
                    "UPDATE schedules SET next_fire_at_ms = ?3
                     WHERE schedule_id = ?1 AND last_dispatch_id = ?2 AND kind = 'once'
                       AND cancelled_at_ms IS NULL AND next_fire_at_ms IS NULL
                       AND fire_count < ?4",
                    params![schedule_id, dispatch_id, next, max],
                )
                .map_err(map_sql_err)?;
            Ok(changed > 0)
        })
        .await
    }

    async fn defer_schedule_firing(
        &self,
        schedule_id: &str,
        dispatch_id: &str,
        next_fire_at_ms: u64,
    ) -> Result<bool, StoreError> {
        let schedule_id = schedule_id.to_string();
        let dispatch_id = dispatch_id.to_string();
        let next = next_fire_at_ms.min(i64::MAX as u64) as i64;
        self.run_blocking(move |conn| {
            let changed = conn
                .execute_cached(
                    "UPDATE schedules
                     SET next_fire_at_ms = ?3, fire_count = fire_count - 1, dispatch_pending = 0
                     WHERE schedule_id = ?1 AND last_dispatch_id = ?2 AND kind = 'once'
                       AND cancelled_at_ms IS NULL AND next_fire_at_ms IS NULL
                       AND dispatch_pending = 1 AND fire_count > 0
                       AND NOT EXISTS (SELECT 1 FROM mailbox
                                       WHERE mailbox.instance_id = schedules.instance_id
                                         AND mailbox.idempotency_key = ?2)",
                    params![schedule_id, dispatch_id, next],
                )
                .map_err(map_sql_err)?;
            Ok(changed > 0)
        })
        .await
    }

    async fn bring_schedule_forward(
        &self,
        schedule_id: &str,
        next_fire_at_ms: u64,
    ) -> Result<bool, StoreError> {
        let schedule_id = schedule_id.to_string();
        let next = next_fire_at_ms.min(i64::MAX as u64) as i64;
        self.run_blocking(move |conn| {
            let changed = conn
                .execute_cached(
                    "UPDATE schedules SET next_fire_at_ms = ?2
                     WHERE schedule_id = ?1 AND cancelled_at_ms IS NULL
                       AND next_fire_at_ms IS NOT NULL AND next_fire_at_ms > ?2",
                    params![schedule_id, next],
                )
                .map_err(map_sql_err)?;
            Ok(changed > 0)
        })
        .await
    }

    async fn create_subagent(
        &self,
        record: &SubagentRecord,
        seed: &SubagentSeed,
    ) -> Result<(SubagentRecord, bool), StoreError> {
        let record = record.clone();
        let seed = seed.clone();
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            if let Some(existing) = load_subagent(&tx, &record.subagent_id)? {
                if existing.parent_id != record.parent_id
                    || existing.template_id != record.template_id
                {
                    return Err(StoreError::Db(format!(
                        "subagent '{}' belongs to another parent",
                        record.subagent_id
                    )));
                }
                return Ok((existing, false));
            }
            let parent_exists: bool = tx
                .query_row_cached(
                    "SELECT EXISTS(SELECT 1 FROM instances
                     WHERE instance_id = ?1 AND lifecycle != 'deleting')",
                    params![record.parent_id],
                    |r| r.get(0),
                )
                .map_err(map_sql_err)?;
            if !parent_exists {
                return Err(StoreError::Db(format!(
                    "parent instance '{}' does not exist",
                    record.parent_id
                )));
            }
            let id_str = record.instance_id().canonical();
            let taken: bool = tx
                .query_row_cached(
                    "SELECT EXISTS(SELECT 1 FROM instances WHERE instance_id = ?1)",
                    params![id_str],
                    |r| r.get(0),
                )
                .map_err(map_sql_err)?;
            if taken {
                return Err(StoreError::Db(format!(
                    "instance '{id_str}' already exists and is not a subagent"
                )));
            }
            let next_frame_seq = seed
                .frame_entries
                .iter()
                .map(|e| e.seq)
                .max()
                .unwrap_or(0)
                .max(seed.checkpoint_seq)
                + 1;
            let inserted = tx
                .execute_cached(
                    "INSERT INTO instances
                 (instance_id, template_id, lifecycle, fence, history_version, checkpoint_seq,
                  compaction_summary, next_frame_seq, next_event_seq, host_truth_baseline,
                  core_profile_json, core_profile_baseline_json, thinking_floor_seq,
                  last_active_at_ms, updated_at_ms)
                 VALUES (?1, ?2, 'hibernated', 0, ?3, ?4, ?5, ?6, 1, ?7, ?8, ?9, ?10, ?11, ?11)",
                    params![
                        id_str,
                        record.template_id,
                        seed.frame_entries.len() as i64,
                        seed.checkpoint_seq as i64,
                        seed.compaction_summary,
                        next_frame_seq as i64,
                        serde_json::to_string(&seed.host_truth_baseline)?,
                        serde_json::to_string(&seed.core_profile)?,
                        seed.core_profile_baseline
                            .as_ref()
                            .map(serde_json::to_string)
                            .transpose()?,
                        seed.thinking_floor_seq as i64,
                        record.created_at_ms as i64
                    ],
                )
                .map_err(map_sql_err)?;
            if inserted > 0 {
                start_event_seqs(&tx, &id_str)?;
            }
            for entry in &seed.frame_entries {
                tx.execute_cached(
                    "INSERT INTO frame_entries
                     (instance_id, seq, turn_id, kind_json, metadata_json, created_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        id_str,
                        entry.seq as i64,
                        entry.turn_id,
                        serde_json::to_string(&entry.kind)?,
                        serde_json::to_string(&entry.metadata)?,
                        record.created_at_ms as i64
                    ],
                )
                .map_err(map_sql_err)?;
            }
            tx.execute(
                &format!(
                    "INSERT INTO subagents ({SUBAGENT_COLUMNS}, instance_id)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15,
                             ?16, ?17, ?18, ?19, ?20, ?21)"
                ),
                params![
                    record.subagent_id,
                    record.template_id,
                    record.parent_id,
                    record.root_id,
                    record.parent_turn_id,
                    record.parent_call_id,
                    i64::from(record.depth),
                    record.port_id,
                    serde_json::to_string(&record.task)?,
                    i64::from(record.warm_fork),
                    record
                        .allowed_tools
                        .as_ref()
                        .map(serde_json::to_string)
                        .transpose()?,
                    i64::from(record.max_steps),
                    i64::from(record.max_depth),
                    record.prompt_cache_key,
                    record.seed_seq as i64,
                    record.status.as_str(),
                    record
                        .outcome
                        .as_ref()
                        .map(serde_json::to_string)
                        .transpose()?,
                    i64::from(record.runs),
                    record.created_at_ms as i64,
                    record.updated_at_ms as i64,
                    id_str
                ],
            )
            .map_err(map_sql_err)?;
            tx.commit().map_err(map_sql_err)?;
            Ok((record, true))
        })
        .await
    }

    async fn subagent(&self, subagent_id: &str) -> Result<Option<SubagentRecord>, StoreError> {
        let subagent_id = subagent_id.to_string();
        self.run_blocking(move |conn| load_subagent(conn, &subagent_id))
            .await
    }

    async fn list_subagents(
        &self,
        parent_id: &InstanceId,
    ) -> Result<Vec<SubagentRecord>, StoreError> {
        let parent = parent_id.canonical();
        self.run_blocking(move |conn| {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {SUBAGENT_COLUMNS} FROM subagents
                     WHERE parent_id = ?1 ORDER BY created_at_ms ASC, subagent_id ASC"
                ))
                .map_err(map_sql_err)?;
            let rows = stmt.query(params![parent]).map_err(map_sql_err)?;
            decode_rows(rows, |r| subagent_from_row(r))
        })
        .await
    }

    async fn begin_subagent_run(&self, subagent_id: &str, now_ms: u64) -> Result<u32, StoreError> {
        let subagent_id = subagent_id.to_string();
        self.run_blocking(move |conn| {
            let runs: Option<i64> = conn
                .query_row_cached(
                    "UPDATE subagents SET status = 'running', runs = runs + 1, updated_at_ms = ?2
                     WHERE subagent_id = ?1 RETURNING runs",
                    params![subagent_id, now_ms as i64],
                    |r| r.get(0),
                )
                .optional()
                .map_err(map_sql_err)?;
            runs.map(|r| r.clamp(0, i64::from(u32::MAX)) as u32)
                .ok_or_else(|| StoreError::Db(format!("unknown subagent '{subagent_id}'")))
        })
        .await
    }

    async fn discard_subagent(
        &self,
        subagent_id: &str,
        now_ms: u64,
    ) -> Result<Vec<String>, StoreError> {
        let subagent_id = subagent_id.to_string();
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            let Some(first) = load_subagent(&tx, &subagent_id)? else {
                return Ok(Vec::new());
            };
            let mut doomed = vec![(first.subagent_id.clone(), first.instance_id().canonical())];
            let mut cursor = 0;
            while cursor < doomed.len() {
                let parent = doomed[cursor].1.clone();
                cursor += 1;
                let mut stmt = tx
                    .prepare("SELECT subagent_id, instance_id FROM subagents WHERE parent_id = ?1")
                    .map_err(map_sql_err)?;
                let children = stmt
                    .query_map(params![parent], |r| Ok((r.get(0)?, r.get(1)?)))
                    .map_err(map_sql_err)?
                    .collect::<Result<Vec<(String, String)>, _>>()
                    .map_err(map_sql_err)?;
                doomed.extend(children);
            }
            for (_, id_str) in &doomed {
                let leased: bool = tx
                    .query_row_cached(
                        "SELECT EXISTS(SELECT 1 FROM instances
                         WHERE instance_id = ?1 AND lifecycle = 'active'
                           AND lease_expires_at_ms IS NOT NULL AND lease_expires_at_ms >= ?2)",
                        params![id_str, now_ms as i64],
                        |r| r.get(0),
                    )
                    .map_err(map_sql_err)?;
                if leased {
                    return Err(StoreError::AlreadyLeased {
                        instance_id: id_str.clone(),
                    });
                }
            }
            for (sub_id, id_str) in &doomed {
                for table in INSTANCE_DATA_TABLES {
                    tx.execute(
                        &format!("DELETE FROM {table} WHERE instance_id = ?1"),
                        params![id_str],
                    )
                    .map_err(map_sql_err)?;
                }
                tx.execute_cached(
                    "DELETE FROM vault_entries WHERE namespace = ?1",
                    params![super::shared::vault_namespace(id_str)],
                )
                .map_err(map_sql_err)?;
                tx.execute_cached(
                    "DELETE FROM subagents WHERE subagent_id = ?1",
                    params![sub_id],
                )
                .map_err(map_sql_err)?;
            }
            tx.commit().map_err(map_sql_err)?;
            if !doomed.is_empty() {
                wal_checkpoint_truncate(conn)?;
            }
            Ok(doomed.into_iter().map(|(id, _)| id).collect())
        })
        .await
    }

    async fn gc(&self, policy: &RetentionPolicy) -> Result<GcStats, StoreError> {
        let p = policy.clone();
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            let mut stats = GcStats::default();

            let build_delete = |table: &str, extra_cond: Option<&str>| -> (String, Vec<SqlVal>) {
                let mut sql = format!("DELETE FROM {table} WHERE 1=1");
                let mut vals: Vec<SqlVal> = Vec::new();
                if let Some(cond) = extra_cond {
                    sql.push_str(" AND ");
                    sql.push_str(cond);
                }
                if let Some(cutoff) = p.created_before_ms {
                    vals.push(SqlVal::Integer(cutoff as i64));
                    sql.push_str(&format!(" AND created_at_ms < ?{}", vals.len()));
                }
                if let Some(ref inst) = p.instance_id {
                    vals.push(SqlVal::Text(inst.clone()));
                    sql.push_str(&format!(" AND instance_id = ?{}", vals.len()));
                }
                (sql, vals)
            };

            if p.prune_artifacts {
                let (sql, vals) = build_delete(
                    "artifacts",
                    Some(
                        "NOT EXISTS (SELECT 1 FROM instances i
                                     WHERE i.instance_id = artifacts.instance_id
                                       AND (instr(COALESCE(i.compaction_summary, ''), artifacts.artifact_id) > 0
                                            OR EXISTS (SELECT 1 FROM frame_entries f
                                                       WHERE f.instance_id = i.instance_id
                                                         AND f.seq > i.checkpoint_seq
                                                         AND instr(f.kind_json, artifacts.artifact_id) > 0)))",
                    ),
                );
                stats.artifacts_deleted = tx
                    .execute(&sql, rusqlite::params_from_iter(vals))
                    .map_err(map_sql_err)? as u64;
            }
            if p.prune_traces {
                let (sql, vals) = build_delete("traces", None);
                stats.traces_deleted = tx
                    .execute(&sql, rusqlite::params_from_iter(vals))
                    .map_err(map_sql_err)? as u64;
            }
            if p.prune_durable_events {
                let (sql, vals) = build_delete("durable_events", None);
                stats.durable_events_deleted = tx
                    .execute(&sql, rusqlite::params_from_iter(vals))
                    .map_err(map_sql_err)? as u64;
            }
            if p.prune_done_mailbox {
                let (sql, vals) =
                    build_delete(
                    "mailbox",
                    Some(
                        "status IN ('done', 'failed', 'dead_letter')
                         AND NOT EXISTS (SELECT 1 FROM schedules s
                                         WHERE s.dispatch_pending = 1
                                           AND s.last_dispatch_id = mailbox.idempotency_key)",
                    ),
                );
                stats.mailbox_rows_deleted = tx
                    .execute(&sql, rusqlite::params_from_iter(vals))
                    .map_err(map_sql_err)? as u64;
            }
            if p.prune_finished_schedules {
                let (sql, vals) = build_delete(
                    "schedules",
                    Some(
                        "next_fire_at_ms IS NULL AND dispatch_pending = 0
                         AND NOT (schedule_id LIKE 'proactive:%' AND cancelled_at_ms IS NULL)
                         AND NOT EXISTS (
                             SELECT 1 FROM mailbox m
                             WHERE m.instance_id = schedules.instance_id
                               AND m.idempotency_key = schedules.last_dispatch_id
                               AND m.status IN ('queued', 'claimed'))",
                    ),
                );
                stats.schedules_deleted = tx
                    .execute(&sql, rusqlite::params_from_iter(vals))
                    .map_err(map_sql_err)? as u64;
            }
            if p.prune_compacted_frames {
                let mut sql = String::from(
                    "DELETE FROM frame_entries
                     WHERE seq < COALESCE(
                         (SELECT checkpoint_seq FROM instances WHERE instances.instance_id = frame_entries.instance_id),
                         0
                     )",
                );
                let mut vals: Vec<SqlVal> = Vec::new();
                if let Some(cutoff) = p.created_before_ms {
                    vals.push(SqlVal::Integer(cutoff as i64));
                    sql.push_str(&format!(" AND created_at_ms < ?{}", vals.len()));
                }
                if let Some(ref inst) = p.instance_id {
                    vals.push(SqlVal::Text(inst.clone()));
                    sql.push_str(&format!(" AND instance_id = ?{}", vals.len()));
                }
                stats.frame_entries_deleted = tx
                    .execute(&sql, rusqlite::params_from_iter(vals))
                    .map_err(map_sql_err)? as u64;
            }
            stats.client_tokens_deleted = tx
                .execute(
                    "DELETE FROM client_tokens
                     WHERE expires_at_ms <= ?1 AND (?2 IS NULL OR instance_id = ?2)",
                    params![crate::time::now_epoch_ms() as i64, p.instance_id],
                )
                .map_err(map_sql_err)? as u64;

            tx.commit().map_err(map_sql_err)?;
            Ok(stats)
        })
        .await
    }

    async fn insert_client_token(&self, token: &StoredClientToken) -> Result<bool, StoreError> {
        let token = token.clone();
        self.run_blocking(move |conn| {
            let grant = &token.grant;
            let id_str = grant.instance_id.canonical();
            let host_truth = grant
                .host_truth
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?;
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            let deleting: bool = tx
                .query_row_cached(
                    "SELECT EXISTS (SELECT 1 FROM instances
                                    WHERE instance_id = ?1 AND lifecycle = 'deleting')",
                    params![id_str],
                    |r| r.get(0),
                )
                .map_err(map_sql_err)?;
            if deleting {
                return Ok(false);
            }
            tx.execute_cached(
                "DELETE FROM client_tokens WHERE token_id IN (
                     SELECT token_id FROM client_tokens WHERE expires_at_ms <= ?1
                     ORDER BY expires_at_ms LIMIT ?2)",
                params![grant.created_at_ms as i64, EXPIRED_CLIENT_TOKENS_PER_INSERT],
            )
            .map_err(map_sql_err)?;
            tx.execute_cached(
                "INSERT INTO client_tokens
                 (token_id, secret_sha256, instance_id, principal, allow_json, show_json,
                  host_truth_json, created_at_ms, expires_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    grant.token_id,
                    token.secret_sha256,
                    id_str,
                    grant.principal,
                    serde_json::to_string(&grant.allow)?,
                    serde_json::to_string(&grant.show)?,
                    host_truth,
                    grant.created_at_ms as i64,
                    grant.expires_at_ms as i64
                ],
            )
            .map_err(map_sql_err)?;
            tx.commit().map_err(map_sql_err)?;
            Ok(true)
        })
        .await
    }

    async fn client_token(&self, token_id: &str) -> Result<Option<StoredClientToken>, StoreError> {
        let token_id = token_id.to_string();
        self.run_blocking(move |conn| {
            let mut stmt = conn
                .prepare_cached(&format!(
                    "SELECT {CLIENT_TOKEN_COLUMNS}, secret_sha256 FROM client_tokens
                     WHERE token_id = ?1"
                ))
                .map_err(map_sql_err)?;
            let rows = stmt.query(params![token_id]).map_err(map_sql_err)?;
            decode_first(rows, |r| {
                Ok(StoredClientToken {
                    grant: client_grant_from_row(r)?,
                    secret_sha256: r.text(8)?,
                })
            })
        })
        .await
    }

    async fn live_client_tokens(
        &self,
        token_ids: &[String],
        now_ms: u64,
    ) -> Result<Vec<String>, StoreError> {
        let token_ids = token_ids.to_vec();
        self.run_blocking(move |conn| {
            let mut live = Vec::with_capacity(token_ids.len());
            for id in token_ids {
                let is_live: bool = conn
                    .query_row_cached(
                        "SELECT EXISTS (SELECT 1 FROM client_tokens
                                        WHERE token_id = ?1 AND expires_at_ms > ?2)",
                        params![id, now_ms as i64],
                        |r| r.get(0),
                    )
                    .map_err(map_sql_err)?;
                if is_live {
                    live.push(id);
                }
            }
            Ok(live)
        })
        .await
    }

    async fn list_client_tokens(
        &self,
        instance_id: &InstanceId,
        now_ms: u64,
    ) -> Result<Vec<ClientGrant>, StoreError> {
        let id_str = instance_id.canonical();
        self.run_blocking(move |conn| {
            let mut stmt = conn
                .prepare_cached(&format!(
                    "SELECT {CLIENT_TOKEN_COLUMNS} FROM client_tokens
                     WHERE instance_id = ?1 AND expires_at_ms > ?2
                     ORDER BY created_at_ms ASC, token_id ASC"
                ))
                .map_err(map_sql_err)?;
            let rows = stmt
                .query(params![id_str, now_ms as i64])
                .map_err(map_sql_err)?;
            decode_rows(rows, |r| client_grant_from_row(r))
        })
        .await
    }

    async fn revoke_client_tokens(
        &self,
        instance_id: &InstanceId,
        token_id: Option<&str>,
        now_ms: u64,
    ) -> Result<u64, StoreError> {
        let id_str = instance_id.canonical();
        let token_id = token_id.map(String::from);
        self.run_blocking(move |conn| {
            Ok(conn
                .execute_cached(
                    "DELETE FROM client_tokens
                     WHERE instance_id = ?1 AND expires_at_ms > ?2
                       AND (?3 IS NULL OR token_id = ?3)",
                    params![id_str, now_ms as i64, token_id],
                )
                .map_err(map_sql_err)? as u64)
        })
        .await
    }

    async fn notebook_get(
        &self,
        instance_id: &InstanceId,
        path: &str,
    ) -> Result<Option<NotebookDoc>, StoreError> {
        let id_str = instance_id.canonical();
        let path = path.to_string();
        self.run_blocking(move |conn| {
            conn.query_row(
                &format!(
                    "SELECT {NOTEBOOK_DOC_COLUMNS} FROM notebook_files
                     WHERE instance_id = ?1 AND path = ?2"
                ),
                params![id_str, path],
                |r| Ok(notebook_doc_from_row(r)),
            )
            .optional()
            .map_err(map_sql_err)?
            .transpose()
        })
        .await
    }

    async fn notebook_put(&self, doc: &NotebookDoc) -> Result<(), StoreError> {
        let doc = doc.clone();
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            erasure::check_notebook_write(&tx, &doc)?;
            tx.execute_cached(
                "INSERT INTO notebook_files
                 (instance_id, path, content, byte_len, rev, pinned, last_writer, created_at_ms, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT (instance_id, path) DO UPDATE SET
                     content       = excluded.content,
                     byte_len      = excluded.byte_len,
                     rev           = excluded.rev,
                     pinned        = excluded.pinned,
                     last_writer   = excluded.last_writer,
                     updated_at_ms = excluded.updated_at_ms",
                params![
                    doc.instance_id,
                    doc.path,
                    doc.content,
                    doc.byte_len as i64,
                    doc.rev,
                    i64::from(doc.pinned),
                    doc.last_writer.as_str(),
                    doc.created_at_ms as i64,
                    doc.updated_at_ms as i64,
                ],
            )
            .map_err(map_sql_err)?;
            tx.commit().map_err(map_sql_err)
        })
        .await
    }

    async fn notebook_put_if_rev(
        &self,
        doc: &NotebookDoc,
        expected_rev: Option<&str>,
    ) -> Result<bool, StoreError> {
        let Some(expected) = expected_rev else {
            self.notebook_put(doc).await?;
            return Ok(true);
        };
        let doc = doc.clone();
        let expected = expected.to_string();
        self.run_blocking(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            erasure::check_notebook_write(&tx, &doc)?;
            let changed = if expected.is_empty() {
                tx.execute_cached(
                    "INSERT OR IGNORE INTO notebook_files
                     (instance_id, path, content, byte_len, rev, pinned, last_writer, created_at_ms, updated_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    params![
                        doc.instance_id,
                        doc.path,
                        doc.content,
                        doc.byte_len as i64,
                        doc.rev,
                        i64::from(doc.pinned),
                        doc.last_writer.as_str(),
                        doc.created_at_ms as i64,
                        doc.updated_at_ms as i64,
                    ],
                )
                .map_err(map_sql_err)?
            } else {
                tx.execute_cached(
                    "UPDATE notebook_files SET
                         content       = ?3,
                         byte_len      = ?4,
                         rev           = ?5,
                         pinned        = ?6,
                         last_writer   = ?7,
                         updated_at_ms = ?8
                     WHERE instance_id = ?1 AND path = ?2 AND rev = ?9",
                    params![
                        doc.instance_id,
                        doc.path,
                        doc.content,
                        doc.byte_len as i64,
                        doc.rev,
                        i64::from(doc.pinned),
                        doc.last_writer.as_str(),
                        doc.updated_at_ms as i64,
                        expected,
                    ],
                )
                .map_err(map_sql_err)?
            };
            tx.commit().map_err(map_sql_err)?;
            Ok(changed > 0)
        })
        .await
    }

    async fn notebook_delete_if_rev(
        &self,
        instance_id: &InstanceId,
        path: &str,
        expected_rev: &str,
    ) -> Result<bool, StoreError> {
        let id_str = instance_id.canonical();
        let path = path.to_string();
        let expected = expected_rev.to_string();
        self.run_blocking(move |conn| {
            let removed = conn
                .execute_cached(
                    "DELETE FROM notebook_files WHERE instance_id = ?1 AND path = ?2 AND rev = ?3",
                    params![id_str, path, expected],
                )
                .map_err(map_sql_err)?;
            Ok(removed > 0)
        })
        .await
    }

    async fn notebook_delete(
        &self,
        instance_id: &InstanceId,
        path: &str,
    ) -> Result<bool, StoreError> {
        let id_str = instance_id.canonical();
        let path = path.to_string();
        self.run_blocking(move |conn| {
            let removed = conn
                .execute_cached(
                    "DELETE FROM notebook_files WHERE instance_id = ?1 AND path = ?2",
                    params![id_str, path],
                )
                .map_err(map_sql_err)?;
            Ok(removed > 0)
        })
        .await
    }

    async fn notebook_list(
        &self,
        instance_id: &InstanceId,
        prefix: Option<&str>,
    ) -> Result<Vec<NotebookEntry>, StoreError> {
        let id_str = instance_id.canonical();
        let prefix = prefix.map(|p| p.trim_matches('/').to_string());
        self.run_blocking(move |conn| match prefix.as_deref() {
            None | Some("") => {
                let mut stmt = conn
                    .prepare(&format!(
                        "SELECT {NOTEBOOK_ENTRY_COLUMNS} FROM notebook_files
                         WHERE instance_id = ?1 ORDER BY path ASC"
                    ))
                    .map_err(map_sql_err)?;
                let rows = stmt
                    .query_map(params![id_str], |r| Ok(notebook_entry_from_row(r)))
                    .map_err(map_sql_err)?;
                rows.map(|row| row.map_err(map_sql_err)?).collect()
            }
            Some(clean) => {
                let slash = format!("{clean}/");
                let mut stmt = conn
                    .prepare(&format!(
                        "SELECT {NOTEBOOK_ENTRY_COLUMNS} FROM notebook_files
                         WHERE instance_id = ?1
                           AND (path = ?2 OR substr(path, 1, length(?3)) = ?3)
                         ORDER BY path ASC"
                    ))
                    .map_err(map_sql_err)?;
                let rows = stmt
                    .query_map(params![id_str, clean, slash], |r| {
                        Ok(notebook_entry_from_row(r))
                    })
                    .map_err(map_sql_err)?;
                rows.map(|row| row.map_err(map_sql_err)?).collect()
            }
        })
        .await
    }

    async fn notebook_pinned(
        &self,
        instance_id: &InstanceId,
    ) -> Result<Vec<NotebookDoc>, StoreError> {
        let id_str = instance_id.canonical();
        self.run_blocking(move |conn| {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {NOTEBOOK_DOC_COLUMNS} FROM notebook_files
                     WHERE instance_id = ?1 AND pinned = 1 ORDER BY path ASC"
                ))
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params![id_str], |r| Ok(notebook_doc_from_row(r)))
                .map_err(map_sql_err)?;
            rows.map(|row| row.map_err(map_sql_err)?).collect()
        })
        .await
    }

    async fn notebook_usage(&self, instance_id: &InstanceId) -> Result<NotebookUsage, StoreError> {
        let id_str = instance_id.canonical();
        self.run_blocking(move |conn| {
            let (count, bytes): (i64, i64) = conn
                .query_row_cached(
                    "SELECT COUNT(*), COALESCE(SUM(byte_len), 0) FROM notebook_files
                     WHERE instance_id = ?1",
                    params![id_str],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(map_sql_err)?;
            Ok(NotebookUsage {
                file_count: count.max(0) as u64,
                total_bytes: bytes.max(0) as u64,
            })
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{ScheduleCreator, ScheduleKind};
    use borril_kernel::{ContentPart, EntryMetadata, SenderRef};
    use serde_json::json;

    fn sample_envelope(turn_id: &str, ts: u64) -> Envelope {
        Envelope {
            turn_id: turn_id.to_string(),
            port_id: "chat".to_string(),
            sender: SenderRef::Host,
            payload: json!({"text": "hello"}),
            attachments: Vec::new(),
            host_truth: None,
            timestamp_ms: ts,
            preamble: Vec::new(),
            provenance: Default::default(),
        }
    }

    #[tokio::test]
    async fn an_unknown_stored_permission_mode_reads_as_ask_never_as_the_template_mode() {
        let store = SqliteStore::open_in_memory().unwrap();
        let id = InstanceId::new("assistant", "ada");
        store
            .set_instance_permission_mode(&id, Some(PermissionMode::Plan), 1)
            .await
            .unwrap();
        let inspected = store.inspect_instance(&id).await.unwrap().unwrap();
        assert_eq!(inspected.permission_mode, Some(PermissionMode::Plan));
        for stored in ["read_only_v2", ""] {
            let stored = stored.to_string();
            store
                .run_blocking(move |conn| {
                    conn.execute("UPDATE instances SET permission_mode = ?1", [stored])
                        .map_err(map_sql_err)
                })
                .await
                .unwrap();
            let inspected = store.inspect_instance(&id).await.unwrap().unwrap();
            assert_eq!(inspected.permission_mode, Some(PermissionMode::Ask));
            let lease = store
                .claim_and_hydrate(&id, "boot", 30_000, 2)
                .await
                .unwrap();
            assert_eq!(lease.permission_mode, Some(PermissionMode::Ask));
            store
                .release_lease_fenced(&id, lease.fence, "hibernated", 3)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn a_read_only_open_reads_while_a_writer_holds_the_file_and_cannot_write() {
        let dir = std::env::temp_dir().join(format!("borril_ro_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agents.db");
        let writer = SqliteStore::open_file(&path).unwrap();
        let id = InstanceId::new("assistant", "ada");
        writer
            .claim_and_hydrate(&id, "boot", 30_000, 1_000)
            .await
            .unwrap();
        let reader = SqliteStore::open_file_read_only(&path).unwrap();
        let rows = reader
            .list_instances(&InstanceListQuery {
                template_id: None,
                lifecycle: None,
                limit: 10,
                offset: 0,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].instance_id, "assistant:ada");
        assert!(
            reader
                .enqueue_mailbox(&id, &sample_envelope("t", 2_000), None)
                .await
                .is_err()
        );
        writer
            .run_blocking(|conn| {
                conn.pragma_update(None, "user_version", SCHEMA_VERSION - 1)
                    .map_err(map_sql_err)
            })
            .await
            .unwrap();
        let refused = SqliteStore::open_file_read_only(&path)
            .err()
            .unwrap()
            .to_string();
        assert!(
            refused.contains("needs upgrading to") && refused.contains("borrild upgrade --db"),
            "{refused}"
        );
        assert!(SqliteStore::open_file_read_only(dir.join("missing.db")).is_err());
        assert!(!dir.join("missing.db").exists());
        std::fs::write(dir.join("empty.db"), b"").unwrap();
        let empty = SqliteStore::open_file_read_only(dir.join("empty.db"))
            .err()
            .unwrap()
            .to_string();
        assert!(
            empty.contains("holds no Borril store") && !empty.contains("needs upgrading"),
            "{empty}"
        );
        drop((writer, reader));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn idempotency_key_requires_the_original_request_content() {
        let store = SqliteStore::open_in_memory().unwrap();
        let id = InstanceId::new("assistant", "idempotency");
        let original = sample_envelope("first-turn", 1_000);
        let first = store
            .enqueue_mailbox(&id, &original, Some("request-1"))
            .await
            .unwrap();
        assert!(!first.deduplicated);

        store.run_blocking(|conn| {
            conn.execute(
                "UPDATE mailbox SET turn_id = '', envelope_json = json_remove(envelope_json, '$.attachments')",
                [],
            ).map_err(map_sql_err)?;
            Ok(())
        }).await.unwrap();

        let retry = sample_envelope("new-proposed-id", 9_000);
        let variants = [
            Envelope {
                port_id: "other".into(),
                ..retry.clone()
            },
            Envelope {
                payload: json!({"text": "changed"}),
                ..retry.clone()
            },
            Envelope {
                attachments: vec![ContentPart::Text {
                    text: "changed".into(),
                }],
                ..retry.clone()
            },
            Envelope {
                host_truth: Some(json!({"score": 1})),
                ..retry.clone()
            },
        ];
        for changed in variants {
            assert!(
                matches!(store.enqueue_mailbox(&id, &changed, Some("request-1")).await,
                Err(StoreError::IdempotencyConflict { instance_id, .. }) if instance_id == id.canonical())
            );
        }
        let repeated = store
            .enqueue_mailbox(&id, &retry, Some("request-1"))
            .await
            .unwrap();
        assert!(repeated.deduplicated);
        assert_eq!(repeated.row_id, first.row_id);
        assert_eq!(repeated.turn_id, original.turn_id);
        let claim = store
            .claim_and_hydrate(&id, "boot", 30_000, 9_001)
            .await
            .unwrap();
        assert_eq!(
            store
                .pop_mailbox_fenced(&id, claim.fence)
                .await
                .unwrap()
                .unwrap()
                .envelope,
            original
        );
        assert!(
            store
                .pop_mailbox_fenced(&id, claim.fence)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn legacy_retried_row_cannot_run_after_migration() {
        let store = SqliteStore::open_in_memory().unwrap();
        let id = InstanceId::new("assistant", "legacy-retried");
        store
            .enqueue_mailbox(&id, &sample_envelope("legacy-turn", 1_000), None)
            .await
            .unwrap();
        store
            .run_blocking(|conn| {
                conn.execute_batch("PRAGMA user_version = 2; UPDATE mailbox SET attempts = 1;")
                    .map_err(map_sql_err)?;
                run_migrations(conn)
            })
            .await
            .unwrap();
        let claim = store
            .claim_and_hydrate(&id, "next-boot", 30_000, 1_100)
            .await
            .unwrap();
        assert!(
            store
                .pop_mailbox_fenced(&id, claim.fence)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .pop_mailbox_fenced(&id, claim.fence)
                .await
                .unwrap()
                .is_none()
        );
        let events = store.events_since(&id, 0, 10).await.unwrap();
        assert_eq!(events.len(), 1);
        assert!(matches!(&events[0].event, HostEvent::TurnFinished {
            turn_id, outcome: TurnOutcome::Failed { code: FailureCode::RecoveryRequired, .. }, .. } if turn_id == "legacy-turn"));
    }

    #[tokio::test]
    async fn schema_5_idle_compaction_columns_are_renamed_with_their_data() {
        let store = SqliteStore::open_in_memory().unwrap();
        let id = InstanceId::new("assistant", "renamed-columns");
        store
            .claim_and_hydrate(&id, "boot", 30_000, 1_000)
            .await
            .unwrap();
        let (due, port, indexes) = store
            .run_blocking(|conn| {
                conn.execute_batch(
                    "DROP INDEX idx_instances_idle_compaction;
                     ALTER TABLE instances RENAME COLUMN idle_compaction_due_at_ms TO idle_seal_due_at_ms;
                     ALTER TABLE instances RENAME COLUMN idle_compaction_cache_expires_at_ms TO idle_seal_cache_expires_at_ms;
                     ALTER TABLE instances RENAME COLUMN idle_compaction_port_id TO idle_seal_port_id;
                     ALTER TABLE instances RENAME COLUMN idle_compaction_use_fallback TO idle_seal_use_fallback;
                     CREATE INDEX idx_instances_idle_seal ON instances (idle_seal_due_at_ms)
                         WHERE idle_seal_due_at_ms IS NOT NULL;
                     UPDATE instances SET idle_seal_due_at_ms = 42, idle_seal_port_id = 'ask';
                     PRAGMA user_version = 5;",
                )
                .map_err(map_sql_err)?;
                run_migrations(conn)?;
                let (due, port): (Option<i64>, Option<String>) = conn
                    .query_row(
                        "SELECT idle_compaction_due_at_ms, idle_compaction_port_id FROM instances",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .map_err(map_sql_err)?;
                let mut stmt = conn
                    .prepare(
                        "SELECT name FROM sqlite_master
                         WHERE type = 'index' AND name LIKE 'idx_instances_idle%' ORDER BY name",
                    )
                    .map_err(map_sql_err)?;
                let indexes = stmt
                    .query_map([], |r| r.get::<_, String>(0))
                    .map_err(map_sql_err)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(map_sql_err)?;
                Ok((due, port, indexes))
            })
            .await
            .unwrap();
        assert_eq!(due, Some(42));
        assert_eq!(port.as_deref(), Some("ask"));
        assert_eq!(indexes, vec!["idx_instances_idle_compaction".to_string()]);
    }

    fn timed_entry(seq: u64, timestamp_ms: u64, user: bool) -> FrameEntry {
        FrameEntry {
            seq,
            turn_id: format!("t{seq}"),
            kind: if user {
                FrameEntryKind::UserInput {
                    port_id: "ask".into(),
                    payload: serde_json::json!("hi"),
                    attachments: Vec::new(),
                }
            } else {
                FrameEntryKind::AssistantText {
                    text: "hello".into(),
                    reasoning_blocks: Vec::new(),
                }
            },
            metadata: EntryMetadata {
                timestamp_ms: Some(timestamp_ms),
                stamp: user.then(|| "[1970-01-01 Thu 00:00 +00:00 UTC]".to_string()),
                ..Default::default()
            },
        }
    }

    #[tokio::test]
    async fn schema_8_gains_instance_time_columns_and_backfills_the_last_message() {
        let store = SqliteStore::open_in_memory().unwrap();
        let id = InstanceId::new("assistant", "u1");
        let claimed = store
            .claim_and_hydrate(&id, "boot", 1_000, 10)
            .await
            .unwrap();
        assert_eq!(claimed.last_message_at_ms, None);
        let entries = [
            timed_entry(1, 5_000, true),
            timed_entry(2, 9_000, true),
            timed_entry(3, 20_000, false),
        ];
        store
            .append_frame_fenced(&id, claimed.fence, &entries, &[], None, 1_000, 10)
            .await
            .unwrap();
        store
            .run_blocking(|conn| {
                conn.execute_batch(
                    "ALTER TABLE instances DROP COLUMN timezone;
                     ALTER TABLE instances DROP COLUMN last_message_at_ms;
                     PRAGMA user_version = 8;",
                )
                .map_err(map_sql_err)?;
                run_migrations(conn)
            })
            .await
            .unwrap();
        assert_eq!(store.schema_version().await.unwrap(), SCHEMA_VERSION);

        let rehydrated = store
            .claim_and_hydrate(&id, "boot2", 1_000, 1_000_000)
            .await
            .unwrap();
        assert_eq!(rehydrated.last_message_at_ms, Some(9_000));
        assert_eq!(rehydrated.timezone, None);
        assert_eq!(
            rehydrated.frame_entries[0].metadata.stamp.as_deref(),
            Some("[1970-01-01 Thu 00:00 +00:00 UTC]")
        );
        store
            .append_frame_fenced(
                &id,
                rehydrated.fence,
                &[timed_entry(4, 7_000, true)],
                &[],
                None,
                1_000,
                1_000_000,
            )
            .await
            .unwrap();

        store
            .set_instance_timezone(&id, Some("Europe/Berlin"), 1_000_001)
            .await
            .unwrap();
        assert_eq!(
            store.instance_timezone(&id).await.unwrap().as_deref(),
            Some("Europe/Berlin")
        );
        let fork = InstanceId::new("assistant", "u1-fork");
        store
            .fork_instance(&id, &fork, true, 1_000_002)
            .await
            .unwrap();
        let forked = store
            .claim_and_hydrate(&fork, "boot2", 1_000, 1_000_003)
            .await
            .unwrap();
        assert_eq!(forked.timezone.as_deref(), Some("Europe/Berlin"));
        assert_eq!(forked.last_message_at_ms, Some(9_000));

        let fresh = InstanceId::new("assistant", "u2");
        assert_eq!(store.instance_timezone(&fresh).await.unwrap(), None);
        store
            .set_instance_timezone(&fresh, Some("Asia/Tokyo"), 1)
            .await
            .unwrap();
        let hydrated = store
            .claim_and_hydrate(&fresh, "boot2", 1_000, 2)
            .await
            .unwrap();
        assert_eq!(hydrated.timezone.as_deref(), Some("Asia/Tokyo"));
        assert!(hydrated.frame_entries.is_empty());
        store.set_instance_timezone(&fresh, None, 3).await.unwrap();
        assert_eq!(store.instance_timezone(&fresh).await.unwrap(), None);
    }

    #[tokio::test]
    async fn schema_9_gains_the_turn_start_and_keeps_it_across_redelivery() {
        let store = SqliteStore::open_in_memory().unwrap();
        let id = InstanceId::new("assistant", "u1");
        let envelope = Envelope {
            turn_id: "turn_crashed".into(),
            port_id: "ask".into(),
            sender: borril_kernel::SenderRef::Host,
            payload: serde_json::json!({ "message": "hello" }),
            attachments: Vec::new(),
            host_truth: None,
            timestamp_ms: 1,
            preamble: Vec::new(),
            provenance: Default::default(),
        };
        store.enqueue_mailbox(&id, &envelope, None).await.unwrap();
        store
            .run_blocking(|conn| {
                conn.execute_batch(
                    "ALTER TABLE mailbox DROP COLUMN turn_started_at_ms;
                     PRAGMA user_version = 9;",
                )
                .map_err(map_sql_err)?;
                run_migrations(conn)
            })
            .await
            .unwrap();
        assert_eq!(store.schema_version().await.unwrap(), SCHEMA_VERSION);

        let before = crate::time::now_epoch_ms();
        let first = store.claim_and_hydrate(&id, "boot1", 1, 10).await.unwrap();
        let claimed = store
            .pop_mailbox_fenced(&id, first.fence)
            .await
            .unwrap()
            .unwrap();
        let started = claimed.turn_started_at_ms.unwrap();
        assert!(started >= before, "{started} < {before}");

        let second = store
            .claim_and_hydrate(&id, "boot2", 1_000, 1_000)
            .await
            .unwrap();
        let redelivered = store
            .pop_mailbox_fenced(&id, second.fence)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(redelivered.row_id, claimed.row_id);
        assert_eq!(redelivered.attempts, 1);
        assert_eq!(redelivered.turn_started_at_ms, Some(started));
    }

    #[tokio::test]
    async fn schema_7_gains_the_schedules_table_and_keeps_its_data() {
        let store = SqliteStore::open_in_memory().unwrap();
        let id = InstanceId::new("assistant", "u1");
        let envelope = Envelope {
            turn_id: "turn_old".into(),
            port_id: "ask".into(),
            sender: borril_kernel::SenderRef::Host,
            payload: serde_json::json!({ "message": "queued before the upgrade" }),
            attachments: Vec::new(),
            host_truth: None,
            timestamp_ms: 1,
            preamble: Vec::new(),
            provenance: Default::default(),
        };
        store
            .enqueue_mailbox(&id, &envelope, Some("k1"))
            .await
            .unwrap();
        store
            .run_blocking(|conn| {
                conn.execute_batch(
                    "DROP INDEX idx_schedules_due;
                     DROP INDEX idx_schedules_pending;
                     DROP INDEX idx_schedules_instance;
                     DROP TABLE schedules;
                     PRAGMA user_version = 7;",
                )
                .map_err(map_sql_err)?;
                run_migrations(conn)
            })
            .await
            .unwrap();
        assert_eq!(store.schema_version().await.unwrap(), SCHEMA_VERSION);

        let deduped = store
            .enqueue_mailbox(&id, &envelope, Some("k1"))
            .await
            .unwrap();
        assert!(deduped.deduplicated);
        let schedule = Schedule {
            schedule_id: "sch_1".into(),
            instance_id: id.canonical(),
            kind: ScheduleKind::Every,
            next_fire_at_ms: Some(1_000),
            interval_ms: Some(60_000),
            port_id: "ask".into(),
            message: serde_json::json!({ "message": "tick" }),
            created_by: ScheduleCreator::Host,
            fire_count: 0,
            last_dispatch_id: None,
            cancelled_at_ms: None,
            created_at_ms: 1,
        };
        store.create_schedule(&schedule, None, None).await.unwrap();
        assert_eq!(store.list_schedules(&id).await.unwrap(), vec![schedule]);
        let due = store.take_due_schedules(1_000, 10).await.unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].dispatch_id, "sched:sch_1:1");
        let stats = store
            .gc(&RetentionPolicy::all_created_before(1_000_000))
            .await
            .unwrap();
        assert_eq!(stats.schedules_deleted, 0);
        assert!(store.cancel_schedule(&id, "sch_1", None, 2).await.unwrap());
        let stats = store
            .gc(&RetentionPolicy::all_created_before(1_000_000))
            .await
            .unwrap();
        assert_eq!(stats.schedules_deleted, 1);
    }

    #[tokio::test]
    async fn schema_6_unused_columns_are_dropped() {
        let store = SqliteStore::open_in_memory().unwrap();
        let (instance_columns, frame_columns, lease_index) = store
            .run_blocking(|conn| {
                conn.execute_batch(
                    "ALTER TABLE instances ADD COLUMN owner_pid INTEGER;
                     ALTER TABLE instances ADD COLUMN dirty_tokens INTEGER NOT NULL DEFAULT 0;
                     ALTER TABLE instances ADD COLUMN dirty_turns INTEGER NOT NULL DEFAULT 0;
                     ALTER TABLE instances ADD COLUMN wake_at_ms INTEGER;
                     ALTER TABLE instances ADD COLUMN seal_at_ms INTEGER;
                     ALTER TABLE frame_entries ADD COLUMN sealed INTEGER NOT NULL DEFAULT 0;
                     CREATE INDEX idx_instances_wake ON instances (wake_at_ms)
                         WHERE wake_at_ms IS NOT NULL;
                     CREATE INDEX idx_instances_seal ON instances (seal_at_ms)
                         WHERE seal_at_ms IS NOT NULL;
                     DROP INDEX idx_instances_lease;
                     CREATE INDEX idx_instances_lease ON instances (lease_expires_at_ms)
                         WHERE lifecycle IN ('active', 'sealing');
                     PRAGMA user_version = 6;",
                )
                .map_err(map_sql_err)?;
                run_migrations(conn)?;
                let columns = |table: &str| -> Result<Vec<String>, StoreError> {
                    let mut stmt = conn
                        .prepare(&format!("SELECT name FROM pragma_table_info('{table}')"))
                        .map_err(map_sql_err)?;
                    stmt.query_map([], |r| r.get::<_, String>(0))
                        .map_err(map_sql_err)?
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(map_sql_err)
                };
                let lease_index: String = conn
                    .query_row(
                        "SELECT sql FROM sqlite_master WHERE name = 'idx_instances_lease'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(map_sql_err)?;
                Ok((
                    columns("instances")?,
                    columns("frame_entries")?,
                    lease_index,
                ))
            })
            .await
            .unwrap();
        for gone in [
            "owner_pid",
            "dirty_tokens",
            "dirty_turns",
            "wake_at_ms",
            "seal_at_ms",
        ] {
            assert!(
                !instance_columns.iter().any(|c| c == gone),
                "{gone} survived"
            );
        }
        assert!(!frame_columns.iter().any(|c| c == "sealed"));
        assert!(!lease_index.contains("sealing"), "{lease_index}");
    }

    fn subagent_record(subagent_id: &str, parent: &InstanceId) -> SubagentRecord {
        SubagentRecord {
            subagent_id: subagent_id.into(),
            template_id: "helper".into(),
            parent_id: parent.canonical(),
            root_id: parent.canonical(),
            parent_turn_id: "t1".into(),
            parent_call_id: Some("c1".into()),
            depth: 1,
            port_id: "ask".into(),
            task: json!("dig"),
            warm_fork: false,
            allowed_tools: None,
            max_steps: 4,
            max_depth: 3,
            prompt_cache_key: format!("helper:{subagent_id}"),
            seed_seq: 2,
            status: SubagentStatus::Stopped,
            outcome: None,
            runs: 0,
            created_at_ms: 10,
            updated_at_ms: 10,
        }
    }

    #[tokio::test]
    async fn subagents_are_recorded_once_keep_their_seed_and_their_outcome() {
        let store = SqliteStore::open_in_memory().unwrap();
        store
            .run_blocking(|conn| {
                conn.execute_batch("DROP TABLE subagents; PRAGMA user_version = 10;")
                    .map_err(map_sql_err)?;
                run_migrations(conn)
            })
            .await
            .unwrap();
        assert_eq!(store.schema_version().await.unwrap(), SCHEMA_VERSION);

        let parent = InstanceId::new("boss", "alice");
        let record = subagent_record("sub_a", &parent);
        assert!(
            store
                .create_subagent(&record, &SubagentSeed::default())
                .await
                .is_err()
        );
        store
            .claim_and_hydrate(&parent, "boot", 1_000, 1)
            .await
            .unwrap();
        let seed = SubagentSeed {
            frame_entries: vec![timed_entry(1, 5, true), timed_entry(2, 6, false)],
            host_truth_baseline: json!({}),
            ..Default::default()
        };
        let (stored, created) = store.create_subagent(&record, &seed).await.unwrap();
        assert!(created);
        assert_eq!(stored.status, SubagentStatus::Stopped);
        let (again, created) = store
            .create_subagent(&subagent_record("sub_a", &parent), &SubagentSeed::default())
            .await
            .unwrap();
        assert!(!created);
        assert_eq!(again.task, json!("dig"));
        let mut stranger = subagent_record("sub_a", &InstanceId::new("boss", "bob"));
        stranger.task = json!("steal");
        assert!(store.create_subagent(&stranger, &seed).await.is_err());

        assert_eq!(store.begin_subagent_run("sub_a", 20).await.unwrap(), 1);
        let child = record.instance_id();
        let claimed = store
            .claim_and_hydrate(&child, "boot", 1_000, 20)
            .await
            .unwrap();
        assert_eq!(claimed.frame_entries.len(), 2);
        let outcome = TurnOutcome::Completed {
            output: json!("found it"),
            usage: TokenUsage::default(),
        };
        store
            .commit_turn_fenced(
                &child,
                claimed.fence,
                "sub_a.1",
                &outcome,
                &borril_kernel::TurnCost::default(),
                &CoreProfile::default(),
                None,
                1_000,
                30,
            )
            .await
            .unwrap();
        store
            .release_lease_fenced(&child, claimed.fence, "hibernated", 35)
            .await
            .unwrap();
        let done = store.subagent("sub_a").await.unwrap().unwrap();
        assert_eq!(done.status, SubagentStatus::Completed);
        assert_eq!(done.runs, 1);
        assert_eq!(done.outcome, Some(outcome));

        let mut grandchild = subagent_record("sub_b", &child);
        grandchild.root_id = parent.canonical();
        store
            .create_subagent(&grandchild, &SubagentSeed::default())
            .await
            .unwrap();
        assert_eq!(store.list_subagents(&parent).await.unwrap().len(), 1);
        assert_eq!(store.list_subagents(&child).await.unwrap().len(), 1);

        let leased = grandchild.instance_id();
        let held = store
            .claim_and_hydrate(&leased, "boot", 1_000, 40)
            .await
            .unwrap();
        assert!(matches!(
            store.discard_subagent("sub_a", 50).await,
            Err(StoreError::AlreadyLeased { .. })
        ));
        store
            .release_lease_fenced(&leased, held.fence, "hibernated", 60)
            .await
            .unwrap();
        let removed = store.discard_subagent("sub_a", 70).await.unwrap();
        assert_eq!(removed.len(), 2);
        assert!(store.subagent("sub_a").await.unwrap().is_none());
        assert!(store.subagent("sub_b").await.unwrap().is_none());
        assert!(store.inspect_instance(&child).await.unwrap().is_none());
        assert!(store.inspect_instance(&leased).await.unwrap().is_none());
        assert!(
            store
                .discard_subagent("sub_a", 80)
                .await
                .unwrap()
                .is_empty()
        );
    }

    const ERASED_TABLES: [&str; 11] = [
        "pending_steers",
        "notebook_files",
        "instances",
        "frame_entries",
        "mailbox",
        "durable_events",
        "vault_entries",
        "artifacts",
        "traces",
        "schedules",
        "subagents",
    ];

    async fn table_counts(store: &SqliteStore) -> Vec<(&'static str, i64)> {
        store
            .run_blocking(|conn| {
                ERASED_TABLES
                    .iter()
                    .map(|table| {
                        conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
                            .map(|n| (*table, n))
                            .map_err(map_sql_err)
                    })
                    .collect()
            })
            .await
            .unwrap()
    }

    async fn fts_hits(store: &SqliteStore, word: &str) -> i64 {
        let word = word.to_string();
        store
            .run_blocking(move |conn| {
                conn.query_row(
                    "SELECT count(*) FROM vault_fts WHERE vault_fts MATCH ?1",
                    params![word],
                    |r| r.get(0),
                )
                .map_err(map_sql_err)
            })
            .await
            .unwrap()
    }

    async fn seed_user(store: &SqliteStore, key: &str) -> (InstanceId, Vec<InstanceId>) {
        let root = InstanceId::new("boss", key);
        let root_str = root.canonical();
        store
            .claim_and_hydrate(&root, "boot", 1_000, 1)
            .await
            .unwrap();
        let r = root_str.clone();
        store
            .run_blocking(move |conn| {
                conn.execute(
                    "INSERT INTO frame_entries
                     (instance_id, seq, turn_id, kind_json, metadata_json, created_at_ms)
                     VALUES (?1, 1, 't1', ?2, '{}', 1)",
                    params![
                        r,
                        serde_json::to_string(&timed_entry(1, 1, true).kind).unwrap()
                    ],
                )
                .map_err(map_sql_err)?;
                conn.execute(
                    "INSERT INTO durable_events
                     (instance_id, event_seq, turn_id, event_json, created_at_ms)
                     VALUES (?1, 1, 't1', ?2, 1)",
                    params![
                        r,
                        serde_json::to_string(&HostEvent::ProactiveCheckFailed {
                            check_id: "t1".into(),
                            error: "provider down".into(),
                        })
                        .unwrap()
                    ],
                )
                .map_err(map_sql_err)?;
                Ok(())
            })
            .await
            .unwrap();
        store
            .enqueue_mailbox(&root, &sample_envelope("t2", 2), None)
            .await
            .unwrap();
        store
            .vault_insert(&VaultEntry {
                id: format!("v_{key}"),
                namespace: format!("vault:{root_str}"),
                category: "fact".into(),
                content: format!("{key} likes marmalade{key}"),
                source_turn_id: "t1".into(),
                confidence: 1.0,
                citation_count: 0,
                last_cited_at_ms: None,
                created_at_ms: 1,
            })
            .await
            .unwrap();
        store
            .create_schedule(
                &Schedule {
                    schedule_id: format!("sch_{key}"),
                    instance_id: root_str.clone(),
                    kind: ScheduleKind::Once,
                    next_fire_at_ms: Some(5_000),
                    interval_ms: None,
                    port_id: "ask".into(),
                    message: json!({ "message": "wake" }),
                    created_by: ScheduleCreator::Agent,
                    fire_count: 0,
                    last_dispatch_id: None,
                    cancelled_at_ms: None,
                    created_at_ms: 1,
                },
                None,
                None,
            )
            .await
            .unwrap();

        let child = subagent_record(&format!("sub_{key}"), &root);
        let seed = SubagentSeed {
            frame_entries: vec![timed_entry(1, 5, true)],
            host_truth_baseline: json!({}),
            ..Default::default()
        };
        store.create_subagent(&child, &seed).await.unwrap();
        let child_id = child.instance_id();
        let mut grandchild = subagent_record(&format!("sub_{key}_deep"), &child_id);
        grandchild.root_id = root_str.clone();
        grandchild.depth = 2;
        grandchild.status = SubagentStatus::Waiting;
        store
            .create_subagent(&grandchild, &SubagentSeed::default())
            .await
            .unwrap();
        let grandchild_id = grandchild.instance_id();
        for (id, artifact) in [(&root, "a"), (&child_id, "b"), (&grandchild_id, "c")] {
            store
                .store_artifact(&ArtifactRecord {
                    trusted: false,
                    artifact_id: format!("art_{key}_{artifact}"),
                    instance_id: id.canonical(),
                    turn_id: "t1".into(),
                    bookmark_key: None,
                    content_type: "text/plain".into(),
                    byte_len: 3,
                    sha256: "abc".into(),
                    content: "abc".into(),
                    created_at_ms: 1,
                })
                .await
                .unwrap();
            store
                .append_trace(&TraceRecord {
                    id: 0,
                    instance_id: id.canonical(),
                    turn_id: "t1".into(),
                    root_turn_id: "t1".into(),
                    step_index: 0,
                    event_type: TRACE_MODEL_CALL.into(),
                    provider: None,
                    model: None,
                    tokens_in: 1,
                    tokens_cached: 0,
                    tokens_cache_write: 0,
                    tokens_out: 1,
                    tokens_reasoning: 0,
                    cost_microdollars: 0,
                    latency_ms: 1,
                    payload: json!({}),
                    created_at_ms: 1,
                })
                .await
                .unwrap();
        }
        store
            .enqueue_mailbox(&grandchild_id, &sample_envelope("t3", 3), None)
            .await
            .unwrap();
        (root, vec![child_id, grandchild_id])
    }

    #[tokio::test]
    async fn deleting_an_instance_removes_its_subagent_tree_and_recall_and_nothing_else() {
        let store = SqliteStore::open_in_memory().unwrap();
        let (bob, _) = seed_user(&store, "bob").await;
        let only_bob = table_counts(&store).await;
        let (alice, subagents) = seed_user(&store, "alice").await;
        assert_eq!(fts_hits(&store, "marmaladealice").await, 1);

        let export = store.export_instance(&alice, 9).await.unwrap().unwrap();
        assert_eq!(export.history.len(), 1);
        assert_eq!(export.messages.len(), 1);
        assert_eq!(export.events.len(), 1);
        assert_eq!(export.vault.len(), 1);
        assert_eq!(export.schedules.len(), 1);
        assert_eq!(export.artifacts.len(), 1);
        assert_eq!(export.traces.len(), 1);
        assert!(export.state.is_some());
        assert_eq!(export.subagents.len(), 1);
        let child = &export.subagents[0];
        assert_eq!(child.record.subagent_id, "sub_alice");
        assert_eq!(child.export.history.len(), 1);
        assert_eq!(child.export.subagents.len(), 1);
        let deep = &child.export.subagents[0];
        assert_eq!(deep.record.status, SubagentStatus::Waiting);
        assert_eq!(deep.export.messages.len(), 1);
        assert!(serde_json::to_value(&export).is_ok());

        assert_eq!(
            store.subagent_tree(&alice).await.unwrap(),
            subagents.clone()
        );
        assert_eq!(
            store.instances_with_key("alice").await.unwrap(),
            vec![alice.clone()]
        );

        store
            .claim_and_hydrate(&subagents[1], "other-boot", 60_000, 10)
            .await
            .unwrap();
        assert!(matches!(
            store.delete_instance(&alice, "boot", 20).await,
            Err(StoreError::AlreadyLeased { instance_id }) if instance_id == subagents[1].canonical()
        ));
        assert_eq!(store.subagent_tree(&alice).await.unwrap().len(), 2);

        let deleted = store.delete_instance(&alice, "boot", 70_000).await.unwrap();
        assert!(deleted.existed);
        assert_eq!(
            deleted.subagents,
            subagents
                .iter()
                .map(InstanceId::canonical)
                .collect::<Vec<_>>()
        );
        assert_eq!(deleted.history_entries, 2);
        assert_eq!(deleted.messages, 2);
        assert_eq!(deleted.vault_entries, 1);
        assert_eq!(deleted.artifacts, 3);
        assert_eq!(deleted.traces, 3);
        assert_eq!(deleted.schedules, 1);
        assert_eq!(table_counts(&store).await, only_bob);
        assert_eq!(fts_hits(&store, "marmaladealice").await, 0);
        assert_eq!(fts_hits(&store, "marmaladebob").await, 1);
        assert!(store.export_instance(&alice, 9).await.unwrap().is_none());
        assert!(store.export_instance(&bob, 9).await.unwrap().is_some());
        assert!(store.instances_with_key("alice").await.unwrap().is_empty());
        assert!(
            store
                .take_due_schedules(u64::MAX / 2, 10)
                .await
                .unwrap()
                .iter()
                .all(|due| due.instance_id == bob)
        );

        let again = store.delete_instance(&alice, "boot", 70_000).await.unwrap();
        assert!(!again.existed);
        assert!(again.subagents.is_empty());
    }

    #[tokio::test]
    async fn upgrading_the_event_log_keeps_event_positions() {
        let store = SqliteStore::open_in_memory().unwrap();
        let failed = serde_json::to_string(&HostEvent::ProactiveCheckFailed {
            check_id: "proactive_check_1".into(),
            error: "key revoked".into(),
        })
        .unwrap();
        store
            .run_blocking(move |conn| {
                conn.execute_batch(
                    "DROP TABLE durable_events;
                     CREATE TABLE durable_events (
                         instance_id   TEXT NOT NULL,
                         event_seq     INTEGER NOT NULL,
                         turn_id       TEXT NOT NULL,
                         event_json    TEXT NOT NULL,
                         created_at_ms INTEGER NOT NULL,
                         PRIMARY KEY (instance_id, event_seq)
                     );
                     PRAGMA user_version = 11;",
                )
                .map_err(map_sql_err)?;
                conn.execute(
                    "INSERT INTO durable_events
                     (rowid, instance_id, event_seq, turn_id, event_json, created_at_ms)
                     VALUES (7, 'buddy:u1', 1, 'proactive_check_1', ?1, 1)",
                    params![failed],
                )
                .map_err(map_sql_err)?;
                run_migrations(conn)
            })
            .await
            .unwrap();
        assert_eq!(store.schema_version().await.unwrap(), SCHEMA_VERSION);
        let listed = store.proactive_events_after(None, 0, 10).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].cursor, 7);
        assert_eq!(store.durable_event_cursor().await.unwrap(), 7);
        store
            .gc(&RetentionPolicy {
                prune_durable_events: true,
                ..RetentionPolicy::default()
            })
            .await
            .unwrap();
        assert_eq!(store.durable_event_cursor().await.unwrap(), 7);
    }

    fn turn_artifact(instance: &InstanceId, id: &str, turn: &str) -> ArtifactRecord {
        ArtifactRecord {
            trusted: false,
            artifact_id: id.into(),
            instance_id: instance.canonical(),
            turn_id: turn.into(),
            bookmark_key: None,
            content_type: "application/json".into(),
            byte_len: 2,
            sha256: "x".into(),
            content: "{}".into(),
            created_at_ms: 1,
        }
    }

    fn turn_trace(instance: &InstanceId, turn: &str) -> TraceRecord {
        TraceRecord {
            id: 0,
            instance_id: instance.canonical(),
            turn_id: turn.into(),
            root_turn_id: turn.into(),
            step_index: 0,
            event_type: TRACE_MODEL_CALL.into(),
            provider: None,
            model: None,
            tokens_in: 0,
            tokens_cached: 0,
            tokens_cache_write: 0,
            tokens_out: 0,
            tokens_reasoning: 0,
            cost_microdollars: 0,
            latency_ms: 0,
            payload: json!({}),
            created_at_ms: 1,
        }
    }
    #[tokio::test]
    async fn upgrading_removes_the_rows_of_subagents_that_have_no_record() {
        let store = SqliteStore::open_in_memory().unwrap();
        let parent = InstanceId::new("boss", "mia");
        let namesake = InstanceId::new("other", "sub_aa");
        let legacy = InstanceId::new("helper", "sub_aa");
        for id in [&parent, &namesake] {
            store.claim_and_hydrate(id, "boot", 1_000, 1).await.unwrap();
        }
        let record = subagent_record("sub_kid", &parent);
        let recorded = record.instance_id();
        store
            .create_subagent(&record, &SubagentSeed::default())
            .await
            .unwrap();
        for (owner, artifact) in [
            (&parent, "art_p"),
            (&recorded, "art_r"),
            (&namesake, "art_n"),
            (&legacy, "art_l"),
        ] {
            let mut trace = turn_trace(owner, "sub_aa");
            trace.root_turn_id = "turn_mia".into();
            store.append_trace(&trace).await.unwrap();
            store
                .store_artifact(&turn_artifact(owner, artifact, "sub_aa"))
                .await
                .unwrap();
        }

        store
            .run_blocking(|conn| {
                conn.execute_batch("PRAGMA user_version = 12;")
                    .map_err(map_sql_err)?;
                run_migrations(conn)
            })
            .await
            .unwrap();
        assert_eq!(store.schema_version().await.unwrap(), SCHEMA_VERSION);
        for (id, kept) in [
            ("art_p", true),
            ("art_r", true),
            ("art_n", true),
            ("art_l", false),
        ] {
            assert_eq!(
                store.load_artifact(id).await.unwrap().is_some(),
                kept,
                "{id}"
            );
        }
        for (owner, traces) in [(&parent, 1), (&recorded, 1), (&namesake, 1), (&legacy, 0)] {
            let found = store
                .query_traces(&TraceQuery {
                    instance_id: Some(owner.canonical()),
                    limit: 10,
                    ..TraceQuery::default()
                })
                .await
                .unwrap();
            assert_eq!(found.len(), traces, "{}", owner.canonical());
        }
    }

    #[tokio::test]
    async fn writes_that_arrive_after_a_deletion_leave_no_rows() {
        let store = SqliteStore::open_in_memory().unwrap();
        let id = InstanceId::new("boss", "late");
        store
            .claim_and_hydrate(&id, "boot", 1_000, 1)
            .await
            .unwrap();
        store.delete_instance(&id, "boot", 2).await.unwrap();
        assert!(
            store
                .create_subagent(&subagent_record("sub_late", &id), &SubagentSeed::default())
                .await
                .is_err()
        );
        let memory = VaultEntry {
            id: "v_late".into(),
            namespace: format!("vault:{}", id.canonical()),
            category: "fact".into(),
            content: "likes tea".into(),
            source_turn_id: "t1".into(),
            confidence: 1.0,
            citation_count: 0,
            last_cited_at_ms: None,
            created_at_ms: 3,
        };
        assert!(
            !store
                .store_turn_artifact(&turn_artifact(&id, "a_late", "t1"))
                .await
                .unwrap()
        );
        assert!(
            !store
                .append_turn_trace(&turn_trace(&id, "t1"))
                .await
                .unwrap()
        );
        assert!(
            !store
                .append_instance_trace(&turn_trace(&id, ""))
                .await
                .unwrap()
        );
        assert!(!store.vault_insert_for_turn(&id, &memory).await.unwrap());
        assert_eq!(
            table_counts(&store)
                .await
                .iter()
                .map(|(_, n)| n)
                .sum::<i64>(),
            0
        );
        assert_eq!(fts_hits(&store, "tea").await, 0);
    }

    #[tokio::test]
    async fn replacing_a_memory_removes_its_old_words_from_the_index() {
        let store = SqliteStore::open_in_memory().unwrap();
        let memory = |content: &str| VaultEntry {
            id: "pref-1".into(),
            namespace: "vault:assistant:alice".into(),
            category: "fact".into(),
            content: content.into(),
            source_turn_id: "t1".into(),
            confidence: 1.0,
            citation_count: 0,
            last_cited_at_ms: None,
            created_at_ms: 1,
        };
        store.vault_insert(&memory("likes tea")).await.unwrap();
        store.vault_insert(&memory("likes coffee")).await.unwrap();
        assert_eq!(fts_hits(&store, "coffee").await, 1);
        assert_eq!(fts_hits(&store, "tea").await, 0);
    }

    #[tokio::test]
    async fn opening_a_store_drops_words_an_older_build_left_in_the_memory_index() {
        let dir = std::env::temp_dir().join(format!(
            "borril-fts-residue-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("residue.db");
        drop(SqliteStore::open_file(&path).unwrap());

        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "PRAGMA secure_delete = ON;
             DELETE FROM store_meta WHERE key = 'vault_index_rebuilt';
             INSERT INTO vault_entries (id, namespace, category, content, source_turn_id, created_at_ms)
             VALUES ('m1', 'vault:assistant:alice', 'fact', 'peanut allergy', 't1', 1);
             INSERT OR REPLACE INTO vault_entries (id, namespace, category, content, source_turn_id, created_at_ms)
             VALUES ('m1', 'vault:assistant:alice', 'fact', 'likes trains', 't1', 1);",
        )
        .unwrap();
        drop(conn);

        let store = SqliteStore::open_file(&path).unwrap();
        assert_eq!(fts_hits(&store, "peanut").await, 0);
        assert_eq!(fts_hits(&store, "trains").await, 1);
        for file in [path.clone(), wal_path(&path)] {
            assert!(!bytes_contain(
                &std::fs::read(&file).unwrap_or_default(),
                b"peanut"
            ));
        }
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_mailbox_attempt_limit_is_configurable_and_the_log_id_is_hex() {
        let store = SqliteStore::open_in_memory().unwrap().with_max_attempts(3);
        let id = InstanceId::new("assistant", "limited");
        store
            .enqueue_mailbox(&id, &sample_envelope("t1", 1), None)
            .await
            .unwrap();
        let lease = store
            .claim_and_hydrate(&id, "boot", 1_000, 1)
            .await
            .unwrap();
        let popped = store
            .pop_mailbox_fenced(&id, lease.fence)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(popped.max_attempts, 3);
        let log_id = store.event_log_id().await.unwrap();
        assert_eq!(log_id.len(), 32);
        assert!(log_id.chars().all(|c| c.is_ascii_hexdigit()));
    }

    fn bytes_contain(haystack: &[u8], needle: &[u8]) -> bool {
        haystack.windows(needle.len()).any(|w| w == needle)
    }

    fn wal_path_for(path: &Path) -> PathBuf {
        let mut s = path.as_os_str().to_owned();
        s.push("-wal");
        PathBuf::from(s)
    }

    fn shm_path_for(path: &Path) -> PathBuf {
        let mut s = path.as_os_str().to_owned();
        s.push("-shm");
        PathBuf::from(s)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn open_file_creates_private_database_and_wal_files() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "borril-private-db-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agent.borril.db");

        let store = SqliteStore::open_file(&path).unwrap();
        let db_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(db_mode, 0o600);

        let id = InstanceId::new("assistant", "alice");
        store
            .enqueue_mailbox(&id, &sample_envelope("t1", 1), None)
            .await
            .unwrap();
        let wal = wal_path_for(&path);
        assert!(wal.is_file());
        let wal_mode = std::fs::metadata(&wal).unwrap().permissions().mode() & 0o777;
        assert_eq!(wal_mode & 0o077, 0);
        assert_eq!(wal_mode, 0o600);
        let shm = shm_path_for(&path);
        if shm.is_file() {
            let shm_mode = std::fs::metadata(&shm).unwrap().permissions().mode() & 0o777;
            assert_eq!(shm_mode & 0o077, 0);
        }

        drop(store);
        let reopened = SqliteStore::open_file(&path).unwrap();
        assert!(reopened.instance_exists(&id).await.unwrap());
        drop(reopened);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn erasure_wipes_deleted_plaintext_from_sqlite_files_and_fts_index() {
        let dir = std::env::temp_dir().join(format!(
            "borril-secure-delete-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("erasure.db");
        let wal = wal_path_for(&path);

        let alice = InstanceId::new("assistant", "alice");
        let bob = InstanceId::new("assistant", "bob");

        let store = SqliteStore::open_file(&path).unwrap();
        for (id, text, vault_text) in [
            (&bob, "bob keeps drinking tea", "bob likes chamomile tea"),
            (&alice, "qwertyzebra", "alice zanzibarquux diagnosis"),
        ] {
            let lease = store
                .claim_and_hydrate(id, "boot", 60_000, 1)
                .await
                .unwrap();
            let entry = FrameEntry {
                seq: 1,
                turn_id: "t1".into(),
                kind: FrameEntryKind::UserInput {
                    port_id: "chat".into(),
                    payload: json!(text),
                    attachments: Vec::new(),
                },
                metadata: EntryMetadata::default(),
            };
            store
                .append_frame_fenced(id, lease.fence, &[entry], &[], None, 60_000, 1)
                .await
                .unwrap();
            store
                .vault_insert(&VaultEntry {
                    id: format!("v_{}", id.key),
                    namespace: format!("vault:{}", id.canonical()),
                    category: "fact".into(),
                    content: vault_text.into(),
                    source_turn_id: "t1".into(),
                    confidence: 1.0,
                    citation_count: 0,
                    last_cited_at_ms: None,
                    created_at_ms: 1,
                })
                .await
                .unwrap();
            store
                .release_lease_fenced(id, lease.fence, "hibernated", 2)
                .await
                .unwrap();
        }
        drop(store);

        let db_before = std::fs::read(&path).unwrap();
        assert!(bytes_contain(&db_before, b"qwertyzebra"));
        assert!(bytes_contain(&db_before, b"zanzibarquux"));

        let store = SqliteStore::open_file(&path).unwrap();
        let lease = store
            .claim_and_hydrate(&alice, "boot", 60_000, 10)
            .await
            .unwrap();
        let wal_entry = FrameEntry {
            seq: 2,
            turn_id: "t2".into(),
            kind: FrameEntryKind::UserInput {
                port_id: "chat".into(),
                payload: json!("walonlymarker"),
                attachments: Vec::new(),
            },
            metadata: EntryMetadata::default(),
        };
        store
            .append_frame_fenced(&alice, lease.fence, &[wal_entry], &[], None, 60_000, 10)
            .await
            .unwrap();
        store
            .release_lease_fenced(&alice, lease.fence, "hibernated", 11)
            .await
            .unwrap();

        let deleted = store.delete_instance(&alice, "boot", 20).await.unwrap();
        assert!(deleted.existed);

        let fts_blocks: Vec<Vec<u8>> = store
            .run_blocking(|conn| {
                let mut stmt = conn
                    .prepare("SELECT block FROM vault_fts_data")
                    .map_err(map_sql_err)?;
                let rows = stmt
                    .query_map([], |r| r.get::<_, Vec<u8>>(0))
                    .map_err(map_sql_err)?;
                rows.collect::<Result<Vec<_>, _>>().map_err(map_sql_err)
            })
            .await
            .unwrap();
        for needle in [b"zanzibarquux".as_slice(), b"diagnosis".as_slice()] {
            assert!(
                fts_blocks.iter().all(|block| !bytes_contain(block, needle)),
                "vault_fts_data still contains {:?}",
                String::from_utf8_lossy(needle)
            );
        }

        let db_open = std::fs::read(&path).unwrap();
        let wal_open = std::fs::read(&wal).unwrap_or_default();
        for needle in [
            b"qwertyzebra".as_slice(),
            b"zanzibarquux".as_slice(),
            b"diagnosis".as_slice(),
            b"walonlymarker".as_slice(),
        ] {
            assert!(
                !bytes_contain(&db_open, needle),
                ".db still contains {:?} before close",
                String::from_utf8_lossy(needle)
            );
            assert!(
                !bytes_contain(&wal_open, needle),
                "-wal still contains {:?} before close",
                String::from_utf8_lossy(needle)
            );
        }

        let bob_hits = store
            .vault_recall(&format!("vault:{}", bob.canonical()), "chamomile", 5)
            .await
            .unwrap();
        assert_eq!(bob_hits.len(), 1);
        assert_eq!(bob_hits[0].content, "bob likes chamomile tea");

        drop(store);
        let db_closed = std::fs::read(&path).unwrap();
        for needle in [
            b"qwertyzebra".as_slice(),
            b"zanzibarquux".as_slice(),
            b"diagnosis".as_slice(),
            b"walonlymarker".as_slice(),
        ] {
            assert!(
                !bytes_contain(&db_closed, needle),
                ".db still contains {:?} after close",
                String::from_utf8_lossy(needle)
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn opening_an_existing_sqlite_store_rebuilds_fts_and_purges_legacy_tombstones() {
        let dir = std::env::temp_dir().join(format!(
            "borril-fts-upgrade-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("legacy.db");

        let store = SqliteStore::open_file(&path).unwrap();
        drop(store);

        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "PRAGMA secure_delete = OFF;
             INSERT INTO vault_fts(vault_fts, rank) VALUES('secure-delete', 0);
             DELETE FROM vault_fts_config WHERE k = 'secure-delete';
             INSERT INTO vault_entries (id, namespace, category, content, source_turn_id, created_at_ms)
             VALUES ('v_legacy', 'vault:assistant:alice', 'fact', 'alice legacytombstone note', 't1', 1);
             INSERT INTO vault_entries (id, namespace, category, content, source_turn_id, created_at_ms)
             VALUES ('v_bob', 'vault:assistant:bob', 'fact', 'bob keeps oolong', 't1', 1);
             DELETE FROM vault_entries WHERE id = 'v_legacy';",
        )
        .unwrap();
        let has_tombstone: bool = {
            let mut stmt = conn.prepare("SELECT block FROM vault_fts_data").unwrap();
            stmt.query_map([], |r| r.get::<_, Vec<u8>>(0))
                .unwrap()
                .any(|b| bytes_contain(&b.unwrap(), b"legacytombston"))
        };
        assert!(has_tombstone);
        drop(conn);

        let store = SqliteStore::open_file(&path).unwrap();
        let enabled: Option<i64> = store
            .run_blocking(|conn| {
                conn.query_row(
                    "SELECT v FROM vault_fts_config WHERE k = 'secure-delete'",
                    [],
                    |r| r.get(0),
                )
                .optional()
                .map_err(map_sql_err)
            })
            .await
            .unwrap();
        assert_eq!(enabled, Some(1));

        let fts_blocks: Vec<Vec<u8>> = store
            .run_blocking(|conn| {
                let mut stmt = conn
                    .prepare("SELECT block FROM vault_fts_data")
                    .map_err(map_sql_err)?;
                let rows = stmt
                    .query_map([], |r| r.get::<_, Vec<u8>>(0))
                    .map_err(map_sql_err)?;
                rows.collect::<Result<Vec<_>, _>>().map_err(map_sql_err)
            })
            .await
            .unwrap();
        assert!(
            fts_blocks
                .iter()
                .all(|block| !bytes_contain(block, b"legacytombston"))
        );

        let db_bytes = std::fs::read(&path).unwrap();
        let wal_bytes = std::fs::read(wal_path_for(&path)).unwrap_or_default();
        assert!(!bytes_contain(&db_bytes, b"legacytombston"));
        assert!(!bytes_contain(&wal_bytes, b"legacytombston"));

        let bob_hits = store
            .vault_recall("vault:assistant:bob", "oolong", 5)
            .await
            .unwrap();
        assert_eq!(bob_hits.len(), 1);
        assert_eq!(bob_hits[0].content, "bob keeps oolong");

        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
