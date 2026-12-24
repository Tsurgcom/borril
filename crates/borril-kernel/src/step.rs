use crate::budget::{BudgetReservation, SpendLimit, TreeRole, TurnCost};
use crate::dialog::JUDGE_INTERACTION_KIND;
use crate::dialog::TOOL_APPROVAL_KIND;
use crate::events::{
    Answerer, Effect, ExecutableToolCall, GateVerdict, HookVerdict, HostEvent, KernelEvent,
    ModelError, ModelResponse, ToolCallReview, ToolExecutionOutcome,
};
use crate::frame::{
    BudgetNotice, CarriedContext, CarriedTurn, ContextEditReplacement, EntryMetadata, FrameEntry,
    FrameEntryKind, ProjectedBlock, ProjectedMessage, ProjectedRequest, ProjectedRole,
    PruneCandidate, compute_host_truth_diff, dedup_reference_visible, deduplicate_read_observation,
    estimate_entry_tokens, estimate_static_overhead_tokens, project_request, select_compaction_cut,
    select_mechanical_pruning,
};
use crate::guardrails::{OutcomeObservation, PreExecVerdict, ResultStubDecision};
use crate::permissions::{
    Decision, InputOrigin, JudgeDecision, JudgeRequest, JudgeVerdict, PLAN_MODE_REFUSAL,
    PermissionMode, Recovery, carried_secret, decide,
};
use crate::rewind;
use crate::state::{
    BackgroundCompaction, InstanceState, LifecycleState, PendingToolCall, PruningBetweenTurns,
    ResumePoint, StoppedCalls, StreamState, SuspendedSnapshot, ToolCallResult, ToolCallSlot,
    TurnPhase, TurnState,
};
use crate::time::{EpochFacts, ZoneOffset, message_stamp, render_budget_note, render_epoch_date};
use crate::tool_call::ResolvedToolCall;
use crate::types::{
    CancelReason, CompactionReason, ConcurrencyClass, DenialSource, Envelope, FailureCode,
    MAY_HAVE_RUN, OnSteerPolicy, PendingInteraction, ResumeDecision, SenderRef, StopReason,
    StreamMode, TemplateSpec, TokenUsage, ToolReceipt, TrustLevel, TurnOutcome,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;

const MAX_COMPACTIONS_OVER_THRESHOLD: u8 = 4;

const MAX_BACKOFF_MS: u64 = 120_000;

pub fn step(state: &mut InstanceState, event: KernelEvent) -> Vec<Effect> {
    if let KernelEvent::FenceLost { .. } = event {
        state.lifecycle = LifecycleState::Evicted;
        state.active_turn = None;
        state.pending_steers.clear();
        state.pending_notices.clear();
        state.pending_notebook_diffs.clear();
        return vec![Effect::AbortOnFenceLost];
    }

    if state.lifecycle == LifecycleState::Evicted {
        return Vec::new();
    }

    match event {
        KernelEvent::MailboxPop {
            envelope,
            now_ms,
            zone,
            turn_started_at_ms,
            turn_spent_before_microdollars,
            epoch,
        } => {
            if !state.is_child_subagent {
                state.tree_budget.seed_spent(turn_spent_before_microdollars);
                state.tree_budget.seed_cost(TurnCost {
                    total_microdollars: turn_spent_before_microdollars,
                    ..TurnCost::default()
                });
            }
            handle_mailbox_pop(state, envelope, now_ms, zone, turn_started_at_ms, epoch)
        }
        KernelEvent::MailboxRefused { envelope, detail } => {
            handle_mailbox_refused(state, envelope, detail)
        }
        KernelEvent::SteeringArrived(steer) => handle_steering(state, steer),
        KernelEvent::NoticeArrived(notice) => handle_notice(state, notice),
        KernelEvent::NotebookDiffArrived(diff) => handle_notebook_diff(state, diff),
        KernelEvent::SteersRecovered { turn_id, steers } => {
            handle_steers_recovered(state, turn_id, steers)
        }
        KernelEvent::ReceiptsRecovered {
            turn_id,
            receipts,
            turn_ended,
        } => handle_receipts_recovered(state, &turn_id, receipts, turn_ended),
        KernelEvent::CallsStopped { batch_id, stopped } => {
            handle_calls_stopped(state, batch_id, stopped)
        }
        KernelEvent::HostResume {
            interaction_id,
            decision,
            now_ms,
            answerer,
        } => handle_host_resume(state, interaction_id, decision, now_ms, answerer),
        KernelEvent::CancelRequested { reason } => handle_cancel(state, reason),

        KernelEvent::ModelOutputStarted { request_id } => {
            handle_model_output_started(state, request_id)
        }
        KernelEvent::ModelPartialText {
            request_id,
            accumulated_text,
        } => handle_model_partial_text(state, request_id, accumulated_text),
        KernelEvent::ModelCompleted {
            request_id,
            response,
            now_ms,
        } => {
            observe_clock(state, now_ms);
            handle_model_completed(state, request_id, response)
        }
        KernelEvent::OnYieldContinue {
            request_id,
            response,
            message,
            now_ms,
        } => {
            observe_clock(state, now_ms);
            handle_on_yield_continue(state, request_id, response, message, now_ms)
        }
        KernelEvent::ModelFailed {
            request_id,
            error,
            now_ms,
        } => {
            observe_clock(state, now_ms);
            handle_model_failed(state, request_id, error, now_ms)
        }
        KernelEvent::ModelUsageInterrupted { request_id, usage } => {
            handle_model_usage_interrupted(state, request_id, usage)
        }
        KernelEvent::ModelCallUnaffordable {
            request_id,
            spend_limit,
        } => handle_model_call_unaffordable(state, request_id, spend_limit),
        KernelEvent::BackoffElapsed {
            turn_id,
            generation,
        } => handle_backoff_elapsed(state, turn_id, generation),

        KernelEvent::ToolCallsPersisted { batch_id } => {
            handle_tool_calls_persisted(state, batch_id)
        }
        KernelEvent::ToolCallsReviewed { batch_id, reviews } => {
            handle_tool_calls_reviewed(state, batch_id, reviews)
        }
        KernelEvent::ToolCallFinished {
            batch_id,
            call_id,
            outcome,
            now_ms,
        } => {
            observe_clock(state, now_ms);
            handle_tool_call_finished(state, batch_id, call_id, outcome)
        }
        KernelEvent::TimeBudgetElapsed {
            turn_id,
            batch_id,
            now_ms,
        } => handle_time_budget_elapsed(state, &turn_id, batch_id, now_ms),
        KernelEvent::SuspensionPersisted { interaction_id } => {
            handle_suspension_persisted(state, interaction_id)
        }
        KernelEvent::PortGateResult {
            turn_id,
            generation,
            verdict,
        } => handle_port_gate_result(state, turn_id, generation, verdict),
        KernelEvent::TurnCommitted {
            turn_id,
            cost,
            now_ms,
        } => handle_turn_committed(state, turn_id, cost, now_ms),
        KernelEvent::ContextPruned {
            edits,
            thinking_floor_seq,
        } => handle_context_pruned(state, edits, thinking_floor_seq),
        KernelEvent::ContextPruningFailed { detail } => {
            handle_context_pruning_failed(state, detail)
        }
        KernelEvent::CompactionCompleted {
            summary,
            new_checkpoint_seq,
            epoch,
        } => handle_compaction_completed(state, summary, new_checkpoint_seq, false, epoch),
        KernelEvent::CompactionFailed { detail } => handle_compaction_failed(state, detail, false),
        KernelEvent::BackgroundCompactionFinished {
            new_checkpoint_seq,
            result,
            epoch,
        } => handle_background_compaction_finished(state, new_checkpoint_seq, result, epoch),
        KernelEvent::IdleTimerFired { now_ms } => handle_idle_timer(state, now_ms),
        KernelEvent::IdleCompactionDue {
            port_id,
            use_fallback,
        } => handle_idle_compaction_due(state, &port_id, use_fallback),
        KernelEvent::CompactRequested {
            port_id,
            use_fallback,
            instructions,
        } => handle_compact_requested(state, &port_id, use_fallback, instructions),
        KernelEvent::ClearRequested {
            op_id,
            queued_messages,
        } => handle_clear_requested(state, op_id, queued_messages),
        KernelEvent::UndoRequested {
            op_id,
            turns,
            queued_messages,
            now_ms,
        } => rewind::handle_undo(state, op_id, turns, queued_messages, now_ms),
        KernelEvent::RedoRequested {
            op_id,
            queued_messages,
            now_ms,
        } => rewind::handle_redo(state, op_id, queued_messages, now_ms),
        KernelEvent::EditRequested {
            replaces_turn_id,
            envelope,
            queued_messages,
            now_ms,
        } => rewind::handle_edit(state, replaces_turn_id, envelope, queued_messages, now_ms),
        KernelEvent::JudgeVerdictReady {
            interaction_id,
            decision,
            usage,
            now_ms,
        } => {
            if let Some(snapshot) = state.suspended.as_mut() {
                snapshot.tree_spent_microdollars = snapshot
                    .tree_spent_microdollars
                    .max(state.tree_budget.spent_microdollars());
                let cost = state.tree_budget.cost();
                if snapshot
                    .cost
                    .is_none_or(|c| c.total_microdollars <= cost.total_microdollars)
                {
                    snapshot.cost = Some(cost);
                }
            }
            handle_judge_verdict(state, interaction_id, decision, usage, now_ms)
        }
        KernelEvent::JudgeRecovery { now_ms } => handle_judge_recovery(state, now_ms),
        KernelEvent::FenceLost { .. } => unreachable!(),
    }
}

fn observe_clock(state: &mut InstanceState, now_ms: u64) {
    if let Some(turn) = state.active_turn.as_mut() {
        turn.observe_clock(now_ms);
    }
}

fn time_budget_exhausted(state: &InstanceState) -> bool {
    match (state.turn_budget_ms(), state.active_turn.as_ref()) {
        (Some(budget), Some(turn)) => turn.time_used_ms() >= budget,
        _ => false,
    }
}

fn handle_mailbox_pop(
    state: &mut InstanceState,
    env: Envelope,
    now_ms: u64,
    zone: Option<ZoneOffset>,
    turn_started_at_ms: Option<u64>,
    epoch: Option<EpochFacts>,
) -> Vec<Effect> {
    if state.active_turn.is_some() || state.lifecycle == LifecycleState::Suspended {
        return Vec::new();
    }
    state.idle_since_ms = None;

    if state.template.port(&env.port_id).is_none() {
        let detail = format!(
            "port '{}' does not exist on template '{}'",
            env.port_id, state.template.id
        );
        return fail_unstarted_turn(state, env, FailureCode::UnknownPort, detail);
    }

    start_turn(state, env, now_ms, zone, turn_started_at_ms, epoch)
}

fn handle_mailbox_refused(state: &mut InstanceState, env: Envelope, detail: String) -> Vec<Effect> {
    if state.active_turn.is_some() || state.lifecycle == LifecycleState::Suspended {
        return Vec::new();
    }
    state.idle_since_ms = None;
    fail_unstarted_turn(state, env, FailureCode::BudgetExhausted, detail)
}

fn fail_unstarted_turn(
    state: &mut InstanceState,
    env: Envelope,
    code: FailureCode,
    detail: String,
) -> Vec<Effect> {
    let outcome = TurnOutcome::Failed {
        code,
        detail,
        usage: TokenUsage::default(),
    };
    let mut turn = TurnState::new(env.turn_id.clone(), env.port_id.clone(), env.sender);
    turn.phase = TurnPhase::CommittingTurn {
        outcome: outcome.clone(),
    };
    state.active_turn = Some(turn);
    vec![
        Effect::EmitHostEvent(HostEvent::TurnStarted {
            turn_id: env.turn_id.clone(),
            port_id: env.port_id,
        }),
        Effect::CommitTurn {
            fence: state.fence,
            turn_id: env.turn_id,
            outcome,
            profile_patches: Vec::new(),
        },
    ]
}

fn start_turn(
    state: &mut InstanceState,
    env: Envelope,
    now_ms: u64,
    zone: Option<ZoneOffset>,
    turn_started_at_ms: Option<u64>,
    epoch: Option<EpochFacts>,
) -> Vec<Effect> {
    let mut effects = Vec::new();
    let mut new_entries = Vec::new();
    let reconcile_profile = state.frame.head_moved();
    let already_has_user_input = carried_turn(state, &env.turn_id).is_some()
        || state.frame.entries().iter().any(|e| {
            e.turn_id == env.turn_id
                && matches!(
                    e.kind,
                    FrameEntryKind::UserInput { .. }
                        | FrameEntryKind::AssistantToolCalls { .. }
                        | FrameEntryKind::ToolResult(_)
                )
        });
    if !already_has_user_input
        && last_calls_are_open(state)
        && let Some(ended) = state.frame.entries().last().map(|e| e.turn_id.clone())
    {
        new_entries.extend(drain_steers_into_frame(state, &ended));
    }

    if let Some(truth) = env.host_truth {
        if state.frame.last_seq() == 0 && state.host_truth_baseline == json!({}) {
            state.host_truth_baseline = truth.clone();
            state.host_truth_current = Some(truth);
        } else if !already_has_user_input {
            let current = state.effective_host_truth();
            if let Some(diff) = compute_host_truth_diff(&current, &truth) {
                let diff_entry = state.frame.push(
                    env.turn_id.clone(),
                    FrameEntryKind::HostTruthDiff { diff },
                    EntryMetadata {
                        timestamp_ms: Some(env.timestamp_ms),
                        ..Default::default()
                    },
                );
                new_entries.push(diff_entry);
                state.history_version += 1;
            }
            state.host_truth_current = Some(truth);
        }
    }

    let recalled = std::mem::take(&mut state.recalled_context);
    if !already_has_user_input && !recalled.is_empty() {
        let recall_entry = state.frame.push(
            env.turn_id.clone(),
            FrameEntryKind::RecalledContext {
                fragments: recalled,
            },
            EntryMetadata {
                timestamp_ms: Some(env.timestamp_ms),
                ..Default::default()
            },
        );
        new_entries.push(recall_entry);
        state.history_version += 1;
    }

    if state.core_profile_baseline.is_none() {
        state.core_profile_baseline = Some(state.core_profile.clone());
    }

    if reconcile_profile && !already_has_user_input {
        for patch in rewind::profile_reconciliation(state) {
            new_entries.push(state.frame.push(
                env.turn_id.clone(),
                FrameEntryKind::ProfilePatchNotice { patch },
                EntryMetadata {
                    timestamp_ms: Some(env.timestamp_ms),
                    ..Default::default()
                },
            ));
            state.history_version += 1;
        }
    }

    if !already_has_user_input
        && state.epoch_is_fresh()
        && let Some(entry) = push_epoch_context(state, &env.turn_id, epoch, None)
    {
        new_entries.push(entry);
    }

    if !already_has_user_input {
        for preamble in env.preamble {
            if preamble
                .loaded_skill
                .as_deref()
                .is_some_and(|id| skill_loaded(state, id))
            {
                continue;
            }
            new_entries.push(state.frame.push(
                env.turn_id.clone(),
                FrameEntryKind::SystemNotice {
                    text: preamble.text,
                },
                EntryMetadata {
                    timestamp_ms: Some(env.timestamp_ms),
                    loaded_skill: preamble.loaded_skill,
                    ..Default::default()
                },
            ));
            state.history_version += 1;
        }
        let stamp_zone =
            zone.filter(|_| state.template.time.timestamps && !state.is_child_subagent);
        let stamp = stamp_zone.as_ref().map(|zone| {
            let previous = state
                .frame
                .entries()
                .iter()
                .rev()
                .take_while(|e| e.seq > state.checkpoint_seq)
                .find_map(|e| Some((e.metadata.timestamp_ms?, e.metadata.stamp_zone.as_ref()?)));
            message_stamp(
                env.timestamp_ms,
                zone,
                state.frame.last_reply_at_ms(),
                previous,
            )
        });
        let previous_message_at_ms = state.last_message_at_ms;
        state.last_message_at_ms = Some(
            state
                .last_message_at_ms
                .map_or(env.timestamp_ms, |prev| prev.max(env.timestamp_ms)),
        );
        let origin = match (&env.sender, env.provenance.wake) {
            (SenderRef::Instance(_), _) if env.provenance.delegated => InputOrigin::Parent,
            (SenderRef::Instance(_), _) => InputOrigin::Instance,
            (SenderRef::Host, true) => InputOrigin::Wake,
            (SenderRef::Host, false) => InputOrigin::Host,
        };
        let sender = match &env.sender {
            SenderRef::Instance(from) => Some(from.canonical()),
            SenderRef::Host if env.turn_id.starts_with("turn_proactive_") => {
                Some("a proactive check".into())
            }
            SenderRef::Host if env.provenance.wake => Some("a schedule".into()),
            SenderRef::Host => match (&env.provenance.by, env.provenance.client) {
                (Some(by), _) => Some(by.clone()),
                (None, true) => Some("a client".into()),
                (None, false) => Some("the host".into()),
            },
        };
        let user_entry = state.frame.push(
            env.turn_id.clone(),
            FrameEntryKind::UserInput {
                port_id: env.port_id.clone(),
                payload: env.payload,
                attachments: env.attachments,
            },
            EntryMetadata {
                timestamp_ms: Some(env.timestamp_ms),
                stamp,
                stamp_zone,
                previous_message_at_ms,
                attended: env.provenance.attended && origin == InputOrigin::Parent,
                origin,
                principal: env.provenance.principal.clone(),
                sender,
                ..Default::default()
            },
        );
        new_entries.push(user_entry);
        state.history_version += 1;
    }

    if !new_entries.is_empty() {
        effects.push(Effect::PersistFrameAppend {
            fence: state.fence,
            entries: new_entries,
        });
    }
    effects.push(Effect::EmitHostEvent(HostEvent::TurnStarted {
        turn_id: env.turn_id.clone(),
        port_id: env.port_id.clone(),
    }));

    let mut turn = TurnState::new(env.turn_id, env.port_id, env.sender);
    turn.start_clock(turn_started_at_ms.map_or(now_ms, |started| started.min(now_ms)));
    turn.observe_clock(now_ms);
    state.active_turn = Some(turn);

    if already_has_user_input {
        effects.extend(resume_interrupted_turn(state));
    } else {
        effects.extend(advance_from_preparing(state));
    }
    effects
}

/// The detail of a turn that ends with `RecoveryRequired` because a call whose tool declares
/// [`Recovery::Manual`] was interrupted before its result was stored.
pub const RECOVERY_REQUIRED_DETAIL: &str =
    "An interrupted turn may already have run tools. Verify external outcomes before retrying.";

/// The error result the model gets for an interrupted call whose tool declares
/// [`Recovery::Report`].
pub const INTERRUPTED_CALL_RESULT: &str = "This call was interrupted by a restart before its result was stored, so it may or may not have taken effect. Check its outcome before calling it again.";

fn effective_tool_name(state: &InstanceState, call: &PendingToolCall) -> String {
    state
        .template
        .resolve_tool_call(&call.tool_name, &call.args)
        .map_or_else(
            |_| call.tool_name.clone(),
            |resolved| resolved.name.to_string(),
        )
}

fn resume_interrupted_turn(state: &mut InstanceState) -> Vec<Effect> {
    let Some(turn_id) = state.active_turn.as_ref().map(|t| t.turn_id.clone()) else {
        return Vec::new();
    };
    let mut steps = carried_turn(state, &turn_id).map_or(0, |t| t.steps);
    let mut open: Vec<(PendingToolCall, Recovery)> = Vec::new();
    for entry in state
        .frame
        .entries()
        .iter()
        .filter(|e| e.turn_id == turn_id)
    {
        match &entry.kind {
            FrameEntryKind::AssistantToolCalls { calls, .. } => {
                steps = steps.saturating_add(1);
                for call in calls {
                    let declared = entry
                        .metadata
                        .recovery
                        .get(&call.call_id)
                        .copied()
                        .unwrap_or_default();
                    open.push((call.clone(), declared));
                }
            }
            FrameEntryKind::ToolResult(res) => {
                open.retain(|(call, _)| call.call_id != res.call_id);
            }
            _ => {}
        }
    }
    if let Some(turn) = state.active_turn.as_mut() {
        turn.step_index = turn.step_index.max(steps);
    }
    if open.is_empty() {
        return advance_from_preparing(state);
    }
    let open: Vec<(PendingToolCall, Recovery)> = open
        .into_iter()
        .map(|(call, declared)| {
            let current = state
                .permissions
                .recovery(&effective_tool_name(state, &call));
            (call, declared.stricter(current))
        })
        .collect();
    if open.iter().any(|(_, recovery)| recovery.is_manual()) {
        return fail_active_turn(
            state,
            FailureCode::RecoveryRequired,
            RECOVERY_REQUIRED_DETAIL,
        );
    }

    let mut effects = Vec::new();
    let mut entries = Vec::new();
    let mut rerun = Vec::new();
    for (call, recovery) in open {
        if recovery == Recovery::Rerun {
            rerun.push(call);
            continue;
        }
        let result =
            ToolCallResult::error(&call, json!({ "error": INTERRUPTED_CALL_RESULT }), None);
        effects.push(Effect::EmitHostEvent(HostEvent::ToolSettled {
            turn_id: turn_id.clone(),
            call_id: result.call_id.clone(),
            tool_name: result.tool_name.clone(),
            result: result.content.clone(),
            is_error: true,
        }));
        entries.push(push_tool_result(state, &turn_id, result, true));
    }
    if !entries.is_empty() {
        effects.push(Effect::PersistFrameAppend {
            fence: state.fence,
            entries,
        });
    }
    if rerun.is_empty() {
        effects.extend(advance_from_preparing(state));
        return effects;
    }
    let batch_id = state.alloc_batch_id();
    if let Some(turn) = state.active_turn.as_mut() {
        turn.phase = TurnPhase::PersistingToolCalls {
            batch_id,
            assistant_text: None,
            calls: rerun,
        };
    }
    effects.extend(handle_tool_calls_persisted(state, batch_id));
    effects
}

const COMPACTION_INSTRUCTION: &str = "\
Context checkpoint: earlier turns of this conversation are about to be compacted. Write a structured, \
factual handoff inside <summary></summary> tags so work resumes seamlessly in a fresh context window \
with zero lost requirements, zero repeated dead ends, and zero unnecessary file re-reads. The most \
recent messages remain visible verbatim after your summary.\n\
\n\
If this conversation already started with a prior summary, merge and update every section: keep all \
still-active goals, constraints, modified files, disproven approaches, and relevant bookmarks, while \
retiring facts that were superseded.\n\
\n\
Use these exact markdown sections (omit a section only if genuinely empty):\n\
## Goal & Constraints\n\
- Exact user objective, explicit requirements, preferences, boundaries, and anything explicitly ruled out (close to the user's words).\n\
## Completed Work & Decisions\n\
- Milestones finished, architectural/design decisions made, and why.\n\
## Files & State\n\
- Files created, modified (key symbols/changes), or inspected; current test/build/git state.\n\
## Disproven Approaches & Open Issues\n\
- Hypotheses or fixes already tried that failed and why (so they are never repeated), plus exact active error messages, stack traces, or blockers.\n\
## Recoverable Bookmarks\n\
- Exact `artifact_id` handles (and one-line descriptions of what each holds) for any spilled outputs or bookmarked tool observations that may still be needed via `read_artifact`.\n\
## Exact Identifiers & Next Steps\n\
- Hard-to-reconstruct facts (paths, symbols, URLs, numbers, commands, config values) and the ordered remaining steps and verification checks.\n\
\n\
Never invent facts. Keep user constraints verbatim; condense your own explanations to conclusions and \
outcomes. Omit standing system instructions and tool schemas. Respond with text only—do not call any tools.";

const FINAL_COMPLETION_NOTICE: &str = "This turn has reached its limit on model calls. Do not call any more tools. Reply to the user now with your best answer from what you already have, and say briefly what is left undone.";

const FINAL_COMPLETION_TOOL_REFUSAL: &str =
    "Not run: this turn had reached its limit on model calls.";

const TIME_BUDGET_NOTICE: &str = "This turn has used up its time budget. Do not call any more tools. Reply to the user now with your best answer from what you already have, and say briefly what is left undone.";

const TIME_BUDGET_TOOL_REFUSAL: &str = "Not run: this turn had used up its time budget.";

pub const WRAP_UP_WARNING_NOTICE: &str = "This turn is getting close to its limit. Don't start large new pieces of work; aim to finish what you are doing soon.";

pub const WRAP_UP_NOTICE: &str = "This turn has reached its limit, so it is time to wrap up. Finish the step you are on and save any state that needs saving. Then reply to the user: say what is done, what isn't yet, and that they can continue in their next message.";

pub const BUDGET_EXHAUSTED_CLOSING: &str = "I had to stop here because this turn reached its spending limit. Some of the work may be unfinished; send another message and I'll continue from where I stopped.";

pub const STEP_LIMIT_CLOSING: &str = "I had to stop here because this turn reached its step limit. Some of the work may be unfinished; send another message and I'll continue from where I stopped.";

const TIME_LIMIT_CLOSING: &str = "I had to stop here because this turn reached its time limit. Some of the work may be unfinished; send another message and I'll continue from where I stopped.";

const CHILD_STOPPED_AT_CAP: &str = "stopped: the turn reached its spending limit";

const TIME_BUDGET_TOOL_STOPPED: &str = "Stopped: this turn used up its time budget while the tool was running. It may have partly run.";

const GUARDRAIL_ABORTED_REASON: &str = "Halted by guardrail";

const CANCELLED_BY_USER_REASON: &str = "Cancelled by user";

fn model_request(
    state: &InstanceState,
    port_id: &str,
    stream_gen: u64,
    using_fallback: bool,
) -> ProjectedRequest {
    let mut projected = project_request(
        &state.template,
        port_id,
        state.epoch_core_profile(),
        &state.host_truth_baseline,
        &state.frame,
        state.checkpoint_seq,
        state.compaction_summary.as_deref(),
        stream_gen,
        state.thinking_floor_seq,
    );
    if using_fallback
        && state
            .template
            .port(port_id)
            .and_then(|p| p.reasoning_effort)
            .is_none()
        && let Some(fb) = &state.template.model_policy.fallback
    {
        projected.reasoning_effort = fb.reasoning_effort;
    }
    projected
}

#[allow(clippy::too_many_arguments)]
fn compaction_effect(
    state: &InstanceState,
    reason: CompactionReason,
    port_id: &str,
    stream_gen: u64,
    using_fallback: bool,
    cut_seq: u64,
    slice: Vec<FrameEntry>,
    instructions: Option<String>,
) -> Effect {
    let thinking_floor_seq = state.frame.last_seq();
    let (host_truth_baseline, core_profile_baseline) = state.baselines_after_compaction(cut_seq);
    let mut request = model_request(state, port_id, stream_gen, using_fallback);
    request.layer1_output_schema = None;
    let text = match instructions.as_deref() {
        Some(extra) => format!(
            "{COMPACTION_INSTRUCTION}\n\nThe user asked for this summary with these instructions: {extra}"
        ),
        None => COMPACTION_INSTRUCTION.to_string(),
    };
    request.layer3_messages.push(ProjectedMessage {
        seq: thinking_floor_seq + 1,
        role: ProjectedRole::User,
        blocks: vec![ProjectedBlock::Text { text }],
        repair_id: None,
    });
    Effect::CompactContext {
        fence: state.fence,
        reason,
        new_checkpoint_seq: cut_seq,
        entries_to_summarize: slice,
        previous_summary: state.compaction_summary.clone(),
        instructions,
        request,
        use_fallback: using_fallback,
        thinking_floor_seq,
        host_truth_baseline,
        core_profile_baseline,
    }
}

fn begin_pruning(
    state: &mut InstanceState,
    reason: CompactionReason,
    candidates: Vec<PruneCandidate>,
    estimated_before: u32,
) -> Vec<Effect> {
    let thinking_floor_seq = state.frame.last_seq();
    if let Some(turn) = state.active_turn.as_mut() {
        if reason == CompactionReason::Overflow {
            turn.overflow_pruned_this_turn = true;
        }
        turn.activity_generation += 1;
        turn.phase = TurnPhase::Pruning {
            reason,
            estimated_before,
            thinking_floor_seq,
        };
    }
    vec![Effect::PruneContext {
        fence: state.fence,
        reason,
        candidates,
        thinking_floor_seq,
    }]
}

fn prune_between_turns(
    state: &mut InstanceState,
    pruning: PruningBetweenTurns,
    compact_above: u32,
) -> Option<Vec<Effect>> {
    if !state.template.reads_artifacts() {
        return None;
    }
    let window = state.context_window_for(pruning.use_fallback);
    let candidates = select_mechanical_pruning(
        &state.frame,
        state.checkpoint_seq,
        state.template.budget_policy.keep_recent_tokens(window),
        pruning.estimated_before,
        compact_above,
        false,
    )?;
    let effects = begin_pruning(state, pruning.reason, candidates, pruning.estimated_before);
    state.pruning_between_turns = Some(pruning);
    Some(effects)
}

fn cut_tokens(cut: Option<&(u64, Vec<FrameEntry>)>) -> u32 {
    cut.map_or(0, |(_, slice)| {
        slice.iter().map(estimate_entry_tokens).sum()
    })
}

/// The compaction threshold at which Stage 1 is enough only if it frees half of the context.
fn halving_threshold(estimated: u32) -> u32 {
    (u64::from(estimated) * 5 / 8) as u32
}

fn begin_compaction(
    state: &mut InstanceState,
    reason: CompactionReason,
    port_id: &str,
    cut_seq: u64,
    slice: Vec<FrameEntry>,
    estimated_before: u32,
) -> Vec<Effect> {
    let slice_tokens: u32 = slice.iter().map(estimate_entry_tokens).sum();
    let thinking_floor_seq = state.frame.last_seq();
    let (stream_gen, using_fallback) = state
        .active_turn
        .as_ref()
        .map(|t| (t.stream_gen, t.using_fallback))
        .unwrap_or((0, false));
    let effect = compaction_effect(
        state,
        reason,
        port_id,
        stream_gen,
        using_fallback,
        cut_seq,
        slice,
        None,
    );
    if let Some(turn) = state.active_turn.as_mut() {
        turn.activity_generation += 1;
        turn.phase = TurnPhase::Compacting {
            reason,
            new_checkpoint_seq: cut_seq,
            estimated_before,
            slice_tokens,
            attempt: 0,
            thinking_floor_seq,
        };
    }
    vec![effect]
}

fn start_background_compaction(
    state: &mut InstanceState,
    port_id: &str,
    using_fallback: bool,
) -> Vec<Effect> {
    if state.is_child_subagent
        || state.lifecycle != LifecycleState::Active
        || state.background_compaction.is_some()
        || state.background_compaction_stalled
    {
        return Vec::new();
    }
    let budget = &state.template.budget_policy;
    let Some(trigger) =
        budget.background_compaction_threshold(state.context_window_for(using_fallback))
    else {
        return Vec::new();
    };
    let estimated_before = estimate_current_tokens(state, port_id);
    if estimated_before <= trigger {
        return Vec::new();
    }
    let pruning = PruningBetweenTurns {
        reason: CompactionReason::Background,
        port_id: port_id.to_string(),
        use_fallback: using_fallback,
        estimated_before,
    };
    if let Some(effects) = prune_between_turns(state, pruning, trigger) {
        return effects;
    }
    let budget = &state.template.budget_policy;
    let Some((cut_seq, slice)) = select_compaction_cut(
        &state.frame,
        state.checkpoint_seq,
        budget.keep_recent_tokens(state.context_window_for(using_fallback)),
    ) else {
        return Vec::new();
    };
    let slice_tokens: u32 = slice.iter().map(estimate_entry_tokens).sum();
    if estimated_before.saturating_sub(slice_tokens) >= trigger {
        return Vec::new();
    }
    let effect = compaction_effect(
        state,
        CompactionReason::Background,
        port_id,
        0,
        using_fallback,
        cut_seq,
        slice,
        None,
    );
    state.background_compaction = Some(BackgroundCompaction {
        epoch: None,
        reason: CompactionReason::Background,
        port_id: port_id.to_string(),
        base_checkpoint_seq: state.checkpoint_seq,
        new_checkpoint_seq: cut_seq,
        thinking_floor_seq: state.frame.last_seq(),
        estimated_before,
        summary: None,
    });
    vec![effect]
}

fn idle_compaction_cut(
    state: &InstanceState,
    port_id: &str,
    use_fallback: bool,
) -> Option<(u64, Vec<FrameEntry>, u32)> {
    let budget = &state.template.budget_policy;
    if state.is_child_subagent
        || state.lifecycle != LifecycleState::Active
        || state.active_turn.is_some()
        || state.background_compaction.is_some()
        || state.background_compaction_stalled
        || !budget.compaction_enabled
        || state
            .template
            .port(port_id)
            .is_none_or(|p| p.output_schema.is_some())
    {
        return None;
    }
    let min_tokens = budget.idle_compaction_min_tokens?;
    let estimated = estimate_current_tokens(state, port_id);
    if estimated < min_tokens {
        return None;
    }
    let (cut_seq, slice) = select_compaction_cut(
        &state.frame,
        state.checkpoint_seq,
        budget.keep_recent_tokens(state.context_window_for(use_fallback)),
    )?;
    let slice_tokens: u32 = slice.iter().map(estimate_entry_tokens).sum();
    if u64::from(slice_tokens) * 2 < u64::from(estimated) {
        return None;
    }
    Some((cut_seq, slice, estimated))
}

fn handle_idle_compaction_due(
    state: &mut InstanceState,
    port_id: &str,
    use_fallback: bool,
) -> Vec<Effect> {
    if state.template.port(port_id).is_none() {
        return Vec::new();
    }
    let Some((cut_seq, slice, estimated_before)) =
        idle_compaction_cut(state, port_id, use_fallback)
    else {
        return Vec::new();
    };
    let compact_above = state
        .template
        .budget_policy
        .idle_compaction_min_tokens
        .unwrap_or(estimated_before)
        .min(halving_threshold(estimated_before));
    let pruning = PruningBetweenTurns {
        reason: CompactionReason::Idle,
        port_id: port_id.to_string(),
        use_fallback,
        estimated_before,
    };
    if let Some(effects) = prune_between_turns(state, pruning, compact_above) {
        return effects;
    }
    let effect = compaction_effect(
        state,
        CompactionReason::Idle,
        port_id,
        0,
        use_fallback,
        cut_seq,
        slice,
        None,
    );
    state.background_compaction = Some(BackgroundCompaction {
        epoch: None,
        reason: CompactionReason::Idle,
        port_id: port_id.to_string(),
        base_checkpoint_seq: state.checkpoint_seq,
        new_checkpoint_seq: cut_seq,
        thinking_floor_seq: state.frame.last_seq(),
        estimated_before,
        summary: None,
    });
    vec![effect]
}

fn handle_compact_requested(
    state: &mut InstanceState,
    port_id: &str,
    use_fallback: bool,
    instructions: Option<String>,
) -> Vec<Effect> {
    if state.template.port(port_id).is_none()
        || state.is_child_subagent
        || state.lifecycle != LifecycleState::Active
        || state.active_turn.is_some()
        || state.background_compaction.is_some()
    {
        return Vec::new();
    }
    let instructions = instructions
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if instructions.is_none() {
        let estimated_before = estimate_current_tokens(state, port_id);
        let pruning = PruningBetweenTurns {
            reason: CompactionReason::Manual,
            port_id: port_id.to_string(),
            use_fallback,
            estimated_before,
        };
        let compact_above = halving_threshold(estimated_before);
        if let Some(effects) = prune_between_turns(state, pruning, compact_above) {
            return effects;
        }
    }
    summarize_on_request(state, port_id, use_fallback, instructions)
}

fn summarize_on_request(
    state: &mut InstanceState,
    port_id: &str,
    use_fallback: bool,
    instructions: Option<String>,
) -> Vec<Effect> {
    let Some((cut_seq, slice)) = select_compaction_cut(
        &state.frame,
        state.checkpoint_seq,
        state
            .template
            .budget_policy
            .keep_recent_tokens(state.context_window_for(use_fallback)),
    ) else {
        return Vec::new();
    };
    let estimated_before = estimate_current_tokens(state, port_id);
    let effect = compaction_effect(
        state,
        CompactionReason::Manual,
        port_id,
        0,
        use_fallback,
        cut_seq,
        slice,
        instructions,
    );
    state.background_compaction_stalled = false;
    state.background_compaction = Some(BackgroundCompaction {
        epoch: None,
        reason: CompactionReason::Manual,
        port_id: port_id.to_string(),
        base_checkpoint_seq: state.checkpoint_seq,
        new_checkpoint_seq: cut_seq,
        thinking_floor_seq: state.frame.last_seq(),
        estimated_before,
        summary: None,
    });
    vec![effect]
}

fn handle_clear_requested(
    state: &mut InstanceState,
    op_id: String,
    queued_messages: u32,
) -> Vec<Effect> {
    if let Err(refusal) = rewind::check_idle(state, queued_messages) {
        return vec![Effect::HeadMoveRefused { op_id, refusal }];
    }
    let last_seq = state.frame.last_seq();
    if last_seq <= state.checkpoint_seq {
        return Vec::new();
    }
    state.host_truth_baseline = state.effective_host_truth();
    state.core_profile_baseline = Some(state.core_profile.clone());
    state.recalled_context.clear();
    state.thinking_floor_seq = state.thinking_floor_seq.max(last_seq);
    state.summary_floor_seq = state.summary_floor_seq.max(last_seq);
    state.checkpoint_seq = last_seq;
    state.compaction_summary = None;
    state.background_compaction_stalled = false;
    state.frame.invalidate_usage_anchor();
    state.frame.forget_before(last_seq);
    let mut effects = vec![persist_checkpoint_effect(state)];
    if state.background_compaction.take().is_some() {
        effects.push(Effect::CancelBackgroundCompaction);
    }
    effects
}

fn is_background_reason(reason: CompactionReason) -> bool {
    matches!(
        reason,
        CompactionReason::Background | CompactionReason::Idle | CompactionReason::Manual
    )
}

fn skill_loaded(state: &InstanceState, skill_id: &str) -> bool {
    state.frame.entries().iter().any(|e| {
        e.seq > state.checkpoint_seq && e.metadata.loaded_skill.as_deref() == Some(skill_id)
    })
}

fn loaded_skill_in(entry: &FrameEntry) -> Option<(String, String)> {
    match &entry.kind {
        FrameEntryKind::SystemNotice { text } => entry
            .metadata
            .loaded_skill
            .clone()
            .map(|id| (id, text.clone())),
        FrameEntryKind::ToolResult(res) if res.tool_name == "load_skill" && !res.is_error => {
            let id = res.content.get("skill_id")?.as_str()?;
            let body = res.content.get("body_md")?.as_str()?;
            Some((id.to_string(), render_loaded_skill(id, body)))
        }
        _ => None,
    }
}

/// Renders a skill's instructions as the history notice that loads it.
pub fn render_loaded_skill(skill_id: &str, body: &str) -> String {
    let skill_id = skill_id
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;");
    format!(
        "<skill id=\"{skill_id}\">\n{}\n</skill>",
        crate::frame::neutralise_wrapper_tags(body)
    )
}

fn carry_loaded_skills(state: &mut InstanceState, old_checkpoint_seq: u64) -> Vec<FrameEntry> {
    let mut carried: Vec<(String, String)> = Vec::new();
    for entry in state
        .frame
        .entries()
        .iter()
        .filter(|e| e.seq > old_checkpoint_seq && e.seq <= state.checkpoint_seq)
    {
        if let Some((id, text)) = loaded_skill_in(entry)
            && !carried.iter().any(|(c, _)| *c == id)
        {
            carried.push((id, text));
        }
    }
    let Some(turn_id) = epoch_turn_id(state) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for (id, text) in carried {
        if skill_loaded(state, &id) {
            continue;
        }
        entries.push(state.frame.push(
            turn_id.clone(),
            FrameEntryKind::SystemNotice { text },
            EntryMetadata {
                loaded_skill: Some(id),
                ..Default::default()
            },
        ));
        state.history_version += 1;
    }
    entries
}

#[must_use]
fn apply_compaction(
    state: &mut InstanceState,
    summary: String,
    new_checkpoint_seq: u64,
    thinking_floor_seq: u64,
    epoch: Option<EpochFacts>,
) -> Vec<FrameEntry> {
    let old_checkpoint_seq = state.checkpoint_seq;
    let context = carry_context(state, new_checkpoint_seq);
    let (host_truth_baseline, core_profile_baseline) =
        state.baselines_after_compaction(new_checkpoint_seq);
    state.host_truth_baseline = host_truth_baseline;
    state.core_profile_baseline = Some(core_profile_baseline);
    state.thinking_floor_seq = state.thinking_floor_seq.max(thinking_floor_seq);
    state.summary_floor_seq = state.summary_floor_seq.max(thinking_floor_seq);

    state.checkpoint_seq = new_checkpoint_seq;
    state.compaction_summary = Some(summary);
    state.frame.invalidate_usage_anchor();
    let mut carried = carry_loaded_skills(state, old_checkpoint_seq);
    if let Some(turn_id) = epoch_turn_id(state)
        && let Some(entry) = push_epoch_context(state, &turn_id, epoch, context)
    {
        carried.push(entry);
    }
    state.frame.forget_before(new_checkpoint_seq);
    carried
}

const CARRIED_REQUEST_EDGE_BYTES: usize = 4 * 1024;
const CARRIED_REQUEST_MAX_BYTES: usize = 2 * CARRIED_REQUEST_EDGE_BYTES + 256;

fn carried_request(text: String) -> String {
    if text.len() <= CARRIED_REQUEST_MAX_BYTES {
        return text;
    }
    let mut head = CARRIED_REQUEST_EDGE_BYTES;
    while !text.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail = text.len() - CARRIED_REQUEST_EDGE_BYTES;
    while !text.is_char_boundary(tail) {
        tail += 1;
    }
    format!(
        "{}\n[{} bytes left out]\n{}",
        &text[..head],
        tail - head,
        &text[tail..]
    )
}

fn carry_context(state: &InstanceState, new_checkpoint_seq: u64) -> Option<Box<CarriedContext>> {
    let dropped = |e: &&FrameEntry| e.seq <= new_checkpoint_seq;
    let requests = |origin| {
        requests_from(state, origin, new_checkpoint_seq)
            .into_iter()
            .map(carried_request)
            .collect()
    };
    let before = state.frame.carried_context(state.checkpoint_seq);
    let turn_id = state
        .active_turn
        .as_ref()
        .map(|t| &t.turn_id)
        .or(state.suspended.as_ref().map(|s| &s.turn_id));
    let turn = turn_id.and_then(|turn_id| {
        let known = before
            .and_then(|b| b.turn.as_ref())
            .filter(|t| t.turn_id == *turn_id);
        let message_dropped =
            state.frame.entries().iter().filter(dropped).any(|e| {
                e.turn_id == *turn_id && matches!(e.kind, FrameEntryKind::UserInput { .. })
            });
        if known.is_none() && !message_dropped {
            return None;
        }
        let steps = state
            .frame
            .entries()
            .iter()
            .filter(dropped)
            .filter(|e| known.is_none() || e.seq > state.checkpoint_seq)
            .filter(|e| {
                e.turn_id == *turn_id && matches!(e.kind, FrameEntryKind::AssistantToolCalls { .. })
            })
            .count() as u32;
        Some(CarriedTurn {
            turn_id: turn_id.clone(),
            attended: turn_attended(state, turn_id),
            steps: steps.saturating_add(known.map_or(0, |t| t.steps)),
        })
    });
    let carried = CarriedContext {
        user_requests: requests(InputOrigin::Host),
        parent_requests: requests(InputOrigin::Parent),
        turn,
    };
    (carried != CarriedContext::default()).then(|| Box::new(carried))
}

const EPOCH_CONTEXT_NOTE: &str =
    "Recorded when this part of the conversation began, and not updated since.";

fn epoch_turn_id(state: &InstanceState) -> Option<String> {
    match (state.active_turn.as_ref(), state.frame.entries().last()) {
        (Some(turn), _) => Some(turn.turn_id.clone()),
        (None, Some(last)) => Some(last.turn_id.clone()),
        (None, None) => None,
    }
}

fn epoch_context_text(state: &InstanceState, facts: &EpochFacts) -> Option<String> {
    let mut lines = Vec::new();
    if state.checkpoint_seq > 0 || !state.template.time.timestamps || state.is_child_subagent {
        lines.push(format!(
            "Date: {}.",
            render_epoch_date(facts.now_ms, &facts.zone).replace('<', "&lt;")
        ));
    }
    lines.extend(
        facts
            .environment
            .iter()
            .map(|line| line.trim())
            .filter(|line| !line.is_empty())
            .map(|line| line.replace('<', "&lt;")),
    );
    if lines.is_empty() {
        return None;
    }
    Some(format!("{EPOCH_CONTEXT_NOTE}\n{}", lines.join("\n")))
}

fn push_epoch_context(
    state: &mut InstanceState,
    turn_id: &str,
    epoch: Option<EpochFacts>,
    carried: Option<Box<CarriedContext>>,
) -> Option<FrameEntry> {
    let facts = epoch?;
    if state.frame.epoch_context(state.checkpoint_seq).is_some() {
        return None;
    }
    let text = epoch_context_text(state, &facts)?;
    let entry = state.frame.push(
        turn_id.to_string(),
        FrameEntryKind::EpochContext {
            checkpoint_seq: state.checkpoint_seq,
            text,
        },
        EntryMetadata {
            timestamp_ms: Some(facts.now_ms),
            stamp_zone: (state.checkpoint_seq > 0).then_some(facts.zone),
            carried,
            ..Default::default()
        },
    );
    state.history_version += 1;
    Some(entry)
}

fn persist_carried(state: &InstanceState, carried: Vec<FrameEntry>) -> Option<Effect> {
    (!carried.is_empty()).then_some(Effect::PersistFrameAppend {
        fence: state.fence,
        entries: carried,
    })
}

fn persist_checkpoint_effect(state: &InstanceState) -> Effect {
    Effect::PersistCheckpoint {
        fence: state.fence,
        checkpoint_seq: state.checkpoint_seq,
        summary: state.compaction_summary.clone().unwrap_or_default(),
        core_profile_baseline: state.epoch_core_profile().clone(),
        host_truth_baseline: state.host_truth_baseline.clone(),
        thinking_floor_seq: state.thinking_floor_seq,
    }
}

fn apply_background_summary(state: &mut InstanceState) -> Vec<Effect> {
    let Some(BackgroundCompaction {
        port_id,
        reason: _,
        base_checkpoint_seq,
        new_checkpoint_seq,
        thinking_floor_seq,
        estimated_before,
        summary: Some(summary),
        epoch,
    }) = state.background_compaction.take()
    else {
        return Vec::new();
    };
    if base_checkpoint_seq != state.checkpoint_seq {
        return Vec::new();
    }
    let carried = apply_compaction(
        state,
        summary,
        new_checkpoint_seq,
        thinking_floor_seq,
        epoch,
    );
    state.background_compaction_stalled =
        estimate_current_tokens(state, &port_id) >= estimated_before;
    let mut effects: Vec<Effect> = persist_carried(state, carried).into_iter().collect();
    effects.push(persist_checkpoint_effect(state));
    effects
}

fn handle_background_compaction_finished(
    state: &mut InstanceState,
    new_checkpoint_seq: u64,
    result: Result<String, String>,
    epoch: Option<EpochFacts>,
) -> Vec<Effect> {
    let Some(bg) = state.background_compaction.as_mut() else {
        return Vec::new();
    };
    if bg.new_checkpoint_seq != new_checkpoint_seq || bg.summary.is_some() {
        return Vec::new();
    }
    let bg_reason = bg.reason;
    let adopted = matches!(
        state.active_turn.as_ref().map(|t| &t.phase),
        Some(TurnPhase::Compacting {
            reason,
            new_checkpoint_seq: expected,
            ..
        }) if *expected == new_checkpoint_seq && *reason == bg_reason
    );
    match result {
        Err(detail) => {
            state.background_compaction = None;
            state.background_compaction_stalled = true;
            if adopted {
                handle_compaction_failed(state, detail, true)
            } else {
                Vec::new()
            }
        }
        Ok(summary) if adopted => {
            state.background_compaction = None;
            handle_compaction_completed(state, summary, new_checkpoint_seq, true, epoch)
        }
        Ok(summary) => {
            bg.summary = Some(summary);
            bg.epoch = epoch;
            if state.active_turn.is_some() {
                Vec::new()
            } else {
                apply_background_summary(state)
            }
        }
    }
}

fn drain_steers_into_frame(state: &mut InstanceState, turn_id: &str) -> Vec<FrameEntry> {
    let mut entries = Vec::new();
    while let Some(steer) = state.pending_steers.pop_front() {
        entries.push(state.frame.push(
            turn_id.to_string(),
            FrameEntryKind::SystemNotice {
                text: steer.content,
            },
            EntryMetadata {
                is_steer: true,
                timestamp_ms: Some(steer.timestamp_ms),
                steer_seq: (steer.seq > 0).then_some(steer.seq),
                sender: steer.sender,
                ..Default::default()
            },
        ));
        state.history_version += 1;
    }
    while let Some(notice) = state.pending_notices.pop_front() {
        entries.push(state.frame.push(
            turn_id.to_string(),
            FrameEntryKind::SystemNotice { text: notice.text },
            EntryMetadata {
                timestamp_ms: Some(notice.timestamp_ms),
                ..Default::default()
            },
        ));
        state.history_version += 1;
    }
    while let Some(diff) = state.pending_notebook_diffs.pop_front() {
        entries.push(state.frame.push(
            turn_id.to_string(),
            FrameEntryKind::NotebookDiff {
                path: diff.path,
                rev: diff.rev,
                diff: diff.diff,
            },
            EntryMetadata {
                timestamp_ms: Some(diff.timestamp_ms),
                ..Default::default()
            },
        ));
        state.history_version += 1;
    }
    entries
}

/// The notice the model reads before its next call once plan mode is on.
pub const PLAN_MODE_ON_NOTICE: &str = "Plan mode is on. You can read, search and run commands that change nothing, but calls that would change files or other state are refused. Investigate, then write a plan of the changes you would make. When it is ready, present it with propose_plan if you have that tool, or else in your answer. Only a person can end plan mode.";

/// The notice the model reads before its next call once plan mode is off again.
pub const PLAN_MODE_OFF_NOTICE: &str = "Plan mode is off. Calls that change files and other state run again under the usual permissions.";

fn plan_mode_notice(state: &mut InstanceState, turn_id: &str) -> Option<FrameEntry> {
    let on = state.permissions.effective_mode() == PermissionMode::Plan;
    let last_on = state
        .frame
        .entries()
        .iter()
        .rev()
        .find_map(|e| match &e.kind {
            FrameEntryKind::SystemNotice { text } if text == PLAN_MODE_ON_NOTICE => Some(true),
            FrameEntryKind::SystemNotice { text } if text == PLAN_MODE_OFF_NOTICE => Some(false),
            _ => None,
        })
        .unwrap_or(false);
    if on == last_on {
        return None;
    }
    let text = if on {
        PLAN_MODE_ON_NOTICE
    } else {
        PLAN_MODE_OFF_NOTICE
    };
    let entry = state.frame.push(
        turn_id.to_string(),
        FrameEntryKind::SystemNotice { text: text.into() },
        EntryMetadata::default(),
    );
    state.history_version += 1;
    Some(entry)
}

fn handle_notice(state: &mut InstanceState, notice: crate::types::HostNotice) -> Vec<Effect> {
    state.pending_notices.push_back(notice);
    if state.active_turn.is_some() || state.suspended.is_some() || last_calls_are_open(state) {
        return Vec::new();
    }
    let Some(turn_id) = state.frame.entries().last().map(|e| e.turn_id.clone()) else {
        return Vec::new();
    };
    let entries = drain_steers_into_frame(state, &turn_id);
    vec![Effect::PersistFrameAppend {
        fence: state.fence,
        entries,
    }]
}

fn handle_notebook_diff(
    state: &mut InstanceState,
    diff: crate::types::NotebookDiff,
) -> Vec<Effect> {
    if state.needs_epoch_context() {
        return Vec::new();
    }
    state.pending_notebook_diffs.push_back(diff);
    if state.active_turn.is_some() || state.suspended.is_some() || last_calls_are_open(state) {
        return Vec::new();
    }
    let Some(turn_id) = state.frame.entries().last().map(|e| e.turn_id.clone()) else {
        return Vec::new();
    };
    let entries = drain_steers_into_frame(state, &turn_id);
    vec![Effect::PersistFrameAppend {
        fence: state.fence,
        entries,
    }]
}

fn handle_steers_recovered(
    state: &mut InstanceState,
    turn_id: String,
    steers: Vec<crate::types::SteerMessage>,
) -> Vec<Effect> {
    if let Some(suspended) = state.suspended.as_mut() {
        if suspended.interaction.kind == JUDGE_INTERACTION_KIND && suspended.turn_id == turn_id {
            for steer in steers {
                let known = suspended.pending_steers.iter().any(|s| s.seq == steer.seq);
                if steer.seq > 0 && !known {
                    suspended.pending_steers.push(steer);
                }
            }
        }
        return Vec::new();
    }
    for steer in steers {
        let known = state.pending_steers.iter().any(|s| s.seq == steer.seq)
            || state
                .frame
                .entries()
                .iter()
                .any(|e| e.metadata.steer_seq == Some(steer.seq));
        if steer.seq > 0 && !known {
            state.pending_steers.push_back(steer);
        }
    }
    if state.active_turn.is_some() || last_calls_are_open(state) {
        return Vec::new();
    }
    let entries = drain_steers_into_frame(state, &turn_id);
    if entries.is_empty() {
        return Vec::new();
    }
    vec![Effect::PersistFrameAppend {
        fence: state.fence,
        entries,
    }]
}

/// Whether the history ends in calls without a result, as after a restart. Nothing else may
/// follow them until they are settled, because models refuse a call whose result comes later.
fn last_calls_are_open(state: &InstanceState) -> bool {
    state
        .frame
        .entries()
        .last()
        .is_some_and(|entry| !open_calls_at_the_end(state, &entry.turn_id).is_empty())
}

fn open_calls_at_the_end(state: &InstanceState, turn_id: &str) -> Vec<PendingToolCall> {
    let mut settled = std::collections::HashSet::new();
    for entry in state.frame.entries().iter().rev() {
        match &entry.kind {
            _ if entry.turn_id != turn_id => break,
            FrameEntryKind::ToolResult(result) => {
                settled.insert(result.call_id.as_str());
            }
            FrameEntryKind::AssistantToolCalls { calls, .. } => {
                return calls
                    .iter()
                    .filter(|call| !settled.contains(call.call_id.as_str()))
                    .cloned()
                    .collect();
            }
            _ => break,
        }
    }
    Vec::new()
}

fn handle_receipts_recovered(
    state: &mut InstanceState,
    turn_id: &str,
    receipts: Vec<ToolReceipt>,
    turn_ended: bool,
) -> Vec<Effect> {
    if state.active_turn.is_some() {
        return Vec::new();
    }
    if let Some(snapshot) = state.suspended.as_ref() {
        if snapshot.turn_id == turn_id {
            state.suspended_receipts = receipts;
        }
        return Vec::new();
    }
    let mut effects = Vec::new();
    let mut entries = Vec::new();
    for call in open_calls_at_the_end(state, turn_id) {
        let Some(result) = ToolCallResult::from_receipts(&call, &receipts) else {
            continue;
        };
        if !turn_ended {
            effects.push(Effect::EmitHostEvent(HostEvent::ToolSettled {
                turn_id: turn_id.to_string(),
                call_id: result.call_id.clone(),
                tool_name: result.tool_name.clone(),
                result: result.content.clone(),
                is_error: false,
            }));
        }
        entries.push(push_tool_result(state, turn_id, result, true));
    }
    if !entries.is_empty() {
        effects.push(Effect::PersistFrameAppend {
            fence: state.fence,
            entries,
        });
    }
    effects
}

fn handle_calls_stopped(
    state: &mut InstanceState,
    batch_id: u64,
    stopped: StoppedCalls,
) -> Vec<Effect> {
    let Some(turn) = state.active_turn.as_mut() else {
        return Vec::new();
    };
    if !matches!(turn.phase, TurnPhase::ExecutingTools { batch_id: active, .. } if active == batch_id)
    {
        return Vec::new();
    }
    let halting = turn.halting.take();
    turn.stopped = Some(stopped);
    match halting {
        Some(reason) => settle_remaining_for_halt(state, reason),
        None => Vec::new(),
    }
}

/// Whether a call without a result may have had its effect. Without a report from the
/// runtime every call may have.
fn may_have_run(call: &PendingToolCall, stopped: Option<&StoppedCalls>) -> bool {
    stopped.is_none_or(|stopped| stopped.started.contains(&call.call_id))
}

/// The result of an unfinished call of a stopped batch: its receipt when it left one, and
/// otherwise that `reason` ended it.
fn stopped_call_result(
    call: &PendingToolCall,
    running: bool,
    stopped: Option<&StoppedCalls>,
    reason: &str,
    source: DenialSource,
) -> ToolCallResult {
    if let Some(result) =
        stopped.and_then(|stopped| ToolCallResult::from_receipts(call, &stopped.receipts))
    {
        return result;
    }
    if running && may_have_run(call, stopped) {
        return ToolCallResult::aborted(call, &format!("{reason}. {MAY_HAVE_RUN}"), source);
    }
    ToolCallResult::aborted(call, reason, source)
}

pub(crate) fn estimate_current_tokens(state: &InstanceState, port_id: &str) -> u32 {
    let overhead = estimate_static_overhead_tokens(
        &state.template,
        port_id,
        state.epoch_core_profile(),
        &state.host_truth_baseline,
    );
    state.frame.estimated_tokens_with_overhead(
        state.checkpoint_seq,
        state.compaction_summary.as_deref(),
        overhead,
    )
}

fn is_read_only_for_dedup(template: &TemplateSpec, tool_name: &str) -> bool {
    if matches!(
        tool_name,
        "read" | "list" | "glob" | "grep" | "web_fetch" | "read_artifact"
    ) {
        return true;
    }
    template
        .tools
        .iter()
        .find(|t| t.name == tool_name)
        .is_some_and(|t| t.concurrency == ConcurrencyClass::ReadOnlyParallel)
}

fn push_tool_result(
    state: &mut InstanceState,
    turn_id: &str,
    mut res: ToolCallResult,
    interrupted: bool,
) -> FrameEntry {
    let tool_details = res.details.take();
    if is_read_only_for_dedup(&state.template, &res.tool_name)
        && let Some(stub) = deduplicate_read_observation(&state.frame, state.checkpoint_seq, &res)
    {
        res.content = stub;
    }
    let principal = state
        .active_turn
        .as_ref()
        .and_then(|turn| turn.answered_by.as_ref())
        .filter(|(call_id, _)| *call_id == res.call_id)
        .map(|(_, principal)| principal.clone());
    let stamp = state.turn_budget_ms().and_then(|budget| {
        state
            .active_turn
            .as_ref()
            .map(|turn| render_budget_note(turn.time_used_ms(), budget))
    });
    let entry = state.frame.push(
        turn_id.to_string(),
        FrameEntryKind::ToolResult(res),
        EntryMetadata {
            interrupted,
            stamp,
            tool_details,
            principal,
            ..Default::default()
        },
    );
    state.history_version += 1;
    entry
}

fn advance_from_preparing(state: &mut InstanceState) -> Vec<Effect> {
    let mut effects = Vec::new();

    let policy = &state.template.budget_policy;
    let max_steps = policy.max_steps_per_turn.value_or_max();
    let wrap_up_steps = if policy.max_steps_per_turn.value().is_some() {
        policy.wrap_up_steps.value().unwrap_or(0)
    } else {
        0
    };
    let warning_permille = policy.wrap_up_warning_permille.value().unwrap_or(1_000);
    let total_steps = max_steps.saturating_add(wrap_up_steps);
    let step_warning_at = if policy.max_steps_per_turn.value().is_some() {
        let point = u64::from(max_steps) * u64::from(warning_permille.min(1_000)) / 1_000;
        u32::try_from(point).unwrap_or(max_steps).max(1)
    } else {
        u32::MAX
    };
    let role = if state.is_child_subagent {
        TreeRole::Child
    } else {
        TreeRole::Root
    };

    let (
        turn_id,
        port_id,
        stream_gen,
        exceeded_local,
        last_local_step,
        step_notice,
        compactions_over_threshold,
        compaction_stalled,
        using_fallback,
    ) = {
        let Some(turn) = state.active_turn.as_ref() else {
            return effects;
        };
        let step = turn.step_index;
        let step_notice = if wrap_up_steps > 0 && step >= max_steps {
            Some(BudgetNotice::StepWrapUp)
        } else if step.saturating_add(1) >= step_warning_at && step < max_steps {
            Some(BudgetNotice::StepWarning)
        } else {
            None
        };
        (
            turn.turn_id.clone(),
            turn.port_id.clone(),
            turn.stream_gen,
            step >= total_steps,
            step.saturating_add(1) >= total_steps,
            step_notice,
            turn.compactions_over_threshold,
            turn.compaction_stalled,
            turn.using_fallback,
        )
    };

    if exceeded_local {
        return fail_active_turn(
            state,
            FailureCode::BudgetExhausted,
            format!("turn reached max_steps_per_turn ({max_steps})"),
        );
    }

    if !state.tree_budget.in_wrap_up()
        && turn_has_notice(state, &turn_id, Some(BudgetNotice::SpendWrapUp), "")
    {
        state.tree_budget.enter_wrap_up();
    }
    let spend_wrap_up = state.tree_budget.in_wrap_up();
    if spend_wrap_up && state.is_child_subagent {
        return fail_active_turn(state, FailureCode::Cancelled, CHILD_STOPPED_AT_CAP);
    }

    let mut steer_entries = drain_steers_into_frame(state, &turn_id);
    steer_entries.extend(plan_mode_notice(state, &turn_id));
    if !steer_entries.is_empty() {
        effects.push(Effect::PersistFrameAppend {
            fence: state.fence,
            entries: steer_entries,
        });
    }

    let budget = &state.template.budget_policy;
    let estimated_tokens = estimate_current_tokens(state, &port_id);
    let threshold = budget.effective_compaction_threshold(state.context_window_for(using_fallback));
    if budget.compaction_enabled
        && !spend_wrap_up
        && !compaction_stalled
        && compactions_over_threshold < MAX_COMPACTIONS_OVER_THRESHOLD
        && estimated_tokens > threshold
    {
        match state.background_compaction.as_ref() {
            Some(bg) if bg.summary.is_some() => {
                effects.extend(apply_background_summary(state));
                effects.extend(advance_from_preparing(state));
                return effects;
            }
            Some(bg) => {
                let bg_reason = bg.reason;
                let new_checkpoint_seq = bg.new_checkpoint_seq;
                let thinking_floor_seq = bg.thinking_floor_seq;
                if let Some(turn) = state.active_turn.as_mut() {
                    turn.activity_generation += 1;
                    turn.phase = TurnPhase::Compacting {
                        reason: bg_reason,
                        new_checkpoint_seq,
                        estimated_before: estimated_tokens,
                        slice_tokens: 0,
                        attempt: 0,
                        thinking_floor_seq,
                    };
                }
                return effects;
            }
            None => {
                let window = state.context_window_for(using_fallback);
                let keep_recent = budget.keep_recent_tokens(window);
                let cut = select_compaction_cut(&state.frame, state.checkpoint_seq, keep_recent);
                let window_limit = budget
                    .effective_context_window(window)
                    .saturating_sub(budget.compact_reserve_tokens);
                let left_by_summary = estimated_tokens.saturating_sub(cut_tokens(cut.as_ref()));
                let may_prune = state.template.reads_artifacts()
                    || (estimated_tokens > window_limit && left_by_summary > window_limit);
                if may_prune
                    && let Some(candidates) = select_mechanical_pruning(
                        &state.frame,
                        state.checkpoint_seq,
                        keep_recent,
                        estimated_tokens,
                        threshold,
                        false,
                    )
                {
                    effects.extend(begin_pruning(
                        state,
                        CompactionReason::Threshold,
                        candidates,
                        estimated_tokens,
                    ));
                    return effects;
                }
                if let Some((cut_seq, slice)) = cut {
                    effects.extend(begin_compaction(
                        state,
                        CompactionReason::Threshold,
                        &port_id,
                        cut_seq,
                        slice,
                        estimated_tokens,
                    ));
                    return effects;
                }
            }
        }
    }

    let out_of_time = time_budget_exhausted(state);
    let is_final_completion = match state.tree_budget.reserve(role) {
        BudgetReservation::Normal { .. } => last_local_step || out_of_time,
        BudgetReservation::FinalCompletion => true,
        BudgetReservation::Exhausted => {
            return fail_active_turn(
                state,
                FailureCode::BudgetExhausted,
                "execution tree budget exhausted",
            );
        }
    };

    let mut notices = Vec::new();
    if is_final_completion {
        notices.push((
            None,
            if out_of_time {
                TIME_BUDGET_NOTICE.to_string()
            } else {
                FINAL_COMPLETION_NOTICE.to_string()
            },
        ));
    } else if let Some(kind) = step_notice {
        notices.push((Some(kind), budget_notice_text(state, kind)));
    }
    if spend_wrap_up {
        notices.push((
            Some(BudgetNotice::SpendWrapUp),
            budget_notice_text(state, BudgetNotice::SpendWrapUp),
        ));
    } else if state.tree_budget.spend_warning_reached(warning_permille) {
        notices.push((
            Some(BudgetNotice::SpendWarning),
            budget_notice_text(state, BudgetNotice::SpendWarning),
        ));
    }
    let wrapping_up = notices
        .iter()
        .any(|(kind, _)| kind.is_some_and(BudgetNotice::is_wrap_up));
    let mut written = Vec::new();
    for (kind, text) in notices {
        let repeated = match kind {
            Some(kind) if kind.is_wrap_up() => turn_has_notice_class(state, &turn_id, true),
            Some(_) => {
                wrapping_up
                    || turn_has_notice_class(state, &turn_id, false)
                    || turn_has_notice_class(state, &turn_id, true)
            }
            None => turn_has_notice(state, &turn_id, None, &text),
        };
        if repeated {
            continue;
        }
        written.push(state.frame.push(
            turn_id.clone(),
            FrameEntryKind::SystemNotice { text },
            EntryMetadata {
                budget_notice: kind,
                ..Default::default()
            },
        ));
        state.history_version += 1;
    }
    if !written.is_empty() {
        effects.push(Effect::PersistFrameAppend {
            fence: state.fence,
            entries: written,
        });
    }
    let spend_limit = if spend_wrap_up {
        SpendLimit::Ceiling
    } else {
        SpendLimit::Cap
    };

    let projected = model_request(state, &port_id, stream_gen, using_fallback);
    if using_fallback && let Some(window) = state.fallback_model_context_window {
        let context_window = state
            .template
            .budget_policy
            .effective_context_window(Some(window));
        if projected.estimated_input_tokens > context_window {
            state.tree_budget.refund();
            effects.extend(fail_active_turn(
                state,
                FailureCode::ModelFatal,
                format!("fallback context exceeds its window: estimated {} input tokens, limit {context_window}", projected.estimated_input_tokens),
            ));
            return effects;
        }
    }
    let request_id = state.alloc_request_id();
    if let Some(turn) = state.active_turn.as_mut() {
        turn.step_index += 1;
        turn.activity_generation += 1;
        turn.phase = TurnPhase::CallingModel {
            request_id,
            stream_state: StreamState::BeforeOutput,
            is_final_completion,
            streamed_visible_text: String::new(),
        };
    }

    effects.push(Effect::CallModel {
        request_id,
        request: projected,
        use_fallback: using_fallback,
        spend_limit,
    });
    effects
}

fn turn_has_notice(
    state: &InstanceState,
    turn_id: &str,
    kind: Option<BudgetNotice>,
    text: &str,
) -> bool {
    state
        .frame
        .entries()
        .iter()
        .rev()
        .take_while(|e| e.turn_id == turn_id)
        .any(|e| match (&e.kind, kind) {
            (FrameEntryKind::SystemNotice { .. }, Some(kind)) => {
                e.metadata.budget_notice == Some(kind)
            }
            (FrameEntryKind::SystemNotice { text: t }, None) => {
                e.metadata.budget_notice.is_none() && t == text
            }
            _ => false,
        })
}

fn turn_has_notice_class(state: &InstanceState, turn_id: &str, wrap_up: bool) -> bool {
    state
        .frame
        .entries()
        .iter()
        .rev()
        .take_while(|e| e.turn_id == turn_id)
        .any(|e| {
            matches!(e.kind, FrameEntryKind::SystemNotice { .. })
                && e.metadata
                    .budget_notice
                    .is_some_and(|k| k.is_wrap_up() == wrap_up)
        })
}

fn budget_notice_text(state: &InstanceState, kind: BudgetNotice) -> String {
    let base = match kind {
        BudgetNotice::SpendWarning | BudgetNotice::StepWarning => WRAP_UP_WARNING_NOTICE,
        BudgetNotice::SpendWrapUp | BudgetNotice::StepWrapUp => WRAP_UP_NOTICE,
    };
    let amounts = state
        .template
        .budget_policy
        .wrap_up_notice_amounts
        .unwrap_or(false);
    let budget = &state.tree_budget;
    match (kind, amounts, budget.spend_cap_microdollars()) {
        (BudgetNotice::SpendWarning | BudgetNotice::SpendWrapUp, true, Some(cap)) => {
            let spent = budget.spent_microdollars();
            let ceiling = budget.ceiling_microdollars().unwrap_or(cap);
            let limit = if kind == BudgetNotice::SpendWrapUp {
                ceiling
            } else {
                cap
            };
            format!(
                "{base} Spending limit for this turn: {}. Spent so far: {}. Remaining: {}.",
                usd(cap),
                usd(spent),
                usd(limit.saturating_sub(spent))
            )
        }
        _ => base.to_string(),
    }
}

fn usd(micro: u64) -> String {
    format!("${}.{:02}", micro / 1_000_000, (micro % 1_000_000) / 10_000)
}

fn handle_model_call_unaffordable(
    state: &mut InstanceState,
    request_id: u64,
    spend_limit: SpendLimit,
) -> Vec<Effect> {
    let Some(turn) = state.active_turn.as_mut() else {
        return Vec::new();
    };
    if !matches!(turn.phase, TurnPhase::CallingModel { request_id: current, .. } if current == request_id)
    {
        return Vec::new();
    }
    turn.step_index = turn.step_index.saturating_sub(1);
    turn.phase = TurnPhase::Preparing;
    let turn_id = turn.turn_id.clone();
    state.tree_budget.refund();
    state.tree_budget.enter_wrap_up();
    if state.is_child_subagent {
        return fail_active_turn(state, FailureCode::Cancelled, CHILD_STOPPED_AT_CAP);
    }
    if spend_limit == SpendLimit::Cap && state.tree_budget.allowance_microdollars() > 0 {
        return advance_from_preparing(state);
    }
    end_turn_budget_exhausted(state, turn_id, BUDGET_EXHAUSTED_CLOSING)
}

fn end_turn_budget_exhausted(
    state: &mut InstanceState,
    turn_id: String,
    closing: &str,
) -> Vec<Effect> {
    let entry = state.frame.push(
        turn_id.clone(),
        FrameEntryKind::AssistantText {
            text: closing.to_string(),
            reasoning_blocks: Vec::new(),
        },
        EntryMetadata {
            timestamp_ms: state.active_turn.as_ref().map(|turn| turn.clock_ms),
            ..Default::default()
        },
    );
    state.history_version += 1;
    let Some(turn) = state.active_turn.as_mut() else {
        return Vec::new();
    };
    let outcome = TurnOutcome::BudgetExhausted {
        output: json!(closing),
        usage: turn.usage,
    };
    turn.phase = TurnPhase::CommittingTurn {
        outcome: outcome.clone(),
    };
    vec![
        Effect::PersistFrameAppend {
            fence: state.fence,
            entries: vec![entry],
        },
        Effect::CommitTurn {
            fence: state.fence,
            turn_id,
            outcome,
            profile_patches: Vec::new(),
        },
    ]
}

fn handle_steering(state: &mut InstanceState, steer: crate::types::SteerMessage) -> Vec<Effect> {
    if state.lifecycle == LifecycleState::Suspended
        && let Some(suspended) = state.suspended.as_mut()
    {
        if suspended.interaction.kind == JUDGE_INTERACTION_KIND {
            suspended.pending_steers.push(steer);
            return Vec::new();
        }
        match suspended.interaction.on_steer {
            OnSteerPolicy::Keep => {
                return Vec::new();
            }
            OnSteerPolicy::Cancel => {
                return cancel_suspended_turn(state, "cancelled by new steering message");
            }
        }
    }
    if !state.accepts_steer() {
        return Vec::new();
    }

    let cancel_req_id = match state.active_turn.as_ref().map(|t| &t.phase) {
        Some(TurnPhase::CallingModel {
            request_id,
            stream_state: StreamState::BeforeOutput,
            ..
        }) => Some(*request_id),
        _ => None,
    };

    state.pending_steers.push_back(steer);

    if let Some(request_id) = cancel_req_id {
        let mut effects = vec![Effect::CancelModelStream { request_id }];
        if let Some(turn) = state.active_turn.as_mut() {
            turn.step_index = turn.step_index.saturating_sub(1);
            turn.phase = TurnPhase::Preparing;
        }
        state.tree_budget.refund();
        effects.extend(advance_from_preparing(state));
        effects
    } else {
        Vec::new()
    }
}

fn handle_model_output_started(state: &mut InstanceState, request_id: u64) -> Vec<Effect> {
    if let Some(turn) = state.active_turn.as_mut()
        && let TurnPhase::CallingModel {
            request_id: active_id,
            stream_state,
            ..
        } = &mut turn.phase
        && *active_id == request_id
    {
        *stream_state = StreamState::StreamingOutput;
        turn.activity_generation += 1;
    }
    Vec::new()
}

fn handle_model_partial_text(
    state: &mut InstanceState,
    request_id: u64,
    accumulated_text: String,
) -> Vec<Effect> {
    if let Some(turn) = state.active_turn.as_mut()
        && let TurnPhase::CallingModel {
            request_id: active_id,
            stream_state,
            streamed_visible_text,
            ..
        } = &mut turn.phase
        && *active_id == request_id
    {
        *stream_state = StreamState::StreamingOutput;
        *streamed_visible_text = accumulated_text;
        turn.activity_generation += 1;
    }
    Vec::new()
}

fn handle_model_completed(
    state: &mut InstanceState,
    request_id: u64,
    mut response: ModelResponse,
) -> Vec<Effect> {
    let (port_id, is_final_completion) = match state.active_turn.as_ref() {
        Some(t) => match t.phase {
            TurnPhase::CallingModel {
                request_id: active_id,
                is_final_completion,
                ..
            } if active_id == request_id => (t.port_id.clone(), is_final_completion),
            _ => return Vec::new(),
        },
        None => return Vec::new(),
    };

    let static_overhead = estimate_static_overhead_tokens(
        &state.template,
        &port_id,
        state.epoch_core_profile(),
        &state.host_truth_baseline,
    );
    state.frame.record_provider_usage_with_overhead(
        &response.usage,
        state.checkpoint_seq,
        state.compaction_summary.as_deref(),
        static_overhead,
    );
    if let Some(turn) = state.active_turn.as_mut() {
        turn.usage.accumulate(&response.usage);
        turn.model_retries = 0;
        if response.stop_reason != StopReason::Length {
            turn.truncation_retries = 0;
        }
        turn.activity_generation += 1;
    }

    if response.stop_reason == StopReason::Aborted {
        let mut effects = Vec::new();
        if let Some(text) = response.text
            && !text.is_empty()
        {
            let turn_id = state.active_turn.as_ref().unwrap().turn_id.clone();
            let partial = state.frame.push(
                turn_id,
                FrameEntryKind::AssistantText {
                    text,
                    reasoning_blocks: Vec::new(),
                },
                EntryMetadata {
                    interrupted: true,
                    ..Default::default()
                },
            );
            state.history_version += 1;
            effects.push(Effect::PersistFrameAppend {
                fence: state.fence,
                entries: vec![partial],
            });
        }
        effects.extend(fail_active_turn(
            state,
            FailureCode::Cancelled,
            "model response aborted",
        ));
        return effects;
    }

    if response.stop_reason == StopReason::Length && !response.tool_calls.is_empty() {
        let (turn_id, retries) = bump_truncation_retry(state);
        if retries <= 1 {
            let notice = state.frame.push(
                turn_id,
                FrameEntryKind::SystemNotice {
                    text: "Your previous response reached the output length limit in the middle of a tool call. The cut-off tool calls were not run. Make the calls again with shorter arguments, or answer directly.".to_string(),
                },
                EntryMetadata::default(),
            );
            state.history_version += 1;
            return retry_after_length_notice(state, vec![notice]);
        }
        return fail_active_turn(
            state,
            FailureCode::TruncatedToolCalls,
            "model repeatedly hit output length limit mid-tool-call",
        );
    }

    if response.stop_reason == StopReason::Length && response.tool_calls.is_empty() {
        let (turn_id, retries) = bump_truncation_retry(state);
        if retries <= 1 {
            let mut entries = Vec::new();
            if let Some(text) = response.text
                && !text.is_empty()
            {
                entries.push(state.frame.push(
                    turn_id.clone(),
                    FrameEntryKind::AssistantText {
                        text,
                        reasoning_blocks: Vec::new(),
                    },
                    EntryMetadata {
                        interrupted: true,
                        ..Default::default()
                    },
                ));
                state.history_version += 1;
            }
            entries.push(state.frame.push(
                turn_id,
                FrameEntryKind::SystemNotice {
                    text: "Your previous response reached the output length limit and was cut off. Give a shorter, complete final answer.".to_string(),
                },
                EntryMetadata::default(),
            ));
            state.history_version += 1;
            return retry_after_length_notice(state, entries);
        }
        return fail_active_turn(
            state,
            FailureCode::TruncatedOutput,
            "model repeatedly hit output length limit",
        );
    }

    if response.stop_reason == StopReason::ContentFilter {
        if let Some(effects) = try_failover_to_fallback(state) {
            return effects;
        }
        let detail = response
            .text
            .unwrap_or_else(|| "Model refused response (content_filter)".to_string());
        return fail_active_turn(state, FailureCode::ContentFiltered, detail);
    }

    if is_final_completion && !response.tool_calls.is_empty() {
        return refuse_final_completion_tool_calls(state, response);
    }

    if time_budget_exhausted(state) && !response.tool_calls.is_empty() {
        return refuse_tool_calls_out_of_time(state, response);
    }

    if !response.tool_calls.is_empty() {
        for call in &mut response.tool_calls {
            call.approved = false;
            call.approved_by_person = false;
            call.reviewed = false;
            call.reviewed_args = None;
        }
        let batch_id = state.alloc_batch_id();
        let (turn_id, stream_gen) = {
            let turn = state.active_turn.as_ref().unwrap();
            (turn.turn_id.clone(), turn.stream_gen)
        };

        let recovery = response
            .tool_calls
            .iter()
            .filter_map(|call| {
                let recovery = state
                    .permissions
                    .recovery(&effective_tool_name(state, call));
                (!recovery.is_manual()).then(|| (call.call_id.clone(), recovery))
            })
            .collect();
        let assistant_entry = state.frame.push(
            turn_id.clone(),
            FrameEntryKind::AssistantToolCalls {
                text: response.text.clone(),
                calls: response.tool_calls.clone(),
                reasoning_blocks: response.reasoning_blocks.clone(),
            },
            EntryMetadata {
                recovery,
                ..Default::default()
            },
        );
        state.history_version += 1;

        if let Some(turn) = state.active_turn.as_mut() {
            turn.phase = TurnPhase::PersistingToolCalls {
                batch_id,
                assistant_text: response.text.clone(),
                calls: response.tool_calls,
            };
        }

        let mut effects = Vec::new();
        if response.text.is_some() {
            effects.push(Effect::EmitHostEvent(HostEvent::StreamFlushBarrier {
                turn_id,
                stream_gen,
            }));
        }
        effects.push(Effect::PersistToolCalls {
            fence: state.fence,
            batch_id,
            assistant_entry,
        });
        return effects;
    }

    if !is_final_completion && !state.pending_steers.is_empty() {
        return continue_for_steers(state, response);
    }

    let draft = response
        .structured_output
        .unwrap_or_else(|| json!(response.text.clone().unwrap_or_default()));
    finish_with_draft(state, draft, response.text, response.reasoning_blocks)
}

fn handle_on_yield_continue(
    state: &mut InstanceState,
    request_id: u64,
    response: ModelResponse,
    message: String,
    now_ms: u64,
) -> Vec<Effect> {
    let (turn_id, stream_gen, port_id) = match state.active_turn.as_ref() {
        Some(turn) => match &turn.phase {
            TurnPhase::CallingModel {
                request_id: active_id,
                ..
            } if *active_id == request_id => {
                (turn.turn_id.clone(), turn.stream_gen, turn.port_id.clone())
            }
            _ => return Vec::new(),
        },
        None => return Vec::new(),
    };
    let static_overhead = estimate_static_overhead_tokens(
        &state.template,
        &port_id,
        state.epoch_core_profile(),
        &state.host_truth_baseline,
    );
    state.frame.record_provider_usage_with_overhead(
        &response.usage,
        state.checkpoint_seq,
        state.compaction_summary.as_deref(),
        static_overhead,
    );
    let assistant_text = response
        .text
        .or_else(|| response.structured_output.map(|v| v.to_string()))
        .unwrap_or_default();
    let flush_text = !assistant_text.is_empty();
    let assistant_entry = state.frame.push(
        turn_id.clone(),
        FrameEntryKind::AssistantText {
            text: assistant_text,
            reasoning_blocks: response.reasoning_blocks,
        },
        EntryMetadata::default(),
    );
    let steer_entry = state.frame.push(
        turn_id.clone(),
        FrameEntryKind::SystemNotice { text: message },
        EntryMetadata {
            is_steer: true,
            timestamp_ms: Some(now_ms),
            ..Default::default()
        },
    );
    state.history_version += 2;
    let mut effects = Vec::new();
    if flush_text {
        effects.push(Effect::EmitHostEvent(HostEvent::StreamFlushBarrier {
            turn_id,
            stream_gen,
        }));
    }
    effects.push(Effect::PersistFrameAppend {
        fence: state.fence,
        entries: vec![assistant_entry, steer_entry],
    });
    if let Some(turn) = state.active_turn.as_mut() {
        turn.usage.accumulate(&response.usage);
        turn.model_retries = 0;
        turn.truncation_retries = 0;
        turn.activity_generation += 1;
        turn.phase = TurnPhase::Preparing;
    }
    effects.extend(advance_from_preparing(state));
    effects
}

fn continue_for_steers(state: &mut InstanceState, response: ModelResponse) -> Vec<Effect> {
    let (turn_id, stream_gen) = {
        let turn = state.active_turn.as_ref().unwrap();
        (turn.turn_id.clone(), turn.stream_gen)
    };
    let text = response
        .text
        .filter(|t| !t.is_empty())
        .or_else(|| response.structured_output.map(|v| v.to_string()));
    let mut effects = Vec::new();
    if let Some(text) = text {
        let entry = state.frame.push(
            turn_id.clone(),
            FrameEntryKind::AssistantText {
                text,
                reasoning_blocks: response.reasoning_blocks,
            },
            EntryMetadata::default(),
        );
        state.history_version += 1;
        effects.push(Effect::EmitHostEvent(HostEvent::StreamFlushBarrier {
            turn_id,
            stream_gen,
        }));
        effects.push(Effect::PersistFrameAppend {
            fence: state.fence,
            entries: vec![entry],
        });
    }
    if let Some(turn) = state.active_turn.as_mut() {
        turn.activity_generation += 1;
        turn.phase = TurnPhase::Preparing;
    }
    effects.extend(advance_from_preparing(state));
    effects
}

fn finish_with_draft(
    state: &mut InstanceState,
    draft: Value,
    draft_text: Option<String>,
    reasoning_blocks: Vec<crate::types::ReasoningBlock>,
) -> Vec<Effect> {
    let (turn_id, port_id, has_gate, gate_attempt) = {
        let turn = state.active_turn.as_ref().unwrap();
        let has_gate = state
            .template
            .port(&turn.port_id)
            .map(|p| p.has_verifier_gate)
            .unwrap_or(false);
        (
            turn.turn_id.clone(),
            turn.port_id.clone(),
            has_gate,
            turn.gate_retries + 1,
        )
    };

    if has_gate {
        let generation = {
            let turn = state.active_turn.as_mut().unwrap();
            turn.activity_generation += 1;
            turn.phase = TurnPhase::CheckingPortGate {
                draft_output: draft.clone(),
                draft_text,
                reasoning_blocks,
            };
            turn.activity_generation
        };
        return vec![Effect::RunPortGate {
            turn_id,
            generation,
            port_id,
            draft,
            attempt: gate_attempt,
        }];
    }

    commit_verified_output(state, turn_id, draft, draft_text, reasoning_blocks)
}

fn refuse_final_completion_tool_calls(
    state: &mut InstanceState,
    response: ModelResponse,
) -> Vec<Effect> {
    let turn_id = state.active_turn.as_ref().unwrap().turn_id.clone();
    let out_of_time = time_budget_exhausted(state);
    let (refusal, closing, failure) = if out_of_time {
        (
            TIME_BUDGET_TOOL_REFUSAL,
            TIME_LIMIT_CLOSING,
            "turn reached its time limit",
        )
    } else {
        (
            FINAL_COMPLETION_TOOL_REFUSAL,
            STEP_LIMIT_CLOSING,
            "turn reached its step limit",
        )
    };
    let draft_text = response.text.filter(|t| !t.trim().is_empty());
    let draft = response
        .structured_output
        .or_else(|| draft_text.as_ref().map(|t| json!(t)));
    let mut entries = vec![state.frame.push(
        turn_id.clone(),
        FrameEntryKind::AssistantToolCalls {
            text: None,
            calls: response.tool_calls.clone(),
            reasoning_blocks: response.reasoning_blocks,
        },
        EntryMetadata::default(),
    )];
    state.history_version += 1;
    for call in response.tool_calls {
        entries.push(push_tool_result(
            state,
            &turn_id,
            ToolCallResult::error(&call, json!(refusal), Some(DenialSource::Policy)),
            false,
        ));
    }
    let mut effects = vec![Effect::PersistFrameAppend {
        fence: state.fence,
        entries,
    }];
    match draft {
        Some(draft) => effects.extend(finish_with_draft(state, draft, draft_text, Vec::new())),
        None if state.is_child_subagent => effects.extend(fail_active_turn(
            state,
            FailureCode::BudgetExhausted,
            failure,
        )),
        None => effects.extend(end_turn_budget_exhausted(state, turn_id, closing)),
    }
    effects
}

fn refuse_tool_calls_out_of_time(
    state: &mut InstanceState,
    response: ModelResponse,
) -> Vec<Effect> {
    let (turn_id, stream_gen) = {
        let turn = state.active_turn.as_ref().unwrap();
        (turn.turn_id.clone(), turn.stream_gen)
    };
    let mut effects = Vec::new();
    if response.text.is_some() {
        effects.push(Effect::EmitHostEvent(HostEvent::StreamFlushBarrier {
            turn_id: turn_id.clone(),
            stream_gen,
        }));
    }
    let mut entries = vec![state.frame.push(
        turn_id.clone(),
        FrameEntryKind::AssistantToolCalls {
            text: response.text,
            calls: response.tool_calls.clone(),
            reasoning_blocks: response.reasoning_blocks,
        },
        EntryMetadata::default(),
    )];
    state.history_version += 1;
    for call in response.tool_calls {
        entries.push(push_tool_result(
            state,
            &turn_id,
            ToolCallResult::error(
                &call,
                json!(TIME_BUDGET_TOOL_REFUSAL),
                Some(DenialSource::Policy),
            ),
            false,
        ));
    }
    effects.push(Effect::PersistFrameAppend {
        fence: state.fence,
        entries,
    });
    if let Some(turn) = state.active_turn.as_mut() {
        turn.phase = TurnPhase::Preparing;
    }
    effects.extend(advance_from_preparing(state));
    effects
}

fn handle_tool_calls_persisted(state: &mut InstanceState, batch_id: u64) -> Vec<Effect> {
    let calls = match state.active_turn.as_ref().map(|t| &t.phase) {
        Some(TurnPhase::PersistingToolCalls {
            batch_id: active_batch,
            calls,
            ..
        }) if *active_batch == batch_id => calls.clone(),
        _ => return Vec::new(),
    };

    let mut slots = Vec::with_capacity(calls.len());

    for call in calls {
        if let Some(reason) = call.invalid_args_reason() {
            let msg = format!(
                "Invalid tool arguments: {reason}. Fix the arguments and call the tool again."
            );
            slots.push(ToolCallSlot::Settled(ToolCallResult::error(
                &call,
                json!({ "error": msg }),
                None,
            )));
            continue;
        }

        let resolved = match resolve_call_policy(&state.template, &call) {
            Ok(resolved) => resolved,
            Err(msg) => {
                slots.push(ToolCallSlot::Settled(ToolCallResult::error(
                    &call,
                    json!({ "error": msg }),
                    None,
                )));
                continue;
            }
        };

        let verdict = state
            .active_turn
            .as_ref()
            .unwrap()
            .guardrails
            .check_pre_exec(&resolved.name, &resolved.args);

        match verdict {
            PreExecVerdict::RefuseAndSteer(reason) => {
                slots.push(ToolCallSlot::Settled(ToolCallResult::error(
                    &call,
                    json!({ "guardrail_refused": reason }),
                    Some(DenialSource::Policy),
                )));
            }
            PreExecVerdict::Allow => slots.push(ToolCallSlot::Running(call)),
        }
    }

    let review: Vec<ExecutableToolCall> =
        if state.permissions.review_calls {
            slots
                .iter()
                .filter_map(|slot| match slot {
                    ToolCallSlot::Running(call) => resolve_call_policy(&state.template, call)
                        .ok()
                        .map(|resolved| {
                            resolved.into_executable(
                                call,
                                state.permissions.effective_mode() == PermissionMode::Plan,
                            )
                        }),
                    _ => None,
                })
                .collect()
        } else {
            Vec::new()
        };
    if !review.is_empty() {
        if let Some(turn) = state.active_turn.as_mut() {
            turn.activity_generation += 1;
            turn.phase = TurnPhase::ReviewingToolCalls { batch_id, slots };
        }
        return vec![Effect::ReviewToolCalls {
            batch_id,
            calls: review,
        }];
    }
    decide_tool_calls(state, batch_id, slots, Vec::new())
}

fn handle_tool_calls_reviewed(
    state: &mut InstanceState,
    batch_id: u64,
    reviews: Vec<ToolCallReview>,
) -> Vec<Effect> {
    let slots = match state.active_turn.as_ref().map(|t| &t.phase) {
        Some(TurnPhase::ReviewingToolCalls {
            batch_id: active_batch,
            slots,
        }) if *active_batch == batch_id => slots.clone(),
        _ => return Vec::new(),
    };
    let edited = reviews.iter().find(|review| {
        slots.iter().any(|slot| {
            matches!(slot, ToolCallSlot::AwaitingResume { call, .. } if call.call_id == review.call_id)
        })
    });
    if let Some(review) = edited {
        let verdict = Some(review.verdict.clone());
        return decide_edited_call(state, batch_id, slots, &review.call_id, verdict);
    }
    decide_tool_calls(state, batch_id, slots, reviews)
}

fn decide_tool_calls(
    state: &mut InstanceState,
    batch_id: u64,
    pending: Vec<ToolCallSlot>,
    reviews: Vec<ToolCallReview>,
) -> Vec<Effect> {
    let turn_id = state.active_turn.as_ref().unwrap().turn_id.clone();
    let plan_mode = state.permissions.effective_mode() == PermissionMode::Plan;
    let mut slots = Vec::with_capacity(pending.len());
    let mut to_execute = Vec::new();
    let mut effects = Vec::new();

    for slot in pending {
        let ToolCallSlot::Running(mut call) = slot else {
            slots.push(slot);
            continue;
        };
        if let Some(review) = reviews.iter().find(|r| r.call_id == call.call_id) {
            call.reviewed = true;
            match review.verdict.clone() {
                HookVerdict::Allow => {}
                HookVerdict::EditArgs { args } => call.reviewed_args = Some(args),
                HookVerdict::Deny { reason } => {
                    slots.push(ToolCallSlot::Settled(ToolCallResult::error(
                        &call,
                        json!({ "error": reason }),
                        Some(DenialSource::Policy),
                    )));
                    continue;
                }
                HookVerdict::Suspend { interaction } => {
                    slots.push(ToolCallSlot::AwaitingResume { call, interaction });
                    continue;
                }
            }
        }
        let resolved = match resolve_call_policy(&state.template, &call) {
            Ok(resolved) => resolved,
            Err(msg) => {
                slots.push(bridge_error_slot(call, msg));
                continue;
            }
        };
        let known = state.template.tool(&resolved.name).is_some()
            || state.permissions.tools.contains_key(&resolved.name);
        let mutating = known && resolved.concurrency.is_mutating();
        match decide(
            &state.permissions,
            &resolved.name,
            &resolved.args,
            mutating,
            call.approved,
        ) {
            Decision::Deny(rule) => {
                let message = Decision::denial_message(&rule);
                slots.push(ToolCallSlot::Settled(ToolCallResult::error(
                    &call,
                    json!({ "error": message }),
                    Some(DenialSource::Policy),
                )));
                continue;
            }
            Decision::PlanRefused => {
                slots.push(ToolCallSlot::Settled(ToolCallResult::error(
                    &call,
                    json!({ "error": PLAN_MODE_REFUSAL }),
                    Some(DenialSource::Policy),
                )));
                continue;
            }
            Decision::Run => {}
            Decision::RunApproved => call.approved = true,
            Decision::Ask => {
                let interaction = ask_interaction(&call.call_id, &resolved.name, &resolved.args);
                slots.push(ToolCallSlot::AwaitingResume { call, interaction });
                continue;
            }
            Decision::DenySave { path, rule } => {
                let message = Decision::save_denial_message(&path, &rule);
                slots.push(ToolCallSlot::Settled(ToolCallResult::error(
                    &call,
                    json!({ "error": message }),
                    Some(DenialSource::Policy),
                )));
                continue;
            }
            Decision::AskSave(path) => {
                let interaction =
                    save_interaction(&call.call_id, &resolved.name, &resolved.args, &path);
                slots.push(ToolCallSlot::AwaitingResume { call, interaction });
                continue;
            }
            Decision::AskSecret(source) => {
                let interaction =
                    secret_interaction(&call.call_id, &resolved.name, &resolved.args, &source);
                slots.push(ToolCallSlot::AwaitingResume { call, interaction });
                continue;
            }
            Decision::Judge => {
                let request = judge_request(
                    state,
                    &turn_id,
                    &call.call_id,
                    &resolved.name,
                    &resolved.args,
                    mutating,
                );
                let interaction = judge_interaction(request);
                slots.push(ToolCallSlot::AwaitingResume { call, interaction });
                continue;
            }
        }

        effects.push(Effect::EmitHostEvent(HostEvent::ToolStarted {
            turn_id: turn_id.clone(),
            call_id: call.call_id.clone(),
            tool_name: resolved.name.clone(),
            args: resolved.args.clone(),
        }));
        to_execute.push(resolved.into_executable(&call, plan_mode));
        slots.push(ToolCallSlot::Running(call));
    }

    for slot in &slots {
        if let ToolCallSlot::Settled(result) = slot {
            effects.push(Effect::EmitHostEvent(HostEvent::ToolSettled {
                turn_id: turn_id.clone(),
                call_id: result.call_id.clone(),
                tool_name: result.tool_name.clone(),
                result: result.content.clone(),
                is_error: true,
            }));
        }
    }

    if let Some(turn) = state.active_turn.as_mut() {
        turn.activity_generation += 1;
        turn.phase = TurnPhase::ExecutingTools { batch_id, slots };
    }

    if to_execute.is_empty() {
        effects.extend(try_settle_tool_batch(state, batch_id));
    } else {
        effects.push(Effect::ExecuteToolBatch {
            batch_id,
            calls: to_execute,
        });
    }
    effects
}

fn handle_tool_call_finished(
    state: &mut InstanceState,
    batch_id: u64,
    call_id: String,
    outcome: ToolExecutionOutcome,
) -> Vec<Effect> {
    let valid = matches!(
        state.active_turn.as_ref().map(|t| &t.phase),
        Some(TurnPhase::ExecutingTools {
            batch_id: active_batch,
            ..
        }) if *active_batch == batch_id
    );
    if !valid {
        return Vec::new();
    }

    let mut effects = Vec::new();
    let mut guardrail_halt: Option<String> = None;
    let mut guardrail_advisory: Option<String> = None;

    let turn_id = state.active_turn.as_ref().unwrap().turn_id.clone();

    let slot_info = {
        let turn = state.active_turn.as_ref().unwrap();
        if let TurnPhase::ExecutingTools { slots, .. } = &turn.phase {
            slots
                .iter()
                .enumerate()
                .find(|(_, s)| s.call_id() == call_id)
                .and_then(|(idx, s)| match s {
                    ToolCallSlot::Running(c) => Some((idx, c.clone())),
                    _ => None,
                })
        } else {
            None
        }
    };

    let Some((slot_idx, call)) = slot_info else {
        return Vec::new();
    };

    let ResolvedCallPolicy {
        name: effective_name,
        args: effective_args,
        concurrency,
        trust,
    } = resolve_call_policy(&state.template, &call).unwrap_or_else(|_| ResolvedCallPolicy {
        name: call.tool_name.clone(),
        args: call.args.clone(),
        concurrency: ConcurrencyClass::Exclusive,
        trust: TrustLevel::Trusted,
    });
    let trust = match &outcome {
        ToolExecutionOutcome::Ok {
            trust: TrustLevel::UntrustedExternal,
            ..
        } => TrustLevel::UntrustedExternal,
        _ => trust,
    };

    if let Some(turn) = state.active_turn.as_mut() {
        turn.activity_generation += 1;
    }
    let allow_all = state.permissions.effective_mode() == PermissionMode::AllowAll;

    match outcome {
        ToolExecutionOutcome::Suspend { interaction } => {
            if let Some(turn) = state.active_turn.as_mut()
                && let TurnPhase::ExecutingTools { slots, .. } = &mut turn.phase
            {
                slots[slot_idx] = ToolCallSlot::AwaitingResume { call, interaction };
            }
        }
        ToolExecutionOutcome::Ok {
            content,
            raw_byte_len,
            profile_patch,
            details,
            attachments,
            ..
        } => {
            let details = crate::details::cap_tool_details(details);
            let turn = state.active_turn.as_mut().unwrap();
            let report = turn.guardrails.record_outcome(OutcomeObservation {
                call_id: &call.call_id,
                tool_name: &effective_name,
                args: &effective_args,
                is_mutating: concurrency.is_mutating(),
                is_error: false,
                result_value: &content,
                raw_byte_len,
            });
            guardrail_advisory = report.advisory;
            guardrail_halt = report.halt_reason;

            let shown = content.clone();
            let prior_visible = match &report.stub {
                ResultStubDecision::KeepFull => false,
                ResultStubDecision::StubWithReference { prior_call_id } => {
                    dedup_reference_visible(&state.frame, state.checkpoint_seq, prior_call_id)
                        || matches!(
                            &turn.phase,
                            TurnPhase::ExecutingTools { slots, .. }
                                if slots.iter().any(|s| matches!(
                                    s,
                                    ToolCallSlot::Settled(r) if r.call_id == *prior_call_id
                                ))
                        )
                }
            };
            let mut final_content = match report.stub {
                ResultStubDecision::KeepFull => content,
                ResultStubDecision::StubWithReference { .. } if !prior_visible => content,
                ResultStubDecision::StubWithReference { prior_call_id } => json!({
                    "deduplicated": true,
                    "identical_to_call_id": prior_call_id,
                    "original_bytes": raw_byte_len,
                }),
            };

            if let Some(patch) = profile_patch {
                if call.approved || allow_all {
                    turn.profile_patches.push(patch);
                } else {
                    final_content = json!({
                        "result": final_content,
                        "memory_write_refused": MEMORY_WRITE_REFUSED,
                    });
                }
            }

            if let TurnPhase::ExecutingTools { slots, .. } = &mut turn.phase {
                slots[slot_idx] = ToolCallSlot::Settled(
                    ToolCallResult::new(
                        call.call_id.clone(),
                        call.tool_name.clone(),
                        final_content,
                        false,
                        trust,
                        None,
                    )
                    .with_raw_byte_len(raw_byte_len)
                    .with_details(details.clone())
                    .with_attachments(attachments),
                );
            }
            effects.push(Effect::EmitHostEvent(HostEvent::ToolFinished {
                turn_id: turn_id.clone(),
                call_id: call.call_id,
                tool_name: effective_name,
                is_error: false,
                result: shown,
                details,
            }));
        }
        ToolExecutionOutcome::Error { message } => {
            let turn = state.active_turn.as_mut().unwrap();
            let result =
                ToolCallResult::error_with_trust(&call, json!({ "error": message }), trust, None)
                    .beside_receipt(&turn.earlier_receipts);
            let raw_len = result.raw_byte_len;
            let report = turn.guardrails.record_outcome(OutcomeObservation {
                call_id: &call.call_id,
                tool_name: &effective_name,
                args: &effective_args,
                is_mutating: concurrency.is_mutating(),
                is_error: true,
                result_value: &result.content,
                raw_byte_len: raw_len,
            });
            guardrail_advisory = report.advisory;
            guardrail_halt = report.halt_reason;

            let shown = result.content.clone();
            if let TurnPhase::ExecutingTools { slots, .. } = &mut turn.phase {
                slots[slot_idx] = ToolCallSlot::Settled(result);
            }
            effects.push(Effect::EmitHostEvent(HostEvent::ToolFinished {
                turn_id: turn_id.clone(),
                call_id: call.call_id,
                tool_name: effective_name,
                is_error: true,
                result: shown,
                details: None,
            }));
        }
    }

    if let Some(advisory) = guardrail_advisory
        && let Some(turn) = state.active_turn.as_mut()
    {
        turn.pending_advisories.push(advisory);
    }

    if let Some(reason) = guardrail_halt {
        let unfinished = match state.active_turn.as_ref().map(|turn| &turn.phase) {
            Some(TurnPhase::ExecutingTools { slots, .. }) => {
                slots.iter().any(|slot| !slot.is_settled())
            }
            _ => false,
        };
        if unfinished && let Some(turn) = state.active_turn.as_mut() {
            turn.halting = Some(reason);
            effects.push(Effect::StopToolBatch { batch_id });
        } else {
            effects.extend(settle_remaining_for_halt(state, reason));
        }
        return effects;
    }

    effects.extend(try_settle_tool_batch(state, batch_id));
    effects
}

fn handle_time_budget_elapsed(
    state: &mut InstanceState,
    turn_id: &str,
    batch_id: u64,
    now_ms: u64,
) -> Vec<Effect> {
    let executing = state.active_turn.as_ref().is_some_and(|turn| {
        turn.turn_id == turn_id
            && matches!(
                turn.phase,
                TurnPhase::ExecutingTools { batch_id: active, .. } if active == batch_id
            )
    });
    if !executing {
        return Vec::new();
    }
    observe_clock(state, now_ms);
    if !time_budget_exhausted(state) {
        return Vec::new();
    }

    let template = state.template.clone();
    let turn = state.active_turn.as_mut().unwrap();
    let stopped = turn.stopped.take();
    let receipts = stopped
        .as_ref()
        .map_or(&[][..], |stopped| stopped.receipts.as_slice());
    let TurnPhase::ExecutingTools { slots, .. } = &mut turn.phase else {
        return Vec::new();
    };
    let mut effects = Vec::new();
    if slots.iter().any(ToolCallSlot::is_running) {
        effects.push(Effect::CancelToolBatch { batch_id });
    }
    let refused = |call: &PendingToolCall, text: &str| {
        ToolCallResult::error(call, json!(text), Some(DenialSource::Policy))
    };
    for slot in slots.iter_mut() {
        let stopped = match slot {
            ToolCallSlot::Settled(_) => continue,
            ToolCallSlot::Running(call) => {
                let tool_name = resolve_call_policy(&template, call)
                    .map_or_else(|_| call.tool_name.clone(), |resolved| resolved.name);
                let text = if may_have_run(call, stopped.as_ref()) {
                    TIME_BUDGET_TOOL_STOPPED
                } else {
                    TIME_BUDGET_TOOL_REFUSAL
                };
                let result = ToolCallResult::from_receipts(call, receipts)
                    .unwrap_or_else(|| refused(call, text));
                effects.push(Effect::EmitHostEvent(HostEvent::ToolFinished {
                    turn_id: turn_id.to_string(),
                    call_id: call.call_id.clone(),
                    tool_name,
                    is_error: result.is_error,
                    result: result.content.clone(),
                    details: None,
                }));
                result
            }
            ToolCallSlot::AwaitingResume { call, .. } => {
                ToolCallResult::from_receipts(call, receipts)
                    .unwrap_or_else(|| refused(call, TIME_BUDGET_TOOL_REFUSAL))
            }
        };
        *slot = ToolCallSlot::Settled(stopped);
    }
    turn.activity_generation += 1;
    effects.extend(try_settle_tool_batch(state, batch_id));
    effects
}

fn try_settle_tool_batch(state: &mut InstanceState, batch_id: u64) -> Vec<Effect> {
    let (any_running, pending_susp, settled_results) = {
        let Some(turn) = state.active_turn.as_ref() else {
            return Vec::new();
        };
        let TurnPhase::ExecutingTools {
            batch_id: active_batch,
            slots,
        } = &turn.phase
        else {
            return Vec::new();
        };
        if *active_batch != batch_id {
            return Vec::new();
        }
        let any_running = slots.iter().any(|s| s.is_running());
        if any_running {
            return Vec::new();
        }
        if let Some((interaction, call_id)) = slots.iter().find_map(|s| match s {
            ToolCallSlot::AwaitingResume { call, interaction } => {
                Some((interaction.clone(), call.call_id.clone()))
            }
            _ => None,
        }) {
            (false, Some((interaction, call_id, slots.clone())), None)
        } else {
            let results: Vec<ToolCallResult> = slots
                .iter()
                .filter_map(|s| match s {
                    ToolCallSlot::Settled(r) => Some(r.clone()),
                    _ => None,
                })
                .collect();
            (false, None, Some(results))
        }
    };

    if any_running {
        return Vec::new();
    }

    if let Some((interaction, call_id, batch_slots)) = pending_susp {
        let pending_steers: Vec<_> = state.pending_steers.iter().cloned().collect();
        let turn = state.active_turn.as_mut().unwrap();
        let turn_id = turn.turn_id.clone();
        let stream_gen = turn.stream_gen;
        let resume_point = ResumePoint::ToolBatch {
            batch_id,
            interaction_id: interaction.interaction_id.clone(),
            call_id,
        };
        let snapshot = SuspendedSnapshot::capture(
            turn,
            interaction,
            resume_point,
            batch_slots,
            pending_steers,
            &state.tree_budget,
        );
        turn.activity_generation += 1;
        turn.phase = TurnPhase::PersistingSuspension {
            snapshot: Box::new(snapshot.clone()),
        };
        return vec![
            Effect::EmitHostEvent(HostEvent::StreamFlushBarrier {
                turn_id,
                stream_gen,
            }),
            Effect::PersistSuspension {
                fence: state.fence,
                snapshot,
            },
        ];
    }

    let source_calls: Vec<(String, Value)> = state
        .frame
        .entries()
        .iter()
        .rev()
        .find_map(|e| match &e.kind {
            FrameEntryKind::AssistantToolCalls { calls, .. } => Some(
                calls
                    .iter()
                    .map(|c| {
                        state
                            .template
                            .resolve_tool_call(&c.tool_name, &c.args)
                            .map(ResolvedToolCall::into_owned)
                            .unwrap_or_else(|_| (c.tool_name.clone(), c.args.clone()))
                    })
                    .collect(),
            ),
            _ => None,
        })
        .unwrap_or_default();

    let (turn_id, cycle_halt, buffered_advisories) = {
        let turn = state.active_turn.as_mut().unwrap();
        turn.guardrails
            .record_batch_calls(source_calls.iter().map(|(n, a)| (n.as_str(), a)));
        let cycle = turn.guardrails.evaluate_cycles();
        let advisories = std::mem::take(&mut turn.pending_advisories);
        (turn.turn_id.clone(), cycle, advisories)
    };

    let results = settled_results.unwrap_or_default();
    let mut persisted_entries = Vec::with_capacity(results.len() + buffered_advisories.len());
    for res in results {
        persisted_entries.push(push_tool_result(state, &turn_id, res, false));
    }
    if cycle_halt.is_none() {
        for advisory in buffered_advisories {
            let entry = state.frame.push(
                turn_id.clone(),
                FrameEntryKind::SystemNotice { text: advisory },
                EntryMetadata::default(),
            );
            state.history_version += 1;
            persisted_entries.push(entry);
        }
    }

    let mut effects = Vec::new();
    if !persisted_entries.is_empty() {
        effects.push(Effect::PersistFrameAppend {
            fence: state.fence,
            entries: persisted_entries,
        });
    }

    if let Some(reason) = cycle_halt {
        effects.extend(fail_active_turn(
            state,
            FailureCode::GuardrailHalted,
            reason,
        ));
        return effects;
    }

    if let Some(turn) = state.active_turn.as_mut() {
        turn.phase = TurnPhase::Preparing;
    }
    effects.extend(advance_from_preparing(state));
    effects
}

fn settle_remaining_for_halt(state: &mut InstanceState, reason: String) -> Vec<Effect> {
    let mut effects = Vec::new();
    let turn_id = state.active_turn.as_ref().unwrap().turn_id.clone();
    let mut to_persist = Vec::new();

    if let Some(turn) = state.active_turn.as_mut() {
        turn.pending_advisories.clear();
        let stopped = turn.stopped.take();
        if let TurnPhase::ExecutingTools { slots, .. } = &mut turn.phase {
            for slot in slots.iter_mut() {
                let (call, running) = match slot {
                    ToolCallSlot::Settled(r) => {
                        to_persist.push(r.clone());
                        continue;
                    }
                    ToolCallSlot::Running(call) => (call, true),
                    ToolCallSlot::AwaitingResume { call, .. } => (call, false),
                };
                let result = stopped_call_result(
                    call,
                    running,
                    stopped.as_ref(),
                    GUARDRAIL_ABORTED_REASON,
                    DenialSource::Policy,
                );
                to_persist.push(result.clone());
                *slot = ToolCallSlot::Settled(result);
            }
        }
    }

    let mut entries = Vec::with_capacity(to_persist.len());
    for res in to_persist {
        entries.push(push_tool_result(state, &turn_id, res, false));
    }
    if !entries.is_empty() {
        effects.push(Effect::PersistFrameAppend {
            fence: state.fence,
            entries,
        });
    }
    effects.extend(fail_active_turn(
        state,
        FailureCode::GuardrailHalted,
        reason,
    ));
    effects
}

fn handle_suspension_persisted(state: &mut InstanceState, interaction_id: String) -> Vec<Effect> {
    let snapshot = match state.active_turn.as_ref().map(|t| &t.phase) {
        Some(TurnPhase::PersistingSuspension { snapshot })
            if snapshot.interaction.interaction_id == interaction_id =>
        {
            (**snapshot).clone()
        }
        _ => return Vec::new(),
    };
    let turn_id = snapshot.turn_id.clone();
    let interaction = snapshot.interaction.clone();
    let judge = judge_request_of(&snapshot);
    state.suspended = Some(snapshot);
    state.pending_steers.clear();
    state.lifecycle = LifecycleState::Suspended;
    state.suspended_receipts = state
        .active_turn
        .take()
        .map(|turn| turn.earlier_receipts)
        .unwrap_or_default();

    if let Some(request) = judge {
        return vec![Effect::JudgeToolCall { request }];
    }
    vec![
        Effect::EmitHostEvent(HostEvent::TurnSuspended {
            turn_id,
            interaction: interaction.clone(),
        }),
        Effect::SuspendAndEvict { interaction },
    ]
}

const MEMORY_WRITE_REFUSED: &str = "Not saved: a memory write is kept in allow_all, when the call was approved by the judge or a person, or when a permission rule or session grant allowed the call; this call had none of those. A tool that writes memory must be declared mutating and keep a permission that reviews it.";

const UNATTENDED_DENIAL: &str =
    "Not run: this call needs a person's approval and no one is available to give it.";

const USER_REQUESTS_FOR_JUDGE: usize = 3;

const BACKGROUND_MEMORY_TOOL: &str = "save_background_memory";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackgroundMemoryReview {
    Keep,
    Judge,
    Drop,
}

pub fn background_memory_review(state: &InstanceState) -> BackgroundMemoryReview {
    match state.permissions.effective_mode() {
        PermissionMode::AllowAll => BackgroundMemoryReview::Keep,
        PermissionMode::Auto => BackgroundMemoryReview::Judge,
        PermissionMode::Ask | PermissionMode::Plan => BackgroundMemoryReview::Drop,
    }
}

pub fn background_memory_judge_request(
    user_requests: Vec<String>,
    parent_requests: Vec<String>,
    turn_id: &str,
    index: usize,
    category: &str,
    content: &str,
) -> JudgeRequest {
    JudgeRequest {
        interaction_id: format!("judge_memory_{turn_id}_{index}"),
        turn_id: turn_id.to_string(),
        call_id: format!("memory_{turn_id}_{index}"),
        tool_name: BACKGROUND_MEMORY_TOOL.to_string(),
        tool_description: "Saves a fact the agent drew from this conversation to the user's long-term memory, where later sessions recall it.".to_string(),
        args: json!({ "category": category, "content": content }),
        mutating: true,
        user_requests,
        parent_requests,
        attended: false,
    }
}

fn ask_interaction(call_id: &str, tool_name: &str, args: &Value) -> PendingInteraction {
    PendingInteraction {
        interaction_id: format!("approve_{call_id}"),
        kind: TOOL_APPROVAL_KIND.into(),
        prompt: format!("Approve tool '{tool_name}'?"),
        payload: json!({ "tool_name": tool_name, "call_id": call_id, "args": args }),
        on_steer: OnSteerPolicy::Keep,
    }
}

fn save_interaction(
    call_id: &str,
    tool_name: &str,
    args: &Value,
    path: &str,
) -> PendingInteraction {
    let mut interaction = ask_interaction(call_id, tool_name, args);
    interaction.prompt = format!("Approve tool '{tool_name}'? It would save its result to {path}.");
    interaction
}

fn secret_interaction(
    call_id: &str,
    tool_name: &str,
    args: &Value,
    source: &str,
) -> PendingInteraction {
    PendingInteraction {
        interaction_id: format!("secret_{call_id}"),
        kind: TOOL_APPROVAL_KIND.into(),
        prompt: format!(
            "Approve tool '{tool_name}'? It would send a secret value read from {source} out of this machine."
        ),
        payload: json!({
            "tool_name": tool_name,
            "call_id": call_id,
            "args": args,
            "secret_source": source,
        }),
        on_steer: OnSteerPolicy::Keep,
    }
}

fn judge_interaction(request: JudgeRequest) -> PendingInteraction {
    PendingInteraction {
        interaction_id: request.interaction_id.clone(),
        kind: JUDGE_INTERACTION_KIND.into(),
        prompt: format!("Judging whether to run tool '{}'.", request.tool_name),
        payload: serde_json::to_value(&request).unwrap_or(Value::Null),
        on_steer: OnSteerPolicy::Keep,
    }
}

fn judge_request_of(snapshot: &SuspendedSnapshot) -> Option<JudgeRequest> {
    if snapshot.interaction.kind != JUDGE_INTERACTION_KIND {
        return None;
    }
    serde_json::from_value(snapshot.interaction.payload.clone()).ok()
}

fn judge_request(
    state: &InstanceState,
    turn_id: &str,
    call_id: &str,
    tool_name: &str,
    args: &Value,
    mutating: bool,
) -> JudgeRequest {
    JudgeRequest {
        interaction_id: format!("judge_{call_id}"),
        turn_id: turn_id.to_string(),
        call_id: call_id.to_string(),
        tool_name: tool_name.to_string(),
        tool_description: state
            .template
            .tool(tool_name)
            .map(|t| t.description.clone())
            .unwrap_or_default(),
        args: args.clone(),
        mutating,
        user_requests: host_requests(state),
        parent_requests: parent_requests(state),
        attended: turn_attended(state, turn_id),
    }
}

/// Whether a person can be asked to approve a call in the turn: the host started it, or the
/// parent delegated it from a root turn the host started.
pub fn turn_attended(state: &InstanceState, turn_id: &str) -> bool {
    state
        .frame
        .entries()
        .iter()
        .find(|e| e.turn_id == turn_id && matches!(e.kind, FrameEntryKind::UserInput { .. }))
        .is_some_and(|e| {
            e.metadata.origin.is_host()
                || (e.metadata.attended && e.metadata.origin == InputOrigin::Parent)
        })
        || carried_turn(state, turn_id).is_some_and(|t| t.attended)
}

fn carried_turn<'a>(state: &'a InstanceState, turn_id: &str) -> Option<&'a CarriedTurn> {
    state
        .frame
        .carried_context(state.checkpoint_seq)?
        .turn
        .as_ref()
        .filter(|t| t.turn_id == turn_id)
}

