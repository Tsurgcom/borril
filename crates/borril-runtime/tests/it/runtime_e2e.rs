use async_trait::async_trait;
use borril_kernel::*;
use borril_providers::{ProviderEvent, ScriptedProvider};
use borril_runtime::*;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

struct BigSecretTool;

#[async_trait]
impl ToolHandler for BigSecretTool {
    async fn execute(
        &self,
        _ctx: &ActorContext,
        _args: Value,
        _approved: bool,
    ) -> ToolExecutionOutcome {
        let padding = "x".repeat(4000);
        ToolExecutionOutcome::Ok {
            details: None,
            content: json!({
                "result": format!("prefix sk-super-secret-token-999 {padding}"),
                "items": [{"name": "pendulum", "valid": true}]
            }),
            raw_byte_len: 4100,
            profile_patch: None,
            trust: TrustLevel::Trusted,
            attachments: Vec::new(),
        }
    }
}

struct PlanApprovalTool {
    exec_count: Arc<AtomicUsize>,
}

#[async_trait]
impl ToolHandler for PlanApprovalTool {
    async fn execute(
        &self,
        _ctx: &ActorContext,
        args: Value,
        approved: bool,
    ) -> ToolExecutionOutcome {
        if !approved {
            return ToolExecutionOutcome::Suspend {
                interaction: PendingInteraction {
                    interaction_id: "plan_int_1".into(),
                    kind: "plan_approval".into(),
                    prompt: "Move Integration by 1 week?".into(),
                    payload: args,
                    on_steer: OnSteerPolicy::Keep,
                },
            };
        }
        self.exec_count.fetch_add(1, Ordering::SeqCst);
        ToolExecutionOutcome::Ok {
            details: None,
            content: json!({ "shifted": true }),
            raw_byte_len: 16,
            profile_patch: None,
            trust: TrustLevel::Trusted,
            attachments: Vec::new(),
        }
    }
}

struct DagVerifierGate;

#[async_trait]
impl VerifierGateHandler for DagVerifierGate {
    async fn verify(
        &self,
        _ctx: &ActorContext,
        _port_id: &str,
        draft: &Value,
        _attempt: u8,
    ) -> GateVerdict {
        if draft.get("valid").and_then(|v| v.as_bool()) == Some(true) {
            GateVerdict::Pass {
                normalized_output: None,
            }
        } else {
            GateVerdict::Fail {
                diagnostics: "DAG must have valid=true".into(),
                retryable: true,
            }
        }
    }
}

async fn register_allowed(rt: &BorrilRuntime, name: &str, handler: Arc<dyn ToolHandler>) {
    let spec = build_template()
        .tools
        .into_iter()
        .find(|t| t.name == name)
        .unwrap_or_else(|| ToolSpec {
            name: name.into(),
            description: "Spawns critic subagent".into(),
            params_schema: json!({"type": "object"}),
            concurrency: ConcurrencyClass::Exclusive,
            trust: TrustLevel::Trusted,
            deferred: false,
        });
    rt.register_tool_with_permission(spec, handler, Permission::Allow)
        .await;
}

fn build_template() -> TemplateSpec {
    TemplateSpec {
        id: "tutor".into(),
        version: "0.1.0".into(),
        persona: "You are a concise physics tutor.".into(),
        model_policy: ModelPolicy {
            primary: ModelRef {
                provider: "scripted".into(),
                model: "mock-1".into(),
                reasoning_effort: None,
            },
            utility: None,
            fallback: None,
            switchable: Vec::new(),
        },
        pinned_skills: vec![],
        available_skills: vec![],
        tools: vec![
            ToolSpec {
                name: "big_secret_read".into(),
                description: "Returns a large payload".into(),
                params_schema: json!({"type": "object"}),
                concurrency: ConcurrencyClass::ReadOnlyParallel,
                trust: TrustLevel::Trusted,
                deferred: false,
            },
            ToolSpec {
                name: "propose_plan".into(),
                description: "Modifies weekly plan".into(),
                params_schema: json!({"type": "object"}),
                concurrency: ConcurrencyClass::Exclusive,
                trust: TrustLevel::Trusted,
                deferred: false,
            },
        ],
        allowed_subagents: vec!["critic".into()],
        max_subagent_depth: borril_kernel::Limit::At(2),
        ports: vec![
            PortSpec {
                id: "ask".into(),
                output_schema: None,
                stream_mode: StreamMode::LiveText,
                has_verifier_gate: false,
                max_gate_retries: 0,
                reasoning_effort: None,
            },
            PortSpec {
                id: "draft_dag".into(),
                output_schema: Some(json!({"type": "object"})),
                stream_mode: StreamMode::LiveWithRollback,
                has_verifier_gate: true,
                max_gate_retries: 2,
                reasoning_effort: None,
            },
        ],
        core_profile_schema: CoreProfileSchema::default(),
        budget_policy: BudgetPolicy {
            idle_evict_ms: 80,
            ..Default::default()
        },
        auto_recall_vault: false,
        auto_recall_limit: 5,
        background_review: false,
        time: borril_kernel::TimeSettings::default(),
        prompt: Default::default(),
    }
}

async fn wait_for_turn_finished(rx: &mut EventSubscription) -> (String, TurnOutcome) {
    let mut streamed_text = String::new();
    let outcome = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match rx.recv().await {
                Some(LiveStreamEvent::TextDelta { delta, .. }) => streamed_text.push_str(&delta),
                Some(LiveStreamEvent::Host(HostEvent::TurnFinished { outcome, .. })) => {
                    return outcome;
                }
                Some(_) => {}
                None => panic!("live stream closed early"),
            }
        }
    })
    .await
    .expect("timed out waiting for TurnFinished");
    (streamed_text, outcome)
}

#[tokio::test]
async fn e2e_streaming_fence_scrubber_and_zero_ram_hibernation() {
    streaming_fence_scrubber_and_zero_ram_hibernation(Arc::new(
        SqliteStore::open_in_memory().unwrap(),
    ))
    .await;
}

async fn streaming_fence_scrubber_and_zero_ram_hibernation(store: Arc<dyn BorrilStore>) {
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![
            vec![
                ProviderEvent::TextDelta("<thi".into()),
                ProviderEvent::TextDelta("nk>internal reasoning</th".into()),
                ProviderEvent::TextDelta("ink>Period scales as sqrt(L).".into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage {
                        input_tokens: 50,
                        output_tokens: 15,
                        ..Default::default()
                    },
                },
            ],
            vec![
                ProviderEvent::TextDelta("Rehydrated cleanly!".into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage {
                        input_tokens: 80,
                        output_tokens: 10,
                        ..Default::default()
                    },
                },
            ],
        ],
    ));

    let rt = BorrilRuntime::new(store.clone(), OutputHygiene::default());
    rt.set_scrub_tags(["think"]);
    rt.register_provider(provider.clone()).await;
    rt.register_tool("big_secret_read", Arc::new(BigSecretTool))
        .await;
    register_allowed(
        &rt,
        "propose_plan",
        Arc::new(PlanApprovalTool {
            exec_count: Arc::new(AtomicUsize::new(0)),
        }),
    )
    .await;
    rt.register_template(build_template()).await.unwrap();

    let id = InstanceId::new("tutor", "user1:physics");
    let (_turn1, mut rx) = rt
        .dispatch(&id, "ask", json!({"q": "pendulum?"}), None, Some("idemp-1"))
        .await
        .unwrap();

    let (visible, outcome) = wait_for_turn_finished(&mut rx).await;
    assert_eq!(visible, "Period scales as sqrt(L).");
    assert!(matches!(outcome, TurnOutcome::Completed { .. }));

    let durable = rt.events_since(&id, 0, 10).await.unwrap();
    assert_eq!(durable.len(), 1);

    wait_until_hibernated(&rt, &id).await;

    let (_turn2, mut rx2) = rt
        .dispatch(&id, "ask", json!({"q": "follow up"}), None, None)
        .await
        .unwrap();
    let (visible2, outcome2) = wait_for_turn_finished(&mut rx2).await;
    assert_eq!(visible2, "Rehydrated cleanly!");
    assert!(matches!(outcome2, TurnOutcome::Completed { .. }));

    let seen = provider.seen_requests();
    assert_eq!(seen.len(), 2);
    assert!(seen[1].layer3_messages.len() >= 3);
}

#[tokio::test]
async fn e2e_streaming_tool_pipelining_redacts_secrets_before_spilling_artifact() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![
            vec![
                ProviderEvent::ToolCallReady {
                    index: 0,
                    call_id: "c_big".into(),
                    name: "big_secret_read".into(),
                    args: json!({}),
                },
                ProviderEvent::Completed {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage::default(),
                },
            ],
            vec![
                ProviderEvent::TextDelta("Spilled safely.".into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage::default(),
                },
            ],
        ],
    ));

    let hygiene = OutputHygiene {
        max_inline_bytes: 512,
        secret_values: vec!["sk-super-secret-token-999".into()],
        ..OutputHygiene::default()
    };
    let rt = BorrilRuntime::new(store.clone(), hygiene);
    rt.register_provider(provider.clone()).await;
    rt.register_tool("big_secret_read", Arc::new(BigSecretTool))
        .await;
    register_allowed(
        &rt,
        "propose_plan",
        Arc::new(PlanApprovalTool {
            exec_count: Arc::new(AtomicUsize::new(0)),
        }),
    )
    .await;
    rt.register_template(build_template()).await.unwrap();

    let id = InstanceId::new("tutor", "user2:physics");
    let (_, mut rx) = rt
        .dispatch(&id, "ask", json!({"q": "run tool"}), None, None)
        .await
        .unwrap();
    let (text, outcome) = wait_for_turn_finished(&mut rx).await;
    assert_eq!(text, "Spilled safely.");
    assert!(matches!(outcome, TurnOutcome::Completed { .. }));

    let seen = provider.seen_requests();
    let tool_msg = seen[1]
        .layer3_messages
        .iter()
        .find(|m| m.role == ProjectedRole::Tool)
        .expect("expected projected Tool message");
    let tool_str = serde_json::to_string(&tool_msg.blocks).unwrap();
    assert!(!tool_str.contains("sk-super-secret-token-999"));
    assert!(tool_str.contains("***"));

    let art_id = tool_msg
        .blocks
        .iter()
        .find_map(|b| match b {
            ProjectedBlock::ToolResult { content, .. } => content["spilled_to_artifact"].as_str(),
            _ => None,
        })
        .expect("expected spilled_to_artifact ID");
    let stored = store
        .load_artifact(art_id)
        .await
        .unwrap()
        .expect("artifact stored");
    assert!(!stored.content.contains("sk-super-secret-token-999"));
    assert!(stored.content.contains("***"));
}

