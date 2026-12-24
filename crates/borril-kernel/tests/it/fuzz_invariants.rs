use borril_kernel::*;
use serde_json::json;
use std::collections::HashSet;
use std::sync::Arc;

struct SplitMix64(u64);

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn range(&mut self, n: usize) -> usize {
        (self.next_u64() as usize) % n
    }
}

fn pop(envelope: Envelope) -> KernelEvent {
    KernelEvent::MailboxPop {
        epoch: None,
        turn_spent_before_microdollars: 0,
        now_ms: envelope.timestamp_ms,
        envelope,
        zone: Some(ZoneOffset::utc()),
        turn_started_at_ms: None,
    }
}

fn fuzz_template() -> Arc<TemplateSpec> {
    Arc::new(TemplateSpec {
        id: "fuzz_tutor".into(),
        version: "0.1.0".into(),
        persona: "You are a tutor.".into(),
        model_policy: ModelPolicy {
            primary: ModelRef {
                provider: "mock".into(),
                model: "primary".into(),
                reasoning_effort: None,
            },
            utility: None,
            fallback: Some(ModelRef {
                provider: "mock".into(),
                model: "fallback".into(),
                reasoning_effort: None,
            }),
            switchable: Vec::new(),
        },
        pinned_skills: vec![],
        available_skills: vec![],
        tools: vec![
            ToolSpec {
                name: "read_tool".into(),
                description: "Read".into(),
                params_schema: json!({"type": "object"}),
                concurrency: ConcurrencyClass::ReadOnlyParallel,
                trust: TrustLevel::Trusted,
                deferred: false,
            },
            ToolSpec {
                name: "untrusted_fetch".into(),
                description: "Fetch".into(),
                params_schema: json!({"type": "object"}),
                concurrency: ConcurrencyClass::ReadOnlyParallel,
                trust: TrustLevel::UntrustedExternal,
                deferred: false,
            },
            ToolSpec {
                name: "keyed_write".into(),
                description: "Write keyed".into(),
                params_schema: json!({"type": "object"}),
                concurrency: ConcurrencyClass::ResourceKeyed("notes".into()),
                trust: TrustLevel::Trusted,
                deferred: false,
            },
            ToolSpec {
                name: "excl_write".into(),
                description: "Write exclusive".into(),
                params_schema: json!({"type": "object"}),
                concurrency: ConcurrencyClass::Exclusive,
                trust: TrustLevel::Trusted,
                deferred: false,
            },
        ],
        allowed_subagents: vec![],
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
                id: "gated".into(),
                output_schema: Some(json!({"type": "object"})),
                stream_mode: StreamMode::LiveWithRollback,
                has_verifier_gate: true,
                max_gate_retries: 2,
                reasoning_effort: None,
            },
        ],
        core_profile_schema: CoreProfileSchema {
            max_total_chars: 500,
            slots: vec![CoreProfileSlotSpec {
                name: "facts".into(),
                max_entries: 4,
                max_entry_chars: 100,
            }],
        },
        budget_policy: BudgetPolicy {
            max_steps_per_turn: borril_kernel::Limit::At(8),
            max_model_retries: 2,
            max_context_tokens: 400,
            compact_reserve_tokens: 100,
            compact_keep_recent_tokens: 30,
            compaction_enabled: true,
            idle_evict_ms: 500,
            usable_context_percent: Some(70),
            ..Default::default()
        },
        auto_recall_vault: false,
        auto_recall_limit: 5,
        background_review: false,
        time: TimeSettings::default(),
        prompt: Default::default(),
    })
}

