use borril_kernel::{ProjectedBlock, ProjectedRequest, ProjectedRole, StopReason, TokenUsage};
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::{BorrilRuntime, OutputHygiene, SqliteStore};
use borrild::wire::{WireFrame, read_frame, write_frame};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

struct Client {
    reader: OwnedReadHalf,
    writer: OwnedWriteHalf,
    next_id: u64,
}

impl Client {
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
        .expect("write_frame");
        loop {
            match read_frame(&mut self.reader).await.expect("read_frame") {
                WireFrame::Response { id: rid, result } if rid == id => return result,
                WireFrame::Notification { .. } => {}
                other => panic!("unexpected frame while waiting for {method}: {other:?}"),
            }
        }
    }

    async fn wait_for_turn(&mut self, instance_id: &str) {
        for _ in 0..100 {
            let events = self
                .call(
                    "instance.events_since",
                    json!({ "instance_id": instance_id, "after_seq": 0 }),
                )
                .await
                .unwrap();
            if events["events"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["event"].get("TurnFinished").is_some())
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("turn on {instance_id} did not finish");
    }
}

fn answer() -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::TextDelta("noted".into()),
        ProviderEvent::Completed {
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
        },
    ]
}

fn first_user_text(request: &ProjectedRequest) -> String {
    request
        .layer3_messages
        .iter()
        .find(|m| m.role == ProjectedRole::User)
        .and_then(|m| match m.blocks.first() {
            Some(ProjectedBlock::Text { text }) => Some(text.clone()),
            _ => None,
        })
        .expect("a user message")
}

async fn start_daemon(
    provider: Arc<ScriptedProvider>,
) -> (Client, CancellationToken, tokio::task::JoinHandle<()>) {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let rt = BorrilRuntime::new(store, OutputHygiene::default());
    rt.register_provider(provider).await;

    let sock = std::env::temp_dir().join(format!("borrild_time_{}.sock", Uuid::new_v4().simple()));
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
    let mut client = Client {
        reader,
        writer,
        next_id: 0,
    };
    client
        .call(
            "host.hello",
            json!({ "protocol_version": "0.15", "host_id": "time-host", "role": "host" }),
        )
        .await
        .unwrap();
    (client, shutdown, daemon)
}

#[tokio::test]
async fn template_time_settings_and_instance_timezones_over_the_wire() {
    let provider = Arc::new(ScriptedProvider::new("scripted", vec![answer(), answer()]));
    let (mut client, shutdown, daemon) = start_daemon(provider.clone()).await;

    for (time, expected) in [
        (json!({ "timezone": "Mars/Olympus" }), "unknown time zone"),
        (
            json!({ "proactive": { "every_ms": 60_000, "instructions": "check" } }),
            "at least 1 hour",
        ),
        (
            json!({ "proactive": { "every_ms": 7_200_000, "instructions": "check",
                                   "active_hours": { "start": "8am", "end": "21:00" } } }),
            "HH:MM",
        ),
        (json!({ "turn_budget_ms": 10 }), "turn_budget"),
        (json!({ "timestamp": true }), "unknown field"),
    ] {
        let err = client
            .call(
                "template.upsert",
                json!({ "id": "bad", "model": "scripted/m1", "time": time }),
            )
            .await
            .unwrap_err();
        assert!(err.message.contains(expected), "{}", err.message);
    }

    client
        .call(
            "template.upsert",
            json!({
                "id": "clock",
                "model": "scripted/m1",
                "time": {
                    "timezone": "europe/berlin",
                    "turn_budget_ms": 600_000,
                    "proactive": {
                        "every_ms": 7_200_000,
                        "instructions": "Check the calendar.",
                        "active_hours": { "start": "08:00", "end": "21:00" },
                        "max_per_day": 3
                    }
                }
            }),
        )
        .await
        .unwrap();

    let set = client
        .call(
            "instance.set_timezone",
            json!({ "template_id": "clock", "key": "tokyo", "timezone": "asia/tokyo" }),
        )
        .await
        .unwrap();
    assert_eq!(set["timezone"], "Asia/Tokyo");
    for bad in [
        json!({ "template_id": "clock", "key": "tokyo", "timezone": "Tokyo" }),
        json!({ "template_id": "missing", "key": "tokyo", "timezone": "UTC" }),
    ] {
        assert!(
            client
                .call("instance.set_timezone", bad.clone())
                .await
                .is_err(),
            "{bad}"
        );
    }

    for key in ["berlin", "tokyo"] {
        client
            .call(
                "instance.dispatch",
                json!({
                    "instance_id": format!("clock:{key}"),
                    "port_id": "chat",
                    "payload": { "message": "hello" },
                    "subscribe_deltas": false
                }),
            )
            .await
            .unwrap();
        client.wait_for_turn(&format!("clock:{key}")).await;
    }

    let requests = provider.seen_requests();
    assert_eq!(requests.len(), 2);
    let berlin = first_user_text(&requests[0]);
    assert!(berlin.starts_with('['), "{berlin}");
    assert!(berlin.ends_with(" Europe/Berlin]\nhello"), "{berlin}");
    let tokyo = first_user_text(&requests[1]);
    assert!(tokyo.ends_with(" +09:00 Asia/Tokyo]\nhello"), "{tokyo}");

    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), daemon).await;
}

