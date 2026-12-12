# Borril — Minimal Storage Specification (`v0.1`)

Borril persists all durable state behind a narrow async `BorrilStore` trait.

- **Implemented (`v0.1`):** **`SqliteStore`** powered by bundled **`rusqlite`** (SQLite WAL mode + FTS5) for single-node embedded/local-daemon deployments.
- **Planned:** **PostgreSQL backend** (`PostgresStore`) for multi-node / high-concurrency deployments and off-critical-path **`.jsonl.zst` cold archival** of historical turns.

All seven tables derive strictly from [`core-cycle.md`](core-cycle.md), [`memory-spec.md`](memory-spec.md), [`compression.md`](compression.md), and [`protocol.md`](protocol.md).

---

## 1. The Seven Tables (`SqliteStore`)

### 1.1 `instances` (Actor State, CAS Fence, Leases, Compaction Anchor & Timers)
```sql
CREATE TABLE IF NOT EXISTS instances (
    instance_id             TEXT PRIMARY KEY,       -- "{template_id}:{key}"
    template_id             TEXT NOT NULL,
    lifecycle               TEXT NOT NULL,          -- 'hibernated' | 'active' | 'suspended' | 'sealing'
    fence                   INTEGER NOT NULL DEFAULT 0,
    owner_pid               INTEGER,                -- NULL when hibernated/suspended
    owner_boot_id           TEXT,                   -- UUID generated on borrild boot (defeats PID reuse)
    lease_expires_at_ms     INTEGER,
    history_version         INTEGER NOT NULL DEFAULT 0,
    checkpoint_seq          INTEGER NOT NULL DEFAULT 0, -- O(1) append-only compaction replay anchor
    compaction_summary      TEXT,                   -- Layer 2 summary of entries with seq <= checkpoint_seq
    next_frame_seq          INTEGER NOT NULL DEFAULT 1,
    next_event_seq          INTEGER NOT NULL DEFAULT 1,
    host_truth_baseline     TEXT NOT NULL DEFAULT '{}',
    core_profile_json       TEXT NOT NULL DEFAULT '{}',
    suspended_state_json    TEXT,                   -- populated only when lifecycle = 'suspended'
    dirty_tokens            INTEGER NOT NULL DEFAULT 0,
    dirty_turns             INTEGER NOT NULL DEFAULT 0,
    tainted                 INTEGER NOT NULL DEFAULT 0, -- cross-compaction persistent taint bit
    last_active_at_ms       INTEGER NOT NULL,
    wake_at_ms              INTEGER,                -- optional earliest wakeup time honored by wake-on-boot
    updated_at_ms           INTEGER NOT NULL
);

-- O(due) timer & crash-reaper scans (never full-table JSON scans)
CREATE INDEX IF NOT EXISTS idx_instances_wake  ON instances (wake_at_ms)          WHERE wake_at_ms IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_instances_lease ON instances (lease_expires_at_ms) WHERE lifecycle IN ('active', 'sealing');
```

### 1.2 `frame_entries` (Immutable Append-Only Linear Timeline)
```sql
CREATE TABLE IF NOT EXISTS frame_entries (
    instance_id          TEXT NOT NULL REFERENCES instances(instance_id) ON DELETE CASCADE,
    seq                  INTEGER NOT NULL,
    turn_id              TEXT NOT NULL,
    kind_json            TEXT NOT NULL,     -- serialized FrameEntryKind
    metadata_json        TEXT NOT NULL DEFAULT '{}', -- owner-tracked: tainted, interrupted, is_gate_feedback, is_steer, timestamp_ms
    sealed               INTEGER NOT NULL DEFAULT 0,
    created_at_ms        INTEGER NOT NULL,
    PRIMARY KEY (instance_id, seq)
);

CREATE INDEX IF NOT EXISTS idx_frame_turn ON frame_entries (instance_id, turn_id);
```
- **Append-Only Compaction Anchor:** `frame_entries` rows are never mutated or deleted during compaction. Compaction updates `instances.checkpoint_seq` and `instances.compaction_summary`; hydration replays entries after `checkpoint_seq` (preserving exact original `seq` numbers via `FrameLog::from_persisted`).
- **Cold Archival (`Planned`):** Exporting rows with `sealed = 1` older than a retention window to `.jsonl.zst` archives off the critical path is planned.

