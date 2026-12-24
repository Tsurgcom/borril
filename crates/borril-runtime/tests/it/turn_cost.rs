use borril_kernel::{HostEvent, InstanceId, StopReason, TokenUsage, TurnCost, TurnOutcome};
use borril_providers::{
    LongPromptPricing, ModelPricing, ProviderError, ProviderEvent, ScriptedProvider,
};
use borril_runtime::prelude::*;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

#[derive(Deserialize, JsonSchema)]
struct NoArgs {}

fn stepped_pricing() -> ModelPricing {
    ModelPricing {
        input_per_mtok_usd: 1.0,
        cached_read_per_mtok_usd: 0.1,
        cache_write_per_mtok_usd: 1.25,
        output_per_mtok_usd: 5.0,
        long_prompt: Some(LongPromptPricing {
            above_input_tokens: 100_000,
            input_per_mtok_usd: 5.0,
            cached_read_per_mtok_usd: 0.5,
            cache_write_per_mtok_usd: 6.25,
            cache_write_1h_per_mtok_usd: None,
            output_per_mtok_usd: 25.0,
        }),
        ..ModelPricing::FREE
    }
}

fn flat_pricing(input_per_mtok_usd: f64) -> ModelPricing {
    ModelPricing {
        input_per_mtok_usd,
        ..ModelPricing::FREE
    }
}

fn input(input_tokens: u32) -> TokenUsage {
    TokenUsage {
        input_tokens,
        ..Default::default()
    }
}

fn call(call_id: &str, name: &str, args: Value, usage: TokenUsage) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::ToolCallReady {
            index: 0,
            call_id: call_id.into(),
            name: name.into(),
            args,
        },
        ProviderEvent::Completed {
            stop_reason: StopReason::ToolUse,
            usage,
        },
    ]
}

fn answer(text: &str, usage: TokenUsage) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::TextDelta(text.into()),
        ProviderEvent::Completed {
            stop_reason: StopReason::EndTurn,
            usage,
        },
    ]
}

fn look() -> impl Tool {
    tool_fn("look", |_: NoArgs, _cx: ToolCx| async move {
        Ok::<_, ToolError>("seen".to_string())
    })
    .description("Look.")
}

fn write_note() -> impl Tool {
    tool_fn("write_note", |_: NoArgs, _cx: ToolCx| async move {
        Ok::<_, ToolError>("written".to_string())
    })
    .description("Write a note.")
    .mutating()
    .permission(borril_kernel::Permission::Ask)
}

async fn stored_cost(rt: &BorrilRuntime, id: &InstanceId, turn_id: &str) -> Option<TurnCost> {
    rt.events_since(id, 0, 1_000)
        .await
        .unwrap()
        .into_iter()
        .find_map(|record| match record.event {
            HostEvent::TurnFinished {
                turn_id: finished,
                cost,
                ..
            } if finished == turn_id => Some(cost),
            _ => None,
        })
        .expect("the turn's ending is stored")
}

async fn traced(rt: &BorrilRuntime, root_turn_id: &str) -> u64 {
    let total: i64 = rt
        .query_traces(&borril_runtime::store::TraceQuery {
            root_turn_id: Some(root_turn_id.into()),
            limit: 1_000,
            ..Default::default()
        })
        .await
        .unwrap()
        .iter()
        .map(|t| t.cost_microdollars)
        .sum();
    u64::try_from(total).unwrap()
}

fn microdollars(usd: f64) -> u64 {
    (usd * 1e6).round() as u64
}

#[tokio::test]
async fn each_call_of_a_turn_is_priced_by_its_own_prompt() {
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            call("c1", "look", json!({}), input(60_000)),
            call(
                "c2",
                "look",
                json!({}),
                TokenUsage {
                    input_tokens: 60_000,
                    cache_write_tokens: 50_000,
                    output_tokens: 1_000,
                    ..Default::default()
                },
            ),
            answer(
                "done",
                TokenUsage {
                    input_tokens: 120_000,
                    cached_read_tokens: 100_000,
                    output_tokens: 1_000,
                    ..Default::default()
                },
            ),
        ],
    ));
    let rt = BorrilRuntime::builder()
        .provider(provider)
        .agent(
            AgentDef::new("assistant")
                .model("mock/demo-1")
                .with_tool(look()),
        )
        .build()
        .await
        .unwrap();
    rt.register_pricing("demo-1", stepped_pricing());

    let result = rt.session("assistant", "a").run("go").await.unwrap();
    let first = 60_000;
    let second = 10_000 + 62_500 + 5_000;
    let third = 100_000 + 50_000 + 25_000;
    assert_eq!(microdollars(result.cost), first + second + third);

    let id = InstanceId::new("assistant", "a");
    let cost = stored_cost(&rt, &id, &result.turn_id).await.unwrap();
    assert_eq!(
        cost,
        TurnCost {
            total_microdollars: first + second + third,
            input_nanodollars: 170_000_000,
            cached_read_nanodollars: 50_000_000,
            cache_write_nanodollars: 62_500_000,
            output_nanodollars: 30_000_000,
            cache_savings_nanodollars: cost.cache_savings_nanodollars,
            ..TurnCost::default()
        }
    );
    assert!(cost.cache_savings_nanodollars > 0);

    let next = rt.session("assistant", "a").send("again").await.unwrap();
    let next_id = next.turn_id().to_string();
    let _ = next.collect_result().await;
    let next = stored_cost(&rt, &id, &next_id).await.unwrap();
    assert!(
        next.total_microdollars < first,
        "the next turn starts from nothing: {next:?}"
    );
    rt.shutdown().await;
}

