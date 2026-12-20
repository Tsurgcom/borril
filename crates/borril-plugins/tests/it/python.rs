use borril_kernel::{ProjectedBlock, ProjectedRequest, StopReason, TokenUsage, TrustLevel};
use borril_plugins::{PythonLimits, PythonPlugin};
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::prelude::*;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn calls_turn(calls: &[(&str, &str, Value)]) -> Vec<ProviderEvent> {
    let mut events: Vec<ProviderEvent> = calls
        .iter()
        .enumerate()
        .map(
            |(index, (call_id, name, args))| ProviderEvent::ToolCallReady {
                index,
                call_id: (*call_id).into(),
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

async fn run_turns(
    limits: PythonLimits,
    turns: Vec<Vec<(&str, &str, Value)>>,
) -> Vec<ProjectedRequest> {
    run_turns_timed(limits, turns).await.0
}

async fn run_turns_timed(
    limits: PythonLimits,
    turns: Vec<Vec<(&str, &str, Value)>>,
) -> (Vec<ProjectedRequest>, Duration) {
    let mut script = Vec::new();
    for calls in &turns {
        script.push(calls_turn(calls));
    }
    script.push(done_turn());
    let provider = Arc::new(ScriptedProvider::new("mock", script));
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .tool_timeout(Duration::from_secs(5))
        .plugin(PythonPlugin::new().limits(limits))
        .agent(
            AgentDef::new("analyst")
                .model("mock/demo-1")
                .plugin("python"),
        )
        .build()
        .await
        .expect("runtime builds");
    let started = Instant::now();
    rt.session("analyst", "u")
        .run("work")
        .await
        .expect("turn runs");
    let elapsed = started.elapsed();
    rt.shutdown().await;
    (provider.seen_requests(), elapsed)
}

#[tokio::test]
async fn runs_python_and_returns_result_and_output() {
    let requests = run_turns(
        PythonLimits::default(),
        vec![
            vec![(
                "calc",
                "python",
                json!({"code": "x = 7\nprint('start')\nx * 6"}),
            )],
            vec![(
                "stdlib",
                "python",
                json!({"code": "import math, statistics\nprint(round(math.pi, 4))\nstatistics.median([1, 9, 3])"}),
            )],
            vec![("quiet", "python", json!({"code": "value = 1 + 1"}))],
        ],
    )
    .await;

    let (calc, is_error) = result(&requests, "calc");
    assert!(!is_error, "{calc}");
    assert_eq!(calc["result"], "42");
    assert_eq!(calc["output"], "start\n");

    let (stdlib, is_error) = result(&requests, "stdlib");
    assert!(!is_error, "{stdlib}");
    assert_eq!(stdlib["result"], "3");
    assert_eq!(stdlib["output"], "3.1416\n");

    let (quiet, is_error) = result(&requests, "quiet");
    assert!(!is_error, "{quiet}");
    assert_eq!(quiet["result"], Value::Null);
    assert_eq!(quiet["output"], "");

    let python = requests[0]
        .layer1_direct_tools
        .iter()
        .find(|t| t.name == "python")
        .expect("python tool is registered");
    assert_eq!(python.trust, TrustLevel::Trusted);
    assert!(
        borril_providers::http_common::render_layer1_system(&requests[0])
            .contains("<plugin name=\"python\">")
    );
    assert!(
        borril_providers::http_common::render_layer1_system(&requests[0]).contains("no filesystem")
    );
}

#[tokio::test]
async fn calls_do_not_share_state() {
    let requests = run_turns(
        PythonLimits::default(),
        vec![
            vec![(
                "set",
                "python",
                json!({"code": "secret = 41\nprint(secret + 1)"}),
            )],
            vec![("get", "python", json!({"code": "secret"}))],
        ],
    )
    .await;

    let (set, is_error) = result(&requests, "set");
    assert!(!is_error, "{set}");
    assert_eq!(set["output"], "42\n");

    let (get, is_error) = result(&requests, "get");
    assert!(is_error, "{get}");
    assert!(get.to_string().contains("NameError"), "{get}");
}

#[tokio::test]
async fn cannot_reach_files_environment_or_network() {
    let dir = std::env::temp_dir().join(format!("borril-python-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let secret = dir.join("secret.txt");
    std::fs::write(&secret, "HOST-SECRET").unwrap();
    let created = dir.join("created.txt");
    let path = secret.display().to_string();
    let target = created.display().to_string();

    let requests = run_turns(
        PythonLimits::default(),
        vec![vec![
            (
                "read",
                "python",
                json!({"code": format!("open({path:?}).read()")}),
            ),
            (
                "write",
                "python",
                json!({"code": format!("open({target:?}, 'w').write('x')")}),
            ),
            (
                "env",
                "python",
                json!({"code": "import os\nos.getenv('PATH')"}),
            ),
            (
                "socket",
                "python",
                json!({"code": "import socket\nsocket.socket()"}),
            ),
            (
                "path",
                "python",
                json!({"code": "import pathlib\npathlib.Path('/etc/passwd').read_text()"}),
            ),
        ]],
    )
    .await;

    for id in ["read", "write", "env", "socket", "path"] {
        let (content, is_error) = result(&requests, id);
        assert!(is_error, "{id}: {content}");
        let text = content.to_string();
        assert!(!text.contains("HOST-SECRET"), "{id}: {text}");
        if id == "env" {
            let path_value = std::env::var("PATH").unwrap_or_default();
            assert!(!text.contains(&path_value), "{id}: {text}");
        }
        if id == "path" {
            assert!(!text.contains("root:"), "{id}: {text}");
        }
    }
    assert!(!created.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn enforces_parse_recursion_time_code_and_output_limits() {
    let limits = PythonLimits {
        timeout: Duration::from_millis(200),
        recursion_depth: 30,
        max_code_bytes: 512,
        max_output_bytes: 512,
        max_concurrency: 1,
        ..PythonLimits::default()
    };
    let long_code = "x = 1\n".repeat(100);
    let (requests, elapsed) = run_turns_timed(
        limits,
        vec![
            vec![(
                "sleep",
                "python",
                json!({"code": "import time\ntime.sleep(30)\n7"}),
            )],
            vec![(
                "spin",
                "python",
                json!({"code": "for i in range(1000000000):\n    pass"}),
            )],
            vec![(
                "recursion",
                "python",
                json!({"code": "def f(n):\n    return f(n + 1)\nf(0)"}),
            )],
            vec![("syntax", "python", json!({"code": "def broken(:"}))],
            vec![("output", "python", json!({"code": "print('x' * 600)"}))],
            vec![("code", "python", json!({"code": long_code}))],
        ],
    )
    .await;
    assert!(elapsed < Duration::from_secs(4), "took {elapsed:?}");

    let (sleep, is_error) = result(&requests, "sleep");
    assert!(!is_error, "{sleep}");
    assert_eq!(sleep["result"], "7");

    let (spin, is_error) = result(&requests, "spin");
    assert!(is_error, "{spin}");
    assert!(
        spin.to_string().to_lowercase().contains("time limit"),
        "{spin}"
    );

    let (recursion, is_error) = result(&requests, "recursion");
    assert!(is_error, "{recursion}");
    assert!(
        recursion
            .to_string()
            .contains("maximum recursion depth exceeded"),
        "{recursion}"
    );

    let (syntax, is_error) = result(&requests, "syntax");
    assert!(is_error, "{syntax}");
    assert!(syntax.to_string().contains("SyntaxError"), "{syntax}");

    let (output, is_error) = result(&requests, "output");
    assert!(is_error, "{output}");
    assert!(
        output.to_string().contains("output limit exceeded"),
        "{output}"
    );

    let (code, is_error) = result(&requests, "code");
    assert!(is_error, "{code}");
    assert!(code.to_string().contains("byte limit"), "{code}");
}

#[tokio::test]
async fn truncates_large_results() {
    let requests = run_turns(
        PythonLimits {
            max_output_bytes: 256,
            ..PythonLimits::default()
        },
        vec![vec![("big", "python", json!({"code": "'x' * 1000"}))]],
    )
    .await;
    let (big, is_error) = result(&requests, "big");
    assert!(!is_error, "{big}");
    let text = big["result"].as_str().expect("result is text");
    assert!(text.ends_with("... [truncated]"), "{text}");
    assert!(text.len() < 300, "{}", text.len());
}

#[tokio::test]
async fn without_a_worker_calls_run_in_process_with_no_memory_limit() {
    assert!(PythonPlugin::new().get_worker().is_none());
    let requests = run_turns(
        PythonLimits {
            max_memory_bytes: 16 << 20,
            ..PythonLimits::default()
        },
        vec![vec![(
            "big",
            "python",
            json!({"code": "len('a' * (32 * 10**6))"}),
        )]],
    )
    .await;
    let (big, is_error) = result(&requests, "big");
    assert!(!is_error, "{big}");
    assert_eq!(big["result"], "32000000");
}

#[tokio::test]
async fn invalid_limits_fail_registration() {
    let provider = Arc::new(ScriptedProvider::new("mock", vec![]));
    let result = BorrilRuntime::builder()
        .provider(provider)
        .plugin(PythonPlugin::new().limits(PythonLimits {
            timeout: Duration::from_millis(1),
            ..PythonLimits::default()
        }))
        .agent(
            AgentDef::new("analyst")
                .model("mock/demo-1")
                .plugin("python"),
        )
        .build()
        .await;
    let err = match result {
        Ok(_) => panic!("invalid limits must fail registration"),
        Err(err) => err,
    };
    assert!(err.to_string().contains("timeout"), "{err}");
}

#[tokio::test]
async fn cancels_running_code() {
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![calls_turn(&[(
            "spin",
            "python",
            json!({"code": "for i in range(1000000000):\n    pass"}),
        )])],
    ));
    let rt = BorrilRuntime::builder()
        .provider(provider)
        .tool_timeout(Duration::from_secs(5))
        .plugin(PythonPlugin::new().limits(PythonLimits {
            timeout: Duration::from_secs(1),
            ..PythonLimits::default()
        }))
        .agent(
            AgentDef::new("analyst")
                .model("mock/demo-1")
                .plugin("python"),
        )
        .build()
        .await
        .expect("runtime builds");
    let started = Instant::now();
    let session = rt.session("analyst", "u");
    let runner = session.clone();
    let run = tokio::spawn(async move { runner.run("work").await });
    tokio::time::sleep(Duration::from_millis(200)).await;
    session.cancel().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), run)
        .await
        .expect("cancelled turn finishes");
    assert!(started.elapsed() < Duration::from_secs(2));
    rt.shutdown().await;
}
