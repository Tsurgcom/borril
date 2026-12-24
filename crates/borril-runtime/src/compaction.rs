use crate::actor::EventBus;
use crate::events::AgentEvent;
use crate::hooks::{AfterCompactInput, BeforeCompactDecision, BeforeCompactInput, HookHandler};
use crate::spend_gate::{CallEstimate, Gated, HeldSpend, OUTPUT_RESERVATION_CAP, SpendGate};
use crate::store::{ArtifactRecord, BorrilStore, LastModelCall, StoreError, TraceRecord};
use crate::stream::{FenceScrubber, collect_provider_stream};
use crate::telemetry::GenAiSpan;
use crate::time::now_epoch_ms;
use borril_kernel::{
    CompactionReason, ContextEditReplacement, CoreProfile, FrameEntry, FrameEntryKind, InstanceId,
    InstanceState, ModelRef, PRUNE_MIN_BYTES, ProjectedBlock, ProjectedMessage, ProjectedRequest,
    ProjectedRole, PruneCandidate, PruneReason, StreamMode, TokenUsage, TrustLevel, TurnCost,
};
#[cfg(test)]
use borril_providers::ProviderEvent;
use borril_providers::{CacheRetention, ModelProvider, SessionConfig};
use borril_providers::{CostBreakdown, PricingRegistry};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// How a compaction requested with [`BorrilRuntime::compact`](crate::BorrilRuntime::compact) ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionStatus {
    /// The older history was replaced by a summary, or its large tool results by short stubs
    /// that `read_artifact` can expand.
    Compacted,
    /// The history is too short to cut: everything is within the recent turns that stay verbatim.
    NothingToCompact,
    /// The summary could not be written; the history is unchanged.
    Failed,
}

/// The result of a requested compaction.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CompactionReport {
    /// How the request ended.
    pub status: CompactionStatus,
    /// `true` when a summary was already being written and the request waited for it instead
    /// of starting a second one; the request's instructions were not used then.
    pub joined: bool,
    /// The history sequence number the last summary covers, after the request finished.
    pub checkpoint_seq: u64,
    /// Why the summary failed, when `status` is `Failed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

const COMPACTION_SYSTEM_PROMPT: &str = "\
You are a context compaction engine for a long-horizon AI agent. Write a concise, factual, \
structured handoff summary so the agent resumes seamlessly with zero lost constraints, zero \
repeated dead ends, and zero unnecessary file re-reads.\n\
\n\
If an existing summary is provided, merge and update every section: keep all still-active goals, \
constraints, modified files, disproven approaches, and relevant bookmarks while retiring \
superseded facts.\n\
\n\
Use these exact markdown sections (omit a section only if genuinely empty):\n\
## Goal & Constraints\n\
## Completed Work & Decisions\n\
## Files & State\n\
## Disproven Approaches & Open Issues\n\
## Recoverable Bookmarks\n\
## Exact Identifiers & Next Steps\n\
\n\
Preserve exact paths, symbols, error messages, `artifact_id` bookmark handles, and user \
boundaries. Never invent facts. Output plain markdown only.";

const MAX_BOOKMARK_PREVIEW_CHARS: usize = 200;
const MAX_MANIFEST_BOOKMARKS: usize = 24;
const MAX_GUARANTEED_FOOTER_BOOKMARKS: usize = 12;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CompactedBookmark {
    pub artifact_id: String,
    pub bookmark_key: String,
    pub seq: u64,
    pub tool_name: String,
    pub target: Option<String>,
    pub is_error: bool,
    pub original_bytes: usize,
}

fn sha256_hex(text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    format!("{:x}", hasher.finalize())
}

fn bookmark_artifact_id(canonical_instance: &str, seq: u64, digest: &str) -> String {
    let scope = sha256_hex(canonical_instance);
    format!("art_bk_{}_{}_{}", &scope[..8], seq, &digest[..12])
}

fn preview_for_stub(content: &Value) -> String {
    let text = match content {
        Value::Object(map) => ["output", "content", "text", "body_md", "message"]
            .iter()
            .find_map(|k| map.get(*k).and_then(Value::as_str))
            .map(str::to_string)
            .unwrap_or_else(|| content.to_string()),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let single = text.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_chars(&single, MAX_BOOKMARK_PREVIEW_CHARS)
}

pub(crate) async fn bookmark_pruned_candidates(
    store: &dyn BorrilStore,
    instance_id: &InstanceId,
    candidates: &[PruneCandidate],
    can_read_back: bool,
    now_ms: u64,
) -> Vec<ContextEditReplacement> {
    let mut edits = Vec::with_capacity(candidates.len());
    let canonical = instance_id.canonical();
    for cand in candidates {
        let serialized = borril_providers::http_common::format_value_text(&cand.content);
        let digest = sha256_hex(&serialized);
        let bookmark_key = format!("obs:{}", cand.seq);
        let artifact_id = bookmark_artifact_id(&canonical, cand.seq, &digest);
        let stored = store
            .store_turn_artifact(&ArtifactRecord {
                artifact_id: artifact_id.clone(),
                instance_id: canonical.clone(),
                turn_id: cand.turn_id.clone(),
                bookmark_key: Some(bookmark_key.clone()),
                content_type: "text/plain".into(),
                byte_len: serialized.len(),
                sha256: digest,
                content: serialized,
                created_at_ms: now_ms,
                trusted: cand.trust == TrustLevel::Trusted,
            })
            .await;
        match stored {
            Ok(true) => {}
            Ok(false) => continue,
            Err(error) => {
                warn_bookmark_failed(instance_id, cand.seq, &error);
                continue;
            }
        }
        let reason_str = match cand.reason {
            PruneReason::Superseded => "superseded",
            PruneReason::OlderObservation => "older_observation",
        };
        let mut stub = json!({
            "compacted_observation": true,
            "artifact_id": artifact_id,
            "bookmark_key": bookmark_key,
            "tool": cand.tool_name,
            "status": if cand.is_error { "error" } else { "ok" },
            "reason": reason_str,
            "original_bytes": cand.original_bytes,
            "head_preview": preview_for_stub(&cand.content),
        });
        if can_read_back {
            stub["read_hint"] = json!(format!(
                "read_artifact(artifact_id=\"{artifact_id}\", query=\"...\")"
            ));
        }
        if let Some(target) = &cand.target {
            stub["target"] = json!(target);
        }
        edits.push(ContextEditReplacement {
            target_seq: cand.seq,
            replacement: stub,
        });
    }
    edits
}

fn extract_entry_target(tool_name: &str, args: &Value) -> Option<String> {
    let obj = args.as_object()?;
    let raw = match tool_name {
        "read" | "view_image" | "write" | "edit" | "edit_lines" | "multi_edit"
        | "multi_edit_lines" | "list" => obj.get("path").and_then(Value::as_str)?,
        "bash" => obj.get("command").and_then(Value::as_str)?,
        "grep" | "glob" => obj.get("pattern").and_then(Value::as_str)?,
        "web_fetch" => obj.get("url").and_then(Value::as_str)?,
        _ => ["path", "url", "command", "query", "pattern"]
            .iter()
            .find_map(|k| obj.get(*k).and_then(Value::as_str))?,
    };
    let single = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if single.is_empty() {
        None
    } else {
        Some(truncate_chars(&single, 100))
    }
}

fn warn_bookmark_failed(instance_id: &InstanceId, seq: u64, error: &StoreError) {
    tracing::warn!(
        instance_id = %instance_id.canonical(),
        seq,
        %error,
        "could not store a tool result that compaction removes from the context"
    );
}

#[derive(Default)]
pub(crate) struct CompactionBookmarks {
    pub stored: Vec<CompactedBookmark>,
    pub failed: usize,
}

pub(crate) async fn bookmark_compaction_entries(
    store: &dyn BorrilStore,
    instance_id: &InstanceId,
    entries: &[FrameEntry],
    now_ms: u64,
) -> CompactionBookmarks {
    let mut call_targets: HashMap<&str, String> = HashMap::new();
    let mut active_edits: HashMap<u64, &Value> = HashMap::new();
    for entry in entries {
        match &entry.kind {
            FrameEntryKind::AssistantToolCalls { calls, .. } => {
                for call in calls {
                    if let Some(target) = extract_entry_target(&call.tool_name, &call.args) {
                        call_targets.insert(call.call_id.as_str(), target);
                    }
                }
            }
            FrameEntryKind::ContextEdit {
                target_seq,
                replacement,
            } => {
                if let Some(val) = replacement {
                    active_edits.insert(*target_seq, val);
                } else {
                    active_edits.remove(target_seq);
                }
            }
            _ => {}
        }
    }

    let canonical = instance_id.canonical();
    let mut bookmarks = Vec::new();
    let mut failed = 0;
    for entry in entries {
        let FrameEntryKind::ToolResult(res) = &entry.kind else {
            continue;
        };
        if res.tool_name == "load_skill" {
            continue;
        }
        let target = call_targets.get(res.call_id.as_str()).cloned();
        let effective = active_edits
            .get(&entry.seq)
            .copied()
            .unwrap_or(&res.content);

        if let Some(obj) = effective.as_object()
            && let Some(existing_id) = obj
                .get("spilled_to_artifact")
                .or_else(|| {
                    (obj.get("compacted_observation").and_then(Value::as_bool) == Some(true))
                        .then(|| obj.get("artifact_id"))
                        .flatten()
                })
                .and_then(Value::as_str)
        {
            let orig = obj
                .get("original_bytes")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(res.raw_byte_len);
            let bk_key = obj
                .get("bookmark_key")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| format!("obs:{}", entry.seq));
            bookmarks.push(CompactedBookmark {
                artifact_id: existing_id.to_string(),
                bookmark_key: bk_key,
                seq: entry.seq,
                tool_name: res.tool_name.clone(),
                target: obj
                    .get("target")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or(target),
                is_error: res.is_error,
                original_bytes: orig,
            });
            continue;
        }

        let serialized = borril_providers::http_common::format_value_text(&res.content);
        if serialized.len() < PRUNE_MIN_BYTES {
            continue;
        }
        let digest = sha256_hex(&serialized);
        let bookmark_key = format!("obs:{}", entry.seq);
        let artifact_id = bookmark_artifact_id(&canonical, entry.seq, &digest);
        let stored = store
            .store_turn_artifact(&ArtifactRecord {
                artifact_id: artifact_id.clone(),
                instance_id: canonical.clone(),
                turn_id: entry.turn_id.clone(),
                bookmark_key: Some(bookmark_key.clone()),
                content_type: "text/plain".into(),
                byte_len: serialized.len(),
                sha256: digest,
                content: serialized.clone(),
                created_at_ms: now_ms,
                trusted: res.trust == TrustLevel::Trusted,
            })
            .await;
        match stored {
            Ok(true) => bookmarks.push(CompactedBookmark {
                artifact_id,
                bookmark_key,
                seq: entry.seq,
                tool_name: res.tool_name.clone(),
                target,
                is_error: res.is_error,
                original_bytes: serialized.len(),
            }),
            Ok(false) => {}
            Err(error) => {
                warn_bookmark_failed(instance_id, entry.seq, &error);
                failed += 1;
            }
        }
    }
    CompactionBookmarks {
        stored: bookmarks,
        failed,
    }
}

