use borril_kernel::{ProjectedBlock, ProjectedRequest, StopReason, TokenUsage, TrustLevel};
use borril_plugins::{SandboxLimits, SandboxPlugin, SweepReport};
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::prelude::*;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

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
            } if call_id == id => Some((borril_kernel::unmark_untrusted(content), *is_error)),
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
    let read_file = tools.iter().find(|t| t.name == "read_file").unwrap();
    assert_eq!(read_file.trust, TrustLevel::UntrustedExternal);
    assert!(
        borril_providers::http_common::render_layer1_system(&requests[0])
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

#[tokio::test]
async fn one_sessions_tools_cannot_reach_anothers_workspace() {
    let root = TempRoot::new();
    let shared = || SandboxPlugin::new(root.path().join("workspaces"));
    run_turns(
        shared(),
        "ada",
        vec![vec![(
            "w",
            "write_file",
            json!({"path": "diary.txt", "content": "ADAS SECRET"}),
        )]],
    )
    .await;
    let theirs = shared()
        .workspace_dir(&InstanceId::new("coder", "ada"))
        .join("diary.txt");
    assert_eq!(std::fs::read_to_string(&theirs).unwrap(), "ADAS SECRET");
    let sibling = format!(
        "../{}/diary.txt",
        theirs
            .parent()
            .and_then(|dir| dir.file_name())
            .unwrap()
            .display()
    );

    let mut turns = vec![vec![
        ("absolute", "read_file", json!({"path": theirs})),
        ("sibling", "read_file", json!({"path": sibling})),
        ("own", "list_files", json!({"recursive": true})),
        (
            "overwrite",
            "write_file",
            json!({"path": sibling, "content": "x"}),
        ),
    ]];
    let bash = bwrap_works();
    if bash {
        turns.push(vec![(
            "bash",
            "bash",
            json!({"command": format!("cat {} {sibling}; echo x > {}", theirs.display(), theirs.display())}),
        )]);
    }
    let requests = run_turns(shared(), "bob", turns).await;

    for id in ["absolute", "sibling", "overwrite"] {
        assert!(result(&requests, id).1, "{id} reached ada's workspace");
    }
    assert_eq!(result(&requests, "own").0["entries"], json!([]));
    if bash {
        let (output, _) = result(&requests, "bash");
        assert!(!output.to_string().contains("ADAS SECRET"), "{output}");
    }
    assert_eq!(std::fs::read_to_string(&theirs).unwrap(), "ADAS SECRET");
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
async fn bash_reads_a_read_only_path_under_tmp() {
    if !bwrap_works() {
        eprintln!("skipping: bwrap cannot create namespaces here");
        return;
    }
    let root = TempRoot::new();
    let project = TempRoot::new();
    assert!(
        project.path().starts_with("/tmp"),
        "{}",
        project.path().display()
    );
    std::fs::write(project.path().join("README"), "from the host\n").unwrap();
    let sandbox = SandboxPlugin::new(root.path()).read_only_path(project.path());
    let command = format!(
        "cat {dir}/README; touch {dir}/new 2>&1; echo scratch > /tmp/s && cat /tmp/s",
        dir = project.path().display()
    );
    let requests = run_turns(
        sandbox,
        "u",
        vec![vec![("read", "bash", json!({ "command": command }))]],
    )
    .await;

    let (read, is_error) = result(&requests, "read");
    assert!(!is_error, "{read}");
    let output = read["output"].as_str().unwrap();
    assert!(output.contains("from the host"), "{output}");
    assert!(output.contains("Read-only file system"), "{output}");
    assert!(output.contains("scratch"), "{output}");
    assert!(!project.path().join("new").exists());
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

#[cfg(not(target_os = "linux"))]
#[tokio::test]
async fn bash_refuses_to_run_outside_linux() {
    let root = TempRoot::new();
    let requests = run_turns(
        SandboxPlugin::new(root.path()),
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
    assert!(text.contains("runs only on Linux"), "{text}");
    assert!(text.contains("never run unsandboxed"), "{text}");
    assert!(!text.contains("unsandboxed\\n"), "{text}");
}

#[cfg(target_os = "linux")]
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

#[cfg(target_os = "linux")]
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
    assert!(
        borril_providers::http_common::render_layer1_system(request)
            .contains("can use the network")
    );
    rt.shutdown().await;
}

fn limits(result: &Value) -> Vec<String> {
    result["limits"]
        .as_array()
        .map(|found| {
            found
                .iter()
                .map(|d| d["limit"].as_str().unwrap().to_owned())
                .collect()
        })
        .unwrap_or_default()
}

fn host_root() -> bool {
    let uid_map = std::fs::read_to_string("/proc/self/uid_map").unwrap_or_default();
    let fields: Vec<&str> = uid_map.split_whitespace().take(2).collect();
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let euid = status
        .lines()
        .find_map(|l| l.strip_prefix("Uid:"))
        .and_then(|l| l.split_whitespace().nth(1))
        .unwrap_or("");
    fields == ["0", "0"] && euid == "0"
}

#[tokio::test]
async fn bash_stops_a_cpu_burning_loop_at_its_cpu_limit() {
    if !bwrap_works() {
        eprintln!("skipping: bwrap cannot create namespaces here");
        return;
    }
    let root = TempRoot::new();
    let started = Instant::now();
    let requests = run_turns(
        SandboxPlugin::new(root.path())
            .timeout(Duration::from_secs(15))
            .limits(SandboxLimits {
                cpu_time: Some(Duration::from_secs(1)),
                ..SandboxLimits::default()
            }),
        "u",
        vec![
            vec![("spin", "bash", json!({"command": "while :; do :; done"}))],
            vec![(
                "limits",
                "bash",
                json!({"command": "ulimit -St; ulimit -Ht; ulimit -d; ulimit -u; ulimit -f; ulimit -n; touch /dev/x; df -B1 --output=size /tmp /dev/shm | tail -2"}),
            )],
        ],
    )
    .await;
    assert!(started.elapsed() < Duration::from_secs(12));
    let (spin, is_error) = result(&requests, "spin");
    assert!(!is_error, "{spin}");
    assert_eq!(spin["exit_code"], 152, "{spin}");
    assert_eq!(limits(&spin), ["cpu_time"], "{spin}");
    assert!(
        spin["output"].as_str().unwrap().contains("SIGXCPU"),
        "{spin}"
    );

    let (set, _) = result(&requests, "limits");
    let output = set["output"].as_str().unwrap();
    let lines: Vec<&str> = output.lines().collect();
    assert_eq!(lines[..2], ["1", "2"], "{output}");
    assert_eq!(lines[2], "1048576", "{output}");
    assert_eq!(lines[3], "256", "{output}");
    assert_eq!(lines[4], "102400", "{output}");
    assert!(
        output.contains("'/dev/x': Read-only file system"),
        "{output}"
    );
    assert!(output.contains(&(1u64 << 30).to_string()), "{output}");

    let persona = &borril_providers::http_common::render_layer1_system(&requests[0]);
    assert!(
        persona.contains("1 seconds of CPU time per process"),
        "{persona}"
    );
    assert!(
        persona.contains("The workspace holds at most 1 GiB"),
        "{persona}"
    );
    assert!(
        persona.contains("unused for 7 days is deleted"),
        "{persona}"
    );
}

#[tokio::test]
async fn bash_memory_hog_fails_at_the_per_process_limit() {
    if !bwrap_works() || !Path::new("/usr/bin/python3").exists() {
        eprintln!("skipping: needs bwrap and python3");
        return;
    }
    let root = TempRoot::new();
    let requests = run_turns(
        SandboxPlugin::new(root.path()).limits(SandboxLimits {
            memory: Some(64 << 20),
            ..SandboxLimits::default()
        }),
        "u",
        vec![vec![(
            "hog",
            "bash",
            json!({"command": "python3 -c \"x = bytearray(512 << 20); print('allocated')\""}),
        )]],
    )
    .await;
    let (hog, _) = result(&requests, "hog");
    let output = hog["output"].as_str().unwrap();
    assert_ne!(hog["exit_code"], 0, "{hog}");
    assert!(output.contains("MemoryError"), "{output}");
    assert!(!output.contains("\nallocated"), "{output}");
    assert_eq!(limits(&hog), ["memory"], "{hog}");
}

struct TestCgroup(PathBuf);

impl TestCgroup {
    fn new() -> Option<Self> {
        let dir = Path::new("/sys/fs/cgroup").join(format!("borril-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).ok()?;
        let cgroup = Self(dir);
        std::fs::write(cgroup.0.join("cgroup.subtree_control"), "+memory +pids").ok()?;
        Some(cgroup)
    }
}

impl Drop for TestCgroup {
    fn drop(&mut self) {
        if let Ok(entries) = std::fs::read_dir(&self.0) {
            for entry in entries.flatten() {
                if entry.file_type().is_ok_and(|t| t.is_dir()) {
                    let _ = std::fs::remove_dir(entry.path());
                }
            }
        }
        let _ = std::fs::remove_dir(&self.0);
    }
}

#[tokio::test]
async fn bash_memory_hog_is_killed_in_a_cgroup() {
    if !bwrap_works() || !Path::new("/usr/bin/python3").exists() {
        eprintln!("skipping: needs bwrap and python3");
        return;
    }
    let Some(cgroup) = TestCgroup::new() else {
        eprintln!("skipping: cannot create a delegated cgroup here");
        return;
    };
    let root = TempRoot::new();
    let hog = "for i in 1 2 3 4; do python3 -c \"import time; x = 'a' * (40 << 20); time.sleep(5)\" & done; wait; echo survived";
    let requests = run_turns(
        SandboxPlugin::new(root.path())
            .cgroup(&cgroup.0)
            .timeout(Duration::from_secs(15))
            .limits(SandboxLimits {
                memory: Some(64 << 20),
                processes: Some(16),
                ..SandboxLimits::default()
            }),
        "u",
        vec![
            vec![("hog", "bash", json!({"command": hog}))],
            vec![(
                "spawn",
                "bash",
                json!({"command": "for i in $(seq 40); do sleep 1 & done; wait; echo spawned"}),
            )],
        ],
    )
    .await;
    let (hog, is_error) = result(&requests, "hog");
    assert!(!is_error, "{hog}");
    assert!(
        hog["exit_code"] == 137 || hog["signal"] == 9,
        "the out-of-memory kill takes the whole command: {hog}"
    );
    assert_eq!(limits(&hog), ["memory"], "{hog}");
    assert!(
        !hog["output"].as_str().unwrap().contains("survived"),
        "{hog}"
    );
    assert!(
        hog["output"]
            .as_str()
            .unwrap()
            .contains("was killed because it used more than its 64 MiB"),
        "{hog}"
    );
    let (spawn, _) = result(&requests, "spawn");
    assert!(limits(&spawn).contains(&"processes".to_owned()), "{spawn}");
    let leftover: Vec<_> = std::fs::read_dir(&cgroup.0)
        .unwrap()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .collect();
    assert!(leftover.is_empty(), "command cgroups were left behind");
}

#[tokio::test]
async fn bash_fails_closed_when_the_cgroup_is_unusable() {
    let root = TempRoot::new();
    let requests = run_turns(
        SandboxPlugin::new(root.path().join("ws")).cgroup(root.path().join("not-a-cgroup")),
        "u",
        vec![vec![("run", "bash", json!({"command": "echo ran"}))]],
    )
    .await;
    let (run, is_error) = result(&requests, "run");
    assert!(is_error, "{run}");
    let text = run.to_string();
    if bwrap_works() {
        assert!(text.contains("cannot read the cgroup"), "{text}");
        assert!(text.contains("never run without their limits"), "{text}");
    }
    assert!(!text.contains("ran\\n"), "{text}");
}

#[tokio::test]
async fn bash_contains_a_spawn_loop_at_the_process_limit() {
    if !bwrap_works() {
        eprintln!("skipping: bwrap cannot create namespaces here");
        return;
    }
    if host_root() {
        eprintln!("skipping: the kernel does not apply process limits to real root");
        return;
    }
    let root = TempRoot::new();
    let started = Instant::now();
    let requests = run_turns(
        SandboxPlugin::new(root.path())
            .timeout(Duration::from_secs(10))
            .limits(SandboxLimits {
                processes: Some(16),
                ..SandboxLimits::default()
            }),
        "u",
        vec![vec![(
            "spawn",
            "bash",
            json!({"command": "for i in $(seq 40); do sleep 2 & done; wait; echo spawned"}),
        )]],
    )
    .await;
    assert!(started.elapsed() < Duration::from_secs(15));
    let (spawn, _) = result(&requests, "spawn");
    let output = spawn["output"].as_str().unwrap();
    assert!(output.contains("fork"), "{output}");
    assert!(limits(&spawn).contains(&"processes".to_owned()), "{spawn}");
}

#[tokio::test]
async fn bash_cannot_write_a_file_past_the_file_size_limit() {
    if !bwrap_works() {
        eprintln!("skipping: bwrap cannot create namespaces here");
        return;
    }
    let root = TempRoot::new();
    let sandbox = SandboxPlugin::new(root.path()).limits(SandboxLimits {
        file_size: Some(1 << 20),
        ..SandboxLimits::default()
    });
    let workspace = sandbox.workspace_dir(&InstanceId::new("coder", "u"));
    let requests = run_turns(
        sandbox,
        "u",
        vec![vec![(
            "big",
            "bash",
            json!({"command": "head -c 5000000 /dev/zero > big.bin"}),
        )]],
    )
    .await;
    let (big, _) = result(&requests, "big");
    let exit_code = big["exit_code"].as_i64().unwrap();
    assert!(
        exit_code == 153
            || (exit_code != 0 && big["output"].as_str().unwrap().contains("File too large")),
        "{big}"
    );
    assert_eq!(limits(&big), ["file_size"], "{big}");
    assert!(
        big["output"]
            .as_str()
            .unwrap()
            .contains("larger than the 1 MiB limit"),
        "{big}"
    );
    assert!(std::fs::metadata(workspace.join("big.bin")).unwrap().len() <= 1 << 20);
}

#[tokio::test]
async fn file_tools_refuse_writes_over_the_workspace_quota() {
    let root = TempRoot::new();
    let sandbox = SandboxPlugin::new(root.path()).workspace_quota(64 * 1024);
    let chunk = format!("{}END", "x".repeat(40 * 1024));
    let requests = run_turns(
        sandbox,
        "u",
        vec![
            vec![(
                "first",
                "write_file",
                json!({"path": "a.txt", "content": chunk}),
            )],
            vec![(
                "second",
                "write_file",
                json!({"path": "b.txt", "content": chunk}),
            )],
            vec![(
                "overwrite",
                "write_file",
                json!({"path": "a.txt", "content": chunk}),
            )],
            vec![(
                "grow",
                "edit_file",
                json!({"path": "a.txt", "old_string": "END", "new_string": chunk}),
            )],
        ],
    )
    .await;
    assert!(!result(&requests, "first").1);
    let (second, is_error) = result(&requests, "second");
    assert!(is_error);
    let text = second.to_string();
    assert!(text.contains("workspace quota exceeded"), "{text}");
    assert!(text.contains("quota of 64 KiB"), "{text}");
    assert!(
        !result(&requests, "overwrite").1,
        "replacing a file counts its old size"
    );
    let (grow, is_error) = result(&requests, "grow");
    assert!(is_error, "{grow}");
    assert!(grow.to_string().contains("workspace quota exceeded"));
}

#[tokio::test]
async fn bash_reports_a_workspace_over_its_quota() {
    if !bwrap_works() {
        eprintln!("skipping: bwrap cannot create namespaces here");
        return;
    }
    let root = TempRoot::new();
    let requests = run_turns(
        SandboxPlugin::new(root.path()).workspace_quota(256 * 1024),
        "u",
        vec![
            vec![(
                "fill",
                "bash",
                json!({"command": "head -c 600000 /dev/urandom > fill.bin"}),
            )],
            vec![(
                "write",
                "write_file",
                json!({"path": "note.txt", "content": "hi"}),
            )],
            vec![("clean", "bash", json!({"command": "rm fill.bin"}))],
            vec![(
                "again",
                "write_file",
                json!({"path": "note.txt", "content": "hi"}),
            )],
        ],
    )
    .await;
    let (fill, _) = result(&requests, "fill");
    assert_eq!(fill["workspace"]["over_quota"], true, "{fill}");
    assert!(
        fill["output"]
            .as_str()
            .unwrap()
            .contains("workspace quota exceeded"),
        "{fill}"
    );
    assert!(result(&requests, "write").1);
    let (clean, _) = result(&requests, "clean");
    assert!(clean.get("workspace").is_none(), "{clean}");
    assert!(!result(&requests, "again").1);
}

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

fn set_last_use(sandbox: &SandboxPlugin, instance: &InstanceId, at: SystemTime) {
    let lock = PathBuf::from(format!(
        "{}.lock",
        sandbox.workspace_dir(instance).display()
    ));
    std::fs::OpenOptions::new()
        .write(true)
        .open(lock)
        .unwrap()
        .set_modified(at)
        .unwrap();
}

fn sweep_until_settled(
    sandbox: &SandboxPlugin,
    at: SystemTime,
    expected_in_use: usize,
) -> SweepReport {
    let mut removed = Vec::new();
    let mut failed = Vec::new();
    for attempt in 0..20 {
        let mut report = sandbox.sweep_expired_workspaces_at(at).unwrap();
        removed.extend(report.removed);
        failed.extend(report.failed);
        if report.in_use <= expected_in_use || attempt == 19 {
            report.removed = removed;
            report.failed = failed;
            return report;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    unreachable!()
}

#[test]
fn expiry_sweep_removes_only_stale_workspaces_not_in_use() {
    let root = TempRoot::new();
    let sandbox = SandboxPlugin::new(root.path()).expire_after(7 * DAY);
    let now = SystemTime::now();
    let ids: Vec<InstanceId> = ["stale", "busy", "fresh"]
        .iter()
        .map(|k| InstanceId::new("coder", *k))
        .collect();
    for id in &ids {
        let lease = sandbox.lease_workspace(id).unwrap();
        std::fs::write(lease.path().join("file.txt"), "data").unwrap();
    }
    set_last_use(&sandbox, &ids[0], now - 8 * DAY);
    set_last_use(&sandbox, &ids[1], now - 30 * DAY);
    set_last_use(&sandbox, &ids[2], now - 6 * DAY);
    let legacy = sandbox.workspace_dir(&InstanceId::new("coder", "legacy"));
    std::fs::create_dir_all(&legacy).unwrap();
    std::fs::File::open(&legacy)
        .unwrap()
        .set_modified(now - 9 * DAY)
        .unwrap();
    std::fs::create_dir_all(root.path().join("not-a-workspace")).unwrap();

    let busy = sandbox.lease_workspace(&ids[1]).unwrap();
    set_last_use(&sandbox, &ids[1], now - 30 * DAY);
    let report = sweep_until_settled(&sandbox, now, 1);
    assert_eq!(report.removed, [sandbox.workspace_dir(&ids[0])]);
    assert_eq!(report.in_use, 1);
    assert_eq!(report.kept, 2, "fresh, and legacy without a lease file");
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    assert!(busy.path().join("file.txt").exists());
    assert!(sandbox.workspace_dir(&ids[2]).join("file.txt").exists());
    assert!(
        legacy.exists(),
        "a workspace without a lease starts its clock when first seen"
    );
    assert!(root.path().join("not-a-workspace").exists());
    assert!(!PathBuf::from(format!("{}.lock", sandbox.workspace_dir(&ids[0]).display())).exists());

    drop(busy);
    let later = sweep_until_settled(&sandbox, now + DAY, 0);
    assert_eq!(
        later.removed,
        [sandbox.workspace_dir(&ids[2])],
        "a released lease counts as use"
    );
    let mut removed = sweep_until_settled(&sandbox, now + 8 * DAY, 0).removed;
    removed.sort();
    let mut expected = vec![sandbox.workspace_dir(&ids[1]), legacy.clone()];
    expected.sort();
    assert_eq!(removed, expected);

    let never = SandboxPlugin::new(root.path()).expire_after(None);
    never.lease_workspace(&ids[0]).unwrap();
    assert!(
        never
            .sweep_expired_workspaces_at(now + 365 * DAY)
            .unwrap()
            .removed
            .is_empty()
    );
}

#[test]
fn sweeps_never_remove_a_workspace_while_a_call_holds_it() {
    let root = TempRoot::new();
    let sandbox = SandboxPlugin::new(root.path()).expire_after(Duration::ZERO);
    let id = InstanceId::new("coder", "u");
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sweeper = {
        let sandbox = sandbox.clone();
        let stop = stop.clone();
        std::thread::spawn(move || {
            let mut removed = 0;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                removed += sandbox
                    .sweep_expired_workspaces_at(SystemTime::now() + 365 * DAY)
                    .unwrap()
                    .removed
                    .len();
            }
            removed
        })
    };
    let workers: Vec<_> = (0..4)
        .map(|n| {
            let sandbox = sandbox.clone();
            let id = id.clone();
            std::thread::spawn(move || {
                for i in 0..200 {
                    let lease = sandbox.lease_workspace(&id).unwrap();
                    let file = lease.path().join(format!("{n}-{i}.txt"));
                    std::fs::write(&file, "x").unwrap();
                    std::thread::yield_now();
                    assert!(file.exists(), "the workspace was removed while leased");
                    assert_eq!(std::fs::read_to_string(&file).unwrap(), "x");
                }
            })
        })
        .collect();
    for worker in workers {
        worker.join().unwrap();
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(
        sweeper.join().unwrap() > 0,
        "the sweep never ran between calls"
    );
}

#[test]
fn removing_a_workspace_waits_for_its_lease() {
    let root = TempRoot::new();
    let sandbox = SandboxPlugin::new(root.path());
    let id = InstanceId::new("coder", "u");
    let lease = sandbox.lease_workspace(&id).unwrap();
    std::fs::write(lease.path().join("kept.txt"), "x").unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let remover = {
        let sandbox = sandbox.clone();
        let id = id.clone();
        std::thread::spawn(move || {
            let removed = sandbox.remove_workspace(&id).unwrap();
            tx.send(()).unwrap();
            removed
        })
    };
    assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
    assert!(lease.path().join("kept.txt").exists());
    drop(lease);
    assert!(remover.join().unwrap());
    assert!(!sandbox.workspace_dir(&id).exists());
    assert!(!sandbox.remove_workspace(&id).unwrap());
}

#[tokio::test]
async fn deleting_an_instance_removes_its_workspace() {
    let root = TempRoot::new();
    let sandbox = SandboxPlugin::new(root.path());
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            calls_turn(&[(
                "w",
                "write_file",
                json!({"path": "diary.txt", "content": "private"}),
            )]),
            done_turn(),
        ],
    ));
    let rt = BorrilRuntime::builder()
        .provider(provider)
        .plugin(sandbox.clone())
        .agent(
            AgentDef::new("coder")
                .model("mock/demo-1")
                .plugin("sandbox"),
        )
        .build()
        .await
        .unwrap();
    let session = rt.session("coder", "ida");
    let other = InstanceId::new("coder", "jo");
    drop(sandbox.lease_workspace(&other).unwrap());
    session.run("write it").await.unwrap();
    let workspace = sandbox.workspace_dir(session.instance_id());
    assert!(workspace.join("diary.txt").exists());

    session.delete().await.unwrap();
    assert!(!workspace.exists());
    assert!(sandbox.workspace_dir(&other).exists());
    session.delete().await.unwrap();
    rt.shutdown().await;
}

#[tokio::test]
async fn templates_choose_the_network_by_enabling_a_variant() {
    let root = TempRoot::new();
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![done_turn(), done_turn()],
    ));
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .plugin(SandboxPlugin::new(root.path()))
        .plugin(
            SandboxPlugin::new(root.path())
                .named("sandbox-net")
                .network(true),
        )
        .agent(
            AgentDef::new("offline")
                .model("mock/demo-1")
                .plugin("sandbox"),
        )
        .agent(
            AgentDef::new("online")
                .model("mock/demo-1")
                .plugin("sandbox-net"),
        )
        .build()
        .await
        .unwrap();
    rt.session("offline", "u").run("hi").await.unwrap();
    rt.session("online", "u").run("hi").await.unwrap();
    let requests = provider.seen_requests();
    let bash_trust = |r: &ProjectedRequest| {
        r.layer1_direct_tools
            .iter()
            .find(|t| t.name == "bash")
            .unwrap()
            .trust
    };
    assert_eq!(bash_trust(&requests[0]), TrustLevel::Trusted);
    assert!(
        borril_providers::http_common::render_layer1_system(&requests[0])
            .contains("no network access")
    );
    assert_eq!(bash_trust(&requests[1]), TrustLevel::UntrustedExternal);
    assert!(
        borril_providers::http_common::render_layer1_system(&requests[1])
            .contains("can use the network")
    );

    rt.shutdown().await;

    let both = BorrilRuntime::builder()
        .provider(provider.clone())
        .plugin(SandboxPlugin::new(root.path()))
        .plugin(
            SandboxPlugin::new(root.path())
                .named("sandbox-net")
                .network(true),
        )
        .agent(
            AgentDef::new("both")
                .model("mock/demo-1")
                .plugin("sandbox")
                .plugin("sandbox-net"),
        )
        .build()
        .await;
    let err = both
        .err()
        .expect("enabling both variants fails")
        .to_string();
    assert!(err.contains("which both provide tool"), "{err}");
}

#[tokio::test]
async fn variants_isolate_the_network_per_template_when_commands_run() {
    if !bwrap_works() {
        eprintln!("skipping: bwrap cannot create namespaces here");
        return;
    }
    let root = TempRoot::new();
    let check =
        json!({"command": "grep -c : /proc/net/dev; test -e /etc/resolv.conf && echo resolv"});
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            calls_turn(&[("offline", "bash", check.clone())]),
            done_turn(),
            calls_turn(&[("online", "bash", check)]),
            done_turn(),
        ],
    ));
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .tool_timeout(Duration::from_secs(20))
        .plugin(SandboxPlugin::new(root.path()))
        .plugin(
            SandboxPlugin::new(root.path())
                .named("sandbox-net")
                .network(true),
        )
        .agent(
            AgentDef::new("offline")
                .model("mock/demo-1")
                .plugin("sandbox"),
        )
        .agent(
            AgentDef::new("online")
                .model("mock/demo-1")
                .plugin("sandbox-net"),
        )
        .build()
        .await
        .unwrap();
    rt.set_template_permission_mode("online", PermissionMode::AllowAll)
        .unwrap();
    rt.session("offline", "u").run("check").await.unwrap();
    rt.session("online", "u").run("check").await.unwrap();
    rt.shutdown().await;
    let requests = provider.seen_requests();
    let interfaces = |id: &str| -> (u32, bool) {
        let (out, _) = result(&requests, id);
        let output = out["output"].as_str().unwrap().to_owned();
        let count = output.lines().next().unwrap().trim().parse().unwrap();
        (count, output.contains("resolv"))
    };
    let (offline, offline_resolv) = interfaces("offline");
    let (online, _) = interfaces("online");
    assert_eq!(offline, 1, "only loopback without the network");
    assert!(!offline_resolv);
    assert!(online > offline, "sandbox-net shares the host network");
}

