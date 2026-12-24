use borril_kernel::{InstanceId, PermissionMode, ResumeDecision, StopReason, TokenUsage};
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::prelude::*;
use borril_runtime::{InstanceEvents, RuntimeError, ScheduleAt, SqliteStore};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(serde::Deserialize, JsonSchema)]
struct WipeArgs {
    #[allow(dead_code)]
    target: String,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn answer(text: &str) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::TextDelta(text.into()),
        ProviderEvent::Completed {
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage {
                input_tokens: 100,
                output_tokens: 10,
                ..Default::default()
            },
        },
    ]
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

async fn runtime(provider: Arc<ScriptedProvider>, agent: AgentDef) -> BorrilRuntime {
    BorrilRuntime::builder()
        .store(Arc::new(SqliteStore::open_in_memory().unwrap()))
        .provider(provider)
        .schedule_sweep_interval(Duration::from_secs(3600))
        .agent(agent)
        .build()
        .await
        .unwrap()
}

async fn next(events: &mut InstanceEvents) -> AgentEvent {
    tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("an event arrives")
        .expect("the subscription stays open")
}

async fn until(events: &mut InstanceEvents, wanted: impl Fn(&AgentEvent) -> bool) -> AgentEvent {
    loop {
        let event = next(events).await;
        if wanted(&event) {
            return event;
        }
    }
}

async fn wait_hibernated(rt: &BorrilRuntime, id: &InstanceId) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while rt.is_resident(id).await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the instance hibernates");
}

#[tokio::test]
async fn a_subscriber_sees_turns_it_did_not_start_across_hibernation() {
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![answer("first"), answer("woke up")],
    ));
    let rt = runtime(
        provider,
        AgentDef::new("assistant")
            .model("scripted/model")
            .idle_evict(Duration::from_millis(50)),
    )
    .await;
    let watcher = rt.session("assistant", "ada");
    let id = watcher.instance_id().clone();
    let mut events = watcher.events();

    rt.session("assistant", "ada").run("hello").await.unwrap();
    let mut seen = Vec::new();
    loop {
        let event = next(&mut events).await;
        let done = matches!(event, AgentEvent::TurnFinished { .. });
        seen.push(event);
        if done {
            break;
        }
    }
    assert!(matches!(seen[0], AgentEvent::TurnStarted { .. }));
    assert!(
        seen.iter()
            .any(|e| matches!(e, AgentEvent::MessageDelta { delta, .. } if delta == "first"))
    );
    assert!(
        seen.iter()
            .any(|e| matches!(e, AgentEvent::Usage { usage, .. } if usage.input_tokens == 100))
    );

    wait_hibernated(&rt, &id).await;
    let due = now_ms() + 3_600_000;
    watcher
        .schedule_once(ScheduleAt::EpochMs(due), "wake up")
        .await
        .unwrap();
    assert_eq!(rt.sweep_schedules_at(due).await, 1);
    let started = until(&mut events, |e| matches!(e, AgentEvent::TurnStarted { .. })).await;
    let AgentEvent::TurnStarted { turn_id, .. } = started else {
        unreachable!()
    };
    let asked = next(&mut events).await;
    assert!(
        matches!(
            &asked,
            AgentEvent::UserMessage { text, source: MessageSource::Schedule, steer: false, .. }
                if text == "wake up"
        ),
        "{asked:?}"
    );
    let text = until(&mut events, |e| matches!(e, AgentEvent::MessageEnd { .. })).await;
    assert!(matches!(text, AgentEvent::MessageEnd { text, .. } if text == "woke up"));
    let finished = until(&mut events, |e| {
        matches!(e, AgentEvent::TurnFinished { .. })
    })
    .await;
    assert_eq!(finished.turn_id(), Some(turn_id.as_str()));
}

#[tokio::test]
async fn a_later_question_that_reuses_an_answered_id_can_be_answered() {
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![
            call("c1", "pay", json!({})),
            answer("paid once"),
            call("c2", "pay", json!({})),
            answer("paid twice"),
        ],
    ));
    let pay = tool_fn("pay", |_: Value, cx: ToolCx| async move {
        if cx.approved {
            return Ok::<_, ToolError>("paid".to_string());
        }
        Err(ToolError::suspend(borril_kernel::PendingInteraction {
            interaction_id: "confirm_payment".into(),
            kind: "approval".into(),
            prompt: "Pay?".into(),
            payload: json!({}),
            on_steer: borril_kernel::OnSteerPolicy::Keep,
        }))
    });
    let rt = runtime(
        provider,
        AgentDef::new("assistant")
            .model("scripted/model")
            .with_tool(pay),
    )
    .await;
    let session = rt.session("assistant", "payer");
    for (ask, expected) in [("pay", "paid once"), ("pay again", "paid twice")] {
        let asked = session.run(ask).await.unwrap();
        let TurnOutcome::Suspended { interaction, .. } = asked.outcome else {
            panic!("expected the tool to ask");
        };
        assert_eq!(interaction.interaction_id, "confirm_payment");
        let done = session
            .approve("confirm_payment")
            .await
            .unwrap()
            .collect_result()
            .await
            .unwrap();
        assert_eq!(done.text, expected);
    }
    rt.shutdown().await;
}

