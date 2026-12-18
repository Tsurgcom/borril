use borril_kernel::StopReason;
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::AgentDef;
use borrild::launch::{DaemonOptions, launch};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

fn reply(text: &str) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::TextDelta(text.into()),
        ProviderEvent::Completed {
            stop_reason: StopReason::EndTurn,
            usage: Default::default(),
        },
    ]
}

fn borril(db: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_borril"))
        .args(args)
        .arg("--db")
        .arg(db)
        .env("USER", "ada")
        .output()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agents_reads_a_database_a_live_host_holds_without_touching_it() {
    let dir = std::env::temp_dir().join(format!(
        "borril_cli_agents_{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("coach.borril.db");
    let launched = launch(DaemonOptions {
        db: Some(db.to_string_lossy().into_owned()),
        ..DaemonOptions::default()
    })
    .await
    .unwrap();
    let runtime = launched.runtime.clone();
    runtime
        .register_provider(Arc::new(ScriptedProvider::new(
            "mock",
            vec![reply("Noted, Ada.")],
        )))
        .await;
    runtime
        .register_agent(AgentDef::new("coach").model("mock/demo-1"))
        .await
        .unwrap();
    runtime
        .session("coach", "ada")
        .run("I run on Tuesdays.")
        .await
        .unwrap();
    assert!(borrild::sys::acquire_db_lock(&db).is_err());

    let listed = borril(&db, &["agents", "list", "--json"]);
    assert!(listed.status.success(), "{listed:?}");
    let rows: serde_json::Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(rows[0]["agent"], "coach");
    assert_eq!(rows[0]["user"], "ada");

    let history = borril(&db, &["agents", "history", "coach"]);
    let text = String::from_utf8_lossy(&history.stdout);
    assert!(history.status.success(), "{history:?}");
    assert!(text.contains("you: I run on Tuesdays."), "{text}");
    assert!(text.contains("agent: Noted, Ada."), "{text}");

    let show = borril(&db, &["agents", "show", "coach", "--user", "bob"]);
    assert_eq!(show.status.code(), Some(1));

    let after = runtime
        .inspect(&borril_kernel::InstanceId::new("coach", "ada"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.frame_entry_count, 2);
    assert!(borrild::sys::acquire_db_lock(&db).is_err());

    runtime
        .shutdown_with_timeout(std::time::Duration::from_secs(5))
        .await;
    drop(launched);
    let missing = borril(&dir.join("none.db"), &["agents", "list"]);
    assert_eq!(missing.status.code(), Some(1));
    assert!(!dir.join("none.db").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn jsonl_streams_a_scripted_turn_as_the_wire_shows_it() {
    use borril_runtime::prelude::*;
    use futures::StreamExt;
    use serde_json::{Value, json};

    let goldens: serde_json::Map<String, Value> = serde_json::from_str(
        &std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../borrild/tests/fixtures/agent_event_wire.json"
        ))
        .unwrap(),
    )
    .unwrap();
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            vec![
                ProviderEvent::ToolCallReady {
                    index: 0,
                    call_id: "c1".into(),
                    name: "echo".into(),
                    args: json!({ "word": "hi" }),
                },
                ProviderEvent::Completed {
                    stop_reason: StopReason::ToolUse,
                    usage: Default::default(),
                },
            ],
            reply("Said hi."),
        ],
    ));
    let echo = tool_fn("echo", |args: Value, _cx: ToolCx| async move {
        Ok::<Value, ToolError>(args)
    });
    let runtime = BorrilRuntime::builder()
        .provider(provider)
        .agent(AgentDef::new("coach").model("mock/demo-1").with_tool(echo))
        .build()
        .await
        .unwrap();
    let mut stream = runtime
        .session("coach", "ada")
        .send("say hi")
        .await
        .unwrap();
    let mut out = Vec::new();
    while let Some(event) = stream.next().await {
        if let Some(line) = borril_cli::jsonl::event_line(event) {
            borril_cli::jsonl::write_line(&mut out, &line).unwrap();
        }
    }
    let lines: Vec<Value> = String::from_utf8(out)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let mut kinds = Vec::new();
    for line in &lines {
        assert_eq!(line["type"], "event");
        let event = &line["event"];
        let kind = event["type"].as_str().unwrap().to_string();
        if let Some(golden) = goldens.get(&kind) {
            let golden = golden.as_object().unwrap();
            for key in event.as_object().unwrap().keys() {
                assert!(
                    golden.contains_key(key),
                    "{kind}'s {key} is not in the wire goldens"
                );
            }
        }
        kinds.push(kind);
    }
    for kind in [
        "message_delta",
        "tool_call_started",
        "tool_call_finished",
        "message_end",
        "turn_finished",
    ] {
        assert!(kinds.iter().any(|k| k == kind), "no {kind} in {kinds:?}");
    }
    let finished = lines
        .iter()
        .find(|l| l["event"]["type"] == "tool_call_finished")
        .unwrap();
    assert_eq!(finished["event"]["result"], json!({ "word": "hi" }));
    let delta = lines
        .iter()
        .find(|l| l["event"]["type"] == "message_delta")
        .unwrap();
    assert_eq!(delta["event"]["delta"], "Said hi.");
}

const MASKING_CHILD: &str = "BORRIL_TEST_MASKING_CHILD";
const TOKEN: &str = "ghp_0123456789abcdefghijABCDEFGHIJ012345";
const PASSWORD: &str = "hunter2hunter2";

#[test]
fn a_person_approved_printenv_shows_credentials_masked_everywhere() {
    if std::env::var_os(MASKING_CHILD).is_some() {
        return;
    }
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "printenv_in_a_child_with_credentials",
            "--exact",
            "--nocapture",
        ])
        .env(MASKING_CHILD, "1")
        .env("GITHUB_TOKEN", TOKEN)
        .env("DB_PASSWORD", PASSWORD)
        .env("NODE_ENV", "development")
        .env("MAX_TOKENS", "4096")
        .output()
        .unwrap();
    let out = String::from_utf8_lossy(&output.stdout);
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{out}\n{err}");
    assert!(out.contains("masking checked"), "{out}\n{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn printenv_in_a_child_with_credentials() {
    use borril_agent::{AGENT_ID, AgentConfig, coding_plugin, definition, developer_rules};
    use borril_kernel::TurnOutcome;
    use borril_runtime::prelude::*;
    use futures::StreamExt;

    if std::env::var_os(MASKING_CHILD).is_none() {
        return;
    }
    let dir = std::env::temp_dir().join(format!("borril_mask_{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(dir.join("project/.git")).unwrap();
    let project = std::fs::canonicalize(dir.join("project")).unwrap();
    let db = dir.join("agent.db");
    let config = AgentConfig {
        sandbox: false,
        ..AgentConfig::default()
    };
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            vec![
                ProviderEvent::ToolCallReady {
                    index: 0,
                    call_id: "env".into(),
                    name: "bash".into(),
                    args: serde_json::json!({ "command": "printenv" }),
                },
                ProviderEvent::Completed {
                    stop_reason: StopReason::ToolUse,
                    usage: Default::default(),
                },
            ],
            reply("Checked."),
        ],
    ));
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .plugin(coding_plugin(&project, &config, None).no_user_instructions())
        .plugin(borril_plugins::WebPlugin::new())
        .sqlite_file(&db)
        .build()
        .await
        .unwrap();
    rt.register_agent(definition(&config, "mock/m1", &[]))
        .await
        .unwrap();
    rt.set_template_permission_mode(AGENT_ID, PermissionMode::Ask)
        .unwrap();
    rt.set_developer_permission_rules(developer_rules(&[], &config));
    let session = rt.session(AGENT_ID, "ada");
    let mut attached = session.events();
    let outcome = session.run("show the environment").await.unwrap().outcome;
    let TurnOutcome::Suspended { interaction, .. } = outcome else {
        panic!("expected an approval, got {outcome:?}");
    };
    let mut stream = session.approve(interaction.interaction_id).await.unwrap();
    let mut jsonl = Vec::new();
    while let Some(event) = stream.next().await {
        if let Some(line) = borril_cli::jsonl::event_line(event) {
            borril_cli::jsonl::write_line(&mut jsonl, &line).unwrap();
        }
    }
    let jsonl = String::from_utf8(jsonl).unwrap();
    let mut live = String::new();
    while let Ok(Some(event)) =
        tokio::time::timeout(std::time::Duration::from_millis(200), attached.recv()).await
    {
        if let Some(line) = borril_cli::jsonl::event_line(event) {
            live.push_str(&line.to_string());
        }
    }
    let seen = serde_json::to_string(&provider.seen_requests()).unwrap();
    for shown in [
        "GITHUB_TOKEN=***",
        "DB_PASSWORD=***",
        "NODE_ENV=development",
        "MAX_TOKENS=4096",
    ] {
        assert!(seen.contains(shown), "{shown} not in {seen}");
        assert!(jsonl.contains(shown), "{shown} not in {jsonl}");
        assert!(live.contains(shown), "{shown} not in {live}");
    }
    rt.shutdown().await;
    let mut stored = Vec::new();
    for entry in std::fs::read_dir(&dir).unwrap().flatten() {
        if entry.file_name().to_string_lossy().starts_with("agent.db") {
            stored.extend(std::fs::read(entry.path()).unwrap());
        }
    }
    let stored = String::from_utf8_lossy(&stored);
    assert!(
        stored.contains("NODE_ENV=development"),
        "the output was not stored"
    );
    for secret in [TOKEN, PASSWORD] {
        assert!(!seen.contains(secret), "the model saw {secret}");
        assert!(!jsonl.contains(secret), "--jsonl showed {secret}");
        assert!(!live.contains(secret), "an attached terminal saw {secret}");
        assert!(!stored.contains(secret), "the database holds {secret}");
    }
    let _ = std::fs::remove_dir_all(&dir);
    println!("masking checked");
}

