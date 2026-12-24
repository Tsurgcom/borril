use borril_kernel::{StopReason, TokenUsage};
use borril_plugins::{Checkpoints, CodingPlugin};
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::prelude::*;
use borril_runtime::{
    CheckpointError, CheckpointTarget, FileChange, FileChangeKind, RestorePlan, RestoreRequest,
    SkipReason,
};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path =
            std::env::temp_dir().join(format!("borril-checkpoints-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(path.join("proj")).unwrap();
        Self(path)
    }

    fn proj(&self) -> PathBuf {
        self.0.join("proj")
    }

    fn store(&self) -> PathBuf {
        self.0.join("store")
    }

    fn put(&self, rel: &str, text: &str) {
        let path = self.proj().join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn get(&self, rel: &str) -> Option<String> {
        std::fs::read_to_string(self.proj().join(rel)).ok()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

type Call = (&'static str, &'static str, Value);

fn turn(calls: &[Call]) -> Vec<Vec<ProviderEvent>> {
    let mut tools: Vec<ProviderEvent> = calls
        .iter()
        .enumerate()
        .map(|(index, (id, name, args))| ProviderEvent::ToolCallReady {
            index,
            call_id: (*id).into(),
            name: (*name).into(),
            args: args.clone(),
        })
        .collect();
    tools.push(ProviderEvent::Completed {
        stop_reason: StopReason::ToolUse,
        usage: TokenUsage::default(),
    });
    let mut out = Vec::new();
    if !calls.is_empty() {
        out.push(tools);
    }
    out.push(vec![
        ProviderEvent::TextDelta("done".into()),
        ProviderEvent::Completed {
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
        },
    ]);
    out
}

struct Agent {
    rt: BorrilRuntime,
    session: Session,
}

impl Agent {
    async fn new(plugin: CodingPlugin, turns: Vec<Vec<Call>>) -> Self {
        let script: Vec<Vec<ProviderEvent>> = turns.iter().flat_map(|t| turn(t)).collect();
        let provider = Arc::new(ScriptedProvider::new("mock", script));
        let rt = BorrilRuntime::builder()
            .provider(provider)
            .plugin(plugin)
            .agent(AgentDef::new("coder").model("mock/m1").plugin("coding"))
            .build()
            .await
            .unwrap();
        rt.set_template_permission_mode("coder", PermissionMode::AllowAll)
            .unwrap();
        let session = rt.session("coder", "ada");
        Self { rt, session }
    }

    async fn turn(&self) -> String {
        let result = self.session.run("work").await.unwrap();
        assert!(
            matches!(result.outcome, TurnOutcome::Completed { .. }),
            "{:?}",
            result.outcome
        );
        result.turn_id
    }

    async fn plan(&self) -> RestorePlan {
        self.session
            .restore_files(RestoreRequest {
                dry_run: true,
                ..RestoreRequest::default()
            })
            .await
            .unwrap()
    }

    async fn restore(&self, force: &[&str]) -> RestorePlan {
        self.session
            .restore_files(RestoreRequest {
                force: force.iter().map(|p| p.to_string()).collect(),
                ..RestoreRequest::default()
            })
            .await
            .unwrap()
    }
}

fn plugin(dir: &TempDir) -> CodingPlugin {
    CodingPlugin::new(dir.proj()).checkpoints(Checkpoints::new(dir.store()))
}

fn change(path: &str, kind: FileChangeKind) -> FileChange {
    FileChange {
        path: path.into(),
        kind,
    }
}

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

fn hash_tree(root: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let meta = std::fs::symlink_metadata(&path).unwrap();
            let rel = path.strip_prefix(root).unwrap().display().to_string();
            if meta.is_dir() {
                stack.push(path);
                out.insert(rel, "dir".into());
            } else {
                let bytes = std::fs::read(&path).unwrap_or_default();
                let mtime = meta
                    .modified()
                    .map(|t| format!("{t:?}"))
                    .unwrap_or_default();
                out.insert(rel, format!("{:x} {mtime}", Sha256::digest(&bytes)));
            }
        }
    }
    out
}

#[tokio::test]
async fn restore_follows_undo_and_redo_across_write_edit_and_bash() {
    let dir = TempDir::new();
    dir.put("a.txt", "one\n");
    dir.put("keep.txt", "keep\n");
    git(&dir.proj(), &["init", "--quiet"]);
    git(&dir.proj(), &["add", "-A"]);
    git(&dir.proj(), &["commit", "--quiet", "-m", "init"]);
    git(&dir.proj(), &["stash", "list"]);
    let user_git = hash_tree(&dir.proj().join(".git"));

    let agent = Agent::new(
        plugin(&dir),
        vec![
            vec![("w", "write", json!({ "path": "a.txt", "content": "two\n" }))],
            vec![
                (
                    "e",
                    "edit",
                    json!({ "path": "a.txt", "old_string": "two", "new_string": "three" }),
                ),
                (
                    "b",
                    "bash",
                    json!({ "command": "mkdir -p gen && echo made > gen/b.txt && rm keep.txt" }),
                ),
            ],
        ],
    )
    .await;
    let first = agent.turn().await;
    let second = agent.turn().await;
    assert_eq!(dir.get("a.txt").unwrap(), "three\n");
    assert_eq!(dir.get("gen/b.txt").unwrap(), "made\n");

    let listed = agent.session.checkpoints().await.unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].turn_id, first);
    assert_eq!(listed[0].changed, ["a.txt"]);
    assert!(listed[1].before && listed[1].after);
    assert_eq!(listed[1].changed, ["a.txt", "gen/b.txt", "keep.txt"]);
    let command = agent
        .session
        .invoke_command("checkpoints", json!({}))
        .await
        .unwrap();
    assert!(!command.is_error, "{:?}", command.result);
    assert_eq!(command.result[1]["changed"][1], "gen/b.txt");

    agent.session.undo(1).await.unwrap();
    assert_eq!(
        dir.get("a.txt").unwrap(),
        "three\n",
        "undo leaves files alone"
    );
    let plan = agent.plan().await;
    assert_eq!(plan.target, CheckpointTarget::before(&second));
    assert_eq!(
        plan.changes,
        [
            change("a.txt", FileChangeKind::Modify),
            change("gen/b.txt", FileChangeKind::Delete),
            change("keep.txt", FileChangeKind::Create),
        ]
    );
    assert!(plan.conflicts.is_empty());
    assert!(!plan.applied);
    assert_eq!(
        dir.get("a.txt").unwrap(),
        "three\n",
        "a dry run changes nothing"
    );

    assert!(agent.restore(&[]).await.applied);
    assert_eq!(dir.get("a.txt").unwrap(), "two\n");
    assert_eq!(dir.get("keep.txt").unwrap(), "keep\n");
    assert!(!dir.proj().join("gen").exists(), "empty directories go too");
    assert!(agent.plan().await.changes.is_empty());

    agent.session.redo().await.unwrap();
    let plan = agent.restore(&[]).await;
    assert_eq!(plan.target, CheckpointTarget::after(&second));
    assert!(plan.applied, "{plan:?}");
    assert_eq!(dir.get("a.txt").unwrap(), "three\n");
    assert_eq!(dir.get("gen/b.txt").unwrap(), "made\n");
    assert_eq!(dir.get("keep.txt"), None);

    agent.session.undo(2).await.unwrap();
    assert!(agent.restore(&[]).await.applied);
    assert_eq!(dir.get("a.txt").unwrap(), "one\n");
    assert_eq!(dir.get("keep.txt").unwrap(), "keep\n");
    assert_eq!(dir.get("gen/b.txt"), None);

    assert_eq!(hash_tree(&dir.proj().join(".git")), user_git);
    agent.rt.shutdown().await;
}

