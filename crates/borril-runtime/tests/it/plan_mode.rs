use borril_kernel::{
    PLAN_MODE_OFF_NOTICE, PLAN_MODE_ON_NOTICE, PLAN_MODE_REFUSAL, ProjectedBlock, ProjectedRequest,
    StopReason,
};
use borril_providers::{
    ProviderCapabilities, ProviderError, ProviderEvent, ProviderEventStream, ProviderSession,
    ScriptedProvider, SessionConfig,
};
use borril_runtime::prelude::*;
use borril_runtime::{PLAN_APPROVAL_KIND, PROPOSE_PLAN_TOOL};
use serde::Deserialize;
use std::sync::{Arc, Mutex as StdMutex};
use tokio_util::sync::CancellationToken;

fn say(text: &str) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::TextDelta(text.into()),
        ProviderEvent::Completed {
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
        },
    ]
}

fn call(id: &str, name: &str, args: Value) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::ToolCallReady {
            index: 0,
            call_id: id.into(),
            name: name.into(),
            args,
        },
        ProviderEvent::Completed {
            stop_reason: StopReason::ToolUse,
            usage: TokenUsage::default(),
        },
    ]
}

#[derive(Deserialize, JsonSchema)]
struct NoteArgs {
    text: String,
}

type Log = Arc<StdMutex<Vec<String>>>;

fn write_note(log: Log) -> FnTool<NoteArgs> {
    tool_fn("write_note", move |args: NoteArgs, _cx: ToolCx| {
        let log = log.clone();
        async move {
            log.lock().unwrap().push(args.text);
            Ok::<_, ToolError>("written".to_string())
        }
    })
    .description("Write a note.")
    .mutating()
}

fn read_note() -> FnTool<NoteArgs> {
    tool_fn("read_note", |args: NoteArgs, _cx: ToolCx| async move {
        Ok::<_, ToolError>(format!("note {}", args.text))
    })
    .description("Read a note.")
    .read_only()
}

fn planner(writes: &Log) -> AgentDef {
    AgentDef::new("planner")
        .model("mock/m1")
        .with_tool(write_note(writes.clone()))
        .with_tool(read_note())
        .tool(PROPOSE_PLAN_TOOL)
}

async fn runtime(
    store: Option<Arc<SqliteStore>>,
    provider: Arc<dyn ModelProvider>,
    agent: AgentDef,
) -> BorrilRuntime {
    let mut builder = BorrilRuntime::builder().provider(provider).agent(agent);
    if let Some(store) = store {
        builder = builder.store(store);
    }
    builder.build().await.unwrap()
}

fn seen(provider: &ScriptedProvider) -> String {
    serde_json::to_string(&provider.seen_requests().pop().unwrap()).unwrap()
}

fn count(haystack: &str, needle: &str) -> usize {
    haystack.matches(needle).count()
}

fn suspended(result: &TurnResult) -> PendingInteraction {
    match &result.outcome {
        TurnOutcome::Suspended { interaction, .. } => interaction.clone(),
        other => panic!("expected a suspension, got {other:?}"),
    }
}

#[tokio::test]
async fn plan_mode_refuses_writes_through_allow_rules_and_grants_but_reads_run() {
    let writes: Log = Arc::default();
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            call("r1", "read_note", json!({"text": "a"})),
            call("w1", "write_note", json!({"text": "pwned"})),
            say("planned"),
        ],
    ));
    let rt = runtime(None, provider.clone(), planner(&writes)).await;
    let session = rt.session("planner", "alice");
    session
        .set_permission_mode(Some(PermissionMode::Plan))
        .await
        .unwrap();
    for scope in [RuleScope::Conversation, RuleScope::Developer] {
        session
            .add_permission_rule(scope, "write_note".parse().unwrap())
            .await
            .unwrap();
    }
    rt.approve_tool_for_session(session.instance_id(), "write_note")
        .await;

    let result = session.run("plan a note").await.unwrap();
    assert_eq!(result.text, "planned");
    assert!(writes.lock().unwrap().is_empty());
    let requests = seen(&provider);
    assert!(requests.contains("note a"), "reads run in plan mode");
    assert_eq!(count(&requests, PLAN_MODE_REFUSAL), 1, "{requests}");
    rt.shutdown().await;
}

