#![cfg(feature = "postgres")]

use crate::pg_support::PgSchema;
use async_trait::async_trait;
use borril_kernel::{
    EntryMetadata, Envelope, FrameEntry, FrameEntryKind, HostEvent, InstanceId, SenderRef,
    TokenUsage, TurnOutcome,
};
use borril_runtime::store::conformance::{ConformanceBackend, run_conformance};
use borril_runtime::{
    ArtifactRecord, BorrilStore, NotebookDoc, NotebookWriter, PostgresStore, Schedule,
    ScheduleCreator, ScheduleKind, StoreError, VaultEntry,
};
use serde_json::json;

struct Postgres(String);

#[async_trait]
impl ConformanceBackend for Postgres {
    type Store = PostgresStore;
    type Location = PgSchema;

    async fn create(&self) -> (PostgresStore, PgSchema) {
        let schema = PgSchema::new(&self.0);
        (schema.open().await, schema)
    }

    async fn reopen(&self, store: PostgresStore, location: &PgSchema) -> PostgresStore {
        drop(store);
        location.open().await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_conforms() {
    let Some(url) = crate::pg_support::url() else {
        return;
    };
    run_conformance(&Postgres(url)).await;
}

fn envelope(turn_id: &str, ts: u64) -> Envelope {
    Envelope {
        turn_id: turn_id.into(),
        port_id: "chat".into(),
        sender: SenderRef::Host,
        payload: json!({"text": turn_id}),
        attachments: Vec::new(),
        host_truth: None,
        timestamp_ms: ts,
        preamble: Vec::new(),
        provenance: Default::default(),
    }
}

fn user_entry(seq: u64, turn_id: &str) -> FrameEntry {
    FrameEntry {
        seq,
        turn_id: turn_id.into(),
        kind: FrameEntryKind::UserInput {
            port_id: "chat".into(),
            payload: json!("hi"),
            attachments: Vec::new(),
        },
        metadata: EntryMetadata::default(),
    }
}

fn finished(turn_id: &str) -> HostEvent {
    HostEvent::TurnFinished {
        turn_id: turn_id.into(),
        outcome: TurnOutcome::Completed {
            output: json!({"text": "ok"}),
            usage: TokenUsage::default(),
        },
        cost: None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_claims_from_two_handles_lease_an_instance_once() {
    let Some(url) = crate::pg_support::url() else {
        return;
    };
    let schema = PgSchema::new(&url);
    let (a, b) = (schema.open().await, schema.open().await);
    for round in 0..20u64 {
        let id = InstanceId::new("assistant", format!("race{round}"));
        let (ra, rb) = tokio::join!(
            a.claim_and_hydrate(&id, "boot-a", 60_000, 1_000),
            b.claim_and_hydrate(&id, "boot-b", 60_000, 1_000),
        );
        let won = [&ra, &rb].iter().filter(|r| r.is_ok()).count();
        assert_eq!(won, 1, "round {round}: {ra:?} / {rb:?}");
        let lost = if ra.is_ok() { rb } else { ra };
        assert!(matches!(lost, Err(StoreError::AlreadyLeased { .. })));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_only_connection_reads_refuses_writes_and_names_a_missing_schema() {
    let Some(url) = crate::pg_support::url() else {
        return;
    };
    let schema = PgSchema::new(&url);
    let options = || borril_runtime::PostgresOptions {
        schema: Some(schema.schema.clone()),
        max_connections: 2,
        ..borril_runtime::PostgresOptions::default()
    };
    let missing = PostgresStore::connect_read_only(&url, options())
        .await
        .err()
        .unwrap()
        .to_string();
    assert!(
        missing.contains("is missing or holds no Borril store") && !missing.contains("upgrading"),
        "{missing}"
    );
    let status = PostgresStore::schema_status(&url, &options())
        .await
        .unwrap();
    assert_eq!(status.current, 0);
    let writer = schema.open().await;
    let id = InstanceId::new("assistant", "ada");
    writer
        .claim_and_hydrate(&id, "boot", 30_000, 1_000)
        .await
        .unwrap();
    let reader = PostgresStore::connect_read_only(&url, options())
        .await
        .unwrap();
    let rows = reader
        .list_instances(&borril_runtime::InstanceListQuery {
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
            .enqueue_mailbox(&id, &envelope("t", 2_000), None)
            .await
            .is_err()
    );
    drop((writer, reader));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stale_fence_cannot_commit_after_another_handle_takes_over() {
    let Some(url) = crate::pg_support::url() else {
        return;
    };
    let schema = PgSchema::new(&url);
    let (a, b) = (schema.open().await, schema.open().await);
    let id = InstanceId::new("assistant", "stale");
    let old = a
        .claim_and_hydrate(&id, "boot-a", 100, 1_000)
        .await
        .unwrap();
    let new = b
        .claim_and_hydrate(&id, "boot-b", 60_000, 5_000)
        .await
        .unwrap();
    assert!(new.fence > old.fence);
    let stale = a
        .append_frame_fenced(
            &id,
            old.fence,
            &[user_entry(1, "t1")],
            &[],
            None,
            60_000,
            6_000,
        )
        .await;
    assert!(
        matches!(stale, Err(StoreError::FenceLost { .. })),
        "{stale:?}"
    );
    b.append_frame_fenced(
        &id,
        new.fence,
        &[user_entry(1, "t1")],
        &[],
        None,
        60_000,
        6_000,
    )
    .await
    .unwrap();
    assert_eq!(b.list_frame_entries(&id, 0, 10).await.unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_pops_never_claim_the_same_message_twice() {
    let Some(url) = crate::pg_support::url() else {
        return;
    };
    let schema = PgSchema::new(&url);
    let (a, b) = (schema.open().await, schema.open().await);
    let id = InstanceId::new("assistant", "pops");
    let lease = a
        .claim_and_hydrate(&id, "boot", 60_000, 1_000)
        .await
        .unwrap();
    for n in 0..40 {
        a.enqueue_mailbox(&id, &envelope(&format!("t{n}"), 1_000 + n), None)
            .await
            .unwrap();
    }
    let drain = |store: PostgresStore, id: InstanceId| async move {
        let mut rows = Vec::new();
        while let Some(item) = store.pop_mailbox_fenced(&id, lease.fence).await.unwrap() {
            rows.push(item.row_id);
        }
        rows
    };
    let (ra, rb) = tokio::join!(
        tokio::spawn(drain(a.clone(), id.clone())),
        tokio::spawn(drain(b.clone(), id.clone())),
    );
    let mut all: Vec<i64> = ra.unwrap().into_iter().chain(rb.unwrap()).collect();
    let claimed = all.len();
    all.sort_unstable();
    all.dedup();
    assert_eq!(claimed, 40);
    assert_eq!(all.len(), 40);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_schedulers_fire_each_due_schedule_exactly_once() {
    let Some(url) = crate::pg_support::url() else {
        return;
    };
    let schema = PgSchema::new(&url);
    let (a, b) = (schema.open().await, schema.open().await);
    for n in 0..30 {
        a.create_schedule(
            &Schedule {
                schedule_id: format!("s{n}"),
                instance_id: "assistant:sched".into(),
                kind: ScheduleKind::Once,
                next_fire_at_ms: Some(1_000 + n),
                interval_ms: None,
                port_id: "chat".into(),
                message: json!({"n": n}),
                created_by: ScheduleCreator::Host,
                fire_count: 0,
                last_dispatch_id: None,
                cancelled_at_ms: None,
                created_at_ms: 500,
            },
            None,
            None,
        )
        .await
        .unwrap();
    }
    let take = |store: PostgresStore| async move {
        let mut fired = Vec::new();
        for _ in 0..10 {
            for due in store.take_due_schedules(10_000, 4).await.unwrap() {
                store
                    .ack_schedule_dispatch(&due.schedule_id, &due.dispatch_id)
                    .await
                    .unwrap();
                fired.push(due.dispatch_id);
            }
        }
        fired
    };
    let (fa, fb) = tokio::join!(tokio::spawn(take(a.clone())), tokio::spawn(take(b.clone())));
    let mut fired: Vec<String> = fa.unwrap().into_iter().chain(fb.unwrap()).collect();
    fired.sort();
    fired.dedup();
    assert_eq!(fired.len(), 30);
    assert!(
        fired.iter().all(|id| id.ends_with(":1")),
        "a schedule fired twice: {fired:?}"
    );
    for n in 0..30 {
        let schedule = a.get_schedule(&format!("s{n}")).await.unwrap().unwrap();
        assert_eq!(schedule.fire_count, 1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn event_cursors_never_appear_out_of_order_under_concurrent_writers() {
    let Some(url) = crate::pg_support::url() else {
        return;
    };
    let schema = PgSchema::new(&url);
    let reader = schema.open().await;
    let writers = 4;
    let turns = 25u64;
    let mut tasks = Vec::new();
    for w in 0..writers {
        let store = schema.open().await;
        tasks.push(tokio::spawn(async move {
            let id = InstanceId::new("assistant", format!("w{w}"));
            let lease = store
                .claim_and_hydrate(&id, "boot", 600_000, 1_000)
                .await
                .unwrap();
            for n in 0..turns {
                let turn = format!("turn_proactive_{w}_{n}");
                store
                    .append_frame_fenced(
                        &id,
                        lease.fence,
                        &[user_entry(n + 1, &turn)],
                        &[finished(&turn)],
                        None,
                        600_000,
                        2_000 + n,
                    )
                    .await
                    .unwrap();
            }
        }));
    }
    let expected = writers as usize * turns as usize;
    let mut seen = 0usize;
    let mut cursor = 0u64;
    while seen < expected {
        let page = reader
            .proactive_events_after(Some("assistant"), cursor, 1000)
            .await
            .unwrap();
        for event in page {
            assert!(event.cursor > cursor);
            cursor = event.cursor;
            seen += 1;
        }
        tokio::task::yield_now().await;
    }
    for task in tasks {
        task.await.unwrap();
    }
    assert_eq!(seen, expected, "a reader skipped an event committed late");
    assert_eq!(reader.durable_event_cursor().await.unwrap(), cursor);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn writes_racing_a_deletion_leave_no_rows() {
    let Some(url) = crate::pg_support::url() else {
        return;
    };
    let schema = PgSchema::new(&url);
    let (a, b) = (schema.open().await, schema.open().await);
    for round in 0..10 {
        let id = InstanceId::new("assistant", format!("doomed{round}"));
        let lease = a
            .claim_and_hydrate(&id, "boot", 60_000, 1_000)
            .await
            .unwrap();
        a.append_frame_fenced(
            &id,
            lease.fence,
            &[user_entry(1, "t1")],
            &[],
            None,
            60_000,
            1_000,
        )
        .await
        .unwrap();
        a.release_lease_fenced(&id, lease.fence, "hibernated", 1_100)
            .await
            .unwrap();
        let writes = {
            let a = a.clone();
            let canonical = id.canonical();
            tokio::spawn(async move {
                for n in 0..20 {
                    let _ = a
                        .store_turn_artifact(&ArtifactRecord {
                            trusted: false,
                            artifact_id: format!("{canonical}-a{n}"),
                            instance_id: canonical.clone(),
                            turn_id: "t1".into(),
                            bookmark_key: None,
                            content_type: "text/plain".into(),
                            byte_len: 3,
                            sha256: "x".into(),
                            content: "a\0b".into(),
                            created_at_ms: 1_200,
                        })
                        .await
                        .unwrap();
                    let _ = a
                        .notebook_put(&NotebookDoc {
                            instance_id: canonical.clone(),
                            path: format!("note{n}.md"),
                            content: "late".into(),
                            byte_len: 4,
                            rev: "0a1b2c3d".into(),
                            pinned: false,
                            last_writer: NotebookWriter::Model,
                            created_at_ms: 1_200,
                            updated_at_ms: 1_200,
                        })
                        .await;
                }
            })
        };
        b.begin_deletion(&id, "boot", 60_000, 1_150, false)
            .await
            .unwrap();
        b.delete_instance(&id, "boot", 1_160).await.unwrap();
        writes.await.unwrap();
        assert!(
            a.export_instance(&id, 2_000).await.unwrap().is_none(),
            "round {round}: rows survived the deletion"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_with_nul_bytes_round_trips_or_is_replaced() {
    let Some(url) = crate::pg_support::url() else {
        return;
    };
    let schema = PgSchema::new(&url);
    let store = schema.open().await;
    store
        .store_artifact(&ArtifactRecord {
            trusted: false,
            artifact_id: "nul".into(),
            instance_id: "assistant:nul".into(),
            turn_id: "t1".into(),
            bookmark_key: None,
            content_type: "text/plain".into(),
            byte_len: 3,
            sha256: "x".into(),
            content: "a\0b".into(),
            created_at_ms: 1,
        })
        .await
        .unwrap();
    assert_eq!(
        store.load_artifact("nul").await.unwrap().unwrap().content,
        "a\0b"
    );
    store
        .vault_insert(&VaultEntry {
            id: "v".into(),
            namespace: "vault:assistant:nul".into(),
            category: "note".into(),
            content: "green\0 tea".into(),
            source_turn_id: "t1".into(),
            confidence: 1.0,
            citation_count: 0,
            last_cited_at_ms: None,
            created_at_ms: 1,
        })
        .await
        .unwrap();
    let recalled = store
        .vault_recall("vault:assistant:nul", "tea", 5)
        .await
        .unwrap();
    assert_eq!(recalled.len(), 1);
    assert_eq!(recalled[0].content, "green\u{FFFD} tea");

    let id = InstanceId::new("assistant", "nul");
    let lease = store
        .claim_and_hydrate(&id, "boot", 60_000, 1_000)
        .await
        .unwrap();
    store
        .insert_pending_steer_fenced(
            &id,
            lease.fence,
            "t1",
            &borril_kernel::SteerMessage {
                content: "also\0 this".into(),
                timestamp_ms: 1_001,
                seq: 0,
                sender: None,
            },
        )
        .await
        .unwrap();
    let steers = store.load_pending_steers(&id).await.unwrap();
    assert_eq!(steers[0].1.content, "also\u{FFFD} this");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_owner_is_refused_and_errors_hide_the_password() {
    let Some(url) = crate::pg_support::url() else {
        return;
    };
    let schema = PgSchema::new(&url);
    let store = schema.open().await;
    let lock = store.lock_exclusive().await.unwrap();
    assert!(matches!(
        schema.open().await.lock_exclusive().await,
        Err(StoreError::AlreadyLeased { .. })
    ));
    drop(lock);
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let again = store.lock_exclusive().await.unwrap();
    drop(again);

    let secret = "hunter2-not-the-password";
    let bad = match url
        .split_once("://")
        .and_then(|(_, rest)| rest.split_once('@'))
    {
        Some((_, host)) => format!("postgres://borril:{secret}@{host}"),
        None => return,
    };
    let error = PostgresStore::connect(&bad)
        .await
        .err()
        .unwrap()
        .to_string();
    assert!(!error.contains(secret), "{error}");
    let unreachable = format!("postgres://borril:{secret}@127.0.0.1:1/none?connect_timeout=2");
    let error = PostgresStore::connect(&unreachable)
        .await
        .err()
        .unwrap()
        .to_string();
    assert!(!error.contains(secret), "{error}");
    assert_eq!(schema.open().await.schema_version().await.unwrap(), 23);
}

#[tokio::test]
async fn every_entry_point_refuses_a_schema_name_postgres_would_fold_or_inject() {
    let url = "postgres://nobody@127.0.0.1:1/none";
    for name in [
        "",
        "Support",
        "1st",
        "pg_x",
        "x\"; DROP TABLE t; --",
        "a b",
        "-c",
        &"a".repeat(64),
    ] {
        let options = borril_runtime::PostgresOptions {
            schema: Some(name.to_string()),
            ..borril_runtime::PostgresOptions::default()
        };
        let invalid = |e: StoreError| e.to_string().contains("invalid PostgreSQL schema name");
        assert!(
            PostgresStore::connect_with_options(url, options.clone())
                .await
                .is_err_and(invalid),
            "{name}"
        );
        assert!(
            PostgresStore::connect_read_only(url, options.clone())
                .await
                .is_err_and(invalid),
            "{name}"
        );
        assert!(
            PostgresStore::upgrade(url, &options)
                .await
                .is_err_and(invalid),
            "{name}"
        );
        assert!(
            PostgresStore::schema_status(url, &options)
                .await
                .is_err_and(invalid),
            "{name}"
        );
    }
}
