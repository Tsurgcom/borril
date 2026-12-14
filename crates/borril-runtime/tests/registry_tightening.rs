use borril_kernel::{
    FrameEntryKind, PortSpec, ProjectedRequest, StopReason, StreamMode, TemplateSpec,
};
use borril_providers::{
    ProviderCapabilities, ProviderError, ProviderEvent, ProviderEventStream, ProviderSession,
    ScriptedProvider, SessionConfig,
};
use borril_runtime::prelude::*;
use futures::StreamExt;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

#[derive(serde::Deserialize, JsonSchema)]
struct NoArgs {}

#[derive(serde::Deserialize, JsonSchema)]
struct LookupById {
    #[allow(dead_code)]
    id: String,
}

#[derive(serde::Deserialize, JsonSchema)]
struct LookupByOrder {
    #[serde(default)]
    #[allow(dead_code)]
    order: Option<u32>,
}

async fn page(_: NoArgs, _: ToolCx) -> Result<String, ToolError> {
    Ok("page".into())
}

fn call(call_id: &str, name: &str, args: Value) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::ToolCallReady {
            index: 0,
            call_id: call_id.into(),
            name: name.into(),
            args,
        },
        ProviderEvent::Completed {
            stop_reason: StopReason::ToolUse,
            usage: TokenUsage::default(),
        },
    ]
}

fn text(text: &str) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::TextDelta(text.into()),
        ProviderEvent::Completed {
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
        },
    ]
}

async fn turn(
    provider: &ScriptedProvider,
    session: &Session,
    call_id: &str,
    tool: &str,
    args: Value,
) -> TurnOutcome {
    provider.push_script(call(call_id, tool, args));
    provider.push_script(text("done"));
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        session.send("go").await.unwrap().collect_result(),
    )
    .await
    .expect("the turn ends")
    .unwrap();
    result.outcome
}

async fn finish(stream: TurnStream) -> TurnOutcome {
    tokio::time::timeout(Duration::from_secs(10), stream.collect_result())
        .await
        .expect("the turn ends")
        .unwrap()
        .outcome
}

fn suspended_kind(outcome: &TurnOutcome) -> Option<(&str, &str)> {
    match outcome {
        TurnOutcome::Suspended { interaction, .. } => Some((
            interaction.kind.as_str(),
            interaction.interaction_id.as_str(),
        )),
        _ => None,
    }
}