#[tokio::test]
async fn a_deny_rule_still_wins_in_plan_mode() {
    let writes: Log = Arc::default();
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            call("r1", "read_note", json!({"text": "a"})),
            call("w1", "write_note", json!({"text": "b"})),
            say("done"),
        ],
    ));
    let rt = runtime(None, provider.clone(), planner(&writes)).await;
    let session = rt.session("planner", "alice");
    session
        .set_permission_mode(Some(PermissionMode::Plan))
        .await
        .unwrap();
    for rule in ["read_note=deny", "write_note=deny"] {
        session
            .add_permission_rule(RuleScope::Conversation, rule.parse().unwrap())
            .await
            .unwrap();
    }
    session.run("go").await.unwrap();
    let requests = seen(&provider);
    assert_eq!(count(&requests, "permission rule"), 2, "{requests}");
    assert!(!requests.contains("note a"));
    assert!(!requests.contains(PLAN_MODE_REFUSAL));
    rt.shutdown().await;
}

#[tokio::test]
async fn an_approved_plan_ends_plan_mode_and_a_rejected_one_stays_with_feedback() {
    let writes: Log = Arc::default();
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            call(
                "p1",
                PROPOSE_PLAN_TOOL,
                json!({"plan": "1. write the note"}),
            ),
            say("revising"),
            call(
                "p2",
                PROPOSE_PLAN_TOOL,
                json!({"plan": "1. write a short note"}),
            ),
            call("w1", "write_note", json!({"text": "short"})),
            say("done"),
        ],
    ));
    let rt = runtime(None, provider.clone(), planner(&writes)).await;
    let session = rt.session("planner", "alice");
    session
        .set_permission_mode(Some(PermissionMode::Plan))
        .await
        .unwrap();

    let first = session.run("plan a note").await.unwrap();
    let asked = suspended(&first);
    assert_eq!(asked.kind, PLAN_APPROVAL_KIND);
    assert_eq!(asked.payload["plan"], "1. write the note");
    let rejected = session
        .reject(&asked.interaction_id, "make it shorter")
        .await
        .unwrap()
        .collect_result()
        .await
        .unwrap();
    assert_eq!(rejected.text, "revising");
    assert_eq!(
        session.permission_mode().await.unwrap(),
        PermissionMode::Plan
    );
    assert!(seen(&provider).contains("make it shorter"));

    let second = session.run("try again").await.unwrap();
    let asked = suspended(&second);
    assert_eq!(asked.kind, PLAN_APPROVAL_KIND);
    let done = session
        .approve_plan(&asked.interaction_id, Some(PermissionMode::AllowAll))
        .await
        .unwrap()
        .collect_result()
        .await
        .unwrap();
    assert_eq!(done.text, "done");
    assert_eq!(
        session.permission_mode().await.unwrap(),
        PermissionMode::AllowAll
    );
    assert_eq!(*writes.lock().unwrap(), vec!["short".to_string()]);
    let requests = seen(&provider);
    assert_eq!(count(&requests, PLAN_MODE_ON_NOTICE), 1, "{requests}");
    assert_eq!(count(&requests, PLAN_MODE_OFF_NOTICE), 1);
    assert!(requests.contains("plan mode is off"), "{requests}");
    rt.shutdown().await;
}