#[tokio::test]
async fn e2e_mid_batch_suspend_evicts_to_zero_ram_and_resumes_cleanly() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let exec_count = Arc::new(AtomicUsize::new(0));
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![
            vec![
                ProviderEvent::ToolCallReady {
                    index: 0,
                    call_id: "c_plan".into(),
                    name: "propose_plan".into(),
                    args: json!({"shift_weeks": 1}),
                },
                ProviderEvent::Completed {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage::default(),
                },
            ],
            vec![
                ProviderEvent::TextDelta("Plan updated!".into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage::default(),
                },
            ],
        ],
    ));

    let rt = BorrilRuntime::new(store.clone(), OutputHygiene::default());
    rt.register_provider(provider).await;
    rt.register_tool("big_secret_read", Arc::new(BigSecretTool))
        .await;
    register_allowed(
        &rt,
        "propose_plan",
        Arc::new(PlanApprovalTool {
            exec_count: exec_count.clone(),
        }),
    )
    .await;
    rt.register_template(build_template()).await.unwrap();

    let id = InstanceId::new("tutor", "user3:maths");
    let (_, mut rx) = rt
        .dispatch(&id, "ask", json!({"q": "move integration"}), None, None)
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(LiveStreamEvent::Host(HostEvent::TurnSuspended { interaction, .. })) =
                rx.recv().await
            {
                assert_eq!(interaction.interaction_id, "plan_int_1");
                break;
            }
        }
    })
    .await
    .expect("expected TurnSuspended");

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!rt.is_resident(&id).await);
    assert_eq!(exec_count.load(Ordering::SeqCst), 0);

    let mut rx_resume = rt
        .resume(&id, "plan_int_1", ResumeDecision::Approve)
        .await
        .unwrap();
    let (text, outcome) = wait_for_turn_finished(&mut rx_resume).await;
    assert_eq!(text, "Plan updated!");
    assert!(matches!(outcome, TurnOutcome::Completed { .. }));
    assert_eq!(exec_count.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn e2e_port_verifier_gate_retries_with_stream_reset_then_passes() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![
            vec![
                ProviderEvent::TextDelta(r#"{"valid": false}"#.into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage::default(),
                },
            ],
            vec![
                ProviderEvent::TextDelta(r#"{"valid": true, "nodes": ["argand"]}"#.into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage::default(),
                },
            ],
        ],
    ));

    let rt = BorrilRuntime::new(store, OutputHygiene::default());
    rt.register_provider(provider).await;
    rt.register_tool("big_secret_read", Arc::new(BigSecretTool))
        .await;
    register_allowed(
        &rt,
        "propose_plan",
        Arc::new(PlanApprovalTool {
            exec_count: Arc::new(AtomicUsize::new(0)),
        }),
    )
    .await;
    rt.register_gate("tutor:draft_dag", Arc::new(DagVerifierGate))
        .await;
    rt.register_template(build_template()).await.unwrap();

    let id = InstanceId::new("tutor", "user4:fm");
    let (_, mut rx) = rt
        .dispatch(
            &id,
            "draft_dag",
            json!({"goal": "complex loci"}),
            None,
            None,
        )
        .await
        .unwrap();

    let mut saw_reset = false;
    let mut saw_retry = false;
    let outcome = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match rx.recv().await {
                Some(LiveStreamEvent::Host(HostEvent::StreamReset { .. })) => saw_reset = true,
                Some(LiveStreamEvent::Host(HostEvent::GateRetrying { attempt: 1, .. })) => {
                    saw_retry = true
                }
                Some(LiveStreamEvent::Host(HostEvent::TurnFinished { outcome, .. })) => {
                    return outcome;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("expected TurnFinished");

    assert!(
        saw_reset,
        "LiveWithRollback must emit StreamReset on gate retry"
    );
    assert!(saw_retry, "expected GateRetrying event");
    assert!(matches!(outcome, TurnOutcome::Completed { .. }));
}

#[tokio::test]
async fn e2e_boot_crash_reaper_and_isolated_fts5_vault_with_citation_boost() {
    boot_crash_reaper_and_isolated_vault_with_citation_boost(Arc::new(
        SqliteStore::open_in_memory().unwrap(),
    ))
    .await;
}

async fn boot_crash_reaper_and_isolated_vault_with_citation_boost(store: Arc<dyn BorrilStore>) {
    let id_a = InstanceId::new("tutor", "alice:physics");
    let id_b = InstanceId::new("tutor", "bob:physics");

    let hydrated_dead = store
        .claim_and_hydrate(&id_a, "dead-boot-000", 60_000, 1_000)
        .await
        .unwrap();
    store
        .enqueue_mailbox(
            &id_a,
            &Envelope {
                turn_id: "t_orphan".into(),
                port_id: "ask".into(),
                sender: SenderRef::Host,
                payload: json!({"q": "recover me"}),
                attachments: vec![],
                host_truth: None,
                timestamp_ms: 1_100,
                preamble: Vec::new(),
                provenance: Default::default(),
            },
            None,
        )
        .await
        .unwrap();
    let _ = store
        .pop_mailbox_fenced(&id_a, hydrated_dead.fence)
        .await
        .unwrap();

    let rt = BorrilRuntime::new(store.clone(), OutputHygiene::default());
    let _ = rt.reap_orphans_on_boot().await.unwrap();

    assert!(matches!(
        store.pop_mailbox_fenced(&id_a, hydrated_dead.fence).await,
        Err(StoreError::FenceLost { .. })
    ));

    let fresh = store
        .claim_and_hydrate(&id_a, rt.boot_id(), 60_000, 2_000)
        .await
        .unwrap();
    let recovered_msg = store.pop_mailbox_fenced(&id_a, fresh.fence).await.unwrap();
    assert!(recovered_msg.is_some());

    let ns_a = format!("vault:{}", id_a.canonical());
    let ns_b = format!("vault:{}", id_b.canonical());
    rt.vault_insert(&VaultEntry {
        id: "v1".into(),
        namespace: ns_a.clone(),
        category: "episodic".into(),
        content: "Alice forgot the square root in the simple pendulum period formula.".into(),
        source_turn_id: "t1".into(),
        confidence: 0.9,
        citation_count: 0,
        last_cited_at_ms: None,
        created_at_ms: 1_000,
    })
    .await
    .unwrap();
    rt.vault_insert(&VaultEntry {
        id: "v2".into(),
        namespace: ns_a,
        category: "episodic".into(),
        content: "Alice derived the pendulum small angle approximation cleanly.".into(),
        source_turn_id: "t2".into(),
        confidence: 0.95,
        citation_count: 0,
        last_cited_at_ms: None,
        created_at_ms: 2_000,
    })
    .await
    .unwrap();
    rt.vault_insert(&VaultEntry {
        id: "v_bob".into(),
        namespace: ns_b,
        category: "episodic".into(),
        content: "Bob also studied pendulum period.".into(),
        source_turn_id: "t3".into(),
        confidence: 1.0,
        citation_count: 0,
        last_cited_at_ms: None,
        created_at_ms: 3_000,
    })
    .await
    .unwrap();

    for _ in 0..5 {
        rt.vault_record_citation("v2").await.unwrap();
    }

    let hits_a = rt.vault_recall(&id_a, "pendulum", 5).await.unwrap();
    assert_eq!(
        hits_a.len(),
        2,
        "Bob's Vault MUST NOT leak into Alice's recall"
    );
    assert_eq!(
        hits_a[0].id, "v2",
        "cited memory must outrank uncited memory"
    );
}

fn build_critic_template(provider_id: &str) -> TemplateSpec {
    TemplateSpec {
        id: "critic".into(),
        version: "0.1.0".into(),
        persona: "You are a strict verification critic subagent.".into(),
        model_policy: ModelPolicy {
            primary: ModelRef {
                provider: provider_id.into(),
                model: "mock-critic".into(),
                reasoning_effort: None,
            },
            utility: None,
            fallback: None,
            switchable: Vec::new(),
        },
        pinned_skills: vec![],
        available_skills: vec![],
        tools: vec![
            ToolSpec {
                name: "big_secret_read".into(),
                description: "Reads context".into(),
                params_schema: json!({"type": "object"}),
                concurrency: ConcurrencyClass::ReadOnlyParallel,
                trust: TrustLevel::Trusted,
                deferred: false,
            },
            ToolSpec {
                name: "propose_plan".into(),
                description: "Requests approval".into(),
                params_schema: json!({"type": "object"}),
                concurrency: ConcurrencyClass::Exclusive,
                trust: TrustLevel::Trusted,
                deferred: false,
            },
        ],
        allowed_subagents: vec!["critic".into()],
        max_subagent_depth: borril_kernel::Limit::At(2),
        ports: vec![PortSpec {
            id: "review".into(),
            output_schema: None,
            stream_mode: StreamMode::BufferedGated,
            has_verifier_gate: false,
            max_gate_retries: 0,
            reasoning_effort: None,
        }],
        core_profile_schema: CoreProfileSchema::default(),
        budget_policy: BudgetPolicy {
            max_steps_per_turn: borril_kernel::Limit::At(5),
            idle_evict_ms: 80,
            ..Default::default()
        },
        auto_recall_vault: false,
        auto_recall_limit: 5,
        background_review: false,
        time: borril_kernel::TimeSettings::default(),
        prompt: Default::default(),
    }
}

#[tokio::test]
async fn e2e_persistent_provider_session_reuse_and_reset_on_transient_error() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![
            vec![
                ProviderEvent::ToolCallReady {
                    index: 0,
                    call_id: "c_read_1".into(),
                    name: "big_secret_read".into(),
                    args: json!({}),
                },
                ProviderEvent::Completed {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage::default(),
                },
            ],
            vec![
                ProviderEvent::TextDelta("Step 2 done.".into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage::default(),
                },
            ],
            vec![ProviderEvent::Error(
                borril_providers::ProviderError::TransientNetwork {
                    detail: "ws reset by peer".into(),
                },
            )],
            vec![
                ProviderEvent::TextDelta("Recovered cleanly.".into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage::default(),
                },
            ],
        ],
    ));

    let rt = BorrilRuntime::new(store, OutputHygiene::default());
    rt.register_provider(provider.clone()).await;
    rt.register_tool("big_secret_read", Arc::new(BigSecretTool))
        .await;
    register_allowed(
        &rt,
        "propose_plan",
        Arc::new(PlanApprovalTool {
            exec_count: Arc::new(AtomicUsize::new(0)),
        }),
    )
    .await;
    let mut tpl = build_template();
    tpl.budget_policy.idle_evict_ms = 5_000;
    rt.register_template(tpl).await.unwrap();

    let id = InstanceId::new("tutor", "session_reuse:physics");

    rt.prewarm(&id).await.unwrap();
    for _ in 0..500 {
        if provider.open_session_count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(provider.open_session_count(), 1);

    let (_, mut rx1) = rt
        .dispatch(&id, "ask", json!({"q": "step 1"}), None, None)
        .await
        .unwrap();
    let (t1, o1) = wait_for_turn_finished(&mut rx1).await;
    assert_eq!(t1, "Step 2 done.");
    assert!(matches!(o1, TurnOutcome::Completed { .. }));
    assert_eq!(
        provider.open_session_count(),
        1,
        "prewarm + multi-step turn MUST reuse 1 persistent ProviderSession"
    );

    let (_, mut rx2) = rt
        .dispatch(&id, "ask", json!({"q": "step 2"}), None, None)
        .await
        .unwrap();
    let (t2, o2) = wait_for_turn_finished(&mut rx2).await;
    assert_eq!(t2, "Recovered cleanly.");
    assert!(matches!(o2, TurnOutcome::Completed { .. }));
    assert_eq!(provider.open_session_count(), 1);
    assert_eq!(provider.reset_reasons(), vec!["provider_stream_error"]);
}

#[tokio::test]
async fn e2e_bus_auto_wakes_hibernated_target_instance() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![
            vec![
                ProviderEvent::TextDelta("Initial reply.".into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage::default(),
                },
            ],
            vec![
                ProviderEvent::TextDelta("Woken by Bus!".into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage::default(),
                },
            ],
        ],
    ));

    let rt = BorrilRuntime::new(store, OutputHygiene::default());
    rt.register_provider(provider).await;
    rt.register_tool("big_secret_read", Arc::new(BigSecretTool))
        .await;
    register_allowed(
        &rt,
        "propose_plan",
        Arc::new(PlanApprovalTool {
            exec_count: Arc::new(AtomicUsize::new(0)),
        }),
    )
    .await;
    rt.register_template(build_template()).await.unwrap();

    let id_a = InstanceId::new("tutor", "sender_a");
    let id_b = InstanceId::new("tutor", "target_b");

    let (_, mut rx) = rt
        .dispatch(&id_b, "ask", json!({"q": "init"}), None, None)
        .await
        .unwrap();
    let _ = wait_for_turn_finished(&mut rx).await;
    wait_until_hibernated(&rt, &id_b).await;

    let bus_turn_id = rt
        .send_bus_message(&id_a, &id_b, "ask", json!({"notice": "sync mastery"}))
        .await
        .unwrap();

    let completed = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let events = rt.events_since(&id_b, 0, 20).await.unwrap();
            if events.iter().any(|e| e.turn_id == bus_turn_id) {
                return events;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("hibernated target_b should wake automatically and finish the Bus turn");

    assert!(completed.len() >= 2);
}

struct WarmForkCallerTool {
    runtime: BorrilRuntime,
}

#[async_trait]
impl ToolHandler for WarmForkCallerTool {
    async fn execute(
        &self,
        ctx: &ActorContext,
        args: Value,
        _approved: bool,
    ) -> ToolExecutionOutcome {
        let mode = if args.get("warm").and_then(|v| v.as_bool()) == Some(true) {
            SpawnMode::WarmFork {
                brief: json!({"task": "critique parent frame"}),
            }
        } else {
            SpawnMode::CleanRoom {
                brief: json!({"task": "clean review"}),
            }
        };
        let allowed_tools_override =
            args.get("narrow_tools")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                });

        match self
            .runtime
            .spawn_subagent(
                ctx,
                SubagentRequest {
                    template_id: "critic".into(),
                    port_id: "review".into(),
                    mode,
                    allowed_tools_override,
                    max_steps_override: None,
                },
            )
            .await
        {
            Ok(res) => ToolExecutionOutcome::Ok {
                details: None,
                content: json!({
                    "subagent_id": res.subagent_id,
                    "outcome": res.outcome,
                }),
                raw_byte_len: 128,
                profile_patch: None,
                trust: TrustLevel::Trusted,
                attachments: Vec::new(),
            },
            Err(e) => ToolExecutionOutcome::Error {
                message: e.to_string(),
            },
        }
    }
}

