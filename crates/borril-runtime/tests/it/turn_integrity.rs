use borril_kernel::{FailureCode, ProjectedBlock, ProjectedRequest, StopReason};
use borril_providers::{ModelPricing, ProviderEvent, ScriptedProvider, ScriptedTurn};
use borril_runtime::hooks::{BeforeToolDecision, BeforeToolInput, HookHandler};
use borril_runtime::prelude::*;
use borril_runtime::{InstanceListQuery, Limit, LimitName};
use serde::Deserialize;
use std::collections::HashSet;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

type Log = Arc<StdMutex<Vec<String>>>;

#[derive(Deserialize, JsonSchema)]
struct NoteArgs {
    text: String,
}

fn ready(index: usize, id: &str, text: &str) -> ProviderEvent {
    ProviderEvent::ToolCallReady {
        index,
        call_id: id.into(),
        name: "note".into(),
        args: json!({"text": text}),
    }
}

fn calls(ready: Vec<ProviderEvent>) -> Vec<ProviderEvent> {
    let mut events = ready;
    events.push(ProviderEvent::Completed {
        stop_reason: StopReason::ToolUse,
        usage: TokenUsage::default(),
    });
    events
}

fn note(log: &Log) -> FnTool<NoteArgs> {
    let log = log.clone();
    tool_fn("note", move |args: NoteArgs, _: ToolCx| {
        let log = log.clone();
        async move {
            assert_ne!(args.text, "crash", "the tool crashes on this input");
            log.lock().unwrap().push(args.text.clone());
            Ok::<_, ToolError>(format!("noted {}", args.text))
        }
    })
}

fn call_ids(request: &ProjectedRequest) -> (Vec<String>, Vec<String>) {
    let mut called = Vec::new();
    let mut answered = Vec::new();
    for block in request.layer3_messages.iter().flat_map(|m| &m.blocks) {
        match block {
            ProjectedBlock::ToolUse { call_id, .. } => called.push(call_id.clone()),
            ProjectedBlock::ToolResult { call_id, .. } => answered.push(call_id.clone()),
            _ => {}
        }
    }
    (called, answered)
}

async fn within<T>(wait: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(20), wait)
        .await
        .expect("the turn hangs")
}

async fn runtime(provider: Arc<ScriptedProvider>, agent: AgentDef) -> BorrilRuntime {
    BorrilRuntime::builder()
        .provider(provider)
        .agent(agent.model("mock/m1"))
        .build()
        .await
        .unwrap()
}

#[tokio::test]
async fn calls_that_share_an_id_in_one_reply_all_run_and_the_turn_finishes() {
    let log = Log::default();
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            calls(vec![ready(0, "call_0", "one"), ready(1, "call_0", "two")]),
            ScriptedProvider::text("done"),
        ],
    ));
    let rt = runtime(
        provider.clone(),
        AgentDef::new("notes").with_tool(note(&log)),
    )
    .await;
    let result = within(rt.session("notes", "u").run("go")).await.unwrap();
    assert_eq!(result.text, "done");
    let mut ran = log.lock().unwrap().clone();
    ran.sort();
    assert_eq!(ran, ["one", "two"]);
    let (called, answered) = call_ids(&provider.seen_requests()[1]);
    assert_eq!(called.len(), 2);
    assert_ne!(called[0], called[1]);
    assert_eq!(called, answered);
    rt.shutdown().await;
}

#[tokio::test]
async fn a_call_id_used_again_in_a_later_step_or_turn_runs_as_a_new_call() {
    let log = Log::default();
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            calls(vec![ready(0, "call_0", "one")]),
            calls(vec![ready(0, "call_0", "two")]),
            ScriptedProvider::text("first turn"),
            calls(vec![ready(0, "call_0", "three")]),
            ScriptedProvider::text("second turn"),
        ],
    ));
    let rt = runtime(
        provider.clone(),
        AgentDef::new("notes").with_tool(note(&log).permission(Permission::Ask)),
    )
    .await;
    let session = rt.session("notes", "u");
    for (message, asks) in [("go", 2), ("again", 1)] {
        let mut result = within(session.run(message)).await.unwrap();
        for _ in 0..asks {
            let TurnOutcome::Suspended { interaction, .. } = &result.outcome else {
                panic!("expected an approval, got {:?}", result.outcome);
            };
            let approved = session.approve(&interaction.interaction_id).await.unwrap();
            result = within(approved.collect_result()).await.unwrap();
        }
        assert!(matches!(result.outcome, TurnOutcome::Completed { .. }));
    }
    assert_eq!(*log.lock().unwrap(), ["one", "two", "three"]);
    let (called, answered) = call_ids(provider.seen_requests().last().unwrap());
    assert_eq!(called.iter().collect::<HashSet<_>>().len(), 3);
    assert_eq!(called, answered);
    rt.shutdown().await;
}