### 1.3 `mailbox` (Durable FIFO Inbox, Idempotency & Poison-Pill Dead-Lettering)
```sql
CREATE TABLE IF NOT EXISTS mailbox (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    instance_id     TEXT NOT NULL,
    turn_id         TEXT NOT NULL DEFAULT '',
    idempotency_key TEXT,
    envelope_json   TEXT NOT NULL,          -- serialized Envelope
    status          TEXT NOT NULL DEFAULT 'queued', -- 'queued' | 'claimed' | 'done' | 'failed'
    attempts        INTEGER NOT NULL DEFAULT 0,
    max_attempts    INTEGER NOT NULL DEFAULT 5,
    created_at_ms   INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_mailbox_fifo ON mailbox (instance_id, status, id);
CREATE UNIQUE INDEX IF NOT EXISTS idx_mailbox_idemp ON mailbox (instance_id, idempotency_key) WHERE idempotency_key IS NOT NULL;
```
- **Atomic Idempotency:** Enqueue runs `INSERT OR IGNORE` inside an `IMMEDIATE` transaction so duplicate host retries with the same `idempotency_key` never double-enqueue or suffer TOCTOU races.
- **Crash-Loop Dead-Lettering (`FailureCode::PoisonMessage`):** Every claim increments `attempts`. If a message crashes the daemon repeatedly until `attempts >= max_attempts` (default `5`, configurable via `SqliteStore::with_max_attempts` or `enqueue_mailbox_with_max_attempts`), the boot crash reaper marks the row `'failed'` and emits a durable terminal `TurnOutcome::Failed { code: FailureCode::PoisonMessage, .. }` outbox event instead of crash-looping forever.

### 1.4 `durable_events` (Transactional Event Outbox)
```sql
CREATE TABLE IF NOT EXISTS durable_events (
    instance_id   TEXT NOT NULL,
    event_seq     INTEGER NOT NULL,
    turn_id       TEXT NOT NULL,
    event_json    TEXT NOT NULL,            -- serialized HostEvent
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY (instance_id, event_seq)
);
```
Committed inside the **same SQL transaction** as `instances` / `frame_entries` updates — powering guaranteed reconnect replay via `instance.events_since(after_seq)`.

### 1.5 `vault_entries` + `vault_fts` (Episodic Memory + 0-LLM FTS5)
```sql
CREATE TABLE IF NOT EXISTS vault_entries (
    id               TEXT PRIMARY KEY,
    namespace        TEXT NOT NULL,         -- instance_id (isolated) or read-only shared namespace
    category         TEXT NOT NULL,         -- 'evergreen' | 'episodic'
    content          TEXT NOT NULL,
    source_turn_id   TEXT NOT NULL,         -- provenance audit link
    confidence       REAL NOT NULL DEFAULT 1.0,
    citation_count   INTEGER NOT NULL DEFAULT 0,
    last_cited_at_ms INTEGER,
    created_at_ms    INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_vault_ns ON vault_entries (namespace);

-- SQLite 0-LLM FTS5 index kept in sync via triggers (Postgres tsvector + GIN: Planned)
CREATE VIRTUAL TABLE IF NOT EXISTS vault_fts USING fts5(
    content,
    content='vault_entries',
    content_rowid='rowid',
    tokenize='porter unicode61'
);
```
*(Optional `embedding_blob` hybrid vector retrieval and TTL `expires_at_ms` pruning remain **Planned**.)*

### 1.6 `artifacts` (Spilled Tool Outputs & Reserved Bookmark Key)
```sql
CREATE TABLE IF NOT EXISTS artifacts (
    artifact_id   TEXT PRIMARY KEY,
    instance_id   TEXT NOT NULL,
    turn_id       TEXT NOT NULL,
    bookmark_key  TEXT,                     -- reserved for Planned Context Bookmarking (e.g. 's1.t2', 'm1')
    content_type  TEXT NOT NULL,
    byte_len      INTEGER NOT NULL,
    sha256        TEXT NOT NULL,
    content       TEXT NOT NULL,            -- inline SQLite storage in v0.1; external storage_ref Planned
    created_at_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_artifacts_inst ON artifacts (instance_id, created_at_ms DESC);
CREATE UNIQUE INDEX IF NOT EXISTS idx_artifacts_bookmark ON artifacts (instance_id, bookmark_key) WHERE bookmark_key IS NOT NULL;
```

### 1.7 `traces` (Append-Only Observability, Token/Cost Accounting & Query Log)
```sql
CREATE TABLE IF NOT EXISTS traces (
    id                 INTEGER PRIMARY KEY AUTOINCREMENT,
    instance_id        TEXT NOT NULL,
    turn_id            TEXT NOT NULL,
    root_turn_id       TEXT NOT NULL,
    step_index         INTEGER NOT NULL,
    event_type         TEXT NOT NULL,       -- 'model_call' | 'tool_call' | 'gate_check' | 'compaction' | 'subagent'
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
```

---

## 2. Core Transactional Patterns

