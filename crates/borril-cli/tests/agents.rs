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
