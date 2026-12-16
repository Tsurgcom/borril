use crate::stream::FenceScrubber;
use borril_kernel::{
    CoreProfile, FrameEntry, FrameEntryKind, ModelRef, ProjectedBlock, ProjectedMessage,
    ProjectedRequest, ProjectedRole, StreamMode, TokenUsage,
};
use borril_providers::{CacheRetention, ModelProvider, ProviderEvent, SessionConfig};
use futures::StreamExt;
use serde_json::Value;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// How a compaction requested with [`BorrilRuntime::compact`](crate::BorrilRuntime::compact) ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionStatus {
    /// The older history was replaced by a summary.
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
    /// The history sequence number the summary covers, after the request finished.
    pub checkpoint_seq: u64,
    /// Why the summary failed, when `status` is `Failed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

const COMPACTION_SYSTEM_PROMPT: &str = "\
You are a context compaction summarizer. Condense the prior conversation history into a concise, \
factual handoff summary that allows the agent to seamlessly continue its work. \
Preserve: user goals, progress and key decisions, exact identifiers/paths/numbers, tool calls and outcomes, \
and remaining work / next steps. \
Do not invent facts. Output plain text only.";

const MAX_ENTRY_SNIPPET_CHARS: usize = 240;
const MAX_TOOL_ARGS_SNIPPET_CHARS: usize = 400;
const MAX_TRANSCRIPT_ENTRY_CHARS: usize = 4_000;
const MAX_FALLBACK_SUMMARY_CHARS: usize = 3_500;
const MIN_COMPACTION_PROMPT_CHARS: usize = 48_000;
const MAX_COMPACTION_PROMPT_CHARS: usize = 300_000;
const MAX_OVERFLOW_RETRIES: usize = 3;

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
) -> Result<CompactionSummaryOutput, CachedCompactionError> {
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
            return Err(CachedCompactionError::ContextOverflow);
        }
        Err(e) => return Err(CachedCompactionError::Provider(e.to_string())),
    };
    let mut scrubber = FenceScrubber::with_reasoning_tags();
    let mut collected = String::new();
    let mut usage = TokenUsage::default();
    let mut called_tool = false;
    loop {
        let next = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(CachedCompactionError::Cancelled),
            ev = stream.next() => ev,
        };
        let Some(ev) = next else {
            break;
        };
        match ev {
            ProviderEvent::TextDelta(chunk) => collected.push_str(&scrubber.push(&chunk)),
            ProviderEvent::Usage(u) => usage = u,
            ProviderEvent::Completed { usage: u, .. } => {
                usage = u;
                break;
            }
            ProviderEvent::Error(borril_providers::ProviderError::ContextOverflow { .. }) => {
                return Err(CachedCompactionError::ContextOverflow);
            }
            ProviderEvent::Error(e) => return Err(CachedCompactionError::Provider(e.to_string())),
            ProviderEvent::ToolCallStarted { .. } | ProviderEvent::ToolCallReady { .. } => {
                called_tool = true;
            }
            _ => {}
        }
    }
    collected.push_str(&scrubber.finish());
    let summary = extract_summary(&collected);
    if summary.is_empty() {
        let detail = if called_tool {
            "the model called a tool instead of writing a summary"
        } else {
            "the response was empty"
        };
        return Err(CachedCompactionError::NoSummary(detail.into()));
    }
    Ok(CompactionSummaryOutput {
        summary,
        provider_id,
        model,
        usage,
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
    let provider_id = provider.id().to_string();
    let model = model_ref.model.clone();

    let mut slice = entries_to_summarize;
    let mut prompt_cap = transcript_prompt_cap(context_window);
    let mut total_usage = TokenUsage::default();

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
        let mut collected = String::new();
        let mut usage = TokenUsage::default();
        let mut overflowed = false;
        let mut had_error = false;

        loop {
            let next_ev = tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    had_error = true;
                    break;
                }
                ev = stream.next() => ev,
            };
            let Some(ev) = next_ev else {
                break;
            };
            match ev {
                ProviderEvent::TextDelta(chunk) => {
                    collected.push_str(&scrubber.push(&chunk));
                }
                ProviderEvent::Usage(u) => {
                    usage = u;
                }
                ProviderEvent::Completed { usage: final_u, .. } => {
                    usage = final_u;
                    break;
                }
                ProviderEvent::Error(borril_providers::ProviderError::ContextOverflow {
                    ..
                }) => {
                    overflowed = true;
                    had_error = true;
                    break;
                }
                ProviderEvent::Error(_) => {
                    had_error = true;
                    break;
                }
                _ => {}
            }
        }
        collected.push_str(&scrubber.finish());
        total_usage.accumulate(&usage);

        if overflowed && attempt + 1 < MAX_OVERFLOW_RETRIES {
            if slice.len() > 1 {
                slice = &slice[slice.len() / 2..];
            }
            prompt_cap = (prompt_cap / 2).max(2_000);
            continue;
        }

        let trimmed = collected.trim();
        if !had_error && !trimmed.is_empty() {
            return CompactionSummaryOutput {
                summary: trimmed.to_string(),
                provider_id,
                model,
                usage: total_usage,
                used_fallback_digest: false,
            };
        }
        break;
    }

    CompactionSummaryOutput {
        summary: deterministic_fallback_digest(entries_to_summarize, previous_summary),
        provider_id,
        model,
        usage: total_usage,
        used_fallback_digest: true,
    }
}

pub fn deterministic_fallback_digest(
    entries: &[FrameEntry],
    previous_summary: Option<&str>,
) -> String {
    let mut header_lines = Vec::new();
    if let Some(prev) = previous_summary.map(str::trim).filter(|s| !s.is_empty()) {
        header_lines.push(format!(
            "Previous summary: {}",
            truncate_chars_keep_tail(prev, 900)
        ));
    }
    header_lines.push(format!(
        "Compacted {} conversation entries (newest preserved):",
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
        assert!(matches!(err, CachedCompactionError::NoSummary(_)));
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
        assert_eq!(err, CachedCompactionError::ContextOverflow);
    }

    #[test]
    fn summary_extraction_tolerates_missing_or_unclosed_tags() {
        assert_eq!(extract_summary("plain text"), "plain text");
        assert_eq!(extract_summary("<summary> open ended"), "open ended");
        assert_eq!(extract_summary("x <summary>a</summary> y"), "a");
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