#[tokio::test]
async fn e2e_subagent_cleanroom_warmfork_narrowing_budget_and_hitl_proxying() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let parent_provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![
            vec![
                ProviderEvent::ToolCallReady {
                    index: 0,
                    call_id: "c_fork".into(),
                    name: "spawn_critic".into(),
                    args: json!({"warm": true, "narrow_tools": ["propose_plan"]}),
                },
                ProviderEvent::Completed {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage::default(),
                },
            ],
            vec![
                ProviderEvent::TextDelta("Parent integrated approved critic output.".into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage::default(),
                },
            ],
        ],
    ));

    let critic_provider = Arc::new(ScriptedProvider::new(
        "critic_prov",
        vec![
            vec![
                ProviderEvent::ToolCallReady {
                    index: 0,
                    call_id: "c_child_plan".into(),
                    name: "propose_plan".into(),
                    args: json!({"shift_weeks": 2}),
                },
                ProviderEvent::Completed {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage::default(),
                },
            ],
            vec![
                ProviderEvent::TextDelta("Critic approved plan shift.".into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage::default(),
                },
            ],
        ],
    ));

    let plan_execs = Arc::new(AtomicUsize::new(0));
    let rt = BorrilRuntime::new(store, OutputHygiene::default());
    rt.register_provider(parent_provider.clone()).await;
    rt.register_provider(critic_provider.clone()).await;
    rt.register_tool("big_secret_read", Arc::new(BigSecretTool))
        .await;
    register_allowed(
        &rt,
        "propose_plan",
        Arc::new(PlanApprovalTool {
            exec_count: plan_execs.clone(),
        }),
    )
    .await;
    register_allowed(
        &rt,
        "spawn_critic",
        Arc::new(WarmForkCallerTool {
            runtime: rt.clone(),
        }),
    )
    .await;

    let mut parent_tpl = build_template();
    parent_tpl.tools.push(ToolSpec {
        name: "spawn_critic".into(),
        description: "Spawns critic subagent".into(),
        params_schema: json!({"type": "object"}),
        concurrency: ConcurrencyClass::Exclusive,
        trust: TrustLevel::Trusted,
        deferred: false,
    });
    parent_tpl.budget_policy.idle_evict_ms = 5_000;
    rt.register_template(parent_tpl).await.unwrap();
    rt.register_template(build_critic_template("critic_prov"))
        .await
        .unwrap();

    let parent_id = InstanceId::new("tutor", "parent_warm_1");
    rt.prewarm(&parent_id).await.unwrap();
    let synth_ctx = ActorContext {
        receipts: Default::default(),
        plan_mode: false,
        approved_by_person: false,
        attended: false,
        template_generation: 0,
        instance_id: parent_id.clone(),
        root_instance_id: parent_id.clone(),
        fence: 1,
        turn_id: "t_check".into(),
        root_turn_id: "t_check".into(),
        depth: 0,
        tool_call_id: None,
        tree_budget: Arc::new(ExecutionTreeBudget::new(4)),
        cancel: tokio_util::sync::CancellationToken::new(),
    };
    let denied = rt
        .spawn_subagent(
            &synth_ctx,
            SubagentRequest {
                template_id: "tutor".into(),
                port_id: "ask".into(),
                mode: SpawnMode::CleanRoom { brief: json!({}) },
                allowed_tools_override: None,
                max_steps_override: None,
            },
        )
        .await;
    assert!(matches!(
        denied,
        Err(RuntimeError::SubagentNotAllowed { .. })
    ));

    let deep_ctx = ActorContext {
        receipts: Default::default(),
        plan_mode: false,
        approved_by_person: false,
        attended: false,
        template_generation: 0,
        depth: 2,
        ..synth_ctx.clone()
    };
    let too_deep = rt
        .spawn_subagent(
            &deep_ctx,
            SubagentRequest {
                template_id: "critic".into(),
                port_id: "review".into(),
                mode: SpawnMode::CleanRoom { brief: json!({}) },
                allowed_tools_override: None,
                max_steps_override: None,
            },
        )
        .await;
    assert!(matches!(
        too_deep,
        Err(RuntimeError::SubagentDepthExceeded { .. })
    ));

    let tiny_budget = Arc::new(ExecutionTreeBudget::new(1));
    let tiny_ctx = ActorContext {
        receipts: Default::default(),
        plan_mode: false,
        approved_by_person: false,
        attended: false,
        template_generation: 0,
        tree_budget: tiny_budget.clone(),
        ..synth_ctx
    };
    let exhausted = rt
        .spawn_subagent(
            &tiny_ctx,
            SubagentRequest {
                template_id: "critic".into(),
                port_id: "review".into(),
                mode: SpawnMode::CleanRoom { brief: json!({}) },
                allowed_tools_override: None,
                max_steps_override: None,
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        exhausted.outcome,
        TurnOutcome::Failed {
            code: FailureCode::BudgetExhausted,
            ..
        }
    ));
    assert_eq!(
        tiny_budget.remaining(),
        1,
        "Root's final completion slot #1 MUST remain untouched!"
    );

    let (_, mut rx) = rt
        .dispatch(
            &parent_id,
            "ask",
            json!({"q": "review my physics derivation"}),
            Some(json!({"topic": "SHM"})),
            None,
        )
        .await
        .unwrap();

    let mut saw_subagent_suspended = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match rx.recv().await {
                Some(LiveStreamEvent::Host(HostEvent::SubagentProgress { status, .. }))
                    if status == "suspended" =>
                {
                    saw_subagent_suspended = true;
                }
                Some(LiveStreamEvent::Host(HostEvent::TurnSuspended { interaction, .. })) => {
                    assert_eq!(interaction.interaction_id, "plan_int_1");
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("expected proxied TurnSuspended from child Subagent");

    assert!(saw_subagent_suspended);
    assert_eq!(plan_execs.load(Ordering::SeqCst), 0);

    let _ = rt
        .resume(&parent_id, "plan_int_1", ResumeDecision::Approve)
        .await
        .unwrap();

    let (parent_text, parent_outcome) = wait_for_turn_finished(&mut rx).await;
    assert_eq!(parent_text, "Parent integrated approved critic output.");
    assert!(matches!(parent_outcome, TurnOutcome::Completed { .. }));
    assert_eq!(plan_execs.load(Ordering::SeqCst), 1);
    assert_eq!(
        rt.active_subagent_count(),
        0,
        "RAII PendingSpawnGuard must leave zero leaked active subagents"
    );

    let child_configs = critic_provider.seen_session_configs();
    assert_eq!(child_configs.len(), 1);
    assert_eq!(
        child_configs[0].prompt_cache_key.as_deref(),
        Some(parent_id.canonical().as_str())
    );
    let child_reqs = critic_provider.seen_requests();
    assert_eq!(child_reqs.len(), 2);
    assert_eq!(
        child_reqs[0].layer2_host_truth_baseline,
        json!({"topic": "SHM"})
    );
    assert!(
        child_reqs[0].layer3_messages.len() >= 2,
        "WarmFork must contain parent's prefix entries + child's brief"
    );
    let child_tool_names: Vec<&str> = child_reqs[0]
        .layer1_direct_tools
        .iter()
        .map(|t| t.name.as_str())
        .collect();
    assert_eq!(
        child_tool_names,
        vec!["propose_plan"],
        "allowed_tools_override must strictly narrow child's Layer 1 tools"
    );
}

struct DelayedLeaderProvider {
    call_counter: Arc<AtomicUsize>,
    timeline: Arc<std::sync::Mutex<Vec<String>>>,
}

struct DelayedLeaderSession {
    call_counter: Arc<AtomicUsize>,
    timeline: Arc<std::sync::Mutex<Vec<String>>>,
}

#[async_trait]
impl borril_providers::ModelProvider for DelayedLeaderProvider {
    fn id(&self) -> &str {
        "stagger_prov"
    }

    fn capabilities(&self, _model: &str) -> borril_providers::ProviderCapabilities {
        borril_providers::ProviderCapabilities {
            supports_ws_continuation: false,
            cache_mode: borril_providers::CacheMode::ExplicitBreakpoints,
            default_cache_ttl_secs: 300,
            idle_compaction_ttl_secs: Some(300),
            extended_cache_ttl_secs: None,
            max_cache_breakpoints: 4,
            supports_mid_convo_system_deltas: true,
            supports_incremental_tools: true,
            max_context_tokens: 128_000,
            max_output_tokens: 8_192,
        }
    }

    async fn open_session(
        &self,
        _cfg: borril_providers::SessionConfig,
    ) -> Result<Box<dyn borril_providers::ProviderSession>, borril_providers::ProviderError> {
        Ok(Box::new(DelayedLeaderSession {
            call_counter: self.call_counter.clone(),
            timeline: self.timeline.clone(),
        }))
    }
}

#[async_trait]
impl borril_providers::ProviderSession for DelayedLeaderSession {
    async fn stream(
        &mut self,
        _request: ProjectedRequest,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> Result<borril_providers::ProviderEventStream, borril_providers::ProviderError> {
        let idx = self.call_counter.fetch_add(1, Ordering::SeqCst);
        let timeline = self.timeline.clone();
        timeline.lock().unwrap().push(format!("stream_start_{idx}"));

        let stream = futures::stream::unfold((idx, 0u8, timeline), |(idx, step, tl)| async move {
            match step {
                0 => {
                    if idx == 0 {
                        tokio::time::sleep(Duration::from_millis(60)).await;
                        tl.lock().unwrap().push("leader_ttft".into());
                    }
                    Some((
                        ProviderEvent::TextDelta(format!("sibling_{idx}_ok")),
                        (idx, 1, tl),
                    ))
                }
                1 => Some((
                    ProviderEvent::Completed {
                        stop_reason: StopReason::EndTurn,
                        usage: TokenUsage::default(),
                    },
                    (idx, 2, tl),
                )),
                _ => None,
            }
        });
        Ok(Box::pin(stream))
    }

    async fn reset_continuation(&mut self, _reason: &str) {}
}

#[tokio::test]
async fn e2e_subagent_batch_prefix_cache_gate_staggers_siblings_until_leader_ttft() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let timeline = Arc::new(std::sync::Mutex::new(Vec::new()));
    let stagger_prov = Arc::new(DelayedLeaderProvider {
        call_counter: Arc::new(AtomicUsize::new(0)),
        timeline: timeline.clone(),
    });
    let parent_prov = Arc::new(ScriptedProvider::new("scripted", vec![]));

    let rt = BorrilRuntime::new(store, OutputHygiene::default());
    rt.register_provider(parent_prov).await;
    rt.register_provider(stagger_prov).await;
    rt.register_tool("big_secret_read", Arc::new(BigSecretTool))
        .await;
    register_allowed(
        &rt,
        "propose_plan",
        Arc::new(PlanApprovalTool {
            exec_count: Arc::new(AtomicUsize::new(0)),
        }),
    )
    .await;
    let mut parent_tpl = build_template();
    parent_tpl.budget_policy.idle_evict_ms = 60_000;
    rt.register_template(parent_tpl).await.unwrap();
    rt.register_template(build_critic_template("stagger_prov"))
        .await
        .unwrap();

    let batch_parent_id = InstanceId::new("tutor", "batch_parent");
    let parent_ctx = ActorContext {
        receipts: Default::default(),
        plan_mode: false,
        approved_by_person: false,
        attended: false,
        template_generation: 0,
        instance_id: batch_parent_id.clone(),
        root_instance_id: batch_parent_id,
        fence: 1,
        turn_id: "t_batch".into(),
        root_turn_id: "t_batch".into(),
        depth: 0,
        tool_call_id: None,
        tree_budget: Arc::new(ExecutionTreeBudget::new(16)),
        cancel: tokio_util::sync::CancellationToken::new(),
    };

    let reqs = (0..3)
        .map(|i| SubagentRequest {
            template_id: "critic".into(),
            port_id: "review".into(),
            mode: SpawnMode::CleanRoom {
                brief: json!({"shard": i}),
            },
            allowed_tools_override: None,
            max_steps_override: None,
        })
        .collect();

    rt.prewarm(&parent_ctx.instance_id).await.unwrap();
    let results = rt
        .spawn_subagent_batch(&parent_ctx, reqs, Duration::from_secs(30))
        .await
        .unwrap();

    assert_eq!(results.len(), 3);
    let events = timeline.lock().unwrap().clone();
    for r in &results {
        assert!(
            matches!(r.outcome, TurnOutcome::Completed { .. }),
            "every sibling completes, got {:?}; timeline: {events:?}",
            r.outcome
        );
    }
    assert_eq!(rt.active_subagent_count(), 0);

    assert_eq!(events[0], "stream_start_0");
    assert_eq!(
        events[1], "leader_ttft",
        "followers MUST wait for leader TTFT before calling stream(), got: {events:?}"
    );
    assert!(events[2..].contains(&"stream_start_1".to_string()));
    assert!(events[2..].contains(&"stream_start_2".to_string()));
}

#[tokio::test]
async fn e2e_concurrent_cold_hydration_and_idempotent_dispatch_never_fail() {
    concurrent_cold_hydration_and_idempotent_dispatch_never_fail(Arc::new(
        SqliteStore::open_in_memory().unwrap(),
    ))
    .await;
}

#[cfg(feature = "postgres")]
mod on_postgres {
    use super::*;

    async fn with_postgres<F, Fut>(scenario: F)
    where
        F: FnOnce(Arc<dyn BorrilStore>) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let Some(url) = crate::pg_support::url() else {
            return;
        };
        let schema = crate::pg_support::PgSchema::new(&url);
        scenario(Arc::new(schema.open().await)).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn e2e_postgres_streaming_turns_hibernate_and_rehydrate() {
        with_postgres(streaming_fence_scrubber_and_zero_ram_hibernation).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn e2e_postgres_boot_reaper_and_vault_recall() {
        with_postgres(boot_crash_reaper_and_isolated_vault_with_citation_boost).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn e2e_postgres_concurrent_cold_hydration_and_idempotent_dispatch() {
        with_postgres(concurrent_cold_hydration_and_idempotent_dispatch_never_fail).await;
    }
}

async fn concurrent_cold_hydration_and_idempotent_dispatch_never_fail(store: Arc<dyn BorrilStore>) {
    let scripts: Vec<Vec<ProviderEvent>> = (0..8)
        .map(|i| {
            vec![
                ProviderEvent::TextDelta(format!("reply_{i}")),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage {
                        input_tokens: 20,
                        output_tokens: 5,
                        ..Default::default()
                    },
                },
            ]
        })
        .collect();
    let provider = Arc::new(ScriptedProvider::new("scripted", scripts));

    let rt = BorrilRuntime::new(store, OutputHygiene::default());
    rt.register_provider(provider).await;
    rt.register_tool("big_secret_read", Arc::new(BigSecretTool))
        .await;
    register_allowed(
        &rt,
        "propose_plan",
        Arc::new(PlanApprovalTool {
            exec_count: Arc::new(AtomicUsize::new(0)),
        }),
    )
    .await;
    let mut tpl = build_template();
    tpl.budget_policy.idle_evict_ms = 5_000;
    rt.register_template(tpl).await.unwrap();

    let id = InstanceId::new("tutor", "concurrent_cold:u1");
    let mut futs = Vec::new();
    for i in 0..8usize {
        let rt_c = rt.clone();
        let id_c = id.clone();
        futs.push(tokio::spawn(async move {
            if i % 2 == 0 {
                rt_c.prewarm(&id_c).await.unwrap();
                None
            } else {
                let key = if i == 1 || i == 3 {
                    Some("shared-idemp-key")
                } else {
                    None
                };
                let payload = if key.is_some() {
                    json!({"i": 1})
                } else {
                    json!({"i": i})
                };
                let h = rt_c
                    .dispatch_with_meta(&id_c, "ask", payload, None, key)
                    .await
                    .unwrap();
                Some((i, h.turn_id, h.deduplicated))
            }
        }));
    }

    let mut idemp_turns = Vec::new();
    for f in futs {
        if let Some((i, tid, dedup)) = f.await.unwrap()
            && (i == 1 || i == 3)
        {
            idemp_turns.push((tid, dedup));
        }
    }
    assert_eq!(idemp_turns.len(), 2);
    assert_eq!(
        idemp_turns[0].0, idemp_turns[1].0,
        "duplicate idempotency_key MUST return the exact same canonical turn_id (A5 fix!)"
    );
    assert!(idemp_turns[0].1 ^ idemp_turns[1].1);
}

#[tokio::test]
async fn e2e_true_awaited_drainage_evicts_idle_prewarmed_and_active_actors() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![vec![
            ProviderEvent::TextDelta("done".into()),
            ProviderEvent::Completed {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]],
    ));

    let rt = BorrilRuntime::new(store.clone(), OutputHygiene::default());
    rt.register_provider(provider).await;
    rt.register_tool("big_secret_read", Arc::new(BigSecretTool))
        .await;
    register_allowed(
        &rt,
        "propose_plan",
        Arc::new(PlanApprovalTool {
            exec_count: Arc::new(AtomicUsize::new(0)),
        }),
    )
    .await;
    let mut tpl = build_template();
    tpl.budget_policy.idle_evict_ms = 60_000;
    rt.register_template(tpl).await.unwrap();

    let idle_id = InstanceId::new("tutor", "drain_idle:1");
    let used_id = InstanceId::new("tutor", "drain_used:2");

    rt.prewarm(&idle_id).await.unwrap();
    let (_, mut rx) = rt
        .dispatch(&used_id, "ask", json!({"q": "hi"}), None, None)
        .await
        .unwrap();
    let _ = wait_for_turn_finished(&mut rx).await;

    assert_eq!(rt.resident_count().await, 2);

    let drained = rt.shutdown_with_timeout(Duration::from_secs(3)).await;
    assert!(drained, "shutdown_with_timeout should drain cleanly");
    assert_eq!(rt.resident_count().await, 0);

    let insp_idle = store.inspect_instance(&idle_id).await.unwrap().unwrap();
    let insp_used = store.inspect_instance(&used_id).await.unwrap().unwrap();
    assert_eq!(insp_idle.lifecycle, "hibernated");
    assert_eq!(insp_used.lifecycle, "hibernated");

    let err = rt
        .dispatch(&idle_id, "ask", json!({"q": "too late"}), None, None)
        .await
        .err()
        .expect("dispatch during drain must fail");
    assert!(matches!(err, RuntimeError::Draining));
}

