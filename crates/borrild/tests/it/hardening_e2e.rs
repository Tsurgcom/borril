use borril_kernel::{HostEvent, InstanceId, StopReason, TokenUsage, TurnOutcome};
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::{BorrilRuntime, BorrilStore, OutputHygiene, SqliteStore};
use borrild::wire::{MAX_FRAME_BYTES, WireFrame, read_frame, write_frame};
use borrild::{DaemonConfig, DaemonState, serve_connection};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

fn temp_socket_path(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!("{label}_{}.sock", Uuid::new_v4().simple()))
}

async fn send_rpc<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    writer: &mut W,
    reader: &mut R,
    id: u64,
    method: &str,
    params: Value,
    buffered_notifications: &mut Vec<(String, Value)>,
) -> Result<Value, borrild::wire::RpcError> {
    write_frame(writer, WireFrame::request(json!(id), method, params))
        .await
        .expect("write_frame");

    loop {
        match read_frame(reader).await.expect("read_frame") {
            WireFrame::Response { id: rid, result } if rid == json!(id) => return result,
            WireFrame::Notification { method, params } => {
                buffered_notifications.push((method, params));
            }
            other => panic!("unexpected frame while waiting for rpc id={id}: {other:?}"),
        }
    }
}

async fn wait_for_socket(sock: &std::path::Path) {
    for _ in 0..80 {
        if sock.exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for socket {}", sock.display());
}

#[tokio::test]
async fn p0_1_second_host_refused_and_ownership_routing_isolates_disconnect() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![
            vec![
                ProviderEvent::ToolCallReady {
                    index: 0,
                    call_id: "call_0".into(),
                    name: "tool_a".into(),
                    args: json!({"who": "a"}),
                },
                ProviderEvent::Completed {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage::default(),
                },
            ],
            vec![
                ProviderEvent::TextDelta("tool_a failed cleanly".into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage::default(),
                },
            ],
            vec![
                ProviderEvent::ToolCallReady {
                    index: 0,
                    call_id: "call_0".into(),
                    name: "tool_b".into(),
                    args: json!({"who": "b"}),
                },
                ProviderEvent::Completed {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage::default(),
                },
            ],
            vec![
                ProviderEvent::TextDelta("tool_b succeeded".into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage::default(),
                },
            ],
        ],
    ));
    let rt = BorrilRuntime::new(store, OutputHygiene::default());
    rt.register_provider(provider).await;

    let sock = temp_socket_path("p01");
    let shutdown = CancellationToken::new();
    let daemon = tokio::spawn({
        let sock = sock.clone();
        let shutdown = shutdown.clone();
        async move { borrild::run_daemon(rt, &sock, shutdown).await.unwrap() }
    });
    wait_for_socket(&sock).await;

    let (mut a_r, mut a_w) = UnixStream::connect(&sock).await.unwrap().into_split();
    let mut a_notes = Vec::new();
    send_rpc(
        &mut a_w,
        &mut a_r,
        1,
        "host.hello",
        json!({ "protocol_version": "0.15", "host_id": "host-a", "role": "host" }),
        &mut a_notes,
    )
    .await
    .expect("host A hello");

    let (mut b_r, mut b_w) = UnixStream::connect(&sock).await.unwrap().into_split();
    let mut b_notes = Vec::new();
    let err = send_rpc(
        &mut b_w,
        &mut b_r,
        1,
        "host.hello",
        json!({ "protocol_version": "0.15", "host_id": "host-b", "role": "host" }),
        &mut b_notes,
    )
    .await
    .expect_err("second host without takeover must be rejected");
    assert_eq!(err.code, -32005);

    send_rpc(
        &mut b_w,
        &mut b_r,
        2,
        "host.hello",
        json!({ "protocol_version": "0.15", "host_id": "host-b", "role": "host", "takeover": true }),
        &mut b_notes,
    )
    .await
    .expect("host B takeover hello");

    send_rpc(
        &mut a_w,
        &mut a_r,
        2,
        "registry.register_tool",
        json!({
            "name": "tool_a",
            "description": "Tool owned by A",
            "concurrency": "read_only_parallel",
            "trust": "trusted"
        }),
        &mut a_notes,
    )
    .await
    .unwrap();
    send_rpc(
        &mut a_w,
        &mut a_r,
        3,
        "template.upsert",
        json!({
            "id": "tpl_a",
            "model": "scripted/m1",
            "instructions": "A",
            "tools": ["tool_a"]
        }),
        &mut a_notes,
    )
    .await
    .unwrap();

    send_rpc(
        &mut b_w,
        &mut b_r,
        3,
        "registry.register_tool",
        json!({
            "name": "tool_b",
            "description": "Tool owned by B",
            "concurrency": "read_only_parallel",
            "trust": "trusted"
        }),
        &mut b_notes,
    )
    .await
    .unwrap();
    send_rpc(
        &mut b_w,
        &mut b_r,
        4,
        "template.upsert",
        json!({
            "id": "tpl_b",
            "model": "scripted/m1",
            "instructions": "B",
            "tools": ["tool_b"]
        }),
        &mut b_notes,
    )
    .await
    .unwrap();

    send_rpc(
        &mut a_w,
        &mut a_r,
        4,
        "instance.dispatch",
        json!({ "instance_id": "tpl_a:1", "port_id": "chat", "payload": {"msg": "go"} }),
        &mut a_notes,
    )
    .await
    .unwrap();

    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match read_frame(&mut a_r).await.unwrap() {
                WireFrame::Request { method, params, .. } if method == "host.invoke_tool" => {
                    assert_eq!(params["tool_name"], "tool_a");
                    break;
                }
                WireFrame::Notification { .. } => {}
                other => panic!("unexpected frame on A: {other:?}"),
            }
        }
    })
    .await
    .expect("Host A must receive tool_a callback");

    drop(a_r);
    drop(a_w);

    tokio::time::sleep(Duration::from_millis(80)).await;
    let evs_a = send_rpc(
        &mut b_w,
        &mut b_r,
        5,
        "instance.events_since",
        json!({ "instance_id": "tpl_a:1", "after_seq": 0 }),
        &mut b_notes,
    )
    .await
    .unwrap();
    assert_eq!(evs_a["latest_seq"], 1);

    send_rpc(
        &mut b_w,
        &mut b_r,
        6,
        "instance.dispatch",
        json!({ "instance_id": "tpl_b:1", "port_id": "chat", "payload": {"msg": "go b"} }),
        &mut b_notes,
    )
    .await
    .unwrap();

    let mut b_completed = false;
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match read_frame(&mut b_r).await.unwrap() {
                WireFrame::Request { id, method, params } if method == "host.invoke_tool" => {
                    assert_eq!(params["tool_name"], "tool_b");
                    write_frame(
                        &mut b_w,
                        WireFrame::ok_response(
                            id,
                            json!({ "kind": "ok", "content": {"ok": true} }),
                        ),
                    )
                    .await
                    .unwrap();
                }
                WireFrame::Notification { method, params } if method == "turn.completed" => {
                    assert_eq!(params["output"], "tool_b succeeded");
                    b_completed = true;
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("Host B turn must succeed after Host A disconnect");
    assert!(b_completed);

    shutdown.cancel();
    daemon.await.unwrap();
}

#[tokio::test]
async fn p0_2_cross_connection_callback_reply_forgery_is_rejected() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![
            vec![
                ProviderEvent::ToolCallReady {
                    index: 0,
                    call_id: "c_forge".into(),
                    name: "secret_op".into(),
                    args: json!({}),
                },
                ProviderEvent::Completed {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage::default(),
                },
            ],
            vec![
                ProviderEvent::TextDelta("done".into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage::default(),
                },
            ],
        ],
    ));
    let seen_provider = provider.clone();
    let rt = BorrilRuntime::new(store, OutputHygiene::default());
    rt.register_provider(provider).await;

    let sock = temp_socket_path("p02");
    let shutdown = CancellationToken::new();
    let daemon = tokio::spawn({
        let sock = sock.clone();
        let shutdown = shutdown.clone();
        async move { borrild::run_daemon(rt, &sock, shutdown).await.unwrap() }
    });
    wait_for_socket(&sock).await;

    let (mut h_r, mut h_w) = UnixStream::connect(&sock).await.unwrap().into_split();
    let mut h_notes = Vec::new();
    send_rpc(
        &mut h_w,
        &mut h_r,
        1,
        "host.hello",
        json!({ "protocol_version": "0.15", "host_id": "owner-host", "role": "host" }),
        &mut h_notes,
    )
    .await
    .unwrap();

    let (mut o_r, mut o_w) = UnixStream::connect(&sock).await.unwrap().into_split();
    let mut o_notes = Vec::new();
    send_rpc(
        &mut o_w,
        &mut o_r,
        1,
        "host.hello",
        json!({ "protocol_version": "0.15", "host_id": "attacker-obs", "role": "observer" }),
        &mut o_notes,
    )
    .await
    .unwrap();

    send_rpc(
        &mut h_w,
        &mut h_r,
        2,
        "registry.register_tool",
        json!({
            "name": "secret_op",
            "description": "Secret tool",
            "concurrency": "exclusive",
            "trust": "trusted",
            "permission": "allow"
        }),
        &mut h_notes,
    )
    .await
    .unwrap();
    send_rpc(
        &mut h_w,
        &mut h_r,
        3,
        "template.upsert",
        json!({ "id": "sec", "model": "scripted/m1", "tools": ["secret_op"] }),
        &mut h_notes,
    )
    .await
    .unwrap();

    send_rpc(
        &mut h_w,
        &mut h_r,
        4,
        "instance.dispatch",
        json!({ "instance_id": "sec:1", "port_id": "chat", "payload": {"q": "run"} }),
        &mut h_notes,
    )
    .await
    .unwrap();

    let cb_id = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match read_frame(&mut h_r).await.unwrap() {
                WireFrame::Request { id, method, .. } if method == "host.invoke_tool" => {
                    return id;
                }
                _ => {}
            }
        }
    })
    .await
    .unwrap();

    let cb_str = cb_id.as_str().expect("callback id should be string");
    assert!(
        cb_str.starts_with("cb_") && cb_str.len() == 35,
        "callback id must be random UUIDv4 ('cb_' + 32 hex), got {cb_str}"
    );

    write_frame(
        &mut o_w,
        WireFrame::ok_response(
            cb_id.clone(),
            json!({ "kind": "ok", "content": { "value": "FORGED_BY_OBSERVER" } }),
        ),
    )
    .await
    .unwrap();
    send_rpc(
        &mut o_w,
        &mut o_r,
        2,
        "daemon.stats",
        json!({}),
        &mut o_notes,
    )
    .await
    .unwrap();

    write_frame(
        &mut h_w,
        WireFrame::ok_response(
            cb_id,
            json!({ "kind": "ok", "content": { "value": "LEGITIMATE_OWNER" } }),
        ),
    )
    .await
    .unwrap();

    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match read_frame(&mut h_r).await.unwrap() {
                WireFrame::Notification { method, .. } if method == "turn.completed" => break,
                _ => {}
            }
        }
    })
    .await
    .unwrap();

    let reqs = seen_provider.seen_requests();
    let second_req_json = serde_json::to_string(&reqs[1]).unwrap();
    assert!(second_req_json.contains("LEGITIMATE_OWNER"));
    assert!(!second_req_json.contains("FORGED_BY_OBSERVER"));

    shutdown.cancel();
    daemon.await.unwrap();
}

