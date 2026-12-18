use borril_kernel::{
    EntryMetadata, Envelope, FrameEntry, FrameEntryKind, InstanceId, SenderRef, StopReason,
    TokenUsage,
};
use borril_providers::{ProviderError, ProviderEvent, ScriptedProvider};
use borril_runtime::{BorrilRuntime, BorrilStore, OutputHygiene, SqliteStore};
use borrild::wire::{WireFrame, read_frame, write_frame};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn reply(text: &str) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::TextDelta(text.into()),
        ProviderEvent::Completed {
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
        },
    ]
}

struct Host {
    reader: OwnedReadHalf,
    writer: OwnedWriteHalf,
    next_id: u64,
    notifications: VecDeque<(String, Value)>,
}

impl Host {
    async fn call(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<Value, borrild::wire::RpcError> {
        self.next_id += 1;
        let id = json!(self.next_id);
        write_frame(
            &mut self.writer,
            WireFrame::request(id.clone(), method, params),
        )
        .await
        .unwrap();
        loop {
            match read_frame(&mut self.reader).await.unwrap() {
                WireFrame::Response { id: rid, result } if rid == id => return result,
                WireFrame::Notification { method, params } => {
                    self.notifications.push_back((method, params));
                }
                other => panic!("unexpected frame: {other:?}"),
            }
        }
    }

    async fn notification(&mut self, method: &str) -> Value {
        if let Some(pos) = self.notifications.iter().position(|(m, _)| m == method) {
            return self.notifications.remove(pos).unwrap().1;
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match read_frame(&mut self.reader).await.unwrap() {
                    WireFrame::Notification { method: m, params } if m == method => {
                        return params;
                    }
                    WireFrame::Notification { method: m, params } => {
                        self.notifications.push_back((m, params));
                    }
                    other => panic!("unexpected frame: {other:?}"),
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no {method} notification"))
    }
}

#[tokio::test]
async fn proactive_turns_and_failures_reach_the_host_that_registered_the_template() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![
            reply(r#"{"act": false}"#),
            reply(r#"{"act": true, "message": "Ask how the move went."}"#),
            reply("How did the move go?"),
            vec![ProviderEvent::Error(ProviderError::AuthFatal {
                detail: "key revoked".into(),
            })],
        ],
    ));
    let rt = BorrilRuntime::new(store, OutputHygiene::default());
    rt.register_provider(provider.clone()).await;
    let sweeper = rt.clone();

    let sock = std::env::temp_dir().join(format!("borrild_pro_{}.sock", Uuid::new_v4().simple()));
    let shutdown = CancellationToken::new();
    let daemon = tokio::spawn({
        let sock = sock.clone();
        let shutdown = shutdown.clone();
        async move { borrild::run_daemon(rt, &sock, shutdown).await.unwrap() }
    });
    for _ in 0..80 {
        if sock.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let (reader, writer) = UnixStream::connect(&sock).await.unwrap().into_split();
    let mut host = Host {
        reader,
        writer,
        next_id: 0,
        notifications: VecDeque::new(),
    };

    let hello = host
        .call(
            "host.hello",
            json!({ "protocol_version": "0.15", "host_id": "pro-host", "role": "host" }),
        )
        .await
        .unwrap();
    assert_eq!(hello["capabilities"]["proactive"], true);

    let too_often = host
        .call(
            "template.upsert",
            json!({
                "id": "buddy",
                "model": "scripted/m1",
                "time": { "proactive": { "every_ms": 60_000, "instructions": "Check in." } },
            }),
        )
        .await;
    assert!(too_often.is_err());
    host.call(
        "template.upsert",
        json!({
            "id": "buddy",
            "model": "scripted/m1",
            "time": {
                "timezone": "Europe/Berlin",
                "proactive": {
                    "every_ms": 3_600_000,
                    "instructions": "Check in after big life events.",
                    "max_per_day": 2,
                },
            },
        }),
    )
    .await
    .unwrap();

    let declined = host
        .call(
            "proactive.check",
            json!({ "template_id": "buddy", "key": "u1" }),
        )
        .await
        .unwrap();
    assert_eq!(declined["outcome"], "declined");
    assert_eq!(declined["well_formed"], true);
    assert_eq!(declined["instance_id"], "buddy:u1");
    let check = provider.seen_requests();
    let instruction = serde_json::to_string(check[0].layer3_messages.last().unwrap()).unwrap();
    assert!(instruction.contains("Europe/Berlin]"));
    assert!(instruction.contains("Check in after big life events."));

    let listed = host
        .call(
            "schedule.list",
            json!({ "template_id": "buddy", "key": "u1" }),
        )
        .await
        .unwrap();
    assert_eq!(listed["schedules"], json!([]));

    sweeper.sweep_schedules_at(now_ms() + 3_700_000).await;
    let started = host.notification("proactive.turn_started").await;
    assert_eq!(started["template_id"], "buddy");
    assert_eq!(started["key"], "u1");
    assert_eq!(started["instance_id"], "buddy:u1");
    let turn_id = started["turn_id"].as_str().unwrap().to_string();
    assert!(turn_id.starts_with("turn_proactive_"));
    let finished = host.notification("proactive.turn_finished").await;
    assert_eq!(finished["turn_id"], turn_id);
    assert_eq!(finished["outcome"], "completed");
    assert_eq!(finished["output"], "How did the move go?");
    assert_eq!(finished["proactive"], true);
    let finished_cursor = finished["cursor"].as_u64().unwrap();
    assert!(finished["event_seq"].as_u64().unwrap() > 0);

    let events = host
        .call(
            "instance.events_since",
            json!({ "instance_id": "buddy:u1", "after_seq": 0 }),
        )
        .await
        .unwrap();
    let records = events["events"].as_array().unwrap();
    assert!(!records.is_empty());
    assert!(
        records
            .iter()
            .all(|r| r["turn_id"] == turn_id.as_str() && r["proactive"] == true)
    );

    let failed = host
        .call(
            "proactive.check",
            json!({ "template_id": "buddy", "key": "u1" }),
        )
        .await
        .unwrap();
    assert_eq!(failed["outcome"], "failed");
    let note = host.notification("proactive.check_failed").await;
    assert_eq!(note["key"], "u1");
    assert!(note["error"].as_str().unwrap().contains("key revoked"));
    assert!(note["cursor"].as_u64().unwrap() > finished_cursor);
    let check_id = note["check_id"].as_str().unwrap();
    let events = host
        .call(
            "instance.events_since",
            json!({ "instance_id": "buddy:u1", "after_seq": 0 }),
        )
        .await
        .unwrap();
    let stored = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["turn_id"] == check_id)
        .expect("the failed check is stored with the instance's events");
    assert_eq!(stored["proactive"], true);
    assert!(
        stored["event"]["ProactiveCheckFailed"]["error"]
            .as_str()
            .unwrap()
            .contains("key revoked")
    );
    assert_eq!(stored["event_seq"], note["event_seq"]);

    let unknown = host
        .call(
            "proactive.check",
            json!({ "template_id": "nobody", "key": "u1" }),
        )
        .await;
    assert!(unknown.is_err());

    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), daemon).await;
}

