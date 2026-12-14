use borril_kernel::{ConcurrencyClass, ProjectedBlock, ProjectedRequest, StopReason, TokenUsage};
use borril_plugins::{WasmLimits, WasmPlugin, WasmPluginError};
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::prelude::*;
use serde_json::json;
use std::sync::Arc;
use std::time::{Duration, Instant};

const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/unit_convert.wasm"
);

const ECHO_MANIFEST: &str = r#"{"name":"echo","version":"1.0.0","description":"Echoes.","instructions":"Echo when asked.","tools":[{"name":"echo","description":"Echo the arguments.","parameters":{"type":"object","properties":{"tag":{"type":"string"}}},"effect":"read_only"},{"name":"fail","description":"Fail.","effect":"mutating"},{"name":"loop","description":"Spin."},{"name":"grow","description":"Grow memory."},{"name":"bad_pointer","description":"Return a bad pointer."}]}"#;

fn plugin_wat(version: i32, manifest: &str, memory: &str) -> Vec<u8> {
    let escaped = manifest.replace('\\', "\\\\").replace('"', "\\\"");
    let source = format!(
        r#"(module
  (memory (export "memory") {memory})
  (global $heap (mut i32) (i32.const 8192))
  (global $calls (mut i32) (i32.const 0))
  (data (i32.const 16) "{escaped}")
  (data (i32.const 4000) "{{\"error\":\"boom\"}}")
  (data (i32.const 4100) "{{\"ok\":{{\"calls\":")
  (data (i32.const 4200) ",\"args\":")
  (data (i32.const 4300) "}}}}")
  (func (export "borril_abi_version") (result i32) (i32.const {version}))
  (func $alloc (export "borril_alloc") (param $len i32) (result i32)
    (local $p i32)
    (local.set $p (global.get $heap))
    (global.set $heap (i32.add (global.get $heap) (local.get $len)))
    (local.get $p))
  (func (export "borril_free") (param i32 i32))
  (func (export "borril_manifest") (result i64)
    (i64.or (i64.shl (i64.const 16) (i64.const 32)) (i64.const {manifest_len})))
  (func (export "borril_call") (param $np i32) (param $nl i32) (param $ap i32) (param $al i32) (result i64)
    (local $c i32) (local $out i32)
    (global.set $calls (i32.add (global.get $calls) (i32.const 1)))
    (local.set $c (i32.load8_u (local.get $np)))
    (if (i32.eq (local.get $c) (i32.const 102))
      (then (return (i64.or (i64.shl (i64.const 4000) (i64.const 32)) (i64.const 16)))))
    (if (i32.eq (local.get $c) (i32.const 108))
      (then (loop $spin (br $spin))))
    (if (i32.eq (local.get $c) (i32.const 103))
      (then
        (loop $more (br_if $more (i32.ne (memory.grow (i32.const 1)) (i32.const -1))))
        (unreachable)))
    (if (i32.eq (local.get $c) (i32.const 98))
      (then (return (i64.or (i64.shl (i64.const 0x7fff0000) (i64.const 32)) (i64.const 64)))))
    (local.set $out (call $alloc (i32.add (local.get $al) (i32.const 26))))
    (memory.copy (local.get $out) (i32.const 4100) (i32.const 15))
    (i32.store8 (i32.add (local.get $out) (i32.const 15)) (i32.add (i32.const 48) (global.get $calls)))
    (memory.copy (i32.add (local.get $out) (i32.const 16)) (i32.const 4200) (i32.const 8))
    (memory.copy (i32.add (local.get $out) (i32.const 24)) (local.get $ap) (local.get $al))
    (memory.copy (i32.add (i32.add (local.get $out) (i32.const 24)) (local.get $al)) (i32.const 4300) (i32.const 2))
    (i64.or
      (i64.shl (i64.extend_i32_u (local.get $out)) (i64.const 32))
      (i64.extend_i32_u (i32.add (local.get $al) (i32.const 26))))))"#,
        manifest_len = manifest.len(),
    );
    wat::parse_str(source).expect("test module assembles")
}

