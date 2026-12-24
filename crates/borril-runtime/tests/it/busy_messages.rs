use borril_kernel::{
    BudgetPolicy, FrameEntryKind, InstanceId, PortSpec, ProjectedRequest, StopReason, StreamMode,
    TokenUsage,
};
use borril_providers::{
    ProviderCapabilities, ProviderError, ProviderEvent, ProviderEventStream, ProviderSession,
    ScriptedProvider, SessionConfig,
};
use borril_runtime::prelude::*;
use borril_runtime::{BorrilStore, CompactionStatus, RuntimeError, SqliteStore};
use futures::StreamExt;
use serde_json::json;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
enum Step {
    Emit(ProviderEvent),
    Hold,
}

struct Calls {
    scripts: Mutex<VecDeque<Vec<Step>>>,
    seen: Mutex<Vec<String>>,
    next: AtomicUsize,
    entered: mpsc::UnboundedSender<usize>,
    release: Notify,
    window: u32,
}

struct Held(Arc<Calls>);

struct HeldSession(Arc<Calls>);

#[async_trait]
impl ModelProvider for Held {
    fn id(&self) -> &str {
        "mock"
    }

    fn capabilities(&self, model: &str) -> ProviderCapabilities {
        ProviderCapabilities {
            max_context_tokens: self.0.window,
            ..ScriptedProvider::new("mock", vec![]).capabilities(model)
        }
    }

    async fn open_session(
        &self,
        _config: SessionConfig,
    ) -> Result<Box<dyn ProviderSession>, ProviderError> {
        Ok(Box::new(HeldSession(self.0.clone())))
    }
}

#[async_trait]
impl ProviderSession for HeldSession {
    async fn stream(
        &mut self,
        request: ProjectedRequest,
        cancel: CancellationToken,
    ) -> Result<ProviderEventStream, ProviderError> {
        let calls = self.0.clone();
        let index = calls.next.fetch_add(1, Ordering::SeqCst);
        calls.seen.lock().unwrap().push(format!("{request:?}"));
        let steps: VecDeque<Step> = calls
            .scripts
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| text("(unscripted)"))
            .into();
        let stream = futures::stream::unfold(
            (steps, calls, cancel),
            move |(mut steps, calls, cancel)| async move {
                loop {
                    match steps.pop_front()? {
                        Step::Emit(event) => return Some((event, (steps, calls, cancel))),
                        Step::Hold => {
                            let _ = calls.entered.send(index);
                            tokio::select! {
                                () = calls.release.notified() => {}
                                () = cancel.cancelled() => return None,
                            }
                        }
                    }
                }
            },
        );
        Ok(Box::pin(stream))
    }

    async fn reset_continuation(&mut self, _reason: &str) {}
}

fn text(text: &str) -> Vec<Step> {
    ScriptedProvider::text(text)
        .into_iter()
        .map(Step::Emit)
        .collect()
}

fn held(mut steps: Vec<Step>, at: usize) -> Vec<Step> {
    steps.insert(at, Step::Hold);
    steps
}

fn call_tool(name: &str) -> Vec<Step> {
    ScriptedProvider::tool_calls([(name, json!({}))])
        .into_iter()
        .map(Step::Emit)
        .collect()
}

struct Harness {
    runtime: BorrilRuntime,
    calls: Arc<Calls>,
    entered: mpsc::UnboundedReceiver<usize>,
    tool_entered: mpsc::UnboundedReceiver<()>,
    tool_release: Arc<Notify>,
}

impl Harness {
    async fn new(scripts: Vec<Vec<Step>>, budget: BudgetPolicy, window: u32) -> Self {
        Self::on_store(scripts, budget, window, None).await
    }