#[tokio::test]
async fn the_first_answer_wins_and_every_subscriber_learns_who_gave_it() {
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![
            call("c1", "wipe", json!({ "target": "cache" })),
            answer("wiped"),
        ],
    ));
    let wipe = tool_fn("wipe", |_: WipeArgs, _: ToolCx| async {
        Ok::<_, ToolError>("done".to_string())
    })
    .permission(Permission::Ask);
    let rt = runtime(
        provider,
        AgentDef::new("assistant")
            .model("scripted/model")
            .with_tool(wipe),
    )
    .await;
    let owner = rt.session("assistant", "ada").with_label("terminal A");
    let id = owner.instance_id().clone();
    let mut events = owner.events();
    let mut stream = owner.send("clean up").await.unwrap();
    while let Some(event) = futures::StreamExt::next(&mut stream).await {
        if event.is_terminal() {
            break;
        }
    }
    let interaction = rt
        .inspect(&id)
        .await
        .unwrap()
        .unwrap()
        .suspended_interaction
        .expect("the turn waits for approval");

    rt.resume_as(
        &id,
        interaction.interaction_id.clone(),
        ResumeDecision::Approve,
        "terminal B",
    )
    .await
    .unwrap();
    let late = owner
        .resume(interaction.interaction_id.clone(), ResumeDecision::Approve)
        .await;
    assert!(matches!(late, Err(RuntimeError::AlreadyAnswered(_))));

    let answered = until(&mut events, |e| {
        matches!(e, AgentEvent::InteractionAnswered { .. })
    })
    .await;
    let AgentEvent::InteractionAnswered {
        interaction_id,
        approved,
        by,
        ..
    } = answered
    else {
        unreachable!()
    };
    assert_eq!(interaction_id, interaction.interaction_id);
    assert!(approved);
    assert_eq!(by.as_deref(), Some("terminal B"));
    let finished = until(&mut events, |e| {
        matches!(e, AgentEvent::TurnFinished { .. })
    })
    .await;
    assert!(matches!(
        finished,
        AgentEvent::TurnFinished {
            outcome: borril_kernel::TurnOutcome::Completed { .. },
            ..
        }
    ));
}

#[tokio::test]
async fn a_permission_mode_change_reaches_subscribers_of_an_idle_agent() {
    let provider = Arc::new(ScriptedProvider::new("scripted", vec![answer("hi")]));
    let rt = runtime(provider, AgentDef::new("assistant").model("scripted/model")).await;
    let session = rt.session("assistant", "ada");
    session.run("hello").await.unwrap();
    let mut events = session.events();
    session
        .set_permission_mode(Some(PermissionMode::Plan))
        .await
        .unwrap();
    assert!(matches!(
        next(&mut events).await,
        AgentEvent::PermissionModeChanged {
            mode: PermissionMode::Plan
        }
    ));
    session.set_permission_mode(None).await.unwrap();
    let template_mode = rt.template_permission_mode("assistant");
    assert_ne!(template_mode, PermissionMode::Plan);
    assert!(matches!(
        next(&mut events).await,
        AgentEvent::PermissionModeChanged { mode } if mode == template_mode
    ));
}

#[tokio::test]
async fn every_subscriber_sees_what_was_asked_and_by_whom_with_secrets_redacted() {
    let provider = Arc::new(
        ScriptedProvider::new("scripted", vec![answer("noted"), answer("also noted")])
            .with_token_delay(Duration::from_millis(100)),
    );
    let rt = BorrilRuntime::builder()
        .store(Arc::new(SqliteStore::open_in_memory().unwrap()))
        .provider(provider)
        .hygiene(borril_runtime::OutputHygiene {
            secret_values: vec!["hunter2".into()],
            ..Default::default()
        })
        .agent(AgentDef::new("assistant").model("scripted/model"))
        .build()
        .await
        .unwrap();
    let a = rt.session("assistant", "ada").with_label("terminal A");
    let mut b = rt
        .session("assistant", "ada")
        .with_label("terminal B")
        .events();

    let turn = a.send("my password is hunter2").await.unwrap();
    let started = next(&mut b).await;
    let AgentEvent::TurnStarted { turn_id, .. } = started else {
        panic!("{started:?}")
    };
    let asked = next(&mut b).await;
    assert_eq!(
        asked,
        AgentEvent::UserMessage {
            turn_id: turn_id.clone(),
            text: "my password is ***".into(),
            attachments: Vec::new(),
            source: MessageSource::Host {
                by: Some("terminal A".into()),
                principal: None,
            },
            steer: false,
        }
    );
    assert!(
        rt.session("assistant", "ada")
            .with_label("terminal B")
            .steer("and hunter2 again")
            .await
            .unwrap()
    );
    let steered = until(&mut b, |e| {
        matches!(e, AgentEvent::UserMessage { steer: true, .. })
    })
    .await;
    assert_eq!(
        steered,
        AgentEvent::UserMessage {
            turn_id,
            text: "and *** again".into(),
            attachments: Vec::new(),
            source: MessageSource::Host {
                by: Some("terminal B".into()),
                principal: None,
            },
            steer: true,
        }
    );
    drop(turn);
}

