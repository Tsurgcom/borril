//! The store contract shared by the SQLite and PostgreSQL backends.

use borril_kernel::{
    CoreProfile, Envelope, FailureCode, FrameEntry, FrameEntryKind, HiddenRanges, InstanceId,
    JUDGE_INTERACTION_KIND, Limit, ModelRef, PendingInteraction, PermissionMode, SteerMessage,
    SuspendedSnapshot, TokenUsage, ToolReceipt, TrustLevel, TurnOutcome,
};
use serde_json::Value;
use std::borrow::Cow;

use crate::client_token::ClientGrant;
use crate::store::{
    ArtifactRecord, ArtifactSummary, DurableEventRecord, ExportedInstanceState, ExportedMessage,
    InstanceExport, MetricsGroup, MetricsSummary, NotebookDoc, NotebookEntry, NotebookWriter,
    Schedule, ScheduleCreator, ScheduleKind, StoreError, SubagentRecord, SubagentStatus,
    TraceRecord, VaultEntry,
};

pub(crate) use crate::events::host_event_turn_id as event_turn_id;

pub(crate) const SCHEMA_VERSION: i32 = 23;

pub(crate) const TRACE_MODEL_CALL: &str = "model_call";
pub(crate) const TRACE_SUBAGENT_MODEL_CALL: &str = "subagent_model_call";
pub(crate) const TRACE_REVIEW_CALL: &str = "review_call";
pub(crate) const TRACE_PROACTIVE_CHECK: &str = "proactive_check";
pub(crate) const TRACE_JUDGE_CALL: &str = "judge_call";
pub(crate) const TRACE_WEB_SEARCH_CALL: &str = "web_search_call";
pub(crate) const TRACE_COMPACTION_CALL: &str = "compaction_call";

pub(crate) const TRACE_CHAT_CLEARED: &str = "chat_cleared";

pub(crate) const MODEL_CALL_EVENTS: &str = "('model_call', 'subagent_model_call', 'proactive_check', \
     'judge_call', 'web_search_call', 'compaction_call', 'review_call')";

pub(crate) const SENT_THE_CONVERSATION: &str = "(event_type = 'model_call' OR (event_type = 'proactive_check' \
     AND tokens_cached + tokens_cache_write > 0))";

pub(crate) const INSTANCE_DATA_TABLES: [&str; 11] = [
    "pending_steers",
    "tool_receipts",
    "client_tokens",
    "frame_entries",
    "mailbox",
    "durable_events",
    "artifacts",
    "notebook_files",
    "traces",
    "schedules",
    "instances",
];

pub(crate) fn split_judge_wait(
    snapshot: Option<&str>,
) -> (Option<PendingInteraction>, Option<PendingInteraction>) {
    match snapshot
        .and_then(|raw| serde_json::from_str::<SuspendedSnapshot>(raw).ok())
        .map(|snapshot| snapshot.interaction)
    {
        Some(judged) if judged.kind == JUDGE_INTERACTION_KIND => (None, Some(judged)),
        waiting => (waiting, None),
    }
}

pub(crate) fn waiting_turn_id(snapshot: Option<&str>, interaction_id: &str) -> Option<String> {
    serde_json::from_str::<SuspendedSnapshot>(snapshot?)
        .ok()
        .filter(|waiting| waiting.interaction.interaction_id == interaction_id)
        .map(|waiting| waiting.turn_id)
}

pub(crate) fn reported_lifecycle(stored: String, waits_for_an_answer: bool) -> String {
    if stored == "active" && waits_for_an_answer {
        "suspended".into()
    } else {
        stored
    }
}

pub(crate) fn waiting_instances(leased_snapshots: Vec<(String, String)>) -> Vec<String> {
    leased_snapshots
        .into_iter()
        .filter(|(_, snapshot)| split_judge_wait(Some(snapshot)).0.is_some())
        .map(|(instance_id, _)| instance_id)
        .collect()
}

pub(crate) const LEASED_SNAPSHOTS: &str = "SELECT instance_id, suspended_state_json FROM instances
     WHERE lifecycle = 'active' AND suspended_state_json IS NOT NULL";