#[tokio::test]
async fn user_edits_since_the_agent_block_a_restore_unless_forced_per_file() {
    let dir = TempDir::new();
    dir.put("a.txt", "a0\n");
    dir.put("c.txt", "c0\n");
    dir.put("g.txt", "g0\n");
    let agent = Agent::new(
        plugin(&dir),
        vec![
            vec![
                ("a", "write", json!({ "path": "a.txt", "content": "a1\n" })),
                ("c", "write", json!({ "path": "c.txt", "content": "c1\n" })),
                ("g", "write", json!({ "path": "g.txt", "content": "g1\n" })),
            ],
            vec![("g2", "write", json!({ "path": "g.txt", "content": "g2\n" }))],
        ],
    )
    .await;
    agent.turn().await;
    dir.put("g.txt", "g-user\n");
    agent.turn().await;
    dir.put("a.txt", "a-user\n");

    agent.session.undo(2).await.unwrap();
    let plan = agent.plan().await;
    assert_eq!(plan.conflicts, ["a.txt", "g.txt"]);
    assert_eq!(plan.changes, [change("c.txt", FileChangeKind::Modify)]);

    let refused = agent.restore(&[]).await;
    assert!(!refused.applied);
    assert_eq!(dir.get("c.txt").unwrap(), "c1\n", "nothing is restored");

    let partly = agent.restore(&["a.txt"]).await;
    assert_eq!(partly.conflicts, ["g.txt"]);
    assert!(!partly.applied);

    let forced = agent.restore(&["a.txt", "g.txt"]).await;
    assert!(forced.applied, "{forced:?}");
    assert_eq!(dir.get("a.txt").unwrap(), "a0\n");
    assert_eq!(dir.get("c.txt").unwrap(), "c0\n");
    assert_eq!(dir.get("g.txt").unwrap(), "g0\n");
    agent.rt.shutdown().await;
}