fn format_bookmark_line(bk: &CompactedBookmark) -> String {
    let status = if bk.is_error { "error" } else { "ok" };
    match &bk.target {
        Some(target) => format!(
            "- `{}` ({}, {}, {}, {} bytes)",
            bk.artifact_id, bk.tool_name, target, status, bk.original_bytes
        ),
        None => format!(
            "- `{}` ({}, {}, {} bytes)",
            bk.artifact_id, bk.tool_name, status, bk.original_bytes
        ),
    }
}

fn prioritized_bookmarks(bookmarks: &[CompactedBookmark], limit: usize) -> Vec<&CompactedBookmark> {
    if bookmarks.len() <= limit {
        return bookmarks.iter().collect();
    }
    let mut errors: Vec<&CompactedBookmark> = bookmarks.iter().filter(|b| b.is_error).collect();
    let mut others: Vec<&CompactedBookmark> = bookmarks.iter().filter(|b| !b.is_error).collect();
    let mut chosen: Vec<&CompactedBookmark> = Vec::with_capacity(limit);
    let err_cap = (limit / 2).min(errors.len());
    let err_start = errors.len().saturating_sub(err_cap);
    chosen.extend(errors.drain(err_start..));
    let rem = limit.saturating_sub(chosen.len());
    let other_start = others.len().saturating_sub(rem);
    chosen.extend(others.drain(other_start..));
    chosen.sort_by_key(|b| b.seq);
    chosen
}

pub(crate) fn render_bookmark_manifest(bookmarks: &[CompactedBookmark]) -> Option<String> {
    if bookmarks.is_empty() {
        return None;
    }
    let chosen = prioritized_bookmarks(bookmarks, MAX_MANIFEST_BOOKMARKS);
    let mut out = String::from(
        "The following tool observations from the compacted span were preserved verbatim as \
         recoverable artifacts (reference relevant IDs under `## Recoverable Bookmarks`):\n",
    );
    for bk in chosen {
        out.push_str(&format_bookmark_line(bk));
        out.push('\n');
    }
    Some(out.trim_end().to_string())
}

pub(crate) fn ensure_bookmarks_in_summary(
    mut summary: String,
    bookmarks: &[CompactedBookmark],
) -> String {
    if bookmarks.is_empty() {
        return summary;
    }
    let chosen = prioritized_bookmarks(bookmarks, MAX_GUARANTEED_FOOTER_BOOKMARKS);
    let missing: Vec<String> = chosen
        .into_iter()
        .filter(|bk| !summary.contains(bk.artifact_id.as_str()))
        .map(format_bookmark_line)
        .collect();
    if missing.is_empty() {
        return summary;
    }
    if !summary.ends_with('\n') {
        summary.push('\n');
    }
    if !summary.contains("## Recoverable Bookmarks") {
        summary.push_str("\n## Recoverable Bookmarks\n");
    }
    for line in missing {
        summary.push_str(&line);
        summary.push('\n');
    }
    summary.trim_end().to_string()
}

const MAX_ENTRY_SNIPPET_CHARS: usize = 240;
const MAX_TOOL_ARGS_SNIPPET_CHARS: usize = 400;
const MAX_TRANSCRIPT_ENTRY_CHARS: usize = 4_000;
const MAX_FALLBACK_SUMMARY_CHARS: usize = 3_500;
const MIN_COMPACTION_PROMPT_CHARS: usize = 48_000;
const MAX_COMPACTION_PROMPT_CHARS: usize = 300_000;
const MAX_OVERFLOW_RETRIES: usize = 3;
const PROMPT_CACHE_EXPIRY_MARGIN_MS: u64 = 30_000;

pub(crate) const BOOKMARKS_NOT_STORED: &str =
    "not compacted: the tool results it would remove from the context could not be stored";

pub(crate) const COMPACTION_UNAFFORDABLE: &str =
    "not compacted: the turn's spending limit has no room left for a summary";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CompactionPlan {
    pub(crate) reuse_cache: bool,
    pub(crate) attempts: u32,
    pub(crate) window_bound: u32,
}

/// Follows which model call the provider's prompt cache holds. A call counts once its reply is
/// complete, from the time its request started.
#[derive(Default)]
pub(crate) struct ModelCallTracker {
    pub(crate) last: Option<LastModelCall>,
    running: Option<(u64, LastModelCall)>,
}

impl ModelCallTracker {
    pub(crate) fn since(last: Option<LastModelCall>) -> Self {
        Self {
            last,
            running: None,
        }
    }

    pub(crate) fn started(&mut self, request_id: u64, call: LastModelCall) {
        self.running = Some((request_id, call));
    }