    async fn on_store(
        scripts: Vec<Vec<Step>>,
        budget: BudgetPolicy,
        window: u32,
        store: Option<&std::path::Path>,
    ) -> Self {
        let (tx, entered) = mpsc::unbounded_channel();
        let calls = Arc::new(Calls {
            scripts: Mutex::new(scripts.into()),
            seen: Mutex::new(Vec::new()),
            next: AtomicUsize::new(0),
            entered: tx,
            release: Notify::new(),
            window,
        });
        let (tool_tx, tool_entered) = mpsc::unbounded_channel();
        let tool_release = Arc::new(Notify::new());
        let release = tool_release.clone();
        let pause = tool_fn("pause", move |_: NoArgs, _: ToolCx| {
            let tx = tool_tx.clone();
            let release = release.clone();
            async move {
                let _ = tx.send(());
                release.notified().await;
                Ok::<_, ToolError>("paused".to_string())
            }
        });
        let approve = tool_fn("approve_me", |_: NoArgs, _: ToolCx| async {
            Ok::<_, ToolError>("approved".to_string())
        })
        .permission(Permission::Ask);
        let mut builder = BorrilRuntime::builder()
            .provider(Arc::new(Held(calls.clone())))
            .agent(
                AgentDef::new("gated")
                    .model("mock/m")
                    .budget_policy(budget.clone())
                    .port(PortSpec {
                        id: DEFAULT_PORT_ID.into(),
                        output_schema: None,
                        stream_mode: StreamMode::BufferedGated,
                        has_verifier_gate: false,
                        max_gate_retries: 0,
                        reasoning_effort: None,
                    }),
            )
            .agent(
                AgentDef::new("busy")
                    .model("mock/m")
                    .budget_policy(budget)
                    .with_tool(pause)
                    .with_tool(approve),
            );
        if let Some(path) = store {
            builder = builder
                .store(Arc::new(SqliteStore::open_file(path).unwrap()))
                .lease_duration(Duration::from_secs(1));
        }
        let runtime = builder.build().await.unwrap();
        Self {
            runtime,
            calls,
            entered,
            tool_entered,
            tool_release,
        }
    }

    async fn entered(&mut self) -> usize {
        tokio::time::timeout(Duration::from_secs(10), self.entered.recv())
            .await
            .expect("a held model call")
            .unwrap()
    }

    fn release(&self) {
        self.calls.release.notify_one();
    }

    fn seen(&self, index: usize) -> String {
        self.calls.seen.lock().unwrap()[index].clone()
    }

    fn seen_count(&self) -> usize {
        self.calls.seen.lock().unwrap().len()
    }

