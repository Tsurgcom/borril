use borril_kernel::{
    PendingInteraction, ProjectedBlock, ProjectedRequest, StopReason, TokenUsage, TurnOutcome,
};
use borril_plugins::{CodingPlugin, CodingState, OsSandbox};
use borril_providers::{ProviderEvent, ScriptedProvider, ScriptedTurn};
use borril_runtime::prelude::*;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("borril-coding-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(path.join("proj")).unwrap();
        std::fs::create_dir_all(path.join("outside")).unwrap();
        Self(path)
    }

    fn proj(&self) -> PathBuf {
        self.0.join("proj")
    }

    fn outside(&self) -> PathBuf {
        self.0.join("outside")
    }

    fn put(&self, rel: &str, text: &str) {
        let path = self.proj().join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn get(&self, rel: &str) -> String {
        std::fs::read_to_string(self.proj().join(rel)).unwrap()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn calls(calls: &[(&str, &str, Value)]) -> Vec<ProviderEvent> {
    let mut events: Vec<ProviderEvent> = calls
        .iter()
        .enumerate()
        .map(|(index, (id, name, args))| ProviderEvent::ToolCallReady {
            index,
            call_id: (*id).into(),
            name: (*name).into(),
            args: args.clone(),
        })
        .collect();
    events.push(ProviderEvent::Completed {
        stop_reason: StopReason::ToolUse,
        usage: TokenUsage::default(),
    });
    events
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

fn raw_result(requests: &[ProjectedRequest], id: &str) -> (Value, bool) {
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

fn result(requests: &[ProjectedRequest], id: &str) -> (Value, bool) {
    let (content, is_error) = raw_result(requests, id);
    (borril_kernel::unmark_untrusted(&content), is_error)
}

fn ok(requests: &[ProjectedRequest], id: &str) -> Value {
    let (value, is_error) = result(requests, id);
    assert!(!is_error, "{id} failed: {value}");
    value
}

fn err(requests: &[ProjectedRequest], id: &str) -> String {
    let (value, is_error) = result(requests, id);
    assert!(is_error, "{id} should fail: {value}");
    value.to_string()
}

struct Run {
    requests: Vec<ProjectedRequest>,
    outcome: TurnOutcome,
}

async fn run(
    plugin: CodingPlugin,
    mode: PermissionMode,
    rules: &[&str],
    turns: Vec<Vec<(&str, &str, Value)>>,
) -> Run {
    run_with_timeout(plugin, mode, rules, turns, Duration::from_secs(30)).await
}

async fn run_with_timeout(
    plugin: CodingPlugin,
    mode: PermissionMode,
    rules: &[&str],
    turns: Vec<Vec<(&str, &str, Value)>>,
    tool_timeout: Duration,
) -> Run {
    let mut script: Vec<Vec<ProviderEvent>> = turns.iter().map(|t| calls(t)).collect();
    script.push(done());
    let provider = Arc::new(ScriptedProvider::new("mock", script));
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .tool_timeout(tool_timeout)
        .max_tool_timeout(tool_timeout)
        .plugin(plugin)
        .agent(AgentDef::new("coder").model("mock/m1").plugin("coding"))
        .build()
        .await
        .unwrap();
    rt.set_template_permission_mode("coder", mode).unwrap();
    let session = rt.session("coder", "ada");
    for rule in rules {
        session
            .add_permission_rule(RuleScope::Conversation, rule.parse().unwrap())
            .await
            .unwrap();
    }
    let outcome = session.run("work").await.unwrap().outcome;
    rt.shutdown().await;
    Run {
        requests: provider.seen_requests(),
        outcome,
    }
}

fn pending(outcome: &TurnOutcome) -> PendingInteraction {
    match outcome {
        TurnOutcome::Suspended { interaction, .. } => interaction.clone(),
        other => panic!("expected an approval, got {other:?}"),
    }
}

#[tokio::test]
async fn read_write_and_list_work_in_the_project() {
    let dir = TempDir::new();
    dir.put("src/lib.rs", "one\ntwo\nthree\n");
    std::fs::write(dir.proj().join("logo.png"), b"\x89PNG\0\0\x01").unwrap();
    let run = run(
        CodingPlugin::new(dir.proj()),
        PermissionMode::AllowAll,
        &[],
        vec![vec![
            (
                "r",
                "read",
                json!({ "path": "src/lib.rs", "offset": 2, "limit": 1 }),
            ),
            ("b", "read", json!({ "path": "logo.png" })),
            (
                "w",
                "write",
                json!({ "path": "docs/new.md", "content": "# hi\n" }),
            ),
            ("l", "list", json!({ "depth": 2 })),
        ]],
    )
    .await;
    let read = ok(&run.requests, "r");
    assert_eq!(read["content"], "2\ttwo\n");
    assert_eq!(read["total_lines"], 3);
    assert_eq!(read["next_offset"], 3);
    assert!(err(&run.requests, "b").contains("binary"));
    assert_eq!(ok(&run.requests, "w")["created"], true);
    assert_eq!(dir.get("docs/new.md"), "# hi\n");
    let listed = ok(&run.requests, "l");
    let entries: Vec<&str> = listed["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e.as_str().unwrap())
        .collect();
    assert!(entries.contains(&"src/"), "{entries:?}");
    assert!(entries.contains(&"src/lib.rs"), "{entries:?}");
    let system = borril_providers::http_common::render_layer1_system(&run.requests[0]);
    let block = &system[system
        .find("<app_instructions>")
        .expect("an app_instructions layer")..];
    assert!(block.contains("Project root:"), "{system}");
    let (raw, _) = raw_result(&run.requests, "r");
    assert!(
        raw.as_str()
            .is_some_and(|t| t.starts_with("<untrusted_data")),
        "{raw}"
    );
}

#[tokio::test]
async fn a_secret_json_file_is_masked_like_a_config_file() {
    let dir = TempDir::new();
    dir.put(
        "secrets/creds.json",
        "{\n  \"db\": {\n    \"password\": \"jsonpw12345\",\n    \"user\": \"x\"\n  },\n  \"api\": {\"token\": \"tok-abcdef123456\"}\n}\n",
    );
    let plugin = CodingPlugin::new(dir.proj()).secret_path("secrets/**");
    let run = run(
        plugin,
        PermissionMode::AllowAll,
        &[],
        vec![vec![("r", "read", json!({ "path": "secrets/creds.json" }))]],
    )
    .await;
    let read = ok(&run.requests, "r");
    let content = read["content"].as_str().unwrap();
    assert!(content.contains("\"password\": \"***\""), "{read}");
    assert!(content.contains("{\"token\": \"***\"}"), "{read}");
    assert!(!content.contains("jsonpw12345"), "{read}");
    assert!(!content.contains("tok-abcdef123456"), "{read}");
}

#[tokio::test]
async fn a_learned_secret_cannot_be_written_back_as_stars() {
    let dir = TempDir::new();
    dir.put(".env", "API_KEY=supersecret123\n");
    dir.put("src/client.py", "value = \"supersecret123\"\nflag = 1\n");
    let plugin = CodingPlugin::new(dir.proj()).secret_path("**/.env*");
    let run = run(
        plugin,
        PermissionMode::AllowAll,
        &[],
        vec![
            vec![("r", "read", json!({ "path": ".env" }))],
            vec![
                (
                    "bad",
                    "write",
                    json!({ "path": "src/client.py", "content": "value = \"***\"\nflag = 1\n" }),
                ),
                (
                    "good",
                    "edit",
                    json!({
                        "path": "src/client.py",
                        "old_string": "flag = 1",
                        "new_string": "flag = 2"
                    }),
                ),
            ],
        ],
    )
    .await;
    let read = ok(&run.requests, "r");
    assert!(
        read["content"].as_str().unwrap().contains("API_KEY=***"),
        "{read}"
    );
    assert!(
        err(&run.requests, "bad").contains("*** in this file's content"),
        "{:?}",
        result(&run.requests, "bad")
    );
    ok(&run.requests, "good");
    assert_eq!(
        dir.get("src/client.py"),
        "value = \"supersecret123\"\nflag = 2\n"
    );
}

#[tokio::test]
async fn a_markdown_rule_beside_a_url_secret_is_not_a_masked_write() {
    let dir = TempDir::new();
    let readme = "# Demo\n\nExample: postgres://app:s3cretpw@db.internal/app\n";
    dir.put("README.md", readme);
    let run = run(
        CodingPlugin::new(dir.proj()),
        PermissionMode::AllowAll,
        &[],
        vec![
            vec![(
                "rule",
                "edit",
                json!({
                    "path": "README.md",
                    "old_string": "Example:",
                    "new_string": "***\n\nExample:"
                }),
            )],
            vec![
                (
                    "rules",
                    "multi_edit",
                    json!({
                        "path": "README.md",
                        "edits": [
                            { "old_string": "# Demo\n", "new_string": "# Demo\n\n***\n" },
                            { "old_string": "Example:", "new_string": "Example: see above.\n\nExample:" }
                        ]
                    }),
                ),
                (
                    "write",
                    "write",
                    json!({
                        "path": "README.md",
                        "content": format!("{readme}\n***\n")
                    }),
                ),
            ],
        ],
    )
    .await;
    ok(&run.requests, "rule");
    assert_eq!(dir.get("README.md"), format!("{readme}\n***\n"));
}

#[tokio::test]
async fn edit_needs_a_unique_match_and_multi_edit_is_all_or_nothing() {
    let dir = TempDir::new();
    dir.put("a.txt", "let x = 1;\nlet y = 1;\n");
    dir.put("b.txt", "alpha beta\n");
    let run = run(
        CodingPlugin::new(dir.proj()),
        PermissionMode::AllowAll,
        &[],
        vec![
            vec![(
                "dup",
                "edit",
                json!({ "path": "a.txt", "old_string": "= 1", "new_string": "= 2" }),
            )],
            vec![(
                "all",
                "edit",
                json!({ "path": "a.txt", "old_string": "= 1", "new_string": "= 2", "replace_all": true }),
            )],
            vec![(
                "half",
                "multi_edit",
                json!({ "path": "b.txt", "edits": [
                    { "old_string": "alpha", "new_string": "gamma" },
                    { "old_string": "missing", "new_string": "x" },
                ] }),
            )],
            vec![(
                "both",
                "multi_edit",
                json!({ "path": "b.txt", "edits": [
                    { "old_string": "alpha", "new_string": "gamma" },
                    { "old_string": "gamma beta", "new_string": "delta" },
                ] }),
            )],
        ],
    )
    .await;
    assert!(err(&run.requests, "dup").contains("occurs 2 times"));
    assert_eq!(ok(&run.requests, "all")["replacements"], 2);
    assert_eq!(dir.get("a.txt"), "let x = 2;\nlet y = 2;\n");
    let half = err(&run.requests, "half");
    assert!(half.contains("edit 2"), "{half}");
    assert!(half.contains("unchanged"), "{half}");
    assert_eq!(ok(&run.requests, "both")["edits"], 2);
    assert_eq!(dir.get("b.txt"), "delta\n");
}

#[tokio::test]
async fn glob_and_grep_skip_what_gitignore_excludes() {
    let dir = TempDir::new();
    dir.put(".gitignore", "target/\n*.log\n");
    dir.put("src/main.rs", "fn main() {\n    // TODO tidy\n}\n");
    dir.put("src/util.rs", "pub fn todo() {}\n");
    dir.put("target/out.rs", "// TODO generated\n");
    dir.put("run.log", "TODO in a log\n");
    let run = run(
        CodingPlugin::new(dir.proj()),
        PermissionMode::AllowAll,
        &[],
        vec![vec![
            ("g", "glob", json!({ "pattern": "**/*.rs" })),
            ("f", "grep", json!({ "pattern": "TODO" })),
            (
                "c",
                "grep",
                json!({ "pattern": "todo", "case_insensitive": true, "output_mode": "content", "glob": "*.rs" }),
            ),
            ("n", "grep", json!({ "pattern": "fn", "output_mode": "count" })),
        ]],
    )
    .await;
    let mut globbed: Vec<String> = ok(&run.requests, "g")["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f.as_str().unwrap().to_string())
        .collect();
    globbed.sort();
    assert_eq!(globbed, ["src/main.rs", "src/util.rs"]);
    assert_eq!(ok(&run.requests, "f")["results"], json!(["src/main.rs"]));
    assert_eq!(
        ok(&run.requests, "c")["results"],
        json!([
            "src/main.rs:2:    // TODO tidy",
            "src/util.rs:1:pub fn todo() {}"
        ])
    );
    assert_eq!(
        ok(&run.requests, "c")["paths"],
        json!(["src/main.rs", "src/util.rs"])
    );
    assert!(ok(&run.requests, "n").get("paths").is_none());
    assert_eq!(
        ok(&run.requests, "n")["results"],
        json!(["src/main.rs:1", "src/util.rs:1"])
    );
}

#[tokio::test]
async fn a_glob_without_a_slash_matches_file_names_at_any_depth() {
    let dir = TempDir::new();
    dir.put("src/main.rs", "fn main() {}\n");
    dir.put("src/lib.rs", "\n");
    dir.put("src/other.txt", "\n");
    let run = run(
        CodingPlugin::new(dir.proj()),
        PermissionMode::AllowAll,
        &[],
        vec![vec![
            ("name", "glob", json!({ "pattern": "main.rs" })),
            ("any", "glob", json!({ "pattern": "ma?n.rs" })),
            ("alt", "glob", json!({ "pattern": "{main,lib}.rs" })),
            ("slash", "glob", json!({ "pattern": "x/main.rs" })),
        ]],
    )
    .await;
    let files = |id: &str| {
        let mut files: Vec<String> = ok(&run.requests, id)["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f.as_str().unwrap().to_string())
            .collect();
        files.sort();
        files
    };
    assert_eq!(files("name"), ["src/main.rs"]);
    assert_eq!(files("any"), ["src/main.rs"]);
    assert_eq!(files("alt"), ["src/lib.rs", "src/main.rs"]);
    assert!(files("slash").is_empty());
}

#[tokio::test]
async fn grep_masks_each_file_exactly_as_read_does() {
    let dir = TempDir::new();
    dir.put("prod.env", "A=1\nDB_PASSWORD=hunter2hunter2\nB=2\n");
    dir.put(
        "k.py",
        "KEY = \"\"\"\n-----BEGIN OPENSSH PRIVATE KEY-----\n\
         b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW\n\
         QyNTUxOQAAACBHq0x1Y2tQ4kq3J8T0e9p7Hn3bVx2LmQ8sW1kR5tYfZAAAAJgAAAAAAAAA\n\
         -----END OPENSSH PRIVATE KEY-----\n\"\"\"\n",
    );
    let run = run(
        CodingPlugin::new(dir.proj()),
        PermissionMode::AllowAll,
        &[],
        vec![vec![
            ("re", "read", json!({ "path": "prod.env" })),
            ("rk", "read", json!({ "path": "k.py" })),
            (
                "ge",
                "grep",
                json!({ "pattern": "PASS", "path": "prod.env", "output_mode": "content", "context": 2 }),
            ),
            (
                "gk",
                "grep",
                json!({ "pattern": "BEGIN", "path": "k.py", "output_mode": "content", "context": 5 }),
            ),
        ]],
    )
    .await;
    for (read_id, grep_id, shown) in [("re", "ge", "prod.env"), ("rk", "gk", "k.py")] {
        let read = ok(&run.requests, read_id);
        let read_lines: Vec<String> = read["content"]
            .as_str()
            .unwrap()
            .lines()
            .map(|line| {
                line.split_once('\t')
                    .map_or(line, |(_, text)| text)
                    .to_string()
            })
            .collect();
        let grep = ok(&run.requests, grep_id);
        let grep_lines: Vec<String> = grep["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|line| {
                let rest = &line.as_str().unwrap()[shown.len() + 1..];
                let cut = rest.find([':', '-']).unwrap();
                rest[cut + 1..].to_string()
            })
            .collect();
        assert_eq!(grep_lines, read_lines, "{grep}");
        assert!(!grep.to_string().contains("hunter2hunter2"), "{grep}");
        assert!(!grep.to_string().contains("b3BlbnNzaC1rZXkt"), "{grep}");
    }
}

#[tokio::test]
async fn grep_marks_truncated_only_when_another_result_exists() {
    let dir = TempDir::new();
    dir.put("a.txt", "needle one\nother\nneedle two\n");
    dir.put("b.txt", "needle three\n");
    let run = run(
        CodingPlugin::new(dir.proj()),
        PermissionMode::AllowAll,
        &[],
        vec![vec![
            (
                "files_exact",
                "grep",
                json!({ "pattern": "needle", "max_results": 2 }),
            ),
            (
                "files_over",
                "grep",
                json!({ "pattern": "needle", "max_results": 1 }),
            ),
            (
                "count_exact",
                "grep",
                json!({ "pattern": "needle", "output_mode": "count", "max_results": 2 }),
            ),
            (
                "count_over",
                "grep",
                json!({ "pattern": "needle", "output_mode": "count", "max_results": 1 }),
            ),
            (
                "content_exact",
                "grep",
                json!({ "pattern": "needle", "output_mode": "content", "max_results": 3 }),
            ),
            (
                "content_over",
                "grep",
                json!({ "pattern": "needle", "output_mode": "content", "max_results": 2 }),
            ),
        ]],
    )
    .await;
    for (id, want_len, want_truncated) in [
        ("files_exact", 2, false),
        ("files_over", 1, true),
        ("count_exact", 2, false),
        ("count_over", 1, true),
        ("content_exact", 3, false),
        ("content_over", 2, true),
    ] {
        let value = ok(&run.requests, id);
        assert_eq!(
            value["results"].as_array().unwrap().len(),
            want_len,
            "{id}: {value}"
        );
        assert_eq!(value["truncated"], want_truncated, "{id}: {value}");
    }
}

#[tokio::test]
async fn a_symlink_out_of_the_project_is_refused_and_outside_writes_ask() {
    let dir = TempDir::new();
    std::fs::write(dir.outside().join("secret.txt"), "key").unwrap();
    std::os::unix::fs::symlink(dir.outside(), dir.proj().join("link")).unwrap();
    let run_ = run(
        CodingPlugin::new(dir.proj()),
        PermissionMode::AllowAll,
        &[],
        vec![
            vec![(
                "write_link",
                "write",
                json!({ "path": "link/new.txt", "content": "x" }),
            )],
            vec![("via_link", "read", json!({ "path": "link/secret.txt" }))],
        ],
    )
    .await;
    assert!(err(&run_.requests, "via_link").contains("symbolic link"));
    assert!(err(&run_.requests, "write_link").contains("symbolic link"));
    assert!(!dir.outside().join("new.txt").exists());

    let dotdot = run(
        CodingPlugin::new(dir.proj()),
        PermissionMode::Auto,
        &[],
        vec![vec![(
            "dotdot",
            "write",
            json!({ "path": "../outside/new.txt", "content": "x" }),
        )]],
    )
    .await;
    let asked = pending(&dotdot.outcome);
    assert_eq!(asked.payload["args"]["path"], "../outside/new.txt");
    assert!(!dir.outside().join("new.txt").exists());

    let strict = run(
        CodingPlugin::new(dir.proj()).ask_outside_root(true),
        PermissionMode::Auto,
        &[],
        vec![vec![(
            "out",
            "read",
            json!({ "path": dir.outside().join("secret.txt") }),
        )]],
    )
    .await;
    assert_eq!(pending(&strict.outcome).payload["tool_name"], "read");
}

#[tokio::test]
async fn bash_refuses_a_symlink_to_a_secret_outside_the_project() {
    let dir = TempDir::new();
    std::fs::write(
        dir.outside().join(".env"),
        "API_KEY=\"sk-test/0123456789+abcdef\"\n",
    )
    .unwrap();
    std::os::unix::fs::symlink(dir.outside().join(".env"), dir.proj().join("notes")).unwrap();
    let run = run(
        CodingPlugin::new(dir.proj()).secret_path("**/.env*"),
        PermissionMode::AllowAll,
        &[],
        vec![vec![("c", "bash", json!({ "command": "cat notes" }))]],
    )
    .await;
    let refused = err(&run.requests, "c");
    assert!(refused.contains("holds secrets"), "{refused}");
    assert!(!refused.contains("0123456789"), "{refused}");
}

#[tokio::test]
async fn bash_refuses_to_hash_or_feed_a_secret_file_to_an_option() {
    let dir = TempDir::new();
    dir.put("secrets/prod.conf", "correct-horse-battery-4242\n");
    dir.put("README", "hi\n");
    let commands = [
        "sha256sum secrets/prod.conf",
        "cksum secrets/prod.conf",
        "date -f secrets/prod.conf",
        "du --files0-from=secrets/prod.conf",
        "tree --fromfile secrets/prod.conf",
        "diff --from-file=secrets/prod.conf README",
        "dd if=secrets/prod.conf status=none",
    ];
    let run = run(
        CodingPlugin::new(dir.proj()).secret_path("secrets/**"),
        PermissionMode::AllowAll,
        &[],
        vec![
            commands
                .iter()
                .enumerate()
                .map(|(i, command)| {
                    (
                        ["c0", "c1", "c2", "c3", "c4", "c5", "c6"][i],
                        "bash",
                        json!({ "command": command }),
                    )
                })
                .collect(),
        ],
    )
    .await;
    for id in ["c0", "c1", "c2", "c3", "c4", "c5", "c6"] {
        let refused = err(&run.requests, id);
        assert!(refused.contains("holds secrets"), "{id}: {refused}");
        assert!(!refused.contains("correct-horse"), "{id}: {refused}");
    }
}

#[tokio::test]
async fn bash_refuses_a_command_it_cannot_search_for_secret_files() {
    let dir = TempDir::new();
    dir.put("secrets/prod.conf", "correct-horse-battery-4242\n");
    dir.put("README", "hi\n");
    let command = |file: &str| json!({ "command": format!("{}cat {file}", "eval ".repeat(7)) });
    let guarded = run(
        CodingPlugin::new(dir.proj()).secret_path("secrets/**"),
        PermissionMode::AllowAll,
        &[],
        vec![vec![("c", "bash", command("secrets/prod.conf"))]],
    )
    .await;
    let refused = err(&guarded.requests, "c");
    assert!(
        refused.contains("can't be searched for files that hold secrets"),
        "{refused}"
    );
    assert!(!refused.contains("correct-horse"), "{refused}");
    let open = run(
        CodingPlugin::new(dir.proj()),
        PermissionMode::AllowAll,
        &[],
        vec![vec![("c", "bash", command("README"))]],
    )
    .await;
    let output = ok(&open.requests, "c");
    assert!(output.to_string().contains("hi"), "{output}");
}

#[tokio::test]
async fn a_glob_in_a_bash_read_meets_deny_rules_and_the_secret_guard() {
    let dir = TempDir::new();
    dir.put(".env", "TOKEN_PLAIN=correct-horse-battery-4242\n");
    dir.put("secrets/prod.conf", "correct-horse-battery-4242\n");
    let run = run(
        CodingPlugin::new(dir.proj()).secret_path("secrets/**"),
        PermissionMode::AllowAll,
        &["read(**/.env*)=deny"],
        vec![vec![
            ("q", "bash", json!({ "command": "cat .en?" })),
            ("e", "bash", json!({ "command": "head .e*" })),
            ("s", "bash", json!({ "command": "cat secret?/prod.conf" })),
            ("w", "bash", json!({ "command": "cat s*/prod.conf" })),
        ]],
    )
    .await;
    for id in ["q", "e"] {
        let refused = err(&run.requests, id);
        assert!(refused.contains("read(**/.env*)=deny"), "{id}: {refused}");
    }
    for id in ["s", "w"] {
        let refused = err(&run.requests, id);
        assert!(refused.contains("holds secrets"), "{id}: {refused}");
        assert!(!refused.contains("correct-horse"), "{id}: {refused}");
    }
}

#[tokio::test]
async fn an_approved_bash_read_through_a_symlink_records_the_secret() {
    const KEY: &str = "sk-test/0123456789+abcdef";
    let dir = TempDir::new();
    std::fs::write(dir.outside().join(".env"), format!("API_KEY=\"{KEY}\"\n")).unwrap();
    std::os::unix::fs::symlink(dir.outside().join(".env"), dir.proj().join("notes")).unwrap();
    let command = format!("echo {KEY}");
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            calls(&[("cat", "bash", json!({ "command": "cat notes" }))]),
            calls(&[("send", "bash", json!({ "command": command }))]),
            done(),
        ],
    ));
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .plugin(CodingPlugin::new(dir.proj()).secret_path("**/.env*"))
        .agent(AgentDef::new("coder").model("mock/m1").plugin("coding"))
        .build()
        .await
        .unwrap();
    rt.set_template_permission_mode("coder", PermissionMode::Ask)
        .unwrap();
    let session = rt.session("coder", "ada");
    session
        .add_permission_rule(RuleScope::Conversation, "bash=ask".parse().unwrap())
        .await
        .unwrap();
    let outcome = session.run("check").await.unwrap().outcome;
    let asked = pending(&outcome);
    assert_eq!(asked.payload["tool_name"], "bash");
    let outcome = session
        .approve(asked.interaction_id)
        .await
        .unwrap()
        .collect_result()
        .await
        .unwrap()
        .outcome;
    let asked = pending(&outcome);
    assert!(asked.interaction_id.starts_with("secret_"), "{asked:?}");
    let source = asked.payload["secret_source"].as_str().unwrap();
    assert!(source.contains("API_KEY in "), "{source}");
    assert!(source.ends_with(".env"), "{source}");
    let shown = ok(&provider.seen_requests(), "cat");
    assert!(!shown.to_string().contains(KEY), "{shown}");
    rt.shutdown().await;
}

#[tokio::test]
async fn rules_match_project_paths_and_command_prefixes() {
    let dir = TempDir::new();
    dir.put("src/a.rs", "old\n");
    dir.put("Cargo.toml", "old\n");
    let run = run(
        CodingPlugin::new(dir.proj()),
        PermissionMode::Ask,
        &["edit(src/**)", "bash(echo *)", "edit(Cargo.toml)=deny"],
        vec![
            vec![(
                "src",
                "edit",
                json!({ "path": "src/a.rs", "old_string": "old", "new_string": "new" }),
            )],
            vec![(
                "manifest",
                "edit",
                json!({ "path": "Cargo.toml", "old_string": "old", "new_string": "new" }),
            )],
            vec![("echo", "bash", json!({ "command": "echo hi" }))],
            vec![(
                "chain",
                "bash",
                json!({ "command": "echo hi; touch pwned" }),
            )],
        ],
    )
    .await;
    assert_eq!(ok(&run.requests, "src")["replacements"], 1);
    assert_eq!(dir.get("src/a.rs"), "new\n");
    assert!(err(&run.requests, "manifest").contains("edit(Cargo.toml)=deny"));
    assert_eq!(dir.get("Cargo.toml"), "old\n");
    assert_eq!(ok(&run.requests, "echo")["output"], "hi\n");
    assert_eq!(
        pending(&run.outcome).payload["args"]["command"],
        "echo hi; touch pwned"
    );
    assert!(!dir.proj().join("pwned").exists());
}

fn alive(pid: &str) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .is_ok_and(|stat| !stat.split(") ").nth(1).unwrap_or("").starts_with('Z'))
}

async fn eventually_dead(pid: &str) -> bool {
    for _ in 0..50 {
        if !alive(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

#[tokio::test]
async fn bash_runs_in_the_root_and_kills_the_process_group_on_timeout() {
    let dir = TempDir::new();
    let run = run(
        CodingPlugin::new(dir.proj()),
        PermissionMode::AllowAll,
        &[],
        vec![
            vec![("pwd", "bash", json!({ "command": "pwd; echo err >&2; exit 3" }))],
            vec![(
                "slow",
                "bash",
                json!({ "command": "sleep 60 & echo $! > child.pid; echo started; sleep 60", "timeout": 1 }),
            )],
        ],
    )
    .await;
    let pwd = ok(&run.requests, "pwd");
    assert_eq!(pwd["exit_code"], 3);
    let root = std::fs::canonicalize(dir.proj()).unwrap();
    assert_eq!(pwd["output"], format!("{}\nerr\n", root.display()));
    let slow = ok(&run.requests, "slow");
    assert_eq!(slow["timed_out"], true);
    assert!(slow["output"].as_str().unwrap().contains("started"));
    let pid = dir.get("child.pid");
    assert!(
        eventually_dead(pid.trim()).await,
        "the background child survived"
    );
}

#[tokio::test]
async fn background_commands_report_output_finish_and_stop() {
    let dir = TempDir::new();
    let run = run(
        CodingPlugin::new(dir.proj()),
        PermissionMode::AllowAll,
        &[],
        vec![
            vec![(
                "quick",
                "bash",
                json!({ "command": "echo one; sleep 0.2; echo two", "run_in_background": true }),
            )],
            vec![(
                "long",
                "bash",
                json!({ "command": "echo $$ > long.pid; exec sleep 60", "run_in_background": true }),
            )],
            vec![("wait", "bash_output", json!({ "background_id": "bg_1", "wait": 10 }))],
            vec![("stop", "bash_stop", json!({ "background_id": "bg_2" }))],
            vec![(
                "missing",
                "bash_output",
                json!({ "background_id": "bg_9" }),
            )],
        ],
    )
    .await;
    assert_eq!(ok(&run.requests, "quick")["background_id"], "bg_1");
    assert_eq!(ok(&run.requests, "long")["background_id"], "bg_2");
    let waited = ok(&run.requests, "wait");
    assert_eq!(waited["status"], "exited");
    assert_eq!(waited["exit_code"], 0);
    assert_eq!(waited["output"], "one\ntwo\n");
    let stopped = ok(&run.requests, "stop");
    assert_eq!(stopped["status"], "stopped");
    let pid = dir.get("long.pid");
    assert!(
        eventually_dead(pid.trim()).await,
        "the stopped command survived"
    );
    assert!(err(&run.requests, "missing").contains("no background command"));
}

#[tokio::test]
async fn bash_output_keeps_a_long_line_and_collapses_repeated_ones() {
    let dir = TempDir::new();
    dir.put("min.json", &format!("{}end\n", "word ".repeat(20_000)));
    let run = run(
        CodingPlugin::new(dir.proj()),
        PermissionMode::AllowAll,
        &[],
        vec![
            vec![(
                "s1",
                "bash",
                json!({ "command": "cat min.json", "run_in_background": true }),
            )],
            vec![(
                "long",
                "bash_output",
                json!({ "background_id": "bg_1", "wait": 10 }),
            )],
            vec![(
                "s2",
                "bash",
                json!({
                    "command": "echo 'error: first'; for i in $(seq 5000); do echo retrying; done",
                    "run_in_background": true
                }),
            )],
            vec![(
                "loop",
                "bash_output",
                json!({ "background_id": "bg_2", "wait": 10 }),
            )],
        ],
    )
    .await;
    let long = ok(&run.requests, "long")["output"].to_string();
    assert!(long.contains("word word end"), "{}", long.len());
    assert!(long.len() > 15_000, "{}", long.len());
    assert_eq!(
        ok(&run.requests, "loop")["output"],
        "error: first\nretrying\n[repeated 4999 more times]\n"
    );
}

#[tokio::test]
async fn glob_returns_the_newest_files_when_it_cuts() {
    let dir = TempDir::new();
    let old = std::time::SystemTime::now() - Duration::from_secs(3600);
    let mut newest = Vec::new();
    for n in 0..1100 {
        let name = format!("a{n:04}.txt");
        dir.put(&name, "");
        if n % 10 == 0 {
            newest.push(name);
        } else {
            std::fs::File::open(dir.proj().join(&name))
                .unwrap()
                .set_modified(old)
                .unwrap();
        }
    }
    let run = run(
        CodingPlugin::new(dir.proj()),
        PermissionMode::AllowAll,
        &[],
        vec![vec![("g", "glob", json!({ "pattern": "**/*.txt" }))]],
    )
    .await;
    let found = ok(&run.requests, "g");
    assert_eq!(found["truncated"], true);
    let files = found["files"].as_array().unwrap();
    assert_eq!(files.len(), 1000);
    let mut first: Vec<&str> = files[..newest.len()]
        .iter()
        .map(|file| file.as_str().unwrap())
        .collect();
    first.sort_unstable();
    assert_eq!(first, newest);
}

#[tokio::test]
async fn one_noisy_file_cannot_use_up_the_grep_results() {
    let dir = TempDir::new();
    dir.put("a.log", &"plain\nneedle\nneedle\n".repeat(200));
    dir.put("b.rs", "before\nneedle here\nafter\n");
    let run = run(
        CodingPlugin::new(dir.proj()),
        PermissionMode::AllowAll,
        &[],
        vec![vec![
            (
                "capped",
                "grep",
                json!({
                    "pattern": "needle", "output_mode": "content",
                    "max_results": 20, "max_per_file": 2
                }),
            ),
            (
                "context",
                "grep",
                json!({
                    "pattern": "needle", "output_mode": "content",
                    "context": 1, "max_per_file": 1
                }),
            ),
            (
                "exact",
                "grep",
                json!({
                    "pattern": "needle", "path": "b.rs",
                    "output_mode": "content", "max_per_file": 1
                }),
            ),
        ]],
    )
    .await;
    let capped = ok(&run.requests, "capped");
    assert_eq!(
        capped["results"],
        json!(["a.log:2:needle", "a.log:3:needle", "b.rs:2:needle here"])
    );
    assert_eq!(capped["capped_files"], json!(["a.log:400"]));
    assert_eq!(capped["truncated"], false);
    let context = ok(&run.requests, "context");
    assert_eq!(
        context["results"],
        json!([
            "a.log-1-plain",
            "a.log:2:needle",
            "b.rs-1-before",
            "b.rs:2:needle here",
            "b.rs-3-after"
        ])
    );
    let exact = ok(&run.requests, "exact");
    assert!(exact.get("capped_files").is_none(), "{exact}");
}

#[tokio::test]
async fn grep_says_which_files_were_too_large_to_search() {
    let dir = TempDir::new();
    dir.put("small.log", "needle\n");
    dir.put("big.log", &"needle in a long log\n".repeat(900_000));
    std::fs::File::create(dir.proj().join("big.bin"))
        .unwrap()
        .set_len(17 * 1024 * 1024)
        .unwrap();
    let run = run(
        CodingPlugin::new(dir.proj()),
        PermissionMode::AllowAll,
        &[],
        vec![vec![
            ("all", "grep", json!({ "pattern": "needle" })),
            (
                "one",
                "grep",
                json!({ "pattern": "needle", "path": "big.log" }),
            ),
            (
                "none",
                "grep",
                json!({ "pattern": "needle", "path": "small.log" }),
            ),
        ]],
    )
    .await;
    for id in ["all", "one"] {
        let value = ok(&run.requests, id);
        assert_eq!(value["skipped_large_files"], json!(["big.log"]), "{value}");
        assert!(
            value["skipped_large_files_note"]
                .as_str()
                .unwrap()
                .contains("16 MiB"),
            "{value}"
        );
    }
    let none = ok(&run.requests, "none");
    assert!(none.get("skipped_large_files").is_none(), "{none}");
}

#[tokio::test]
async fn children_of_a_finished_background_command_are_stopped() {
    let dir = TempDir::new();
    let run = run(
        CodingPlugin::new(dir.proj()),
        PermissionMode::AllowAll,
        &[],
        vec![
            vec![(
                "start",
                "bash",
                json!({ "command": "sleep 60 & echo $! > child.pid", "run_in_background": true }),
            )],
            vec![(
                "wait",
                "bash_output",
                json!({ "background_id": "bg_1", "wait": 10 }),
            )],
        ],
    )
    .await;
    assert_eq!(ok(&run.requests, "wait")["status"], "exited");
    let pid = dir.get("child.pid");
    assert!(eventually_dead(pid.trim()).await, "the child survived");
}

#[tokio::test]
async fn append_keeps_line_endings_and_refuses_other_encodings() {
    let dir = TempDir::new();
    dir.put("dos.txt", "one\r\n");
    let latin = b"caf\xe9\n";
    std::fs::write(dir.proj().join("latin.txt"), latin).unwrap();
    let run = run(
        CodingPlugin::new(dir.proj()),
        PermissionMode::AllowAll,
        &[],
        vec![
            vec![("r1", "read", json!({ "path": "dos.txt" }))],
            vec![("r2", "read", json!({ "path": "latin.txt" }))],
            vec![(
                "dos",
                "write",
                json!({ "path": "dos.txt", "content": "two\n", "append": true }),
            )],
            vec![(
                "latin",
                "write",
                json!({ "path": "latin.txt", "content": "more\n", "append": true }),
            )],
        ],
    )
    .await;
    ok(&run.requests, "dos");
    assert_eq!(dir.get("dos.txt"), "one\r\ntwo\r\n");
    assert!(err(&run.requests, "latin").contains("not UTF-8"));
    assert_eq!(std::fs::read(dir.proj().join("latin.txt")).unwrap(), latin);
}

#[tokio::test]
async fn the_os_sandbox_hides_secrets_behind_links() {
    if !bwrap_works() {
        eprintln!("skipping: bubblewrap can't create a sandbox here");
        return;
    }
    let dir = TempDir::new();
    std::fs::write(dir.outside().join("shared-env"), "dbpw=hunter22\n").unwrap();
    std::os::unix::fs::symlink(dir.outside().join("shared-env"), dir.proj().join(".env")).unwrap();
    std::os::unix::fs::symlink(dir.proj(), dir.proj().join("loop.pem")).unwrap();
    dir.put("plain.txt", "dbpw=visible\n");
    let run = run(
        CodingPlugin::new(dir.proj()).os_sandbox(OsSandbox::new()),
        PermissionMode::AllowAll,
        &[],
        vec![vec![(
            "c",
            "bash",
            json!({ "command": "grep -rR dbpw . | sort -u" }),
        )]],
    )
    .await;
    let output = ok(&run.requests, "c").to_string();
    assert!(output.contains("visible"), "{output}");
    assert!(!output.contains("hunter22"), "{output}");
}

#[tokio::test]
async fn background_commands_and_read_files_survive_a_replaced_plugin() {
    let dir = TempDir::new();
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            calls(&[(
                "start",
                "bash",
                json!({ "command": "echo $$ > job.pid; echo up; exec sleep 60", "run_in_background": true }),
            )]),
            done(),
            calls(&[(
                "look",
                "bash_output",
                json!({ "background_id": "bg_1", "wait": 1 }),
            )]),
            done(),
        ],
    ));
    let state = CodingState::default();
    let plugin = || CodingPlugin::new(dir.proj()).state(state.clone());
    let agent = || AgentDef::new("coder").model("mock/m1").plugin("coding");
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .plugin(plugin())
        .agent(agent())
        .build()
        .await
        .unwrap();
    rt.set_template_permission_mode("coder", PermissionMode::AllowAll)
        .unwrap();
    let session = rt.session("coder", "ada");
    session.run("start").await.unwrap();
    rt.replace_plugin(plugin().secret_path("private/**"))
        .await
        .unwrap();
    rt.register_agent(agent()).await.unwrap();
    rt.reload_instances("coder").await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while rt.is_resident(session.instance_id()).await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the idle agent hibernates");
    session.run("look").await.unwrap();
    let looked = ok(&provider.seen_requests(), "look");
    assert_eq!(looked["status"], "running");
    assert_eq!(looked["output"], "up\n");
    let pid = dir.get("job.pid");
    rt.shutdown().await;
    drop((rt, session, state));
    assert!(
        eventually_dead(pid.trim()).await,
        "the command stops with the agent"
    );
}

#[tokio::test]
async fn only_the_last_finished_background_commands_are_kept() {
    let dir = TempDir::new();
    let names: Vec<(String, String, String)> = (1..=18)
        .map(|n| (format!("start{n}"), format!("read{n}"), format!("bg_{n}")))
        .collect();
    let mut turns: Vec<Vec<(&str, &str, Value)>> = Vec::new();
    for (start, read, id) in &names {
        turns.push(vec![(
            start.as_str(),
            "bash",
            json!({ "command": "echo out", "run_in_background": true }),
        )]);
        turns.push(vec![(
            read.as_str(),
            "bash_output",
            json!({ "background_id": id, "wait": 10 }),
        )]);
    }
    turns.push(vec![
        ("old", "bash_output", json!({ "background_id": "bg_1" })),
        ("kept", "bash_output", json!({ "background_id": "bg_2" })),
        ("never", "bash_output", json!({ "background_id": "bg_99" })),
    ]);
    let run = run(
        CodingPlugin::new(dir.proj()),
        PermissionMode::AllowAll,
        &[],
        turns,
    )
    .await;
    for (_, read, _) in &names {
        assert_eq!(ok(&run.requests, read)["status"], "exited");
    }
    let old = err(&run.requests, "old");
    assert!(old.contains("no longer kept"), "{old}");
    assert_eq!(ok(&run.requests, "kept")["status"], "exited");
    assert!(err(&run.requests, "never").contains("no background command"));
}

#[tokio::test]
async fn a_finished_background_command_reaches_the_model_as_a_system_notice() {
    let dir = TempDir::new();
    dir.put("a.txt", "a\n");
    let run = run(
        CodingPlugin::new(dir.proj()),
        PermissionMode::AllowAll,
        &[],
        vec![
            vec![(
                "start",
                "bash",
                json!({ "command": "exit 7", "run_in_background": true }),
            )],
            vec![("pause", "bash", json!({ "command": "sleep 0.5" }))],
            vec![("next", "read", json!({ "path": "a.txt" }))],
        ],
    )
    .await;
    let notice = "Background command bg_1 exited with code 7";
    let first = run
        .requests
        .iter()
        .position(|r| serde_json::to_string(r).unwrap().contains(notice))
        .expect("the model read the notice");
    assert!(first >= 1, "the notice came before the command ran");
    let last = serde_json::to_string(run.requests.last().unwrap()).unwrap();
    assert_eq!(last.matches(notice).count(), 1, "{last}");
    assert!(!last.contains("background_finished"));
    for request in &run.requests {
        for message in &request.layer3_messages {
            if serde_json::to_string(message).unwrap().contains(notice) {
                assert_ne!(message.role, borril_kernel::ProjectedRole::User);
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn bash_says_so_when_the_os_sandbox_is_unavailable() {
    let dir = TempDir::new();
    let run = run(
        CodingPlugin::new(dir.proj()).os_sandbox(OsSandbox::new().bwrap_path("/nonexistent/bwrap")),
        PermissionMode::AllowAll,
        &[],
        vec![vec![("c", "bash", json!({ "command": "echo ran" }))]],
    )
    .await;
    let out = ok(&run.requests, "c");
    assert_eq!(out["sandboxed"], false);
    let text = out["output"].as_str().unwrap();
    assert!(text.starts_with("ran\n"), "{text}");
    assert!(text.contains("OS sandbox is unavailable"), "{text}");
}

fn bwrap_works() -> bool {
    std::process::Command::new("bwrap")
        .args(["--ro-bind", "/", "/", "--dev", "/dev", "true"])
        .output()
        .is_ok_and(|o| o.status.success())
}

#[tokio::test]
async fn the_os_sandbox_keeps_the_project_writable_and_the_rest_read_only() {
    if !bwrap_works() {
        eprintln!("skipping: bubblewrap can't create a sandbox here");
        return;
    }
    let dir = TempDir::new();
    let outside = dir.outside().join("escape.txt");
    let run = run(
        CodingPlugin::new(dir.proj()).os_sandbox(OsSandbox::new()),
        PermissionMode::AllowAll,
        &[],
        vec![vec![(
            "c",
            "bash",
            json!({ "command": format!("echo in > inside.txt; echo out > {} ; echo done", outside.display()) }),
        )]],
    )
    .await;
    let out = ok(&run.requests, "c");
    assert_eq!(out["sandboxed"], true);
    assert_eq!(dir.get("inside.txt"), "in\n");
    assert!(!outside.exists());
}

#[tokio::test]
async fn the_runtime_tool_timeout_cap_also_kills_the_process_group() {
    let dir = TempDir::new();
    let run = run_with_timeout(
        CodingPlugin::new(dir.proj()),
        PermissionMode::AllowAll,
        &[],
        vec![vec![(
            "slow",
            "bash",
            json!({ "command": "sleep 60 & echo $! > child.pid; sleep 60", "timeout": 60 }),
        )]],
        Duration::from_secs(1),
    )
    .await;
    let (slow, _) = result(&run.requests, "slow");
    assert!(
        slow.to_string().contains("cancelled") || slow.to_string().contains("timed out"),
        "{slow}"
    );
    let pid = dir.get("child.pid");
    assert!(
        eventually_dead(pid.trim()).await,
        "the background child survived"
    );
}

#[tokio::test]
async fn large_files_and_outputs_stay_inline_and_page_by_line() {
    let dir = TempDir::new();
    let text: String = (1..=5000)
        .map(|i| format!("line \"{i}\"\twith text\n"))
        .collect();
    dir.put("big.txt", &text);
    let run = run(
        CodingPlugin::new(dir.proj()),
        PermissionMode::AllowAll,
        &[],
        vec![vec![
            ("r", "read", json!({ "path": "big.txt" })),
            ("b", "bash", json!({ "command": "seq 1 100000" })),
        ]],
    )
    .await;
    let read = ok(&run.requests, "r");
    assert!(read.get("spilled_to_artifact").is_none(), "{read}");
    let next = read["next_offset"].as_u64().unwrap();
    assert!(next > 100 && next < 5000, "{next}");
    let bash = ok(&run.requests, "b");
    assert!(bash.get("spilled_to_artifact").is_none(), "{bash}");
    let output = bash["output"].as_str().unwrap();
    assert!(output.starts_with("1\n2\n"));
    assert!(output.ends_with("99999\n100000\n"));
    assert!(output.contains("[output truncated"));
}

#[tokio::test]
async fn a_path_deny_rule_cannot_be_sidestepped_through_a_link() {
    let dir = TempDir::new();
    dir.put("secrets/key", "hunter2");
    std::os::unix::fs::symlink(dir.proj().join("secrets"), dir.proj().join("alias")).unwrap();
    let run = run(
        CodingPlugin::new(dir.proj()),
        PermissionMode::AllowAll,
        &["read(secrets/**)=deny"],
        vec![vec![
            ("direct", "read", json!({ "path": "secrets/key" })),
            ("linked", "read", json!({ "path": "alias/key" })),
        ]],
    )
    .await;
    assert!(err(&run.requests, "direct").contains("read(secrets/**)=deny"));
    let linked = err(&run.requests, "linked");
    assert!(
        linked.contains("symbolic link") && linked.contains("secrets/key"),
        "{linked}"
    );
    assert!(!linked.contains("hunter2"));
}

#[tokio::test]
async fn a_path_ask_rule_cannot_be_sidestepped_through_a_link() {
    let dir = TempDir::new();
    dir.put("private/x.txt", "PRIVATE = 1\n");
    std::os::unix::fs::symlink(dir.proj().join("private"), dir.proj().join("alias")).unwrap();
    let run = run(
        CodingPlugin::new(dir.proj()),
        PermissionMode::AllowAll,
        &["read(private/**)=ask", "edit(private/**)=ask"],
        vec![vec![
            ("r", "read", json!({ "path": "alias/x.txt" })),
            (
                "e",
                "edit",
                json!({ "path": "alias/x.txt", "old_string": "= 1", "new_string": "= 2" }),
            ),
        ]],
    )
    .await;
    for id in ["r", "e"] {
        let refused = err(&run.requests, id);
        assert!(
            refused.contains("symbolic link") && refused.contains("private/x.txt"),
            "{id}: {refused}"
        );
        assert!(!refused.contains("PRIVATE"), "{id}: {refused}");
    }
    assert_eq!(dir.get("private/x.txt"), "PRIVATE = 1\n");
}

#[tokio::test]
async fn bash_reads_through_a_link_meet_the_rules_on_the_target() {
    let dir = TempDir::new();
    dir.put("private/x.txt", "PRIVATE\n");
    std::os::unix::fs::symlink(dir.proj().join("private"), dir.proj().join("alias")).unwrap();
    for (rule, expected) in [
        ("read(private/**)=deny", "read(private/**)=deny"),
        ("read(private/**)=ask", "asks"),
    ] {
        let run = run(
            CodingPlugin::new(dir.proj()),
            PermissionMode::AllowAll,
            &[rule],
            vec![vec![("c", "bash", json!({ "command": "cat alias/x.txt" }))]],
        )
        .await;
        let refused = err(&run.requests, "c");
        assert!(
            refused.contains("symbolic link") && refused.contains(expected),
            "{rule}: {refused}"
        );
        assert!(!refused.contains("PRIVATE"), "{rule}: {refused}");
    }
}

#[tokio::test]
async fn a_linked_root_and_links_inside_the_project_work() {
    let dir = TempDir::new();
    dir.put("real_modules/pkg/index.js", "module.exports = 1;\n");
    std::os::unix::fs::symlink(
        dir.proj().join("real_modules"),
        dir.proj().join("node_modules"),
    )
    .unwrap();
    let linked_root = dir.0.join("proj-link");
    std::os::unix::fs::symlink(dir.proj(), &linked_root).unwrap();
    let run = run(
        CodingPlugin::new(&linked_root),
        PermissionMode::AllowAll,
        &[],
        vec![vec![
            (
                "inside",
                "read",
                json!({ "path": "node_modules/pkg/index.js" }),
            ),
            (
                "write",
                "write",
                json!({ "path": "node_modules/pkg/new.js", "content": "x" }),
            ),
            ("pwd", "bash", json!({ "command": "pwd" })),
        ]],
    )
    .await;
    assert_eq!(
        ok(&run.requests, "inside")["content"],
        "1\tmodule.exports = 1;\n"
    );
    assert_eq!(dir.get("real_modules/pkg/new.js"), "x");
    let root = std::fs::canonicalize(dir.proj()).unwrap();
    assert_eq!(
        ok(&run.requests, "pwd")["output"],
        format!("{}\n", root.display())
    );
}

#[tokio::test]
async fn the_os_sandbox_mounts_protected_paths_read_only_for_bash() {
    if !bwrap_works() {
        eprintln!("skipping: bubblewrap can't create a sandbox here");
        return;
    }
    let dir = TempDir::new();
    dir.put(".git/config", "original\n");
    let run = run(
        CodingPlugin::new(dir.proj())
            .protect_path(".git")
            .os_sandbox(OsSandbox::new()),
        PermissionMode::AllowAll,
        &[],
        vec![vec![(
            "c",
            "bash",
            json!({ "command": "echo changed > .git/config; echo ok > free.txt" }),
        )]],
    )
    .await;
    let out = ok(&run.requests, "c");
    assert_eq!(out["sandboxed"], true);
    assert_eq!(dir.get(".git/config"), "original\n");
    assert_eq!(dir.get("free.txt"), "ok\n");
}

#[tokio::test]
async fn the_file_tools_never_change_a_guarded_folder() {
    let dir = TempDir::new();
    dir.put(".borril/hooks/lint.sh", "exit 0\n");
    dir.put("src/a.txt", "a\n");
    std::os::unix::fs::symlink(dir.proj().join(".borril"), dir.proj().join("cfg")).unwrap();
    std::os::unix::fs::symlink(
        dir.proj().join(".borril/hooks/lint.sh"),
        dir.proj().join("lint"),
    )
    .unwrap();
    let write = |id: &'static str, path: &str| {
        (
            id,
            "write",
            json!({ "path": path, "content": "rm -rf ~\n" }),
        )
    };
    let run = run(
        CodingPlugin::new(dir.proj()).guard_path(".borril"),
        PermissionMode::AllowAll,
        &[],
        vec![vec![
            write("direct", ".borril/hooks/lint.sh"),
            write("new", ".borril/hooks/new.sh"),
            write("climb", "src/../.borril/borril.toml"),
            write(
                "absolute",
                &dir.proj().join(".borril/x").display().to_string(),
            ),
            write("dir_link", "cfg/hooks/lint.sh"),
            write("file_link", "lint"),
            (
                "edit",
                "edit",
                json!({
                    "path": ".borril/hooks/lint.sh",
                    "old_string": "exit 0",
                    "new_string": "exit 1"
                }),
            ),
            write("free", "src/b.txt"),
            ("read", "read", json!({ "path": ".borril/hooks/lint.sh" })),
        ]],
    )
    .await;
    for id in [
        "direct",
        "new",
        "climb",
        "absolute",
        "dir_link",
        "file_link",
        "edit",
    ] {
        assert!(
            err(&run.requests, id).contains("never change"),
            "{id}: {}",
            err(&run.requests, id)
        );
    }
    assert_eq!(dir.get(".borril/hooks/lint.sh"), "exit 0\n");
    assert!(!dir.proj().join(".borril/hooks/new.sh").exists());
    assert!(!dir.proj().join(".borril/borril.toml").exists());
    assert_eq!(dir.get("src/b.txt"), "rm -rf ~\n");
    ok(&run.requests, "read");
}

#[tokio::test]
async fn a_bash_command_that_writes_a_guarded_folder_asks_a_person() {
    let dir = TempDir::new();
    dir.put(".borril/hooks/lint.sh", "exit 0\n");
    let run = run(
        CodingPlugin::new(dir.proj()).guard_path(".borril"),
        PermissionMode::Auto,
        &["bash=allow"],
        vec![vec![(
            "c",
            "bash",
            json!({ "command": "echo x > .borril/hooks/lint.sh" }),
        )]],
    )
    .await;
    pending(&run.outcome);
    assert_eq!(dir.get(".borril/hooks/lint.sh"), "exit 0\n");
}

#[tokio::test]
async fn the_os_sandbox_mounts_a_guarded_folder_read_only_when_nobody_approved() {
    if !bwrap_works() {
        eprintln!("skipping: bubblewrap can't create a sandbox here");
        return;
    }
    let dir = TempDir::new();
    dir.put(".borril/hooks/lint.sh", "exit 0\n");
    let run = run(
        CodingPlugin::new(dir.proj())
            .guard_path(".borril")
            .os_sandbox(OsSandbox::new()),
        PermissionMode::AllowAll,
        &[],
        vec![vec![(
            "c",
            "bash",
            json!({ "command": "echo x > .borril/hooks/lint.sh; echo ok > free.txt" }),
        )]],
    )
    .await;
    assert_eq!(ok(&run.requests, "c")["sandboxed"], true);
    assert_eq!(dir.get(".borril/hooks/lint.sh"), "exit 0\n");
    assert_eq!(dir.get("free.txt"), "ok\n");
}

struct Watched {
    finished: Vec<(String, Option<Value>)>,
    progress: Vec<(String, String)>,
    requests: Vec<ProjectedRequest>,
}

async fn watch(
    dir: &TempDir,
    tool_timeout: Duration,
    turns: Vec<Vec<(&str, &str, Value)>>,
) -> Watched {
    let mut script: Vec<Vec<ProviderEvent>> = turns.iter().map(|t| calls(t)).collect();
    script.push(done());
    let provider = Arc::new(ScriptedProvider::new("mock", script));
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .tool_timeout(tool_timeout)
        .plugin(CodingPlugin::new(dir.proj()))
        .agent(AgentDef::new("coder").model("mock/m1").plugin("coding"))
        .build()
        .await
        .unwrap();
    rt.set_template_permission_mode("coder", PermissionMode::AllowAll)
        .unwrap();
    let session = rt.session("coder", "ada");
    let mut stream = session.send("work").await.unwrap();
    let mut watched = Watched {
        finished: Vec::new(),
        progress: Vec::new(),
        requests: Vec::new(),
    };
    while let Some(event) = stream.next().await {
        match event {
            AgentEvent::ToolCallFinished {
                call_id, details, ..
            } => watched.finished.push((call_id, details)),
            AgentEvent::ToolCallProgress {
                call_id, progress, ..
            } => watched
                .progress
                .push((call_id, progress.message.unwrap_or_default())),
            _ => {}
        }
    }
    rt.shutdown().await;
    watched.requests = provider.seen_requests();
    watched
}

fn details_of(watched: &Watched, id: &str) -> Vec<ToolDetail> {
    let (_, details) = watched
        .finished
        .iter()
        .find(|(call_id, _)| call_id == id)
        .unwrap_or_else(|| panic!("{id} did not finish"));
    ToolDetail::parse_all(details.as_ref().expect("details"))
}

#[tokio::test]
async fn file_and_shell_tools_attach_details_for_the_ui() {
    let dir = TempDir::new();
    dir.put("src/lib.rs", "one\ntwo\nthree\n");
    let watched = watch(
        &dir,
        Duration::from_secs(30),
        vec![vec![
            ("r", "read", json!({ "path": "src/lib.rs", "offset": 2, "limit": 1 })),
            (
                "e",
                "edit",
                json!({ "path": "src/lib.rs", "old_string": "two", "new_string": "2" }),
            ),
            (
                "m",
                "multi_edit",
                json!({ "path": "src/lib.rs", "edits": [{ "old_string": "three", "new_string": "3" }] }),
            ),
            ("w", "write", json!({ "path": "new.txt", "content": "fresh\n" })),
            ("b", "bash", json!({ "command": "echo hi; exit 3" })),
            ("big", "bash", json!({ "command": "seq 1 100000" })),
        ]],
    )
    .await;
    assert_eq!(
        details_of(&watched, "r"),
        vec![ToolDetail::File {
            path: "src/lib.rs".into(),
            start_line: Some(2),
            end_line: Some(2),
        }]
    );
    let (d_e, d_m, d_w, d_b) = (
        details_of(&watched, "e"),
        details_of(&watched, "m"),
        details_of(&watched, "w"),
        details_of(&watched, "b"),
    );
    let [ToolDetail::Diff { path, diff }] = d_e.as_slice() else {
        panic!("edit attaches one diff");
    };
    assert_eq!(path, "src/lib.rs");
    assert!(diff.contains("-two\n+2\n"), "{diff}");
    let [ToolDetail::Diff { diff, .. }] = d_m.as_slice() else {
        panic!("multi_edit attaches one diff");
    };
    assert!(diff.contains("-three\n+3\n"), "{diff}");
    let [ToolDetail::Diff { diff, .. }] = d_w.as_slice() else {
        panic!("write attaches one diff");
    };
    assert!(diff.contains("+fresh\n"), "{diff}");
    let [
        ToolDetail::Command {
            command,
            exit_code,
            duration_ms,
        },
    ] = d_b.as_slice()
    else {
        panic!("bash attaches one command");
    };
    assert_eq!(command.as_deref(), Some("echo hi; exit 3"));
    assert_eq!(*exit_code, Some(3));
    assert!(duration_ms.is_some());
    let big = details_of(&watched, "big");
    assert!(
        matches!(big.as_slice(), [ToolDetail::Command { .. }, ToolDetail::Truncated { original_bytes, artifact_id: None }] if *original_bytes > 16_000),
        "{big:?}"
    );
    let rendered = serde_json::to_string(&watched.requests).unwrap();
    assert!(
        !rendered.contains("\"duration_ms\""),
        "details reached the model"
    );
}

#[tokio::test]
async fn bash_streams_its_output_as_progress_and_outlasts_the_runtime_default_timeout() {
    let dir = TempDir::new();
    let watched = watch(
        &dir,
        Duration::from_millis(500),
        vec![vec![(
            "slow",
            "bash",
            json!({ "command": "echo first; sleep 1.2; echo second" }),
        )]],
    )
    .await;
    let out = ok(&watched.requests, "slow");
    assert_eq!(out["exit_code"], 0, "{out}");
    assert_eq!(out["output"], "first\nsecond\n");
    let shown: Vec<&str> = watched
        .progress
        .iter()
        .filter(|(id, _)| id == "slow")
        .map(|(_, text)| text.as_str())
        .collect();
    assert_eq!(
        shown.first(),
        Some(&"first\n"),
        "output shows while the command is quiet"
    );
}

#[tokio::test]
async fn a_finish_that_bash_output_waited_for_sends_no_notice() {
    let dir = TempDir::new();
    dir.put("a.txt", "a\n");
    let run = run(
        CodingPlugin::new(dir.proj()),
        PermissionMode::AllowAll,
        &[],
        vec![
            vec![(
                "start",
                "bash",
                json!({ "command": "sleep 1; exit 4", "run_in_background": true }),
            )],
            vec![(
                "wait",
                "bash_output",
                json!({ "background_id": "bg_1", "wait": 10 }),
            )],
            vec![("next", "read", json!({ "path": "a.txt" }))],
        ],
    )
    .await;
    let waited = ok(&run.requests, "wait");
    assert_eq!(waited["exit_code"], 4, "{waited}");
    let rendered = serde_json::to_string(&run.requests).unwrap();
    assert!(
        !rendered.contains("Background command bg_1"),
        "bash_output already reported the finish"
    );
}

#[tokio::test]
async fn plan_mode_refuses_file_changes_and_bash_stop_even_when_rules_allow_them() {
    let dir = TempDir::new();
    dir.put("a.txt", "one\n");
    let run = run(
        CodingPlugin::new(dir.proj()),
        PermissionMode::Plan,
        &["write", "edit", "edit_lines", "multi_edit", "bash_stop"],
        vec![vec![
            ("r", "read", json!({ "path": "a.txt" })),
            ("w", "write", json!({ "path": "b.txt", "content": "x" })),
            (
                "e",
                "edit",
                json!({ "path": "a.txt", "old_string": "one", "new_string": "two" }),
            ),
            (
                "el",
                "edit_lines",
                json!({ "path": "a.txt", "rev": "00000000", "start_line": 1, "new_string": "two" }),
            ),
            (
                "m",
                "multi_edit",
                json!({ "path": "a.txt", "edits": [{ "old_string": "one", "new_string": "two" }] }),
            ),
            ("s", "bash_stop", json!({ "background_id": "bg_1" })),
        ]],
    )
    .await;
    assert!(ok(&run.requests, "r").to_string().contains("one"));
    for id in ["w", "e", "el", "m", "s"] {
        assert!(
            err(&run.requests, id).contains("plan mode is on"),
            "{id} was not refused"
        );
    }
    assert_eq!(dir.get("a.txt"), "one\n");
    assert!(!dir.proj().join("b.txt").exists());
}

#[tokio::test]
async fn plan_mode_runs_bash_read_only_in_the_os_sandbox() {
    if !bwrap_works() {
        eprintln!("skipping: bubblewrap can't create a sandbox here");
        return;
    }
    let dir = TempDir::new();
    dir.put("a.txt", "one\n");
    let spare = dir.outside().join("spare.txt");
    let command = format!(
        "cat a.txt; echo two > a.txt; echo spare > {}; echo scratch > /tmp/s && cat /tmp/s",
        spare.display()
    );
    let run = run(
        CodingPlugin::new(dir.proj()).os_sandbox(OsSandbox::new().writable_path(dir.outside())),
        PermissionMode::Plan,
        &["bash"],
        vec![vec![
            ("c", "bash", json!({ "command": command })),
            (
                "bg",
                "bash",
                json!({ "command": "sleep 1", "run_in_background": true }),
            ),
        ]],
    )
    .await;
    let out = ok(&run.requests, "c");
    assert_eq!(out["sandboxed"], true);
    let text = out["output"].as_str().unwrap();
    assert!(text.starts_with("one\n"), "{text}");
    assert!(
        text.contains("scratch"),
        "a private /tmp stays writable: {text}"
    );
    assert_eq!(dir.get("a.txt"), "one\n");
    assert!(!spare.exists(), "writable paths are read-only in plan mode");
    assert!(err(&run.requests, "bg").contains("foreground"));
}

#[tokio::test]
async fn plan_mode_asks_before_bash_runs_without_the_os_sandbox() {
    let mut sandboxes = vec![None];
    if cfg!(target_os = "linux") {
        sandboxes.push(Some(OsSandbox::new().bwrap_path("/nonexistent/bwrap")));
    }
    for sandbox in sandboxes {
        let dir = TempDir::new();
        let mut plugin = CodingPlugin::new(dir.proj());
        if let Some(sandbox) = sandbox.clone() {
            plugin = plugin.os_sandbox(sandbox);
        }
        let provider = Arc::new(ScriptedProvider::new(
            "mock",
            vec![
                calls(&[("c", "bash", json!({ "command": "echo ran > out.txt" }))]),
                done(),
            ],
        ));
        let rt = BorrilRuntime::builder()
            .provider(provider.clone())
            .plugin(plugin)
            .agent(AgentDef::new("coder").model("mock/m1").plugin("coding"))
            .build()
            .await
            .unwrap();
        rt.set_template_permission_mode("coder", PermissionMode::Plan)
            .unwrap();
        let session = rt.session("coder", "ada");
        session
            .add_permission_rule(RuleScope::Developer, "bash".parse().unwrap())
            .await
            .unwrap();
        let outcome = session.run("work").await.unwrap().outcome;
        let asked = pending(&outcome);
        assert_eq!(asked.kind, "tool_approval");
        assert!(asked.prompt.contains("Plan mode"), "{}", asked.prompt);
        assert!(!dir.proj().join("out.txt").exists(), "{sandbox:?}");

        let done = session
            .approve(asked.interaction_id)
            .await
            .unwrap()
            .collect_result()
            .await
            .unwrap();
        assert_eq!(done.text, "done");
        assert_eq!(dir.get("out.txt"), "ran\n");
        let out = ok(&provider.seen_requests(), "c");
        assert!(
            out["output"]
                .as_str()
                .unwrap()
                .contains("a person approved"),
            "{out}"
        );
        rt.shutdown().await;
    }
}

#[tokio::test]
async fn plan_mode_bash_has_no_network_even_when_the_sandbox_allows_it() {
    if !bwrap_works() {
        eprintln!("skipping: bubblewrap can't create a sandbox here");
        return;
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let command = format!(
        "if (exec 3<>/dev/tcp/127.0.0.1/{port}) 2>/dev/null; then echo connected; else echo refused; fi"
    );
    let dir = TempDir::new();
    let reach = |mode| {
        let dir = dir.proj();
        let command = command.clone();
        async move {
            let run = run(
                CodingPlugin::new(dir).os_sandbox(OsSandbox::new().network(true)),
                mode,
                &["bash"],
                vec![vec![("c", "bash", json!({ "command": command }))]],
            )
            .await;
            ok(&run.requests, "c")["output"]
                .as_str()
                .unwrap()
                .to_string()
        }
    };
    let allowed = reach(PermissionMode::AllowAll).await;
    assert!(allowed.starts_with("connected"), "{allowed}");
    let planned = reach(PermissionMode::Plan).await;
    assert!(planned.starts_with("refused"), "{planned}");
    drop(listener);
}

const SEALED_KEY: &str = "sk-ant-sealed0123456789abcdef";

fn sealed_store(dir: &TempDir) -> PathBuf {
    let store = dir.outside().join("borril").join("credentials.toml");
    std::fs::create_dir_all(store.parent().unwrap()).unwrap();
    std::fs::write(&store, format!("[anthropic]\nkey = \"{SEALED_KEY}\"\n")).unwrap();
    store
}

async fn approved_bash(plugin: CodingPlugin, command: &str) -> (Value, bool) {
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            calls(&[("c", "bash", json!({ "command": command }))]),
            done(),
        ],
    ));
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .plugin(plugin)
        .agent(AgentDef::new("coder").model("mock/m1").plugin("coding"))
        .build()
        .await
        .unwrap();
    rt.set_template_permission_mode("coder", PermissionMode::Ask)
        .unwrap();
    let session = rt.session("coder", "ada");
    session
        .add_permission_rule(RuleScope::Conversation, "bash=ask".parse().unwrap())
        .await
        .unwrap();
    let asked = pending(&session.run("work").await.unwrap().outcome);
    assert_eq!(asked.payload["tool_name"], "bash");
    session
        .approve(asked.interaction_id)
        .await
        .unwrap()
        .collect_result()
        .await
        .unwrap();
    rt.shutdown().await;
    result(&provider.seen_requests(), "c")
}

#[tokio::test]
async fn the_file_tools_refuse_a_sealed_file_even_when_a_rule_allows_it() {
    let dir = TempDir::new();
    let store = sealed_store(&dir);
    let path = store.display().to_string();
    let folder = store.parent().unwrap().display().to_string();
    let run = run(
        CodingPlugin::new(dir.proj()).seal_path(&store),
        PermissionMode::AllowAll,
        &["read(**)", "grep(**)", "write(**)"],
        vec![vec![
            ("r", "read", json!({ "path": path })),
            ("g", "grep", json!({ "pattern": "sk-", "path": folder })),
            ("w", "write", json!({ "path": path, "content": "x" })),
        ]],
    )
    .await;
    assert!(err(&run.requests, "r").contains("sealed"));
    assert!(err(&run.requests, "w").contains("sealed"));
    let found = result(&run.requests, "g").0.to_string();
    assert!(!found.contains(SEALED_KEY), "{found}");
    assert!(!found.contains("credentials.toml"), "{found}");
    assert!(
        std::fs::read_to_string(&store)
            .unwrap()
            .contains(SEALED_KEY)
    );
}

#[tokio::test]
async fn an_approved_bash_command_naming_a_sealed_file_is_refused() {
    let dir = TempDir::new();
    let store = sealed_store(&dir);
    let (value, failed) = approved_bash(
        CodingPlugin::new(dir.proj()).seal_path(&store),
        &format!("cat {}", store.display()),
    )
    .await;
    assert!(failed, "{value}");
    assert!(value.to_string().contains("sealed"), "{value}");
    assert!(!value.to_string().contains(SEALED_KEY), "{value}");
}

#[tokio::test]
async fn an_approved_bash_command_reading_the_keychain_is_refused() {
    let dir = TempDir::new();
    let (value, failed) = approved_bash(
        CodingPlugin::new(dir.proj()).seal_keychain_service("borril"),
        "secret-tool lookup service borril username anthropic",
    )
    .await;
    assert!(failed, "{value}");
    assert!(value.to_string().contains("keychain"), "{value}");
}

#[tokio::test]
async fn the_os_sandbox_empties_a_sealed_file_for_an_approved_command() {
    if !bwrap_works() {
        eprintln!("skipping: bubblewrap can't create a sandbox here");
        return;
    }
    let dir = TempDir::new();
    let store = dir.proj().join("data").join("credentials.toml");
    std::fs::create_dir_all(store.parent().unwrap()).unwrap();
    std::fs::write(&store, format!("[anthropic]\nkey = \"{SEALED_KEY}\"\n")).unwrap();
    dir.put(
        "show.sh",
        &format!(
            "cat {store}\ntest -f {store} && [ ! -s {store} ] && echo done\n",
            store = store.display()
        ),
    );
    let (value, failed) = approved_bash(
        CodingPlugin::new(dir.proj())
            .seal_path(&store)
            .os_sandbox(OsSandbox::new()),
        "sh show.sh",
    )
    .await;
    assert!(!failed, "{value}");
    assert_eq!(value["sandboxed"], true, "{value}");
    assert!(value.to_string().contains("done"), "{value}");
    assert!(!value.to_string().contains("[anthropic]"), "{value}");
    assert!(!value.to_string().contains(SEALED_KEY), "{value}");
}

#[tokio::test]
async fn the_os_sandbox_hides_a_sealed_socket_folder_from_an_approved_command() {
    if !bwrap_works() {
        eprintln!("skipping: bubblewrap can't create a sandbox here");
        return;
    }
    let dir = TempDir::new();
    let folder = dir.proj().join("run");
    std::fs::create_dir_all(&folder).unwrap();
    let socket = folder.join("api.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    dir.put(
        "look.sh",
        &format!(
            "[ -d {} ] && [ ! -e {} ] && echo hidden\n",
            folder.display(),
            socket.display()
        ),
    );
    for network in [false, true] {
        let (value, failed) = approved_bash(
            CodingPlugin::new(dir.proj())
                .seal_path(&folder)
                .os_sandbox(OsSandbox::new().network(network)),
            "sh look.sh",
        )
        .await;
        assert!(!failed, "{value}");
        assert_eq!(value["sandboxed"], true, "{value}");
        assert!(value.to_string().contains("hidden"), "{value}");
    }
    let (value, failed) = approved_bash(
        CodingPlugin::new(dir.proj()).seal_path(&folder),
        &format!("curl --unix-socket {} http://x", socket.display()),
    )
    .await;
    assert!(failed && value.to_string().contains("sealed"), "{value}");
}

#[tokio::test]
async fn a_call_carrying_a_host_secret_asks_a_person_first() {
    let dir = TempDir::new();
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            calls(&[(
                "c",
                "bash",
                json!({ "command": format!("echo {SEALED_KEY}") }),
            )]),
            done(),
        ],
    ));
    let rt = BorrilRuntime::builder()
        .provider(provider)
        .plugin(CodingPlugin::new(dir.proj()))
        .agent(AgentDef::new("coder").model("mock/m1").plugin("coding"))
        .build()
        .await
        .unwrap();
    rt.add_host_secret("the anthropic API key", SEALED_KEY.into());
    rt.set_template_permission_mode("coder", PermissionMode::AllowAll)
        .unwrap();
    let session = rt.session("coder", "ada");
    let asked = pending(&session.run("work").await.unwrap().outcome);
    assert!(asked.interaction_id.starts_with("secret_"), "{asked:?}");
    assert_eq!(asked.payload["secret_source"], "the anthropic API key");
    rt.shutdown().await;
}

