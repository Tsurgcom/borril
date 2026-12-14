use borril_kernel::{
    Envelope, FrameEntryKind, HostEvent, InstanceId, ProjectedBlock, ProjectedRequest,
    ProjectedRole, SenderRef, StopReason, TokenUsage, TurnOutcome,
};
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::prelude::*;
use borril_runtime::{BorrilStore, ProactiveSettings};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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
            usage: TokenUsage::default(),
        },
    ]
}

fn call(call_id: &str, name: &str) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::ToolCallReady {
            index: 0,
            call_id: call_id.into(),
            name: name.into(),
            args: json!({}),
        },
        ProviderEvent::Completed {
            stop_reason: StopReason::ToolUse,
            usage: TokenUsage::default(),
        },
    ]
}

fn user_texts(request: &ProjectedRequest) -> Vec<String> {
    request
        .layer3_messages
        .iter()
        .filter(|m| m.role == ProjectedRole::User)
        .filter_map(|m| match m.blocks.first() {
            Some(ProjectedBlock::Text { text }) => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn tool_results(request: &ProjectedRequest) -> Vec<Value> {
    request
        .layer3_messages
        .iter()
        .flat_map(|m| &m.blocks)
        .filter_map(|b| match b {
            ProjectedBlock::ToolResult { content, .. } => Some(content.clone()),
            _ => None,
        })
        .collect()
}

fn notices(request: &ProjectedRequest) -> Vec<String> {
    request
        .layer3_messages
        .iter()
        .flat_map(|m| &m.blocks)
        .filter_map(|b| match b {
            ProjectedBlock::Fragment(fragment) => Some(fragment.text.clone()),
            _ => None,
        })
        .collect()
}

fn assert_extends(earlier: &ProjectedRequest, later: &ProjectedRequest) {
    assert!(later.layer3_messages.len() > earlier.layer3_messages.len());
    assert_eq!(
        earlier.layer3_messages,
        later.layer3_messages[..earlier.layer3_messages.len()].to_vec()
    );
}

async fn runtime(
    store: Arc<dyn BorrilStore>,
    provider: Arc<ScriptedProvider>,
    agent: AgentDef,
) -> BorrilRuntime {
    BorrilRuntime::builder()
        .store(store)
        .provider(provider)
        .agent(agent)
        .build()
        .await
        .unwrap()
}

fn berlin_agent() -> AgentDef {
    AgentDef::new("assistant")
        .model("scripted/model")
        .idle_evict(Duration::from_millis(50))
        .time(TimeSettings {
            timezone: Some("Europe/Berlin".into()),
            ..TimeSettings::default()
        })
}

async fn wait_for_finished(rt: &BorrilRuntime, id: &InstanceId, count: usize) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let finished = rt
                .events_since(id, 0, 1_000)
                .await
                .unwrap()
                .into_iter()
                .filter(|r| matches!(r.event, HostEvent::TurnFinished { .. }))
                .count();
            if finished >= count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("expected {count} finished turns"));
}

async fn wait_for_hibernation(rt: &BorrilRuntime, id: &InstanceId) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while rt.is_resident(id).await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the instance should hibernate");
}