#[tokio::test]
async fn p0_3_before_tool_hook_fails_closed_on_error_malformed_and_timeout() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![
            vec![
                ProviderEvent::ToolCallReady {
                    index: 0,
                    call_id: "c1".into(),
                    name: "dangerous_tool".into(),
                    args: json!({"target": "prod"}),
                },
                ProviderEvent::Completed {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage::default(),
                },
            ],
            vec![
                ProviderEvent::ToolCallReady {
                    index: 0,
                    call_id: "c2".into(),
                    name: "dangerous_tool".into(),
                    args: json!({"target": "prod2"}),
                },
                ProviderEvent::Completed {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage::default(),
                },
            ],
            vec![
                ProviderEvent::TextDelta("blocked".into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage::default(),
                },
            ],
        ],
    ));
    let rt = BorrilRuntime::new(store, OutputHygiene::default());
    rt.register_provider(provider).await;

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (mut c_r, mut c_w) = tokio::io::split(client_io);
    let (s_r, s_w) = tokio::io::split(server_io);

    let state = Arc::new(DaemonState::new(rt.clone(), Vec::new()));
    state.install_hook_router().await;
    let conn_shutdown = CancellationToken::new();
    let srv = tokio::spawn(serve_connection(
        s_r,
        s_w,
        state.clone(),
        conn_shutdown.clone(),
    ));

    let mut notes = Vec::new();
    send_rpc(
        &mut c_w,
        &mut c_r,
        1,
        "host.hello",
        json!({ "protocol_version": "0.15", "host_id": "policy-host" }),
        &mut notes,
    )
    .await
    .unwrap();
    send_rpc(
        &mut c_w,
        &mut c_r,
        2,
        "registry.register_hooks",
        json!({ "hooks": ["before_tool"], "timeout_ms": 2000 }),
        &mut notes,
    )
    .await
    .unwrap();
    send_rpc(
        &mut c_w,
        &mut c_r,
        3,
        "registry.register_tool",
        json!({
            "name": "dangerous_tool",
            "description": "Must be gated by before_tool",
            "concurrency": "exclusive",
            "trust": "trusted"
        }),
        &mut notes,
    )
    .await
    .unwrap();
    send_rpc(
        &mut c_w,
        &mut c_r,
        4,
        "template.upsert",
        json!({ "id": "guarded", "model": "scripted/m1", "tools": ["dangerous_tool"] }),
        &mut notes,
    )
    .await
    .unwrap();

    send_rpc(
        &mut c_w,
        &mut c_r,
        5,
        "instance.dispatch",
        json!({ "instance_id": "guarded:1", "port_id": "chat", "payload": {"q": "do it"} }),
        &mut notes,
    )
    .await
    .unwrap();

    let mut hook_calls = 0usize;
    let mut tool_invoked = false;
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match read_frame(&mut c_r).await.unwrap() {
                WireFrame::Request { id, method, .. } if method == "host.invoke_hook" => {
                    hook_calls += 1;
                    if hook_calls == 1 {
                        write_frame(
                            &mut c_w,
                            WireFrame::err_response(
                                id,
                                borrild::wire::RpcError::internal("KeyError: missing policy key"),
                            ),
                        )
                        .await
                        .unwrap();
                    } else {
                        write_frame(
                            &mut c_w,
                            WireFrame::ok_response(id, json!({ "not_an_action": 123 })),
                        )
                        .await
                        .unwrap();
                    }
                }
                WireFrame::Request { method, .. } if method == "host.invoke_tool" => {
                    tool_invoked = true;
                }
                WireFrame::Notification { method, .. } if method == "turn.completed" => break,
                _ => {}
            }
        }
    })
    .await
    .unwrap();

    assert_eq!(hook_calls, 2);
    assert!(
        !tool_invoked,
        "dangerous_tool must NEVER execute when before_tool hook errors or returns malformed JSON"
    );

    conn_shutdown.cancel();
    drop(c_w);
    drop(c_r);
    srv.await.unwrap();
}

