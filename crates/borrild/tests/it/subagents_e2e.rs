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
        for _ in 0..200 {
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

fn text(text: &str) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::TextDelta(text.into()),
        ProviderEvent::Completed {
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
        },
    ]
}

#[tokio::test]
async fn subagent_wire_methods_list_resume_stop_and_discard() {
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![
            vec![
                ProviderEvent::ToolCallReady {
                    index: 0,
                    call_id: "c_spawn".into(),
                    name: "spawn_subagent".into(),
                    args: json!({ "template_id": "helper", "brief": "dig" }),
                },
                ProviderEvent::Completed {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage::default(),
                },
            ],
            text("helper done"),
            text("boss done"),
            text("helper did more"),
        ],
    ));
    let rt = BorrilRuntime::new(
        Arc::new(SqliteStore::open_in_memory().unwrap()),
        OutputHygiene::default(),
    );
    rt.register_provider(provider.clone()).await;

    let sock = std::env::temp_dir().join(format!("borrild_sub_{}.sock", Uuid::new_v4().simple()));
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

    let hello = client
        .call(
            "host.hello",
            json!({ "protocol_version": "0.15", "host_id": "sub-host", "role": "host" }),
        )
        .await
        .unwrap();
    assert_eq!(hello["capabilities"]["subagents"], true);

    client
        .call(
            "template.upsert",
            json!({ "id": "helper", "model": "scripted/m1" }),
        )
        .await
        .unwrap();
    assert!(
        client
            .call(
                "template.upsert",
                json!({ "id": "lonely", "model": "scripted/m1", "manage_subagents": true }),
            )
            .await
            .is_err()
    );
    client
        .call(
            "template.upsert",
            json!({
                "id": "boss",
                "model": "scripted/m1",
                "subagents": ["helper"],
                "manage_subagents": true,
                "permission_mode": "allow_all"
            }),
        )
        .await
        .unwrap();

    client
        .call(
            "instance.dispatch",
            json!({
                "instance_id": "boss:alice",
                "port_id": "chat",
                "payload": { "message": "delegate" },
                "subscribe_deltas": false
            }),
        )
        .await
        .unwrap();
    client.wait_for_turn("boss:alice").await;

    let boss = json!({ "template_id": "boss", "key": "alice" });
    let listed = client.call("subagent.list", boss.clone()).await.unwrap();
    let subagents = listed["subagents"].as_array().unwrap();
    assert_eq!(subagents.len(), 1);
    assert_eq!(subagents[0]["status"], "completed");
    assert_eq!(subagents[0]["template_id"], "helper");
    assert_eq!(subagents[0]["task"], "dig");
    assert_eq!(
        subagents[0]["outcome"]["Completed"]["output"],
        "helper done"
    );
    let subagent_id = subagents[0]["subagent_id"].as_str().unwrap().to_string();

    let with = |extra: Value| {
        let mut params = boss.clone();
        params
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        params
    };
    let resumed = client
        .call(
            "subagent.resume",
            with(json!({ "subagent_id": subagent_id, "message": "more" })),
        )
        .await
        .unwrap();
    assert_eq!(resumed["status"], "completed");
    assert_eq!(resumed["outcome"]["Completed"]["output"], "helper did more");

    let stopped = client
        .call("subagent.stop", with(json!({ "subagent_id": subagent_id })))
        .await
        .unwrap();
    assert_eq!(stopped["stopped"], false);

    let granted = client
        .call(
            "subagent.answer",
            with(json!({
                "subagent_id": subagent_id,
                "interaction_id": "int_any",
                "decision": { "kind": "approve", "for_session": true },
            })),
        )
        .await
        .unwrap_err();
    assert_eq!(granted.code, -32602, "{}", granted.message);
    assert!(
        granted.message.contains("for the session"),
        "{}",
        granted.message
    );

    let stranger = json!({ "template_id": "boss", "key": "bob", "subagent_id": subagent_id });
    assert!(
        client
            .call("subagent.resume", stranger.clone())
            .await
            .is_err()
    );
    let not_theirs = client.call("subagent.discard", stranger).await.unwrap();
    assert_eq!(not_theirs["discarded"], false);
    assert!(client.call("subagent.resume", boss.clone()).await.is_err());

    let discarded = client
        .call(
            "subagent.discard",
            with(json!({ "subagent_id": subagent_id })),
        )
        .await
        .unwrap();
    assert_eq!(discarded["discarded"], true);
    let listed = client.call("subagent.list", boss).await.unwrap();
    assert_eq!(listed["subagents"], json!([]));

    let requests = provider.seen_requests();
    let tools: Vec<&str> = requests[0]
        .layer1_direct_tools
        .iter()
        .map(|t| t.name.as_str())
        .collect();
    for name in [
        "spawn_subagent",
        "list_subagents",
        "resume_subagent",
        "discard_subagent",
    ] {
        assert!(tools.contains(&name), "{name} missing from {tools:?}");
    }

    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), daemon).await;
}
