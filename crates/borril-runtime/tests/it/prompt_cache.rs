use borril_kernel::{
    BudgetPolicy, InstanceId, ModelRef, ProjectedBlock, ProjectedRequest, StopReason, TemplateSpec,
    TokenUsage, TurnOutcome,
};
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::prelude::*;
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

struct Setup {
    rt: BorrilRuntime,
    primary: Arc<ScriptedProvider>,
    utility: Arc<ScriptedProvider>,
    id: InstanceId,
}

impl Setup {
    async fn new(template: TemplateSpec, primary: ScriptedProvider) -> Self {
        let rt = BorrilRuntime::new(
            Arc::new(SqliteStore::open_in_memory().unwrap()),
            Default::default(),
        );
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
    let mut agent = template();
    agent.model_policy.fallback = Some(model("backup", "small"));
    agent.budget_policy.max_model_retries = 0;
    let s = Setup::new(
        agent,
        ScriptedProvider::new(
            "primary",
            vec![
                long_answer(),
                vec![ProviderEvent::Error(
                    borril_providers::ProviderError::Overloaded {
                        retry_after_ms: None,
                        detail: "busy".into(),
                    },
                )],
            ],
        ),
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
