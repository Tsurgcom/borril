use borril_kernel::{ProjectedRequest, StopReason, TokenUsage};
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::{BorrilRuntime, OutputHygiene, SqliteStore};
use borrild::wire::{RpcError, WireFrame, read_frame, write_frame};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

struct Conn {
    reader: OwnedReadHalf,
    writer: OwnedWriteHalf,
    next_id: u64,
}

impl Conn {
    async fn send(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = json!(self.next_id);
        write_frame(
            &mut self.writer,
            WireFrame::request(id.clone(), method, params),
        )
        .await
        .unwrap();
        id
    }

    async fn rpc(&mut self, method: &str, params: Value) -> Result<Value, RpcError> {
        let id = self.send(method, params).await;
        loop {
            match read_frame(&mut self.reader).await.unwrap() {
                WireFrame::Response { id: rid, result } if rid == id => return result,
                WireFrame::Notification { .. } => {}
                other => panic!("unexpected frame: {other:?}"),
            }
        }
    }

    async fn next_tool_call(&mut self) -> (Value, Value) {
        loop {
            match read_frame(&mut self.reader).await.unwrap() {
                WireFrame::Request { id, method, params } if method == "host.invoke_tool" => {
                    return (id, params);
                }
                WireFrame::Notification { method, params } if method == "turn.failed" => {
                    panic!("turn failed: {params}");
                }
                _ => {}
            }
        }
    }

    async fn reply_tool(&mut self, id: Value, content: &str) {
        write_frame(
            &mut self.writer,
            WireFrame::ok_response(id, json!({"kind": "ok", "content": content})),
        )
        .await
        .unwrap();
    }

    async fn turn_completed(&mut self, turn_id: &str) {
        loop {
            match read_frame(&mut self.reader).await.unwrap() {
                WireFrame::Notification { method, params }
                    if method == "turn.completed" && params["turn_id"] == turn_id =>
                {
                    return;
                }
                WireFrame::Notification { method, params } if method == "turn.failed" => {
                    panic!("turn failed: {params}");
                }
                WireFrame::Request { method, .. } => panic!("unexpected request {method}"),
                _ => {}
            }
        }
    }
}

fn hold(call_id: &str) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::ToolCallReady {
            index: 0,
            call_id: call_id.into(),
            name: "hold".into(),
            args: json!({}),
        },
        ProviderEvent::Completed {
            stop_reason: StopReason::ToolUse,
            usage: TokenUsage::default(),
        },
    ]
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

fn tool_names(request: &ProjectedRequest) -> Vec<&str> {
    request
        .layer1_direct_tools
        .iter()
        .map(|t| t.name.as_str())
        .collect()
}

async fn start(provider: Arc<ScriptedProvider>) -> (Conn, CancellationToken, PathBuf) {
    let rt = BorrilRuntime::new(
        Arc::new(SqliteStore::open_in_memory().unwrap()),
        OutputHygiene::default(),
    );
    rt.register_provider(provider).await;
    let sock: PathBuf =
        std::env::temp_dir().join(format!("borrild_registry_{}.sock", Uuid::new_v4().simple()));
    let shutdown = CancellationToken::new();
    tokio::spawn({
        let sock = sock.clone();
        let shutdown = shutdown.clone();
        async move { borrild::run_daemon(rt, &sock, shutdown).await.unwrap() }
    });
    for _ in 0..100 {
        if sock.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let (reader, writer) = UnixStream::connect(&sock).await.unwrap().into_split();
    let mut conn = Conn {
        reader,
        writer,
        next_id: 0,
    };
    conn.rpc(
        "host.hello",
        json!({"protocol_version": "0.2", "host_id": "registry-host", "role": "host"}),
    )
    .await
    .unwrap();
    (conn, shutdown, sock)
}

#[tokio::test]
async fn an_upserted_template_applies_to_new_loads_while_running_turns_keep_theirs() {
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![hold("c1"), hold("c2"), text("first done"), text("second")],
    ));
    let (mut conn, shutdown, sock) = start(provider.clone()).await;
    conn.rpc(
        "registry.register_tool",
        json!({"name": "hold", "description": "Hold.", "concurrency": "exclusive", "trust": "trusted"}),
    )
    .await
    .unwrap();
    conn.rpc(
        "template.upsert",
        json!({"id": "swap", "model": "scripted/m1", "instructions": "FIRST", "tools": ["hold"]}),
    )
    .await
    .unwrap();

    let dispatched = conn
        .rpc(
            "instance.dispatch",
            json!({"instance_id": "swap:alice", "port_id": "chat", "payload": {"message": "go"}}),
        )
        .await
        .unwrap();
    let turn_id = dispatched["turn_id"].as_str().unwrap().to_string();

    tokio::time::timeout(Duration::from_secs(10), async {
        let (first_call, _) = conn.next_tool_call().await;
        let upsert = conn
            .send(
                "template.upsert",
                json!({"id": "swap", "model": "scripted/m1", "instructions": "SECOND"}),
            )
            .await;
        loop {
            match read_frame(&mut conn.reader).await.unwrap() {
                WireFrame::Response { id, result } if id == upsert => {
                    result.unwrap();
                    break;
                }
                WireFrame::Notification { .. } => {}
                other => panic!("unexpected frame: {other:?}"),
            }
        }
        conn.reply_tool(first_call, "held").await;
        let (second_call, params) = conn.next_tool_call().await;
        assert_eq!(params["tool_name"], "hold");
        conn.reply_tool(second_call, "held again").await;
        conn.turn_completed(&turn_id).await;
    })
    .await
    .expect("the running turn finishes on the template it loaded");

    let dispatched = conn
        .rpc(
            "instance.dispatch",
            json!({"instance_id": "swap:bob", "port_id": "chat", "payload": {"message": "go"}}),
        )
        .await
        .unwrap();
    let turn_id = dispatched["turn_id"].as_str().unwrap().to_string();
    tokio::time::timeout(Duration::from_secs(10), conn.turn_completed(&turn_id))
        .await
        .expect("a new instance loads the upserted template");

    let requests = provider.seen_requests();
    assert_eq!(requests.len(), 4);
    for request in &requests[..3] {
        assert_eq!(request.layer1_persona, "FIRST");
        assert!(tool_names(request).contains(&"hold"));
    }
    assert_eq!(requests[3].layer1_persona, "SECOND");
    assert!(!tool_names(&requests[3]).contains(&"hold"));

    shutdown.cancel();
    let _ = std::fs::remove_file(&sock);
}
