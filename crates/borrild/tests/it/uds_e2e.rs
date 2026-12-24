use borril_kernel::{StopReason, TokenUsage};
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::{BorrilRuntime, OutputHygiene, SqliteStore};
use borrild::wire::{WireFrame, read_frame, write_frame};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UnixStream;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

fn temp_socket_path(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!("{label}_{}.sock", Uuid::new_v4().simple()))
}

async fn send_rpc(
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    reader: &mut tokio::net::unix::OwnedReadHalf,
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

#[tokio::test]
async fn uds_e2e_registration_streaming_host_tool_heartbeat_and_verifier_gate() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![
            vec![
                ProviderEvent::ToolCallReady {
                    index: 0,
                    call_id: "c_sympy".into(),
                    name: "sympy_verify".into(),
                    args: json!({"expr": "d/dx(x^2)"}),
                },
                ProviderEvent::Completed {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage {
                        input_tokens: 40,
                        output_tokens: 12,
                        ..Default::default()
                    },
                },
            ],
            vec![
                ProviderEvent::TextDelta(r#"{"valid": false}"#.into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage {
                        input_tokens: 60,
                        output_tokens: 10,
                        ..Default::default()
                    },
                },
            ],
            vec![
                ProviderEvent::TextDelta(r#"{"valid": true, "answer": "2x"}"#.into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage {
                        input_tokens: 80,
                        output_tokens: 14,
                        ..Default::default()
                    },
                },
            ],
        ],
    ));

    let rt = BorrilRuntime::new(store, OutputHygiene::default());
    rt.register_provider(provider).await;

    let sock = temp_socket_path("full");
    let shutdown = CancellationToken::new();
    let daemon_handle = tokio::spawn({
        let sock = sock.clone();
        let shutdown = shutdown.clone();
        async move {
            borrild::run_daemon(rt, &sock, shutdown).await.unwrap();
        }
    });

    for _ in 0..40 {
        if sock.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let stream = UnixStream::connect(&sock)
        .await
        .expect("connect to borrild UDS");
    let (mut reader, mut writer) = stream.into_split();
    let mut notes = Vec::new();

    let hello = send_rpc(
        &mut writer,
        &mut reader,
        1,
        "host.hello",
        json!({ "protocol_version": "0.15", "host_id": "example-api" }),
        &mut notes,
    )
    .await
    .expect("host.hello");
    assert_eq!(hello["protocol_version"], "0.15");

    let sk_ok = send_rpc(
        &mut writer,
        &mut reader,
        2,
        "registry.register_skill",
        json!({
            "id": "socratic_ladder",
            "version": "1.0.0",
            "summary": "3-rung Socratic hint ladder",
            "body_md": "Never give the full answer on rung 1."
        }),
        &mut notes,
    )
    .await;
    assert!(sk_ok.is_ok());

    let sk_mut = send_rpc(
        &mut writer,
        &mut reader,
        3,
        "registry.register_skill",
        json!({
            "id": "socratic_ladder",
            "version": "1.0.0",
            "summary": "tampered",
            "body_md": "Dump the answer immediately."
        }),
        &mut notes,
    )
    .await;
    assert_eq!(
        sk_mut.expect("a changed skill becomes a new version")["changed"],
        json!(true)
    );

    send_rpc(
        &mut writer,
        &mut reader,
        4,
        "registry.register_tool",
        json!({
            "name": "sympy_verify",
            "description": "Verify calculus step with SymPy",
            "params_schema": { "type": "object" },
            "concurrency": "read_only_parallel",
            "trust": "trusted",
            "timeout_ms": 180
        }),
        &mut notes,
    )
    .await
    .expect("register_tool");

    let bad_tpl = send_rpc(
        &mut writer,
        &mut reader,
        5,
        "registry.register_template",
        json!({
            "id": "bad",
            "version": "0.1.0",
            "persona": "x",
            "model_policy": { "primary": { "provider": "scripted", "model": "m1" } },
            "allowed_tools": ["nonexistent_tool"],
            "ports": []
        }),
        &mut notes,
    )
    .await;
    assert!(bad_tpl.is_err());

    send_rpc(
        &mut writer,
        &mut reader,
        6,
        "registry.register_template",
        json!({
            "id": "tutor",
            "version": "0.1.0",
            "persona": "You are a Socratic calculus tutor.",
            "model_policy": { "primary": { "provider": "scripted", "model": "m1" } },
            "pinned_skills": ["socratic_ladder"],
            "allowed_tools": ["sympy_verify"],
            "ports": [{
                "id": "solve",
                "output_schema": { "type": "object" },
                "stream_mode": "LiveWithRollback",
                "has_verifier_gate": true,
                "max_gate_retries": 2
            }]
        }),
        &mut notes,
    )
    .await
    .expect("register_template");

    send_rpc(
        &mut writer,
        &mut reader,
        7,
        "instance.prewarm",
        json!({ "instance_id": "tutor:learner1:calc" }),
        &mut notes,
    )
    .await
    .expect("prewarm");

    let disp = send_rpc(
        &mut writer,
        &mut reader,
        8,
        "instance.dispatch",
        json!({
            "instance_id": "tutor:learner1:calc",
            "port_id": "solve",
            "payload": { "q": "differentiate x^2" },
            "subscribe_deltas": true
        }),
        &mut notes,
    )
    .await
    .expect("dispatch");
    let turn_id = disp["turn_id"].as_str().unwrap().to_string();

    let mut saw_stream_reset = false;
    let mut saw_gate_retry = false;
    let mut gate_calls = 0usize;
    let mut completed_output: Option<Value> = None;

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match read_frame(&mut reader).await.expect("read_frame") {
                WireFrame::Request { id, method, params } if method == "host.invoke_tool" => {
                    assert_eq!(params["tool_name"], "sympy_verify");
                    let call_id = params["call_id"].as_str().unwrap().to_string();
                    tokio::time::sleep(Duration::from_millis(90)).await;
                    write_frame(
                        &mut writer,
                        WireFrame::notification(
                            "host.tool_heartbeat",
                            json!({ "call_id": call_id, "progress_text": "sympy simplifying" }),
                        ),
                    )
                    .await
                    .unwrap();
                    tokio::time::sleep(Duration::from_millis(90)).await;
                    write_frame(
                        &mut writer,
                        WireFrame::notification(
                            "host.tool_heartbeat",
                            json!({ "call_id": call_id, "progress_text": "sympy finishing" }),
                        ),
                    )
                    .await
                    .unwrap();
                    tokio::time::sleep(Duration::from_millis(60)).await;
                    write_frame(
                        &mut writer,
                        WireFrame::ok_response(
                            id,
                            json!({ "kind": "ok", "content": { "derivative": "2x" } }),
                        ),
                    )
                    .await
                    .unwrap();
                }
                WireFrame::Request { id, method, params } if method == "host.invoke_gate" => {
                    gate_calls += 1;
                    let valid = params["draft_output"]
                        .get("valid")
                        .and_then(|v| v.as_bool())
                        == Some(true);
                    let reply = if valid {
                        json!({ "verdict": "pass" })
                    } else {
                        json!({
                            "verdict": "fail",
                            "diagnostics": "draft must have valid=true",
                            "retryable": true
                        })
                    };
                    write_frame(&mut writer, WireFrame::ok_response(id, reply))
                        .await
                        .unwrap();
                }
                WireFrame::Notification { method, params } => match method.as_str() {
                    "stream.reset" => saw_stream_reset = true,
                    "gate.retrying" => saw_gate_retry = true,
                    "turn.completed" if params["turn_id"] == turn_id => {
                        completed_output = Some(params["output"].clone());
                        break;
                    }
                    _ => {}
                },
                other => panic!("unexpected frame: {other:?}"),
            }
        }
    })
    .await
    .expect("timed out waiting for turn.completed over UDS");

    assert_eq!(gate_calls, 2);
    assert!(saw_stream_reset);
    assert!(saw_gate_retry);
    assert_eq!(
        completed_output,
        Some(json!({ "valid": true, "answer": "2x" }))
    );

    let evs = send_rpc(
        &mut writer,
        &mut reader,
        9,
        "instance.events_since",
        json!({ "instance_id": "tutor:learner1:calc", "after_seq": 0 }),
        &mut notes,
    )
    .await
    .expect("events_since");
    assert_eq!(evs["latest_seq"], 1);

    send_rpc(
        &mut writer,
        &mut reader,
        10,
        "instance.fork",
        json!({
            "source_instance_id": "tutor:learner1:calc",
            "target_instance_id": "tutor:learner1:calc_branch"
        }),
        &mut notes,
    )
    .await
    .expect("fork");

    let inspected = send_rpc(
        &mut writer,
        &mut reader,
        11,
        "instance.inspect",
        json!({ "instance_id": "tutor:learner1:calc_branch" }),
        &mut notes,
    )
    .await
    .expect("inspect");
    assert_eq!(inspected["found"], true);
    assert_eq!(inspected["instance"]["lifecycle"], "hibernated");
    assert_eq!(inspected["instance"]["resident"], false);

    let refusals = [
        (
            "instance.fork",
            json!({
                "source_instance_id": "tutor:learner1:calc",
                "target_instance_id": "tutor:learner1:calc_branch"
            }),
            "already exists",
        ),
        (
            "instance.fork",
            json!({
                "source_instance_id": "tutor:learner1:calc",
                "target_instance_id": "tutor:learner1:calc"
            }),
            "onto itself",
        ),
        (
            "instance.fork",
            json!({
                "source_instance_id": "tutor:learner1:calc",
                "target_instance_id": "zz:learner1"
            }),
            "not registered",
        ),
        (
            "instance.fork",
            json!({
                "source_instance_id": "tutor:nobody",
                "target_instance_id": "tutor:nobody_branch"
            }),
            "nothing stored",
        ),
        (
            "instance.prewarm",
            json!({ "instance_id": "zz:ghost" }),
            "not registered",
        ),
        (
            "bus.send",
            json!({
                "from_instance_id": "tutor:learner1:calc",
                "target_instance_id": "zz:u2",
                "port_id": "solve",
                "payload": "hi"
            }),
            "not registered",
        ),
    ];
    for (i, (method, params, needle)) in refusals.into_iter().enumerate() {
        let err = send_rpc(
            &mut writer,
            &mut reader,
            100 + i as u64,
            method,
            params,
            &mut notes,
        )
        .await
        .expect_err(method);
        assert_eq!(err.code, -32002, "{method}: {err:?}");
        assert!(err.message.contains(needle), "{method}: {err:?}");
        assert!(!err.message.contains("database"), "{method}: {err:?}");
    }
    let malformed = [
        (
            "instance.cancel",
            json!({ "instance_id": "tutor:learner1:calc", "scope": "trees" }),
        ),
        ("instance.list", json!({ "lifecycle": "bogus" })),
        ("instance.list", json!({ "limit": "ten" })),
        ("instance.list", json!({ "key": 5 })),
    ];
    for (i, (method, params)) in malformed.into_iter().enumerate() {
        let err = send_rpc(
            &mut writer,
            &mut reader,
            110 + i as u64,
            method,
            params,
            &mut notes,
        )
        .await
        .expect_err(method);
        assert_eq!(err.code, -32602, "{method}: {err:?}");
    }
    send_rpc(
        &mut writer,
        &mut reader,
        117,
        "instance.cancel",
        json!({ "instance_id": "tutor:learner1:calc", "scope": "Tree" }),
        &mut notes,
    )
    .await
    .expect("Tree stays an alias of tree");
    let hibernated = send_rpc(
        &mut writer,
        &mut reader,
        118,
        "instance.list",
        json!({ "lifecycle": "hibernated" }),
        &mut notes,
    )
    .await
    .expect("list hibernated");
    assert!(
        hibernated["instances"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["instance_id"] == "tutor:learner1:calc_branch"),
        "{hibernated}"
    );

    let unregistered = send_rpc(
        &mut writer,
        &mut reader,
        119,
        "instance.inspect",
        json!({ "instance_id": "zz:learner1" }),
        &mut notes,
    )
    .await
    .expect("inspect");
    assert_eq!(unregistered["found"], false);

    send_rpc(
        &mut writer,
        &mut reader,
        120,
        "user.set_daily_spend_cap",
        json!({ "key": "capped", "cap_microdollars": 0 }),
        &mut notes,
    )
    .await
    .expect("set_daily_spend_cap");
    let capped = send_rpc(
        &mut writer,
        &mut reader,
        121,
        "bus.send",
        json!({
            "from_instance_id": "tutor:learner1:calc",
            "target_instance_id": "tutor:capped",
            "port_id": "solve",
            "payload": "hi"
        }),
        &mut notes,
    )
    .await
    .expect_err("bus.send to a capped user");
    assert_eq!(capped.code, -32007, "{capped:?}");
    assert_eq!(capped.data.as_ref().unwrap()["key"], "capped");
    assert!(capped.data.as_ref().unwrap()["resets_in_ms"].is_u64());

    shutdown.cancel();
    daemon_handle.await.unwrap();
    assert!(
        !sock.exists(),
        "borrild should unlink UDS socket on graceful shutdown"
    );
}