    pub(crate) fn completed(&mut self, request_id: u64) {
        if self
            .running
            .as_ref()
            .is_some_and(|(id, _)| *id == request_id)
        {
            self.last = self.running.take().map(|(_, call)| call);
        }
    }
}

/// Returns when `model` last cached this conversation, or `None` when it never did or when a
/// compaction has changed the conversation since.
pub(crate) fn conversation_cached_at(
    state: &InstanceState,
    last_model_call: Option<&LastModelCall>,
    provider_id: &str,
    model: &str,
) -> Option<u64> {
    let call = last_model_call.filter(|c| c.provider == provider_id && c.model == model)?;
    let newest = state.frame.entries().iter().rev().find(|e| {
        matches!(
            e.kind,
            FrameEntryKind::AssistantText { .. }
                | FrameEntryKind::AssistantToolCalls { .. }
                | FrameEntryKind::EpochContext { .. }
                | FrameEntryKind::ContextEdit { .. }
        )
    })?;
    matches!(
        newest.kind,
        FrameEntryKind::AssistantText { .. } | FrameEntryKind::AssistantToolCalls { .. }
    )
    .then_some(call.started_at_ms)
}

/// Like [`conversation_cached_at`], for the request that asks for a summary. An output schema
/// is part of the system prompt and a summary leaves it out, so that request shares nothing
/// with what a port with typed output cached.
pub(crate) fn summary_cached_at(
    state: &InstanceState,
    last_model_call: Option<&LastModelCall>,
    provider_id: &str,
    model: &str,
) -> Option<u64> {
    let port_id = state
        .active_turn
        .as_ref()
        .map(|t| &t.port_id)
        .or(state.background_compaction.as_ref().map(|b| &b.port_id))?;
    if state.template.port(port_id)?.output_schema.is_some() {
        return None;
    }
    conversation_cached_at(state, last_model_call, provider_id, model)
}

pub(crate) fn prompt_cache_cold(cached_at_ms: Option<u64>, now_ms: u64, ttl_secs: u32) -> bool {
    let ttl_ms = u64::from(ttl_secs) * 1_000;
    cached_at_ms.is_none_or(|t| {
        now_ms.saturating_sub(t) > ttl_ms.saturating_sub(PROMPT_CACHE_EXPIRY_MARGIN_MS)
    })
}

pub(crate) fn derive_compaction_plan(
    reason: CompactionReason,
    idle: bool,
    cached_at_ms: Option<u64>,
    now_ms: u64,
    cache_ttl_secs: u32,
    summary_window: u32,
    has_retry_transcript: bool,
) -> CompactionPlan {
    let cache_cold = prompt_cache_cold(cached_at_ms, now_ms, cache_ttl_secs);
    let reuse_cache = idle || (reason != CompactionReason::Overflow && !cache_cold);
    let attempts = u32::from(reuse_cache) + 1 + u32::from(has_retry_transcript);
    CompactionPlan {
        reuse_cache,
        attempts,
        window_bound: summary_window / 2 + 1_024,
    }
}

pub(crate) fn transcript_retry_target(
    conversation_provider: &Arc<dyn ModelProvider>,
    conversation_model: &ModelRef,
    transcript_model: &ModelRef,
    conversation_window: u32,
) -> Option<(Arc<dyn ModelProvider>, ModelRef, Option<u32>)> {
    (transcript_model != conversation_model).then(|| {
        (
            conversation_provider.clone(),
            conversation_model.clone(),
            Some(conversation_window),
        )
    })
}

pub(crate) async fn run_before_compact_hook(
    hook: Option<&Arc<dyn HookHandler>>,
    timeout: Duration,
    cancel: &CancellationToken,
    input: BeforeCompactInput,
) -> Option<BeforeCompactDecision> {
    let Some(hook) = hook else {
        return Some(BeforeCompactDecision::Proceed);
    };
    let instance_id = input.instance_id.clone();
    tokio::select! {
        biased;
        () = cancel.cancelled() => None,
        res = tokio::time::timeout(timeout, hook.before_compact(input)) => Some(match res {
            Ok(decision) => decision,
            Err(_) => {
                tracing::warn!(
                    instance_id = %instance_id,
                    "before_compact hook timed out; proceeding with compaction"
                );
                BeforeCompactDecision::Proceed
            }
        }),
    }
}

pub(crate) async fn run_after_compact_hook(
    hook: Option<&Arc<dyn HookHandler>>,
    timeout: Duration,
    input: AfterCompactInput,
) {
    if let Some(hook) = hook {
        let _ = tokio::time::timeout(timeout, hook.after_compact(input)).await;
    }
}

pub(crate) fn emit_compaction_started(
    bus: Option<&EventBus>,
    turn_id: &str,
    reason: CompactionReason,
) {
    if let Some(bus) = bus {
        bus.emit_agent_event(AgentEvent::CompactionStarted {
            turn_id: turn_id.to_string(),
            reason,
        });
    }
}

pub(crate) fn emit_compaction_finished(
    bus: Option<&EventBus>,
    turn_id: &str,
    reason: CompactionReason,
    new_checkpoint_seq: u64,
    degraded: bool,
    summary_chars: usize,
) {
    if let Some(bus) = bus {
        bus.emit_agent_event(AgentEvent::Compaction {
            turn_id: turn_id.to_string(),
            reason,
            new_checkpoint_seq,
            degraded,
            summary_chars,
        });
    }
}

pub(crate) fn emit_compaction_failed(
    bus: Option<&EventBus>,
    turn_id: &str,
    reason: CompactionReason,
    detail: &str,
) {
    if let Some(bus) = bus {
        bus.emit_agent_event(AgentEvent::CompactionFailed {
            turn_id: turn_id.to_string(),
            reason,
            detail: detail.to_string(),
        });
    }
}

pub(crate) fn compaction_custom_span(
    trace_seed_turn_id: &str,
    instance_id: &InstanceId,
    turn_id: &str,
    start_ns: u64,
) -> GenAiSpan {
    GenAiSpan::for_turn(
        trace_seed_turn_id,
        "compact",
        "compact",
        instance_id.canonical(),
        turn_id.to_string(),
        start_ns,
    )
}

/// Why the cache-reusing summary request produced no summary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CachedCompactionError {
    ContextOverflow,
    NoSummary(String),
    Provider(String),
    Cancelled,
}

impl std::fmt::Display for CachedCompactionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ContextOverflow => write!(f, "summary request exceeded the context window"),
            Self::NoSummary(detail) => write!(f, "no summary in the response: {detail}"),
            Self::Provider(detail) => write!(f, "provider error: {detail}"),
            Self::Cancelled => write!(f, "cancelled"),
        }
    }
}

/// A summary attempt on the cached conversation that failed, with what the provider billed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FailedCachedCompaction {
    pub error: CachedCompactionError,
    pub usage: TokenUsage,
}

impl From<CachedCompactionError> for FailedCachedCompaction {
    fn from(error: CachedCompactionError) -> Self {
        Self {
            error,
            usage: TokenUsage::default(),
        }
    }
}

fn transcript_prompt_cap(context_window: Option<u32>) -> usize {
    context_window
        .map(|tokens| (tokens as usize).saturating_mul(2))
        .unwrap_or(MIN_COMPACTION_PROMPT_CHARS)
        .clamp(MIN_COMPACTION_PROMPT_CHARS, MAX_COMPACTION_PROMPT_CHARS)
}

fn extract_summary(text: &str) -> String {
    let trimmed = text.trim();
    if let Some(start) = trimmed.find("<summary>") {
        let body = &trimmed[start + "<summary>".len()..];
        let body = body.find("</summary>").map_or(body, |end| &body[..end]);
        return body.trim().to_string();
    }
    trimmed.to_string()
}

