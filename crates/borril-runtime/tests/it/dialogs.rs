use borril_kernel::{
    ALWAYS_OPTION, APPROVAL_QUESTION, APPROVE_OPTION, StopReason, interaction_dialog,
};
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::prelude::*;
use borril_runtime::{PLAN_APPROVAL_KIND, PROPOSE_PLAN_TOOL};
use serde::Deserialize;
use std::sync::{Arc, Mutex as StdMutex};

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

fn question() -> Value {
    json!({
        "title": "Which database?",
        "body": "The service needs **storage**.",
        "questions": [
            {
                "id": "db",
                "text": "Which database should the service use?",
                "options": [
                    {"id": "sqlite", "label": "SQLite", "description": "One file"},
                    {"id": "pg", "label": "Postgres"}
                ],
                "recommended": "sqlite",
                "allow_free_text": true
            },
            {
                "text": "Which extras?",
                "options": [{"label": "Backups"}, {"label": "Metrics"}, {"label": "Neither"}],
                "multi_select": true
            }
        ]
    })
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
    .permission(Permission::AskIfMutating)
}

fn agent(writes: &Log) -> AgentDef {
    AgentDef::new("asker")
        .model("mock/m1")
        .with_tool(write_note(writes.clone()))
        .tool(ASK_USER_TOOL)
        .tool(PROPOSE_PLAN_TOOL)
}

async fn runtime(
    provider: Arc<ScriptedProvider>,
    writes: &Log,
    db: Option<&std::path::Path>,
) -> BorrilRuntime {
    let mut builder = BorrilRuntime::builder()
        .provider(provider)
        .agent(agent(writes));
    if let Some(path) = db {
        builder = builder.store(Arc::new(SqliteStore::open_file(path).unwrap()));
    }
    builder.build().await.unwrap()
}

fn suspended(result: &TurnResult) -> PendingInteraction {
    match &result.outcome {
        TurnOutcome::Suspended { interaction, .. } => interaction.clone(),
        other => panic!("expected a suspension, got {other:?}"),
    }
}

fn last_tool_result(provider: &ScriptedProvider) -> String {
    let request = provider.seen_requests().pop().unwrap();
    serde_json::to_string(&request).unwrap()
}

fn answers() -> Vec<DialogAnswer> {
    vec![
        DialogAnswer::choose("db", ["pg"]).with_text("version 17"),
        DialogAnswer::choose("q2", ["1", "2"]),
    ]
}

#[tokio::test]
async fn ask_user_suspends_with_its_dialog_and_the_answer_is_the_result() {
    let writes: Log = Arc::default();
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![call("c1", ASK_USER_TOOL, question()), say("using postgres")],
    ));
    let rt = runtime(provider.clone(), &writes, None).await;
    let session = rt.session("asker", "alice");
    let asked = suspended(&session.run("set up storage").await.unwrap());
    assert_eq!(asked.kind, ASK_USER_KIND);
    let dialog = interaction_dialog(&asked).unwrap();
    assert_eq!(dialog.id, asked.interaction_id);
    assert_eq!(dialog.questions[1].id, "q2");
    assert_eq!(dialog.questions[1].options[2].id, "3");
    assert_eq!(dialog.questions[0].recommended.as_deref(), Some("sqlite"));

    let wrong = session
        .answer(
            asked.interaction_id.clone(),
            vec![DialogAnswer::choose("db", ["sqlite", "pg"])],
        )
        .await;
    assert!(
        matches!(wrong, Err(RuntimeError::Validation(_))),
        "{:?}",
        wrong.err()
    );

    let nul = session
        .answer(
            asked.interaction_id.clone(),
            vec![
                DialogAnswer::choose("db", ["pg"]).with_text("a\0b"),
                DialogAnswer::choose("q2", ["1"]),
            ],
        )
        .await;
    assert!(
        matches!(nul, Err(RuntimeError::Validation(_))),
        "{:?}",
        nul.err()
    );

    let done = session
        .answer(
            asked.interaction_id,
            vec![
                DialogAnswer::choose("db", ["pg"]).with_text("version 17 \\u0000"),
                DialogAnswer::choose("q2", ["1", "2"]),
            ],
        )
        .await
        .unwrap()
        .collect_result()
        .await
        .unwrap();
    assert_eq!(done.text, "using postgres");
    let seen = last_tool_result(&provider);
    assert!(
        seen.contains("Postgres") && seen.contains("version 17"),
        "{seen}"
    );
    assert!(
        seen.contains("Backups") && seen.contains("Metrics"),
        "{seen}"
    );
    rt.shutdown().await;
}

#[tokio::test]
async fn a_malformed_question_is_an_error_for_the_model_not_a_suspension() {
    let writes: Log = Arc::default();
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            call(
                "c1",
                ASK_USER_TOOL,
                json!({"title": "Pick", "questions": [{"text": "One?", "options": [{"label": "only"}]}]}),
            ),
            say("fine"),
        ],
    ));
    let rt = runtime(provider.clone(), &writes, None).await;
    let done = rt.session("asker", "alice").run("go").await.unwrap();
    assert_eq!(done.text, "fine");
    assert!(last_tool_result(&provider).contains("2 to 6"));
    rt.shutdown().await;
}