    async fn steer_entries(&self, key: &str, needle: &str) -> usize {
        self.runtime
            .list_frame_entries(&InstanceId::new("busy", key), 0, 1000)
            .await
            .unwrap()
            .iter()
            .filter(|e| {
                e.metadata.is_steer
                    && matches!(&e.kind, FrameEntryKind::SystemNotice { text } if text == needle)
            })
            .count()
    }
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct NoArgs {}

fn quiet_budget() -> BudgetPolicy {
    BudgetPolicy {
        compact_ahead_percent: 0,
        idle_evict_ms: 60_000,
        ..BudgetPolicy::default()
    }
}

#[tokio::test]
async fn busy_a_a_steer_before_output_restarts_the_call_with_the_steer() {
    let mut h = Harness::new(
        vec![held(text("stale"), 0), text("fresh")],
        quiet_budget(),
        100_000,
    )
    .await;
    let session = h.runtime.session("busy", "a");
    let stream = session.send("hello").await.unwrap();
    assert_eq!(h.entered().await, 0);
    assert!(session.steer("use metric").await.unwrap());
    let result = stream.collect_result().await.unwrap();
    assert_eq!(result.text, "fresh");
    assert_eq!(h.seen_count(), 2);
    assert!(!h.seen(0).contains("use metric"));
    assert!(h.seen(1).contains("use metric"));
    assert_eq!(h.steer_entries("a", "use metric").await, 1);
    h.runtime.shutdown().await;
}

#[tokio::test]
async fn busy_a_a_steer_after_output_started_gets_one_more_call() {
    let mut h = Harness::new(
        vec![held(text("partial"), 1), text("after the steer")],
        quiet_budget(),
        100_000,
    )
    .await;
    let session = h.runtime.session("busy", "a2");
    let stream = session.send("hello").await.unwrap();
    assert_eq!(h.entered().await, 0);
    assert!(session.steer("also mention rain").await.unwrap());
    h.release();
    let result = stream.collect_result().await.unwrap();
    assert_eq!(result.text, "after the steer");
    assert_eq!(h.seen_count(), 2);
    assert!(h.seen(1).contains("also mention rain"));
    assert_eq!(h.steer_entries("a2", "also mention rain").await, 1);
    h.runtime.shutdown().await;
}

#[tokio::test]
async fn busy_b_a_steer_during_tool_execution_reaches_the_next_call_once() {
    let mut h = Harness::new(
        vec![call_tool("pause"), text("done")],
        quiet_budget(),
        100_000,
    )
    .await;
    let session = h.runtime.session("busy", "b");
    let stream = session.send("go").await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), h.tool_entered.recv())
        .await
        .unwrap();
    assert!(session.steer("skip the rest").await.unwrap());
    let queued = {
        let session = h.runtime.session("busy", "b");
        tokio::spawn(async move { session.run("next question").await })
    };
    h.tool_release.notify_one();
    assert_eq!(stream.collect_result().await.unwrap().text, "done");
    assert!(h.seen(1).contains("skip the rest"));
    assert!(!h.seen(1).contains("next question"));
    assert_eq!(queued.await.unwrap().unwrap().text, "(unscripted)");
    assert!(h.seen(2).contains("next question"));
    assert_eq!(h.steer_entries("b", "skip the rest").await, 1);
    h.runtime.shutdown().await;
}

#[test]
fn busy_b_an_accepted_steer_survives_a_crash_and_is_read_once() {
    let path = std::env::temp_dir().join(format!("borril-steer-{}.db", uuid::Uuid::new_v4()));
    let id = InstanceId::new("busy", "crash");
    let crashing = tokio::runtime::Runtime::new().unwrap();
    crashing.block_on(async {
        let mut crashed = Harness::on_store(
            vec![call_tool("pause")],
            quiet_budget(),
            100_000,
            Some(&path),
        )
        .await;
        let session = crashed.runtime.session("busy", "crash");
        std::mem::forget(session.send("go").await.unwrap());
        tokio::time::timeout(Duration::from_secs(10), crashed.tool_entered.recv())
            .await
            .unwrap();
        assert!(session.steer("keep it short").await.unwrap());
        let pending = SqliteStore::open_file(&path)
            .unwrap()
            .load_pending_steers(&id)
            .await
            .unwrap();
        assert_eq!(pending.len(), 1, "{pending:?}");
        assert_eq!(pending[0].1.content, "keep it short");
        std::mem::forget(crashed);
    });
    crashing.shutdown_background();
    std::thread::sleep(Duration::from_millis(1_200));
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(recover_the_steer(&path, &id));
}