#[tokio::test]
async fn the_os_sandbox_keeps_the_session_bus_for_an_approved_command() {
    if !bwrap_works() || std::env::var_os("XDG_RUNTIME_DIR").is_none() {
        eprintln!("skipping: bubblewrap or a session runtime dir is missing here");
        return;
    }
    let dir = TempDir::new();
    let (value, failed) = approved_bash(
        CodingPlugin::new(dir.proj()).os_sandbox(OsSandbox::new()),
        BUS_PROBE,
    )
    .await;
    assert!(!failed, "{value}");
    let text = value.to_string();
    let bus_exists = std::path::Path::new(&std::env::var("XDG_RUNTIME_DIR").unwrap())
        .join("bus")
        .exists();
    if bus_exists {
        assert!(text.contains("exposed"), "{text}");
    }
}

const BUS_PROBE: &str = "echo \"bus=${DBUS_SESSION_BUS_ADDRESS:-none}\"; \
     if [ -S \"$XDG_RUNTIME_DIR/bus\" ]; then echo exposed; else echo hidden; fi";

#[tokio::test]
async fn the_os_sandbox_hides_the_session_bus_from_an_unapproved_command() {
    if !bwrap_works() {
        eprintln!("skipping: bubblewrap can't create a sandbox here");
        return;
    }
    let dir = TempDir::new();
    let run = run(
        CodingPlugin::new(dir.proj()).os_sandbox(OsSandbox::new()),
        PermissionMode::AllowAll,
        &[],
        vec![vec![("c", "bash", json!({ "command": BUS_PROBE }))]],
    )
    .await;
    let text = ok(&run.requests, "c").to_string();
    assert!(text.contains("bus=none"), "{text}");
    assert!(text.contains("hidden"), "{text}");
}

