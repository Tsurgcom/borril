use borril_kernel::{BudgetPolicy, InstanceId, ReasoningEffort, StopReason, TokenUsage};
use borril_providers::{ModelCatalog, ModelPricing, ProviderEvent, ScriptedProvider};
use borril_runtime::prelude::*;
use borril_runtime::runtime::RuntimeError;
use borril_runtime::{ModelSwitch, Profile, SqliteStore};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

fn say(text: &str) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::TextDelta(text.into()),
        ProviderEvent::Completed {
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
        },
    ]
}

fn pricing() -> ModelPricing {
    ModelPricing {
        input_per_mtok_usd: 2.0,
        cached_read_per_mtok_usd: 0.2,
        cache_write_per_mtok_usd: 2.5,
        output_per_mtok_usd: 10.0,
        reasoning_per_mtok_usd: None,
    }
}

fn catalog() -> ModelCatalog {
    let catalog = ModelCatalog::with_builtin_defaults();
    catalog
        .merge_json_str(
            r#"{"providers": {"scripted": {"api": "openai_chat", "base_url": "http://127.0.0.1:9",
                "models": {
                    "small": {"capabilities": {"reasoning": true, "reasoning_efforts": ["low", "high"]}},
                    "large": {"capabilities": {"reasoning": true, "reasoning_efforts": ["low", "medium", "high"]}},
                    "plain": {}
                }}}}"#,
        )
        .unwrap();
    catalog
}

fn compacting_budget() -> BudgetPolicy {
    BudgetPolicy {
        compact_keep_recent_tokens: 50,
        compact_ahead_percent: 0,
        ..BudgetPolicy::default()
    }
}

fn agent() -> AgentDef {
    AgentDef::new("assistant")
        .model("scripted/large")
        .instructions("Help.")
        .budget_policy(compacting_budget())
        .switchable_models(["scripted/small"])
}

async fn runtime_with(
    provider: Arc<ScriptedProvider>,
    agent: AgentDef,
    db: Option<&std::path::Path>,
) -> BorrilRuntime {
    let mut builder = BorrilRuntime::builder()
        .catalog(catalog())
        .pricing("small", pricing())
        .provider(provider)
        .agent(agent);
    if let Some(path) = db {
        builder = builder.store(Arc::new(SqliteStore::open_file(path).unwrap()));
    }
    builder.build().await.unwrap()
}

fn scripted(scripts: Vec<Vec<ProviderEvent>>) -> Arc<ScriptedProvider> {
    Arc::new(ScriptedProvider::new("scripted", scripts).with_context_window("small", 30_000))
}

fn last_model(provider: &ScriptedProvider) -> String {
    provider
        .seen_session_configs()
        .last()
        .map(|c| c.model.clone())
        .unwrap_or_default()
}

fn temp_db() -> std::path::PathBuf {
    std::env::temp_dir().join(format!("borril-model-switch-{}.db", uuid::Uuid::new_v4()))
}

#[tokio::test]
async fn a_switch_applies_from_the_next_turn_and_reports_the_cold_prefix() {
    let provider = scripted(vec![say("one"), say("two")]);
    let rt = runtime_with(provider.clone(), agent(), None).await;
    let id = InstanceId::new("assistant", "alice");
    let session = rt.session("assistant", "alice");

    session.run("hello").await.unwrap();
    assert_eq!(last_model(&provider), "large");

    let switch = rt.switch_model(&id, "small", None).await.unwrap();
    assert_eq!(switch.previous.model, "large");
    assert_eq!(switch.current.model, "small");
    assert!(switch.overridden);
    let tokens = switch.cold_prefix_tokens.unwrap();
    assert!(tokens > 0);
    assert_eq!(
        switch.cold_prefix_cost_microdollars,
        Some((f64::from(tokens) * 2.5).round() as u64)
    );

    session.run("again").await.unwrap();
    assert_eq!(last_model(&provider), "small");

    let info = rt.inspect(&id).await.unwrap().unwrap();
    assert_eq!(info.model.as_ref().unwrap().model, "small");
    assert_eq!(info.model_override.as_ref().unwrap().model, "small");

    let back = rt.reset_model(&id).await.unwrap();
    assert!(!back.overridden);
    assert_eq!(back.current.model, "large");
    let info = rt.inspect(&id).await.unwrap().unwrap();
    assert!(info.model_override.is_none());
    assert_eq!(info.model.unwrap().model, "large");
    rt.shutdown().await;
}

