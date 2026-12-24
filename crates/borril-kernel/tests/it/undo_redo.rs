use borril_kernel::*;
use serde_json::{Value, json};
use std::sync::Arc;

fn tool(name: &str, trust: TrustLevel) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: format!("{name} tool"),
        params_schema: json!({"type": "object"}),
        concurrency: ConcurrencyClass::ReadOnlyParallel,
        trust,
        deferred: false,
    }
}

fn template() -> Arc<TemplateSpec> {
    Arc::new(TemplateSpec {
        id: "coach".into(),
        version: "0.1.0".into(),
        persona: "You are a running coach.".into(),
        model_policy: ModelPolicy {
            primary: ModelRef {
                provider: "anthropic".into(),
                model: "claude-sonnet-5-5".into(),
                reasoning_effort: None,
            },
            utility: None,
            fallback: None,
            switchable: Vec::new(),
        },
        pinned_skills: vec![],
        available_skills: vec![],
        tools: vec![
            tool("save_note", TrustLevel::Trusted),
            tool("web_fetch", TrustLevel::UntrustedExternal),
            tool("propose_plan", TrustLevel::Trusted),
        ],
        allowed_subagents: vec![],
        max_subagent_depth: borril_kernel::Limit::At(3),
        ports: vec![PortSpec {
            id: "ask".into(),
            output_schema: None,
            stream_mode: StreamMode::LiveText,
            has_verifier_gate: false,
            max_gate_retries: 0,
            reasoning_effort: None,
        }],
        core_profile_schema: CoreProfileSchema {
            max_total_chars: 1000,
            slots: vec![CoreProfileSlotSpec {
                name: "goals".into(),
                max_entries: 4,
                max_entry_chars: 120,
            }],
        },
        budget_policy: BudgetPolicy::default(),
        auto_recall_vault: false,
        auto_recall_limit: 5,
        background_review: false,
        time: TimeSettings::default(),
        prompt: Default::default(),
    })
}

fn instance(is_child: bool) -> InstanceState {
    InstanceState::new(
        InstanceId::new("coach", "user42"),
        template(),
        7,
        Arc::new(ExecutionTreeBudget::new(100)),
        is_child,
    )
}

fn envelope(turn_id: &str, text: &str, ts: u64, truth: Value) -> Envelope {
    Envelope {
        turn_id: turn_id.into(),
        port_id: "ask".into(),
        sender: SenderRef::Host,
        payload: json!(text),
        attachments: vec![],
        host_truth: Some(truth),
        timestamp_ms: ts,
        preamble: Vec::new(),
        provenance: Default::default(),
    }
}

fn pop(env: Envelope) -> KernelEvent {
    KernelEvent::MailboxPop {
        epoch: None,
        turn_spent_before_microdollars: 0,
        now_ms: env.timestamp_ms,
        envelope: env,
        zone: Some(ZoneOffset::utc()),
        turn_started_at_ms: None,
    }
}

fn response(text: Option<&str>, calls: Vec<PendingToolCall>, input_tokens: u32) -> ModelResponse {
    ModelResponse {
        text: text.map(Into::into),
        structured_output: None,
        stop_reason: if calls.is_empty() {
            StopReason::EndTurn
        } else {
            StopReason::ToolUse
        },
        tool_calls: calls,
        reasoning_blocks: vec![],
        usage: TokenUsage {
            input_tokens,
            output_tokens: 10,
            ..Default::default()
        },
    }
}

struct Log {
    persisted: Vec<FrameEntry>,
    requests: Vec<ProjectedRequest>,
}

impl Log {
    fn new() -> Self {
        Self {
            persisted: Vec::new(),
            requests: Vec::new(),
        }
    }

    fn record(&mut self, effects: &[Effect]) {
        for effect in effects {
            match effect {
                Effect::PersistFrameAppend { entries, .. }
                | Effect::PersistHeadMove { entries, .. } => {
                    self.persisted.extend(entries.iter().cloned())
                }
                Effect::PersistToolCalls {
                    assistant_entry, ..
                } => self.persisted.push(assistant_entry.clone()),
                Effect::CallModel { request, .. } => self.requests.push(request.clone()),
                _ => {}
            }
        }
    }

    fn step(&mut self, s: &mut InstanceState, event: KernelEvent) -> Vec<Effect> {
        let effects = step(s, event);
        self.record(&effects);
        effects
    }
}

fn call_id(effects: &[Effect]) -> u64 {
    effects
        .iter()
        .find_map(|e| match e {
            Effect::CallModel { request_id, .. } => Some(*request_id),
            _ => None,
        })
        .expect("CallModel")
}

fn batch_id(effects: &[Effect]) -> u64 {
    effects
        .iter()
        .find_map(|e| match e {
            Effect::PersistToolCalls { batch_id, .. } => Some(*batch_id),
            _ => None,
        })
        .expect("PersistToolCalls")
}

fn commit(log: &mut Log, s: &mut InstanceState, turn_id: &str, effects: &[Effect]) {
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::CommitTurn { .. })),
        "expected CommitTurn, got {effects:?}"
    );
    log.step(
        s,
        KernelEvent::TurnCommitted {
            cost: TurnCost::default(),
            turn_id: turn_id.into(),
            now_ms: 0,
        },
    );
}