/// Summarizes the conversation by resending its own request with a summary instruction appended.
///
/// `session` must match the conversation's session (model, prompt cache key and retention) so
/// that the provider serves everything before the instruction from its prompt cache.
pub async fn run_cached_compaction(
    provider: Arc<dyn ModelProvider>,
    session: SessionConfig,
    request: ProjectedRequest,
    max_output_tokens: Option<u32>,
    cancel: CancellationToken,
) -> Result<CompactionSummaryOutput, FailedCachedCompaction> {
    let provider_id = provider.id().to_string();
    let model = session.model.clone();
    let mut opened = provider
        .open_session(session)
        .await
        .map_err(|e| CachedCompactionError::Provider(e.to_string()))?;
    let overrides = borril_providers::ProviderRequestOverrides {
        max_output_tokens,
        ..Default::default()
    };
    let mut stream = match opened
        .stream_with_overrides(request, overrides, cancel.clone())
        .await
    {
        Ok(stream) => stream,
        Err(borril_providers::ProviderError::ContextOverflow { .. }) => {
            return Err(CachedCompactionError::ContextOverflow.into());
        }
        Err(e) => return Err(CachedCompactionError::Provider(e.to_string()).into()),
    };
    let mut scrubber = FenceScrubber::with_reasoning_tags();
    let collected = collect_provider_stream(&mut stream, &mut scrubber, &cancel).await;
    let failed = |error| FailedCachedCompaction {
        error,
        usage: collected.usage,
    };
    if collected.cancelled {
        return Err(failed(CachedCompactionError::Cancelled));
    }
    if let Some(error) = &collected.error {
        return Err(failed(match error {
            borril_providers::ProviderError::ContextOverflow { .. } => {
                CachedCompactionError::ContextOverflow
            }
            other => CachedCompactionError::Provider(other.to_string()),
        }));
    }
    let summary = extract_summary(&collected.text);
    if summary.is_empty() {
        let called_tool = collected.tool_call_started || collected.tool_call_ready;
        let detail = if called_tool {
            "the model called a tool instead of writing a summary"
        } else {
            "the response was empty"
        };
        return Err(failed(CachedCompactionError::NoSummary(detail.into())));
    }
    Ok(CompactionSummaryOutput {
        summary,
        provider_id,
        model,
        usage: collected.usage,
        used_fallback_digest: false,
    })
}

#[derive(Clone, Debug)]
pub struct CompactionSummaryOutput {
    pub summary: String,
    pub provider_id: String,
    pub model: String,
    pub usage: TokenUsage,
    pub used_fallback_digest: bool,
}

pub(crate) struct CompactionReservation {
    pub held: HeldSpend,
    pub per_call_output: Option<u32>,
}

pub(crate) enum CompactionReserveOutcome {
    Reserved(CompactionReservation),
    Cancelled,
    Unaffordable,
}

pub(crate) async fn reserve_compaction_spend(
    gate: &SpendGate,
    model: &ModelRef,
    transcript_model: &ModelRef,
    estimated_input_tokens: u32,
    window_bound: u32,
    attempts: u32,
    cancel: &CancellationToken,
) -> CompactionReserveOutcome {
    match gate
        .reserve(
            CallEstimate {
                provider: &model.provider,
                model: &model.model,
                other_model: Some(transcript_model),
                input_tokens: estimated_input_tokens.max(window_bound),
                calls: attempts,
                max_output_tokens: OUTPUT_RESERVATION_CAP.saturating_mul(attempts),
                cache_retention: CacheRetention::Standard,
            },
            cancel,
        )
        .await
    {
        Gated::Run(held) => {
            let per_call_output = held
                .granted_output()
                .map(|output| (output / attempts).max(1));
            CompactionReserveOutcome::Reserved(CompactionReservation {
                held,
                per_call_output,
            })
        }
        Gated::Cancelled => CompactionReserveOutcome::Cancelled,
        Gated::Unaffordable => CompactionReserveOutcome::Unaffordable,
    }
}

pub(crate) struct CompactionPipeline<'a> {
    pub conversation_provider: Arc<dyn ModelProvider>,
    pub conversation_model: ModelRef,
    pub prompt_cache_key: String,
    pub transcript_provider: Arc<dyn ModelProvider>,
    pub transcript_model: ModelRef,
    pub transcript_window: Option<u32>,
    pub retry_transcript: Option<(Arc<dyn ModelProvider>, ModelRef, Option<u32>)>,
    pub entries: &'a [FrameEntry],
    pub previous_summary: Option<&'a str>,
    pub instructions: Option<&'a str>,
    pub bookmark_manifest: Option<&'a str>,
    pub per_call_output: Option<u32>,
    pub cancel: CancellationToken,
    pub reuse_cache: bool,
    pub idle: bool,
    pub log_instance_id: String,
}

/// The model calls one compaction made, including the ones that failed.
#[derive(Default)]
pub(crate) struct CompactionBill {
    calls: Vec<CompactionCall>,
}

struct CompactionCall {
    provider_id: String,
    model: String,
    usage: TokenUsage,
    latency_ms: u64,
    failed: bool,
    fallback_digest: bool,
}

/// What one request of a summary used.
struct SummaryAttempt {
    usage: TokenUsage,
    latency_ms: u64,
}

impl SummaryAttempt {
    fn since(started: Instant, usage: TokenUsage) -> Self {
        Self {
            usage,
            latency_ms: started.elapsed().as_millis() as u64,
        }
    }
}

impl CompactionBill {
    fn answered(&mut self, out: &CompactionSummaryOutput, attempt: SummaryAttempt) {
        self.calls.push(CompactionCall {
            provider_id: out.provider_id.clone(),
            model: out.model.clone(),
            usage: attempt.usage,
            latency_ms: attempt.latency_ms,
            failed: false,
            fallback_digest: out.used_fallback_digest,
        });
    }

    fn failed(&mut self, provider_id: &str, model: &str, attempt: SummaryAttempt) {
        if attempt.usage != TokenUsage::default() {
            self.calls.push(CompactionCall {
                provider_id: provider_id.to_string(),
                model: model.to_string(),
                usage: attempt.usage,
                latency_ms: attempt.latency_ms,
                failed: true,
                fallback_digest: false,
            });
        }
    }

    /// Bills each request of a transcript summary on its own, because its length decides its
    /// price. The last one gave the summary that is used.
    fn transcript(&mut self, out: &CompactionSummaryOutput, mut attempts: Vec<SummaryAttempt>) {
        let last = attempts.pop().unwrap_or(SummaryAttempt {
            usage: TokenUsage::default(),
            latency_ms: 0,
        });
        self.all_failed(out, attempts);
        self.answered(out, last);
    }

    fn all_failed(&mut self, out: &CompactionSummaryOutput, attempts: Vec<SummaryAttempt>) {
        for attempt in attempts {
            self.failed(&out.provider_id, &out.model, attempt);
        }
    }
}

pub(crate) enum CompactionPipelineError {
    Cancelled,
    Failed(String),
}