pub(crate) const NOTEBOOK_DOC_COLUMNS: &str =
    "instance_id, path, content, byte_len, rev, pinned, last_writer, created_at_ms, updated_at_ms";

pub(crate) const NOTEBOOK_ENTRY_COLUMNS: &str =
    "path, byte_len, rev, pinned, last_writer, created_at_ms, updated_at_ms";

pub(crate) const SCHEDULE_COLUMNS: &str =
    "schedule_id, instance_id, kind, next_fire_at_ms, interval_ms, port_id,
     message, created_by, fire_count, last_dispatch_id, cancelled_at_ms, created_at_ms";

pub(crate) const SUBAGENT_COLUMNS: &str =
    "subagent_id, template_id, parent_id, root_id, parent_turn_id,
     parent_call_id, depth, port_id, task_json, warm_fork, allowed_tools_json, max_steps,
     max_depth, prompt_cache_key, seed_seq, status, outcome_json, runs, created_at_ms,
     updated_at_ms";

pub(crate) const TRACE_COLUMNS: &str =
    "id, instance_id, turn_id, root_turn_id, step_index, event_type,
     provider, model, tokens_in, tokens_cached, tokens_cache_write, tokens_out,
     tokens_reasoning, cost_microdollars, latency_ms, payload_json, created_at_ms";

pub(crate) const FRAME_COLUMNS: &str = "seq, turn_id, kind_json, metadata_json";

pub(crate) const VAULT_COLUMNS: &str =
    "id, namespace, category, content, source_turn_id, confidence,
     citation_count, last_cited_at_ms, created_at_ms";

pub(crate) const ARTIFACT_COLUMNS: &str =
    "artifact_id, instance_id, turn_id, bookmark_key, content_type, byte_len,
     sha256, content, created_at_ms, trusted";

pub(crate) const EXPORT_STATE_COLUMNS: &str =
    "lifecycle, core_profile_json, compaction_summary, host_truth_baseline,
     suspended_state_json, timezone, last_active_at_ms, last_message_at_ms, updated_at_ms,
     permission_mode, model_override";

pub(crate) const EXPORT_MESSAGE_COLUMNS: &str = "status, attempts, envelope_json, created_at_ms";

pub(crate) const EXPORT_EVENT_COLUMNS: &str = "event_seq, turn_id, event_json, created_at_ms";

pub(crate) const EXPORT_STEER_COLUMNS: &str = "seq, content, timestamp_ms";

pub(crate) const RECEIPT_COLUMNS: &str = "turn_id, call_id, content_json, trusted, created_at_ms";

pub(crate) const EXPIRED_CLIENT_TOKENS_PER_INSERT: i64 = 100;

pub(crate) const CLIENT_TOKEN_COLUMNS: &str = "token_id, instance_id, principal, allow_json, \
     show_json, host_truth_json, created_at_ms, expires_at_ms";

pub(crate) const RECEIPT_TURN_ENDED: &str = "NOT EXISTS (
         SELECT 1 FROM mailbox m
         WHERE m.instance_id = tool_receipts.instance_id AND m.turn_id = tool_receipts.turn_id
           AND m.status IN ('queued', 'claimed'))";

pub(crate) trait StoredRow {
    fn int(&self, idx: usize) -> Result<i64, StoreError>;
    fn opt_int(&self, idx: usize) -> Result<Option<i64>, StoreError>;
    fn text(&self, idx: usize) -> Result<String, StoreError>;
    fn opt_text(&self, idx: usize) -> Result<Option<String>, StoreError>;
    fn real(&self, idx: usize) -> Result<f64, StoreError>;
    fn flag(&self, idx: usize) -> Result<bool, StoreError>;
    fn content(&self, idx: usize) -> Result<String, StoreError>;

    fn uint(&self, idx: usize) -> Result<u64, StoreError> {
        Ok(self.int(idx)?.max(0) as u64)
    }

    fn opt_uint(&self, idx: usize) -> Result<Option<u64>, StoreError> {
        Ok(self.opt_int(idx)?.map(|v| v.max(0) as u64))
    }