#[tokio::test]
async fn a_call_to_the_fallback_model_costs_what_the_fallback_charges() {
    let primary = Arc::new(ScriptedProvider::new(
        "main",
        vec![
            call("c1", "look", json!({}), input(1_000)),
            vec![ProviderEvent::Error(ProviderError::TransientNetwork {
                detail: "overloaded".into(),
            })],
        ],
    ));
    let fallback = Arc::new(ScriptedProvider::new(
        "spare",
        vec![answer("done", input(1_000))],
    ));
    let rt = BorrilRuntime::builder()
        .provider(primary)
        .provider(fallback)
        .agent(
            AgentDef::new("assistant")
                .model("main/demo-1")
                .fallback_model("spare/demo-2")
                .budget_policy(borril_kernel::BudgetPolicy {
                    max_model_retries: 0,
                    ..Default::default()
                })
                .with_tool(look()),
        )
        .build()
        .await
        .unwrap();
    rt.register_pricing("demo-1", flat_pricing(1.0));
    rt.register_pricing("demo-2", flat_pricing(20.0));

    let result = rt.session("assistant", "a").run("go").await.unwrap();
    assert_eq!(result.text, "done");
    let id = InstanceId::new("assistant", "a");
    let cost = stored_cost(&rt, &id, &result.turn_id).await.unwrap();
    assert_eq!(cost.total_microdollars, 1_000 + 20_000);
    assert!(cost.pricing_known);
    assert_eq!(
        cost.total_microdollars,
        traced(&rt, &result.turn_id).await,
        "a turn costs what its traces add up to"
    );
    rt.shutdown().await;
}

#[tokio::test]
async fn a_call_without_a_known_price_is_said_to_be_missing() {
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![answer("done", input(1_000))],
    ));
    let rt = BorrilRuntime::builder()
        .provider(provider)
        .agent(AgentDef::new("assistant").model("mock/unheard-of"))
        .build()
        .await
        .unwrap();
    let result = rt.session("assistant", "a").run("go").await.unwrap();
    let id = InstanceId::new("assistant", "a");
    let cost = stored_cost(&rt, &id, &result.turn_id).await.unwrap();
    assert_eq!(cost.total_microdollars, 0);
    assert!(!cost.pricing_known);
    rt.shutdown().await;
}

#[tokio::test]
async fn a_turn_costs_what_its_subagents_and_the_judge_cost_and_a_subagent_only_its_own() {
    let primary = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            call(
                "c_spawn",
                "spawn_subagent",
                json!({"template_id": "helper", "brief": "save a note"}),
                input(1_000),
            ),
            call("c_fetch", "fetch_page", json!({}), input(2_000)),
            call("c_write", "store_page", json!({}), input(3_000)),
            answer("helper wrote", input(4_000)),
            answer("boss done", input(5_000)),
        ],
    ));
    let judge = Arc::new(
        ScriptedProvider::new("judge", vec![])
            .with_judge_scripts(vec![answer("APPROVE it was asked for", input(700))]),
    );
    let rt = BorrilRuntime::builder()
        .provider(primary)
        .provider(judge.clone())
        .tool(
            tool_fn("fetch_page", |_: NoArgs, _cx: ToolCx| async move {
                Ok::<_, ToolError>("a page".to_string())
            })
            .description("Fetch the page.")
            .untrusted(),
        )
        .tool(
            tool_fn("store_page", |_: NoArgs, _cx: ToolCx| async move {
                Ok::<_, ToolError>("stored".to_string())
            })
            .description("Store the page.")
            .mutating(),
        )
        .agent(
            AgentDef::new("boss")
                .model("mock/demo-1")
                .subagents(["helper"]),
        )
        .agent(
            AgentDef::new("helper")
                .model("mock/demo-1")
                .utility_model("judge/mini-1")
                .tools(["fetch_page", "store_page"]),
        )
        .build()
        .await
        .unwrap();
    rt.register_pricing("demo-1", flat_pricing(1.0));
    rt.register_pricing("mini-1", flat_pricing(1.0));
    rt.set_template_permission_mode("boss", borril_kernel::PermissionMode::AllowAll)
        .unwrap();

    let result = rt.session("boss", "a").run("go").await.unwrap();
    assert_eq!(result.text, "boss done");
    assert_eq!(judge.seen_judge_requests().len(), 1);
    let boss = InstanceId::new("boss", "a");
    let cost = stored_cost(&rt, &boss, &result.turn_id).await.unwrap();
    assert_eq!(cost.total_microdollars, 15_700);
    assert_eq!(microdollars(result.cost), 15_700);
    assert_eq!(traced(&rt, &result.turn_id).await, 15_700);

    let helper = rt
        .query_traces(&borril_runtime::store::TraceQuery {
            root_turn_id: Some(result.turn_id.clone()),
            limit: 1_000,
            ..Default::default()
        })
        .await
        .unwrap()
        .into_iter()
        .find(|t| t.instance_id.starts_with("helper:"))
        .expect("the helper ran");
    let (template_id, key) = helper.instance_id.split_once(':').unwrap();
    let own = stored_cost(&rt, &InstanceId::new(template_id, key), &helper.turn_id)
        .await
        .unwrap();
    assert_eq!(own.total_microdollars, 2_000 + 3_000 + 700 + 4_000);
    rt.shutdown().await;
}

