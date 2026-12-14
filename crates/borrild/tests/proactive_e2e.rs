use borril_kernel::{StopReason, TokenUsage};
use borril_providers::{ProviderError, ProviderEvent, ScriptedProvider};
use borril_runtime::{BorrilRuntime, OutputHygiene, SqliteStore};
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
            json!({ "protocol_version": "0.3", "host_id": "pro-host", "role": "host" }),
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
