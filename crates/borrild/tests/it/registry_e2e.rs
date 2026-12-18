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

    async fn rpc_during_turn(&mut self, method: &str, params: Value) -> Value {
        let id = self.send(method, params).await;
        loop {
            match read_frame(&mut self.reader).await.unwrap() {
                WireFrame::Response { id: rid, result } if rid == id => return result.unwrap(),
                WireFrame::Notification { .. } => {}
                other => panic!("unexpected frame: {other:?}"),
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
    tool_call(call_id, "hold")
}

fn tool_call(call_id: &str, name: &str) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::ToolCallReady {
            index: 0,
            call_id: call_id.into(),
            name: name.into(),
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
    start_at(provider, "0.15").await
}

async fn start_at(
    provider: Arc<ScriptedProvider>,
    protocol: &'static str,
) -> (Conn, CancellationToken, PathBuf) {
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
    let conn = connect(&sock, "registry-host", false, protocol).await;
    (conn, shutdown, sock)
}

async fn connect(sock: &PathBuf, host_id: &str, takeover: bool, protocol: &str) -> Conn {
    let (reader, writer) = UnixStream::connect(sock).await.unwrap().into_split();
    let mut conn = Conn {
        reader,
        writer,
        next_id: 0,
    };
    conn.rpc(
        "host.hello",
        json!({"protocol_version": protocol, "host_id": host_id, "role": "host", "takeover": takeover}),
    )
    .await
    .unwrap();
    conn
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
        json!({"name": "hold", "description": "Hold.", "concurrency": "exclusive", "trust": "trusted", "permission": "allow"}),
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

fn tool(name: &str, trust: &str, timeout_ms: u64) -> Value {
    json!({
        "name": name,
        "description": "Waits for the host.",
        "concurrency": "exclusive",
        "trust": trust,
        "timeout_ms": timeout_ms,
        "permission": "allow",
    })
}

async fn dispatch(conn: &mut Conn, instance_id: &str) -> String {
    conn.rpc(
        "instance.dispatch",
        json!({"instance_id": instance_id, "port_id": "chat", "payload": {"message": "go"}}),
    )
    .await
    .unwrap()["turn_id"]
        .as_str()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn a_host_tool_registered_again_with_review_asks_in_the_running_instance() {
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![hold("c1"), hold("c2"), text("done")],
    ));
    let (mut conn, shutdown, sock) = start(provider).await;
    conn.rpc("registry.register_tool", tool("hold", "trusted", 60_000))
        .await
        .unwrap();
    conn.rpc(
        "template.upsert",
        json!({"id": "tighten", "model": "scripted/m1", "tools": ["hold"]}),
    )
    .await
    .unwrap();
    dispatch(&mut conn, "tighten:alice").await;

    tokio::time::timeout(Duration::from_secs(10), async {
        let (first, _) = conn.next_tool_call().await;
        let mut reviewed = tool("hold", "trusted", 60_000);
        reviewed["permission"] = json!("ask_if_mutating");
        conn.rpc_during_turn("registry.register_tool", reviewed)
            .await;
        conn.reply_tool(first, "held").await;
        loop {
            match read_frame(&mut conn.reader).await.unwrap() {
                WireFrame::Request { method, .. } if method == "host.invoke_tool" => {
                    panic!("a mutating call ran without the review its new registration asks for");
                }
                WireFrame::Notification { method, params } if method == "turn.suspended" => {
                    assert_eq!(params["interaction"]["kind"], "tool_approval");
                    break;
                }
                WireFrame::Notification { method, params } if method == "turn.failed" => {
                    panic!("turn failed: {params}");
                }
                _ => {}
            }
        }
    })
    .await
    .expect("the turn suspends for approval");

    shutdown.cancel();
    let _ = std::fs::remove_file(&sock);
}

#[tokio::test]
async fn a_plugin_tool_runs_with_the_latest_registered_timeout() {
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![tool_call("c1", "slow"), text("done")],
    ));
    let (mut conn, shutdown, sock) = start(provider).await;
    conn.rpc("registry.register_tool", tool("slow", "trusted", 1_000))
        .await
        .unwrap();
    conn.rpc(
        "registry.register_plugin",
        json!({"name": "kit", "tools": ["slow"]}),
    )
    .await
    .unwrap();
    conn.rpc("registry.register_tool", tool("slow", "trusted", 5_000))
        .await
        .unwrap();
    conn.rpc(
        "template.upsert",
        json!({"id": "kit_user", "model": "scripted/m1", "plugins": ["kit"]}),
    )
    .await
    .unwrap();
    let turn_id = dispatch(&mut conn, "kit_user:alice").await;

    tokio::time::timeout(Duration::from_secs(10), async {
        let (call, params) = conn.next_tool_call().await;
        assert_eq!(params["tool_name"], "slow");
        assert_eq!(params["timeout_ms"], 5_000);
        conn.reply_tool(call, "done").await;
        conn.turn_completed(&turn_id).await;
    })
    .await
    .expect("the plugin tool runs");

    shutdown.cancel();
    let _ = std::fs::remove_file(&sock);
}

