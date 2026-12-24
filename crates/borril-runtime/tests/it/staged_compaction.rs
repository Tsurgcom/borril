use borril_kernel::{
    BudgetPolicy, EntryMetadata, FrameEntry, FrameEntryKind, Limit, PendingToolCall,
    ProjectedBlock, ProjectedRequest, StopReason, TokenUsage, ToolCallResult, TrustLevel,
};
use borril_providers::{ProviderEvent, ScriptedProvider, ScriptedTurn};
use borril_runtime::builtins::READ_ARTIFACT_TOOL;
use borril_runtime::prelude::*;
use borril_runtime::{
    ArtifactRecord, BorrilStore, CompactionStatus, SqliteStore, deterministic_fallback_digest,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

/// Fetch a large indexed block of observations for testing.
#[derive(serde::Deserialize, JsonSchema)]
struct FetchChunkArgs {
    /// Chunk identifier.
    name: String,
    /// Optional marker embedded in the payload.
    #[serde(default)]
    marker: Option<String>,
}

async fn fetch_chunk(args: FetchChunkArgs, _cx: ToolCx) -> Result<Value, ToolError> {
    let mut lines = Vec::new();
    for i in 1..=260 {
        if i == 130
            && let Some(marker) = &args.marker
        {
            lines.push(format!("line {i:03}: CRITICAL_FINDING={marker}"));
        } else {
            lines.push(format!(
                "line {i:03}: chunk={} padding=0123456789abcdefghijklmnopqrstuvwxyz",
                args.name
            ));
        }
    }
    Ok(json!({
        "chunk": args.name,
        "content": lines.join("\n"),
    }))
}

fn tool_call_events(id: &str, name: &str, args: Value) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::ToolCallReady {
            index: 0,
            call_id: id.into(),
            name: name.into(),
            args,
        },
        ProviderEvent::Completed {
            stop_reason: StopReason::ToolUse,
            usage: TokenUsage::default(),
        },
    ]
}

fn text_events(text: &str) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::TextDelta(text.into()),
        ProviderEvent::Completed {
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
        },
    ]
}

fn find_stub_artifact_id(req: &ProjectedRequest, call_id: &str) -> Option<String> {
    req.layer3_messages
        .iter()
        .flat_map(|m| &m.blocks)
        .find_map(|b| match b {
            ProjectedBlock::ToolResult {
                call_id: cid,
                content,
                ..
            } if cid == call_id => content
                .get("artifact_id")
                .and_then(Value::as_str)
                .map(ToString::to_string),
            _ => None,
        })
}

fn find_tool_result(req: &ProjectedRequest, call_id: &str) -> Option<Value> {
    req.layer3_messages
        .iter()
        .flat_map(|m| &m.blocks)
        .find_map(|b| match b {
            ProjectedBlock::ToolResult {
                call_id: cid,
                content,
                ..
            } if cid == call_id => Some(content.clone()),
            _ => None,
        })
}

fn request_is_compaction_summary(req: &ProjectedRequest) -> bool {
    req.layer3_messages.iter().any(|m| {
        m.blocks.iter().any(|b| match b {
            ProjectedBlock::Text { text } => text.starts_with("Context checkpoint:"),
            _ => false,
        })
    })
}