fn answer(log: &mut Log, s: &mut InstanceState, turn_id: &str, started: &[Effect]) {
    let e = log.step(
        s,
        KernelEvent::ModelCompleted {
            request_id: call_id(started),
            response: response(Some(&format!("answer to {turn_id}")), vec![], 0),
            now_ms: 0,
        },
    );
    commit(log, s, turn_id, &e);
}

fn text_turn(log: &mut Log, s: &mut InstanceState, turn_id: &str, ts: u64, truth: Value) {
    let started = log.step(
        s,
        pop(envelope(turn_id, &format!("q {turn_id}"), ts, truth)),
    );
    answer(log, s, turn_id, &started);
}

fn tool_turn(
    log: &mut Log,
    s: &mut InstanceState,
    turn_id: &str,
    ts: u64,
    tool_name: &str,
    trust: TrustLevel,
    patch: Option<ProfilePatch>,
) {
    let started = log.step(s, pop(envelope(turn_id, "use a tool", ts, json!({}))));
    let call = format!("call_{turn_id}");
    let e = log.step(
        s,
        KernelEvent::ModelCompleted {
            request_id: call_id(&started),
            response: response(
                None,
                vec![PendingToolCall::new(&call, tool_name, json!({}))],
                0,
            ),
            now_ms: 0,
        },
    );
    let b = batch_id(&e);
    log.step(s, KernelEvent::ToolCallsPersisted { batch_id: b });
    let e = log.step(
        s,
        KernelEvent::ToolCallFinished {
            batch_id: b,
            call_id: call,
            outcome: ToolExecutionOutcome::Ok {
                details: None,
                content: json!("tool output"),
                raw_byte_len: 11,
                profile_patch: patch,
                trust,
                attachments: Vec::new(),
            },
            now_ms: 0,
        },
    );
    answer(log, s, turn_id, &e);
}

fn boundary(s: &InstanceState) -> ProjectedRequest {
    project_request(
        &s.template,
        "ask",
        s.epoch_core_profile(),
        &s.host_truth_baseline,
        &s.frame,
        s.checkpoint_seq,
        s.compaction_summary.as_deref(),
        0,
        s.thinking_floor_seq,
    )
}

fn bytes(request: &ProjectedRequest) -> String {
    serde_json::to_string_pretty(request).unwrap()
}

fn assert_extends(prefix: &ProjectedRequest, request: &ProjectedRequest) {
    let mut head = request.clone();
    assert!(head.layer3_messages.len() > prefix.layer3_messages.len());
    head.layer3_messages.truncate(prefix.layer3_messages.len());
    head.estimated_input_tokens = prefix.estimated_input_tokens;
    head.stream_gen = prefix.stream_gen;
    assert_eq!(bytes(&head), bytes(prefix));
}

fn undo(s: &mut InstanceState, turns: u32) -> Vec<Effect> {
    step(
        s,
        KernelEvent::UndoRequested {
            op_id: "undo".into(),
            turns,
            queued_messages: 0,
            now_ms: 9_000,
        },
    )
}

fn redo(s: &mut InstanceState) -> Vec<Effect> {
    step(
        s,
        KernelEvent::RedoRequested {
            op_id: "redo".into(),
            queued_messages: 0,
            now_ms: 9_000,
        },
    )
}

fn edit(s: &mut InstanceState, replaces: &str, env: Envelope, queued: u32) -> Vec<Effect> {
    step(
        s,
        KernelEvent::EditRequested {
            replaces_turn_id: replaces.into(),
            now_ms: env.timestamp_ms,
            envelope: env,
            queued_messages: queued,
        },
    )
}

fn refusal(effects: &[Effect]) -> HeadMoveRefusal {
    match effects {
        [Effect::HeadMoveRefused { refusal, .. }] => refusal.clone(),
        other => panic!("expected a single refusal, got {other:?}"),
    }
}

fn report(effects: &[Effect]) -> (HostEvent, Vec<FrameEntry>) {
    effects
        .iter()
        .find_map(|e| match e {
            Effect::PersistHeadMove { event, entries, .. } => {
                Some((event.clone(), entries.clone()))
            }
            _ => None,
        })
        .expect("PersistHeadMove")
}

fn three_turns() -> (Log, InstanceState, Vec<ProjectedRequest>) {
    let mut log = Log::new();
    let mut s = instance(false);
    let mut boundaries = vec![boundary(&s)];
    text_turn(&mut log, &mut s, "t1", 1_000, json!({"km": 5}));
    boundaries.push(boundary(&s));
    text_turn(&mut log, &mut s, "t2", 2_000, json!({"km": 7}));
    boundaries.push(boundary(&s));
    text_turn(&mut log, &mut s, "t3", 3_000, json!({"km": 7}));
    boundaries.push(boundary(&s));
    (log, s, boundaries)
}