#[tokio::test]
async fn stamps_persist_unchanged_across_timezone_changes_hibernation_and_restart() {
    let dir = std::env::temp_dir().join(format!("borril-time-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("borril.db");
    let id = InstanceId::new("assistant", "u1");

    let requests_before_restart = {
        let store = Arc::new(SqliteStore::open_file(&db).unwrap());
        store
            .enqueue_mailbox(
                &id,
                &Envelope {
                    turn_id: "turn_first".into(),
                    port_id: "ask".into(),
                    sender: SenderRef::Host,
                    payload: json!({ "message": "first" }),
                    attachments: Vec::new(),
                    host_truth: None,
                    timestamp_ms: now_ms() - (3 * 60 + 12) * 60_000 - 5_000,
                },
                None,
            )
            .await
            .unwrap();
        let provider = Arc::new(ScriptedProvider::new(
            "scripted",
            vec![answer("one"), answer("two"), answer("three")],
        ));
        let rt = runtime(store, provider.clone(), berlin_agent()).await;
        rt.wake_queued_instances().await.unwrap();
        wait_for_finished(&rt, &id, 1).await;
        wait_for_hibernation(&rt, &id).await;

        let session = rt.session("assistant", "u1");
        assert_eq!(session.timezone().await.unwrap(), "Europe/Berlin");
        assert_eq!(
            session.set_timezone("asia/tokyo").await.unwrap(),
            "Asia/Tokyo"
        );
        assert!(matches!(
            session.set_timezone("Tokyo").await,
            Err(RuntimeError::Validation(_))
        ));
        session.run("second").await.unwrap();
        wait_for_hibernation(&rt, &id).await;
        session.run("third").await.unwrap();
        rt.shutdown().await;
        provider.seen_requests()
    };

    assert_eq!(requests_before_restart.len(), 3);
    let first = user_texts(&requests_before_restart[0]);
    assert_eq!(first.len(), 1);
    assert!(first[0].starts_with("[20"), "{}", first[0]);
    assert!(first[0].ends_with(" Europe/Berlin]\nfirst"), "{}", first[0]);

    let second = user_texts(&requests_before_restart[1]);
    assert_eq!(second[0], first[0]);
    assert!(
        second[1].ends_with(" +09:00 Asia/Tokyo · 3h 12m since last message]\nsecond"),
        "{}",
        second[1]
    );
    assert_extends(&requests_before_restart[0], &requests_before_restart[1]);

    let third = user_texts(&requests_before_restart[2]);
    assert_eq!(third[..2], second[..]);
    assert!(
        third[2].ends_with(" +09:00 Asia/Tokyo]\nthird"),
        "{}",
        third[2]
    );
    assert_extends(&requests_before_restart[1], &requests_before_restart[2]);

    let store = Arc::new(SqliteStore::open_file(&db).unwrap());
    let provider = Arc::new(ScriptedProvider::new("scripted", vec![answer("four")]));
    let rt = runtime(store, provider.clone(), berlin_agent()).await;
    let session = rt.session("assistant", "u1");
    assert_eq!(session.timezone().await.unwrap(), "Asia/Tokyo");
    session.run("fourth").await.unwrap();
    let after_restart = provider.seen_requests();
    let fourth = user_texts(&after_restart[0]);
    assert_eq!(fourth[..3], third[..]);
    assert!(fourth[3].ends_with(" Asia/Tokyo]\nfourth"), "{}", fourth[3]);
    assert_extends(&requests_before_restart[2], &after_restart[0]);

    let payloads: Vec<Value> = rt
        .list_frame_entries(&id, 0, 100)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.kind {
            FrameEntryKind::UserInput { payload, .. } => Some(payload),
            _ => None,
        })
        .collect();
    assert_eq!(payloads[0], json!({ "message": "first" }));
    rt.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn timestamps_can_be_turned_off_and_sessions_take_a_zone_before_the_first_message() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![answer("plain"), answer("stamped")],
    ));
    let rt = BorrilRuntime::builder()
        .store(store)
        .provider(provider.clone())
        .agent(
            AgentDef::new("plain")
                .model("scripted/model")
                .time(TimeSettings {
                    timestamps: false,
                    ..TimeSettings::default()
                }),
        )
        .agent(AgentDef::new("stamped").model("scripted/model"))
        .build()
        .await
        .unwrap();
    rt.session("plain", "u1").run("hello").await.unwrap();
    let stamped = rt.session("stamped", "u1");
    assert_eq!(stamped.timezone().await.unwrap(), "UTC");
    stamped.set_timezone("America/New_York").await.unwrap();
    stamped.run("hello").await.unwrap();
    let requests = provider.seen_requests();
    assert_eq!(user_texts(&requests[0]), vec!["hello".to_string()]);
    let text = &user_texts(&requests[1])[0];
    assert!(text.ends_with(" America/New_York]\nhello"), "{text}");
}

#[tokio::test]
async fn agents_reject_unknown_zones_and_out_of_bounds_settings() {
    let build = |time: TimeSettings| async move {
        BorrilRuntime::builder()
            .provider(Arc::new(ScriptedProvider::new("scripted", vec![])))
            .agent(AgentDef::new("a").model("scripted/model").time(time))
            .build()
            .await
    };
    let err = build(TimeSettings {
        timezone: Some("Berlin".into()),
        ..TimeSettings::default()
    })
    .await
    .err()
    .unwrap();
    assert!(
        err.to_string().contains("unknown time zone 'Berlin'"),
        "{err}"
    );
    let err = build(TimeSettings {
        proactive: Some(ProactiveSettings::new(Duration::from_secs(60), "check")),
        ..TimeSettings::default()
    })
    .await
    .err()
    .unwrap();
    assert!(err.to_string().contains("at least 1 hour"), "{err}");
    assert!(
        build(TimeSettings {
            timezone: Some("europe/paris".into()),
            proactive: Some(
                ProactiveSettings::new(Duration::from_secs(7200), "check")
                    .active_hours(ActiveHours::parse("08:00", "21:00").unwrap())
            ),
            ..TimeSettings::default()
        })
        .await
        .is_ok()
    );
}