async fn recover_the_steer(path: &std::path::Path, id: &InstanceId) {
    let path = path.to_path_buf();
    let restarted = Harness::on_store(
        vec![text("short"), text("again")],
        quiet_budget(),
        100_000,
        Some(&path),
    )
    .await;
    restarted
        .runtime
        .session("busy", "crash")
        .run("and now?")
        .await
        .unwrap();
    assert!(restarted.seen(0).contains("keep it short"));
    assert_eq!(restarted.steer_entries("crash", "keep it short").await, 1);
    let store = SqliteStore::open_file(&path).unwrap();
    assert!(store.load_pending_steers(id).await.unwrap().is_empty());
    restarted.runtime.shutdown().await;

    let again = Harness::on_store(vec![text("third")], quiet_budget(), 100_000, Some(&path)).await;
    again
        .runtime
        .session("busy", "crash")
        .run("still there?")
        .await
        .unwrap();
    assert_eq!(again.steer_entries("crash", "keep it short").await, 1);
    assert_eq!(again.seen(0).matches("keep it short").count(), 1);
    again.runtime.shutdown().await;
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn busy_a_steer_keeps_its_sender_in_history_after_a_reload() {
    let path = std::env::temp_dir().join(format!("borril-steer-by-{}.db", uuid::Uuid::new_v4()));
    let id = InstanceId::new("busy", "by");
    let mut h = Harness::on_store(
        vec![held(text("stale"), 0), text("fresh")],
        quiet_budget(),
        100_000,
        Some(&path),
    )
    .await;
    let stream = h.runtime.session("busy", "by").send("hello").await.unwrap();
    assert_eq!(h.entered().await, 0);
    assert!(
        h.runtime
            .steer_as(&id, "use metric", "left terminal")
            .await
            .unwrap()
    );
    assert_eq!(stream.collect_result().await.unwrap().text, "fresh");
    h.runtime.shutdown().await;
    drop(h);

    let reopened = Harness::on_store(vec![], quiet_budget(), 100_000, Some(&path)).await;
    let senders: Vec<_> = reopened
        .runtime
        .list_frame_entries(&id, 0, 1000)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.metadata.is_steer)
        .map(|e| e.metadata.sender)
        .collect();
    assert_eq!(senders, vec![Some("left terminal".to_string())]);
    reopened.runtime.shutdown().await;
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn a_steer_that_looks_like_a_command_is_plain_text() {
    let mut h = Harness::new(
        vec![call_tool("pause"), text("done")],
        quiet_budget(),
        100_000,
    )
    .await;
    let session = h.runtime.session("busy", "slash");
    let stream = session.send("go").await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), h.tool_entered.recv())
        .await
        .unwrap();
    assert!(session.steer("/compact /delete now").await.unwrap());
    h.tool_release.notify_one();
    assert_eq!(stream.collect_result().await.unwrap().text, "done");
    assert!(h.seen(1).contains("/compact /delete now"));
    assert_eq!(h.seen_count(), 2);
    let info = h
        .runtime
        .inspect(session.instance_id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(info.checkpoint_seq, 0);
    assert_eq!(h.steer_entries("slash", "/compact /delete now").await, 1);
    h.runtime.shutdown().await;
}

#[tokio::test]
async fn busy_b_a_steer_left_unread_by_a_cancelled_turn_stays_in_history() {
    let mut h = Harness::new(vec![call_tool("pause")], quiet_budget(), 100_000).await;
    let session = h.runtime.session("busy", "b2");
    let stream = session.send("go").await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), h.tool_entered.recv())
        .await
        .unwrap();
    assert!(session.steer("never mind").await.unwrap());
    session.cancel().await;
    let _ = stream.collect_result().await;
    assert_eq!(h.steer_entries("b2", "never mind").await, 1);
    h.runtime.shutdown().await;
}

#[tokio::test]
async fn a_snapshot_shows_a_streamed_reply_so_far_and_never_a_gated_draft() {
    for (agent, shown) in [("busy", "a draft"), ("gated", "")] {
        let mut h = Harness::new(vec![held(text("a draft"), 1)], quiet_budget(), 100_000).await;
        let session = h.runtime.session(agent, "s");
        let stream = session.send("hello").await.unwrap();
        h.entered().await;
        let live = h.runtime.inspect(session.instance_id()).await;
        let turn = live.unwrap().unwrap().active_turn.unwrap();
        assert_eq!(turn.turn_id, stream.turn_id());
        assert_eq!(turn.text, shown, "{agent}");
        h.release();
        assert_eq!(stream.collect_result().await.unwrap().text, "a draft");
        h.runtime.shutdown().await;
    }
}