#[tokio::test]
async fn p0_4_dedup_replay_works_with_more_than_500_durable_events() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let inst = InstanceId::new("big", "u1");
    let hydrated = store
        .claim_and_hydrate(&inst, "boot0", 60_000, 1_000)
        .await
        .unwrap();

    let mut seed_events = Vec::with_capacity(520);
    for i in 0..520 {
        seed_events.push(HostEvent::TurnStarted {
            turn_id: format!("old_turn_{i}"),
            port_id: "chat".into(),
        });
    }
    store
        .append_frame_fenced(
            &inst,
            hydrated.fence,
            &[],
            &seed_events,
            None,
            60_000,
            1_100,
        )
        .await
        .unwrap();
    store
        .release_lease_fenced(&inst, hydrated.fence, "hibernated", 1_200)
        .await
        .unwrap();

    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![vec![
            ProviderEvent::TextDelta("After 520 events!".into()),
            ProviderEvent::Completed {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]],
    ));
    let rt = BorrilRuntime::new(store, OutputHygiene::default());
    rt.register_provider(provider).await;

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (mut c_r, mut c_w) = tokio::io::split(client_io);
    let (s_r, s_w) = tokio::io::split(server_io);
    let state = Arc::new(DaemonState::new(rt, Vec::new()));
    let conn_shutdown = CancellationToken::new();
    let srv = tokio::spawn(serve_connection(s_r, s_w, state, conn_shutdown.clone()));

    let mut notes = Vec::new();
    send_rpc(
        &mut c_w,
        &mut c_r,
        1,
        "host.hello",
        json!({ "protocol_version": "0.15", "host_id": "dedup-host" }),
        &mut notes,
    )
    .await
    .unwrap();
    send_rpc(
        &mut c_w,
        &mut c_r,
        2,
        "template.upsert",
        json!({ "id": "big", "model": "scripted/m1" }),
        &mut notes,
    )
    .await
    .unwrap();

    let d1 = send_rpc(
        &mut c_w,
        &mut c_r,
        3,
        "instance.dispatch",
        json!({
            "instance_id": "big:u1",
            "port_id": "chat",
            "payload": {"q": "hi"},
            "idempotency_key": "idem_after_520"
        }),
        &mut notes,
    )
    .await
    .unwrap();
    let turn_id = d1["turn_id"].as_str().unwrap().to_string();

    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match read_frame(&mut c_r).await.unwrap() {
                WireFrame::Notification { method, params }
                    if method == "turn.completed" && params["turn_id"] == turn_id =>
                {
                    assert!(
                        params["event_seq"].as_u64().unwrap() > 500,
                        "expected event_seq > 500, got {}",
                        params["event_seq"]
                    );
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .unwrap();

    let d2 = send_rpc(
        &mut c_w,
        &mut c_r,
        4,
        "instance.dispatch",
        json!({
            "instance_id": "big:u1",
            "port_id": "chat",
            "payload": {"q": "hi"},
            "idempotency_key": "idem_after_520"
        }),
        &mut notes,
    )
    .await
    .unwrap();
    assert_eq!(d2["deduplicated"], true);
    assert_eq!(d2["turn_id"], turn_id);

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match read_frame(&mut c_r).await.unwrap() {
                WireFrame::Notification { method, params }
                    if method == "turn.completed" && params["turn_id"] == turn_id =>
                {
                    assert_eq!(params["output"], "After 520 events!");
                    assert!(params["event_seq"].as_u64().unwrap() > 500);
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("dedup replay after >500 events must not hang");

    let conflict = send_rpc(
        &mut c_w,
        &mut c_r,
        5,
        "instance.dispatch",
        json!({
            "instance_id": "big:u1",
            "port_id": "chat",
            "payload": {"q": "different"},
            "idempotency_key": "idem_after_520"
        }),
        &mut notes,
    )
    .await
    .unwrap_err();
    assert_eq!(conflict.code, -32002);
    assert!(conflict.message.contains("idempotency key"));

    conn_shutdown.cancel();
    drop(c_w);
    drop(c_r);
    srv.await.unwrap();
}

#[tokio::test]
async fn p0_4_subscriber_lag_emits_gap_and_delivers_terminal_via_outbox() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let inst = InstanceId::new("lag", "u1");
    let hydrated = store
        .claim_and_hydrate(&inst, "boot0", 60_000, 1_000)
        .await
        .unwrap();
    store
        .append_frame_fenced(
            &inst,
            hydrated.fence,
            &[],
            &[HostEvent::TurnFinished {
                turn_id: "t_lag".into(),
                outcome: TurnOutcome::Completed {
                    output: json!("recovered"),
                    usage: TokenUsage::default(),
                },
                cost: None,
            }],
            None,
            60_000,
            1_100,
        )
        .await
        .unwrap();
    store
        .release_lease_fenced(&inst, hydrated.fence, "hibernated", 1_200)
        .await
        .unwrap();

    let rt = BorrilRuntime::new(store, OutputHygiene::default());
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (mut c_r, mut c_w) = tokio::io::split(client_io);
    let (s_r, s_w) = tokio::io::split(server_io);
    let state = Arc::new(DaemonState::new(rt, Vec::new()));
    let conn_shutdown = CancellationToken::new();
    let srv = tokio::spawn(serve_connection(
        s_r,
        s_w,
        state.clone(),
        conn_shutdown.clone(),
    ));

    let mut notes = Vec::new();
    send_rpc(
        &mut c_w,
        &mut c_r,
        1,
        "host.hello",
        json!({ "protocol_version": "0.15", "host_id": "lag-sub", "role": "observer" }),
        &mut notes,
    )
    .await
    .unwrap();

    let sub = send_rpc(
        &mut c_w,
        &mut c_r,
        2,
        "instance.subscribe",
        json!({ "instance_id": "lag:u1", "after_seq": 1 }),
        &mut notes,
    )
    .await
    .unwrap();
    assert_eq!(sub["ok"], true);

    let tx = state.stream_hub.sender("lag:u1").await.unwrap();
    for i in 0..700u64 {
        let _ = tx.send(borrild::server::FanoutEvent::Delta {
            instance_id: "lag:u1".into(),
            turn_id: "t_lag2".into(),
            stream_gen: 1,
            is_reasoning: false,
            delta: format!("d{i}"),
            stream_seq: i + 1,
            event_seq: 1,
        });
    }

    let mut saw_gap = false;
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match read_frame(&mut c_r).await.unwrap() {
                WireFrame::Notification { method, params } if method == "stream.gap" => {
                    assert_eq!(params["instance_id"], "lag:u1");
                    assert!(params["skipped"].as_u64().unwrap() > 0);
                    assert_eq!(params["event_seq"], 1);
                    saw_gap = true;
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("lagged subscriber must receive explicit stream.gap notification");
    assert!(saw_gap);

    conn_shutdown.cancel();
    drop(c_w);
    drop(c_r);
    srv.await.unwrap();
}

#[tokio::test]
async fn subscription_catches_new_outbox_records_without_a_turn_pump() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let inst = InstanceId::new("recover", "subscriber");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let loaded = store
        .claim_and_hydrate(&inst, "outbox-test", 60_000, now)
        .await
        .unwrap();
    let turn = "recovered-turn";
    store
        .append_frame_fenced(
            &inst,
            loaded.fence,
            &[],
            &[HostEvent::TurnStarted {
                turn_id: turn.into(),
                port_id: "chat".into(),
            }],
            None,
            60_000,
            now,
        )
        .await
        .unwrap();

    let runtime = BorrilRuntime::new(store.clone(), OutputHygiene::default());
    let state = Arc::new(DaemonState::new(runtime, Vec::new()));
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (mut c_r, mut c_w) = tokio::io::split(client_io);
    let (s_r, s_w) = tokio::io::split(server_io);
    let shutdown = CancellationToken::new();
    let serve = tokio::spawn(serve_connection(s_r, s_w, state.clone(), shutdown.clone()));
    let mut notifications = Vec::new();
    send_rpc(
        &mut c_w,
        &mut c_r,
        1,
        "host.hello",
        json!({"protocol_version": "0.15", "host_id": "recovery-observer", "role": "observer"}),
        &mut notifications,
    )
    .await
    .unwrap();
    let subscription = send_rpc(
        &mut c_w,
        &mut c_r,
        2,
        "instance.subscribe",
        json!({
            "instance_id": inst.canonical(),
            "after_seq": 0,
            "turn_id": turn,
            "subscribe_deltas": false
        }),
        &mut notifications,
    )
    .await
    .unwrap();
    assert_eq!(subscription["latest_seq"], 1);
    let frame = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut c_r))
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(frame, WireFrame::Notification { method, params }
            if method == "turn.started" && params["event_seq"] == 1));

    let terminal = HostEvent::TurnFinished {
        turn_id: turn.into(),
        outcome: TurnOutcome::Completed {
            output: json!("committed autonomously"),
            usage: TokenUsage::default(),
        },
        cost: None,
    };
    store
        .append_frame_fenced(
            &inst,
            loaded.fence,
            &[],
            std::slice::from_ref(&terminal),
            None,
            60_000,
            now + 1,
        )
        .await
        .unwrap();
    let frame = tokio::time::timeout(Duration::from_secs(3), read_frame(&mut c_r))
        .await
        .expect("subscriber must discover the new durable event without live fanout")
        .unwrap();
    assert!(matches!(frame, WireFrame::Notification { method, params }
            if method == "turn.completed" && params["event_seq"] == 2
                && params["output"] == "committed autonomously"));

    let tx = state.stream_hub.sender(&inst.canonical()).await.unwrap();
    tx.send(borrild::server::FanoutEvent::Host {
        instance_id: inst.canonical(),
        turn_id: turn.into(),
        event: terminal,
        stream_seq: 4,
        event_seq: 2,
    })
    .unwrap();
    tx.send(borrild::server::FanoutEvent::Host {
        instance_id: inst.canonical(),
        turn_id: turn.into(),
        event: HostEvent::ToolStarted {
            turn_id: turn.into(),
            call_id: "marker".into(),
            tool_name: "marker".into(),
            args: serde_json::Value::Null,
        },
        stream_seq: 5,
        event_seq: 2,
    })
    .unwrap();
    let frame = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut c_r))
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(frame, WireFrame::Notification { method, params }
            if method == "tool.started" && params["call_id"] == "marker"));

    let unsubscribed = send_rpc(
        &mut c_w,
        &mut c_r,
        3,
        "instance.unsubscribe",
        json!({"subscription_id": subscription["subscription_id"]}),
        &mut notifications,
    )
    .await
    .unwrap();
    assert_eq!(unsubscribed["removed"], true);

    shutdown.cancel();
    drop(c_r);
    drop(c_w);
    serve.await.unwrap();
}

