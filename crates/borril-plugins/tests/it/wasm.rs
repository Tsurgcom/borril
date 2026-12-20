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

const PROBE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/probe.wasm");

const ECHO_MANIFEST: &str = r#"{"name":"echo","version":"1.0.0","description":"Echoes.","instructions":"Echo when asked.","tools":[{"name":"echo","description":"Echo the arguments.","parameters":{"type":"object","properties":{"tag":{"type":"string"}}},"effect":"read_only"},{"name":"fail","description":"Fail.","effect":"mutating"},{"name":"loop","description":"Spin."},{"name":"grow","description":"Grow memory."},{"name":"bad_pointer","description":"Return a bad pointer."},{"name":"unreachable","description":"Trap."}]}"#;

fn plugin_wat(version: i32, manifest: &str, memory: &str) -> Vec<u8> {
    plugin_wat_with(version, manifest, memory, "", "")
}

fn plugin_wat_with(
    version: i32,
    manifest: &str,
    memory: &str,
    imports: &str,
    extra: &str,
) -> Vec<u8> {
    let escaped = manifest.replace('\\', "\\\\").replace('"', "\\\"");
    let source = format!(
        r#"(module
  {imports}
  (memory (export "memory") {memory})
  (global $heap (mut i32) (i32.const 8192))
  (global $calls (mut i32) (i32.const 0))
  (data (i32.const 16) "{escaped}")
  (data (i32.const 4000) "{{\"error\":\"boom\"}}")
  (data (i32.const 4100) "{{\"ok\":{{\"calls\":")
  (data (i32.const 4200) ",\"args\":")
  (data (i32.const 4300) "}}}}")
  {extra}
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
    (if (i32.eq (local.get $c) (i32.const 117))
      (then (unreachable)))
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
    assert_eq!(
        names,
        ["echo", "fail", "loop", "grow", "bad_pointer", "unreachable"]
    );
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
fn oversized_manifest_names_the_manifest_limit() {
    let manifest_len = 1024 * 1024 + 1;
    let wasm = wat::parse_str(format!(
        r#"(module
  (memory (export "memory") 1)
  (func (export "borril_abi_version") (result i32) (i32.const 1))
  (func (export "borril_alloc") (param i32) (result i32) (i32.const 8192))
  (func (export "borril_free") (param i32 i32))
  (func (export "borril_manifest") (result i64)
    (i64.or (i64.shl (i64.const 16) (i64.const 32)) (i64.const {manifest_len})))
  (func (export "borril_call") (param i32 i32 i32 i32) (result i64) (i64.const 0)))"#
    ))
    .expect("test module assembles");
    let err = WasmPlugin::from_bytes_with_limits(
        &wasm,
        WasmLimits {
            max_output_bytes: 64 * 1024,
            ..WasmLimits::default()
        },
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("returned 1048577 bytes, more than the 1048576 byte limit"),
        "{err}"
    );
}

#[test]
fn modules_for_another_abi_or_with_imports_are_rejected() {
    let err = WasmPlugin::from_bytes(&plugin_wat(3, ECHO_MANIFEST, "1")).unwrap_err();
    assert!(
        matches!(
            err,
            WasmPluginError::AbiMismatch {
                found: 3,
                supported: 2
            }
        ),
        "{err}"
    );
    assert!(
        err.to_string().contains("ABI version 3") && err.to_string().contains("versions 1 to 2"),
        "{err}"
    );
    assert_eq!(
        echo_plugin().abi_version(),
        1,
        "version 1 modules still load"
    );

    let log_import = r#"(import "borril" "borril_log" (func (param i32 i32 i32)))"#;
    let v2 = WasmPlugin::from_bytes(&plugin_wat_with(2, ECHO_MANIFEST, "1", log_import, ""))
        .expect("a version 2 module may import borril_log");
    assert_eq!(v2.abi_version(), 2);
    let err = WasmPlugin::from_bytes(&plugin_wat_with(1, ECHO_MANIFEST, "1", log_import, ""))
        .unwrap_err();
    assert!(
        err.to_string().contains("version 1, which has no imports"),
        "{err}"
    );
    for (import, name) in [
        (
            r#"(import "borril" "borril_log" (func (param i32 i32)))"#,
            "borril.borril_log",
        ),
        (
            r#"(import "borril" "borril_now_ms" (func (result i32)))"#,
            "borril.borril_now_ms",
        ),
        (
            r#"(import "borril" "borril_read_file" (func))"#,
            "borril.borril_read_file",
        ),
        (
            r#"(import "env" "borril_now_ms" (func (result i64)))"#,
            "env.borril_now_ms",
        ),
        (r#"(import "borril" "memory" (memory 1))"#, "borril.memory"),
    ] {
        let err = WasmPlugin::from_bytes(&plugin_wat_with(2, ECHO_MANIFEST, "1", import, ""))
            .unwrap_err();
        assert!(matches!(err, WasmPluginError::Invalid(_)), "{err}");
        assert!(err.to_string().contains(name), "{err}");
    }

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
fn modules_get_one_bounded_table() {
    let one = plugin_wat_with(1, ECHO_MANIFEST, "1", "", "(table 1000 funcref)");
    let plugin = WasmPlugin::from_bytes(&one).expect("one table loads");
    assert_eq!(
        plugin.call_blocking("echo", &json!({})).unwrap()["calls"],
        1
    );

    let two = plugin_wat_with(
        1,
        ECHO_MANIFEST,
        "1",
        "",
        "(table 10 funcref) (table 10 funcref)",
    );
    assert!(WasmPlugin::from_bytes(&two).is_err());

    let many = (0..100)
        .map(|_| "(table 100000 funcref)")
        .collect::<Vec<_>>()
        .join(" ");
    assert!(WasmPlugin::from_bytes(&plugin_wat_with(1, ECHO_MANIFEST, "1", "", &many)).is_err());

    let oversized = plugin_wat_with(1, ECHO_MANIFEST, "1", "", "(table 100001 funcref)");
    assert!(WasmPlugin::from_bytes(&oversized).is_err());
}

#[test]
fn limits_from_outside_are_bounded() {
    assert!(WasmLimits::default().validate().is_ok());
    let bad = [
        (
            WasmLimits {
                fuel: 0,
                ..WasmLimits::default()
            },
            "fuel",
        ),
        (
            WasmLimits {
                fuel: u64::MAX,
                ..WasmLimits::default()
            },
            "fuel",
        ),
        (
            WasmLimits {
                memory_bytes: 0,
                ..WasmLimits::default()
            },
            "memory",
        ),
        (
            WasmLimits {
                memory_bytes: 1 << 40,
                ..WasmLimits::default()
            },
            "memory",
        ),
        (
            WasmLimits {
                timeout: Duration::ZERO,
                ..WasmLimits::default()
            },
            "timeout",
        ),
        (
            WasmLimits {
                timeout: Duration::from_secs(86_400),
                ..WasmLimits::default()
            },
            "timeout",
        ),
        (
            WasmLimits {
                max_output_bytes: 0,
                ..WasmLimits::default()
            },
            "output",
        ),
        (
            WasmLimits {
                max_output_bytes: 1 << 30,
                ..WasmLimits::default()
            },
            "output",
        ),
        (
            WasmLimits {
                max_concurrent_calls: 0,
                ..WasmLimits::default()
            },
            "concurrency",
        ),
        (
            WasmLimits {
                max_concurrent_calls: 100_000,
                ..WasmLimits::default()
            },
            "concurrency",
        ),
    ];
    for (limits, what) in bad {
        let err = limits.validate().unwrap_err();
        assert!(matches!(err, WasmPluginError::Limits(_)), "{err}");
        assert!(err.to_string().contains(what), "{what}: {err}");
    }
    let edges = WasmLimits {
        fuel: 1,
        memory_bytes: 64 * 1024,
        timeout: Duration::from_millis(1),
        max_output_bytes: 1,
        max_concurrent_calls: 1,
    };
    assert!(edges.validate().is_ok());
}

#[test]
fn loading_runs_under_the_given_limits() {
    let small = WasmLimits {
        memory_bytes: 4 * 65536,
        ..WasmLimits::default()
    };
    let err = WasmPlugin::from_bytes_with_limits(&plugin_wat(1, ECHO_MANIFEST, "8"), small.clone())
        .unwrap_err();
    assert!(
        err.to_string().contains("memory limit of 262144 bytes"),
        "{err}"
    );
    let big = WasmLimits {
        memory_bytes: 256 * 1024 * 1024,
        ..WasmLimits::default()
    };
    let plugin =
        WasmPlugin::from_bytes_with_limits(&plugin_wat(1, ECHO_MANIFEST, "1100"), big).unwrap();
    assert_eq!(
        plugin.call_blocking("echo", &json!({})).unwrap()["calls"],
        1
    );
    assert!(WasmPlugin::from_bytes(&plugin_wat(1, ECHO_MANIFEST, "1100")).is_err());
}

fn start_burning(iterations: u64) -> String {
    format!(
        r#"(func $start (local $i i64)
    (global.set $calls (i32.const 4))
    (loop $burn
      (local.set $i (i64.add (local.get $i) (i64.const 1)))
      (br_if $burn (i64.lt_u (local.get $i) (i64.const {iterations})))))
  (start $start)"#
    )
}

#[test]
fn the_start_function_gets_the_whole_call_budget() {
    let wasm = plugin_wat_with(1, ECHO_MANIFEST, "1", "", &start_burning(5_000_000));
    let roomy = WasmLimits {
        timeout: Duration::from_secs(300),
        ..WasmLimits::default()
    };
    let plugin = WasmPlugin::from_bytes_with_limits(&wasm, roomy.clone())
        .expect("a start function may use more than one slice");
    assert_eq!(
        plugin.call_blocking("echo", &json!({"tag": "a"})).unwrap(),
        json!({"calls": 5, "args": {"tag": "a"}}),
        "the start function runs before every call, in the call's instance"
    );
    assert_eq!(
        plugin.call_blocking("echo", &json!({})).unwrap()["calls"],
        5
    );

    let err = WasmPlugin::from_bytes_with_limits(
        &wasm,
        WasmLimits {
            fuel: 3_000_000,
            ..roomy
        },
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("ran out of fuel after 3000000"),
        "{err}"
    );

    let starved = plugin.limits(WasmLimits {
        fuel: 3_000_000,
        ..roomy
    });
    let err = starved.call_blocking("echo", &json!({})).unwrap_err();
    assert!(err.contains("ran out of fuel"), "{err}");

    let forever = plugin_wat_with(
        1,
        ECHO_MANIFEST,
        "1",
        "",
        "(func $start (loop $spin (br $spin))) (start $start)",
    );
    let started = Instant::now();
    let err = WasmPlugin::from_bytes_with_limits(
        &forever,
        WasmLimits {
            fuel: 1_000_000_000_000,
            timeout: Duration::from_millis(200),
            ..WasmLimits::default()
        },
    )
    .unwrap_err();
    assert!(err.to_string().contains("was stopped after 200ms"), "{err}");
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn panics_report_their_message() {
    let probe = WasmPlugin::from_file(PROBE).expect("probe fixture loads");
    assert_eq!(probe.abi_version(), 2);
    let err = probe
        .call_blocking("panic", &json!({"message": "the flux capacitor is empty"}))
        .unwrap_err();
    assert!(
        err.starts_with(
            "WASM plugin 'probe' tool 'panic' panicked: the flux capacitor is empty (at "
        ),
        "{err}"
    );
    assert!(err.contains("src/lib.rs:"), "{err}");
    assert_eq!(
        probe.call_blocking("now", &json!({})).map(|v| v.is_i64()),
        Ok(true),
        "a later call starts clean"
    );

    let err = echo_plugin()
        .call_blocking("unreachable", &json!({}))
        .unwrap_err();
    assert!(
        err.ends_with(
            "trapped: it reached an `unreachable` instruction, which is how a Rust plugin panics"
        ),
        "{err}"
    );
    let reporting = plugin_wat_with(
        2,
        ECHO_MANIFEST,
        "1",
        "",
        r#"(data (i32.const 5000) "custom\npanic")
  (func (export "borril_panic_message") (result i64)
    (i64.or (i64.shl (i64.const 5000) (i64.const 32)) (i64.const 12)))"#,
    );
    let err = WasmPlugin::from_bytes(&reporting)
        .unwrap()
        .call_blocking("unreachable", &json!({}))
        .unwrap_err();
    assert!(
        err.ends_with("tool 'unreachable' panicked: custom panic"),
        "{err}"
    );
    let wrong = plugin_wat_with(
        2,
        ECHO_MANIFEST,
        "1",
        "",
        r#"(func (export "borril_panic_message") (result i32) (i32.const 0))"#,
    );
    let err = WasmPlugin::from_bytes(&wrong).unwrap_err();
    assert!(err.to_string().contains("borril_panic_message"), "{err}");
}

#[test]
fn the_clock_import_reads_wall_time() {
    let probe = WasmPlugin::from_file(PROBE).unwrap();
    let now = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64
    };
    let before = now();
    let seen = probe
        .call_blocking("now", &json!({}))
        .unwrap()
        .as_i64()
        .unwrap();
    let after = now();
    assert!(
        before <= seen && seen <= after,
        "{before} <= {seen} <= {after}"
    );
}

#[derive(Clone, Default)]
struct Capture(Arc<std::sync::Mutex<Vec<(tracing::Level, String)>>>);

struct Fields(String);

impl tracing::field::Visit for Fields {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        use std::fmt::Write;
        let _ = write!(self.0, "{}={value:?} ", field.name());
    }
}

impl tracing::Subscriber for Capture {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut fields = Fields(String::new());
        event.record(&mut fields);
        self.0
            .lock()
            .unwrap()
            .push((*event.metadata().level(), fields.0));
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

impl Capture {
    fn lines(&self) -> Vec<(tracing::Level, String)> {
        self.0.lock().unwrap().clone()
    }
}

#[test]
fn log_lines_reach_tracing_within_limits() {
    let capture = Capture::default();
    let probe = WasmPlugin::from_file(PROBE).unwrap();
    tracing::subscriber::with_default(capture.clone(), || {
        for (level, times) in [("error", 1), ("warn", 1), ("debug", 2)] {
            let wrote = probe
                .call_blocking(
                    "log",
                    &json!({"text": format!("hello\n{level}"), "level": level, "times": times}),
                )
                .unwrap();
            assert_eq!(wrote, times);
        }
        let long = "x".repeat(5000);
        probe
            .call_blocking("log", &json!({"text": long, "level": "info", "times": 1}))
            .unwrap();
    });
    let lines = capture.lines();
    assert_eq!(lines.len(), 5, "{lines:?}");
    assert_eq!(lines[0].0, tracing::Level::ERROR);
    assert!(
        lines[0].1.contains("message=hello error 0"),
        "{:?}",
        lines[0]
    );
    assert!(
        lines[0].1.contains("plugin=\"probe\"") && lines[0].1.contains("tool=\"log\""),
        "{:?}",
        lines[0]
    );
    assert_eq!(lines[1].0, tracing::Level::WARN);
    assert_eq!(lines[2].0, tracing::Level::DEBUG);
    assert!(
        lines[3].1.contains("message=hello debug 1"),
        "{:?}",
        lines[3]
    );
    assert_eq!(lines[4].0, tracing::Level::INFO);
    assert!(
        lines[4].1.len() < 1200 && lines[4].1.contains("xxx..."),
        "{}",
        lines[4].1.len()
    );

    let capture = Capture::default();
    let probe = WasmPlugin::from_file(PROBE).unwrap();
    let started = Instant::now();
    tracing::subscriber::with_default(capture.clone(), || {
        assert_eq!(
            probe
                .call_blocking(
                    "log",
                    &json!({"text": "spam", "level": "info", "times": 150})
                )
                .unwrap(),
            150
        );
        probe
            .call_blocking(
                "log",
                &json!({"text": "more", "level": "info", "times": 10}),
            )
            .unwrap();
    });
    let lines = capture.lines();
    let written = lines
        .iter()
        .filter(|(_, l)| l.contains("message=spam") || l.contains("message=more"))
        .count();
    assert!(written <= 100, "{written}");
    assert_eq!(
        lines
            .iter()
            .filter(|(_, l)| l.contains("message=spam"))
            .count(),
        100,
        "a call writes at most 100 lines"
    );
    let dropped: Vec<_> = lines
        .iter()
        .filter(|(_, l)| l.contains("dropped="))
        .collect();
    assert!(
        dropped
            .iter()
            .any(|(level, l)| *level == tracing::Level::WARN && l.contains("dropped=50")),
        "{dropped:?}"
    );
    if started.elapsed() < Duration::from_secs(1) {
        assert!(
            dropped.iter().any(|(_, l)| l.contains("dropped=10")),
            "the plugin's per-second budget is spent: {dropped:?}"
        );
    }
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
fn only_regular_module_files_are_read() {
    let started = Instant::now();
    let err = WasmPlugin::from_file("/dev/zero").unwrap_err();
    assert!(err.to_string().contains("not a regular file"), "{err}");

    let dir = std::env::temp_dir().join(format!("borril-wasm-fifo-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let fifo = dir.join("module.wasm");
    let _ = std::fs::remove_file(&fifo);
    let made = std::process::Command::new("mkfifo").arg(&fifo).status();
    if made.is_ok_and(|status| status.success()) {
        let err = WasmPlugin::from_file(&fifo).unwrap_err();
        assert!(err.to_string().contains("not a regular file"), "{err}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(started.elapsed() < Duration::from_secs(5));

    assert!(WasmPlugin::from_file(FIXTURE).is_ok());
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

#[tokio::test]
async fn a_panic_message_is_the_tool_error_the_model_sees() {
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            calls_turn(&[(
                "p".into(),
                "panic",
                json!({"message": "unit table is missing furlongs"}),
            )]),
            done_turn(),
        ],
    ));
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .plugin(WasmPlugin::from_file(PROBE).unwrap())
        .agent(AgentDef::new("a").model("mock/demo-1").plugin("probe"))
        .build()
        .await
        .unwrap();
    let reply = rt.session("a", "u").run("go").await.unwrap();
    assert_eq!(reply.text, "done");
    let (content, is_error) = result(&provider.seen_requests(), "p");
    assert!(is_error);
    let text = content.to_string();
    assert!(
        text.contains("panicked: unit table is missing furlongs (at ")
            && text.contains("src/lib.rs:"),
        "{text}"
    );
    rt.shutdown().await;
}

fn version_module(tag: &str) -> Vec<u8> {
    let manifest = r#"{"name":"ver","tools":[{"name":"which"}]}"#;
    let reply = format!(r#"{{"ok":"{tag}"}}"#);
    wat::parse_str(format!(
        r#"(module
  (memory (export "memory") 1)
  (data (i32.const 16) "{}")
  (data (i32.const 2048) "{}")
  (func (export "borril_abi_version") (result i32) (i32.const 1))
  (func (export "borril_alloc") (param i32) (result i32) (i32.const 4096))
  (func (export "borril_free") (param i32 i32))
  (func (export "borril_manifest") (result i64) (i64.or (i64.shl (i64.const 16) (i64.const 32)) (i64.const {})))
  (func (export "borril_call") (param i32 i32 i32 i32) (result i64) (i64.or (i64.shl (i64.const 2048) (i64.const 32)) (i64.const {}))))"#,
        manifest.replace('"', "\\\""),
        reply.replace('"', "\\\""),
        manifest.len(),
        reply.len(),
    ))
    .unwrap()
}

#[derive(Default)]
struct Gate {
    streams: std::sync::atomic::AtomicUsize,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

struct Gated {
    inner: Arc<ScriptedProvider>,
    gate: Arc<Gate>,
    pause_on: usize,
}

struct GatedSession {
    inner: Box<dyn borril_providers::ProviderSession>,
    gate: Arc<Gate>,
    pause_on: usize,
}

#[async_trait::async_trait]
impl borril_providers::ModelProvider for Gated {
    fn id(&self) -> &str {
        "mock"
    }

    fn capabilities(&self, model: &str) -> borril_providers::ProviderCapabilities {
        self.inner.capabilities(model)
    }

    async fn open_session(
        &self,
        config: borril_providers::SessionConfig,
    ) -> Result<Box<dyn borril_providers::ProviderSession>, borril_providers::ProviderError> {
        Ok(Box::new(GatedSession {
            inner: self.inner.open_session(config).await?,
            gate: self.gate.clone(),
            pause_on: self.pause_on,
        }))
    }
}

#[async_trait::async_trait]
impl borril_providers::ProviderSession for GatedSession {
    async fn stream(
        &mut self,
        request: ProjectedRequest,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<borril_providers::ProviderEventStream, borril_providers::ProviderError> {
        let seen = self
            .gate
            .streams
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if seen + 1 == self.pause_on {
            self.gate.entered.notify_one();
            self.gate.release.notified().await;
        }
        self.inner.stream(request, cancel).await
    }

    async fn reset_continuation(&mut self, reason: &str) {
        self.inner.reset_continuation(reason).await;
    }
}

#[tokio::test]
async fn a_new_plugin_version_leaves_running_turns_and_loaded_instances_alone() {
    let which = |id: &str| calls_turn(&[(id.into(), "which", json!({}))]);
    let scripted = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            which("w1"),
            which("w2"),
            done_turn(),
            which("w3"),
            done_turn(),
            which("w4"),
            done_turn(),
        ],
    ));
    let gate = Arc::new(Gate::default());
    let provider = Arc::new(Gated {
        inner: scripted.clone(),
        gate: gate.clone(),
        pause_on: 2,
    });
    let rt = BorrilRuntime::builder()
        .provider(provider)
        .plugin(WasmPlugin::from_bytes(&version_module("v1")).unwrap())
        .agent(AgentDef::new("a").model("mock/demo-1").plugin("ver"))
        .build()
        .await
        .unwrap();
    let running = {
        let rt = rt.clone();
        tokio::spawn(async move { rt.session("a", "u1").run("go").await })
    };
    gate.entered.notified().await;
    rt.replace_plugin(WasmPlugin::from_bytes(&version_module("v2")).unwrap())
        .await
        .unwrap();
    let spec = AgentDef::new("a")
        .model("mock/demo-1")
        .plugin("ver")
        .into_template_spec(&std::collections::HashMap::new(), None)
        .unwrap();
    rt.register_template_with_plugins(spec, &["ver".into()], Default::default())
        .await
        .unwrap();
    gate.release.notify_one();
    assert_eq!(running.await.unwrap().unwrap().text, "done");
    assert_eq!(rt.session("a", "u2").run("go").await.unwrap().text, "done");
    assert_eq!(
        rt.session("a", "u1").run("again").await.unwrap().text,
        "done"
    );
    let requests = scripted.seen_requests();
    let seen = |id: &str| as_json(&result(&requests, id).0);
    assert_eq!(seen("w1"), json!("v1"));
    assert_eq!(
        seen("w2"),
        json!("v1"),
        "the running turn keeps its version"
    );
    assert_eq!(
        seen("w3"),
        json!("v2"),
        "a new instance of the re-registered template"
    );
    assert_eq!(
        seen("w4"),
        json!("v1"),
        "a loaded instance keeps its snapshot"
    );
    rt.shutdown().await;
}