pub(crate) async fn run_compaction_pipeline(
    pipeline: CompactionPipeline<'_>,
    mut request: ProjectedRequest,
    bill: &mut CompactionBill,
) -> Result<CompactionSummaryOutput, CompactionPipelineError> {
    if let Some(manifest) = pipeline.bookmark_manifest
        && let Some(last) = request.layer3_messages.last_mut()
        && let Some(ProjectedBlock::Text { text }) = last.blocks.last_mut()
    {
        text.push_str("\n\n");
        text.push_str(manifest);
    }
    let cached = if pipeline.reuse_cache {
        let started = Instant::now();
        let cached = run_cached_compaction(
            pipeline.conversation_provider.clone(),
            SessionConfig {
                model: pipeline.conversation_model.model.clone(),
                prompt_cache_key: Some(pipeline.prompt_cache_key.clone()),
                cache_retention: CacheRetention::Standard,
            },
            request,
            pipeline.per_call_output,
            pipeline.cancel.clone(),
        )
        .await;
        match cached {
            Ok(out) => {
                bill.answered(&out, SummaryAttempt::since(started, out.usage));
                Some(out)
            }
            Err(FailedCachedCompaction { error, usage }) => {
                bill.failed(
                    pipeline.conversation_provider.id(),
                    &pipeline.conversation_model.model,
                    SummaryAttempt::since(started, usage),
                );
                if error == CachedCompactionError::Cancelled {
                    return Err(CompactionPipelineError::Cancelled);
                }
                if pipeline.idle {
                    return Err(CompactionPipelineError::Failed(error.to_string()));
                }
                tracing::warn!(
                    instance_id = %pipeline.log_instance_id,
                    %error,
                    "cache-reusing compaction failed; summarizing a transcript instead"
                );
                None
            }
        }
    } else {
        None
    };
    let out = match cached {
        Some(out) => out,
        None => {
            let combined_instructions = match (pipeline.instructions, pipeline.bookmark_manifest) {
                (Some(extra), Some(manifest)) => Some(format!("{extra}\n\n{manifest}")),
                (Some(extra), None) => Some(extra.to_string()),
                (None, Some(manifest)) => Some(manifest.to_string()),
                (None, None) => None,
            };
            let (out, attempts) = summarize_transcript(
                pipeline.transcript_provider,
                &pipeline.transcript_model,
                pipeline.transcript_window,
                pipeline.entries,
                pipeline.previous_summary,
                combined_instructions.as_deref(),
                pipeline.per_call_output,
                pipeline.cancel.clone(),
            )
            .await;
            match pipeline.retry_transcript {
                Some((provider, model, window))
                    if out.used_fallback_digest && !pipeline.cancel.is_cancelled() =>
                {
                    tracing::warn!(
                        instance_id = %pipeline.log_instance_id,
                        utility_model = %pipeline.transcript_model.model,
                        "utility model could not summarize; using the conversation model"
                    );
                    bill.all_failed(&out, attempts);
                    let (out, attempts) = summarize_transcript(
                        provider,
                        &model,
                        window,
                        pipeline.entries,
                        pipeline.previous_summary,
                        combined_instructions.as_deref(),
                        pipeline.per_call_output,
                        pipeline.cancel.clone(),
                    )
                    .await;
                    bill.transcript(&out, attempts);
                    out
                }
                _ => {
                    bill.transcript(&out, attempts);
                    out
                }
            }
        }
    };
    if pipeline.cancel.is_cancelled() {
        return Err(CompactionPipelineError::Cancelled);
    }
    Ok(out)
}

pub(crate) fn compaction_success_span(
    trace_seed_turn_id: &str,
    instance_id: &InstanceId,
    turn_id: &str,
    start_ns: u64,
    out: &CompactionSummaryOutput,
    cost_usd: f64,
) -> GenAiSpan {
    GenAiSpan {
        provider_name: Some(out.provider_id.clone()),
        request_model: Some(out.model.clone()),
        input_tokens: Some(u64::from(out.usage.input_tokens)),
        output_tokens: Some(u64::from(out.usage.output_tokens)),
        cache_read_tokens: Some(u64::from(out.usage.cached_read_tokens)),
        cache_write_tokens: Some(u64::from(out.usage.cache_write_tokens)),
        cost_usd: Some(cost_usd),
        ..compaction_custom_span(trace_seed_turn_id, instance_id, turn_id, start_ns)
    }
}

pub(crate) fn compaction_failure_span(
    trace_seed_turn_id: &str,
    instance_id: &InstanceId,
    turn_id: &str,
    start_ns: u64,
    detail: String,
    used_provider: Option<&str>,
    used_model: Option<&str>,
) -> GenAiSpan {
    GenAiSpan {
        provider_name: used_provider.map(str::to_string),
        request_model: used_model.map(str::to_string),
        is_error: true,
        error_message: Some(detail),
        ..compaction_custom_span(trace_seed_turn_id, instance_id, turn_id, start_ns)
    }
}

async fn record_compaction_call(
    store: &dyn BorrilStore,
    pricing: &PricingRegistry,
    instance_id: &InstanceId,
    turn_id: &str,
    root_turn_id: &str,
    call: CompactionCall,
) -> CostBreakdown {
    let cost = pricing.calculate(&call.provider_id, &call.model, &call.usage);
    let trace = TraceRecord {
        latency_ms: call.latency_ms,
        payload: serde_json::json!({
            "cost_usd": cost.total_usd,
            "pricing_known": cost.pricing_known,
            "fallback_digest": call.fallback_digest,
            "failed": call.failed,
        }),
        ..TraceRecord::new(
            instance_id.canonical(),
            turn_id.to_string(),
            root_turn_id.to_string(),
            crate::store::TRACE_COMPACTION_CALL,
            now_epoch_ms(),
        )
        .with_model_usage(
            call.provider_id,
            call.model,
            &call.usage,
            cost.cost_microdollars,
        )
    };
    if let Err(error) = store.append_instance_trace(&trace).await {
        tracing::warn!(%error, instance_id = %instance_id.canonical(), "compaction trace not recorded");
    }
    cost
}

/// Records every call of a compaction, charges them to the turn that reserved spend for it,
/// and returns what they cost in dollars.
pub(crate) async fn settle_compaction_cost(
    store: &dyn BorrilStore,
    pricing: &PricingRegistry,
    instance_id: &InstanceId,
    turn_id: &str,
    root_turn_id: &str,
    bill: CompactionBill,
    held: Option<HeldSpend>,
) -> f64 {
    let mut total = TurnCost::default();
    let mut cost_usd = 0.0;
    for call in bill.calls {
        let cost =
            record_compaction_call(store, pricing, instance_id, turn_id, root_turn_id, call).await;
        total.add(&cost.into());
        cost_usd += cost.total_usd;
    }
    if let Some(held) = held {
        held.settle(total);
    }
    cost_usd
}

#[allow(clippy::too_many_arguments)]
pub async fn run_compaction_summary(
    provider: Arc<dyn ModelProvider>,
    model_ref: &ModelRef,
    context_window: Option<u32>,
    entries_to_summarize: &[FrameEntry],
    previous_summary: Option<&str>,
    instructions: Option<&str>,
    max_output_tokens: Option<u32>,
    cancel: CancellationToken,
) -> CompactionSummaryOutput {
    summarize_transcript(
        provider,
        model_ref,
        context_window,
        entries_to_summarize,
        previous_summary,
        instructions,
        max_output_tokens,
        cancel,
    )
    .await
    .0
}

