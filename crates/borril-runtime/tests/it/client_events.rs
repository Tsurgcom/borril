use borril_kernel::{FrameEntryKind, MAX_TOOL_DETAILS_BYTES, StopReason, TokenUsage};
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::prelude::*;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

#[derive(Deserialize, JsonSchema)]
struct EditArgs {
    path: String,
    big: bool,
}

struct EditTool;

#[async_trait]
impl Tool for EditTool {
    type Args = EditArgs;
    fn name(&self) -> &str {
        "edit_file"
    }
    fn description(&self) -> &str {
        "Edits a file."
    }
    async fn call(&self, args: EditArgs, _cx: ToolCx) -> Result<ToolOutput, ToolError> {
        let out = ToolOutput::text(format!("edited {}", args.path));
        if args.big {
            return Ok(out.with_details(json!({"blob": "DETAILS_MARKER".repeat(10_000)})));
        }
        Ok(out
            .with_detail(ToolDetail::Diff {
                path: args.path.clone(),
                diff: "@@ -1 +1 @@\n-DETAILS_MARKER_OLD\n+DETAILS_MARKER_NEW\n".into(),
            })
            .with_detail(ToolDetail::Command {
                command: Some("cargo fmt".into()),
                exit_code: Some(0),
                duration_ms: Some(7),
            }))
    }
}

fn usage(input: u32, output: u32) -> TokenUsage {
    TokenUsage {
        input_tokens: input,
        output_tokens: output,
        ..Default::default()
    }
}

fn streamed_call(call_id: &str, name: &str, chunks: &[&str], args: Value) -> Vec<ProviderEvent> {
    let mut events = vec![ProviderEvent::ToolCallStarted {
        index: 0,
        call_id: call_id.into(),
        name: name.into(),
    }];
    events.extend(chunks.iter().map(|c| ProviderEvent::ToolCallArgsDelta {
        index: 0,
        delta: (*c).into(),
    }));
    events.push(ProviderEvent::ToolCallReady {
        index: 0,
        call_id: call_id.into(),
        name: name.into(),
        args,
    });
    events.push(ProviderEvent::Completed {
        stop_reason: StopReason::ToolUse,
        usage: usage(900, 100),
    });
    events
}

fn answer(text: &str) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::TextDelta(text.into()),
        ProviderEvent::Completed {
            stop_reason: StopReason::EndTurn,
            usage: usage(1_200, 30),
        },
    ]
}

async fn runtime(provider: Arc<ScriptedProvider>) -> BorrilRuntime {
    BorrilRuntime::builder()
        .provider(provider)
        .tool(EditTool)
        .agent(
            AgentDef::new("coder")
                .model("mock/demo-1")
                .instructions("Edit files.")
                .tools(["edit_file"]),
        )
        .build()
        .await
        .unwrap()
}

#[tokio::test]
async fn tool_details_reach_events_history_and_export_but_never_the_model() {
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            streamed_call(
                "c1",
                "edit_file",
                &["{\"path\":", "\"src/lib.rs\",", "\"big\":false}"],
                json!({"path": "src/lib.rs", "big": false}),
            ),
            answer("Done."),
        ],
    ));
    let rt = runtime(provider.clone()).await;
    let session = rt.session("coder", "u1");
    let mut stream = session.send("fix the lib").await.unwrap();
    let mut event_details = None;
    while let Some(ev) = stream.next().await {
        if let AgentEvent::ToolCallFinished {
            call_id, details, ..
        } = ev
        {
            assert_eq!(call_id, "c1");
            event_details = details;
        }
    }
    let details = event_details.expect("ToolCallFinished carries the details");
    let parsed = ToolDetail::parse_all(&details);
    assert_eq!(parsed.len(), 2);
    assert!(matches!(&parsed[0], ToolDetail::Diff { path, .. } if path == "src/lib.rs"));

    let entries = rt
        .list_frame_entries(session.instance_id(), 0, 100)
        .await
        .unwrap();
    let entry = entries
        .iter()
        .find(|e| matches!(&e.kind, FrameEntryKind::ToolResult(r) if r.call_id == "c1"))
        .expect("the tool result is stored");
    assert_eq!(entry.metadata.tool_details.as_ref(), Some(&details));

    let export = session.export().await.unwrap().expect("an export");
    assert!(
        export
            .history
            .iter()
            .any(|e| e.metadata.tool_details.as_ref() == Some(&details))
    );

    let requests = provider.seen_requests();
    assert_eq!(requests.len(), 2);
    let rendered = serde_json::to_string(&requests).unwrap();
    assert!(rendered.contains("edited src/lib.rs"));
    assert!(
        !rendered.contains("DETAILS_MARKER"),
        "details reached the model"
    );

    rt.compact(session.instance_id(), None).await.unwrap();
    let rendered = serde_json::to_string(&provider.seen_requests()).unwrap();
    assert!(
        !rendered.contains("DETAILS_MARKER"),
        "details reached the compaction summary"
    );
}