#[tokio::test]
async fn a_networked_sandbox_command_asks_first_where_an_offline_one_would_not() {
    let root = TempRoot::new();
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![calls_turn(&[("online", "bash", json!({"command": "ls"}))])],
    ));
    let rt = BorrilRuntime::builder()
        .provider(provider)
        .plugin(SandboxPlugin::new(root.path()))
        .plugin(
            SandboxPlugin::new(root.path())
                .named("sandbox-net")
                .network(true),
        )
        .agent(
            AgentDef::new("online")
                .model("mock/demo-1")
                .plugin("sandbox-net"),
        )
        .build()
        .await
        .unwrap();
    rt.set_template_permission_mode("online", PermissionMode::Ask)
        .unwrap();
    let outcome = rt
        .session("online", "u")
        .run("check")
        .await
        .unwrap()
        .outcome;
    let TurnOutcome::Suspended { interaction, .. } = outcome else {
        panic!("a networked command asks first, got {outcome:?}");
    };
    assert_eq!(interaction.payload["tool_name"], "bash");
    rt.shutdown().await;
}

#[tokio::test]
async fn edit_file_supports_replace_all_crlf_and_near_match_hints() {
    let root = TempRoot::new();
    let sandbox = SandboxPlugin::new(root.path());
    let workspace = sandbox.workspace_dir(&InstanceId::new("coder", "u"));
    let requests = run_turns(
        sandbox,
        "u",
        vec![
            vec![(
                "w",
                "write_file",
                json!({
                    "path": "app.txt",
                    "content": "alpha\r\n  beta = 1\r\nalpha\r\n"
                }),
            )],
            vec![(
                "crlf",
                "edit_file",
                json!({
                    "path": "app.txt",
                    "old_string": "alpha\n  beta = 1",
                    "new_string": "ALPHA\n  beta = 2"
                }),
            )],
            vec![(
                "all",
                "edit_file",
                json!({
                    "path": "app.txt",
                    "old_string": "a",
                    "new_string": "A",
                    "replace_all": true
                }),
            )],
        ],
    )
    .await;

    let (w, is_err) = result(&requests, "w");
    assert!(!is_err, "{w}");
    assert!(
        w.get("rev").is_none(),
        "sandbox write_file omits unused rev"
    );
    assert!(!result(&requests, "crlf").1);
    let (all, is_err) = result(&requests, "all");
    assert!(!is_err, "{all}");
    assert_eq!(all["replaced"], 3);
    assert_eq!(
        std::fs::read_to_string(workspace.join("app.txt")).unwrap(),
        "ALPHA\r\n  betA = 2\r\nAlphA\r\n"
    );
}