async fn seeded(db: &Path) -> borrild::launch::Launched {
    let launched = launch(DaemonOptions {
        db: Some(db.to_string_lossy().into_owned()),
        ..DaemonOptions::default()
    })
    .await
    .unwrap();
    let runtime = launched.runtime.clone();
    runtime
        .register_provider(Arc::new(ScriptedProvider::new(
            "mock",
            vec![
                reply("Hi Ada."),
                reply("Hi Bob."),
                reply("Noted."),
                reply("Noted, Bob."),
            ],
        )))
        .await;
    for agent in ["coach", "notes"] {
        runtime
            .register_agent(AgentDef::new(agent).model("mock/demo-1"))
            .await
            .unwrap();
    }
    for (agent, user) in [
        ("coach", "ada"),
        ("coach", "bob"),
        ("notes", "ada"),
        ("notes", "bob"),
    ] {
        runtime.session(agent, user).run("Hello").await.unwrap();
    }
    launched
}

fn stored(db: &Path) -> Vec<String> {
    let listed = borril(db, &["agents", "list", "--json"]);
    assert!(listed.status.success(), "{listed:?}");
    let rows: serde_json::Value = serde_json::from_slice(&listed.stdout).unwrap();
    let mut ids: Vec<String> = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["instance_id"].as_str().unwrap().to_string())
        .collect();
    ids.sort();
    ids
}