#[tokio::test]
async fn user_edits_before_an_earlier_restore_still_block_a_later_one() {
    let dir = TempDir::new();
    dir.put("a.txt", "a0\n");
    dir.put("b.txt", "b0\n");
    let agent = Agent::new(
        plugin(&dir),
        vec![
            vec![("a", "write", json!({ "path": "a.txt", "content": "a1\n" }))],
            vec![("b", "write", json!({ "path": "b.txt", "content": "b1\n" }))],
        ],
    )
    .await;
    agent.turn().await;
    agent.turn().await;
    dir.put("a.txt", "a-user\n");

    agent.session.undo(1).await.unwrap();
    let first = agent.restore(&[]).await;
    assert!(first.applied, "{first:?}");
    assert_eq!(first.changes, [change("b.txt", FileChangeKind::Modify)]);
    assert_eq!(dir.get("b.txt").unwrap(), "b0\n");

    agent.session.undo(1).await.unwrap();
    let second = agent.restore(&[]).await;
    assert_eq!(second.conflicts, ["a.txt"]);
    assert!(!second.applied);
    assert_eq!(dir.get("a.txt").unwrap(), "a-user\n");
    agent.rt.shutdown().await;
}

#[tokio::test]
async fn a_restore_swaps_files_and_directories_of_the_same_name_in_one_call() {
    let dir = TempDir::new();
    dir.put("d", "old\n");
    dir.put("e/f", "inner\n");
    let agent = Agent::new(
        plugin(&dir),
        vec![vec![(
            "b",
            "bash",
            json!({ "command": "rm d && mkdir d && echo x > d/f && rm -r e && echo flat > e" }),
        )]],
    )
    .await;
    agent.turn().await;
    assert_eq!(dir.get("d/f").unwrap(), "x\n");
    assert_eq!(dir.get("e").unwrap(), "flat\n");

    agent.session.undo(1).await.unwrap();
    let plan = agent.restore(&[]).await;
    assert!(plan.applied, "{plan:?}");
    assert_eq!(dir.get("d").unwrap(), "old\n");
    assert_eq!(dir.get("e/f").unwrap(), "inner\n");

    agent.session.redo().await.unwrap();
    let plan = agent.restore(&[]).await;
    assert!(plan.applied, "{plan:?}");
    assert_eq!(dir.get("d/f").unwrap(), "x\n");
    assert_eq!(dir.get("e").unwrap(), "flat\n");
    agent.rt.shutdown().await;
}