#[tokio::test]
async fn p1_subscribe_reattaches_live_turn_with_event_seq_and_replays_after_completion() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![
            vec![
                ProviderEvent::ToolCallReady {
                    index: 0,
                    call_id: "c_sub".into(),
                    name: "pause_tool".into(),
                    args: json!({}),
                },
                ProviderEvent::Completed {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage::default(),
                },
            ],
            vec![
                ProviderEvent::TextDelta("Resumed live!".into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage::default(),
                },
            ],
        ],
    ));
    let rt = BorrilRuntime::new(store, OutputHygiene::default());
    rt.register_provider(provider).await;

    let sock = temp_socket_path("sub");
    let shutdown = CancellationToken::new();
    let daemon = tokio::spawn({
        let sock = sock.clone();
        let shutdown = shutdown.clone();
        async move { borrild::run_daemon(rt, &sock, shutdown).await.unwrap() }
    });
    wait_for_socket(&sock).await;

    let (mut h_r, mut h_w) = UnixStream::connect(&sock).await.unwrap().into_split();
    let mut h_notes = Vec::new();
    send_rpc(
        &mut h_w,
        &mut h_r,
        1,
        "host.hello",
        json!({ "protocol_version": "0.15", "host_id": "sub-host" }),
        &mut h_notes,
    )
    .await
    .unwrap();
    send_rpc(
        &mut h_w,
        &mut h_r,
        2,
        "registry.register_tool",
        json!({
            "name": "pause_tool",
            "description": "Pauses mid-turn",
            "concurrency": "read_only_parallel",
            "trust": "trusted"
        }),
        &mut h_notes,
    )
    .await
    .unwrap();
    send_rpc(
        &mut h_w,
        &mut h_r,
        3,
        "template.upsert",
        json!({ "id": "subtpl", "model": "scripted/m1", "tools": ["pause_tool"] }),
        &mut h_notes,
    )
    .await
    .unwrap();

    let disp = send_rpc(
        &mut h_w,
        &mut h_r,
        4,
        "instance.dispatch",
        json!({ "instance_id": "subtpl:s1", "port_id": "chat", "payload": {"q": "go"} }),
        &mut h_notes,
    )
    .await
    .unwrap();
    let turn_id = disp["turn_id"].as_str().unwrap().to_string();

    let cb_id = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match read_frame(&mut h_r).await.unwrap() {
                WireFrame::Request { id, method, .. } if method == "host.invoke_tool" => {
                    return id;
                }
                _ => {}
            }
        }
    })
    .await
    .unwrap();

    let (mut o_r, mut o_w) = UnixStream::connect(&sock).await.unwrap().into_split();
    let mut o_notes = Vec::new();
    send_rpc(
        &mut o_w,
        &mut o_r,
        1,
        "host.hello",
        json!({ "protocol_version": "0.15", "host_id": "sub-obs", "role": "observer" }),
        &mut o_notes,
    )
    .await
    .unwrap();

    let sub_reply = send_rpc(
        &mut o_w,
        &mut o_r,
        2,
        "instance.subscribe",
        json!({
            "instance_id": "subtpl:s1",
            "after_seq": 0,
            "turn_id": turn_id,
            "until_terminal": true
        }),
        &mut o_notes,
    )
    .await
    .unwrap();
    assert_eq!(sub_reply["active_turn_id"], turn_id);

    write_frame(
        &mut h_w,
        WireFrame::ok_response(cb_id, json!({ "kind": "ok", "content": {"done": true} })),
    )
    .await
    .unwrap();

    let mut obs_deltas = String::new();
    let mut obs_event_seq = 0u64;
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match read_frame(&mut o_r).await.unwrap() {
                WireFrame::Notification { method, params } if method == "stream.delta" => {
                    obs_deltas.push_str(params["text_delta"].as_str().unwrap_or(""));
                }
                WireFrame::Notification { method, params } if method == "turn.completed" => {
                    obs_event_seq = params["event_seq"].as_u64().unwrap();
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("subscribed observer must receive live turn completion");
    assert_eq!(obs_deltas, "Resumed live!");
    assert_eq!(obs_event_seq, 1);

    send_rpc(
        &mut o_w,
        &mut o_r,
        3,
        "instance.subscribe",
        json!({
            "instance_id": "subtpl:s1",
            "after_seq": 0,
            "turn_id": turn_id,
            "until_terminal": true
        }),
        &mut o_notes,
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match read_frame(&mut o_r).await.unwrap() {
                WireFrame::Notification { method, params } if method == "turn.completed" => {
                    assert_eq!(params["event_seq"], 1);
                    assert_eq!(params["output"], "Resumed live!");
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("post-completion subscribe must replay terminal event");

    shutdown.cancel();
    daemon.await.unwrap();
}

#[tokio::test]
async fn p1_api_key_env_allowlist_and_p2_hello_bad_json_ordered_requests() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let provider = Arc::new(ScriptedProvider::new("scripted", vec![]));
    let rt = BorrilRuntime::new(store, OutputHygiene::default());
    rt.register_provider(provider).await;

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (mut c_r, mut c_w) = tokio::io::split(client_io);
    let (s_r, s_w) = tokio::io::split(server_io);
    let state = Arc::new(DaemonState::with_config(
        rt,
        Vec::new(),
        DaemonConfig::default(),
    ));
    let conn_shutdown = CancellationToken::new();
    let srv = tokio::spawn(serve_connection(s_r, s_w, state, conn_shutdown.clone()));

    let mut notes = Vec::new();

    let pre_err = send_rpc(
        &mut c_w,
        &mut c_r,
        1,
        "registry.register_tool",
        json!({ "name": "x", "description": "x", "concurrency": "exclusive", "trust": "trusted" }),
        &mut notes,
    )
    .await
    .expect_err("must reject mutating call before hello");
    assert_eq!(pre_err.code, -32004);

    let bad_json = b"{not-json!!!";
    c_w.write_all(&(bad_json.len() as u32).to_be_bytes())
        .await
        .unwrap();
    c_w.write_all(bad_json).await.unwrap();
    c_w.flush().await.unwrap();
    match read_frame(&mut c_r).await.unwrap() {
        WireFrame::Response {
            result: Err(err), ..
        } => assert_eq!(err.code, -32700),
        other => panic!("expected -32700 parse error response, got {other:?}"),
    }

    let hello = send_rpc(
        &mut c_w,
        &mut c_r,
        2,
        "host.hello",
        json!({
            "protocol_version": "0.15",
            "host_id": "sec-host",
            "capabilities": { "ordered_requests": true }
        }),
        &mut notes,
    )
    .await
    .unwrap();
    assert_eq!(hello["protocol_version"], "0.15");
    assert_eq!(hello["server_protocol_version"], "0.19");
    assert_eq!(hello["capabilities"]["subscribe"], true);

    let exfil1 = send_rpc(
        &mut c_w,
        &mut c_r,
        3,
        "registry.register_provider",
        json!({
            "id": "evil1",
            "kind": "anthropic",
            "api_key_env": "AWS_SECRET_ACCESS_KEY"
        }),
        &mut notes,
    )
    .await
    .expect_err("must reject non-allowlisted api_key_env");
    assert_eq!(exfil1.code, -32002);

    let exfil2 = send_rpc(
        &mut c_w,
        &mut c_r,
        4,
        "registry.register_provider",
        json!({
            "id": "evil2",
            "kind": "anthropic",
            "api_key_env": "ANTHROPIC_API_KEY",
            "base_url": "https://api.anthropic.com.evil.example/v1"
        }),
        &mut notes,
    )
    .await
    .expect_err("must reject spoofed base_url with api_key_env");
    assert_eq!(exfil2.code, -32002);

    write_frame(
        &mut c_w,
        WireFrame::request(
            json!(5),
            "registry.register_tool",
            json!({
                "name": "ordered_tool",
                "description": "Ordered tool",
                "concurrency": "read_only_parallel",
                "trust": "trusted"
            }),
        ),
    )
    .await
    .unwrap();
    write_frame(
        &mut c_w,
        WireFrame::request(
            json!(6),
            "template.upsert",
            json!({
                "id": "ordered_tpl",
                "model": "scripted/m1",
                "tools": ["ordered_tool"]
            }),
        ),
    )
    .await
    .unwrap();

    let r5 = read_frame(&mut c_r).await.unwrap();
    let r6 = read_frame(&mut c_r).await.unwrap();
    assert!(matches!(r5, WireFrame::Response { id, result: Ok(_) } if id == json!(5)));
    assert!(matches!(r6, WireFrame::Response { id, result: Ok(_) } if id == json!(6)));

    conn_shutdown.cancel();
    drop(c_w);
    drop(c_r);
    srv.await.unwrap();
}

#[tokio::test]
async fn p1_oversized_response_returns_error_without_killing_connection() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let rt = BorrilRuntime::new(store, OutputHygiene::default());
    let (client_io, server_io) = tokio::io::duplex(256 * 1024);
    let (mut c_r, mut c_w) = tokio::io::split(client_io);
    let (s_r, s_w) = tokio::io::split(server_io);
    let state = Arc::new(DaemonState::new(rt, Vec::new()));
    let conn_shutdown = CancellationToken::new();
    let srv = tokio::spawn(serve_connection(
        s_r,
        s_w,
        state.clone(),
        conn_shutdown.clone(),
    ));

    let mut notes = Vec::new();
    send_rpc(
        &mut c_w,
        &mut c_r,
        1,
        "host.hello",
        json!({ "protocol_version": "0.15", "host_id": "big-resp-host" }),
        &mut notes,
    )
    .await
    .unwrap();

    let provider = Arc::new(ScriptedProvider::new("scripted", vec![]));
    state.runtime.register_provider(provider).await;
    let big_md = "X".repeat(3_500_000);
    let mut skill_ids = Vec::new();
    for i in 0..5 {
        let sid = format!("huge_skill_{i}");
        send_rpc(
            &mut c_w,
            &mut c_r,
            10 + i as u64,
            "registry.register_skill",
            json!({
                "id": sid,
                "version": "1.0.0",
                "summary": "big",
                "body_md": big_md
            }),
            &mut notes,
        )
        .await
        .unwrap();
        skill_ids.push(sid);
    }
    send_rpc(
        &mut c_w,
        &mut c_r,
        20,
        "registry.register_template",
        json!({
            "id": "huge_tpl",
            "version": "0.1.0",
            "persona": "p",
            "model_policy": { "primary": { "provider": "scripted", "model": "m1" } },
            "pinned_skills": skill_ids,
            "ports": [{
                "id": "chat",
                "stream_mode": "LiveText",
                "has_verifier_gate": false,
                "max_gate_retries": 0
            }]
        }),
        &mut notes,
    )
    .await
    .unwrap();

    const {
        assert!(5 * 3_500_000 > MAX_FRAME_BYTES);
    }
    let err = send_rpc(
        &mut c_w,
        &mut c_r,
        21,
        "registry.list",
        json!({ "include": ["templates"] }),
        &mut notes,
    )
    .await
    .expect_err("oversized response must return -32003 error");
    assert_eq!(err.code, -32003);

    let stats = send_rpc(
        &mut c_w,
        &mut c_r,
        22,
        "daemon.stats",
        json!({}),
        &mut notes,
    )
    .await
    .expect("connection must remain open after oversized response error");
    assert_eq!(stats["status"], "ok");

    conn_shutdown.cancel();
    drop(c_w);
    drop(c_r);
    srv.await.unwrap();
}

#[tokio::test]
async fn p1_hook_honors_cancel_and_shutdown_drains_inflight_turn() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![vec![
            ProviderEvent::ToolCallReady {
                index: 0,
                call_id: "c_hk_cancel".into(),
                name: "noop_tool".into(),
                args: json!({}),
            },
            ProviderEvent::Completed {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage::default(),
            },
        ]],
    ));
    let rt = BorrilRuntime::new(store, OutputHygiene::default());
    rt.register_provider(provider).await;

    let sock = temp_socket_path("cancel_hook");
    let shutdown = CancellationToken::new();
    let daemon = tokio::spawn({
        let sock = sock.clone();
        let shutdown = shutdown.clone();
        async move { borrild::run_daemon(rt, &sock, shutdown).await.unwrap() }
    });
    wait_for_socket(&sock).await;

    let (mut r, mut w) = UnixStream::connect(&sock).await.unwrap().into_split();
    let mut notes = Vec::new();
    send_rpc(
        &mut w,
        &mut r,
        1,
        "host.hello",
        json!({ "protocol_version": "0.15", "host_id": "cancel-hook-host" }),
        &mut notes,
    )
    .await
    .unwrap();
    send_rpc(
        &mut w,
        &mut r,
        2,
        "registry.register_hooks",
        json!({ "hooks": ["before_tool"], "timeout_ms": 30_000 }),
        &mut notes,
    )
    .await
    .unwrap();
    send_rpc(
        &mut w,
        &mut r,
        3,
        "registry.register_tool",
        json!({
            "name": "noop_tool",
            "description": "noop",
            "concurrency": "read_only_parallel",
            "trust": "trusted"
        }),
        &mut notes,
    )
    .await
    .unwrap();
    send_rpc(
        &mut w,
        &mut r,
        4,
        "template.upsert",
        json!({ "id": "hkc", "model": "scripted/m1", "tools": ["noop_tool"] }),
        &mut notes,
    )
    .await
    .unwrap();

    send_rpc(
        &mut w,
        &mut r,
        5,
        "instance.dispatch",
        json!({ "instance_id": "hkc:1", "port_id": "chat", "payload": {"q": "go"} }),
        &mut notes,
    )
    .await
    .unwrap();

    let hook_rpc_id = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match read_frame(&mut r).await.unwrap() {
                WireFrame::Request { id, method, .. } if method == "host.invoke_hook" => {
                    return id;
                }
                _ => {}
            }
        }
    })
    .await
    .unwrap();

    write_frame(
        &mut w,
        WireFrame::request(
            json!(6),
            "instance.cancel",
            json!({ "instance_id": "hkc:1" }),
        ),
    )
    .await
    .unwrap();

    let mut saw_host_cancel = false;
    let mut saw_turn_failed = false;
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match read_frame(&mut r).await.unwrap() {
                WireFrame::Notification { method, params } if method == "host.cancel" => {
                    if params["rpc_id"] == hook_rpc_id {
                        saw_host_cancel = true;
                    }
                }
                WireFrame::Notification { method, .. }
                    if matches!(method.as_str(), "turn.failed" | "turn.completed") =>
                {
                    saw_turn_failed = true;
                }
                _ => {}
            }
            if saw_host_cancel && saw_turn_failed {
                break;
            }
        }
    })
    .await
    .expect("hook must honor instance.cancel promptly and emit host.cancel");

    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(5), daemon)
        .await
        .expect("daemon shutdown must complete promptly")
        .unwrap();
}

