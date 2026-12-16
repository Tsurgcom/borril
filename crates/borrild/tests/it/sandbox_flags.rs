use borril_kernel::{ProjectedBlock, ProjectedRequest, StopReason, TokenUsage};
use borril_plugins::SandboxPlugin;
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::{AgentDef, BorrilRuntime, OutputHygiene, SqliteStore};
use borrild::BuiltinPlugins;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use uuid::Uuid;

fn flags(args: &[&str]) -> Result<BuiltinPlugins, String> {
    let mut plugins = BuiltinPlugins::new("/unused");
    let mut args = args.iter().map(|a| (*a).to_owned());
    while let Some(flag) = args.next() {
        if !plugins.apply_flag(&flag, || args.next())? {
            return Err(format!("not a sandbox flag: {flag}"));
        }
    }
    Ok(plugins)
}

#[test]
fn sandbox_flags_set_limits_quota_and_expiry() {
    let plugins = flags(&[
        "--sandbox-cpu-secs",
        "3",
        "--sandbox-memory-mib",
        "128",
        "--sandbox-max-procs",
        "50",
        "--sandbox-max-file-mib",
        "2",
        "--sandbox-max-open-files",
        "200",
        "--sandbox-quota-mib",
        "1",
        "--sandbox-expire-days",
        "2",
        "--sandbox-cgroup",
        "/sys/fs/cgroup/borril",
        "--sandbox-bwrap",
        "/opt/bwrap",
        "--sandbox-network",
    ])
    .unwrap();
    let limits = plugins.sandbox_limits;
    assert_eq!(limits.cpu_time, Some(Duration::from_secs(3)));
    assert_eq!(limits.memory, Some(128 << 20));
    assert_eq!(limits.processes, Some(50));
    assert_eq!(limits.file_size, Some(2 << 20));
    assert_eq!(limits.open_files, Some(200));
    assert_eq!(plugins.sandbox_quota, Some(1 << 20));
    assert_eq!(
        plugins.sandbox_expiry,
        Some(Duration::from_secs(2 * 24 * 60 * 60))
    );
    assert_eq!(
        plugins.sandbox_cgroup.as_deref(),
        Some(Path::new("/sys/fs/cgroup/borril"))
    );
    assert_eq!(plugins.sandbox_bwrap, PathBuf::from("/opt/bwrap"));
    assert!(plugins.sandbox_network);

    let unlimited = flags(&[
        "--sandbox-cpu-secs",
        "0",
        "--sandbox-quota-mib",
        "0",
        "--sandbox-expire-days",
        "0",
    ])
    .unwrap();
    assert_eq!(unlimited.sandbox_limits.cpu_time, None);
    assert_eq!(unlimited.sandbox_quota, None);
    assert_eq!(unlimited.sandbox_expiry, None);

    assert!(
        flags(&["--sandbox-memory-mib", "lots"])
            .unwrap_err()
            .contains("whole number")
    );
    assert!(
        flags(&["--sandbox-cpu-secs"])
            .unwrap_err()
            .contains("requires an argument")
    );
    assert!(
        flags(&["--sandbox-max-procs", "99999999999"])
            .unwrap_err()
            .contains("too large")
    );
    assert!(flags(&["--sandbox-everything"]).is_err());
}

#[test]
fn borrild_rejects_bad_sandbox_flags() {
    let bin = env!("CARGO_BIN_EXE_borrild");
    for args in [
        &["--sandbox-cpu-secs", "soon"][..],
        &["--sandbox-unknown"][..],
    ] {
        let out = std::process::Command::new(bin)
            .args(["--db", ":memory:"])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("whole number") || stderr.contains("unknown argument"),
            "{stderr}"
        );
    }
}