#[tokio::test]
async fn a_reply_that_looks_like_json_stays_text_without_an_output_schema() {
    for reply in [
        "{\"b\": 1,  \"a\": 2}",
        "42",
        "\"quoted\"",
        "null",
        "[1,  2]",
    ] {
        let provider = Arc::new(ScriptedProvider::new(
            "mock",
            vec![
                ScriptedProvider::text(reply),
                ScriptedProvider::text("next"),
            ],
        ));
        let rt = runtime(provider.clone(), AgentDef::new("plain")).await;
        let session = rt.session("plain", "u");
        let result = within(session.run("go")).await.unwrap();
        assert_eq!(result.text, reply);
        let TurnOutcome::Completed { output, .. } = &result.outcome else {
            panic!("{:?}", result.outcome);
        };
        assert_eq!(*output, json!(reply));
        within(session.run("more")).await.unwrap();
        let history = &provider.seen_requests()[1].layer3_messages;
        assert!(
            history
                .iter()
                .flat_map(|m| &m.blocks)
                .any(|block| matches!(block, ProjectedBlock::Text { text } if text == reply)),
            "{history:?}"
        );
        rt.shutdown().await;
    }
}

#[tokio::test]
async fn a_message_queued_before_the_daily_cap_was_reached_is_refused_when_its_turn_comes() {
    let spend = |text: &str| {
        vec![
            ProviderEvent::TextDelta(text.into()),
            ProviderEvent::Completed {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage {
                    input_tokens: 2_000_000,
                    ..Default::default()
                },
            },
        ]
    };
    let (started, mut entered) = tokio::sync::mpsc::unbounded_channel();
    let release = Arc::new(tokio::sync::Notify::new());
    let hold = {
        let release = release.clone();
        tool_fn("hold", move |_: NoteArgs, _: ToolCx| {
            let (started, release) = (started.clone(), release.clone());
            async move {
                let _ = started.send(());
                release.notified().await;
                Ok::<_, ToolError>("held".to_string())
            }
        })
    };
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            ScriptedProvider::tool_calls([("hold", json!({"text": "x"}))]),
            spend("one"),
            spend("two"),
        ],
    ));
    let rt = BorrilRuntime::builder()
        .limit(LimitName::DailySpend, Limit::At(1_500_000))
        .unwrap()
        .provider(provider.clone())
        .agent(
            AgentDef::new("assistant")
                .model("mock/demo-1")
                .with_tool(hold),
        )
        .build()
        .await
        .unwrap();
    rt.register_pricing(
        "demo-1",
        ModelPricing {
            input_per_mtok_usd: 1.0,
            cached_read_per_mtok_usd: 0.1,
            cache_write_per_mtok_usd: 1.25,
            output_per_mtok_usd: 5.0,
            reasoning_per_mtok_usd: None,
        },
    );
    let session = rt.session("assistant", "alice");
    let first = session.send("one").await.unwrap();
    within(entered.recv()).await.unwrap();
    let queued = session.send("two").await.unwrap();
    release.notify_one();
    assert_eq!(within(first.collect_result()).await.unwrap().text, "one");

    let refused = within(queued.collect_result()).await.unwrap();
    let TurnOutcome::Failed { code, detail, .. } = &refused.outcome else {
        panic!("{:?}", refused.outcome);
    };
    assert_eq!(*code, FailureCode::BudgetExhausted);
    assert!(detail.contains("daily limit reached"), "{detail}");
    assert_eq!(provider.seen_requests().len(), 2);
    assert_eq!(
        rt.daily_spend("alice").await.unwrap().spent_microdollars,
        2_000_000
    );

    rt.set_daily_spend_cap("alice", Some(Limit::Unlimited))
        .await
        .unwrap();
    assert_eq!(within(session.run("three")).await.unwrap().text, "two");
    rt.shutdown().await;
}

