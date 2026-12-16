use borril_kernel::{ProjectedBlock, StopReason, TokenUsage, TrustLevel, TurnOutcome};
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::prelude::*;
use serde::Deserialize;
use serde_json::Value;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::time::Duration;

fn completed_turn(text: &str) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::TextDelta(text.into()),
        ProviderEvent::Completed {
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
        },
    ]
}

fn tool_call_turn(call_id: &str, name: &str, args: Value) -> Vec<ProviderEvent> {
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

#[derive(Deserialize, JsonSchema)]
struct CrmUpdateArgs {
    id: i64,
    stage: String,
}

struct CrmUpdate {
    seen: Arc<StdMutex<Vec<(i64, String)>>>,
}

#[async_trait]
impl Tool for CrmUpdate {
    type Args = CrmUpdateArgs;
    fn name(&self) -> &str {
        "crm_update"
    }
    fn description(&self) -> &str {
        "Update the stage of a CRM deal."
    }
    fn effect(&self) -> ToolEffect {
        ToolEffect::Mutating
    }
    fn permission(&self) -> Permission {
        Permission::Ask
    }
    fn deferred(&self) -> bool {
        true
    }
    async fn call(&self, args: CrmUpdateArgs, _cx: ToolCx) -> Result<ToolOutput, ToolError> {
        self.seen
            .lock()
            .unwrap()
            .push((args.id, args.stage.clone()));
        Ok(ToolOutput::json(
            json!({ "updated": args.id, "stage": args.stage }),
        ))
    }
}

#[derive(Deserialize, JsonSchema)]
struct CrmLookupArgs {
    id: i64,
}

struct CrmLookup;

#[async_trait]
impl Tool for CrmLookup {
    type Args = CrmLookupArgs;
    fn name(&self) -> &str {
        "crm_lookup"
    }
    fn description(&self) -> &str {
        "Read a CRM deal, including notes written by customers."
    }
    fn trust(&self) -> TrustLevel {
        TrustLevel::UntrustedExternal
    }
    fn deferred(&self) -> bool {
        true
    }
    async fn call(&self, args: CrmLookupArgs, _cx: ToolCx) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::json(
            json!({ "id": args.id, "notes": "customer text" }),
        ))
    }
}

struct Echo;

#[derive(Deserialize, JsonSchema)]
struct EchoArgs {
    text: String,
}

#[async_trait]
impl Tool for Echo {
    type Args = EchoArgs;
    fn name(&self) -> &str {
        "echo"
    }
    fn description(&self) -> &str {
        "Echo text back."
    }
    async fn call(&self, args: EchoArgs, _cx: ToolCx) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::json(json!({ "echo": args.text })))
    }
}

async fn bridge_runtime(
    turns: Vec<Vec<ProviderEvent>>,
    seen: Arc<StdMutex<Vec<(i64, String)>>>,
) -> BorrilRuntime {
    bridge_runtime_with(Arc::new(ScriptedProvider::new("mock", turns)), seen).await
}

async fn bridge_runtime_with(
    provider: Arc<ScriptedProvider>,
    seen: Arc<StdMutex<Vec<(i64, String)>>>,
) -> BorrilRuntime {
    BorrilRuntime::builder()
        .provider(provider)
        .tool(CrmUpdate { seen })
        .tool(CrmLookup)
        .tool(Echo)
        .agent(
            AgentDef::new("sales")
                .model("mock/demo-1")
                .instructions("Help with deals.")
                .tools(["crm_update", "crm_lookup", "echo"])
                .idle_evict(Duration::from_secs(60)),
        )
        .build()
        .await
        .unwrap()
}

#[derive(Default)]
struct Collected {
    started: Vec<(String, String, Value)>,
    finished: Vec<(String, String, Value, bool)>,
    suspended: Vec<PendingInteraction>,
    outcome: Option<TurnOutcome>,
}

async fn collect(mut stream: TurnStream) -> Collected {
    let mut out = Collected::default();
    while let Some(ev) = stream.next().await {
        match ev {
            AgentEvent::ToolCallStarted {
                call_id,
                tool_name,
                args,
                ..
            } => out.started.push((call_id, tool_name, args)),
            AgentEvent::ToolCallFinished {
                call_id,
                tool_name,
                result,
                is_error,
                ..
            } => out.finished.push((call_id, tool_name, result, is_error)),
            AgentEvent::Suspended { interaction, .. } => out.suspended.push(interaction),
            AgentEvent::TurnFinished { outcome, .. } => out.outcome = Some(outcome),
            _ => {}
        }
    }
    out
}

