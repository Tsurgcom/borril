use crate::events::{Effect, HostEvent};
use crate::frame::{EntryMetadata, FrameEntry, FrameEntryKind};
use crate::state::{InstanceState, LifecycleState};
use crate::types::{CompactionReason, CoreProfile, Envelope, ProfilePatch};
use serde::{Deserialize, Serialize};
use std::fmt;

/// Why an undo, redo or edit was refused. Nothing was changed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HeadMoveRefusal {
    Busy,
    Suspended,
    PendingSteers,
    Compacting,
    QueuedMessages { count: u32 },
    ChildInstance,
    NotEnoughTurns { requested: u32, available: u32 },
    Compacted { turn_id: String },
    NothingToRedo,
    UnknownTurn { turn_id: String },
    UnknownPort { port_id: String },
    DuplicateTurn { turn_id: String },
}

impl fmt::Display for HeadMoveRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy => f.write_str("a turn is running"),
            Self::Suspended => f.write_str("a turn is waiting for the host"),
            Self::PendingSteers => f.write_str("steering messages are waiting for the next turn"),
            Self::Compacting => f.write_str("a compaction the host asked for is running"),
            Self::QueuedMessages { count } => write!(f, "{count} queued messages are waiting"),
            Self::ChildInstance => f.write_str("subagent conversations are driven by their parent"),
            Self::NotEnoughTurns {
                requested,
                available,
            } => write!(
                f,
                "asked to undo {requested} turns but {available} can be undone"
            ),
            Self::Compacted { turn_id } => write!(
                f,
                "turn '{turn_id}' is part of a compaction summary and can't be undone"
            ),
            Self::NothingToRedo => f.write_str("nothing to redo"),
            Self::UnknownTurn { turn_id } => {
                write!(f, "turn '{turn_id}' has no visible user message")
            }
            Self::UnknownPort { port_id } => write!(f, "port '{port_id}' does not exist"),
            Self::DuplicateTurn { turn_id } => write!(f, "turn id '{turn_id}' is already used"),
        }
    }
}

/// Something an undone turn did that undo does not take back.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UndoneSideEffect {
    /// A tool call that ran.
    ToolCall {
        turn_id: String,
        call_id: String,
        tool_name: String,
        is_error: bool,
    },
    /// A core-profile write, which stays in the profile.
    ProfilePatch {
        turn_id: String,
        patch: ProfilePatch,
    },
}

/// What an undo, redo or edit hid or showed again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeadMoveReport {
    /// Identifies the operation in events. For an edit, the id of the new turn.
    pub op_id: String,
    /// Sequence number of the marker entry that records the move.
    pub marker_seq: u64,
    /// First sequence number of the affected range.
    pub from_seq: u64,
    /// Last sequence number of the affected range.
    pub to_seq: u64,
    /// The affected turns, oldest first.
    pub turn_ids: Vec<String>,
    /// Tool calls and profile writes of the affected turns, which stay done.
    pub side_effects: Vec<UndoneSideEffect>,
}

impl HeadMoveReport {
    fn new(op_id: String, marker_seq: u64, entries: &[FrameEntry]) -> Self {
        let mut turn_ids: Vec<String> = Vec::new();
        let mut side_effects = Vec::new();
        let mut user_input_seen = false;
        for entry in entries {
            if !turn_ids.contains(&entry.turn_id) {
                turn_ids.push(entry.turn_id.clone());
                user_input_seen = false;
            }
            match &entry.kind {
                FrameEntryKind::UserInput { .. } => user_input_seen = true,
                FrameEntryKind::ToolResult(res) if res.denial_source.is_none() => side_effects
                    .push(UndoneSideEffect::ToolCall {
                        turn_id: entry.turn_id.clone(),
                        call_id: res.call_id.clone(),
                        tool_name: res.tool_name.clone(),
                        is_error: res.is_error,
                    }),
                FrameEntryKind::ProfilePatchNotice { patch } if user_input_seen => side_effects
                    .push(UndoneSideEffect::ProfilePatch {
                        turn_id: entry.turn_id.clone(),
                        patch: patch.clone(),
                    }),
                _ => {}
            }
        }
        Self {
            op_id,
            marker_seq,
            from_seq: entries.first().map_or(0, |e| e.seq),
            to_seq: entries.last().map_or(0, |e| e.seq),
            turn_ids,
            side_effects,
        }
    }
}