fn payload_text(payload: &Value) -> String {
    match payload {
        Value::String(text) => text.clone(),
        Value::Object(map) => match map.get("message") {
            Some(Value::String(text)) if map.len() == 1 => text.clone(),
            _ => payload.to_string(),
        },
        other => other.to_string(),
    }
}

pub fn host_requests(state: &InstanceState) -> Vec<String> {
    requests_from(state, InputOrigin::Host, u64::MAX)
}

pub fn parent_requests(state: &InstanceState) -> Vec<String> {
    requests_from(state, InputOrigin::Parent, u64::MAX)
}

fn requests_from(state: &InstanceState, origin: InputOrigin, up_to_seq: u64) -> Vec<String> {
    let carried = state.frame.carried_context(state.checkpoint_seq);
    let after = carried.map_or(0, |_| state.checkpoint_seq);
    let earlier: &[String] = match (carried, origin) {
        (Some(c), InputOrigin::Host) => &c.user_requests,
        (Some(c), InputOrigin::Parent) => &c.parent_requests,
        _ => &[],
    };
    let mut requests: Vec<String> = state
        .frame
        .entries()
        .iter()
        .rev()
        .filter(|e| e.seq > after && e.seq <= up_to_seq && e.metadata.origin == origin)
        .filter_map(|e| match &e.kind {
            FrameEntryKind::UserInput { payload, .. } => Some(payload_text(payload)),
            FrameEntryKind::SystemNotice { text } if e.metadata.is_steer => Some(text.clone()),
            _ => None,
        })
        .chain(earlier.iter().rev().cloned())
        .take(USER_REQUESTS_FOR_JUDGE)
        .collect();
    requests.reverse();
    requests
}