#[test]
fn undo_then_redo_is_the_identity() {
    let (log, mut s, boundaries) = three_turns();
    let before = s.frame.entries().to_vec();
    let last_message = s.last_message_at_ms;

    let e = undo(&mut s, 2);
    let (event, markers) = report(&e);
    let HostEvent::TurnsUndone(r) = event else {
        panic!("expected TurnsUndone")
    };
    assert_eq!(r.turn_ids, vec!["t2".to_string(), "t3".to_string()]);
    assert_eq!(markers.len(), 1);
    assert!(s.frame.entries().iter().all(|e| e.turn_id == "t1"));
    assert_eq!(bytes(&boundary(&s)), bytes(&boundaries[1]));
    assert_eq!(s.last_message_at_ms, Some(1_000));

    let e = redo(&mut s);
    let (event, _) = report(&e);
    let HostEvent::TurnsRedone(r) = event else {
        panic!("expected TurnsRedone")
    };
    assert_eq!(r.turn_ids, vec!["t2".to_string(), "t3".to_string()]);
    assert_eq!(s.frame.entries(), before.as_slice());
    assert_eq!(bytes(&boundary(&s)), bytes(&boundaries[3]));
    assert_eq!(s.last_message_at_ms, last_message);
    assert_eq!(refusal(&redo(&mut s)), HeadMoveRefusal::NothingToRedo);
    drop(log);
}

#[test]
fn restoring_a_history_snapshot_undoes_a_head_move() {
    let (log, mut s, boundaries) = three_turns();
    let before = s.frame.entries().to_vec();
    let version = s.history_version;
    let last_message = s.last_message_at_ms;

    let snapshot = s.history_snapshot();
    let _ = undo(&mut s, 2);
    assert_ne!(s.frame.entries(), before.as_slice());

    s.restore_history(snapshot);
    assert_eq!(s.frame.entries(), before.as_slice());
    assert_eq!(s.history_version, version);
    assert_eq!(s.last_message_at_ms, last_message);
    assert_eq!(bytes(&boundary(&s)), bytes(&boundaries[3]));
    drop(log);
}

#[test]
fn hydration_restores_history_and_keeps_lifecycle_active_without_a_suspension() {
    let (log, s, boundaries) = three_turns();
    let mut fresh = instance(false);
    fresh.hydrate(Hydration {
        history_version: s.history_version,
        checkpoint_seq: s.checkpoint_seq,
        compaction_summary: s.compaction_summary.clone(),
        host_truth_baseline: s.host_truth_baseline.clone(),
        core_profile: s.core_profile.clone(),
        core_profile_baseline: s.core_profile_baseline.clone(),
        thinking_floor_seq: s.thinking_floor_seq,
        suspended: None,
        frame: FrameLog::from_persisted(s.frame.entries().to_vec()),
        last_message_at_ms: s.last_message_at_ms,
    });
    assert_eq!(fresh.lifecycle, LifecycleState::Active);
    assert!(fresh.suspended.is_none());
    assert_eq!(fresh.history_version, s.history_version);
    assert_eq!(fresh.summary_floor_seq, s.thinking_floor_seq);
    assert_eq!(fresh.last_message_at_ms, s.last_message_at_ms);
    assert_eq!(fresh.frame.entries(), s.frame.entries());
    drop((log, boundaries));
}

#[test]
fn undo_steps_back_one_turn_at_a_time_and_redo_unwinds_in_order() {
    let (_, mut s, boundaries) = three_turns();
    undo(&mut s, 1);
    assert_eq!(bytes(&boundary(&s)), bytes(&boundaries[2]));
    undo(&mut s, 1);
    assert_eq!(bytes(&boundary(&s)), bytes(&boundaries[1]));
    undo(&mut s, 1);
    assert!(s.frame.entries().is_empty());
    assert!(boundaries[0].layer3_messages.is_empty());
    assert_eq!(
        s.host_truth_baseline,
        json!({"km": 5}),
        "the epoch snapshot frozen by the first turn stays"
    );
    assert_eq!(s.last_message_at_ms, None);
    assert_eq!(
        refusal(&undo(&mut s, 1)),
        HeadMoveRefusal::NotEnoughTurns {
            requested: 1,
            available: 0
        }
    );
    redo(&mut s);
    assert_eq!(bytes(&boundary(&s)), bytes(&boundaries[1]));
    redo(&mut s);
    assert_eq!(bytes(&boundary(&s)), bytes(&boundaries[2]));
    redo(&mut s);
    assert_eq!(bytes(&boundary(&s)), bytes(&boundaries[3]));
}

#[test]
fn after_undo_the_next_request_extends_the_boundary_request() {
    let mut log = Log::new();
    let mut s = instance(false);
    text_turn(&mut log, &mut s, "t1", 1_000, json!({"km": 5}));
    let at_boundary = boundary(&s);

    let started = log.step(&mut s, pop(envelope("t2", "q t2", 2_000, json!({"km": 9}))));
    let undone_first_request = log.requests.last().unwrap().clone();
    assert_extends(&at_boundary, &undone_first_request);
    let e = log.step(
        &mut s,
        KernelEvent::ModelCompleted {
            request_id: call_id(&started),
            response: response(Some("a2"), vec![], 4_000),
            now_ms: 0,
        },
    );
    commit(&mut log, &mut s, "t2", &e);

    undo(&mut s, 1);
    let after_undo = boundary(&s);
    let mut expected = at_boundary.clone();
    expected.estimated_input_tokens = after_undo.estimated_input_tokens;
    assert_eq!(bytes(&after_undo), bytes(&expected));

    log.step(&mut s, pop(envelope("t3", "q t3", 3_000, json!({"km": 9}))));
    let next = log.requests.last().unwrap().clone();
    assert_extends(&at_boundary, &next);
    assert!(
        s.frame.entries().iter().any(|e| e.turn_id == "t3"
            && matches!(&e.kind, FrameEntryKind::HostTruthDiff { diff } if *diff == json!({"km": 9}))),
        "the host-truth change made in the undone turn is sent again"
    );
}

