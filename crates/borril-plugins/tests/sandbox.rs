use borril_kernel::{ProjectedBlock, ProjectedRequest, StopReason, TokenUsage, TrustLevel};
use borril_plugins::SandboxPlugin;
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::prelude::*;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("borril-sandbox-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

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
    sandbox: SandboxPlugin,
    key: &str,
    turns: Vec<Vec<(&str, &str, Value)>>,
) -> Vec<ProjectedRequest> {
    let mut script = Vec::new();
    for calls in &turns {
        script.push(calls_turn(calls));
    }
    script.push(done_turn());
    let provider = Arc::new(ScriptedProvider::new("mock", script));
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .tool_timeout(Duration::from_secs(20))
        .plugin(sandbox)
        .agent(
            AgentDef::new("coder")
                .model("mock/demo-1")
                .plugin("sandbox"),
        )
        .build()
        .await
        .expect("runtime builds");
    rt.session("coder", key)
        .run("work")
        .await
        .expect("turn runs");
    rt.shutdown().await;
    provider.seen_requests()
}

#[tokio::test]
async fn file_tools_work_inside_the_workspace() {
    let root = TempRoot::new();
    let sandbox = SandboxPlugin::new(root.path());
    let workspace = sandbox.workspace_dir(&InstanceId::new("coder", "u/../../1"));
    let requests = run_turns(
        sandbox,
        "u/../../1",
        vec![
            vec![(
                "w",
                "write_file",
                json!({"path": "src/notes.txt", "content": "one\ntwo\nthree\ntwo\n"}),
            )],
            vec![
                (
                    "r",
                    "read_file",
                    json!({"path": "/workspace/src/notes.txt", "offset": 2, "limit": 2}),
                ),
                ("l", "list_files", json!({"recursive": true})),
            ],
            vec![(
                "e_many",
                "edit_file",
                json!({"path": "src/notes.txt", "old_string": "two", "new_string": "2"}),
            )],
            vec![(
                "e_one",
                "edit_file",
                json!({"path": "src/notes.txt", "old_string": "three", "new_string": "3"}),
            )],
        ],
    )
    .await;

    assert!(!result(&requests, "w").1);
    let (read, is_error) = result(&requests, "r");
    assert!(!is_error, "{read}");
    assert_eq!(read["content"], "two\nthree\n");
    assert_eq!(read["total_lines"], 4);
    assert_eq!(read["next_offset"], 4);
    let (listed, _) = result(&requests, "l");
    assert_eq!(listed["entries"], json!(["src/", "src/notes.txt"]));
    let (many, is_error) = result(&requests, "e_many");
    assert!(is_error);
    assert!(many.to_string().contains("2 times"), "{many}");
    assert!(!result(&requests, "e_one").1);

    assert!(workspace.starts_with(root.path()));
    assert_eq!(
        std::fs::read_to_string(workspace.join("src/notes.txt")).unwrap(),
        "one\ntwo\n3\ntwo\n"
    );

    let tools = &requests[0].layer1_direct_tools;
    let bash = tools.iter().find(|t| t.name == "bash").unwrap();
    assert_eq!(bash.trust, TrustLevel::Trusted);
    assert!(
        requests[0]
            .layer1_persona
            .contains("<plugin name=\"sandbox\">")
    );
}

#[tokio::test]
async fn file_tools_refuse_paths_and_symlinks_that_escape() {
    let root = TempRoot::new();
    let outside = root.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("secret.txt"), "SECRET").unwrap();
    let sandbox = SandboxPlugin::new(root.path().join("workspaces"));
    let workspace = sandbox.workspace_dir(&InstanceId::new("coder", "u"));
    std::fs::create_dir_all(&workspace).unwrap();
    std::os::unix::fs::symlink(outside.join("secret.txt"), workspace.join("link.txt")).unwrap();
    std::os::unix::fs::symlink(&outside, workspace.join("linkdir")).unwrap();

    let requests = run_turns(
        sandbox,
        "u",
        vec![vec![
            (
                "dotdot",
                "read_file",
                json!({"path": "../outside/secret.txt"}),
            ),
            (
                "absolute",
                "read_file",
                json!({"path": outside.join("secret.txt")}),
            ),
            ("link", "read_file", json!({"path": "link.txt"})),
            (
                "linkdir",
                "write_file",
                json!({"path": "linkdir/planted.txt", "content": "x"}),
            ),
            ("listdir", "list_files", json!({"path": "linkdir"})),
        ]],
    )
    .await;

    for id in ["dotdot", "absolute", "link", "linkdir", "listdir"] {
        let (content, is_error) = result(&requests, id);
        assert!(is_error, "{id} escaped: {content}");
        assert!(!content.to_string().contains("SECRET"), "{id}: {content}");
    }
    assert!(!outside.join("planted.txt").exists());
}

fn bwrap_works() -> bool {
    std::process::Command::new("bwrap")
        .args(["--unshare-all", "--ro-bind", "/", "/", "true"])
        .status()
        .is_ok_and(|s| s.success())
}

