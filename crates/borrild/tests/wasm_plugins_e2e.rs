use borril_kernel::{ProjectedBlock, StopReason, TokenUsage};
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::{BorrilRuntime, OutputHygiene, SqliteStore};
use borrild::DaemonConfig;
use borrild::wire::{RpcError, WireFrame, read_frame, write_frame};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../borril-plugins/tests/fixtures/unit_convert.wasm"
);

async fn rpc<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    reader: &mut R,
    writer: &mut W,
    id: u64,
    method: &str,
    params: Value,
) -> Result<Value, RpcError> {
    write_frame(writer, WireFrame::request(json!(id), method, params))
        .await
        .unwrap();
    loop {
        match read_frame(reader).await.unwrap() {
            WireFrame::Response { id: rid, result } if rid == json!(id) => return result,
            WireFrame::Notification { .. } => {}
            other => panic!("unexpected frame: {other:?}"),
        }
    }
}

fn hello() -> Value {
    json!({"protocol_version": "0.2", "host_id": "wasm-host", "role": "host"})
}

fn spin_module(dir: &Path) -> PathBuf {
    let manifest = r#"{"name":"spin","tools":[{"name":"spin"}]}"#;
    let wasm = wat::parse_str(format!(
        r#"(module
  (memory (export "memory") 1)
  (data (i32.const 16) "{}")
  (func (export "borril_abi_version") (result i32) (i32.const 1))
  (func (export "borril_alloc") (param i32) (result i32) (i32.const 1024))
  (func (export "borril_free") (param i32 i32))
  (func (export "borril_manifest") (result i64) (i64.or (i64.shl (i64.const 16) (i64.const 32)) (i64.const {})))
  (func (export "borril_call") (param i32 i32 i32 i32) (result i64) (loop $spin (br $spin)) (i64.const 0)))"#,
        manifest.replace('"', "\\\""),
        manifest.len()
    ))
    .unwrap();
    let path = dir.join("spin.wasm");
    std::fs::write(&path, wasm).unwrap();
    path
}

fn same_name_other_module(dir: &Path) -> PathBuf {
    let manifest = r#"{"name":"unit-convert","tools":[{"name":"noop"}]}"#;
    let wasm = wat::parse_str(format!(
        r#"(module
  (memory (export "memory") 1)
  (data (i32.const 16) "{}")
  (func (export "borril_abi_version") (result i32) (i32.const 1))
  (func (export "borril_alloc") (param i32) (result i32) (i32.const 1024))
  (func (export "borril_free") (param i32 i32))
  (func (export "borril_manifest") (result i64) (i64.or (i64.shl (i64.const 16) (i64.const 32)) (i64.const {})))
  (func (export "borril_call") (param i32 i32 i32 i32) (result i64) (i64.const 0)))"#,
        manifest.replace('"', "\\\""),
        manifest.len()
    ))
    .unwrap();
    let path = dir.join("impostor.wasm");
    std::fs::write(&path, wasm).unwrap();
    path
}