    fn json<T: serde::de::DeserializeOwned>(&self, idx: usize) -> Result<T, StoreError> {
        Ok(serde_json::from_str(&self.text(idx)?)?)
    }
}

pub(crate) fn notebook_doc_from_row(row: &impl StoredRow) -> Result<NotebookDoc, StoreError> {
    Ok(NotebookDoc {
        instance_id: row.text(0)?,
        path: row.text(1)?,
        content: row.text(2)?,
        byte_len: row.uint(3)?,
        rev: row.text(4)?,
        pinned: row.flag(5)?,
        last_writer: NotebookWriter::from_str_lossy(&row.text(6)?),
        created_at_ms: row.uint(7)?,
        updated_at_ms: row.uint(8)?,
    })
}

pub(crate) fn notebook_entry_from_row(row: &impl StoredRow) -> Result<NotebookEntry, StoreError> {
    Ok(NotebookEntry {
        path: row.text(0)?,
        byte_len: row.uint(1)?,
        rev: row.text(2)?,
        pinned: row.flag(3)?,
        last_writer: NotebookWriter::from_str_lossy(&row.text(4)?),
        created_at_ms: row.uint(5)?,
        updated_at_ms: row.uint(6)?,
    })
}

pub(crate) fn frame_from_row(row: &impl StoredRow) -> Result<FrameEntry, StoreError> {
    Ok(FrameEntry {
        seq: row.uint(0)?,
        turn_id: row.text(1)?,
        kind: row.json(2)?,
        metadata: row.json(3)?,
    })
}

pub(crate) fn schedule_from_row(row: &impl StoredRow) -> Result<Schedule, StoreError> {
    Ok(Schedule {
        schedule_id: row.text(0)?,
        instance_id: row.text(1)?,
        kind: if row.text(2)? == "every" {
            ScheduleKind::Every
        } else {
            ScheduleKind::Once
        },
        next_fire_at_ms: row.opt_uint(3)?,
        interval_ms: row.opt_uint(4)?,
        port_id: row.text(5)?,
        message: row.json(6)?,
        created_by: if row.text(7)? == "agent" {
            ScheduleCreator::Agent
        } else {
            ScheduleCreator::Host
        },
        fire_count: row.uint(8)?,
        last_dispatch_id: row.opt_text(9)?,
        cancelled_at_ms: row.opt_uint(10)?,
        created_at_ms: row.uint(11)?,
    })
}

pub(crate) fn subagent_from_row(row: &impl StoredRow) -> Result<SubagentRecord, StoreError> {
    let clamp_u8 = |v: i64| v.clamp(0, i64::from(u8::MAX)) as u8;
    let clamp_u32 = |v: i64| v.clamp(0, i64::from(u32::MAX)) as u32;
    let status = row.text(15)?;
    Ok(SubagentRecord {
        subagent_id: row.text(0)?,
        template_id: row.text(1)?,
        parent_id: row.text(2)?,
        root_id: row.text(3)?,
        parent_turn_id: row.text(4)?,
        parent_call_id: row.opt_text(5)?,
        depth: clamp_u8(row.int(6)?),
        port_id: row.text(7)?,
        task: row.json(8)?,
        warm_fork: row.int(9)? != 0,
        allowed_tools: row
            .opt_text(10)?
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?,
        max_steps: clamp_u32(row.int(11)?),
        max_depth: clamp_u8(row.int(12)?),
        prompt_cache_key: row.text(13)?,
        seed_seq: row.uint(14)?,
        status: SubagentStatus::parse(&status)
            .ok_or_else(|| StoreError::Db(format!("unknown subagent status '{status}'")))?,
        outcome: row
            .opt_text(16)?
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?,
        runs: clamp_u32(row.int(17)?),
        created_at_ms: row.uint(18)?,
        updated_at_ms: row.uint(19)?,
    })
}