#[tokio::test]
async fn e2e_suspended_turn_mailbox_settles_on_resume_and_never_resurrects() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let exec_count = Arc::new(AtomicUsize::new(0));
    let provider = Arc::new(ScriptedProvider::new(
        "scripted",
        vec![
            vec![
                ProviderEvent::ToolCallReady {
                    index: 0,
                    call_id: "c_susp_mb".into(),
                    name: "propose_plan".into(),
                    args: json!({"shift_weeks": 1}),
                },
                ProviderEvent::Completed {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage::default(),
                },
            ],
            vec![
                ProviderEvent::TextDelta("Completed cleanly.".into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage::default(),
                },
            ],
        ],
    ));

    let rt = BorrilRuntime::new(store.clone(), OutputHygiene::default());
    rt.register_provider(provider).await;
    rt.register_tool("big_secret_read", Arc::new(BigSecretTool))
        .await;
    register_allowed(
        &rt,
        "propose_plan",
        Arc::new(PlanApprovalTool {
            exec_count: exec_count.clone(),
        }),
    )
    .await;
    rt.register_template(build_template()).await.unwrap();

    let id = InstanceId::new("tutor", "mb_settle:u1");
    let (_, mut rx) = rt
        .dispatch(&id, "ask", json!({"q": "shift"}), None, None)
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(LiveStreamEvent::Host(HostEvent::TurnSuspended { .. })) = rx.recv().await {
                break;
            }
        }
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(!rt.is_resident(&id).await);

    let mut rx2 = rt
        .resume(&id, "plan_int_1", ResumeDecision::Approve)
        .await
        .unwrap();
    let _ = wait_for_turn_finished(&mut rx2).await;

    let insp = rt.inspect(&id).await.unwrap().unwrap();
    assert_eq!(insp.mailbox_queued, 0);
    assert_eq!(insp.mailbox_claimed, 0);
}

#[tokio::test]
async fn e2e_sqlite_additive_migration_from_v01_schema_and_lossless_event_subscription() {
    let db_path = std::env::temp_dir().join(format!(
        "borril_legacy_mig_{}.db",
        uuid::Uuid::new_v4().simple()
    ));
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE mailbox (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                instance_id TEXT NOT NULL,
                idempotency_key TEXT,
                envelope_json TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'queued',
                created_at_ms INTEGER NOT NULL
            );
            CREATE TABLE traces (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                instance_id TEXT NOT NULL,
                turn_id TEXT NOT NULL,
                root_turn_id TEXT NOT NULL,
                step_index INTEGER NOT NULL,
                event_type TEXT NOT NULL,
                provider TEXT,
                model TEXT,
                tokens_in INTEGER NOT NULL DEFAULT 0,
                tokens_cached INTEGER NOT NULL DEFAULT 0,
                tokens_cache_write INTEGER NOT NULL DEFAULT 0,
                tokens_out INTEGER NOT NULL DEFAULT 0,
                latency_ms INTEGER NOT NULL DEFAULT 0,
                payload_json TEXT NOT NULL,
                created_at_ms INTEGER NOT NULL
            );",
        )
        .unwrap();
    }
    let migrated = SqliteStore::open_file(&db_path).expect("v0.1 DB must migrate cleanly");
    let _ = migrated.checkpoint_wal().await;
    let _ = std::fs::remove_file(&db_path);

    let bus = borril_runtime::EventBus::new();
    let mut sub = bus.subscribe();
    bus.emit_host(HostEvent::TurnStarted {
        turn_id: "t1".into(),
        port_id: "ask".into(),
    });
    bus.emit_delta("t1".into(), 1, "Hello ".into());
    bus.emit_delta("t1".into(), 1, "world!".into());
    bus.emit_host(HostEvent::TurnFinished {
        turn_id: "t1".into(),
        outcome: TurnOutcome::Completed {
            output: json!("Hello world!"),
            usage: TokenUsage::default(),
        },
        cost: None,
    });

    let mut deltas = String::new();
    let mut saw_started = false;
    let mut saw_finished = false;
    for _ in 0..4 {
        match sub.recv().await.unwrap() {
            LiveStreamEvent::TextDelta { delta, .. } => deltas.push_str(&delta),
            LiveStreamEvent::Host(HostEvent::TurnStarted { .. }) => saw_started = true,
            LiveStreamEvent::Host(HostEvent::TurnFinished { .. }) => saw_finished = true,
            _ => {}
        }
    }
    assert!(saw_started);
    assert!(saw_finished);
    assert_eq!(
        deltas, "Hello world!",
        "TextDelta with seq >= host.seq must never be dropped"
    );
}

#[tokio::test]
async fn e2e_compaction_threshold_and_rehydration_advances_checkpoint_seq() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let primary = Arc::new(ScriptedProvider::new(
        "primary",
        vec![
            vec![
                ProviderEvent::TextDelta("First long answer discussing Newtonian mechanics and orbital energy conservation in detail.".into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage {
                        input_tokens: 120,
                        output_tokens: 40,
                        ..Default::default()
                    },
                },
            ],
            vec![
                ProviderEvent::TextDelta(
                    "<summary>Compacted summary: covered Newtonian orbital energy.</summary>".into(),
                ),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage {
                        input_tokens: 10,
                        cached_read_tokens: 110,
                        output_tokens: 12,
                        ..Default::default()
                    },
                },
            ],
            vec![
                ProviderEvent::TextDelta("Second answer using compacted context.".into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage {
                        input_tokens: 60,
                        output_tokens: 15,
                        ..Default::default()
                    },
                },
            ],
            vec![
                ProviderEvent::TextDelta("Third answer after cold rehydration.".into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage {
                        input_tokens: 75,
                        output_tokens: 12,
                        ..Default::default()
                    },
                },
            ],
        ],
    ));
    let utility = Arc::new(ScriptedProvider::new("utility", vec![]));

    let rt = BorrilRuntime::new(store.clone(), OutputHygiene::default());
    rt.register_provider(primary.clone()).await;
    rt.register_provider(utility.clone()).await;

    let mut tpl = build_template();
    tpl.tools.clear();
    tpl.allowed_subagents.clear();
    tpl.model_policy = ModelPolicy {
        primary: ModelRef {
            provider: "primary".into(),
            model: "mock-primary".into(),
            reasoning_effort: None,
        },
        utility: Some(ModelRef {
            provider: "utility".into(),
            model: "mock-mini".into(),
            reasoning_effort: None,
        }),
        fallback: None,
        switchable: Vec::new(),
    };
    tpl.budget_policy = BudgetPolicy {
        max_context_tokens: 165,
        compact_reserve_tokens: 50,
        compact_keep_recent_tokens: 10,
        compact_ahead_percent: 0,
        compaction_enabled: true,
        idle_evict_ms: 80,
        ..Default::default()
    };
    rt.register_template(tpl).await.unwrap();

    let id = InstanceId::new("tutor", "compact-threshold-1");

    let (_, mut rx1) = rt
        .dispatch(
            &id,
            "ask",
            json!({"message": "Explain orbital energy conservation"}),
            None,
            None,
        )
        .await
        .unwrap();
    let (t1, out1) = wait_for_turn_finished(&mut rx1).await;
    assert!(t1.contains("Newtonian mechanics"));
    assert!(matches!(out1, TurnOutcome::Completed { .. }));

    let (_, mut rx2) = rt
        .dispatch(
            &id,
            "ask",
            json!({"message": "Now derive escape velocity"}),
            None,
            None,
        )
        .await
        .unwrap();
    let (t2, out2) = wait_for_turn_finished(&mut rx2).await;
    assert_eq!(t2, "Second answer using compacted context.");
    assert!(matches!(out2, TurnOutcome::Completed { .. }));

    assert!(
        utility.seen_session_configs().is_empty(),
        "a warm cache keeps the summary on the conversation's model"
    );
    let prim_cfgs = primary.seen_session_configs();
    let summary_cfg = prim_cfgs.last().expect("summary session");
    assert_eq!(
        summary_cfg.prompt_cache_key.as_deref(),
        Some(id.canonical().as_str())
    );
    assert_eq!(
        summary_cfg.cache_retention,
        borril_providers::CacheRetention::Standard
    );

    let insp = rt.inspect(&id).await.unwrap().expect("instance exists");
    assert!(
        insp.checkpoint_seq > 0,
        "checkpoint_seq must advance on compaction"
    );
    assert_eq!(
        insp.compaction_summary.as_deref(),
        Some("Compacted summary: covered Newtonian orbital energy.")
    );

    let prim_reqs = primary.seen_requests();
    assert_eq!(prim_reqs.len(), 3);
    assert_eq!(
        &prim_reqs[1].layer3_messages[..prim_reqs[0].layer3_messages.len()],
        prim_reqs[0].layer3_messages.as_slice(),
        "the summary request extends the last turn's request"
    );
    assert_eq!(
        prim_reqs[2].compaction_summary.as_deref(),
        Some("Compacted summary: covered Newtonian orbital energy.")
    );
    assert!(
        prim_reqs[2]
            .layer3_messages
            .iter()
            .all(|m| m.seq > insp.checkpoint_seq),
        "projected Layer 3 must only include entries strictly after checkpoint_seq"
    );

    wait_until_hibernated(&rt, &id).await;

    let (_, mut rx3) = rt
        .dispatch(
            &id,
            "ask",
            json!({"message": "Quick follow-up"}),
            None,
            None,
        )
        .await
        .unwrap();
    let (t3, out3) = wait_for_turn_finished(&mut rx3).await;
    assert_eq!(t3, "Third answer after cold rehydration.");
    assert!(matches!(out3, TurnOutcome::Completed { .. }));

    let prim_reqs = primary.seen_requests();
    assert_eq!(prim_reqs.len(), 4);
    assert_eq!(
        prim_reqs[3].compaction_summary.as_deref(),
        Some("Compacted summary: covered Newtonian orbital energy.")
    );
    assert!(
        prim_reqs[3]
            .layer3_messages
            .iter()
            .all(|m| m.seq > insp.checkpoint_seq)
    );
}

fn scripted_answer(text: &str) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::TextDelta(text.into()),
        ProviderEvent::Completed {
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
        },
    ]
}