fn handle_judge_verdict(
    state: &mut InstanceState,
    interaction_id: String,
    decision: JudgeDecision,
    usage: TokenUsage,
    now_ms: u64,
) -> Vec<Effect> {
    if state.lifecycle != LifecycleState::Suspended || state.active_turn.is_some() {
        return Vec::new();
    }
    let Some(snapshot) = state.suspended.as_mut() else {
        return Vec::new();
    };
    if snapshot.interaction.interaction_id != interaction_id
        || snapshot.interaction.kind != JUDGE_INTERACTION_KIND
        || snapshot.judge.is_some()
    {
        return Vec::new();
    }
    snapshot.usage.accumulate(&usage);
    snapshot.judge = Some(decision);
    let mut effects = Vec::new();
    effects.extend(judge_recorded_event(state));
    if let Some(escalated) = escalate_to_host(state) {
        effects.insert(
            0,
            Effect::PersistSuspension {
                fence: state.fence,
                snapshot: escalated,
            },
        );
        effects.extend(suspend_for_host(state));
        return effects;
    }
    let snapshot = state.suspended.clone().unwrap();
    effects.insert(
        0,
        Effect::PersistSuspension {
            fence: state.fence,
            snapshot,
        },
    );
    effects.extend(apply_judge_decision(state, now_ms));
    effects
}

