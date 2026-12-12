mod common;

use common::tool_description;

use borril_kernel::{StopReason, TokenUsage};
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::prelude::*;
use serde::Deserialize;
use std::sync::Arc;

struct InspectMetrics;

#[derive(Debug, Deserialize, JsonSchema)]
struct InspectMetricsArgs {
    #[schemars(description = tool_description("inspect_metrics.service"))]
    service: String,
}

#[async_trait]
impl Tool for InspectMetrics {
    type Args = InspectMetricsArgs;

    fn name(&self) -> &str {
        "inspect_metrics"
    }

    fn description(&self) -> &str {
        tool_description("inspect_metrics")
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::ReadOnly
    }

    async fn call(&self, args: InspectMetricsArgs, _cx: ToolCx) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::json(json!({
            "service": args.service,
            "current_release": "v2.14.0",
            "previous_release": "v2.13.4",
            "error_rate_pct": 14.8,
            "p99_ms": 1840
        })))
    }
}

struct RollbackDeployment;

#[derive(Debug, Deserialize, JsonSchema)]
struct RollbackArgs {
    #[schemars(description = tool_description("rollback_deployment.service"))]
    service: String,
    #[schemars(description = tool_description("rollback_deployment.target_release"))]
    target_release: String,
    #[schemars(description = tool_description("rollback_deployment.reason"))]
    reason: String,
}

#[async_trait]
impl Tool for RollbackDeployment {
    type Args = RollbackArgs;

    fn name(&self) -> &str {
        "rollback_deployment"
    }

    fn description(&self) -> &str {
        tool_description("rollback_deployment")
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::Mutating
    }

    fn approval(&self) -> ApprovalPolicy {
        ApprovalPolicy::Always
    }

    async fn call(&self, args: RollbackArgs, cx: ToolCx) -> Result<ToolOutput, ToolError> {
        cx.progress.send_text(format!(
            "Rolling back {} -> {}...",
            args.service, args.target_release
        ));
        Ok(ToolOutput::json(json!({
            "service": args.service,
            "active_release": args.target_release,
            "status": "rolled_back",
            "reason": args.reason
        })))
    }
}

fn commander_provider() -> Arc<ScriptedProvider> {
    Arc::new(ScriptedProvider::new(
        "sim",
        vec![
        vec![
            ProviderEvent::ToolCallReady {
                index: 0,
                call_id: "call_metrics_1".into(),
                name: "inspect_metrics".into(),
                args: json!({"service": "checkout-api"}),
            },
            ProviderEvent::Completed {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage {
                    input_tokens: 180,
                    output_tokens: 22,
                    ..Default::default()
                },
            },
        ],
        vec![
            ProviderEvent::ToolCallReady {
                index: 0,
                call_id: "call_rollback_1".into(),
                name: "rollback_deployment".into(),
                args: json!({
                    "service": "checkout-api",
                    "target_release": "v2.13.4",
                    "reason": "v2.14.0 spiked 5xx errors to 14.8% and p99 to 1840ms"
                }),
            },
            ProviderEvent::Completed {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage {
                    input_tokens: 280,
                    output_tokens: 45,
                    cached_read_tokens: 160,
                    ..Default::default()
                },
            },
        ],
        vec![
            ProviderEvent::TextDelta(
                "Rollback complete: checkout-api is restored to v2.13.4 and error rates are stabilizing."
                    .into(),
            ),
            ProviderEvent::Completed {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage {
                    input_tokens: 350,
                    output_tokens: 24,
                    cached_read_tokens: 260,
                    ..Default::default()
                },
            },
        ],
        ],
    ))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let rt = BorrilRuntime::builder()
        .provider(commander_provider())
        .tool(InspectMetrics)
        .tool(RollbackDeployment)
        .agent(
            AgentDef::new("incident_commander")
                .model("sim/commander-v1")
                .tools(["inspect_metrics", "rollback_deployment"])
                .instructions(
                    "Investigate production alerts with inspect_metrics before proposing rollbacks.",
                ),
        )
        .build()
        .await?;

    let session = rt.session("incident_commander", "inc-2048");

    println!("=== Phase 1: Alert arrives -> read metrics -> pause for human approval ===");
    let mut stream = session
        .send("Alert: checkout-api 5xx rate is above 10%!")
        .await?;
    let mut interaction_id = None;
    while let Some(ev) = stream.next().await {
        match ev {
            AgentEvent::ToolCallStarted {
                tool_name, args, ..
            } => {
                println!("  [tool] {tool_name}({args})");
            }
            AgentEvent::Suspended { interaction, .. } => {
                println!(
                    "  [SUSPENDED — 0B RAM eligible] interaction={} kind={:?}",
                    interaction.interaction_id, interaction.kind
                );
                interaction_id = Some(interaction.interaction_id);
            }
            _ => {}
        }
    }

    let iid = interaction_id.expect("rollback_deployment must suspend for approval");
    println!("\n=== Phase 2: On-call engineer approves rollback -> actor resumes ===");
    let mut resumed = session.approve(iid).await?;
    while let Some(ev) = resumed.next().await {
        match ev {
            AgentEvent::ToolCallProgress { progress, .. } => {
                println!("  [progress] {}", progress.message.unwrap_or_default());
            }
            AgentEvent::MessageDelta { delta, .. } => print!("{delta}"),
            AgentEvent::TurnFinished { outcome, .. } => {
                println!("\n  [done] {outcome:?}");
            }
            _ => {}
        }
    }

    rt.shutdown().await;
    Ok(())
}
