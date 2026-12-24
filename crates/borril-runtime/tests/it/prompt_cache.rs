use borril_kernel::{
    BudgetPolicy, InstanceId, ModelRef, PermissionMode, ProjectedBlock, ProjectedRequest,
    StopReason, TemplateSpec, TokenUsage, TurnOutcome,
};
use borril_providers::{ProviderError, ProviderEvent, ScriptedProvider};
use borril_runtime::prelude::*;
use borril_runtime::time::now_epoch_ms;
use borril_runtime::{CompactionStatus, SqliteStore};
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

const SUMMARY: &str = "The user wants pendulum facts.";

fn say(text: &str) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::TextDelta(text.into()),
        ProviderEvent::Completed {
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage {
                input_tokens: 100,
                output_tokens: 20,
                ..Default::default()
            },
        },
    ]
}

fn long_answer() -> Vec<ProviderEvent> {
    say(&"A pendulum swings under gravity. ".repeat(60))
}

fn overloaded() -> Vec<ProviderEvent> {
    vec![ProviderEvent::Error(ProviderError::Overloaded {
        retry_after_ms: None,
        detail: "busy".into(),
    })]
}

fn model(provider: &str, model: &str) -> ModelRef {
    ModelRef {
        provider: provider.into(),
        model: model.into(),
        reasoning_effort: None,
    }
}

fn template() -> TemplateSpec {
    let mut template = AgentDef::new("tutor")
        .model("primary/main")
        .instructions("Teach.")
        .into_template_spec(&HashMap::new(), None)
        .unwrap();
    template.model_policy.utility = Some(model("utility", "mini"));
    template.budget_policy = BudgetPolicy {
        max_context_tokens: 20_000,
        compact_reserve_tokens: 100,
        compact_keep_recent_tokens: 10,
        compact_ahead_percent: 0,
        idle_evict_ms: 60,
        idle_compaction_min_tokens: Some(50),
        ..BudgetPolicy::default()
    };
    template
}

fn with_fallback() -> TemplateSpec {
    let mut template = template();
    template.model_policy.fallback = Some(model("backup", "small"));
    template.budget_policy.max_model_retries = 0;
    template
}

#[derive(serde::Deserialize, JsonSchema)]
struct NoArgs {}

struct Setup {
    rt: BorrilRuntime,
    primary: Arc<ScriptedProvider>,
    utility: Arc<ScriptedProvider>,
    id: InstanceId,
}

impl Setup {
    async fn new(template: TemplateSpec, primary: ScriptedProvider) -> Self {
        Self::on(SqliteStore::open_in_memory().unwrap(), template, primary).await
    }

    async fn on(store: SqliteStore, template: TemplateSpec, primary: ScriptedProvider) -> Self {
        let rt = BorrilRuntime::new(Arc::new(store), Default::default());
        let primary = Arc::new(primary);
        let utility = Arc::new(ScriptedProvider::new("utility", vec![say(SUMMARY)]));
        rt.register_provider(primary.clone()).await;
        rt.register_provider(utility.clone()).await;
        rt.register_template(template).await.unwrap();
        Self {
            rt,
            primary,
            utility,
            id: InstanceId::new("tutor", "u1"),
        }
    }

    async fn ask(&self, message: &str) -> TurnOutcome {
        self.rt
            .session("tutor", "u1")
            .run(message)
            .await
            .unwrap()
            .outcome
    }