#[test]
fn undo_without_usage_reports_an_identical_request() {
    let mut log = Log::new();
    let mut s = instance(false);
    text_turn(&mut log, &mut s, "t1", 1_000, json!({}));
    let at_boundary = boundary(&s);
    text_turn(&mut log, &mut s, "t2", 2_000, json!({}));
    undo(&mut s, 1);
    assert_eq!(boundary(&s), at_boundary);
    assert_eq!(bytes(&boundary(&s)), bytes(&at_boundary));
}

#[test]
fn redo_is_invalid_once_a_new_turn_starts_and_after_a_restart() {
    let (mut log, mut s, _) = three_turns();
    let e = undo(&mut s, 1);
    log.record(&e);
    text_turn(&mut log, &mut s, "t4", 4_000, json!({"km": 7}));
    assert_eq!(refusal(&redo(&mut s)), HeadMoveRefusal::NothingToRedo);

    let restored = FrameLog::from_persisted(log.persisted.clone());
    assert_eq!(restored.entries(), s.frame.entries());
    assert!(restored.redo_top().is_none());
    assert!(
        restored.entries().iter().all(|e| e.turn_id != "t3"),
        "hidden entries stay hidden after a restart"
    );
}

#[test]
fn a_restart_between_undo_and_redo_keeps_the_head_and_the_redo() {
    let (mut log, mut s, boundaries) = three_turns();
    let e = undo(&mut s, 2);
    log.record(&e);

    let mut rehydrated = instance(false);
    rehydrated.frame = FrameLog::from_persisted(log.persisted.clone());
    rehydrated.host_truth_baseline = s.host_truth_baseline.clone();
    rehydrated.core_profile_baseline = s.core_profile_baseline.clone();
    rehydrated.last_message_at_ms = s.last_message_at_ms;
    assert_eq!(rehydrated.frame.entries(), s.frame.entries());
    assert_eq!(bytes(&boundary(&rehydrated)), bytes(&boundaries[1]));
    assert!(rehydrated.frame.head_moved());

    let e = redo(&mut rehydrated);
    log.record(&e);
    assert_eq!(bytes(&boundary(&rehydrated)), bytes(&boundaries[3]));
    assert_eq!(rehydrated.last_message_at_ms, Some(3_000));
    let again = FrameLog::from_persisted(log.persisted.clone());
    assert_eq!(again.entries(), rehydrated.frame.entries());
    assert!(again.redo_top().is_none());
}

#[test]
fn undo_redo_and_edit_are_refused_while_a_turn_runs() {
    let (_, mut s, _) = three_turns();
    step(&mut s, pop(envelope("t4", "q t4", 4_000, json!({}))));
    let before = s.frame.entries().to_vec();
    assert_eq!(refusal(&undo(&mut s, 1)), HeadMoveRefusal::Busy);
    assert_eq!(refusal(&redo(&mut s)), HeadMoveRefusal::Busy);
    assert_eq!(
        refusal(&edit(
            &mut s,
            "t2",
            envelope("e2", "edited", 5_000, json!({})),
            0
        )),
        HeadMoveRefusal::Busy
    );
    assert_eq!(s.frame.entries(), before.as_slice());
}

#[test]
fn undo_redo_and_edit_are_refused_while_an_approval_is_pending() {
    let (_, mut s, _) = three_turns();
    let started = step(&mut s, pop(envelope("t4", "plan", 4_000, json!({}))));
    let e = step(
        &mut s,
        KernelEvent::ModelCompleted {
            request_id: call_id(&started),
            response: response(
                None,
                vec![PendingToolCall::new("c4", "propose_plan", json!({}))],
                0,
            ),
            now_ms: 0,
        },
    );
    let b = batch_id(&e);
    step(&mut s, KernelEvent::ToolCallsPersisted { batch_id: b });
    step(
        &mut s,
        KernelEvent::ToolCallFinished {
            batch_id: b,
            call_id: "c4".into(),
            outcome: ToolExecutionOutcome::Suspend {
                interaction: PendingInteraction {
                    interaction_id: "i4".into(),
                    kind: "approval".into(),
                    prompt: "Approve?".into(),
                    payload: json!({}),
                    on_steer: OnSteerPolicy::Keep,
                },
            },
            now_ms: 0,
        },
    );
    step(
        &mut s,
        KernelEvent::SuspensionPersisted {
            interaction_id: "i4".into(),
        },
    );
    assert_eq!(s.lifecycle, LifecycleState::Suspended);
    let before = s.frame.entries().to_vec();
    assert_eq!(refusal(&undo(&mut s, 1)), HeadMoveRefusal::Suspended);
    assert_eq!(refusal(&redo(&mut s)), HeadMoveRefusal::Suspended);
    assert_eq!(
        refusal(&edit(
            &mut s,
            "t2",
            envelope("e2", "edited", 5_000, json!({})),
            0
        )),
        HeadMoveRefusal::Suspended
    );
    assert_eq!(s.frame.entries(), before.as_slice());
}