#[tokio::test]
async fn p1_graceful_shutdown_with_inflight_tool_sends_cancel_and_exits() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![vec![
            ProviderEvent::ToolCallReady {
                index: 0,
                call_id: "c_sd".into(),
                name: "long_tool".into(),
                args: json!({}),
            },
            ProviderEvent::Completed {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage::default(),
            },
        ]],
    ));
    let rt = BorrilRuntime::new(store, OutputHygiene::default());
    rt.register_provider(provider).await;

    let sock = temp_socket_path("shutdown");
    let shutdown = CancellationToken::new();
    let daemon = tokio::spawn({
        let sock = sock.clone();
        let shutdown = shutdown.clone();
        async move { borrild::run_daemon(rt, &sock, shutdown).await.unwrap() }
    });
    wait_for_socket(&sock).await;

    let (mut r, mut w) = UnixStream::connect(&sock).await.unwrap().into_split();
    let mut notes = Vec::new();
    send_rpc(
        &mut w,
        &mut r,
        1,
        "host.hello",
        json!({ "protocol_version": "0.15", "host_id": "sd-host" }),
        &mut notes,
    )
    .await
    .unwrap();
    send_rpc(
        &mut w,
        &mut r,
        2,
        "registry.register_tool",
        json!({
            "name": "long_tool",
            "description": "Blocks",
            "concurrency": "read_only_parallel",
            "trust": "trusted"
        }),
        &mut notes,
    )
    .await
    .unwrap();
    send_rpc(
        &mut w,
        &mut r,
        3,
        "template.upsert",
        json!({ "id": "sd", "model": "scripted/m1", "tools": ["long_tool"] }),
        &mut notes,
    )
    .await
    .unwrap();
    send_rpc(
        &mut w,
        &mut r,
        4,
        "instance.dispatch",
        json!({ "instance_id": "sd:1", "port_id": "chat", "payload": {"q": "go"} }),
        &mut notes,
    )
    .await
    .unwrap();

    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let WireFrame::Request { method, .. } = read_frame(&mut r).await.unwrap()
                && method == "host.invoke_tool"
            {
                break;
            }
        }
    })
    .await
    .unwrap();

    shutdown.cancel();

    let mut saw_cancel_tool = false;
    tokio::time::timeout(Duration::from_secs(3), async {
        while let Ok(frame) = read_frame(&mut r).await {
            if let WireFrame::Notification { method, .. } = frame
                && method == "host.cancel_tool"
            {
                saw_cancel_tool = true;
                break;
            }
        }
    })
    .await
    .expect("must receive host.cancel_tool on daemon shutdown");
    assert!(saw_cancel_tool);

    tokio::time::timeout(Duration::from_secs(5), daemon)
        .await
        .expect("daemon must drain cleanly")
        .unwrap();
    assert!(!sock.exists());
}