    async fn idle_summary_due_at(&self) -> u64 {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let info = self.rt.inspect(&self.id).await.unwrap().unwrap();
            if let Some(due) = info.idle_compaction_due_at_ms {
                return due;
            }
            assert!(Instant::now() < deadline, "never armed");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn pause_until(&self, at_ms: u64) {
        self.hibernated().await;
        let pause = at_ms.saturating_sub(now_epoch_ms());
        self.rt.advance_cache_clock(Duration::from_millis(pause));
    }

    async fn compact(&self) {
        let report = self.rt.compact(&self.id, None).await.unwrap();
        assert_eq!(report.status, CompactionStatus::Compacted, "{report:?}");
    }

    async fn hibernated(&self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.rt.is_resident(&self.id).await {
            assert!(Instant::now() < deadline, "never hibernated");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

fn asks_for_a_summary(request: &ProjectedRequest) -> bool {
    request.layer3_messages.last().is_some_and(|m| {
        m.blocks.iter().any(
            |b| matches!(b, ProjectedBlock::Text { text } if text.starts_with("Context checkpoint")),
        )
    })
}

fn resent_history(provider: &ScriptedProvider) -> bool {
    provider.seen_requests().iter().any(asks_for_a_summary)
}

#[tokio::test]
async fn a_summary_extends_the_request_the_provider_cached() {
    let s = Setup::new(
        template(),
        ScriptedProvider::new("primary", vec![long_answer(), say("Yes."), say(SUMMARY)]),
    )
    .await;
    s.ask("Explain pendulums").await;
    s.ask("Is that all?").await;
    s.compact().await;
    assert!(resent_history(&s.primary));
    assert!(s.utility.seen_requests().is_empty());
}

#[tokio::test]
async fn an_agent_with_typed_output_is_summarized_from_a_transcript_and_never_while_idle() {
    let mut typed = template();
    typed.ports[0].output_schema = Some(json!({
        "type": "object",
        "properties": {"answer": {"type": "string"}},
        "required": ["answer"],
        "additionalProperties": false
    }));
    let long = json!({"answer": "A pendulum swings. ".repeat(100)}).to_string();
    let s = Setup::new(
        typed,
        ScriptedProvider::new("primary", vec![say(&long), say(r#"{"answer": "Yes."}"#)]),
    )
    .await;
    s.ask("Explain pendulums").await;
    s.ask("Is that all?").await;
    s.hibernated().await;
    let info = s.rt.inspect(&s.id).await.unwrap().unwrap();
    assert_eq!(info.idle_compaction_due_at_ms, None);

    s.compact().await;
    assert!(!resent_history(&s.primary));
    assert_eq!(s.utility.seen_requests().len(), 1);
}

#[tokio::test]
async fn a_fallback_that_never_saw_the_conversation_is_not_sent_all_of_it_for_a_summary() {
    let agent = with_fallback();
    let s = Setup::new(
        agent,
        ScriptedProvider::new("primary", vec![long_answer(), overloaded()]),
    )
    .await;
    let backup = Arc::new(
        ScriptedProvider::new("backup", vec![say("Yes.")]).with_context_window("small", 1_000),
    );
    s.rt.register_provider(backup.clone()).await;
    s.ask("Explain pendulums").await;
    let outcome = s.ask("Is that all?").await;
    assert!(
        matches!(outcome, TurnOutcome::Completed { .. }),
        "{outcome:?}"
    );
    assert!(!resent_history(&backup));
    assert_eq!(s.utility.seen_requests().len(), 1);
}

#[tokio::test]
async fn a_model_switched_to_before_a_restart_is_not_taken_for_the_one_that_cached() {
    let mut agent = template();
    agent.model_policy.switchable = vec![model("primary", "other")];
    let s = Setup::new(
        agent,
        ScriptedProvider::new("primary", vec![long_answer(), say("Yes.")]),
    )
    .await;
    s.ask("Explain pendulums").await;
    s.ask("Is that all?").await;
    s.rt.switch_model(&s.id, "primary/other", None)
        .await
        .unwrap();
    let info = s.rt.inspect(&s.id).await.unwrap().unwrap();
    assert_eq!(info.prompt_cache_expires_at_ms, None);
    s.hibernated().await;
    s.compact().await;
    assert!(!resent_history(&s.primary));
    assert_eq!(s.utility.seen_requests().len(), 1);
}

#[tokio::test]
async fn an_idle_summary_after_a_failover_is_written_by_the_fallback_that_cached() {
    let s = Setup::new(
        with_fallback(),
        ScriptedProvider::new(
            "primary",
            vec![
                say(&"A pendulum swings under gravity. ".repeat(400)),
                overloaded(),
            ],
        ),
    )
    .await;
    let backup = Arc::new(ScriptedProvider::new(
        "backup",
        vec![say("Yes."), say(SUMMARY)],
    ));
    s.rt.register_provider(backup.clone()).await;
    s.ask("Explain pendulums").await;
    s.ask("Is that all?").await;
    let due = s.idle_summary_due_at().await;
    s.pause_until(due).await;
    assert_eq!(s.rt.sweep_idle_compactions_at(due).await, 1);
    s.hibernated().await;
    assert!(resent_history(&backup));
    assert!(!resent_history(&s.primary));
    assert!(s.utility.seen_requests().is_empty());
}

#[tokio::test]
async fn an_idle_summary_is_skipped_when_the_agent_got_another_model_while_it_was_away() {
    let path = std::env::temp_dir().join(format!("borril-cache-{}.db", uuid::Uuid::new_v4()));
    let primary = || ScriptedProvider::new("primary", vec![long_answer(), say("Yes.")]);
    let before = Setup::on(
        SqliteStore::open_file(&path).unwrap(),
        template(),
        primary(),
    )
    .await;
    before.ask("Explain pendulums").await;
    before.ask("Is that all?").await;
    let due = before.idle_summary_due_at().await;
    before.rt.shutdown().await;

    let mut changed = template();
    changed.model_policy.primary = model("primary", "other");
    let after = Setup::on(SqliteStore::open_file(&path).unwrap(), changed, primary()).await;
    after.pause_until(due).await;
    assert_eq!(after.rt.sweep_idle_compactions_at(due).await, 1);
    after.hibernated().await;
    assert!(after.primary.seen_requests().is_empty());
    assert!(after.utility.seen_requests().is_empty());
    after.rt.shutdown().await;
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn a_turn_approved_after_a_long_pause_is_compacted_for_its_small_fallback() {
    let primary = Arc::new(ScriptedProvider::new(
        "primary",
        vec![
            say(&"A pendulum swings under gravity. ".repeat(400)),
            overloaded(),
        ],
    ));
    let utility = Arc::new(ScriptedProvider::new("utility", vec![say(SUMMARY)]));
    let backup = Arc::new(
        ScriptedProvider::new(
            "backup",
            vec![
                vec![
                    ProviderEvent::ToolCallReady {
                        index: 0,
                        call_id: "c1".into(),
                        name: "read_logs".into(),
                        args: json!({}),
                    },
                    ProviderEvent::Completed {
                        stop_reason: StopReason::ToolUse,
                        usage: TokenUsage {
                            input_tokens: 4_200,
                            output_tokens: 20,
                            ..Default::default()
                        },
                    },
                ],
                say("All quiet."),
            ],
        )
        .with_context_window("small", 5_000),
    );
    let rt = BorrilRuntime::builder()
        .provider(primary.clone())
        .provider(utility.clone())
        .provider(backup.clone())
        .tool(
            tool_fn("read_logs", |_: NoArgs, _cx: ToolCx| async move {
                Ok::<_, ToolError>("all quiet; ".repeat(400))
            })
            .description("Read the logs.")
            .permission(borril_kernel::Permission::Ask),
        )
        .agent(
            AgentDef::new("tutor")
                .model("primary/main")
                .utility_model("utility/mini")
                .fallback_model("backup/small")
                .tools(["read_logs"])
                .budget_policy(BudgetPolicy {
                    max_model_retries: 0,
                    idle_compaction_min_tokens: None,
                    ..template().budget_policy
                }),
        )
        .build()
        .await
        .unwrap();
    rt.set_template_permission_mode("tutor", PermissionMode::Ask)
        .unwrap();
    let s = Setup {
        rt,
        primary,
        utility,
        id: InstanceId::new("tutor", "u1"),
    };
    s.ask("Explain pendulums").await;
    let TurnOutcome::Suspended { interaction, .. } = s.ask("Anything in the logs?").await else {
        panic!("expected an approval request");
    };
    assert_eq!(backup.seen_requests().len(), 1);
    s.pause_until(now_epoch_ms() + 600_000).await;
    let resumed =
        s.rt.session("tutor", "u1")
            .approve(interaction.interaction_id)
            .await
            .unwrap()
            .collect_result()
            .await
            .unwrap();
    assert_eq!(resumed.text, "All quiet.");
    assert!(!resent_history(&backup));
    assert!(!resent_history(&s.primary));
    assert_eq!(s.utility.seen_requests().len(), 1);
}