#[tokio::test]
async fn a_running_turn_finishes_on_its_model_and_the_switch_waits_for_it() {
    let provider = Arc::new(
        ScriptedProvider::new("scripted", vec![say("slow answer"), say("next")])
            .with_token_delay(Duration::from_millis(150)),
    );
    let rt = runtime_with(provider.clone(), agent(), None).await;
    let id = InstanceId::new("assistant", "alice");
    let session = rt.session("assistant", "alice");

    let turn = session.send("go").await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let switch = rt.switch_model(&id, "scripted/small", None).await.unwrap();
    let result = turn.collect_result().await.unwrap();
    assert_eq!(result.text, "slow answer");
    assert_eq!(switch.current.model, "small");
    assert_eq!(provider.seen_session_configs().len(), 1);
    assert_eq!(last_model(&provider), "large");

    session.run("and now").await.unwrap();
    assert_eq!(last_model(&provider), "small");
    rt.shutdown().await;
}

#[tokio::test]
async fn the_context_budget_is_measured_against_the_new_model() {
    let provider = scripted(vec![say("one")]);
    let rt = runtime_with(provider.clone(), agent(), None).await;
    let id = InstanceId::new("assistant", "alice");
    rt.session("assistant", "alice").run("hello").await.unwrap();
    let before = rt.inspect(&id).await.unwrap().unwrap().context.unwrap();
    assert_eq!(before.context_window, 128_000);

    let switch = rt.switch_model(&id, "small", None).await.unwrap();
    let context = switch.context.unwrap();
    assert_eq!(context.context_window, 30_000);
    assert_eq!(context.compaction_threshold, 30_000 - 16_384);
    assert!(!switch.compacts_before_next_turn);
    let after = rt.inspect(&id).await.unwrap().unwrap().context.unwrap();
    assert_eq!(after.context_window, 30_000);
    assert_eq!(after.compaction_threshold, context.compaction_threshold);
    rt.shutdown().await;
}

#[tokio::test]
async fn a_history_over_the_new_window_is_compacted_before_the_next_turn() {
    let provider = scripted(vec![
        say("noted alpha"),
        say("noted beta"),
        say("SUMMARY: alpha and beta."),
        say("short answer"),
    ]);
    let rt = runtime_with(provider.clone(), agent(), None).await;
    let id = InstanceId::new("assistant", "alice");
    let session = rt.session("assistant", "alice");
    session.run("alpha ".repeat(20_000)).await.unwrap();
    session.run("beta ".repeat(20_000)).await.unwrap();

    let switch = rt.switch_model(&id, "small", None).await.unwrap();
    assert!(switch.compacts_before_next_turn, "{switch:?}");
    let context = switch.context.unwrap();
    assert!(context.tokens > context.context_window, "{context:?}");
    let window = context.context_window as usize;

    let before = provider.seen_requests().len();
    let reply = session.run("still there?").await.unwrap();
    assert_eq!(reply.text, "short answer");
    assert_eq!(last_model(&provider), "small");
    for request in &provider.seen_requests()[before..] {
        let tokens = request.estimated_input_tokens as usize;
        assert!(
            tokens < window,
            "{tokens} tokens sent to a {window} token window"
        );
    }
    let export = session.export().await.unwrap().unwrap();
    assert_eq!(
        export.state.unwrap().compaction_summary.as_deref(),
        Some("SUMMARY: alpha and beta.")
    );
    let after = rt.inspect(&id).await.unwrap().unwrap().context.unwrap();
    assert!(after.tokens < after.context_window, "{after:?}");
    rt.shutdown().await;
}