#[tokio::test]
async fn a_loaded_instance_routes_host_tools_to_the_host_of_its_registration() {
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![
            hold("c1"),
            hold("c2"),
            text("first"),
            hold("c3"),
            text("second"),
        ],
    ));
    let (mut first_host, shutdown, sock) = start(provider).await;
    first_host
        .rpc("registry.register_tool", tool("hold", "trusted", 60_000))
        .await
        .unwrap();
    let template = json!({"id": "routed", "model": "scripted/m1", "tools": ["hold"]});
    first_host
        .rpc("template.upsert", template.clone())
        .await
        .unwrap();
    let alice = dispatch(&mut first_host, "routed:alice").await;
    let (c1, _) = tokio::time::timeout(Duration::from_secs(10), first_host.next_tool_call())
        .await
        .unwrap();

    let mut second_host = connect(&sock, "second-host", true, "0.15").await;
    second_host
        .rpc("registry.register_tool", tool("hold", "trusted", 60_000))
        .await
        .unwrap();
    second_host.rpc("template.upsert", template).await.unwrap();

    first_host.reply_tool(c1, "one").await;
    let (c2, _) = tokio::time::timeout(Duration::from_secs(5), first_host.next_tool_call())
        .await
        .expect("the loaded instance keeps calling the host it was registered by");
    first_host.reply_tool(c2, "two").await;
    tokio::time::timeout(Duration::from_secs(10), first_host.turn_completed(&alice))
        .await
        .unwrap();

    dispatch(&mut second_host, "routed:bob").await;
    let (c3, params) = tokio::time::timeout(Duration::from_secs(10), second_host.next_tool_call())
        .await
        .expect("a newly loaded instance calls the host of the newest registration");
    assert_eq!(params["tool_name"], "hold");
    second_host.reply_tool(c3, "three").await;

    shutdown.cancel();
    let _ = std::fs::remove_file(&sock);
}

fn guarded(approval: bool) -> Value {
    json!({
        "name": "act",
        "description": "Acts for the user.",
        "concurrency": "exclusive",
        "trust": "trusted",
        "permission": if approval { "ask" } else { "allow" },
    })
}

impl Conn {
    async fn asks_before_running(&mut self) -> Value {
        loop {
            match read_frame(&mut self.reader).await.unwrap() {
                WireFrame::Request { method, params, .. } if method == "host.invoke_tool" => {
                    panic!("{} ran without approval", params["tool_name"]);
                }
                WireFrame::Notification { method, params } if method == "turn.suspended" => {
                    return params["interaction"].clone();
                }
                WireFrame::Notification { method, params } if method == "turn.failed" => {
                    panic!("turn failed: {params}");
                }
                _ => {}
            }
        }
    }
}

