use borril_kernel::{ProjectedBlock, ProjectedRequest, StopReason, TokenUsage};
use borril_providers::{ProviderEvent, ScriptedProvider, ScriptedTurn};
use borril_runtime::prelude::*;
use std::sync::Arc;

fn calls(calls: &[(&str, &str, Value)]) -> Vec<ProviderEvent> {
    let mut events: Vec<ProviderEvent> = calls
        .iter()
        .enumerate()
        .map(|(index, (id, name, args))| ProviderEvent::ToolCallReady {
            index,
            call_id: (*id).into(),
            name: (*name).into(),
            args: args.clone(),
        })
        .collect();
    events.push(ProviderEvent::Completed {
        stop_reason: StopReason::ToolUse,
        usage: TokenUsage::default(),
    });
    events
}

fn done(text: &str) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::TextDelta(text.into()),
        ProviderEvent::Completed {
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
        },
    ]
}

fn tool_result(requests: &[ProjectedRequest], id: &str) -> (Value, bool) {
    requests
        .iter()
        .flat_map(|r| r.layer3_messages.iter())
        .flat_map(|m| m.blocks.iter())
        .find_map(|b| match b {
            ProjectedBlock::ToolResult {
                call_id,
                content,
                is_error,
                ..
            } if call_id == id => Some((borril_kernel::unmark_untrusted(content), *is_error)),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no tool result for {id}"))
}

fn ok(requests: &[ProjectedRequest], id: &str) -> Value {
    let (val, is_err) = tool_result(requests, id);
    assert!(!is_err, "{id} failed: {val}");
    val
}

#[tokio::test]
async fn notebook_tools_create_read_edit_search_and_survive_restart() {
    let db = std::env::temp_dir().join(format!("borril-nb-{}.db", uuid::Uuid::new_v4().simple()));
    let provider = Arc::new(ScriptedProvider::from_turns(
        "mock",
        vec![
            ScriptedTurn::Immediate(calls(&[(
                "w",
                "write",
                json!({
                    "path": "notes/plan.md",
                    "content": "# Plan\nalpha\nbeta\ngamma\ndelta\n"
                }),
            )])),
            ScriptedTurn::Immediate(calls(&[
                ("r", "read", json!({ "path": "notes/plan.md" })),
                ("l", "list", json!({ "depth": 2 })),
                ("gl", "glob", json!({ "pattern": "**/*.md" })),
                (
                    "gr",
                    "grep",
                    json!({ "pattern": "beta|delta", "output_mode": "content" }),
                ),
            ])),
            ScriptedTurn::Dynamic(Arc::new(|req| {
                let rev = ok(std::slice::from_ref(req), "r")["rev"]
                    .as_str()
                    .unwrap()
                    .to_string();
                calls(&[(
                    "mel",
                    "multi_edit_lines",
                    json!({
                        "path": "notes/plan.md",
                        "rev": rev,
                        "edits": [
                            { "start_line": 5, "new_string": "DELTA" },
                            { "start_line": 2, "end_line": 3, "new_string": "ALPHA\nBETA" }
                        ]
                    }),
                )])
            })),
            ScriptedTurn::Immediate(calls(&[(
                "me",
                "multi_edit",
                json!({
                    "path": "notes/plan.md",
                    "edits": [
                        { "old_string": "gamma", "new_string": "GAMMA" },
                        { "old_string": "# Plan", "new_string": "# Done" }
                    ]
                }),
            )])),
            ScriptedTurn::Immediate(done("updated")),
        ],
    ));

    let rt = BorrilRuntime::builder()
        .sqlite_file(&db)
        .provider(provider.clone())
        .agent(AgentDef::new("writer").model("mock/m1").with_notebook())
        .build()
        .await
        .unwrap();

    rt.session("writer", "ada").run("work").await.unwrap();
    let requests = provider.seen_requests();
    assert_eq!(ok(&requests, "w")["created"], true);
    assert_eq!(
        ok(&requests, "l")["entries"],
        json!(["notes/", "notes/plan.md"])
    );
    assert_eq!(ok(&requests, "gl")["files"], json!(["notes/plan.md"]));
    let gr = ok(&requests, "gr");
    assert_eq!(gr["results"].as_array().unwrap().len(), 2);
    assert_eq!(ok(&requests, "mel")["edits"], 2);
    assert_eq!(ok(&requests, "me")["replacements"], 2);
    rt.shutdown().await;

    let rt2 = BorrilRuntime::builder()
        .sqlite_file(&db)
        .provider(Arc::new(ScriptedProvider::new("mock", vec![done("ok")])))
        .agent(AgentDef::new("writer").model("mock/m1").with_notebook())
        .build()
        .await
        .unwrap();
    let doc = rt2
        .session("writer", "ada")
        .notebook_get("notes/plan.md")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(doc.content, "# Done\nALPHA\nBETA\nGAMMA\nDELTA\n");
    assert_eq!(doc.last_writer, NotebookWriter::Model);
    rt2.shutdown().await;
    let _ = std::fs::remove_file(&db);
}

#[tokio::test]
async fn pinned_notebook_freezes_in_layer2_and_preserves_pin_across_model_edits() {
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            calls(&[(
                "e",
                "edit",
                json!({
                    "path": "heartbeat.md",
                    "old_string": "- check inbox",
                    "new_string": "- check inbox\n- check deploy status"
                }),
            )]),
            done("noted"),
            done("turn 2"),
        ],
    ));
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .agent(AgentDef::new("assistant").model("mock/m1").with_notebook())
        .build()
        .await
        .unwrap();

    let session = rt.session("assistant", "ada");
    let seeded = session
        .notebook_put("heartbeat.md", "# Heartbeat\n- check inbox\n", true)
        .await
        .unwrap();
    assert!(seeded.pinned);
    assert_eq!(seeded.last_writer, NotebookWriter::User);

    session.run("update heartbeat").await.unwrap();
    session.run("next turn").await.unwrap();

    let requests = provider.seen_requests();
    let first_ctx = requests[0]
        .layer2_session_context
        .as_deref()
        .expect("epoch context should include pinned notebook");
    assert!(
        first_ctx.contains("Pinned notebook `heartbeat.md`"),
        "{first_ctx}"
    );
    assert!(first_ctx.contains("- check inbox"), "{first_ctx}");
    assert_eq!(
        requests[0].layer2_session_context,
        requests.last().unwrap().layer2_session_context,
        "layer 2 epoch baseline stays byte-identical across turns to preserve prompt cache"
    );

    let updated = session.notebook_get("heartbeat.md").await.unwrap().unwrap();
    assert!(updated.pinned, "model edit preserves pinned flag");
    assert_eq!(updated.last_writer, NotebookWriter::Model);
    assert!(updated.content.contains("- check deploy status"));
    rt.shutdown().await;
}

