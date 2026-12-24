mod conn;
mod erasure;
mod schema;

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use borril_kernel::{
    CoreProfile, Envelope, FailureCode, FrameEntry, FrameEntryKind, HiddenRanges, HostEvent,
    InstanceId, Limit, ModelRef, PermissionMode, SteerMessage, SuspendedSnapshot, TokenUsage,
    ToolReceipt, TrustLevel, TurnCost, TurnOutcome,
};
use serde_json::Value;
use tokio::task::JoinHandle;
use tokio_postgres::types::ToSql;
use tokio_postgres::{Client, GenericClient, IsolationLevel, Row, Transaction};

use self::conn::{Pool, map_pg_err};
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
use crate::client_token::{ClientGrant, StoredClientToken};
use crate::store::{
    ArtifactRecord, ArtifactSummary, BorrilStore, DEFAULT_MAILBOX_MAX_ATTEMPTS, DueIdleCompaction,
    DueSchedule, DurableEventRecord, EnqueueResult, GcStats, HydratedInstance, InstanceDeletion,
    InstanceExport, InstanceInspection, InstanceListQuery, KeyScope, LastModelCall, MetricsQuery,
    MetricsSummary, NotebookDoc, NotebookEntry, NotebookUsage, ProactiveEventRecord,
    QueuedMailboxItem, RetentionPolicy, Schedule, SpendBucket, StoreError, SubagentRecord,
    SubagentSeed, SubagentStatus, TraceQuery, TraceRecord, VaultEntry,
};

const EVENT_LOG_LOCK: i32 = 0x426f_7201;
const SCHEDULE_LIMIT_LOCK: i32 = 0x426f_7202;
const MIGRATION_LOCK: i32 = 0x426f_7203;
const OWNER_LOCK: i32 = 0x426f_7204;

type Param<'a> = &'a (dyn ToSql + Sync);
type BoxedParam = Box<dyn ToSql + Sync + Send>;

/// Settings for [`PostgresStore::connect_with_options`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PostgresOptions {
    /// The schema that holds the store's tables, created when missing.
    ///
    /// `None` uses the first schema on the connection's `search_path`. Names have 1 to 63
    /// lowercase ASCII letters, digits and underscores, start with a letter or underscore and
    /// do not start with `pg_`.
    pub schema: Option<String>,
    /// The most connections the store keeps open at once.
    pub max_connections: usize,
    /// What connecting to a schema older than this build does. PostgreSQL takes no backup on
    /// its own, so an automatic upgrade relies on the single transaction alone.
    pub upgrade: crate::store::UpgradePolicy,
}

impl Default for PostgresOptions {
    fn default() -> Self {
        Self {
            schema: None,
            max_connections: 8,
            upgrade: crate::store::UpgradePolicy::Automatic,
        }
    }
}

/// A [`BorrilStore`] kept in a PostgreSQL database.
///
/// Every fenced write locks its instance row with `SELECT … FOR UPDATE` inside a READ COMMITTED
/// transaction, so the fence check and the write commit together. Durable events take a
/// transaction-scoped advisory lock before they get their cursor, so cursors become visible in
/// the order they were assigned. The connection URL accepts `sslmode` (`disable`, `prefer`,
/// `require`, `verify-ca`, `verify-full`) and `sslrootcert`; TLS always verifies the server
/// certificate, against `sslrootcert` when given and the Mozilla roots otherwise.
///
/// # Examples
///
/// ```no_run
/// # async fn open() -> Result<(), borril_runtime::StoreError> {
/// use borril_runtime::PostgresStore;
///
/// let store = PostgresStore::connect("postgres://borril@db.internal/borril?sslmode=require").await?;
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct PostgresStore {
    pool: Arc<Pool>,
    default_max_attempts: u32,
}

/// One process's exclusive claim on a PostgreSQL store, from [`PostgresStore::lock_exclusive`].
///
/// The claim is a session advisory lock held on its own connection. It ends when this value
/// is dropped or when that connection closes.
pub struct PostgresOwnerLock {
    _client: Client,
    driver: JoinHandle<()>,
}

impl PostgresOwnerLock {
    /// Waits until the connection that holds the claim closes, after which another process
    /// may claim the store.
    pub async fn lost(self) {
        let PostgresOwnerLock { _client, driver } = self;
        let _ = driver.await;
    }
}

impl PostgresStore {
    /// Connects to the database at `url` and brings its schema up to date.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Busy`] when the server can't be reached and [`StoreError::Db`]
    /// when the URL is invalid or the schema can't be created. Messages never contain the
    /// password.
    pub async fn connect(url: &str) -> Result<Self, StoreError> {
        Self::connect_with_options(url, PostgresOptions::default()).await
    }

    /// Connects to the database at `url` with `options` and brings its schema up to date.
    ///
    /// # Errors
    ///
    /// As [`PostgresStore::connect`], and [`StoreError::Db`] when the schema name is invalid.
    pub async fn connect_with_options(
        url: &str,
        options: PostgresOptions,
    ) -> Result<Self, StoreError> {
        let target = conn::parse_target(url, options.schema.as_deref())?;
        let pool = Pool::new(target, options.max_connections);
        {
            let mut client = pool.get().await?;
            if let Some(schema) = &options.schema {
                client
                    .batch_execute(&format!("CREATE SCHEMA IF NOT EXISTS \"{schema}\""))
                    .await
                    .map_err(map_pg_err)?;
            }
            let migration = match options.upgrade {
                crate::store::UpgradePolicy::Automatic => schema::Migration::Upgrade {
                    injected_step: None,
                },
                crate::store::UpgradePolicy::Explicit => schema::Migration::NewOnly,
            };
            schema::migrate(&mut client, migration).await?;
        }
        Ok(Self {
            pool: Arc::new(pool),
            default_max_attempts: DEFAULT_MAILBOX_MAX_ATTEMPTS,
        })
    }

    /// Connects to an existing PostgreSQL store for reading only, with no schema creation,
    /// migration, lock or write.
    ///
    /// Every connection sets `default_transaction_read_only = on`, so writes fail.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Busy`] when the server can't be reached, [`StoreError::Db`] when
    /// the URL or schema name is invalid or the schema version differs from this build, and
    /// a connection error when the database cannot be read.
    pub async fn connect_read_only(
        url: &str,
        options: PostgresOptions,
    ) -> Result<Self, StoreError> {
        let target = conn::parse_target(url, options.schema.as_deref())?;
        let pool = Pool::new_read_only(target, options.max_connections);
        let client = pool.get().await?;
        let version = schema::stored_version(&client).await?;
        let what = format!(
            "the PostgreSQL schema {}",
            options.schema.as_deref().unwrap_or("search_path")
        );
        if version == 0 {
            return Err(StoreError::Db(crate::store::upgrade::empty_message(&what)));
        }
        if version < SCHEMA_VERSION {
            return Err(StoreError::Db(crate::store::upgrade::older_message(
                &what, version,
            )));
        }
        if version > SCHEMA_VERSION {
            return Err(StoreError::Db(crate::store::upgrade::newer_message(
                &what, version,
            )));
        }
        drop(client);
        Ok(Self {
            pool: Arc::new(pool),
            default_max_attempts: DEFAULT_MAILBOX_MAX_ATTEMPTS,
        })
    }

    /// Reads the schema version of a PostgreSQL store without opening it or changing it.
    ///
    /// # Errors
    ///
    /// Returns an error when the server can't be reached or the schema name is invalid.
    pub async fn schema_status(
        url: &str,
        options: &PostgresOptions,
    ) -> Result<crate::store::upgrade::SchemaStatus, StoreError> {
        let target = conn::parse_target(url, options.schema.as_deref())?;
        let (client, driver) = conn::connect(&target).await?;
        let current = schema::stored_version(&client).await;
        drop(client);
        let _ = driver.await;
        Ok(crate::store::upgrade::SchemaStatus {
            current: current?,
            target: SCHEMA_VERSION,
        })
    }

    /// Upgrades a PostgreSQL store to this build's schema, as `borrild upgrade` does.
    ///
    /// Every step runs in one transaction under the migration lock, so a failed step leaves
    /// the schema unchanged. The result is checked against a freshly created schema in the
    /// same database. Take a backup with `pg_dump` first: nothing here copies the data.
    ///
    /// # Errors
    ///
    /// Returns an error when the schema is newer than this build, a step fails, or the
    /// upgraded schema differs from a new one.
    pub async fn upgrade(
        url: &str,
        options: &PostgresOptions,
    ) -> Result<crate::store::upgrade::UpgradeReport, StoreError> {
        Self::upgrade_with(url, options, None).await
    }

    #[doc(hidden)]
    pub async fn upgrade_with(
        url: &str,
        options: &PostgresOptions,
        injected_step: Option<&str>,
    ) -> Result<crate::store::upgrade::UpgradeReport, StoreError> {
        let target = conn::parse_target(url, options.schema.as_deref())?;
        let (mut client, driver) = conn::connect(&target).await?;
        if let Some(name) = &options.schema {
            client
                .batch_execute(&format!("CREATE SCHEMA IF NOT EXISTS \"{name}\""))
                .await
                .map_err(map_pg_err)?;
        }
        let result = async {
            let (from, to) =
                schema::migrate(&mut client, schema::Migration::Upgrade { injected_step }).await?;
            let actual = schema::shape(&client).await?;
            let fresh = format!("borril_shape_{}", uuid::Uuid::new_v4().simple());
            let expected = async {
                let fresh_target = conn::parse_target(url, Some(&fresh))?;
                let (mut fresh_client, fresh_driver) = conn::connect(&fresh_target).await?;
                fresh_client
                    .batch_execute(&format!("CREATE SCHEMA \"{fresh}\""))
                    .await
                    .map_err(map_pg_err)?;
                let built = async {
                    schema::migrate(&mut fresh_client, schema::Migration::NewOnly).await?;
                    schema::shape(&fresh_client).await
                }
                .await;
                let _ = fresh_client
                    .batch_execute(&format!("DROP SCHEMA \"{fresh}\" CASCADE"))
                    .await;
                drop(fresh_client);
                let _ = fresh_driver.await;
                built
            }
            .await?;
            if actual != expected {
                let missing: Vec<_> = expected.iter().filter(|l| !actual.contains(l)).collect();
                let extra: Vec<_> = actual.iter().filter(|l| !expected.contains(l)).collect();
                return Err(StoreError::Db(format!(
                    "the upgraded schema differs from a new one: missing {missing:?}, unexpected {extra:?}"
                )));
            }
            Ok(crate::store::upgrade::UpgradeReport {
                from,
                to,
                backup: None,
                steps: if from == to {
                    Vec::new()
                } else {
                    crate::store::upgrade::steps_between(from, to)
                },
            })
        }
        .await;
        drop(client);
        let _ = driver.await;
        result
    }

    /// Sets how many times a mailbox message may be retried before it is dead-lettered.
    pub fn with_max_attempts(mut self, max_attempts: u32) -> Self {
        self.default_max_attempts = max_attempts.max(1);
        self
    }

    /// Returns the schema version stored in the database.
    ///
    /// # Errors
    ///
    /// Returns an error when the database can't be read.
    pub async fn schema_version(&self) -> Result<i32, StoreError> {
        let client = self.pool.get().await?;
        let row = client
            .query_one("SELECT version FROM borril_schema", &[])
            .await
            .map_err(map_pg_err)?;
        Ok(row.get(0))
    }

    /// Claims the store for this process alone, as one daemon per database schema requires.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::AlreadyLeased`] when another process holds the claim, and a
    /// connection error when the server can't be reached.
    pub async fn lock_exclusive(&self) -> Result<PostgresOwnerLock, StoreError> {
        let (client, driver) = conn::connect(self.pool.target()).await?;
        let row = client
            .query_one(
                "SELECT pg_try_advisory_lock($1, hashtext(current_schema())), current_schema()::text",
                &[&OWNER_LOCK],
            )
            .await
            .map_err(map_pg_err)?;
        if !row.get::<_, bool>(0) {
            driver.abort();
            return Err(StoreError::AlreadyLeased {
                instance_id: format!(
                    "postgres schema {}",
                    row.get::<_, Option<String>>(1).unwrap_or_default()
                ),
            });
        }
        Ok(PostgresOwnerLock {
            _client: client,
            driver,
        })
    }

    /// Adds `envelope` to the instance's mailbox with its own retry limit.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::IdempotencyConflict`] when `idempotency_key` already belongs to a
    /// different request.
    pub async fn enqueue_mailbox_with_max_attempts(
        &self,
        instance_id: &InstanceId,
        envelope: &Envelope,
        idempotency_key: Option<&str>,
        max_attempts: u32,
    ) -> Result<EnqueueResult, StoreError> {
        instance_id.validate().map_err(StoreError::InvalidId)?;
        let id_str = instance_id.canonical();
        let env_json = serde_json::to_string(envelope)?;
        let max_att = i64::from(max_attempts.max(1));
        let ts = envelope.timestamp_ms as i64;
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        let inserted = tx
            .query_opt(
                "INSERT INTO mailbox
                 (instance_id, turn_id, idempotency_key, envelope_json, status, attempts, max_attempts, created_at_ms)
                 VALUES ($1, $2, $3, $4, 'queued', 0, $5, $6)
                 ON CONFLICT (instance_id, idempotency_key) WHERE idempotency_key IS NOT NULL
                 DO NOTHING
                 RETURNING id",
                &[&id_str, &envelope.turn_id, &idempotency_key, &env_json, &max_att, &ts],
            )
            .await
            .map_err(map_pg_err)?;
        let (row_id, turn_id, deduplicated) = match inserted {
            Some(row) => (row.get::<_, i64>(0), envelope.turn_id.clone(), false),
            None => {
                let Some(key) = idempotency_key else {
                    return Err(StoreError::Db(
                        "mailbox insert ignored without idempotency key".into(),
                    ));
                };
                let row = tx
                    .query_one(
                        "SELECT id, turn_id, envelope_json FROM mailbox
                         WHERE instance_id = $1 AND idempotency_key = $2",
                        &[&id_str, &key],
                    )
                    .await
                    .map_err(map_pg_err)?;
                let prior: Envelope = serde_json::from_str(row.get(2))?;
                if prior.port_id != envelope.port_id
                    || prior.payload != envelope.payload
                    || prior.attachments != envelope.attachments
                    || prior.host_truth != envelope.host_truth
                {
                    let existing_turn: String = row.get(1);
                    return Err(StoreError::IdempotencyConflict {
                        instance_id: id_str,
                        idempotency_key: key.to_string(),
                        turn_id: if existing_turn.is_empty() {
                            prior.turn_id
                        } else {
                            existing_turn
                        },
                    });
                }
                let existing_turn: String = row.get(1);
                let resolved = if existing_turn.is_empty() {
                    prior.turn_id
                } else {
                    existing_turn
                };
                (row.get::<_, i64>(0), resolved, true)
            }
        };
        let queued_position = tx
            .query_one(
                "SELECT COUNT(*) FROM mailbox
                 WHERE instance_id = $1 AND status = 'queued' AND id < $2",
                &[&id_str, &row_id],
            )
            .await
            .map(|r| r.get::<_, i64>(0).max(0) as usize)
            .unwrap_or(0);
        self.pool.commit(tx).await?;
        Ok(EnqueueResult {
            row_id,
            turn_id,
            queued_position,
            deduplicated,
        })
    }
}

fn params<'a>(values: &'a [BoxedParam]) -> Vec<Param<'a>> {
    values
        .iter()
        .map(|v| v.as_ref() as &(dyn ToSql + Sync))
        .collect()
}

fn u64_of(value: i64) -> u64 {
    value.max(0) as u64
}

impl StoredRow for Row {
    fn int(&self, idx: usize) -> Result<i64, StoreError> {
        Ok(self.get(idx))
    }

    fn opt_int(&self, idx: usize) -> Result<Option<i64>, StoreError> {
        Ok(self.get(idx))
    }

    fn text(&self, idx: usize) -> Result<String, StoreError> {
        Ok(self.get(idx))
    }

    fn opt_text(&self, idx: usize) -> Result<Option<String>, StoreError> {
        Ok(self.get(idx))
    }

    fn real(&self, idx: usize) -> Result<f64, StoreError> {
        Ok(self.get(idx))
    }

    fn flag(&self, idx: usize) -> Result<bool, StoreError> {
        Ok(self.get(idx))
    }

    fn content(&self, idx: usize) -> Result<String, StoreError> {
        String::from_utf8(self.get(idx))
            .map_err(|_| StoreError::Db("artifact content is not UTF-8".into()))
    }
}

async fn load_subagent<C: GenericClient>(
    client: &C,
    subagent_id: &str,
) -> Result<Option<SubagentRecord>, StoreError> {
    client
        .query_opt(
            &format!("SELECT {SUBAGENT_COLUMNS} FROM subagents WHERE subagent_id = $1"),
            &[&subagent_id],
        )
        .await
        .map_err(map_pg_err)?
        .as_ref()
        .map(subagent_from_row)
        .transpose()
}

async fn record_subagent_outcome(
    tx: &Transaction<'_>,
    id_str: &str,
    outcome: &TurnOutcome,
    now_ms: u64,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE subagents SET status = $2, outcome_json = $3, updated_at_ms = $4
         WHERE instance_id = $1",
        &[
            &id_str,
            &SubagentStatus::from_outcome(outcome).as_str(),
            &serde_json::to_string(outcome)?,
            &(now_ms as i64),
        ],
    )
    .await
    .map_err(map_pg_err)?;
    Ok(())
}

async fn insert_vault_entry<C: GenericClient>(
    client: &C,
    entry: &VaultEntry,
) -> Result<(), StoreError> {
    let written = client
        .execute(
            "INSERT INTO vault_entries
             (id, namespace, category, content, source_turn_id, confidence, citation_count,
              last_cited_at_ms, created_at_ms)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
             ON CONFLICT (id) DO UPDATE SET
                category = EXCLUDED.category, content = EXCLUDED.content,
                source_turn_id = EXCLUDED.source_turn_id, confidence = EXCLUDED.confidence,
                citation_count = EXCLUDED.citation_count,
                last_cited_at_ms = EXCLUDED.last_cited_at_ms, created_at_ms = EXCLUDED.created_at_ms
             WHERE vault_entries.namespace = EXCLUDED.namespace",
            &[
                &entry.id,
                &entry.namespace,
                &entry.category,
                &without_nul(&entry.content).as_ref(),
                &entry.source_turn_id,
                &entry.confidence,
                &(entry.citation_count as i64),
                &entry.last_cited_at_ms.map(|v| v as i64),
                &(entry.created_at_ms as i64),
            ],
        )
        .await
        .map_err(map_pg_err)?;
    if written == 0 {
        return Err(vault_id_taken(&entry.id));
    }
    Ok(())
}