fn rows_naming(db: &Path, needle: &str) -> i64 {
    let conn = rusqlite::Connection::open(db).unwrap();
    let tables: Vec<String> = conn
        .prepare(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'vault_fts%'",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let mut total = 0;
    for table in tables {
        let columns: Vec<String> = conn
            .prepare(&format!("SELECT name FROM pragma_table_info('{table}')"))
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        for column in columns {
            let n: i64 = conn
                .query_row(
                    &format!("SELECT count(*) FROM {table} WHERE CAST({column} AS TEXT) LIKE ?1"),
                    [format!("%{needle}%")],
                    |r| r.get(0),
                )
                .unwrap();
            total += n;
        }
    }
    total
}

fn workspace(db: &Path, agent: &str, user: &str) -> std::path::PathBuf {
    let mut root = db.as_os_str().to_owned();
    root.push(".sandbox");
    let sandbox = borril_plugins::SandboxPlugin::new(std::path::PathBuf::from(root));
    let id = borril_kernel::InstanceId::new(agent, user);
    drop(sandbox.lease_workspace(&id).unwrap());
    sandbox.workspace_dir(&id)
}

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("{name}_{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agents_delete_removes_one_users_agent_or_every_users() {
    let dir = temp_dir("borril_cli_delete");
    let db = dir.join("coach.borril.db");
    let launched = seeded(&db).await;
    launched
        .runtime
        .session("notes", "ada")
        .schedule_once(std::time::Duration::from_millis(1_500), "stretch")
        .await
        .unwrap();
    launched
        .runtime
        .shutdown_with_timeout(std::time::Duration::from_secs(5))
        .await;
    drop(launched);
    let bobs = workspace(&db, "coach", "bob");
    let notes = workspace(&db, "notes", "ada");
    assert!(bobs.is_dir() && notes.is_dir());
    tokio::time::sleep(std::time::Duration::from_millis(1_600)).await;

    let unasked = borril(&db, &["agents", "delete", "coach"]);
    assert_eq!(unasked.status.code(), Some(2), "{unasked:?}");
    assert!(String::from_utf8_lossy(&unasked.stderr).contains("--yes"));

    let foreign = borril(
        &db,
        &["agents", "delete", "coach", "--user", "bob", "--yes"],
    );
    assert_eq!(foreign.status.code(), Some(2), "{foreign:?}");
    assert!(String::from_utf8_lossy(&foreign.stderr).contains("--write"));
    assert_eq!(
        stored(&db),
        ["coach:ada", "coach:bob", "notes:ada", "notes:bob"]
    );

    let missing = borril(&db, &["agents", "delete", "gone.json", "--yes"]);
    assert_eq!(missing.status.code(), Some(1), "{missing:?}");

    let own = borril(&db, &["agents", "delete", "coach", "--yes", "--json"]);
    assert!(own.status.success(), "{own:?}");
    let report: serde_json::Value = serde_json::from_slice(&own.stdout).unwrap();
    assert_eq!(report["user"], "ada");
    assert_eq!(report["deleted"][0]["instance_id"], "coach:ada");
    assert_eq!(report["deleted"].as_array().unwrap().len(), 1);
    assert_eq!(stored(&db), ["coach:bob", "notes:ada", "notes:bob"]);

    let again = borril(&db, &["agents", "delete", "coach", "--yes"]);
    assert!(again.status.success(), "{again:?}");
    assert!(String::from_utf8_lossy(&again.stdout).contains("nothing stored"));

    let others = borril(
        &db,
        &[
            "agents", "delete", "notes", "--user", "bob", "--write", "--yes",
        ],
    );
    assert!(others.status.success(), "{others:?}");
    assert!(String::from_utf8_lossy(&others.stdout).contains("deleted notes:bob"));
    assert_eq!(stored(&db), ["coach:bob", "notes:ada"]);

    let every = borril(
        &db,
        &[
            "agents",
            "delete",
            "coach",
            "--all-users",
            "--yes",
            "--json",
        ],
    );
    assert!(every.status.success(), "{every:?}");
    let report: serde_json::Value = serde_json::from_slice(&every.stdout).unwrap();
    assert_eq!(report["deleted"][0]["instance_id"], "coach:bob");
    assert_eq!(stored(&db), ["notes:ada"]);
    assert!(!bobs.exists());
    assert!(notes.is_dir());
    assert_eq!(rows_naming(&db, "coach:"), 0);
    let conn = rusqlite::Connection::open(&db).unwrap();
    let (fired, queued): (i64, i64) = conn
        .query_row(
            "SELECT (SELECT fire_count FROM schedules WHERE instance_id = 'notes:ada'),
                    (SELECT count(*) FROM mailbox
                     WHERE instance_id = 'notes:ada' AND status = 'queued')",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((fired, queued), (0, 0));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agents_delete_goes_through_a_live_holder_or_refuses() {
    let dir = temp_dir("borril_cli_delete_held");
    let db = dir.join("coach.borril.db");
    let launched = seeded(&db).await;

    let held = borril(&db, &["agents", "delete", "coach", "--yes"]);
    assert_eq!(held.status.code(), Some(2), "{held:?}");
    assert!(String::from_utf8_lossy(&held.stderr).contains("another process holds"));
    assert_eq!(
        stored(&db),
        ["coach:ada", "coach:bob", "notes:ada", "notes:bob"]
    );

    let attach =
        borrild::serve_attach_in_process(launched.runtime.clone(), launched.config.clone());
    assert!(attach.is_some());
    let every = borril(&db, &["agents", "delete", "coach", "--all-users", "--yes"]);
    assert_eq!(every.status.code(), Some(2), "{every:?}");
    assert_eq!(
        stored(&db),
        ["coach:ada", "coach:bob", "notes:ada", "notes:bob"]
    );

    let own = borril(&db, &["agents", "delete", "coach", "--yes", "--json"]);
    assert!(own.status.success(), "{own:?}");
    let report: serde_json::Value = serde_json::from_slice(&own.stdout).unwrap();
    assert_eq!(report["deleted"][0]["instance_id"], "coach:ada");
    assert_eq!(stored(&db), ["coach:bob", "notes:ada", "notes:bob"]);

    borrild::stop_attach_socket(attach).await;
    launched
        .runtime
        .shutdown_with_timeout(std::time::Duration::from_secs(5))
        .await;
    drop(launched);
    let _ = std::fs::remove_dir_all(&dir);
}
