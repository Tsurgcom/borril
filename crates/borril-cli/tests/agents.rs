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
    let shown = borril(&db, &["agents", "show", "coach", "--user", "ada", "--json"]);
    assert!(shown.status.success(), "{shown:?}");
    let shown: serde_json::Value = serde_json::from_slice(&shown.stdout).unwrap();
    assert!(shown.get("active_subagents").is_none(), "{shown}");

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
    let mut stored = stored_values(&db);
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

fn stored_values(db: &Path) -> Vec<u8> {
    use rusqlite::types::ValueRef;

    let db = rusqlite::Connection::open(db).unwrap();
    let tables: Vec<String> = db
        .prepare("SELECT name FROM sqlite_schema WHERE type = 'table'")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let mut values = Vec::new();
    for table in tables {
        let mut query = db.prepare(&format!("SELECT * FROM \"{table}\"")).unwrap();
        let columns = query.column_count();
        let mut rows = query.query([]).unwrap();
        while let Some(row) = rows.next().unwrap() {
            for column in 0..columns {
                if let ValueRef::Text(value) | ValueRef::Blob(value) = row.get_ref(column).unwrap()
                {
                    values.extend_from_slice(value);
                    values.push(b'\n');
                }
            }
        }
    }
    values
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
async fn agents_delete_removes_the_users_input_history_across_database_aliases() {
    let dir = temp_dir("borril_cli_delete_history");
    let home = temp_dir("borril_cli_delete_history_home");
    let db = dir.join("coach.borril.db");
    let launched = seeded(&db).await;
    launched
        .runtime
        .shutdown_with_timeout(std::time::Duration::from_secs(5))
        .await;
    drop(launched);
    let db_text = db.to_string_lossy().into_owned();
    let history =
        borril_cli::input_history::path(&home, "coach", "ada", &format!("sqlite://{db_text}"));
    assert_eq!(
        history,
        borril_cli::input_history::path(&home, "coach", "ada", &db_text)
    );
    borril_cli::input_history::append(&history, "remember me").unwrap();
    assert!(history.is_file());
    let output = Command::new(env!("CARGO_BIN_EXE_borril"))
        .args([
            "agents", "delete", "coach", "--user", "ada", "--write", "--yes",
        ])
        .arg("--db")
        .arg("coach.borril.db")
        .current_dir(&dir)
        .env("USER", "ada")
        .env("BORRIL_HOME", &home)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(!history.exists());

    let notes_history = borril_cli::input_history::path(&home, "notes", "ada", &db_text);
    borril_cli::input_history::append(&notes_history, "remember notes").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_borril"))
        .args([
            "agents", "delete", "notes", "--user", "ada", "--write", "--yes",
        ])
        .arg("--db")
        .arg(format!("sqlite://{db_text}"))
        .env("USER", "ada")
        .env("BORRIL_HOME", &home)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(!notes_history.exists());
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agents_delete_reports_input_history_removal_failure() {
    let dir = temp_dir("borril_cli_delete_history_fail");
    let home = temp_dir("borril_cli_delete_history_fail_home");
    let db = dir.join("coach.borril.db");
    let launched = seeded(&db).await;
    launched
        .runtime
        .shutdown_with_timeout(std::time::Duration::from_secs(5))
        .await;
    drop(launched);
    let db_text = db.to_string_lossy().into_owned();
    let history = borril_cli::input_history::path(&home, "coach", "ada", &db_text);
    std::fs::create_dir_all(&history).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_borril"))
        .args([
            "agents", "delete", "coach", "--user", "ada", "--write", "--yes", "--json",
        ])
        .arg("--db")
        .arg(&db)
        .env("USER", "ada")
        .env("BORRIL_HOME", &home)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["deleted"][0]["instance_id"], "coach:ada");
    assert_eq!(report["history_errors"][0]["instance_id"], "coach:ada");
    assert!(
        report["history_errors"][0]["error"]
            .as_str()
            .is_some_and(|e| !e.is_empty()),
        "{report}"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("input history"),
        "{output:?}"
    );
    assert!(history.is_dir());

    let retry = Command::new(env!("CARGO_BIN_EXE_borril"))
        .args([
            "agents", "delete", "coach", "--user", "ada", "--write", "--yes", "--json",
        ])
        .arg("--db")
        .arg(&db)
        .env("USER", "ada")
        .env("BORRIL_HOME", &home)
        .output()
        .unwrap();
    assert_eq!(retry.status.code(), Some(1), "{retry:?}");
    let report: serde_json::Value = serde_json::from_slice(&retry.stdout).unwrap();
    assert_eq!(report["deleted"].as_array().unwrap().len(), 0);
    assert_eq!(report["history_errors"][0]["instance_id"], "coach:ada");

    std::fs::remove_dir_all(&history).unwrap();
    std::fs::write(&history, "\"remember me\"\n").unwrap();
    let cleaned = Command::new(env!("CARGO_BIN_EXE_borril"))
        .args([
            "agents", "delete", "coach", "--user", "ada", "--write", "--yes", "--json",
        ])
        .arg("--db")
        .arg(&db)
        .env("USER", "ada")
        .env("BORRIL_HOME", &home)
        .output()
        .unwrap();
    assert!(cleaned.status.success(), "{cleaned:?}");
    assert!(!history.exists());
    let report: serde_json::Value = serde_json::from_slice(&cleaned.stdout).unwrap();
    assert!(report.get("history_errors").is_none(), "{report}");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agents_delete_all_users_finishes_history_cleanup_on_retry() {
    let dir = temp_dir("borril_cli_delete_all_retry");
    let home = temp_dir("borril_cli_delete_all_retry_home");
    let db = dir.join("coach.borril.db");
    let launched = seeded(&db).await;
    launched
        .runtime
        .shutdown_with_timeout(std::time::Duration::from_secs(5))
        .await;
    drop(launched);
    let db_text = db.to_string_lossy().into_owned();
    let ada = borril_cli::input_history::path(&home, "coach", "ada", &db_text);
    borril_cli::input_history::append(&ada, "remember ada").unwrap();
    let bob = borril_cli::input_history::path(&home, "coach", "bob", &db_text);
    std::fs::create_dir_all(&bob).unwrap();
    let run = || {
        Command::new(env!("CARGO_BIN_EXE_borril"))
            .args([
                "agents",
                "delete",
                "coach",
                "--all-users",
                "--yes",
                "--json",
            ])
            .arg("--db")
            .arg(&db)
            .env("USER", "ada")
            .env("BORRIL_HOME", &home)
            .output()
            .unwrap()
    };
    let first = run();
    assert_eq!(first.status.code(), Some(1), "{first:?}");
    let report: serde_json::Value = serde_json::from_slice(&first.stdout).unwrap();
    assert_eq!(report["deleted"].as_array().unwrap().len(), 2, "{report}");
    assert_eq!(report["history_errors"][0]["instance_id"], "coach:bob");
    assert!(!ada.exists());
    assert!(bob.is_dir());
    assert_eq!(stored(&db), ["notes:ada", "notes:bob"]);

    std::fs::remove_dir_all(&bob).unwrap();
    std::fs::write(&bob, "\"remember bob\"\n").unwrap();
    let retry = run();
    assert!(retry.status.success(), "{retry:?}");
    let report: serde_json::Value = serde_json::from_slice(&retry.stdout).unwrap();
    assert_eq!(report["deleted"].as_array().unwrap().len(), 0);
    assert_eq!(
        report["leftover_history_removed"][0], "coach:bob",
        "{report}"
    );
    assert!(!bob.exists());

    let done = run();
    assert!(done.status.success(), "{done:?}");
    let report: serde_json::Value = serde_json::from_slice(&done.stdout).unwrap();
    assert!(report.get("leftover_history_removed").is_none(), "{report}");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn agents_and_doctor_never_print_database_passwords() {
    let dir = temp_dir("borril_cli_redact_db");
    for url in [
        "postgres://ada:s3cret@db.invalid/app",
        "postgres://ada:s3/cr@et@db.invalid/app",
        "postgres://db.invalid/app?pass%77ord=s3cret&sslmode=disable",
    ] {
        let listed = Command::new(env!("CARGO_BIN_EXE_borril"))
            .args(["agents", "list", "--db", url])
            .env("USER", "ada")
            .env("BORRIL_HOME", &dir)
            .output()
            .unwrap();
        assert!(!listed.status.success(), "{listed:?}");
        let stderr = String::from_utf8_lossy(&listed.stderr);
        assert!(stderr.contains("SQLite files only"), "{stderr}");
        let leaks = |text: &str| text.contains("s3cret") || text.contains("s3/cr");
        assert!(!leaks(&stderr), "{stderr}");
        assert!(!leaks(&String::from_utf8_lossy(&listed.stdout)));

        let doctor = Command::new(env!("CARGO_BIN_EXE_borril"))
            .args(["doctor", "--json", "--db", url])
            .env("USER", "ada")
            .env("BORRIL_HOME", &dir)
            .env("BORRIL_CREDENTIAL_STORE", "file")
            .current_dir(&dir)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&doctor.stdout);
        let stderr = String::from_utf8_lossy(&doctor.stderr);
        assert!(!leaks(&stdout) && !leaks(&stderr), "{doctor:?}");
        let report: serde_json::Value = serde_json::from_slice(&doctor.stdout).unwrap();
        assert!(
            report["db"]["path"]
                .as_str()
                .is_some_and(|path| path.contains("db.invalid")),
            "{report}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_missing_key_names_only_the_ways_that_change_this_commands_model() {
    let dir = temp_dir("borril_cli_missing_key");
    let agent = dir.join("coach.json");
    std::fs::write(
        &agent,
        r#"{"name":"coach","model":"anthropic/claude-sonnet-5-5"}"#,
    )
    .unwrap();
    let refusal = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_borril"))
            .args(args)
            .env("BORRIL_HOME", dir.join("home"))
            .env("BORRIL_CREDENTIAL_STORE", "file")
            .env("BORRIL_MODEL", "openai/gpt-6-luna")
            .env_remove("BORRIL_CONFIG")
            .env("USER", "ada")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        String::from_utf8_lossy(&output.stderr).into_owned()
    };

    let run = refusal(&["run", agent.to_str().unwrap(), "-m", "hi"]);
    assert!(run.contains("borril connect anthropic"), "{run}");
    assert!(run.contains("another model with --model."), "{run}");
    assert!(!run.contains("BORRIL_MODEL"), "{run}");

    let chat = refusal(&["chat", "-m", "hi", "--temp"]);
    assert!(chat.contains("borril connect openai"), "{chat}");
    assert!(chat.contains("--model or BORRIL_MODEL"), "{chat}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_local_base_url_without_a_path_is_stored_with_a_warning() {
    let dir = temp_dir("borril_cli_base_url");
    let connect = |url: &str| {
        let output = Command::new(env!("CARGO_BIN_EXE_borril"))
            .args(["connect", "ollama", "--base-url", url])
            .env("BORRIL_HOME", &dir)
            .env("BORRIL_CREDENTIAL_STORE", "file")
            .env_remove("BORRIL_CONFIG")
            .env("USER", "ada")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let text = [output.stdout, output.stderr].concat();
        String::from_utf8_lossy(&text).into_owned()
    };
    for url in ["http://localhost:11434", "http://localhost:11434/"] {
        let text = connect(url);
        assert!(text.contains("http://localhost:11434/v1"), "{text}");
    }
    let text = connect("http://localhost:11434/v1");
    assert!(!text.contains("no path"), "{text}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn invalid_ui_theme_is_rejected_before_key_drop_or_attach_daemon_start() {
    let dir = temp_dir("borril_cli_theme_preflight");
    let config = dir.join("borril.toml");
    std::fs::write(&config, "[ui]\ntheme = \"nope\"\n").unwrap();
    let home = dir.join("home");
    std::fs::create_dir_all(&home).unwrap();
    for args in [
        &["attach", "--wire-in", "999999", "--wire-out", "999998"][..],
        &["connect", "--list"][..],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_borril"))
            .args(args)
            .env("BORRIL_CONFIG", &config)
            .env("BORRIL_HOME", &home)
            .env("ANTHROPIC_API_KEY", "sk-ant-env-test")
            .env("USER", "ada")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("ui.theme"), "{args:?}: {stderr}");
        assert!(
            !stderr.contains("ignoring ANTHROPIC_API_KEY"),
            "{args:?}: {stderr}"
        );
        assert!(!stderr.contains("host's pipes"), "{args:?}: {stderr}");
        assert!(!home.join("credentials.toml").exists());
    }

    let one_turn = Command::new(env!("CARGO_BIN_EXE_borril"))
        .args(["chat", "-m", "hi", "--temp"])
        .env("BORRIL_CONFIG", &config)
        .env("BORRIL_HOME", &home)
        .env("USER", "ada")
        .output()
        .unwrap();
    assert_eq!(one_turn.status.code(), Some(2), "{one_turn:?}");
    let stderr = String::from_utf8_lossy(&one_turn.stderr);
    assert!(!stderr.contains("ui.theme"), "{stderr}");
    assert!(stderr.contains("no credentials for"), "{stderr}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn observer_links_run_model_export_and_checkpoint_reads() {
    use borril_cli::link::{Backend, Submitted};
    let dir = temp_dir("borril_cli_observer_read");
    let db = dir.join("coach.borril.db");
    let launched = seeded(&db).await;
    let attach =
        borrild::serve_attach_in_process(launched.runtime.clone(), launched.config.clone());
    assert!(attach.is_some());
    let socket = borrild::attach::socket_path(&db).unwrap();
    let remote = borril_cli::link::Remote::connect(&socket, true, "viewer".into())
        .await
        .unwrap();
    let link = Backend::Remote(remote).session("coach", "bob".into());

    let Submitted::Command(model) = link
        .invoke_command("model", serde_json::json!({}))
        .await
        .unwrap()
    else {
        panic!("model is a command");
    };
    assert_eq!(model.name, "model");
    assert_eq!(model.result["current"]["model"], "demo-1");

    let Submitted::Command(export) = link
        .invoke_command("export", serde_json::json!({}))
        .await
        .unwrap()
    else {
        panic!("export is a command");
    };
    assert_eq!(export.name, "export");
    assert!(
        export.result["history"]
            .as_array()
            .is_some_and(|history| !history.is_empty()),
        "{}",
        export.result
    );

    match link
        .invoke_command("checkpoints", serde_json::json!({}))
        .await
    {
        Ok(Submitted::Command(outcome)) => assert!(outcome.result.is_array()),
        Err(e) => {
            assert!(!e.contains("not permitted"), "{e}");
            assert!(e.contains("checkpoint"), "{e}");
        }
        Ok(_) => panic!("checkpoints is a command"),
    }

    borrild::stop_attach_socket(attach).await;
    launched
        .runtime
        .shutdown_with_timeout(std::time::Duration::from_secs(5))
        .await;
    drop(launched);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_attached_always_answer_whose_resume_fails_leaves_no_rule() {
    use borril_cli::link::Backend;
    use borril_cli::ui::Decision;
    use borril_runtime::prelude::{ToolError, tool_fn};
    let dir = temp_dir("borril_cli_always_rollback");
    let db = dir.join("coach.borril.db");
    let launched = seeded(&db).await;
    launched
        .runtime
        .register_agent(
            AgentDef::new("coach")
                .model("mock/demo-1")
                .with_tool(tool_fn("lookup", |_args: serde_json::Value, _| async {
                    Ok::<_, ToolError>("ok".to_string())
                })),
        )
        .await
        .unwrap();
    let attach =
        borrild::serve_attach_in_process(launched.runtime.clone(), launched.config.clone());
    assert!(attach.is_some());
    let socket = borrild::attach::socket_path(&db).unwrap();
    let remote = borril_cli::link::Remote::connect(&socket, false, "ada terminal".into())
        .await
        .unwrap();
    let link = Backend::Remote(remote).session("coach", "ada".into());
    let interaction = borril_kernel::PendingInteraction {
        interaction_id: "stale-interaction".into(),
        kind: "tool_approval".into(),
        prompt: String::new(),
        payload: serde_json::json!({ "tool_name": "lookup", "args": {} }),
        on_steer: borril_kernel::OnSteerPolicy::Keep,
    };
    assert!(link.suggested_rule(&interaction).await.is_some());

    let answered = link.answer(&interaction, Decision::ApproveAlways).await;
    assert!(answered.is_err(), "{answered:?}");
    let id = borril_kernel::InstanceId::new("coach", "ada");
    let rules = launched.runtime.permission_rules(&id).await.unwrap();
    assert!(
        rules
            .iter()
            .all(|scoped| !scoped.rule.to_string().contains("lookup")),
        "{rules:?}"
    );

    borrild::stop_attach_socket(attach).await;
    launched
        .runtime
        .shutdown_with_timeout(std::time::Duration::from_secs(5))
        .await;
    drop(launched);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hello_the_holder_refuses_fails_at_once_without_waiting_for_the_database() {
    use borril_cli::link::{OpenFailure, open_or_attach_opt};
    use borrild::wire::{RpcError, WireFrame, read_frame, write_frame};
    let dir = temp_dir("borril_cli_attach_refused");
    let db = dir.join("coach.borril.db");
    std::fs::write(&db, b"").unwrap();
    let socket = borrild::attach::socket_path(&db).unwrap();
    borrild::attach::prepare_dir(socket.parent().unwrap()).unwrap();
    let _ = std::fs::remove_file(&socket);
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let holder = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let Ok(WireFrame::Request { id, method, .. }) = read_frame(&mut stream).await else {
            panic!("expected a hello request");
        };
        assert_eq!(method, "host.hello");
        write_frame(
            &mut stream,
            WireFrame::Response {
                id,
                result: Err(RpcError::invalid_params("this holder takes no terminals")),
            },
        )
        .await
        .unwrap();
        stream
    });

    let started = std::time::Instant::now();
    let db_text = db.to_string_lossy().into_owned();
    let opened = open_or_attach_opt(Some(db_text.as_str()), false, "ada", || async {
        Err::<(), Box<dyn std::error::Error>>("the database was opened instead".into())
    })
    .await;
    let elapsed = started.elapsed();
    match opened {
        Err(OpenFailure::Failed(message)) => {
            assert!(message.contains("refused to attach"), "{message}");
            assert!(message.contains("takes no terminals"), "{message}");
        }
        Err(OpenFailure::Held(held)) => panic!("waited for the holder: {held}"),
        Ok(_) => panic!("attached to a holder that refused"),
    }
    assert!(
        elapsed < borril_cli::link::HELD_PATIENCE / 2,
        "took {elapsed:?}"
    );
    let _stream = holder.await.unwrap();
    let _ = std::fs::remove_file(&socket);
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_only_launch_does_not_lock_migrate_register_credentials_or_sweep() {
    use borril_cli::connect::launch_read_only;
    use borrild::launch::launch_read_only as daemon_read_only;
    let dir = temp_dir("borril_cli_observer_launch");
    let db = dir.join("coach.borril.db");
    let launched = launch(DaemonOptions {
        db: Some(db.to_string_lossy().into_owned()),
        ..DaemonOptions::default()
    })
    .await
    .unwrap();
    let runtime = launched.runtime.clone();
    runtime
        .register_provider(Arc::new(ScriptedProvider::new("mock", vec![reply("Hi.")])))
        .await;
    runtime
        .register_agent(AgentDef::new("coach").model("mock/demo-1"))
        .await
        .unwrap();
    let session = runtime.session("coach", "ada");
    session.run("hello").await.unwrap();
    session
        .schedule_once(std::time::Duration::from_secs(3_600), "wake up")
        .await
        .unwrap();
    runtime
        .shutdown_with_timeout(std::time::Duration::from_secs(5))
        .await;
    drop(launched);
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute("UPDATE schedules SET next_fire_at_ms = 0", [])
            .unwrap();
    }

    let observer = launch_read_only(DaemonOptions {
        db: Some(db.to_string_lossy().into_owned()),
        ..DaemonOptions::default()
    })
    .await
    .unwrap();
    assert!(observer.env_providers.is_empty());
    assert!(observer.config.attach_socket.is_none());
    assert!(observer.runtime.list_providers().await.is_empty());
    let id = borril_kernel::InstanceId::new("coach", "ada");
    assert!(observer.runtime.inspect(&id).await.unwrap().is_some());
    let lock = borrild::sys::acquire_db_lock(&db);
    assert!(
        lock.is_ok(),
        "a read-only observer must not hold the writer lock: {}",
        lock.err().map(|e| e.to_string()).unwrap_or_default()
    );
    drop(lock);
    tokio::time::sleep(std::time::Duration::from_millis(1_300)).await;
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        let mailbox: i64 = conn
            .query_row(
                "SELECT count(*) FROM mailbox WHERE status = 'queued'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(mailbox, 0, "the due schedule must not have fired");
        let fired: i64 = conn
            .query_row(
                "SELECT coalesce(sum(fire_count), 0) FROM schedules",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(fired, 0);
    }
    observer
        .runtime
        .shutdown_with_timeout(std::time::Duration::from_secs(5))
        .await;
    drop(observer);

    let old = dir.join("old.borril.db");
    std::fs::copy(&db, &old).unwrap();
    let previous = borril_runtime::store::upgrade::CURRENT_SCHEMA_VERSION - 1;
    {
        let conn = rusqlite::Connection::open(&old).unwrap();
        conn.execute_batch(&format!("PRAGMA user_version = {previous};"))
            .unwrap();
    }
    let err = daemon_read_only(DaemonOptions {
        db: Some(old.to_string_lossy().into_owned()),
        ..DaemonOptions::default()
    })
    .await
    .err()
    .expect("an older schema is refused")
    .to_string();
    assert!(err.contains("needs upgrading"), "{err}");
    {
        let conn = rusqlite::Connection::open(&old).unwrap();
        let version: i32 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, previous);
    }
    assert!(
        std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .all(|entry| !entry.file_name().to_string_lossy().contains(".bak")),
        "opening read-only must not make a backup"
    );

    let missing = dir.join("newdir").join("missing.db");
    let observer = launch_read_only(DaemonOptions {
        db: Some(missing.to_string_lossy().into_owned()),
        ..DaemonOptions::default()
    })
    .await
    .unwrap();
    assert!(!missing.exists());
    assert!(!missing.parent().unwrap().exists());
    observer
        .runtime
        .shutdown_with_timeout(std::time::Duration::from_secs(5))
        .await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn read_only_owner_only_agent_flags_are_refused_before_creating_directories() {
    let dir = temp_dir("borril_cli_plan_refusal");
    let db = dir.join("newdir").join("nested").join("agent.db");
    let home = dir.join("home");
    let output = Command::new(env!("CARGO_BIN_EXE_borril"))
        .args(["agent", "--plan", "--user", "bob", "--db"])
        .arg(&db)
        .env("USER", "ada")
        .env("BORRIL_HOME", &home)
        .current_dir(&dir)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--plan"), "{stderr}");
    assert!(stderr.contains("read-only"), "{stderr}");
    assert!(
        !db.parent().unwrap().exists(),
        "no database directory was created"
    );
    assert!(!home.exists(), "no data directory was created");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_json_agent_without_credentials_names_borril_connect() {
    let dir = temp_dir("borril_cli_json_agent_no_credentials");
    let home = dir.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let agent = dir.join("coach.json");
    std::fs::write(
        &agent,
        r#"{"name":"coach","model":"anthropic/claude-sonnet-5-5"}"#,
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_borril"))
        .arg("run")
        .arg(&agent)
        .args(["--temp", "-m", "hi"])
        .env("USER", "ada")
        .env("HOME", &home)
        .env("BORRIL_HOME", &home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("BORRIL_CREDENTIAL_STORE", "file")
        .env_remove("BORRIL_CONFIG")
        .env_remove("BORRIL_MODEL")
        .env_remove("ANTHROPIC_API_KEY")
        .current_dir(&dir)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("borril connect anthropic"), "{stderr}");
    assert!(!stderr.contains("not registered"), "{stderr}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn jsonl_pre_turn_failures_print_only_an_error_line() {
    let dir = temp_dir("borril_cli_jsonl_validation");
    let home = dir.join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join("credentials.toml"),
        "[providers.anthropic]\nkey = \"sk-ant-test-only\"\n",
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            home.join("credentials.toml"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
    }
    for (args, expected) in [
        (vec!["chat", "--jsonl", "--temp"], "empty"),
        (
            vec!["chat", "--jsonl", "--temp", "--approve"],
            "no suspended turn",
        ),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_borril"))
            .args(&args)
            .env("USER", "ada")
            .env("BORRIL_HOME", &home)
            .env("BORRIL_CREDENTIAL_STORE", "file")
            .env_remove("ANTHROPIC_API_KEY")
            .current_dir(&dir)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        let lines: Vec<serde_json::Value> = String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0]["type"], "error", "{lines:?}");
        let message = lines[0]["message"].as_str().unwrap();
        assert!(message.contains(expected), "{message}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

fn connect_with_stdin(home: &Path, provider: &str, stdin: &str) -> std::process::Output {
    use std::io::Write;
    let mut child = Command::new(env!("CARGO_BIN_EXE_borril"))
        .args(["connect", provider])
        .env("BORRIL_HOME", home)
        .env("BORRIL_CREDENTIAL_STORE", "file")
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env_remove("BORRIL_CONFIG")
        .env_remove("OLLAMA_URL")
        .env("USER", "ada")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn connect_a_keyless_provider_from_piped_stdin_stores_only_a_base_url() {
    let dir = temp_dir("borril_cli_connect_keyless");
    let home = dir.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let credentials = home.join("credentials.toml");

    let default = connect_with_stdin(&home, "ollama", "\n");
    let stderr = String::from_utf8_lossy(&default.stderr);
    assert_eq!(default.status.code(), Some(0), "{default:?}");
    assert!(stderr.contains("Base URL of ollama"), "{stderr}");
    assert!(!stderr.contains("API key"), "{stderr}");
    let stored = std::fs::read_to_string(&credentials).unwrap();
    assert!(stored.contains("http://127.0.0.1:11434/v1"), "{stored}");
    assert!(!stored.contains("key ="), "{stored}");

    let given = connect_with_stdin(&home, "ollama", "http://10.0.0.7:11434/v1\n");
    let stderr = String::from_utf8_lossy(&given.stderr);
    assert_eq!(given.status.code(), Some(0), "{given:?}");
    assert!(!stderr.contains("API key"), "{stderr}");
    let stored = std::fs::read_to_string(&credentials).unwrap();
    assert!(stored.contains("http://10.0.0.7:11434/v1"), "{stored}");
    assert!(!stored.contains("127.0.0.1:11434"), "{stored}");
    assert!(!stored.contains("key ="), "{stored}");
    let stdout = String::from_utf8_lossy(&given.stdout);
    assert!(stdout.contains("needs no key"), "{stdout}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn connect_refuses_a_key_or_base_url_no_request_could_use_without_echoing_it() {
    let dir = temp_dir("borril_cli_connect_refusals");
    let home = dir.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let credentials = home.join("credentials.toml");
    for (provider, input) in [
        ("ollama", "sk-oops-this-is-a-key\n"),
        ("ollama", "localhost:11434\n"),
        ("anthropic", "sk-sp ace\n"),
        ("anthropic", "sk-\u{200b}z\n"),
    ] {
        let output = connect_with_stdin(&home, provider, input);
        assert_eq!(output.status.code(), Some(2), "{input:?}: {output:?}");
        let shown = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!shown.contains(input.trim()), "{input:?}: {shown}");
        assert!(
            !std::fs::read_to_string(&credentials)
                .unwrap_or_default()
                .contains(input.trim()),
            "{input:?}"
        );
    }
    let output = connect_with_stdin(&home, "ollama", "http://localhost:11434/v1\n");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn doctor_reads_credentials_config_from_the_explicit_config_file() {
    let dir = temp_dir("borril_cli_doctor_config");
    let home = dir.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let explicit = dir.join("explicit.toml");
    let env_config = dir.join("env.toml");
    std::fs::write(&explicit, "[credentials]\nstore = \"file\"\n").unwrap();
    std::fs::write(&env_config, "[credentials]\nstore = \"bogus\"\n").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_borril"))
        .args(["doctor", "--config"])
        .arg(&explicit)
        .arg("--json")
        .env("BORRIL_CONFIG", &env_config)
        .env("BORRIL_HOME", &home)
        .env("BORRIL_CREDENTIAL_STORE", "file")
        .env("USER", "ada")
        .current_dir(&dir)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("bogus"), "{stderr}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!(
            "doctor output was not JSON: {e}: {}",
            String::from_utf8_lossy(&output.stdout)
        )
    });
    assert_eq!(report["keystore"]["store"], "file", "{report}");
    assert!(
        report["checks"]
            .as_array()
            .into_iter()
            .flatten()
            .all(|check| !check["detail"]
                .as_str()
                .unwrap_or_default()
                .contains("bogus")),
        "{report}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
