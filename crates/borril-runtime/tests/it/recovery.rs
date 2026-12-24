use borril_kernel::{
    EntryMetadata, Envelope, FailureCode, FrameEntry, FrameEntryKind, GateVerdict, HostEvent,
    InstanceId, PendingToolCall, SenderRef, StopReason, TokenUsage, ToolCallResult, TrustLevel,
    TurnOutcome,
};
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::{
    ActorContext, AgentDef, BlockedReason, BorrilRuntime, BorrilStore, SqliteStore, ToolCx,
    ToolError, TypedToolAdapter, VerifierGateHandler, tool_fn,
};
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn envelope(turn_id: &str, now_ms: u64) -> Envelope {
    Envelope {
        turn_id: turn_id.into(),
        port_id: "ask".into(),
        sender: SenderRef::Host,
        payload: json!({"text": "resume test"}),
        attachments: Vec::new(),
        host_truth: None,
        timestamp_ms: now_ms,
        preamble: Vec::new(),
        provenance: Default::default(),
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

async fn wait_for_terminal(runtime: &BorrilRuntime, id: &InstanceId) -> HostEvent {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            for record in runtime.events_since(id, 0, 20).await.unwrap() {
                if matches!(record.event, HostEvent::TurnFinished { .. }) {
                    return record.event;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("a terminal event should be observable in the durable outbox")
}

#[tokio::test]
async fn expired_work_recovers_with_late_template_beyond_first_queue_page() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let now = now_ms();
    for number in 0..257 {
        let id = InstanceId::new("a-missing", format!("{number:03}"));
        store
            .enqueue_mailbox(&id, &envelope("missing-template", now), None)
            .await
            .unwrap();
    }
    let future = InstanceId::new("z-restored", "future-lease");
    let queued = InstanceId::new("z-restored", "queued");
    store
        .enqueue_mailbox(&future, &envelope("future-turn", now), None)
        .await
        .unwrap();
    store
        .enqueue_mailbox(&queued, &envelope("queued-turn", now), None)
        .await
        .unwrap();
    let lease = store
        .claim_and_hydrate(&future, "previous-boot", 60_000, now)
        .await
        .unwrap();
    store
        .pop_mailbox_fenced(&future, lease.fence)
        .await
        .unwrap()
        .unwrap();

    let model_turn = vec![
        ProviderEvent::TextDelta("recovered".into()),
        ProviderEvent::Completed {
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
        },
    ];
    let runtime = BorrilRuntime::builder()
        .store(store.clone())
        .provider(Arc::new(ScriptedProvider::new(
            "scripted",
            vec![model_turn; 2],
        )))
        .build()
        .await
        .unwrap();
    let template = AgentDef::work("z-restored")
        .model("scripted/demo")
        .into_template_spec(&HashMap::new(), None)
        .unwrap();
    runtime.register_template(template).await.unwrap();
    assert!(matches!(
        wait_for_terminal(&runtime, &queued).await,
        HostEvent::TurnFinished {
            outcome: TurnOutcome::Completed { .. },
            ..
        }
    ));
    let existing = runtime.inspect(&future).await.unwrap().unwrap();
    assert_eq!(existing.mailbox_claimed, 1);
    assert!(
        runtime
            .events_since(&future, 0, 20)
            .await
            .unwrap()
            .is_empty()
    );
    store
        .renew_lease_fenced(&future, lease.fence, now - 1, now)
        .await
        .unwrap();
    assert!(matches!(
        wait_for_terminal(&runtime, &future).await,
        HostEvent::TurnFinished {
            outcome: TurnOutcome::Completed { .. },
            ..
        }
    ));
    runtime.shutdown().await;
}

#[tokio::test]
async fn recovery_required_is_durable_and_the_protected_turn_is_not_replayed() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let id = InstanceId::new("agent", "external-effect");
    let now = now_ms();
    let turn_id = "ambiguous-tool";
    store
        .enqueue_mailbox(&id, &envelope(turn_id, now), Some("request"))
        .await
        .unwrap();
    let lease = store
        .claim_and_hydrate(&id, "previous-boot", 60_000, now)
        .await
        .unwrap();
    store
        .pop_mailbox_fenced(&id, lease.fence)
        .await
        .unwrap()
        .unwrap();
    store
        .append_frame_fenced(
            &id,
            lease.fence,
            &[FrameEntry {
                seq: 1,
                turn_id: turn_id.into(),
                kind: FrameEntryKind::AssistantToolCalls {
                    text: None,
                    calls: vec![PendingToolCall::new("call-1", "send_email", json!({}))],
                    reasoning_blocks: Vec::new(),
                },
                metadata: EntryMetadata::default(),
            }],
            &[],
            None,
            60_000,
            now,
        )
        .await
        .unwrap();
    let runtime = BorrilRuntime::builder()
        .store(store.clone())
        .build()
        .await
        .unwrap();
    store
        .renew_lease_fenced(&id, lease.fence, now - 1, now)
        .await
        .unwrap();
    assert!(
        matches!(wait_for_terminal(&runtime, &id).await, HostEvent::TurnFinished {
        turn_id: ended, outcome: TurnOutcome::Failed { code: FailureCode::RecoveryRequired, .. },
    } if ended == turn_id)
    );
    assert_eq!(runtime.reap_and_wake().await.unwrap(), (Vec::new(), 0));
    assert_eq!(runtime.events_since(&id, 0, 20).await.unwrap().len(), 1);
    let state = runtime.inspect(&id).await.unwrap().unwrap();
    assert_eq!(
        (
            state.mailbox_queued,
            state.mailbox_claimed,
            state.mailbox_dead_letter
        ),
        (0, 0, 1)
    );
    runtime.shutdown().await;
}

struct PassingGate;

#[async_trait::async_trait]
impl VerifierGateHandler for PassingGate {
    async fn verify(&self, _: &ActorContext, _: &str, _: &serde_json::Value, _: u8) -> GateVerdict {
        GateVerdict::Pass {
            normalized_output: None,
        }
    }
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct NoArgs {}

#[tokio::test]
async fn a_session_that_cannot_run_says_why_and_runs_once_it_can() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let ids =
        ["absent", "toolless", "gateless", "ready"].map(|agent| InstanceId::new(agent, "ada"));
    for id in &ids {
        store
            .enqueue_mailbox(id, &envelope("waiting", now_ms()), None)
            .await
            .unwrap();
    }
    let script =
        |turns| ScriptedProvider::new("scripted", vec![ScriptedProvider::text("hi"); turns]);
    let runtime = BorrilRuntime::builder()
        .store(store.clone())
        .provider(Arc::new(script(4)))
        .build()
        .await
        .unwrap();
    let template = |name: &str| {
        AgentDef::new(name)
            .model("scripted/m")
            .into_template_spec(&HashMap::new(), None)
            .unwrap()
    };
    let mut toolless = template("toolless");
    let lookup = tool_fn("lookup", |_: NoArgs, _: ToolCx| async {
        Ok::<_, ToolError>("found".to_string())
    });
    toolless.tools.push(TypedToolAdapter::new(lookup).spec());
    let mut gateless = template("gateless");
    gateless.ports[0].id = "ask".into();
    gateless.ports[0].has_verifier_gate = true;
    for spec in [toolless, gateless, template("ready")] {
        runtime.register_template(spec).await.unwrap();
    }
    runtime.reap_and_wake().await.unwrap();

    let expected = [
        (BlockedReason::AgentNotRegistered, "absent"),
        (BlockedReason::ToolsMissing, "lookup"),
        (BlockedReason::GateMissing, "ask"),
    ];
    for (id, (reason, missing)) in ids.iter().zip(expected) {
        let blocked = runtime.blocked(id).await.unwrap().unwrap();
        assert_eq!(blocked.reason, reason, "{blocked:?}");
        assert_eq!(blocked.missing, [missing]);
        assert_eq!(runtime.pending_messages(id).await.unwrap(), 1);
    }
    let status = runtime.recovery_status();
    assert_eq!(status.blocked_sessions, 3, "{status:?}");
    wait_for_terminal(&runtime, &ids[3]).await;
    assert_eq!(runtime.blocked(&ids[3]).await.unwrap(), None);

    runtime.register_template(template("absent")).await.unwrap();
    runtime
        .register_typed_tool(tool_fn("lookup", |_: NoArgs, _: ToolCx| async {
            Ok::<_, ToolError>("found".to_string())
        }))
        .await;
    runtime.register_gate("ask", Arc::new(PassingGate)).await;
    for id in &ids {
        let ended = wait_for_terminal(&runtime, id).await;
        assert!(
            matches!(
                ended,
                HostEvent::TurnFinished {
                    outcome: TurnOutcome::Completed { .. },
                    ..
                }
            ),
            "{id:?}: {ended:?}"
        );
        assert_eq!(runtime.blocked(id).await.unwrap(), None);
    }
    runtime.reap_and_wake().await.unwrap();
    assert_eq!(runtime.recovery_status().blocked_sessions, 0);
    runtime.shutdown().await;
}

async fn answering(store: Arc<SqliteStore>, reply: &str) -> BorrilRuntime {
    BorrilRuntime::builder()
        .store(store)
        .provider(Arc::new(ScriptedProvider::new(
            "scripted",
            vec![ScriptedProvider::text(reply)],
        )))
        .agent(AgentDef::new("agent").model("scripted/demo"))
        .build()
        .await
        .unwrap()
}

async fn finished_turns(store: &SqliteStore, id: &InstanceId) -> Vec<String> {
    store
        .events_since(id, 0, 100)
        .await
        .unwrap()
        .into_iter()
        .filter(|record| matches!(record.event, HostEvent::TurnFinished { .. }))
        .map(|record| record.turn_id)
        .collect()
}

#[tokio::test]
async fn a_message_sent_while_a_dead_owner_holds_the_lease_is_kept_and_answered_once() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let runtime = answering(store.clone(), "answered").await;
    let session = runtime.session("agent", "ada");
    let id = session.instance_id().clone();
    store
        .claim_and_hydrate(&id, "dead-boot", 2_000, now_ms())
        .await
        .unwrap();

    let first = session
        .send_with_idempotency("hello", "request-1")
        .await
        .expect("the message is stored although another owner still holds the lease");
    let retry = session
        .send_with_idempotency("hello", "request-1")
        .await
        .unwrap();
    assert_eq!(retry.turn_id(), first.turn_id());
    let turn_id = first.turn_id().to_string();
    let result = tokio::time::timeout(Duration::from_secs(10), first.collect_result())
        .await
        .expect("the turn runs once the lease expires")
        .unwrap();
    assert_eq!(result.text, "answered");
    assert_eq!(finished_turns(&store, &id).await, [turn_id]);
    runtime.shutdown().await;
}

#[tokio::test]
async fn a_message_for_a_session_another_live_owner_runs_ends_with_that_owners_outcome() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let owner = answering(store.clone(), "answered by the owner").await;
    let other = answering(store.clone(), "never used").await;
    let id = owner.session("agent", "ada").instance_id().clone();
    owner.prewarm(&id).await.unwrap();

    let turn = other.session("agent", "ada").send("hello").await.unwrap();
    let turn_id = turn.turn_id().to_string();
    let result = tokio::time::timeout(Duration::from_secs(10), turn.collect_result())
        .await
        .expect("the sender sees the outcome the owner stored")
        .unwrap();
    assert_eq!(result.text, "answered by the owner");
    assert_eq!(finished_turns(&store, &id).await, [turn_id]);
    other.shutdown().await;
    owner.shutdown().await;
}