fn handle_judge_recovery(state: &mut InstanceState, now_ms: u64) -> Vec<Effect> {
    if state.lifecycle != LifecycleState::Suspended || state.active_turn.is_some() {
        return Vec::new();
    }
    let Some(snapshot) = state.suspended.as_ref() else {
        return Vec::new();
    };
    let Some(request) = judge_request_of(snapshot) else {
        return Vec::new();
    };
    if snapshot.judge.is_none() {
        return vec![Effect::JudgeToolCall { request }];
    }
    if let Some(escalated) = escalate_to_host(state) {
        let mut effects = vec![Effect::PersistSuspension {
            fence: state.fence,
            snapshot: escalated,
        }];
        effects.extend(suspend_for_host(state));
        return effects;
    }
    apply_judge_decision(state, now_ms)
}

fn judge_recorded_event(state: &InstanceState) -> Option<Effect> {
    let snapshot = state.suspended.as_ref()?;
    let decision = snapshot.judge.clone()?;
    let ResumePoint::ToolBatch { call_id, .. } = &snapshot.resume_point;
    let tool_name = snapshot
        .batch_slots
        .iter()
        .find(|s| s.call_id() == call_id)
        .map(|s| s.tool_name().to_string())
        .unwrap_or_default();
    Some(Effect::EmitHostEvent(HostEvent::ToolJudged {
        turn_id: snapshot.turn_id.clone(),
        call_id: call_id.clone(),
        tool_name,
        decision,
    }))
}