#[tokio::test]
async fn e2e_background_compaction_summarizes_a_warm_turn_and_survives_hibernation() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let long_answer = "Orbital energy is conserved because gravity is a central force. ".repeat(12);
    let primary = Arc::new(ScriptedProvider::new(
        "primary",
        vec![
            scripted_answer(&long_answer),
            scripted_answer(&"In one line: no torque, no energy loss. ".repeat(5)),
            scripted_answer("<summary>Background summary of orbital energy.</summary>"),
            scripted_answer("Third answer on the summary."),
        ],
    ));
    let utility = Arc::new(ScriptedProvider::new("utility", vec![]));

    let rt = BorrilRuntime::new(store.clone(), OutputHygiene::default());
    rt.register_provider(primary.clone()).await;
    rt.register_provider(utility.clone()).await;

    let mut tpl = build_template();
    tpl.tools.clear();
    tpl.allowed_subagents.clear();
    tpl.model_policy = ModelPolicy {
        primary: ModelRef {
            provider: "primary".into(),
            model: "mock-primary".into(),
            reasoning_effort: None,
        },
        utility: Some(ModelRef {
            provider: "utility".into(),
            model: "mock-mini".into(),
            reasoning_effort: None,
        }),
        fallback: None,
        switchable: Vec::new(),
    };
    tpl.budget_policy = BudgetPolicy {
        max_context_tokens: 400,
        compact_reserve_tokens: 50,
        compact_keep_recent_tokens: 10,
        compact_ahead_percent: 30,
        compaction_enabled: true,
        idle_evict_ms: 80,
        ..Default::default()
    };
    rt.register_template(tpl).await.unwrap();
    let id = InstanceId::new("tutor", "background-compaction-1");

    for message in ["Explain orbital energy", "And in one line?"] {
        let (_, mut rx) = rt
            .dispatch(&id, "ask", json!({ "message": message }), None, None)
            .await
            .unwrap();
        let (_, outcome) = wait_for_turn_finished(&mut rx).await;
        assert!(matches!(outcome, TurnOutcome::Completed { .. }));
    }

    let deadline = Instant::now() + Duration::from_secs(5);
    let checkpoint = loop {
        let insp = rt.inspect(&id).await.unwrap().expect("instance exists");
        if insp.checkpoint_seq > 0 {
            break insp;
        }
        assert!(
            Instant::now() < deadline,
            "background summary never applied"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert_eq!(
        checkpoint.compaction_summary.as_deref(),
        Some("Background summary of orbital energy.")
    );
    assert!(utility.seen_session_configs().is_empty());

    let reqs = primary.seen_requests();
    assert_eq!(reqs.len(), 3);
    assert!(
        reqs[1].compaction_summary.is_none(),
        "the second turn never waited"
    );
    assert_eq!(
        &reqs[2].layer3_messages[..reqs[1].layer3_messages.len()],
        reqs[1].layer3_messages.as_slice(),
        "the background summary request extends the turn that just ran"
    );
    let summary_cfg = primary
        .seen_session_configs()
        .pop()
        .expect("summary session");
    assert_eq!(
        summary_cfg.prompt_cache_key.as_deref(),
        Some(id.canonical().as_str())
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    while rt.is_resident(&id).await {
        assert!(Instant::now() < deadline, "instance never hibernated");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let (_, mut rx) = rt
        .dispatch(
            &id,
            "ask",
            json!({"message": "Quick follow-up"}),
            None,
            None,
        )
        .await
        .unwrap();
    let (text, _) = wait_for_turn_finished(&mut rx).await;
    assert_eq!(text, "Third answer on the summary.");
    let reqs = primary.seen_requests();
    assert_eq!(reqs.len(), 4);
    assert_eq!(
        reqs[3].compaction_summary.as_deref(),
        Some("Background summary of orbital energy."),
        "the summary was persisted before the instance hibernated"
    );
    assert!(
        reqs[3]
            .layer3_messages
            .iter()
            .all(|m| m.seq > checkpoint.checkpoint_seq)
    );
    rt.shutdown().await;
}

#[tokio::test]
async fn e2e_compaction_overflow_one_shot_compact_and_retry() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let primary = Arc::new(ScriptedProvider::new(
        "primary",
        vec![
            vec![
                ProviderEvent::TextDelta("Turn 1 complete.".into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage {
                        input_tokens: 30,
                        output_tokens: 10,
                        ..Default::default()
                    },
                },
            ],
            vec![ProviderEvent::Error(
                borril_providers::ProviderError::ContextOverflow {
                    limit_tokens: Some(4096),
                    detail: "prompt too long".into(),
                },
            )],
            vec![ProviderEvent::Error(
                borril_providers::ProviderError::TransientNetwork {
                    detail: "primary also unavailable".into(),
                },
            )],
            vec![
                ProviderEvent::TextDelta("Recovered after overflow compaction!".into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage {
                        input_tokens: 25,
                        output_tokens: 10,
                        ..Default::default()
                    },
                },
            ],
        ],
    ));
    let utility = Arc::new(ScriptedProvider::new(
        "utility",
        vec![vec![ProviderEvent::Error(
            borril_providers::ProviderError::TransientNetwork {
                detail: "utility temporarily unavailable".into(),
            },
        )]],
    ));

    let rt = BorrilRuntime::new(store.clone(), OutputHygiene::default());
    rt.register_provider(primary.clone()).await;
    rt.register_provider(utility.clone()).await;

    let mut tpl = build_template();
    tpl.tools.clear();
    tpl.allowed_subagents.clear();
    tpl.model_policy = ModelPolicy {
        primary: ModelRef {
            provider: "primary".into(),
            model: "mock-primary".into(),
            reasoning_effort: None,
        },
        utility: Some(ModelRef {
            provider: "utility".into(),
            model: "mock-mini".into(),
            reasoning_effort: None,
        }),
        fallback: None,
        switchable: Vec::new(),
    };
    tpl.budget_policy = BudgetPolicy {
        max_context_tokens: 128_000,
        compact_reserve_tokens: 16_000,
        compact_keep_recent_tokens: 10,
        compact_ahead_percent: 0,
        compaction_enabled: true,
        idle_evict_ms: 5_000,
        ..Default::default()
    };
    rt.register_template(tpl).await.unwrap();

    let id = InstanceId::new("tutor", "compact-overflow-1");
    let (_, mut rx1) = rt
        .dispatch(
            &id,
            "ask",
            json!({"message": "Initial question about waves"}),
            None,
            None,
        )
        .await
        .unwrap();
    let (_, out1) = wait_for_turn_finished(&mut rx1).await;
    assert!(matches!(out1, TurnOutcome::Completed { .. }));

    let (_, mut rx2) = rt
        .dispatch(
            &id,
            "ask",
            json!({"message": "Second question triggering overflow"}),
            None,
            None,
        )
        .await
        .unwrap();
    let (text2, out2) = wait_for_turn_finished(&mut rx2).await;
    assert_eq!(text2, "Recovered after overflow compaction!");
    assert!(matches!(out2, TurnOutcome::Completed { .. }));

    let insp = rt.inspect(&id).await.unwrap().expect("instance exists");
    assert!(insp.checkpoint_seq > 0);
    let summary = insp
        .compaction_summary
        .expect("deterministic fallback summary persisted");
    assert!(summary.contains("Initial question about waves"));
    assert_eq!(utility.seen_session_configs().len(), 1);
    assert_eq!(
        primary.seen_requests().len(),
        4,
        "the conversation model retries the transcript"
    );
    let transcript_cfg = primary
        .seen_session_configs()
        .pop()
        .expect("transcript session");
    assert_eq!(
        transcript_cfg.cache_retention,
        borril_providers::CacheRetention::None
    );
}

#[tokio::test]
async fn e2e_model_policy_fallback_failover_and_trace_accounting() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let primary = Arc::new(ScriptedProvider::new(
        "primary-prov",
        vec![vec![ProviderEvent::Error(
            borril_providers::ProviderError::TransientNetwork {
                detail: "primary model overloaded".into(),
            },
        )]],
    ));
    let fallback = Arc::new(ScriptedProvider::new(
        "fallback-prov",
        vec![vec![
            ProviderEvent::TextDelta("Answered by fallback provider!".into()),
            ProviderEvent::Completed {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage {
                    input_tokens: 1_000,
                    output_tokens: 500,
                    ..Default::default()
                },
            },
        ]],
    ));

    let rt = BorrilRuntime::new(store.clone(), OutputHygiene::default());
    rt.register_provider(primary.clone()).await;
    rt.register_provider(fallback.clone()).await;
    rt.register_pricing(
        "fallback-model-v2",
        borril_providers::ModelPricing {
            input_per_mtok_usd: 2.0,
            cached_read_per_mtok_usd: 0.2,
            cache_write_per_mtok_usd: 2.5,
            output_per_mtok_usd: 8.0,
            ..borril_providers::ModelPricing::FREE
        },
    );

    let mut tpl = build_template();
    tpl.tools.clear();
    tpl.allowed_subagents.clear();
    tpl.budget_policy.max_model_retries = 0;
    tpl.model_policy = ModelPolicy {
        primary: ModelRef {
            provider: "primary-prov".into(),
            model: "primary-model-v1".into(),
            reasoning_effort: None,
        },
        utility: None,
        fallback: Some(ModelRef {
            provider: "fallback-prov".into(),
            model: "fallback-model-v2".into(),
            reasoning_effort: Some(ReasoningEffort::Medium),
        }),
        switchable: Vec::new(),
    };
    rt.register_template(tpl).await.unwrap();

    let id = InstanceId::new("tutor", "fallback-1");
    let (turn_id, mut rx) = rt
        .dispatch(&id, "ask", json!({"message": "Test failover"}), None, None)
        .await
        .unwrap();
    let (text, outcome) = wait_for_turn_finished(&mut rx).await;
    assert_eq!(text, "Answered by fallback provider!");
    assert!(matches!(outcome, TurnOutcome::Completed { .. }));

    assert_eq!(primary.open_session_count(), 1);
    assert_eq!(fallback.open_session_count(), 1);
    assert_eq!(
        fallback.seen_session_configs()[0].model,
        "fallback-model-v2"
    );
    assert_eq!(
        fallback.seen_requests()[0].reasoning_effort,
        Some(ReasoningEffort::Medium)
    );

    let traces = rt
        .query_traces(&TraceQuery {
            turn_id: Some(turn_id),
            limit: 10,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(traces.len(), 1);
    assert_eq!(traces[0].provider.as_deref(), Some("fallback-prov"));
    assert_eq!(traces[0].model.as_deref(), Some("fallback-model-v2"));
    assert!(traces[0].cost_microdollars > 0);
}

#[tokio::test]
async fn e2e_hooks_provider_overrides_tool_edit_deny_suspend_and_after_tool() {
    use borril_providers::{
        CacheMode, ModelProvider, ProviderCapabilities, ProviderError, ProviderEventStream,
        ProviderRequestOverrides, ProviderSession, SessionConfig,
    };
    use std::collections::VecDeque;
    use std::sync::Mutex as StdMutex;
    use tokio_util::sync::CancellationToken;

    struct OverrideCapturingProvider {
        scripts: Arc<StdMutex<VecDeque<Vec<ProviderEvent>>>>,
        seen_overrides: Arc<StdMutex<Vec<ProviderRequestOverrides>>>,
        seen_requests: Arc<StdMutex<Vec<ProjectedRequest>>>,
    }

    struct OverrideCapturingSession {
        scripts: Arc<StdMutex<VecDeque<Vec<ProviderEvent>>>>,
        seen_overrides: Arc<StdMutex<Vec<ProviderRequestOverrides>>>,
        seen_requests: Arc<StdMutex<Vec<ProjectedRequest>>>,
    }

    #[async_trait]
    impl ModelProvider for OverrideCapturingProvider {
        fn id(&self) -> &str {
            "override-prov"
        }

        fn capabilities(&self, _model: &str) -> ProviderCapabilities {
            ProviderCapabilities {
                supports_ws_continuation: false,
                cache_mode: CacheMode::ExplicitBreakpoints,
                default_cache_ttl_secs: 300,
                idle_compaction_ttl_secs: Some(300),
                extended_cache_ttl_secs: None,
                max_cache_breakpoints: 4,
                supports_mid_convo_system_deltas: true,
                supports_incremental_tools: true,
                max_context_tokens: 128_000,
                max_output_tokens: 8_192,
            }
        }

        async fn open_session(
            &self,
            _cfg: SessionConfig,
        ) -> Result<Box<dyn ProviderSession>, ProviderError> {
            Ok(Box::new(OverrideCapturingSession {
                scripts: self.scripts.clone(),
                seen_overrides: self.seen_overrides.clone(),
                seen_requests: self.seen_requests.clone(),
            }))
        }
    }

    #[async_trait]
    impl ProviderSession for OverrideCapturingSession {
        async fn stream(
            &mut self,
            request: ProjectedRequest,
            cancel: CancellationToken,
        ) -> Result<ProviderEventStream, ProviderError> {
            self.stream_with_overrides(request, ProviderRequestOverrides::default(), cancel)
                .await
        }

        async fn stream_with_overrides(
            &mut self,
            request: ProjectedRequest,
            overrides: ProviderRequestOverrides,
            _cancel: CancellationToken,
        ) -> Result<ProviderEventStream, ProviderError> {
            self.seen_requests.lock().unwrap().push(request);
            self.seen_overrides.lock().unwrap().push(overrides);
            let events = self.scripts.lock().unwrap().pop_front().unwrap_or_else(|| {
                vec![ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage::default(),
                }]
            });
            Ok(Box::pin(futures::stream::iter(events)))
        }

        async fn reset_continuation(&mut self, _reason: &str) {}
    }

    struct EchoArgTool {
        invocations: Arc<StdMutex<Vec<(Value, bool)>>>,
    }

    #[async_trait]
    impl ToolHandler for EchoArgTool {
        async fn execute(
            &self,
            _ctx: &ActorContext,
            args: Value,
            approved: bool,
        ) -> ToolExecutionOutcome {
            self.invocations
                .lock()
                .unwrap()
                .push((args.clone(), approved));
            let content = json!({ "echoed": args, "approved": approved });
            let raw_byte_len = content.to_string().len();
            ToolExecutionOutcome::Ok {
                details: None,
                content,
                raw_byte_len,
                profile_patch: None,
                trust: TrustLevel::Trusted,
                attachments: Vec::new(),
            }
        }
    }

    struct TestHooks;

    #[async_trait]
    impl HookHandler for TestHooks {
        async fn before_provider_request(
            &self,
            _input: BeforeProviderRequestInput,
        ) -> Option<ProviderRequestOverrides> {
            let mut extra_body = serde_json::Map::new();
            extra_body.insert("seed".into(), json!(42));
            Some(ProviderRequestOverrides {
                extra_body,
                extra_headers: vec![("x-borril-hook".into(), "active".into())],
                reasoning_effort: Some(ReasoningEffort::High),
                ..Default::default()
            })
        }

        async fn before_tool(&self, input: BeforeToolInput) -> BeforeToolDecision {
            match input.call_id.as_str() {
                "call_edit" => BeforeToolDecision::EditArgs {
                    args: json!({ "val": "edited_by_hook" }),
                },
                "call_deny" => BeforeToolDecision::Deny {
                    reason: "blocked by policy hook".into(),
                },
                "call_susp" if !input.approved => BeforeToolDecision::Suspend {
                    interaction: PendingInteraction {
                        interaction_id: "hook_int_1".into(),
                        kind: "hook_gate".into(),
                        prompt: "Approve hooked tool?".into(),
                        payload: input.args,
                        on_steer: OnSteerPolicy::Keep,
                    },
                },
                _ => BeforeToolDecision::Allow,
            }
        }

        async fn after_tool(
            &self,
            _input: AfterToolInput,
            outcome: ToolExecutionOutcome,
        ) -> ToolExecutionOutcome {
            match outcome {
                ToolExecutionOutcome::Ok {
                    mut content,
                    profile_patch,
                    trust,
                    ..
                } => {
                    if let Some(obj) = content.as_object_mut() {
                        obj.insert("after_hook".into(), json!(true));
                    }
                    let raw_byte_len = content.to_string().len();
                    ToolExecutionOutcome::Ok {
                        details: None,
                        content,
                        raw_byte_len,
                        profile_patch,
                        trust,
                        attachments: Vec::new(),
                    }
                }
                other => other,
            }
        }
    }

    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let seen_overrides = Arc::new(StdMutex::new(Vec::new()));
    let seen_requests = Arc::new(StdMutex::new(Vec::new()));
    let provider = Arc::new(OverrideCapturingProvider {
        scripts: Arc::new(StdMutex::new(VecDeque::from(vec![
            vec![
                ProviderEvent::ToolCallReady {
                    index: 0,
                    call_id: "call_edit".into(),
                    name: "echo_read".into(),
                    args: json!({ "val": "original" }),
                },
                ProviderEvent::ToolCallReady {
                    index: 1,
                    call_id: "call_deny".into(),
                    name: "echo_read".into(),
                    args: json!({ "val": "should_not_run" }),
                },
                ProviderEvent::ToolCallReady {
                    index: 2,
                    call_id: "call_susp".into(),
                    name: "echo_read".into(),
                    args: json!({ "val": "needs_approval" }),
                },
                ProviderEvent::Completed {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage::default(),
                },
            ],
            vec![
                ProviderEvent::TextDelta("All hook decisions settled!".into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage::default(),
                },
            ],
        ]))),
        seen_overrides: seen_overrides.clone(),
        seen_requests: seen_requests.clone(),
    });

    let invocations = Arc::new(StdMutex::new(Vec::new()));
    let rt = BorrilRuntime::new(store.clone(), OutputHygiene::default());
    rt.register_provider(provider).await;
    rt.register_tool(
        "echo_read",
        Arc::new(EchoArgTool {
            invocations: invocations.clone(),
        }),
    )
    .await;
    rt.register_hooks(Arc::new(TestHooks)).await;

    let mut tpl = build_template();
    tpl.allowed_subagents.clear();
    tpl.model_policy = ModelPolicy {
        primary: ModelRef {
            provider: "override-prov".into(),
            model: "override-model".into(),
            reasoning_effort: None,
        },
        utility: None,
        fallback: None,
        switchable: Vec::new(),
    };
    tpl.tools = vec![ToolSpec {
        name: "echo_read".into(),
        description: "Read-only echo".into(),
        params_schema: json!({"type": "object"}),
        concurrency: ConcurrencyClass::ReadOnlyParallel,
        trust: TrustLevel::Trusted,
        deferred: false,
    }];
    rt.register_template(tpl).await.unwrap();

    let id = InstanceId::new("tutor", "hooks-tools-1");
    let (_, mut rx) = rt
        .dispatch(
            &id,
            "ask",
            json!({"message": "Run hooked tools"}),
            None,
            None,
        )
        .await
        .unwrap();

    let suspended_int = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match rx.recv().await {
                Some(LiveStreamEvent::Host(HostEvent::TurnSuspended { interaction, .. })) => {
                    return interaction;
                }
                Some(_) => {}
                None => panic!("stream closed before TurnSuspended"),
            }
        }
    })
    .await
    .expect("timed out waiting for TurnSuspended");
    assert_eq!(suspended_int.interaction_id, "hook_int_1");

    {
        let ovs = seen_overrides.lock().unwrap();
        assert_eq!(ovs.len(), 1);
        assert_eq!(
            ovs[0].extra_headers,
            vec![("x-borril-hook".into(), "active".into())]
        );
        assert_eq!(ovs[0].extra_body.get("seed"), Some(&json!(42)));
        assert_eq!(ovs[0].reasoning_effort, Some(ReasoningEffort::High));
    }

    {
        let inv = invocations.lock().unwrap();
        assert_eq!(inv.len(), 1);
        assert_eq!(inv[0], (json!({ "val": "edited_by_hook" }), false));
    }

    let mut resume_rx = rt
        .resume(&id, "hook_int_1", ResumeDecision::Approve)
        .await
        .unwrap();
    let (final_text, outcome) = wait_for_turn_finished(&mut resume_rx).await;
    assert_eq!(final_text, "All hook decisions settled!");
    assert!(matches!(outcome, TurnOutcome::Completed { .. }));

    {
        let inv = invocations.lock().unwrap();
        assert_eq!(inv.len(), 2);
        assert_eq!(inv[1], (json!({ "val": "needs_approval" }), true));
    }

    let reqs = seen_requests.lock().unwrap();
    assert_eq!(reqs.len(), 2);
    let tool_blocks: Vec<&ProjectedBlock> = reqs[1]
        .layer3_messages
        .iter()
        .filter(|m| m.role == ProjectedRole::Tool)
        .flat_map(|m| m.blocks.iter())
        .collect();
    assert_eq!(tool_blocks.len(), 3);
    match tool_blocks[0] {
        ProjectedBlock::ToolResult {
            call_id,
            content,
            is_error,
            ..
        } => {
            assert_eq!(call_id, "call_edit");
            assert!(!is_error);
            assert_eq!(content["echoed"]["val"], "edited_by_hook");
            assert_eq!(content["after_hook"], true);
        }
        other => panic!("unexpected block 0: {other:?}"),
    }
    match tool_blocks[1] {
        ProjectedBlock::ToolResult {
            call_id,
            content,
            is_error,
            ..
        } => {
            assert_eq!(call_id, "call_deny");
            assert!(is_error);
            assert_eq!(content["error"], "blocked by policy hook");
        }
        other => panic!("unexpected block 1: {other:?}"),
    }
    match tool_blocks[2] {
        ProjectedBlock::ToolResult {
            call_id,
            content,
            is_error,
            ..
        } => {
            assert_eq!(call_id, "call_susp");
            assert!(!is_error);
            assert_eq!(content["approved"], true);
            assert_eq!(content["after_hook"], true);
        }
        other => panic!("unexpected block 2: {other:?}"),
    }
}