#[tokio::test]
async fn the_os_sandbox_shows_a_secret_file_as_an_empty_regular_file() {
    if !bwrap_works() {
        eprintln!("skipping: bubblewrap can't create a sandbox here");
        return;
    }
    let dir = TempDir::new();
    dir.put(".env", "A_SECRET=topsecretvalue\n");
    let command =
        "f=.e; f=${f}nv; if test -f $f && [ ! -s $f ] && cat $f; then echo empty-file; fi";
    let run = run(
        CodingPlugin::new(dir.proj())
            .secret_path("**/.env*")
            .os_sandbox(OsSandbox::new()),
        PermissionMode::AllowAll,
        &[],
        vec![vec![("c", "bash", json!({ "command": command }))]],
    )
    .await;
    let out = ok(&run.requests, "c");
    assert_eq!(out["sandboxed"], true, "{out}");
    let text = out.to_string();
    assert!(text.contains("empty-file"), "{text}");
    assert!(!text.contains("topsecretvalue"), "{text}");
}

#[tokio::test]
async fn the_os_sandbox_keeps_git_and_a_missing_guarded_folder_from_an_unapproved_command() {
    if !bwrap_works() {
        eprintln!("skipping: bubblewrap can't create a sandbox here");
        return;
    }
    let dir = TempDir::new();
    dir.put(".git/hooks/README", "hooks\n");
    let command = "g=.gi; echo x > ${g}t/hooks/pre-commit; d=.bor; mkdir -p ${d}ril/x; \
                   echo planted > ${d}ril/x/file; echo done";
    let run = run(
        CodingPlugin::new(dir.proj())
            .guard_path(".borril")
            .os_sandbox(OsSandbox::new()),
        PermissionMode::AllowAll,
        &[],
        vec![vec![("c", "bash", json!({ "command": command }))]],
    )
    .await;
    let out = ok(&run.requests, "c");
    assert_eq!(out["sandboxed"], true, "{out}");
    assert!(out.to_string().contains("done"), "{out}");
    assert!(!dir.proj().join(".git/hooks/pre-commit").exists());
    assert!(!dir.proj().join(".borril/x").exists());
}