#[tokio::test]
async fn notebook_is_opt_in_and_enforces_limits() {
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            done("plain"),
            calls(&[
                (
                    "big",
                    "write",
                    json!({ "path": "too_big.txt", "content": "x".repeat(100) }),
                ),
                (
                    "ok1",
                    "write",
                    json!({ "path": "a.txt", "content": "hello" }),
                ),
                (
                    "over_files",
                    "write",
                    json!({ "path": "b.txt", "content": "world" }),
                ),
            ]),
            done("bounded"),
        ],
    ));
    let rt = BorrilRuntime::builder()
        .provider(provider.clone())
        .agent(AgentDef::new("plain").model("mock/m1"))
        .agent(
            AgentDef::new("bounded")
                .model("mock/m1")
                .notebook(NotebookConfig::default().max_file_bytes(32).max_files(1)),
        )
        .build()
        .await
        .unwrap();

    rt.session("plain", "ada").run("hi").await.unwrap();
    rt.session("bounded", "ada").run("write").await.unwrap();
    let requests = provider.seen_requests();
    assert!(
        requests[0].layer1_direct_tools.is_empty(),
        "plain agent without notebook gets no notebook tools"
    );
    let (big, is_err) = tool_result(&requests, "big");
    assert!(
        is_err && big.to_string().contains("per-file limit"),
        "{big}"
    );
    ok(&requests, "ok1");
    let (over, is_err) = tool_result(&requests, "over_files");
    assert!(is_err && over.to_string().contains("limit 1"), "{over}");
    rt.shutdown().await;
}