struct CrashingHook;

#[async_trait]
impl HookHandler for CrashingHook {
    async fn before_tool(&self, _: BeforeToolInput) -> BeforeToolDecision {
        panic!("the hook crashes")
    }
}

#[tokio::test]
async fn a_crashing_tool_or_check_gives_the_model_an_error_and_the_turn_goes_on() {
    for (hook, expected) in [(false, "crashed"), (true, "was not run")] {
        let log = Log::default();
        let provider = Arc::new(ScriptedProvider::new(
            "mock",
            vec![
                calls(vec![ready(0, "c1", "crash")]),
                ScriptedProvider::text("recovered"),
            ],
        ));
        let mut builder = BorrilRuntime::builder().provider(provider.clone()).agent(
            AgentDef::new("notes")
                .model("mock/m1")
                .with_tool(note(&log)),
        );
        if hook {
            builder = builder.hooks(Arc::new(CrashingHook));
        }
        let rt = builder.build().await.unwrap();
        let result = within(rt.session("notes", "u").run("go")).await.unwrap();
        assert_eq!(result.text, "recovered");
        let seen = format!("{:?}", provider.seen_requests()[1]);
        assert!(seen.contains(expected), "{seen}");
        assert!(log.lock().unwrap().is_empty());
        rt.shutdown().await;
    }
}

#[tokio::test]
async fn a_crash_inside_a_model_call_fails_the_turn_and_frees_the_session() {
    let provider = Arc::new(ScriptedProvider::from_turns(
        "mock",
        vec![
            ScriptedTurn::Dynamic(Arc::new(|_| panic!("the provider crashes"))),
            ScriptedProvider::text("fine again").into(),
        ],
    ));
    let rt = runtime(provider, AgentDef::new("plain")).await;
    let session = rt.session("plain", "u");
    let failed = within(session.send("go").await.unwrap().collect_result())
        .await
        .unwrap();
    assert!(
        matches!(
            &failed.outcome,
            TurnOutcome::Failed { code: FailureCode::ModelFatal, detail, .. }
                if detail.contains("internal error")
        ),
        "{:?}",
        failed.outcome
    );
    assert_eq!(
        within(session.run("again")).await.unwrap().text,
        "fine again"
    );
    rt.shutdown().await;
}

#[tokio::test]
async fn a_pending_approval_stays_listed_when_another_message_reaches_the_session() {
    let log = Log::default();
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            calls(vec![ready(0, "c1", "one")]),
            ScriptedProvider::text("done"),
            ScriptedProvider::text("second"),
        ],
    ));
    let rt = runtime(
        provider,
        AgentDef::new("notes").with_tool(note(&log).permission(Permission::Ask)),
    )
    .await;
    let session = rt.session("notes", "u");
    let result = within(session.run("go")).await.unwrap();
    let TurnOutcome::Suspended { interaction, .. } = &result.outcome else {
        panic!("{:?}", result.outcome);
    };
    let queued = session.send("another message").await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;

    for resident_only in [false, true] {
        for (lifecycle, expected) in [("suspended", 1), ("active", 0)] {
            let rows = rt
                .list_instances(
                    &InstanceListQuery {
                        lifecycle: Some(lifecycle.into()),
                        ..Default::default()
                    },
                    resident_only,
                )
                .await
                .unwrap();
            assert_eq!(rows.len(), expected, "{lifecycle}");
            for row in rows {
                assert!(row.resident, "the second message claims the session");
                assert_eq!(row.lifecycle, "suspended");
                assert_eq!(row.suspended_interaction.as_ref(), Some(interaction));
            }
        }
    }

    let approved = session.approve(&interaction.interaction_id).await.unwrap();
    assert_eq!(
        within(approved.collect_result()).await.unwrap().text,
        "done"
    );
    assert_eq!(
        within(queued.collect_result()).await.unwrap().text,
        "second"
    );
    let info = rt.inspect(session.instance_id()).await.unwrap().unwrap();
    assert_ne!(info.lifecycle, "suspended");
    rt.shutdown().await;
}