#[tokio::test]
async fn read_artifact_supports_query_search_context_lines_and_bookmark_key() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let provider = Arc::new(ScriptedProvider::from_turns(
        "mock",
        vec![
            ScriptedTurn::Immediate(tool_call_events(
                "q1",
                READ_ARTIFACT_TOOL,
                json!({
                    "artifact_id": "bm:custom:alpha",
                    "query": "needle_99",
                    "context_lines": 1,
                }),
            )),
            ScriptedTurn::Dynamic(Arc::new(|req| {
                let res = find_tool_result(req, "q1").expect("read_artifact search result");
                let text = serde_json::to_string(&res).unwrap();
                text_events(&text)
            })),
        ],
    ));

    let agent = AgentDef::new("reader")
        .model("mock/demo")
        .tools([READ_ARTIFACT_TOOL]);
    let rt = RuntimeBuilder::new()
        .store(store.clone())
        .provider(provider)
        .agent(agent)
        .build()
        .await
        .unwrap();

    let id = InstanceId::new("reader", "u1");
    let body = "alpha\nbeta\nline before\nTARGET NEEDLE_99 HERE\nline after\nomega\n";
    let art_id = "art-test-bookmark-1".to_string();
    store
        .store_artifact(&ArtifactRecord {
            artifact_id: art_id.clone(),
            instance_id: id.canonical(),
            turn_id: "t0".into(),
            bookmark_key: Some("bm:custom:alpha".into()),
            content_type: "text/plain".into(),
            byte_len: body.len(),
            sha256: "test-sha".into(),
            content: body.into(),
            created_at_ms: 1,
            trusted: true,
        })
        .await
        .unwrap();

    let out = rt.session("reader", "u1").run("search").await.unwrap();
    let parsed: Value = serde_json::from_str(&out.text).unwrap();
    assert_eq!(parsed["artifact_id"], art_id);
    assert_eq!(parsed["matches"], 1);
    assert_eq!(parsed["truncated"], false);
    let snippet = parsed["content"].as_str().unwrap();
    assert!(snippet.contains("line before"), "{snippet}");
    assert!(snippet.contains("TARGET NEEDLE_99 HERE"), "{snippet}");
    assert!(snippet.contains("line after"), "{snippet}");
    assert!(snippet.contains("@23:"), "{snippet}");

    rt.shutdown().await;
}