#[tokio::test]
async fn a_history_the_new_model_cannot_hold_is_refused_when_the_agent_does_not_compact() {
    let provider = scripted(vec![say("noted")]);
    let agent = agent().budget_policy(BudgetPolicy {
        compaction_enabled: false,
        ..BudgetPolicy::default()
    });
    let rt = runtime_with(provider.clone(), agent, None).await;
    let id = InstanceId::new("assistant", "alice");
    let session = rt.session("assistant", "alice");
    session.run("gamma ".repeat(30_000)).await.unwrap();

    let err = rt.switch_model(&id, "small", None).await.unwrap_err();
    assert!(
        matches!(&err, RuntimeError::Validation(m) if m.contains("does not compact")),
        "{err}"
    );
    let info = rt.inspect(&id).await.unwrap().unwrap();
    assert!(info.model_override.is_none());
    assert_eq!(info.model.unwrap().model, "large");
    rt.shutdown().await;
}

#[tokio::test]
async fn models_and_efforts_the_agent_does_not_allow_are_refused() {
    let provider = scripted(vec![]);
    let rt = runtime_with(provider, agent(), None).await;
    let id = InstanceId::new("assistant", "alice");

    let err = rt
        .switch_model(&id, "scripted/plain", None)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, RuntimeError::Validation(m) if m.contains("does not allow model 'scripted/plain'")),
        "{err}"
    );
    let err = rt
        .switch_model(&id, "small", Some(ReasoningEffort::Medium))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, RuntimeError::Validation(m) if m.contains("does not support medium")),
        "{err}"
    );
    let status = rt.model_status(&id).await.unwrap();
    assert!(!status.overridden);
    let names: Vec<&str> = status.allowed.iter().map(|m| m.model.as_str()).collect();
    assert_eq!(names, ["large", "small"]);
    assert_eq!(
        status.allowed[1].reasoning_efforts,
        [ReasoningEffort::Low, ReasoningEffort::High]
    );
    assert!(status.allowed[1].priced);
    assert!(!status.allowed[0].priced);
    rt.shutdown().await;
}

#[tokio::test]
async fn an_effort_switch_reaches_the_request_and_keeps_the_model() {
    let provider = scripted(vec![say("one"), say("two")]);
    let rt = runtime_with(provider.clone(), agent(), None).await;
    let id = InstanceId::new("assistant", "alice");
    let session = rt.session("assistant", "alice");
    session.run("hello").await.unwrap();

    let switch: ModelSwitch = rt
        .set_reasoning_effort(&id, ReasoningEffort::High)
        .await
        .unwrap();
    assert_eq!(switch.current.model, "large");
    assert_eq!(switch.current.reasoning_effort, Some(ReasoningEffort::High));
    assert_eq!(switch.cold_prefix_tokens, Some(0));
    session.run("think harder").await.unwrap();
    let request = provider.seen_requests().last().cloned().unwrap();
    assert_eq!(request.reasoning_effort, Some(ReasoningEffort::High));
    assert_eq!(provider.open_session_count(), 1);
    rt.shutdown().await;
}