#[tokio::test]
async fn details_over_the_cap_are_kept_as_an_artifact() {
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            ScriptedProvider::tool_calls([("edit_file", json!({"path": "a", "big": true}))]),
            answer("Done."),
        ],
    ));
    let rt = runtime(provider).await;
    let session = rt.session("coder", "u2");
    let mut stream = session.send("big edit").await.unwrap();
    let mut event_details = None;
    while let Some(ev) = stream.next().await {
        if let AgentEvent::ToolCallFinished { details, .. } = ev {
            event_details = details;
        }
    }
    let details = event_details.expect("details");
    let parsed = ToolDetail::parse_all(&details);
    let [
        ToolDetail::Truncated {
            original_bytes,
            artifact_id: Some(artifact_id),
        },
    ] = parsed.as_slice()
    else {
        panic!("expected one truncated detail with an artifact, got {details}");
    };
    assert!(*original_bytes as usize > MAX_TOOL_DETAILS_BYTES);
    let artifact = rt
        .load_artifact(artifact_id)
        .await
        .unwrap()
        .expect("stored");
    assert_eq!(artifact.byte_len as u64, *original_bytes);
    let full: Value = serde_json::from_str(&artifact.content).unwrap();
    assert!(full["blob"].as_str().unwrap().starts_with("DETAILS_MARKER"));
}

#[tokio::test]
async fn tool_arguments_stream_before_the_call_starts_and_never_run() {
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            streamed_call(
                "c7",
                "edit_file",
                &["{\"path\":\"draft", ".rs\",\"big\":false}"],
                json!({"path": "final.rs", "big": false}),
            ),
            answer("Done."),
        ],
    ));
    let rt = runtime(provider).await;
    let session = rt.session("coder", "u3");
    let mut stream = session.send("edit").await.unwrap();
    let mut order = Vec::new();
    let mut streamed = String::new();
    let mut result = Value::Null;
    let mut usage_events = Vec::new();
    while let Some(ev) = stream.next().await {
        match ev {
            AgentEvent::ToolCallArgsDelta {
                call_id,
                tool_name,
                index,
                delta,
                ..
            } => {
                assert_eq!(
                    (call_id.as_str(), tool_name.as_str(), index),
                    ("c7", "edit_file", 0)
                );
                streamed.push_str(&delta);
                order.push("delta");
            }
            AgentEvent::ToolCallStarted { call_id, args, .. } => {
                assert_eq!(call_id, "c7");
                assert_eq!(args["path"], "final.rs");
                order.push("started");
            }
            AgentEvent::ToolCallFinished { result: r, .. } => result = r,
            AgentEvent::Usage {
                cost_usd,
                turn_spend,
                context,
                ..
            } => usage_events.push((cost_usd, turn_spend, context)),
            _ => {}
        }
    }
    assert_eq!(streamed, "{\"path\":\"draft.rs\",\"big\":false}");
    assert_eq!(order, ["delta", "delta", "started"]);
    assert_eq!(
        result,
        json!("edited final.rs"),
        "the call ran the final args"
    );

    assert_eq!(usage_events.len(), 2);
    let first = usage_events[0].2.expect("usage carries the context");
    assert_eq!(first.tokens, 1_000);
    assert_eq!(first.context_window, 128_000);
    let second = usage_events[1].2.expect("usage carries the context");
    assert_eq!(second.tokens, 1_230);
}