#[test]
fn undo_is_refused_with_queued_messages_or_pending_steers() {
    let (_, mut s, _) = three_turns();
    let e = step(
        &mut s,
        KernelEvent::UndoRequested {
            op_id: "u".into(),
            turns: 1,
            queued_messages: 2,
            now_ms: 0,
        },
    );
    assert_eq!(refusal(&e), HeadMoveRefusal::QueuedMessages { count: 2 });
    assert_eq!(
        refusal(&edit(
            &mut s,
            "t2",
            envelope("e2", "edited", 5_000, json!({})),
            1
        )),
        HeadMoveRefusal::QueuedMessages { count: 1 }
    );

    step(
        &mut s,
        KernelEvent::SteeringArrived(SteerMessage {
            content: "also add hills".into(),
            timestamp_ms: 4_000,
            seq: 0,
            sender: None,
        }),
    );
    assert!(
        s.pending_steers.is_empty(),
        "an idle instance takes no steers"
    );
    s.pending_steers.push_back(SteerMessage {
        content: "also add hills".into(),
        timestamp_ms: 4_000,
        seq: 0,
        sender: None,
    });
    assert_eq!(refusal(&undo(&mut s, 1)), HeadMoveRefusal::PendingSteers);
    assert_eq!(refusal(&redo(&mut s)), HeadMoveRefusal::PendingSteers);
    assert_eq!(s.frame.entries().last().unwrap().turn_id, "t3");
}

#[test]
fn a_subagent_instance_refuses_undo() {
    let mut log = Log::new();
    let mut s = instance(true);
    text_turn(&mut log, &mut s, "t1", 1_000, json!({}));
    assert_eq!(refusal(&undo(&mut s, 1)), HeadMoveRefusal::ChildInstance);
}

#[test]
fn undo_stops_at_the_summary_horizon_and_compaction_ends_redo() {
    let (_, mut s, _) = three_turns();
    let t2_last = s
        .frame
        .entries()
        .iter()
        .filter(|e| e.turn_id == "t2")
        .map(|e| e.seq)
        .max()
        .unwrap();
    s.summary_floor_seq = t2_last;
    assert_eq!(
        refusal(&undo(&mut s, 2)),
        HeadMoveRefusal::Compacted {
            turn_id: "t2".into()
        }
    );
    assert!(report(&undo(&mut s, 1)).1.len() == 1);
    s.summary_floor_seq = s.frame.last_seq();
    assert_eq!(refusal(&redo(&mut s)), HeadMoveRefusal::NothingToRedo);
}

fn clear(s: &mut InstanceState, queued_messages: u32) -> Vec<Effect> {
    step(
        s,
        KernelEvent::ClearRequested {
            op_id: "clear".into(),
            queued_messages,
        },
    )
}

#[test]
fn clear_empties_the_request_and_becomes_the_undo_horizon() {
    let (mut log, mut s, _) = three_turns();
    s.compaction_summary = Some("an earlier summary".into());
    let profile = s.core_profile.clone();
    let last = s.frame.last_seq();

    let effects = clear(&mut s, 0);
    assert!(
        matches!(effects.as_slice(), [Effect::PersistCheckpoint { .. }]),
        "{effects:?}"
    );
    assert_eq!(s.checkpoint_seq, last);
    assert_eq!(s.compaction_summary, None);
    assert_eq!(s.core_profile, profile);
    assert_eq!(s.host_truth_baseline, json!({"km": 7}));
    assert!(boundary(&s).layer3_messages.is_empty());
    assert!(clear(&mut s, 0).is_empty());

    text_turn(&mut log, &mut s, "t4", 4_000, json!({"km": 7}));
    let request = bytes(&boundary(&s));
    assert!(request.contains("q t4") && !request.contains("q t3"));
    report(&undo(&mut s, 1));
    assert!(matches!(
        undo(&mut s, 1).as_slice(),
        [Effect::HeadMoveRefused { .. }]
    ));
}

#[test]
fn clear_is_refused_while_a_turn_runs_or_messages_wait() {
    let (mut log, mut s, _) = three_turns();
    let checkpoint = s.checkpoint_seq;
    refusal(&clear(&mut s, 1));
    log.step(&mut s, pop(envelope("t4", "q t4", 4_000, json!({}))));
    refusal(&clear(&mut s, 0));
    assert_eq!(s.checkpoint_seq, checkpoint);
}