#[tokio::test]
async fn the_choice_survives_a_restart() {
    let path = temp_db();
    let id = InstanceId::new("assistant", "alice");
    {
        let provider = scripted(vec![say("one")]);
        let rt = runtime_with(provider, agent(), Some(&path)).await;
        rt.session("assistant", "alice").run("hello").await.unwrap();
        rt.switch_model(&id, "small", Some(ReasoningEffort::Low))
            .await
            .unwrap();
        rt.shutdown().await;
    }
    let provider = scripted(vec![say("after restart")]);
    let rt = runtime_with(provider.clone(), agent(), Some(&path)).await;
    let status = rt.model_status(&id).await.unwrap();
    assert!(status.overridden);
    assert_eq!(status.current.model, "small");
    let reply = rt
        .session("assistant", "alice")
        .run("are you back?")
        .await
        .unwrap();
    assert_eq!(reply.text, "after restart");
    assert_eq!(last_model(&provider), "small");
    assert_eq!(
        provider.seen_requests().last().unwrap().reasoning_effort,
        Some(ReasoningEffort::Low)
    );
    let context = rt.inspect(&id).await.unwrap().unwrap().context.unwrap();
    assert_eq!(context.context_window, 30_000);
    rt.shutdown().await;

    let narrowed = AgentDef::new("assistant")
        .model("scripted/large")
        .instructions("Help.");
    let provider = scripted(vec![say("on the definition")]);
    let rt = runtime_with(provider.clone(), narrowed, Some(&path)).await;
    rt.session("assistant", "alice")
        .run("and now?")
        .await
        .unwrap();
    assert_eq!(last_model(&provider), "large");
    assert!(!rt.model_status(&id).await.unwrap().overridden);
    rt.shutdown().await;
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn subagents_keep_their_own_model_unless_the_host_switches_them() {
    let parent = scripted(vec![
        say("first"),
        vec![
            ProviderEvent::ToolCallReady {
                index: 0,
                call_id: "c_spawn".into(),
                name: "spawn_subagent".into(),
                args: json!({"template_id": "helper", "brief": "look it up"}),
            },
            ProviderEvent::Completed {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage::default(),
            },
        ],
        say("delegated"),
    ]);
    let helper = Arc::new(ScriptedProvider::new(
        "ph",
        vec![say("helper done"), say("helper again")],
    ));
    let rt = BorrilRuntime::builder()
        .catalog(catalog())
        .provider(parent.clone())
        .provider(helper.clone())
        .agent(agent().subagents(["helper"]))
        .agent(
            AgentDef::new("helper")
                .model("ph/h1")
                .instructions("HELPER")
                .switchable_models(["ph/h2"]),
        )
        .build()
        .await
        .unwrap();
    rt.set_template_permission_mode("assistant", PermissionMode::AllowAll)
        .unwrap();
    let id = InstanceId::new("assistant", "alice");
    let session = rt.session("assistant", "alice");
    session.run("hello").await.unwrap();
    rt.switch_model(&id, "small", None).await.unwrap();
    let reply = session.run("ask the helper").await.unwrap();
    assert_eq!(reply.text, "delegated");
    assert_eq!(last_model(&parent), "small");
    let helper_models: Vec<String> = helper
        .seen_session_configs()
        .iter()
        .map(|c| c.model.clone())
        .collect();
    assert_eq!(helper_models, ["h1"]);

    let export = session.export().await.unwrap().unwrap();
    let sub = &export.subagents[0];
    let sub_id = InstanceId::new(&sub.record.template_id, &sub.record.subagent_id);
    assert_eq!(rt.model_status(&sub_id).await.unwrap().current.model, "h1");
    let switched = rt.switch_model(&sub_id, "h2", None).await.unwrap();
    assert!(switched.overridden);
    assert!(switched.context.is_some());
    assert!(switched.cold_prefix_tokens.is_some());
    assert_eq!(rt.model_status(&sub_id).await.unwrap().current.model, "h2");
    assert_eq!(rt.model_status(&id).await.unwrap().current.model, "small");
    session
        .resume_subagent(&sub.record.subagent_id, Some("once more".into()))
        .await
        .unwrap();
    let helper_models: Vec<String> = helper
        .seen_session_configs()
        .iter()
        .map(|c| c.model.clone())
        .collect();
    assert_eq!(helper_models.last().map(String::as_str), Some("h2"));
    assert_eq!(last_model(&parent), "small");
    rt.shutdown().await;
}

#[tokio::test]
async fn the_model_command_lists_switches_and_resets() {
    let provider = scripted(vec![say("one")]);
    let rt = runtime_with(provider.clone(), agent(), None).await;
    let id = InstanceId::new("assistant", "alice");
    rt.session("assistant", "alice").run("hello").await.unwrap();

    let listed = rt.invoke_command(&id, "model", json!({})).await.unwrap();
    assert_eq!(listed.result["current"]["model"], "large");
    assert_eq!(listed.result["allowed"].as_array().unwrap().len(), 2);

    let switched = rt
        .invoke_command(&id, "model", json!({"model": "small high"}))
        .await
        .unwrap();
    assert_eq!(switched.result["current"]["model"], "small");
    assert_eq!(switched.result["current"]["reasoning_effort"], "high");

    let effort = rt
        .invoke_command(&id, "effort", json!({"effort": "low"}))
        .await
        .unwrap();
    assert_eq!(effort.result["current"]["reasoning_effort"], "low");
    let bad = rt
        .invoke_command(&id, "effort", json!({"effort": "extreme"}))
        .await
        .unwrap_err();
    assert!(
        bad.to_string().contains("unknown reasoning effort"),
        "{bad}"
    );

    let reset = rt
        .invoke_command(&id, "model", json!({"model": "default"}))
        .await
        .unwrap();
    assert_eq!(reset.result["overridden"], false);
    rt.shutdown().await;
}

#[tokio::test]
async fn the_model_command_takes_an_allowed_name_with_spaces() {
    let named = ["scripted/Big Model", "scripted/Big Model high"];
    let rt = runtime_with(scripted(vec![]), agent().switchable_models(named), None).await;
    let id = InstanceId::new("assistant", "alice");
    for (typed, model, effort) in [
        ("scripted/Big Model", "Big Model", json!(null)),
        ("scripted/Big Model  low", "Big Model", json!("low")),
        ("scripted/Big Model high", "Big Model high", json!(null)),
        (
            " scripted/Big Model high low ",
            "Big Model high",
            json!("low"),
        ),
        ("small high", "small", json!("high")),
    ] {
        let switched = rt
            .invoke_command(&id, "model", json!({"model": typed}))
            .await
            .unwrap();
        let current = &switched.result["current"];
        assert_eq!(current["model"], model, "{typed}");
        assert_eq!(current["reasoning_effort"], effort, "{typed}");
    }
    let refused = rt
        .invoke_command(&id, "model", json!({"model": "scripted/Other Big Model"}))
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("takes a model"), "{refused}");
    rt.shutdown().await;
}

