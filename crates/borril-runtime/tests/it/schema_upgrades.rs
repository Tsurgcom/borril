use borril_kernel::{
    BudgetPolicy, CoreProfile, CoreProfileSchema, CoreProfileSlotSpec, EntryMetadata, Envelope,
    FrameEntryKind, HostEvent, Limit, Permission, StopReason, SuspendedSnapshot, TokenUsage,
    TurnOutcome,
};
use borril_providers::{ModelPricing, ProviderEvent, ScriptedProvider};
use borril_runtime::prelude::*;
use borril_runtime::store::InstanceListQuery;
use borril_runtime::store::upgrade::CURRENT_SCHEMA_VERSION;
use borril_runtime::{BorrilStore, SqliteOptions, SqliteStore, UpgradePolicy};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const FIRST_RELEASED_VERSION: i32 = 16;

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn sqlite_fixture(version: i32) -> PathBuf {
    fixture_dir().join(format!("schema/v{version}.sqlite.sql"))
}

fn postgres_fixture(version: i32) -> PathBuf {
    fixture_dir().join(format!("schema/v{version}.postgres.sql"))
}

fn released_versions() -> std::ops::Range<i32> {
    FIRST_RELEASED_VERSION..CURRENT_SCHEMA_VERSION
}

#[test]
fn every_released_schema_version_has_fixtures() {
    for version in released_versions() {
        for path in [sqlite_fixture(version), postgres_fixture(version)] {
            assert!(
                path.is_file(),
                "{} is missing. Bumping SCHEMA_VERSION needs fixtures of the version it replaces: \
                 check out the last commit with schema version {version} into a scratch directory \
                 (git archive or a worktree), copy tests/fixtures/schema/generate.rs into its \
                 crates/borril-runtime/examples/, run it with `cargo run -p borril-runtime \
                 --features postgres --example generate -- DB_PATH` and with \
                 `-- 'pg:postgres://URL#borril_fixture'`, then save `sqlite3 DB_PATH .dump` \
                 followed by `PRAGMA user_version={version};` as v{version}.sqlite.sql, and \
                 `pg_dump --schema=borril_fixture --inserts --no-owner --no-privileges`, with \
                 the SET, \\restrict and CREATE SCHEMA lines removed and the schema name replaced \
                 by __SCHEMA__, as v{version}.postgres.sql",
                path.display()
            );
        }
    }
}

fn load_sqlite_fixture(version: i32, dir: &Path) -> PathBuf {
    let path = dir.join(format!("v{version}.db"));
    let sql = std::fs::read_to_string(sqlite_fixture(version)).unwrap();
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(&sql).unwrap();
    conn.pragma_update(None, "user_version", version).unwrap();
    drop(conn);
    path
}

struct Scratch(PathBuf);