const DECODED_COLUMNS: [(&str, &str); 5] = [
    ("frame_entries", "kind_json"),
    ("instances", "core_profile_json"),
    ("instances", "core_profile_baseline_json"),
    ("instances", "host_truth_baseline"),
    ("instances", "suspended_state_json"),
];

async fn store_a_finished_step(store: &dyn BorrilStore, id: &InstanceId) {
    let lease = store
        .claim_and_hydrate(id, "earlier-boot", 1_000, 1)
        .await
        .unwrap();
    let said = FrameEntry {
        seq: 1,
        turn_id: "earlier".into(),
        kind: FrameEntryKind::AssistantText {
            text: "hello".into(),
            reasoning_blocks: Vec::new(),
        },
        metadata: EntryMetadata::default(),
    };
    store
        .append_frame_fenced(id, lease.fence, &[said], &[], None, 1_000, 1)
        .await
        .unwrap();
    store
        .release_lease_fenced(id, lease.fence, "hibernated", 2)
        .await
        .unwrap();
}

async fn a_session_that_cannot_be_read_is_reported_until_it_can(
    store: Arc<dyn BorrilStore>,
    sql: impl AsyncFn(String),
) {
    let runtime = BorrilRuntime::builder()
        .store(store.clone())
        .provider(Arc::new(ScriptedProvider::new(
            "scripted",
            vec![ScriptedProvider::text("hi"); DECODED_COLUMNS.len()],
        )))
        .agent(AgentDef::new("agent").model("scripted/demo"))
        .maintenance(false)
        .build()
        .await
        .unwrap();
    for (table, column) in DECODED_COLUMNS {
        let id = InstanceId::new("agent", column);
        store_a_finished_step(store.as_ref(), &id).await;
        store
            .enqueue_mailbox(&id, &envelope(column, now_ms()), None)
            .await
            .unwrap();
        let row = format!("WHERE instance_id = '{}'", id.canonical());
        sql(format!(
            "CREATE TABLE kept_{column} AS SELECT {column} AS was FROM {table} {row};
             UPDATE {table} SET {column} = '{{' {row}"
        ))
        .await;
        for sweep in 0..3 {
            runtime.reap_and_wake().await.unwrap();
            let blocked = runtime.blocked(&id).await.unwrap();
            assert_eq!(
                blocked.map(|blocked| blocked.reason),
                Some(BlockedReason::LoadFailed),
                "{column} in sweep {sweep}"
            );
            assert_eq!(runtime.recovery_status().blocked_sessions, 1);
            let far_ahead = u64::MAX >> 2;
            let leased = store
                .list_own_leases_page(runtime.boot_id(), far_ahead, 10, None)
                .await
                .unwrap();
            assert!(
                leased.iter().all(|(leased, _)| *leased != id),
                "{column}: a failed load takes no lease"
            );
        }
        sql(format!(
            "UPDATE {table} SET {column} = (SELECT was FROM kept_{column}) {row}"
        ))
        .await;
        runtime.reap_and_wake().await.unwrap();
        let ended = wait_for_terminal(&runtime, &id).await;
        assert!(
            matches!(
                ended,
                HostEvent::TurnFinished {
                    outcome: TurnOutcome::Completed { .. },
                    ..
                }
            ),
            "{column}: {ended:?}"
        );
        assert_eq!(runtime.blocked(&id).await.unwrap(), None);
    }
    runtime.shutdown().await;
}

