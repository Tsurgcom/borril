use borril_kernel::{ProjectedBlock, ProjectedRequest, StopReason, TokenUsage};
use borril_plugins::{PythonLimits, PythonWorker};
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::{AgentDef, BorrilRuntime, OutputHygiene, SqliteStore};
use borrild::BuiltinPlugins;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

fn flags(args: &[&str]) -> Result<BuiltinPlugins, String> {
    let mut plugins = BuiltinPlugins::new("/unused");
    let mut args = args.iter().map(|a| (*a).to_owned());
    while let Some(flag) = args.next() {
        if !plugins.apply_flag(&flag, || args.next())? {
            return Err(format!("not a builtin plugin flag: {flag}"));
        }
    }
    Ok(plugins)
}

#[test]
fn python_flags_set_limits() {
    let plugins = flags(&[
        "--python-timeout-secs",
        "2",
        "--python-max-code-bytes",
        "1024",
        "--python-max-output-bytes",
        "2048",
        "--python-max-recursion",
        "100",
        "--python-max-concurrency",
        "2",
        "--python-max-memory-mib",
        "128",
    ])
    .unwrap();
    assert_eq!(
        plugins.python_limits,
        PythonLimits {
            timeout: Duration::from_secs(2),
            recursion_depth: 100,
            max_code_bytes: 1024,
            max_output_bytes: 2048,
            max_concurrency: 2,
            max_memory_bytes: 128 << 20,
        }
    );
    assert!(
        flags(&["--python-max-memory-mib", "1"])
            .unwrap_err()
            .contains("memory")
    );
    assert!(
        flags(&["--python-timeout-secs", "0"])
            .unwrap_err()
            .contains("timeout")
    );
    assert!(
        flags(&["--python-max-recursion", "1001"])
            .unwrap_err()
            .contains("recursion")
    );
    assert!(
        flags(&["--python-timeout-secs", "soon"])
            .unwrap_err()
            .contains("whole number")
    );
    assert!(
        flags(&["--python-timeout-secs"])
            .unwrap_err()
            .contains("requires an argument")
    );
    assert!(flags(&["--python-unknown"]).is_err());
}

#[test]
fn borrild_rejects_bad_python_flags() {
    let bin = env!("CARGO_BIN_EXE_borrild");
    for args in [
        &["--python-timeout-secs", "0"][..],
        &["--python-max-concurrency", "0"][..],
        &["--python-timeout-secs", "soon"][..],
    ] {
        let out = std::process::Command::new(bin)
            .args(["--db", ":memory:"])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("timeout")
                || stderr.contains("concurrency")
                || stderr.contains("whole number"),
            "{stderr}"
        );
    }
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

#[tokio::test]
async fn builtin_python_plugin_runs_with_configured_limits() {
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![
            tool_call("calc", "python", json!({"code": "6 * 7"})),
            done(),
        ],
    ));
    let rt = BorrilRuntime::new(
        Arc::new(SqliteStore::open_in_memory().unwrap()),
        OutputHygiene::default(),
    );
    rt.register_provider(provider.clone()).await;
    let mut plugins = BuiltinPlugins::new("/unused");
    plugins.python_limits.recursion_depth = 77;
    borrild::register_builtin_plugins(&rt, &plugins)
        .await
        .unwrap();
    let names: Vec<String> = rt
        .list_plugins()
        .await
        .into_iter()
        .map(|p| p.name)
        .collect();
    assert!(names.contains(&"python".to_owned()), "{names:?}");
    let template = AgentDef::new("analyst")
        .model("scripted/demo-1")
        .into_template_spec(&Default::default(), None)
        .unwrap();
    rt.register_template_with_plugins(template, &["python".into()], Default::default())
        .await
        .unwrap();
    rt.session("analyst", "u").run("work").await.unwrap();
    rt.shutdown().await;

    let requests = provider.seen_requests();
    let result = tool_result(&requests, "calc");
    assert_eq!(result["result"], "42", "{result}");
    assert!(
        borril_providers::http_common::render_layer1_system(&requests[0])
            .contains("recurse 77 levels"),
        "{}",
        borril_providers::http_common::render_layer1_system(&requests[0])
    );
}

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "macOS does not enforce the memory limit"
)]
async fn a_worker_call_over_its_memory_limit_fails_and_the_next_call_runs() {
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![
            tool_call(
                "hog",
                "python",
                json!({"code": "x = ['a' * (10**7) for _ in range(20)]\nlen(x)"}),
            ),
            tool_call("calc", "python", json!({"code": "6 * 7"})),
            done(),
        ],
    ));
    let rt = BorrilRuntime::new(
        Arc::new(SqliteStore::open_in_memory().unwrap()),
        OutputHygiene::default(),
    );
    rt.register_provider(provider.clone()).await;
    let mut plugins = BuiltinPlugins::new("/unused");
    plugins.python_limits.max_memory_bytes = 64 << 20;
    plugins.python_worker = Some(PythonWorker::new(env!("CARGO_BIN_EXE_borrild")));
    borrild::register_builtin_plugins(&rt, &plugins)
        .await
        .unwrap();
    let template = AgentDef::new("analyst")
        .model("scripted/demo-1")
        .into_template_spec(&Default::default(), None)
        .unwrap();
    rt.register_template_with_plugins(template, &["python".into()], Default::default())
        .await
        .unwrap();
    rt.session("analyst", "u").run("work").await.unwrap();
    rt.shutdown().await;

    let requests = provider.seen_requests();
    let hog = tool_result(&requests, "hog");
    assert!(hog.to_string().to_lowercase().contains("memory"), "{hog}");
    assert_eq!(tool_result(&requests, "calc")["result"], "42");
}