#[tokio::test]
async fn call_tool_runs_a_deferred_tool_under_its_own_approval_policy() {
    let seen = Arc::new(StdMutex::new(Vec::new()));
    let rt = bridge_runtime(
        vec![
            tool_call_turn(
                "s1",
                "search_tools",
                json!({ "query": "update deal stage" }),
            ),
            tool_call_turn(
                "b1",
                "call_tool",
                json!({ "name": "crm_update", "arguments": { "id": 7, "stage": "won" } }),
            ),
            completed_turn("Deal 7 is won."),
        ],
        seen.clone(),
    )
    .await;
    let session = rt.session("sales", "u1");

    let first = collect(session.send("mark deal 7 won").await.unwrap()).await;
    let (_, _, search_result, search_error) = first
        .finished
        .iter()
        .find(|(id, ..)| id == "s1")
        .expect("search_tools finished")
        .clone();
    assert!(!search_error);
    assert_eq!(search_result["tools"][0]["name"], "crm_update");
    assert!(search_result["tools"][0]["parameters"]["properties"]["stage"].is_object());

    let approval = first
        .suspended
        .first()
        .expect("the deferred tool's Always policy must suspend the bridged call");
    assert_eq!(approval.kind, "tool_approval");
    assert_eq!(approval.payload["tool_name"], "crm_update");
    assert_eq!(approval.payload["args"], json!({ "id": 7, "stage": "won" }));
    assert!(seen.lock().unwrap().is_empty());

    let resumed = collect(
        session
            .approve(approval.interaction_id.clone())
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(*seen.lock().unwrap(), vec![(7, "won".to_string())]);
    assert!(resumed.started.iter().any(|(id, name, args)| id == "b1"
        && name == "crm_update"
        && *args == json!({ "id": 7, "stage": "won" })));
    assert!(matches!(
        resumed.outcome,
        Some(TurnOutcome::Completed { .. })
    ));
}

#[tokio::test]
async fn call_tool_keeps_the_deferred_tools_trust_and_permission() {
    let seen = Arc::new(StdMutex::new(Vec::new()));
    let rt = bridge_runtime(
        vec![
            tool_call_turn(
                "l1",
                "call_tool",
                json!({ "name": "crm_lookup", "arguments": { "id": 7 } }),
            ),
            tool_call_turn(
                "u1",
                "call_tool",
                json!({ "name": "crm_update", "arguments": { "id": 7, "stage": "lost" } }),
            ),
        ],
        seen.clone(),
    )
    .await;
    let session = rt.session("sales", "u2");

    let run = collect(session.send("read deal 7 then update it").await.unwrap()).await;
    assert!(
        run.finished
            .iter()
            .any(|(id, name, _, is_error)| id == "l1" && name == "crm_lookup" && !is_error)
    );
    let gate = run
        .suspended
        .first()
        .expect("a bridged mutating call asks like the deferred tool it names");
    assert_eq!(gate.kind, "tool_approval");
    assert_eq!(gate.payload["tool_name"], "crm_update");
    assert!(seen.lock().unwrap().is_empty());
    let lookup_trust = rt
        .list_frame_entries(session.instance_id(), 0, 100)
        .await
        .unwrap()
        .into_iter()
        .find_map(|e| match e.kind {
            borril_kernel::FrameEntryKind::ToolResult(res) if res.call_id == "l1" => {
                Some(res.trust)
            }
            _ => None,
        });
    assert_eq!(lookup_trust, Some(TrustLevel::UntrustedExternal));
}

#[tokio::test]
async fn unknown_and_misrouted_tools_return_actionable_errors() {
    let seen = Arc::new(StdMutex::new(Vec::new()));
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            tool_call_turn("x1", "crm_updat", json!({ "id": 1 })),
            tool_call_turn(
                "x2",
                "call_tool",
                json!({ "name": "echo", "arguments": {} }),
            ),
            tool_call_turn("x3", "echo", json!({ "txt": "hi" })),
            completed_turn("ok"),
        ],
    ));
    let rt = bridge_runtime_with(provider.clone(), seen).await;
    let session = rt.session("sales", "u3");

    let run = collect(session.send("go").await.unwrap()).await;
    assert!(matches!(run.outcome, Some(TurnOutcome::Completed { .. })));

    let last = provider.seen_requests().pop().expect("model was called");
    let error_for = |id: &str| -> String {
        last.layer3_messages
            .iter()
            .flat_map(|m| m.blocks.iter())
            .find_map(|b| match b {
                ProjectedBlock::ToolResult {
                    call_id,
                    content,
                    is_error,
                    ..
                } if call_id == id => {
                    assert!(*is_error, "{id} should fail");
                    Some(content.to_string())
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("no tool result for {id}"))
    };

    let unknown = error_for("x1");
    assert!(
        unknown.contains("Tool 'crm_updat' does not exist."),
        "{unknown}"
    );
    assert!(
        unknown
            .contains("Did you mean 'crm_update'? It is a deferred tool: run it with call_tool."),
        "{unknown}"
    );
    assert!(
        unknown.contains("Available tools: call_tool, echo, search_tools."),
        "{unknown}"
    );
    assert!(
        unknown.contains("More tools can be found with search_tools."),
        "{unknown}"
    );

    let misrouted = error_for("x2");
    assert!(
        misrouted.contains("Tool 'echo' is not deferred."),
        "{misrouted}"
    );

    let invalid = error_for("x3");
    assert!(
        invalid.contains("invalid arguments for tool 'echo'"),
        "{invalid}"
    );
    assert!(
        invalid.contains(r#"Received arguments: {\"txt\":\"hi\"}"#),
        "{invalid}"
    );
}