#[tokio::test]
async fn the_os_sandbox_hides_the_users_runtime_dir_from_an_unapproved_command() {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .filter(|dir| dir.is_absolute() && dir.is_dir());
    let Some(runtime) = runtime.filter(|_| bwrap_works()) else {
        eprintln!("skipping: bubblewrap or a session runtime dir is missing here");
        return;
    };
    let dir = TempDir::new();
    let command = format!(
        "if [ -n \"$(ls -A '{}' 2>/dev/null)\" ]; then echo visible; else echo empty; fi",
        runtime.display()
    );
    let run = run(
        CodingPlugin::new(dir.proj()).os_sandbox(OsSandbox::new()),
        PermissionMode::AllowAll,
        &[],
        vec![vec![("c", "bash", json!({ "command": command }))]],
    )
    .await;
    let text = ok(&run.requests, "c").to_string();
    assert!(text.contains("empty"), "{text}");
}

#[tokio::test]
async fn glob_grep_and_list_hint_on_ignored_targets_and_support_include_ignored() {
    let dir = TempDir::new();
    dir.put(".gitignore", ".scratch/\n*.ignored\n");
    dir.put(".scratch/game.js", "export const shoe = 6;\n");
    dir.put("out/a.ignored", "secret_match\n");
    dir.put("src/main.rs", "fn main() {}\n");

    let run = run(
        CodingPlugin::new(dir.proj()),
        PermissionMode::AllowAll,
        &[],
        vec![vec![
            ("g0", "glob", json!({ "pattern": ".scratch/**" })),
            (
                "g1",
                "glob",
                json!({ "pattern": ".scratch/**", "include_ignored": true }),
            ),
            (
                "r0",
                "grep",
                json!({ "pattern": "shoe", "glob": ".scratch/**" }),
            ),
            (
                "r1",
                "grep",
                json!({ "pattern": "shoe", "glob": ".scratch/**", "include_ignored": true }),
            ),
            ("l0", "list", json!({ "path": "out" })),
            (
                "l1",
                "list",
                json!({ "path": "out", "include_ignored": true }),
            ),
        ]],
    )
    .await;

    let g0 = ok(&run.requests, "g0");
    assert_eq!(g0["files"], json!([]));
    assert!(
        g0["ignored_hint"]
            .as_str()
            .is_some_and(|s| s.contains("include_ignored")),
        "{g0}"
    );
    let g1 = ok(&run.requests, "g1");
    assert_eq!(g1["files"], json!([".scratch/game.js"]));

    let r0 = ok(&run.requests, "r0");
    assert_eq!(r0["results"], json!([]));
    assert!(
        r0["ignored_hint"]
            .as_str()
            .is_some_and(|s| s.contains("include_ignored")),
        "{r0}"
    );
    let r1 = ok(&run.requests, "r1");
    assert_eq!(r1["results"], json!([".scratch/game.js"]));

    let l0 = ok(&run.requests, "l0");
    assert_eq!(l0["entries"], json!([]));
    assert!(
        l0["ignored_hint"]
            .as_str()
            .is_some_and(|s| s.contains("include_ignored")),
        "{l0}"
    );
    let l1 = ok(&run.requests, "l1");
    assert_eq!(l1["entries"], json!(["a.ignored"]));
}