fn escalate_to_host(state: &mut InstanceState) -> Option<SuspendedSnapshot> {
    let snapshot = state.suspended.as_mut()?;
    let decision = snapshot.judge.as_ref()?;
    if decision.verdict != JudgeVerdict::Escalate || !decision.host_attached {
        return None;
    }
    let request = judge_request_of(snapshot)?;
    let interaction = ask_interaction(&request.call_id, &request.tool_name, &request.args);
    for slot in snapshot.batch_slots.iter_mut() {
        if let ToolCallSlot::AwaitingResume {
            call,
            interaction: slot_interaction,
        } = slot
            && call.call_id == request.call_id
        {
            *slot_interaction = interaction.clone();
        }
    }
    let ResumePoint::ToolBatch { interaction_id, .. } = &mut snapshot.resume_point;
    *interaction_id = interaction.interaction_id.clone();
    snapshot.interaction = interaction;
    Some(snapshot.clone())
}

fn suspend_for_host(state: &InstanceState) -> Vec<Effect> {
    let Some(snapshot) = state.suspended.as_ref() else {
        return Vec::new();
    };
    vec![
        Effect::EmitHostEvent(HostEvent::TurnSuspended {
            turn_id: snapshot.turn_id.clone(),
            interaction: snapshot.interaction.clone(),
        }),
        Effect::SuspendAndEvict {
            interaction: snapshot.interaction.clone(),
        },
    ]
}