async fn insert_artifact(tx: &Transaction<'_>, art: &ArtifactRecord) -> Result<(), StoreError> {
    let owner = tx
        .query_opt(
            "SELECT instance_id FROM artifacts WHERE artifact_id = $1 FOR UPDATE",
            &[&art.artifact_id],
        )
        .await
        .map_err(map_pg_err)?;
    if owner.is_some_and(|row| row.get::<_, String>(0) != art.instance_id) {
        return Err(artifact_owned_elsewhere(&art.artifact_id));
    }
    if art.bookmark_key.is_some() {
        tx.execute(
            "DELETE FROM artifacts
             WHERE instance_id = $1 AND bookmark_key = $2 AND artifact_id <> $3",
            &[&art.instance_id, &art.bookmark_key, &art.artifact_id],
        )
        .await
        .map_err(map_pg_err)?;
    }
    tx.execute(
        "INSERT INTO artifacts
         (artifact_id, instance_id, turn_id, bookmark_key, content_type, byte_len, sha256, content, created_at_ms, trusted)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
         ON CONFLICT (artifact_id) DO UPDATE SET
            instance_id = EXCLUDED.instance_id, turn_id = EXCLUDED.turn_id,
            bookmark_key = EXCLUDED.bookmark_key, content_type = EXCLUDED.content_type,
            byte_len = EXCLUDED.byte_len, sha256 = EXCLUDED.sha256, content = EXCLUDED.content,
            created_at_ms = EXCLUDED.created_at_ms, trusted = EXCLUDED.trusted",
        &[
            &art.artifact_id,
            &art.instance_id,
            &art.turn_id,
            &art.bookmark_key,
            &art.content_type,
            &(art.byte_len as i64),
            &art.sha256,
            &art.content.as_bytes(),
            &(art.created_at_ms as i64),
            &art.trusted,
        ],
    )
    .await
    .map_err(map_pg_err)?;
    Ok(())
}

async fn insert_trace<C: GenericClient>(client: &C, tr: &TraceRecord) -> Result<(), StoreError> {
    let payload_json = serde_json::to_string(&tr.payload)?;
    client
        .execute(
            "INSERT INTO traces
             (instance_id, turn_id, root_turn_id, step_index, event_type, provider, model,
              tokens_in, tokens_cached, tokens_cache_write, tokens_out, tokens_reasoning,
              cost_microdollars, latency_ms, payload_json, created_at_ms)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)",
            &[
                &tr.instance_id,
                &tr.turn_id,
                &tr.root_turn_id,
                &i64::from(tr.step_index),
                &tr.event_type,
                &tr.provider,
                &tr.model,
                &i64::from(tr.tokens_in),
                &i64::from(tr.tokens_cached),
                &i64::from(tr.tokens_cache_write),
                &i64::from(tr.tokens_out),
                &i64::from(tr.tokens_reasoning),
                &tr.cost_microdollars,
                &(tr.latency_ms as i64),
                &payload_json,
                &(tr.created_at_ms as i64),
            ],
        )
        .await
        .map_err(map_pg_err)?;
    if tr.cost_microdollars > 0 {
        let expired = tr
            .created_at_ms
            .saturating_sub(crate::spend::DAILY_WINDOW_MS);
        client
            .execute(
                "WITH recorded AS (
                     INSERT INTO spend_ledger (key, at_ms, cost_microdollars)
                     SELECT substr(r.instance_id, length(r.template_id) + 2), $2, $3
                     FROM instances r
                     WHERE r.instance_id = COALESCE(
                         (SELECT s.root_id FROM subagents s WHERE s.instance_id = $1 LIMIT 1),
                         $1)
                     ON CONFLICT (key, at_ms) DO UPDATE SET
                         cost_microdollars = spend_ledger.cost_microdollars
                             + EXCLUDED.cost_microdollars
                     RETURNING key
                 )
                 DELETE FROM spend_ledger
                 WHERE key IN (SELECT key FROM recorded) AND at_ms < $4",
                &[
                    &tr.instance_id,
                    &(tr.created_at_ms as i64),
                    &tr.cost_microdollars,
                    &(expired as i64),
                ],
            )
            .await
            .map_err(map_pg_err)?;
    }
    Ok(())
}

async fn verify_active_fence(
    tx: &Transaction<'_>,
    id_str: &str,
    expected_fence: u64,
) -> Result<(u64, u64), StoreError> {
    let row = tx
        .query_opt(
            "SELECT fence, lifecycle, next_event_seq, history_version
             FROM instances WHERE instance_id = $1 FOR UPDATE",
            &[&id_str],
        )
        .await
        .map_err(map_pg_err)?;
    let Some(row) = row else {
        return Err(StoreError::FenceLost {
            instance_id: id_str.to_string(),
            expected: expected_fence,
            observed: 0,
        });
    };
    let observed = u64_of(row.get(0));
    let lifecycle: &str = row.get(1);
    if observed != expected_fence || lifecycle != "active" {
        return Err(StoreError::FenceLost {
            instance_id: id_str.to_string(),
            expected: expected_fence,
            observed,
        });
    }
    Ok((u64_of(row.get(2)), u64_of(row.get(3))))
}

async fn lock_event_log(tx: &Transaction<'_>) -> Result<(), StoreError> {
    tx.execute(
        "SELECT pg_advisory_xact_lock($1, hashtext(current_schema()))",
        &[&EVENT_LOG_LOCK],
    )
    .await
    .map_err(map_pg_err)?;
    Ok(())
}

async fn insert_outbox_events(
    tx: &Transaction<'_>,
    id_str: &str,
    next_event_seq: &mut u64,
    events: &[HostEvent],
    now_ms: u64,
) -> Result<(), StoreError> {
    if events.is_empty() {
        return Ok(());
    }
    lock_event_log(tx).await?;
    let mut seqs = Vec::with_capacity(events.len());
    let mut turn_ids = Vec::with_capacity(events.len());
    let mut jsons = Vec::with_capacity(events.len());
    for ev in events {
        seqs.push(*next_event_seq as i64);
        turn_ids.push(event_turn_id(ev).to_string());
        jsons.push(serde_json::to_string(ev)?);
        *next_event_seq += 1;
    }
    tx.execute(
        "INSERT INTO durable_events (instance_id, event_seq, turn_id, event_json, created_at_ms)
         SELECT $1, s, t, j, $5
         FROM UNNEST($2::bigint[], $3::text[], $4::text[]) WITH ORDINALITY AS e(s, t, j, n)
         ORDER BY n",
        &[&id_str, &seqs, &turn_ids, &jsons, &(now_ms as i64)],
    )
    .await
    .map_err(map_pg_err)?;
    Ok(())
}

async fn insert_frame_rows(
    tx: &Transaction<'_>,
    id_str: &str,
    entries: &[FrameEntry],
    now_ms: u64,
    history_version: &mut u64,
) -> Result<u64, StoreError> {
    let mut max_seq = 0u64;
    let mut rows: BTreeMap<u64, (&str, String, String)> = BTreeMap::new();
    let mut tool_turns: Vec<String> = Vec::new();
    for entry in entries {
        rows.insert(
            entry.seq,
            (
                entry.turn_id.as_str(),
                serde_json::to_string(&entry.kind)?,
                serde_json::to_string(&entry.metadata)?,
            ),
        );
        if matches!(&entry.kind, FrameEntryKind::AssistantToolCalls { .. }) {
            tool_turns.push(entry.turn_id.clone());
        }
        max_seq = max_seq.max(entry.seq);
        *history_version += 1;
    }
    if rows.is_empty() {
        return Ok(max_seq);
    }
    let mut seqs = Vec::with_capacity(rows.len());
    let mut turn_ids = Vec::with_capacity(rows.len());
    let mut kinds = Vec::with_capacity(rows.len());
    let mut metas = Vec::with_capacity(rows.len());
    for (seq, (turn_id, kind, meta)) in rows {
        seqs.push(seq as i64);
        turn_ids.push(turn_id.to_string());
        kinds.push(kind);
        metas.push(meta);
    }
    tx.execute(
        "INSERT INTO frame_entries (instance_id, seq, turn_id, kind_json, metadata_json, created_at_ms)
         SELECT $1, s, t, k, m, $6
         FROM UNNEST($2::bigint[], $3::text[], $4::text[], $5::text[]) AS e(s, t, k, m)
         ON CONFLICT (instance_id, seq) DO UPDATE SET
            turn_id = EXCLUDED.turn_id, kind_json = EXCLUDED.kind_json,
            metadata_json = EXCLUDED.metadata_json, created_at_ms = EXCLUDED.created_at_ms",
        &[&id_str, &seqs, &turn_ids, &kinds, &metas, &(now_ms as i64)],
    )
    .await
    .map_err(map_pg_err)?;
    if !tool_turns.is_empty() {
        tx.execute(
            "UPDATE mailbox SET tool_intent_recorded = 1
             WHERE instance_id = $1 AND turn_id = ANY($2) AND status = 'claimed'",
            &[&id_str, &tool_turns],
        )
        .await
        .map_err(map_pg_err)?;
    }
    let steer_seqs: Vec<i64> = entries
        .iter()
        .filter_map(|e| e.metadata.steer_seq)
        .map(|s| s as i64)
        .collect();
    if !steer_seqs.is_empty() {
        tx.execute(
            "DELETE FROM pending_steers WHERE instance_id = $1 AND seq = ANY($2)",
            &[&id_str, &steer_seqs],
        )
        .await
        .map_err(map_pg_err)?;
    }
    Ok(max_seq)
}

async fn reconcile_queued_tool_intents(
    tx: &Transaction<'_>,
    id_str: &str,
    mut next_event_seq: u64,
) -> Result<(), StoreError> {
    let rows = tx
        .query(
            "SELECT id, turn_id, envelope_json FROM mailbox
             WHERE instance_id = $1 AND status = 'queued' AND tool_intent_recorded = 1
             ORDER BY id ASC
             FOR UPDATE",
            &[&id_str],
        )
        .await
        .map_err(map_pg_err)?;
    let mut events = Vec::new();
    for row in rows {
        let row_id: i64 = row.get(0);
        let turn_id = resolve_mailbox_turn_id(row_id, row.get(1), row.get(2));
        if interrupted_turn_in(tx, id_str, &turn_id).await? != InterruptedTurn::RecoveryRequired {
            continue;
        }
        tx.execute(
            "UPDATE mailbox SET status = 'dead_letter' WHERE id = $1",
            &[&row_id],
        )
        .await
        .map_err(map_pg_err)?;
        events.push(HostEvent::TurnFinished {
            turn_id,
            outcome: interrupted_tool_outcome(),
            cost: None,
        });
    }
    if events.is_empty() {
        return Ok(());
    }
    let now_ms = crate::time::now_epoch_ms();
    insert_outbox_events(tx, id_str, &mut next_event_seq, &events, now_ms).await?;
    tx.execute(
        "UPDATE instances SET next_event_seq = $2 WHERE instance_id = $1",
        &[&id_str, &(next_event_seq as i64)],
    )
    .await
    .map_err(map_pg_err)?;
    Ok(())
}

async fn interrupted_turn_in(
    tx: &Transaction<'_>,
    id_str: &str,
    turn_id: &str,
) -> Result<InterruptedTurn, StoreError> {
    let receipts: Vec<String> = tx
        .query(
            "SELECT call_id FROM tool_receipts WHERE instance_id = $1 AND turn_id = $2",
            &[&id_str, &turn_id],
        )
        .await
        .map_err(map_pg_err)?
        .iter()
        .map(|row| row.get(0))
        .collect();
    let entries = turn_tool_entries(tx, id_str, turn_id).await;
    interrupted_turn_of(id_str, turn_id, entries, &receipts)
}

async fn receipts_in(
    client: &impl GenericClient,
    id_str: &str,
) -> Result<Vec<(ToolReceipt, bool)>, StoreError> {
    client
        .query(
            &format!(
                "SELECT {RECEIPT_COLUMNS}, {RECEIPT_TURN_ENDED} FROM tool_receipts
                 WHERE instance_id = $1 ORDER BY created_at_ms, call_id"
            ),
            &[&id_str],
        )
        .await
        .map_err(map_pg_err)?
        .iter()
        .map(|row| Ok((receipt_from_row(row)?, row.flag(5)?)))
        .collect()
}

async fn drop_read_receipts(
    tx: &Transaction<'_>,
    id_str: &str,
    turn_id: &str,
) -> Result<(), StoreError> {
    let stored: Vec<(String, String)> = tx
        .query(
            "SELECT turn_id, call_id FROM tool_receipts WHERE instance_id = $1",
            &[&id_str],
        )
        .await
        .map_err(map_pg_err)?
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    let entries = turn_tool_entries(tx, id_str, turn_id).await;
    let (turns, calls): (Vec<String>, Vec<String>) =
        read_receipts(id_str, turn_id, entries, stored)?
            .into_iter()
            .unzip();
    tx.execute(
        "DELETE FROM tool_receipts WHERE instance_id = $1
         AND (turn_id, call_id) IN (SELECT * FROM unnest($2::text[], $3::text[]))",
        &[&id_str, &turns, &calls],
    )
    .await
    .map_err(map_pg_err)?;
    Ok(())
}

async fn turn_tool_entries(
    tx: &Transaction<'_>,
    id_str: &str,
    turn_id: &str,
) -> Result<Vec<FrameEntry>, StoreError> {
    let rows = tx
        .query(
            &format!(
                "SELECT seq, turn_id, kind_json, metadata_json FROM frame_entries
                 WHERE instance_id = $1 AND turn_id = $2 AND {TURN_TOOL_ENTRIES_FILTER}
                 ORDER BY seq ASC"
            ),
            &[&id_str, &turn_id],
        )
        .await
        .map_err(map_pg_err)?;
    rows.iter().map(frame_from_row).collect()
}

async fn reconcile_claimed_mailbox_rows(
    tx: &Transaction<'_>,
    id_str: &str,
    next_event_seq: &mut u64,
    now_ms: u64,
    counts_attempt: bool,
) -> Result<(), StoreError> {
    let rows = tx
        .query(
            "SELECT id, turn_id, envelope_json, attempts, max_attempts, tool_intent_recorded
             FROM mailbox
             WHERE instance_id = $1 AND status = 'claimed'
             ORDER BY id ASC
             FOR UPDATE",
            &[&id_str],
        )
        .await
        .map_err(map_pg_err)?;
    for row in rows {
        let row_id: i64 = row.get(0);
        let attempts =
            (row.get::<_, i64>(3).max(0) as u32).saturating_add(u32::from(counts_attempt));
        let max_attempts = row.get::<_, i64>(4).max(1) as u32;
        let tool_intent_recorded = row.get::<_, i64>(5) != 0;
        let turn_id = resolve_mailbox_turn_id(row_id, row.get(1), row.get(2));
        let verdict = if tool_intent_recorded {
            interrupted_turn_in(tx, id_str, &turn_id).await?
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
                "UPDATE mailbox SET status = 'dead_letter', attempts = $2 WHERE id = $1",
                &[&row_id, &i64::from(attempts)],
            )
            .await
            .map_err(map_pg_err)?;
            let ev = HostEvent::TurnFinished {
                turn_id,
                outcome,
                cost: None,
            };
            insert_outbox_events(tx, id_str, next_event_seq, &[ev], now_ms).await?;
        } else {
            tx.execute(
                "UPDATE mailbox SET status = 'queued', attempts = $2 WHERE id = $1",
                &[&row_id, &i64::from(attempts)],
            )
            .await
            .map_err(map_pg_err)?;
        }
    }
    Ok(())
}

async fn hidden_ranges<C: GenericClient>(
    client: &C,
    id_str: &str,
) -> Result<HiddenRanges, StoreError> {
    let rows = client
        .query(
            "SELECT seq, turn_id, kind_json, metadata_json FROM frame_entries
             WHERE instance_id = $1
               AND (kind_json LIKE '{\"Rewind\":%' OR kind_json LIKE '{\"Redo\":%')
             ORDER BY seq ASC",
            &[&id_str],
        )
        .await
        .map_err(map_pg_err)?;
    let markers = rows
        .iter()
        .map(frame_from_row)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(HiddenRanges::from_markers(&markers))
}

async fn hidden_turn_ids<C: GenericClient>(
    client: &C,
    id_str: &str,
) -> Result<HashSet<String>, StoreError> {
    let ranges = hidden_ranges(client, id_str).await?;
    let mut hidden = HashSet::new();
    if ranges.is_empty() {
        return Ok(hidden);
    }
    let rows = client
        .query(
            "SELECT seq, turn_id FROM frame_entries WHERE instance_id = $1",
            &[&id_str],
        )
        .await
        .map_err(map_pg_err)?;
    let mut visible = HashSet::new();
    for row in rows {
        let turn_id: String = row.get(1);
        if ranges.hides_seq(u64_of(row.get(0))) {
            hidden.insert(turn_id);
        } else {
            visible.insert(turn_id);
        }
    }
    hidden.retain(|t| !visible.contains(t));
    Ok(hidden)
}

async fn pending_mailbox_rows<C: GenericClient>(
    client: &C,
    id_str: &str,
) -> Result<u64, StoreError> {
    client
        .query_one(
            "SELECT COUNT(*) FROM mailbox
             WHERE instance_id = $1 AND status IN ('queued', 'claimed')",
            &[&id_str],
        )
        .await
        .map(|row| u64_of(row.get(0)))
        .map_err(map_pg_err)
}

async fn query_last_model_call<C: GenericClient>(
    client: &C,
    id_str: &str,
) -> Result<Option<(String, LastModelCall)>, StoreError> {
    Ok(client
        .query_opt(
            &format!(
                "SELECT root_turn_id, COALESCE(provider, ''), COALESCE(model, ''),
                        GREATEST(created_at_ms - latency_ms, 0)
                 FROM traces
                 WHERE instance_id = $1 AND {SENT_THE_CONVERSATION}
                 ORDER BY id DESC LIMIT 1"
            ),
            &[&id_str],
        )
        .await
        .map_err(map_pg_err)?
        .map(|row| {
            (
                row.get(0),
                LastModelCall {
                    provider: row.get(1),
                    model: row.get(2),
                    started_at_ms: u64_of(row.get(3)),
                },
            )
        }))
}