fn prune_last_turn(s: &mut InstanceState) -> u64 {
    let target_seq = s.frame.last_seq();
    let floor = s.frame.last_seq();
    let turn_id = s.frame.entries().last().unwrap().turn_id.clone();
    let mut turn = TurnState::new(turn_id, "ask".into(), SenderRef::Host);
    turn.phase = TurnPhase::Pruning {
        reason: CompactionReason::Threshold,
        estimated_before: u32::MAX,
        thinking_floor_seq: floor,
    };
    s.active_turn = Some(turn);
    let e = step(
        s,
        KernelEvent::ContextPruned {
            edits: vec![ContextEditReplacement {
                target_seq,
                replacement: json!({"compacted_observation": true}),
            }],
            thinking_floor_seq: floor,
        },
    );
    assert!(
        e.iter()
            .any(|e| matches!(e, Effect::PersistFrameAppend { .. }))
    );
    s.active_turn = None;
    floor
}

#[test]
fn undo_after_stage1_pruning_is_not_refused_and_keeps_the_thinking_floor() {
    let (_, mut s, boundaries) = three_turns();
    let floor = prune_last_turn(&mut s);
    assert_eq!(s.thinking_floor_seq, floor);
    assert_eq!(s.summary_floor_seq, 0);
    assert!(
        s.frame
            .entries()
            .iter()
            .any(|e| matches!(e.kind, FrameEntryKind::ContextEdit { .. }))
    );

    let (event, _) = report(&undo(&mut s, 2));
    let HostEvent::TurnsUndone(r) = event else {
        panic!("expected TurnsUndone")
    };
    assert_eq!(r.turn_ids, vec!["t2".to_string(), "t3".to_string()]);
    assert!(s.frame.entries().iter().all(|e| e.turn_id == "t1"));
    assert_eq!(bytes(&boundary(&s)), bytes(&boundaries[1]));
    assert_eq!(s.thinking_floor_seq, floor);

    report(&redo(&mut s));
    assert!(
        s.frame
            .entries()
            .iter()
            .any(|e| matches!(e.kind, FrameEntryKind::ContextEdit { .. }))
    );
    assert_eq!(s.thinking_floor_seq, floor);
}

#[test]
fn pruning_after_a_summary_keeps_the_summary_horizon() {
    let (_, mut s, _) = three_turns();
    let t2_last = s
        .frame
        .entries()
        .iter()
        .filter(|e| e.turn_id == "t2")
        .map(|e| e.seq)
        .max()
        .unwrap();
    s.summary_floor_seq = t2_last;
    s.thinking_floor_seq = t2_last;
    prune_last_turn(&mut s);
    assert_eq!(s.summary_floor_seq, t2_last);
    assert_eq!(
        refusal(&undo(&mut s, 2)),
        HeadMoveRefusal::Compacted {
            turn_id: "t2".into()
        }
    );
    let (event, _) = report(&undo(&mut s, 1));
    let HostEvent::TurnsUndone(r) = event else {
        panic!("expected TurnsUndone")
    };
    assert_eq!(r.turn_ids, vec!["t3".to_string()]);
}

#[test]
fn a_host_compaction_blocks_head_moves_while_it_runs_and_then_becomes_the_floor() {
    let (_, mut s, _) = three_turns();
    let mut tpl = (*s.template).clone();
    tpl.budget_policy.compact_keep_recent_tokens = 1;
    s.template = Arc::new(tpl);
    report(&undo(&mut s, 1));
    let e = step(
        &mut s,
        KernelEvent::CompactRequested {
            port_id: "ask".into(),
            use_fallback: false,
            instructions: None,
        },
    );
    let cut = e
        .iter()
        .find_map(|x| match x {
            Effect::CompactContext {
                new_checkpoint_seq, ..
            } => Some(*new_checkpoint_seq),
            _ => None,
        })
        .unwrap_or_else(|| panic!("manual compaction: {e:?}"));
    assert_eq!(refusal(&undo(&mut s, 1)), HeadMoveRefusal::Compacting);
    assert_eq!(refusal(&redo(&mut s)), HeadMoveRefusal::Compacting);
    let env = envelope("t9", "edited", 9_000, json!({}));
    assert_eq!(
        refusal(&edit(&mut s, "t2", env, 0)),
        HeadMoveRefusal::Compacting
    );
    assert!(s.background_compaction.is_some());

    step(
        &mut s,
        KernelEvent::BackgroundCompactionFinished {
            epoch: None,
            new_checkpoint_seq: cut,
            result: Ok("summary".into()),
        },
    );
    assert_eq!(s.checkpoint_seq, cut);
    assert_eq!(
        refusal(&undo(&mut s, 1)),
        HeadMoveRefusal::Compacted {
            turn_id: "t2".into()
        }
    );
    assert_eq!(refusal(&redo(&mut s)), HeadMoveRefusal::NothingToRedo);
}

#[test]
fn a_skill_loaded_in_an_undone_turn_is_unloaded_and_redo_loads_it_again() {
    let (mut log, mut s, _) = three_turns();
    let mut env = envelope("t4", "with skill", 4_000, json!({}));
    env.preamble = vec![InputPreamble {
        text: "<skill id=\"review\">\nreview carefully\n</skill>".into(),
        loaded_skill: Some("review".into()),
    }];
    let started = log.step(&mut s, pop(env.clone()));
    answer(&mut log, &mut s, "t4", &started);
    let has_skill = |s: &InstanceState| bytes(&boundary(s)).contains("review carefully");
    assert!(has_skill(&s));

    report(&undo(&mut s, 1));
    assert!(!has_skill(&s));
    report(&redo(&mut s));
    assert!(has_skill(&s));

    report(&undo(&mut s, 1));
    env.turn_id = "t5".into();
    let started = log.step(&mut s, pop(env));
    answer(&mut log, &mut s, "t5", &started);
    assert!(
        has_skill(&s),
        "loading the skill again after undo adds it back"
    );
}