#[tokio::test]
async fn deleting_a_conversation_removes_its_snapshots_from_the_object_store() {
    let dir = TempDir::new();
    let agent = Agent::new(
        plugin(&dir),
        vec![vec![(
            "w",
            "write",
            json!({ "path": "notes.txt", "content": "PRIVATEDIARY entry\n" }),
        )]],
    )
    .await;
    agent.turn().await;
    let repo = std::fs::read_dir(dir.store())
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let objects = || {
        let out = Command::new("git")
            .args(["cat-file", "--batch-all-objects", "--batch"])
            .env("GIT_DIR", &repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    assert!(objects().contains("PRIVATEDIARY"));
    std::fs::remove_file(dir.proj().join("notes.txt")).unwrap();
    agent.session.delete().await.unwrap();
    assert!(!objects().contains("PRIVATEDIARY"), "the snapshot survived");
    agent.rt.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "APFS refuses names that are not UTF-8")]
async fn a_file_name_that_is_not_utf8_is_reported_and_never_renamed() {
    use std::os::unix::ffi::OsStrExt;
    let dir = TempDir::new();
    let name = std::ffi::OsStr::from_bytes(b"caf\xe9.txt");
    std::fs::write(dir.proj().join(name), "old\n").unwrap();
    let agent = Agent::new(
        plugin(&dir),
        vec![vec![(
            "b",
            "bash",
            json!({ "command": "printf 'new\\n' > \"$(printf 'caf\\351.txt')\"" }),
        )]],
    )
    .await;
    agent.turn().await;
    assert_eq!(
        std::fs::read_to_string(dir.proj().join(name)).unwrap(),
        "new\n"
    );
    agent.session.undo(1).await.unwrap();
    let plan = agent.restore(&[]).await;
    assert!(plan.changes.is_empty(), "{plan:?}");
    assert!(!plan.applied);
    let unsupported: Vec<&str> = plan
        .skipped
        .iter()
        .filter(|s| s.reason == SkipReason::UnsupportedName)
        .map(|s| s.path.as_str())
        .collect();
    assert_eq!(unsupported, ["caf\u{FFFD}.txt"]);
    let entries: Vec<_> = std::fs::read_dir(dir.proj())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(entries, [name.to_os_string()]);
    agent.rt.shutdown().await;
}

#[tokio::test]
async fn a_restore_blocked_by_a_directory_it_cannot_remove_changes_nothing() {
    let dir = TempDir::new();
    dir.put(".gitignore", "*.log\n");
    dir.put("d", "old\n");
    dir.put("a.txt", "a0\n");
    let agent = Agent::new(
        plugin(&dir),
        vec![vec![(
            "b",
            "bash",
            json!({ "command": "echo a1 > a.txt && rm d && mkdir d && echo x > d/f && echo log > d/run.log" }),
        )]],
    )
    .await;
    agent.turn().await;
    agent.session.undo(1).await.unwrap();
    let error = agent
        .session
        .restore_files(RestoreRequest::default())
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("nothing was restored"),
        "{error}"
    );
    assert_eq!(dir.get("a.txt").unwrap(), "a1\n");
    assert_eq!(dir.get("d/f").unwrap(), "x\n");
    assert_eq!(dir.get("d/run.log").unwrap(), "log\n");
    agent.rt.shutdown().await;
}

#[tokio::test]
async fn files_the_agent_did_not_create_survive_and_ignored_ones_are_left_alone() {
    let dir = TempDir::new();
    dir.put(".gitignore", "build/\n");
    dir.put("src/main.rs", "fn main() {}\n");
    let agent = Agent::new(
        plugin(&dir),
        vec![
            vec![(
                "b",
                "bash",
                json!({ "command": "mkdir -p build && echo out > build/app && echo gen > src/gen.rs" }),
            )],
            vec![],
        ],
    )
    .await;
    agent.turn().await;
    dir.put("notes.txt", "between turns\n");
    agent.turn().await;
    dir.put("src/scratch.rs", "after the turns\n");

    agent.session.undo(2).await.unwrap();
    let plan = agent.restore(&[]).await;
    assert!(plan.applied, "{plan:?}");
    assert_eq!(plan.changes, [change("src/gen.rs", FileChangeKind::Delete)]);
    assert_eq!(dir.get("src/gen.rs"), None);
    assert_eq!(dir.get("notes.txt").unwrap(), "between turns\n");
    assert_eq!(dir.get("src/scratch.rs").unwrap(), "after the turns\n");
    assert_eq!(dir.get("build/app").unwrap(), "out\n", "ignored files stay");
    agent.rt.shutdown().await;
}