/// Waits before answering.
#[derive(serde::Deserialize, JsonSchema)]
struct WaitArgs {}

async fn slow(_args: WaitArgs, _cx: ToolCx) -> Result<String, ToolError> {
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    Ok("waited".into())
}

async fn quick(_args: WaitArgs, _cx: ToolCx) -> Result<String, ToolError> {
    Ok("done".into())
}

fn budget_agent(budget: Duration) -> AgentDef {
    AgentDef::new("worker")
        .model("scripted/model")
        .with_tool(tool_fn("slow", slow))
        .with_tool(tool_fn("quick", quick))
        .time(TimeSettings {
            timestamps: false,
            turn_budget: Some(budget),
            ..TimeSettings::default()
        })
}

#[tokio::test]
async fn tool_results_carry_the_turn_budget() {
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![call("c1", "quick"), answer("finished")],
    ));
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .agent(budget_agent(Duration::from_secs(600)))
        .build()
        .await
        .unwrap();
    let result = rt.session("worker", "u1").run("go").await.unwrap();
    assert_eq!(result.text, "finished");
    let requests = provider.seen_requests();
    let results = tool_results(&requests[1]);
    assert_eq!(results.len(), 1);
    let text = results[0].as_str().unwrap();
    assert!(text.starts_with("done\n\n[time: "), "{text}");
    assert!(
        text.ends_with(" left]") && text.contains(" used, "),
        "{text}"
    );
    assert!(notices(&requests[1]).is_empty());
}

#[tokio::test]
async fn a_turn_out_of_time_answers_with_what_it_has() {
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![
            call("c1", "slow"),
            vec![
                ProviderEvent::TextDelta("Partial answer.".into()),
                ProviderEvent::ToolCallReady {
                    index: 0,
                    call_id: "c2".into(),
                    name: "quick".into(),
                    args: json!({}),
                },
                ProviderEvent::Completed {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage::default(),
                },
            ],
        ],
    ));
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .agent(budget_agent(Duration::from_secs(1)))
        .build()
        .await
        .unwrap();
    let result = rt.session("worker", "u1").run("go").await.unwrap();
    assert!(
        matches!(result.outcome, TurnOutcome::Completed { .. }),
        "{:?}",
        result.outcome
    );
    assert_eq!(result.text, "Partial answer.");
    let requests = provider.seen_requests();
    assert_eq!(requests.len(), 2);
    let results = tool_results(&requests[1]);
    assert_eq!(results.len(), 1);
    let text = results[0].as_str().unwrap();
    assert!(text.starts_with("waited\n\n[time: "), "{text}");
    assert!(text.ends_with(" used, 0s left]"), "{text}");
    assert!(
        notices(&requests[1])
            .iter()
            .any(|n| n.contains("used up its time budget")),
        "{:?}",
        notices(&requests[1])
    );
}

#[tokio::test]
async fn raw_templates_get_validated_and_canonical_zones() {
    let rt = BorrilRuntime::builder()
        .provider(Arc::new(ScriptedProvider::new("scripted", vec![])))
        .build()
        .await
        .unwrap();
    let spec = |id: &str, zone: &str| {
        let mut spec = AgentDef::new(id)
            .model("scripted/model")
            .into_template_spec(&std::collections::HashMap::new(), None)
            .unwrap();
        spec.time.timezone = Some(zone.into());
        spec
    };
    let err = rt
        .register_template(spec("raw", "Berlin"))
        .await
        .err()
        .unwrap();
    assert!(matches!(err, RuntimeError::Validation(_)), "{err}");
    assert!(
        err.to_string()
            .contains("template 'raw': unknown time zone 'Berlin'"),
        "{err}"
    );
    rt.register_template(spec("raw", "europe/berlin"))
        .await
        .unwrap();
    assert_eq!(
        rt.session("raw", "u1").timezone().await.unwrap(),
        "Europe/Berlin"
    );
}