#[tokio::test]
async fn thousands_of_models_are_switchable_without_repeats() {
    let names = (0..30_000).map(|n| format!("scripted/model-{}", n % 20_000));
    let rt = runtime_with(scripted(vec![]), agent().switchable_models(names), None).await;
    let id = InstanceId::new("assistant", "alice");
    let status = rt.model_status(&id).await.unwrap();
    assert_eq!(status.allowed.len(), 20_002);
    assert_eq!(status.allowed[2].model, "model-0");
    let switched = rt
        .switch_model(&id, "scripted/model-19999", None)
        .await
        .unwrap();
    assert_eq!(switched.current.model, "model-19999");
    rt.shutdown().await;
}

async fn time_to_switch_among(models: usize) -> Duration {
    let names = (0..models).map(|n| format!("scripted/model-{n}"));
    let begun = std::time::Instant::now();
    let rt = runtime_with(scripted(vec![]), agent().switchable_models(names), None).await;
    let id = InstanceId::new("assistant", "alice");
    rt.model_status(&id).await.unwrap();
    rt.switch_model(&id, &format!("scripted/model-{}", models - 1), None)
        .await
        .unwrap();
    let took = begun.elapsed();
    rt.shutdown().await;
    took
}

#[tokio::test]
async fn switching_time_grows_no_faster_than_the_model_list() {
    let mut growth = Vec::new();
    for _ in 0..4 {
        let small = time_to_switch_among(4_000).await;
        let large = time_to_switch_among(16_000).await;
        growth.push(large.as_secs_f64() / small.as_secs_f64());
        if growth.last().is_some_and(|times| *times < 8.0) {
            return;
        }
    }
    panic!("four times the models took this many times as long: {growth:?}");
}