#[allow(clippy::too_many_arguments)]
async fn summarize_transcript(
    provider: Arc<dyn ModelProvider>,
    model_ref: &ModelRef,
    context_window: Option<u32>,
    entries_to_summarize: &[FrameEntry],
    previous_summary: Option<&str>,
    instructions: Option<&str>,
    max_output_tokens: Option<u32>,
    cancel: CancellationToken,
) -> (CompactionSummaryOutput, Vec<SummaryAttempt>) {
    let provider_id = provider.id().to_string();
    let model = model_ref.model.clone();

    let mut slice = entries_to_summarize;
    let mut prompt_cap = transcript_prompt_cap(context_window);
    let mut total_usage = TokenUsage::default();
    let mut attempts = Vec::new();

    for attempt in 0..MAX_OVERFLOW_RETRIES {
        if cancel.is_cancelled() {
            break;
        }
        let mut prompt_body = render_compaction_prompt_capped(slice, previous_summary, prompt_cap);
        if let Some(extra) = instructions {
            prompt_body.push_str("\n\nThe user asked for this summary with these instructions: ");
            prompt_body.push_str(extra);
        }
        let estimated_input_tokens = (prompt_body.len() as u32).div_ceil(4).saturating_add(64);
        let request = ProjectedRequest {
            layer1_persona: COMPACTION_SYSTEM_PROMPT.to_string(),
            layer1_prompt: Default::default(),
            layer1_pinned_skills: Vec::new(),
            layer1_available_skills: Vec::new(),
            layer1_direct_tools: Vec::new(),
            layer1_deferred_tool_catalog: Vec::new(),
            layer1_output_schema: None,
            reasoning_effort: model_ref.reasoning_effort,
            stream_mode: StreamMode::BufferedGated,
            stream_gen: 1,
            layer2_core_profile: CoreProfile::default(),
            layer2_host_truth_baseline: Value::Object(Default::default()),
            layer2_session_context: None,
            compaction_summary: None,
            layer3_messages: vec![ProjectedMessage {
                seq: 1,
                role: ProjectedRole::User,
                blocks: vec![ProjectedBlock::Text { text: prompt_body }],
                repair_id: None,
            }],
            estimated_input_tokens,
        };

        let mut session = match provider
            .open_session(SessionConfig {
                model: model.clone(),
                prompt_cache_key: None,
                cache_retention: CacheRetention::None,
            })
            .await
        {
            Ok(s) => s,
            Err(_) => break,
        };

        let overrides = borril_providers::ProviderRequestOverrides {
            max_output_tokens,
            ..Default::default()
        };
        let started = Instant::now();
        let mut stream = match session
            .stream_with_overrides(request, overrides, cancel.clone())
            .await
        {
            Ok(s) => s,
            Err(borril_providers::ProviderError::ContextOverflow { .. })
                if attempt + 1 < MAX_OVERFLOW_RETRIES =>
            {
                if slice.len() > 1 {
                    slice = &slice[slice.len() / 2..];
                }
                prompt_cap = (prompt_cap / 2).max(2_000);
                continue;
            }
            Err(_) => break,
        };

        let mut scrubber = FenceScrubber::with_reasoning_tags();
        let collected = collect_provider_stream(&mut stream, &mut scrubber, &cancel).await;
        total_usage.accumulate(&collected.usage);
        attempts.push(SummaryAttempt::since(started, collected.usage));
        let overflowed = matches!(
            collected.error,
            Some(borril_providers::ProviderError::ContextOverflow { .. })
        );
        let had_error = collected.cancelled || collected.error.is_some();

        if overflowed && attempt + 1 < MAX_OVERFLOW_RETRIES {
            if slice.len() > 1 {
                slice = &slice[slice.len() / 2..];
            }
            prompt_cap = (prompt_cap / 2).max(2_000);
            continue;
        }

        let trimmed = collected.text.trim();
        if !had_error && !trimmed.is_empty() {
            let out = CompactionSummaryOutput {
                summary: trimmed.to_string(),
                provider_id,
                model,
                usage: total_usage,
                used_fallback_digest: false,
            };
            return (out, attempts);
        }
        break;
    }

    let out = CompactionSummaryOutput {
        summary: deterministic_fallback_digest(entries_to_summarize, previous_summary),
        provider_id,
        model,
        usage: total_usage,
        used_fallback_digest: true,
    };
    (out, attempts)
}

pub fn deterministic_fallback_digest(
    entries: &[FrameEntry],
    previous_summary: Option<&str>,
) -> String {
    let mut header_lines = Vec::new();
    if let Some(prev) = previous_summary.map(str::trim).filter(|s| !s.is_empty()) {
        header_lines.push(format!(
            "## Prior Summary\n{}",
            truncate_chars_keep_tail(prev, 900)
        ));
    }

    let mut modified_files: BTreeSet<String> = BTreeSet::new();
    let mut read_files: BTreeSet<String> = BTreeSet::new();
    let mut recent_errors: Vec<String> = Vec::new();
    let mut artifact_refs: Vec<String> = Vec::new();
    for entry in entries {
        match &entry.kind {
            FrameEntryKind::AssistantToolCalls { calls, .. } => {
                for call in calls {
                    if let Some(path) = call.args.get("path").and_then(Value::as_str) {
                        match call.tool_name.as_str() {
                            "write" | "edit" | "edit_lines" | "multi_edit" | "multi_edit_lines" => {
                                modified_files.insert(path.to_string());
                            }
                            "read" => {
                                read_files.insert(path.to_string());
                            }
                            _ => {}
                        }
                    }
                }
            }
            FrameEntryKind::ToolResult(res) => {
                if res.is_error {
                    recent_errors.push(format!(
                        "- {} error: {}",
                        res.tool_name,
                        truncate_chars(&compact_value(&res.content), 160)
                    ));
                }
                if let Some(obj) = res.content.as_object()
                    && let Some(id) = obj
                        .get("spilled_to_artifact")
                        .or_else(|| {
                            (obj.get("compacted_observation").and_then(Value::as_bool)
                                == Some(true))
                            .then(|| obj.get("artifact_id"))
                            .flatten()
                        })
                        .and_then(Value::as_str)
                {
                    artifact_refs.push(format!("- `{id}` ({})", res.tool_name));
                }
            }
            _ => {}
        }
    }

    if !modified_files.is_empty() || !read_files.is_empty() {
        let mut section = String::from("## Files & State");
        if !modified_files.is_empty() {
            let list: Vec<&str> = modified_files.iter().map(String::as_str).take(16).collect();
            section.push_str(&format!("\n- Modified: {}", list.join(", ")));
        }
        let only_read: Vec<&str> = read_files
            .difference(&modified_files)
            .map(String::as_str)
            .take(12)
            .collect();
        if !only_read.is_empty() {
            section.push_str(&format!("\n- Read: {}", only_read.join(", ")));
        }
        header_lines.push(section);
    }

    if !recent_errors.is_empty() {
        let start = recent_errors.len().saturating_sub(4);
        header_lines.push(format!(
            "## Recent Errors\n{}",
            recent_errors[start..].join("\n")
        ));
    }

    if !artifact_refs.is_empty() {
        let start = artifact_refs.len().saturating_sub(8);
        header_lines.push(format!(
            "## Recoverable Bookmarks\n{}",
            artifact_refs[start..].join("\n")
        ));
    }

    header_lines.push(format!(
        "## Recent Activity (compacted {} entries, newest preserved):",
        entries.len()
    ));
    let header = header_lines.join("\n");
    let remaining_budget = MAX_FALLBACK_SUMMARY_CHARS.saturating_sub(header.chars().count() + 1);

    let mut kept_newest_rev = Vec::new();
    let mut used_chars = 0usize;
    for entry in entries.iter().rev() {
        let Some(line) = format_entry_line(entry, MAX_ENTRY_SNIPPET_CHARS) else {
            continue;
        };
        let line_len = line.chars().count() + 1;
        if used_chars + line_len > remaining_budget && !kept_newest_rev.is_empty() {
            break;
        }
        used_chars += line_len;
        kept_newest_rev.push(line);
    }
    kept_newest_rev.reverse();

    if kept_newest_rev.is_empty() {
        return truncate_chars(&header, MAX_FALLBACK_SUMMARY_CHARS);
    }
    let mut out = header;
    for line in kept_newest_rev {
        out.push('\n');
        out.push_str(&line);
    }
    truncate_chars_keep_tail(&out, MAX_FALLBACK_SUMMARY_CHARS)
}

fn render_compaction_prompt_capped(
    entries: &[FrameEntry],
    previous_summary: Option<&str>,
    max_chars: usize,
) -> String {
    let mut sections = Vec::new();
    let prev_budget = (max_chars / 4).max(1_000);
    let mut used = 0usize;
    if let Some(prev) = previous_summary.map(str::trim).filter(|s| !s.is_empty()) {
        let prev_block = format!(
            "Existing summary so far:\n{}",
            truncate_chars_keep_tail(prev, prev_budget)
        );
        used += prev_block.chars().count() + 2;
        sections.push(prev_block);
    }

    let heading = "New entries to incorporate into the updated summary (preserve decisions, identifiers, tool outcomes, and remaining work):\n";
    let transcript_budget = max_chars.saturating_sub(used + heading.chars().count() + 64);

    let mut kept_rev = Vec::new();
    let mut kept_chars = 0usize;
    let mut omitted = 0usize;
    for entry in entries.iter().rev() {
        let Some(line) = format_entry_line(entry, MAX_TRANSCRIPT_ENTRY_CHARS) else {
            continue;
        };
        let len = line.chars().count() + 1;
        if kept_chars + len > transcript_budget && !kept_rev.is_empty() {
            omitted += 1;
            continue;
        }
        kept_chars += len;
        kept_rev.push(line);
    }
    kept_rev.reverse();

    let mut body = String::from(heading);
    if omitted > 0 {
        body.push_str(&format!(
            "[... {omitted} older entries omitted to fit compaction prompt budget ...]\n"
        ));
    }
    body.push_str(&kept_rev.join("\n"));
    sections.push(body);
    sections.join("\n\n")
}