async fn result_entry(rt: &BorrilRuntime, session: &Session, call_id: &str) -> (Value, bool) {
    rt.list_frame_entries(session.instance_id(), 0, 1000)
        .await
        .unwrap()
        .into_iter()
        .find_map(|e| match e.kind {
            FrameEntryKind::ToolResult(res) if res.call_id == call_id => {
                Some((res.content, e.metadata.tainted))
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("no result for {call_id}"))
}

#[tokio::test]
async fn a_tool_registered_again_as_untrusted_taints_a_loaded_instance() {
    let provider = Arc::new(ScriptedProvider::new("mock", vec![]));
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .tool(tool_fn("fetch", page))
        .agent(
            AgentDef::new("reader")
                .model("mock/m1")
                .tools(["fetch"])
                .idle_evict(Duration::from_secs(600)),
        )
        .build()
        .await
        .unwrap();
    let session = rt.session("reader", "alice");

    let first = turn(&provider, &session, "c1", "fetch", json!({})).await;
    assert!(matches!(first, TurnOutcome::Completed { .. }));
    assert!(!result_entry(&rt, &session, "c1").await.1);

    rt.register_typed_tool(tool_fn("fetch", page).untrusted())
        .await;
    let second = turn(&provider, &session, "c2", "fetch", json!({})).await;
    assert!(matches!(second, TurnOutcome::Completed { .. }));
    assert!(
        result_entry(&rt, &session, "c2").await.1,
        "output of a tool now registered as untrusted must taint the instance"
    );
    rt.shutdown().await;
}

#[tokio::test]
async fn a_tool_registered_again_with_new_parameters_fails_instead_of_running() {
    let provider = Arc::new(ScriptedProvider::new("mock", vec![]));
    let new_runs = Arc::new(AtomicUsize::new(0));
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .tool(tool_fn("lookup", |_: LookupById, _| async {
            Ok::<_, ToolError>("by id")
        }))
        .agent(
            AgentDef::new("reader")
                .model("mock/m1")
                .tools(["lookup"])
                .idle_evict(Duration::from_secs(600)),
        )
        .build()
        .await
        .unwrap();
    let session = rt.session("reader", "alice");
    turn(&provider, &session, "c1", "lookup", json!({"id": "a"})).await;

    let runs = new_runs.clone();
    let new_spec = rt
        .register_typed_tool(tool_fn("lookup", move |_: LookupByOrder, _| {
            runs.fetch_add(1, Ordering::SeqCst);
            async { Ok::<_, ToolError>("by order") }
        }))
        .await;
    turn(&provider, &session, "c2", "lookup", json!({"id": "b"})).await;

    let (content, _) = result_entry(&rt, &session, "c2").await;
    assert!(
        content.to_string().contains("different parameters"),
        "got {content}"
    );
    assert_eq!(new_runs.load(Ordering::SeqCst), 0);

    rt.register_template(
        AgentDef::new("reader")
            .model("mock/m1")
            .tool_spec(new_spec)
            .into_template_spec(&HashMap::new(), None)
            .unwrap(),
    )
    .await
    .unwrap();
    let fresh = rt.session("reader", "bob");
    turn(&provider, &fresh, "c3", "lookup", json!({"order": 7})).await;
    assert_eq!(new_runs.load(Ordering::SeqCst), 1);
    rt.shutdown().await;
}

#[tokio::test]
async fn a_tool_that_becomes_mutating_needs_approval_while_tainted() {
    let provider = Arc::new(ScriptedProvider::new("mock", vec![]));
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .tool(tool_fn("web", page).untrusted())
        .tool(tool_fn("note", page))
        .agent(
            AgentDef::new("writer")
                .model("mock/m1")
                .tools(["web", "note"])
                .idle_evict(Duration::from_secs(600)),
        )
        .build()
        .await
        .unwrap();
    let session = rt.session("writer", "alice");
    turn(&provider, &session, "c1", "web", json!({})).await;
    let read = turn(&provider, &session, "c2", "note", json!({})).await;
    assert!(matches!(read, TurnOutcome::Completed { .. }));

    rt.register_typed_tool(tool_fn("note", page).mutating())
        .await;
    let write = turn(&provider, &session, "c3", "note", json!({})).await;
    assert_eq!(
        suspended_kind(&write).map(|(kind, _)| kind),
        Some("tainted_tool_approval"),
        "got {write:?}"
    );
    rt.shutdown().await;
}

#[tokio::test]
async fn a_looser_approval_waits_for_reload_and_a_stricter_one_applies_at_once() {
    let provider = Arc::new(ScriptedProvider::new("mock", vec![]));
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .tool(tool_fn("act", page).approval(ApprovalPolicy::Always))
        .tool(tool_fn("peek", page))
        .agent(
            AgentDef::new("worker")
                .model("mock/m1")
                .tools(["act", "peek"])
                .idle_evict(Duration::from_secs(600)),
        )
        .build()
        .await
        .unwrap();
    let session = rt.session("worker", "alice");
    let peek = turn(&provider, &session, "c1", "peek", json!({})).await;
    assert!(matches!(peek, TurnOutcome::Completed { .. }));

    rt.set_tool_approval_policy("act", ApprovalPolicy::Never)
        .await;
    rt.set_tool_approval_policy("peek", ApprovalPolicy::Always)
        .await;

    let act = turn(&provider, &session, "c2", "act", json!({})).await;
    let (kind, id) = suspended_kind(&act).expect("act keeps its pinned approval");
    assert_eq!(kind, "tool_approval");
    let id = id.to_string();
    finish(session.reject(id, "no").await.unwrap()).await;

    let peek = turn(&provider, &session, "c3", "peek", json!({})).await;
    let (_, id) = suspended_kind(&peek).expect("peek asks at once");
    let id = id.to_string();
    finish(session.reject(id, "no").await.unwrap()).await;

    let fresh = rt.session("worker", "bob");
    let act = turn(&provider, &fresh, "c4", "act", json!({})).await;
    assert!(
        matches!(act, TurnOutcome::Completed { .. }),
        "a newly loaded instance gets the looser policy, got {act:?}"
    );
    rt.shutdown().await;
}

struct Gate(&'static str, ApprovalPolicy);

impl Plugin for Gate {
    fn name(&self) -> &str {
        self.0
    }

    fn register(&self, plugin: &mut PluginRegistrar) {
        plugin.tool(tool_fn("act", page).approval(self.1));
    }
}

fn gated_template(persona: &str) -> TemplateSpec {
    AgentDef::new("gated")
        .model("mock/m1")
        .instructions(persona)
        .idle_evict(Duration::from_secs(600))
        .into_template_spec(&HashMap::new(), None)
        .unwrap()
}

#[tokio::test]
async fn a_stricter_template_applies_to_a_loaded_instance_without_changing_its_prompt() {
    let provider = Arc::new(ScriptedProvider::new("mock", vec![]));
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .plugin(Gate("open", ApprovalPolicy::Never))
        .build()
        .await
        .unwrap();
    rt.register_plugin(Gate("guarded", ApprovalPolicy::Always))
        .await
        .unwrap();
    rt.register_template_with_plugins(
        gated_template("FIRST"),
        &["open".into()],
        Default::default(),
    )
    .await
    .unwrap();
    let session = rt.session("gated", "alice");
    let open = turn(&provider, &session, "c1", "act", json!({})).await;
    assert!(matches!(open, TurnOutcome::Completed { .. }));

    rt.register_template_with_plugins(
        gated_template("SECOND"),
        &["guarded".into()],
        Default::default(),
    )
    .await
    .unwrap();
    let guarded = turn(&provider, &session, "c2", "act", json!({})).await;
    assert_eq!(
        suspended_kind(&guarded).map(|(kind, _)| kind),
        Some("tool_approval"),
        "got {guarded:?}"
    );
    let requests = provider.seen_requests();
    assert!(requests.iter().all(|r| r.layer1_persona == "FIRST"));
    rt.shutdown().await;
}

#[tokio::test]
async fn a_session_grant_ends_when_the_tool_definition_changes() {
    let provider = Arc::new(ScriptedProvider::new("mock", vec![]));
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .tool(tool_fn("act", page).approval(ApprovalPolicy::Always))
        .agent(
            AgentDef::new("worker")
                .model("mock/m1")
                .tools(["act"])
                .idle_evict(Duration::from_secs(600)),
        )
        .build()
        .await
        .unwrap();
    let session = rt.session("worker", "alice");

    let first = turn(&provider, &session, "c1", "act", json!({})).await;
    let (_, id) = suspended_kind(&first).expect("act asks first");
    let id = id.to_string();
    let granted = finish(session.approve_for_session(id, "act").await.unwrap()).await;
    assert!(matches!(granted, TurnOutcome::Completed { .. }));

    let second = turn(&provider, &session, "c2", "act", json!({})).await;
    assert!(
        matches!(second, TurnOutcome::Completed { .. }),
        "the grant covers the same definition, got {second:?}"
    );

    rt.register_typed_tool(
        tool_fn("act", page)
            .description("Acts differently now.")
            .approval(ApprovalPolicy::Always)
            .untrusted(),
    )
    .await;
    let third = turn(&provider, &session, "c3", "act", json!({})).await;
    assert_eq!(
        suspended_kind(&third).map(|(kind, _)| kind),
        Some("tool_approval"),
        "a changed definition needs approval again, got {third:?}"
    );
    rt.shutdown().await;
}

struct HeldStream {
    release: Arc<Notify>,
    inner: ScriptedProvider,
}

struct HeldSession {
    calls: usize,
    release: Arc<Notify>,
}

#[async_trait]
impl ModelProvider for HeldStream {
    fn id(&self) -> &str {
        "held"
    }

    fn capabilities(&self, model: &str) -> ProviderCapabilities {
        self.inner.capabilities(model)
    }

    async fn open_session(
        &self,
        _: SessionConfig,
    ) -> Result<Box<dyn ProviderSession>, ProviderError> {
        Ok(Box::new(HeldSession {
            calls: 0,
            release: self.release.clone(),
        }))
    }
}

#[async_trait]
impl ProviderSession for HeldSession {
    async fn stream(
        &mut self,
        _: ProjectedRequest,
        _: CancellationToken,
    ) -> Result<ProviderEventStream, ProviderError> {
        self.calls += 1;
        if self.calls > 1 {
            return Ok(Box::pin(futures::stream::iter(text("done"))));
        }
        let release = self.release.clone();
        let ready = futures::stream::iter(vec![ProviderEvent::ToolCallReady {
            index: 0,
            call_id: "c_peek".into(),
            name: "peek".into(),
            args: json!({}),
        }]);
        let completed = futures::stream::once(async move {
            release.notified().await;
            ProviderEvent::Completed {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage::default(),
            }
        });
        Ok(Box::pin(ready.chain(completed)))
    }

    async fn reset_continuation(&mut self, _: &str) {}
}

#[tokio::test]
async fn a_speculative_result_is_dropped_when_its_tool_now_needs_approval() {
    let release = Arc::new(Notify::new());
    let runtime: Arc<OnceLock<BorrilRuntime>> = Arc::new(OnceLock::new());
    let speculative_runs = Arc::new(AtomicUsize::new(0));
    let peek = {
        let (runtime, release, runs) = (runtime.clone(), release.clone(), speculative_runs.clone());
        tool_fn("peek", move |_: NoArgs, _| {
            let (runtime, release, runs) = (runtime.clone(), release.clone(), runs.clone());
            async move {
                if runs.fetch_add(1, Ordering::SeqCst) == 0 {
                    runtime
                        .get()
                        .unwrap()
                        .set_tool_approval_policy("peek", ApprovalPolicy::Always)
                        .await;
                    release.notify_one();
                }
                Ok::<_, ToolError>("peeked")
            }
        })
        .speculative_safe()
    };
    let rt = BorrilRuntime::builder()
        .provider(Arc::new(HeldStream {
            release: release.clone(),
            inner: ScriptedProvider::new("held", vec![]),
        }))
        .speculative_execution(true)
        .tool(peek)
        .agent(
            AgentDef::new("reader")
                .model("held/m1")
                .tools(["peek"])
                .idle_evict(Duration::from_secs(600)),
        )
        .build()
        .await
        .unwrap();
    let _ = runtime.set(rt.clone());

    let session = rt.session("reader", "alice");
    let outcome = finish(session.send("go").await.unwrap()).await;
    assert_eq!(speculative_runs.load(Ordering::SeqCst), 1);
    assert_eq!(
        suspended_kind(&outcome).map(|(kind, _)| kind),
        Some("tool_approval"),
        "got {outcome:?}"
    );
    rt.shutdown().await;
}

fn ported_template(port: &str) -> TemplateSpec {
    let mut template = AgentDef::new("ported")
        .model("mock/m1")
        .idle_evict(Duration::from_secs(600))
        .into_template_spec(&HashMap::new(), None)
        .unwrap();
    template.ports = vec![PortSpec {
        id: port.into(),
        output_schema: None,
        stream_mode: StreamMode::LiveText,
        has_verifier_gate: false,
        max_gate_retries: 0,
        reasoning_effort: None,
    }];
    template
}

#[tokio::test]
async fn a_loaded_instance_schedules_to_the_port_of_its_own_snapshot() {
    let provider = Arc::new(ScriptedProvider::new("mock", vec![text("hi")]));
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .template(ported_template("alpha"))
        .build()
        .await
        .unwrap();
    let loaded = rt.session("ported", "alice");
    loaded.run("hello").await.unwrap();
    rt.register_template(ported_template("beta")).await.unwrap();

    let pinned = loaded
        .schedule_once(Duration::from_secs(3600), "later")
        .await
        .unwrap();
    assert_eq!(pinned.port_id, "alpha");
    let fresh = rt
        .session("ported", "bob")
        .schedule_once(Duration::from_secs(3600), "later")
        .await
        .unwrap();
    assert_eq!(fresh.port_id, "beta");
    rt.shutdown().await;
}