pub(crate) fn check_idle(
    state: &InstanceState,
    queued_messages: u32,
) -> Result<(), HeadMoveRefusal> {
    if state.is_child_subagent {
        return Err(HeadMoveRefusal::ChildInstance);
    }
    if state.lifecycle == LifecycleState::Suspended || state.suspended.is_some() {
        return Err(HeadMoveRefusal::Suspended);
    }
    if state.active_turn.is_some() || state.lifecycle != LifecycleState::Active {
        return Err(HeadMoveRefusal::Busy);
    }
    if !state.pending_steers.is_empty() {
        return Err(HeadMoveRefusal::PendingSteers);
    }
    if state
        .background_compaction
        .as_ref()
        .is_some_and(|bg| bg.reason == CompactionReason::Manual)
    {
        return Err(HeadMoveRefusal::Compacting);
    }
    if queued_messages > 0 {
        return Err(HeadMoveRefusal::QueuedMessages {
            count: queued_messages,
        });
    }
    Ok(())
}

fn summary_horizon(state: &InstanceState) -> u64 {
    state.thinking_floor_seq.max(state.checkpoint_seq)
}

fn visible_turns(state: &InstanceState) -> Vec<(String, u64)> {
    let mut turns: Vec<(String, u64)> = Vec::new();
    for entry in state
        .frame
        .entries()
        .iter()
        .filter(|e| !matches!(e.kind, FrameEntryKind::EpochContext { .. }))
    {
        if turns.last().is_none_or(|(id, _)| *id != entry.turn_id) {
            turns.push((entry.turn_id.clone(), entry.seq));
        }
    }
    turns
}

fn refuse(op_id: String, refusal: HeadMoveRefusal) -> Vec<Effect> {
    vec![Effect::HeadMoveRefused { op_id, refusal }]
}

fn discard_background_summary_from(state: &mut InstanceState, seq: u64) -> Vec<Effect> {
    if state
        .background_compaction
        .as_ref()
        .is_some_and(|bg| bg.thinking_floor_seq >= seq)
    {
        state.background_compaction = None;
        vec![Effect::CancelBackgroundCompaction]
    } else {
        Vec::new()
    }
}

fn last_user_message_at(entries: &[FrameEntry]) -> Option<u64> {
    entries
        .iter()
        .filter(|e| matches!(e.kind, FrameEntryKind::UserInput { .. }))
        .filter_map(|e| e.metadata.timestamp_ms)
        .max()
}

fn head_move_metadata(now_ms: u64) -> EntryMetadata {
    EntryMetadata {
        timestamp_ms: Some(now_ms),
        ..Default::default()
    }
}

pub(crate) fn rewind_to(
    state: &mut InstanceState,
    op_id: String,
    from_seq: u64,
    now_ms: u64,
) -> (FrameEntry, HeadMoveReport, Vec<Effect>) {
    let effects = discard_background_summary_from(state, from_seq);
    let (marker, hidden) = state
        .frame
        .rewind(op_id.clone(), from_seq, head_move_metadata(now_ms));
    let restored_previous = hidden
        .iter()
        .find(|e| matches!(e.kind, FrameEntryKind::UserInput { .. }))
        .and_then(|e| e.metadata.previous_message_at_ms);
    state.last_message_at_ms =
        restored_previous.or_else(|| last_user_message_at(state.frame.entries()));
    state.host_truth_current = None;
    state.recalled_context.clear();
    state.history_version += 1;
    let report = HeadMoveReport::new(op_id, marker.seq, &hidden);
    (marker, report, effects)
}

pub(crate) fn handle_undo(
    state: &mut InstanceState,
    op_id: String,
    turns: u32,
    queued_messages: u32,
    now_ms: u64,
) -> Vec<Effect> {
    if let Err(refusal) = check_idle(state, queued_messages) {
        return refuse(op_id, refusal);
    }
    let visible = visible_turns(state);
    let horizon = summary_horizon(state);
    let available = visible.iter().filter(|(_, first)| *first > horizon).count() as u32;
    if turns == 0 || turns as usize > visible.len() {
        return refuse(
            op_id,
            HeadMoveRefusal::NotEnoughTurns {
                requested: turns,
                available,
            },
        );
    }
    let (target, from_seq) = visible[visible.len() - turns as usize].clone();
    if from_seq <= horizon {
        return refuse(op_id, HeadMoveRefusal::Compacted { turn_id: target });
    }
    let (marker, report, mut effects) = rewind_to(state, op_id, from_seq, now_ms);
    effects.insert(
        0,
        Effect::PersistHeadMove {
            fence: state.fence,
            entries: vec![marker],
            last_message_at_ms: state.last_message_at_ms,
            event: HostEvent::TurnsUndone(report),
            dispatch: None,
        },
    );
    effects
}