pub(crate) fn vault_from_row(row: &impl StoredRow) -> Result<VaultEntry, StoreError> {
    Ok(VaultEntry {
        id: row.text(0)?,
        namespace: row.text(1)?,
        category: row.text(2)?,
        content: row.text(3)?,
        source_turn_id: row.text(4)?,
        confidence: row.real(5)?,
        citation_count: row.uint(6)?,
        last_cited_at_ms: row.opt_uint(7)?,
        created_at_ms: row.uint(8)?,
    })
}

pub(crate) fn artifact_from_row(row: &impl StoredRow) -> Result<ArtifactRecord, StoreError> {
    Ok(ArtifactRecord {
        artifact_id: row.text(0)?,
        instance_id: row.text(1)?,
        turn_id: row.text(2)?,
        bookmark_key: row.opt_text(3)?,
        content_type: row.text(4)?,
        byte_len: row.uint(5)? as usize,
        sha256: row.text(6)?,
        content: row.content(7)?,
        created_at_ms: row.uint(8)?,
        trusted: row.flag(9)?,
    })
}

pub(crate) fn artifact_summary_from_row(
    row: &impl StoredRow,
) -> Result<ArtifactSummary, StoreError> {
    Ok(ArtifactSummary {
        artifact_id: row.text(0)?,
        instance_id: row.text(1)?,
        turn_id: row.text(2)?,
        bookmark_key: row.opt_text(3)?,
        content_type: row.text(4)?,
        byte_len: row.uint(5)? as usize,
        sha256: row.text(6)?,
        created_at_ms: row.uint(7)?,
    })
}

pub(crate) fn trace_from_row(row: &impl StoredRow) -> Result<TraceRecord, StoreError> {
    Ok(TraceRecord {
        id: row.int(0)?,
        instance_id: row.text(1)?,
        turn_id: row.text(2)?,
        root_turn_id: row.text(3)?,
        step_index: row.int(4)? as u32,
        event_type: row.text(5)?,
        provider: row.opt_text(6)?,
        model: row.opt_text(7)?,
        tokens_in: row.int(8)? as u32,
        tokens_cached: row.int(9)? as u32,
        tokens_cache_write: row.int(10)? as u32,
        tokens_out: row.int(11)? as u32,
        tokens_reasoning: row.int(12)? as u32,
        cost_microdollars: row.int(13)?,
        latency_ms: row.uint(14)?,
        payload: row.json(15)?,
        created_at_ms: row.uint(16)?,
    })
}

pub(crate) fn export_state_from_row(
    row: &impl StoredRow,
) -> Result<ExportedInstanceState, StoreError> {
    Ok(ExportedInstanceState {
        lifecycle: row.text(0)?,
        core_profile: row.json::<CoreProfile>(1)?,
        compaction_summary: row.opt_text(2)?,
        host_truth: row.json(3)?,
        suspended: row
            .opt_text(4)?
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?,
        timezone: row.opt_text(5)?,
        permission_mode: row.opt_text(9)?.as_deref().and_then(parse_permission_mode),
        model_override: row.opt_text(10)?.as_deref().and_then(parse_model_override),
        last_active_at_ms: row.uint(6)?,
        last_message_at_ms: row.opt_uint(7)?,
        updated_at_ms: row.uint(8)?,
    })
}

pub(crate) fn export_message_from_row(row: &impl StoredRow) -> Result<ExportedMessage, StoreError> {
    Ok(ExportedMessage {
        status: row.text(0)?,
        attempts: row.uint(1)? as u32,
        envelope: row.json(2)?,
        created_at_ms: row.uint(3)?,
    })
}

pub(crate) fn export_steer_from_row(row: &impl StoredRow) -> Result<SteerMessage, StoreError> {
    Ok(SteerMessage {
        seq: row.uint(0)?,
        content: row.text(1)?,
        timestamp_ms: row.uint(2)?,
        sender: None,
    })
}

pub(crate) fn receipt_from_row(row: &impl StoredRow) -> Result<ToolReceipt, StoreError> {
    Ok(ToolReceipt {
        turn_id: row.text(0)?,
        call_id: row.text(1)?,
        content: serde_json::from_str(&row.text(2)?)?,
        trust: if row.flag(3)? {
            TrustLevel::Trusted
        } else {
            TrustLevel::UntrustedExternal
        },
        created_at_ms: row.uint(4)?,
    })
}