const USAGE_COLUMNS: &str = "COUNT(*),
     COALESCE(SUM(tokens_in), 0)::bigint,
     COALESCE(SUM(tokens_cached), 0)::bigint,
     COALESCE(SUM(tokens_cache_write), 0)::bigint,
     COALESCE(SUM(tokens_out), 0)::bigint,
     COALESCE(SUM(tokens_reasoning), 0)::bigint,
     COALESCE(AVG(latency_ms), 0)::float8,
     COALESCE(SUM(cost_microdollars), 0)::bigint";

async fn query_instance_metrics<C: GenericClient>(
    client: &C,
    id_str: &str,
    root_turn_id: Option<&str>,
    since_clear: bool,
) -> Result<MetricsSummary, StoreError> {
    let row = client
        .query_one(
            &format!(
                "SELECT {USAGE_COLUMNS} FROM traces
                 WHERE instance_id = $1 AND event_type IN {MODEL_CALL_EVENTS}
                   AND ($2::text IS NULL OR root_turn_id = $2::text)
                   AND (NOT $3::bool OR id > COALESCE(
                        (SELECT MAX(id) FROM traces
                         WHERE instance_id = $1 AND event_type = '{TRACE_CHAT_CLEARED}'), 0))"
            ),
            &[&id_str, &root_turn_id, &since_clear],
        )
        .await
        .map_err(map_pg_err)?;
    Ok(summary_of(usage_group(&row, 0, String::new())?, Vec::new()))
}

const INSPECTION_COLUMNS: &str = "instance_id, template_id, lifecycle, fence, history_version,
     checkpoint_seq, compaction_summary, core_profile_json, suspended_state_json,
     last_active_at_ms, next_event_seq, idle_compaction_due_at_ms,
     idle_compaction_cache_expires_at_ms, permission_mode, model_override, first_event_seq,
     COALESCE((SELECT MIN(event_seq) FROM durable_events
               WHERE durable_events.instance_id = instances.instance_id), next_event_seq)";

async fn start_event_seqs<C: GenericClient>(
    client: &C,
    instance_id: &str,
) -> Result<(), StoreError> {
    let issued: bool = client
        .query_one("SELECT is_called FROM durable_events_cursor_seq", &[])
        .await
        .map_err(map_pg_err)?
        .get(0);
    if !issued {
        return Ok(());
    }
    let skipped: i64 = client
        .query_one("SELECT nextval('durable_events_cursor_seq')", &[])
        .await
        .map_err(map_pg_err)?
        .get(0);
    client
        .execute(
            "UPDATE instances SET next_event_seq = $2, first_event_seq = $2 WHERE instance_id = $1",
            &[&instance_id, &(skipped + 1)],
        )
        .await
        .map_err(map_pg_err)?;
    Ok(())
}

async fn load_inspection_for_row<C: GenericClient>(
    client: &C,
    row: &Row,
) -> Result<InstanceInspection, StoreError> {
    let id_str: String = row.get(0);
    let core_profile: CoreProfile = serde_json::from_str(row.get(7))?;
    let (suspended_interaction, awaiting_judge) = split_judge_wait(row.get(8));
    let counts = client
        .query_one(
            "SELECT COUNT(*) FILTER (WHERE status = 'queued'),
                    COUNT(*) FILTER (WHERE status = 'claimed'),
                    COUNT(*) FILTER (WHERE status = 'dead_letter'),
                    (SELECT COUNT(*) FROM frame_entries WHERE instance_id = $1)
             FROM mailbox WHERE instance_id = $1",
            &[&id_str],
        )
        .await
        .map_err(map_pg_err)?;
    let usage_summary = query_instance_metrics(client, &id_str, None, false).await?;
    let chat_usage = query_instance_metrics(client, &id_str, None, true).await?;
    let last_call = query_last_model_call(client, &id_str).await?;
    let last_turn_usage = match &last_call {
        Some((root, _)) => Some(query_instance_metrics(client, &id_str, Some(root), false).await?),
        None => None,
    };
    Ok(InstanceInspection {
        template_id: row.get(1),
        lifecycle: reported_lifecycle(row.get(2), suspended_interaction.is_some()),
        resident: false,
        fence: u64_of(row.get(3)),
        history_version: u64_of(row.get(4)),
        checkpoint_seq: u64_of(row.get(5)),
        compaction_summary: row.get(6),
        core_profile,
        last_active_at_ms: u64_of(row.get(9)),
        mailbox_queued: u64_of(counts.get(0)),
        mailbox_claimed: u64_of(counts.get(1)),
        mailbox_dead_letter: u64_of(counts.get(2)),
        latest_event_seq: u64_of(row.get(10)).saturating_sub(1),
        first_event_seq: u64_of(row.get(15)),
        oldest_event_seq: u64_of(row.get(16)),
        frame_entry_count: u64_of(counts.get(3)),
        suspended_interaction,
        active_turn: None,
        active_subagents: 0,
        usage_summary,
        chat_usage,
        last_turn_usage,
        last_turn_id: last_call.as_ref().map(|(root, _)| root.clone()),
        idle_compaction_due_at_ms: row.get::<_, Option<i64>>(11).map(|v| v as u64),
        idle_compaction_cache_expires_at_ms: row.get::<_, Option<i64>>(12).map(|v| v as u64),
        last_model_call_at_ms: last_call.as_ref().map(|(_, call)| call.started_at_ms),
        last_model_call: last_call.map(|(_, call)| call),
        prompt_cache_expires_at_ms: None,
        context: None,
        permission_mode: row
            .get::<_, Option<&str>>(13)
            .and_then(parse_permission_mode),
        awaiting_judge,
        model_override: row
            .get::<_, Option<&str>>(14)
            .and_then(parse_model_override),
        model: None,
        instance_id: id_str,
    })
}

async fn lock_instances(tx: &Transaction<'_>, ids: &[String]) -> Result<(), StoreError> {
    let mut sorted: Vec<&String> = ids.iter().collect();
    sorted.sort();
    sorted.dedup();
    let sorted: Vec<String> = sorted.into_iter().cloned().collect();
    tx.query(
        "SELECT 1 FROM instances WHERE instance_id = ANY($1)
         ORDER BY instance_id FOR UPDATE",
        &[&sorted],
    )
    .await
    .map_err(map_pg_err)?;
    Ok(())
}

async fn take_lease_of(
    tx: &Transaction<'_>,
    rows: Vec<Row>,
    now_ms: u64,
) -> Result<Vec<String>, StoreError> {
    let mut reaped = Vec::with_capacity(rows.len());
    for row in rows {
        let id_str: String = row.get(0);
        let suspended = row.get::<_, Option<&str>>(1).is_some();
        let mut next_event_seq = row.get::<_, i64>(2).max(1) as u64;
        let target = if suspended { "suspended" } else { "hibernated" };
        if !suspended {
            reconcile_claimed_mailbox_rows(tx, &id_str, &mut next_event_seq, now_ms, true).await?;
        }
        tx.execute(
            "UPDATE instances
             SET lifecycle = $2, fence = fence + 1, owner_boot_id = NULL,
                 lease_expires_at_ms = NULL, next_event_seq = $3, updated_at_ms = $4
             WHERE instance_id = $1",
            &[&id_str, &target, &(next_event_seq as i64), &(now_ms as i64)],
        )
        .await
        .map_err(map_pg_err)?;
        reaped.push(id_str);
    }
    Ok(reaped)
}

fn lease_extension_sql(lease_param: usize, renew_below_param: usize) -> String {
    format!(
        "lease_expires_at_ms = CASE
             WHEN lease_expires_at_ms IS NULL OR lease_expires_at_ms < ${renew_below_param}
                  OR lease_expires_at_ms > ${lease_param}
             THEN ${lease_param} ELSE lease_expires_at_ms END"
    )
}

fn lease_bounds(lease_ms: u64, now_ms: u64) -> (i64, i64) {
    (
        now_ms.saturating_add(lease_ms) as i64,
        now_ms.saturating_add(lease_ms - lease_ms / 3) as i64,
    )
}

#[async_trait]
impl BorrilStore for PostgresStore {
    async fn claim_and_hydrate(
        &self,
        instance_id: &InstanceId,
        owner_boot_id: &str,
        lease_ms: u64,
        now_ms: u64,
    ) -> Result<HydratedInstance, StoreError> {
        instance_id.validate().map_err(StoreError::InvalidId)?;
        let id_str = instance_id.canonical();
        let now = now_ms as i64;
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        let inserted = tx
            .execute(
                "INSERT INTO instances
                 (instance_id, template_id, lifecycle, fence, last_active_at_ms, updated_at_ms)
                 VALUES ($1, $2, 'hibernated', 0, $3, $3)
                 ON CONFLICT (instance_id) DO NOTHING",
                &[&id_str, &instance_id.template_id, &now],
            )
            .await
            .map_err(map_pg_err)?;
        if inserted > 0 {
            start_event_seqs(&tx, &id_str).await?;
        }
        let prev = tx
            .query_one(
                "SELECT lifecycle, lease_expires_at_ms, suspended_state_json IS NOT NULL, next_event_seq
                 FROM instances WHERE instance_id = $1 FOR UPDATE",
                &[&id_str],
            )
            .await
            .map_err(map_pg_err)?;
        let prev_lifecycle: &str = prev.get(0);
        let prev_lease: Option<i64> = prev.get(1);
        let taking_over_expired_lease =
            prev_lifecycle == "active" && prev_lease.is_none_or(|exp| exp < now);
        let mut next_event_seq = prev.get::<_, i64>(3).max(1) as u64;
        if taking_over_expired_lease && !prev.get::<_, bool>(2) {
            reconcile_claimed_mailbox_rows(&tx, &id_str, &mut next_event_seq, now_ms, true).await?;
        }
        let updated = tx
            .execute(
                "UPDATE instances
                 SET lifecycle = 'active', fence = fence + 1, owner_boot_id = $2,
                     lease_expires_at_ms = $3, next_event_seq = $5, updated_at_ms = $4
                 WHERE instance_id = $1
                   AND lifecycle <> 'deleting'
                   AND (lifecycle IN ('hibernated', 'suspended')
                        OR lease_expires_at_ms IS NULL OR lease_expires_at_ms < $4)",
                &[
                    &id_str,
                    &owner_boot_id,
                    &(now_ms.saturating_add(lease_ms) as i64),
                    &now,
                    &(next_event_seq as i64),
                ],
            )
            .await
            .map_err(map_pg_err)?;
        if updated == 0 {
            return Err(StoreError::AlreadyLeased {
                instance_id: id_str,
            });
        }
        let row = tx
            .query_one(
                "SELECT template_id, fence, history_version, checkpoint_seq, compaction_summary,
                        host_truth_baseline, core_profile_json, suspended_state_json,
                        core_profile_baseline_json, thinking_floor_seq,
                        timezone, last_message_at_ms, permission_mode, model_override
                 FROM instances WHERE instance_id = $1",
                &[&id_str],
            )
            .await
            .map_err(map_pg_err)?;
        let checkpoint_seq: i64 = row.get(3);
        let frames = tx
            .query(
                "SELECT seq, turn_id, kind_json, metadata_json FROM frame_entries
                 WHERE instance_id = $1 AND seq >= $2 ORDER BY seq ASC",
                &[&id_str, &checkpoint_seq],
            )
            .await
            .map_err(map_pg_err)?;
        let last_model_call = query_last_model_call(&tx, &id_str)
            .await?
            .map(|(_, call)| call);
        let frame_entries = frames
            .iter()
            .map(frame_from_row)
            .collect::<Result<Vec<_>, _>>()?;
        let receipts = receipts_in(&tx, &id_str).await?;
        let hydrated = HydratedInstance {
            instance_id: instance_id.clone(),
            template_id: row.get(0),
            fence: u64_of(row.get(1)),
            history_version: u64_of(row.get(2)),
            checkpoint_seq: u64_of(checkpoint_seq),
            compaction_summary: row.get(4),
            host_truth_baseline: serde_json::from_str(row.get(5))?,
            core_profile: serde_json::from_str(row.get(6))?,
            suspended: row
                .get::<_, Option<&str>>(7)
                .map(serde_json::from_str)
                .transpose()?,
            core_profile_baseline: row
                .get::<_, Option<&str>>(8)
                .map(serde_json::from_str)
                .transpose()?,
            thinking_floor_seq: u64_of(row.get(9)),
            last_model_call,
            timezone: row.get(10),
            last_message_at_ms: row.get::<_, Option<i64>>(11).map(u64_of),
            permission_mode: row
                .get::<_, Option<&str>>(12)
                .and_then(parse_permission_mode),
            model_override: row
                .get::<_, Option<&str>>(13)
                .and_then(parse_model_override),
            frame_entries,
            receipts,
        };
        self.pool.commit(tx).await?;
        Ok(hydrated)
    }