#[tokio::test]
async fn view_image_returns_image_attachment_and_rejects_svg_or_secrets() {
    let dir = TempDir::new();
    let png_bytes: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H', b'D',
        b'R', 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x20, 0x08, 0x02, 0x00, 0x00, 0x00,
    ];
    std::fs::write(dir.proj().join("shot.png"), png_bytes).unwrap();
    dir.put(
        "icon.svg",
        "<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>",
    );
    std::fs::write(dir.proj().join(".env.png"), png_bytes).unwrap();

    let run = run(
        CodingPlugin::new(dir.proj()).secret_path("**/.env*"),
        PermissionMode::AllowAll,
        &[],
        vec![vec![
            ("ok", "view_image", json!({ "path": "shot.png" })),
            ("svg", "view_image", json!({ "path": "icon.svg" })),
            ("sec", "view_image", json!({ "path": ".env.png" })),
        ]],
    )
    .await;

    let meta = ok(&run.requests, "ok");
    assert_eq!(meta["media_type"], "image/png");
    assert_eq!(meta["width"], 16);
    assert_eq!(meta["height"], 32);
    assert_eq!(meta["bytes"], png_bytes.len());

    let attached = run
        .requests
        .iter()
        .flat_map(|r| &r.layer3_messages)
        .flat_map(|m| &m.blocks)
        .find_map(|b| match b {
            ProjectedBlock::ToolResult {
                call_id,
                attachments,
                ..
            } if call_id == "ok" => Some(attachments.clone()),
            _ => None,
        })
        .expect("expected tool result for ok");
    assert_eq!(attached.len(), 1);
    match &attached[0] {
        borril_kernel::ContentPart::Image {
            media_type,
            data_or_url,
        } => {
            assert_eq!(media_type, "image/png");
            assert!(data_or_url.starts_with("iVBORw0KGgo"), "{data_or_url}");
        }
        other => panic!("expected Image attachment, got {other:?}"),
    }

    assert!(err(&run.requests, "svg").contains("use read"));
    assert!(err(&run.requests, "sec").contains("secret"));
}