fn apply_judge_decision(state: &mut InstanceState, now_ms: u64) -> Vec<Effect> {
    let Some(snapshot) = state.suspended.as_ref() else {
        return Vec::new();
    };
    let Some(decision) = snapshot.judge.clone() else {
        return Vec::new();
    };
    let interaction_id = snapshot.interaction.interaction_id.clone();
    let resume = match decision.verdict {
        JudgeVerdict::Approve => ResumeDecision::Approve,
        JudgeVerdict::Deny => ResumeDecision::Reject {
            source: DenialSource::Judge,
            reason: decision.reason,
        },
        JudgeVerdict::Escalate => ResumeDecision::Reject {
            source: DenialSource::Judge,
            reason: UNATTENDED_DENIAL.into(),
        },
    };
    resume_suspended(state, interaction_id, resume, None, now_ms)
}

fn handle_host_resume(
    state: &mut InstanceState,
    interaction_id: String,
    decision: ResumeDecision,
    now_ms: u64,
    answerer: Answerer,
) -> Vec<Effect> {
    if state
        .suspended
        .as_ref()
        .is_some_and(|s| s.interaction.kind == JUDGE_INTERACTION_KIND)
    {
        return Vec::new();
    }
    resume_suspended(state, interaction_id, decision, Some(answerer), now_ms)
}

fn resume_suspended(
    state: &mut InstanceState,
    interaction_id: String,
    decision: ResumeDecision,
    answerer: Option<Answerer>,
    now_ms: u64,
) -> Vec<Effect> {
    let by_person = answerer.is_some();
    if state.lifecycle != LifecycleState::Suspended || state.active_turn.is_some() {
        return Vec::new();
    }
    if state
        .suspended
        .as_ref()
        .is_some_and(|s| crate::dialog::check_resume(&s.interaction, &decision).is_err())
    {
        return Vec::new();
    }
    let Some(snapshot) = state.suspended.take() else {
        return Vec::new();
    };
    if snapshot.interaction.interaction_id != interaction_id {
        state.suspended = Some(snapshot);
        return Vec::new();
    }

    state.lifecycle = LifecycleState::Active;
    state.idle_since_ms = None;

    let ResumePoint::ToolBatch {
        batch_id, call_id, ..
    } = snapshot.resume_point.clone();

    state.next_batch_id = state.next_batch_id.max(batch_id.saturating_add(1));

    for steer in snapshot.pending_steers.iter().rev().cloned() {
        state.pending_steers.push_front(steer);
    }

    seed_tree_budget(state, &snapshot);
    let mut turn = TurnState::from_snapshot(&snapshot);
    turn.start_clock(now_ms);
    turn.earlier_receipts = std::mem::take(&mut state.suspended_receipts);
    let receipts = &turn.earlier_receipts;
    let mut resume_call: Option<ExecutableToolCall> = None;
    let mut edited: Option<ExecutableToolCall> = None;
    let mut answered: Option<HostEvent> = None;
    let plan_mode = state.permissions.effective_mode() == PermissionMode::Plan;

    if let TurnPhase::ExecutingTools { slots, .. } = &mut turn.phase {
        for slot in slots.iter_mut() {
            if slot.call_id() == call_id
                && let ToolCallSlot::AwaitingResume { call, .. } = slot.clone()
            {
                match decision.clone() {
                    ResumeDecision::Approve => {
                        let mut approved_call = call;
                        approved_call.approved = true;
                        approved_call.approved_by_person = by_person;
                        match resolve_call_policy(&state.template, &approved_call) {
                            Ok(resolved) => {
                                resume_call =
                                    Some(resolved.into_executable(&approved_call, plan_mode));
                                *slot = ToolCallSlot::Running(approved_call);
                            }
                            Err(msg) => *slot = bridge_error_slot(approved_call, msg),
                        }
                    }
                    ResumeDecision::Edit { new_args } => {
                        let mut edited_call = call;
                        edited_call.args = if state.template.is_bridge_call(&edited_call.tool_name)
                        {
                            json!({
                                "name": edited_call.args.get("name").cloned().unwrap_or(Value::Null),
                                "arguments": new_args,
                            })
                        } else {
                            new_args
                        };
                        edited_call.approved = true;
                        edited_call.approved_by_person = by_person;
                        edited_call.args_error = None;
                        edited_call.reviewed = false;
                        edited_call.reviewed_args = None;
                        match resolve_call_policy(&state.template, &edited_call) {
                            Ok(resolved) => {
                                edited = Some(resolved.into_executable(&edited_call, plan_mode));
                                *slot = ToolCallSlot::AwaitingResume {
                                    call: edited_call,
                                    interaction: snapshot.interaction.clone(),
                                };
                            }
                            Err(msg) => *slot = bridge_error_slot(edited_call, msg),
                        }
                    }
                    ResumeDecision::Answer { answers } => {
                        let content = crate::dialog::interaction_dialog(&snapshot.interaction)
                            .map(|d| d.answers_for_model(&answers))
                            .unwrap_or(Value::Null);
                        let result = ToolCallResult::new(
                            call.call_id.clone(),
                            call.tool_name.clone(),
                            content,
                            false,
                            TrustLevel::Trusted,
                            None,
                        )
                        .beside_receipt(receipts);
                        answered = Some(HostEvent::ToolSettled {
                            turn_id: snapshot.turn_id.clone(),
                            call_id: call.call_id.clone(),
                            tool_name: call.tool_name.clone(),
                            result: result.content.clone(),
                            is_error: false,
                        });
                        *slot = ToolCallSlot::Settled(result);
                    }
                    ResumeDecision::Reject { source, reason } => {
                        let denied =
                            ToolCallResult::error(&call, json!({ "denied": reason }), Some(source));
                        *slot = ToolCallSlot::Settled(denied.beside_receipt(receipts));
                    }
                }
            }
        }
    }

    if let Some(principal) = answerer.as_ref().and_then(|a| a.principal.clone()) {
        turn.answered_by = Some((call_id.clone(), principal));
    }
    state.active_turn = Some(turn);

    let answered_event = answerer.map(|answerer| HostEvent::InteractionAnswered {
        turn_id: snapshot.turn_id.clone(),
        interaction_id: interaction_id.clone(),
        approved: matches!(
            decision,
            ResumeDecision::Approve | ResumeDecision::Edit { .. }
        ),
        decision: decision.clone(),
        by: answerer.by,
        principal: answerer.principal,
        idempotency_key: answerer.idempotency_key,
    });
    let mut effects = vec![Effect::ClearSuspension {
        fence: state.fence,
        answered: answered_event,
    }];
    effects.extend(answered.map(Effect::EmitHostEvent));
    if let Some(exec_call) = resume_call {
        effects.push(Effect::EmitHostEvent(HostEvent::ToolStarted {
            turn_id: snapshot.turn_id.clone(),
            call_id: exec_call.call_id.clone(),
            tool_name: exec_call.tool_name.clone(),
            args: exec_call.args.clone(),
        }));
        effects.push(Effect::ExecuteToolBatch {
            batch_id,
            calls: vec![exec_call],
        });
    } else if let Some(call) = edited {
        effects.extend(review_edited_call(state, batch_id, call));
    } else {
        effects.extend(try_settle_tool_batch(state, batch_id));
    }
    effects
}