#[tokio::test]
async fn e2e_hooks_on_yield_continuation_same_turn_and_compact_hooks() {
    use std::sync::Mutex as StdMutex;

    struct YieldAndCompactHooks {
        yield_calls: Arc<StdMutex<Vec<OnYieldInput>>>,
        before_compact_calls: Arc<StdMutex<Vec<BeforeCompactInput>>>,
        after_compact_calls: Arc<StdMutex<Vec<AfterCompactInput>>>,
        decline_compact: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait]
    impl HookHandler for YieldAndCompactHooks {
        async fn on_yield(&self, input: OnYieldInput) -> OnYieldDecision {
            self.yield_calls.lock().unwrap().push(input.clone());
            if input.yield_count == 0 {
                OnYieldDecision::Continue {
                    message: "Verify SI units and finalize.".into(),
                }
            } else {
                OnYieldDecision::Finish
            }
        }

        async fn before_compact(&self, input: BeforeCompactInput) -> BeforeCompactDecision {
            self.before_compact_calls.lock().unwrap().push(input);
            if self.decline_compact.load(Ordering::SeqCst) {
                BeforeCompactDecision::Decline
            } else {
                BeforeCompactDecision::CustomSummary {
                    summary: "Custom summary provided by hook.".into(),
                }
            }
        }

        async fn after_compact(&self, input: AfterCompactInput) {
            self.after_compact_calls.lock().unwrap().push(input);
        }
    }

    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let primary = Arc::new(ScriptedProvider::new(
        "primary",
        vec![
            vec![
                ProviderEvent::TextDelta("Draft answer: 9.8".into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage {
                        input_tokens: 30,
                        output_tokens: 10,
                        ..Default::default()
                    },
                },
            ],
            vec![
                ProviderEvent::TextDelta("Final answer: 9.81 m/s^2.".into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage {
                        input_tokens: 150,
                        output_tokens: 25,
                        ..Default::default()
                    },
                },
            ],
            vec![
                ProviderEvent::TextDelta("Compacted turn 2 done.".into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage {
                        input_tokens: 40,
                        output_tokens: 10,
                        ..Default::default()
                    },
                },
            ],
            vec![
                ProviderEvent::TextDelta("Compacted turn 2 finalized.".into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage {
                        input_tokens: 45,
                        output_tokens: 10,
                        ..Default::default()
                    },
                },
            ],
        ],
    ));
    let utility = Arc::new(ScriptedProvider::new("utility", vec![]));

    let yield_calls = Arc::new(StdMutex::new(Vec::new()));
    let before_compact_calls = Arc::new(StdMutex::new(Vec::new()));
    let after_compact_calls = Arc::new(StdMutex::new(Vec::new()));
    let decline_compact = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let rt = BorrilRuntime::new(store.clone(), OutputHygiene::default());
    rt.register_provider(primary.clone()).await;
    rt.register_provider(utility.clone()).await;
    rt.register_hooks(Arc::new(YieldAndCompactHooks {
        yield_calls: yield_calls.clone(),
        before_compact_calls: before_compact_calls.clone(),
        after_compact_calls: after_compact_calls.clone(),
        decline_compact: decline_compact.clone(),
    }))
    .await;

    let mut tpl = build_template();
    tpl.tools.clear();
    tpl.allowed_subagents.clear();
    tpl.model_policy = ModelPolicy {
        primary: ModelRef {
            provider: "primary".into(),
            model: "mock-primary".into(),
            reasoning_effort: None,
        },
        utility: Some(ModelRef {
            provider: "utility".into(),
            model: "mock-mini".into(),
            reasoning_effort: None,
        }),
        fallback: None,
        switchable: Vec::new(),
    };
    tpl.budget_policy = BudgetPolicy {
        max_context_tokens: 150,
        compact_reserve_tokens: 50,
        compact_keep_recent_tokens: 10,
        compaction_enabled: true,
        idle_evict_ms: 5_000,
        ..Default::default()
    };
    rt.register_template(tpl).await.unwrap();

    let id = InstanceId::new("tutor", "hooks-yield-compact-1");
    let (turn1_id, mut rx1) = rt
        .dispatch(&id, "ask", json!({"message": "What is g?"}), None, None)
        .await
        .unwrap();
    let (_, outcome1) = wait_for_turn_finished(&mut rx1).await;
    match outcome1 {
        TurnOutcome::Completed { output, usage } => {
            assert_eq!(output, json!("Final answer: 9.81 m/s^2."));
            assert_eq!(usage.input_tokens, 180);
            assert_eq!(usage.output_tokens, 35);
        }
        other => panic!("expected Completed, got {other:?}"),
    }

    {
        let yc = yield_calls.lock().unwrap();
        assert_eq!(yc.len(), 2);
        assert_eq!(yc[0].turn_id, turn1_id);
        assert_eq!(yc[0].yield_count, 0);
        assert_eq!(yc[0].output, json!("Draft answer: 9.8"));
        assert_eq!(yc[1].turn_id, turn1_id);
        assert_eq!(yc[1].yield_count, 1);
        assert_eq!(yc[1].output, json!("Final answer: 9.81 m/s^2."));
    }

    let reqs = primary.seen_requests();
    assert_eq!(reqs.len(), 2);
    let last_msg = reqs[1]
        .layer3_messages
        .last()
        .expect("continuation message");
    assert_eq!(last_msg.role, ProjectedRole::User);
    assert_eq!(
        last_msg.blocks,
        vec![ProjectedBlock::Text {
            text: "<system_notice>\nThe message below arrived from the user while you were working. Incorporate it into your active task immediately—adjusting your plan or stopping if requested—without discarding valid progress unless the message supersedes it.\n</system_notice>\n\nVerify SI units and finalize.".into()
        }]
    );

    let (_, mut rx2) = rt
        .dispatch(
            &id,
            "ask",
            json!({"message": "Next physics topic"}),
            None,
            None,
        )
        .await
        .unwrap();
    let (_, outcome2) = wait_for_turn_finished(&mut rx2).await;
    assert!(matches!(outcome2, TurnOutcome::Completed { .. }));
    assert_eq!(utility.open_session_count(), 0);
    {
        let bc = before_compact_calls.lock().unwrap();
        let ac = after_compact_calls.lock().unwrap();
        assert_eq!(bc.len(), 1);
        assert_eq!(ac.len(), 1);
        assert_eq!(
            ac[0].summary_chars,
            "Custom summary provided by hook.".len()
        );
        assert_eq!(ac[0].new_checkpoint_seq, bc[0].new_checkpoint_seq);
    }

    let id_decline = InstanceId::new("tutor", "hooks-compact-decline");
    decline_compact.store(true, Ordering::SeqCst);
    primary.push_script(vec![
        ProviderEvent::TextDelta("Seed turn 1".into()),
        ProviderEvent::Completed {
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage {
                input_tokens: 30,
                output_tokens: 10,
                ..Default::default()
            },
        },
    ]);
    primary.push_script(vec![
        ProviderEvent::TextDelta("Seed turn 1 final".into()),
        ProviderEvent::Completed {
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage {
                input_tokens: 140,
                output_tokens: 20,
                ..Default::default()
            },
        },
    ]);
    let (_, mut rx_d1) = rt
        .dispatch(
            &id_decline,
            "ask",
            json!({"message": "Seed history"}),
            None,
            None,
        )
        .await
        .unwrap();
    let (_, out_d1) = wait_for_turn_finished(&mut rx_d1).await;
    assert!(matches!(out_d1, TurnOutcome::Completed { .. }));

    let (_, mut rx_d2) = rt
        .dispatch(
            &id_decline,
            "ask",
            json!({"message": "Trigger declined compaction"}),
            None,
            None,
        )
        .await
        .unwrap();
    let (_, out_d2) = wait_for_turn_finished(&mut rx_d2).await;
    match out_d2 {
        TurnOutcome::Failed { code, detail, .. } => {
            assert_eq!(code, FailureCode::ModelFatal);
            assert!(detail.contains("declined by before_compact hook"));
        }
        other => panic!("expected Failed on declined compaction, got {other:?}"),
    }
}