#[tokio::test]
async fn uds_e2e_suspend_zero_ram_evict_and_resume_over_uds() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![
            vec![
                ProviderEvent::ToolCallReady {
                    index: 0,
                    call_id: "c_shift".into(),
                    name: "propose_shift".into(),
                    args: json!({"weeks": 1}),
                },
                ProviderEvent::Completed {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage::default(),
                },
            ],
            vec![
                ProviderEvent::TextDelta("Schedule shifted!".into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage::default(),
                },
            ],
        ],
    ));

    let rt = BorrilRuntime::new(store, OutputHygiene::default());
    rt.register_provider(provider).await;

    let sock = temp_socket_path("suspend");
    let shutdown = CancellationToken::new();
    let daemon_handle = tokio::spawn({
        let sock = sock.clone();
        let shutdown = shutdown.clone();
        async move {
            borrild::run_daemon(rt, &sock, shutdown).await.unwrap();
        }
    });

    for _ in 0..40 {
        if sock.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let stream = UnixStream::connect(&sock).await.unwrap();
    let (mut reader, mut writer) = stream.into_split();
    let mut notes = Vec::new();

    send_rpc(
        &mut writer,
        &mut reader,
        1,
        "host.hello",
        json!({ "protocol_version": "0.15", "host_id": "example-api" }),
        &mut notes,
    )
    .await
    .unwrap();

    send_rpc(
        &mut writer,
        &mut reader,
        2,
        "registry.register_tool",
        json!({
            "name": "propose_shift",
            "description": "Shifts study schedule with learner approval",
            "concurrency": "exclusive",
            "trust": "trusted",
            "permission": "allow"
        }),
        &mut notes,
    )
    .await
    .unwrap();

    send_rpc(
        &mut writer,
        &mut reader,
        3,
        "registry.register_template",
        json!({
            "id": "planner",
            "version": "0.1.0",
            "persona": "Weekly study planner.",
            "model_policy": { "primary": { "provider": "scripted", "model": "m1" } },
            "allowed_tools": ["propose_shift"],
            "ports": [{
                "id": "plan",
                "input_schema": null,
                "output_schema": null,
                "stream_mode": "LiveText",
                "has_verifier_gate": false,
                "max_gate_retries": 0
            }]
        }),
        &mut notes,
    )
    .await
    .unwrap();

    send_rpc(
        &mut writer,
        &mut reader,
        4,
        "instance.dispatch",
        json!({
            "instance_id": "planner:u42",
            "port_id": "plan",
            "payload": { "msg": "move mechanics back a week" }
        }),
        &mut notes,
    )
    .await
    .unwrap();

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match read_frame(&mut reader).await.unwrap() {
                WireFrame::Request { id, method, params } if method == "host.invoke_tool" => {
                    assert_eq!(params["approved"], false);
                    write_frame(
                        &mut writer,
                        WireFrame::ok_response(
                            id,
                            json!({
                                "kind": "suspend",
                                "interaction": {
                                    "interaction_id": "int_shift_42",
                                    "kind": "plan_approval",
                                    "prompt": "Shift Mechanics by 1 week?",
                                    "payload": params["args"]
                                }
                            }),
                        ),
                    )
                    .await
                    .unwrap();
                }
                WireFrame::Notification { method, params } if method == "turn.suspended" => {
                    assert_eq!(params["interaction"]["interaction_id"], "int_shift_42");
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("expected turn.suspended");

    tokio::time::sleep(Duration::from_millis(60)).await;
    let insp = send_rpc(
        &mut writer,
        &mut reader,
        5,
        "instance.inspect",
        json!({ "instance_id": "planner:u42" }),
        &mut notes,
    )
    .await
    .unwrap();
    assert_eq!(insp["instance"]["lifecycle"], "suspended");
    assert_eq!(insp["instance"]["resident"], false);

    send_rpc(
        &mut writer,
        &mut reader,
        6,
        "instance.resume",
        json!({
            "instance_id": "planner:u42",
            "interaction_id": "int_shift_42",
            "decision": { "kind": "approve" }
        }),
        &mut notes,
    )
    .await
    .unwrap();

    let mut deltas = String::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match read_frame(&mut reader).await.unwrap() {
                WireFrame::Request { id, method, params } if method == "host.invoke_tool" => {
                    assert_eq!(params["approved"], true);
                    write_frame(
                        &mut writer,
                        WireFrame::ok_response(
                            id,
                            json!({ "kind": "ok", "content": { "applied": true } }),
                        ),
                    )
                    .await
                    .unwrap();
                }
                WireFrame::Notification { method, params } if method == "stream.delta" => {
                    deltas.push_str(params["text_delta"].as_str().unwrap_or(""));
                }
                WireFrame::Notification { method, .. } if method == "turn.completed" => {
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("expected turn.completed after resume");

    assert_eq!(deltas, "Schedule shifted!");

    shutdown.cancel();
    daemon_handle.await.unwrap();
}

#[tokio::test]
async fn uds_e2e_observer_no_hijack_pricing_metrics_artifacts_and_stale_socket_guard() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let provider = Arc::new(ScriptedProvider::new(
        "anthropic",
        vec![
            vec![
                ProviderEvent::ToolCallReady {
                    index: 0,
                    call_id: "c_big_art".into(),
                    name: "big_read".into(),
                    args: json!({}),
                },
                ProviderEvent::Completed {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage {
                        input_tokens: 1_000,
                        cached_read_tokens: 800,
                        output_tokens: 100,
                        ..TokenUsage::default()
                    },
                },
            ],
            vec![
                ProviderEvent::TextDelta("All verified.".into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage {
                        input_tokens: 2_000,
                        cached_read_tokens: 1_600,
                        output_tokens: 200,
                        ..TokenUsage::default()
                    },
                },
            ],
        ],
    ));

    let hygiene = OutputHygiene {
        max_inline_bytes: 256,
        secret_values: vec!["sk-secret-xyz".into()],
        ..OutputHygiene::default()
    };
    let rt = BorrilRuntime::new(store, hygiene);
    rt.register_provider(provider).await;

    let sock = temp_socket_path("observer");
    let shutdown = CancellationToken::new();
    let daemon_handle = tokio::spawn({
        let sock = sock.clone();
        let shutdown = shutdown.clone();
        let rt_c = rt.clone();
        async move {
            borrild::run_daemon(rt_c, &sock, shutdown).await.unwrap();
        }
    });

    for _ in 0..40 {
        if sock.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let dup_err = borrild::run_daemon(rt.clone(), &sock, CancellationToken::new())
        .await
        .expect_err("second borrild on live socket must fail with AddrInUse");
    assert_eq!(dup_err.kind(), std::io::ErrorKind::AddrInUse);

    let host_stream = UnixStream::connect(&sock).await.unwrap();
    let (mut h_reader, mut h_writer) = host_stream.into_split();
    let mut h_notes = Vec::new();

    send_rpc(
        &mut h_writer,
        &mut h_reader,
        1,
        "host.hello",
        json!({ "protocol_version": "0.15", "host_id": "primary-host", "role": "host" }),
        &mut h_notes,
    )
    .await
    .unwrap();

    send_rpc(
        &mut h_writer,
        &mut h_reader,
        2,
        "registry.register_pricing",
        json!({
            "model_pattern": "claude-sonnet-4-5",
            "pricing": {
                "input_per_mtok_usd": 3.0,
                "cached_read_per_mtok_usd": 0.30,
                "cache_write_per_mtok_usd": 3.75,
                "output_per_mtok_usd": 15.0,
                "long_prompt": {
                    "above_input_tokens": 1_500,
                    "input_per_mtok_usd": 30.0,
                    "cached_read_per_mtok_usd": 3.0,
                    "cache_write_per_mtok_usd": 37.5,
                    "output_per_mtok_usd": 150.0
                }
            }
        }),
        &mut h_notes,
    )
    .await
    .unwrap();

    send_rpc(
        &mut h_writer,
        &mut h_reader,
        3,
        "registry.register_tool",
        json!({
            "name": "big_read",
            "description": "Returns oversized payload that spills to artifact",
            "concurrency": "read_only_parallel",
            "trust": "trusted"
        }),
        &mut h_notes,
    )
    .await
    .unwrap();

    send_rpc(
        &mut h_writer,
        &mut h_reader,
        4,
        "registry.register_template",
        json!({
            "id": "tutor",
            "version": "0.1.0",
            "persona": "Tutor",
            "model_policy": { "primary": { "provider": "anthropic", "model": "claude-sonnet-4-5" } },
            "allowed_tools": ["big_read"],
            "ports": [{
                "id": "ask",
                "input_schema": null,
                "output_schema": null,
                "stream_mode": "LiveText",
                "has_verifier_gate": false,
                "max_gate_retries": 0
            }]
        }),
        &mut h_notes,
    )
    .await
    .unwrap();

    let obs_stream = UnixStream::connect(&sock).await.unwrap();
    let (mut o_reader, mut o_writer) = obs_stream.into_split();
    let mut o_notes = Vec::new();
    let obs_hello = send_rpc(
        &mut o_writer,
        &mut o_reader,
        1,
        "host.hello",
        json!({ "protocol_version": "0.15", "host_id": "cli-observer", "role": "observer" }),
        &mut o_notes,
    )
    .await
    .unwrap();
    assert_eq!(obs_hello["role"], "observer");

    let disp = send_rpc(
        &mut h_writer,
        &mut h_reader,
        5,
        "instance.dispatch",
        json!({
            "instance_id": "tutor:obs_test",
            "port_id": "ask",
            "payload": { "q": "read big data" }
        }),
        &mut h_notes,
    )
    .await
    .unwrap();
    let turn_id = disp["turn_id"].as_str().unwrap().to_string();

    let mut final_cost: Option<Value> = None;
    let mut call_costs: Vec<i64> = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match read_frame(&mut h_reader).await.unwrap() {
                WireFrame::Request { id, method, params } if method == "host.invoke_tool" => {
                    assert_eq!(params["model_call_id"], "c_big_art");
                    assert!(
                        params["call_id"]
                            .as_str()
                            .unwrap()
                            .starts_with("tutor:obs_test::")
                    );
                    let big = format!("secret=sk-secret-xyz {}", "A".repeat(1000));
                    write_frame(
                        &mut h_writer,
                        WireFrame::ok_response(
                            id,
                            json!({ "kind": "ok", "content": { "blob": big } }),
                        ),
                    )
                    .await
                    .unwrap();
                }
                WireFrame::Notification { method, params } if method == "model.usage" => {
                    call_costs.push(params["cost"]["cost_microdollars"].as_i64().unwrap());
                }
                WireFrame::Notification { method, params } if method == "turn.completed" => {
                    assert_eq!(params["turn_id"], turn_id);
                    final_cost = Some(params["cost"].clone());
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("host must receive tool callback & turn.completed despite active observer");

    let cost = final_cost.expect("turn.completed must include cost breakdown");
    assert_eq!(cost["pricing_known"], true);
    assert!(cost["total_usd"].as_f64().unwrap() > 0.0);
    assert!(cost["cache_savings_usd"].as_f64().unwrap() > 0.0);
    assert_eq!(call_costs, [2_340, 46_800]);
    assert_eq!(cost["cost_microdollars"], 49_140, "{cost}");
    let page = send_rpc(
        &mut o_writer,
        &mut o_reader,
        20,
        "instance.events_since",
        json!({ "instance_id": "tutor:obs_test", "after_seq": 0 }),
        &mut o_notes,
    )
    .await
    .unwrap();
    let stored = page["events"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|e| e["event"].get("TurnFinished"))
        .expect("the turn's ending is stored");
    assert_eq!(stored["cost"]["total_microdollars"], 49_140, "{stored}");

    let stats = send_rpc(
        &mut o_writer,
        &mut o_reader,
        2,
        "daemon.stats",
        json!({}),
        &mut o_notes,
    )
    .await
    .unwrap();
    assert_eq!(stats["status"], "ok");
    assert_eq!(stats["connected_peers"], 2);
    assert!(stats["callback_peer_id"].as_u64().is_some());

    let reg = send_rpc(
        &mut o_writer,
        &mut o_reader,
        3,
        "registry.list",
        json!({}),
        &mut o_notes,
    )
    .await
    .unwrap();
    assert!(!reg["pricing"].as_array().unwrap().is_empty());
    assert_eq!(reg["tools"].as_array().unwrap().len(), 1);
    assert!(reg.get("catalog").is_none(), "catalog is opt-in");
    for (id, include) in [(40, json!(["bogus"])), (41, json!("providers"))] {
        let err = send_rpc(
            &mut o_writer,
            &mut o_reader,
            id,
            "registry.list",
            json!({ "include": include }),
            &mut o_notes,
        )
        .await
        .expect_err("a bad include is refused");
        assert_eq!(err.code, -32602, "{err:?}");
    }
    let unknown = send_rpc(
        &mut o_writer,
        &mut o_reader,
        42,
        "nope",
        json!({}),
        &mut o_notes,
    )
    .await
    .expect_err("an unknown method");
    assert_eq!(unknown.code, -32601, "{unknown:?}");

    let inst_list = send_rpc(
        &mut o_writer,
        &mut o_reader,
        4,
        "instance.list",
        json!({ "template_id": "tutor" }),
        &mut o_notes,
    )
    .await
    .unwrap();
    assert_eq!(inst_list["instances"].as_array().unwrap().len(), 1);

    let history = send_rpc(
        &mut o_writer,
        &mut o_reader,
        5,
        "instance.history",
        json!({ "instance_id": "tutor:obs_test" }),
        &mut o_notes,
    )
    .await
    .unwrap();
    assert!(history["entries"].as_array().unwrap().len() >= 3);

    let metrics = send_rpc(
        &mut o_writer,
        &mut o_reader,
        6,
        "metrics.summary",
        json!({ "instance_id": "tutor:obs_test", "group_by": "model" }),
        &mut o_notes,
    )
    .await
    .unwrap();
    assert_eq!(metrics["total_calls"], 2);
    assert_eq!(metrics["tokens_in"], 3000);
    assert_eq!(metrics["tokens_cached"], 2400);
    assert!((metrics["cache_hit_rate"].as_f64().unwrap() - 0.8).abs() < 1e-6);
    assert!(metrics["total_cost_usd"].as_f64().unwrap() > 0.0);
    assert_eq!(metrics["groups"][0]["key"], "claude-sonnet-4-5");

    let traces = send_rpc(
        &mut o_writer,
        &mut o_reader,
        7,
        "trace.query",
        json!({ "instance_id": "tutor:obs_test" }),
        &mut o_notes,
    )
    .await
    .unwrap();
    assert_eq!(traces["traces"].as_array().unwrap().len(), 2);

    let arts = send_rpc(
        &mut o_writer,
        &mut o_reader,
        8,
        "artifact.list",
        json!({ "instance_id": "tutor:obs_test" }),
        &mut o_notes,
    )
    .await
    .unwrap();
    let art_id = arts["artifacts"][0]["artifact_id"]
        .as_str()
        .unwrap()
        .to_string();
    let art = send_rpc(
        &mut o_writer,
        &mut o_reader,
        9,
        "artifact.get",
        json!({ "artifact_id": art_id, "byte_offset": 0, "max_bytes": 128 }),
        &mut o_notes,
    )
    .await
    .unwrap();
    assert_eq!(art["found"], true);
    assert_eq!(art["artifact"]["truncated"], true);
    let content = art["artifact"]["content"].as_str().unwrap();
    assert!(content.contains("***"));
    assert!(!content.contains("sk-secret-xyz"));

    let obs_mut_err = send_rpc(
        &mut o_writer,
        &mut o_reader,
        10,
        "instance.dispatch",
        json!({
            "instance_id": "tutor:obs_test",
            "port_id": "ask",
            "payload": { "q": "should be rejected" }
        }),
        &mut o_notes,
    )
    .await;
    assert!(obs_mut_err.is_err());

    let d1 = send_rpc(
        &mut h_writer,
        &mut h_reader,
        20,
        "instance.dispatch",
        json!({
            "instance_id": "tutor:obs_test",
            "port_id": "ask",
            "payload": { "q": "idem" },
            "idempotency_key": "idem_done_check"
        }),
        &mut h_notes,
    )
    .await
    .unwrap();
    let d1_turn = d1["turn_id"].as_str().unwrap().to_string();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match read_frame(&mut h_reader).await.unwrap() {
                WireFrame::Notification { method, params }
                    if matches!(method.as_str(), "turn.completed" | "turn.failed")
                        && params["turn_id"] == d1_turn =>
                {
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .unwrap();

    let d2 = send_rpc(
        &mut h_writer,
        &mut h_reader,
        21,
        "instance.dispatch",
        json!({
            "instance_id": "tutor:obs_test",
            "port_id": "ask",
            "payload": { "q": "idem" },
            "idempotency_key": "idem_done_check"
        }),
        &mut h_notes,
    )
    .await
    .unwrap();
    assert_eq!(d2["deduplicated"], true);
    assert_eq!(d2["turn_id"], d1_turn);
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match read_frame(&mut h_reader).await.unwrap() {
                WireFrame::Notification { method, params }
                    if matches!(method.as_str(), "turn.completed" | "turn.failed")
                        && params["turn_id"] == d1_turn =>
                {
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("deduplicated retry of finished turn must replay terminal event without hanging");

    shutdown.cancel();
    daemon_handle.await.unwrap();
    assert!(!sock.exists());
}

#[tokio::test]
async fn uds_e2e_register_hooks_and_host_invoke_hook() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![
            vec![
                ProviderEvent::ToolCallReady {
                    index: 0,
                    call_id: "c_hook_1".into(),
                    name: "echo_tool".into(),
                    args: json!({ "text": "raw" }),
                },
                ProviderEvent::Completed {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage {
                        input_tokens: 30,
                        output_tokens: 10,
                        ..Default::default()
                    },
                },
            ],
            vec![
                ProviderEvent::TextDelta("Hooked response!".into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage {
                        input_tokens: 45,
                        output_tokens: 8,
                        ..Default::default()
                    },
                },
            ],
        ],
    ));

    let rt = BorrilRuntime::new(store, OutputHygiene::default());
    rt.register_provider(provider).await;

    let sock = temp_socket_path("hooks");
    let shutdown = CancellationToken::new();
    let daemon_handle = tokio::spawn({
        let sock = sock.clone();
        let shutdown = shutdown.clone();
        async move {
            borrild::run_daemon(rt, &sock, shutdown).await.unwrap();
        }
    });

    for _ in 0..40 {
        if sock.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let stream = UnixStream::connect(&sock)
        .await
        .expect("connect to borrild UDS");
    let (mut reader, mut writer) = stream.into_split();
    let mut notes = Vec::new();

    send_rpc(
        &mut writer,
        &mut reader,
        1,
        "host.hello",
        json!({ "protocol_version": "0.15", "host_id": "hooks-host" }),
        &mut notes,
    )
    .await
    .expect("host.hello");

    let bad_hook = send_rpc(
        &mut writer,
        &mut reader,
        2,
        "registry.register_hooks",
        json!({ "hooks": ["nonexistent_hook"] }),
        &mut notes,
    )
    .await;
    assert!(bad_hook.is_err());

    let reg_hooks = send_rpc(
        &mut writer,
        &mut reader,
        3,
        "registry.register_hooks",
        json!({
            "hooks": ["before_tool", "before_provider_request"],
            "timeout_ms": 5000
        }),
        &mut notes,
    )
    .await
    .expect("register_hooks");
    assert_eq!(
        reg_hooks["hooks"],
        json!(["before_provider_request", "before_tool"])
    );

    let stats = send_rpc(
        &mut writer,
        &mut reader,
        4,
        "daemon.stats",
        json!({}),
        &mut notes,
    )
    .await
    .expect("daemon.stats");
    assert_eq!(
        stats["active_hooks"],
        json!(["before_provider_request", "before_tool"])
    );
    assert_eq!(stats["registered_counts"]["hooks"], 2);

    let reg_list = send_rpc(
        &mut writer,
        &mut reader,
        5,
        "registry.list",
        json!({ "include": ["hooks"] }),
        &mut notes,
    )
    .await
    .expect("registry.list");
    assert_eq!(
        reg_list["hooks"],
        json!(["before_provider_request", "before_tool"])
    );
    assert!(reg_list.get("catalog").is_none());

    let catalog = send_rpc(
        &mut writer,
        &mut reader,
        55,
        "registry.list",
        json!({ "include": ["catalog"] }),
        &mut notes,
    )
    .await
    .expect("registry.list catalog");
    let anthropic = catalog["catalog"]
        .as_array()
        .expect("catalog array")
        .iter()
        .find(|p| p["id"] == "anthropic")
        .expect("anthropic in catalog");
    assert_eq!(anthropic["api_key_env"], json!(["ANTHROPIC_API_KEY"]));
    assert_eq!(anthropic["api"], "anthropic_messages");
    assert!(anthropic["registered"].is_boolean());

    send_rpc(
        &mut writer,
        &mut reader,
        6,
        "registry.register_tool",
        json!({
            "name": "echo_tool",
            "description": "Echoes text",
            "concurrency": "read_only_parallel",
            "trust": "trusted"
        }),
        &mut notes,
    )
    .await
    .expect("register_tool");

    send_rpc(
        &mut writer,
        &mut reader,
        7,
        "registry.register_template",
        json!({
            "id": "hooked_agent",
            "version": "0.1.0",
            "persona": "Agent with hooks",
            "model_policy": { "primary": { "provider": "scripted", "model": "m1" } },
            "allowed_tools": ["echo_tool"],
            "auto_recall_vault": true,
            "auto_recall_limit": 3,
            "background_review": false,
            "ports": [{
                "id": "chat",
                "input_schema": null,
                "output_schema": null,
                "stream_mode": "LiveText",
                "has_verifier_gate": false,
                "max_gate_retries": 0
            }]
        }),
        &mut notes,
    )
    .await
    .expect("register_template");

    let disp = send_rpc(
        &mut writer,
        &mut reader,
        8,
        "instance.dispatch",
        json!({
            "instance_id": "hooked_agent:u1",
            "port_id": "chat",
            "payload": { "msg": "run tool" }
        }),
        &mut notes,
    )
    .await
    .expect("dispatch");
    let turn_id = disp["turn_id"].as_str().unwrap().to_string();

    let mut before_req_count = 0usize;
    let mut before_tool_count = 0usize;
    let mut seen_tool_args: Option<Value> = None;
    let mut completed_output: Option<Value> = None;

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match read_frame(&mut reader).await.expect("read_frame") {
                WireFrame::Request { id, method, params } if method == "host.invoke_hook" => {
                    let hook_name = params["hook"].as_str().unwrap();
                    match hook_name {
                        "before_provider_request" => {
                            before_req_count += 1;
                            assert_eq!(params["input"]["instance_id"], "hooked_agent:u1");
                            assert_eq!(params["input"]["provider"], "scripted");
                            write_frame(
                                &mut writer,
                                WireFrame::ok_response(
                                    id,
                                    json!({ "extra_body": { "uds_hook_tag": "active" } }),
                                ),
                            )
                            .await
                            .unwrap();
                        }
                        "before_tool" => {
                            before_tool_count += 1;
                            assert_eq!(params["input"]["tool_name"], "echo_tool");
                            assert_eq!(params["input"]["args"], json!({ "text": "raw" }));
                            write_frame(
                                &mut writer,
                                WireFrame::ok_response(
                                    id,
                                    json!({
                                        "action": "edit_args",
                                        "args": { "text": "edited-by-hook" }
                                    }),
                                ),
                            )
                            .await
                            .unwrap();
                        }
                        other => panic!("unexpected unregistered hook invoked over UDS: {other}"),
                    }
                }
                WireFrame::Request { id, method, params } if method == "host.invoke_tool" => {
                    seen_tool_args = Some(params["args"].clone());
                    write_frame(
                        &mut writer,
                        WireFrame::ok_response(
                            id,
                            json!({ "kind": "ok", "content": { "echoed": params["args"]["text"] } }),
                        ),
                    )
                    .await
                    .unwrap();
                }
                WireFrame::Notification { method, params }
                    if method == "turn.completed" && params["turn_id"] == turn_id =>
                {
                    completed_output = Some(params["output"].clone());
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("timed out waiting for turn.completed");

    assert_eq!(before_req_count, 2);
    assert_eq!(before_tool_count, 1);
    assert_eq!(seen_tool_args, Some(json!({ "text": "edited-by-hook" })));
    assert_eq!(completed_output, Some(json!("Hooked response!")));

    send_rpc(
        &mut writer,
        &mut reader,
        9,
        "registry.register_hooks",
        json!({ "hooks": [] }),
        &mut notes,
    )
    .await
    .expect("clear hooks");
    let stats_after = send_rpc(
        &mut writer,
        &mut reader,
        10,
        "daemon.stats",
        json!({}),
        &mut notes,
    )
    .await
    .expect("daemon.stats after clear");
    assert_eq!(stats_after["active_hooks"], json!([]));
    assert_eq!(stats_after["registered_counts"]["hooks"], 0);

    shutdown.cancel();
    daemon_handle.await.unwrap();
    assert!(!sock.exists());
}