fn review_edited_call(
    state: &mut InstanceState,
    batch_id: u64,
    call: ExecutableToolCall,
) -> Vec<Effect> {
    let Some(turn) = state.active_turn.as_mut() else {
        return Vec::new();
    };
    let TurnPhase::ExecutingTools { slots, .. } = &turn.phase else {
        return Vec::new();
    };
    let slots = slots.clone();
    if !state.permissions.review_calls {
        return decide_edited_call(state, batch_id, slots, &call.call_id, None);
    }
    turn.activity_generation += 1;
    turn.phase = TurnPhase::ReviewingToolCalls { batch_id, slots };
    vec![Effect::ReviewToolCalls {
        batch_id,
        calls: vec![call],
    }]
}

fn decide_edited_call(
    state: &mut InstanceState,
    batch_id: u64,
    mut slots: Vec<ToolCallSlot>,
    call_id: &str,
    verdict: Option<HookVerdict>,
) -> Vec<Effect> {
    let Some(slot) = slots.iter_mut().find(|slot| slot.call_id() == call_id) else {
        return Vec::new();
    };
    let ToolCallSlot::AwaitingResume { call, interaction } = slot.clone() else {
        return Vec::new();
    };
    let turn_id = state.active_turn.as_ref().unwrap().turn_id.clone();
    let mut effects = Vec::new();
    let mut runs = None;
    *slot = match settle_edited_call(state, call, &interaction, verdict) {
        Ok((call, executable)) => {
            effects.push(Effect::EmitHostEvent(HostEvent::ToolStarted {
                turn_id,
                call_id: executable.call_id.clone(),
                tool_name: executable.tool_name.clone(),
                args: executable.args.clone(),
            }));
            runs = Some(executable);
            ToolCallSlot::Running(call)
        }
        Err(slot) => {
            if let ToolCallSlot::Settled(result) = &*slot {
                effects.push(Effect::EmitHostEvent(HostEvent::ToolSettled {
                    turn_id,
                    call_id: result.call_id.clone(),
                    tool_name: result.tool_name.clone(),
                    result: result.content.clone(),
                    is_error: true,
                }));
            }
            *slot
        }
    };
    if let Some(turn) = state.active_turn.as_mut() {
        turn.activity_generation += 1;
        turn.phase = TurnPhase::ExecutingTools { batch_id, slots };
    }
    match runs {
        Some(call) => effects.push(Effect::ExecuteToolBatch {
            batch_id,
            calls: vec![call],
        }),
        None => effects.extend(try_settle_tool_batch(state, batch_id)),
    }
    effects
}

fn settle_edited_call(
    state: &InstanceState,
    mut call: PendingToolCall,
    answered: &PendingInteraction,
    verdict: Option<HookVerdict>,
) -> Result<(PendingToolCall, ExecutableToolCall), Box<ToolCallSlot>> {
    let refuse = |call: &PendingToolCall, message: String| {
        Err(Box::new(ToolCallSlot::Settled(ToolCallResult::error(
            call,
            json!({ "error": message }),
            Some(DenialSource::Policy),
        ))))
    };
    let ask = |mut call: PendingToolCall, mut interaction: PendingInteraction| {
        call.approved = false;
        call.approved_by_person = false;
        interaction.interaction_id =
            follow_up_id(&interaction.interaction_id, &answered.interaction_id);
        Err(Box::new(ToolCallSlot::AwaitingResume { call, interaction }))
    };
    if let Some(verdict) = verdict {
        call.reviewed = true;
        match verdict {
            HookVerdict::Allow => {}
            HookVerdict::EditArgs { args } => {
                let approved_args = resolve_call_policy(&state.template, &call).map(|r| r.args);
                if approved_args.as_ref() != Ok(&args) {
                    call.approved = false;
                    call.approved_by_person = false;
                }
                call.reviewed_args = Some(args);
            }
            HookVerdict::Deny { reason } => return refuse(&call, reason),
            HookVerdict::Suspend { interaction } => return ask(call, interaction),
        }
    }
    let resolved = match resolve_call_policy(&state.template, &call) {
        Ok(resolved) => resolved,
        Err(msg) => return Err(Box::new(bridge_error_slot(call, msg))),
    };
    let known = state.template.tool(&resolved.name).is_some()
        || state.permissions.tools.contains_key(&resolved.name);
    let decision = decide(
        &state.permissions,
        &resolved.name,
        &resolved.args,
        known && resolved.concurrency.is_mutating(),
        call.approved,
    );
    match &decision {
        Decision::Deny(rule) => return refuse(&call, Decision::denial_message(rule)),
        Decision::DenySave { path, rule } => {
            return refuse(&call, Decision::save_denial_message(path, rule));
        }
        Decision::PlanRefused => return refuse(&call, PLAN_MODE_REFUSAL.into()),
        _ => {}
    }
    if state.permissions.egress.contains(&resolved.name) {
        let sources = carried_sources(&state.permissions.secrets, &resolved.args).join(" and ");
        let named = answered
            .payload
            .get("secret_source")
            .and_then(Value::as_str);
        if !sources.is_empty() && !(call.approved && named == Some(sources.as_str())) {
            let interaction =
                secret_interaction(&call.call_id, &resolved.name, &resolved.args, &sources);
            return ask(call, interaction);
        }
    }
    match decision {
        Decision::Run => {}
        Decision::RunApproved => call.approved = true,
        Decision::AskSave(path) => {
            let interaction =
                save_interaction(&call.call_id, &resolved.name, &resolved.args, &path);
            return ask(call, interaction);
        }
        _ => {
            let interaction = ask_interaction(&call.call_id, &resolved.name, &resolved.args);
            return ask(call, interaction);
        }
    }
    let plan_mode = state.permissions.effective_mode() == PermissionMode::Plan;
    let executable = resolved.into_executable(&call, plan_mode);
    Ok((call, executable))
}

fn follow_up_id(id: &str, answered: &str) -> String {
    let nth = answered
        .rsplit('_')
        .next()
        .and_then(|n| n.parse::<u32>().ok())
        .filter(|n| *n < u32::MAX)
        .unwrap_or(1);
    format!("{id}_{}", nth + 1)
}

fn carried_sources(secrets: &BTreeMap<String, String>, args: &Value) -> Vec<String> {
    let mut unseen = secrets.clone();
    let mut sources = Vec::new();
    while let Some(source) = carried_secret(&unseen, args).map(str::to_string) {
        unseen.retain(|_, other| *other != source);
        sources.push(source);
    }
    sources
}

fn handle_port_gate_result(
    state: &mut InstanceState,
    event_turn_id: String,
    event_generation: u64,
    verdict: GateVerdict,
) -> Vec<Effect> {
    let (draft, draft_text, reasoning_blocks) = match state.active_turn.as_ref() {
        Some(t) if t.turn_id == event_turn_id && t.activity_generation == event_generation => {
            match &t.phase {
                TurnPhase::CheckingPortGate {
                    draft_output,
                    draft_text,
                    reasoning_blocks,
                } => (
                    draft_output.clone(),
                    draft_text.clone(),
                    reasoning_blocks.clone(),
                ),
                _ => return Vec::new(),
            }
        }
        _ => return Vec::new(),
    };

    let (turn_id, port_id, max_retries, stream_mode, stream_gen) = {
        let turn = state.active_turn.as_ref().unwrap();
        let port = state.template.port(&turn.port_id);
        (
            turn.turn_id.clone(),
            turn.port_id.clone(),
            port.map(|p| p.max_gate_retries).unwrap_or(0),
            port.map(|p| p.stream_mode)
                .unwrap_or(StreamMode::BufferedGated),
            turn.stream_gen,
        )
    };

    match verdict {
        GateVerdict::Pass { normalized_output } => {
            let (verified, text) = match normalized_output {
                Some(normalized) => (normalized, None),
                None => (draft, draft_text),
            };
            commit_verified_output(state, turn_id, verified, text, reasoning_blocks)
        }
        GateVerdict::Fail {
            diagnostics,
            retryable,
        } => {
            let (should_retry, next_attempt) = {
                let turn = state.active_turn.as_mut().unwrap();
                turn.activity_generation += 1;
                if retryable && turn.gate_retries < max_retries {
                    turn.gate_retries += 1;
                    turn.stream_gen += 1;
                    (true, turn.gate_retries)
                } else {
                    (false, turn.gate_retries)
                }
            };

            if should_retry {
                let mut effects = Vec::new();
                if stream_mode == StreamMode::LiveWithRollback {
                    effects.push(Effect::EmitHostEvent(HostEvent::StreamReset {
                        turn_id: turn_id.clone(),
                        stream_gen,
                        reason: format!("Port '{port_id}' VerifierGate retry #{next_attempt}"),
                    }));
                }
                effects.push(Effect::EmitHostEvent(HostEvent::GateRetrying {
                    turn_id: turn_id.clone(),
                    attempt: next_attempt,
                    diagnostics: diagnostics.clone(),
                }));
                let draft_text = draft_text.unwrap_or_else(|| output_text(&draft));
                let draft_entry = state.frame.push(
                    turn_id.clone(),
                    FrameEntryKind::AssistantText {
                        text: draft_text,
                        reasoning_blocks,
                    },
                    EntryMetadata {
                        is_gate_feedback: true,
                        ..Default::default()
                    },
                );
                state.history_version += 1;
                let feedback = state.frame.push(
                    turn_id,
                    FrameEntryKind::SystemNotice {
                        text: format!(
                            "Your answer on port '{port_id}' failed the application's check: {diagnostics}. Fix the issues and answer again."
                        ),
                    },
                    EntryMetadata {
                        is_gate_feedback: true,
                        ..Default::default()
                    },
                );
                state.history_version += 1;
                effects.push(Effect::PersistFrameAppend {
                    fence: state.fence,
                    entries: vec![draft_entry, feedback],
                });
                if let Some(turn) = state.active_turn.as_mut() {
                    turn.phase = TurnPhase::Preparing;
                }
                effects.extend(advance_from_preparing(state));
                effects
            } else {
                let usage = state.active_turn.as_ref().unwrap().usage;
                let outcome = TurnOutcome::GateFailed {
                    last_draft: draft,
                    diagnostics,
                    usage,
                };
                if let Some(turn) = state.active_turn.as_mut() {
                    turn.phase = TurnPhase::CommittingTurn {
                        outcome: outcome.clone(),
                    };
                }
                vec![Effect::CommitTurn {
                    fence: state.fence,
                    turn_id,
                    outcome,
                    profile_patches: Vec::new(),
                }]
            }
        }
    }
}