fn assert_wire_projection_invariants(req: &ProjectedRequest, seed: u64, step_num: usize) {
    let mut expected_results: Option<HashSet<String>> = None;

    for (idx, msg) in req.layer3_messages.iter().enumerate() {
        assert!(
            !msg.blocks.is_empty(),
            "seed={seed} step={step_num} msg[{idx}] has empty blocks"
        );

        if let Some(pending) = expected_results.as_mut() {
            assert_eq!(
                msg.role,
                ProjectedRole::Tool,
                "seed={seed} step={step_num} msg[{idx}] has role {:?} while tool_results {:?} are still pending (interleaved message between tool_use and tool_result!)",
                msg.role,
                pending
            );
            for block in &msg.blocks {
                match block {
                    ProjectedBlock::ToolResult { call_id, .. } => {
                        assert!(
                            pending.remove(call_id),
                            "seed={seed} step={step_num} unexpected or duplicate ToolResult '{call_id}'"
                        );
                    }
                    other => panic!(
                        "seed={seed} step={step_num} Tool message contained non-ToolResult block: {other:?}"
                    ),
                }
            }
            if pending.is_empty() {
                expected_results = None;
            }
            continue;
        }

        assert_ne!(
            msg.role,
            ProjectedRole::Tool,
            "seed={seed} step={step_num} msg[{idx}] is an orphaned Tool message without preceding ToolUse"
        );

        let mut call_ids = HashSet::new();
        for block in &msg.blocks {
            if let ProjectedBlock::ToolUse { call_id, .. } = block {
                assert_eq!(
                    msg.role,
                    ProjectedRole::Assistant,
                    "seed={seed} step={step_num} ToolUse in non-Assistant message"
                );
                assert!(
                    call_ids.insert(call_id.clone()),
                    "seed={seed} step={step_num} duplicate ToolUse call_id '{call_id}'"
                );
            }
        }
        if !call_ids.is_empty() {
            expected_results = Some(call_ids);
        }
    }

    assert!(
        expected_results.is_none(),
        "seed={seed} step={step_num} dangling ToolUse without matching ToolResult: {expected_results:?}"
    );
}