#[tokio::test]
async fn large_files_are_left_out_and_binary_files_are_restored() {
    let dir = TempDir::new();
    std::fs::write(dir.proj().join("data.bin"), [0u8, 1, 2, 255]).unwrap();
    let agent = Agent::new(
        CodingPlugin::new(dir.proj())
            .checkpoints(Checkpoints::new(dir.store()).max_file_bytes(1000)),
        vec![vec![(
            "b",
            "bash",
            json!({ "command": "head -c 5000 /dev/zero > big.bin && printf '\\003\\000' > data.bin" }),
        )]],
    )
    .await;
    agent.turn().await;
    agent.session.undo(1).await.unwrap();
    let plan = agent.restore(&[]).await;
    assert_eq!(plan.changes, [change("data.bin", FileChangeKind::Modify)]);
    assert_eq!(
        std::fs::read(dir.proj().join("data.bin")).unwrap(),
        [0u8, 1, 2, 255]
    );
    assert_eq!(
        std::fs::metadata(dir.proj().join("big.bin")).unwrap().len(),
        5000,
        "a file over the limit is never touched"
    );
    agent.rt.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_large_file_that_appears_while_a_snapshot_is_taken_is_never_touched() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new();
    let tools = TempDir::new();
    tools.put(
        "script",
        "#!/bin/sh\nfor arg; do\n  if [ \"$arg\" = add ] && [ -e made.txt ] && [ ! -e big.bin ]; then\n    head -c 5000 /dev/zero > big.bin\n  fi\ndone\nexec git \"$@\"\n",
    );
    let script = tools.proj().join("script");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let git = tools.proj().join("git");
    let copied = Command::new("cp").args([&script, &git]).status().unwrap();
    assert!(copied.success());
    let agent = Agent::new(
        CodingPlugin::new(dir.proj()).checkpoints(
            Checkpoints::new(dir.store())
                .max_file_bytes(1000)
                .git_path(git),
        ),
        vec![vec![(
            "b",
            "bash",
            json!({ "command": "echo made > made.txt" }),
        )]],
    )
    .await;
    agent.turn().await;
    assert!(dir.proj().join("big.bin").exists());
    agent.session.undo(1).await.unwrap();
    let plan = agent.restore(&[]).await;
    assert_eq!(plan.changes, [change("made.txt", FileChangeKind::Delete)]);
    assert_eq!(
        std::fs::metadata(dir.proj().join("big.bin")).unwrap().len(),
        5000
    );
    agent.rt.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "APFS refuses names that are not UTF-8")]
async fn a_large_file_whose_name_is_not_utf8_is_left_out_as_too_large() {
    use std::os::unix::ffi::OsStrExt;
    let dir = TempDir::new();
    let name = std::ffi::OsStr::from_bytes(b"big\xe9.bin");
    let agent = Agent::new(
        CodingPlugin::new(dir.proj())
            .checkpoints(Checkpoints::new(dir.store()).max_file_bytes(1000)),
        vec![vec![(
            "b",
            "bash",
            json!({ "command": "head -c 5000 /dev/zero > \"$(printf 'big\\351.bin')\"" }),
        )]],
    )
    .await;
    agent.turn().await;
    agent.session.undo(1).await.unwrap();
    let plan = agent.restore(&[]).await;
    let skipped: Vec<(&str, &SkipReason)> = plan
        .skipped
        .iter()
        .map(|s| (s.path.as_str(), &s.reason))
        .collect();
    assert_eq!(skipped, [("big\u{FFFD}.bin", &SkipReason::TooLarge)]);
    assert_eq!(
        std::fs::metadata(dir.proj().join(name)).unwrap().len(),
        5000
    );
    agent.rt.shutdown().await;
}

#[tokio::test]
async fn a_turn_that_changed_nothing_restores_to_the_turn_before_it() {
    let dir = TempDir::new();
    dir.put("a.txt", "0\n");
    let agent = Agent::new(
        plugin(&dir),
        vec![
            vec![],
            vec![("w", "write", json!({ "path": "a.txt", "content": "1\n" }))],
        ],
    )
    .await;
    agent.turn().await;
    agent.turn().await;
    agent.session.undo(2).await.unwrap();
    assert!(agent.restore(&[]).await.applied);
    assert_eq!(dir.get("a.txt").unwrap(), "0\n");
    agent.rt.shutdown().await;
}