async fn connect(sock: &std::path::Path, cursors: Value, event_log: Value) -> (Host, String) {
    connect_as(sock, "late-host", "buddy", cursors, event_log).await
}

async fn connect_as(
    sock: &std::path::Path,
    host_id: &str,
    template_id: &str,
    cursors: Value,
    event_log: Value,
) -> (Host, String) {
    let (reader, writer) = UnixStream::connect(sock).await.unwrap().into_split();
    let mut host = Host {
        reader,
        writer,
        next_id: 0,
        notifications: VecDeque::new(),
    };
    let hello = host
        .call(
            "host.hello",
            json!({
                "protocol_version": "0.15",
                "host_id": host_id,
                "takeover": true,
                "role": "host",
                "proactive_cursors": cursors,
                "event_log": event_log,
            }),
        )
        .await
        .unwrap();
    host.call(
        "template.upsert",
        json!({
            "id": template_id,
            "model": "scripted/m1",
            "time": { "proactive": { "every_ms": 3_600_000, "instructions": "Check in." } },
        }),
    )
    .await
    .unwrap();
    (host, hello["event_log"].as_str().unwrap().to_string())
}

async fn start_daemon(rt: BorrilRuntime) -> (std::path::PathBuf, CancellationToken) {
    let sock = std::env::temp_dir().join(format!("borrild_pro_{}.sock", Uuid::new_v4().simple()));
    let shutdown = CancellationToken::new();
    tokio::spawn({
        let sock = sock.clone();
        let shutdown = shutdown.clone();
        async move { borrild::run_daemon(rt, &sock, shutdown).await.unwrap() }
    });
    for _ in 0..80 {
        if sock.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    (sock, shutdown)
}

fn revoked() -> Vec<ProviderEvent> {
    vec![ProviderEvent::Error(ProviderError::AuthFatal {
        detail: "key revoked".into(),
    })]
}

async fn leave_a_proactive_turn_interrupted(store: &SqliteStore, id: &InstanceId) {
    let now = now_ms();
    let turn_id = "turn_proactive_interrupted";
    let envelope = Envelope {
        turn_id: turn_id.into(),
        port_id: "main".into(),
        sender: SenderRef::Host,
        payload: json!({"text": "Proactive check"}),
        attachments: Vec::new(),
        host_truth: None,
        timestamp_ms: now,
        preamble: Vec::new(),
        provenance: Default::default(),
    };
    store.enqueue_mailbox(id, &envelope, None).await.unwrap();
    let lease = store
        .claim_and_hydrate(id, "previous-boot", 60_000, now)
        .await
        .unwrap();
    store
        .pop_mailbox_fenced(id, lease.fence)
        .await
        .unwrap()
        .unwrap();
    store
        .append_frame_fenced(
            id,
            lease.fence,
            &[FrameEntry {
                seq: 1,
                turn_id: turn_id.into(),
                kind: FrameEntryKind::AssistantToolCalls {
                    text: None,
                    calls: Vec::new(),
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
    store
        .renew_lease_fenced(id, lease.fence, now - 1, now)
        .await
        .unwrap();
}

#[tokio::test]
async fn stored_proactive_events_wait_for_a_host_and_replay_after_a_reconnect() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    leave_a_proactive_turn_interrupted(&store, &InstanceId::new("buddy", "u0")).await;
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![revoked(), revoked()],
    ));
    let rt = BorrilRuntime::new(store, OutputHygiene::default());
    rt.register_provider(provider).await;
    let checker = rt.clone();
    let (sock, shutdown) = start_daemon(rt).await;

    let (mut first, event_log) = connect(&sock, json!({}), Value::Null).await;
    let recovered = first.notification("proactive.turn_finished").await;
    assert_eq!(recovered["key"], "u0");
    assert_eq!(recovered["turn_id"], "turn_proactive_interrupted");
    assert_eq!(recovered["outcome"], "failed");
    assert_eq!(recovered["proactive"], true);
    assert_eq!(recovered["event_log"], event_log.as_str());
    let recovered_cursor = recovered["cursor"].as_u64().unwrap();
    drop(first);
    tokio::time::sleep(Duration::from_millis(300)).await;

    let failed = checker
        .session("buddy", "u1")
        .check_proactive()
        .await
        .unwrap();
    assert!(matches!(
        failed,
        borril_runtime::ProactiveOutcome::Failed { .. }
    ));

    let (mut late, _) = connect(&sock, json!({}), Value::Null).await;
    let note = late.notification("proactive.check_failed").await;
    assert_eq!(note["key"], "u1");
    assert!(note["error"].as_str().unwrap().contains("key revoked"));
    let failed_cursor = note["cursor"].as_u64().unwrap();
    assert!(failed_cursor > recovered_cursor);
    assert!(
        late.notifications
            .iter()
            .all(|(method, _)| method != "proactive.turn_finished")
    );
    drop(late);
    tokio::time::sleep(Duration::from_millis(300)).await;

    let (mut back, same_log) = connect(
        &sock,
        json!({ "buddy": recovered_cursor }),
        json!(event_log),
    )
    .await;
    assert_eq!(same_log, event_log);
    let replayed = back.notification("proactive.check_failed").await;
    assert_eq!(replayed["cursor"], failed_cursor);
    assert_eq!(replayed["check_id"], note["check_id"]);
    assert!(
        back.notifications
            .iter()
            .all(|(method, _)| method != "proactive.turn_finished")
    );
    drop(back);
    tokio::time::sleep(Duration::from_millis(300)).await;

    let (mut other_log, _) = connect(
        &sock,
        json!({ "buddy": recovered_cursor }),
        json!("another-store"),
    )
    .await;
    assert!(
        tokio::time::timeout(
            Duration::from_millis(500),
            other_log.notification("proactive.check_failed"),
        )
        .await
        .is_err(),
        "cursors from another event log must not rewind delivery"
    );
    drop(other_log);
    tokio::time::sleep(Duration::from_millis(300)).await;

    let (mut rolled_back, renewed) = connect(
        &sock,
        json!({ "buddy": failed_cursor + 1_000 }),
        json!(event_log),
    )
    .await;
    assert_ne!(renewed, event_log);
    let failed = checker
        .session("buddy", "u2")
        .check_proactive()
        .await
        .unwrap();
    assert!(matches!(
        failed,
        borril_runtime::ProactiveOutcome::Failed {
            check_id: Some(_),
            ..
        }
    ));
    let fresh = rolled_back.notification("proactive.check_failed").await;
    assert_eq!(fresh["key"], "u2");
    assert!(fresh["cursor"].as_u64().unwrap() > failed_cursor);
    assert_eq!(fresh["event_log"], renewed.as_str());
    assert!(
        rolled_back
            .notifications
            .iter()
            .all(|(_, params)| params["key"] != "u1")
    );

    shutdown.cancel();
}

#[tokio::test]
async fn a_stalled_host_does_not_hold_up_other_hosts() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let flooded = InstanceId::new("alpha", "u0");
    let now = now_ms();
    store
        .enqueue_mailbox(
            &flooded,
            &Envelope {
                turn_id: "seed".into(),
                port_id: "main".into(),
                sender: SenderRef::Host,
                payload: json!({"text": "hi"}),
                attachments: Vec::new(),
                host_truth: None,
                timestamp_ms: now,
                preamble: Vec::new(),
                provenance: Default::default(),
            },
            None,
        )
        .await
        .unwrap();
    let lease = store
        .claim_and_hydrate(&flooded, "previous-boot", 60_000, now)
        .await
        .unwrap();
    let failures: Vec<_> = (0..3_000)
        .map(|n| borril_kernel::HostEvent::ProactiveCheckFailed {
            check_id: format!("proactive_check_{n}"),
            error: "x".repeat(4_096),
        })
        .collect();
    store
        .append_frame_fenced(&flooded, lease.fence, &[], &failures, None, 60_000, now)
        .await
        .unwrap();
    store
        .renew_lease_fenced(&flooded, lease.fence, now - 1, now)
        .await
        .unwrap();
    let provider = Arc::new(ScriptedProvider::new("scripted", vec![revoked()]));
    let rt = BorrilRuntime::new(store, OutputHygiene::default());
    rt.register_provider(provider).await;
    let checker = rt.clone();
    let (sock, shutdown) = start_daemon(rt).await;

    let (_stalled, event_log) = connect_as(&sock, "stalled", "alpha", json!({}), Value::Null).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let (mut healthy, _) = tokio::time::timeout(
        Duration::from_secs(3),
        connect_as(
            &sock,
            "healthy",
            "buddy",
            json!({ "buddy": 0, "alpha": 0 }),
            json!(event_log),
        ),
    )
    .await
    .expect("a host connects while another host is stalled");
    let failed = checker
        .session("buddy", "u1")
        .check_proactive()
        .await
        .unwrap();
    assert!(matches!(
        failed,
        borril_runtime::ProactiveOutcome::Failed { .. }
    ));
    let note = tokio::time::timeout(
        Duration::from_secs(3),
        healthy.notification("proactive.check_failed"),
    )
    .await
    .expect("the healthy host's event is not held up by the stalled host");
    assert_eq!(note["key"], "u1");

    shutdown.cancel();
}

#[tokio::test]
async fn a_failure_that_cannot_be_stored_reaches_the_host_live() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let ghost = InstanceId::new("buddy", "ghost");
    let now = now_ms();
    store
        .arm_schedule(&borril_runtime::Schedule {
            schedule_id: format!("proactive:{}", ghost.canonical()),
            instance_id: ghost.canonical(),
            kind: borril_runtime::ScheduleKind::Every,
            next_fire_at_ms: Some(now),
            interval_ms: Some(3_600_000),
            port_id: "main".into(),
            message: json!({ "proactive": true }),
            created_by: borril_runtime::ScheduleCreator::Host,
            fire_count: 0,
            last_dispatch_id: None,
            cancelled_at_ms: None,
            created_at_ms: now,
        })
        .await
        .unwrap();
    let rt = BorrilRuntime::new(store, OutputHygiene::default());
    rt.register_provider(Arc::new(ScriptedProvider::new("scripted", Vec::new())))
        .await;
    let sweeper = rt.clone();
    let (sock, shutdown) = start_daemon(rt).await;
    let (mut host, _) = connect(&sock, json!({}), Value::Null).await;

    sweeper.sweep_schedules_at(now + 1).await;
    let note = host.notification("proactive.check_failed").await;
    assert_eq!(note["key"], "ghost");
    assert_eq!(note["proactive"], true);
    assert!(note.get("cursor").is_none());
    assert!(note.get("check_id").is_none());
    assert!(sweeper.inspect(&ghost).await.unwrap().is_none());

    shutdown.cancel();
}