#[tokio::test]
async fn edit_file_gives_near_match_hint_on_whitespace_mismatch() {
    let root = TempRoot::new();
    let sandbox = SandboxPlugin::new(root.path());
    let requests = run_turns(
        sandbox,
        "u",
        vec![
            vec![(
                "w",
                "write_file",
                json!({
                    "path": "src.rs",
                    "content": "fn main() {\n    let x = 1;\n    let y = 2;\n}\n"
                }),
            )],
            vec![(
                "miss",
                "edit_file",
                json!({
                    "path": "src.rs",
                    "old_string": "  let x = 1;\n  let y = 2;",
                    "new_string": "  let x = 3;\n  let y = 4;"
                }),
            )],
        ],
    )
    .await;

    let (miss, is_err) = result(&requests, "miss");
    assert!(is_err, "{miss}");
    assert!(
        miss.to_string().contains("lines 2-3"),
        "expected whitespace range hint: {miss}"
    );
}

#[tokio::test]
async fn quota_cache_invalidates_on_external_lease_touch_and_falls_back_near_limit() {
    let root = TempRoot::new();
    let sandbox = SandboxPlugin::new(root.path()).workspace_quota(64 * 1024);
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            calls_turn(&[(
                "w1",
                "write_file",
                json!({"path": "a.txt", "content": "x".repeat(8 * 1024)}),
            )]),
            done_turn(),
            calls_turn(&[(
                "w2",
                "write_file",
                json!({"path": "b.txt", "content": "y".repeat(20 * 1024)}),
            )]),
            done_turn(),
            calls_turn(&[(
                "w3",
                "write_file",
                json!({"path": "a.txt", "content": "z".repeat(4 * 1024)}),
            )]),
            done_turn(),
        ],
    ));
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .plugin(sandbox.clone())
        .agent(
            AgentDef::new("coder")
                .model("mock/demo-1")
                .plugin("sandbox"),
        )
        .build()
        .await
        .unwrap();

    rt.session("coder", "u").run("turn 1").await.unwrap();

    {
        let lease = sandbox
            .lease_workspace(&InstanceId::new("coder", "u"))
            .unwrap();
        std::fs::write(lease.path().join("external.bin"), vec![0u8; 48 * 1024]).unwrap();
    }

    rt.session("coder", "u").run("turn 2").await.unwrap();
    rt.session("coder", "u").run("turn 3").await.unwrap();
    rt.shutdown().await;

    let requests = provider.seen_requests();
    assert!(!result(&requests, "w1").1);
    let (w2, is_err) = result(&requests, "w2");
    assert!(is_err, "external lease write should invalidate cache: {w2}");
    assert!(w2.to_string().contains("workspace quota exceeded"), "{w2}");
    let (w3, is_err) = result(&requests, "w3");
    assert!(!is_err, "shrinking a.txt under quota should succeed: {w3}");
}