fn full_template(id: &str, extra: Value) -> Value {
    let mut template = json!({
        "id": id,
        "version": "1",
        "persona": "Keeps time.",
        "model_policy": { "primary": { "provider": "scripted", "model": "m1" } },
        "ports": [{ "id": "chat", "output_schema": null, "stream_mode": "LiveText",
                    "has_verifier_gate": false, "max_gate_retries": 0 }]
    });
    for (field, value) in extra.as_object().unwrap() {
        template[field] = value.clone();
    }
    template
}

#[tokio::test]
async fn templates_reject_time_fields_outside_the_time_settings() {
    let provider = Arc::new(ScriptedProvider::new("scripted", vec![]));
    let (mut client, shutdown, daemon) = start_daemon(provider).await;

    for (method, params) in [
        (
            "template.upsert",
            json!({ "id": "old", "model": "scripted/m1", "scheduling": true }),
        ),
        (
            "registry.register_template",
            full_template("old", json!({ "scheduling": true })),
        ),
    ] {
        let err = client.call(method, params).await.unwrap_err();
        assert_eq!(err.code, -32002, "{method}: {}", err.message);
        assert!(
            err.message.contains("'scheduling'") && err.message.contains("'time.scheduling'"),
            "{method}: {}",
            err.message
        );
    }

    let err = client
        .call(
            "template.upsert",
            json!({ "id": "old", "model": "scripted/m1", "timezone": "Europe/Berlin" }),
        )
        .await
        .unwrap_err();
    assert!(err.message.contains("'time.timezone'"), "{}", err.message);

    for (method, params) in [
        (
            "template.upsert",
            json!({ "id": "typo", "model": "scripted/m1", "turn_budget": 60_000 }),
        ),
        (
            "registry.register_template",
            full_template("typo", json!({ "allowed_tool": ["x"] })),
        ),
    ] {
        let err = client.call(method, params).await.unwrap_err();
        assert!(
            err.message.contains("unknown field"),
            "{method}: {}",
            err.message
        );
    }

    client
        .call(
            "registry.register_template",
            full_template(
                "legacy",
                json!({ "seal_policy": "PruneOnly", "time": { "scheduling": true } }),
            ),
        )
        .await
        .unwrap();
    let listed = client
        .call("registry.list", json!({ "include": ["templates"] }))
        .await
        .unwrap();
    let legacy = listed["templates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == "legacy")
        .unwrap()
        .clone();
    assert!(legacy.to_string().contains("schedule_wakeup"), "{legacy}");

    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), daemon).await;
}