pub(crate) fn client_grant_from_row(row: &impl StoredRow) -> Result<ClientGrant, StoreError> {
    let instance_id = row.text(1)?;
    Ok(ClientGrant {
        token_id: row.text(0)?,
        instance_id: split_canonical(&instance_id)
            .ok_or_else(|| StoreError::InvalidId(format!("invalid instance id '{instance_id}'")))?,
        principal: row.text(2)?,
        allow: row.json(3)?,
        show: row.json(4)?,
        host_truth: row
            .opt_text(5)?
            .map(|raw| serde_json::from_str(&raw))
            .transpose()?,
        created_at_ms: row.uint(6)?,
        expires_at_ms: row.uint(7)?,
    })
}

pub(crate) fn export_event_from_row(
    row: &impl StoredRow,
    instance_id: &str,
) -> Result<DurableEventRecord, StoreError> {
    Ok(DurableEventRecord {
        instance_id: instance_id.to_string(),
        event_seq: row.uint(0)?,
        turn_id: row.text(1)?,
        event: row.json(2)?,
        created_at_ms: row.uint(3)?,
    })
}

pub(crate) fn usage_group(
    row: &impl StoredRow,
    offset: usize,
    key: String,
) -> Result<MetricsGroup, StoreError> {
    let tokens_in = row.uint(offset + 1)?;
    let tokens_cached = row.uint(offset + 2)?;
    let cost = row.int(offset + 7)?;
    Ok(MetricsGroup {
        key,
        total_calls: row.uint(offset)?,
        tokens_in,
        tokens_cached,
        tokens_cache_write: row.uint(offset + 3)?,
        tokens_out: row.uint(offset + 4)?,
        tokens_reasoning: row.uint(offset + 5)?,
        cache_hit_rate: if tokens_in == 0 {
            0.0
        } else {
            (tokens_cached as f64 / tokens_in as f64).clamp(0.0, 1.0)
        },
        avg_latency_ms: row.real(offset + 6)?,
        cost_microdollars: cost,
        total_cost_usd: cost as f64 / 1_000_000.0,
    })
}

pub(crate) fn summary_of(group: MetricsGroup, groups: Vec<MetricsGroup>) -> MetricsSummary {
    MetricsSummary {
        total_calls: group.total_calls,
        tokens_in: group.tokens_in,
        tokens_cached: group.tokens_cached,
        tokens_cache_write: group.tokens_cache_write,
        tokens_out: group.tokens_out,
        tokens_reasoning: group.tokens_reasoning,
        cache_hit_rate: group.cache_hit_rate,
        avg_latency_ms: group.avg_latency_ms,
        cost_microdollars: group.cost_microdollars,
        total_cost_usd: group.total_cost_usd,
        groups,
    }
}

pub(crate) fn hidden_history_seqs(history: &[FrameEntry]) -> Vec<u64> {
    let ranges = HiddenRanges::from_markers(history);
    history
        .iter()
        .filter(|e| ranges.hides(e))
        .map(|e| e.seq)
        .collect()
}

pub(crate) fn non_empty_export(export: InstanceExport) -> Option<InstanceExport> {
    let empty = export.state.is_none()
        && export.history.is_empty()
        && export.messages.is_empty()
        && export.pending_steers.is_empty()
        && export.tool_receipts.is_empty()
        && export.client_tokens.is_empty()
        && export.events.is_empty()
        && export.vault.is_empty()
        && export.notebook.is_empty()
        && export.schedules.is_empty()
        && export.artifacts.is_empty()
        && export.traces.is_empty()
        && export.subagents.is_empty();
    (!empty).then_some(export)
}

pub(crate) fn artifact_owned_elsewhere(artifact_id: &str) -> StoreError {
    StoreError::InvalidId(format!(
        "artifact '{artifact_id}' already belongs to another instance"
    ))
}