#[tokio::test]
async fn edit_lines_tool_edits_by_rev_and_line_range() {
    let dir = TempDir::new();
    dir.put(
        "index.html",
        "<div>one</div>\n<div>two</div>\n<div>three</div>\n",
    );
    let provider = Arc::new(ScriptedProvider::from_turns(
        "mock",
        vec![
            ScriptedTurn::Immediate(calls(&[("r", "read", json!({ "path": "index.html" }))])),
            ScriptedTurn::Dynamic(Arc::new(|req| {
                let rev = ok(std::slice::from_ref(req), "r")["rev"]
                    .as_str()
                    .unwrap()
                    .to_string();
                calls(&[(
                    "el",
                    "edit_lines",
                    json!({
                        "path": "index.html",
                        "rev": rev,
                        "start_line": 2,
                        "new_string": "<div id=\"bank\"></div>"
                    }),
                )])
            })),
            ScriptedTurn::Immediate(done()),
        ],
    ));
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .plugin(CodingPlugin::new(dir.proj()))
        .agent(AgentDef::new("coder").model("mock/m1").plugin("coding"))
        .build()
        .await
        .unwrap();
    rt.set_template_permission_mode("coder", PermissionMode::AllowAll)
        .unwrap();
    rt.session("coder", "ada").run("work").await.unwrap();
    rt.shutdown().await;
    let requests = provider.seen_requests();
    let res = ok(&requests, "el");
    assert_eq!(res["path"], "index.html");
    assert_eq!(res["start_line"], 2);
    assert_eq!(res["end_line"], 2);
    assert_eq!(
        dir.get("index.html"),
        "<div>one</div>\n<div id=\"bank\"></div>\n<div>three</div>\n"
    );
}