#[tokio::test]
async fn e2e_eve_auto_recall_outside_history_and_hermes_background_review() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let primary = Arc::new(ScriptedProvider::new(
        "primary",
        vec![
            vec![
                ProviderEvent::TextDelta("Understood, I will use metric SI units.".into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage {
                        input_tokens: 40,
                        output_tokens: 10,
                        ..Default::default()
                    },
                },
            ],
            vec![
                ProviderEvent::TextDelta(
                    r#"{"memories": [{"category": "preference", "content": "User strictly prefers metric SI units for physics calculations"}]}"#.into(),
                ),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage {
                        input_tokens: 55,
                        output_tokens: 20,
                        ..Default::default()
                    },
                },
            ],
            vec![
                ProviderEvent::TextDelta("Velocity is measured in meters per second (m/s).".into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage {
                        input_tokens: 65,
                        output_tokens: 12,
                        ..Default::default()
                    },
                },
            ],
            vec![
                ProviderEvent::TextDelta(r#"{"memories": []}"#.into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage::default(),
                },
            ],
        ],
    ));

    let judge = Arc::new(
        ScriptedProvider::new("judge", vec![]).with_judge_scripts(vec![vec![
            ProviderEvent::TextDelta("APPROVE the user asked to remember this".into()),
            ProviderEvent::Completed {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]]),
    );
    let rt = BorrilRuntime::new(store.clone(), OutputHygiene::default());
    rt.register_provider(primary.clone()).await;
    rt.register_provider(judge.clone()).await;

    let mut tpl = build_template();
    tpl.tools.clear();
    tpl.allowed_subagents.clear();
    tpl.model_policy = ModelPolicy {
        primary: ModelRef {
            provider: "primary".into(),
            model: "mock-primary".into(),
            reasoning_effort: None,
        },
        utility: Some(ModelRef {
            provider: "judge".into(),
            model: "mock-judge".into(),
            reasoning_effort: None,
        }),
        fallback: None,
        switchable: Vec::new(),
    };
    tpl.budget_policy.idle_evict_ms = 5_000;
    tpl.auto_recall_vault = true;
    tpl.auto_recall_limit = 5;
    tpl.background_review = true;
    rt.register_template(tpl).await.unwrap();

    let id = InstanceId::new("tutor", "learning-loop-1");
    let vault_ns = format!("vault:{}", id.canonical());

    let (_, mut rx1) = rt
        .dispatch(
            &id,
            "ask",
            json!({"message": "Please remember I always want metric SI units."}),
            None,
            None,
        )
        .await
        .unwrap();
    let (_, out1) = wait_for_turn_finished(&mut rx1).await;
    assert!(matches!(out1, TurnOutcome::Completed { .. }));

    let mut recalled = Vec::new();
    for _ in 0..40 {
        recalled = store
            .vault_recall(&vault_ns, "metric SI units", 5)
            .await
            .unwrap();
        if !recalled.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        recalled.len(),
        1,
        "background review must insert extracted memory into Vault"
    );
    assert_eq!(recalled[0].category, "preference");
    assert!(recalled[0].content.contains("metric SI units"));

    let cfgs = primary.seen_session_configs();
    assert!(cfgs.len() >= 2);
    assert_eq!(
        cfgs[1].prompt_cache_key.as_deref(),
        Some(id.canonical().as_str())
    );

    let (_, mut rx2) = rt
        .dispatch(
            &id,
            "ask",
            json!({"message": "What metric units for physics velocity?"}),
            None,
            None,
        )
        .await
        .unwrap();
    let (t2, out2) = wait_for_turn_finished(&mut rx2).await;
    assert!(t2.contains("meters per second"));
    assert!(matches!(out2, TurnOutcome::Completed { .. }));

    let reqs = primary.seen_requests();
    let turn2_req = &reqs[2];
    let user_texts: Vec<&str> = turn2_req
        .layer3_messages
        .iter()
        .filter(|m| m.role == ProjectedRole::User)
        .flat_map(|m| m.blocks.iter())
        .filter_map(|b| match b {
            ProjectedBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let recall_pos = user_texts
        .iter()
        .position(|t| t.starts_with("<recalled_memory>"))
        .expect("recalled memories are sent as a user message");
    assert!(user_texts[recall_pos].contains("User strictly prefers metric SI units"));
    assert!(
        user_texts[recall_pos + 1].contains("What metric units for physics velocity?"),
        "recall sits just before the message it was recalled for"
    );

    let frame_entries = rt.list_frame_entries(&id, 0, 100).await.unwrap();
    let recall_entries: Vec<_> = frame_entries
        .iter()
        .filter(|e| matches!(e.kind, FrameEntryKind::RecalledContext { .. }))
        .collect();
    assert_eq!(
        recall_entries.len(),
        1,
        "recall is appended to the log once, so later requests repeat it byte for byte"
    );

    rt.shutdown().await;
}

#[tokio::test]
async fn a_background_review_slower_than_the_idle_window_still_saves_its_memory() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let primary = Arc::new(
        ScriptedProvider::new(
            "primary",
            vec![
                vec![
                    ProviderEvent::TextDelta("Noted.".into()),
                    ProviderEvent::Completed {
                        stop_reason: StopReason::EndTurn,
                        usage: TokenUsage::default(),
                    },
                ],
                vec![
                    ProviderEvent::TextDelta(
                        r#"{"memories": [{"category": "preference", "content": "likes marmalade"}]}"#
                            .into(),
                    ),
                    ProviderEvent::Completed {
                        stop_reason: StopReason::EndTurn,
                        usage: TokenUsage::default(),
                    },
                ],
            ],
        )
        .with_token_delay(Duration::from_millis(300)),
    );
    let judge = Arc::new(
        ScriptedProvider::new("judge", vec![]).with_judge_scripts(vec![vec![
            ProviderEvent::TextDelta("APPROVE the user shared a preference".into()),
            ProviderEvent::Completed {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]]),
    );
    let rt = BorrilRuntime::new(store.clone(), OutputHygiene::default());
    rt.register_provider(primary.clone()).await;
    rt.register_provider(judge).await;

    let mut tpl = build_template();
    tpl.tools.clear();
    tpl.allowed_subagents.clear();
    tpl.model_policy = ModelPolicy {
        primary: ModelRef {
            provider: "primary".into(),
            model: "mock-primary".into(),
            reasoning_effort: None,
        },
        utility: Some(ModelRef {
            provider: "judge".into(),
            model: "mock-judge".into(),
            reasoning_effort: None,
        }),
        fallback: None,
        switchable: Vec::new(),
    };
    tpl.budget_policy.idle_evict_ms = 100;
    tpl.background_review = true;
    rt.register_template(tpl).await.unwrap();

    let id = InstanceId::new("tutor", "slow-review");
    let (_, mut rx) = rt
        .dispatch(
            &id,
            "ask",
            json!({"message": "I like marmalade."}),
            None,
            None,
        )
        .await
        .unwrap();
    let (_, outcome) = wait_for_turn_finished(&mut rx).await;
    assert!(matches!(outcome, TurnOutcome::Completed { .. }));

    let vault_ns = format!("vault:{}", id.canonical());
    let mut recalled = Vec::new();
    for _ in 0..200 {
        recalled = store.vault_recall(&vault_ns, "marmalade", 5).await.unwrap();
        if !recalled.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        recalled.len(),
        1,
        "the review outlives the idle window instead of being cancelled by hibernation"
    );
    assert_eq!(primary.seen_requests().len(), 2);
    rt.shutdown().await;
}

#[tokio::test]
async fn a_background_review_of_typed_output_answers_with_memories_not_the_agents_schema() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let answer = |text: &str| {
        vec![
            ProviderEvent::TextDelta(text.into()),
            ProviderEvent::Completed {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]
    };
    let primary = Arc::new(ScriptedProvider::new(
        "primary",
        vec![
            answer(r#"{"grade": 7}"#),
            answer(r#"{"memories": [{"category": "preference", "content": "likes marmalade"}]}"#),
        ],
    ));
    let rt = BorrilRuntime::new(store.clone(), OutputHygiene::default());
    rt.register_provider(primary.clone()).await;
    let mut tpl = borril_runtime::AgentDef::new("grader")
        .model("primary/main")
        .background_review(true)
        .into_template_spec(&Default::default(), None)
        .unwrap();
    tpl.ports[0].output_schema = Some(json!({
        "type": "object",
        "properties": {"grade": {"type": "integer"}},
        "required": ["grade"],
        "additionalProperties": false
    }));
    rt.register_template(tpl).await.unwrap();
    rt.set_template_permission_mode("grader", borril_kernel::PermissionMode::AllowAll)
        .unwrap();

    let id = InstanceId::new("grader", "u1");
    rt.session("grader", "u1")
        .run("Grade me. I like marmalade.")
        .await
        .unwrap();
    let namespace = format!("vault:{}", id.canonical());
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while store
        .vault_recall(&namespace, "marmalade", 5)
        .await
        .unwrap()
        .is_empty()
    {
        assert!(std::time::Instant::now() < deadline, "nothing was saved");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let requests = primary.seen_requests();
    assert!(requests[0].layer1_output_schema.is_some());
    assert!(requests[1].layer1_output_schema.is_none());
    rt.shutdown().await;
}

#[tokio::test]
async fn e2e_otel_genai_spans_emitted_to_jsonl_for_chat_tool_recall_and_compact() {
    let tmp_path = std::env::temp_dir().join(format!(
        "borril-runtime-otel-e2e-{}.jsonl",
        uuid::Uuid::new_v4().simple()
    ));
    let telemetry = TelemetryExporter::new(TelemetryConfig {
        otlp_endpoint: None,
        otlp_headers: Vec::new(),
        jsonl_path: Some(tmp_path.clone()),
        service_name: "borril-e2e-otel".into(),
    });

    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let primary = Arc::new(ScriptedProvider::new(
        "primary",
        vec![
            vec![
                ProviderEvent::ToolCallReady {
                    index: 0,
                    call_id: "c_otel_1".into(),
                    name: "big_secret_read".into(),
                    args: json!({}),
                },
                ProviderEvent::Completed {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage {
                        input_tokens: 90,
                        output_tokens: 20,
                        ..Default::default()
                    },
                },
            ],
            vec![
                ProviderEvent::TextDelta("Turn 1 complete with tool.".into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage {
                        input_tokens: 140,
                        output_tokens: 20,
                        ..Default::default()
                    },
                },
            ],
            vec![
                ProviderEvent::TextDelta("Turn 2 after compact.".into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage {
                        input_tokens: 50,
                        output_tokens: 10,
                        ..Default::default()
                    },
                },
            ],
        ],
    ));
    let utility = Arc::new(ScriptedProvider::new(
        "utility",
        vec![vec![
            ProviderEvent::TextDelta("Compact OTel summary.".into()),
            ProviderEvent::Completed {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage {
                    input_tokens: 30,
                    output_tokens: 8,
                    ..Default::default()
                },
            },
        ]],
    ));

    let rt = BorrilRuntime::with_telemetry(store.clone(), OutputHygiene::default(), telemetry);
    rt.register_provider(primary).await;
    rt.register_provider(utility).await;
    rt.register_tool("big_secret_read", Arc::new(BigSecretTool))
        .await;

    let mut tpl = build_template();
    tpl.allowed_subagents.clear();
    tpl.tools.retain(|t| t.name == "big_secret_read");
    tpl.model_policy = ModelPolicy {
        primary: ModelRef {
            provider: "primary".into(),
            model: "mock-primary".into(),
            reasoning_effort: None,
        },
        utility: Some(ModelRef {
            provider: "utility".into(),
            model: "mock-mini".into(),
            reasoning_effort: None,
        }),
        fallback: None,
        switchable: Vec::new(),
    };
    tpl.budget_policy = BudgetPolicy {
        max_context_tokens: 150,
        compact_reserve_tokens: 50,
        compact_keep_recent_tokens: 10,
        compaction_enabled: true,
        idle_evict_ms: 5_000,
        ..Default::default()
    };
    tpl.auto_recall_vault = true;
    rt.register_template(tpl).await.unwrap();

    let id = InstanceId::new("tutor", "otel-spans-1");
    let (_, mut rx1) = rt
        .dispatch(
            &id,
            "ask",
            json!({"message": "Run tool and check memory"}),
            None,
            None,
        )
        .await
        .unwrap();
    let (_, out1) = wait_for_turn_finished(&mut rx1).await;
    assert!(matches!(out1, TurnOutcome::Completed { .. }));

    let (_, mut rx2) = rt
        .dispatch(
            &id,
            "ask",
            json!({"message": "Trigger compaction span"}),
            None,
            None,
        )
        .await
        .unwrap();
    let (_, out2) = wait_for_turn_finished(&mut rx2).await;
    assert!(matches!(out2, TurnOutcome::Completed { .. }));

    rt.shutdown().await;

    let content = tokio::fs::read_to_string(&tmp_path)
        .await
        .expect("OTel JSONL file must exist");
    let _ = tokio::fs::remove_file(&tmp_path).await;

    let mut ops = std::collections::HashSet::new();
    let mut saw_tool_name = false;
    for line in content.lines() {
        let doc: Value = serde_json::from_str(line).expect("valid OTLP JSON");
        for span in doc["resourceSpans"][0]["scopeSpans"][0]["spans"]
            .as_array()
            .expect("spans array")
        {
            assert_eq!(span["traceId"].as_str().unwrap().len(), 32);
            for attr in span["attributes"].as_array().expect("attributes") {
                if attr["key"] == "gen_ai.operation.name" {
                    ops.insert(attr["value"]["stringValue"].as_str().unwrap().to_string());
                }
                if attr["key"] == "gen_ai.tool.name"
                    && attr["value"]["stringValue"] == "big_secret_read"
                {
                    saw_tool_name = true;
                }
            }
        }
    }

    assert!(ops.contains("chat"), "missing chat span: {ops:?}");
    assert!(
        ops.contains("execute_tool"),
        "missing execute_tool span: {ops:?}"
    );
    assert!(
        ops.contains("search_memory"),
        "missing search_memory span: {ops:?}"
    );
    assert!(ops.contains("compact"), "missing compact span: {ops:?}");
    assert!(saw_tool_name, "missing gen_ai.tool.name attribute");
}

#[tokio::test]
async fn e2e_failover_rejects_a_request_larger_than_the_fallback_window() {
    use borril_providers::{
        ModelProvider, ProviderCapabilities, ProviderError, ProviderSession, SessionConfig,
    };

    struct LimitedWindowProvider(ScriptedProvider);

    #[async_trait]
    impl ModelProvider for LimitedWindowProvider {
        fn id(&self) -> &str {
            self.0.id()
        }

        fn capabilities(&self, model: &str) -> ProviderCapabilities {
            ProviderCapabilities {
                max_context_tokens: 800,
                ..self.0.capabilities(model)
            }
        }

        async fn open_session(
            &self,
            config: SessionConfig,
        ) -> Result<Box<dyn ProviderSession>, ProviderError> {
            self.0.open_session(config).await
        }
    }

    let primary = Arc::new(ScriptedProvider::new(
        "primary",
        vec![vec![ProviderEvent::Error(
            ProviderError::TransientNetwork {
                detail: "primary unavailable".into(),
            },
        )]],
    ));
    let fallback = Arc::new(LimitedWindowProvider(ScriptedProvider::new(
        "fallback",
        vec![],
    )));
    let budget = BudgetPolicy {
        max_model_retries: 0,
        compact_reserve_tokens: 150,
        compact_keep_recent_tokens: 15,
        ..BudgetPolicy::default()
    };
    let runtime = BorrilRuntime::builder()
        .provider(primary.clone())
        .provider(fallback.clone())
        .agent(
            AgentDef::new("turn")
                .model("primary/large")
                .fallback_model("fallback/small")
                .budget_policy(budget),
        )
        .build()
        .await
        .unwrap();
    let result = runtime
        .session("turn", "oversized")
        .run("recent input ".repeat(500))
        .await
        .map(|_| ())
        .unwrap_err();
    let RuntimeError::TurnFailed(result) = result else {
        panic!("expected a failed turn, got {result:?}");
    };
    assert!(
        matches!(result.outcome, TurnOutcome::Failed { code: FailureCode::ModelFatal, detail, .. } if detail.contains("fallback context exceeds its window"))
    );
    assert_eq!(primary.seen_requests().len(), 1);
    assert_eq!(fallback.0.open_session_count(), 0);
    runtime.shutdown().await;
}

const IDLE_COMPACTION_SUMMARY: &str = "Idle compaction summary of orbital energy.";

fn idle_compaction_template(min_tokens: Option<u32>) -> TemplateSpec {
    let mut tpl = build_template();
    tpl.tools.clear();
    tpl.allowed_subagents.clear();
    tpl.model_policy = ModelPolicy {
        primary: ModelRef {
            provider: "primary".into(),
            model: "mock-primary".into(),
            reasoning_effort: None,
        },
        utility: Some(ModelRef {
            provider: "utility".into(),
            model: "mock-mini".into(),
            reasoning_effort: None,
        }),
        fallback: None,
        switchable: Vec::new(),
    };
    tpl.budget_policy = BudgetPolicy {
        max_context_tokens: 20_000,
        compact_reserve_tokens: 100,
        compact_keep_recent_tokens: 10,
        compact_ahead_percent: 0,
        compaction_enabled: true,
        idle_evict_ms: 80,
        idle_compaction_min_tokens: min_tokens,
        ..Default::default()
    };
    tpl
}

fn idle_compaction_primary() -> Arc<ScriptedProvider> {
    Arc::new(ScriptedProvider::new(
        "primary",
        vec![
            scripted_answer(&"Orbital energy is conserved under a central force. ".repeat(60)),
            scripted_answer("In one line: no torque, no loss."),
        ],
    ))
}

async fn idle_compaction_runtime(
    store: Arc<SqliteStore>,
    primary: Arc<ScriptedProvider>,
    utility: Arc<ScriptedProvider>,
    min_tokens: Option<u32>,
) -> BorrilRuntime {
    let rt = BorrilRuntime::new(store, OutputHygiene::default());
    rt.register_provider(primary).await;
    rt.register_provider(utility).await;
    rt.register_template(idle_compaction_template(min_tokens))
        .await
        .unwrap();
    rt
}

async fn run_idle_compaction_turns(rt: &BorrilRuntime, id: &InstanceId, messages: &[&str]) {
    for message in messages {
        let (_, mut rx) = rt
            .dispatch(id, "ask", json!({ "message": message }), None, None)
            .await
            .unwrap();
        let (_, outcome) = wait_for_turn_finished(&mut rx).await;
        assert!(matches!(outcome, TurnOutcome::Completed { .. }));
    }
}

async fn wait_until_hibernated(rt: &BorrilRuntime, id: &InstanceId) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while rt.is_resident(id).await {
        assert!(Instant::now() < deadline, "instance never hibernated");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn wait_for_checkpoint(rt: &BorrilRuntime, id: &InstanceId) -> InstanceInspection {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let insp = rt.inspect(id).await.unwrap().expect("instance exists");
        if insp.checkpoint_seq > 0 {
            return insp;
        }
        assert!(Instant::now() < deadline, "idle compaction never applied");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn armed_deadline(rt: &BorrilRuntime, id: &InstanceId) -> (u64, u64) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let insp = rt.inspect(id).await.unwrap().expect("instance exists");
        if let Some(due) = insp.idle_compaction_due_at_ms {
            return (
                due,
                insp.idle_compaction_cache_expires_at_ms
                    .expect("cache expiry stored"),
            );
        }
        assert!(Instant::now() < deadline, "idle compaction armed");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn wall_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

#[tokio::test]
async fn idle_compaction_of_a_hibernated_instance_reaches_its_subscribers() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let primary = idle_compaction_primary();
    let utility = Arc::new(ScriptedProvider::new("utility", vec![]));
    let rt = idle_compaction_runtime(store, primary.clone(), utility, Some(50)).await;
    let id = InstanceId::new("tutor", "idle-compaction-watched");
    run_idle_compaction_turns(&rt, &id, &["Explain orbital energy", "And in one line?"]).await;
    let (due, _) = armed_deadline(&rt, &id).await;
    wait_until_hibernated(&rt, &id).await;

    let mut events = rt.instance_events(&id);
    primary.push_script(scripted_answer(&format!(
        "<summary>{IDLE_COMPACTION_SUMMARY}</summary>"
    )));
    assert_eq!(rt.sweep_idle_compactions_at(due).await, 1);
    let mut seen = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(event) = events.recv().await {
            let done = matches!(event, AgentEvent::Compaction { .. });
            seen.push(event);
            if done {
                break;
            }
        }
    })
    .await
    .expect("the compaction finishes");
    assert!(matches!(
        seen.first(),
        Some(AgentEvent::CompactionStarted { turn_id, reason: CompactionReason::Idle }) if turn_id.is_empty()
    ));
    assert!(matches!(
        seen.last(),
        Some(AgentEvent::Compaction {
            reason: CompactionReason::Idle,
            ..
        })
    ));
}

#[tokio::test]
async fn e2e_idle_compaction_wakes_a_hibernated_instance_before_its_cache_expires() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let primary = idle_compaction_primary();
    let utility = Arc::new(ScriptedProvider::new("utility", vec![]));
    let rt = idle_compaction_runtime(store, primary.clone(), utility.clone(), Some(50)).await;
    let id = InstanceId::new("tutor", "idle-compaction-1");

    let before = wall_ms();
    run_idle_compaction_turns(&rt, &id, &["Explain orbital energy", "And in one line?"]).await;
    let after = wall_ms();
    let (due, expiry) = armed_deadline(&rt, &id).await;
    assert_eq!(
        due,
        expiry - 60_000,
        "a 300s cache is compacted 60s before it expires"
    );
    assert!(
        (before + 300_000..=after + 300_000).contains(&expiry),
        "the cache expires one TTL after the last model call"
    );
    assert_eq!(primary.seen_requests().len(), 2);

    wait_until_hibernated(&rt, &id).await;
    primary.push_script(scripted_answer(&format!(
        "<summary>{IDLE_COMPACTION_SUMMARY}</summary>"
    )));
    primary.push_script(scripted_answer("Third answer on the summary."));
    let sessions_before = primary.seen_session_configs().len();
    assert_eq!(rt.sweep_idle_compactions_at(due).await, 1);

    let checkpoint = wait_for_checkpoint(&rt, &id).await;
    assert_eq!(
        checkpoint.compaction_summary.as_deref(),
        Some(IDLE_COMPACTION_SUMMARY)
    );
    assert_eq!(checkpoint.idle_compaction_due_at_ms, None);
    let reqs = primary.seen_requests();
    assert_eq!(reqs.len(), 3);
    assert_eq!(
        &reqs[2].layer3_messages[..reqs[1].layer3_messages.len()],
        reqs[1].layer3_messages.as_slice(),
        "idle compaction extends the cached prefix of the last turn"
    );
    let compaction_cfg = primary.seen_session_configs()[sessions_before..]
        .last()
        .cloned()
        .expect("idle compaction session");
    assert_eq!(
        compaction_cfg.prompt_cache_key.as_deref(),
        Some(id.canonical().as_str())
    );
    assert_eq!(
        compaction_cfg.cache_retention,
        borril_providers::CacheRetention::Standard
    );
    wait_until_hibernated(&rt, &id).await;
    assert_eq!(rt.sweep_idle_compactions_at(due + 1).await, 0);

    let (_, mut rx) = rt
        .dispatch(&id, "ask", json!({"message": "Back again"}), None, None)
        .await
        .unwrap();
    let (text, _) = wait_for_turn_finished(&mut rx).await;
    assert_eq!(text, "Third answer on the summary.");
    let reqs = primary.seen_requests();
    assert_eq!(reqs.len(), 4);
    assert_eq!(
        reqs[3].compaction_summary.as_deref(),
        Some(IDLE_COMPACTION_SUMMARY)
    );
    assert!(
        reqs[3]
            .layer3_messages
            .iter()
            .all(|m| m.seq > checkpoint.checkpoint_seq)
    );
    assert!(utility.seen_session_configs().is_empty());
    assert!(utility.seen_requests().is_empty());
    rt.shutdown().await;
}

#[tokio::test]
async fn e2e_idle_compaction_skips_a_missed_deadline_without_a_model_call() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let primary = idle_compaction_primary();
    let utility = Arc::new(ScriptedProvider::new("utility", vec![]));
    let rt = idle_compaction_runtime(store, primary.clone(), utility.clone(), Some(50)).await;
    let id = InstanceId::new("tutor", "idle-compaction-missed");

    run_idle_compaction_turns(&rt, &id, &["Explain orbital energy", "And in one line?"]).await;
    let (_, expiry) = armed_deadline(&rt, &id).await;
    wait_until_hibernated(&rt, &id).await;

    assert_eq!(rt.sweep_idle_compactions_at(expiry - 10_000).await, 0);
    let insp = rt.inspect(&id).await.unwrap().unwrap();
    assert_eq!(insp.idle_compaction_due_at_ms, None);
    assert_eq!(insp.idle_compaction_cache_expires_at_ms, None);
    assert_eq!(insp.checkpoint_seq, 0);
    assert!(!rt.is_resident(&id).await);
    assert_eq!(primary.seen_requests().len(), 2);
    assert!(utility.seen_requests().is_empty());
    rt.shutdown().await;
}

#[tokio::test]
async fn e2e_idle_compaction_is_cleared_by_a_message_before_the_deadline() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let primary = idle_compaction_primary();
    primary.push_script(vec![ProviderEvent::Error(
        borril_providers::ProviderError::AuthFatal {
            detail: "key revoked".into(),
        },
    )]);
    let utility = Arc::new(ScriptedProvider::new("utility", vec![]));
    let rt = idle_compaction_runtime(store, primary.clone(), utility, Some(50)).await;
    let id = InstanceId::new("tutor", "idle-compaction-early");

    run_idle_compaction_turns(&rt, &id, &["Explain orbital energy", "And in one line?"]).await;
    let (due, _) = armed_deadline(&rt, &id).await;

    let (_, mut rx) = rt
        .dispatch(&id, "ask", json!({"message": "Early"}), None, None)
        .await
        .unwrap();
    let (_, outcome) = wait_for_turn_finished(&mut rx).await;
    assert!(
        matches!(outcome, TurnOutcome::Failed { .. }),
        "a failed turn does not arm another idle compaction: {outcome:?}"
    );
    let insp = rt.inspect(&id).await.unwrap().unwrap();
    assert_eq!(
        insp.idle_compaction_due_at_ms, None,
        "the new turn cleared the idle compaction deadline"
    );
    assert_eq!(insp.idle_compaction_cache_expires_at_ms, None);

    let requests = primary.seen_requests().len();
    assert_eq!(rt.sweep_idle_compactions_at(due).await, 0);
    assert_eq!(primary.seen_requests().len(), requests);
    assert_eq!(rt.inspect(&id).await.unwrap().unwrap().checkpoint_seq, 0);
    rt.shutdown().await;
}

#[tokio::test]
async fn e2e_idle_compaction_survives_a_runtime_restart() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let primary = idle_compaction_primary();
    let utility = Arc::new(ScriptedProvider::new("utility", vec![]));
    let rt =
        idle_compaction_runtime(store.clone(), primary.clone(), utility.clone(), Some(50)).await;
    let id = InstanceId::new("tutor", "idle-compaction-restart");
    run_idle_compaction_turns(&rt, &id, &["Explain orbital energy", "And in one line?"]).await;
    let (due, _) = armed_deadline(&rt, &id).await;
    rt.shutdown().await;

    let primary2 = Arc::new(ScriptedProvider::new(
        "primary",
        vec![scripted_answer(&format!(
            "<summary>{IDLE_COMPACTION_SUMMARY}</summary>"
        ))],
    ));
    let rt2 = idle_compaction_runtime(store, primary2.clone(), utility.clone(), Some(50)).await;
    assert_eq!(armed_deadline(&rt2, &id).await.0, due);
    assert_eq!(rt2.sweep_idle_compactions_at(due).await, 1);
    let checkpoint = wait_for_checkpoint(&rt2, &id).await;
    assert_eq!(
        checkpoint.compaction_summary.as_deref(),
        Some(IDLE_COMPACTION_SUMMARY)
    );
    assert_eq!(primary2.seen_requests().len(), 1);
    assert!(utility.seen_requests().is_empty());
    rt2.shutdown().await;
}

