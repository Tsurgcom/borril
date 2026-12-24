use borril_kernel::{CancelScope, ProactiveSettings, TimeSettings, TurnOutcome};
use borril_providers::ScriptedProvider;
use borril_runtime::prelude::*;
use borril_runtime::{BorrilStore, ProactiveOutcome, RetentionPolicy, SqliteStore};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

#[derive(serde::Deserialize, JsonSchema)]
struct NoteArgs {
    text: String,
}

#[derive(Clone, Copy, Debug)]
enum Since {
    AFailedProactiveCheck,
    PrunedEvents,
}

struct Waiting {
    runtime: BorrilRuntime,
    session: Session,
    turn_id: String,
    interaction_id: String,
}

async fn waiting_for_approval(store: Arc<dyn BorrilStore>, key: &str, since: Since) -> Waiting {
    let note = tool_fn("write_note", |args: NoteArgs, _: ToolCx| async move {
        Ok::<_, ToolError>(format!("wrote {}", args.text))
    })
    .permission(borril_kernel::Permission::Ask);
    let runtime = BorrilRuntime::builder()
        .store(store.clone())
        .provider(Arc::new(ScriptedProvider::new(
            "scripted",
            vec![
                ScriptedProvider::tool_calls([("write_note", json!({ "text": "hi" }))]),
                ScriptedProvider::text("noted"),
            ],
        )))
        .schedule_sweep_interval(Duration::from_secs(3600))
        .agent(
            AgentDef::new("assistant")
                .model("scripted/model")
                .with_tool(note)
                .time(TimeSettings {
                    proactive: Some(ProactiveSettings::new(
                        Duration::from_secs(3600),
                        "Say something useful.",
                    )),
                    ..TimeSettings::default()
                }),
        )
        .build()
        .await
        .unwrap();
    let session = runtime.session("assistant", key);
    let suspended = session.run("note it").await.unwrap();
    let TurnOutcome::Suspended { interaction, .. } = suspended.outcome else {
        panic!("expected an approval request, got {:?}", suspended.outcome);
    };
    match since {
        Since::AFailedProactiveCheck => {
            runtime
                .set_daily_spend_cap(key, Some(borril_kernel::Limit::At(0)))
                .await
                .unwrap();
            let check = session.check_proactive().await.unwrap();
            assert!(
                matches!(check, ProactiveOutcome::Failed { .. }),
                "{check:?}"
            );
        }
        Since::PrunedEvents => {
            let pruned = runtime
                .gc(&RetentionPolicy::all_created_before(u64::MAX >> 1))
                .await
                .unwrap();
            assert!(pruned.durable_events_deleted > 0);
        }
    }
    Waiting {
        runtime,
        session,
        turn_id: suspended.turn_id,
        interaction_id: interaction.interaction_id,
    }
}

async fn an_approval_resumes_its_own_turn(store: Arc<dyn BorrilStore>) {
    for (key, since) in [
        ("checked", Since::AFailedProactiveCheck),
        ("pruned", Since::PrunedEvents),
    ] {
        let waiting = waiting_for_approval(store.clone(), key, since).await;
        let resumed = waiting
            .session
            .approve(waiting.interaction_id)
            .await
            .unwrap();
        assert_eq!(resumed.turn_id(), waiting.turn_id, "{since:?}");
        let result = tokio::time::timeout(Duration::from_secs(10), resumed.collect_result())
            .await
            .expect("the resumed turn's stream ends")
            .unwrap();
        assert_eq!(result.text, "noted");
        waiting.runtime.shutdown().await;
    }
}

async fn a_waiting_turn_is_cancelled_by_its_id(store: Arc<dyn BorrilStore>) {
    for (key, since) in [
        ("checked", Since::AFailedProactiveCheck),
        ("pruned", Since::PrunedEvents),
    ] {
        let waiting = waiting_for_approval(store.clone(), key, since).await;
        let id = waiting.session.instance_id();
        assert!(
            !waiting
                .runtime
                .cancel_turn(id, "turn_unknown", CancelScope::Tree)
                .await
                .unwrap()
        );
        assert!(
            waiting
                .runtime
                .cancel_turn(id, &waiting.turn_id, CancelScope::Tree)
                .await
                .unwrap(),
            "{since:?}"
        );
        tokio::time::timeout(Duration::from_secs(10), async {
            while waiting
                .runtime
                .inspect(id)
                .await
                .unwrap()
                .unwrap()
                .suspended_interaction
                .is_some()
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the approval is gone");
        waiting.runtime.shutdown().await;
    }
}

#[tokio::test]
async fn an_approval_resumes_its_own_turn_whatever_the_event_log_holds() {
    an_approval_resumes_its_own_turn(Arc::new(SqliteStore::open_in_memory().unwrap())).await;
}

#[tokio::test]
async fn a_waiting_turn_is_cancelled_by_its_id_whatever_the_event_log_holds() {
    a_waiting_turn_is_cancelled_by_its_id(Arc::new(SqliteStore::open_in_memory().unwrap())).await;
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn waiting_turns_keep_their_id_on_postgres() {
    let Some(url) = crate::pg_support::url() else {
        return;
    };
    let schema = crate::pg_support::PgSchema::new(&url);
    an_approval_resumes_its_own_turn(Arc::new(schema.open().await)).await;
    let schema = crate::pg_support::PgSchema::new(&url);
    a_waiting_turn_is_cancelled_by_its_id(Arc::new(schema.open().await)).await;
}