#[tokio::test]
async fn stage1_mechanical_compaction_prunes_without_llm_summary_and_recovers_after_restart() {
    let dir = std::env::temp_dir().join(format!(
        "borril-stage1-e2e-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("state.sqlite");

    let captured_artifact_id: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let captured_for_turn = captured_artifact_id.clone();

    let agent_factory = || {
        AgentDef::new("coder")
            .model("mock/demo")
            .tools([READ_ARTIFACT_TOOL])
            .with_tool(tool_fn("fetch_chunk", fetch_chunk))
            .budget_policy(BudgetPolicy {
                max_context_tokens: 12_000,
                compact_reserve_tokens: 1_500,
                compact_keep_recent_tokens: 900,
                max_steps_per_turn: Limit::At(12),
                ..BudgetPolicy::default()
            })
    };

    let provider1 = Arc::new(ScriptedProvider::from_turns(
        "mock",
        vec![
            ScriptedTurn::Immediate(tool_call_events(
                "c1",
                "fetch_chunk",
                json!({"name": "chunk_a", "marker": "VERBATIM_ALPHA_9941"}),
            )),
            ScriptedTurn::Immediate(tool_call_events(
                "c2",
                "fetch_chunk",
                json!({"name": "chunk_b"}),
            )),
            ScriptedTurn::Immediate(tool_call_events(
                "c3",
                "fetch_chunk",
                json!({"name": "chunk_c"}),
            )),
            ScriptedTurn::Dynamic(Arc::new(move |req| {
                let art_id = find_stub_artifact_id(req, "c1")
                    .expect("oldest tool result should be pruned to an artifact stub");
                *captured_for_turn.lock().unwrap() = Some(art_id.clone());
                tool_call_events(
                    "c_recover",
                    READ_ARTIFACT_TOOL,
                    json!({
                        "artifact_id": art_id,
                        "query": "VERBATIM_ALPHA_9941",
                        "context_lines": 0,
                    }),
                )
            })),
            ScriptedTurn::Dynamic(Arc::new(|req| {
                let recovered = find_tool_result(req, "c_recover").expect("read_artifact result");
                let text = serde_json::to_string(&recovered).unwrap();
                text_events(&text)
            })),
        ],
    ));

    let rt1 = RuntimeBuilder::new()
        .store(Arc::new(SqliteStore::open_file(&db_path).unwrap()))
        .provider(provider1.clone())
        .agent(agent_factory())
        .build()
        .await
        .unwrap();

    let res1 = rt1
        .session("coder", "u1")
        .run("inspect chunks")
        .await
        .unwrap();
    assert!(
        res1.text.contains("VERBATIM_ALPHA_9941"),
        "expected verbatim recovery via read_artifact, got: {}",
        res1.text
    );
    let seen1 = provider1.seen_requests();
    assert!(
        !seen1.iter().any(request_is_compaction_summary),
        "Stage 1 mechanical pruning must not issue any LLM compaction summary calls"
    );
    let artifact_id = captured_artifact_id
        .lock()
        .unwrap()
        .clone()
        .expect("captured artifact id");
    rt1.shutdown().await;

    let art_for_restart = artifact_id.clone();
    let provider2 = Arc::new(ScriptedProvider::from_turns(
        "mock",
        vec![
            ScriptedTurn::Immediate(tool_call_events(
                "c_after_restart",
                READ_ARTIFACT_TOOL,
                json!({
                    "artifact_id": art_for_restart,
                    "query": "VERBATIM_ALPHA_9941",
                }),
            )),
            ScriptedTurn::Dynamic(Arc::new(|req| {
                let recovered =
                    find_tool_result(req, "c_after_restart").expect("post-restart read_artifact");
                text_events(&serde_json::to_string(&recovered).unwrap())
            })),
        ],
    ));

    let rt2 = RuntimeBuilder::new()
        .store(Arc::new(SqliteStore::open_file(&db_path).unwrap()))
        .provider(provider2.clone())
        .agent(agent_factory())
        .build()
        .await
        .unwrap();

    let res2 = rt2
        .session("coder", "u1")
        .run("verify bookmark after restart")
        .await
        .unwrap();
    let seen2 = provider2.seen_requests();
    assert!(
        res2.text.contains("VERBATIM_ALPHA_9941"),
        "bookmark artifact must remain recoverable after restart, got: {:?} (reqs={}, summaries={:?})",
        res2.text,
        seen2.len(),
        seen2
            .iter()
            .map(|r| (
                request_is_compaction_summary(r),
                r.layer3_messages.len(),
                r.layer3_messages.last().map(|m| format!("{:?}", m.blocks)),
            ))
            .collect::<Vec<_>>()
    );
    rt2.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_requested_compaction_prunes_tool_results_without_a_summary_and_survives_a_restart() {
    let dir = std::env::temp_dir().join(format!("borril-prune-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("state.sqlite");
    let runtime = async |provider: &Arc<ScriptedProvider>| {
        RuntimeBuilder::new()
            .store(Arc::new(SqliteStore::open_file(&db_path).unwrap()))
            .provider(provider.clone())
            .agent(
                AgentDef::new("coder")
                    .model("mock/demo")
                    .tools([READ_ARTIFACT_TOOL])
                    .with_tool(tool_fn("fetch_chunk", fetch_chunk))
                    .budget_policy(BudgetPolicy {
                        compact_keep_recent_tokens: 1,
                        ..BudgetPolicy::default()
                    }),
            )
            .build()
            .await
            .unwrap()
    };
    let fetch = |id: &str, marker: &str| {
        tool_call_events(id, "fetch_chunk", json!({"name": id, "marker": marker}))
    };

    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            fetch("c1", "ALPHA_41"),
            fetch("c2", "BETA_42"),
            text_events("Fetched."),
        ],
    ));
    let rt = runtime(&provider).await;
    let session = rt.session("coder", "u1");
    session.run("Fetch two chunks").await.unwrap();
    let report = session.compact(None).await.unwrap();
    assert_eq!(report.status, CompactionStatus::Compacted, "{report:?}");
    assert_eq!(report.checkpoint_seq, 0, "no summary covers the history");
    assert_eq!(
        provider.seen_requests().len(),
        3,
        "no model wrote a summary"
    );
    rt.shutdown().await;

    let provider = Arc::new(ScriptedProvider::from_turns(
        "mock",
        vec![
            ScriptedTurn::Dynamic(Arc::new(|req| {
                assert!(find_stub_artifact_id(req, "c2").is_some());
                let artifact_id = find_stub_artifact_id(req, "c1").expect("a stub");
                tool_call_events(
                    "c3",
                    READ_ARTIFACT_TOOL,
                    json!({"artifact_id": artifact_id, "query": "ALPHA_41"}),
                )
            })),
            ScriptedTurn::Dynamic(Arc::new(|req| {
                text_events(&find_tool_result(req, "c3").unwrap().to_string())
            })),
        ],
    ));
    let rt = runtime(&provider).await;
    let reply = rt.session("coder", "u1").run("Look again").await.unwrap();
    assert!(
        reply.text.contains("CRITICAL_FINDING=ALPHA_41"),
        "{}",
        reply.text
    );
    rt.shutdown().await;
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn stage2_structured_compaction_persists_bookmarks_and_guarantees_recovery_section() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let seen_compaction_prompt: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let seen_prompt_clone = seen_compaction_prompt.clone();

    let provider = Arc::new(ScriptedProvider::from_turns(
        "mock",
        vec![
            ScriptedTurn::Immediate(tool_call_events(
                "c_big",
                "fetch_chunk",
                json!({"name": "audit_log", "marker": "STAGE2_SENTINEL_772"}),
            )),
            ScriptedTurn::Immediate(text_events("First turn done with findings.")),
            ScriptedTurn::Immediate(text_events("Second turn done.")),
            ScriptedTurn::Dynamic(Arc::new(move |req| {
                let combined: String = req
                    .layer3_messages
                    .iter()
                    .flat_map(|m| &m.blocks)
                    .filter_map(|b| match b {
                        ProjectedBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                *seen_prompt_clone.lock().unwrap() = Some(combined);
                text_events(
                    "## Goal & Constraints\nAudit system.\n\n## Completed Work & Decisions\nFetched audit log.\n\n## Exact Identifiers & Next Steps\nContinue audit.",
                )
            })),
            ScriptedTurn::Dynamic(Arc::new(|req| {
                let summary = req.compaction_summary.as_deref().unwrap_or("");
                let art_id = summary
                    .split('`')
                    .find(|tok| tok.starts_with("art_bk_"))
                    .expect("compaction summary must preserve bookmark artifact_id")
                    .to_string();
                tool_call_events(
                    "c_lookup",
                    READ_ARTIFACT_TOOL,
                    json!({
                        "artifact_id": art_id,
                        "query": "STAGE2_SENTINEL_772",
                    }),
                )
            })),
            ScriptedTurn::Dynamic(Arc::new(|req| {
                let res = find_tool_result(req, "c_lookup").expect("read_artifact lookup");
                text_events(&serde_json::to_string(&res).unwrap())
            })),
        ],
    ));

    let agent = AgentDef::new("auditor")
        .model("mock/demo")
        .tools([READ_ARTIFACT_TOOL])
        .with_tool(tool_fn("fetch_chunk", fetch_chunk))
        .budget_policy(BudgetPolicy {
            max_context_tokens: 100_000,
            compact_keep_recent_tokens: 20,
            ..BudgetPolicy::default()
        });

    let rt = RuntimeBuilder::new()
        .store(store)
        .provider(provider.clone())
        .agent(agent)
        .build()
        .await
        .unwrap();

    let session = rt.session("auditor", "u1");
    session.run("turn 1").await.unwrap();
    session.run("turn 2").await.unwrap();
    let report = session
        .compact(Some("Keep the audit findings".into()))
        .await
        .unwrap();
    assert_eq!(report.status, CompactionStatus::Compacted);

    let prompt_text = seen_compaction_prompt
        .lock()
        .unwrap()
        .clone()
        .expect("compaction prompt captured");
    assert!(
        prompt_text.contains("## Goal & Constraints"),
        "{prompt_text}"
    );
    assert!(
        prompt_text.contains("## Recoverable Bookmarks"),
        "{prompt_text}"
    );
    assert!(prompt_text.contains("art_bk_"), "{prompt_text}");

    let out = session.run("turn 3").await.unwrap();
    assert!(
        out.text.contains("STAGE2_SENTINEL_772"),
        "expected verbatim recovery from Stage 2 bookmark, got: {}",
        out.text
    );

    let last_req = provider.seen_requests().pop().unwrap();
    let summary = last_req.compaction_summary.as_deref().unwrap_or("");
    assert!(
        summary.contains("## Recoverable Bookmarks"),
        "missing guaranteed Recoverable Bookmarks section: {summary}"
    );
    rt.shutdown().await;
}

#[test]
fn deterministic_fallback_digest_emits_structured_sections_and_bookmarks() {
    let entries = vec![
        FrameEntry {
            seq: 1,
            turn_id: "t1".into(),
            kind: FrameEntryKind::UserInput {
                port_id: "ask".into(),
                payload: json!("fix parser bug in src/parser.rs"),
                attachments: vec![],
            },
            metadata: EntryMetadata::default(),
        },
        FrameEntry {
            seq: 2,
            turn_id: "t1".into(),
            kind: FrameEntryKind::AssistantToolCalls {
                text: None,
                reasoning_blocks: vec![],
                calls: vec![PendingToolCall::new(
                    "c1",
                    "edit",
                    json!({"path": "src/parser.rs", "old_string": "a", "new_string": "b"}),
                )],
            },
            metadata: EntryMetadata::default(),
        },
        FrameEntry {
            seq: 3,
            turn_id: "t1".into(),
            kind: FrameEntryKind::ToolResult(ToolCallResult::new(
                "c1",
                "edit",
                json!({"error": "old_string not found"}),
                true,
                TrustLevel::Trusted,
                None,
            )),
            metadata: EntryMetadata::default(),
        },
    ];
    let digest = deterministic_fallback_digest(&entries, Some("Goal: fix parser"));
    assert!(digest.contains("## Prior Summary"), "{digest}");
    assert!(digest.contains("## Files & State"), "{digest}");
    assert!(digest.contains("src/parser.rs"), "{digest}");
    assert!(digest.contains("## Recent Errors"), "{digest}");
    assert!(digest.contains("old_string not found"), "{digest}");
    assert!(digest.contains("## Recent Activity"), "{digest}");
}

fn chunk_agent(max_context_tokens: u32, keep_recent_tokens: u32) -> AgentDef {
    AgentDef::new("coder")
        .model("mock/demo")
        .with_tool(tool_fn("fetch_chunk", fetch_chunk))
        .budget_policy(BudgetPolicy {
            max_context_tokens,
            compact_reserve_tokens: 1_500,
            compact_keep_recent_tokens: keep_recent_tokens,
            ..BudgetPolicy::default()
        })
}

#[tokio::test]
async fn a_requested_compaction_summarizes_for_an_agent_without_read_artifact() {
    let fetch = |id: &str, marker: &str| {
        tool_call_events(id, "fetch_chunk", json!({"name": id, "marker": marker}))
    };
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![
            fetch("c1", "ALPHA_41"),
            fetch("c2", "BETA_42"),
            text_events("Fetched."),
            text_events("<summary>c1 holds ALPHA_41</summary>"),
            text_events("ALPHA_41."),
        ],
    ));
    let rt = RuntimeBuilder::new()
        .store(Arc::new(SqliteStore::open_in_memory().unwrap()))
        .provider(provider.clone())
        .agent(chunk_agent(200_000, 1))
        .build()
        .await
        .unwrap();
    let session = rt.session("coder", "u1");
    session.run("Fetch two chunks").await.unwrap();
    let report = session.compact(None).await.unwrap();
    assert_eq!(report.status, CompactionStatus::Compacted, "{report:?}");
    session.run("What did c1 find?").await.unwrap();
    let requests = provider.seen_requests();
    assert_eq!(requests.len(), 5, "a model wrote the summary");
    let last = serde_json::to_string(&requests[4]).unwrap();
    assert!(last.contains("c1 holds ALPHA_41"), "{last}");
    rt.shutdown().await;
}

#[tokio::test]
async fn a_stub_names_no_tool_that_the_agent_does_not_have() {
    let mut batch: Vec<ProviderEvent> = (0..4)
        .map(|index| ProviderEvent::ToolCallReady {
            index,
            call_id: format!("c{index}"),
            name: "fetch_chunk".into(),
            args: json!({"name": format!("chunk_{index}")}),
        })
        .collect();
    batch.push(ProviderEvent::Completed {
        stop_reason: StopReason::ToolUse,
        usage: TokenUsage::default(),
    });
    let provider = Arc::new(ScriptedProvider::new(
        "mock",
        vec![batch, text_events("Done.")],
    ));
    let rt = RuntimeBuilder::new()
        .store(Arc::new(SqliteStore::open_in_memory().unwrap()))
        .provider(provider.clone())
        .agent(chunk_agent(12_000, 900))
        .build()
        .await
        .unwrap();
    let result = rt
        .session("coder", "u1")
        .run("Fetch four chunks")
        .await
        .unwrap();
    assert_eq!(result.text, "Done.");
    let requests = provider.seen_requests();
    assert_eq!(requests.len(), 2, "no summary could cover the batch");
    let stub = find_tool_result(&requests[1], "c0").unwrap();
    assert_eq!(stub["compacted_observation"], true, "{stub}");
    let messages = serde_json::to_string(&requests[1].layer3_messages).unwrap();
    assert!(!messages.contains("read_artifact"), "{stub}");
    rt.shutdown().await;
}