#[tokio::test]
async fn an_unreadable_session_is_reported_until_it_can_be_read() {
    let path = std::env::temp_dir().join(format!(
        "borril-unreadable-{}.db",
        uuid::Uuid::new_v4().simple()
    ));
    let store = Arc::new(SqliteStore::open_file(&path).unwrap());
    let sql = async |text: String| {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.busy_timeout(Duration::from_secs(5)).unwrap();
        conn.execute_batch(&text).unwrap();
    };
    a_session_that_cannot_be_read_is_reported_until_it_can(store, sql).await;
    let _ = std::fs::remove_file(&path);
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreadable_session_is_reported_until_it_can_be_read_on_postgres() {
    let Some(url) = crate::pg_support::url() else {
        return;
    };
    let schema = crate::pg_support::PgSchema::new(&url);
    let store = Arc::new(schema.open().await);
    let (client, connection) = tokio_postgres::connect(&url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    client
        .batch_execute(&format!("SET search_path TO \"{}\"", schema.schema))
        .await
        .unwrap();
    let sql = async |text: String| client.batch_execute(&text).await.unwrap();
    a_session_that_cannot_be_read_is_reported_until_it_can(store, sql).await;
}

#[tokio::test]
async fn a_lease_the_store_will_not_release_is_reported() {
    let path =
        std::env::temp_dir().join(format!("borril-stuck-{}.db", uuid::Uuid::new_v4().simple()));
    let store = Arc::new(SqliteStore::open_file(&path).unwrap());
    let runtime = BorrilRuntime::builder()
        .store(store.clone())
        .provider(Arc::new(ScriptedProvider::new(
            "scripted",
            vec![ScriptedProvider::text("hi")],
        )))
        .agent(AgentDef::new("agent").model("scripted/demo"))
        .maintenance(false)
        .build()
        .await
        .unwrap();
    let id = InstanceId::new("agent", "ada");
    store
        .claim_and_hydrate(&id, runtime.boot_id(), 60_000, now_ms())
        .await
        .unwrap();
    store
        .enqueue_mailbox(&id, &envelope("waiting", now_ms()), None)
        .await
        .unwrap();
    let sql = |text: &str| {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.busy_timeout(Duration::from_secs(5)).unwrap();
        conn.execute_batch(text).unwrap();
    };
    sql(
        "CREATE TRIGGER stuck BEFORE UPDATE OF owner_boot_id ON instances
         BEGIN SELECT RAISE(ABORT, 'disk full'); END",
    );
    for _ in 0..2 {
        runtime.reap_and_wake().await.unwrap();
        let blocked = runtime.blocked(&id).await.unwrap().unwrap();
        assert_eq!(blocked.reason, BlockedReason::LoadFailed);
        assert!(blocked.detail.contains("disk full"), "{blocked:?}");
    }
    sql("DROP TRIGGER stuck");
    runtime.reap_and_wake().await.unwrap();
    wait_for_terminal(&runtime, &id).await;
    assert_eq!(runtime.blocked(&id).await.unwrap(), None);
    runtime.shutdown().await;
    let _ = std::fs::remove_file(&path);
}

const UNREADABLE_RESULT: &str = r#"{"ToolResult":{"from":"a later build"}}"#;

async fn leave_a_turn_with_a_stored_result(store: &dyn BorrilStore, id: &InstanceId, now: u64) {
    store
        .enqueue_mailbox(id, &envelope(&id.key, now), None)
        .await
        .unwrap();
    let lease = store
        .claim_and_hydrate(id, "previous-boot", 1, now - 10_000)
        .await
        .unwrap();
    store
        .pop_mailbox_fenced(id, lease.fence)
        .await
        .unwrap()
        .unwrap();
    let entry = |seq, kind| FrameEntry {
        seq,
        turn_id: id.key.clone(),
        kind,
        metadata: EntryMetadata::default(),
    };
    let call = PendingToolCall::new("call-1", "lookup", json!({}));
    let result = ToolCallResult::new(
        "call-1",
        "lookup",
        json!("found"),
        false,
        TrustLevel::Trusted,
        None,
    );
    let calls = FrameEntryKind::AssistantToolCalls {
        text: None,
        calls: vec![call],
        reasoning_blocks: Vec::new(),
    };
    store
        .append_frame_fenced(
            id,
            lease.fence,
            &[
                entry(1, calls),
                entry(2, FrameEntryKind::ToolResult(result)),
            ],
            &[],
            None,
            1,
            now - 10_000,
        )
        .await
        .unwrap();
}

async fn an_unreadable_entry_ends_only_its_own_turn(
    store: Arc<dyn BorrilStore>,
    unreadable: &InstanceId,
    healthy: &InstanceId,
) {
    let runtime = BorrilRuntime::builder()
        .store(store)
        .provider(Arc::new(ScriptedProvider::new(
            "scripted",
            vec![ScriptedProvider::text("recovered")],
        )))
        .agent(AgentDef::new("agent").model("scripted/demo"))
        .build()
        .await
        .expect("one unreadable entry does not keep the runtime from starting");
    let failed = wait_for_terminal(&runtime, unreadable).await;
    assert!(
        matches!(
            failed,
            HostEvent::TurnFinished {
                outcome: TurnOutcome::Failed {
                    code: FailureCode::RecoveryRequired,
                    ..
                },
                ..
            }
        ),
        "{failed:?}"
    );
    let recovered = wait_for_terminal(&runtime, healthy).await;
    assert!(
        matches!(
            recovered,
            HostEvent::TurnFinished {
                outcome: TurnOutcome::Completed { .. },
                ..
            }
        ),
        "{recovered:?}"
    );
    runtime.shutdown().await;
}

#[tokio::test]
async fn one_unreadable_entry_does_not_stop_recovery() {
    let path = std::env::temp_dir().join(format!(
        "borril-unreadable-{}.db",
        uuid::Uuid::new_v4().simple()
    ));
    let store = Arc::new(SqliteStore::open_file(&path).unwrap());
    let unreadable = InstanceId::new("agent", "a-unreadable");
    let healthy = InstanceId::new("agent", "b-healthy");
    for id in [&unreadable, &healthy] {
        leave_a_turn_with_a_stored_result(store.as_ref(), id, now_ms()).await;
    }
    let changed = rusqlite::Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE frame_entries SET kind_json = ?1 WHERE instance_id = ?2 AND seq = 2",
            [UNREADABLE_RESULT, &unreadable.canonical()],
        )
        .unwrap();
    assert_eq!(changed, 1);
    an_unreadable_entry_ends_only_its_own_turn(store, &unreadable, &healthy).await;
    let _ = std::fs::remove_file(&path);
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_unreadable_entry_does_not_stop_recovery_on_postgres() {
    let Some(url) = crate::pg_support::url() else {
        return;
    };
    let schema = crate::pg_support::PgSchema::new(&url);
    let store = Arc::new(schema.open().await);
    let unreadable = InstanceId::new("agent", "a-unreadable");
    let healthy = InstanceId::new("agent", "b-healthy");
    for id in [&unreadable, &healthy] {
        leave_a_turn_with_a_stored_result(store.as_ref(), id, now_ms()).await;
    }
    let (client, connection) = tokio_postgres::connect(&url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    let changed = client
        .execute(
            &format!(
                "UPDATE \"{}\".frame_entries SET kind_json = $1 WHERE instance_id = $2 AND seq = 2",
                schema.schema
            ),
            &[&UNREADABLE_RESULT, &unreadable.canonical()],
        )
        .await
        .unwrap();
    assert_eq!(changed, 1);
    an_unreadable_entry_ends_only_its_own_turn(store, &unreadable, &healthy).await;
}