#[tokio::test]
async fn bash_runs_isolated_in_the_workspace() {
    if !bwrap_works() {
        eprintln!("skipping: bwrap cannot create namespaces here");
        return;
    }
    let root = TempRoot::new();
    let sandbox = SandboxPlugin::new(root.path()).max_output_bytes(1024);
    let workspace = sandbox.workspace_dir(&InstanceId::new("coder", "u"));
    let host_file = root.path().join("host.txt");
    let requests = run_turns(
        sandbox,
        "u",
        vec![
            vec![("write", "write_file", json!({"path": "hello.sh", "content": "echo hello from $(pwd)\nexit 3\n"}))],
            vec![("run", "bash", json!({"command": "echo err >&2; bash hello.sh"}))],
            vec![("net", "bash", json!({"command": "exec 3<>/dev/tcp/1.1.1.1/80 && echo connected"}))],
            vec![(
                "escape",
                "bash",
                json!({"command": format!("touch /usr/evil; echo hi > {}; touch /evil; echo made > made.txt", host_file.display())}),
            )],
            vec![("env", "bash", json!({"command": "env | sort; id -u"}))],
            vec![("big", "bash", json!({"command": "yes | head -c 100000"}))],
        ],
    )
    .await;

    let (run, is_error) = result(&requests, "run");
    assert!(!is_error, "{run}");
    assert_eq!(run["exit_code"], 3);
    let output = run["output"].as_str().unwrap();
    assert!(output.contains("hello from /workspace"), "{output}");
    assert!(output.contains("err"), "{output}");

    let (net, _) = result(&requests, "net");
    assert_ne!(net["exit_code"], 0, "{net}");
    assert!(!net["output"].as_str().unwrap().contains("connected"));

    let (escape, _) = result(&requests, "escape");
    let output = escape["output"].as_str().unwrap();
    assert!(output.contains("Read-only file system"), "{output}");
    assert!(!host_file.exists());
    assert!(!Path::new("/usr/evil").exists());
    assert!(!Path::new("/evil").exists());
    assert_eq!(
        std::fs::read_to_string(workspace.join("made.txt")).unwrap(),
        "made\n"
    );

    let (env, _) = result(&requests, "env");
    let output = env["output"].as_str().unwrap();
    assert!(!output.contains("CARGO"), "{output}");
    assert!(output.contains("HOME=/workspace"), "{output}");

    let (big, _) = result(&requests, "big");
    let output = big["output"].as_str().unwrap();
    assert!(output.contains("[output truncated:"), "{output}");
    assert!(output.len() < 1200);
}

#[tokio::test]
async fn bash_stops_commands_that_time_out() {
    if !bwrap_works() {
        eprintln!("skipping: bwrap cannot create namespaces here");
        return;
    }
    let root = TempRoot::new();
    let started = Instant::now();
    let requests = run_turns(
        SandboxPlugin::new(root.path()).timeout(Duration::from_secs(2)),
        "u",
        vec![vec![(
            "slow",
            "bash",
            json!({"command": "echo started; sleep 30", "timeout_secs": 60}),
        )]],
    )
    .await;
    assert!(started.elapsed() < Duration::from_secs(15));
    let (slow, _) = result(&requests, "slow");
    assert_eq!(slow["timed_out"], true, "{slow}");
    let output = slow["output"].as_str().unwrap();
    assert!(output.contains("started"), "{output}");
    assert!(output.contains("stopped after 2 seconds"), "{output}");
}

#[tokio::test]
async fn bash_fails_clearly_without_bubblewrap() {
    let root = TempRoot::new();
    let requests = run_turns(
        SandboxPlugin::new(root.path()).bwrap_path(root.path().join("no-such-bwrap")),
        "u",
        vec![vec![(
            "run",
            "bash",
            json!({"command": "echo unsandboxed"}),
        )]],
    )
    .await;
    let (run, is_error) = result(&requests, "run");
    assert!(is_error);
    let text = run.to_string();
    assert!(text.contains("bubblewrap was not found"), "{text}");
    assert!(text.contains("apt install bubblewrap"), "{text}");
    assert!(!text.contains("unsandboxed\\n"), "{text}");
}

#[tokio::test]
async fn bash_reports_a_bubblewrap_that_cannot_sandbox() {
    let root = TempRoot::new();
    let fake = root.path().join("bwrap");
    std::fs::write(
        &fake,
        "#!/bin/sh\necho 'bwrap: No permissions to create new namespace' >&2\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let requests = run_turns(
        SandboxPlugin::new(root.path().join("ws")).bwrap_path(&fake),
        "u",
        vec![vec![("run", "bash", json!({"command": "echo hi"}))]],
    )
    .await;
    let (run, is_error) = result(&requests, "run");
    assert!(is_error);
    let text = run.to_string();
    assert!(text.contains("could not create a sandbox"), "{text}");
    assert!(
        text.contains("No permissions to create new namespace"),
        "{text}"
    );
    assert!(text.contains("unprivileged_userns"), "{text}");
}

#[tokio::test]
async fn bash_results_are_untrusted_when_the_network_is_on() {
    let root = TempRoot::new();
    let provider = Arc::new(ScriptedProvider::new("mock", vec![done_turn()]));
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .plugin(SandboxPlugin::new(root.path()).network(true))
        .agent(
            AgentDef::new("coder")
                .model("mock/demo-1")
                .plugin("sandbox"),
        )
        .build()
        .await
        .unwrap();
    rt.session("coder", "u").run("hi").await.unwrap();
    let request = &provider.seen_requests()[0];
    let bash = request
        .layer1_direct_tools
        .iter()
        .find(|t| t.name == "bash")
        .unwrap();
    assert_eq!(bash.trust, TrustLevel::UntrustedExternal);
    assert!(request.layer1_persona.contains("can use the network"));
    rt.shutdown().await;
}
