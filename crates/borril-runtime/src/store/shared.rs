//! The store contract shared by the SQLite and PostgreSQL backends.

use borril_kernel::{
    Envelope, FailureCode, InstanceId, Limit, ModelRef, PermissionMode, TokenUsage, TurnOutcome,
};
use serde_json::Value;

use crate::store::{Schedule, StoreError, SubagentRecord, SubagentStatus};

pub(crate) use crate::events::host_event_turn_id as event_turn_id;

pub(crate) const SCHEMA_VERSION: i32 = 20;

pub(crate) const TRACE_MODEL_CALL: &str = "model_call";
pub(crate) const TRACE_SUBAGENT_MODEL_CALL: &str = "subagent_model_call";
pub(crate) const TRACE_REVIEW_CALL: &str = "review_call";
pub(crate) const TRACE_PROACTIVE_CHECK: &str = "proactive_check";
pub(crate) const TRACE_JUDGE_CALL: &str = "judge_call";
pub(crate) const TRACE_WEB_SEARCH_CALL: &str = "web_search_call";
pub(crate) const TRACE_COMPACTION_CALL: &str = "compaction_call";

pub(crate) const MODEL_CALL_EVENTS: &str = "('model_call', 'subagent_model_call', 'proactive_check', \
     'judge_call', 'web_search_call', 'compaction_call', 'review_call')";

pub(crate) const LAST_MODEL_CALL_EVENTS: &str = "('model_call', 'proactive_check')";

pub(crate) const INSTANCE_DATA_TABLES: [&str; 8] = [
    "pending_steers",
    "frame_entries",
    "mailbox",
    "durable_events",
    "artifacts",
    "traces",
    "schedules",
    "instances",
];

pub(crate) const SCHEDULE_COLUMNS: &str =
    "schedule_id, instance_id, kind, next_fire_at_ms, interval_ms, port_id,
     message, created_by, fire_count, last_dispatch_id, cancelled_at_ms, created_at_ms";

pub(crate) const SUBAGENT_COLUMNS: &str =
    "subagent_id, template_id, parent_id, root_id, parent_turn_id,
     parent_call_id, depth, port_id, task_json, warm_fork, allowed_tools_json, max_steps,
     max_depth, prompt_cache_key, seed_seq, status, outcome_json, runs, created_at_ms,
     updated_at_ms";

pub(crate) type SubagentRow = (
    SubagentRecord,
    String,
    Option<String>,
    String,
    Option<String>,
);

pub(crate) fn artifact_owned_elsewhere(artifact_id: &str) -> StoreError {
    StoreError::InvalidId(format!(
        "artifact '{artifact_id}' already belongs to another instance"
    ))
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

pub(crate) fn parse_schedule_row(pair: (Schedule, String)) -> Result<Schedule, StoreError> {
    let (mut schedule, message) = pair;
    schedule.message = serde_json::from_str(&message)?;
    Ok(schedule)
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

pub(crate) fn vault_namespace(instance_id: &str) -> String {
    format!("vault:{instance_id}")
}

pub(crate) fn interrupted_tool_outcome() -> TurnOutcome {
    TurnOutcome::Failed {
        code: FailureCode::RecoveryRequired,
        detail: "An interrupted turn may already have run tools. Verify external outcomes before retrying.".into(),
        usage: TokenUsage::default(),
    }
}

pub(crate) fn parse_subagent_row(row: SubagentRow) -> Result<SubagentRecord, StoreError> {
    let (mut record, task, allowed_tools, status, outcome) = row;
    record.task = serde_json::from_str(&task)?;
    record.allowed_tools = allowed_tools
        .as_deref()
        .map(serde_json::from_str)
        .transpose()?;
    record.status = SubagentStatus::parse(&status)
        .ok_or_else(|| StoreError::Db(format!("unknown subagent status '{status}'")))?;
    record.outcome = outcome.as_deref().map(serde_json::from_str).transpose()?;
    Ok(record)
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