### 2.1 CAS Lease Claim (Hydration)
```sql
UPDATE instances
SET lifecycle           = 'active',
    fence               = fence + 1,
    owner_pid           = :pid,
    owner_boot_id       = :boot_id,
    lease_expires_at_ms = :now_ms + :lease_ms,
    updated_at_ms       = :now_ms
WHERE instance_id = :id
  AND (
      lifecycle IN ('hibernated', 'suspended')
      OR lease_expires_at_ms < :now_ms
  )
RETURNING *;
```
If 0 rows return, another active owner holds a live lease.

### 2.2 Fenced Atomic Commit (Every `Effect::Persist*`)
Every persist operation runs inside one `IMMEDIATE` SQL transaction asserting `WHERE instance_id = :id AND fence = :expected_fence`:
1. Assert fence on `instances` (0 rows affected → rollback and return `KernelEvent::FenceLost`).
2. Insert new `frame_entries` rows and `durable_events` outbox rows.
3. Update `instances` (`next_frame_seq`, `next_event_seq`, `history_version`, `checkpoint_seq`, `compaction_summary`, `core_profile_json`, `dirty_tokens`, `lifecycle`, `suspended_state_json`, `lease_expires_at_ms`).
4. Commit.

### 2.3 Boot Crash Reaper, Expired-Lease Takeover & Wake-on-Boot
Runs automatically at runtime startup (`BorrilRuntime::builder().build().await` awaits `reap_and_wake()`, and `BorrilRuntime::new` schedules a startup sweep; explicit `reap_orphans_on_boot()` remains available):
1. Query `instances WHERE lifecycle IN ('active', 'sealing') AND (lease_expires_at_ms IS NULL OR lease_expires_at_ms < :now_ms)`.
   - **Expired leases only:** A booting process NEVER steals a valid, unexpired lease held by another live process sharing the same WAL database.
2. For each expired Instance:
   - Transition `lifecycle = 'hibernated'` (or `'suspended'` if `suspended_state_json IS NOT NULL`), bump `fence += 1`, and clear `owner_pid`/`owner_boot_id`/`lease_expires_at_ms`.
   - Inspect any `mailbox` rows still in `status = 'claimed'`:
     - Increment `attempts`. If `attempts >= max_attempts`: mark `'dead_letter'` and append a durable `TurnOutcome::Failed { code: FailureCode::PoisonMessage }` event.
     - Otherwise: reset to `'queued'` so the turn retries cleanly (with deterministic UUIDv5 repair closing any dangling `tool_calls` on next hydration).
3. The same `'claimed'` reconciliation runs inside `claim_and_hydrate` when taking over an expired lease, and inside `release_lease_on_crash_fenced` when an actor panics in-process.
4. **Wake-on-Boot (`wake_queued_instances`):** After reaping, the runtime queries instances with `'queued'` mailbox rows (excluding `'suspended'` instances and honoring `wake_at_ms IS NULL OR wake_at_ms <= :now_ms`) and hydrates/wakes them with bounded concurrency.

---

## 3. SQLite Production Tuning, Migrations & Retention GC

Applied on every SQLite connection open in `SqliteStore`:
```sql
PRAGMA journal_mode = WAL;
PRAGMA synchronous = FULL;      -- default for durable persist-before-execute; configurable to NORMAL via SqliteOptions
PRAGMA foreign_keys = ON;
PRAGMA busy_timeout = 5000;
PRAGMA temp_store = MEMORY;
PRAGMA cache_size = -4000;      -- ~4 MiB page cache
PRAGMA mmap_size = 16777216;    -- 16 MiB mmap
```
- **Serialized `IMMEDIATE` Writer & Transient Busy Classification:** All mutating transactions acquire `TransactionBehavior::Immediate` over a serialized connection (`Arc<Mutex<Connection>>`), honoring `busy_timeout = 5000` cleanly. `SQLITE_BUSY`/`SQLITE_LOCKED` map to `StoreError::Busy` (retried with exponential backoff by the runtime) rather than being conflated with `StoreError::FenceLost`.
- **Versioned Migrations (`PRAGMA user_version`):** `SqliteStore` runs transactional, numbered migrations tracked by `PRAGMA user_version` (`SCHEMA_VERSION = 2`), inspecting `PRAGMA table_info(...)` before additive `ALTER TABLE` upgrades and propagating all genuine SQLite errors (`SQLITE_FULL`, `SQLITE_IOERR`, etc.).
- **Retention / Garbage Collection (`BorrilRuntime::gc`):** `RetentionPolicy` prunes old rows from `artifacts`, `traces`, `durable_events`, settled `mailbox` rows (`done`/`failed`/`dead_letter` — never `queued`/`claimed`), and optionally pre-checkpoint `frame_entries` (`seq < instances.checkpoint_seq`), returning deleted counts in `GcStats`.
- **Clean Shutdown Checkpoint:** Graceful daemon shutdown runs `PRAGMA wal_checkpoint(TRUNCATE)` within the bounded shutdown deadline after draining active actors.