#[tokio::test]
async fn a_suspended_session_cannot_switch() {
    let provider = scripted(vec![vec![
        ProviderEvent::ToolCallReady {
            index: 0,
            call_id: "w1".into(),
            name: "write_note".into(),
            args: json!({"text": "milk"}),
        },
        ProviderEvent::Completed {
            stop_reason: StopReason::ToolUse,
            usage: TokenUsage::default(),
        },
    ]]);
    #[derive(serde::Deserialize, JsonSchema)]
    struct NoteArgs {
        /// The note.
        text: String,
    }
    let rt = BorrilRuntime::builder()
        .catalog(catalog())
        .provider(provider)
        .tool(
            tool_fn("write_note", |args: NoteArgs, _cx: ToolCx| async move {
                Ok::<_, ToolError>(args.text)
            })
            .description("Write a note.")
            .permission(borril_kernel::Permission::Ask),
        )
        .agent(agent().tools(["write_note"]))
        .build()
        .await
        .unwrap();
    let id = InstanceId::new("assistant", "alice");
    rt.session("assistant", "alice")
        .run("note milk")
        .await
        .unwrap();
    let err = rt.switch_model(&id, "small", None).await.unwrap_err();
    assert!(err.to_string().contains("suspended"), "{err}");
    rt.shutdown().await;
}

fn production_catalog() -> ModelCatalog {
    let catalog = ModelCatalog::with_builtin_defaults();
    catalog
        .merge_json_str(
            r#"{"providers": {"mock": {"api": "openai_chat", "base_url": "http://127.0.0.1:9",
                "models": {"demo-1": {"pricing": {"input": 1, "output": 5}},
                           "free-1": {}}}}}"#,
        )
        .unwrap();
    catalog
}

async fn production(agent: AgentDef, priced_in_code: bool) -> Result<BorrilRuntime, RuntimeError> {
    let mut builder = BorrilRuntime::builder()
        .profile(Profile::Production)
        .sqlite_file(temp_db())
        .catalog(production_catalog());
    if priced_in_code {
        builder = builder.pricing("free-1", pricing());
    }
    builder
        .provider(Arc::new(ScriptedProvider::new("mock", vec![])))
        .agent(agent)
        .build()
        .await
}

#[tokio::test]
async fn production_refuses_an_unpriced_switchable_model() {
    let refused = production(
        AgentDef::new("a")
            .model("mock/demo-1")
            .switchable_models(["mock/free-1"]),
        false,
    )
    .await;
    let message = match refused {
        Ok(_) => panic!("production accepted an unpriced switchable model"),
        Err(error) => error.to_string(),
    };
    assert!(
        message.contains("agent 'a' can be switched to 'mock/free-1', which has no price"),
        "{message}"
    );

    let unknown = production(
        AgentDef::new("a")
            .model("mock/demo-1")
            .switchable_models(["mock/ghost-1"]),
        false,
    )
    .await;
    let message = match unknown {
        Ok(_) => panic!("production accepted an unknown switchable model"),
        Err(error) => error.to_string(),
    };
    assert!(
        message.contains("uses model 'mock/ghost-1' for its switchable model"),
        "{message}"
    );

    let rt = production(
        AgentDef::new("a")
            .model("mock/demo-1")
            .switchable_models(["mock/free-1"]),
        true,
    )
    .await
    .expect("a price registered in code satisfies the check");
    rt.shutdown().await;
}