#[test]
fn borrild_refuses_read_only_paths_the_sandbox_cannot_mount() {
    let bin = env!("CARGO_BIN_EXE_borrild");
    let root = std::env::temp_dir().join(format!("borril-ro-{}", Uuid::new_v4()));
    let workspaces = root.join("workspaces");
    for (path, problem) in [
        ("relative/dir", "must be absolute"),
        ("/tmp", "hide the sandbox's own files"),
        (root.to_str().unwrap(), "overlaps the workspace root"),
    ] {
        let out = std::process::Command::new(bin)
            .args(["--stdio", "--db", ":memory:", "--sandbox-root"])
            .arg(&workspaces)
            .args(["--sandbox-read-only", path])
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert!(!out.status.success(), "{path}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(problem), "{path}: {stderr}");
    }
    let _ = std::fs::remove_dir_all(&root);
}

fn bwrap_works() -> bool {
    std::process::Command::new("bwrap")
        .args(["--unshare-all", "--ro-bind", "/", "/", "true"])
        .status()
        .is_ok_and(|s| s.success())
}

fn tool_call(call_id: &str, name: &str, args: Value) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::ToolCallReady {
            index: 0,
            call_id: call_id.into(),
            name: name.into(),
            args,
        },
        ProviderEvent::Completed {
            stop_reason: StopReason::ToolUse,
            usage: TokenUsage::default(),
        },
    ]
}

fn done() -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::TextDelta("done".into()),
        ProviderEvent::Completed {
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
        },
    ]
}