#[tokio::test]
async fn a_pending_question_survives_a_restart_and_the_first_answer_wins() {
    let db = std::env::temp_dir().join(format!("borril-dialogs-{}.db", uuid::Uuid::new_v4()));
    let writes: Log = Arc::default();
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![call("c1", ASK_USER_TOOL, question())],
    ));
    let rt = runtime(provider, &writes, Some(&db)).await;
    let asked = suspended(&rt.session("asker", "alice").run("go").await.unwrap());
    rt.shutdown().await;

    let provider = Arc::new(ScriptedProvider::new("mock", vec![say("after restart")]));
    let rt = runtime(provider, &writes, Some(&db)).await;
    let id = InstanceId::new("asker", "alice");
    let info = rt.inspect(&id).await.unwrap().unwrap();
    let pending = info.suspended_interaction.unwrap();
    assert_eq!(pending, asked);
    assert!(interaction_dialog(&pending).is_some());

    let mut events = rt.instance_events(&id);
    let first = rt
        .answer_as(
            &id,
            asked.interaction_id.clone(),
            answers(),
            "left terminal",
        )
        .await
        .unwrap();
    let second = rt
        .answer_as(
            &id,
            asked.interaction_id.clone(),
            answers(),
            "right terminal",
        )
        .await;
    assert!(matches!(second, Err(RuntimeError::AlreadyAnswered(_))));
    drop(first);
    loop {
        if let AgentEvent::InteractionAnswered {
            approved,
            answers: got,
            by,
            ..
        } = events.recv().await.unwrap()
        {
            assert!(!approved, "an answer is never an approval");
            assert_eq!(got.unwrap(), answers());
            assert_eq!(by.as_deref(), Some("left terminal"));
            break;
        }
    }
    rt.shutdown().await;
    let _ = std::fs::remove_file(&db);
}

#[tokio::test]
async fn an_answer_never_approves_a_call_or_ends_plan_mode() {
    let writes: Log = Arc::default();
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            call("w1", "write_note", json!({"text": "x"})),
            say("after the refusal"),
            call("p1", PROPOSE_PLAN_TOOL, json!({"plan": "1. write"})),
            say("still planning"),
            call(
                "a1",
                ASK_USER_TOOL,
                json!({"title": "Leave plan mode?", "questions": [{"id": "decision", "text": "Approve?", "options": [{"id": "approve", "label": "Approve"}, {"id": "reject", "label": "No"}]}]}),
            ),
            say("asked"),
        ],
    ));
    let rt = runtime(provider, &writes, None).await;
    let session = rt.session("asker", "alice");
    session
        .set_permission_mode(Some(PermissionMode::Ask))
        .await
        .unwrap();
    let approval = suspended(&session.run("write").await.unwrap());
    assert_eq!(approval.kind, "tool_approval");
    let refused = session
        .resume(
            approval.interaction_id.clone(),
            ResumeDecision::Answer {
                answers: vec![DialogAnswer::choose(APPROVAL_QUESTION, [APPROVE_OPTION])],
            },
        )
        .await;
    assert!(refused.is_err(), "a raw answer can't approve a call");
    assert!(writes.lock().unwrap().is_empty());
    session
        .answer(
            approval.interaction_id,
            vec![DialogAnswer::choose(APPROVAL_QUESTION, Vec::<String>::new()).with_text("no")],
        )
        .await
        .unwrap()
        .collect_result()
        .await
        .unwrap();
    assert!(writes.lock().unwrap().is_empty());

    session
        .set_permission_mode(Some(PermissionMode::Plan))
        .await
        .unwrap();
    let plan = suspended(&session.run("plan").await.unwrap());
    assert_eq!(plan.kind, PLAN_APPROVAL_KIND);
    assert!(
        session
            .resume(
                plan.interaction_id.clone(),
                ResumeDecision::Answer {
                    answers: vec![DialogAnswer::choose(APPROVAL_QUESTION, [APPROVE_OPTION])],
                },
            )
            .await
            .is_err()
    );
    session
        .reject(plan.interaction_id, "keep planning")
        .await
        .unwrap()
        .collect_result()
        .await
        .unwrap();
    assert_eq!(
        session.permission_mode().await.unwrap(),
        PermissionMode::Plan
    );

    let asked = suspended(&session.run("ask in plan mode").await.unwrap());
    assert_eq!(asked.kind, ASK_USER_KIND, "ask_user runs in plan mode");
    session
        .answer(
            asked.interaction_id,
            vec![DialogAnswer::choose("decision", ["approve"])],
        )
        .await
        .unwrap()
        .collect_result()
        .await
        .unwrap();
    assert_eq!(
        session.permission_mode().await.unwrap(),
        PermissionMode::Plan,
        "an answer that looks like an approval is still only an answer"
    );
    rt.shutdown().await;
}

#[tokio::test]
async fn an_approval_dialog_answer_maps_onto_approve_always_and_reject() {
    let writes: Log = Arc::default();
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            call("w1", "write_note", json!({"text": "one"})),
            say("wrote"),
            call("w2", "write_note", json!({"text": "two"})),
            say("wrote again"),
        ],
    ));
    let rt = runtime(provider, &writes, None).await;
    let session = rt.session("asker", "alice");
    session
        .set_permission_mode(Some(PermissionMode::Ask))
        .await
        .unwrap();
    let approval = suspended(&session.run("write").await.unwrap());
    let dialog = interaction_dialog(&approval).unwrap();
    assert_eq!(dialog.questions[0].options.len(), 3);
    session
        .answer(
            approval.interaction_id,
            vec![DialogAnswer::choose(APPROVAL_QUESTION, [ALWAYS_OPTION])],
        )
        .await
        .unwrap()
        .collect_result()
        .await
        .unwrap();
    assert_eq!(*writes.lock().unwrap(), vec!["one".to_string()]);
    let again = session.run("write again").await.unwrap();
    assert_eq!(again.text, "wrote again", "the suggested rule let it run");
    assert_eq!(writes.lock().unwrap().len(), 2);
    rt.shutdown().await;
}