#[tokio::test]
async fn a_personal_agent_may_switch_to_every_priced_model_with_credentials() {
    let catalog = ModelCatalog::with_builtin_defaults();
    catalog
        .merge_json_str(
            r#"{"providers": {"scripted": {"api": "openai_chat", "base_url": "http://127.0.0.1:9",
                "models": {
                    "small": {"pricing": {"input": 1, "output": 2}},
                    "large": {"pricing": {"input": 3, "output": 6}},
                    "plain": {}
                }}}}"#,
        )
        .unwrap();
    let rt = BorrilRuntime::builder()
        .catalog(catalog)
        .provider(scripted(vec![]))
        .agent(AgentDef::personal("me").model("scripted/large"))
        .build()
        .await
        .unwrap();
    let status = rt
        .model_status(&InstanceId::new("me", "alice"))
        .await
        .unwrap();
    let allowed: Vec<String> = status
        .allowed
        .iter()
        .map(|m| format!("{}/{}", m.provider, m.model))
        .collect();
    assert_eq!(allowed, ["scripted/large", "scripted/small"]);
    rt.switch_model(&InstanceId::new("me", "alice"), "small", None)
        .await
        .unwrap();
    rt.shutdown().await;
}

async fn guarded_runtime(
    provider: Arc<ScriptedProvider>,
    threshold: borril_kernel::Limit<u64>,
) -> BorrilRuntime {
    BorrilRuntime::builder()
        .catalog(catalog())
        .pricing("small", pricing())
        .provider(provider)
        .limit(
            borril_runtime::LimitName::SwitchConfirmContextTokens,
            threshold,
        )
        .unwrap()
        .agent(agent())
        .build()
        .await
        .unwrap()
}

fn required(result: Result<ModelSwitch, RuntimeError>) -> ConfirmationRequired {
    match result {
        Err(RuntimeError::ConfirmationRequired(required)) => *required,
        other => panic!("expected a confirmation, got {other:?}"),
    }
}

#[tokio::test]
async fn a_switch_of_a_large_conversation_asks_first_and_a_confirmed_repeat_switches() {
    use borril_kernel::Limit;
    let provider = scripted(vec![say("one")]);
    let rt = guarded_runtime(provider, Limit::At(1)).await;
    let id = InstanceId::new("assistant", "alice");
    rt.session("assistant", "alice").run("hello").await.unwrap();

    let ask = required(rt.switch_model(&id, "small", None).await);
    assert_eq!(ask.confirm_option, borril_runtime::SWITCH_OPTION);
    ask.dialog.validate().unwrap();
    assert!(ask.dialog.body.contains("uncached"), "{}", ask.dialog.body);
    assert!(ask.dialog.body.contains("$"), "{}", ask.dialog.body);
    assert!(ask.dialog.body.contains("switch_confirm_context_tokens"));
    let status = rt.model_status(&id).await.unwrap();
    assert_eq!(status.current.model, "large", "nothing switched yet");

    let again = required(rt.switch_model(&id, "small", None).await);
    assert_eq!(again.dialog.id, ask.dialog.id, "the dialog id is stable");
    let typed = rt
        .session("assistant", "alice")
        .submit("/model small")
        .await;
    let Err(RuntimeError::ConfirmationRequired(typed)) = typed else {
        panic!("a typed /model asks too: {:?}", typed.err());
    };
    assert_eq!(typed.dialog.id, ask.dialog.id);

    let stale = Confirmation {
        dialog_id: "model_switch_0000000000000000".into(),
        option: borril_runtime::SWITCH_OPTION.into(),
    };
    required(rt.switch_model_confirmed(&id, "small", None, &stale).await);

    let keep = Confirmation {
        dialog_id: ask.dialog.id.clone(),
        option: borril_runtime::KEEP_OPTION.into(),
    };
    assert!(matches!(
        rt.switch_model_confirmed(&id, "small", None, &keep).await,
        Err(RuntimeError::Validation(_))
    ));

    let switch = rt
        .switch_model_confirmed(&id, "small", None, &Confirmation::accept(&ask))
        .await
        .unwrap();
    assert_eq!(switch.current.model, "small");

    let effort = rt
        .set_reasoning_effort(&id, ReasoningEffort::High)
        .await
        .unwrap();
    assert_eq!(effort.current.model, "small", "an effort change never asks");
    rt.switch_model(&id, "small", Some(ReasoningEffort::Low))
        .await
        .expect("re-selecting the same model never asks");

    let back = required(rt.reset_model(&id).await);
    assert_ne!(back.dialog.id, ask.dialog.id);
    rt.reset_model_confirmed(&id, &Confirmation::accept(&back))
        .await
        .unwrap();
    assert_eq!(rt.model_status(&id).await.unwrap().current.model, "large");
    rt.shutdown().await;
}

