use crate::permissions::InputOrigin;
use crate::state::{PendingToolCall, ToolCallResult};
use crate::types::{
    ContentPart, ContextFragment, CoreProfile, DenialSource, FragmentKind, FragmentRole,
    ProfilePatch, PromptLayers, ReasoningBlock, ReasoningEffort, SkillSummary, StreamMode,
    TemplateSpec, TokenUsage, ToolSpec, TrustLevel,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use uuid::Uuid;

const REPAIR_OUTPUT_NAMESPACE: Uuid = Uuid::from_u128(0x6b6f_7272_696c_5f72_6570_6169_725f_7631);

pub fn deterministic_repair_id(call_id: &str) -> String {
    Uuid::new_v5(
        &REPAIR_OUTPUT_NAMESPACE,
        format!("repair:{call_id}").as_bytes(),
    )
    .to_string()
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EntryMetadata {
    pub interrupted: bool,
    pub is_gate_feedback: bool,
    pub is_steer: bool,
    pub timestamp_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stamp: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stamp_zone: Option<crate::ZoneOffset>,
    /// The skill a notice loads. A loaded skill stays loaded for the rest of the session and
    /// is carried past every compaction.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub loaded_skill: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_message_at_ms: Option<u64>,
    /// The persisted steer this entry records. Writing the entry removes that pending steer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub steer_seq: Option<u64>,
    #[serde(skip_serializing_if = "InputOrigin::is_host")]
    pub origin: InputOrigin,
    /// Whether a person waits on the root turn that a parent's message delegates from, so the
    /// subagent's approvals can be asked of them.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub attended: bool,
    /// The turn limit this notice is about. Only the kernel writes it, so text elsewhere that
    /// looks like a notice never moves a turn's limits.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget_notice: Option<BudgetNotice>,
    /// Display details of the tool result this entry records. They are never projected to
    /// the model.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_details: Option<Value>,
    /// The end user a client acted for when it sent this message or answered the approval
    /// whose result this is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
    /// Who sent a user message or steer, as shown to a reader: the connection label, `the host`,
    /// `a client`, `a schedule`, `a proactive check` or the sending agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender: Option<String>,
    /// On a tool-call entry, what a restart may do with each call whose result was never
    /// stored, by call ID, as its tool declared when the call was made. A call left out is
    /// [`Recovery::Manual`](crate::Recovery::Manual).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub recovery: std::collections::BTreeMap<String, crate::Recovery>,
    /// On the [`FrameEntryKind::EpochContext`] entry a compaction writes, what Borril still
    /// needs from the messages that compaction dropped. It is never projected to the model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub carried: Option<Box<CarriedContext>>,
}

/// What a compaction keeps of the messages it dropped, for decisions that must not depend on
/// a summary: the judge of `auto` mode reads the requests, and a redelivered turn is
/// recognised by its record.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CarriedContext {
    /// The last dropped requests of the person or the host, oldest first. A long one keeps
    /// only its start and its end.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub user_requests: Vec<String>,
    /// The last dropped requests of the parent agent, oldest first.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub parent_requests: Vec<String>,
    /// The unfinished turn whose message was dropped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn: Option<CarriedTurn>,
}

/// The unfinished turn a compaction dropped the message of.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CarriedTurn {
    pub turn_id: String,
    /// Whether a person can be asked to approve a call in the turn.
    pub attended: bool,
    /// The turn's model calls with tool calls that were dropped.
    pub steps: u32,
}

/// A notice Borril adds to a turn as it nears or reaches a limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetNotice {
    /// The turn's subagent tree has spent the warning share of its spend cap.
    SpendWarning,
    /// The spend cap is reached and the root agent is wrapping up within the allowance.
    SpendWrapUp,
    /// The agent has made the warning share of its model calls.
    StepWarning,
    /// The step limit is reached and the agent is wrapping up within its extra steps.
    StepWrapUp,
}