fn echo_plugin() -> WasmPlugin {
    WasmPlugin::from_bytes(&plugin_wat(1, ECHO_MANIFEST, "1")).expect("echo plugin loads")
}

fn manifest_error(manifest: &str) -> String {
    match WasmPlugin::from_bytes(&plugin_wat(1, manifest, "1")) {
        Err(WasmPluginError::Manifest(message)) => message,
        other => panic!("expected a manifest error, got {other:?}"),
    }
}

#[test]
fn manifest_is_read_and_validated() {
    let plugin = echo_plugin();
    let manifest = plugin.manifest();
    assert_eq!(manifest.name, "echo");
    assert_eq!(manifest.version, "1.0.0");
    assert_eq!(manifest.instructions, "Echo when asked.");
    let names: Vec<_> = manifest.tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["echo", "fail", "loop", "grow", "bad_pointer"]);
    assert!(manifest.tools[0].read_only);
    assert!(!manifest.tools[1].read_only);
    assert_eq!(
        manifest.tools[1].parameters,
        json!({"type": "object", "properties": {}})
    );
    assert_eq!(plugin.digest().len(), 64);

    assert!(manifest_error(r#"{"name":"Bad Name","tools":[]}"#).contains("plugin name"));
    assert!(
        manifest_error(r#"{"name":"x","tools":[{"name":"t","effect":"writes"}]}"#)
            .contains("effect 'writes'")
    );
    assert!(
        manifest_error(r#"{"name":"x","tools":[{"name":"t"},{"name":"t"}]}"#)
            .contains("declared twice")
    );
    assert!(
        manifest_error(r#"{"name":"x","tools":[{"name":"t","parameters":{"type":"string"}}]}"#)
            .contains("type object")
    );
    assert!(manifest_error("not json").contains("not valid JSON"));
}

#[test]
fn modules_for_another_abi_or_with_imports_are_rejected() {
    let err = WasmPlugin::from_bytes(&plugin_wat(2, ECHO_MANIFEST, "1")).unwrap_err();
    assert!(
        matches!(
            err,
            WasmPluginError::AbiMismatch {
                found: 2,
                supported: 1
            }
        ),
        "{err}"
    );
    assert!(err.to_string().contains("ABI version 2"), "{err}");

    let wasi = wat::parse_str(
        r#"(module (import "wasi_snapshot_preview1" "fd_write" (func (param i32 i32 i32 i32) (result i32))) (memory (export "memory") 1))"#,
    )
    .unwrap();
    let err = WasmPlugin::from_bytes(&wasi).unwrap_err();
    assert!(
        err.to_string().contains("wasi_snapshot_preview1.fd_write"),
        "{err}"
    );

    let bare = wat::parse_str(r#"(module (memory (export "memory") 1))"#).unwrap();
    let err = WasmPlugin::from_bytes(&bare).unwrap_err();
    assert!(err.to_string().contains("borril_abi_version"), "{err}");

    let err = WasmPlugin::from_bytes(b"not wasm").unwrap_err();
    assert!(matches!(err, WasmPluginError::Invalid(_)), "{err}");

    let err = WasmPlugin::from_file("/nonexistent/plugin.wasm").unwrap_err();
    assert!(matches!(err, WasmPluginError::Io { .. }), "{err}");
}

#[test]
fn calls_round_trip_and_report_guest_errors() {
    let plugin = echo_plugin();
    assert_eq!(
        plugin.call_blocking("echo", &json!({"tag": "a"})).unwrap(),
        json!({"calls": 1, "args": {"tag": "a"}})
    );
    assert_eq!(
        plugin.call_blocking("echo", &json!({"tag": "b"})).unwrap(),
        json!({"calls": 1, "args": {"tag": "b"}}),
        "every call starts from a fresh instance"
    );
    assert_eq!(
        plugin.call_blocking("fail", &json!({})).unwrap_err(),
        "boom"
    );
    let err = plugin.call_blocking("bad_pointer", &json!({})).unwrap_err();
    assert!(err.contains("outside the module's memory"), "{err}");
}

#[test]
fn infinite_loops_run_out_of_fuel_or_time() {
    let plugin = echo_plugin().limits(WasmLimits {
        fuel: 5_000_000,
        ..WasmLimits::default()
    });
    let started = Instant::now();
    let err = plugin.call_blocking("loop", &json!({})).unwrap_err();
    assert!(err.contains("ran out of fuel after 5000000"), "{err}");
    assert!(started.elapsed() < Duration::from_secs(5));

    let plugin = echo_plugin().limits(WasmLimits {
        fuel: u64::MAX,
        timeout: Duration::from_millis(200),
        ..WasmLimits::default()
    });
    let started = Instant::now();
    let err = plugin.call_blocking("loop", &json!({})).unwrap_err();
    assert!(err.contains("was stopped after"), "{err}");
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn memory_is_capped_per_call() {
    let plugin = echo_plugin().limits(WasmLimits {
        memory_bytes: 4 * 65536,
        ..WasmLimits::default()
    });
    let err = plugin.call_blocking("grow", &json!({})).unwrap_err();
    assert!(
        err.contains("exceeded its memory limit of 262144 bytes"),
        "{err}"
    );
    assert_eq!(
        plugin.call_blocking("echo", &json!({})).unwrap()["calls"],
        1
    );

    let err = WasmPlugin::from_bytes(&plugin_wat(1, ECHO_MANIFEST, "2000")).unwrap_err();
    assert!(err.to_string().contains("memory limit"), "{err}");

    let small = WasmPlugin::from_bytes(&plugin_wat(1, ECHO_MANIFEST, "8")).unwrap();
    let err = small
        .limits(WasmLimits {
            memory_bytes: 4 * 65536,
            ..WasmLimits::default()
        })
        .call_blocking("echo", &json!({}))
        .unwrap_err();
    assert!(err.contains("memory limit"), "{err}");
}

#[test]
fn large_results_are_refused() {
    let plugin = echo_plugin().limits(WasmLimits {
        max_output_bytes: 100,
        ..WasmLimits::default()
    });
    assert!(
        plugin
            .call_blocking("echo", &json!({"tag": "short"}))
            .is_ok()
    );
    let err = plugin
        .call_blocking("echo", &json!({"tag": "x".repeat(200)}))
        .unwrap_err();
    assert!(err.contains("more than the 100 byte limit"), "{err}");
}

#[test]
fn the_rust_guest_example_converts_units() {
    let plugin = WasmPlugin::from_file(FIXTURE).expect("fixture loads");
    let manifest = plugin.manifest();
    assert_eq!(manifest.name, "unit-convert");
    let convert = &manifest.tools[0];
    assert_eq!(convert.name, "convert");
    assert!(convert.description.starts_with("Convert a quantity"));
    assert_eq!(
        convert.parameters["properties"]["value"]["description"],
        "The amount to convert."
    );
    let out = plugin
        .call_blocking("convert", &json!({"value": 5, "from": "km", "to": "m"}))
        .unwrap();
    assert_eq!(
        out,
        json!({"value": 5000.0, "unit": "m", "category": "length"})
    );
    let out = plugin
        .call_blocking("convert", &json!({"value": 212, "from": "F", "to": "C"}))
        .unwrap();
    assert_eq!(out["value"], 100.0);
    let err = plugin
        .call_blocking("convert", &json!({"value": 1, "from": "kg", "to": "m"}))
        .unwrap_err();
    assert_eq!(err, "cannot convert mass (kg) to length (m)");
    let err = plugin
        .call_blocking("convert", &json!({"value": 1}))
        .unwrap_err();
    assert!(err.starts_with("invalid arguments"), "{err}");
    assert!(
        plugin.call_blocking("list_units", &json!({})).unwrap()["length"]
            .as_array()
            .is_some_and(|units| units.contains(&json!("km")))
    );
}

fn calls_turn(calls: &[(String, &str, Value)]) -> Vec<ProviderEvent> {
    let mut events: Vec<ProviderEvent> = calls
        .iter()
        .enumerate()
        .map(
            |(index, (call_id, name, args))| ProviderEvent::ToolCallReady {
                index,
                call_id: call_id.clone(),
                name: (*name).into(),
                args: args.clone(),
            },
        )
        .collect();
    events.push(ProviderEvent::Completed {
        stop_reason: StopReason::ToolUse,
        usage: TokenUsage::default(),
    });
    events
}

fn done_turn() -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::TextDelta("done".into()),
        ProviderEvent::Completed {
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
        },
    ]
}

fn result(requests: &[ProjectedRequest], id: &str) -> (Value, bool) {
    requests
        .iter()
        .flat_map(|r| r.layer3_messages.iter())
        .flat_map(|m| m.blocks.iter())
        .find_map(|b| match b {
            ProjectedBlock::ToolResult {
                call_id,
                content,
                is_error,
                ..
            } if call_id == id => Some((content.clone(), *is_error)),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no tool result for {id}"))
}

fn as_json(content: &Value) -> Value {
    match content {
        Value::String(text) => serde_json::from_str(text).unwrap_or_else(|_| content.clone()),
        other => other.clone(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_agents_share_one_plugin_without_crossing_results() {
    const AGENTS: usize = 6;
    const CALLS: usize = 4;
    let mut builder = BorrilRuntime::builder().plugin(echo_plugin().limits(WasmLimits {
        max_concurrent_calls: 3,
        ..WasmLimits::default()
    }));
    let mut providers = Vec::new();
    for agent in 0..AGENTS {
        let calls: Vec<(String, &str, Value)> = (0..CALLS)
            .map(|call| {
                (
                    format!("c{call}"),
                    if agent == 0 && call == 0 {
                        "fail"
                    } else {
                        "echo"
                    },
                    json!({"tag": format!("agent{agent}-call{call}")}),
                )
            })
            .collect();
        let provider = Arc::new(ScriptedProvider::new(
            format!("mock{agent}"),
            vec![calls_turn(&calls), done_turn()],
        ));
        builder = builder.provider(provider.clone()).agent(
            AgentDef::new(format!("agent{agent}"))
                .model(format!("mock{agent}/demo-1"))
                .plugin("echo"),
        );
        providers.push(provider);
    }
    let rt = builder.build().await.expect("runtime builds");
    let runs = (0..AGENTS).map(|agent| {
        let rt = rt.clone();
        async move {
            rt.session(format!("agent{agent}"), format!("user{agent}"))
                .run("go")
                .await
                .expect("turn runs")
        }
    });
    futures::future::join_all(runs).await;
    for (agent, provider) in providers.iter().enumerate() {
        let requests = provider.seen_requests();
        let tools = &requests[0].layer1_direct_tools;
        let echo = tools
            .iter()
            .find(|t| t.name == "echo")
            .expect("echo offered");
        assert_eq!(echo.concurrency, ConcurrencyClass::ReadOnlyParallel);
        for call in 0..CALLS {
            let (content, is_error) = result(&requests, &format!("c{call}"));
            if agent == 0 && call == 0 {
                assert!(is_error);
                assert!(content.to_string().contains("boom"), "{content}");
                continue;
            }
            assert!(!is_error, "{content}");
            assert_eq!(
                as_json(&content),
                json!({"calls": 1, "args": {"tag": format!("agent{agent}-call{call}")}})
            );
        }
    }
    rt.shutdown().await;
}

#[tokio::test]
async fn fuel_exhaustion_is_a_tool_error_the_model_sees() {
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            calls_turn(&[("spin".into(), "loop", json!({}))]),
            done_turn(),
        ],
    ));
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .plugin(echo_plugin().limits(WasmLimits {
            fuel: 3_000_000,
            ..WasmLimits::default()
        }))
        .agent(AgentDef::new("a").model("mock/demo-1").plugin("echo"))
        .build()
        .await
        .unwrap();
    let reply = rt.session("a", "u").run("go").await.unwrap();
    assert_eq!(reply.text, "done");
    let (content, is_error) = result(&provider.seen_requests(), "spin");
    assert!(is_error);
    assert!(content.to_string().contains("ran out of fuel"), "{content}");
    let persona = &provider.seen_requests()[0];
    assert!(format!("{persona:?}").contains("Echo when asked."));
    rt.shutdown().await;
}