pub(crate) fn vault_id_taken(entry_id: &str) -> StoreError {
    StoreError::InvalidId(format!(
        "vault entry id '{entry_id}' is already used in another namespace: choose an id that is unique across all users"
    ))
}

pub(crate) fn without_nul(text: &str) -> Cow<'_, str> {
    if text.contains('\0') {
        Cow::Owned(text.replace('\0', "\u{FFFD}"))
    } else {
        Cow::Borrowed(text)
    }
}

pub(crate) fn cap_to_sql(cap: Limit<u64>) -> Option<i64> {
    cap.value().map(|v| i64::try_from(v).unwrap_or(i64::MAX))
}

pub(crate) fn cap_from_sql(raw: Option<i64>) -> Limit<u64> {
    match raw {
        Some(v) => Limit::At(u64::try_from(v).unwrap_or(0)),
        None => Limit::Unlimited,
    }
}

pub(crate) fn next_interval_fire(previous_due_ms: u64, interval_ms: u64, now_ms: u64) -> u64 {
    let interval = interval_ms.max(1);
    let missed = now_ms.saturating_sub(previous_due_ms) / interval + 1;
    previous_due_ms
        .saturating_add(missed.saturating_mul(interval))
        .min(i64::MAX as u64)
}

pub(crate) fn split_canonical(canonical: &str) -> Option<InstanceId> {
    canonical
        .split_once(':')
        .map(|(tpl, key)| InstanceId::new(tpl, key))
}

pub(crate) fn parse_instance_ids(ids: Vec<String>) -> Vec<InstanceId> {
    ids.iter().filter_map(|id| split_canonical(id)).collect()
}

pub(crate) fn parse_leases(leases: Vec<(String, u64)>) -> Vec<(InstanceId, u64)> {
    leases
        .into_iter()
        .filter_map(|(id, fence)| Some((split_canonical(&id)?, fence)))
        .collect()
}

pub(crate) fn vault_namespace(instance_id: &str) -> String {
    format!("vault:{instance_id}")
}

pub(crate) fn interrupted_tool_outcome() -> TurnOutcome {
    TurnOutcome::Failed {
        code: FailureCode::RecoveryRequired,
        detail: borril_kernel::RECOVERY_REQUIRED_DETAIL.into(),
        usage: TokenUsage::default(),
    }
}

pub(crate) const TURN_TOOL_ENTRIES_FILTER: &str =
    "(kind_json LIKE '{\"AssistantToolCalls\":%' OR kind_json LIKE '{\"ToolResult\":%')";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InterruptedTurn {
    Resumable { open_calls: bool },
    RecoveryRequired,
}

pub(crate) fn interrupted_turn_of(
    instance_id: &str,
    turn_id: &str,
    entries: Result<Vec<FrameEntry>, StoreError>,
    receipts: &[String],
) -> Result<InterruptedTurn, StoreError> {
    match entries {
        Err(StoreError::Serde(error)) => {
            tracing::warn!(
                instance_id,
                turn_id,
                %error,
                "an interrupted turn has an unreadable entry, so it ends as RecoveryRequired"
            );
            Ok(InterruptedTurn::RecoveryRequired)
        }
        entries => Ok(interrupted_turn(&entries?, receipts)),
    }
}

/// The calls of `entries` that have no result, each with whether only a person can settle it.
fn open_calls(entries: &[FrameEntry]) -> Vec<(&str, bool)> {
    let mut open: Vec<(&str, bool)> = Vec::new();
    for entry in entries {
        match &entry.kind {
            FrameEntryKind::AssistantToolCalls { calls, .. } => {
                open.extend(calls.iter().map(|call| {
                    let declared = entry.metadata.recovery.get(&call.call_id);
                    let manual = declared.is_none_or(|recovery| recovery.is_manual());
                    (call.call_id.as_str(), manual)
                }));
            }
            FrameEntryKind::ToolResult(res) => open.retain(|(id, _)| *id != res.call_id),
            _ => {}
        }
    }
    open
}

