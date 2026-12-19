use borril_kernel::{StopReason, TokenUsage};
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

async fn start_daemon(
    provider: Arc<ScriptedProvider>,
) -> (Client, CancellationToken, tokio::task::JoinHandle<()>) {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let rt = BorrilRuntime::new(store, OutputHygiene::default());
    rt.register_provider(provider).await;

    let sock =
        std::env::temp_dir().join(format!("borrild_models_{}.sock", Uuid::new_v4().simple()));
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
            json!({ "protocol_version": "0.15", "host_id": "models-host", "role": "host" }),
        )
        .await
        .unwrap();
    (client, shutdown, daemon)
}

#[tokio::test]
async fn a_session_switches_model_and_effort_over_the_wire() {
    let provider = Arc::new(
        ScriptedProvider::new("scripted", vec![answer(), answer(), answer()])
            .with_context_window("small", 40_000),
    );
    let (mut client, shutdown, daemon) = start_daemon(provider.clone()).await;
    client
        .call(
            "template.upsert",
            json!({
                "id": "chat",
                "model": "scripted/large",
                "switchable_models": ["scripted/small"]
            }),
        )
        .await
        .unwrap();
    let key = json!({ "template_id": "chat", "key": "ann" });

    let status = client.call("instance.model", key.clone()).await.unwrap();
    assert_eq!(status["current"]["model"], "large");
    assert_eq!(status["overridden"], false);
    let allowed: Vec<&str> = status["allowed"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["model"].as_str().unwrap())
        .collect();
    assert_eq!(allowed, ["large", "small"]);

    client
        .call(
            "instance.dispatch",
            json!({
                "instance_id": "chat:ann",
                "port_id": "chat",
                "payload": { "message": "hello" },
                "subscribe_deltas": false
            }),
        )
        .await
        .unwrap();
    client.wait_for_turn("chat:ann").await;

    let refused = client
        .call(
            "instance.switch_model",
            json!({ "template_id": "chat", "key": "ann", "model": "scripted/huge" }),
        )
        .await
        .unwrap_err();
    assert!(
        refused.message.contains("does not allow"),
        "{}",
        refused.message
    );

    let switch = client
        .call(
            "instance.switch_model",
            json!({ "template_id": "chat", "key": "ann", "model": "small", "effort": "high" }),
        )
        .await
        .unwrap();
    assert_eq!(switch["previous"]["model"], "large");
    assert_eq!(switch["current"]["model"], "small");
    assert_eq!(switch["current"]["reasoning_effort"], "high");
    assert_eq!(switch["overridden"], true);
    assert_eq!(switch["context"]["context_window"], 40_000);
    assert!(switch["cold_prefix_tokens"].as_u64().unwrap() > 0);

    let inspected = client
        .call("instance.inspect", json!({ "instance_id": "chat:ann" }))
        .await
        .unwrap();
    let instance = &inspected["instance"];
    assert_eq!(instance["model"]["model"], "small");
    assert_eq!(instance["model_override"]["model"], "small");

    let effort = client
        .call(
            "instance.set_reasoning_effort",
            json!({ "template_id": "chat", "key": "ann", "effort": "low" }),
        )
        .await
        .unwrap();
    assert_eq!(effort["current"]["reasoning_effort"], "low");
    assert_eq!(effort["cold_prefix_tokens"], 0);

    client
        .call(
            "instance.dispatch",
            json!({
                "instance_id": "chat:ann",
                "port_id": "chat",
                "payload": { "message": "again" },
                "subscribe_deltas": false
            }),
        )
        .await
        .unwrap();
    for _ in 0..100 {
        if provider.seen_requests().len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        provider.seen_session_configs().last().unwrap().model,
        "small"
    );

    let reset = client
        .call("instance.reset_model", key.clone())
        .await
        .unwrap();
    assert_eq!(reset["current"]["model"], "large");
    assert_eq!(reset["overridden"], false);

    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), daemon).await;
}

#[tokio::test]
async fn template_upsert_takes_a_utility_model() {
    let provider = Arc::new(ScriptedProvider::new("scripted", vec![answer()]));
    let (mut client, shutdown, daemon) = start_daemon(provider).await;

    client
        .call(
            "template.upsert",
            json!({
                "id": "chat",
                "model": "scripted/large",
                "utility_model": "scripted/small"
            }),
        )
        .await
        .unwrap();

    let bad = client
        .call(
            "template.upsert",
            json!({
                "id": "chat",
                "model": "scripted/large",
                "utility_model": "no-slash"
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(bad.code, -32602);

    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), daemon).await;
}

#[tokio::test]
async fn a_session_grant_without_a_pending_approval_is_refused() {
    let provider = Arc::new(ScriptedProvider::new("scripted", vec![answer()]));
    let (mut client, shutdown, daemon) = start_daemon(provider).await;

    client
        .call(
            "template.upsert",
            json!({ "id": "chat", "model": "scripted/large" }),
        )
        .await
        .unwrap();

    let err = client
        .call(
            "instance.resume",
            json!({
                "instance_id": "chat:ann",
                "interaction_id": "int_missing",
                "decision": { "kind": "approve", "for_session": true }
            }),
        )
        .await
        .unwrap_err();
    assert_ne!(err.code, -32602, "{err:?}");

    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), daemon).await;
}