#[test]
fn undo_discards_an_unapplied_summary_that_saw_the_undone_turns() {
    let (_, mut s, _) = three_turns();
    let t3_first = s
        .frame
        .entries()
        .iter()
        .find(|e| e.turn_id == "t3")
        .unwrap()
        .seq;
    let background = |floor: u64| BackgroundCompaction {
        epoch: None,
        reason: CompactionReason::Background,
        port_id: "ask".into(),
        base_checkpoint_seq: 0,
        new_checkpoint_seq: 2,
        thinking_floor_seq: floor,
        estimated_before: 100,
        summary: None,
    };

    s.background_compaction = Some(background(t3_first - 1));
    let e = undo(&mut s, 1);
    assert!(!e.contains(&Effect::CancelBackgroundCompaction));
    assert!(s.background_compaction.is_some());
    redo(&mut s);

    s.background_compaction = Some(background(s.frame.last_seq()));
    let e = undo(&mut s, 1);
    assert_eq!(e.last(), Some(&Effect::CancelBackgroundCompaction));
    assert!(s.background_compaction.is_none());
}

#[test]
fn undoing_every_turn_keeps_the_frozen_host_truth_baseline() {
    let mut log = Log::new();
    let mut s = instance(false);
    text_turn(&mut log, &mut s, "t1", 1_000, json!({}));
    text_turn(&mut log, &mut s, "t2", 2_000, json!({"km": 5}));
    assert_eq!(s.host_truth_baseline, json!({}));
    undo(&mut s, 2);
    assert!(s.frame.entries().is_empty());

    log.step(&mut s, pop(envelope("t3", "q t3", 3_000, json!({"km": 8}))));
    assert_eq!(s.host_truth_baseline, json!({}));
    assert!(s.frame.entries().iter().any(|e| e.turn_id == "t3"
        && matches!(&e.kind, FrameEntryKind::HostTruthDiff { diff } if *diff == json!({"km": 8}))));
}

#[test]
fn undone_side_effects_are_reported_and_profile_writes_stay_visible() {
    let mut log = Log::new();
    let mut s = instance(false);
    s.permissions.mode = PermissionMode::AllowAll;
    text_turn(&mut log, &mut s, "t1", 1_000, json!({}));
    let patch = ProfilePatch::Upsert {
        slot: "goals".into(),
        key: "race".into(),
        value: "10k in May".into(),
    };
    tool_turn(
        &mut log,
        &mut s,
        "t2",
        2_000,
        "save_note",
        TrustLevel::Trusted,
        Some(patch.clone()),
    );
    let profile = s.core_profile.clone();
    assert!(profile.slots["goals"].contains_key("race"));

    let (event, _) = report(&undo(&mut s, 1));
    let HostEvent::TurnsUndone(r) = event else {
        panic!("expected TurnsUndone")
    };
    assert!(r.side_effects.contains(&UndoneSideEffect::ToolCall {
        turn_id: "t2".into(),
        call_id: "call_t2".into(),
        tool_name: "save_note".into(),
        is_error: false,
    }));
    assert!(r.side_effects.contains(&UndoneSideEffect::ProfilePatch {
        turn_id: "t2".into(),
        patch: patch.clone(),
    }));
    assert_eq!(s.core_profile, profile, "profile writes are not reverted");

    let started = log.step(&mut s, pop(envelope("t3", "q t3", 3_000, json!({}))));
    assert!(s.frame.entries().iter().any(|e| e.turn_id == "t3"
        && matches!(&e.kind, FrameEntryKind::ProfilePatchNotice { patch: p } if *p == patch)));
    let (_, view) = s.baselines_after_compaction(s.frame.last_seq());
    assert_eq!(view, s.core_profile);
    answer(&mut log, &mut s, "t3", &started);

    let (event, _) = report(&undo(&mut s, 1));
    let HostEvent::TurnsUndone(r) = event else {
        panic!("expected TurnsUndone")
    };
    assert!(
        r.side_effects.is_empty(),
        "a re-announced profile write is not a write of the undone turn: {r:?}"
    );
}

