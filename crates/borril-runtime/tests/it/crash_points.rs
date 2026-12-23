use borril_kernel::{
    FailureCode, FrameEntryKind, HostEvent, INTERRUPTED_CALL_RESULT, InstanceId, TurnOutcome,
};
use borril_providers::ScriptedProvider;
use borril_runtime::prelude::*;
use borril_runtime::{BorrilStore, Recovery, SqliteStore};
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(serde::Deserialize, JsonSchema)]
struct Args {
    #[allow(dead_code)]
    item: String,
}

#[derive(Clone, Default)]
struct Calls(Arc<Mutex<Vec<(String, String)>>>);

impl Calls {
    fn record(&self, tool: &str, call_id: &str) -> usize {
        let mut calls = self.0.lock().unwrap();
        calls.push((tool.to_string(), call_id.to_string()));
        calls.iter().filter(|(name, _)| name == tool).count()
    }

    fn of(&self, tool: &str) -> Vec<String> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|(name, _)| name == tool)
            .map(|(_, id)| id.clone())
            .collect()
    }
}

fn blocking_once(name: &'static str, calls: &Calls, recovery: Recovery) -> FnTool<Args> {
    let calls = calls.clone();
    tool_fn(name, move |_: Args, cx: ToolCx| {
        let calls = calls.clone();
        async move {
            if calls.record(name, &cx.call_id) == 1 {
                tokio::time::sleep(Duration::from_secs(600)).await;
            }
            Ok::<_, ToolError>(format!("{name} done"))
        }
    })
    .recovery(recovery)
}

fn agent(calls: &Calls) -> AgentDef {
    let lookup = {
        let calls = calls.clone();
        tool_fn("lookup", move |_: Args, cx: ToolCx| {
            let calls = calls.clone();
            async move {
                calls.record("lookup", &cx.call_id);
                Ok::<_, ToolError>("found it".to_string())
            }
        })
    };
    AgentDef::new("assistant")
        .model("scripted/model")
        .with_tool(lookup)
        .with_tool(blocking_once("send_email", calls, Recovery::Manual))
        .with_tool(blocking_once("refresh_cache", calls, Recovery::Rerun))
        .with_tool(blocking_once("charge_card", calls, Recovery::Report))
}

fn call(tool: &str) -> (&str, serde_json::Value) {
    (tool, json!({ "item": "A-1" }))
}

#[derive(Clone, Copy, Debug)]
enum Stop {
    Crash,
    Shutdown,
}

enum Point {
    ToolStarted(&'static str),
    ModelCalls(usize),
}

struct Harness {
    store: Arc<dyn BorrilStore>,
    calls: Calls,
    #[cfg(feature = "postgres")]
    pg: Option<(
        crate::pg_support::PgSchema,
        borril_runtime::store::postgres::PostgresOwnerLock,
    )>,
}

impl Harness {
    fn sqlite() -> Self {
        Self {
            store: Arc::new(SqliteStore::open_in_memory().unwrap()),
            calls: Calls::default(),
            #[cfg(feature = "postgres")]
            pg: None,
        }
    }

    #[cfg(feature = "postgres")]
    async fn postgres(url: &str) -> Self {
        let schema = crate::pg_support::PgSchema::new(url);
        let store = schema.open().await;
        let claim = store.lock_exclusive().await.unwrap();
        Self {
            store: Arc::new(store),
            calls: Calls::default(),
            pg: Some((schema, claim)),
        }
    }

    async fn boot(&self, provider: ScriptedProvider) -> BorrilRuntime {
        BorrilRuntime::builder()
            .store(self.store.clone())
            .provider(Arc::new(provider))
            .exclusive_store(true)
            .maintenance(false)
            .agent(agent(&self.calls))
            .build()
            .await
            .unwrap()
    }

    async fn reopen(&mut self) {
        #[cfg(feature = "postgres")]
        if let Some((schema, claim)) = self.pg.take() {
            drop(claim);
            let store = schema.open().await;
            let claim = store.lock_exclusive().await.unwrap();
            self.store = Arc::new(store);
            self.pg = Some((schema, claim));
        }
    }