#[tokio::test]
async fn the_model_cannot_leave_plan_mode() {
    let writes: Log = Arc::default();
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            call("p1", PROPOSE_PLAN_TOOL, json!({"plan": "do it"})),
            say("unused"),
        ],
    ));
    let rt = runtime(None, provider.clone(), planner(&writes)).await;
    let session = rt.session("planner", "alice");
    session
        .set_permission_mode(Some(PermissionMode::Plan))
        .await
        .unwrap();
    session
        .add_permission_rule(RuleScope::Developer, PROPOSE_PLAN_TOOL.parse().unwrap())
        .await
        .unwrap();
    rt.approve_tool_for_session(session.instance_id(), PROPOSE_PLAN_TOOL)
        .await;

    let result = session.run("plan").await.unwrap();
    assert_eq!(suspended(&result).kind, PLAN_APPROVAL_KIND);
    assert_eq!(
        session.permission_mode().await.unwrap(),
        PermissionMode::Plan,
        "an allow rule or a grant on propose_plan never ends plan mode"
    );
    assert!(
        session
            .approve_plan(
                suspended(&result).interaction_id,
                Some(PermissionMode::Plan)
            )
            .await
            .is_err()
    );
    rt.shutdown().await;
}

#[tokio::test]
async fn propose_plan_outside_plan_mode_has_nothing_to_approve() {
    let writes: Log = Arc::default();
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            call("p1", PROPOSE_PLAN_TOOL, json!({"plan": "do it"})),
            say("ok"),
        ],
    ));
    let rt = runtime(None, provider.clone(), planner(&writes)).await;
    let result = rt.session("planner", "alice").run("go").await.unwrap();
    assert_eq!(result.text, "ok");
    let requests = seen(&provider);
    assert!(requests.contains("nothing to approve"), "{requests}");
    assert!(!requests.contains(PLAN_MODE_ON_NOTICE));
    rt.shutdown().await;
}

#[tokio::test]
async fn plan_mode_and_its_pending_approval_survive_a_restart() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let writes: Log = Arc::default();
    let first = Arc::new(ScriptedProvider::new(
        "mock",
        vec![call("p1", PROPOSE_PLAN_TOOL, json!({"plan": "the plan"}))],
    ));
    let rt = runtime(Some(store.clone()), first.clone(), planner(&writes)).await;
    let session = rt.session("planner", "alice");
    session
        .set_permission_mode(Some(PermissionMode::Plan))
        .await
        .unwrap();
    let asked = suspended(&session.run("plan").await.unwrap());
    rt.shutdown().await;

    let second = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            call("w1", "write_note", json!({"text": "x"})),
            say("still planning"),
            call("w2", "write_note", json!({"text": "y"})),
            say("refused again"),
        ],
    ));
    let rt = runtime(Some(store), second.clone(), planner(&writes)).await;
    let session = rt.session("planner", "alice");
    assert_eq!(
        session.permission_mode().await.unwrap(),
        PermissionMode::Plan
    );
    let info = rt.inspect(session.instance_id()).await.unwrap().unwrap();
    assert_eq!(
        info.suspended_interaction.unwrap().interaction_id,
        asked.interaction_id
    );
    let reply = session
        .reject(&asked.interaction_id, "not yet")
        .await
        .unwrap()
        .collect_result()
        .await
        .unwrap();
    assert_eq!(reply.text, "still planning");
    session.run("again").await.unwrap();
    assert!(writes.lock().unwrap().is_empty());
    let requests = seen(&second);
    assert_eq!(count(&requests, PLAN_MODE_REFUSAL), 2);
    assert_eq!(
        count(&requests, PLAN_MODE_ON_NOTICE),
        1,
        "the notice is in the history once, not repeated after a restart"
    );
    rt.shutdown().await;
}

type Script = dyn Fn(&ProjectedRequest) -> Vec<ProviderEvent> + Send + Sync;

struct Router {
    caps: ScriptedProvider,
    script: Arc<Script>,
    seen: Arc<StdMutex<Vec<ProjectedRequest>>>,
}

struct RouterSession {
    script: Arc<Script>,
    seen: Arc<StdMutex<Vec<ProjectedRequest>>>,
}