#[tokio::test]
async fn a_snapshot_during_a_tool_call_leaves_out_the_text_already_in_the_history() {
    let mut step = call_tool("pause");
    step.insert(
        0,
        Step::Emit(ProviderEvent::TextDelta("Let me look.".into())),
    );
    let mut h = Harness::new(vec![step, text("Found it.")], quiet_budget(), 100_000).await;
    let session = h.runtime.session("busy", "s");
    let mut watched = h.runtime.subscribe_instance(session.instance_id());
    let stream = session.send("hello").await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), h.tool_entered.recv())
        .await
        .unwrap();
    let live = h.runtime.inspect(session.instance_id()).await;
    let turn = live.unwrap().unwrap().active_turn.unwrap();
    assert_eq!(turn.text, "");
    let stored = watched.delta_rx.try_recv().unwrap();
    assert_eq!(stored.delta, "Let me look.");
    assert!(stored.seq <= turn.text_stream_seq);
    h.tool_release.notify_one();
    assert_eq!(stream.collect_result().await.unwrap().text, "Found it.");
    let later = watched.delta_rx.try_recv().unwrap();
    assert_eq!(later.delta, "Found it.");
    assert!(later.seq > turn.text_stream_seq);
    h.runtime.shutdown().await;
}

#[tokio::test]
async fn a_snapshot_before_a_retry_leaves_out_the_text_the_retry_replaces() {
    let broken = vec![
        Step::Emit(ProviderEvent::TextDelta("Half a rep".into())),
        Step::Emit(ProviderEvent::Error(ProviderError::TransientNetwork {
            detail: "connection reset".into(),
        })),
    ];
    let mut h = Harness::new(
        vec![broken, held(text("A whole reply."), 0)],
        quiet_budget(),
        100_000,
    )
    .await;
    let session = h.runtime.session("busy", "s");
    let mut watched = h.runtime.subscribe_instance(session.instance_id());
    let stream = session.send("hello").await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !matches!(
            watched.agent_rx.recv().await.unwrap().event,
            AgentEvent::Retrying { .. }
        ) {}
    })
    .await
    .unwrap();
    let live = h.runtime.inspect(session.instance_id()).await;
    assert_eq!(live.unwrap().unwrap().active_turn.unwrap().text, "");
    h.entered().await;
    h.release();
    assert_eq!(
        stream.collect_result().await.unwrap().text,
        "A whole reply."
    );
    h.runtime.shutdown().await;
}

#[tokio::test]
async fn a_snapshot_leaves_out_an_answer_already_stored_before_a_steer() {
    let budget = BudgetPolicy {
        max_context_tokens: 3_000,
        compact_reserve_tokens: 1_000,
        compact_keep_recent_tokens: 200,
        ..quiet_budget()
    };
    let mut h = Harness::new(
        vec![
            held(text(&"gamma ".repeat(1_000)), 1),
            held(text("SUMMARY-TEXT"), 0),
            text("second answer"),
        ],
        budget,
        100_000,
    )
    .await;
    let session = h.runtime.session("busy", "s");
    let stream = session.send("alpha ".repeat(1_000)).await.unwrap();
    assert_eq!(h.entered().await, 0);
    assert!(session.steer("be brief").await.unwrap());
    h.release();
    assert_eq!(h.entered().await, 1);
    let live = h.runtime.inspect(session.instance_id()).await;
    let turn = live.unwrap().unwrap().active_turn.unwrap();
    assert_eq!(turn.phase, "compacting");
    assert_eq!(turn.text, "");
    h.release();
    assert_eq!(stream.collect_result().await.unwrap().text, "second answer");
    h.runtime.shutdown().await;
}