#[tokio::test]
async fn retention_keeps_the_latest_turns() {
    let dir = TempDir::new();
    let turns: Vec<Vec<Call>> = (0..5)
        .map(|_| vec![("b", "bash", json!({ "command": "date +%N >> log.txt" }))])
        .collect();
    let agent = Agent::new(
        CodingPlugin::new(dir.proj()).checkpoints(Checkpoints::new(dir.store()).max_turns(2)),
        turns,
    )
    .await;
    let mut ids = Vec::new();
    for _ in 0..5 {
        ids.push(agent.turn().await);
    }
    let kept: Vec<String> = agent
        .session
        .checkpoints()
        .await
        .unwrap()
        .into_iter()
        .map(|c| c.turn_id)
        .collect();
    assert!(kept.len() <= 3, "{kept:?}");
    assert_eq!(kept.last(), ids.last());
    let missing = agent
        .session
        .restore_files(RestoreRequest {
            to: Some(CheckpointTarget::before(&ids[0])),
            dry_run: true,
            force: Vec::new(),
        })
        .await;
    assert!(
        matches!(
            missing,
            Err(RuntimeError::Checkpoint(CheckpointError::NotFound(_)))
        ),
        "{missing:?}"
    );
    agent.rt.shutdown().await;
}

#[tokio::test]
async fn without_git_the_tools_work_and_checkpoints_say_why_they_cannot() {
    let dir = TempDir::new();
    let agent = Agent::new(
        CodingPlugin::new(dir.proj())
            .checkpoints(Checkpoints::new(dir.store()).git_path("/nonexistent/git")),
        vec![vec![(
            "w",
            "write",
            json!({ "path": "a.txt", "content": "1\n" }),
        )]],
    )
    .await;
    agent.turn().await;
    assert_eq!(dir.get("a.txt").unwrap(), "1\n");
    let err = agent.session.checkpoints().await.unwrap_err();
    assert!(
        matches!(
            err,
            RuntimeError::Checkpoint(CheckpointError::Unavailable(_))
        ),
        "{err:?}"
    );
    assert!(err.to_string().contains("need git"), "{err}");
    agent.session.undo(1).await.unwrap();
    let err = agent
        .session
        .restore_files(RestoreRequest::default())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("/nonexistent/git"), "{err}");
    agent.rt.shutdown().await;
}

#[tokio::test]
async fn an_agent_without_checkpoints_reports_them_unavailable() {
    let dir = TempDir::new();
    let agent = Agent::new(CodingPlugin::new(dir.proj()), vec![]).await;
    let err = agent.session.checkpoints().await.unwrap_err();
    assert!(
        matches!(
            err,
            RuntimeError::Checkpoint(CheckpointError::Unavailable(_))
        ),
        "{err:?}"
    );
    agent.rt.shutdown().await;
}

#[tokio::test]
async fn a_subagents_changes_belong_to_the_session_turn_that_started_it() {
    let dir = TempDir::new();
    dir.put("a.txt", "0\n");
    let script: Vec<Vec<ProviderEvent>> = vec![
        turn(&[(
            "s",
            "spawn_subagent",
            json!({ "template_id": "helper", "brief": "write it" }),
        )])
        .remove(0),
        turn(&[("w", "write", json!({ "path": "a.txt", "content": "1\n" }))]).remove(0),
        turn(&[]).remove(0),
        turn(&[]).remove(0),
    ];
    let rt = BorrilRuntime::builder()
        .provider(Arc::new(ScriptedProvider::new("mock", script)))
        .plugin(plugin(&dir))
        .agent(
            AgentDef::new("coder")
                .model("mock/m1")
                .plugin("coding")
                .subagents(["helper"]),
        )
        .agent(AgentDef::new("helper").model("mock/m1").plugin("coding"))
        .build()
        .await
        .unwrap();
    for template in ["coder", "helper"] {
        rt.set_template_permission_mode(template, PermissionMode::AllowAll)
            .unwrap();
    }
    let session = rt.session("coder", "ada");
    let result = session.run("delegate").await.unwrap();
    assert!(matches!(result.outcome, TurnOutcome::Completed { .. }));
    assert_eq!(dir.get("a.txt").unwrap(), "1\n");
    assert_eq!(session.checkpoints().await.unwrap()[0].changed, ["a.txt"]);
    session.undo(1).await.unwrap();
    let plan = session
        .restore_files(RestoreRequest::default())
        .await
        .unwrap();
    assert!(plan.applied, "{plan:?}");
    assert_eq!(dir.get("a.txt").unwrap(), "0\n");
    rt.shutdown().await;
}