pub(crate) fn handle_redo(
    state: &mut InstanceState,
    op_id: String,
    queued_messages: u32,
    now_ms: u64,
) -> Vec<Effect> {
    if let Err(refusal) = check_idle(state, queued_messages) {
        return refuse(op_id, refusal);
    }
    let Some(rewind_seq) = state.frame.redo_top().map(|s| s.rewind_seq) else {
        return refuse(op_id, HeadMoveRefusal::NothingToRedo);
    };
    if rewind_seq <= summary_horizon(state) {
        return refuse(op_id, HeadMoveRefusal::NothingToRedo);
    }
    let mut effects = discard_background_summary_from(state, rewind_seq);
    let Some((marker, restored)) = state.frame.redo(op_id.clone(), head_move_metadata(now_ms))
    else {
        return refuse(op_id, HeadMoveRefusal::NothingToRedo);
    };
    state.last_message_at_ms = state
        .last_message_at_ms
        .max(last_user_message_at(&restored));
    state.host_truth_current = None;
    state.recalled_context.clear();
    state.history_version += 1;
    let report = HeadMoveReport::new(op_id, marker.seq, &restored);
    effects.insert(
        0,
        Effect::PersistHeadMove {
            fence: state.fence,
            entries: vec![marker],
            last_message_at_ms: state.last_message_at_ms,
            event: HostEvent::TurnsRedone(report),
            dispatch: None,
        },
    );
    effects
}

pub(crate) fn handle_edit(
    state: &mut InstanceState,
    replaces_turn_id: String,
    envelope: Envelope,
    queued_messages: u32,
    now_ms: u64,
) -> Vec<Effect> {
    let op_id = envelope.turn_id.clone();
    let from_seq = match edit_start_seq(
        state,
        &replaces_turn_id,
        &envelope.turn_id,
        &envelope.port_id,
        queued_messages,
    ) {
        Ok(seq) => seq,
        Err(refusal) => return refuse(op_id, refusal),
    };
    let (marker, report, mut effects) = rewind_to(state, op_id, from_seq, now_ms);
    effects.insert(
        0,
        Effect::PersistHeadMove {
            fence: state.fence,
            entries: vec![marker],
            last_message_at_ms: state.last_message_at_ms,
            event: HostEvent::TurnsUndone(report),
            dispatch: Some(envelope),
        },
    );
    effects
}

pub(crate) fn edit_start_seq(
    state: &InstanceState,
    replaces_turn_id: &str,
    new_turn_id: &str,
    port_id: &str,
    queued_messages: u32,
) -> Result<u64, HeadMoveRefusal> {
    check_idle(state, queued_messages)?;
    if state.template.port(port_id).is_none() {
        return Err(HeadMoveRefusal::UnknownPort {
            port_id: port_id.to_string(),
        });
    }
    if state
        .frame
        .entries()
        .iter()
        .any(|e| e.turn_id == new_turn_id)
    {
        return Err(HeadMoveRefusal::DuplicateTurn {
            turn_id: new_turn_id.to_string(),
        });
    }
    let has_user_input = state.frame.entries().iter().any(|e| {
        e.turn_id == replaces_turn_id && matches!(e.kind, FrameEntryKind::UserInput { .. })
    });
    let from_seq = visible_turns(state)
        .into_iter()
        .rev()
        .find(|(id, _)| id == replaces_turn_id)
        .map(|(_, first)| first)
        .filter(|_| has_user_input)
        .ok_or_else(|| HeadMoveRefusal::UnknownTurn {
            turn_id: replaces_turn_id.to_string(),
        })?;
    if from_seq <= summary_horizon(state) {
        return Err(HeadMoveRefusal::Compacted {
            turn_id: replaces_turn_id.to_string(),
        });
    }
    Ok(from_seq)
}

pub(crate) fn profile_reconciliation(state: &InstanceState) -> Vec<ProfilePatch> {
    let (_, view) = state.baselines_after_compaction(state.frame.last_seq());
    diff_profiles(&view, &state.core_profile)
}

fn diff_profiles(from: &CoreProfile, to: &CoreProfile) -> Vec<ProfilePatch> {
    let mut patches = Vec::new();
    for (slot, entries) in &from.slots {
        for key in entries.keys() {
            if to.slots.get(slot).and_then(|m| m.get(key)).is_none() {
                patches.push(ProfilePatch::Retire {
                    slot: slot.clone(),
                    key: key.clone(),
                });
            }
        }
    }
    for (slot, entries) in &to.slots {
        for (key, value) in entries {
            if from.slots.get(slot).and_then(|m| m.get(key)) != Some(value) {
                patches.push(ProfilePatch::Upsert {
                    slot: slot.clone(),
                    key: key.clone(),
                    value: value.clone(),
                });
            }
        }
    }
    patches
}