async fn waiting_for_approval(
    path: &std::path::Path,
    script: Vec<Vec<ProviderEvent>>,
) -> BorrilRuntime {
    let rt = BorrilRuntime::builder()
        .sqlite_file(path)
        .provider(Arc::new(ScriptedProvider::new("mock", script)))
        .agent(
            AgentDef::new("assistant")
                .model("mock/demo-1")
                .with_tool(write_note()),
        )
        .build()
        .await
        .unwrap();
    rt.register_pricing("demo-1", flat_pricing(1.0));
    rt
}

#[tokio::test]
async fn a_turn_that_waited_for_an_approval_keeps_the_cost_of_both_halves() {
    let path =
        std::env::temp_dir().join(format!("borril_cost_{}.db", uuid::Uuid::new_v4().simple()));
    let rt = waiting_for_approval(
        &path,
        vec![call("w1", "write_note", json!({}), input(3_000))],
    )
    .await;
    let waiting = rt.session("assistant", "a").run("go").await.unwrap();
    let TurnOutcome::Suspended { interaction, .. } = waiting.outcome else {
        panic!("expected an approval request, got {:?}", waiting.outcome);
    };
    assert_eq!(microdollars(waiting.cost), 3_000);
    rt.shutdown().await;
    drop(rt);

    let rt = waiting_for_approval(&path, vec![answer("noted", input(4_000))]).await;
    let resumed = rt
        .session("assistant", "a")
        .approve(interaction.interaction_id)
        .await
        .unwrap()
        .collect_result()
        .await
        .unwrap();
    assert_eq!(resumed.text, "noted");
    assert_eq!(microdollars(resumed.cost), 7_000);
    let id = InstanceId::new("assistant", "a");
    let cost = stored_cost(&rt, &id, &resumed.turn_id).await.unwrap();
    assert_eq!(cost.total_microdollars, 7_000);
    assert_eq!(cost.input_nanodollars, 7_000_000, "{cost:?}");
    rt.shutdown().await;
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn a_review_after_a_turn_costs_the_next_turn_nothing() {
    let review = r#"{"memories": [{"category": "preference", "content": "Likes window seats"}]}"#;
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            call("f1", "fetch_page", json!({}), input(1_000)),
            answer("read", input(1_000)),
            answer(review, input(1_000)),
            answer("second", input(2_000)),
            answer(r#"{"memories": []}"#, input(1_000)),
        ],
    ));
    let judge = Arc::new(
        ScriptedProvider::new("judge", vec![])
            .with_judge_scripts(vec![answer("APPROVE fine", input(700))]),
    );
    let rt = BorrilRuntime::builder()
        .provider(provider)
        .provider(judge)
        .agent(
            AgentDef::new("assistant")
                .model("mock/demo-1")
                .utility_model("judge/mini-1")
                .background_review(true)
                .with_tool(
                    tool_fn("fetch_page", |_: NoArgs, _cx: ToolCx| async move {
                        Ok::<_, ToolError>("a page".to_string())
                    })
                    .description("Fetch the page.")
                    .untrusted(),
                ),
        )
        .build()
        .await
        .unwrap();
    rt.register_pricing("demo-1", flat_pricing(1.0));
    rt.register_pricing("mini-1", flat_pricing(1.0));
    rt.set_template_permission_mode("assistant", borril_kernel::PermissionMode::Auto)
        .unwrap();
    let session = rt.session("assistant", "a");
    let first = session.run("read the page").await.unwrap();
    assert_eq!(microdollars(first.cost), 2_000);
    let mut judged = false;
    for _ in 0..500 {
        judged = rt
            .query_traces(&borril_runtime::store::TraceQuery {
                event_type: Some("judge_call".into()),
                ..Default::default()
            })
            .await
            .unwrap()
            .iter()
            .any(|t| t.cost_microdollars == 700);
        if judged {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(judged, "the review's judge call is traced");
    let second = session.run("and now?").await.unwrap();
    assert_eq!(second.text, "second");
    assert_eq!(microdollars(second.cost), 2_000);
    rt.shutdown().await;
}