#[tokio::test]
async fn restores_keep_line_endings_and_permissions_and_the_store_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new();
    dir.put(".gitattributes", "* text eol=lf\n");
    dir.put("crlf.txt", "a\r\nb\r\n");
    dir.put("secret.txt", "s0\n");
    let secret = dir.proj().join("secret.txt");
    std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
    let agent = Agent::new(
        plugin(&dir),
        vec![vec![(
            "b",
            "bash",
            json!({ "command": "printf 'x\\r\\n' > crlf.txt && printf 's1\\n' > secret.txt" }),
        )]],
    )
    .await;
    agent.turn().await;
    agent.session.undo(1).await.unwrap();
    assert!(agent.restore(&[]).await.applied);
    assert_eq!(
        std::fs::read(dir.proj().join("crlf.txt")).unwrap(),
        b"a\r\nb\r\n"
    );
    assert_eq!(dir.get("secret.txt").unwrap(), "s0\n");
    assert_eq!(
        std::fs::metadata(&secret).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let repo = std::fs::read_dir(dir.store())
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(repo.metadata().unwrap().permissions().mode() & 0o777, 0o700);
    agent.rt.shutdown().await;
}

#[tokio::test]
async fn a_stale_index_lock_left_by_a_killed_snapshot_is_cleared() {
    let dir = TempDir::new();
    dir.put("a.txt", "0\n");
    let agent = Agent::new(
        plugin(&dir),
        vec![
            vec![("w", "write", json!({ "path": "a.txt", "content": "1\n" }))],
            vec![("w2", "write", json!({ "path": "a.txt", "content": "2\n" }))],
        ],
    )
    .await;
    agent.turn().await;
    let repo = std::fs::read_dir(dir.store())
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let lock = std::fs::File::create(repo.join("index.lock")).unwrap();
    lock.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600))
        .unwrap();
    drop(lock);
    agent.turn().await;
    let listed = agent.session.checkpoints().await.unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[1].changed, ["a.txt"]);
    agent.session.undo(1).await.unwrap();
    assert!(agent.restore(&[]).await.applied);
    assert_eq!(dir.get("a.txt").unwrap(), "1\n");
    agent.rt.shutdown().await;
}

#[tokio::test]
async fn the_agents_database_and_the_checkpoint_store_are_never_snapshotted_or_restored() {
    let dir = TempDir::new();
    for (name, text) in [
        (".agent.db", "db0"),
        (".agent.db-wal", "wal0"),
        (".agent.db-shm", "shm0"),
        (".agent.db.lock", "lock0"),
    ] {
        dir.put(name, text);
    }
    let agent = Agent::new(
        CodingPlugin::new(dir.proj()).checkpoints(
            Checkpoints::new(dir.proj().join(".agent.db.checkpoints"))
                .exclude(dir.proj().join(".agent.db")),
        ),
        vec![vec![(
            "b",
            "bash",
            json!({ "command": "echo db1 > .agent.db && echo wal1 > .agent.db-wal && echo x > x.txt" }),
        )]],
    )
    .await;
    agent.turn().await;
    let listed = agent.session.checkpoints().await.unwrap();
    assert_eq!(listed[0].changed, ["x.txt"]);
    agent.session.undo(1).await.unwrap();
    let plan = agent.restore(&[]).await;
    assert_eq!(plan.changes, [change("x.txt", FileChangeKind::Delete)]);
    assert!(plan.skipped.is_empty(), "{:?}", plan.skipped);
    assert_eq!(dir.get(".agent.db").unwrap(), "db1\n");
    assert_eq!(dir.get(".agent.db-wal").unwrap(), "wal1\n");
    assert_eq!(dir.get(".agent.db-shm").unwrap(), "shm0");
    assert!(dir.proj().join(".agent.db.checkpoints").is_dir());
    agent.rt.shutdown().await;
}

