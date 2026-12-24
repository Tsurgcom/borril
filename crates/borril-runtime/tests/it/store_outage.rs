use borril_kernel::{FailureCode, HostEvent, InstanceId, TurnOutcome};
use borril_providers::ScriptedProvider;
use borril_runtime::prelude::*;
use borril_runtime::{AgentEvent, BorrilStore, SqliteStore};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;

const EVERY_WRITE: &[(&str, &str)] = &[
    ("frame_entries", "INSERT"),
    ("durable_events", "INSERT"),
    ("instances", "UPDATE"),
];
const EVENTS_ONLY: &[(&str, &str)] = &[("durable_events", "INSERT")];

struct Database(PathBuf);

impl Database {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!(
            "borril-outage-{}.db",
            uuid::Uuid::new_v4().simple()
        )))
    }

    fn store(&self) -> Arc<dyn BorrilStore> {
        Arc::new(SqliteStore::open_file(&self.0).unwrap())
    }

    fn fail(&self, writes: &[(&str, &str)]) {
        for (table, write) in writes {
            self.execute(&format!(
                "CREATE TRIGGER outage_{table} BEFORE {write} ON {table}
                 BEGIN SELECT RAISE(ABORT, 'disk full'); END"
            ));
        }
    }

    fn work_again(&self, writes: &[(&str, &str)]) {
        for (table, _) in writes {
            self.execute(&format!("DROP TRIGGER outage_{table}"));
        }
    }

    fn execute(&self, sql: &str) {
        let conn = rusqlite::Connection::open(Path::new(&self.0)).unwrap();
        conn.busy_timeout(Duration::from_secs(5)).unwrap();
        conn.execute_batch(sql).unwrap();
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.0.display()));
        }
    }
}

#[derive(serde::Deserialize, JsonSchema)]
struct NoArgs {}

async fn endings(runtime: &BorrilRuntime, id: &InstanceId) -> Vec<(String, TurnOutcome)> {
    let records = runtime.events_since(id, 0, 200).await.unwrap();
    records
        .into_iter()
        .filter_map(|record| match record.event {
            HostEvent::TurnFinished {
                turn_id, outcome, ..
            } => Some((turn_id, outcome)),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_turn_whose_end_was_not_stored_is_recovered_and_the_queue_goes_on() {
    let database = Database::new();
    let started = Arc::new(Notify::new());
    let go_on = Arc::new(Notify::new());
    let charge = tool_fn("charge", {
        let (started, go_on) = (started.clone(), go_on.clone());
        move |_: NoArgs, _: ToolCx| {
            let (started, go_on) = (started.clone(), go_on.clone());
            async move {
                started.notify_one();
                go_on.notified().await;
                Ok::<_, ToolError>("charged")
            }
        }
    })
    .permission(borril_kernel::Permission::Allow);
    let runtime = BorrilRuntime::builder()
        .store(database.store())
        .provider(Arc::new(ScriptedProvider::new(
            "scripted",
            vec![
                ScriptedProvider::tool_calls([("charge", json!({}))]),
                ScriptedProvider::text("second"),
            ],
        )))
        .agent(
            AgentDef::new("assistant")
                .model("scripted/model")
                .with_tool(charge),
        )
        .build()
        .await
        .unwrap();
    let id = InstanceId::new("assistant", "ada");
    let announced = Arc::new(Mutex::new(Vec::new()));
    let mut events = runtime.instance_events(&id);
    let heard = announced.clone();
    tokio::spawn(async move {
        while let Some(event) = events.recv().await {
            if let AgentEvent::TurnFinished {
                turn_id, outcome, ..
            } = event
            {
                heard.lock().unwrap().push((turn_id, outcome));
            }
        }
    });

    let (first, _) = runtime
        .dispatch(&id, "ask", json!({ "text": "charge me" }), None, None)
        .await
        .unwrap();
    started.notified().await;
    let (second, _) = runtime
        .dispatch(&id, "ask", json!({ "text": "and then" }), None, None)
        .await
        .unwrap();
    database.fail(EVERY_WRITE);
    go_on.notify_one();
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(endings(&runtime, &id).await.is_empty());
    assert_eq!(*announced.lock().unwrap(), vec![]);
    database.work_again(EVERY_WRITE);

    tokio::time::timeout(Duration::from_secs(10), async {
        while endings(&runtime, &id).await.len() < 2 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("both turns end without another command");
    let stored = endings(&runtime, &id).await;
    assert_eq!(stored.len(), 2, "{stored:?}");
    assert_eq!(stored[0].0, first);
    assert!(
        matches!(
            stored[0].1,
            TurnOutcome::Failed {
                code: FailureCode::RecoveryRequired,
                ..
            }
        ),
        "{stored:?}"
    );
    assert_eq!(stored[1].0, second);
    assert!(
        matches!(stored[1].1, TurnOutcome::Completed { .. }),
        "{stored:?}"
    );
    runtime.shutdown().await;
}

async fn an_answer_the_store_refused_can_be_given_again(refused: &[(&str, &str)]) {
    let database = Database::new();
    let note = tool_fn("write_note", |_: NoArgs, _: ToolCx| async move {
        Ok::<_, ToolError>("wrote it")
    })
    .permission(borril_kernel::Permission::Ask);
    let runtime = BorrilRuntime::builder()
        .store(database.store())
        .provider(Arc::new(ScriptedProvider::new(
            "scripted",
            vec![
                ScriptedProvider::tool_calls([("write_note", json!({}))]),
                ScriptedProvider::text("noted"),
            ],
        )))
        .agent(
            AgentDef::new("assistant")
                .model("scripted/model")
                .with_tool(note),
        )
        .build()
        .await
        .unwrap();
    let session = runtime.session("assistant", "ada");
    let suspended = session.run("note it").await.unwrap();
    let TurnOutcome::Suspended { interaction, .. } = suspended.outcome else {
        panic!("expected an approval request, got {:?}", suspended.outcome);
    };

    database.fail(refused);
    match session.approve(interaction.interaction_id.clone()).await {
        Err(error) => assert!(error.to_string().contains("disk full"), "{error}"),
        Ok(first) => {
            let first = tokio::time::timeout(Duration::from_secs(10), first.collect_result())
                .await
                .expect("the refused answer's stream ends")
                .unwrap();
            assert!(
                matches!(&first.outcome, TurnOutcome::Suspended { interaction: again, .. }
                    if again.interaction_id == interaction.interaction_id),
                "{:?}",
                first.outcome
            );
        }
    }
    database.work_again(refused);

    let resumed = session.approve(interaction.interaction_id).await.unwrap();
    assert_eq!(resumed.turn_id(), suspended.turn_id);
    let result = tokio::time::timeout(Duration::from_secs(10), resumed.collect_result())
        .await
        .expect("the resumed turn ends")
        .unwrap();
    assert_eq!(result.text, "noted");
    runtime.shutdown().await;
}

#[tokio::test]
async fn an_answer_lost_to_an_outage_can_be_given_again() {
    an_answer_the_store_refused_can_be_given_again(EVERY_WRITE).await;
}

#[tokio::test]
async fn an_answer_lost_to_one_failed_write_can_be_given_again() {
    an_answer_the_store_refused_can_be_given_again(EVENTS_ONLY).await;
}