#[test]
fn edit_rewinds_and_queues_the_new_message_in_one_write() {
    let (mut log, mut s, boundaries) = three_turns();
    let env = envelope("e2", "edited t2", 5_000, json!({"km": 7}));
    let e = edit(&mut s, "t2", env.clone(), 0);
    log.record(&e);

    let writes: Vec<_> = e
        .iter()
        .filter(|x| {
            matches!(
                x,
                Effect::PersistFrameAppend { .. } | Effect::PersistHeadMove { .. }
            )
        })
        .collect();
    assert_eq!(writes.len(), 1, "one transaction: {e:?}");
    let Effect::PersistHeadMove {
        entries,
        event: HostEvent::TurnsUndone(r),
        dispatch: Some(dispatch),
        last_message_at_ms,
        ..
    } = writes[0]
    else {
        panic!("expected PersistHeadMove with a dispatch")
    };
    assert_eq!(r.turn_ids, vec!["t2".to_string(), "t3".to_string()]);
    assert!(matches!(
        entries[..],
        [FrameEntry {
            kind: FrameEntryKind::Rewind { .. },
            ..
        }]
    ));
    assert_eq!(dispatch, &env);
    assert_eq!(*last_message_at_ms, Some(1_000));
    assert!(s.active_turn.is_none());

    assert_eq!(
        refusal(&step(
            &mut s,
            KernelEvent::RedoRequested {
                op_id: "r".into(),
                queued_messages: 1,
                now_ms: 0,
            }
        )),
        HeadMoveRefusal::QueuedMessages { count: 1 },
        "the queued edit blocks redo until it runs"
    );

    let started = log.step(&mut s, pop(env));
    let user = s.frame.entries().last().unwrap();
    assert!(matches!(user.kind, FrameEntryKind::UserInput { .. }));
    assert_eq!(user.metadata.previous_message_at_ms, Some(1_000));
    let request = log.requests.last().unwrap();
    assert_extends(&boundaries[1], request);
    let added = &request.layer3_messages[boundaries[1].layer3_messages.len()..];
    assert!(
        added
            .iter()
            .flat_map(|m| &m.blocks)
            .any(|b| matches!(b, ProjectedBlock::Text { text } if text.ends_with("edited t2")))
    );
    assert!(
        request
            .layer3_messages
            .iter()
            .flat_map(|m| &m.blocks)
            .all(|b| !matches!(b, ProjectedBlock::Text { text } if text.contains("q t2") || text.contains("q t3")))
    );

    assert_eq!(refusal(&redo(&mut s)), HeadMoveRefusal::Busy);
    answer(&mut log, &mut s, "e2", &started);
    assert_eq!(refusal(&redo(&mut s)), HeadMoveRefusal::NothingToRedo);

    let rehydrated = FrameLog::from_persisted(log.persisted.clone());
    assert_eq!(rehydrated.entries(), s.frame.entries());
}

#[test]
fn an_edit_recovered_after_a_crash_runs_its_message_once() {
    let (mut log, mut s, boundaries) = three_turns();
    let env = envelope("e2", "edited t2", 5_000, json!({}));
    let e = edit(&mut s, "t2", env.clone(), 0);
    log.record(&e);

    let mut rehydrated = instance(false);
    rehydrated.frame = FrameLog::from_persisted(log.persisted.clone());
    rehydrated.host_truth_baseline = s.host_truth_baseline.clone();
    rehydrated.core_profile_baseline = s.core_profile_baseline.clone();
    assert_eq!(bytes(&boundary(&rehydrated)), bytes(&boundaries[1]));
    let e = log.step(&mut rehydrated, pop(env.clone()));
    assert!(
        e.iter()
            .any(|x| matches!(x, Effect::PersistFrameAppend { .. }))
    );

    let mut again = instance(false);
    again.frame = FrameLog::from_persisted(log.persisted.clone());
    let visible = again.frame.entries().to_vec();
    let e = step(&mut again, pop(env));
    assert!(
        !e.iter().any(|x| matches!(
            x,
            Effect::PersistFrameAppend { .. } | Effect::PersistHeadMove { .. }
        )),
        "{e:?}"
    );
    assert_eq!(again.frame.entries(), visible.as_slice());
    assert!(again.active_turn.is_some());
}

#[test]
fn edit_after_undo_drops_the_redo_and_refuses_unknown_targets() {
    let (_, mut s, _) = three_turns();
    undo(&mut s, 1);
    assert!(s.frame.redo_top().is_some());
    assert_eq!(
        refusal(&edit(
            &mut s,
            "t3",
            envelope("e3", "x", 5_000, json!({})),
            0
        )),
        HeadMoveRefusal::UnknownTurn {
            turn_id: "t3".into()
        }
    );
    assert_eq!(
        refusal(&edit(
            &mut s,
            "t2",
            envelope("t1", "x", 5_000, json!({})),
            0
        )),
        HeadMoveRefusal::DuplicateTurn {
            turn_id: "t1".into()
        }
    );
    let mut bad_port = envelope("e2", "x", 5_000, json!({}));
    bad_port.port_id = "nope".into();
    assert_eq!(
        refusal(&edit(&mut s, "t2", bad_port, 0)),
        HeadMoveRefusal::UnknownPort {
            port_id: "nope".into()
        }
    );
    assert!(
        s.frame.redo_top().is_some(),
        "a refused edit changes nothing"
    );

    let env = envelope("e2", "x", 5_000, json!({}));
    let e = edit(&mut s, "t2", env.clone(), 0);
    assert!(
        e.iter()
            .any(|x| matches!(x, Effect::PersistHeadMove { .. }))
    );
    step(&mut s, pop(env));
    assert!(s.frame.redo_top().is_none());
}