fn format_entry_line(entry: &FrameEntry, max_chars: usize) -> Option<String> {
    let body = match &entry.kind {
        FrameEntryKind::UserInput { payload, .. } => {
            let stamp = entry
                .metadata
                .stamp
                .as_deref()
                .map(|s| format!("{s} "))
                .unwrap_or_default();
            format!(
                "user: {stamp}{}",
                truncate_chars(&compact_value(payload), max_chars)
            )
        }
        FrameEntryKind::AssistantText { text, .. } => {
            format!("assistant: {}", truncate_chars(text.trim(), max_chars))
        }
        FrameEntryKind::AssistantToolCalls { text, calls, .. } => {
            let formatted_calls: Vec<String> = calls
                .iter()
                .map(|c| {
                    let args_str = truncate_chars(&c.args.to_string(), MAX_TOOL_ARGS_SNIPPET_CHARS);
                    format!("{}({args_str})", c.tool_name)
                })
                .collect();
            let prefix = text
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(|t| format!("{} ", truncate_chars(t, max_chars / 2)))
                .unwrap_or_default();
            format!(
                "assistant_tools: {prefix}[{}]",
                truncate_chars(&formatted_calls.join(", "), max_chars)
            )
        }
        FrameEntryKind::ToolResult(res) => {
            let status = if res.is_error { "error" } else { "ok" };
            format!(
                "tool_result({} {}): {}",
                res.tool_name,
                status,
                truncate_chars(&compact_value(&res.content), max_chars)
            )
        }
        FrameEntryKind::HostTruthDiff { diff } => {
            format!(
                "host_truth_diff: {}",
                truncate_chars(&diff.to_string(), max_chars)
            )
        }
        FrameEntryKind::NotebookDiff { path, rev, diff } => {
            let rev_part = rev
                .as_deref()
                .map(|r| format!(" rev={r}"))
                .unwrap_or_default();
            format!(
                "notebook_diff({path}{rev_part}): {}",
                truncate_chars(diff.trim(), max_chars)
            )
        }
        FrameEntryKind::ProfilePatchNotice { patch } => {
            format!(
                "profile_patch: {}",
                truncate_chars(&serde_json::to_string(patch).unwrap_or_default(), max_chars)
            )
        }
        FrameEntryKind::SystemNotice { text } => {
            format!("notice: {}", truncate_chars(text.trim(), max_chars))
        }
        FrameEntryKind::ContextEdit { .. }
        | FrameEntryKind::Rewind { .. }
        | FrameEntryKind::Redo { .. }
        | FrameEntryKind::EpochContext { .. } => return None,
        FrameEntryKind::RecalledContext { fragments } => {
            let text: Vec<&str> = fragments.iter().map(|f| f.text.trim()).collect();
            format!(
                "recalled_memory: {}",
                truncate_chars(&text.join(" "), max_chars)
            )
        }
    };
    Some(format!("#{} {}", entry.seq, body))
}

fn compact_value(val: &Value) -> String {
    match val {
        Value::String(s) => s.trim().to_string(),
        other => other.to_string(),
    }
}

fn truncate_chars(input: &str, max_chars: usize) -> String {
    if input.chars().count() <= max_chars {
        return input.to_string();
    }
    let mut out: String = input.chars().take(max_chars.saturating_sub(3)).collect();
    out.push_str("...");
    out
}

