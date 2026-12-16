use borril_kernel::{FailureCode, HostEvent, InstanceId, StopReason, TokenUsage, TurnOutcome};
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::prelude::*;
use borril_runtime::{BorrilStore, SqliteStore};
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

#[derive(serde::Deserialize, JsonSchema)]
struct SlowArgs {
    #[allow(dead_code)]
    seconds: u64,
}

fn answer(text: &str) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::TextDelta(text.into()),
        ProviderEvent::TextDelta(" More.".into()),
        ProviderEvent::Completed {
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
        },
    ]
}

fn slow_call() -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::ToolCallReady {
            index: 0,
            call_id: "c1".into(),
            name: "slow".into(),
            args: json!({ "seconds": 60 }),
        },
        ProviderEvent::Completed {
            stop_reason: StopReason::ToolUse,
            usage: TokenUsage::default(),
        },
    ]
}

async fn boot(
    store: Arc<SqliteStore>,
    provider: ScriptedProvider,
    runs: Arc<AtomicUsize>,
) -> BorrilRuntime {
    let slow = tool_fn("slow", move |_: SlowArgs, _: ToolCx| {
        let runs = runs.clone();
        async move {
            runs.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_secs(600)).await;
            Ok::<_, ToolError>("waited".to_string())
        }
    });
    let rt = BorrilRuntime::builder()
        .store(store)
        .provider(Arc::new(provider))
        .agent(
            AgentDef::new("assistant")
                .model("scripted/model")
                .with_tool(slow),
        )
        .build()
        .await
        .unwrap();
    rt.set_exclusive_store(true);
    rt
}

async fn start_and_stop(
    store: &Arc<SqliteStore>,
    provider: ScriptedProvider,
    runs: &Arc<AtomicUsize>,
    stop_at: impl Fn(&AgentEvent) -> bool,
) -> InstanceId {
    let first = boot(store.clone(), provider, runs.clone()).await;
    let session = first.session("assistant", "ada");
    let mut events = session.events();
    session.send("wait for it").await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(event) = events.recv().await {
            if stop_at(&event) {
                return;
            }
        }
    })
    .await
    .expect("the turn gets going");
    assert!(first.shutdown_with_timeout(Duration::from_secs(3)).await);
    session.instance_id().clone()
}

async fn finished(store: &Arc<SqliteStore>, id: &InstanceId) -> Vec<TurnOutcome> {
    for _ in 0..100 {
        let outcomes: Vec<TurnOutcome> = store
            .events_since(id, 0, 100)
            .await
            .unwrap()
            .into_iter()
            .filter_map(|rec| match rec.event {
                HostEvent::TurnFinished { outcome, .. } => Some(outcome),
                _ => None,
            })
            .collect();
        if !outcomes.is_empty() {
            return outcomes;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("no turn finished");
}

#[tokio::test]
async fn a_graceful_restart_while_the_model_answers_reruns_the_turn() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let runs = Arc::new(AtomicUsize::new(0));
    let slow_model = ScriptedProvider::new("scripted", vec![answer("Never finished.")])
        .with_token_delay(Duration::from_secs(30));
    let id = start_and_stop(&store, slow_model, &runs, |e| {
        matches!(e, AgentEvent::TurnStarted { .. })
    })
    .await;
    let left = store.inspect_instance(&id).await.unwrap().unwrap();
    assert_eq!(left.mailbox_queued, 1, "the turn waits for the next owner");
    assert!(
        store
            .events_since(&id, 0, 100)
            .await
            .unwrap()
            .iter()
            .all(|rec| !matches!(rec.event, HostEvent::TurnFinished { .. }))
    );

    let second = boot(
        store.clone(),
        ScriptedProvider::new("scripted", vec![answer("Done after the restart.")]),
        runs.clone(),
    )
    .await;
    let outcomes = finished(&store, &id).await;
    assert!(
        matches!(&outcomes[..], [TurnOutcome::Completed { output, .. }] if output.as_str().is_some_and(|o| o.starts_with("Done after the restart."))),
        "{outcomes:?}"
    );
    drop(second);
}

#[tokio::test]
async fn a_graceful_restart_during_a_tool_call_recovers_like_a_crash() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let runs = Arc::new(AtomicUsize::new(0));
    let id = start_and_stop(
        &store,
        ScriptedProvider::new("scripted", vec![slow_call()]),
        &runs,
        |e| matches!(e, AgentEvent::ToolCallStarted { .. }),
    )
    .await;
    let outcomes = finished(&store, &id).await;
    assert!(
        matches!(
            &outcomes[..],
            [TurnOutcome::Failed {
                code: FailureCode::RecoveryRequired,
                ..
            }]
        ),
        "a tool that may have run is never run twice: {outcomes:?}"
    );
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    let left = store.inspect_instance(&id).await.unwrap().unwrap();
    assert_eq!(left.lifecycle, "hibernated");
}

#[tokio::test]
async fn a_crash_during_a_tool_call_ends_the_same_way_as_a_graceful_restart() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let runs = Arc::new(AtomicUsize::new(0));
    let first = boot(
        store.clone(),
        ScriptedProvider::new("scripted", vec![slow_call()]),
        runs.clone(),
    )
    .await;
    let session = first.session("assistant", "ada");
    let mut events = session.events();
    session.send("wait for it").await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(event) = events.recv().await {
            if matches!(event, AgentEvent::ToolCallStarted { .. }) {
                return;
            }
        }
    })
    .await
    .unwrap();
    let id = session.instance_id().clone();
    std::mem::forget(first);
    let second = boot(
        store.clone(),
        ScriptedProvider::new("scripted", vec![answer("Done after the crash.")]),
        runs.clone(),
    )
    .await;
    let _ = second.reap_and_wake().await;
    let outcomes = finished(&store, &id).await;
    assert!(
        matches!(
            &outcomes[..],
            [TurnOutcome::Failed {
                code: FailureCode::RecoveryRequired,
                ..
            }]
        ),
        "{outcomes:?}"
    );
    assert_eq!(runs.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn six_graceful_restarts_while_the_model_answers_still_rerun_the_turn() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let runs = Arc::new(AtomicUsize::new(0));
    let slow = || {
        ScriptedProvider::new("scripted", vec![answer("Never finished.")])
            .with_token_delay(Duration::from_secs(30))
    };
    let id = start_and_stop(&store, slow(), &runs, |e| {
        matches!(e, AgentEvent::TurnStarted { .. })
    })
    .await;
    for _ in 0..5 {
        let owner = boot(store.clone(), slow(), runs.clone()).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let insp = store.inspect_instance(&id).await.unwrap().unwrap();
                if insp.mailbox_claimed == 1 {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the next owner picks the turn up");
        assert!(owner.shutdown_with_timeout(Duration::from_secs(3)).await);
    }
    let last = boot(
        store.clone(),
        ScriptedProvider::new("scripted", vec![answer("Done after six restarts.")]),
        runs.clone(),
    )
    .await;
    let outcomes = finished(&store, &id).await;
    assert!(
        matches!(&outcomes[..], [TurnOutcome::Completed { output, .. }]
            if output.as_str().is_some_and(|o| o.starts_with("Done after six restarts."))),
        "{outcomes:?}"
    );
    drop(last);
}
