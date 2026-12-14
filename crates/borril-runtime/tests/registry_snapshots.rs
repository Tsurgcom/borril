use borril_kernel::{
    ConcurrencyClass, ProjectedBlock, ProjectedRequest, StopReason, ToolExecutionOutcome, ToolSpec,
};
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::prelude::*;
use borril_runtime::{ActorContext, ToolHandler};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Notify, mpsc};

#[derive(serde::Deserialize, JsonSchema)]
struct NoArgs {}

async fn probe_v1(_: NoArgs, _: ToolCx) -> Result<String, ToolError> {
    Ok("v1".into())
}

async fn probe_v2(_: NoArgs, _: ToolCx) -> Result<String, ToolError> {
    Ok("v2".into())
}

async fn act_v1(_: NoArgs, _: ToolCx) -> Result<String, ToolError> {
    Ok("act-v1".into())
}

async fn act_v2(_: NoArgs, _: ToolCx) -> Result<String, ToolError> {
    Ok("act-v2".into())
}

struct Versioned(&'static str);

impl Plugin for Versioned {
    fn name(&self) -> &str {
        self.0
    }

    fn register(&self, plugin: &mut PluginRegistrar) {
        if self.0.ends_with("v1") {
            plugin
                .tool(tool_fn("probe", probe_v1))
                .tool(tool_fn("act", act_v1).approval(ApprovalPolicy::Always));
        } else {
            plugin
                .tool(tool_fn("probe", probe_v2))
                .tool(tool_fn("act", act_v2));
        }
    }
}

struct Pause {
    entered: mpsc::UnboundedSender<()>,
    release: Arc<Notify>,
}

#[async_trait]
impl ToolHandler for Pause {
    async fn execute(&self, _: &ActorContext, _: Value, _: bool) -> ToolExecutionOutcome {
        let _ = self.entered.send(());
        self.release.notified().await;
        ToolExecutionOutcome::Ok {
            content: json!("resumed"),
            raw_byte_len: 7,
            profile_patch: None,
        }
    }
}

fn pause_spec() -> ToolSpec {
    ToolSpec {
        name: "pause".into(),
        description: "Waits for the test.".into(),
        params_schema: json!({"type": "object"}),
        concurrency: ConcurrencyClass::ReadOnlyParallel,
        trust: TrustLevel::Trusted,
        deferred: false,
    }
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

fn text(text: &str) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::TextDelta(text.into()),
        ProviderEvent::Completed {
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
        },
    ]
}

fn tool_result(requests: &[ProjectedRequest], id: &str) -> Value {
    requests
        .iter()
        .flat_map(|r| r.layer3_messages.iter())
        .flat_map(|m| m.blocks.iter())
        .find_map(|b| match b {
            ProjectedBlock::ToolResult {
                call_id, content, ..
            } if call_id == id => Some(content.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no tool result for {id}"))
}

fn versioned_template(version: &str) -> borril_kernel::TemplateSpec {
    AgentDef::new("pinned")
        .model("mock/m1")
        .instructions(format!("PERSONA-{version}"))
        .tool_spec(pause_spec())
        .into_template_spec(&HashMap::new(), None)
        .unwrap()
}

async fn upsert(rt: &BorrilRuntime, version: &str) {
    rt.register_template_with_plugins(
        versioned_template(version),
        &[format!("tools_{version}")],
        Default::default(),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn a_template_upsert_mid_turn_never_changes_the_running_actor() {
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            call("c_pause", "pause"),
            call("c_probe", "probe"),
            call("c_act", "act"),
            text("done"),
        ],
    ));
    let (entered_tx, mut entered_rx) = mpsc::unbounded_channel();
    let release = Arc::new(Notify::new());
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .raw_tool(
            "pause",
            Arc::new(Pause {
                entered: entered_tx,
                release: release.clone(),
            }),
        )
        .plugin(Versioned("tools_v1"))
        .build()
        .await
        .unwrap();
    rt.register_plugin(Versioned("tools_v2")).await.unwrap();
    upsert(&rt, "v1").await;

    let session = rt.session("pinned", "alice");
    let stream = session.send("go").await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), entered_rx.recv())
        .await
        .unwrap()
        .unwrap();
    upsert(&rt, "v2").await;
    release.notify_one();

    let result = tokio::time::timeout(Duration::from_secs(5), stream.collect_result())
        .await
        .unwrap()
        .unwrap();
    let TurnOutcome::Suspended { interaction, .. } = result.outcome else {
        panic!(
            "the v1 snapshot requires approval for 'act', got {:?}",
            result.outcome
        );
    };

    let requests = provider.seen_requests();
    assert_eq!(requests.len(), 3);
    for request in &requests {
        assert_eq!(request.layer1_persona, "PERSONA-v1");
    }
    assert_eq!(tool_result(&requests, "c_probe"), json!("v1"));

    let rejected = session
        .reject(interaction.interaction_id, "not now")
        .await
        .unwrap()
        .collect_result()
        .await
        .unwrap();
    assert_eq!(rejected.text, "done");

    let fresh = rt.session("pinned", "bob");
    provider.push_script(call("c_fresh", "probe"));
    provider.push_script(text("fresh"));
    fresh.run("go").await.unwrap();
    let requests = provider.seen_requests();
    assert_eq!(requests[4].layer1_persona, "PERSONA-v2");
    assert_eq!(tool_result(&requests, "c_fresh"), json!("v2"));

    rt.shutdown().await;
}