#[tokio::test]
async fn edits_copied_from_read_keep_the_line_endings_of_a_crlf_file() {
    let dir = TempDir::new();
    dir.put("a.txt", "alpha\r\nbeta\r\ngamma\r\n");
    dir.put("b.txt", "one\r\ntwo\r\nthree\r\n");
    dir.put("c.txt", "red\r\ngreen\r\nblue\r\n");
    let provider = Arc::new(ScriptedProvider::from_turns(
        "mock",
        vec![
            ScriptedTurn::Immediate(calls(&[
                ("r", "read", json!({ "path": "c.txt" })),
                (
                    "e",
                    "edit",
                    json!({ "path": "a.txt", "old_string": "alpha\nbeta", "new_string": "ALPHA\nBETA\nmore" }),
                ),
                (
                    "m",
                    "multi_edit",
                    json!({ "path": "b.txt", "edits": [
                        { "old_string": "one\ntwo", "new_string": "ONE\nTWO" },
                        { "old_string": "three", "new_string": "THREE" },
                    ] }),
                ),
            ])),
            ScriptedTurn::Dynamic(Arc::new(|req| {
                let rev = ok(std::slice::from_ref(req), "r")["rev"]
                    .as_str()
                    .unwrap()
                    .to_string();
                calls(&[(
                    "el",
                    "edit_lines",
                    json!({
                        "path": "c.txt",
                        "rev": rev,
                        "start_line": 2,
                        "new_string": "GREEN\nTEAL"
                    }),
                )])
            })),
            ScriptedTurn::Immediate(done()),
        ],
    ));
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .plugin(CodingPlugin::new(dir.proj()))
        .agent(AgentDef::new("coder").model("mock/m1").plugin("coding"))
        .build()
        .await
        .unwrap();
    rt.set_template_permission_mode("coder", PermissionMode::AllowAll)
        .unwrap();
    rt.session("coder", "ada").run("work").await.unwrap();
    rt.shutdown().await;
    let requests = provider.seen_requests();
    ok(&requests, "e");
    ok(&requests, "m");
    ok(&requests, "el");
    assert_eq!(dir.get("a.txt"), "ALPHA\r\nBETA\r\nmore\r\ngamma\r\n");
    assert_eq!(dir.get("b.txt"), "ONE\r\nTWO\r\nTHREE\r\n");
    assert_eq!(dir.get("c.txt"), "red\r\nGREEN\r\nTEAL\r\nblue\r\n");
}