#[async_trait]
impl ModelProvider for Router {
    fn id(&self) -> &str {
        "mock"
    }

    fn capabilities(&self, model: &str) -> ProviderCapabilities {
        self.caps.capabilities(model)
    }

    async fn open_session(
        &self,
        _: SessionConfig,
    ) -> Result<Box<dyn ProviderSession>, ProviderError> {
        Ok(Box::new(RouterSession {
            script: self.script.clone(),
            seen: self.seen.clone(),
        }))
    }
}

#[async_trait]
impl ProviderSession for RouterSession {
    async fn stream(
        &mut self,
        request: ProjectedRequest,
        _: CancellationToken,
    ) -> Result<ProviderEventStream, ProviderError> {
        let events = (self.script)(&request);
        self.seen.lock().unwrap().push(request);
        Ok(Box::pin(futures::stream::iter(events)))
    }

    async fn reset_continuation(&mut self, _: &str) {}
}

fn has_result(request: &ProjectedRequest) -> bool {
    request.layer3_messages.last().is_some_and(|m| {
        m.blocks
            .iter()
            .any(|b| matches!(b, ProjectedBlock::ToolResult { .. }))
    })
}

#[tokio::test]
async fn a_subagent_spawned_in_plan_mode_runs_in_plan_mode() {
    let writes: Log = Arc::default();
    let seen: Arc<StdMutex<Vec<ProjectedRequest>>> = Arc::default();
    let router = Arc::new(Router {
        caps: ScriptedProvider::new("mock", Vec::new()),
        script: Arc::new(|request: &ProjectedRequest| {
            match (request.layer1_persona.as_str(), has_result(request)) {
                ("BOSS", false) => call(
                    "c_spawn",
                    "spawn_subagent",
                    json!({"template_id": "helper", "brief": "write it"}),
                ),
                ("BOSS", true) => say("boss done"),
                ("HELPER", false) => call("w1", "write_note", json!({"text": "child"})),
                _ => say("helper done"),
            }
        }),
        seen: seen.clone(),
    });
    let rt = BorrilRuntime::builder()
        .provider(router)
        .agent(
            AgentDef::new("boss")
                .model("mock/m1")
                .instructions("BOSS")
                .subagents(["helper"]),
        )
        .agent(
            AgentDef::new("helper")
                .model("mock/m1")
                .instructions("HELPER")
                .with_tool(write_note(writes.clone())),
        )
        .build()
        .await
        .unwrap();
    rt.set_template_permission_mode("helper", PermissionMode::AllowAll)
        .unwrap();
    let session = rt.session("boss", "alice");
    session
        .set_permission_mode(Some(PermissionMode::Plan))
        .await
        .unwrap();
    let result = session.run("go").await.unwrap();
    assert_eq!(result.text, "boss done");
    assert!(writes.lock().unwrap().is_empty());
    let helper: Vec<String> = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.layer1_persona == "HELPER")
        .map(|r| serde_json::to_string(r).unwrap())
        .collect();
    assert!(helper[0].contains(PLAN_MODE_ON_NOTICE));
    assert!(helper.last().unwrap().contains(PLAN_MODE_REFUSAL));
    rt.shutdown().await;
}

