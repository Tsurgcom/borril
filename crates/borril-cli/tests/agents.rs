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