#[tokio::test]
async fn a_host_tools_approval_tightens_at_once_and_loosens_with_the_next_load() {
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![
            hold("c1"),
            tool_call("c2", "act"),
            hold("c3"),
            tool_call("c4", "act"),
            tool_call("c5", "act"),
            text("done"),
        ],
    ));
    let (mut conn, shutdown, sock) = start(provider).await;
    conn.rpc("registry.register_tool", tool("hold", "trusted", 60_000))
        .await
        .unwrap();
    conn.rpc("registry.register_tool", guarded(false))
        .await
        .unwrap();
    conn.rpc(
        "template.upsert",
        json!({"id": "guard", "model": "scripted/m1", "tools": ["hold", "act"]}),
    )
    .await
    .unwrap();

    tokio::time::timeout(Duration::from_secs(10), async {
        dispatch(&mut conn, "guard:alice").await;
        let (held, _) = conn.next_tool_call().await;
        conn.rpc_during_turn("registry.register_tool", guarded(true))
            .await;
        conn.reply_tool(held, "held").await;
        let asked = conn.asks_before_running().await;
        assert_eq!(asked["kind"], "tool_approval");
        assert_eq!(asked["payload"]["tool_name"], "act");

        dispatch(&mut conn, "guard:bob").await;
        let (held, _) = conn.next_tool_call().await;
        conn.rpc_during_turn("registry.register_tool", guarded(false))
            .await;
        conn.reply_tool(held, "held").await;
        let asked = conn.asks_before_running().await;
        assert_eq!(asked["payload"]["tool_name"], "act");

        let carol = dispatch(&mut conn, "guard:carol").await;
        let (call, params) = conn.next_tool_call().await;
        assert_eq!(params["tool_name"], "act");
        conn.reply_tool(call, "acted").await;
        conn.turn_completed(&carol).await;
    })
    .await
    .expect("approval follows the snapshot rules");

    shutdown.cancel();
    let _ = std::fs::remove_file(&sock);
}

#[tokio::test]
async fn a_plugin_is_a_new_version_when_its_tools_approval_changes() {
    let provider = Arc::new(ScriptedProvider::new("scripted", Vec::new()));
    let (mut conn, shutdown, sock) = start(provider).await;
    let plugin = json!({"name": "kit", "tools": ["act"]});
    conn.rpc("registry.register_tool", guarded(false))
        .await
        .unwrap();
    let first = conn
        .rpc("registry.register_plugin", plugin.clone())
        .await
        .unwrap();
    assert_eq!(first["changed"], true);
    conn.rpc("registry.register_tool", guarded(true))
        .await
        .unwrap();
    let tightened = conn
        .rpc("registry.register_plugin", plugin.clone())
        .await
        .unwrap();
    assert_eq!(
        tightened["changed"], true,
        "the approval change kept the old version"
    );
    let same = conn.rpc("registry.register_plugin", plugin).await.unwrap();
    assert_eq!(same["changed"], false);

    shutdown.cancel();
    let _ = std::fs::remove_file(&sock);
}

#[tokio::test]
async fn pre_0_15_allow_and_approval_false_review_mutating_calls() {
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![
            tool_call("c1", "act"),
            tool_call("c2", "act"),
            tool_call("c3", "act"),
        ],
    ));
    let (mut conn, shutdown, sock) = start_at(provider, "0.14").await;
    conn.rpc("registry.register_tool", guarded(false))
        .await
        .unwrap();
    conn.rpc(
        "template.upsert",
        json!({"id": "guard", "model": "scripted/m1", "tools": ["act"], "permission_mode": "ask"}),
    )
    .await
    .unwrap();

    tokio::time::timeout(Duration::from_secs(10), async {
        dispatch(&mut conn, "guard:alice").await;
        let asked = conn.asks_before_running().await;
        assert_eq!(asked["payload"]["tool_name"], "act");

        let mut legacy = guarded(false);
        legacy.as_object_mut().unwrap().remove("permission");
        legacy["approval"] = json!(false);
        conn.rpc("registry.register_tool", legacy).await.unwrap();
        dispatch(&mut conn, "guard:bob").await;
        let asked = conn.asks_before_running().await;
        assert_eq!(asked["payload"]["tool_name"], "act");

        let mut unset = guarded(false);
        unset.as_object_mut().unwrap().remove("permission");
        conn.rpc("registry.register_tool", unset).await.unwrap();
        dispatch(&mut conn, "guard:carol").await;
        let asked = conn.asks_before_running().await;
        assert_eq!(asked["payload"]["tool_name"], "act");
    })
    .await
    .expect("pre-0.15 clients review mutating calls");

    shutdown.cancel();
    let _ = std::fs::remove_file(&sock);
}