#[tokio::test]
async fn a_switch_below_the_threshold_or_with_no_limit_does_not_ask_and_zero_always_asks() {
    use borril_kernel::Limit;
    for threshold in [Limit::At(100_000), Limit::Unlimited] {
        let provider = scripted(vec![say("one")]);
        let rt = guarded_runtime(provider, threshold).await;
        let id = InstanceId::new("assistant", "alice");
        rt.session("assistant", "alice").run("hello").await.unwrap();
        rt.switch_model(&id, "small", None).await.unwrap();
        rt.reset_model(&id).await.unwrap();
        rt.shutdown().await;
    }
    let rt = guarded_runtime(scripted(vec![]), Limit::At(0)).await;
    let id = InstanceId::new("assistant", "fresh");
    required(rt.switch_model(&id, "small", None).await);
    rt.shutdown().await;
}

#[test]
fn the_switch_confirmation_defaults_to_100k_tokens_in_both_profiles() {
    use borril_kernel::Limit;
    use borril_runtime::{EffectiveLimits, LimitName};
    for profile in [Profile::Development, Profile::Production] {
        assert_eq!(
            EffectiveLimits::for_profile(profile).get(LimitName::SwitchConfirmContextTokens),
            Limit::At(100_000)
        );
    }
}

#[tokio::test]
async fn a_subagent_switched_by_its_own_id_asks_first_too() {
    let parent = scripted(vec![
        vec![
            ProviderEvent::ToolCallReady {
                index: 0,
                call_id: "c_spawn".into(),
                name: "spawn_subagent".into(),
                args: json!({"template_id": "helper", "brief": "look it up"}),
            },
            ProviderEvent::Completed {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage::default(),
            },
        ],
        say("delegated"),
    ]);
    let helper = Arc::new(ScriptedProvider::new(
        "ph",
        vec![vec![
            ProviderEvent::TextDelta("helper done".into()),
            ProviderEvent::Completed {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage {
                    input_tokens: 900,
                    output_tokens: 5,
                    ..TokenUsage::default()
                },
            },
        ]],
    ));
    let rt = BorrilRuntime::builder()
        .catalog(catalog())
        .provider(parent.clone())
        .provider(helper.clone())
        .limit(
            borril_runtime::LimitName::SwitchConfirmContextTokens,
            borril_kernel::Limit::At(1),
        )
        .unwrap()
        .agent(agent().subagents(["helper"]))
        .agent(
            AgentDef::new("helper")
                .model("ph/h1")
                .instructions("HELPER")
                .switchable_models(["ph/h2"]),
        )
        .build()
        .await
        .unwrap();
    rt.set_template_permission_mode("assistant", PermissionMode::AllowAll)
        .unwrap();
    let session = rt.session("assistant", "alice");
    session.run("ask the helper").await.unwrap();
    let export = session.export().await.unwrap().unwrap();
    let sub = &export.subagents[0];
    let sub_id = InstanceId::new(&sub.record.template_id, &sub.record.subagent_id);

    let ask = required(rt.switch_model(&sub_id, "h2", None).await);
    assert!(ask.dialog.body.contains("uncached"), "{}", ask.dialog.body);
    assert_eq!(rt.model_status(&sub_id).await.unwrap().current.model, "h1");
    let switched = rt
        .switch_model_confirmed(&sub_id, "h2", None, &Confirmation::accept(&ask))
        .await
        .unwrap();
    assert_eq!(switched.current.model, "h2");
    required(rt.reset_model(&sub_id).await);
    rt.shutdown().await;
}