fn truncate_chars_keep_tail(input: &str, max_chars: usize) -> String {
    let total = input.chars().count();
    if total <= max_chars {
        return input.to_string();
    }
    let keep = max_chars.saturating_sub(3);
    let tail: String = input.chars().skip(total - keep).collect();
    format!("...{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use borril_kernel::{EntryMetadata, StopReason};
    use borril_providers::{ProviderError, ScriptedProvider};
    use serde_json::json;

    fn sample_entries() -> Vec<FrameEntry> {
        vec![
            FrameEntry {
                seq: 1,
                turn_id: "t1".into(),
                kind: FrameEntryKind::UserInput {
                    port_id: "ask".into(),
                    payload: json!({ "message": "Track projectile range formula" }),
                    attachments: Vec::new(),
                },
                metadata: EntryMetadata::default(),
            },
            FrameEntry {
                seq: 2,
                turn_id: "t1".into(),
                kind: FrameEntryKind::AssistantText {
                    text: "Range is v^2 sin(2 theta) / g.".into(),
                    reasoning_blocks: Vec::new(),
                },
                metadata: EntryMetadata::default(),
            },
        ]
    }

    #[tokio::test]
    async fn a_reservation_covers_a_utility_model_that_costs_more() {
        let model = |name: &str| ModelRef {
            provider: "mock".into(),
            model: name.into(),
            reasoning_effort: None,
        };
        let price = |usd| borril_providers::ModelPricing {
            input_per_mtok_usd: usd,
            output_per_mtok_usd: usd,
            ..borril_providers::ModelPricing::FREE
        };
        let pricing = Arc::new(PricingRegistry::default());
        pricing.register("cheap", price(1.0));
        pricing.register("dear", price(10.0));
        let reserved = async |conversation: &str, utility: &str| {
            let gate = SpendGate {
                budget: Arc::new(borril_kernel::ExecutionTreeBudget::with_spend_cap(
                    10,
                    Some(100_000),
                    0,
                )),
                pricing: pricing.clone(),
                limit: borril_kernel::SpendLimit::Cap,
            };
            let outcome = reserve_compaction_spend(
                &gate,
                &model(conversation),
                &model(utility),
                20_000,
                1_000,
                2,
                &CancellationToken::new(),
            )
            .await;
            matches!(outcome, CompactionReserveOutcome::Reserved(_))
        };
        assert!(reserved("cheap", "cheap").await);
        assert!(!reserved("cheap", "dear").await);
        assert!(!reserved("dear", "cheap").await);
    }

    #[tokio::test]
    async fn compaction_uses_cache_retention_none_and_scrubs_output() {
        let provider = Arc::new(ScriptedProvider::new(
            "utility",
            vec![vec![
                ProviderEvent::TextDelta(
                    "<think>internal</think>Summary: projectile range.".into(),
                ),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage {
                        input_tokens: 40,
                        output_tokens: 12,
                        ..Default::default()
                    },
                },
            ]],
        ));
        let model_ref = ModelRef {
            provider: "utility".into(),
            model: "mini-1".into(),
            reasoning_effort: None,
        };
        let out = run_compaction_summary(
            provider.clone(),
            &model_ref,
            None,
            &sample_entries(),
            None,
            None,
            None,
            CancellationToken::new(),
        )
        .await;

        assert!(!out.used_fallback_digest);
        assert_eq!(out.summary, "Summary: projectile range.");
        assert_eq!(out.usage.input_tokens, 40);
        let cfgs = provider.seen_session_configs();
        assert_eq!(cfgs.len(), 1);
        assert_eq!(cfgs[0].cache_retention, CacheRetention::None);
        assert_eq!(cfgs[0].prompt_cache_key, None);
    }

    #[tokio::test]
    async fn compaction_falls_back_deterministically_on_provider_error() {
        let provider = Arc::new(ScriptedProvider::new(
            "utility",
            vec![vec![ProviderEvent::Error(
                ProviderError::TransientNetwork {
                    detail: "offline".into(),
                },
            )]],
        ));
        let model_ref = ModelRef {
            provider: "utility".into(),
            model: "mini-1".into(),
            reasoning_effort: None,
        };
        let out = run_compaction_summary(
            provider,
            &model_ref,
            None,
            &sample_entries(),
            Some("Earlier goal: study mechanics."),
            None,
            None,
            CancellationToken::new(),
        )
        .await;

        assert!(out.used_fallback_digest);
        assert!(out.summary.contains("Earlier goal: study mechanics."));
        assert!(out.summary.contains("Track projectile range formula"));
        assert!(out.summary.contains("Range is v^2 sin(2 theta) / g."));
    }

    fn conversation_request() -> ProjectedRequest {
        ProjectedRequest {
            layer1_persona: "Tutor".into(),
            layer1_prompt: Default::default(),
            layer1_pinned_skills: Vec::new(),
            layer1_available_skills: Vec::new(),
            layer1_direct_tools: Vec::new(),
            layer1_deferred_tool_catalog: Vec::new(),
            layer1_output_schema: None,
            layer2_core_profile: CoreProfile::default(),
            layer2_host_truth_baseline: Value::Null,
            layer2_session_context: None,
            compaction_summary: None,
            layer3_messages: vec![ProjectedMessage {
                seq: 1,
                role: ProjectedRole::User,
                blocks: vec![ProjectedBlock::Text {
                    text: "Summarize please".into(),
                }],
                repair_id: None,
            }],
            stream_mode: StreamMode::LiveText,
            stream_gen: 1,
            reasoning_effort: None,
            estimated_input_tokens: 0,
        }
    }

    fn cached_session() -> SessionConfig {
        SessionConfig {
            model: "main-1".into(),
            prompt_cache_key: Some("tutor:user42".into()),
            cache_retention: CacheRetention::Standard,
        }
    }

    #[tokio::test]
    async fn cached_compaction_reuses_the_conversation_session_and_extracts_the_summary() {
        let provider = Arc::new(ScriptedProvider::new(
            "main",
            vec![vec![
                ProviderEvent::TextDelta("Notes first.\n<summary>\nGoal: range formula.\n".into()),
                ProviderEvent::TextDelta("</summary> trailing".into()),
                ProviderEvent::Completed {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage {
                        input_tokens: 900,
                        cached_read_tokens: 880,
                        output_tokens: 20,
                        ..Default::default()
                    },
                },
            ]],
        ));
        let request = conversation_request();
        let out = run_cached_compaction(
            provider.clone(),
            cached_session(),
            request.clone(),
            None,
            CancellationToken::new(),
        )
        .await
        .expect("summary");

        assert_eq!(out.summary, "Goal: range formula.");
        assert_eq!(out.usage.cached_read_tokens, 880);
        let cfgs = provider.seen_session_configs();
        assert_eq!(cfgs.len(), 1);
        assert_eq!(cfgs[0].model, "main-1");
        assert_eq!(cfgs[0].prompt_cache_key.as_deref(), Some("tutor:user42"));
        assert_eq!(cfgs[0].cache_retention, CacheRetention::Standard);
        assert_eq!(provider.seen_requests(), vec![request]);
    }

    #[tokio::test]
    async fn cached_compaction_reports_a_tool_call_without_text_as_no_summary() {
        let provider = Arc::new(ScriptedProvider::new(
            "main",
            vec![vec![
                ProviderEvent::ToolCallStarted {
                    index: 0,
                    call_id: "c1".into(),
                    name: "lookup".into(),
                },
                ProviderEvent::Completed {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage::default(),
                },
            ]],
        ));
        let err = run_cached_compaction(
            provider,
            cached_session(),
            conversation_request(),
            None,
            CancellationToken::new(),
        )
        .await
        .expect_err("no summary");
        assert!(matches!(err.error, CachedCompactionError::NoSummary(_)));
    }

    #[tokio::test]
    async fn cached_compaction_reports_context_overflow() {
        let provider = Arc::new(ScriptedProvider::new(
            "main",
            vec![vec![ProviderEvent::Error(ProviderError::ContextOverflow {
                limit_tokens: None,
                detail: "too long".into(),
            })]],
        ));
        let err = run_cached_compaction(
            provider,
            cached_session(),
            conversation_request(),
            None,
            CancellationToken::new(),
        )
        .await
        .expect_err("overflow");
        assert_eq!(err.error, CachedCompactionError::ContextOverflow);
    }

    #[test]
    fn summary_extraction_tolerates_missing_or_unclosed_tags() {
        assert_eq!(extract_summary("plain text"), "plain text");
        assert_eq!(extract_summary("<summary> open ended"), "open ended");
        assert_eq!(extract_summary("x <summary>a</summary> y"), "a");
    }

    fn answered_state() -> InstanceState {
        let template = crate::agent_def::AgentDef::new("agent")
            .model("scripted/big")
            .into_template_spec(&HashMap::new(), None)
            .unwrap();
        let mut state = InstanceState::new(
            InstanceId::new("agent", "one"),
            Arc::new(template),
            1,
            Arc::new(borril_kernel::ExecutionTreeBudget::new(50)),
            false,
        );
        for entry in sample_entries() {
            state.frame.push(entry.turn_id, entry.kind, entry.metadata);
        }
        state
    }

    fn call(provider: &str, model: &str) -> LastModelCall {
        LastModelCall {
            provider: provider.into(),
            model: model.into(),
            started_at_ms: 1_000,
        }
    }

    #[test]
    fn only_the_model_that_answered_last_has_the_conversation_cached() {
        let state = answered_state();
        let last = call("scripted", "big");
        let cached = |provider, model| conversation_cached_at(&state, Some(&last), provider, model);
        assert_eq!(cached("scripted", "big"), Some(1_000));
        assert_eq!(cached("scripted", "small"), None);
        assert_eq!(cached("other", "big"), None);
        assert_eq!(
            conversation_cached_at(&state, None, "scripted", "big"),
            None
        );
    }

    #[test]
    fn a_rewritten_conversation_is_not_cached_until_the_next_reply() {
        let last = call("scripted", "big");
        for rewrite in [
            FrameEntryKind::EpochContext {
                checkpoint_seq: 1,
                text: "Earlier: a formula.".into(),
            },
            FrameEntryKind::ContextEdit {
                target_seq: 1,
                replacement: None,
            },
        ] {
            let mut state = answered_state();
            state.frame.push("t1", rewrite, EntryMetadata::default());
            let cached = |state: &InstanceState| {
                conversation_cached_at(state, Some(&last), "scripted", "big")
            };
            assert_eq!(cached(&state), None);
            state.frame.push(
                "t2",
                FrameEntryKind::AssistantText {
                    text: "Yes.".into(),
                    reasoning_blocks: Vec::new(),
                },
                EntryMetadata::default(),
            );
            assert_eq!(cached(&state), Some(1_000));
        }
    }

    #[test]
    fn a_model_call_is_cached_from_its_start_once_its_reply_is_complete() {
        let mut calls = ModelCallTracker::since(Some(call("scripted", "small")));
        calls.started(1, call("scripted", "big"));
        assert_eq!(calls.last, Some(call("scripted", "small")));
        calls.completed(7);
        assert_eq!(calls.last, Some(call("scripted", "small")));
        calls.completed(1);
        assert_eq!(calls.last, Some(call("scripted", "big")));
    }

    #[test]
    fn transcript_cap_follows_the_model_window() {
        assert_eq!(transcript_prompt_cap(None), MIN_COMPACTION_PROMPT_CHARS);
        assert_eq!(
            transcript_prompt_cap(Some(10_000)),
            MIN_COMPACTION_PROMPT_CHARS
        );
        assert_eq!(transcript_prompt_cap(Some(100_000)), 200_000);
        assert_eq!(
            transcript_prompt_cap(Some(1_000_000)),
            MAX_COMPACTION_PROMPT_CHARS
        );
    }
}