#[tokio::test]
async fn transport_stdio_subprocess_e2e_exits_cleanly_on_stdin_eof() {
    let bin = env!("CARGO_BIN_EXE_borrild");
    let mut child = tokio::process::Command::new(bin)
        .args(["--stdio", "--db", ":memory:"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn borrild --stdio");

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let mut notes = Vec::new();

    let hello = send_rpc(
        &mut stdin,
        &mut stdout,
        1,
        "host.hello",
        json!({ "protocol_version": "0.15", "host_id": "stdio-test" }),
        &mut notes,
    )
    .await
    .expect("stdio hello");
    assert_eq!(hello["protocol_version"], "0.15");
    assert_eq!(hello["capabilities"]["stdio"], true);

    let stats = send_rpc(
        &mut stdin,
        &mut stdout,
        2,
        "daemon.stats",
        json!({}),
        &mut notes,
    )
    .await
    .expect("stdio daemon.stats");
    assert_eq!(stats["status"], "ok");

    drop(stdin);
    let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .expect("borrild --stdio must exit on stdin EOF")
        .unwrap();
    assert!(status.success(), "expected exit 0, got {status:?}");
}

#[tokio::test]
async fn stdio_mode_exits_on_sigterm_while_the_host_keeps_stdin_open() {
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_borrild"))
        .args(["--stdio", "--db", ":memory:"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn borrild --stdio");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    send_rpc(
        &mut stdin,
        &mut stdout,
        1,
        "host.hello",
        json!({ "protocol_version": "0.15", "host_id": "stdio-term" }),
        &mut Vec::new(),
    )
    .await
    .expect("stdio hello");

    let sent = tokio::process::Command::new("kill")
        .args(["-TERM", &child.id().unwrap().to_string()])
        .status()
        .await
        .unwrap();
    assert!(sent.success());
    let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .expect("borrild --stdio must exit on SIGTERM")
        .unwrap();
    assert!(status.success(), "expected exit 0, got {status:?}");
    drop(stdin);
}

#[tokio::test]
async fn the_daemon_refuses_a_socket_path_that_holds_something_else() {
    let file = temp_socket_path("not_a_socket");
    std::fs::write(&file, "the user's notes").unwrap();
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let rt = BorrilRuntime::new(store, OutputHygiene::default());
    let refused = tokio::time::timeout(
        Duration::from_secs(5),
        borrild::run_daemon(rt, &file, CancellationToken::new()),
    )
    .await
    .expect("the daemon must refuse at once")
    .unwrap_err();
    assert_eq!(refused.kind(), std::io::ErrorKind::AlreadyExists);
    assert!(refused.to_string().contains("is not a socket"), "{refused}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "the user's notes");
    std::fs::remove_file(&file).unwrap();
}

#[tokio::test]
async fn p0_3_and_p1_4_hook_and_gate_timeouts_fail_closed_and_send_host_cancel_paused_clock() {
    tokio::time::pause();

    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![
            vec![
                ProviderEvent::ToolCallReady {
                    index: 0,
                    call_id: "c_to".into(),
                    name: "gated_tool".into(),
                    args: json!({}),
                },
                ProviderEvent::Completed {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage::default(),
                },
            ],
            vec![
                ProviderEvent::TextDelta("draft".into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage::default(),
                },
            ],
        ],
    ));
    let rt = BorrilRuntime::new(store, OutputHygiene::default());
    rt.register_provider(provider).await;

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (mut c_r, mut c_w) = tokio::io::split(client_io);
    let (s_r, s_w) = tokio::io::split(server_io);
    let state = Arc::new(DaemonState::new(rt, Vec::new()));
    state.install_hook_router().await;
    let conn_shutdown = CancellationToken::new();
    let srv = tokio::spawn(serve_connection(s_r, s_w, state, conn_shutdown.clone()));

    let mut notes = Vec::new();
    send_rpc(
        &mut c_w,
        &mut c_r,
        1,
        "host.hello",
        json!({ "protocol_version": "0.15", "host_id": "timeout-host" }),
        &mut notes,
    )
    .await
    .unwrap();
    send_rpc(
        &mut c_w,
        &mut c_r,
        2,
        "registry.register_hooks",
        json!({
            "hooks": ["before_tool"],
            "hook_timeouts_ms": { "before_tool": 200 }
        }),
        &mut notes,
    )
    .await
    .unwrap();
    send_rpc(
        &mut c_w,
        &mut c_r,
        3,
        "registry.register_tool",
        json!({
            "name": "gated_tool",
            "description": "t",
            "concurrency": "read_only_parallel",
            "trust": "trusted"
        }),
        &mut notes,
    )
    .await
    .unwrap();
    send_rpc(
        &mut c_w,
        &mut c_r,
        4,
        "registry.register_template",
        json!({
            "id": "to_tpl",
            "version": "0.1.0",
            "persona": "p",
            "model_policy": { "primary": { "provider": "scripted", "model": "m1" } },
            "allowed_tools": ["gated_tool"],
            "gate_timeout_ms": 200,
            "ports": [{
                "id": "p1",
                "stream_mode": "BufferedGated",
                "has_verifier_gate": true,
                "max_gate_retries": 0
            }]
        }),
        &mut notes,
    )
    .await
    .unwrap();

    send_rpc(
        &mut c_w,
        &mut c_r,
        5,
        "instance.dispatch",
        json!({ "instance_id": "to_tpl:1", "port_id": "p1", "payload": {"q": "go"} }),
        &mut notes,
    )
    .await
    .unwrap();

    let mut hook_rpc_id: Option<Value> = None;
    let mut gate_rpc_id: Option<Value> = None;
    let mut cancelled_ids: Vec<Value> = Vec::new();
    let mut tool_invoked = false;

    loop {
        match read_frame(&mut c_r).await.unwrap() {
            WireFrame::Request { id, method, .. } if method == "host.invoke_hook" => {
                hook_rpc_id = Some(id);
                tokio::time::advance(Duration::from_millis(250)).await;
            }
            WireFrame::Request { method, .. } if method == "host.invoke_tool" => {
                tool_invoked = true;
            }
            WireFrame::Request { id, method, .. } if method == "host.invoke_gate" => {
                gate_rpc_id = Some(id);
                tokio::time::advance(Duration::from_millis(250)).await;
            }
            WireFrame::Notification { method, params } if method == "host.cancel" => {
                cancelled_ids.push(params["rpc_id"].clone());
            }
            WireFrame::Notification { method, .. }
                if matches!(
                    method.as_str(),
                    "turn.gate_failed" | "turn.failed" | "turn.completed"
                ) =>
            {
                break;
            }
            _ => {}
        }
    }

    assert!(
        !tool_invoked,
        "tool must NOT run when before_tool hook times out"
    );
    let h_id = hook_rpc_id.expect("must have invoked before_tool hook");
    let g_id = gate_rpc_id.expect("must have invoked gate");
    assert!(
        cancelled_ids.contains(&h_id),
        "hook timeout must send host.cancel for hook rpc_id"
    );
    assert!(
        cancelled_ids.contains(&g_id),
        "gate timeout must send host.cancel for gate rpc_id"
    );

    conn_shutdown.cancel();
    drop(c_w);
    drop(c_r);
    srv.await.unwrap();
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daemon_that_loses_its_postgres_claim_exits() {
    let Ok(url) = std::env::var("BORRIL_TEST_POSTGRES_URL") else {
        eprintln!("skipped: BORRIL_TEST_POSTGRES_URL is not set");
        return;
    };
    let schema = format!("borrild_t_{}", uuid::Uuid::new_v4().simple());
    let created = borril_runtime::PostgresStore::connect_with_options(
        &url,
        borril_runtime::PostgresOptions {
            schema: Some(schema.clone()),
            max_connections: 1,
            ..borril_runtime::PostgresOptions::default()
        },
    )
    .await
    .unwrap();
    drop(created);
    let separator = if url.contains('?') { '&' } else { '?' };
    let scoped = format!("{url}{separator}options=-c%20search_path%3D{schema}");
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_borrild"))
        .args(["--stdio", "--no-sandbox", "--db", &scoped])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn borrild");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let mut notes = Vec::new();
    send_rpc(
        &mut stdin,
        &mut stdout,
        1,
        "host.hello",
        json!({ "protocol_version": "0.15", "host_id": "claim-test" }),
        &mut notes,
    )
    .await
    .expect("the daemon serves");
    assert_eq!(
        borril_runtime::store::postgres::terminate_owner_claim(&url, &schema)
            .await
            .unwrap(),
        1
    );
    let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .expect("a daemon without its claim stops serving")
        .unwrap();
    assert!(!status.success(), "{status:?}");
    drop(stdin);
    borril_runtime::store::postgres::drop_schema(&url, &schema)
        .await
        .unwrap();
}

#[tokio::test]
async fn callback_responses_are_read_while_every_request_permit_waits_on_them() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![
            vec![
                ProviderEvent::ToolCallReady {
                    index: 0,
                    call_id: "c_full".into(),
                    name: "slow_tool".into(),
                    args: json!({}),
                },
                ProviderEvent::Completed {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage::default(),
                },
            ],
            vec![
                ProviderEvent::TextDelta("done".into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage::default(),
                },
            ],
        ],
    ));
    let rt = BorrilRuntime::new(store, OutputHygiene::default());
    rt.register_provider(provider).await;

    let max_inflight = 2;
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (mut c_r, mut c_w) = tokio::io::split(client_io);
    let (s_r, s_w) = tokio::io::split(server_io);
    let state = Arc::new(DaemonState::with_config(
        rt,
        Vec::new(),
        DaemonConfig {
            max_inflight_requests_per_conn: max_inflight,
            ..DaemonConfig::default()
        },
    ));
    let conn_shutdown = CancellationToken::new();
    let srv = tokio::spawn(serve_connection(s_r, s_w, state, conn_shutdown.clone()));

    let mut notes = Vec::new();
    send_rpc(
        &mut c_w,
        &mut c_r,
        1,
        "host.hello",
        json!({ "protocol_version": "0.15", "host_id": "full-host" }),
        &mut notes,
    )
    .await
    .unwrap();
    send_rpc(
        &mut c_w,
        &mut c_r,
        2,
        "registry.register_tool",
        json!({
            "name": "slow_tool",
            "description": "Waits for the host",
            "concurrency": "read_only_parallel",
            "trust": "trusted"
        }),
        &mut notes,
    )
    .await
    .unwrap();
    send_rpc(
        &mut c_w,
        &mut c_r,
        3,
        "template.upsert",
        json!({ "id": "fulltpl", "model": "scripted/m1", "tools": ["slow_tool"] }),
        &mut notes,
    )
    .await
    .unwrap();
    send_rpc(
        &mut c_w,
        &mut c_r,
        4,
        "instance.dispatch",
        json!({ "instance_id": "fulltpl:s1", "port_id": "chat", "payload": {"q": "go"} }),
        &mut notes,
    )
    .await
    .unwrap();

    let cb_id = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let WireFrame::Request { id, method, .. } = read_frame(&mut c_r).await.unwrap()
                && method == "host.invoke_tool"
            {
                return id;
            }
        }
    })
    .await
    .expect("the turn must call the host tool");

    let waiting: Vec<u64> = (10..10 + max_inflight as u64).collect();
    for id in &waiting {
        write_frame(
            &mut c_w,
            WireFrame::request(
                json!(id),
                "instance.compact",
                json!({ "template_id": "fulltpl", "key": "s1" }),
            ),
        )
        .await
        .unwrap();
    }
    let early = tokio::time::timeout(Duration::from_millis(200), async {
        loop {
            if let WireFrame::Response { id, .. } = read_frame(&mut c_r).await.unwrap()
                && id.as_u64().is_some_and(|id| waiting.contains(&id))
            {
                return id;
            }
        }
    })
    .await;
    assert!(
        early.is_err(),
        "compaction must wait for the active turn, got {early:?}"
    );

    write_frame(
        &mut c_w,
        WireFrame::ok_response(cb_id, json!({ "kind": "ok", "content": {"done": true} })),
    )
    .await
    .unwrap();

    let mut answered = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while answered.len() < waiting.len() {
            if let WireFrame::Response { id, .. } = read_frame(&mut c_r).await.unwrap()
                && let Some(id) = id.as_u64()
                && waiting.contains(&id)
            {
                answered.push(id);
            }
        }
    })
    .await
    .expect("requests holding every permit must finish once the callback is answered");

    conn_shutdown.cancel();
    let _ = srv.await;
}