fn interrupted_turn(entries: &[FrameEntry], receipts: &[String]) -> InterruptedTurn {
    let issued = entries
        .iter()
        .any(|entry| matches!(entry.kind, FrameEntryKind::AssistantToolCalls { .. }));
    let mut open = open_calls(entries);
    open.retain(|(id, _)| !receipts.iter().any(|receipt| receipt == id));
    if !issued || open.iter().any(|(_, manual)| *manual) {
        return InterruptedTurn::RecoveryRequired;
    }
    InterruptedTurn::Resumable {
        open_calls: !open.is_empty(),
    }
}

/// The calls that `entries` give a result. Their receipts have done their work.
pub(crate) fn answered_calls(entries: &[FrameEntry]) -> Vec<&str> {
    entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            FrameEntryKind::ToolResult(result) => Some(result.call_id.as_str()),
            _ => None,
        })
        .collect()
}

/// The receipts among `stored`, as turn and call IDs, that nobody will read once `turn_id`
/// has ended: all but those of its calls that have no result yet. The next load, or the
/// actor that ended the turn, still has to write those into history.
pub(crate) fn read_receipts(
    instance_id: &str,
    turn_id: &str,
    entries: Result<Vec<FrameEntry>, StoreError>,
    mut stored: Vec<(String, String)>,
) -> Result<Vec<(String, String)>, StoreError> {
    let entries = match entries {
        Err(StoreError::Serde(error)) => {
            tracing::warn!(
                instance_id,
                turn_id,
                %error,
                "an ended turn has an unreadable entry, so its receipts are kept"
            );
            stored.retain(|(turn, _)| turn != turn_id);
            return Ok(stored);
        }
        entries => entries?,
    };
    let open = open_calls(&entries);
    stored.retain(|(turn, call)| turn != turn_id || !open.iter().any(|(id, _)| id == call));
    Ok(stored)
}

pub(crate) fn crash_limit_outcome(attempts: u32, open_calls: bool) -> TurnOutcome {
    if open_calls {
        return interrupted_tool_outcome();
    }
    TurnOutcome::Failed {
        code: FailureCode::PoisonMessage,
        detail: format!(
            "Turn dead-lettered after {attempts} crash restarts (poison message protection)"
        ),
        usage: TokenUsage::default(),
    }
}

pub(crate) fn resolve_mailbox_turn_id(row_id: i64, turn_id: String, envelope: &str) -> String {
    if turn_id.is_empty() {
        serde_json::from_str::<Envelope>(envelope)
            .map(|envelope| envelope.turn_id)
            .unwrap_or_else(|_| format!("mailbox-{row_id}"))
    } else {
        turn_id
    }
}

pub(crate) fn parse_model_override(raw: &str) -> Option<ModelRef> {
    serde_json::from_str(raw).ok()
}

pub(crate) fn model_override_text(model: Option<&ModelRef>) -> Option<String> {
    model.and_then(|m| serde_json::to_string(m).ok())
}

pub(crate) fn parse_permission_mode(raw: &str) -> Option<PermissionMode> {
    Some(serde_json::from_value(Value::String(raw.to_string())).unwrap_or(PermissionMode::Ask))
}

pub(crate) fn permission_mode_text(mode: PermissionMode) -> String {
    match serde_json::to_value(mode) {
        Ok(Value::String(text)) => text,
        _ => String::new(),
    }
}

const STORE_RETRY_BACKOFFS_MS: [u64; 3] = [10, 30, 90];

pub(crate) async fn retry_store_op<T, F, Fut>(mut op: F) -> Result<T, StoreError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, StoreError>>,
{
    let mut attempt = 0usize;
    loop {
        match op().await {
            Ok(value) => return Ok(value),
            Err(error) if error.is_transient() && attempt < STORE_RETRY_BACKOFFS_MS.len() => {
                let delay = STORE_RETRY_BACKOFFS_MS[attempt];
                attempt += 1;
                tracing::warn!(
                    attempt,
                    delay_ms = delay,
                    error = %error,
                    "retrying transient store busy error"
                );
                tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
            }
            Err(error) => return Err(error),
        }
    }
}