#[tokio::test]
async fn a_host_notice_to_an_idle_instance_reaches_the_next_turn_as_a_system_notice() {
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![answer("First."), answer("Second.")],
    ));
    let rt = runtime(provider.clone()).await;
    let session = rt.session("coder", "u4");
    session.run("hello").await.unwrap();
    rt.notify(session.instance_id(), "NOTICE_JOB_DONE: the build finished")
        .await
        .unwrap();
    let entries = rt
        .list_frame_entries(session.instance_id(), 0, 100)
        .await
        .unwrap();
    assert!(entries.iter().any(|e| matches!(&e.kind,
        FrameEntryKind::SystemNotice { text } if text.starts_with("NOTICE_JOB_DONE") && !e.metadata.is_steer)));
    assert_eq!(provider.seen_requests().len(), 1, "a notice starts no turn");

    session.run("and now?").await.unwrap();
    let requests = provider.seen_requests();
    let last = requests.last().unwrap();
    let message = last
        .layer3_messages
        .iter()
        .find(|m| {
            serde_json::to_string(m)
                .unwrap()
                .contains("NOTICE_JOB_DONE")
        })
        .expect("the next turn reads the notice");
    assert_ne!(message.role, borril_kernel::ProjectedRole::User);
}

#[tokio::test]
async fn a_notice_to_a_turn_waiting_on_approval_survives_its_eviction_and_reaches_the_resumed_call()
{
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            ScriptedProvider::tool_calls([("deploy", json!({}))]),
            answer("Deployed."),
        ],
    ));
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .tool(
            tool_fn("deploy", |_: Value, _cx| async move { Ok("deployed") })
                .mutating()
                .permission(Permission::Ask),
        )
        .agent(
            AgentDef::new("ops")
                .model("mock/demo-1")
                .tools(["deploy"])
                .budget_policy(borril_kernel::BudgetPolicy {
                    idle_evict_ms: 50,
                    ..Default::default()
                }),
        )
        .build()
        .await
        .unwrap();
    let session = rt.session("ops", "u5");
    let outcome = session.run("ship it").await.unwrap().outcome;
    let TurnOutcome::Suspended { interaction, .. } = outcome else {
        panic!("expected an approval, got {outcome:?}");
    };
    rt.notify(session.instance_id(), "NOTICE_WHILE_WAITING")
        .await
        .unwrap();
    let mut evicted = false;
    for _ in 0..100 {
        let insp = rt.inspect(session.instance_id()).await.unwrap().unwrap();
        if !insp.resident {
            evicted = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(evicted, "the waiting instance hibernates again");
    let mut stream = session.approve(interaction.interaction_id).await.unwrap();
    while stream.next().await.is_some() {}
    let requests = provider.seen_requests();
    assert_eq!(requests.len(), 2);
    let message = requests[1]
        .layer3_messages
        .iter()
        .find(|m| {
            serde_json::to_string(m)
                .unwrap()
                .contains("NOTICE_WHILE_WAITING")
        })
        .expect("the resumed call reads the notice");
    assert_ne!(message.role, borril_kernel::ProjectedRole::User);
}

#[tokio::test]
async fn tool_progress_is_redacted_like_tool_output() {
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            ScriptedProvider::tool_calls([("login", json!({}))]),
            answer("Logged in."),
        ],
    ));
    let rt = BorrilRuntime::builder()
        .provider(provider)
        .hygiene(borril_runtime::OutputHygiene {
            secret_values: vec!["sk-progress-secret".into()],
            ..Default::default()
        })
        .tool(tool_fn("login", |_: Value, cx: ToolCx| async move {
            cx.progress.send_text("using sk-progress-secret now");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            Ok("ok")
        }))
        .agent(AgentDef::new("ops").model("mock/demo-1").tools(["login"]))
        .build()
        .await
        .unwrap();
    let mut stream = rt.session("ops", "u6").send("log in").await.unwrap();
    let mut shown = Vec::new();
    while let Some(event) = stream.next().await {
        if let AgentEvent::ToolCallProgress { progress, .. } = event {
            shown.push(progress.message.unwrap_or_default());
        }
    }
    assert_eq!(shown.len(), 1);
    assert!(!shown[0].contains("sk-progress-secret"), "{shown:?}");
}