    async fn renew_lease_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        new_lease_expires_at_ms: u64,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        let id_str = instance_id.canonical();
        let (lease, renew_below) =
            lease_bounds(new_lease_expires_at_ms.saturating_sub(now_ms), now_ms);
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        verify_active_fence(&tx, &id_str, expected_fence).await?;
        tx.execute(
            &format!(
                "UPDATE instances SET {}, updated_at_ms = $3
                 WHERE instance_id = $1 AND fence = $4 AND lifecycle = 'active'
                   AND (lease_expires_at_ms IS NULL OR lease_expires_at_ms < $5
                        OR lease_expires_at_ms > $2)",
                lease_extension_sql(2, 5)
            ),
            &[
                &id_str,
                &lease,
                &(now_ms as i64),
                &(expected_fence as i64),
                &renew_below,
            ],
        )
        .await
        .map_err(map_pg_err)?;
        self.pool.commit(tx).await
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
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        let (next_event_seq, _) = verify_active_fence(&tx, &id_str, expected_fence).await?;
        reconcile_queued_tool_intents(&tx, &id_str, next_event_seq).await?;
        let claimed = tx
            .query_opt(
                "UPDATE mailbox
                 SET status = 'claimed', turn_started_at_ms = COALESCE(turn_started_at_ms, $2)
                 WHERE id = (SELECT id FROM mailbox
                             WHERE instance_id = $1 AND status = 'queued'
                             ORDER BY id ASC LIMIT 1)
                 RETURNING id, envelope_json, attempts, max_attempts, turn_started_at_ms",
                &[&id_str, &(crate::time::now_epoch_ms() as i64)],
            )
            .await
            .map_err(map_pg_err)?;
        self.pool.commit(tx).await?;
        let Some(row) = claimed else {
            return Ok(None);
        };
        Ok(Some(QueuedMailboxItem {
            row_id: row.get(0),
            envelope: serde_json::from_str(row.get(1))?,
            attempts: u64_of(row.get(2)) as u32,
            max_attempts: u64_of(row.get(3)) as u32,
            turn_started_at_ms: Some(u64_of(row.get(4))),
        }))
    }

    async fn set_mailbox_status_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        row_id: i64,
        status: &str,
    ) -> Result<(), StoreError> {
        let id_str = instance_id.canonical();
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        verify_active_fence(&tx, &id_str, expected_fence).await?;
        tx.execute(
            "UPDATE mailbox SET status = $2 WHERE id = $1 AND instance_id = $3",
            &[&row_id, &status, &id_str],
        )
        .await
        .map_err(map_pg_err)?;
        self.pool.commit(tx).await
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
        let baseline_json = host_truth_baseline.map(serde_json::to_string).transpose()?;
        let last_message_at_ms = entries
            .iter()
            .filter(|e| matches!(e.kind, FrameEntryKind::UserInput { .. }))
            .filter_map(|e| e.metadata.timestamp_ms)
            .max()
            .map(|v| v as i64);
        let (lease, renew_below) = lease_bounds(lease_ms, now_ms);
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        let (mut next_event_seq, mut history_version) =
            verify_active_fence(&tx, &id_str, expected_fence).await?;
        let max_seq =
            insert_frame_rows(&tx, &id_str, entries, now_ms, &mut history_version).await?;
        insert_outbox_events(&tx, &id_str, &mut next_event_seq, events, now_ms).await?;
        tx.execute(
            &format!(
                "WITH receipts AS (
                     DELETE FROM tool_receipts WHERE instance_id = $1 AND call_id = ANY($11))
                 UPDATE instances
                 SET next_frame_seq = GREATEST(next_frame_seq, $2),
                     next_event_seq = $3,
                     history_version = $4,
                     host_truth_baseline = CASE
                         WHEN $5::text IS NULL OR host_truth_baseline = $5::text
                         THEN host_truth_baseline ELSE $5::text END,
                     last_active_at_ms = $6,
                     updated_at_ms = $6,
                     last_message_at_ms = CASE WHEN $8::bigint IS NULL THEN last_message_at_ms
                         ELSE GREATEST(COALESCE(last_message_at_ms, 0), $8::bigint) END,
                     {}
                 WHERE instance_id = $1 AND fence = $7 AND lifecycle = 'active'",
                lease_extension_sql(9, 10)
            ),
            &[
                &id_str,
                &((max_seq + 1) as i64),
                &(next_event_seq as i64),
                &(history_version as i64),
                &baseline_json,
                &(now_ms as i64),
                &(expected_fence as i64),
                &last_message_at_ms,
                &lease,
                &renew_below,
                &answered_calls(entries),
            ],
        )
        .await
        .map_err(map_pg_err)?;
        self.pool.commit(tx).await
    }

    async fn pending_mailbox_count(&self, instance_id: &InstanceId) -> Result<u64, StoreError> {
        let client = self.pool.get().await?;
        pending_mailbox_rows(&*client, &instance_id.canonical()).await
    }

    async fn remove_queued_turn(
        &self,
        instance_id: &InstanceId,
        turn_id: &str,
    ) -> Result<bool, StoreError> {
        let client = self.pool.get().await?;
        let removed = client
            .execute(
                "DELETE FROM mailbox
                 WHERE instance_id = $1 AND turn_id = $2 AND status = 'queued'",
                &[&instance_id.canonical(), &turn_id],
            )
            .await
            .map_err(map_pg_err)?;
        Ok(removed > 0)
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
        let dispatch = dispatch
            .map(|env| serde_json::to_string(env).map(|json| (env.turn_id.clone(), json)))
            .transpose()?;
        let max_attempts = i64::from(self.default_max_attempts.max(1));
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        let (mut next_event_seq, mut history_version) =
            verify_active_fence(&tx, &id_str, expected_fence).await?;
        let pending = pending_mailbox_rows(&tx, &id_str).await?;
        if pending > 0 {
            return Err(StoreError::MailboxBusy {
                instance_id: id_str,
                pending,
            });
        }
        let max_seq =
            insert_frame_rows(&tx, &id_str, entries, now_ms, &mut history_version).await?;
        insert_outbox_events(
            &tx,
            &id_str,
            &mut next_event_seq,
            std::slice::from_ref(event),
            now_ms,
        )
        .await?;
        if let Some((turn_id, env_json)) = &dispatch {
            tx.execute(
                "INSERT INTO mailbox
                 (instance_id, turn_id, idempotency_key, envelope_json, status, attempts, max_attempts, created_at_ms)
                 VALUES ($1, $2, NULL, $3, 'queued', 0, $4, $5)",
                &[&id_str, turn_id, env_json, &max_attempts, &(now_ms as i64)],
            )
            .await
            .map_err(map_pg_err)?;
        }
        tx.execute(
            "UPDATE instances
             SET next_frame_seq = GREATEST(next_frame_seq, $2),
                 next_event_seq = $3,
                 history_version = $4,
                 last_message_at_ms = $5,
                 lease_expires_at_ms = $6,
                 last_active_at_ms = $7,
                 updated_at_ms = $7
             WHERE instance_id = $1 AND fence = $8 AND lifecycle = 'active'",
            &[
                &id_str,
                &((max_seq + 1) as i64),
                &(next_event_seq as i64),
                &(history_version as i64),
                &last_message_at_ms.map(|v| v as i64),
                &(now_ms.saturating_add(lease_ms) as i64),
                &(now_ms as i64),
                &(expected_fence as i64),
            ],
        )
        .await
        .map_err(map_pg_err)?;
        self.pool.commit(tx).await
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
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        let (mut next_event_seq, _) = verify_active_fence(&tx, &id_str, expected_fence).await?;
        insert_outbox_events(&tx, &id_str, &mut next_event_seq, events, now_ms).await?;
        tx.execute(
            "UPDATE instances
             SET lifecycle = 'suspended', fence = fence + 1, owner_boot_id = NULL,
                 lease_expires_at_ms = NULL, suspended_state_json = $2,
                 next_event_seq = $3, updated_at_ms = $4
             WHERE instance_id = $1 AND fence = $5 AND lifecycle = 'active'",
            &[
                &id_str,
                &snap_json,
                &(next_event_seq as i64),
                &(now_ms as i64),
                &(expected_fence as i64),
            ],
        )
        .await
        .map_err(map_pg_err)?;
        record_subagent_outcome(
            &tx,
            &id_str,
            &TurnOutcome::Suspended {
                interaction: snapshot.interaction.clone(),
                usage: TokenUsage::default(),
            },
            now_ms,
        )
        .await?;
        self.pool.commit(tx).await
    }

    async fn clear_suspension_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        events: &[HostEvent],
        now_ms: u64,
    ) -> Result<(), StoreError> {
        let id_str = instance_id.canonical();
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        let (mut next_event_seq, _) = verify_active_fence(&tx, &id_str, expected_fence).await?;
        if !events.is_empty() {
            insert_outbox_events(&tx, &id_str, &mut next_event_seq, events, now_ms).await?;
            tx.execute(
                "UPDATE instances SET next_event_seq = $2 WHERE instance_id = $1",
                &[&id_str, &(next_event_seq as i64)],
            )
            .await
            .map_err(map_pg_err)?;
        }
        tx.execute(
            "UPDATE instances SET suspended_state_json = NULL, updated_at_ms = $2
             WHERE instance_id = $1 AND fence = $3 AND lifecycle = 'active'",
            &[&id_str, &(now_ms as i64), &(expected_fence as i64)],
        )
        .await
        .map_err(map_pg_err)?;
        tx.execute(
            "UPDATE subagents SET status = 'running', updated_at_ms = $2
             WHERE instance_id = $1 AND status = 'waiting'",
            &[&id_str, &(now_ms as i64)],
        )
        .await
        .map_err(map_pg_err)?;
        self.pool.commit(tx).await
    }

    async fn append_durable_event_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        event: &HostEvent,
        now_ms: u64,
    ) -> Result<u64, StoreError> {
        let id_str = instance_id.canonical();
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        let (mut next_event_seq, _) = verify_active_fence(&tx, &id_str, expected_fence).await?;
        let assigned = next_event_seq;
        insert_outbox_events(
            &tx,
            &id_str,
            &mut next_event_seq,
            std::slice::from_ref(event),
            now_ms,
        )
        .await?;
        tx.execute(
            "UPDATE instances SET next_event_seq = $2 WHERE instance_id = $1",
            &[&id_str, &(next_event_seq as i64)],
        )
        .await
        .map_err(map_pg_err)?;
        self.pool.commit(tx).await?;
        Ok(assigned)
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
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        verify_active_fence(&tx, &id_str, expected_fence).await?;
        tx.execute(
            "UPDATE instances SET suspended_state_json = $2, updated_at_ms = $3
             WHERE instance_id = $1 AND fence = $4 AND lifecycle = 'active'",
            &[
                &id_str,
                &snap_json,
                &(now_ms as i64),
                &(expected_fence as i64),
            ],
        )
        .await
        .map_err(map_pg_err)?;
        self.pool.commit(tx).await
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
        let profile_json = serde_json::to_string(core_profile)?;
        let baseline_json = core_profile_baseline
            .map(serde_json::to_string)
            .transpose()?;
        let (lease, renew_below) = lease_bounds(lease_ms, now_ms);
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        let (mut next_event_seq, _) = verify_active_fence(&tx, &id_str, expected_fence).await?;
        let ev = HostEvent::TurnFinished {
            turn_id: turn_id.to_string(),
            outcome: outcome.clone(),
            cost: Some(*cost),
        };
        insert_outbox_events(&tx, &id_str, &mut next_event_seq, &[ev], now_ms).await?;
        record_subagent_outcome(&tx, &id_str, outcome, now_ms).await?;
        let mb_status = match outcome {
            TurnOutcome::Completed { .. } => "done",
            _ => "failed",
        };
        tx.execute(
            "UPDATE mailbox SET status = $3
             WHERE instance_id = $1 AND turn_id = $2 AND status = 'claimed'",
            &[&id_str, &turn_id, &mb_status],
        )
        .await
        .map_err(map_pg_err)?;
        let committed = tx
            .query_one(
                &format!(
                    "UPDATE instances
                 SET core_profile_json = CASE WHEN core_profile_json = $2
                         THEN core_profile_json ELSE $2 END,
                     core_profile_baseline_json = CASE
                         WHEN $6::text IS NULL OR core_profile_baseline_json = $6::text
                         THEN core_profile_baseline_json ELSE $6::text END,
                     suspended_state_json = NULL,
                     next_event_seq = $3,
                     last_active_at_ms = $4,
                     updated_at_ms = $4,
                     {}
                 WHERE instance_id = $1 AND fence = $5 AND lifecycle = 'active'
                 RETURNING EXISTS (SELECT 1 FROM tool_receipts WHERE instance_id = $1)",
                    lease_extension_sql(7, 8)
                ),
                &[
                    &id_str,
                    &profile_json,
                    &(next_event_seq as i64),
                    &(now_ms as i64),
                    &(expected_fence as i64),
                    &baseline_json,
                    &lease,
                    &renew_below,
                ],
            )
            .await
            .map_err(map_pg_err)?;
        if committed.get(0) {
            drop_read_receipts(&tx, &id_str, turn_id).await?;
        }
        self.pool.commit(tx).await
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
        let profile_baseline_json = serde_json::to_string(core_profile_baseline)?;
        let host_truth_json = serde_json::to_string(host_truth_baseline)?;
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        verify_active_fence(&tx, &id_str, expected_fence).await?;
        tx.execute(
            "UPDATE instances
             SET checkpoint_seq = $2, compaction_summary = NULLIF($3::text, ''),
                 core_profile_baseline_json = $6, host_truth_baseline = $7,
                 thinking_floor_seq = $8, updated_at_ms = $4
             WHERE instance_id = $1 AND fence = $5 AND lifecycle = 'active'",
            &[
                &id_str,
                &(new_checkpoint_seq as i64),
                &without_nul(summary).as_ref(),
                &(now_ms as i64),
                &(expected_fence as i64),
                &profile_baseline_json,
                &host_truth_json,
                &(thinking_floor_seq as i64),
            ],
        )
        .await
        .map_err(map_pg_err)?;
        self.pool.commit(tx).await
    }

    async fn release_lease_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        target_lifecycle: &str,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        let id_str = instance_id.canonical();
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        verify_active_fence(&tx, &id_str, expected_fence).await?;
        tx.execute(
            "UPDATE instances
             SET lifecycle = $2, fence = fence + 1, owner_boot_id = NULL,
                 lease_expires_at_ms = NULL, updated_at_ms = $3
             WHERE instance_id = $1 AND fence = $4 AND lifecycle = 'active'",
            &[
                &id_str,
                &target_lifecycle,
                &(now_ms as i64),
                &(expected_fence as i64),
            ],
        )
        .await
        .map_err(map_pg_err)?;
        if target_lifecycle == "hibernated" {
            tx.execute(
                "UPDATE mailbox SET status = 'queued'
                 WHERE instance_id = $1 AND status = 'claimed'",
                &[&id_str],
            )
            .await
            .map_err(map_pg_err)?;
        }
        self.pool.commit(tx).await
    }

    async fn events_since(
        &self,
        instance_id: &InstanceId,
        after_seq: u64,
        limit: usize,
    ) -> Result<Vec<DurableEventRecord>, StoreError> {
        let id_str = instance_id.canonical();
        let client = self.pool.get().await?;
        let rows = client
            .query(
                "SELECT event_seq, turn_id, event_json, created_at_ms FROM durable_events
                 WHERE instance_id = $1 AND event_seq > $2
                 ORDER BY event_seq ASC LIMIT $3",
                &[&id_str, &(after_seq as i64), &(limit as i64)],
            )
            .await
            .map_err(map_pg_err)?;
        rows.iter()
            .map(|row| {
                Ok(DurableEventRecord {
                    instance_id: id_str.clone(),
                    event_seq: u64_of(row.get(0)),
                    turn_id: row.get(1),
                    event: serde_json::from_str(row.get(2))?,
                    created_at_ms: u64_of(row.get(3)),
                })
            })
            .collect()
    }

    async fn interaction_answer(
        &self,
        instance_id: &InstanceId,
        interaction_id: &str,
    ) -> Result<Option<DurableEventRecord>, StoreError> {
        let id_str = instance_id.canonical();
        let client = self.pool.get().await?;
        let row = client
            .query_opt(
                "SELECT event_seq, turn_id, event_json, created_at_ms FROM durable_events
                 WHERE instance_id = $1
                   AND substr(event_json, 1, 23) = '{\"InteractionAnswered\":'
                   AND ((event_json::jsonb) #>> '{InteractionAnswered,interaction_id}') = $2
                 ORDER BY event_seq DESC LIMIT 1",
                &[&id_str, &interaction_id],
            )
            .await
            .map_err(map_pg_err)?;
        row.map(|row| {
            Ok(DurableEventRecord {
                instance_id: id_str.clone(),
                event_seq: u64_of(row.get(0)),
                turn_id: row.get(1),
                event: serde_json::from_str(row.get(2))?,
                created_at_ms: u64_of(row.get(3)),
            })
        })
        .transpose()
    }

    async fn suspended_turn_id(
        &self,
        instance_id: &InstanceId,
        interaction_id: &str,
    ) -> Result<Option<String>, StoreError> {
        let client = self.pool.get().await?;
        let row = client
            .query_opt(
                "SELECT suspended_state_json FROM instances WHERE instance_id = $1",
                &[&instance_id.canonical()],
            )
            .await
            .map_err(map_pg_err)?;
        Ok(row.and_then(|row| waiting_turn_id(row.get(0), interaction_id)))
    }

    async fn reap_orphaned_leases(
        &self,
        current_boot_id: &str,
        now_ms: u64,
        exclusive: bool,
        limit: usize,
    ) -> Result<Vec<String>, StoreError> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        let rows = tx
            .query(
                "SELECT instance_id, suspended_state_json, next_event_seq FROM instances
                 WHERE lifecycle = 'active'
                   AND ($3 OR lease_expires_at_ms IS NULL OR lease_expires_at_ms < $1)
                   AND (owner_boot_id IS NULL OR owner_boot_id <> $2)
                 ORDER BY instance_id
                 LIMIT $4
                 FOR UPDATE",
                &[&(now_ms as i64), &current_boot_id, &exclusive, &limit],
            )
            .await
            .map_err(map_pg_err)?;
        let reaped = take_lease_of(&tx, rows, now_ms).await?;
        self.pool.commit(tx).await?;
        Ok(reaped)
    }

    async fn list_own_leases_page(
        &self,
        boot_id: &str,
        now_ms: u64,
        limit: usize,
        after_instance: Option<&InstanceId>,
    ) -> Result<Vec<(InstanceId, u64)>, StoreError> {
        let limit = limit.clamp(1, 1000) as i64;
        let after = after_instance
            .map(InstanceId::canonical)
            .unwrap_or_default();
        let client = self.pool.get().await?;
        let rows = client
            .query(
                "SELECT instance_id, fence FROM instances i
                 WHERE lifecycle = 'active' AND owner_boot_id = $1 AND instance_id > $2
                   AND strpos(instance_id, ':') > 0
                   AND (lease_expires_at_ms IS NULL OR lease_expires_at_ms < $3
                        OR EXISTS (SELECT 1 FROM mailbox m
                                   WHERE m.instance_id = i.instance_id
                                     AND m.status = 'queued'))
                 ORDER BY instance_id LIMIT $4",
                &[&boot_id, &after, &(now_ms as i64), &limit],
            )
            .await
            .map_err(map_pg_err)?;
        Ok(parse_leases(
            rows.iter()
                .map(|row| (row.get(0), u64_of(row.get(1))))
                .collect(),
        ))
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
        let client = self.pool.get().await?;
        let rows = client
            .query(
                "SELECT DISTINCT m.instance_id
                 FROM mailbox m LEFT JOIN instances i ON i.instance_id = m.instance_id
                 WHERE m.status = 'queued' AND m.instance_id > $1
                   AND strpos(m.instance_id, ':') > 0
                   AND (i.instance_id IS NULL OR i.lifecycle = 'hibernated')
                 ORDER BY m.instance_id LIMIT $2",
                &[&after, &limit],
            )
            .await
            .map_err(map_pg_err)?;
        Ok(parse_instance_ids(
            rows.iter().map(|row| row.get(0)).collect(),
        ))
    }

    async fn checkpoint_wal(&self) -> Result<(), StoreError> {
        Ok(())
    }

    async fn vault_insert(&self, entry: &VaultEntry) -> Result<(), StoreError> {
        let client = self.pool.get().await?;
        insert_vault_entry(&*client, entry).await
    }

    async fn vault_insert_for_turn(
        &self,
        instance_id: &InstanceId,
        entry: &VaultEntry,
    ) -> Result<bool, StoreError> {
        let id_str = instance_id.canonical();
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        if !erasure::turn_alive(&tx, &id_str, &entry.source_turn_id).await?
            || hidden_turn_ids(&tx, &id_str)
                .await?
                .contains(&entry.source_turn_id)
        {
            return Ok(false);
        }
        insert_vault_entry(&tx, entry).await?;
        self.pool.commit(tx).await?;
        Ok(true)
    }

    async fn vault_recall(
        &self,
        namespace: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<VaultEntry>, StoreError> {
        let search: String = without_nul(query)
            .split_whitespace()
            .map(|w| w.replace('"', ""))
            .filter(|w| !w.is_empty())
            .map(|w| format!("\"{w}\""))
            .collect::<Vec<_>>()
            .join(" or ");
        if search.is_empty() {
            return Ok(Vec::new());
        }
        let client = self.pool.get().await?;
        let hidden = match namespace.strip_prefix("vault:") {
            Some(instance) => hidden_turn_ids(&*client, instance).await?,
            None => HashSet::new(),
        };
        let fetch: Option<i64> = hidden.is_empty().then_some(limit as i64);
        let rows = client
            .query(
                "SELECT v.id, v.namespace, v.category, v.content, v.source_turn_id,
                        v.confidence, v.citation_count, v.last_cited_at_ms, v.created_at_ms
                 FROM vault_entries v, websearch_to_tsquery('borril_fts', $2) q
                 WHERE v.namespace = $1 AND v.fts @@ q
                 ORDER BY ts_rank(v.fts, q) + v.citation_count * 0.5 DESC, v.created_at_ms DESC, v.id
                 LIMIT $3",
                &[&namespace, &search, &fetch],
            )
            .await
            .map_err(map_pg_err)?;
        rows.iter()
            .map(vault_from_row)
            .filter(|entry| {
                entry
                    .as_ref()
                    .map_or(true, |entry| !hidden.contains(&entry.source_turn_id))
            })
            .take(limit)
            .collect()
    }

    async fn vault_record_citation(&self, entry_id: &str, now_ms: u64) -> Result<(), StoreError> {
        let client = self.pool.get().await?;
        client
            .execute(
                "UPDATE vault_entries
                 SET citation_count = citation_count + 1, last_cited_at_ms = $2
                 WHERE id = $1",
                &[&entry_id, &(now_ms as i64)],
            )
            .await
            .map_err(map_pg_err)?;
        Ok(())
    }

    async fn store_artifact(&self, artifact: &ArtifactRecord) -> Result<(), StoreError> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        insert_artifact(&tx, artifact).await?;
        self.pool.commit(tx).await
    }

    async fn store_turn_artifact(&self, artifact: &ArtifactRecord) -> Result<bool, StoreError> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        if !erasure::turn_alive(&tx, &artifact.instance_id, &artifact.turn_id).await? {
            return Ok(false);
        }
        insert_artifact(&tx, artifact).await?;
        self.pool.commit(tx).await?;
        Ok(true)
    }

    async fn load_artifact(&self, artifact_id: &str) -> Result<Option<ArtifactRecord>, StoreError> {
        let client = self.pool.get().await?;
        client
            .query_opt(
                "SELECT artifact_id, instance_id, turn_id, bookmark_key, content_type, byte_len,
                        sha256, content, created_at_ms, trusted
                 FROM artifacts WHERE artifact_id = $1",
                &[&artifact_id],
            )
            .await
            .map_err(map_pg_err)?
            .as_ref()
            .map(artifact_from_row)
            .transpose()
    }

    async fn list_artifacts(
        &self,
        instance_id: &InstanceId,
        turn_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ArtifactSummary>, StoreError> {
        let id_str = instance_id.canonical();
        let lim = limit.clamp(1, 500) as i64;
        let client = self.pool.get().await?;
        let rows = client
            .query(
                "SELECT artifact_id, instance_id, turn_id, bookmark_key, content_type, byte_len,
                        sha256, created_at_ms
                 FROM artifacts
                 WHERE instance_id = $1 AND ($2::text IS NULL OR turn_id = $2::text)
                 ORDER BY created_at_ms DESC LIMIT $3",
                &[&id_str, &turn_id, &lim],
            )
            .await
            .map_err(map_pg_err)?;
        rows.iter().map(artifact_summary_from_row).collect()
    }

    async fn append_trace(&self, trace: &TraceRecord) -> Result<(), StoreError> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        insert_trace(&tx, trace).await?;
        self.pool.commit(tx).await
    }

    async fn append_turn_trace(&self, trace: &TraceRecord) -> Result<bool, StoreError> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        if !erasure::turn_alive(&tx, &trace.instance_id, &trace.turn_id).await? {
            return Ok(false);
        }
        insert_trace(&tx, trace).await?;
        self.pool.commit(tx).await?;
        Ok(true)
    }

    async fn append_instance_trace(&self, trace: &TraceRecord) -> Result<bool, StoreError> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        if !erasure::instance_alive(&tx, &trace.instance_id).await? {
            return Ok(false);
        }
        insert_trace(&tx, trace).await?;
        self.pool.commit(tx).await?;
        Ok(true)
    }

    async fn query_traces(&self, query: &TraceQuery) -> Result<Vec<TraceRecord>, StoreError> {
        let lim = if query.limit == 0 {
            100
        } else {
            query.limit.min(500)
        } as i64;
        let mut sql = format!("SELECT {TRACE_COLUMNS} FROM traces WHERE TRUE");
        let mut vals: Vec<BoxedParam> = Vec::new();
        let mut push = |sql: &mut String, cond: &str, value: BoxedParam| {
            vals.push(value);
            sql.push_str(&format!(" AND {cond} ${}", vals.len()));
        };
        if let Some(v) = &query.instance_id {
            push(&mut sql, "instance_id =", Box::new(v.clone()));
        }
        if let Some(v) = &query.root_turn_id {
            push(&mut sql, "root_turn_id =", Box::new(v.clone()));
        }
        if let Some(v) = &query.turn_id {
            push(&mut sql, "turn_id =", Box::new(v.clone()));
        }
        if let Some(v) = &query.event_type {
            push(&mut sql, "event_type =", Box::new(v.clone()));
        }
        if let Some(v) = query.since_ms {
            push(&mut sql, "created_at_ms >=", Box::new(v as i64));
        }
        if let Some(v) = query.until_ms {
            push(&mut sql, "created_at_ms <=", Box::new(v as i64));
        }
        if let Some(v) = query.after_id {
            push(&mut sql, "id >", Box::new(v));
        }
        vals.push(Box::new(lim));
        sql.push_str(&format!(" ORDER BY id ASC LIMIT ${}", vals.len()));
        let client = self.pool.get().await?;
        let rows = client
            .query(&sql, &params(&vals))
            .await
            .map_err(map_pg_err)?;
        rows.iter().map(trace_from_row).collect()
    }

    async fn metrics_summary(&self, query: &MetricsQuery) -> Result<MetricsSummary, StoreError> {
        let mut where_clause = format!("WHERE event_type IN {MODEL_CALL_EVENTS}");
        let mut vals: Vec<BoxedParam> = Vec::new();
        if let Some(v) = &query.instance_id {
            vals.push(Box::new(v.clone()));
            where_clause.push_str(&format!(" AND instance_id = ${}", vals.len()));
        }
        if let Some(v) = &query.template_id {
            vals.push(Box::new(v.clone()));
            where_clause.push_str(&format!(
                " AND starts_with(instance_id, ${}::text || ':')",
                vals.len()
            ));
        }
        if let Some(v) = &query.root_turn_id {
            vals.push(Box::new(v.clone()));
            where_clause.push_str(&format!(" AND root_turn_id = ${}", vals.len()));
        }
        if let Some(v) = query.since_ms {
            vals.push(Box::new(v as i64));
            where_clause.push_str(&format!(" AND created_at_ms >= ${}", vals.len()));
        }
        if let Some(v) = query.until_ms {
            vals.push(Box::new(v as i64));
            where_clause.push_str(&format!(" AND created_at_ms <= ${}", vals.len()));
        }
        let client = self.pool.get().await?;
        let totals = client
            .query_one(
                &format!("SELECT {USAGE_COLUMNS} FROM traces {where_clause}"),
                &params(&vals),
            )
            .await
            .map_err(map_pg_err)?;
        let group_col = match query.group_by.as_deref() {
            Some("model") => Some("COALESCE(model, 'unknown')"),
            Some("provider") => Some("COALESCE(provider, 'unknown')"),
            Some("instance") => Some("instance_id"),
            _ => None,
        };
        let mut groups = Vec::new();
        if let Some(group_col) = group_col {
            let rows = client
                .query(
                    &format!(
                        "SELECT {group_col}::text AS grp, {USAGE_COLUMNS}
                         FROM traces {where_clause}
                         GROUP BY 1
                         ORDER BY SUM(cost_microdollars) DESC, COUNT(*) DESC"
                    ),
                    &params(&vals),
                )
                .await
                .map_err(map_pg_err)?;
            groups = rows
                .iter()
                .map(|row| usage_group(row, 1, row.get(0)))
                .collect::<Result<_, _>>()?;
        }
        Ok(summary_of(usage_group(&totals, 0, String::new())?, groups))
    }

    async fn inspect_instance(
        &self,
        instance_id: &InstanceId,
    ) -> Result<Option<InstanceInspection>, StoreError> {
        let id_str = instance_id.canonical();
        let client = self.pool.get().await?;
        let row = client
            .query_opt(
                &format!("SELECT {INSPECTION_COLUMNS} FROM instances WHERE instance_id = $1"),
                &[&id_str],
            )
            .await
            .map_err(map_pg_err)?;
        match row {
            Some(row) => Ok(Some(load_inspection_for_row(&*client, &row).await?)),
            None => Ok(None),
        }
    }

    async fn list_instances(
        &self,
        query: &InstanceListQuery,
    ) -> Result<Vec<InstanceInspection>, StoreError> {
        let lim = if query.limit == 0 {
            100
        } else {
            query.limit.min(500)
        } as i64;
        const SCOPE_KEY: &str = "COALESCE(
            (SELECT substr(s.root_id, strpos(s.root_id, ':') + 1) FROM subagents s
             WHERE s.instance_id = instances.instance_id),
            substr(instances.instance_id, length(instances.template_id) + 2))";
        let client = self.pool.get().await?;
        let waiting = if query.lifecycle.is_some() {
            let snapshots = client
                .query(LEASED_SNAPSHOTS, &[])
                .await
                .map_err(map_pg_err)?;
            waiting_instances(
                snapshots
                    .iter()
                    .map(|row| (row.get(0), row.get(1)))
                    .collect(),
            )
        } else {
            Vec::new()
        };
        let rows = client
            .query(
                &format!(
                    "SELECT {INSPECTION_COLUMNS} FROM instances
                     WHERE ($1::text IS NULL OR template_id = $1::text)
                       AND ($2::text IS NULL
                            OR CASE WHEN instance_id = ANY($8::text[])
                                    THEN 'suspended' ELSE lifecycle END = $2::text)
                       AND ($5::text IS NULL
                            OR substr(instance_id, length(template_id) + 2) = $5::text)
                       AND ($6::text[] IS NULL OR {SCOPE_KEY} = ANY($6::text[]))
                       AND ($7::text IS NULL OR starts_with({SCOPE_KEY}, $7::text))
                     ORDER BY last_active_at_ms DESC LIMIT $3 OFFSET $4"
                ),
                &[
                    &query.template_id,
                    &query.lifecycle,
                    &lim,
                    &(query.offset as i64),
                    &query.key,
                    &match &query.scope {
                        Some(KeyScope::Keys(keys)) => Some(keys.clone()),
                        _ => None,
                    },
                    &match &query.scope {
                        Some(KeyScope::KeyPrefix(prefix)) => Some(prefix.clone()),
                        _ => None,
                    },
                    &waiting,
                ],
            )
            .await
            .map_err(map_pg_err)?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            out.push(load_inspection_for_row(&*client, row).await?);
        }
        Ok(out)
    }

    async fn list_frame_entries(
        &self,
        instance_id: &InstanceId,
        after_seq: u64,
        limit: usize,
    ) -> Result<Vec<FrameEntry>, StoreError> {
        let id_str = instance_id.canonical();
        let lim = if limit == 0 { 100 } else { limit.min(500) };
        let client = self.pool.get().await?;
        let ranges = hidden_ranges(&*client, &id_str).await?;
        let mut out = Vec::new();
        let mut after = after_seq as i64;
        loop {
            let rows = client
                .query(
                    "SELECT seq, turn_id, kind_json, metadata_json FROM frame_entries
                     WHERE instance_id = $1 AND seq > $2 ORDER BY seq ASC LIMIT 500",
                    &[&id_str, &after],
                )
                .await
                .map_err(map_pg_err)?;
            let exhausted = rows.len() < 500;
            for row in &rows {
                let entry = frame_from_row(row)?;
                after = entry.seq as i64;
                if !ranges.hides(&entry) {
                    out.push(entry);
                    if out.len() >= lim {
                        return Ok(out);
                    }
                }
            }
            if exhausted {
                return Ok(out);
            }
        }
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
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        let row = tx
            .query_opt(
                "SELECT lifecycle, checkpoint_seq FROM instances WHERE instance_id = $1 FOR SHARE",
                &[&src_id],
            )
            .await
            .map_err(map_pg_err)?
            .ok_or_else(|| StoreError::InstanceNotFound {
                instance_id: src_id.clone(),
            })?;
        let target_exists = tx
            .query_opt("SELECT 1 FROM instances WHERE instance_id = $1", &[&dst_id])
            .await
            .map_err(map_pg_err)?
            .is_some();
        if target_exists {
            return Err(StoreError::InstanceExists {
                instance_id: dst_id,
            });
        }
        let lifecycle: &str = row.get(0);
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
        let checkpoint_seq: i64 = row.get(1);
        tx.execute(
            "INSERT INTO instances
             (instance_id, template_id, lifecycle, fence, history_version, checkpoint_seq,
              compaction_summary, next_frame_seq, next_event_seq, host_truth_baseline,
              core_profile_json, last_active_at_ms, updated_at_ms, core_profile_baseline_json,
              thinking_floor_seq, timezone, last_message_at_ms)
             SELECT $1, $2, 'hibernated', 0, history_version, checkpoint_seq,
                    compaction_summary, next_frame_seq, 1, host_truth_baseline,
                    core_profile_json, $3, $3, core_profile_baseline_json,
                    thinking_floor_seq, timezone, last_message_at_ms
             FROM instances WHERE instance_id = $4",
            &[&dst_id, &target.template_id, &(now_ms as i64), &src_id],
        )
        .await
        .map_err(map_pg_err)?;
        start_event_seqs(&tx, &dst_id).await?;
        tx.execute(
            "INSERT INTO frame_entries
             (instance_id, seq, turn_id, kind_json, metadata_json, created_at_ms)
             SELECT $1, seq, turn_id, kind_json, metadata_json, created_at_ms
             FROM frame_entries WHERE instance_id = $2 AND seq >= $3",
            &[&dst_id, &src_id, &checkpoint_seq],
        )
        .await
        .map_err(map_pg_err)?;
        tx.execute(
            "INSERT INTO notebook_files
             (instance_id, path, content, byte_len, rev, pinned, last_writer, created_at_ms, updated_at_ms)
             SELECT $1, path, content, byte_len, rev, pinned, last_writer, created_at_ms, updated_at_ms
             FROM notebook_files WHERE instance_id = $2",
            &[&dst_id, &src_id],
        )
        .await
        .map_err(map_pg_err)?;
        self.pool.commit(tx).await
    }

    async fn release_lease_on_crash_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        now_ms: u64,
        counts_attempt: bool,
    ) -> Result<(), StoreError> {
        let id_str = instance_id.canonical();
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        let (mut next_event_seq, _) = verify_active_fence(&tx, &id_str, expected_fence).await?;
        let has_snapshot: bool = tx
            .query_one(
                "SELECT suspended_state_json IS NOT NULL FROM instances WHERE instance_id = $1",
                &[&id_str],
            )
            .await
            .map_err(map_pg_err)?
            .get(0);
        let target = if has_snapshot {
            "suspended"
        } else {
            reconcile_claimed_mailbox_rows(
                &tx,
                &id_str,
                &mut next_event_seq,
                now_ms,
                counts_attempt,
            )
            .await?;
            "hibernated"
        };
        tx.execute(
            "UPDATE instances
             SET lifecycle = $5, fence = fence + 1, owner_boot_id = NULL,
                 lease_expires_at_ms = NULL, next_event_seq = $2, updated_at_ms = $3
             WHERE instance_id = $1 AND fence = $4 AND lifecycle = 'active'",
            &[
                &id_str,
                &(next_event_seq as i64),
                &(now_ms as i64),
                &(expected_fence as i64),
                &target,
            ],
        )
        .await
        .map_err(map_pg_err)?;
        self.pool.commit(tx).await
    }

    async fn cancel_suspended_instance(
        &self,
        instance_id: &InstanceId,
        detail: &str,
        now_ms: u64,
    ) -> Result<bool, StoreError> {
        let id_str = instance_id.canonical();
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        let Some(row) = tx
            .query_opt(
                "SELECT lifecycle, suspended_state_json, next_event_seq
                 FROM instances WHERE instance_id = $1 FOR UPDATE",
                &[&id_str],
            )
            .await
            .map_err(map_pg_err)?
        else {
            return Ok(false);
        };
        if row.get::<_, &str>(0) != "suspended" {
            return Ok(false);
        }
        let (turn_id, usage, cost) = row
            .get::<_, Option<&str>>(1)
            .and_then(|raw| serde_json::from_str::<SuspendedSnapshot>(raw).ok())
            .map(|s| (s.turn_id, s.usage, s.cost))
            .unwrap_or_else(|| (String::new(), TokenUsage::default(), None));
        tx.execute(
            "UPDATE mailbox SET status = 'failed'
             WHERE instance_id = $1 AND status = 'claimed' AND ($2 = '' OR turn_id = $2)",
            &[&id_str, &turn_id],
        )
        .await
        .map_err(map_pg_err)?;
        let mut next_event_seq = row.get::<_, i64>(2).max(1) as u64;
        let ev = HostEvent::TurnFinished {
            turn_id,
            outcome: TurnOutcome::Failed {
                code: FailureCode::Cancelled,
                detail: detail.to_string(),
                usage,
            },
            cost,
        };
        insert_outbox_events(&tx, &id_str, &mut next_event_seq, &[ev], now_ms).await?;
        tx.execute(
            "UPDATE instances
             SET lifecycle = 'hibernated', suspended_state_json = NULL, fence = fence + 1,
                 owner_boot_id = NULL, lease_expires_at_ms = NULL, next_event_seq = $2,
                 updated_at_ms = $3
             WHERE instance_id = $1 AND lifecycle = 'suspended'",
            &[&id_str, &(next_event_seq as i64), &(now_ms as i64)],
        )
        .await
        .map_err(map_pg_err)?;
        self.pool.commit(tx).await?;
        Ok(true)
    }

    async fn insert_pending_steer_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        turn_id: &str,
        steer: &SteerMessage,
    ) -> Result<u64, StoreError> {
        let id_str = instance_id.canonical();
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        verify_active_fence(&tx, &id_str, expected_fence).await?;
        let seq: i64 = tx
            .query_one(
                "INSERT INTO pending_steers (instance_id, turn_id, content, timestamp_ms)
                 VALUES ($1, $2, $3, $4) RETURNING seq",
                &[
                    &id_str,
                    &turn_id,
                    &without_nul(&steer.content).as_ref(),
                    &(steer.timestamp_ms as i64),
                ],
            )
            .await
            .map_err(map_pg_err)?
            .get(0);
        self.pool.commit(tx).await?;
        Ok(seq as u64)
    }

    async fn load_pending_steers(
        &self,
        instance_id: &InstanceId,
    ) -> Result<Vec<(String, SteerMessage)>, StoreError> {
        let client = self.pool.get().await?;
        let rows = client
            .query(
                "SELECT seq, turn_id, content, timestamp_ms FROM pending_steers
                 WHERE instance_id = $1 ORDER BY seq",
                &[&instance_id.canonical()],
            )
            .await
            .map_err(map_pg_err)?;
        Ok(rows
            .iter()
            .map(|row| {
                (
                    row.get::<_, String>(1),
                    SteerMessage {
                        seq: row.get::<_, i64>(0) as u64,
                        content: row.get(2),
                        timestamp_ms: row.get::<_, i64>(3) as u64,
                        sender: None,
                    },
                )
            })
            .collect())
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
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        verify_active_fence(&tx, &id_str, expected_fence).await?;
        tx.execute(
            "UPDATE instances
             SET idle_compaction_due_at_ms = $2, idle_compaction_cache_expires_at_ms = $3,
                 idle_compaction_port_id = $4, idle_compaction_use_fallback = $5,
                 updated_at_ms = $6
             WHERE instance_id = $1 AND fence = $7 AND lifecycle = 'active'",
            &[
                &id_str,
                &(due_at_ms as i64),
                &(cache_expires_at_ms as i64),
                &port_id,
                &i64::from(use_fallback),
                &(now_ms as i64),
                &(expected_fence as i64),
            ],
        )
        .await
        .map_err(map_pg_err)?;
        self.pool.commit(tx).await
    }

    async fn clear_idle_compaction(&self, instance_id: &InstanceId) -> Result<(), StoreError> {
        let client = self.pool.get().await?;
        client
            .execute(
                "UPDATE instances
                 SET idle_compaction_due_at_ms = NULL, idle_compaction_cache_expires_at_ms = NULL,
                     idle_compaction_port_id = NULL, idle_compaction_use_fallback = 0
                 WHERE instance_id = $1 AND idle_compaction_due_at_ms IS NOT NULL",
                &[&instance_id.canonical()],
            )
            .await
            .map_err(map_pg_err)?;
        Ok(())
    }

    async fn take_due_idle_compactions(
        &self,
        now_ms: u64,
        limit: usize,
    ) -> Result<Vec<DueIdleCompaction>, StoreError> {
        let lim = limit.clamp(1, 1000) as i64;
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        let rows = tx
            .query(
                "SELECT instance_id, idle_compaction_cache_expires_at_ms, idle_compaction_port_id,
                        idle_compaction_use_fallback
                 FROM instances
                 WHERE idle_compaction_due_at_ms IS NOT NULL
                   AND idle_compaction_due_at_ms <= $1
                   AND lifecycle <> 'suspended'
                 ORDER BY idle_compaction_due_at_ms ASC
                 LIMIT $2
                 FOR UPDATE SKIP LOCKED",
                &[&(now_ms as i64), &lim],
            )
            .await
            .map_err(map_pg_err)?;
        let ids: Vec<String> = rows.iter().map(|row| row.get(0)).collect();
        if !ids.is_empty() {
            tx.execute(
                "UPDATE instances
                 SET idle_compaction_due_at_ms = NULL, idle_compaction_cache_expires_at_ms = NULL,
                     idle_compaction_port_id = NULL, idle_compaction_use_fallback = 0
                 WHERE instance_id = ANY($1)",
                &[&ids],
            )
            .await
            .map_err(map_pg_err)?;
        }
        self.pool.commit(tx).await?;
        Ok(rows
            .iter()
            .filter_map(|row| {
                Some(DueIdleCompaction {
                    instance_id: split_canonical(row.get(0))?,
                    cache_expires_at_ms: u64_of(row.get::<_, Option<i64>>(1).unwrap_or(0)),
                    port_id: row.get::<_, Option<String>>(2).unwrap_or_default(),
                    use_fallback: row.get::<_, i64>(3) != 0,
                })
            })
            .collect())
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
        let message = serde_json::to_string(&schedule.message)?;
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        if let Some(fence) = expected_fence {
            verify_active_fence(&tx, &schedule.instance_id, fence).await?;
        }
        if let Some(limit) = max_active {
            tx.execute(
                "SELECT pg_advisory_xact_lock($1, hashtext($2))",
                &[&SCHEDULE_LIMIT_LOCK, &schedule.instance_id],
            )
            .await
            .map_err(map_pg_err)?;
            let active: i64 = tx
                .query_one(
                    "SELECT COUNT(*) FROM schedules
                     WHERE instance_id = $1 AND created_by = $2 AND cancelled_at_ms IS NULL
                       AND (next_fire_at_ms IS NOT NULL OR dispatch_pending = 1)",
                    &[&schedule.instance_id, &schedule.created_by.as_str()],
                )
                .await
                .map_err(map_pg_err)?
                .get(0);
            if active.max(0) as usize >= limit {
                return Err(StoreError::ScheduleLimit {
                    instance_id: schedule.instance_id.clone(),
                    limit,
                });
            }
        }
        tx.execute(
            "INSERT INTO schedules
             (schedule_id, instance_id, kind, next_fire_at_ms, interval_ms, port_id, message,
              created_by, fire_count, last_dispatch_id, dispatch_pending, cancelled_at_ms,
              created_at_ms)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, 0, $11, $12)",
            &[
                &schedule.schedule_id,
                &schedule.instance_id,
                &schedule.kind.as_str(),
                &schedule.next_fire_at_ms.map(|v| v as i64),
                &schedule.interval_ms.map(|v| v as i64),
                &schedule.port_id,
                &message,
                &schedule.created_by.as_str(),
                &(schedule.fire_count as i64),
                &schedule.last_dispatch_id,
                &schedule.cancelled_at_ms.map(|v| v as i64),
                &(schedule.created_at_ms as i64),
            ],
        )
        .await
        .map_err(map_pg_err)?;
        self.pool.commit(tx).await
    }

    async fn list_schedules(&self, instance_id: &InstanceId) -> Result<Vec<Schedule>, StoreError> {
        let client = self.pool.get().await?;
        let rows = client
            .query(
                &format!(
                    "SELECT {SCHEDULE_COLUMNS} FROM schedules
                     WHERE instance_id = $1 AND cancelled_at_ms IS NULL
                       AND next_fire_at_ms IS NOT NULL
                     ORDER BY next_fire_at_ms ASC, created_at_ms ASC"
                ),
                &[&instance_id.canonical()],
            )
            .await
            .map_err(map_pg_err)?;
        rows.iter().map(schedule_from_row).collect()
    }

    async fn cancel_schedule(
        &self,
        instance_id: &InstanceId,
        schedule_id: &str,
        expected_fence: Option<u64>,
        now_ms: u64,
    ) -> Result<bool, StoreError> {
        let id_str = instance_id.canonical();
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        if let Some(fence) = expected_fence {
            verify_active_fence(&tx, &id_str, fence).await?;
        }
        let changed = tx
            .execute(
                "UPDATE schedules
                 SET cancelled_at_ms = $3, next_fire_at_ms = NULL, dispatch_pending = 0
                 WHERE schedule_id = $1 AND instance_id = $2 AND cancelled_at_ms IS NULL
                   AND (next_fire_at_ms IS NOT NULL OR dispatch_pending = 1)",
                &[&schedule_id, &id_str, &(now_ms as i64)],
            )
            .await
            .map_err(map_pg_err)?;
        self.pool.commit(tx).await?;
        Ok(changed > 0)
    }

    async fn take_due_schedules(
        &self,
        now_ms: u64,
        limit: usize,
    ) -> Result<Vec<DueSchedule>, StoreError> {
        let lim = limit.clamp(1, 1000) as i64;
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        let mut out = Vec::new();
        let pending = tx
            .query(
                "SELECT schedule_id, instance_id, port_id, message, fire_count, last_dispatch_id
                 FROM schedules
                 WHERE dispatch_pending = 1 AND last_dispatch_id IS NOT NULL
                 ORDER BY schedule_id
                 LIMIT $1
                 FOR UPDATE SKIP LOCKED",
                &[&lim],
            )
            .await
            .map_err(map_pg_err)?;
        for row in &pending {
            let Some(instance_id) = split_canonical(row.get(1)) else {
                continue;
            };
            out.push(DueSchedule {
                schedule_id: row.get(0),
                instance_id,
                port_id: row.get(2),
                message: serde_json::from_str(row.get(3))?,
                dispatch_id: row.get(5),
                fire_count: u64_of(row.get(4)),
            });
        }
        let due = tx
            .query(
                "SELECT schedule_id, instance_id, kind, next_fire_at_ms, interval_ms, port_id,
                        message, fire_count, last_dispatch_id
                 FROM schedules
                 WHERE next_fire_at_ms IS NOT NULL AND next_fire_at_ms <= $1
                   AND cancelled_at_ms IS NULL AND dispatch_pending = 0
                 ORDER BY next_fire_at_ms ASC
                 LIMIT $2
                 FOR UPDATE SKIP LOCKED",
                &[&(now_ms as i64), &lim],
            )
            .await
            .map_err(map_pg_err)?;
        for row in &due {
            let schedule_id: String = row.get(0);
            let canonical: &str = row.get(1);
            let kind: &str = row.get(2);
            let due_at: i64 = row.get(3);
            let interval: Option<i64> = row.get(4);
            let last_dispatch_id: Option<&str> = row.get(8);
            let next_fire_at = match (kind, interval) {
                ("every", Some(interval)) if interval > 0 => {
                    Some(next_interval_fire(u64_of(due_at), interval as u64, now_ms) as i64)
                }
                _ => None,
            };
            if next_fire_at.is_some()
                && let Some(previous) = last_dispatch_id
            {
                let previous_pending: bool = tx
                    .query_one(
                        "SELECT EXISTS (SELECT 1 FROM mailbox
                         WHERE instance_id = $1 AND idempotency_key = $2
                           AND status IN ('queued', 'claimed'))",
                        &[&canonical, &previous],
                    )
                    .await
                    .map_err(map_pg_err)?
                    .get(0);
                if previous_pending {
                    tx.execute(
                        "UPDATE schedules SET next_fire_at_ms = $2 WHERE schedule_id = $1",
                        &[&schedule_id, &next_fire_at],
                    )
                    .await
                    .map_err(map_pg_err)?;
                    continue;
                }
            }
            let fire_count = u64_of(row.get(7)) + 1;
            let dispatch_id = format!("sched:{schedule_id}:{fire_count}");
            tx.execute(
                "UPDATE schedules
                 SET fire_count = $2, last_dispatch_id = $3, dispatch_pending = 1,
                     next_fire_at_ms = $4
                 WHERE schedule_id = $1",
                &[
                    &schedule_id,
                    &(fire_count as i64),
                    &dispatch_id,
                    &next_fire_at,
                ],
            )
            .await
            .map_err(map_pg_err)?;
            let Some(instance_id) = split_canonical(canonical) else {
                continue;
            };
            out.push(DueSchedule {
                schedule_id,
                instance_id,
                port_id: row.get(5),
                message: serde_json::from_str(row.get(6))?,
                dispatch_id,
                fire_count,
            });
        }
        self.pool.commit(tx).await?;
        Ok(out)
    }

    async fn ack_schedule_dispatch(
        &self,
        schedule_id: &str,
        dispatch_id: &str,
    ) -> Result<(), StoreError> {
        let client = self.pool.get().await?;
        client
            .execute(
                "UPDATE schedules SET dispatch_pending = 0
                 WHERE schedule_id = $1 AND last_dispatch_id = $2",
                &[&schedule_id, &dispatch_id],
            )
            .await
            .map_err(map_pg_err)?;
        Ok(())
    }

    async fn set_instance_timezone(
        &self,
        instance_id: &InstanceId,
        timezone: Option<&str>,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        let id_str = instance_id.canonical();
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        let row = tx
            .query_one(
                "INSERT INTO instances
                 (instance_id, template_id, lifecycle, fence, last_active_at_ms, updated_at_ms, timezone)
                 VALUES ($1, $2, 'hibernated', 0, $3, $3, $4)
                 ON CONFLICT (instance_id) DO UPDATE
                 SET timezone = EXCLUDED.timezone, updated_at_ms = EXCLUDED.updated_at_ms
                 RETURNING xmax = 0",
                &[&id_str, &instance_id.template_id, &(now_ms as i64), &timezone],
            )
            .await
            .map_err(map_pg_err)?;
        if row.get::<_, bool>(0) {
            start_event_seqs(&tx, &id_str).await?;
        }
        self.pool.commit(tx).await
    }

    async fn set_instance_model(
        &self,
        instance_id: &InstanceId,
        expected_fence: Option<u64>,
        model: Option<&ModelRef>,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        let id_str = instance_id.canonical();
        let model = model_override_text(model);
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        match expected_fence {
            Some(fence) => {
                verify_active_fence(&tx, &id_str, fence).await?;
                tx.execute(
                    "UPDATE instances SET model_override = $2, updated_at_ms = $3
                     WHERE instance_id = $1 AND fence = $4 AND lifecycle = 'active'",
                    &[&id_str, &model, &(now_ms as i64), &(fence as i64)],
                )
                .await
                .map_err(map_pg_err)?;
            }
            None => {
                let row = tx
                    .query_one(
                        "INSERT INTO instances
                         (instance_id, template_id, lifecycle, fence, last_active_at_ms, updated_at_ms, model_override)
                         VALUES ($1, $2, 'hibernated', 0, $3, $3, $4)
                         ON CONFLICT (instance_id) DO UPDATE
                         SET model_override = EXCLUDED.model_override, updated_at_ms = EXCLUDED.updated_at_ms
                         RETURNING xmax = 0",
                        &[&id_str, &instance_id.template_id, &(now_ms as i64), &model],
                    )
                    .await
                    .map_err(map_pg_err)?;
                if row.get::<_, bool>(0) {
                    start_event_seqs(&tx, &id_str).await?;
                }
            }
        }
        self.pool.commit(tx).await
    }

    async fn put_tool_receipt_fenced(
        &self,
        instance_id: &InstanceId,
        expected_fence: u64,
        receipt: &ToolReceipt,
    ) -> Result<(), StoreError> {
        let id_str = instance_id.canonical();
        let content = serde_json::to_string(&receipt.content)?;
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        verify_active_fence(&tx, &id_str, expected_fence).await?;
        tx.execute(
            "INSERT INTO tool_receipts
             (instance_id, turn_id, call_id, content_json, trusted, created_at_ms)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (instance_id, turn_id, call_id) DO UPDATE SET
                content_json = EXCLUDED.content_json, trusted = EXCLUDED.trusted,
                created_at_ms = EXCLUDED.created_at_ms",
            &[
                &id_str,
                &receipt.turn_id,
                &receipt.call_id,
                &content,
                &(receipt.trust == TrustLevel::Trusted),
                &(receipt.created_at_ms as i64),
            ],
        )
        .await
        .map_err(map_pg_err)?;
        self.pool.commit(tx).await
    }

    async fn load_tool_receipts(
        &self,
        instance_id: &InstanceId,
    ) -> Result<Vec<(ToolReceipt, bool)>, StoreError> {
        let client = self.pool.get().await?;
        receipts_in(&*client, &instance_id.canonical()).await
    }

    async fn set_instance_permission_mode(
        &self,
        instance_id: &InstanceId,
        mode: Option<PermissionMode>,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        let mode = mode.map(permission_mode_text);
        let id_str = instance_id.canonical();
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        let row = tx
            .query_one(
                "INSERT INTO instances
                 (instance_id, template_id, lifecycle, fence, last_active_at_ms, updated_at_ms, permission_mode)
                 VALUES ($1, $2, 'hibernated', 0, $3, $3, $4)
                 ON CONFLICT (instance_id) DO UPDATE
                 SET permission_mode = EXCLUDED.permission_mode, updated_at_ms = EXCLUDED.updated_at_ms
                 RETURNING xmax = 0",
                &[&id_str, &instance_id.template_id, &(now_ms as i64), &mode],
            )
            .await
            .map_err(map_pg_err)?;
        if row.get::<_, bool>(0) {
            start_event_seqs(&tx, &id_str).await?;
        }
        self.pool.commit(tx).await
    }

    async fn durable_event_cursor(&self) -> Result<u64, StoreError> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        lock_event_log(&tx).await?;
        let cursor: i64 = tx
            .query_one(
                "SELECT CASE WHEN is_called THEN last_value ELSE 0 END
                 FROM durable_events_cursor_seq",
                &[],
            )
            .await
            .map_err(map_pg_err)?
            .get(0);
        self.pool.commit(tx).await?;
        Ok(u64_of(cursor))
    }

    async fn event_log_id(&self) -> Result<String, StoreError> {
        let client = self.pool.get().await?;
        client
            .query_one(
                "SELECT value FROM store_meta WHERE key = 'event_log_id'",
                &[],
            )
            .await
            .map(|row| row.get(0))
            .map_err(map_pg_err)
    }

    async fn renew_event_log_id(&self) -> Result<String, StoreError> {
        let client = self.pool.get().await?;
        client
            .query_one(
                "INSERT INTO store_meta (key, value)
                 VALUES ('event_log_id', replace(gen_random_uuid()::text, '-', ''))
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value
                 RETURNING value",
                &[],
            )
            .await
            .map(|row| row.get(0))
            .map_err(map_pg_err)
    }

    async fn proactive_events_after(
        &self,
        template_id: Option<&str>,
        after_cursor: u64,
        limit: usize,
    ) -> Result<Vec<ProactiveEventRecord>, StoreError> {
        let after = after_cursor.min(i64::MAX as u64) as i64;
        let limit = limit.clamp(1, 1000) as i64;
        let client = self.pool.get().await?;
        let rows = client
            .query(
                r#"SELECT cursor, instance_id, event_seq, turn_id, event_json, created_at_ms
                   FROM durable_events
                   WHERE cursor > $1
                     AND ($2::text IS NULL OR starts_with(instance_id, $2::text || ':'))
                     AND (((turn_id LIKE 'turn\_proactive\_%' OR turn_id LIKE 'turn\_sched\_%')
                           AND (event_json LIKE '{"TurnFinished"%'
                                OR event_json LIKE '{"TurnSuspended"%'))
                          OR event_json LIKE '{"ProactiveCheckFailed"%')
                   ORDER BY cursor ASC
                   LIMIT $3"#,
                &[&after, &template_id, &limit],
            )
            .await
            .map_err(map_pg_err)?;
        rows.iter()
            .map(|row| {
                Ok(ProactiveEventRecord {
                    cursor: u64_of(row.get(0)),
                    record: DurableEventRecord {
                        instance_id: row.get(1),
                        event_seq: u64_of(row.get(2)),
                        turn_id: row.get(3),
                        event: serde_json::from_str(row.get(4))?,
                        created_at_ms: u64_of(row.get(5)),
                    },
                })
            })
            .collect()
    }

    async fn instance_timezone(
        &self,
        instance_id: &InstanceId,
    ) -> Result<Option<String>, StoreError> {
        let client = self.pool.get().await?;
        Ok(client
            .query_opt(
                "SELECT timezone FROM instances WHERE instance_id = $1",
                &[&instance_id.canonical()],
            )
            .await
            .map_err(map_pg_err)?
            .and_then(|row| row.get(0)))
    }

    async fn arm_schedule(&self, schedule: &Schedule) -> Result<(), StoreError> {
        let out_of_range = |v: Option<u64>| v.is_some_and(|v| v > i64::MAX as u64);
        if out_of_range(schedule.next_fire_at_ms) || out_of_range(schedule.interval_ms) {
            return Err(StoreError::Db("schedule time out of range".into()));
        }
        let message = serde_json::to_string(&schedule.message)?;
        let client = self.pool.get().await?;
        client
            .execute(
                "INSERT INTO schedules
                 (schedule_id, instance_id, kind, next_fire_at_ms, interval_ms, port_id, message,
                  created_by, fire_count, last_dispatch_id, dispatch_pending, cancelled_at_ms,
                  created_at_ms)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 0, NULL, 0, NULL, $9)
                 ON CONFLICT (schedule_id) DO UPDATE SET
                    interval_ms = EXCLUDED.interval_ms,
                    port_id = EXCLUDED.port_id,
                    next_fire_at_ms = CASE
                        WHEN EXCLUDED.next_fire_at_ms IS NULL THEN NULL
                        WHEN schedules.cancelled_at_ms IS NOT NULL
                             OR schedules.next_fire_at_ms IS NULL
                        THEN EXCLUDED.next_fire_at_ms
                        ELSE schedules.next_fire_at_ms
                    END,
                    cancelled_at_ms = NULL
                 WHERE schedules.instance_id = EXCLUDED.instance_id
                   AND (schedules.cancelled_at_ms IS NOT NULL
                        OR schedules.next_fire_at_ms IS NULL
                        OR schedules.interval_ms IS DISTINCT FROM EXCLUDED.interval_ms
                        OR schedules.port_id IS DISTINCT FROM EXCLUDED.port_id)",
                &[
                    &schedule.schedule_id,
                    &schedule.instance_id,
                    &schedule.kind.as_str(),
                    &schedule.next_fire_at_ms.map(|v| v as i64),
                    &schedule.interval_ms.map(|v| v as i64),
                    &schedule.port_id,
                    &message,
                    &schedule.created_by.as_str(),
                    &(schedule.created_at_ms as i64),
                ],
            )
            .await
            .map_err(map_pg_err)?;
        Ok(())
    }

    async fn delete_instance(
        &self,
        instance_id: &InstanceId,
        owner_boot_id: &str,
        now_ms: u64,
    ) -> Result<InstanceDeletion, StoreError> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        let deletion =
            erasure::delete_instance(&tx, &instance_id.canonical(), owner_boot_id, now_ms).await?;
        self.pool.commit(tx).await?;
        Ok(deletion)
    }

    async fn export_instance(
        &self,
        instance_id: &InstanceId,
        now_ms: u64,
    ) -> Result<Option<InstanceExport>, StoreError> {
        let mut client = self.pool.get().await?;
        let tx = client
            .build_transaction()
            .isolation_level(IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()
            .await
            .map_err(map_pg_err)?;
        let export = erasure::export_instance(&tx, instance_id, now_ms).await?;
        self.pool.commit(tx).await?;
        Ok(export)
    }

    async fn has_idempotency_key(
        &self,
        instance_id: &InstanceId,
        idempotency_key: &str,
    ) -> Result<bool, StoreError> {
        let client = self.pool.get().await?;
        let row = client
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM mailbox WHERE instance_id = $1 AND idempotency_key = $2)",
                &[&instance_id.canonical(), &idempotency_key],
            )
            .await
            .map_err(map_pg_err)?;
        Ok(row.get(0))
    }

    async fn spend_since(&self, key: &str, since_ms: u64) -> Result<Vec<SpendBucket>, StoreError> {
        let since = i64::try_from(since_ms).unwrap_or(i64::MAX);
        let client = self.pool.get().await?;
        let rows = client
            .query(
                "SELECT (at_ms / 60000) * 60000, SUM(cost_microdollars)::bigint
                 FROM spend_ledger
                 WHERE key = $1 AND at_ms >= $2
                 GROUP BY 1 ORDER BY 1",
                &[&key, &since],
            )
            .await
            .map_err(map_pg_err)?;
        Ok(rows
            .iter()
            .map(|row| SpendBucket {
                start_ms: u64_of(row.get(0)),
                cost_microdollars: u64_of(row.get(1)),
            })
            .collect())
    }

    async fn daily_spend_cap(&self, key: &str) -> Result<Option<Limit<u64>>, StoreError> {
        let client = self.pool.get().await?;
        let row = client
            .query_opt(
                "SELECT daily_cap_microdollars FROM spend_caps WHERE key = $1",
                &[&key],
            )
            .await
            .map_err(map_pg_err)?;
        Ok(row.map(|r| cap_from_sql(r.get(0))))
    }

    async fn set_daily_spend_cap(
        &self,
        key: &str,
        cap: Option<Limit<u64>>,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        let client = self.pool.get().await?;
        let now = i64::try_from(now_ms).unwrap_or(i64::MAX);
        match cap {
            None | Some(Limit::Unset) => {
                client
                    .execute("DELETE FROM spend_caps WHERE key = $1", &[&key])
                    .await
                    .map_err(map_pg_err)?;
            }
            Some(cap) => {
                client
                    .execute(
                        "INSERT INTO spend_caps (key, daily_cap_microdollars, updated_at_ms)
                         VALUES ($1, $2, $3)
                         ON CONFLICT (key) DO UPDATE SET
                             daily_cap_microdollars = EXCLUDED.daily_cap_microdollars,
                             updated_at_ms = EXCLUDED.updated_at_ms",
                        &[&key, &cap_to_sql(cap), &now],
                    )
                    .await
                    .map_err(map_pg_err)?;
            }
        }
        Ok(())
    }

    async fn forget_spend(&self, key: &str) -> Result<(), StoreError> {
        let client = self.pool.get().await?;
        client
            .execute("DELETE FROM spend_ledger WHERE key = $1", &[&key])
            .await
            .map_err(map_pg_err)?;
        Ok(())
    }

    async fn instances_with_key(&self, key: &str) -> Result<Vec<InstanceId>, StoreError> {
        let client = self.pool.get().await?;
        erasure::instances_with_key(&*client, key).await
    }

    async fn instances_with_template(
        &self,
        template_id: &str,
    ) -> Result<Vec<InstanceId>, StoreError> {
        let client = self.pool.get().await?;
        erasure::instances_with_template(&*client, template_id).await
    }

    async fn subagent_tree(&self, instance_id: &InstanceId) -> Result<Vec<InstanceId>, StoreError> {
        let client = self.pool.get().await?;
        Ok(erasure::parse_ids(
            erasure::subagent_tree(&*client, &instance_id.canonical()).await?,
        ))
    }

    async fn begin_deletion(
        &self,
        instance_id: &InstanceId,
        owner_boot_id: &str,
        lease_ms: u64,
        now_ms: u64,
        take_over: bool,
    ) -> Result<Vec<InstanceId>, StoreError> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        let tree =
            erasure::begin_deletion(&tx, instance_id, owner_boot_id, lease_ms, now_ms, take_over)
                .await?;
        self.pool.commit(tx).await?;
        Ok(tree)
    }

    async fn pending_deletions(
        &self,
        owner_boot_id: &str,
        now_ms: u64,
        take_over: bool,
    ) -> Result<Vec<InstanceId>, StoreError> {
        let client = self.pool.get().await?;
        erasure::pending_deletions(&*client, owner_boot_id, now_ms, take_over).await
    }

    async fn instance_exists(&self, instance_id: &InstanceId) -> Result<bool, StoreError> {
        let client = self.pool.get().await?;
        erasure::instance_exists(&*client, &instance_id.canonical()).await
    }

    async fn get_schedule(&self, schedule_id: &str) -> Result<Option<Schedule>, StoreError> {
        let client = self.pool.get().await?;
        client
            .query_opt(
                &format!("SELECT {SCHEDULE_COLUMNS} FROM schedules WHERE schedule_id = $1"),
                &[&schedule_id],
            )
            .await
            .map_err(map_pg_err)?
            .as_ref()
            .map(schedule_from_row)
            .transpose()
    }

    async fn record_schedule_use(
        &self,
        schedule_id: &str,
        period: i64,
        limit: u32,
    ) -> Result<bool, StoreError> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        let Some(row) = tx
            .query_opt(
                "SELECT message FROM schedules WHERE schedule_id = $1 FOR UPDATE",
                &[&schedule_id],
            )
            .await
            .map_err(map_pg_err)?
        else {
            return Ok(false);
        };
        let mut message: Value = serde_json::from_str(row.get(0))?;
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
        tx.execute(
            "UPDATE schedules SET message = $2 WHERE schedule_id = $1",
            &[&schedule_id, &serde_json::to_string(&message)?],
        )
        .await
        .map_err(map_pg_err)?;
        self.pool.commit(tx).await?;
        Ok(true)
    }

    async fn rearm_failed_schedule(
        &self,
        schedule_id: &str,
        dispatch_id: &str,
        next_fire_at_ms: u64,
        max_fire_count: u64,
    ) -> Result<bool, StoreError> {
        let next = next_fire_at_ms.min(i64::MAX as u64) as i64;
        let max = max_fire_count.min(i64::MAX as u64) as i64;
        let client = self.pool.get().await?;
        let changed = client
            .execute(
                "UPDATE schedules SET next_fire_at_ms = $3
                 WHERE schedule_id = $1 AND last_dispatch_id = $2 AND kind = 'once'
                   AND cancelled_at_ms IS NULL AND next_fire_at_ms IS NULL
                   AND fire_count < $4",
                &[&schedule_id, &dispatch_id, &next, &max],
            )
            .await
            .map_err(map_pg_err)?;
        Ok(changed > 0)
    }

    async fn defer_schedule_firing(
        &self,
        schedule_id: &str,
        dispatch_id: &str,
        next_fire_at_ms: u64,
    ) -> Result<bool, StoreError> {
        let next = next_fire_at_ms.min(i64::MAX as u64) as i64;
        let client = self.pool.get().await?;
        let changed = client
            .execute(
                "UPDATE schedules
                 SET next_fire_at_ms = $3, fire_count = fire_count - 1, dispatch_pending = 0
                 WHERE schedule_id = $1 AND last_dispatch_id = $2 AND kind = 'once'
                   AND cancelled_at_ms IS NULL AND next_fire_at_ms IS NULL
                   AND dispatch_pending = 1 AND fire_count > 0
                   AND NOT EXISTS (SELECT 1 FROM mailbox
                                   WHERE mailbox.instance_id = schedules.instance_id
                                     AND mailbox.idempotency_key = $2)",
                &[&schedule_id, &dispatch_id, &next],
            )
            .await
            .map_err(map_pg_err)?;
        Ok(changed > 0)
    }

    async fn bring_schedule_forward(
        &self,
        schedule_id: &str,
        next_fire_at_ms: u64,
    ) -> Result<bool, StoreError> {
        let next = next_fire_at_ms.min(i64::MAX as u64) as i64;
        let client = self.pool.get().await?;
        let changed = client
            .execute(
                "UPDATE schedules SET next_fire_at_ms = $2
                 WHERE schedule_id = $1 AND cancelled_at_ms IS NULL
                   AND next_fire_at_ms IS NOT NULL AND next_fire_at_ms > $2",
                &[&schedule_id, &next],
            )
            .await
            .map_err(map_pg_err)?;
        Ok(changed > 0)
    }

    async fn create_subagent(
        &self,
        record: &SubagentRecord,
        seed: &SubagentSeed,
    ) -> Result<(SubagentRecord, bool), StoreError> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        let parent = tx
            .query_opt(
                "SELECT lifecycle FROM instances WHERE instance_id = $1 FOR UPDATE",
                &[&record.parent_id],
            )
            .await
            .map_err(map_pg_err)?;
        if let Some(existing) = load_subagent(&tx, &record.subagent_id).await? {
            if existing.parent_id != record.parent_id || existing.template_id != record.template_id
            {
                return Err(StoreError::Db(format!(
                    "subagent '{}' belongs to another parent",
                    record.subagent_id
                )));
            }
            return Ok((existing, false));
        }
        if parent.is_none_or(|row| row.get::<_, &str>(0) == "deleting") {
            return Err(StoreError::Db(format!(
                "parent instance '{}' does not exist",
                record.parent_id
            )));
        }
        let id_str = record.instance_id().canonical();
        let taken: bool = tx
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM instances WHERE instance_id = $1)",
                &[&id_str],
            )
            .await
            .map_err(map_pg_err)?
            .get(0);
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
        let summary = seed
            .compaction_summary
            .as_deref()
            .map(|s| without_nul(s).into_owned());
        let profile_baseline = seed
            .core_profile_baseline
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        tx.execute(
            "INSERT INTO instances
             (instance_id, template_id, lifecycle, fence, history_version, checkpoint_seq,
              compaction_summary, next_frame_seq, next_event_seq, host_truth_baseline,
              core_profile_json, core_profile_baseline_json, thinking_floor_seq,
              last_active_at_ms, updated_at_ms)
             VALUES ($1, $2, 'hibernated', 0, $3, $4, $5, $6, 1, $7, $8, $9, $10, $11, $11)",
            &[
                &id_str,
                &record.template_id,
                &(seed.frame_entries.len() as i64),
                &(seed.checkpoint_seq as i64),
                &summary,
                &(next_frame_seq as i64),
                &serde_json::to_string(&seed.host_truth_baseline)?,
                &serde_json::to_string(&seed.core_profile)?,
                &profile_baseline,
                &(seed.thinking_floor_seq as i64),
                &(record.created_at_ms as i64),
            ],
        )
        .await
        .map_err(map_pg_err)?;
        start_event_seqs(&tx, &id_str).await?;
        let mut seqs = Vec::with_capacity(seed.frame_entries.len());
        let mut turn_ids = Vec::with_capacity(seed.frame_entries.len());
        let mut kinds = Vec::with_capacity(seed.frame_entries.len());
        let mut metas = Vec::with_capacity(seed.frame_entries.len());
        for entry in &seed.frame_entries {
            seqs.push(entry.seq as i64);
            turn_ids.push(entry.turn_id.clone());
            kinds.push(serde_json::to_string(&entry.kind)?);
            metas.push(serde_json::to_string(&entry.metadata)?);
        }
        tx.execute(
            "INSERT INTO frame_entries
             (instance_id, seq, turn_id, kind_json, metadata_json, created_at_ms)
             SELECT $1, s, t, k, m, $6
             FROM UNNEST($2::bigint[], $3::text[], $4::text[], $5::text[]) AS e(s, t, k, m)",
            &[
                &id_str,
                &seqs,
                &turn_ids,
                &kinds,
                &metas,
                &(record.created_at_ms as i64),
            ],
        )
        .await
        .map_err(map_pg_err)?;
        tx.execute(
            &format!(
                "INSERT INTO subagents ({SUBAGENT_COLUMNS}, instance_id)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15,
                         $16, $17, $18, $19, $20, $21)"
            ),
            &[
                &record.subagent_id,
                &record.template_id,
                &record.parent_id,
                &record.root_id,
                &record.parent_turn_id,
                &record.parent_call_id,
                &i64::from(record.depth),
                &record.port_id,
                &serde_json::to_string(&record.task)?,
                &i64::from(record.warm_fork),
                &record
                    .allowed_tools
                    .as_ref()
                    .map(serde_json::to_string)
                    .transpose()?,
                &i64::from(record.max_steps),
                &i64::from(record.max_depth),
                &record.prompt_cache_key,
                &(record.seed_seq as i64),
                &record.status.as_str(),
                &record
                    .outcome
                    .as_ref()
                    .map(serde_json::to_string)
                    .transpose()?,
                &i64::from(record.runs),
                &(record.created_at_ms as i64),
                &(record.updated_at_ms as i64),
                &id_str,
            ],
        )
        .await
        .map_err(map_pg_err)?;
        self.pool.commit(tx).await?;
        Ok((record.clone(), true))
    }

    async fn subagent(&self, subagent_id: &str) -> Result<Option<SubagentRecord>, StoreError> {
        let client = self.pool.get().await?;
        load_subagent(&*client, subagent_id).await
    }

    async fn list_subagents(
        &self,
        parent_id: &InstanceId,
    ) -> Result<Vec<SubagentRecord>, StoreError> {
        let client = self.pool.get().await?;
        erasure::child_records(&*client, &parent_id.canonical()).await
    }

    async fn begin_subagent_run(&self, subagent_id: &str, now_ms: u64) -> Result<u32, StoreError> {
        let client = self.pool.get().await?;
        let runs = client
            .query_opt(
                "UPDATE subagents SET status = 'running', runs = runs + 1, updated_at_ms = $2
                 WHERE subagent_id = $1 RETURNING runs",
                &[&subagent_id, &(now_ms as i64)],
            )
            .await
            .map_err(map_pg_err)?;
        runs.map(|row| row.get::<_, i64>(0).clamp(0, i64::from(u32::MAX)) as u32)
            .ok_or_else(|| StoreError::Db(format!("unknown subagent '{subagent_id}'")))
    }

    async fn discard_subagent(
        &self,
        subagent_id: &str,
        now_ms: u64,
    ) -> Result<Vec<String>, StoreError> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        let Some(first) = load_subagent(&tx, subagent_id).await? else {
            return Ok(Vec::new());
        };
        let root = first.instance_id().canonical();
        let mut doomed: Vec<(String, String)> = Vec::new();
        loop {
            let mut found = vec![(first.subagent_id.clone(), root.clone())];
            let mut cursor = 0;
            while cursor < found.len() {
                let parent = found[cursor].1.clone();
                cursor += 1;
                let children = tx
                    .query(
                        "SELECT subagent_id, instance_id FROM subagents WHERE parent_id = $1",
                        &[&parent],
                    )
                    .await
                    .map_err(map_pg_err)?;
                found.extend(children.iter().map(|row| (row.get(0), row.get(1))));
            }
            if found == doomed {
                break;
            }
            doomed = found;
            let ids: Vec<String> = doomed.iter().map(|(_, id)| id.clone()).collect();
            lock_instances(&tx, &ids).await?;
        }
        for (_, id_str) in &doomed {
            let leased: bool = tx
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM instances
                     WHERE instance_id = $1 AND lifecycle = 'active'
                       AND lease_expires_at_ms IS NOT NULL AND lease_expires_at_ms >= $2)",
                    &[id_str, &(now_ms as i64)],
                )
                .await
                .map_err(map_pg_err)?
                .get(0);
            if leased {
                return Err(StoreError::AlreadyLeased {
                    instance_id: id_str.clone(),
                });
            }
        }
        for (sub_id, id_str) in &doomed {
            for table in INSTANCE_DATA_TABLES {
                tx.execute(
                    &format!("DELETE FROM {table} WHERE instance_id = $1"),
                    &[id_str],
                )
                .await
                .map_err(map_pg_err)?;
            }
            tx.execute(
                "DELETE FROM vault_entries WHERE namespace = $1",
                &[&super::shared::vault_namespace(id_str)],
            )
            .await
            .map_err(map_pg_err)?;
            tx.execute("DELETE FROM subagents WHERE subagent_id = $1", &[sub_id])
                .await
                .map_err(map_pg_err)?;
        }
        self.pool.commit(tx).await?;
        Ok(doomed.into_iter().map(|(id, _)| id).collect())
    }

    async fn gc(&self, policy: &RetentionPolicy) -> Result<GcStats, StoreError> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        let mut stats = GcStats::default();
        let build_delete = |table: &str, cond: &str| -> (String, Vec<BoxedParam>) {
            let mut sql = format!("DELETE FROM {table} WHERE {cond}");
            let mut vals: Vec<BoxedParam> = Vec::new();
            if let Some(cutoff) = policy.created_before_ms {
                vals.push(Box::new(cutoff as i64));
                sql.push_str(&format!(" AND created_at_ms < ${}", vals.len()));
            }
            if let Some(inst) = &policy.instance_id {
                vals.push(Box::new(inst.clone()));
                sql.push_str(&format!(" AND instance_id = ${}", vals.len()));
            }
            (sql, vals)
        };
        let mut jobs: Vec<(&mut u64, String, Vec<BoxedParam>)> = Vec::new();
        let GcStats {
            artifacts_deleted,
            traces_deleted,
            durable_events_deleted,
            mailbox_rows_deleted,
            schedules_deleted,
            frame_entries_deleted,
            ..
        } = &mut stats;
        if policy.prune_artifacts {
            let (sql, vals) = build_delete(
                "artifacts",
                "NOT EXISTS (SELECT 1 FROM instances i
                             WHERE i.instance_id = artifacts.instance_id
                               AND (strpos(COALESCE(i.compaction_summary, ''), artifacts.artifact_id) > 0
                                    OR EXISTS (SELECT 1 FROM frame_entries f
                                               WHERE f.instance_id = i.instance_id
                                                 AND f.seq > i.checkpoint_seq
                                                 AND strpos(f.kind_json, artifacts.artifact_id) > 0)))",
            );
            jobs.push((artifacts_deleted, sql, vals));
        }
        if policy.prune_traces {
            let (sql, vals) = build_delete("traces", "TRUE");
            jobs.push((traces_deleted, sql, vals));
        }
        if policy.prune_durable_events {
            let (sql, vals) = build_delete("durable_events", "TRUE");
            jobs.push((durable_events_deleted, sql, vals));
        }
        if policy.prune_done_mailbox {
            let (sql, vals) = build_delete(
                "mailbox",
                "status IN ('done', 'failed', 'dead_letter')
                 AND NOT EXISTS (SELECT 1 FROM schedules s
                                 WHERE s.dispatch_pending = 1
                                   AND s.last_dispatch_id = mailbox.idempotency_key)",
            );
            jobs.push((mailbox_rows_deleted, sql, vals));
        }
        if policy.prune_finished_schedules {
            let (sql, vals) = build_delete(
                "schedules",
                "next_fire_at_ms IS NULL AND dispatch_pending = 0
                 AND NOT (schedule_id LIKE 'proactive:%' AND cancelled_at_ms IS NULL)
                 AND NOT EXISTS (
                     SELECT 1 FROM mailbox m
                     WHERE m.instance_id = schedules.instance_id
                       AND m.idempotency_key = schedules.last_dispatch_id
                       AND m.status IN ('queued', 'claimed'))",
            );
            jobs.push((schedules_deleted, sql, vals));
        }
        if policy.prune_compacted_frames {
            let (sql, vals) = build_delete(
                "frame_entries",
                "seq < COALESCE((SELECT checkpoint_seq FROM instances
                                 WHERE instances.instance_id = frame_entries.instance_id), 0)",
            );
            jobs.push((frame_entries_deleted, sql, vals));
        }
        for (counter, sql, vals) in jobs {
            *counter = tx.execute(&sql, &params(&vals)).await.map_err(map_pg_err)?;
        }
        stats.client_tokens_deleted = tx
            .execute(
                "DELETE FROM client_tokens
                 WHERE expires_at_ms <= $1 AND ($2::text IS NULL OR instance_id = $2)",
                &[&(crate::time::now_epoch_ms() as i64), &policy.instance_id],
            )
            .await
            .map_err(map_pg_err)?;
        self.pool.commit(tx).await?;
        Ok(stats)
    }

    async fn insert_client_token(&self, token: &StoredClientToken) -> Result<bool, StoreError> {
        let grant = &token.grant;
        let id_str = grant.instance_id.canonical();
        let host_truth = grant
            .host_truth
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        if erasure::being_deleted(&tx, &id_str).await? {
            return Ok(false);
        }
        tx.execute(
            "DELETE FROM client_tokens WHERE token_id IN (
                 SELECT token_id FROM client_tokens WHERE expires_at_ms <= $1
                 ORDER BY expires_at_ms LIMIT $2 FOR UPDATE SKIP LOCKED)",
            &[
                &(grant.created_at_ms as i64),
                &EXPIRED_CLIENT_TOKENS_PER_INSERT,
            ],
        )
        .await
        .map_err(map_pg_err)?;
        tx.execute(
            "INSERT INTO client_tokens
             (token_id, secret_sha256, instance_id, principal, allow_json, show_json,
              host_truth_json, created_at_ms, expires_at_ms)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
            &[
                &grant.token_id,
                &token.secret_sha256,
                &id_str,
                &grant.principal,
                &serde_json::to_string(&grant.allow)?,
                &serde_json::to_string(&grant.show)?,
                &host_truth,
                &(grant.created_at_ms as i64),
                &(grant.expires_at_ms as i64),
            ],
        )
        .await
        .map_err(map_pg_err)?;
        self.pool.commit(tx).await?;
        Ok(true)
    }

    async fn client_token(&self, token_id: &str) -> Result<Option<StoredClientToken>, StoreError> {
        let client = self.pool.get().await?;
        client
            .query_opt(
                &format!(
                    "SELECT {CLIENT_TOKEN_COLUMNS}, secret_sha256 FROM client_tokens
                     WHERE token_id = $1"
                ),
                &[&token_id],
            )
            .await
            .map_err(map_pg_err)?
            .map(|row| {
                Ok(StoredClientToken {
                    grant: client_grant_from_row(&row)?,
                    secret_sha256: row.text(8)?,
                })
            })
            .transpose()
    }

    async fn live_client_tokens(
        &self,
        token_ids: &[String],
        now_ms: u64,
    ) -> Result<Vec<String>, StoreError> {
        let client = self.pool.get().await?;
        let rows = client
            .query(
                "SELECT token_id FROM client_tokens
                 WHERE token_id = ANY($1) AND expires_at_ms > $2",
                &[&token_ids, &(now_ms as i64)],
            )
            .await
            .map_err(map_pg_err)?;
        Ok(rows.iter().map(|row| row.get(0)).collect())
    }

    async fn list_client_tokens(
        &self,
        instance_id: &InstanceId,
        now_ms: u64,
    ) -> Result<Vec<ClientGrant>, StoreError> {
        let client = self.pool.get().await?;
        client
            .query(
                &format!(
                    "SELECT {CLIENT_TOKEN_COLUMNS} FROM client_tokens
                     WHERE instance_id = $1 AND expires_at_ms > $2
                     ORDER BY created_at_ms ASC, token_id ASC"
                ),
                &[&instance_id.canonical(), &(now_ms as i64)],
            )
            .await
            .map_err(map_pg_err)?
            .iter()
            .map(client_grant_from_row)
            .collect()
    }

    async fn revoke_client_tokens(
        &self,
        instance_id: &InstanceId,
        token_id: Option<&str>,
        now_ms: u64,
    ) -> Result<u64, StoreError> {
        let client = self.pool.get().await?;
        client
            .execute(
                "DELETE FROM client_tokens
                 WHERE instance_id = $1 AND expires_at_ms > $2
                   AND ($3::text IS NULL OR token_id = $3)",
                &[&instance_id.canonical(), &(now_ms as i64), &token_id],
            )
            .await
            .map_err(map_pg_err)
    }

    async fn notebook_get(
        &self,
        instance_id: &InstanceId,
        path: &str,
    ) -> Result<Option<NotebookDoc>, StoreError> {
        let id_str = instance_id.canonical();
        let client = self.pool.get().await?;
        let row = client
            .query_opt(
                &format!(
                    "SELECT {NOTEBOOK_DOC_COLUMNS} FROM notebook_files
                     WHERE instance_id = $1 AND path = $2"
                ),
                &[&id_str, &path],
            )
            .await
            .map_err(map_pg_err)?;
        row.as_ref().map(notebook_doc_from_row).transpose()
    }

    async fn notebook_put(&self, doc: &NotebookDoc) -> Result<(), StoreError> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        erasure::check_notebook_write(&tx, doc).await?;
        tx.execute(
            "INSERT INTO notebook_files
             (instance_id, path, content, byte_len, rev, pinned, last_writer, created_at_ms, updated_at_ms)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
             ON CONFLICT (instance_id, path) DO UPDATE SET
                 content       = EXCLUDED.content,
                 byte_len      = EXCLUDED.byte_len,
                 rev           = EXCLUDED.rev,
                 pinned        = EXCLUDED.pinned,
                 last_writer   = EXCLUDED.last_writer,
                 updated_at_ms = EXCLUDED.updated_at_ms",
            &[
                &doc.instance_id,
                &doc.path,
                &doc.content,
                &(doc.byte_len as i64),
                &doc.rev,
                &doc.pinned,
                &doc.last_writer.as_str(),
                &(doc.created_at_ms as i64),
                &(doc.updated_at_ms as i64),
            ],
        )
        .await
        .map_err(map_pg_err)?;
        tx.commit().await.map_err(map_pg_err)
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
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await.map_err(map_pg_err)?;
        erasure::check_notebook_write(&tx, doc).await?;
        let changed = if expected.is_empty() {
            tx.execute(
                "INSERT INTO notebook_files
                 (instance_id, path, content, byte_len, rev, pinned, last_writer, created_at_ms, updated_at_ms)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
                 ON CONFLICT (instance_id, path) DO NOTHING",
                &[
                    &doc.instance_id,
                    &doc.path,
                    &doc.content,
                    &(doc.byte_len as i64),
                    &doc.rev,
                    &doc.pinned,
                    &doc.last_writer.as_str(),
                    &(doc.created_at_ms as i64),
                    &(doc.updated_at_ms as i64),
                ],
            )
            .await
            .map_err(map_pg_err)?
        } else {
            tx.execute(
                "UPDATE notebook_files SET
                     content       = $3,
                     byte_len      = $4,
                     rev           = $5,
                     pinned        = $6,
                     last_writer   = $7,
                     updated_at_ms = $8
                 WHERE instance_id = $1 AND path = $2 AND rev = $9",
                &[
                    &doc.instance_id,
                    &doc.path,
                    &doc.content,
                    &(doc.byte_len as i64),
                    &doc.rev,
                    &doc.pinned,
                    &doc.last_writer.as_str(),
                    &(doc.updated_at_ms as i64),
                    &expected,
                ],
            )
            .await
            .map_err(map_pg_err)?
        };
        tx.commit().await.map_err(map_pg_err)?;
        Ok(changed > 0)
    }

    async fn notebook_delete_if_rev(
        &self,
        instance_id: &InstanceId,
        path: &str,
        expected_rev: &str,
    ) -> Result<bool, StoreError> {
        let id_str = instance_id.canonical();
        let client = self.pool.get().await?;
        let removed = client
            .execute(
                "DELETE FROM notebook_files WHERE instance_id = $1 AND path = $2 AND rev = $3",
                &[&id_str, &path, &expected_rev],
            )
            .await
            .map_err(map_pg_err)?;
        Ok(removed > 0)
    }

    async fn notebook_delete(
        &self,
        instance_id: &InstanceId,
        path: &str,
    ) -> Result<bool, StoreError> {
        let id_str = instance_id.canonical();
        let client = self.pool.get().await?;
        let removed = client
            .execute(
                "DELETE FROM notebook_files WHERE instance_id = $1 AND path = $2",
                &[&id_str, &path],
            )
            .await
            .map_err(map_pg_err)?;
        Ok(removed > 0)
    }

    async fn notebook_list(
        &self,
        instance_id: &InstanceId,
        prefix: Option<&str>,
    ) -> Result<Vec<NotebookEntry>, StoreError> {
        let id_str = instance_id.canonical();
        let client = self.pool.get().await?;
        let clean = prefix.map(|p| p.trim_matches('/'));
        let rows = match clean {
            None | Some("") => client
                .query(
                    &format!(
                        "SELECT {NOTEBOOK_ENTRY_COLUMNS} FROM notebook_files
                         WHERE instance_id = $1 ORDER BY path ASC"
                    ),
                    &[&id_str],
                )
                .await
                .map_err(map_pg_err)?,
            Some(clean) => {
                let slash = format!("{clean}/");
                client
                    .query(
                        &format!(
                            "SELECT {NOTEBOOK_ENTRY_COLUMNS} FROM notebook_files
                             WHERE instance_id = $1
                               AND (path = $2 OR starts_with(path, $3))
                             ORDER BY path ASC"
                        ),
                        &[&id_str, &clean, &slash],
                    )
                    .await
                    .map_err(map_pg_err)?
            }
        };
        rows.iter().map(notebook_entry_from_row).collect()
    }

    async fn notebook_pinned(
        &self,
        instance_id: &InstanceId,
    ) -> Result<Vec<NotebookDoc>, StoreError> {
        let id_str = instance_id.canonical();
        let client = self.pool.get().await?;
        let rows = client
            .query(
                &format!(
                    "SELECT {NOTEBOOK_DOC_COLUMNS} FROM notebook_files
                     WHERE instance_id = $1 AND pinned ORDER BY path ASC"
                ),
                &[&id_str],
            )
            .await
            .map_err(map_pg_err)?;
        rows.iter().map(notebook_doc_from_row).collect()
    }

    async fn notebook_usage(&self, instance_id: &InstanceId) -> Result<NotebookUsage, StoreError> {
        let id_str = instance_id.canonical();
        let row = self
            .pool
            .get()
            .await?
            .query_one(
                "SELECT COUNT(*)::bigint, COALESCE(SUM(byte_len), 0)::bigint
                 FROM notebook_files WHERE instance_id = $1",
                &[&id_str],
            )
            .await
            .map_err(map_pg_err)?;
        let count: i64 = row.get(0);
        let bytes: i64 = row.get(1);
        Ok(NotebookUsage {
            file_count: count.max(0) as u64,
            total_bytes: bytes.max(0) as u64,
        })
    }
}