impl BudgetNotice {
    /// Returns whether the notice tells the agent to wrap up, rather than warning it.
    pub fn is_wrap_up(self) -> bool {
        matches!(self, Self::SpendWrapUp | Self::StepWrapUp)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FrameEntryKind {
    UserInput {
        port_id: String,
        payload: Value,
        #[serde(default)]
        attachments: Vec<ContentPart>,
    },
    AssistantText {
        text: String,
        #[serde(default)]
        reasoning_blocks: Vec<ReasoningBlock>,
    },
    AssistantToolCalls {
        text: Option<String>,
        calls: Vec<PendingToolCall>,
        #[serde(default)]
        reasoning_blocks: Vec<ReasoningBlock>,
    },
    ToolResult(ToolCallResult),
    HostTruthDiff {
        diff: Value,
    },
    NotebookDiff {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rev: Option<String>,
        diff: String,
    },
    ProfilePatchNotice {
        patch: ProfilePatch,
    },
    SystemNotice {
        text: String,
    },
    ContextEdit {
        target_seq: u64,
        replacement: Option<Value>,
    },
    RecalledContext {
        fragments: Vec<ContextFragment>,
    },
    Rewind {
        from_seq: u64,
        to_seq: u64,
    },
    Redo {
        rewind_seq: u64,
    },
    /// The session context frozen for the epoch that starts after `checkpoint_seq`: the date
    /// for an agent without stamps and the environment the plugins reported. It is projected
    /// into the epoch snapshot, never as a message, and a head move never hides it.
    EpochContext {
        checkpoint_seq: u64,
        text: String,
    },
}

impl FrameEntryKind {
    pub fn is_head_move(&self) -> bool {
        matches!(self, Self::Rewind { .. } | Self::Redo { .. })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HiddenRanges {
    ranges: Vec<(u64, u64, u64)>,
}

trait MarkerReplay {
    fn push_entry(&mut self, entry: FrameEntry);
    fn rewind_marker(&mut self, marker_seq: u64, from_seq: u64, to_seq: u64);
    fn redo_marker(&mut self, rewind_seq: u64);
}

fn apply_marker<T: MarkerReplay>(target: &mut T, entry: FrameEntry) {
    match &entry.kind {
        FrameEntryKind::Rewind { from_seq, to_seq } => {
            target.rewind_marker(entry.seq, *from_seq, *to_seq);
        }
        FrameEntryKind::Redo { rewind_seq } => target.redo_marker(*rewind_seq),
        _ => target.push_entry(entry),
    }
}

fn epoch_context_kept(entry: &FrameEntry) -> bool {
    matches!(entry.kind, FrameEntryKind::EpochContext { .. })
}

impl MarkerReplay for HiddenRanges {
    fn push_entry(&mut self, _entry: FrameEntry) {}

    fn rewind_marker(&mut self, marker_seq: u64, from_seq: u64, to_seq: u64) {
        self.ranges.push((marker_seq, from_seq, to_seq));
    }

    fn redo_marker(&mut self, rewind_seq: u64) {
        if self
            .ranges
            .last()
            .is_some_and(|range| range.0 == rewind_seq)
        {
            self.ranges.pop();
        }
    }
}

impl HiddenRanges {
    pub fn from_markers<'a>(entries: impl IntoIterator<Item = &'a FrameEntry>) -> Self {
        let mut markers: Vec<FrameEntry> = entries
            .into_iter()
            .filter(|e| e.kind.is_head_move())
            .cloned()
            .collect();
        markers.sort_by_key(|e| e.seq);
        let mut ranges = Self::default();
        for marker in markers {
            apply_marker(&mut ranges, marker);
        }
        ranges
    }

    pub fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

    pub fn hides(&self, entry: &FrameEntry) -> bool {
        entry.kind.is_head_move() || (!epoch_context_kept(entry) && self.hides_seq(entry.seq))
    }

    pub fn hides_seq(&self, seq: u64) -> bool {
        self.ranges
            .iter()
            .any(|(_, from, to)| *from <= seq && seq <= *to)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameEntry {
    pub seq: u64,
    pub turn_id: String,
    pub kind: FrameEntryKind,
    pub metadata: EntryMetadata,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct UsageAnchor {
    pub last_prompt_tokens: u32,
    /// The size of the reply to that prompt, reasoning included.
    pub reply_tokens: u32,
    /// How much of the reply was reasoning.
    pub reasoning_tokens: u32,
    pub anchor_seq: u64,
    pub calibrated_ratio: f32,
}

impl UsageAnchor {
    /// Returns how many tokens the provider counted for the reply that `entry` holds, or `None`
    /// when it holds none. Reasoning counts only when the entry keeps it, because it is sent
    /// again with the next request; its text can be hidden, so the entry doesn't show its size.
    fn reply_size(&self, entry: &FrameEntry) -> Option<u32> {
        let reasoning_blocks = match &entry.kind {
            FrameEntryKind::AssistantText {
                reasoning_blocks, ..
            }
            | FrameEntryKind::AssistantToolCalls {
                reasoning_blocks, ..
            } => reasoning_blocks,
            _ => return None,
        };
        Some(if reasoning_blocks.is_empty() {
            self.reply_tokens.saturating_sub(self.reasoning_tokens)
        } else {
            self.reply_tokens
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RedoStash {
    pub rewind_seq: u64,
    pub entries: Vec<FrameEntry>,
}

#[derive(Clone, Debug)]
pub struct FrameLog {
    entries: Arc<Vec<FrameEntry>>,
    next_seq: u64,
    usage_anchor: Option<UsageAnchor>,
    redo_stack: Vec<RedoStash>,
    head_moved: bool,
}

impl Default for FrameLog {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameLog {
    pub fn new() -> Self {
        Self {
            entries: Arc::new(Vec::new()),
            next_seq: 1,
            usage_anchor: None,
            redo_stack: Vec::new(),
            head_moved: false,
        }
    }

    pub fn from_persisted(mut raw: Vec<FrameEntry>) -> Self {
        raw.sort_by_key(|e| e.seq);
        let max_seq = raw.iter().map(|e| e.seq).max().unwrap_or(0);
        let mut log = Self {
            entries: Arc::new(Vec::with_capacity(raw.len())),
            next_seq: max_seq.saturating_add(1),
            usage_anchor: None,
            redo_stack: Vec::new(),
            head_moved: false,
        };
        for entry in raw {
            apply_marker(&mut log, entry);
        }
        log
    }

    pub fn redo_top(&self) -> Option<&RedoStash> {
        self.redo_stack.last()
    }

    pub fn head_moved(&self) -> bool {
        self.head_moved
    }

    pub fn rewind(
        &mut self,
        turn_id: impl Into<String>,
        from_seq: u64,
        metadata: EntryMetadata,
    ) -> (FrameEntry, Vec<FrameEntry>) {
        let seq = self.next_seq;
        self.next_seq += 1;
        let hidden = self.hide_suffix(seq, from_seq);
        let to_seq = hidden.last().map_or(from_seq, |e| e.seq);
        let entry = FrameEntry {
            seq,
            turn_id: turn_id.into(),
            kind: FrameEntryKind::Rewind { from_seq, to_seq },
            metadata,
        };
        (entry, hidden)
    }

    pub fn redo(
        &mut self,
        turn_id: impl Into<String>,
        metadata: EntryMetadata,
    ) -> Option<(FrameEntry, Vec<FrameEntry>)> {
        let rewind_seq = self.redo_stack.last()?.rewind_seq;
        let restored = self.restore_redo(rewind_seq)?;
        let seq = self.next_seq;
        self.next_seq += 1;
        let entry = FrameEntry {
            seq,
            turn_id: turn_id.into(),
            kind: FrameEntryKind::Redo { rewind_seq },
            metadata,
        };
        Some((entry, restored))
    }

    fn hide_suffix(&mut self, rewind_seq: u64, from_seq: u64) -> Vec<FrameEntry> {
        let entries = Arc::make_mut(&mut self.entries);
        let split = entries.partition_point(|e| e.seq < from_seq);
        let (kept, hidden): (Vec<FrameEntry>, Vec<FrameEntry>) = entries
            .split_off(split)
            .into_iter()
            .partition(epoch_context_kept);
        entries.extend(kept);
        if self
            .usage_anchor
            .as_ref()
            .is_some_and(|a| a.anchor_seq >= from_seq)
        {
            self.usage_anchor = None;
        }
        self.redo_stack.push(RedoStash {
            rewind_seq,
            entries: hidden.clone(),
        });
        self.head_moved = true;
        hidden
    }

    fn restore_redo(&mut self, rewind_seq: u64) -> Option<Vec<FrameEntry>> {
        let top = self.redo_stack.last()?;
        if top.rewind_seq != rewind_seq {
            return None;
        }
        Some(self.restore_top())
    }

    fn restore_top(&mut self) -> Vec<FrameEntry> {
        let Some(stash) = self.redo_stack.pop() else {
            return Vec::new();
        };
        let entries = Arc::make_mut(&mut self.entries);
        entries.extend(stash.entries.iter().cloned());
        entries.sort_by_key(|e| e.seq);
        self.usage_anchor = None;
        self.head_moved = true;
        stash.entries
    }

    /// Returns when the latest visible final reply was committed, if its time was recorded.
    pub fn last_reply_at_ms(&self) -> Option<u64> {
        self.entries
            .iter()
            .rev()
            .find_map(|entry| match entry.kind {
                FrameEntryKind::AssistantText { .. } => entry.metadata.timestamp_ms,
                _ => None,
            })
    }

    pub fn entries(&self) -> &[FrameEntry] {
        &self.entries
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn last_seq(&self) -> u64 {
        self.next_seq.saturating_sub(1)
    }

    /// Returns whether a message after `checkpoint_seq` started a turn, counting messages a
    /// head move hides that redo can still bring back.
    pub fn has_user_input_after(&self, checkpoint_seq: u64) -> bool {
        self.entries
            .iter()
            .chain(
                self.redo_stack
                    .iter()
                    .flat_map(|stash| stash.entries.iter()),
            )
            .any(|e| e.seq > checkpoint_seq && matches!(e.kind, FrameEntryKind::UserInput { .. }))
    }

    /// Returns the session context frozen for the epoch after `checkpoint_seq`, whether or not
    /// a head move hides the entry that holds it.
    pub fn epoch_context(&self, checkpoint_seq: u64) -> Option<&str> {
        self.entries.iter().rev().find_map(|e| match &e.kind {
            FrameEntryKind::EpochContext {
                checkpoint_seq: epoch,
                text,
            } if *epoch == checkpoint_seq && e.seq > checkpoint_seq => Some(text.as_str()),
            _ => None,
        })
    }

    /// Returns what the compaction that set `checkpoint_seq` kept of the messages it dropped.
    pub fn carried_context(&self, checkpoint_seq: u64) -> Option<&CarriedContext> {
        self.entries
            .iter()
            .rev()
            .filter(|e| {
                e.seq > checkpoint_seq
                    && matches!(&e.kind, FrameEntryKind::EpochContext { checkpoint_seq: epoch, .. }
                        if *epoch == checkpoint_seq)
            })
            .find_map(|e| e.metadata.carried.as_deref())
    }

    pub fn push(
        &mut self,
        turn_id: impl Into<String>,
        kind: FrameEntryKind,
        metadata: EntryMetadata,
    ) -> FrameEntry {
        let seq = self.next_seq;
        self.next_seq += 1;
        debug_assert!(!kind.is_head_move());
        let is_structural_edit = matches!(kind, FrameEntryKind::ContextEdit { .. });
        self.redo_stack.clear();
        self.head_moved = false;
        let entry = FrameEntry {
            seq,
            turn_id: turn_id.into(),
            kind,
            metadata,
        };
        Arc::make_mut(&mut self.entries).push(entry.clone());
        if is_structural_edit {
            self.usage_anchor = None;
        }
        entry
    }

    pub fn forget_before(&mut self, seq: u64) {
        if self.entries.first().is_some_and(|e| e.seq < seq) {
            Arc::make_mut(&mut self.entries).retain(|e| e.seq >= seq);
        }
    }

    pub fn invalidate_usage_anchor(&mut self) {
        self.usage_anchor = None;
    }

    pub fn record_provider_usage_with_overhead(
        &mut self,
        usage: &TokenUsage,
        checkpoint_seq: u64,
        compaction_summary: Option<&str>,
        static_overhead_tokens: u32,
    ) {
        if usage.input_tokens == 0 {
            return;
        }
        let rough = self
            .rough_estimate_tokens_since(checkpoint_seq, compaction_summary)
            .saturating_add(static_overhead_tokens)
            .max(1);
        let ratio = (usage.input_tokens as f32 / rough as f32).clamp(0.5, 1.6);
        self.usage_anchor = Some(UsageAnchor {
            last_prompt_tokens: usage.input_tokens,
            reply_tokens: usage.output_tokens,
            reasoning_tokens: usage.reasoning_tokens,
            anchor_seq: self.last_seq(),
            calibrated_ratio: ratio,
        });
    }

    pub fn estimated_tokens_with_overhead(
        &self,
        checkpoint_seq: u64,
        compaction_summary: Option<&str>,
        static_overhead_tokens: u32,
    ) -> u32 {
        match &self.usage_anchor {
            Some(anchor) if anchor.anchor_seq >= checkpoint_seq => {
                let scaled = |rough: u32| (rough as f32 * anchor.calibrated_ratio).ceil() as u32;
                let mut added_rough = 0u32;
                let mut reply = None;
                for entry in self.entries.iter().filter(|e| e.seq > anchor.anchor_seq) {
                    let rough = estimate_entry_tokens(entry);
                    match anchor.reply_size(entry) {
                        Some(reported) if reply.is_none() => {
                            reply = Some(reported.max(scaled(rough)));
                        }
                        _ => added_rough = added_rough.saturating_add(rough),
                    }
                }
                anchor
                    .last_prompt_tokens
                    .saturating_add(reply.unwrap_or(0))
                    .saturating_add(scaled(added_rough))
            }
            _ => self
                .rough_estimate_tokens_since(checkpoint_seq, compaction_summary)
                .saturating_add(static_overhead_tokens),
        }
    }

    fn rough_estimate_tokens_since(
        &self,
        checkpoint_seq: u64,
        compaction_summary: Option<&str>,
    ) -> u32 {
        let edits = active_context_edits(&self.entries, checkpoint_seq);
        let entries_tokens: u32 = self
            .entries
            .iter()
            .filter(|e| e.seq > checkpoint_seq)
            .map(|e| estimate_entry_tokens_with_edit(e, edits.get(&e.seq).copied()))
            .sum();
        let summary_tokens = compaction_summary
            .map(|s| (s.len() as u32).div_ceil(4).saturating_add(4))
            .unwrap_or(0);
        entries_tokens.saturating_add(summary_tokens)
    }
}

impl MarkerReplay for FrameLog {
    fn push_entry(&mut self, entry: FrameEntry) {
        self.redo_stack.clear();
        self.head_moved = false;
        Arc::make_mut(&mut self.entries).push(entry);
    }

    fn rewind_marker(&mut self, marker_seq: u64, from_seq: u64, _to_seq: u64) {
        self.hide_suffix(marker_seq, from_seq);
    }

    fn redo_marker(&mut self, rewind_seq: u64) {
        self.restore_redo(rewind_seq);
    }
}

fn json_byte_len(v: &Value) -> usize {
    match v {
        Value::Null => 4,
        Value::Bool(true) => 4,
        Value::Bool(false) => 5,
        Value::Number(n) => n.to_string().len(),
        Value::String(s) => s.len(),
        Value::Array(arr) => arr.iter().map(json_byte_len).sum::<usize>() + arr.len() + 2,
        Value::Object(map) => {
            map.iter()
                .map(|(k, val)| k.len() + json_byte_len(val) + 3)
                .sum::<usize>()
                + 2
        }
    }
}

pub(crate) fn estimate_entry_tokens(entry: &FrameEntry) -> u32 {
    let bytes: usize = match &entry.kind {
        FrameEntryKind::UserInput {
            payload,
            attachments,
            ..
        } => {
            let text_bytes = extract_user_text(payload).len();
            let att_bytes: usize = attachments
                .iter()
                .map(|part| match part {
                    ContentPart::Text { text } => text.len(),
                    ContentPart::Image { data_or_url, .. } => data_or_url.len().clamp(512, 4096),
                    ContentPart::Document { data_or_url, .. } => data_or_url.len().clamp(512, 8192),
                    ContentPart::Audio { data_or_url, .. } => data_or_url.len().clamp(512, 8192),
                })
                .sum();
            text_bytes + att_bytes
        }
        FrameEntryKind::AssistantText {
            text,
            reasoning_blocks,
        } => {
            let rb_bytes: usize = reasoning_blocks
                .iter()
                .map(|rb| rb.text.as_ref().map(|t| t.len()).unwrap_or(0))
                .sum();
            text.len() + rb_bytes
        }
        FrameEntryKind::AssistantToolCalls {
            text,
            calls,
            reasoning_blocks,
        } => {
            let text_bytes = text.as_ref().map(|t| t.len()).unwrap_or(0);
            let calls_bytes: usize = calls
                .iter()
                .map(|c| c.call_id.len() + c.tool_name.len() + json_byte_len(&c.args) + 8)
                .sum();
            let rb_bytes: usize = reasoning_blocks
                .iter()
                .map(|rb| rb.text.as_ref().map(|t| t.len()).unwrap_or(0))
                .sum();
            text_bytes + calls_bytes + rb_bytes
        }
        FrameEntryKind::ToolResult(res) => {
            let att_bytes: usize = res
                .attachments
                .iter()
                .map(|part| match part {
                    ContentPart::Text { text } => text.len(),
                    ContentPart::Image { data_or_url, .. } => data_or_url.len().clamp(512, 4096),
                    ContentPart::Document { data_or_url, .. } => data_or_url.len().clamp(512, 8192),
                    ContentPart::Audio { data_or_url, .. } => data_or_url.len().clamp(512, 8192),
                })
                .sum();
            res.call_id.len() + res.tool_name.len() + json_byte_len(&res.content) + att_bytes + 8
        }
        FrameEntryKind::HostTruthDiff { diff } => json_byte_len(diff),
        FrameEntryKind::NotebookDiff { path, rev, diff } => {
            path.len() + rev.as_ref().map_or(0, String::len) + diff.len() + 24
        }
        FrameEntryKind::ProfilePatchNotice { patch } => match patch {
            ProfilePatch::Upsert { slot, key, value } => slot.len() + key.len() + value.len() + 8,
            ProfilePatch::Retire { slot, key } => slot.len() + key.len() + 8,
        },
        FrameEntryKind::SystemNotice { text } => text.len(),
        FrameEntryKind::EpochContext { text, .. } => text.len() + 40,
        FrameEntryKind::ContextEdit { .. }
        | FrameEntryKind::Rewind { .. }
        | FrameEntryKind::Redo { .. } => 0,
        FrameEntryKind::RecalledContext { fragments } => {
            fragments.iter().map(|f| f.text.len() + 12).sum()
        }
    };
    let stamp_bytes = entry.metadata.stamp.as_ref().map_or(0, |s| s.len() + 2);
    ((bytes + stamp_bytes) as u32).div_ceil(4).saturating_add(4)
}

pub fn estimate_static_overhead_tokens(
    template: &TemplateSpec,
    port_id: &str,
    core_profile: &CoreProfile,
    host_truth_baseline: &Value,
) -> u32 {
    let mut bytes: usize = template.persona.len() + template.prompt.byte_len();

    for skill in &template.pinned_skills {
        bytes += skill.id.len() + skill.summary.len();
        if let Some(body) = &skill.body_md {
            bytes += body.len();
        }
    }
    for skill in &template.available_skills {
        bytes += skill.id.len() + skill.summary.len();
    }

    for tool in &template.tools {
        if tool.deferred {
            bytes += tool.name.len() + tool.description.len() + 4;
        } else {
            bytes +=
                tool.name.len() + tool.description.len() + json_byte_len(&tool.params_schema) + 8;
        }
    }

    if let Some(port) = template.port(port_id)
        && let Some(schema) = &port.output_schema
    {
        bytes += json_byte_len(schema);
    }

    for (slot_name, entries) in &core_profile.slots {
        bytes += slot_name.len();
        for (k, v) in entries {
            bytes += k.len() + v.len() + 4;
        }
    }

    if !host_truth_baseline.is_null()
        && host_truth_baseline
            .as_object()
            .is_none_or(|m| !m.is_empty())
    {
        bytes += json_byte_len(host_truth_baseline);
    }

    if bytes == 0 {
        0
    } else {
        (bytes as u32).div_ceil(4)
    }
}

pub(crate) fn active_context_edits(
    entries: &[FrameEntry],
    checkpoint_seq: u64,
) -> HashMap<u64, &Value> {
    let mut edits = HashMap::new();
    for entry in entries.iter().filter(|e| e.seq > checkpoint_seq) {
        if let FrameEntryKind::ContextEdit {
            target_seq,
            replacement,
        } = &entry.kind
        {
            match replacement {
                Some(val) => {
                    edits.insert(*target_seq, val);
                }
                None => {
                    edits.remove(target_seq);
                }
            }
        }
    }
    edits
}

pub(crate) fn estimate_entry_tokens_with_edit(
    entry: &FrameEntry,
    override_content: Option<&Value>,
) -> u32 {
    if let (FrameEntryKind::ToolResult(res), Some(val)) = (&entry.kind, override_content) {
        let bytes = res.call_id.len() + res.tool_name.len() + json_byte_len(val) + 8;
        let stamp_bytes = entry.metadata.stamp.as_ref().map_or(0, |s| s.len() + 2);
        return ((bytes + stamp_bytes) as u32).div_ceil(4).saturating_add(4);
    }
    estimate_entry_tokens(entry)
}

/// Why Stage 1 mechanical compaction selected an observation to bookmark and stub.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PruneReason {
    /// A later read or edit touched the same file or target, superseding this snapshot.
    Superseded,
    /// An older large tool output outside the recent verbatim window.
    OlderObservation,
}

/// A tool result chosen by Stage 1 mechanical compaction to be bookmarked and stubbed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PruneCandidate {
    /// Frame sequence number of the `ToolResult` entry.
    pub seq: u64,
    /// Turn that produced the tool result.
    pub turn_id: String,
    /// Tool call id.
    pub call_id: String,
    /// Tool name.
    pub tool_name: String,
    /// Compact target description extracted from the call arguments (such as a path or command).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Why this observation was selected.
    pub reason: PruneReason,
    /// Whether the tool call ended in an error.
    pub is_error: bool,
    /// Trust level of the original tool result.
    pub trust: TrustLevel,
    /// Verbatim content to store under a deterministic bookmark before stubbing.
    pub content: Value,
    /// Serialized byte size of `content`.
    pub original_bytes: usize,
}

/// A replacement `ContextEdit` produced after bookmarking a pruned observation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextEditReplacement {
    /// Sequence number of the `ToolResult` entry being replaced in projection.
    pub target_seq: u64,
    /// Compact bookmark stub content to project in its place.
    pub replacement: Value,
}

pub const PRUNE_MIN_BYTES: usize = 1_024;
const ESTIMATED_STUB_TOKENS: u32 = 80;
const MIN_PRUNE_SAVINGS_TOKENS: u32 = 2_000;

fn canonical_prune_path(raw: &str) -> &str {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("/workspace/")
        .or_else(|| trimmed.strip_prefix("./"))
        .unwrap_or(trimmed);
    stripped.trim_start_matches("./")
}

fn extract_call_target(tool_name: &str, args: &Value) -> Option<String> {
    let obj = args.as_object()?;
    let raw = match tool_name {
        "read" | "read_file" | "view_image" | "write" | "write_file" | "edit" | "edit_file"
        | "edit_lines" | "multi_edit" | "multi_edit_lines" | "list" | "list_files"
        | "send_file" | "delete" => {
            let path = obj.get("path").and_then(Value::as_str)?;
            if matches!(tool_name, "read" | "read_file") {
                if obj.get("outline").and_then(Value::as_bool) == Some(true) {
                    format!("{path} (outline)")
                } else if let Some(offset) = obj.get("offset").and_then(Value::as_u64) {
                    match obj.get("limit").and_then(Value::as_u64) {
                        Some(limit) => format!("{path}:{offset}-{}", offset.saturating_add(limit)),
                        None => format!("{path}:{offset}+"),
                    }
                } else {
                    path.to_string()
                }
            } else {
                path.to_string()
            }
        }
        "copy" | "move" => {
            let from = obj.get("from").and_then(Value::as_str)?;
            let to = obj.get("to").and_then(Value::as_str)?;
            format!("{from} -> {to}")
        }
        "bash" => obj.get("command").and_then(Value::as_str)?.to_string(),
        "grep" | "glob" => {
            let pattern = obj.get("pattern").and_then(Value::as_str)?;
            match obj.get("path").and_then(Value::as_str) {
                Some(path) => format!("{pattern} in {path}"),
                None => pattern.to_string(),
            }
        }
        "web_fetch" => obj.get("url").and_then(Value::as_str)?.to_string(),
        "web_search" | "recall_vault" | "search_tools" => {
            obj.get("query").and_then(Value::as_str)?.to_string()
        }
        _ => ["path", "url", "command", "query", "pattern", "artifact_id"]
            .iter()
            .find_map(|k| obj.get(*k).and_then(Value::as_str))?
            .to_string(),
    };
    let single = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if single.is_empty() {
        return None;
    }
    if single.chars().count() <= 120 {
        Some(single)
    } else {
        let mut s: String = single.chars().take(117).collect();
        s.push_str("...");
        Some(s)
    }
}

fn is_already_stubbed(content: &Value) -> bool {
    let Some(obj) = content.as_object() else {
        return false;
    };
    obj.get("compacted_observation").and_then(Value::as_bool) == Some(true)
        || obj.contains_key("spilled_to_artifact")
        || dedup_stub_reference(content).is_some()
}

pub(crate) fn dedup_stub_reference(content: &Value) -> Option<&str> {
    let obj = content.as_object()?;
    obj.get("deduplicated_prior_call_id")
        .or_else(|| obj.get("identical_to_call_id"))
        .and_then(Value::as_str)
}

pub(crate) fn dedup_reference_visible(
    frame: &FrameLog,
    checkpoint_seq: u64,
    call_id: &str,
) -> bool {
    let edits = active_context_edits(frame.entries(), checkpoint_seq);
    frame
        .entries()
        .iter()
        .filter(|e| e.seq > checkpoint_seq)
        .any(|e| match &e.kind {
            FrameEntryKind::ToolResult(res) => {
                res.call_id == call_id
                    && !edits.contains_key(&e.seq)
                    && !is_already_stubbed(&res.content)
            }
            _ => false,
        })
}

/// Returns a compact deduplication stub when an identical, unpruned result for the same
/// read-only tool is already visible in the current compaction epoch.
pub(crate) fn deduplicate_read_observation(
    frame: &FrameLog,
    checkpoint_seq: u64,
    res: &ToolCallResult,
) -> Option<Value> {
    if res.is_error
        || !res.attachments.is_empty()
        || res.tool_name == "load_skill"
        || is_already_stubbed(&res.content)
    {
        return None;
    }
    let raw_bytes = json_byte_len(&res.content);
    if raw_bytes < PRUNE_MIN_BYTES {
        return None;
    }
    let edits = active_context_edits(frame.entries(), checkpoint_seq);
    let mut target: Option<String> = None;
    for entry in frame.entries().iter().rev() {
        if entry.seq <= checkpoint_seq {
            break;
        }
        if let FrameEntryKind::AssistantToolCalls { calls, .. } = &entry.kind
            && let Some(call) = calls.iter().find(|c| c.call_id == res.call_id)
        {
            target = extract_call_target(&call.tool_name, &call.args);
            break;
        }
    }
    for entry in frame.entries().iter().rev() {
        if entry.seq <= checkpoint_seq {
            break;
        }
        let FrameEntryKind::ToolResult(prev) = &entry.kind else {
            continue;
        };
        if edits.contains_key(&entry.seq)
            || prev.is_error
            || prev.tool_name != res.tool_name
            || prev.trust != res.trust
            || is_already_stubbed(&prev.content)
        {
            continue;
        }
        if prev.content == res.content {
            let mut stub = json!({
                "deduplicated_prior_call_id": prev.call_id,
                "tool": res.tool_name,
                "original_bytes": raw_bytes,
            });
            if let Some(t) = target {
                stub["target"] = json!(t);
            }
            if let Some(rev) = res.content.get("rev").and_then(Value::as_str) {
                stub["rev"] = json!(rev);
            }
            return Some(stub);
        }
    }
    None
}

/// Selects older or superseded tool results before the recent verbatim tail that Stage 1
/// mechanical compaction can bookmark and stub to reclaim enough context without an LLM summary.
pub fn select_mechanical_pruning(
    frame: &FrameLog,
    checkpoint_seq: u64,
    keep_recent_tokens: u32,
    current_tokens: u32,
    compaction_threshold: u32,
    is_overflow: bool,
) -> Option<Vec<PruneCandidate>> {
    let active: Vec<&FrameEntry> = frame
        .entries()
        .iter()
        .filter(|e| e.seq > checkpoint_seq && !epoch_context_kept(e))
        .collect();
    if active.len() < 2 {
        return None;
    }
    let edits = active_context_edits(frame.entries(), checkpoint_seq);

    let mut tail_start = active.len() - 1;
    let mut tail_tokens = estimate_entry_tokens_with_edit(
        active[tail_start],
        edits.get(&active[tail_start].seq).copied(),
    );
    while tail_start > 0 && tail_tokens < keep_recent_tokens {
        tail_start -= 1;
        tail_tokens = tail_tokens.saturating_add(estimate_entry_tokens_with_edit(
            active[tail_start],
            edits.get(&active[tail_start].seq).copied(),
        ));
    }
    if tail_start == 0 {
        return None;
    }
    let max_prune_seq = active[tail_start - 1].seq;

    let mut call_args: HashMap<&str, (&str, &Value)> = HashMap::new();
    let mut latest_file_touch: HashMap<String, u64> = HashMap::new();
    let mut latest_list_touch: HashMap<String, u64> = HashMap::new();
    let mut referenced: HashSet<&str> = HashSet::new();

    for entry in &active {
        if let FrameEntryKind::ToolResult(res) = &entry.kind
            && !edits.contains_key(&entry.seq)
            && let Some(prior) = dedup_stub_reference(&res.content)
        {
            referenced.insert(prior);
            continue;
        }
        if let FrameEntryKind::AssistantToolCalls { calls, .. } = &entry.kind {
            for call in calls {
                call_args.insert(call.call_id.as_str(), (call.tool_name.as_str(), &call.args));
            }
        }
        if let FrameEntryKind::ToolResult(res) = &entry.kind
            && !res.is_error
            && let Some((tool, args)) = call_args.get(res.call_id.as_str())
        {
            match *tool {
                "read" | "read_file" | "view_image" | "write" | "write_file" | "edit"
                | "edit_file" | "edit_lines" | "multi_edit" | "multi_edit_lines" | "delete" => {
                    if let Some(path) = args.get("path").and_then(Value::as_str) {
                        let key = canonical_prune_path(path).to_string();
                        latest_file_touch
                            .entry(key)
                            .and_modify(|s| *s = (*s).max(entry.seq))
                            .or_insert(entry.seq);
                    }
                }
                "copy" => {
                    if let Some(to) = args.get("to").and_then(Value::as_str) {
                        let key = canonical_prune_path(to).to_string();
                        latest_file_touch
                            .entry(key)
                            .and_modify(|s| *s = (*s).max(entry.seq))
                            .or_insert(entry.seq);
                    }
                }
                "move" => {
                    for field in ["from", "to"] {
                        if let Some(path) = args.get(field).and_then(Value::as_str) {
                            let key = canonical_prune_path(path).to_string();
                            latest_file_touch
                                .entry(key)
                                .and_modify(|s| *s = (*s).max(entry.seq))
                                .or_insert(entry.seq);
                        }
                    }
                }
                "list" | "list_files" | "glob" => {
                    let key = format!(
                        "{tool}:{}:{}",
                        canonical_prune_path(
                            args.get("path").and_then(Value::as_str).unwrap_or(".")
                        ),
                        args.get("pattern").and_then(Value::as_str).unwrap_or("")
                    );
                    latest_list_touch
                        .entry(key)
                        .and_modify(|s| *s = (*s).max(entry.seq))
                        .or_insert(entry.seq);
                }
                _ => {}
            }
        }
    }

    let mut ranked: Vec<(PruneReason, u64, u32, PruneCandidate)> = Vec::new();
    for entry in active.iter().filter(|e| e.seq <= max_prune_seq) {
        let FrameEntryKind::ToolResult(res) = &entry.kind else {
            continue;
        };
        if edits.contains_key(&entry.seq)
            || res.tool_name == "load_skill"
            || is_already_stubbed(&res.content)
            || referenced.contains(res.call_id.as_str())
            || !res.attachments.is_empty()
        {
            continue;
        }
        let raw_bytes = json_byte_len(&res.content);
        if raw_bytes < PRUNE_MIN_BYTES {
            continue;
        }
        let est_tokens = estimate_entry_tokens(entry);
        let savings = est_tokens.saturating_sub(ESTIMATED_STUB_TOKENS);
        if savings == 0 {
            continue;
        }
        let args = call_args.get(res.call_id.as_str()).map(|(_, a)| *a);
        let superseded = match (res.tool_name.as_str(), args) {
            ("read" | "read_file" | "view_image", Some(a)) => a
                .get("path")
                .and_then(Value::as_str)
                .map(canonical_prune_path)
                .and_then(|p| latest_file_touch.get(p))
                .is_some_and(|&latest| latest > entry.seq),
            ("list" | "list_files" | "glob", Some(a)) => {
                let key = format!(
                    "{}:{}:{}",
                    res.tool_name,
                    canonical_prune_path(a.get("path").and_then(Value::as_str).unwrap_or(".")),
                    a.get("pattern").and_then(Value::as_str).unwrap_or("")
                );
                latest_list_touch
                    .get(&key)
                    .is_some_and(|&latest| latest > entry.seq)
            }
            _ => false,
        };
        let reason = if superseded {
            PruneReason::Superseded
        } else {
            PruneReason::OlderObservation
        };
        let target = args.and_then(|a| extract_call_target(&res.tool_name, a));
        ranked.push((
            reason,
            entry.seq,
            savings,
            PruneCandidate {
                seq: entry.seq,
                turn_id: entry.turn_id.clone(),
                call_id: res.call_id.clone(),
                tool_name: res.tool_name.clone(),
                target,
                reason,
                is_error: res.is_error,
                trust: res.trust,
                content: res.content.clone(),
                original_bytes: raw_bytes,
            },
        ));
    }

    if ranked.is_empty() {
        return None;
    }

    ranked.sort_by_key(|(reason, seq, _, _)| (*reason, *seq));

    let target_tokens = if is_overflow {
        current_tokens / 2
    } else {
        ((u64::from(compaction_threshold) * 70) / 100) as u32
    };
    let mut selected = Vec::new();
    let mut total_savings = 0u32;
    for (_, _, savings, cand) in ranked {
        selected.push(cand);
        total_savings = total_savings.saturating_add(savings);
        if current_tokens.saturating_sub(total_savings) <= target_tokens {
            break;
        }
    }

    let safe_ceiling = ((u64::from(compaction_threshold) * 80) / 100) as u32;
    let enough = total_savings >= MIN_PRUNE_SAVINGS_TOKENS
        && if is_overflow {
            total_savings >= current_tokens / 4
        } else {
            current_tokens.saturating_sub(total_savings) <= safe_ceiling
        };

    if enough { Some(selected) } else { None }
}

pub fn select_compaction_cut(
    frame: &FrameLog,
    checkpoint_seq: u64,
    keep_recent_tokens: u32,
) -> Option<(u64, Vec<FrameEntry>)> {
    let active: Vec<&FrameEntry> = frame
        .entries()
        .iter()
        .filter(|e| e.seq > checkpoint_seq && !epoch_context_kept(e))
        .collect();
    if active.len() < 2 {
        return None;
    }
    let edits = active_context_edits(frame.entries(), checkpoint_seq);

    let mut tail_start = active.len() - 1;
    let mut tail_tokens = estimate_entry_tokens_with_edit(
        active[tail_start],
        edits.get(&active[tail_start].seq).copied(),
    );
    while tail_start > 0 && tail_tokens < keep_recent_tokens {
        tail_start -= 1;
        tail_tokens = tail_tokens.saturating_add(estimate_entry_tokens_with_edit(
            active[tail_start],
            edits.get(&active[tail_start].seq).copied(),
        ));
    }
    if tail_start == 0 {
        return None;
    }
    let max_cut_idx = tail_start - 1;

    let mut last_result_idx: HashMap<&str, usize> = HashMap::new();
    let mut last_stub_idx: HashMap<&str, usize> = HashMap::new();
    for (idx, entry) in active.iter().enumerate() {
        if let FrameEntryKind::ToolResult(res) = &entry.kind {
            last_result_idx.insert(res.call_id.as_str(), idx);
            if !edits.contains_key(&entry.seq)
                && let Some(prior) = dedup_stub_reference(&res.content)
            {
                last_stub_idx.insert(prior, idx);
            }
        }
    }

    let mut running_max_dep: usize = 0;
    let mut best_cut: Option<usize> = None;
    for c in 0..=max_cut_idx {
        if let FrameEntryKind::ToolResult(res) = &active[c].kind
            && let Some(&stub_idx) = last_stub_idx.get(res.call_id.as_str())
        {
            running_max_dep = running_max_dep.max(stub_idx);
        }
        if let FrameEntryKind::AssistantToolCalls { calls, .. } = &active[c].kind {
            for call in calls {
                if let Some(&res_idx) = last_result_idx.get(call.call_id.as_str()) {
                    running_max_dep = running_max_dep.max(res_idx);
                }
            }
        }
        let next_is_tool_result = matches!(active[c + 1].kind, FrameEntryKind::ToolResult(_));
        if running_max_dep <= c && !next_is_tool_result {
            best_cut = Some(c);
        }
    }

    let cut_idx = best_cut?;
    let cut_seq = active[cut_idx].seq;
    let slice = active[..=cut_idx].iter().map(|e| (*e).clone()).collect();
    Some((cut_seq, slice))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectedRequest {
    pub layer1_persona: String,
    #[serde(default)]
    pub layer1_prompt: PromptLayers,
    pub layer1_pinned_skills: Vec<SkillSummary>,
    pub layer1_available_skills: Vec<SkillSummary>,
    pub layer1_direct_tools: Vec<ToolSpec>,
    #[serde(default)]
    pub layer1_deferred_tool_catalog: Vec<(String, String)>,
    pub layer1_output_schema: Option<Value>,
    #[serde(default)]
    pub reasoning_effort: Option<ReasoningEffort>,
    pub stream_mode: StreamMode,
    pub stream_gen: u64,

    pub layer2_core_profile: CoreProfile,
    pub layer2_host_truth_baseline: Value,
    /// The session context frozen for this epoch, such as the date for an agent without
    /// stamps and a snapshot of the project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layer2_session_context: Option<String>,
    #[serde(default)]
    pub compaction_summary: Option<String>,

    pub layer3_messages: Vec<ProjectedMessage>,
    pub estimated_input_tokens: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProjectedBlock {
    Text {
        text: String,
    },
    Image {
        media_type: String,
        data_or_url: String,
    },
    Document {
        media_type: String,
        data_or_url: String,
        #[serde(default)]
        filename: Option<String>,
    },
    Audio {
        media_type: String,
        data_or_url: String,
    },
    Thinking(ReasoningBlock),
    ToolUse {
        call_id: String,
        tool_name: String,
        args: Value,
    },
    ToolResult {
        call_id: String,
        tool_name: String,
        content: Value,
        is_error: bool,
        #[serde(default)]
        denial_source: Option<DenialSource>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<ContentPart>,
    },
    Fragment(ContextFragment),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectedMessage {
    pub seq: u64,
    pub role: ProjectedRole,
    pub blocks: Vec<ProjectedBlock>,
    pub repair_id: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProjectedRole {
    User,
    Assistant,
    Tool,
    SystemDelta,
}

pub fn compute_host_truth_diff(baseline: &Value, current: &Value) -> Option<Value> {
    if baseline == current {
        return None;
    }
    match (baseline, current) {
        (Value::Object(base_map), Value::Object(curr_map)) => {
            let mut diff = serde_json::Map::new();
            for (k, v) in curr_map {
                if base_map.get(k) != Some(v) {
                    diff.insert(k.clone(), v.clone());
                }
            }
            for k in base_map.keys() {
                if !curr_map.contains_key(k) {
                    diff.insert(k.clone(), Value::Null);
                }
            }
            if diff.is_empty() {
                None
            } else {
                Some(Value::Object(diff))
            }
        }
        _ => Some(current.clone()),
    }
}

const TURN_ABORTED_NOTICE: &str = "The previous turn was interrupted on purpose. If any tools or commands were aborted, they may have partially executed.";

/// Tags Borril wraps model-facing text or data in. Text placed inside one never contains them.
pub const WRAPPER_TAGS: [&str; 20] = [
    "app_instructions",
    "available_skills",
    "compaction_summary",
    "core_profile",
    "deferred_tools",
    "developer_guidance",
    "environment",
    "host_truth_baseline",
    "parent_agent_requests",
    "pinned_skills",
    "plugin",
    "port_output_schema",
    "project_instructions",
    "recalled_memory",
    "session_context",
    "skill",
    "system_notice",
    "tool_call",
    "untrusted_data",
    "user_requests",
];

/// Tags that would end or forge the wrapper around text Borril did not write: tool output,
/// steers and notices. Kept to names real files never use, so markup such as `<plugin>` in a
/// `pom.xml` reaches the model byte for byte.
const DATA_WRAPPER_TAGS: [&str; 4] = [
    "app_instructions",
    "compaction_summary",
    "system_notice",
    "untrusted_data",
];

const STEER_NOTICE: &str = include_str!("../prompts/steer_notice.md");

/// Wraps `text` as a notice from Borril. The text cannot close the wrapper.
pub fn system_notice(text: &str) -> String {
    format!(
        "<system_notice>\n{}\n</system_notice>",
        neutralise_tags(text, &DATA_WRAPPER_TAGS)
    )
}

fn frame_steer(text: &str) -> String {
    format!(
        "{}\n\n{}",
        system_notice(STEER_NOTICE.trim_end()),
        neutralise_tags(text, &DATA_WRAPPER_TAGS)
    )
}

/// Rewrites every opening or closing [`WRAPPER_TAGS`] tag in `text`, in any letter case, so
/// the text cannot end the wrapper it sits in or open another one. The result depends only on
/// `text`, so a stored entry renders to the same bytes on every request.
pub fn neutralise_wrapper_tags(text: &str) -> String {
    neutralise_tags(text, &WRAPPER_TAGS)
}

/// Rewrites every opening or closing tag named in `tags` in `text`, in any letter case, as
/// [`neutralise_wrapper_tags`] does for the wrapper tags.
pub fn neutralise_tags(text: &str, tags: &[&str]) -> String {
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut at = 0;
    while let Some(found) = lower[at..].find('<') {
        let start = at + found;
        let name_at = if lower[start + 1..].starts_with('/') {
            start + 2
        } else {
            start + 1
        };
        let rest = &lower[name_at..];
        let is_wrapper = tags.iter().any(|tag| {
            rest.starts_with(tag)
                && !rest[tag.len()..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
        });
        if is_wrapper {
            out.push_str(&text[copied..start]);
            out.push_str("&lt;");
            copied = start + 1;
        }
        at = start + 1;
    }
    out.push_str(&text[copied..]);
    out
}

fn mark_untrusted(tool_name: &str, text: &str) -> Value {
    Value::String(format!(
        "<untrusted_data source=\"{}\">\n{}\n</untrusted_data>",
        neutralise_tags(&tool_name.replace('"', "'"), &DATA_WRAPPER_TAGS),
        neutralise_tags(text, &DATA_WRAPPER_TAGS)
    ))
}

/// Returns the tool output inside an `untrusted_data` mark, parsed back to JSON when it was
/// JSON, or `content` unchanged when it carries no mark.
pub fn unmark_untrusted(content: &Value) -> Value {
    content
        .as_str()
        .filter(|text| text.starts_with("<untrusted_data "))
        .and_then(|text| {
            let body = &text[text.find(">\n")? + 2..text.rfind("\n</untrusted_data>")?];
            Some(serde_json::from_str(body).unwrap_or_else(|_| Value::String(body.to_string())))
        })
        .unwrap_or_else(|| content.clone())
}

fn value_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn extract_user_text(payload: &Value) -> String {
    match payload {
        Value::String(s) => s.clone(),
        Value::Object(map) if map.len() == 1 => {
            const TEXT_KEYS: &[&str] = &["message", "question", "prompt", "text", "input"];
            if let Some((k, Value::String(s))) = map.iter().next()
                && TEXT_KEYS.contains(&k.as_str())
            {
                return s.clone();
            }
            payload.to_string()
        }
        other => other.to_string(),
    }
}

const RECALL_OPEN: &str = "<recalled_memory>";
const RECALL_CLOSE: &str = "</recalled_memory>";

fn render_recalled_fragments(fragments: &[ContextFragment]) -> Option<String> {
    let body: Vec<String> = fragments
        .iter()
        .map(|f| neutralise_wrapper_tags(f.text.trim()))
        .filter(|t| !t.is_empty())
        .collect();
    if body.is_empty() {
        return None;
    }
    Some(format!(
        "{RECALL_OPEN}\n{}\n{RECALL_CLOSE}",
        body.join("\n")
    ))
}

#[allow(clippy::too_many_arguments)]
pub fn project_request(
    template: &TemplateSpec,
    port_id: &str,
    core_profile: &CoreProfile,
    host_truth_baseline: &Value,
    frame: &FrameLog,
    checkpoint_seq: u64,
    compaction_summary: Option<&str>,
    stream_gen: u64,
    thinking_floor_seq: u64,
) -> ProjectedRequest {
    let port = template.port(port_id);
    let stream_mode = port.map(|p| p.stream_mode).unwrap_or(StreamMode::LiveText);
    let output_schema = port.and_then(|p| p.output_schema.clone());
    let reasoning_effort = port
        .and_then(|p| p.reasoning_effort)
        .or(template.model_policy.primary.reasoning_effort);

    let direct_tools: Vec<ToolSpec> = template
        .tools
        .iter()
        .filter(|t| !t.deferred)
        .cloned()
        .collect();
    let deferred_catalog: Vec<(String, String)> = template
        .tools
        .iter()
        .filter(|t| t.deferred)
        .map(|t| (t.name.clone(), t.description.clone()))
        .collect();
    let replayable_thinking =
        |entry: &FrameEntry, blocks: &[ReasoningBlock]| -> Vec<ProjectedBlock> {
            if entry.seq <= thinking_floor_seq {
                return Vec::new();
            }
            blocks
                .iter()
                .cloned()
                .map(ProjectedBlock::Thinking)
                .collect()
        };

    let mut settled_call_ids: HashSet<&str> = HashSet::new();
    for entry in frame.entries().iter().filter(|e| e.seq > checkpoint_seq) {
        if let FrameEntryKind::ToolResult(res) = &entry.kind {
            settled_call_ids.insert(res.call_id.as_str());
        }
    }

    let context_edits = active_context_edits(frame.entries(), checkpoint_seq);
    let mut messages = Vec::new();
    let mut loaded_skills: HashSet<&str> = HashSet::new();
    for entry in frame.entries().iter().filter(|e| e.seq > checkpoint_seq) {
        match &entry.kind {
            FrameEntryKind::UserInput {
                port_id: _,
                payload,
                attachments,
            } => {
                let mut blocks = Vec::with_capacity(1 + attachments.len());
                let text = extract_user_text(payload);
                let text = match &entry.metadata.stamp {
                    Some(stamp) if text.is_empty() => stamp.clone(),
                    Some(stamp) => format!("{stamp}\n{text}"),
                    None => text,
                };
                if !text.is_empty() || attachments.is_empty() {
                    blocks.push(ProjectedBlock::Text { text });
                }
                for part in attachments {
                    match part {
                        ContentPart::Text { text } => {
                            blocks.push(ProjectedBlock::Text { text: text.clone() });
                        }
                        ContentPart::Image {
                            media_type,
                            data_or_url,
                        } => {
                            blocks.push(ProjectedBlock::Image {
                                media_type: media_type.clone(),
                                data_or_url: data_or_url.clone(),
                            });
                        }
                        ContentPart::Document {
                            media_type,
                            data_or_url,
                            filename,
                        } => {
                            blocks.push(ProjectedBlock::Document {
                                media_type: media_type.clone(),
                                data_or_url: data_or_url.clone(),
                                filename: filename.clone(),
                            });
                        }
                        ContentPart::Audio {
                            media_type,
                            data_or_url,
                        } => {
                            blocks.push(ProjectedBlock::Audio {
                                media_type: media_type.clone(),
                                data_or_url: data_or_url.clone(),
                            });
                        }
                    }
                }
                messages.push(ProjectedMessage {
                    seq: entry.seq,
                    role: ProjectedRole::User,
                    blocks,
                    repair_id: None,
                });
            }
            FrameEntryKind::AssistantText {
                text,
                reasoning_blocks,
            } => {
                let mut blocks = replayable_thinking(entry, reasoning_blocks);
                if !text.is_empty() {
                    blocks.push(ProjectedBlock::Text { text: text.clone() });
                }

                if entry.metadata.interrupted {
                    if !blocks.is_empty() {
                        messages.push(ProjectedMessage {
                            seq: entry.seq,
                            role: ProjectedRole::Assistant,
                            blocks,
                            repair_id: None,
                        });
                    }
                    messages.push(ProjectedMessage {
                        seq: entry.seq,
                        role: ProjectedRole::SystemDelta,
                        blocks: vec![ProjectedBlock::Fragment(ContextFragment {
                            kind: FragmentKind::TurnAborted,
                            role: FragmentRole::Developer,
                            text: TURN_ABORTED_NOTICE.into(),
                        })],
                        repair_id: None,
                    });
                } else {
                    if blocks.is_empty() {
                        blocks.push(ProjectedBlock::Text { text: text.clone() });
                    }
                    messages.push(ProjectedMessage {
                        seq: entry.seq,
                        role: ProjectedRole::Assistant,
                        blocks,
                        repair_id: None,
                    });
                }
            }
            FrameEntryKind::AssistantToolCalls {
                text,
                calls,
                reasoning_blocks,
            } => {
                let mut blocks = replayable_thinking(entry, reasoning_blocks);
                if let Some(t) = text
                    && !t.is_empty()
                {
                    blocks.push(ProjectedBlock::Text { text: t.clone() });
                }
                for call in calls {
                    blocks.push(ProjectedBlock::ToolUse {
                        call_id: call.call_id.clone(),
                        tool_name: call.tool_name.clone(),
                        args: call.args.clone(),
                    });
                }
                messages.push(ProjectedMessage {
                    seq: entry.seq,
                    role: ProjectedRole::Assistant,
                    blocks,
                    repair_id: None,
                });
                for call in calls {
                    if !settled_call_ids.contains(call.call_id.as_str()) {
                        let repair_id = deterministic_repair_id(&call.call_id);
                        messages.push(ProjectedMessage {
                            seq: entry.seq,
                            role: ProjectedRole::Tool,
                            blocks: vec![ProjectedBlock::ToolResult {
                                call_id: call.call_id.clone(),
                                tool_name: call.tool_name.clone(),
                                content: json!(
                                    "Previous execution was interrupted before this tool result completed."
                                ),
                                is_error: true,
                                denial_source: None,
                                attachments: Vec::new(),
                            }],
                            repair_id: Some(repair_id),
                        });
                    }
                }
            }
            FrameEntryKind::ToolResult(res) => {
                let pruned = context_edits.get(&entry.seq).copied();
                let effective = pruned.unwrap_or(&res.content);
                let attachments = if pruned.is_some() {
                    Vec::new()
                } else {
                    res.attachments.clone()
                };
                messages.push(ProjectedMessage {
                    seq: entry.seq,
                    role: ProjectedRole::Tool,
                    blocks: vec![ProjectedBlock::ToolResult {
                        call_id: res.call_id.clone(),
                        tool_name: res.tool_name.clone(),
                        content: match (
                            &entry.metadata.stamp,
                            res.trust == TrustLevel::UntrustedExternal,
                        ) {
                            (Some(note), true) => Value::String(format!(
                                "{}\n\n{note}",
                                value_text(&mark_untrusted(&res.tool_name, &value_text(effective)))
                            )),
                            (Some(note), false) => {
                                Value::String(format!("{}\n\n{note}", value_text(effective)))
                            }
                            (None, true) => mark_untrusted(&res.tool_name, &value_text(effective)),
                            (None, false) => effective.clone(),
                        },
                        is_error: res.is_error,
                        denial_source: res.denial_source,
                        attachments,
                    }],
                    repair_id: None,
                });
            }
            FrameEntryKind::HostTruthDiff { diff } => {
                messages.push(ProjectedMessage {
                    seq: entry.seq,
                    role: ProjectedRole::SystemDelta,
                    blocks: vec![ProjectedBlock::Fragment(ContextFragment {
                        kind: FragmentKind::HostTruthDiff,
                        role: FragmentRole::Developer,
                        text: diff.to_string(),
                    })],
                    repair_id: None,
                });
            }
            FrameEntryKind::NotebookDiff { path, rev, diff } => {
                let header = match rev {
                    Some(rev) => format!("Pinned notebook `{path}` updated by host (rev={rev}):"),
                    None => format!("Pinned notebook `{path}` updated by host:"),
                };
                let body = neutralise_wrapper_tags(diff);
                let text = if body.is_empty() {
                    header
                } else {
                    format!("{header}\n{body}")
                };
                messages.push(ProjectedMessage {
                    seq: entry.seq,
                    role: ProjectedRole::SystemDelta,
                    blocks: vec![ProjectedBlock::Fragment(ContextFragment {
                        kind: FragmentKind::NotebookDiff,
                        role: FragmentRole::Developer,
                        text,
                    })],
                    repair_id: None,
                });
            }
            FrameEntryKind::ProfilePatchNotice { patch } => {
                messages.push(ProjectedMessage {
                    seq: entry.seq,
                    role: ProjectedRole::SystemDelta,
                    blocks: vec![ProjectedBlock::Fragment(ContextFragment {
                        kind: FragmentKind::ProfileUpdate,
                        role: FragmentRole::Developer,
                        text: serde_json::to_string(patch).unwrap_or_default(),
                    })],
                    repair_id: None,
                });
            }
            FrameEntryKind::SystemNotice { text } => {
                if let Some(skill_id) = entry.metadata.loaded_skill.as_deref() {
                    if loaded_skills.insert(skill_id) {
                        messages.push(ProjectedMessage {
                            seq: entry.seq,
                            role: ProjectedRole::SystemDelta,
                            blocks: vec![ProjectedBlock::Fragment(ContextFragment {
                                kind: FragmentKind::Custom("skill".into()),
                                role: FragmentRole::Developer,
                                text: text.clone(),
                            })],
                            repair_id: None,
                        });
                    }
                } else if entry.metadata.is_steer {
                    messages.push(ProjectedMessage {
                        seq: entry.seq,
                        role: ProjectedRole::User,
                        blocks: vec![ProjectedBlock::Text {
                            text: frame_steer(text),
                        }],
                        repair_id: None,
                    });
                } else if entry.metadata.is_gate_feedback {
                    messages.push(ProjectedMessage {
                        seq: entry.seq,
                        role: ProjectedRole::SystemDelta,
                        blocks: vec![ProjectedBlock::Fragment(ContextFragment {
                            kind: FragmentKind::GateFeedback,
                            role: FragmentRole::Developer,
                            text: text.clone(),
                        })],
                        repair_id: None,
                    });
                } else {
                    messages.push(ProjectedMessage {
                        seq: entry.seq,
                        role: ProjectedRole::SystemDelta,
                        blocks: vec![ProjectedBlock::Fragment(ContextFragment {
                            kind: FragmentKind::Custom("system_notice".into()),
                            role: FragmentRole::Developer,
                            text: text.clone(),
                        })],
                        repair_id: None,
                    });
                }
            }
            FrameEntryKind::ContextEdit { .. }
            | FrameEntryKind::Rewind { .. }
            | FrameEntryKind::Redo { .. }
            | FrameEntryKind::EpochContext { .. } => {}
            FrameEntryKind::RecalledContext { fragments } => {
                if let Some(text) = render_recalled_fragments(fragments) {
                    messages.push(ProjectedMessage {
                        seq: entry.seq,
                        role: ProjectedRole::User,
                        blocks: vec![ProjectedBlock::Text { text }],
                        repair_id: None,
                    });
                }
            }
        }
    }

    let static_overhead =
        estimate_static_overhead_tokens(template, port_id, core_profile, host_truth_baseline);

    ProjectedRequest {
        layer1_persona: template.persona.clone(),
        layer1_prompt: template.prompt.clone(),
        layer1_pinned_skills: template.pinned_skills.clone(),
        layer1_available_skills: template.available_skills.clone(),
        layer1_direct_tools: direct_tools,
        layer1_deferred_tool_catalog: deferred_catalog,
        layer1_output_schema: output_schema,
        reasoning_effort,
        stream_mode,
        stream_gen,
        layer2_core_profile: core_profile.clone(),
        layer2_host_truth_baseline: host_truth_baseline.clone(),
        layer2_session_context: frame.epoch_context(checkpoint_seq).map(ToOwned::to_owned),
        compaction_summary: compaction_summary.map(ToOwned::to_owned),
        layer3_messages: messages,
        estimated_input_tokens: frame.estimated_tokens_with_overhead(
            checkpoint_seq,
            compaction_summary,
            static_overhead,
        ),
    }
}