fn tool_result(requests: &[ProjectedRequest], id: &str) -> Value {
    requests
        .iter()
        .flat_map(|r| r.layer3_messages.iter())
        .flat_map(|m| m.blocks.iter())
        .find_map(|b| match b {
            ProjectedBlock::ToolResult {
                call_id, content, ..
            } if call_id == id => Some(content.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no tool result for {id}"))
}

async fn runtime(provider: Arc<ScriptedProvider>) -> BorrilRuntime {
    let rt = BorrilRuntime::new(
        Arc::new(SqliteStore::open_in_memory().unwrap()),
        OutputHygiene::default(),
    );
    rt.register_provider(provider).await;
    rt
}

#[tokio::test]
async fn limits_from_flags_reach_sandboxed_commands() {
    if !bwrap_works() {
        eprintln!("skipping: bwrap cannot create namespaces here");
        return;
    }
    let root = std::env::temp_dir().join(format!("borrild-limits-{}", Uuid::new_v4().simple()));
    let mut plugins = flags(&[
        "--sandbox-cpu-secs",
        "3",
        "--sandbox-memory-mib",
        "128",
        "--sandbox-max-procs",
        "50",
        "--sandbox-max-file-mib",
        "2",
        "--sandbox-max-open-files",
        "200",
        "--sandbox-quota-mib",
        "1",
    ])
    .unwrap();
    plugins.sandbox_root = root.clone();
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![
            tool_call(
                "limits",
                "bash",
                json!({"command": "ulimit -St; ulimit -d; ulimit -u; ulimit -f; ulimit -n"}),
            ),
            tool_call(
                "fill",
                "bash",
                json!({"command": "head -c 1500000 /dev/urandom > fill.bin"}),
            ),
            done(),
        ],
    ));
    let rt = runtime(provider.clone()).await;
    borrild::register_builtin_plugins(&rt, &plugins)
        .await
        .unwrap();
    let names: Vec<String> = rt
        .list_plugins()
        .await
        .into_iter()
        .map(|p| p.name)
        .collect();
    assert!(names.contains(&"sandbox".to_owned()), "{names:?}");
    assert!(!names.contains(&"sandbox-net".to_owned()), "{names:?}");
    let template = AgentDef::new("coder")
        .model("scripted/demo-1")
        .into_template_spec(&Default::default(), None)
        .unwrap();
    rt.register_template_with_plugins(template, &["sandbox".into()], Default::default())
        .await
        .unwrap();
    rt.session("coder", "u").run("work").await.unwrap();
    rt.shutdown().await;

    let requests = provider.seen_requests();
    let limits = tool_result(&requests, "limits");
    let lines: Vec<&str> = limits["output"].as_str().unwrap().lines().collect();
    assert_eq!(lines, ["3", "131072", "50", "2048", "200"], "{limits}");
    let fill = tool_result(&requests, "fill");
    assert_eq!(fill["workspace"]["over_quota"], true, "{fill}");
    assert!(
        borril_providers::http_common::render_layer1_system(&requests[0])
            .contains("at most 3 seconds of CPU time per process, 128 MiB of memory")
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn borrild_sweeps_expired_workspaces_until_shutdown() {
    let root = std::env::temp_dir().join(format!("borrild-sweep-{}", Uuid::new_v4().simple()));
    let sandbox = SandboxPlugin::new(&root);
    let stale = sandbox.workspace_dir(&borril_kernel::InstanceId::new("coder", "old"));
    std::fs::create_dir_all(&stale).unwrap();
    let held_id = borril_kernel::InstanceId::new("coder", "busy");
    let held = sandbox.lease_workspace(&held_id).unwrap();

    let mut plugins = BuiltinPlugins::new(&root);
    plugins.sandbox_expiry = Some(Duration::ZERO);
    plugins.sandbox_sweep_every = Duration::from_millis(20);
    let rt = runtime(Arc::new(ScriptedProvider::new("scripted", vec![]))).await;
    borrild::register_builtin_plugins(&rt, &plugins)
        .await
        .unwrap();
    let started = Instant::now();
    while stale.exists() {
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the sweep never ran"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(held.path().exists(), "a held workspace was swept");

    rt.shutdown().await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    std::fs::create_dir_all(&stale).unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(stale.exists(), "the sweep kept running after shutdown");
    drop(held);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn the_coding_plugin_is_registered_only_with_a_project_root() {
    let without = BorrilRuntime::builder().build().await.unwrap();
    borrild::register_builtin_plugins(&without, &flags(&["--no-sandbox"]).unwrap())
        .await
        .unwrap();
    let names: Vec<String> = without
        .list_plugins()
        .await
        .into_iter()
        .map(|p| p.name)
        .collect();
    assert!(!names.iter().any(|n| n == "coding"), "{names:?}");
    without.shutdown().await;

    let root = std::env::temp_dir();
    let plugins = flags(&[
        "--no-sandbox",
        "--coding-root",
        root.to_str().unwrap(),
        "--coding-sandbox",
    ])
    .unwrap();
    assert!(plugins.coding_sandbox);
    let with = BorrilRuntime::builder().build().await.unwrap();
    borrild::register_builtin_plugins(&with, &plugins)
        .await
        .unwrap();
    let coding = with
        .list_plugins()
        .await
        .into_iter()
        .find(|p| p.name == "coding")
        .expect("coding is registered");
    assert!(
        coding.tools.iter().any(|t| t == "bash"),
        "{:?}",
        coding.tools
    );
    with.shutdown().await;
    assert!(flags(&["--coding-root", "/nonexistent/project"]).is_err());
}

#[tokio::test]
async fn checkpoint_flags_set_the_limits_and_can_turn_checkpoints_off() {
    let base = std::env::temp_dir().join(format!("borril-cpflags-{}", uuid::Uuid::new_v4()));
    let project = base.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let store = base.join("store");
    let plugins = flags(&[
        "--no-sandbox",
        "--coding-root",
        project.to_str().unwrap(),
        "--coding-checkpoints",
        store.to_str().unwrap(),
        "--coding-checkpoint-turns",
        "7",
        "--coding-checkpoint-max-mib",
        "64",
        "--coding-checkpoint-file-mib",
        "2",
    ])
    .unwrap();
    assert_eq!(plugins.coding_checkpoint_turns, Some(7));
    assert_eq!(plugins.coding_checkpoint_bytes, Some(64 << 20));
    assert_eq!(plugins.coding_checkpoint_file_bytes, Some(2 << 20));
    assert!(flags(&["--coding-checkpoint-turns", "0"]).is_err());

    let mut off = plugins.clone();
    off.coding_checkpoints_off = true;
    for (plugins, kept) in [(plugins, true), (off, false)] {
        let rt = BorrilRuntime::builder().build().await.unwrap();
        borrild::register_builtin_plugins(&rt, &plugins)
            .await
            .unwrap();
        let coding = rt
            .list_plugins()
            .await
            .into_iter()
            .find(|p| p.name == "coding")
            .unwrap();
        assert_eq!(coding.hooks, kept);
        rt.shutdown().await;
    }
    assert!(
        flags(&["--no-coding-checkpoints"])
            .unwrap()
            .coding_checkpoints_off
    );
    let parsed = borrild::launch::DaemonOptions::parse(
        ["--no-coding-checkpoints", "--no-coding-instructions"]
            .iter()
            .map(|s| s.to_string()),
    )
    .unwrap()
    .unwrap();
    assert!(parsed.builtin_plugins.coding_checkpoints_off);
    assert!(parsed.builtin_plugins.coding_instructions_off);
    let _ = std::fs::remove_dir_all(&base);
}