/// Drops `schema` and everything in it from the database at `url`, for tests that give each
/// store its own schema.
///
/// # Errors
///
/// Returns an error when the server can't be reached or the schema can't be dropped.
#[cfg(feature = "conformance")]
pub async fn drop_schema(url: &str, schema: &str) -> Result<(), StoreError> {
    if schema.is_empty()
        || !schema
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return Err(StoreError::Db(format!(
            "invalid PostgreSQL schema name '{schema}'"
        )));
    }
    let target = conn::parse_target(url, None)?;
    let (client, driver) = conn::connect(&target).await?;
    let result = client
        .batch_execute(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
        .await
        .map_err(map_pg_err);
    drop(client);
    let _ = driver.await;
    result
}

/// Ends the server connection that holds the owner claim on `schema`, as a network failure
/// or `pg_terminate_backend` would, for tests of what a lost claim does. Returns how many
/// connections it ended.
///
/// # Errors
///
/// Returns an error when the server can't be reached.
#[cfg(feature = "conformance")]
pub async fn terminate_owner_claim(url: &str, schema: &str) -> Result<u64, StoreError> {
    let target = conn::parse_target(url, None)?;
    let (client, driver) = conn::connect(&target).await?;
    let result = client
        .query(
            "SELECT pg_terminate_backend(pid) FROM pg_locks
             WHERE locktype = 'advisory' AND granted AND objsubid = 2
               AND classid = ($1::int4)::oid AND objid = (hashtext($2))::oid",
            &[&OWNER_LOCK, &schema],
        )
        .await
        .map(|rows| rows.len() as u64)
        .map_err(map_pg_err);
    drop(client);
    let _ = driver.await;
    result
}