#[tokio::test]
async fn edits_the_user_makes_while_a_turn_waits_for_approval_are_conflicts() {
    let dir = TempDir::new();
    dir.put("a.txt", "a0\n");
    dir.put("b.txt", "b0\n");
    let script: Vec<Vec<ProviderEvent>> = vec![
        turn(&[("w", "write", json!({ "path": "a.txt", "content": "a1\n" }))]).remove(0),
        turn(&[(
            "e",
            "edit",
            json!({ "path": "b.txt", "old_string": "b0", "new_string": "b1" }),
        )])
        .remove(0),
        turn(&[]).remove(0),
    ];
    let rt = BorrilRuntime::builder()
        .provider(Arc::new(ScriptedProvider::new("mock", script)))
        .plugin(plugin(&dir))
        .agent(AgentDef::new("coder").model("mock/m1").plugin("coding"))
        .build()
        .await
        .unwrap();
    rt.set_template_permission_mode("coder", PermissionMode::Ask)
        .unwrap();
    let session = rt.session("coder", "ada");
    session
        .add_permission_rule(RuleScope::Conversation, "write(a.txt)".parse().unwrap())
        .await
        .unwrap();
    let waiting = session.run("work").await.unwrap();
    let TurnOutcome::Suspended { interaction, .. } = waiting.outcome else {
        panic!("expected an approval, got {:?}", waiting.outcome);
    };
    assert_eq!(dir.get("a.txt").unwrap(), "a1\n");
    dir.put("a.txt", "a-user\n");
    let done = session
        .approve(interaction.interaction_id)
        .await
        .unwrap()
        .collect_result()
        .await
        .unwrap();
    assert!(matches!(done.outcome, TurnOutcome::Completed { .. }));
    assert_eq!(dir.get("b.txt").unwrap(), "b1\n");
    session.undo(1).await.unwrap();
    let plan = session
        .restore_files(RestoreRequest {
            dry_run: true,
            ..RestoreRequest::default()
        })
        .await
        .unwrap();
    assert_eq!(plan.conflicts, ["a.txt"]);
    assert_eq!(plan.changes, [change("b.txt", FileChangeKind::Modify)]);
    rt.shutdown().await;
}

#[tokio::test]
async fn nested_repositories_are_reported_as_not_restored() {
    let dir = TempDir::new();
    dir.put("top.txt", "0\n");
    dir.put("lib/c.txt", "c0\n");
    git(&dir.proj().join("lib"), &["init", "--quiet"]);
    git(&dir.proj().join("lib"), &["add", "-A"]);
    git(
        &dir.proj().join("lib"),
        &["commit", "--quiet", "-m", "init"],
    );
    dir.put("scratch/s.txt", "s0\n");
    git(&dir.proj().join("scratch"), &["init", "--quiet"]);
    let agent = Agent::new(
        plugin(&dir),
        vec![vec![(
            "b",
            "bash",
            json!({ "command": "echo 1 > top.txt && echo c1 > lib/c.txt && echo s1 > scratch/s.txt" }),
        )]],
    )
    .await;
    agent.turn().await;
    agent.session.undo(1).await.unwrap();
    let plan = agent.plan().await;
    assert_eq!(plan.changes, [change("top.txt", FileChangeKind::Modify)]);
    let nested: Vec<&str> = plan
        .skipped
        .iter()
        .filter(|s| s.reason == SkipReason::NestedRepository)
        .map(|s| s.path.as_str())
        .collect();
    assert_eq!(nested, ["lib", "scratch"]);
    assert!(agent.restore(&[]).await.applied);
    assert_eq!(dir.get("top.txt").unwrap(), "0\n");
    assert_eq!(dir.get("lib/c.txt").unwrap(), "c1\n");
    agent.rt.shutdown().await;
}

#[tokio::test]
async fn a_relative_checkpoint_directory_is_resolved_against_the_working_directory() {
    let dir = TempDir::new();
    let relative = PathBuf::from(format!("borril-test-checkpoints-{}", uuid::Uuid::new_v4()));
    let store = TempDir(std::env::current_dir().unwrap().join(&relative));
    let agent = Agent::new(
        CodingPlugin::new(dir.proj()).checkpoints(Checkpoints::new(&relative)),
        vec![vec![(
            "w",
            "write",
            json!({ "path": "a.txt", "content": "one\n" }),
        )]],
    )
    .await;
    agent.turn().await;
    let listed = agent.session.checkpoints().await.unwrap();
    assert_eq!(listed[0].changed, ["a.txt"]);
    assert!(store.0.is_dir());
    let entries: Vec<_> = std::fs::read_dir(dir.proj())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(entries, ["a.txt"]);
    agent.session.undo(1).await.unwrap();
    let plan = agent.restore(&[]).await;
    assert_eq!(plan.changes, [change("a.txt", FileChangeKind::Delete)]);
    assert!(plan.skipped.is_empty(), "{:?}", plan.skipped);
    assert!(dir.get("a.txt").is_none());
    agent.rt.shutdown().await;
}