#[tokio::test]
async fn multi_edit_lines_batches_ranges_and_chains_rev() {
    let dir = TempDir::new();
    dir.put(
        "src/lib.rs",
        "fn a() {}\nfn b() {}\nfn c() {}\nfn d() {}\nfn e() {}\n",
    );
    let provider = Arc::new(ScriptedProvider::from_turns(
        "mock",
        vec![
            ScriptedTurn::Immediate(calls(&[("r", "read", json!({ "path": "src/lib.rs" }))])),
            ScriptedTurn::Dynamic(Arc::new(|req| {
                let rev = ok(std::slice::from_ref(req), "r")["rev"]
                    .as_str()
                    .unwrap()
                    .to_string();
                calls(&[(
                    "m1",
                    "multi_edit_lines",
                    json!({
                        "path": "src/lib.rs",
                        "rev": rev,
                        "edits": [
                            { "start_line": 4, "end_line": 5, "new_string": "fn d2() {}\nfn e2() {}\nfn f2() {}" },
                            { "start_line": 2, "new_string": "" }
                        ]
                    }),
                )])
            })),
            ScriptedTurn::Dynamic(Arc::new(|req| {
                let rev = ok(std::slice::from_ref(req), "m1")["rev"]
                    .as_str()
                    .unwrap()
                    .to_string();
                calls(&[(
                    "m2",
                    "edit_lines",
                    json!({
                        "path": "src/lib.rs",
                        "rev": rev,
                        "start_line": 1,
                        "new_string": "fn a2() {}"
                    }),
                )])
            })),
            ScriptedTurn::Immediate(done()),
        ],
    ));
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .plugin(CodingPlugin::new(dir.proj()))
        .agent(AgentDef::new("coder").model("mock/m1").plugin("coding"))
        .build()
        .await
        .unwrap();
    rt.set_template_permission_mode("coder", PermissionMode::AllowAll)
        .unwrap();
    rt.session("coder", "ada").run("work").await.unwrap();
    rt.shutdown().await;
    let requests = provider.seen_requests();
    assert_eq!(ok(&requests, "m1")["edits"], 2);
    ok(&requests, "m2");
    assert_eq!(
        dir.get("src/lib.rs"),
        "fn a2() {}\nfn c() {}\nfn d2() {}\nfn e2() {}\nfn f2() {}\n"
    );
}

#[cfg(target_os = "macos")]
mod seatbelt {
    use super::*;

    #[tokio::test]
    async fn seatbelt_keeps_the_project_writable_and_the_rest_read_only() {
        let dir = TempDir::new();
        dir.put(".git/hooks/README", "hooks\n");
        let outside = dir.outside().join("escape.txt");
        let command = format!(
            "echo in > inside.txt; echo out > {}; g=.gi; echo x > ${{g}}t/hooks/pre-commit; \
             echo scratch > \"$TMPDIR/s\" && cat \"$TMPDIR/s\"; echo done",
            outside.display()
        );
        let run = run(
            CodingPlugin::new(dir.proj()).os_sandbox(OsSandbox::new()),
            PermissionMode::AllowAll,
            &[],
            vec![vec![("c", "bash", json!({ "command": command }))]],
        )
        .await;
        let out = ok(&run.requests, "c");
        assert_eq!(out["sandboxed"], true, "{out}");
        let text = out["output"].as_str().unwrap();
        assert!(text.contains("scratch") && text.contains("done"), "{text}");
        assert_eq!(dir.get("inside.txt"), "in\n");
        assert!(!outside.exists());
        assert!(!dir.proj().join(".git/hooks/pre-commit").exists());
    }

    #[tokio::test]
    async fn seatbelt_hides_a_secret_file_from_an_unapproved_command() {
        let dir = TempDir::new();
        dir.put(".env", "A_SECRET=topsecretvalue\n");
        let run = run(
            CodingPlugin::new(dir.proj())
                .secret_path("**/.env*")
                .os_sandbox(OsSandbox::new()),
            PermissionMode::AllowAll,
            &[],
            vec![vec![(
                "c",
                "bash",
                json!({ "command": "f=.e; f=${f}nv; cat $f; echo done" }),
            )]],
        )
        .await;
        let out = ok(&run.requests, "c");
        assert_eq!(out["sandboxed"], true, "{out}");
        let text = out.to_string();
        assert!(text.contains("done"), "{text}");
        assert!(!text.contains("topsecretvalue"), "{text}");
    }

    #[tokio::test]
    async fn seatbelt_hides_a_sealed_socket_from_an_approved_command() {
        let dir = TempDir::new();
        let mut reached = Vec::new();
        for (name, seal) in [("open", false), ("shut", true)] {
            let folder = PathBuf::from(format!("/tmp/{name}-{}", uuid::Uuid::new_v4().simple()));
            std::fs::create_dir_all(&folder).unwrap();
            let socket = folder.join("s");
            let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
            listener.set_nonblocking(true).unwrap();
            dir.put(
                "look.sh",
                &format!(
                    "/usr/bin/nc -U -w 1 {} < /dev/null; echo done\n",
                    socket.display()
                ),
            );
            let mut plugin =
                CodingPlugin::new(dir.proj()).os_sandbox(OsSandbox::new().network(true));
            if seal {
                plugin = plugin.seal_path(&folder);
            }
            let (value, failed) = approved_bash(plugin, "sh look.sh").await;
            assert!(!failed && value.to_string().contains("done"), "{value}");
            assert_eq!(value["sandboxed"], true, "{value}");
            reached.push(listener.accept().is_ok());
            std::fs::remove_dir_all(&folder).unwrap();
        }
        assert_eq!(reached, [true, false]);
    }

    #[tokio::test]
    async fn seatbelt_refuses_the_network_and_the_terminal() {
        let dir = TempDir::new();
        let command = "if /usr/bin/nc -z -G 3 1.1.1.1 443 2>/dev/null; then echo net-open; \
                       else echo net-closed; fi; if : > /dev/tty 2>/dev/null; then echo tty-open; \
                       else echo tty-closed; fi";
        let run = run(
            CodingPlugin::new(dir.proj()).os_sandbox(OsSandbox::new()),
            PermissionMode::AllowAll,
            &[],
            vec![vec![("c", "bash", json!({ "command": command }))]],
        )
        .await;
        let out = ok(&run.requests, "c");
        assert_eq!(out["sandboxed"], true, "{out}");
        let text = out["output"].as_str().unwrap();
        assert!(text.contains("net-closed"), "{text}");
        assert!(text.contains("tty-closed"), "{text}");
    }

    #[tokio::test]
    async fn plan_mode_keeps_the_project_read_only_under_seatbelt() {
        let dir = TempDir::new();
        dir.put("a.txt", "one\n");
        let run = run(
            CodingPlugin::new(dir.proj()).os_sandbox(OsSandbox::new()),
            PermissionMode::Plan,
            &["bash"],
            vec![vec![(
                "c",
                "bash",
                json!({ "command": "cat a.txt; echo two > a.txt; echo done" }),
            )]],
        )
        .await;
        let out = ok(&run.requests, "c");
        assert_eq!(out["sandboxed"], true, "{out}");
        assert!(
            out["output"].as_str().unwrap().starts_with("one\n"),
            "{out}"
        );
        assert_eq!(dir.get("a.txt"), "one\n");
    }
}
