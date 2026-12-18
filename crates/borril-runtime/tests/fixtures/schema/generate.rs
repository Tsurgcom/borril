use borril_kernel::{Permission, StopReason, TokenUsage, TurnOutcome};
use borril_providers::{ModelPricing, ProviderEvent, ScriptedProvider};
use borril_runtime::prelude::*;
use borril_runtime::{BorrilStore, PostgresOptions, PostgresStore};
use serde::Deserialize;
use std::sync::Arc;
use std::time::Duration;

#[derive(Deserialize, JsonSchema)]
struct NoteArgs {
    /// The note.
    text: String,
}

#[derive(Deserialize, JsonSchema)]
struct NoArgs {}

fn usage(n: u32) -> TokenUsage {
    TokenUsage {
        input_tokens: n,
        output_tokens: n / 10,
        ..Default::default()
    }
}

fn say(text: &str) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::TextDelta(text.into()),
        ProviderEvent::Completed {
            stop_reason: StopReason::EndTurn,
            usage: usage(1_000),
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
            usage: usage(2_000),
        },
    ]
}

fn pricing() -> ModelPricing {
    ModelPricing {
        input_per_mtok_usd: 3.0,
        cached_read_per_mtok_usd: 0.3,
        cache_write_per_mtok_usd: 3.75,
        output_per_mtok_usd: 15.0,
        reasoning_per_mtok_usd: None,
    }
}

async fn runtime(
    store: Arc<dyn BorrilStore>,
    pa: Vec<Vec<ProviderEvent>>,
    ph: Vec<Vec<ProviderEvent>>,
    pb: Vec<Vec<ProviderEvent>>,
) -> BorrilRuntime {
    let rt = BorrilRuntime::builder()
        .store(store)
        .lease_duration(Duration::from_secs(1))
        .provider(Arc::new(ScriptedProvider::new("pa", pa)))
        .provider(Arc::new(ScriptedProvider::new("ph", ph)))
        .provider(Arc::new(ScriptedProvider::new("pb", pb)))
        .tool(
            tool_fn("write_note", |args: NoteArgs, _cx: ToolCx| async move {
                Ok::<_, ToolError>(format!("wrote {}", args.text))
            })
            .description("Write a note.")
            .permission(Permission::Ask),
        )
        .tool(
            tool_fn("pause", |_: NoArgs, _cx: ToolCx| async move {
                std::future::pending::<()>().await;
                Ok::<_, ToolError>("never".to_string())
            })
            .description("Wait."),
        )
        .agent(
            AgentDef::new("assistant")
                .model("pa/m1")
                .instructions("ASSISTANT")
                .budget_policy(borril_kernel::BudgetPolicy {
                    compact_keep_recent_tokens: 50,
                    compact_ahead_percent: 0,
                    max_steps_per_turn: borril_kernel::Limit::At(20),
                    ..borril_kernel::BudgetPolicy::default()
                })
                .tools(["write_note"])
                .subagents(["helper"]),
        )
        .agent(AgentDef::new("helper").model("ph/m1").instructions("HELPER"))
        .agent(
            AgentDef::new("busy")
                .model("pb/m1")
                .instructions("BUSY")
                .tools(["pause"]),
        )
        .build()
        .await
        .unwrap();
    rt.register_pricing("m1", pricing());
    rt
}

async fn open(target: &str) -> Arc<dyn BorrilStore> {
    if let Some(rest) = target.strip_prefix("pg:") {
        let (url, schema) = rest.rsplit_once('#').unwrap();
        Arc::new(
            PostgresStore::connect_with_options(
                url,
                PostgresOptions {
                    schema: Some(schema.into()),
                    max_connections: 4,
                    ..PostgresOptions::default()
                },
            )
            .await
            .unwrap(),
        )
    } else {
        Arc::new(borril_runtime::SqliteStore::open_file(target).unwrap())
    }
}

async fn settled(store: &Arc<dyn BorrilStore>) {
    tokio::time::sleep(Duration::from_millis(300)).await;
    let _ = store;
}

fn main() {
    let target = std::env::args().nth(1).expect("PATH, pg:URL#schema or --policies");
    if target == "--policies" {
        let capped = borril_kernel::BudgetPolicy {
            max_steps_per_turn: borril_kernel::Limit::At(20),
            ..borril_kernel::BudgetPolicy::default()
        };
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "default": borril_kernel::BudgetPolicy::default(),
                "capped": capped,
            }))
            .unwrap()
        );
        return;
    }
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let store = open(&target).await;
        let big_a = "alpha ".repeat(300);
        let big_b = "beta ".repeat(300);
        let rt = runtime(
            store.clone(),
            vec![
                say("first"),
                say("second"),
                say("SUMMARY: alice talked about alpha and beta."),
                call(
                    "c_spawn",
                    "spawn_subagent",
                    json!({"template_id": "helper", "brief": "look it up"}),
                ),
                say("delegated"),
                call("w1", "write_note", json!({"text": "remember the milk"})),
                say("bob one"),
                say("bob two"),
            ],
            vec![say("helper done")],
            vec![],
        )
        .await;
        let alice = rt.session("assistant", "alice");
        alice.run(big_a.as_str()).await.unwrap();
        alice.run(big_b.as_str()).await.unwrap();
        let report = alice.compact(None).await.unwrap();
        println!("compaction: {:?}", report.status);
        let asked = alice.run("ask the helper").await.unwrap();
        let delegated = match &asked.outcome {
            TurnOutcome::Suspended { interaction, .. } => alice
                .approve(interaction.interaction_id.clone())
                .await
                .unwrap()
                .collect_result()
                .await
                .unwrap(),
            _ => asked,
        };
        println!("delegated: {}", delegated.text);
        let schedule = alice
            .schedule_every(Duration::from_secs(3600), "check in")
            .await
            .unwrap();
        println!("schedule: {}", schedule.schedule_id);
        rt.vault_insert(&borril_runtime::VaultEntry {
            id: "v_alice_milk".into(),
            namespace: "vault:assistant:alice".into(),
            category: "fact".into(),
            content: "alice likes oat milk".into(),
            source_turn_id: delegated.turn_id.clone(),
            confidence: 0.9,
            citation_count: 0,
            last_cited_at_ms: None,
            created_at_ms: borril_runtime::actor::now_epoch_ms(),
        })
        .await
        .unwrap();
        let suspended = alice.run("note the milk").await.unwrap();
        println!("suspended: {:?}", suspended.outcome);
        let bob = rt.session("assistant", "bob");
        bob.run("hello").await.unwrap();
        rt.delete_key("bob").await.unwrap();
        bob.run("hello again").await.unwrap();
        settled(&store).await;
        rt.shutdown().await;
    });
    rt.shutdown_background();

    let crashing = tokio::runtime::Runtime::new().unwrap();
    crashing.block_on(async {
        let store = open(&target).await;
        let rt = runtime(store.clone(), vec![], vec![], vec![call("p1", "pause", json!({}))]).await;
        let carol = rt.session("busy", "carol");
        std::mem::forget(carol.send("go").await.unwrap());
        tokio::time::sleep(Duration::from_millis(500)).await;
        println!("steered: {}", carol.steer("keep it short").await.unwrap());
        std::mem::forget(carol.send("queued message").await.unwrap());
        tokio::time::sleep(Duration::from_millis(300)).await;
        std::mem::forget(rt);
    });
    crashing.shutdown_background();
    println!("done");
}