#[tokio::test]
async fn plugin_flag_loads_a_wasm_plugin_at_startup() {
    let bin = env!("CARGO_BIN_EXE_borrild");
    let mut child = tokio::process::Command::new(bin)
        .args([
            "--stdio",
            "--db",
            ":memory:",
            "--plugin",
            FIXTURE,
            "--wasm-fuel",
            "2000000000",
            "--wasm-memory-mb",
            "32",
            "--wasm-timeout-ms",
            "5000",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn borrild");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    rpc(&mut stdout, &mut stdin, 1, "host.hello", hello())
        .await
        .unwrap();
    let listed = rpc(
        &mut stdout,
        &mut stdin,
        2,
        "registry.list",
        json!({"include": ["plugins"]}),
    )
    .await
    .unwrap();
    let plugin = listed["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "unit-convert")
        .expect("unit-convert is loaded")
        .clone();
    assert_eq!(plugin["source"], "wasm");
    assert_eq!(plugin["tools"], json!(["convert", "list_units"]));
    let again = rpc(
        &mut stdout,
        &mut stdin,
        3,
        "registry.load_wasm_plugin",
        json!({"path": FIXTURE}),
    )
    .await
    .unwrap();
    assert_eq!(again["name"], "unit-convert");
    assert_eq!(again["loaded"], false);
    assert_eq!(again["abi_version"], 2);
    assert_eq!(
        again["limits"],
        json!({
            "fuel": 2_000_000_000u64,
            "memory_bytes": 32 * 1024 * 1024,
            "timeout_ms": 5000,
            "max_output_bytes": 1024 * 1024,
            "max_concurrent_calls": 4,
        }),
        "flags set the defaults for plugins loaded at startup and at run time"
    );
    let other = rpc(
        &mut stdout,
        &mut stdin,
        4,
        "registry.load_wasm_plugin",
        json!({"path": FIXTURE, "limits": {"max_concurrent_calls": 2}}),
    )
    .await
    .unwrap_err();
    assert!(other.message.contains("other limits"), "{}", other.message);
    drop(stdin);
    let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(status.success());

    let output = tokio::process::Command::new(bin)
        .args([
            "--stdio",
            "--db",
            ":memory:",
            "--plugin",
            "/nonexistent.wasm",
        ])
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("/nonexistent.wasm"), "{stderr}");

    for (flag, value, expected) in [
        ("--wasm-fuel", "0", "fuel must be between"),
        ("--wasm-memory-mb", "100000", "memory must be between"),
        ("--wasm-timeout-ms", "soon", "whole number"),
        ("--wasm-max-concurrency", "0", "concurrency limit"),
    ] {
        let output = tokio::process::Command::new(bin)
            .args(["--stdio", "--db", ":memory:", flag, value])
            .stdin(std::process::Stdio::null())
            .output()
            .await
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{flag} {value}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(expected), "{flag} {value}: {stderr}");
    }
}

#[tokio::test]
async fn load_requests_set_per_plugin_limits() {
    let dir = std::env::temp_dir().join(format!("borrild-wasm-{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let spin = spin_module(&dir);
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![
            vec![
                ProviderEvent::ToolCallReady {
                    index: 0,
                    call_id: "s1".into(),
                    name: "spin".into(),
                    args: json!({}),
                },
                ProviderEvent::Completed {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage::default(),
                },
            ],
            vec![
                ProviderEvent::TextDelta("gave up".into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage::default(),
                },
            ],
        ],
    ));
    let rt = BorrilRuntime::new(
        Arc::new(SqliteStore::open_in_memory().unwrap()),
        OutputHygiene::default(),
    );
    rt.register_provider(provider.clone()).await;
    let (client, server) = tokio::io::duplex(1 << 20);
    let (server_read, server_write) = tokio::io::split(server);
    let shutdown = CancellationToken::new();
    let daemon = tokio::spawn(borrild::run_stdio_streams(
        rt,
        server_read,
        server_write,
        DaemonConfig::default(),
        shutdown.clone(),
    ));
    let (mut reader, mut writer) = tokio::io::split(client);
    rpc(&mut reader, &mut writer, 1, "host.hello", hello())
        .await
        .unwrap();

    for (id, limits, expected) in [
        (2, json!({"fuel": 0}), "fuel must be between"),
        (
            3,
            json!({"memory_bytes": 1u64 << 40}),
            "memory must be between",
        ),
        (4, json!({"timeout_ms": 0}), "timeout must be between"),
        (
            5,
            json!({"max_output_bytes": 1u64 << 30}),
            "output limit must be between",
        ),
        (6, json!({"gas": 1}), "unknown field"),
    ] {
        let err = rpc(
            &mut reader,
            &mut writer,
            id,
            "registry.load_wasm_plugin",
            json!({"path": spin, "limits": limits}),
        )
        .await
        .unwrap_err();
        assert!(err.message.contains(expected), "{limits}: {}", err.message);
    }

    let limits = json!({"fuel": 5_000_000, "max_concurrent_calls": 1});
    let loaded = rpc(
        &mut reader,
        &mut writer,
        7,
        "registry.load_wasm_plugin",
        json!({"path": spin, "limits": limits}),
    )
    .await
    .unwrap();
    assert_eq!(loaded["loaded"], true);
    assert_eq!(loaded["abi_version"], 1);
    assert_eq!(loaded["limits"]["fuel"], 5_000_000);
    assert_eq!(loaded["limits"]["max_concurrent_calls"], 1);
    assert_eq!(loaded["limits"]["timeout_ms"], 10_000);
    let same = rpc(
        &mut reader,
        &mut writer,
        8,
        "registry.load_wasm_plugin",
        json!({"path": spin, "limits": {"max_concurrent_calls": 1, "fuel": 5_000_000, "timeout_ms": 10_000}}),
    )
    .await
    .unwrap();
    assert_eq!(
        same["loaded"], false,
        "the same effective limits load nothing"
    );
    let default = rpc(
        &mut reader,
        &mut writer,
        9,
        "registry.load_wasm_plugin",
        json!({"path": spin}),
    )
    .await
    .unwrap_err();
    assert!(
        default.message.contains("other limits") && default.message.contains("immutable"),
        "{}",
        default.message
    );

    rpc(
        &mut reader,
        &mut writer,
        10,
        "template.upsert",
        json!({"id": "spinner", "model": "scripted/m1", "plugins": ["spin"]}),
    )
    .await
    .unwrap();
    let dispatched = rpc(
        &mut reader,
        &mut writer,
        11,
        "instance.dispatch",
        json!({"instance_id": "spinner:u1", "port_id": "chat", "payload": {"message": "spin"}}),
    )
    .await
    .unwrap();
    let turn_id = dispatched["turn_id"].as_str().unwrap().to_string();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match read_frame(&mut reader).await.unwrap() {
                WireFrame::Notification { method, params }
                    if method == "turn.completed" && params["turn_id"] == turn_id =>
                {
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
    .expect("turn completes");
    let (content, is_error) = provider
        .seen_requests()
        .iter()
        .flat_map(|r| r.layer3_messages.iter())
        .flat_map(|m| m.blocks.iter())
        .find_map(|b| match b {
            ProjectedBlock::ToolResult {
                call_id,
                content,
                is_error,
                ..
            } if call_id == "s1" => Some((content.clone(), *is_error)),
            _ => None,
        })
        .expect("tool result");
    assert!(is_error);
    assert!(
        content
            .to_string()
            .contains("ran out of fuel after 5000000 units"),
        "{content}"
    );

    shutdown.cancel();
    drop(writer);
    let _ = tokio::time::timeout(Duration::from_secs(5), daemon).await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn hosts_load_wasm_plugins_and_agents_call_their_tools() {
    let dir = std::env::temp_dir().join(format!("borrild-wasm-{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![
            vec![
                ProviderEvent::ToolCallReady {
                    index: 0,
                    call_id: "c1".into(),
                    name: "convert".into(),
                    args: json!({"value": 2, "from": "mi", "to": "km"}),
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
    let rt = BorrilRuntime::new(
        Arc::new(SqliteStore::open_in_memory().unwrap()),
        OutputHygiene::default(),
    );
    rt.register_provider(provider.clone()).await;
    let (client, server) = tokio::io::duplex(1 << 20);
    let (server_read, server_write) = tokio::io::split(server);
    let shutdown = CancellationToken::new();
    let daemon = tokio::spawn(borrild::run_stdio_streams(
        rt,
        server_read,
        server_write,
        DaemonConfig::default(),
        shutdown.clone(),
    ));
    let (mut reader, mut writer) = tokio::io::split(client);
    rpc(&mut reader, &mut writer, 1, "host.hello", hello())
        .await
        .unwrap();

    let missing = rpc(
        &mut reader,
        &mut writer,
        2,
        "registry.load_wasm_plugin",
        json!({"path": dir.join("missing.wasm")}),
    )
    .await
    .unwrap_err();
    assert!(
        missing.message.contains("missing.wasm"),
        "{}",
        missing.message
    );

    let loaded = rpc(
        &mut reader,
        &mut writer,
        3,
        "registry.load_wasm_plugin",
        json!({"path": FIXTURE}),
    )
    .await
    .unwrap();
    assert_eq!(loaded["name"], "unit-convert");
    assert_eq!(loaded["loaded"], true);
    assert_eq!(loaded["tools"], json!(["convert", "list_units"]));

    let copy = dir.join("copy.wasm");
    std::fs::copy(FIXTURE, &copy).unwrap();
    let again = rpc(
        &mut reader,
        &mut writer,
        4,
        "registry.load_wasm_plugin",
        json!({"path": copy}),
    )
    .await
    .unwrap();
    assert_eq!(again["loaded"], false, "the same module from another path");

    let clash = rpc(
        &mut reader,
        &mut writer,
        5,
        "registry.load_wasm_plugin",
        json!({"path": same_name_other_module(&dir)}),
    )
    .await
    .unwrap_err();
    assert!(
        clash.message.contains("different module"),
        "{}",
        clash.message
    );

    rpc(
        &mut reader,
        &mut writer,
        6,
        "template.upsert",
        json!({"id": "helper", "model": "scripted/m1", "plugins": ["unit-convert"]}),
    )
    .await
    .unwrap();
    let dispatched = rpc(
        &mut reader,
        &mut writer,
        7,
        "instance.dispatch",
        json!({"instance_id": "helper:u1", "port_id": "chat", "payload": {"message": "2 mi?"}}),
    )
    .await
    .unwrap();
    let turn_id = dispatched["turn_id"].as_str().unwrap().to_string();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match read_frame(&mut reader).await.unwrap() {
                WireFrame::Notification { method, params }
                    if method == "turn.completed" && params["turn_id"] == turn_id =>
                {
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
    .expect("turn completes");

    let requests = provider.seen_requests();
    let result = requests
        .iter()
        .flat_map(|r| r.layer3_messages.iter())
        .flat_map(|m| m.blocks.iter())
        .find_map(|b| match b {
            ProjectedBlock::ToolResult {
                call_id,
                content,
                is_error,
                ..
            } if call_id == "c1" => Some((content.clone(), *is_error)),
            _ => None,
        })
        .expect("tool result");
    assert!(!result.1, "{}", result.0);
    assert!(result.0.to_string().contains("3.218688"), "{}", result.0);
    assert!(
        format!("{:?}", requests[0]).contains("Use the convert tool"),
        "plugin instructions reach the agent"
    );

    shutdown.cancel();
    drop(writer);
    let _ = tokio::time::timeout(Duration::from_secs(5), daemon).await;
    let _ = std::fs::remove_dir_all(&dir);
}