#[tokio::test]
async fn approving_a_plan_kind_outside_plan_mode_leaves_the_mode_alone() {
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![call("h1", "host_plan", json!({})), say("done")],
    ));
    let host_plan = tool_fn("host_plan", |_: Value, cx: ToolCx| async move {
        if cx.approved {
            return Ok::<_, ToolError>("shifted".to_string());
        }
        Err(ToolError::suspend(PendingInteraction {
            interaction_id: "host_plan_1".into(),
            kind: PLAN_APPROVAL_KIND.into(),
            prompt: "Shift the schedule?".into(),
            payload: json!({}),
            on_steer: borril_kernel::OnSteerPolicy::Keep,
        }))
    })
    .mutating();
    let rt = runtime(
        None,
        provider,
        AgentDef::new("host").model("mock/m1").with_tool(host_plan),
    )
    .await;
    rt.set_template_permission_mode("host", PermissionMode::AllowAll)
        .unwrap();
    let session = rt.session("host", "alice");
    session
        .set_permission_mode(Some(PermissionMode::Ask))
        .await
        .unwrap();
    let asked = session.run("shift").await.unwrap();
    let TurnOutcome::Suspended { interaction, .. } = asked.outcome else {
        panic!("expected the host tool to ask");
    };
    let id = interaction.interaction_id.clone();
    assert!(
        session
            .approve_plan(&id, Some(PermissionMode::AllowAll))
            .await
            .is_err(),
        "approve_plan needs plan mode"
    );
    let done = session
        .approve(&id)
        .await
        .unwrap()
        .collect_result()
        .await
        .unwrap();
    assert_eq!(done.text, "done");
    assert_eq!(
        session.permission_mode().await.unwrap(),
        PermissionMode::Ask
    );
    rt.shutdown().await;
}

#[tokio::test]
async fn a_write_asked_before_plan_mode_is_refused_when_approved_in_it() {
    let writes: Log = Arc::default();
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![call("w1", "write_note", json!({"text": "x"})), say("done")],
    ));
    let agent = AgentDef::new("planner")
        .model("mock/m1")
        .with_tool(write_note(writes.clone()).permission(Permission::Ask));
    let rt = runtime(None, provider.clone(), agent).await;
    let session = rt.session("planner", "alice");
    session
        .set_permission_mode(Some(PermissionMode::Ask))
        .await
        .unwrap();
    let asked = suspended(&session.run("write").await.unwrap());
    session
        .set_permission_mode(Some(PermissionMode::Plan))
        .await
        .unwrap();
    let done = session
        .approve(&asked.interaction_id)
        .await
        .unwrap()
        .collect_result()
        .await
        .unwrap();
    assert_eq!(done.text, "done");
    assert!(writes.lock().unwrap().is_empty());
    assert!(seen(&provider).contains(PLAN_MODE_REFUSAL));
    rt.shutdown().await;
}

#[tokio::test]
async fn the_plan_notices_hold_across_compaction_and_undo() {
    let writes: Log = Arc::default();
    let summary = format!("<summary>{}</summary>", "The user wants a plan. ".repeat(4));
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            say("one"),
            say("two"),
            say("three"),
            say(&summary),
            say("after compaction"),
            say("plan off"),
            say("after undo"),
        ],
    ));
    let agent = planner(&writes).budget_policy(borril_kernel::BudgetPolicy {
        compact_keep_recent_tokens: 1,
        ..Default::default()
    });
    let rt = runtime(None, provider.clone(), agent).await;
    let session = rt.session("planner", "alice");
    session
        .set_permission_mode(Some(PermissionMode::Plan))
        .await
        .unwrap();
    for text in ["a", "b", "c"] {
        session.run(text).await.unwrap();
    }
    session.compact(None).await.unwrap();
    session.run("d").await.unwrap();
    let after = seen(&provider);
    assert!(after.contains("The user wants a plan"), "{after}");
    assert_eq!(count(&after, PLAN_MODE_ON_NOTICE), 1, "{after}");

    session.set_permission_mode(None).await.unwrap();
    session.run("e").await.unwrap();
    let off = seen(&provider);
    assert_eq!(count(&off, PLAN_MODE_OFF_NOTICE), 1, "{off}");

    session
        .set_permission_mode(Some(PermissionMode::Plan))
        .await
        .unwrap();
    session.undo(1).await.unwrap();
    session.run("f").await.unwrap();
    let undone = seen(&provider);
    assert_eq!(count(&undone, PLAN_MODE_OFF_NOTICE), 0, "{undone}");
    assert_eq!(count(&undone, PLAN_MODE_ON_NOTICE), 1, "{undone}");
    rt.shutdown().await;
}