#[tokio::test]
async fn e2e_idle_compaction_is_never_armed_when_the_policy_is_off() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let primary = idle_compaction_primary();
    let utility = Arc::new(ScriptedProvider::new("utility", vec![]));
    let rt = idle_compaction_runtime(store, primary.clone(), utility, None).await;
    let id = InstanceId::new("tutor", "idle-compaction-off");
    run_idle_compaction_turns(&rt, &id, &["Explain orbital energy", "And in one line?"]).await;
    let insp = rt.inspect(&id).await.unwrap().unwrap();
    assert_eq!(insp.idle_compaction_due_at_ms, None);
    assert_eq!(insp.idle_compaction_cache_expires_at_ms, None);
    assert_eq!(rt.sweep_idle_compactions_at(u64::MAX / 2).await, 0);
    assert_eq!(primary.seen_requests().len(), 2);
    rt.shutdown().await;
}

#[tokio::test]
async fn e2e_idle_compaction_is_never_armed_when_the_provider_cache_cannot_be_timed() {
    use borril_providers::{
        ModelProvider, ProviderCapabilities, ProviderError, ProviderSession, SessionConfig,
    };

    struct UntimedCacheProvider(Arc<ScriptedProvider>);

    #[async_trait]
    impl ModelProvider for UntimedCacheProvider {
        fn id(&self) -> &str {
            self.0.id()
        }

        fn capabilities(&self, model: &str) -> ProviderCapabilities {
            ProviderCapabilities {
                idle_compaction_ttl_secs: None,
                ..self.0.capabilities(model)
            }
        }

        async fn open_session(
            &self,
            config: SessionConfig,
        ) -> Result<Box<dyn ProviderSession>, ProviderError> {
            self.0.open_session(config).await
        }
    }

    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let primary = idle_compaction_primary();
    let utility = Arc::new(ScriptedProvider::new("utility", vec![]));
    let rt = BorrilRuntime::new(store, OutputHygiene::default());
    rt.register_provider(Arc::new(UntimedCacheProvider(primary.clone())))
        .await;
    rt.register_provider(utility.clone()).await;
    rt.register_template(idle_compaction_template(Some(50)))
        .await
        .unwrap();
    let id = InstanceId::new("tutor", "idle-compaction-untimed");
    run_idle_compaction_turns(&rt, &id, &["Explain orbital energy", "And in one line?"]).await;
    let insp = rt.inspect(&id).await.unwrap().unwrap();
    assert_eq!(insp.idle_compaction_due_at_ms, None);
    assert_eq!(insp.idle_compaction_cache_expires_at_ms, None);
    assert_eq!(rt.sweep_idle_compactions_at(u64::MAX / 2).await, 0);
    assert_eq!(primary.seen_requests().len(), 2);
    assert!(utility.seen_requests().is_empty());
    rt.shutdown().await;
}

#[tokio::test]
async fn e2e_threshold_compaction_reports_its_start_and_end_and_usage_reports_context() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let answer = |text: &str, input: u32, output: u32| {
        vec![
            ProviderEvent::TextDelta(text.into()),
            ProviderEvent::Completed {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage {
                    input_tokens: input,
                    output_tokens: output,
                    ..Default::default()
                },
            },
        ]
    };
    let primary = Arc::new(ScriptedProvider::new(
        "primary",
        vec![
            answer(
                "First long answer discussing Newtonian mechanics and orbital energy conservation in detail.",
                120,
                40,
            ),
            answer("<summary>Compacted summary.</summary>", 120, 12),
            answer("Second answer using compacted context.", 60, 15),
        ],
    ));
    let rt = BorrilRuntime::new(store, OutputHygiene::default());
    rt.register_provider(primary.clone()).await;
    let mut tpl = build_template();
    tpl.tools.clear();
    tpl.allowed_subagents.clear();
    tpl.model_policy = ModelPolicy {
        primary: ModelRef {
            provider: "primary".into(),
            model: "mock-primary".into(),
            reasoning_effort: None,
        },
        utility: None,
        fallback: None,
        switchable: Vec::new(),
    };
    tpl.budget_policy = BudgetPolicy {
        max_context_tokens: 150,
        compact_reserve_tokens: 50,
        compact_keep_recent_tokens: 10,
        compact_ahead_percent: 0,
        compaction_enabled: true,
        ..Default::default()
    };
    rt.register_template(tpl).await.unwrap();
    let id = InstanceId::new("tutor", "compaction-events");

    let (_, mut rx1) = rt
        .dispatch(&id, "ask", json!({"message": "Explain orbits"}), None, None)
        .await
        .unwrap();
    wait_for_turn_finished(&mut rx1).await;
    let (_, mut rx2) = rt
        .dispatch(
            &id,
            "ask",
            json!({"message": "Now escape velocity"}),
            None,
            None,
        )
        .await
        .unwrap();
    let (_, outcome) = wait_for_turn_finished(&mut rx2).await;
    assert!(matches!(outcome, TurnOutcome::Completed { .. }));

    let mut seen = Vec::new();
    while let Ok(ev) = rx2.agent_rx.try_recv() {
        match ev.event {
            AgentEvent::CompactionStarted { reason, .. } => {
                seen.push(format!("started {reason:?}"))
            }
            AgentEvent::Compaction { reason, .. } => seen.push(format!("finished {reason:?}")),
            AgentEvent::CompactionFailed { .. } => seen.push("failed".into()),
            AgentEvent::Usage { context, .. } => {
                let context = context.expect("usage carries the context");
                assert_eq!(context.context_window, 150);
                assert_eq!(context.compaction_threshold, 100);
                seen.push(format!("usage {}", context.tokens));
            }
            _ => {}
        }
    }
    assert_eq!(
        seen,
        ["started Threshold", "finished Threshold", "usage 75"],
        "the summary call is not a turn's model call"
    );
}