#[tokio::test]
async fn busy_c_a_steer_during_in_turn_compaction_follows_the_summary() {
    let budget = BudgetPolicy {
        max_context_tokens: 3_000,
        compact_reserve_tokens: 1_000,
        compact_keep_recent_tokens: 200,
        compact_ahead_percent: 0,
        idle_evict_ms: 60_000,
        ..BudgetPolicy::default()
    };
    let mut h = Harness::new(
        vec![
            text("first answer"),
            held(text("SUMMARY-TEXT"), 0),
            text("second answer"),
        ],
        budget,
        100_000,
    )
    .await;
    let session = h.runtime.session("busy", "c");
    session.run("alpha ".repeat(1_000)).await.unwrap();
    let stream = session.send("beta ".repeat(1_000)).await.unwrap();
    assert_eq!(h.entered().await, 1);
    let live = h
        .runtime
        .inspect(&InstanceId::new("busy", "c"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(live.active_turn.unwrap().phase, "compacting");
    assert!(session.steer("be brief").await.unwrap());
    h.release();
    assert_eq!(stream.collect_result().await.unwrap().text, "second answer");
    assert!(!h.seen(1).contains("be brief"));
    assert!(h.seen(2).contains("be brief"));
    assert!(h.seen(2).contains("SUMMARY-TEXT"));
    assert_eq!(h.steer_entries("c", "be brief").await, 1);
    h.runtime.shutdown().await;
}

fn compactable_budget() -> BudgetPolicy {
    BudgetPolicy {
        compact_keep_recent_tokens: 50,
        compact_ahead_percent: 0,
        idle_evict_ms: 60_000,
        ..BudgetPolicy::default()
    }
}

#[tokio::test]
async fn busy_d_background_compaction_refuses_steers_runs_dispatches_and_joins_requests() {
    let mut h = Harness::new(
        vec![
            text("one"),
            text("two"),
            held(text("SUMMARY-TEXT"), 0),
            text("three"),
        ],
        compactable_budget(),
        100_000,
    )
    .await;
    let session = h.runtime.session("busy", "d");
    session.run("first ".repeat(200)).await.unwrap();
    session.run("second ".repeat(200)).await.unwrap();
    let first = {
        let session = h.runtime.session("busy", "d");
        tokio::spawn(async move { session.compact(Some("keep names".into())).await })
    };
    assert_eq!(h.entered().await, 2);
    assert!(h.seen(2).contains("keep names"));
    assert!(!session.steer("too late").await.unwrap());
    assert_eq!(session.run("third").await.unwrap().text, "three");
    let second = {
        let session = h.runtime.session("busy", "d");
        tokio::spawn(async move { session.compact(None).await })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    h.release();
    let first = first.await.unwrap().unwrap();
    let second = second.await.unwrap().unwrap();
    assert_eq!(first.status, CompactionStatus::Compacted);
    assert!(!first.joined);
    assert_eq!(second.status, CompactionStatus::Compacted);
    assert!(second.joined);
    assert_eq!(first.checkpoint_seq, second.checkpoint_seq);
    assert_eq!(h.seen_count(), 4);
    assert_eq!(h.steer_entries("d", "too late").await, 0);
    let info = h
        .runtime
        .inspect(&InstanceId::new("busy", "d"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(info.checkpoint_seq, first.checkpoint_seq);
    h.runtime.shutdown().await;
}

#[tokio::test]
async fn busy_d_a_compaction_requested_during_a_turn_starts_when_it_ends() {
    let mut h = Harness::new(
        vec![text("one"), held(text("two"), 0), text("SUMMARY-TEXT")],
        compactable_budget(),
        100_000,
    )
    .await;
    let session = h.runtime.session("busy", "d2");
    session.run("first ".repeat(200)).await.unwrap();
    let stream = session.send("second ".repeat(200)).await.unwrap();
    assert_eq!(h.entered().await, 1);
    let requests: Vec<_> = (0..2)
        .map(|_| {
            let session = h.runtime.session("busy", "d2");
            tokio::spawn(async move { session.compact(None).await })
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(h.seen_count(), 2);
    h.release();
    assert_eq!(stream.collect_result().await.unwrap().text, "two");
    let mut joined = 0;
    for request in requests {
        let report = request.await.unwrap().unwrap();
        assert_eq!(report.status, CompactionStatus::Compacted);
        joined += usize::from(report.joined);
    }
    assert_eq!(joined, 1);
    assert_eq!(h.seen_count(), 3);
    h.runtime.shutdown().await;
}

#[tokio::test]
async fn busy_e_a_suspended_turn_refuses_steers_and_queues_dispatches_until_resolved() {
    let h = Harness::new(
        vec![
            call_tool("approve_me"),
            text("approved"),
            text("queued reply"),
        ],
        quiet_budget(),
        100_000,
    )
    .await;
    let session = h.runtime.session("busy", "e");
    let mut stream = session.send("do it").await.unwrap();
    let mut interaction = None;
    while let Some(event) = stream.next().await {
        if let AgentEvent::Suspended { interaction: i, .. } = event {
            interaction = Some(i.interaction_id);
        }
    }
    let interaction = interaction.expect("the turn suspends for approval");
    assert!(!session.steer("hurry").await.unwrap());
    let compact = session.compact(None).await.unwrap_err();
    assert!(matches!(compact, RuntimeError::Validation(ref d) if d.contains("suspended")));
    let queued = {
        let session = h.runtime.session("busy", "e");
        tokio::spawn(async move { session.run("after approval").await })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(h.seen_count(), 1);
    let resumed = session.approve(interaction).await.unwrap();
    assert_eq!(resumed.collect_result().await.unwrap().text, "approved");
    assert_eq!(queued.await.unwrap().unwrap().text, "queued reply");
    assert!(h.seen(2).contains("after approval"));
    assert!(!h.seen(1).contains("after approval"));
    for index in 0..3 {
        assert!(!h.seen(index).contains("hurry"));
    }
    assert_eq!(h.steer_entries("e", "hurry").await, 0);
    h.runtime.shutdown().await;
}

#[tokio::test]
async fn compacting_an_unknown_session_creates_nothing() {
    let h = Harness::new(vec![], quiet_budget(), 100_000).await;
    let id = InstanceId::new("busy", "ghost");
    let err = h.runtime.compact(&id, None).await.unwrap_err();
    assert!(matches!(err, RuntimeError::NotFound(_)));
    assert!(h.runtime.inspect(&id).await.unwrap().is_none());
    h.runtime.shutdown().await;
}

#[tokio::test]
async fn inspect_reports_context_cache_expiry_and_last_turn_usage() {
    let h = Harness::new(
        vec![vec![
            Step::Emit(ProviderEvent::TextDelta("hi".into())),
            Step::Emit(ProviderEvent::Completed {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage {
                    input_tokens: 1_000,
                    output_tokens: 10,
                    cached_read_tokens: 600,
                    cache_write_tokens: 300,
                    ..TokenUsage::default()
                },
            }),
        ]],
        BudgetPolicy {
            idle_evict_ms: 1_500,
            ..quiet_budget()
        },
        50_000,
    )
    .await;
    let session = h.runtime.session("busy", "i");
    let id = InstanceId::new("busy", "i");
    session.run("hello").await.unwrap();
    let info = h.runtime.inspect(&id).await.unwrap().unwrap();
    let context = info.context.expect("a loaded instance reports its context");
    assert!(context.tokens > 0);
    assert_eq!(context.context_window, 50_000);
    assert!(context.compaction_threshold < context.context_window);
    let last_call = info.last_model_call_at_ms.unwrap();
    let ttl = ScriptedProvider::new("mock", vec![]).capabilities("m");
    let ttl_ms = u64::from(
        ttl.idle_compaction_ttl_secs
            .unwrap_or(ttl.default_cache_ttl_secs),
    ) * 1_000;
    assert_eq!(info.prompt_cache_expires_at_ms, Some(last_call + ttl_ms));
    let last = info.last_turn_usage.unwrap();
    assert_eq!(last.tokens_cached, 600);
    assert_eq!(last.tokens_cache_write, 300);
    assert_eq!(info.usage_summary.tokens_in, 1_000);

    while h.runtime.is_resident(&id).await {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let cold = h.runtime.inspect(&id).await.unwrap().unwrap();
    assert!(!cold.resident);
    assert!(cold.context.is_none());
    assert_eq!(
        cold.prompt_cache_expires_at_ms,
        info.prompt_cache_expires_at_ms
    );
    h.runtime.shutdown().await;
}