#[test]
fn fuzz_step_preserves_kernel_invariants_across_random_event_sequences() {
    let untimed = fuzz_template();
    let mut timed = (*untimed).clone();
    timed.time.turn_budget = Some(std::time::Duration::from_millis(1_500));
    let timed = Arc::new(timed);
    let tool_names = ["read_tool", "untrusted_fetch", "keyed_write", "excl_write"];

    let mut head_moves = [0usize; 3];
    for seed in 1..=300u64 {
        let mut rng = SplitMix64::new(seed);
        let mut tpl = if seed % 2 == 0 { &timed } else { &untimed }.clone();
        if seed % 4 < 2 {
            Arc::make_mut(&mut tpl).tools.push(ToolSpec {
                name: borril_kernel::READ_ARTIFACT_TOOL.into(),
                description: "Read a stored result".into(),
                params_schema: json!({"type": "object"}),
                concurrency: ConcurrencyClass::ReadOnlyParallel,
                trust: TrustLevel::Trusted,
                deferred: false,
            });
        }
        let budget_ms = tpl.time.turn_budget.map(|b| b.as_millis() as u64);
        let mut state = InstanceState::new(
            InstanceId::new("fuzz_tutor", format!("u_{seed}")),
            tpl.clone(),
            1,
            Arc::new(ExecutionTreeBudget::with_spend_cap(
                16,
                Some(1_000_000),
                200_000,
            )),
            false,
        );

        let mut persisted_log: Vec<FrameEntry> = Vec::new();
        let mut persisted_batches: HashSet<u64> = HashSet::new();
        let mut seen_interactions: Vec<String> = Vec::new();
        let mut known_req_ids: Vec<u64> = vec![1];
        let mut known_batches: Vec<(u64, Vec<String>)> = Vec::new();
        let mut pending_compaction_seq: Option<u64> = None;
        let mut pending_pruning: Option<Vec<PruneCandidate>> = None;
        let mut pending_commit_turn: Option<String> = None;
        let mut pending_gate: Option<(String, u64)> = None;
        let mut pending_backoff: Option<(String, u64)> = None;
        let mut accepted_steers: usize = 0;
        let mut summarized_steers: usize = 0;
        let mut steers_evicted = false;
        let mut turn_counter: u64 = 0;
        let mut call_counter: u64 = 0;
        let mut now_ms: u64 = 1_000;

        for step_num in 0..100usize {
            now_ms += 50;

            let choice = rng.range(26);
            let event = match choice {
                0..=2
                    if state.active_turn.is_none() && state.lifecycle == LifecycleState::Active =>
                {
                    turn_counter += 1;
                    let port = if rng.range(4) == 0 { "gated" } else { "ask" };
                    pop(Envelope {
                        turn_id: format!("t{turn_counter}"),
                        port_id: port.into(),
                        sender: SenderRef::Host,
                        payload: json!({"q": format!("question {turn_counter}")}),
                        attachments: vec![],
                        host_truth: Some(json!({"step": turn_counter % 3})),
                        timestamp_ms: now_ms,
                        preamble: Vec::new(),
                        provenance: Default::default(),
                    })
                }
                3 => KernelEvent::SteeringArrived(SteerMessage {
                    content: format!("steer {step_num}"),
                    timestamp_ms: now_ms,
                    seq: 0,
                    sender: None,
                }),
                4 if !known_req_ids.is_empty() => {
                    let rid = known_req_ids[rng.range(known_req_ids.len())];
                    if rng.range(2) == 0 {
                        KernelEvent::ModelOutputStarted { request_id: rid }
                    } else {
                        KernelEvent::ModelPartialText {
                            request_id: rid,
                            accumulated_text: format!("partial {step_num}"),
                        }
                    }
                }
                5..=7 if !known_req_ids.is_empty() => {
                    let rid = *known_req_ids.last().unwrap();
                    let rid = if rng.range(5) == 0 {
                        known_req_ids[rng.range(known_req_ids.len())]
                    } else {
                        rid
                    };
                    let resp = match rng.range(6) {
                        0 | 1 => {
                            let n_calls = 1 + rng.range(3);
                            let mut calls = Vec::with_capacity(n_calls);
                            for _ in 0..n_calls {
                                call_counter += 1;
                                let name = tool_names[rng.range(tool_names.len())];
                                let mut c = PendingToolCall::new(
                                    format!("c{call_counter}"),
                                    name,
                                    json!({"k": rng.range(3)}),
                                );
                                c.approved = rng.range(4) == 0;
                                if rng.range(8) == 0 {
                                    c.args_error = Some("malformed json".into());
                                }
                                calls.push(c);
                            }
                            ModelResponse {
                                text: if rng.range(2) == 0 {
                                    Some("calling tools".into())
                                } else {
                                    None
                                },
                                structured_output: None,
                                tool_calls: calls,
                                reasoning_blocks: vec![],
                                stop_reason: if rng.range(6) == 0 {
                                    StopReason::Length
                                } else {
                                    StopReason::ToolUse
                                },
                                usage: TokenUsage {
                                    input_tokens: 80,
                                    output_tokens: 20,
                                    ..Default::default()
                                },
                            }
                        }
                        2 => ModelResponse {
                            text: Some(format!("answer {step_num}")),
                            structured_output: None,
                            tool_calls: vec![],
                            reasoning_blocks: vec![],
                            stop_reason: StopReason::EndTurn,
                            usage: TokenUsage {
                                input_tokens: 80,
                                output_tokens: 20,
                                ..Default::default()
                            },
                        },
                        3 => ModelResponse {
                            text: Some("partial".into()),
                            structured_output: None,
                            tool_calls: vec![],
                            reasoning_blocks: vec![],
                            stop_reason: StopReason::Aborted,
                            usage: TokenUsage::default(),
                        },
                        4 => ModelResponse {
                            text: Some("cut off".into()),
                            structured_output: None,
                            tool_calls: vec![],
                            reasoning_blocks: vec![],
                            stop_reason: StopReason::Length,
                            usage: TokenUsage::default(),
                        },
                        _ => ModelResponse {
                            text: Some("refused".into()),
                            structured_output: None,
                            tool_calls: vec![],
                            reasoning_blocks: vec![],
                            stop_reason: StopReason::ContentFilter,
                            usage: TokenUsage::default(),
                        },
                    };
                    KernelEvent::ModelCompleted {
                        now_ms: now_ms.saturating_sub(rng.range(400) as u64),
                        request_id: rid,
                        response: resp,
                    }
                }
                24 if !known_req_ids.is_empty() => KernelEvent::ModelCallUnaffordable {
                    request_id: *known_req_ids.last().unwrap(),
                    spend_limit: if rng.range(2) == 0 {
                        borril_kernel::SpendLimit::Cap
                    } else {
                        borril_kernel::SpendLimit::Ceiling
                    },
                },
                8 if !known_req_ids.is_empty() => {
                    let rid = *known_req_ids.last().unwrap();
                    let err = match rng.range(6) {
                        0 => ModelError::TransientRateLimit {
                            retry_after_ms: Some(10),
                        },
                        1 => ModelError::Overloaded {
                            retry_after_ms: None,
                        },
                        2 => ModelError::ContextOverflow {
                            detail: "overflow".into(),
                        },
                        3 => ModelError::ContentFiltered {
                            detail: "filtered".into(),
                        },
                        4 => ModelError::InvalidRequest {
                            detail: "400".into(),
                        },
                        _ => ModelError::Auth {
                            detail: "401".into(),
                        },
                    };
                    KernelEvent::ModelFailed {
                        request_id: rid,
                        error: err,
                        now_ms,
                    }
                }
                9 if !known_batches.is_empty() => {
                    let (bid, _) = &known_batches[rng.range(known_batches.len())];
                    let bid = *bid;
                    persisted_batches.insert(bid);
                    KernelEvent::ToolCallsPersisted { batch_id: bid }
                }
                10..=11 if !known_batches.is_empty() => {
                    let (bid, cids) = known_batches.last().unwrap().clone();
                    let cid = cids[rng.range(cids.len())].clone();
                    let outcome = match rng.range(4) {
                        0 | 1 => ToolExecutionOutcome::Ok {
                            details: None,
                            content: json!({"ok": rng.range(2)}),
                            raw_byte_len: 12,
                            profile_patch: Some(ProfilePatch::Upsert {
                                slot: "facts".into(),
                                key: "k".into(),
                                value: "v".into(),
                            }),
                            trust: if rng.range(3) == 0 {
                                TrustLevel::UntrustedExternal
                            } else {
                                TrustLevel::Trusted
                            },
                            attachments: Vec::new(),
                        },
                        2 => ToolExecutionOutcome::Error {
                            message: "tool err".into(),
                        },
                        _ => {
                            let iid = format!("int_{step_num}");
                            seen_interactions.push(iid.clone());
                            ToolExecutionOutcome::Suspend {
                                interaction: PendingInteraction {
                                    interaction_id: iid,
                                    kind: "ask".into(),
                                    prompt: "ok?".into(),
                                    payload: json!({}),
                                    on_steer: if rng.range(2) == 0 {
                                        OnSteerPolicy::Keep
                                    } else {
                                        OnSteerPolicy::Cancel
                                    },
                                },
                            }
                        }
                    };
                    KernelEvent::ToolCallFinished {
                        now_ms: now_ms.saturating_sub(rng.range(400) as u64),
                        batch_id: bid,
                        call_id: cid,
                        outcome,
                    }
                }
                12 if !seen_interactions.is_empty() => {
                    let iid = seen_interactions[rng.range(seen_interactions.len())].clone();
                    if rng.range(2) == 0 {
                        KernelEvent::SuspensionPersisted {
                            interaction_id: iid,
                        }
                    } else {
                        let decision = match rng.range(3) {
                            0 => ResumeDecision::Approve,
                            1 => ResumeDecision::Edit {
                                new_args: json!({"edited": true}),
                            },
                            _ => ResumeDecision::Reject {
                                source: DenialSource::User,
                                reason: "no".into(),
                            },
                        };
                        KernelEvent::HostResume {
                            interaction_id: iid,
                            decision,
                            now_ms,
                            answerer: Default::default(),
                        }
                    }
                }
                13 => {
                    let reason = match rng.range(2) {
                        0 => CancelReason::UserStop {
                            scope: CancelScope::Turn,
                        },
                        _ => CancelReason::DaemonHandoff,
                    };
                    KernelEvent::CancelRequested { reason }
                }
                14 if pending_commit_turn.is_some() => KernelEvent::TurnCommitted {
                    cost: TurnCost::default(),
                    turn_id: pending_commit_turn.take().unwrap(),
                    now_ms,
                },
                15 if pending_compaction_seq.is_some() => {
                    let seq = pending_compaction_seq.take().unwrap();
                    if rng.range(3) == 0 {
                        KernelEvent::CompactionFailed {
                            detail: "failed".into(),
                        }
                    } else {
                        KernelEvent::CompactionCompleted {
                            epoch: None,
                            summary: "compact summary".into(),
                            new_checkpoint_seq: seq,
                        }
                    }
                }
                16 if pending_gate.is_some() => {
                    let (tid, generation) = pending_gate.take().unwrap();
                    let verdict = if rng.range(2) == 0 {
                        GateVerdict::Pass {
                            normalized_output: None,
                        }
                    } else {
                        GateVerdict::Fail {
                            diagnostics: "bad".into(),
                            retryable: rng.range(2) == 0,
                        }
                    };
                    KernelEvent::PortGateResult {
                        turn_id: tid,
                        generation,
                        verdict,
                    }
                }
                17 if pending_backoff.is_some() => {
                    let (tid, generation) = pending_backoff.take().unwrap();
                    KernelEvent::BackoffElapsed {
                        turn_id: tid,
                        generation,
                    }
                }
                18 if !known_batches.is_empty() => {
                    let (bid, _) = known_batches.last().unwrap();
                    KernelEvent::TimeBudgetElapsed {
                        turn_id: format!("t{turn_counter}"),
                        batch_id: *bid,
                        now_ms: now_ms + rng.range(3_000) as u64,
                    }
                }
                19 if rng.range(2) == 0 => KernelEvent::CompactRequested {
                    port_id: "ask".into(),
                    use_fallback: false,
                    instructions: Some(format!("focus {step_num}")),
                },
                20 => KernelEvent::UndoRequested {
                    op_id: format!("u{step_num}"),
                    turns: rng.range(3) as u32 + 1,
                    queued_messages: u32::from(rng.range(6) == 0),
                    now_ms,
                },
                21 => KernelEvent::RedoRequested {
                    op_id: format!("r{step_num}"),
                    queued_messages: 0,
                    now_ms,
                },
                22 => {
                    let targets: Vec<String> = state
                        .frame
                        .entries()
                        .iter()
                        .filter(|e| matches!(e.kind, FrameEntryKind::UserInput { .. }))
                        .map(|e| e.turn_id.clone())
                        .collect();
                    let replaces = if targets.is_empty() {
                        "missing".to_string()
                    } else {
                        targets[rng.range(targets.len())].clone()
                    };
                    turn_counter += 1;
                    KernelEvent::EditRequested {
                        replaces_turn_id: replaces,
                        envelope: Envelope {
                            turn_id: format!("t{turn_counter}"),
                            port_id: "ask".into(),
                            sender: SenderRef::Host,
                            payload: json!({"q": format!("edited {turn_counter}")}),
                            attachments: vec![],
                            host_truth: Some(json!({"step": turn_counter % 3})),
                            timestamp_ms: now_ms,
                            preamble: Vec::new(),
                            provenance: Default::default(),
                        },
                        queued_messages: 0,
                        now_ms,
                    }
                }
                23 if pending_pruning.is_some() => {
                    let candidates = pending_pruning.take().unwrap();
                    if rng.range(3) == 0 {
                        KernelEvent::ContextPruningFailed {
                            detail: "prune failed".into(),
                        }
                    } else {
                        let thinking_floor_seq =
                            candidates.iter().map(|c| c.seq).max().unwrap_or(0);
                        let edits = candidates
                            .into_iter()
                            .map(|c| ContextEditReplacement {
                                target_seq: c.seq,
                                replacement: json!({
                                    "compacted_observation": true,
                                    "tool": c.tool_name,
                                    "artifact_id": format!("art-{}", c.seq),
                                }),
                            })
                            .collect();
                        KernelEvent::ContextPruned {
                            edits,
                            thinking_floor_seq,
                        }
                    }
                }
                _ => KernelEvent::IdleTimerFired { now_ms },
            };
            let visible_before = state.frame.entries().to_vec();

            let was_aborted_or_length_or_filter = matches!(
                &event,
                KernelEvent::ModelCompleted { response, .. }
                    if matches!(
                        response.stop_reason,
                        StopReason::Aborted | StopReason::Length | StopReason::ContentFilter
                    )
            );

            if matches!(event, KernelEvent::SteeringArrived(_)) && state.accepts_steer() {
                accepted_steers += 1;
            }
            if matches!(
                event,
                KernelEvent::FenceLost { .. }
                    | KernelEvent::CancelRequested {
                        reason: CancelReason::DaemonHandoff
                    }
            ) {
                steers_evicted = true;
            }
            let steers_before: Vec<u64> = state
                .frame
                .entries()
                .iter()
                .filter(|e| e.metadata.is_steer)
                .map(|e| e.seq)
                .collect();
            let effects = step(&mut state, event);
            summarized_steers += steers_before
                .iter()
                .filter(|seq| {
                    **seq < state.checkpoint_seq
                        && !state.frame.entries().iter().any(|e| e.seq == **seq)
                })
                .count();
            assert!(
                state.active_turn.is_some() || state.pending_steers.is_empty(),
                "seed={seed} step={step_num}: a steer outlived its turn"
            );
            if !steers_evicted {
                let recorded = state
                    .frame
                    .entries()
                    .iter()
                    .filter(|e| e.metadata.is_steer)
                    .count()
                    + summarized_steers
                    + state.pending_steers.len()
                    + state
                        .suspended
                        .as_ref()
                        .map_or(0, |s| s.pending_steers.len());
                if effects
                    .iter()
                    .any(|e| matches!(e, Effect::PersistHeadMove { .. }))
                {
                    accepted_steers = recorded;
                }
                assert_eq!(
                    recorded, accepted_steers,
                    "seed={seed} step={step_num}: an accepted steer was lost or duplicated"
                );
            }

            for eff in &effects {
                match eff {
                    Effect::PersistFrameAppend { entries, .. }
                    | Effect::PersistHeadMove { entries, .. } => {
                        if let Effect::PersistHeadMove {
                            event, dispatch, ..
                        } = eff
                        {
                            let i = match (event, dispatch) {
                                (_, Some(_)) => 2,
                                (HostEvent::TurnsRedone(_), _) => 1,
                                _ => 0,
                            };
                            head_moves[i] += 1;
                        }
                        persisted_log.extend(entries.iter().cloned())
                    }
                    Effect::PersistToolCalls {
                        assistant_entry, ..
                    } => persisted_log.push(assistant_entry.clone()),
                    Effect::HeadMoveRefused { .. } => assert_eq!(
                        state.frame.entries(),
                        visible_before.as_slice(),
                        "seed={seed} step={step_num}: a refused head move changed the log"
                    ),
                    _ => {}
                }
            }
            assert!(
                state
                    .frame
                    .entries()
                    .windows(2)
                    .all(|w| w[0].seq < w[1].seq),
                "seed={seed} step={step_num}: visible entries out of order"
            );
            let replayed: Vec<FrameEntry> = FrameLog::from_persisted(persisted_log.clone())
                .entries()
                .iter()
                .filter(|e| e.seq >= state.checkpoint_seq)
                .cloned()
                .collect();
            assert_eq!(
                replayed.as_slice(),
                state.frame.entries(),
                "seed={seed} step={step_num}: the persisted log does not replay to the live head"
            );
            let ranges = HiddenRanges::from_markers(&persisted_log);
            let mut by_ranges: Vec<FrameEntry> = persisted_log
                .iter()
                .filter(|e| !ranges.hides(e) && e.seq >= state.checkpoint_seq)
                .cloned()
                .collect();
            by_ranges.sort_by_key(|e| e.seq);
            assert_eq!(
                by_ranges.as_slice(),
                state.frame.entries(),
                "seed={seed} step={step_num}: hidden ranges disagree with the replayed head"
            );

            let out_of_time = match (budget_ms, state.active_turn.as_ref()) {
                (Some(budget), Some(turn)) => turn.time_used_ms() >= budget,
                _ => false,
            };
            if out_of_time {
                assert!(
                    !effects
                        .iter()
                        .any(|e| matches!(e, Effect::PersistToolCalls { .. })),
                    "seed={seed} step={step_num}: tool calls persisted after the time budget ran out"
                );
                if let Some(TurnPhase::CallingModel {
                    is_final_completion,
                    ..
                }) = state.active_turn.as_ref().map(|t| &t.phase)
                    && effects
                        .iter()
                        .any(|e| matches!(e, Effect::CallModel { .. }))
                {
                    assert!(
                        *is_final_completion,
                        "seed={seed} step={step_num}: model called without a final notice after the time budget ran out"
                    );
                }
            }
            for eff in &effects {
                assert!(
                    !matches!(
                        eff,
                        Effect::EmitHostEvent(HostEvent::ProactiveCheckFailed { .. })
                    ),
                    "seed={seed} step={step_num}: the kernel reported a proactive check, which only the runtime runs"
                );
                if let Effect::PersistFrameAppend { entries, .. } = eff {
                    for entry in entries {
                        if let FrameEntryKind::ToolResult(_) = entry.kind
                            && budget_ms.is_some()
                        {
                            assert!(
                                entry
                                    .metadata
                                    .stamp
                                    .as_deref()
                                    .is_some_and(|s| s.starts_with("[time: ")),
                                "seed={seed} step={step_num}: tool result without a budget note"
                            );
                        }
                    }
                }
            }

            if state.suspended.is_some() {
                assert_eq!(
                    state.lifecycle,
                    LifecycleState::Suspended,
                    "seed={seed} step={step_num}: state.suspended is Some while lifecycle={:?}",
                    state.lifecycle
                );
                assert!(
                    state.active_turn.is_none(),
                    "seed={seed} step={step_num}: state.suspended is Some while active_turn is Some"
                );
            }

            for eff in &effects {
                match eff {
                    Effect::CallModel {
                        request_id,
                        request,
                        ..
                    } => {
                        known_req_ids.push(*request_id);
                        assert_wire_projection_invariants(request, seed, step_num);
                    }
                    Effect::PersistToolCalls {
                        batch_id,
                        assistant_entry,
                        ..
                    } => {
                        if let FrameEntryKind::AssistantToolCalls { calls, .. } =
                            &assistant_entry.kind
                        {
                            known_batches.push((
                                *batch_id,
                                calls.iter().map(|c| c.call_id.clone()).collect(),
                            ));
                        }
                    }
                    Effect::ExecuteToolBatch { batch_id, calls } => {
                        assert!(
                            persisted_batches.contains(batch_id),
                            "seed={seed} step={step_num}: ExecuteToolBatch({batch_id}) emitted before ToolCallsPersisted!"
                        );
                        for c in calls {
                            if state.permissions.tool(&c.tool_name) != Permission::Allow
                                && c.concurrency.is_mutating()
                            {
                                assert!(
                                    c.approved,
                                    "seed={seed} step={step_num}: unapproved mutating tool '{}' executed without review!",
                                    c.tool_name
                                );
                            }
                        }
                    }
                    Effect::PersistSuspension { snapshot, .. } => {
                        seen_interactions.push(snapshot.interaction.interaction_id.clone());
                    }
                    Effect::PruneContext { candidates, .. } => {
                        pending_pruning = Some(candidates.clone());
                    }
                    Effect::CompactContext {
                        new_checkpoint_seq, ..
                    } => {
                        pending_compaction_seq = Some(*new_checkpoint_seq);
                    }
                    Effect::CommitTurn {
                        turn_id, outcome, ..
                    } => {
                        if was_aborted_or_length_or_filter {
                            assert!(
                                !matches!(outcome, TurnOutcome::Completed { .. }),
                                "seed={seed} step={step_num}: Aborted/Length/ContentFilter committed as Completed!"
                            );
                        }
                        pending_commit_turn = Some(turn_id.clone());
                    }
                    Effect::RunPortGate {
                        turn_id,
                        generation,
                        ..
                    } => {
                        pending_gate = Some((turn_id.clone(), *generation));
                    }
                    Effect::ScheduleBackoff {
                        turn_id,
                        generation,
                        ..
                    } => {
                        pending_backoff = Some((turn_id.clone(), *generation));
                    }
                    _ => {}
                }
            }
        }
    }
    assert!(
        head_moves.iter().all(|n| *n > 0),
        "undo, redo and edit must each be accepted at least once: {head_moves:?}"
    );
}