#[tokio::test]
async fn a_proactive_turn_names_its_source() {
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![
            answer(r#"{"act": true, "message": "Remind them about the report."}"#),
            answer("Your report is due Friday."),
        ],
    ));
    let rt = runtime(
        provider,
        AgentDef::new("assistant")
            .model("scripted/model")
            .time(borril_kernel::TimeSettings {
                proactive: Some(borril_kernel::ProactiveSettings::new(
                    Duration::from_secs(3600),
                    "Remind the user about unfinished work.",
                )),
                ..Default::default()
            }),
    )
    .await;
    let session = rt.session("assistant", "ana");
    let mut events = rt.instance_events(session.instance_id());
    assert!(matches!(
        session.check_proactive().await.unwrap(),
        borril_runtime::ProactiveOutcome::Acted { .. }
    ));
    let AgentEvent::UserMessage {
        text,
        source,
        steer,
        ..
    } = until(&mut events, |e| matches!(e, AgentEvent::UserMessage { .. })).await
    else {
        unreachable!()
    };
    assert_eq!(source, MessageSource::Proactive);
    assert!(text.ends_with("Remind them about the report."), "{text}");
    assert!(!steer);
}

#[tokio::test]
async fn a_message_from_another_agent_names_the_sender() {
    let provider = Arc::new(ScriptedProvider::new("scripted", vec![answer("Synced.")]));
    let rt = runtime(provider, AgentDef::new("assistant").model("scripted/model")).await;
    let sender = InstanceId::new("assistant", "planner");
    let target = InstanceId::new("assistant", "worker");
    let mut events = rt.instance_events(&target);
    let turn_id = rt
        .send_bus_message(
            &sender,
            &target,
            "chat",
            json!({"message": "sync the notes"}),
        )
        .await
        .unwrap();
    let AgentEvent::UserMessage {
        turn_id: started,
        text,
        source,
        ..
    } = until(&mut events, |e| matches!(e, AgentEvent::UserMessage { .. })).await
    else {
        unreachable!()
    };
    assert_eq!(started, turn_id);
    assert_eq!(text, "sync the notes");
    assert_eq!(
        source,
        MessageSource::Agent {
            from: sender.canonical()
        }
    );
}

#[tokio::test]
async fn redacting_history_covers_messages_steers_and_text_attachments() {
    use borril_kernel::{ContentPart, EntryMetadata, FrameEntry, FrameEntryKind};
    let rt = BorrilRuntime::builder()
        .provider(Arc::new(ScriptedProvider::new("scripted", vec![])))
        .hygiene(borril_runtime::OutputHygiene {
            secret_values: vec!["sk-hidden-42".into()],
            ..Default::default()
        })
        .agent(AgentDef::new("assistant").model("scripted/model"))
        .build()
        .await
        .unwrap();
    let entry = |seq, kind, is_steer| FrameEntry {
        seq,
        turn_id: "t1".into(),
        kind,
        metadata: EntryMetadata {
            is_steer,
            ..EntryMetadata::default()
        },
    };
    let mut entries = vec![
        entry(
            1,
            FrameEntryKind::UserInput {
                port_id: "chat".into(),
                payload: json!({"message": "key sk-hidden-42"}),
                attachments: vec![ContentPart::Text {
                    text: "also sk-hidden-42".into(),
                }],
            },
            false,
        ),
        entry(
            2,
            FrameEntryKind::SystemNotice {
                text: "steer sk-hidden-42".into(),
            },
            true,
        ),
        entry(
            3,
            FrameEntryKind::SystemNotice {
                text: "notice sk-hidden-42".into(),
            },
            false,
        ),
    ];
    entries.push(FrameEntry {
        seq: 4,
        turn_id: "t1".into(),
        kind: FrameEntryKind::EpochContext {
            checkpoint_seq: 3,
            text: "Date: today.".into(),
        },
        metadata: EntryMetadata {
            carried: Some(Box::new(borril_kernel::CarriedContext {
                user_requests: vec!["carried sk-hidden-42".into()],
                ..Default::default()
            })),
            ..EntryMetadata::default()
        },
    });
    rt.redact_user_messages(&mut entries);
    let shown = serde_json::to_string(&entries).unwrap();
    assert_eq!(shown.matches("***").count(), 3, "{shown}");
    assert!(!shown.contains("carried"), "{shown}");
    assert!(
        shown.contains("notice sk-hidden-42"),
        "only the user's text: {shown}"
    );
}