/// Returns the database server's current write-ahead log position in bytes, for tests that
/// measure how much a store writes.
///
/// # Errors
///
/// Returns an error when the server can't be reached.
#[cfg(feature = "conformance")]
pub async fn wal_position(url: &str) -> Result<u64, StoreError> {
    let target = conn::parse_target(url, None)?;
    let (client, driver) = conn::connect(&target).await?;
    let result = client
        .query_one("SELECT (pg_current_wal_lsn() - '0/0'::pg_lsn)::bigint", &[])
        .await
        .map(|row| u64_of(row.get(0)))
        .map_err(map_pg_err);
    drop(client);
    let _ = driver.await;
    result
}

/// Returns a fingerprint of every row version in `schema`, which changes whenever a row is
/// inserted, updated or deleted, for tests that check a store writes nothing.
///
/// # Errors
///
/// Returns an error when the server can't be reached or the schema name is invalid.
#[cfg(feature = "conformance")]
pub async fn row_versions(url: &str, schema: &str) -> Result<String, StoreError> {
    if schema.is_empty()
        || !schema
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return Err(StoreError::Db(format!(
            "invalid PostgreSQL schema name '{schema}'"
        )));
    }
    let target = conn::parse_target(url, None)?;
    let (client, driver) = conn::connect(&target).await?;
    let result = async {
        let tables = client
            .query(
                "SELECT table_name::text FROM information_schema.tables
                 WHERE table_schema = $1 AND table_type = 'BASE TABLE'
                 ORDER BY table_name",
                &[&schema],
            )
            .await
            .map_err(map_pg_err)?;
        let mut fingerprint = String::new();
        for row in tables {
            let table: String = row.get(0);
            let versions = client
                .query_one(
                    &format!(
                        "SELECT COALESCE(string_agg(xmin::text || ':' || ctid::text, ',' ORDER BY ctid), '')
                         FROM \"{schema}\".\"{table}\""
                    ),
                    &[],
                )
                .await
                .map_err(map_pg_err)?;
            let versions: String = versions.get(0);
            fingerprint.push_str(&format!("{table}={versions};"));
        }
        Ok(fingerprint)
    }
    .await;
    drop(client);
    let _ = driver.await;
    result
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_schema_version_tracks_sqlite() {
        assert_eq!(super::SCHEMA_VERSION, super::super::sqlite::SCHEMA_VERSION);
    }
}