#[tokio::test]
async fn runtime_managed_builtin_tools_are_rejected_by_name() {
    let provider = Arc::new(ScriptedProvider::new("scripted", vec![]));
    let (mut conn, shutdown, sock) = start(provider).await;
    for tool in [
        "read_skill_resource",
        "search_tools",
        "call_tool",
        "spawn_subagent",
        "load_skill",
        "list_subagents",
        "resume_subagent",
        "discard_subagent",
        "schedule_wakeup",
        "list_schedules",
        "cancel_schedule",
    ] {
        let expected = format!("unregistered tool '{tool}'");
        let upsert = conn
            .rpc(
                "template.upsert",
                json!({"id": "bad", "model": "scripted/m1", "tools": [tool]}),
            )
            .await
            .unwrap_err();
        assert!(
            upsert.message.contains(&expected),
            "{tool}: {}",
            upsert.message
        );
        let register = conn
            .rpc(
                "registry.register_template",
                json!({
                    "id": "bad",
                    "version": "0.1.0",
                    "persona": "p",
                    "model_policy": { "primary": { "provider": "scripted", "model": "m1" } },
                    "allowed_tools": [tool],
                    "ports": [{
                        "id": "chat",
                        "stream_mode": "LiveText",
                        "has_verifier_gate": false,
                        "max_gate_retries": 0
                    }]
                }),
            )
            .await
            .unwrap_err();
        assert!(
            register.message.contains(&expected),
            "{tool}: {}",
            register.message
        );
    }
    shutdown.cancel();
    let _ = std::fs::remove_file(&sock);
}

#[tokio::test]
async fn legacy_clear_taint_is_a_harmless_noop() {
    let provider = Arc::new(ScriptedProvider::new("scripted", vec![]));
    let (mut conn, shutdown, sock) = start_at(provider, "0.14").await;
    let result = conn
        .rpc(
            "instance.clear_taint",
            json!({"template_id": "guard", "key": "alice"}),
        )
        .await
        .unwrap();
    assert_eq!(result, json!({"ok": true}));
    assert!(
        conn.rpc("instance.clear_taint", json!({"template_id": "guard"}))
            .await
            .is_err()
    );
    shutdown.cancel();
    let _ = std::fs::remove_file(&sock);
}

#[tokio::test]
async fn current_protocol_clear_taint_is_an_unknown_method() {
    let provider = Arc::new(ScriptedProvider::new("scripted", vec![]));
    let (mut conn, shutdown, sock) = start_at(provider, "0.15").await;
    let err = conn
        .rpc(
            "instance.clear_taint",
            json!({"template_id": "guard", "key": "alice"}),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, -32601);
    shutdown.cancel();
    let _ = std::fs::remove_file(&sock);
}

#[tokio::test]
async fn current_protocol_explicit_allow_runs_mutating_calls_unreviewed() {
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![tool_call("c1", "act"), text("done")],
    ));
    let (mut conn, shutdown, sock) = start_at(provider, "0.15").await;
    conn.rpc("registry.register_tool", guarded(false))
        .await
        .unwrap();
    conn.rpc(
        "template.upsert",
        json!({"id": "guard", "model": "scripted/m1", "tools": ["act"], "permission_mode": "ask"}),
    )
    .await
    .unwrap();

    tokio::time::timeout(Duration::from_secs(10), async {
        let alice = dispatch(&mut conn, "guard:alice").await;
        let (call, params) = conn.next_tool_call().await;
        assert_eq!(params["tool_name"], "act");
        conn.reply_tool(call, "acted").await;
        conn.turn_completed(&alice).await;
    })
    .await
    .expect("a 0.15 allow runs unreviewed");

    shutdown.cancel();
    let _ = std::fs::remove_file(&sock);
}