fn output_text(output: &Value) -> String {
    match output {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn commit_verified_output(
    state: &mut InstanceState,
    turn_id: String,
    output: Value,
    text: Option<String>,
    reasoning_blocks: Vec<crate::types::ReasoningBlock>,
) -> Vec<Effect> {
    let text = text.unwrap_or_else(|| output_text(&output));
    let entry = state.frame.push(
        turn_id.clone(),
        FrameEntryKind::AssistantText {
            text,
            reasoning_blocks,
        },
        EntryMetadata {
            timestamp_ms: state.active_turn.as_ref().map(|turn| turn.clock_ms),
            ..Default::default()
        },
    );
    state.history_version += 1;

    let (usage, patches) = {
        let turn = state.active_turn.as_mut().unwrap();
        (turn.usage, std::mem::take(&mut turn.profile_patches))
    };

    let mut applied_patches = Vec::new();
    let mut extra_entries = vec![entry];
    for patch in patches {
        if state
            .core_profile
            .apply_patch(&state.template.core_profile_schema, &patch)
            .is_ok()
        {
            extra_entries.push(state.frame.push(
                turn_id.clone(),
                FrameEntryKind::ProfilePatchNotice {
                    patch: patch.clone(),
                },
                EntryMetadata::default(),
            ));
            applied_patches.push(patch);
        }
    }

    let outcome = TurnOutcome::Completed { output, usage };
    if let Some(turn) = state.active_turn.as_mut() {
        turn.phase = TurnPhase::CommittingTurn {
            outcome: outcome.clone(),
        };
    }

    vec![
        Effect::PersistFrameAppend {
            fence: state.fence,
            entries: extra_entries,
        },
        Effect::CommitTurn {
            fence: state.fence,
            turn_id,
            outcome,
            profile_patches: applied_patches,
        },
    ]
}

fn bump_truncation_retry(state: &mut InstanceState) -> (String, u8) {
    let turn = state.active_turn.as_mut().unwrap();
    turn.truncation_retries += 1;
    (turn.turn_id.clone(), turn.truncation_retries)
}

fn retry_after_length_notice(state: &mut InstanceState, entries: Vec<FrameEntry>) -> Vec<Effect> {
    let mut effects = vec![Effect::PersistFrameAppend {
        fence: state.fence,
        entries,
    }];
    if let Some(turn) = state.active_turn.as_mut() {
        turn.phase = TurnPhase::Preparing;
    }
    effects.extend(advance_from_preparing(state));
    effects
}

fn schedule_model_retry(
    state: &mut InstanceState,
    base_backoff_ms: u64,
    retry_after_ms: Option<u64>,
    now_ms: u64,
    reason: &str,
) -> Option<Vec<Effect>> {
    let max = state.template.budget_policy.max_model_retries;
    let turn = state.active_turn.as_mut().unwrap();
    if turn.model_retries >= max {
        return None;
    }
    turn.model_retries += 1;
    turn.step_index = turn.step_index.saturating_sub(1);
    state.tree_budget.refund();
    turn.activity_generation += 1;
    let exp_backoff = base_backoff_ms
        .saturating_mul(1u64 << turn.model_retries.min(20))
        .min(MAX_BACKOFF_MS);
    let backoff = retry_after_ms.unwrap_or(exp_backoff);
    let retry_at_ms = now_ms.saturating_add(backoff);
    turn.phase = TurnPhase::BackoffWait { retry_at_ms };
    Some(vec![Effect::ScheduleBackoff {
        turn_id: turn.turn_id.clone(),
        generation: turn.activity_generation,
        retry_at_ms,
        reason: reason.to_string(),
    }])
}

fn model_retry_exhausted(state: &mut InstanceState, detail: impl Into<String>) -> Vec<Effect> {
    if let Some(effects) = try_failover_to_fallback(state) {
        return effects;
    }
    fail_active_turn(state, FailureCode::ModelFatal, detail)
}

fn handle_model_usage_interrupted(
    state: &mut InstanceState,
    request_id: u64,
    usage: TokenUsage,
) -> Vec<Effect> {
    if let Some(turn) = state.active_turn.as_mut()
        && matches!(
            turn.phase,
            TurnPhase::CallingModel { request_id: active_id, .. } if active_id == request_id
        )
    {
        turn.usage.accumulate(&usage);
    }
    Vec::new()
}

fn handle_model_failed(
    state: &mut InstanceState,
    request_id: u64,
    error: ModelError,
    now_ms: u64,
) -> Vec<Effect> {
    let valid = matches!(
        state.active_turn.as_ref().map(|t| &t.phase),
        Some(TurnPhase::CallingModel {
            request_id: active_id,
            ..
        }) if *active_id == request_id
    );
    if !valid {
        return Vec::new();
    }

    match error {
        ModelError::TransientRateLimit { retry_after_ms } => {
            if let Some(effects) = schedule_model_retry(
                state,
                1_000,
                retry_after_ms,
                now_ms,
                "the provider's rate limit was reached",
            ) {
                return effects;
            }
            model_retry_exhausted(state, "rate limit retries exhausted")
        }
        ModelError::Overloaded { retry_after_ms } => {
            if let Some(effects) = schedule_model_retry(
                state,
                2_000,
                retry_after_ms,
                now_ms,
                "the provider is overloaded",
            ) {
                return effects;
            }
            model_retry_exhausted(state, "provider overloaded; retries exhausted")
        }
        ModelError::TransientNetwork { detail } => {
            if let Some(effects) = schedule_model_retry(state, 500, None, now_ms, &detail) {
                return effects;
            }
            model_retry_exhausted(state, detail)
        }
        ModelError::RunawayRepetition { detail } => {
            let (turn_id, stream_gen) = {
                let t = state.active_turn.as_ref().unwrap();
                (t.turn_id.clone(), t.stream_gen)
            };
            let tomb = state.frame.push(
                turn_id.clone(),
                FrameEntryKind::SystemNotice {
                    text: "Your previous reply was stopped because it kept repeating itself, and the turn ended there. Don't repeat it: answer the next message afresh.".to_string(),
                },
                EntryMetadata {
                    interrupted: true,
                    ..Default::default()
                },
            );
            state.history_version += 1;
            let mut effects = vec![
                Effect::EmitHostEvent(HostEvent::StreamReset {
                    turn_id,
                    stream_gen,
                    reason: "Runaway repetition detected".to_string(),
                }),
                Effect::PersistFrameAppend {
                    fence: state.fence,
                    entries: vec![tomb],
                },
            ];
            effects.extend(fail_active_turn(
                state,
                FailureCode::GuardrailHalted,
                detail,
            ));
            effects
        }
        ModelError::ContextOverflow { detail } => {
            if state
                .background_compaction
                .as_ref()
                .is_some_and(|bg| bg.summary.is_some())
            {
                let mut effects = apply_background_summary(state);
                if let Some(turn) = state.active_turn.as_mut() {
                    turn.activity_generation += 1;
                    turn.phase = TurnPhase::Preparing;
                }
                effects.extend(advance_from_preparing(state));
                return effects;
            }
            let budget = &state.template.budget_policy;
            let (port_id, already_overflow_pruned, already_overflow_compacted, using_fallback) =
                state
                    .active_turn
                    .as_ref()
                    .map(|t| {
                        (
                            t.port_id.clone(),
                            t.overflow_pruned_this_turn,
                            t.overflow_compacted_this_turn,
                            t.using_fallback,
                        )
                    })
                    .unwrap_or_else(|| (String::new(), true, true, false));
            if budget.compaction_enabled {
                let estimated_before = estimate_current_tokens(state, &port_id);
                let window = state.context_window_for(using_fallback);
                let threshold = budget.effective_compaction_threshold(window);
                let keep_recent = budget.keep_recent_tokens(window);
                let cut = if already_overflow_compacted {
                    None
                } else {
                    select_compaction_cut(&state.frame, state.checkpoint_seq, keep_recent)
                };
                let may_prune = if state.template.reads_artifacts() {
                    !already_overflow_compacted
                } else {
                    already_overflow_compacted || cut_tokens(cut.as_ref()) < estimated_before / 4
                };
                if may_prune
                    && !already_overflow_pruned
                    && let Some(candidates) = select_mechanical_pruning(
                        &state.frame,
                        state.checkpoint_seq,
                        keep_recent,
                        estimated_before,
                        threshold,
                        true,
                    )
                {
                    let mut effects = Vec::new();
                    if state.background_compaction.take().is_some() {
                        effects.push(Effect::CancelBackgroundCompaction);
                    }
                    effects.extend(begin_pruning(
                        state,
                        CompactionReason::Overflow,
                        candidates,
                        estimated_before,
                    ));
                    return effects;
                }
                if let Some((cut_seq, slice)) = cut {
                    let mut effects = Vec::new();
                    if state.background_compaction.take().is_some() {
                        effects.push(Effect::CancelBackgroundCompaction);
                    }
                    effects.extend(begin_compaction(
                        state,
                        CompactionReason::Overflow,
                        &port_id,
                        cut_seq,
                        slice,
                        estimated_before,
                    ));
                    return effects;
                }
            }
            fail_active_turn(state, FailureCode::ModelFatal, detail)
        }
        ModelError::ContentFiltered { detail } => {
            if let Some(effects) = try_failover_to_fallback(state) {
                return effects;
            }
            fail_active_turn(state, FailureCode::ContentFiltered, detail)
        }
        ModelError::InvalidRequest { detail } | ModelError::Auth { detail } => {
            fail_active_turn(state, FailureCode::ModelFatal, detail)
        }
    }
}

fn try_failover_to_fallback(state: &mut InstanceState) -> Option<Vec<Effect>> {
    let has_fallback = state.template.model_policy.fallback.is_some();
    let can_failover = state
        .active_turn
        .as_ref()
        .map(|t| !t.using_fallback && has_fallback)
        .unwrap_or(false);
    if !can_failover {
        return None;
    }
    state.frame.invalidate_usage_anchor();
    if let Some(turn) = state.active_turn.as_mut() {
        turn.using_fallback = true;
        turn.model_retries = 0;
        turn.activity_generation += 1;
        turn.phase = TurnPhase::Preparing;
    }
    Some(advance_from_preparing(state))
}

fn append_context_edits(
    state: &mut InstanceState,
    turn_id: &str,
    edits: Vec<ContextEditReplacement>,
    thinking_floor_seq: u64,
) -> Option<Effect> {
    if edits.is_empty() {
        return None;
    }
    let mut entries = Vec::with_capacity(edits.len());
    for edit in edits {
        entries.push(state.frame.push(
            turn_id,
            FrameEntryKind::ContextEdit {
                target_seq: edit.target_seq,
                replacement: Some(edit.replacement),
            },
            EntryMetadata::default(),
        ));
        state.history_version += 1;
    }
    state.thinking_floor_seq = state.thinking_floor_seq.max(thinking_floor_seq);
    state.frame.invalidate_usage_anchor();
    Some(Effect::PersistFrameAppend {
        fence: state.fence,
        entries,
    })
}

fn finish_pruning_between_turns(
    state: &mut InstanceState,
    edits: Vec<ContextEditReplacement>,
    thinking_floor_seq: u64,
) -> Vec<Effect> {
    let Some(pruning) = state.pruning_between_turns.take() else {
        return Vec::new();
    };
    let Some(turn_id) = epoch_turn_id(state) else {
        return Vec::new();
    };
    let Some(append) = append_context_edits(state, &turn_id, edits, thinking_floor_seq) else {
        return Vec::new();
    };
    if estimate_current_tokens(state, &pruning.port_id) < pruning.estimated_before {
        state.background_compaction_stalled = false;
    }
    vec![append, persist_checkpoint_effect(state)]
}

fn handle_context_pruned(
    state: &mut InstanceState,
    edits: Vec<ContextEditReplacement>,
    thinking_floor_seq: u64,
) -> Vec<Effect> {
    if state.active_turn.is_none() {
        return finish_pruning_between_turns(state, edits, thinking_floor_seq);
    }
    let (turn_id, port_id, reason, estimated_before, using_fallback) =
        match state.active_turn.as_ref() {
            Some(t) => match t.phase {
                TurnPhase::Pruning {
                    reason,
                    estimated_before,
                    ..
                } => (
                    t.turn_id.clone(),
                    t.port_id.clone(),
                    reason,
                    estimated_before,
                    t.using_fallback,
                ),
                _ => return Vec::new(),
            },
            None => return Vec::new(),
        };

    let mut effects: Vec<Effect> = append_context_edits(state, &turn_id, edits, thinking_floor_seq)
        .into_iter()
        .collect();

    let estimated_after = estimate_current_tokens(state, &port_id);
    let shrank = estimated_after < estimated_before;
    if shrank {
        state.background_compaction_stalled = false;
    }

    if !shrank
        && let Some((cut_seq, slice)) = select_compaction_cut(
            &state.frame,
            state.checkpoint_seq,
            state
                .template
                .budget_policy
                .keep_recent_tokens(state.context_window_for(using_fallback)),
        )
    {
        effects.extend(begin_compaction(
            state,
            reason,
            &port_id,
            cut_seq,
            slice,
            estimated_before,
        ));
        return effects;
    }

    count_compaction_pass(state, estimated_after);
    if let Some(turn) = state.active_turn.as_mut() {
        if !shrank {
            turn.compaction_stalled = true;
        }
        turn.activity_generation += 1;
        turn.phase = TurnPhase::Preparing;
    }
    effects.extend(advance_from_preparing(state));
    effects
}

fn count_compaction_pass(state: &mut InstanceState, estimated_after: u32) {
    let using_fallback = state.active_turn.as_ref().is_some_and(|t| t.using_fallback);
    let threshold = state
        .template
        .budget_policy
        .effective_compaction_threshold(state.context_window_for(using_fallback));
    if let Some(turn) = state.active_turn.as_mut() {
        turn.compactions_over_threshold = if estimated_after > threshold {
            turn.compactions_over_threshold.saturating_add(1)
        } else {
            0
        };
    }
}

fn handle_context_pruning_failed(state: &mut InstanceState, detail: String) -> Vec<Effect> {
    if state.active_turn.is_none() {
        return match state.pruning_between_turns.take() {
            Some(pruning) if pruning.reason == CompactionReason::Manual => {
                summarize_on_request(state, &pruning.port_id, pruning.use_fallback, None)
            }
            Some(_) => {
                state.background_compaction_stalled = true;
                Vec::new()
            }
            None => Vec::new(),
        };
    }
    let (port_id, reason, estimated_before, using_fallback) = match state.active_turn.as_ref() {
        Some(t) => match t.phase {
            TurnPhase::Pruning {
                reason,
                estimated_before,
                ..
            } => (
                t.port_id.clone(),
                reason,
                estimated_before,
                t.using_fallback,
            ),
            _ => return Vec::new(),
        },
        None => return Vec::new(),
    };

    if let Some((cut_seq, slice)) = select_compaction_cut(
        &state.frame,
        state.checkpoint_seq,
        state
            .template
            .budget_policy
            .keep_recent_tokens(state.context_window_for(using_fallback)),
    ) {
        return begin_compaction(state, reason, &port_id, cut_seq, slice, estimated_before);
    }

    if reason == CompactionReason::Threshold {
        if let Some(turn) = state.active_turn.as_mut() {
            turn.compaction_stalled = true;
            turn.activity_generation += 1;
            turn.phase = TurnPhase::Preparing;
        }
        return advance_from_preparing(state);
    }

    fail_active_turn(
        state,
        FailureCode::ModelFatal,
        format!("context pruning failed: {detail}"),
    )
}

fn handle_compaction_completed(
    state: &mut InstanceState,
    summary: String,
    new_checkpoint_seq: u64,
    from_background: bool,
    epoch: Option<EpochFacts>,
) -> Vec<Effect> {
    let (port_id, reason, estimated_before, thinking_floor_seq) = match state.active_turn.as_ref() {
        Some(t) => match t.phase {
            TurnPhase::Compacting {
                reason,
                new_checkpoint_seq: expected,
                estimated_before,
                thinking_floor_seq,
                ..
            } if expected == new_checkpoint_seq
                && is_background_reason(reason) == from_background =>
            {
                (
                    t.port_id.clone(),
                    reason,
                    estimated_before,
                    thinking_floor_seq,
                )
            }
            _ => return Vec::new(),
        },
        None => return Vec::new(),
    };

    let carried = apply_compaction(
        state,
        summary,
        new_checkpoint_seq,
        thinking_floor_seq,
        epoch,
    );
    let mut effects: Vec<Effect> = persist_carried(state, carried).into_iter().collect();
    if from_background {
        effects.push(persist_checkpoint_effect(state));
    }

    let estimated_after = estimate_current_tokens(state, &port_id);
    let shrank = estimated_before == 0 || estimated_after < estimated_before;
    if shrank {
        state.background_compaction_stalled = false;
    }
    count_compaction_pass(state, estimated_after);
    if let Some(turn) = state.active_turn.as_mut() {
        if reason == CompactionReason::Overflow {
            turn.overflow_compacted_this_turn = true;
        }
        if !shrank {
            turn.compaction_stalled = true;
        }
        turn.activity_generation += 1;
        turn.phase = TurnPhase::Preparing;
    }
    effects.extend(advance_from_preparing(state));
    effects
}

fn handle_compaction_failed(
    state: &mut InstanceState,
    detail: String,
    from_background: bool,
) -> Vec<Effect> {
    let (reason, estimated_before, using_fallback) = match state.active_turn.as_ref() {
        Some(TurnState {
            phase:
                TurnPhase::Compacting {
                    reason,
                    estimated_before,
                    ..
                },
            using_fallback,
            ..
        }) if is_background_reason(*reason) == from_background => {
            (*reason, *estimated_before, *using_fallback)
        }
        _ => return Vec::new(),
    };

    if matches!(
        reason,
        CompactionReason::Threshold
            | CompactionReason::Background
            | CompactionReason::Idle
            | CompactionReason::Manual
    ) {
        let hard_window = state
            .template
            .budget_policy
            .effective_context_window(state.context_window_for(using_fallback));
        if estimated_before < hard_window {
            if let Some(turn) = state.active_turn.as_mut() {
                turn.compaction_stalled = true;
                turn.activity_generation += 1;
                turn.phase = TurnPhase::Preparing;
            }
            return advance_from_preparing(state);
        }
    }

    fail_active_turn(
        state,
        FailureCode::ModelFatal,
        format!("context compaction failed: {detail}"),
    )
}

fn handle_backoff_elapsed(
    state: &mut InstanceState,
    event_turn_id: String,
    event_generation: u64,
) -> Vec<Effect> {
    let valid = matches!(
        state.active_turn.as_ref(),
        Some(t)
            if t.turn_id == event_turn_id
                && t.activity_generation == event_generation
                && matches!(t.phase, TurnPhase::BackoffWait { .. })
    );
    if !valid {
        return Vec::new();
    }
    if let Some(turn) = state.active_turn.as_mut() {
        turn.phase = TurnPhase::Preparing;
    }
    advance_from_preparing(state)
}

fn seed_tree_budget(state: &InstanceState, snapshot: &SuspendedSnapshot) {
    let spent = snapshot.tree_spent_microdollars;
    state.tree_budget.seed_spent(spent);
    state
        .tree_budget
        .seed_cost(snapshot.cost.unwrap_or(TurnCost {
            total_microdollars: spent,
            ..TurnCost::default()
        }));
}

fn cancel_suspended_turn(state: &mut InstanceState, detail: impl Into<String>) -> Vec<Effect> {
    let Some(snapshot) = state.suspended.take() else {
        return Vec::new();
    };
    state.lifecycle = LifecycleState::Active;
    state.idle_since_ms = None;

    let turn_id = snapshot.turn_id.clone();
    seed_tree_budget(state, &snapshot);
    state.active_turn = Some(TurnState::from_snapshot(&snapshot));
    state.pending_steers = snapshot.pending_steers.into_iter().collect();

    let mut effects = Vec::new();
    let waited = take_waiting_calls(state);
    let entries = persist_cancelled_slots(state, &turn_id, snapshot.batch_slots, Some(&waited));
    if !entries.is_empty() {
        effects.push(Effect::PersistFrameAppend {
            fence: state.fence,
            entries,
        });
    }
    effects.push(Effect::ClearSuspension {
        fence: state.fence,
        answered: None,
    });
    effects.extend(fail_active_turn(state, FailureCode::Cancelled, detail));
    effects
}

fn take_waiting_calls(state: &mut InstanceState) -> StoppedCalls {
    StoppedCalls {
        receipts: std::mem::take(&mut state.suspended_receipts),
        started: Vec::new(),
    }
}

fn persist_cancelled_slots(
    state: &mut InstanceState,
    turn_id: &str,
    slots: Vec<ToolCallSlot>,
    stopped: Option<&StoppedCalls>,
) -> Vec<FrameEntry> {
    let mut entries = Vec::with_capacity(slots.len());
    for slot in slots {
        let (call, running) = match slot {
            ToolCallSlot::Settled(result) => {
                entries.push(push_tool_result(state, turn_id, result, true));
                continue;
            }
            ToolCallSlot::Running(call) => (call, true),
            ToolCallSlot::AwaitingResume { call, .. } => (call, false),
        };
        let result = stopped_call_result(
            &call,
            running,
            stopped,
            CANCELLED_BY_USER_REASON,
            DenialSource::User,
        );
        entries.push(push_tool_result(state, turn_id, result, true));
    }
    entries
}

fn handle_cancel(state: &mut InstanceState, reason: CancelReason) -> Vec<Effect> {
    if matches!(reason, CancelReason::DaemonHandoff) {
        let mut effects = Vec::new();
        if let Some(turn) = state.active_turn.as_ref() {
            match &turn.phase {
                TurnPhase::CallingModel { request_id, .. } => {
                    effects.push(Effect::CancelModelStream {
                        request_id: *request_id,
                    });
                }
                TurnPhase::ExecutingTools { batch_id, .. } => {
                    effects.push(Effect::CancelToolBatch {
                        batch_id: *batch_id,
                    });
                }
                _ => {}
            }
        }
        state.active_turn = None;
        state.pending_steers.clear();
        effects.push(Effect::EvictToHibernation);
        return effects;
    }

    let Some(turn) = state.active_turn.as_ref() else {
        if state.lifecycle == LifecycleState::Suspended
            && matches!(reason, CancelReason::UserStop { .. })
        {
            return cancel_suspended_turn(state, format!("turn cancelled: {reason:?}"));
        }
        return Vec::new();
    };

    let turn_id = turn.turn_id.clone();
    let mut effects = Vec::new();

    match turn.phase.clone() {
        TurnPhase::CallingModel {
            request_id,
            streamed_visible_text,
            ..
        } => {
            effects.push(Effect::CancelModelStream { request_id });
            if !streamed_visible_text.is_empty() {
                let partial_entry = state.frame.push(
                    turn_id,
                    FrameEntryKind::AssistantText {
                        text: streamed_visible_text,
                        reasoning_blocks: Vec::new(),
                    },
                    EntryMetadata {
                        interrupted: true,
                        ..Default::default()
                    },
                );
                state.history_version += 1;
                effects.push(Effect::PersistFrameAppend {
                    fence: state.fence,
                    entries: vec![partial_entry],
                });
            }
        }
        TurnPhase::PersistingToolCalls { calls, .. } => {
            let mut entries = Vec::with_capacity(calls.len());
            for c in calls {
                let aborted =
                    ToolCallResult::aborted(&c, CANCELLED_BY_USER_REASON, DenialSource::User);
                entries.push(push_tool_result(state, &turn_id, aborted, true));
            }
            if !entries.is_empty() {
                effects.push(Effect::PersistFrameAppend {
                    fence: state.fence,
                    entries,
                });
            }
        }
        TurnPhase::ReviewingToolCalls { slots, .. } => {
            let none_started = StoppedCalls::default();
            let entries = persist_cancelled_slots(state, &turn_id, slots, Some(&none_started));
            if !entries.is_empty() {
                effects.push(Effect::PersistFrameAppend {
                    fence: state.fence,
                    entries,
                });
            }
        }
        TurnPhase::ExecutingTools { batch_id, slots } => {
            effects.push(Effect::CancelToolBatch { batch_id });
            let stopped = state
                .active_turn
                .as_mut()
                .and_then(|turn| turn.stopped.take());
            let entries = persist_cancelled_slots(state, &turn_id, slots, stopped.as_ref());
            if !entries.is_empty() {
                effects.push(Effect::PersistFrameAppend {
                    fence: state.fence,
                    entries,
                });
            }
        }
        TurnPhase::PersistingSuspension { snapshot } => {
            state.suspended = None;
            let waited = take_waiting_calls(state);
            let entries =
                persist_cancelled_slots(state, &turn_id, snapshot.batch_slots, Some(&waited));
            if !entries.is_empty() {
                effects.push(Effect::PersistFrameAppend {
                    fence: state.fence,
                    entries,
                });
            }
            effects.push(Effect::ClearSuspension {
                fence: state.fence,
                answered: None,
            });
        }
        _ => {}
    }

    effects.extend(fail_active_turn(
        state,
        FailureCode::Cancelled,
        format!("turn cancelled: {reason:?}"),
    ));
    effects
}

fn handle_turn_committed(
    state: &mut InstanceState,
    turn_id: String,
    cost: TurnCost,
    now_ms: u64,
) -> Vec<Effect> {
    let (outcome, using_fallback, port_id) = match state.active_turn.as_ref() {
        Some(t) if t.turn_id == turn_id => match &t.phase {
            TurnPhase::CommittingTurn { outcome } => {
                (outcome.clone(), t.using_fallback, t.port_id.clone())
            }
            _ => return Vec::new(),
        },
        _ => return Vec::new(),
    };

    if using_fallback {
        state.frame.invalidate_usage_anchor();
    }
    state.active_turn = None;
    let mut effects = Vec::new();
    let unread = drain_steers_into_frame(state, &turn_id);
    if !unread.is_empty() {
        effects.push(Effect::PersistFrameAppend {
            fence: state.fence,
            entries: unread,
        });
    }
    state.idle_since_ms = Some(now_ms);
    state.reset_turn_budget();
    let completed = matches!(outcome, TurnOutcome::Completed { .. });
    effects.push(Effect::EmitHostEvent(HostEvent::TurnFinished {
        turn_id,
        outcome,
        cost: Some(cost),
    }));
    if state
        .background_compaction
        .as_ref()
        .is_some_and(|bg| bg.summary.is_some())
    {
        effects.extend(apply_background_summary(state));
        return effects;
    }
    if !completed {
        return effects;
    }
    let background = start_background_compaction(state, &port_id, using_fallback);
    if !background.is_empty() {
        effects.extend(background);
        return effects;
    }
    if idle_compaction_cut(state, &port_id, using_fallback).is_some() {
        effects.push(Effect::ArmIdleCompaction {
            fence: state.fence,
            port_id,
            use_fallback: using_fallback,
        });
    }
    effects
}

fn handle_idle_timer(state: &mut InstanceState, now_ms: u64) -> Vec<Effect> {
    if state.active_turn.is_some()
        || !matches!(
            state.lifecycle,
            LifecycleState::Active | LifecycleState::Suspended
        )
    {
        return Vec::new();
    }
    if state.background_compaction.is_some() {
        return Vec::new();
    }
    if let Some(idle_since) = state.idle_since_ms
        && now_ms.saturating_sub(idle_since) >= state.template.budget_policy.idle_evict_ms
    {
        return vec![Effect::EvictToHibernation];
    }
    Vec::new()
}

fn fail_active_turn(
    state: &mut InstanceState,
    code: FailureCode,
    detail: impl Into<String>,
) -> Vec<Effect> {
    let Some(turn) = state.active_turn.as_mut() else {
        return Vec::new();
    };
    let turn_id = turn.turn_id.clone();
    let outcome = TurnOutcome::Failed {
        code,
        detail: detail.into(),
        usage: turn.usage,
    };
    turn.phase = TurnPhase::CommittingTurn {
        outcome: outcome.clone(),
    };
    vec![Effect::CommitTurn {
        fence: state.fence,
        turn_id,
        outcome,
        profile_patches: Vec::new(),
    }]
}

struct ResolvedCallPolicy {
    name: String,
    args: Value,
    concurrency: ConcurrencyClass,
    trust: TrustLevel,
}

impl ResolvedCallPolicy {
    fn into_executable(self, call: &PendingToolCall, plan_mode: bool) -> ExecutableToolCall {
        ExecutableToolCall {
            plan_mode,
            call_id: call.call_id.clone(),
            tool_name: self.name,
            args: self.args,
            concurrency: self.concurrency,
            trust: self.trust,
            approved: call.approved,
            approved_by_person: call.approved_by_person,
            reviewed: call.reviewed,
        }
    }
}

fn resolve_call_policy(
    template: &TemplateSpec,
    call: &PendingToolCall,
) -> Result<ResolvedCallPolicy, String> {
    let resolved = template.resolve_tool_call(&call.tool_name, &call.args)?;
    let (concurrency, trust) = resolved
        .spec
        .map(|t| (t.concurrency.clone(), t.trust))
        .unwrap_or((ConcurrencyClass::Exclusive, TrustLevel::Trusted));
    let (name, args) = resolved.into_owned();
    let args = call.reviewed_args.clone().unwrap_or(args);
    Ok(ResolvedCallPolicy {
        name,
        args,
        concurrency,
        trust,
    })
}

fn bridge_error_slot(call: PendingToolCall, msg: String) -> ToolCallSlot {
    ToolCallSlot::Settled(ToolCallResult::error(&call, json!({ "error": msg }), None))
}