impl Scratch {
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch() -> Scratch {
    let dir =
        std::env::temp_dir().join(format!("borril-upgrade-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    Scratch(dir)
}

fn sqlite_rows(path: &Path) -> Vec<String> {
    let conn = rusqlite::Connection::open(path).unwrap();
    let tables: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let mut rows = Vec::new();
    for table in tables {
        let mut stmt = conn.prepare(&format!("SELECT * FROM \"{table}\"")).unwrap();
        let width = stmt.column_count();
        let mut found: Vec<String> = stmt
            .query_map([], |r| {
                let values: Vec<rusqlite::types::Value> =
                    (0..width).map(|i| r.get(i)).collect::<Result<_, _>>()?;
                Ok(format!("{table}: {values:?}"))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        found.sort();
        rows.extend(found);
    }
    rows
}

fn sqlite_columns(path: &Path, table: &str) -> Vec<String> {
    rusqlite::Connection::open(path)
        .unwrap()
        .prepare(&format!("SELECT name FROM pragma_table_info('{table}')"))
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn assert_no_taint_columns(columns: &[String]) {
    assert!(!columns.is_empty());
    for gone in ["tainted", "taint_cleared_through_seq"] {
        assert!(!columns.iter().any(|c| c == gone), "{gone} in {columns:?}");
    }
}

fn sqlite_version(path: &Path) -> i32 {
    rusqlite::Connection::open(path)
        .unwrap()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap()
}

#[derive(Deserialize, JsonSchema)]
struct NoteArgs {
    /// The note.
    text: String,
}

#[derive(Deserialize, JsonSchema)]
struct NoArgs {}

fn say(text: &str) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::TextDelta(text.into()),
        ProviderEvent::Completed {
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage {
                input_tokens: 1_000,
                output_tokens: 100,
                ..Default::default()
            },
        },
    ]
}

async fn fixture_runtime(store: Arc<dyn BorrilStore>) -> BorrilRuntime {
    let rt = BorrilRuntime::builder()
        .store(store)
        .lease_duration(Duration::from_secs(1))
        .schedule_sweep_interval(Duration::from_secs(3600))
        .provider(Arc::new(ScriptedProvider::new(
            "pa",
            vec![say("noted"), say("still here"), say("bob three")],
        )))
        .provider(Arc::new(ScriptedProvider::new("ph", vec![])))
        .provider(Arc::new(ScriptedProvider::new(
            "pb",
            vec![say("carol one"), say("carol two"), say("carol three")],
        )))
        .tool(
            tool_fn("write_note", |args: NoteArgs, _cx: ToolCx| async move {
                Ok::<_, ToolError>(format!("wrote {}", args.text))
            })
            .description("Write a note.")
            .permission(Permission::Ask),
        )
        .tool(
            tool_fn("pause", |_: NoArgs, _cx: ToolCx| async move {
                Ok::<_, ToolError>("resumed".to_string())
            })
            .description("Wait."),
        )
        .agent(
            AgentDef::new("assistant")
                .model("pa/m1")
                .instructions("ASSISTANT")
                .tools(["write_note"])
                .subagents(["helper"])
                .switchable_models(["pa/m2"]),
        )
        .agent(
            AgentDef::new("helper")
                .model("ph/m1")
                .instructions("HELPER"),
        )
        .agent(
            AgentDef::new("busy")
                .model("pb/m1")
                .instructions("BUSY")
                .tools(["pause"]),
        )
        .build()
        .await
        .unwrap();
    rt.register_pricing(
        "m1",
        ModelPricing {
            input_per_mtok_usd: 3.0,
            cached_read_per_mtok_usd: 0.3,
            cache_write_per_mtok_usd: 3.75,
            output_per_mtok_usd: 15.0,
            reasoning_per_mtok_usd: None,
        },
    );
    rt
}

async fn the_upgraded_fixture_still_works(store: Arc<dyn BorrilStore>) {
    for (artifact_id, trusted) in [("upgraded_trusted", true), ("upgraded_untrusted", false)] {
        store
            .store_artifact(&borril_runtime::store::ArtifactRecord {
                artifact_id: artifact_id.into(),
                instance_id: "assistant:alice".into(),
                turn_id: "turn_upgraded".into(),
                bookmark_key: None,
                content_type: "text/plain".into(),
                byte_len: 2,
                sha256: "0".repeat(64),
                content: "ok".into(),
                created_at_ms: 1,
                trusted,
            })
            .await
            .unwrap();
        let loaded = store.load_artifact(artifact_id).await.unwrap().unwrap();
        assert_eq!(loaded.trusted, trusted, "{artifact_id}");
    }
    let rt = fixture_runtime(store).await;

    let listed = rt
        .list_instances(
            &InstanceListQuery {
                limit: 50,
                ..Default::default()
            },
            false,
        )
        .await
        .unwrap();
    let mut ids: Vec<String> = listed.iter().map(|i| i.instance_id.clone()).collect();
    ids.sort();
    assert_eq!(ids.len(), 4, "{ids:?}");
    assert!(ids.contains(&"assistant:alice".to_string()));
    assert!(ids.contains(&"assistant:bob".to_string()));
    assert!(ids.contains(&"busy:carol".to_string()));
    assert!(ids.iter().any(|id| id.starts_with("helper:sub_")));

    let alice = rt.session("assistant", "alice");
    let before = alice.export().await.unwrap().expect("alice exports");
    let state = before.state.as_ref().expect("alice has state");
    assert_eq!(
        state.compaction_summary.as_deref(),
        Some("SUMMARY: alice talked about alpha and beta.")
    );
    assert!(state.suspended.is_some());
    let history = serde_json::to_string(&before.history).unwrap();
    assert!(history.contains("delegated"), "{history}");
    assert_eq!(before.vault.len(), 1);
    assert_eq!(before.schedules.len(), 1);
    assert_eq!(before.subagents.len(), 1);
    assert!(
        before
            .traces
            .iter()
            .map(|t| t.cost_microdollars)
            .sum::<i64>()
            > 0
    );

    let resumed = alice
        .approve("approve_w1")
        .await
        .expect("the suspended v16 turn resumes")
        .collect_result()
        .await
        .unwrap();
    assert_eq!(resumed.text, "noted");
    let next = alice.run("are you there").await.unwrap();
    assert_eq!(next.text, "still here");
    let after = alice.export().await.unwrap().unwrap();
    let history = serde_json::to_string(&after.history).unwrap();
    assert!(history.contains("wrote remember the milk"), "{history}");
    let state = after.state.as_ref().unwrap();
    assert!(state.suspended.is_none());
    assert_eq!(
        state.compaction_summary.as_deref(),
        Some("SUMMARY: alice talked about alpha and beta.")
    );

    let alice_id = InstanceId::new("assistant", "alice");
    let recalled = rt.vault_recall(&alice_id, "milk", 5).await.unwrap();
    assert_eq!(recalled.len(), 1);
    assert_eq!(recalled[0].content, "alice likes oat milk");
    let issued = rt
        .issue_client_token(&alice_id, Default::default())
        .await
        .unwrap();
    assert_eq!(
        rt.client_grant(&issued.token).await.unwrap(),
        Some(issued.grant)
    );

    let bob = rt
        .session("assistant", "bob")
        .export()
        .await
        .unwrap()
        .unwrap();
    let bob_history = serde_json::to_string(&bob.history).unwrap();
    assert!(bob_history.contains("bob two"), "{bob_history}");
    assert!(!bob_history.contains("bob one"), "{bob_history}");
    let bob_id = InstanceId::new("assistant", "bob");
    assert!(!rt.model_status(&bob_id).await.unwrap().overridden);
    let switched = rt.switch_model(&bob_id, "m2", None).await.unwrap();
    assert_eq!(switched.previous.model, "m1");
    let stored = rt.inspect(&bob_id).await.unwrap().unwrap();
    assert_eq!(stored.model_override.unwrap().model, "m2");

    let carol = rt.session("busy", "carol");
    let reply = carol.run("after the upgrade").await.unwrap();
    assert!(reply.text.starts_with("carol"), "{}", reply.text);
    let carol_export = carol.export().await.unwrap().unwrap();
    assert!(
        carol_export
            .messages
            .iter()
            .all(|m| m.status != "claimed" && m.status != "queued"),
        "{:?}",
        carol_export
            .messages
            .iter()
            .map(|m| (&m.status, &m.envelope.payload))
            .collect::<Vec<_>>()
    );
    let carol_history = serde_json::to_string(&carol_export.history).unwrap();
    assert!(carol_history.contains("queued message"), "{carol_history}");
    rt.shutdown().await;
}

#[tokio::test]
async fn each_sqlite_fixture_upgrades_with_a_verified_backup_and_keeps_working() {
    for version in released_versions() {
        let dir = scratch();
        let path = load_sqlite_fixture(version, dir.path());
        let rows_before = sqlite_rows(&path);

        let report = SqliteStore::upgrade_file(&path).unwrap();
        assert_eq!((report.from, report.to), (version, CURRENT_SCHEMA_VERSION));
        assert_eq!(
            report.steps.len(),
            usize::try_from(CURRENT_SCHEMA_VERSION - version).unwrap()
        );
        let backup = report.backup.expect("a backup was taken");
        assert_eq!(
            backup,
            dir.path()
                .join(format!("v{version}.db.schema{version}.bak"))
        );
        assert_eq!(sqlite_version(&backup), version);
        assert_eq!(sqlite_rows(&backup), rows_before);
        assert_eq!(sqlite_version(&path), CURRENT_SCHEMA_VERSION);
        assert_no_taint_columns(&sqlite_columns(&path, "instances"));

        let again = SqliteStore::upgrade_file(&path).unwrap();
        assert_eq!(
            (again.from, again.to, again.backup),
            (CURRENT_SCHEMA_VERSION, CURRENT_SCHEMA_VERSION, None)
        );

        let store = Arc::new(SqliteStore::open_file(&path).unwrap());
        the_upgraded_fixture_still_works(store).await;
    }
}

#[test]
fn a_failing_sqlite_step_leaves_the_version_and_every_row_unchanged() {
    for version in released_versions() {
        let dir = scratch();
        let path = load_sqlite_fixture(version, dir.path());
        let rows_before = sqlite_rows(&path);
        let error =
            SqliteStore::upgrade_file_with(&path, Some("SELECT no_such_column FROM instances"))
                .unwrap_err()
                .to_string();
        assert!(error.contains("no_such_column"), "{error}");
        assert_eq!(sqlite_version(&path), version);
        assert_eq!(sqlite_rows(&path), rows_before);
    }
}

const TAINTED_APPROVAL_OUTCOME: &str = r#"{"Suspended":{"interaction":{"interaction_id":"taint_gate_c1","kind":"tainted_tool_approval","on_steer":"Cancel"}}}"#;
const TAINTED_APPROVAL_EVENT: &str = r#"{"TurnSuspended":{"turn_id":"turn_t","interaction":{"interaction_id":"taint_gate_c1","kind":"tainted_tool_approval","on_steer":"Cancel"}}}"#;

fn assert_approvals_renamed(stored: &[String]) {
    assert!(!stored.is_empty());
    for json in stored {
        assert!(!json.contains("tainted_tool_approval"), "{json}");
        let value: Value = serde_json::from_str(json).unwrap();
        let interaction = value
            .as_object()
            .and_then(|o| o.values().next())
            .map(|v| &v["interaction"])
            .unwrap();
        assert_eq!(interaction["kind"], "tool_approval", "{json}");
        assert_eq!(interaction["on_steer"], "Keep", "{json}");
        assert_eq!(interaction["interaction_id"], "taint_gate_c1", "{json}");
    }
}

#[test]
fn a_sqlite_upgrade_turns_stored_tainted_approvals_into_tool_approvals() {
    let dir = scratch();
    let path = load_sqlite_fixture(18, dir.path());
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute(
        "UPDATE subagents SET outcome_json = ?1",
        [TAINTED_APPROVAL_OUTCOME],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO durable_events (instance_id, event_seq, turn_id, event_json, created_at_ms)
         VALUES ('assistant:alice', 999, 'turn_t', ?1, 1)",
        [TAINTED_APPROVAL_EVENT],
    )
    .unwrap();
    drop(conn);

    SqliteStore::upgrade_file(&path).unwrap();
    let conn = rusqlite::Connection::open(&path).unwrap();
    let mut stored: Vec<String> = conn
        .prepare("SELECT outcome_json FROM subagents")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    stored.push(
        conn.query_row(
            "SELECT event_json FROM durable_events WHERE event_seq = 999",
            [],
            |r| r.get(0),
        )
        .unwrap(),
    );
    assert_approvals_renamed(&stored);
}

#[tokio::test]
async fn a_sqlite_upgrade_carries_the_last_day_of_traces_into_the_spend_ledger() {
    let dir = scratch();
    let path = load_sqlite_fixture(19, dir.path());
    let now = borril_runtime::time::now_epoch_ms();
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute(
        "UPDATE traces SET created_at_ms = ?1",
        [i64::try_from(now - 60_000).unwrap()],
    )
    .unwrap();
    let expected: i64 = conn
        .query_row(
            "SELECT SUM(cost_microdollars) FROM traces
             WHERE instance_id = 'assistant:alice'
                OR instance_id IN (SELECT instance_id FROM subagents
                                   WHERE root_id = 'assistant:alice')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(expected > 0);
    conn.execute(
        "INSERT INTO traces (instance_id, turn_id, root_turn_id, step_index, event_type,
                             cost_microdollars, payload_json, created_at_ms)
         VALUES ('assistant:alice', 'turn_old', 'turn_old', 1, 'model_call', 777, '{}', 1)",
        [],
    )
    .unwrap();
    drop(conn);

    SqliteStore::upgrade_file(&path).unwrap();
    let store = SqliteStore::open_file(&path).unwrap();
    let spent: u64 = store
        .spend_since("alice", now - borril_runtime::DAILY_WINDOW_MS)
        .await
        .unwrap()
        .iter()
        .map(|bucket| bucket.cost_microdollars)
        .sum();
    assert_eq!(spent, u64::try_from(expected).unwrap());
    assert!(
        store
            .spend_since("alice", 0)
            .await
            .unwrap()
            .iter()
            .all(|b| b.start_ms > 0)
    );
}

fn tainted_alice_suspension(stored: &str) -> String {
    let mut snapshot: Value = serde_json::from_str(stored).unwrap();
    let gate = json!({
        "interaction_id": "taint_gate_w1",
        "kind": "tainted_tool_approval",
        "prompt": "Approve side-effecting tool 'write_note' while session contains untrusted external input?",
        "payload": {"call_id": "w1", "tool_name": "write_note", "args": {"text": "remember the milk"}},
        "on_steer": "Cancel",
    });
    snapshot["interaction"] = gate.clone();
    snapshot["resume_point"]["ToolBatch"]["interaction_id"] = json!("taint_gate_w1");
    snapshot["batch_slots"][0]["AwaitingResume"]["interaction"] = gate;
    snapshot["tainted"] = json!(true);
    snapshot["pending_profile_patches"] = json!([
        {"Upsert": {"slot": "facts", "key": "milk", "value": "unapproved oat milk"}},
        {"Upsert": {"slot": "facts", "key": "colour", "value": "approved blue"}},
    ]);
    snapshot["approved_profile_patches"] = json!([1]);
    serde_json::to_string(&snapshot).unwrap()
}

async fn the_upgraded_taint_gate_resumes_as_a_tool_approval(store: Arc<dyn BorrilStore>) {
    let rt = BorrilRuntime::builder()
        .store(store)
        .lease_duration(Duration::from_secs(1))
        .provider(Arc::new(ScriptedProvider::new("pa", vec![say("noted")])))
        .tool(
            tool_fn("write_note", |args: NoteArgs, _cx: ToolCx| async move {
                Ok::<_, ToolError>(format!("wrote {}", args.text))
            })
            .description("Write a note.")
            .permission(Permission::Ask),
        )
        .agent(
            AgentDef::new("assistant")
                .model("pa/m1")
                .instructions("ASSISTANT")
                .tools(["write_note"])
                .core_profile_schema(CoreProfileSchema {
                    max_total_chars: 1_000,
                    slots: vec![CoreProfileSlotSpec {
                        name: "facts".into(),
                        max_entries: 10,
                        max_entry_chars: 100,
                    }],
                }),
        )
        .build()
        .await
        .unwrap();

    let alice = rt.session("assistant", "alice");
    let before = alice.export().await.unwrap().unwrap();
    let waiting = &before.state.as_ref().unwrap().suspended.as_ref().unwrap()["interaction"];
    assert_eq!(waiting["interaction_id"], "taint_gate_w1");
    assert_eq!(waiting["kind"], "tool_approval");
    assert_eq!(waiting["on_steer"], "Keep");
    assert_eq!(waiting["payload"]["call_id"], "w1");
    assert_eq!(waiting["payload"]["tool_name"], "write_note");

    let _ = alice.steer("please hurry").await.unwrap();
    let still_waiting = alice.export().await.unwrap().unwrap();
    assert_eq!(
        still_waiting
            .state
            .as_ref()
            .unwrap()
            .suspended
            .as_ref()
            .unwrap()["interaction"]["interaction_id"],
        "taint_gate_w1"
    );

    let resumed = alice
        .approve("taint_gate_w1")
        .await
        .expect("the turn suspended on a taint gate resumes")
        .collect_result()
        .await
        .unwrap();
    assert_eq!(resumed.text, "noted");

    let after = alice.export().await.unwrap().unwrap();
    let history = serde_json::to_string(&after.history).unwrap();
    assert!(history.contains("wrote remember the milk"), "{history}");
    let state = after.state.as_ref().unwrap();
    assert!(state.suspended.is_none());
    let facts = state
        .core_profile
        .slots
        .get("facts")
        .cloned()
        .unwrap_or_default();
    assert_eq!(
        facts.into_iter().collect::<Vec<_>>(),
        vec![("colour".to_string(), "approved blue".to_string())]
    );
    rt.shutdown().await;
}

#[tokio::test]
async fn a_sqlite_turn_suspended_on_a_taint_gate_resumes_after_the_upgrade() {
    let dir = scratch();
    let path = load_sqlite_fixture(18, dir.path());
    let conn = rusqlite::Connection::open(&path).unwrap();
    let stored: String = conn
        .query_row(
            "SELECT suspended_state_json FROM instances WHERE instance_id = 'assistant:alice'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    conn.execute(
        "UPDATE instances SET tainted = 1, suspended_state_json = ?1
         WHERE instance_id = 'assistant:alice'",
        [tainted_alice_suspension(&stored)],
    )
    .unwrap();
    drop(conn);

    SqliteStore::upgrade_file(&path).unwrap();
    let rows = sqlite_rows(&path);
    assert!(
        !rows.iter().any(|r| r.contains("tainted_tool_approval")),
        "{rows:?}"
    );
    let store = Arc::new(SqliteStore::open_file(&path).unwrap());
    the_upgraded_taint_gate_resumes_as_a_tool_approval(store).await;
    let rows = sqlite_rows(&path);
    assert!(!rows.iter().any(|r| r.contains("tainted_tool_approval")));
}

#[test]
fn a_fresh_sqlite_database_has_no_taint_columns() {
    let dir = scratch();
    let path = dir.path().join("fresh.db");
    drop(SqliteStore::open_file(&path).unwrap());
    assert_no_taint_columns(&sqlite_columns(&path, "instances"));
}

#[test]
fn development_upgrades_on_open_after_a_backup_and_never_overwrites_one() {
    let version = FIRST_RELEASED_VERSION;
    let dir = scratch();
    let path = load_sqlite_fixture(version, dir.path());
    let rows_before = sqlite_rows(&path);
    drop(SqliteStore::open_file(&path).unwrap());
    let backup = dir
        .path()
        .join(format!("v{version}.db.schema{version}.bak"));
    assert_eq!(sqlite_version(&backup), version);
    assert_eq!(sqlite_rows(&backup), rows_before);
    assert_eq!(sqlite_version(&path), CURRENT_SCHEMA_VERSION);

    let other = scratch();
    let path = load_sqlite_fixture(version, other.path());
    std::fs::write(
        other
            .path()
            .join(format!("v{version}.db.schema{version}.bak")),
        b"older",
    )
    .unwrap();
    let error = SqliteStore::open_file(&path).err().unwrap().to_string();
    assert!(error.contains("already exists"), "{error}");
    assert_eq!(sqlite_version(&path), version);
}

#[test]
fn production_refuses_an_older_sqlite_database_until_it_is_upgraded() {
    let version = FIRST_RELEASED_VERSION;
    let dir = scratch();
    let path = load_sqlite_fixture(version, dir.path());
    let explicit = SqliteOptions {
        upgrade: UpgradePolicy::Explicit,
        ..SqliteOptions::default()
    };
    let error = SqliteStore::open_file_with_options(&path, explicit.clone())
        .err()
        .unwrap()
        .to_string();
    assert!(error.contains("borrild upgrade --db"), "{error}");
    assert_eq!(sqlite_version(&path), version);
    assert!(
        !dir.path()
            .join(format!("v{version}.db.schema{version}.bak"))
            .exists()
    );

    SqliteStore::upgrade_file(&path).unwrap();
    SqliteStore::open_file_with_options(&path, explicit).unwrap();
}

#[tokio::test]
async fn the_production_builder_refuses_an_older_sqlite_database() {
    let dir = scratch();
    let path = load_sqlite_fixture(FIRST_RELEASED_VERSION, dir.path());
    let error = BorrilRuntime::builder()
        .profile(borril_runtime::Profile::Production)
        .sqlite_file(&path)
        .build()
        .await
        .err()
        .unwrap()
        .to_string();
    assert!(error.contains("borrild upgrade --db"), "{error}");
}

#[test]
fn every_open_path_refuses_a_newer_sqlite_database() {
    let dir = scratch();
    let path = dir.path().join("newer.db");
    drop(SqliteStore::open_file(&path).unwrap());
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION + 1)
        .unwrap();
    drop(conn);
    let errors = [
        SqliteStore::open_file(&path).err().unwrap().to_string(),
        SqliteStore::open_file_with_options(
            &path,
            SqliteOptions {
                upgrade: UpgradePolicy::Explicit,
                ..SqliteOptions::default()
            },
        )
        .err()
        .unwrap()
        .to_string(),
        SqliteStore::open_file_read_only(&path)
            .err()
            .unwrap()
            .to_string(),
        SqliteStore::upgrade_file(&path).unwrap_err().to_string(),
    ];
    for error in errors {
        assert!(
            error.contains("newer than this build") && error.contains("upgrade Borril"),
            "{error}"
        );
    }
    assert_eq!(sqlite_version(&path), CURRENT_SCHEMA_VERSION + 1);
}

fn golden<T: DeserializeOwned>(name: &str) -> Vec<T> {
    let path = fixture_dir().join(format!("stored_json/v16/{name}.json"));
    let values: Vec<Value> =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert!(!values.is_empty(), "{}", path.display());
    values
        .into_iter()
        .map(|v| {
            serde_json::from_value(v.clone())
                .unwrap_or_else(|e| panic!("{name} as written by v16 no longer reads: {e}\n{v}"))
        })
        .collect()
}

#[test]
fn every_blob_v16_stored_still_reads() {
    let envelopes: Vec<Envelope> = golden("envelope");
    assert!(
        envelopes
            .iter()
            .any(|e| e.payload.to_string().contains("queued message"))
    );
    let kinds: Vec<FrameEntryKind> = golden("frame_entry_kind");
    assert_eq!(kinds.len(), 16);
    let _: Vec<EntryMetadata> = golden("entry_metadata");
    let _: Vec<CoreProfile> = golden("core_profile");
    let _: Vec<HostEvent> = golden("host_event");
    let outcomes: Vec<TurnOutcome> = golden("turn_outcome");
    assert!(matches!(outcomes[0], TurnOutcome::Completed { .. }));
    let suspended: Vec<SuspendedSnapshot> = golden("suspended_snapshot");
    let snapshot = serde_json::to_value(&suspended[0]).unwrap();
    assert_eq!(snapshot["interaction"]["interaction_id"], "approve_w1");
    assert_eq!(snapshot["step_index"], 1);
}

#[test]
fn step_limits_v16_wrote_read_as_unlimited_or_their_value() {
    let path = fixture_dir().join("stored_json/v16/budget_policy.json");
    let policies: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let default: BudgetPolicy = serde_json::from_value(policies["default"].clone()).unwrap();
    assert_eq!(default.max_steps_per_turn, Limit::Unlimited);
    assert_eq!(default.max_turn_spend_microdollars, Limit::Unset);
    let capped: BudgetPolicy = serde_json::from_value(policies["capped"].clone()).unwrap();
    assert_eq!(capped.max_steps_per_turn, Limit::At(20));
    assert_eq!(
        serde_json::to_value(&capped).unwrap()["max_steps_per_turn"],
        json!(20)
    );
}

#[cfg(feature = "postgres")]
mod postgres {
    use super::*;
    use crate::pg_support::PgSchema;
    use borril_runtime::{PostgresOptions, PostgresStore};

    async fn client(url: &str) -> tokio_postgres::Client {
        let (client, connection) = tokio_postgres::connect(url, tokio_postgres::NoTls)
            .await
            .unwrap();
        tokio::spawn(connection);
        client
    }

    async fn load(url: &str, schema: &str, version: i32) {
        let sql = std::fs::read_to_string(postgres_fixture(version))
            .unwrap()
            .replace("__SCHEMA__", schema);
        let client = client(url).await;
        client
            .batch_execute(&format!(
                "CREATE SCHEMA \"{schema}\"; SET search_path TO \"{schema}\";"
            ))
            .await
            .unwrap();
        client.batch_execute(&sql).await.unwrap();
    }

    async fn rows(url: &str, schema: &str) -> Vec<String> {
        let client = client(url).await;
        let tables: Vec<String> = client
            .query(
                "SELECT table_name::text FROM information_schema.tables
                 WHERE table_schema = $1 AND table_type = 'BASE TABLE' ORDER BY 1",
                &[&schema],
            )
            .await
            .unwrap()
            .iter()
            .map(|r| r.get(0))
            .collect();
        let mut all = Vec::new();
        for table in tables {
            let mut found: Vec<String> = client
                .query(
                    &format!("SELECT row_to_json(t)::text FROM \"{schema}\".\"{table}\" t"),
                    &[],
                )
                .await
                .unwrap()
                .iter()
                .map(|r| format!("{table}: {}", r.get::<_, String>(0)))
                .collect();
            found.sort();
            all.extend(found);
        }
        all
    }

    async fn instance_columns(url: &str, schema: &str) -> Vec<String> {
        client(url)
            .await
            .query(
                "SELECT column_name::text FROM information_schema.columns
                 WHERE table_schema = $1 AND table_name = 'instances'",
                &[&schema],
            )
            .await
            .unwrap()
            .iter()
            .map(|r| r.get(0))
            .collect()
    }

    #[tokio::test]
    async fn a_postgres_upgrade_turns_stored_tainted_approvals_into_tool_approvals() {
        let Some(url) = crate::pg_support::url() else {
            return;
        };
        let schema = PgSchema::new(&url);
        load(&url, &schema.schema, 18).await;
        let pg = client(&url).await;
        let name = &schema.schema;
        pg.execute(
            &format!("UPDATE \"{name}\".subagents SET outcome_json = $1"),
            &[&TAINTED_APPROVAL_OUTCOME],
        )
        .await
        .unwrap();
        pg.execute(
            &format!(
                "INSERT INTO \"{name}\".durable_events
                 (instance_id, event_seq, turn_id, event_json, created_at_ms)
                 VALUES ('assistant:alice', 999, 'turn_t', $1, 1)"
            ),
            &[&TAINTED_APPROVAL_EVENT],
        )
        .await
        .unwrap();

        PostgresStore::upgrade(&url, &options(&schema, UpgradePolicy::Explicit))
            .await
            .unwrap();
        let mut stored: Vec<String> = pg
            .query(
                &format!("SELECT outcome_json FROM \"{name}\".subagents"),
                &[],
            )
            .await
            .unwrap()
            .iter()
            .map(|r| r.get(0))
            .collect();
        stored.push(
            pg.query_one(
                &format!("SELECT event_json FROM \"{name}\".durable_events WHERE event_seq = 999"),
                &[],
            )
            .await
            .unwrap()
            .get(0),
        );
        assert_approvals_renamed(&stored);
    }

    #[tokio::test]
    async fn a_postgres_turn_suspended_on_a_taint_gate_resumes_after_the_upgrade() {
        let Some(url) = crate::pg_support::url() else {
            return;
        };
        let schema = PgSchema::new(&url);
        load(&url, &schema.schema, 18).await;
        let pg = client(&url).await;
        let name = &schema.schema;
        let stored: String = pg
            .query_one(
                &format!(
                    "SELECT suspended_state_json FROM \"{name}\".instances
                     WHERE instance_id = 'assistant:alice'"
                ),
                &[],
            )
            .await
            .unwrap()
            .get(0);
        pg.execute(
            &format!(
                "UPDATE \"{name}\".instances SET tainted = 1, suspended_state_json = $1
                 WHERE instance_id = 'assistant:alice'"
            ),
            &[&tainted_alice_suspension(&stored)],
        )
        .await
        .unwrap();

        let explicit = options(&schema, UpgradePolicy::Explicit);
        PostgresStore::upgrade(&url, &explicit).await.unwrap();
        let stored = rows(&url, name).await;
        assert!(
            !stored.iter().any(|r| r.contains("tainted_tool_approval")),
            "{stored:?}"
        );
        let store = PostgresStore::connect_with_options(&url, explicit)
            .await
            .unwrap();
        the_upgraded_taint_gate_resumes_as_a_tool_approval(Arc::new(store)).await;
        let stored = rows(&url, name).await;
        assert!(!stored.iter().any(|r| r.contains("tainted_tool_approval")));
    }

    #[tokio::test]
    async fn a_fresh_postgres_schema_has_no_taint_columns() {
        let Some(url) = crate::pg_support::url() else {
            return;
        };
        let schema = PgSchema::new(&url);
        let store =
            PostgresStore::connect_with_options(&url, options(&schema, UpgradePolicy::Explicit))
                .await
                .unwrap();
        drop(store);
        assert_no_taint_columns(&instance_columns(&url, &schema.schema).await);
    }

    fn options(schema: &PgSchema, upgrade: UpgradePolicy) -> PostgresOptions {
        PostgresOptions {
            schema: Some(schema.schema.clone()),
            max_connections: 4,
            upgrade,
        }
    }

    #[tokio::test]
    async fn each_postgres_fixture_upgrades_and_keeps_working() {
        let Some(url) = crate::pg_support::url() else {
            return;
        };
        for version in released_versions() {
            let schema = PgSchema::new(&url);
            load(&url, &schema.schema, version).await;
            let explicit = options(&schema, UpgradePolicy::Explicit);
            let status = PostgresStore::schema_status(&url, &explicit).await.unwrap();
            assert_eq!(
                (status.current, status.target),
                (version, CURRENT_SCHEMA_VERSION)
            );
            let refused = PostgresStore::connect_with_options(&url, explicit.clone())
                .await
                .err()
                .unwrap()
                .to_string();
            assert!(refused.contains("borrild upgrade --db"), "{refused}");

            let report = PostgresStore::upgrade(&url, &explicit).await.unwrap();
            assert_eq!((report.from, report.to), (version, CURRENT_SCHEMA_VERSION));
            assert!(report.backup.is_none());
            let again = PostgresStore::upgrade(&url, &explicit).await.unwrap();
            assert_eq!(
                (again.from, again.to),
                (CURRENT_SCHEMA_VERSION, CURRENT_SCHEMA_VERSION)
            );

            let columns = instance_columns(&url, &schema.schema).await;
            assert_no_taint_columns(&columns);
            let store = PostgresStore::connect_with_options(&url, explicit)
                .await
                .unwrap();
            the_upgraded_fixture_still_works(Arc::new(store)).await;
        }
    }

    #[tokio::test]
    async fn a_failing_postgres_step_leaves_the_version_and_every_row_unchanged() {
        let Some(url) = crate::pg_support::url() else {
            return;
        };
        for version in released_versions() {
            let schema = PgSchema::new(&url);
            load(&url, &schema.schema, version).await;
            let before = rows(&url, &schema.schema).await;
            let opts = options(&schema, UpgradePolicy::Explicit);
            let error = PostgresStore::upgrade_with(
                &url,
                &opts,
                Some("SELECT no_such_column FROM instances"),
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(error.contains("no_such_column"), "{error}");
            let status = PostgresStore::schema_status(&url, &opts).await.unwrap();
            assert_eq!(status.current, version);
            assert_eq!(rows(&url, &schema.schema).await, before);
        }
    }

    #[tokio::test]
    async fn every_postgres_open_path_refuses_a_newer_schema() {
        let Some(url) = crate::pg_support::url() else {
            return;
        };
        let schema = PgSchema::new(&url);
        drop(schema.open().await);
        client(&url)
            .await
            .batch_execute(&format!(
                "UPDATE \"{}\".borril_schema SET version = {}",
                schema.schema,
                CURRENT_SCHEMA_VERSION + 1
            ))
            .await
            .unwrap();
        for policy in [UpgradePolicy::Automatic, UpgradePolicy::Explicit] {
            let error = PostgresStore::connect_with_options(&url, options(&schema, policy))
                .await
                .err()
                .unwrap()
                .to_string();
            assert!(
                error.contains("newer than this build") && error.contains("upgrade Borril"),
                "{error}"
            );
        }
        let error = PostgresStore::upgrade(&url, &options(&schema, UpgradePolicy::Explicit))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("newer than this build"), "{error}");
    }
}