    async fn interrupt(
        &mut self,
        script: ScriptedProvider,
        point: Point,
        stop: Stop,
    ) -> InstanceId {
        let first = self.boot(script.clone()).await;
        let session = first.session("assistant", "ada");
        let mut events = session.events();
        session.send("do the work").await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            match point {
                Point::ToolStarted(tool) => {
                    while let Some(event) = events.recv().await {
                        if matches!(&event, AgentEvent::ToolCallStarted { tool_name, .. } if tool_name == tool)
                        {
                            return;
                        }
                    }
                }
                Point::ModelCalls(n) => {
                    while script.seen_requests().len() < n {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                }
            }
        })
        .await
        .expect("the turn reaches the crash point");
        let id = session.instance_id().clone();
        match stop {
            Stop::Crash => std::mem::forget(first),
            Stop::Shutdown => assert!(first.shutdown_with_timeout(Duration::from_secs(5)).await),
        }
        self.reopen().await;
        id
    }

    async fn recover(&self, script: ScriptedProvider, id: &InstanceId) -> TurnOutcome {
        let second = self.boot(script).await;
        second.reap_and_wake().await.unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let finished = self
                    .store
                    .events_since(id, 0, 100)
                    .await
                    .unwrap()
                    .into_iter()
                    .find_map(|rec| match rec.event {
                        HostEvent::TurnFinished { outcome, .. } => Some(outcome),
                        _ => None,
                    });
                if let Some(outcome) = finished {
                    return outcome;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("the interrupted turn ends");
        second.shutdown().await;
        outcome
    }

    async fn tool_results(&self, id: &InstanceId) -> Vec<serde_json::Value> {
        self.store
            .list_frame_entries(id, 0, 100)
            .await
            .unwrap()
            .into_iter()
            .filter_map(|entry| match entry.kind {
                FrameEntryKind::ToolResult(res) => Some(res.content),
                _ => None,
            })
            .collect()
    }
}

fn completed(outcome: &TurnOutcome, text: &str) -> bool {
    matches!(outcome, TurnOutcome::Completed { output, .. } if output.as_str() == Some(text))
}

fn needs_recovery(outcome: &TurnOutcome) -> bool {
    matches!(
        outcome,
        TurnOutcome::Failed {
            code: FailureCode::RecoveryRequired,
            ..
        }
    )
}

fn script(replies: Vec<borril_providers::ScriptedTurn>) -> ScriptedProvider {
    ScriptedProvider::from_turns("scripted", replies)
}

async fn every_result_stored_resumes_with_the_next_model_call(mut h: Harness, stop: Stop) {
    let first = script(vec![
        ScriptedProvider::tool_calls([call("lookup")]).into(),
        ScriptedProvider::hold(),
    ]);
    let id = h.interrupt(first, Point::ModelCalls(2), stop).await;
    let next = script(vec![ScriptedProvider::text("Resumed.").into()]);
    let outcome = h.recover(next.clone(), &id).await;
    assert!(completed(&outcome, "Resumed."), "{outcome:?}");
    assert_eq!(
        h.calls.of("lookup").len(),
        1,
        "a finished tool never runs again"
    );
    let request = &next.seen_requests()[0];
    assert!(
        format!("{request:?}").contains("found it"),
        "the resumed call sees the stored result"
    );
}

async fn an_undeclared_tool_with_no_result_needs_recovery(mut h: Harness, stop: Stop) {
    let first = script(vec![
        ScriptedProvider::tool_calls([call("lookup")]).into(),
        ScriptedProvider::tool_calls([call("send_email")]).into(),
    ]);
    let id = h
        .interrupt(first, Point::ToolStarted("send_email"), stop)
        .await;
    let outcome = h
        .recover(script(vec![ScriptedProvider::text("Never.").into()]), &id)
        .await;
    assert!(needs_recovery(&outcome), "{outcome:?}");
    assert_eq!(h.calls.of("send_email").len(), 1);
    assert_eq!(h.calls.of("lookup").len(), 1);
}

async fn a_rerun_tool_runs_again_with_the_same_call_id(mut h: Harness, stop: Stop) {
    let first = script(vec![
        ScriptedProvider::tool_calls([call("refresh_cache")]).into(),
    ]);
    let id = h
        .interrupt(first, Point::ToolStarted("refresh_cache"), stop)
        .await;
    let outcome = h
        .recover(
            script(vec![ScriptedProvider::text("Refreshed.").into()]),
            &id,
        )
        .await;
    assert!(completed(&outcome, "Refreshed."), "{outcome:?}");
    let ids = h.calls.of("refresh_cache");
    assert_eq!(ids.len(), 2, "{ids:?}");
    assert_eq!(
        ids[0], ids[1],
        "the rerun keeps the call ID so the tool can dedupe"
    );
    assert_eq!(h.tool_results(&id).await, vec![json!("refresh_cache done")]);
}

async fn a_stored_step_stays_done_when_a_later_rerun_step_is_interrupted(
    mut h: Harness,
    stop: Stop,
) {
    let first = script(vec![
        ScriptedProvider::tool_calls([call("lookup")]).into(),
        ScriptedProvider::tool_calls([call("refresh_cache")]).into(),
    ]);
    let id = h
        .interrupt(first, Point::ToolStarted("refresh_cache"), stop)
        .await;
    let outcome = h
        .recover(
            script(vec![ScriptedProvider::text("Both done.").into()]),
            &id,
        )
        .await;
    assert!(completed(&outcome, "Both done."), "{outcome:?}");
    assert_eq!(
        h.calls.of("lookup").len(),
        1,
        "a stored step never runs again"
    );
    let ids = h.calls.of("refresh_cache");
    assert_eq!(ids.len(), 2, "{ids:?}");
    assert_eq!(ids[0], ids[1]);
    assert_eq!(
        h.tool_results(&id).await,
        vec![json!("found it"), json!("refresh_cache done")]
    );
}

async fn a_report_tool_tells_the_model_it_may_have_run(mut h: Harness, stop: Stop) {
    let first = script(vec![
        ScriptedProvider::tool_calls([call("charge_card")]).into(),
    ]);
    let id = h
        .interrupt(first, Point::ToolStarted("charge_card"), stop)
        .await;
    let next = script(vec![ScriptedProvider::text("Checked the charge.").into()]);
    let outcome = h.recover(next.clone(), &id).await;
    assert!(completed(&outcome, "Checked the charge."), "{outcome:?}");
    assert_eq!(
        h.calls.of("charge_card").len(),
        1,
        "a reported call never runs again"
    );
    assert_eq!(
        h.tool_results(&id).await,
        vec![json!({ "error": INTERRUPTED_CALL_RESULT })]
    );
    assert!(format!("{:?}", next.seen_requests()[0]).contains("may or may not"));
}

async fn one_undeclared_call_in_a_batch_holds_back_its_rerun_sibling(mut h: Harness, stop: Stop) {
    let first = script(vec![
        ScriptedProvider::tool_calls([call("refresh_cache"), call("send_email")]).into(),
    ]);
    let id = h
        .interrupt(first, Point::ToolStarted("send_email"), stop)
        .await;
    let outcome = h
        .recover(script(vec![ScriptedProvider::text("Never.").into()]), &id)
        .await;
    assert!(needs_recovery(&outcome), "{outcome:?}");
    assert!(h.calls.of("refresh_cache").len() <= 1);
    assert_eq!(h.calls.of("send_email").len(), 1);
}

#[tokio::test]
async fn sqlite_crash_with_every_result_stored_resumes() {
    every_result_stored_resumes_with_the_next_model_call(Harness::sqlite(), Stop::Crash).await;
}

#[tokio::test]
async fn sqlite_shutdown_with_every_result_stored_resumes() {
    every_result_stored_resumes_with_the_next_model_call(Harness::sqlite(), Stop::Shutdown).await;
}

#[tokio::test]
async fn sqlite_crash_after_an_undeclared_intent_needs_recovery() {
    an_undeclared_tool_with_no_result_needs_recovery(Harness::sqlite(), Stop::Crash).await;
}

#[tokio::test]
async fn sqlite_crash_reruns_a_rerun_tool() {
    a_rerun_tool_runs_again_with_the_same_call_id(Harness::sqlite(), Stop::Crash).await;
}

#[tokio::test]
async fn sqlite_crash_keeps_a_stored_step_and_reruns_the_next() {
    a_stored_step_stays_done_when_a_later_rerun_step_is_interrupted(Harness::sqlite(), Stop::Crash)
        .await;
}

#[tokio::test]
async fn sqlite_crash_reports_a_report_tool() {
    a_report_tool_tells_the_model_it_may_have_run(Harness::sqlite(), Stop::Crash).await;
}

#[tokio::test]
async fn sqlite_crash_with_a_mixed_batch_needs_recovery() {
    one_undeclared_call_in_a_batch_holds_back_its_rerun_sibling(Harness::sqlite(), Stop::Crash)
        .await;
}

#[tokio::test]
async fn the_testing_guide_restart_recovers_a_file_database() {
    let db = std::env::temp_dir().join(format!("borril-crash-{}.db", uuid::Uuid::new_v4()));
    let calls = Calls::default();
    let boot = |model: ScriptedProvider| {
        let db = db.clone();
        let calls = calls.clone();
        async move {
            BorrilRuntime::builder()
                .sqlite_file(&db)
                .provider(Arc::new(model))
                .agent(agent(&calls))
                .build()
                .await
                .unwrap()
        }
    };

    let model = ScriptedProvider::from_turns(
        "scripted",
        vec![
            ScriptedProvider::tool_calls([call("lookup")]).into(),
            ScriptedProvider::hold(),
        ],
    );
    let first = boot(model.clone()).await;
    let session = first.session("assistant", "user-42");
    session
        .send_with_idempotency("Find A-1.", "find-a-1")
        .await
        .unwrap();
    while model.seen_requests().len() < 2 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    first.shutdown().await;

    let second = boot(ScriptedProvider::new(
        "scripted",
        vec![ScriptedProvider::text("Found A-1.")],
    ))
    .await;
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        second
            .session("assistant", "user-42")
            .send_with_idempotency("Find A-1.", "find-a-1")
            .await
            .unwrap()
            .collect_result(),
    )
    .await
    .expect("the resumed turn finishes")
    .unwrap();
    assert!(
        completed(&result.outcome, "Found A-1."),
        "{:?}",
        result.outcome
    );
    assert_eq!(calls.of("lookup").len(), 1);
    second.shutdown().await;
    let _ = std::fs::remove_file(&db);
}

#[cfg(feature = "postgres")]
mod postgres {
    use super::*;

    macro_rules! pg_case {
        ($name:ident, $case:ident) => {
            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn $name() {
                let Some(url) = crate::pg_support::url() else {
                    return;
                };
                $case(Harness::postgres(&url).await, Stop::Shutdown).await;
            }
        };
    }

    pg_case!(
        postgres_every_result_stored_resumes,
        every_result_stored_resumes_with_the_next_model_call
    );
    pg_case!(
        postgres_an_undeclared_intent_needs_recovery,
        an_undeclared_tool_with_no_result_needs_recovery
    );
    pg_case!(
        postgres_reruns_a_rerun_tool,
        a_rerun_tool_runs_again_with_the_same_call_id
    );
    pg_case!(
        postgres_reports_a_report_tool,
        a_report_tool_tells_the_model_it_may_have_run
    );
    pg_case!(
        postgres_keeps_a_stored_step_and_reruns_the_next,
        a_stored_step_stays_done_when_a_later_rerun_step_is_interrupted
    );
    pg_case!(
        postgres_a_mixed_batch_needs_recovery,
        one_undeclared_call_in_a_batch_holds_back_its_rerun_sibling
    );
}
