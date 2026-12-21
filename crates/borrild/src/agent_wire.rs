//! What of an instance's [`AgentEvent`]s the `agent.event` notification carries.
//!
//! Every wire client, observers included, is shown no more than the `turn.*` and `tool.*`
//! notifications showed the host, and text that came from another connection is cleaned
//! before it reaches anyone's terminal.

use crate::methods::Notification;
use borril_kernel::{DialogAnswer, JUDGE_INTERACTION_KIND, PendingInteraction, TurnOutcome};
use borril_runtime::{AgentEvent, AttachmentSummary, MessageSource};
use serde_json::{Value, json};

/// The most characters of a client's label that other clients are shown.
pub(crate) const MAX_LABEL_CHARS: usize = 64;

/// Returns the event as wire clients may see it, or `None` when they must not see it.
///
/// A judge's wait is the instance's own state, never a question for a person, so neither
/// its suspension nor a turn that ends on it is relayed. Labels, message text and
/// attachment names that another connection wrote lose their control characters, and
/// labels and names are capped at 64 characters.
pub fn wire_agent_event(event: AgentEvent) -> Option<AgentEvent> {
    match event {
        AgentEvent::Suspended {
            ref interaction, ..
        } if is_judge_wait(interaction) => None,
        AgentEvent::TurnFinished {
            outcome: TurnOutcome::Suspended {
                ref interaction, ..
            },
            ..
        } if is_judge_wait(interaction) => None,
        AgentEvent::InteractionAnswered {
            turn_id,
            interaction_id,
            approved,
            answers,
            by,
            principal,
        } => Some(AgentEvent::InteractionAnswered {
            turn_id,
            interaction_id,
            approved,
            answers: answers.map(|answers| {
                answers
                    .into_iter()
                    .map(|a| DialogAnswer {
                        question_id: clean_label(&a.question_id),
                        selected: a.selected.iter().map(|s| clean_label(s)).collect(),
                        text: a.text.map(|t| strip_controls(&t, true)),
                    })
                    .collect()
            }),
            by: by.map(|by| clean_label(&by)),
            principal: principal.map(|p| strip_controls(&p, false)),
        }),
        AgentEvent::UserMessage {
            turn_id,
            text,
            attachments,
            source,
            steer,
        } => Some(AgentEvent::UserMessage {
            turn_id,
            text: strip_controls(&text, true),
            attachments: attachments
                .into_iter()
                .map(|a| AttachmentSummary {
                    kind: clean_label(&a.kind),
                    media_type: a.media_type.map(|m| clean_label(&m)),
                    filename: a.filename.map(|f| clean_label(&f)),
                })
                .collect(),
            source: match source {
                MessageSource::Host { by, principal } => MessageSource::Host {
                    by: by.map(|by| clean_label(&by)),
                    principal: principal.map(|p| strip_controls(&p, false)),
                },
                MessageSource::Client { by, principal } => MessageSource::Client {
                    by: by.map(|by| clean_label(&by)),
                    principal: principal.map(|p| strip_controls(&p, false)),
                },
                MessageSource::Agent { from } => MessageSource::Agent {
                    from: clean_label(&from),
                },
                other @ (MessageSource::Schedule | MessageSource::Proactive) => other,
            },
            steer,
        }),
        AgentEvent::FileSent {
            turn_id,
            call_id,
            artifact_id,
            path,
            filename,
            media_type,
            encoding,
            byte_len,
            sha256,
            caption,
        } => Some(AgentEvent::FileSent {
            turn_id,
            call_id,
            artifact_id,
            path: strip_controls(&path, false),
            filename: clean_label(&filename),
            media_type: clean_label(&media_type),
            encoding: clean_label(&encoding),
            byte_len,
            sha256,
            caption: caption.map(|c| strip_controls(&c, true)),
        }),
        event @ (AgentEvent::TurnStarted { .. }
        | AgentEvent::MessageStart { .. }
        | AgentEvent::MessageDelta { .. }
        | AgentEvent::MessageEnd { .. }
        | AgentEvent::ReasoningDelta { .. }
        | AgentEvent::ToolCallArgsDelta { .. }
        | AgentEvent::ToolCallStarted { .. }
        | AgentEvent::ToolCallProgress { .. }
        | AgentEvent::ToolCallFinished { .. }
        | AgentEvent::Usage { .. }
        | AgentEvent::Retrying { .. }
        | AgentEvent::CompactionStarted { .. }
        | AgentEvent::Compaction { .. }
        | AgentEvent::CompactionFailed { .. }
        | AgentEvent::SubagentProgress { .. }
        | AgentEvent::StreamReset { .. }
        | AgentEvent::Suspended { .. }
        | AgentEvent::ToolJudged { .. }
        | AgentEvent::TurnFinished { .. }
        | AgentEvent::Gap { .. }
        | AgentEvent::TurnsUndone { .. }
        | AgentEvent::TurnsRedone { .. }
        | AgentEvent::PermissionModeChanged { .. }) => Some(event),
    }
}

/// Returns the event as a 0.15 connection saw it: no principal, and every message from a
/// connection sourced as the host.
pub(crate) fn previous_agent_event(event: AgentEvent) -> AgentEvent {
    match event {
        AgentEvent::UserMessage {
            turn_id,
            text,
            attachments,
            source,
            steer,
        } => AgentEvent::UserMessage {
            turn_id,
            text,
            attachments,
            source: match source {
                MessageSource::Host { by, .. } | MessageSource::Client { by, .. } => {
                    MessageSource::Host {
                        by,
                        principal: None,
                    }
                }
                other => other,
            },
            steer,
        },
        AgentEvent::InteractionAnswered {
            turn_id,
            interaction_id,
            approved,
            answers,
            by,
            ..
        } => AgentEvent::InteractionAnswered {
            turn_id,
            interaction_id,
            approved,
            answers,
            by,
            principal: None,
        },
        other => other,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AgentDelivery {
    Delta,
    Ephemeral,
    Reliable,
}

fn compaction_reason_label(reason: borril_kernel::CompactionReason) -> &'static str {
    match reason {
        borril_kernel::CompactionReason::Threshold => "threshold",
        borril_kernel::CompactionReason::Overflow => "overflow",
        borril_kernel::CompactionReason::Background => "background",
        borril_kernel::CompactionReason::Idle => "idle",
        borril_kernel::CompactionReason::Manual => "manual",
    }
}

/// Returns whether `event` has a structured notification for wire clients.
pub(crate) fn has_agent_notification(event: &AgentEvent) -> bool {
    matches!(
        event,
        AgentEvent::ToolCallArgsDelta { .. }
            | AgentEvent::ToolCallProgress { .. }
            | AgentEvent::Usage { .. }
            | AgentEvent::Retrying { .. }
            | AgentEvent::CompactionStarted { .. }
            | AgentEvent::Compaction { .. }
            | AgentEvent::CompactionFailed { .. }
            | AgentEvent::FileSent { .. }
    )
}

pub(crate) fn format_agent_event(
    instance_id: &str,
    event: AgentEvent,
    event_seq: u64,
    stream_seq: u64,
    pricing: &borril_providers::PricingRegistry,
) -> Option<(&'static str, Value, AgentDelivery)> {
    let (method, mut payload, delivery) = match event {
        AgentEvent::ToolCallArgsDelta {
            turn_id,
            call_id,
            tool_name,
            index,
            stream_gen,
            delta,
        } => (
            Notification::ToolArgsDelta.name(),
            json!({
                "turn_id": turn_id,
                "call_id": call_id,
                "tool_name": tool_name,
                "index": index,
                "stream_gen": stream_gen,
                "args_delta": delta,
            }),
            AgentDelivery::Delta,
        ),
        AgentEvent::ToolCallProgress {
            turn_id,
            call_id,
            tool_name,
            progress,
            ..
        } => (
            Notification::ToolProgress.name(),
            json!({
                "turn_id": turn_id,
                "call_id": call_id,
                "tool_name": tool_name,
                "message": progress.message,
                "data": progress.data,
            }),
            AgentDelivery::Ephemeral,
        ),
        AgentEvent::Usage {
            turn_id,
            step_index,
            provider,
            model,
            usage,
            turn_spend,
            context,
            ..
        } => {
            let cost = pricing.calculate(&provider, &model, &usage);
            let mut payload = json!({
                "turn_id": turn_id,
                "step_index": step_index,
                "provider": provider,
                "model": model,
                "usage": usage,
                "cost": cost,
                "turn_spend": turn_spend,
            });
            if let Some(context) = context {
                payload["context"] = json!(context);
            }
            (
                Notification::ModelUsage.name(),
                payload,
                AgentDelivery::Reliable,
            )
        }
        AgentEvent::Retrying {
            turn_id,
            attempt,
            delay_ms,
            reason,
        } => (
            Notification::TurnRetrying.name(),
            json!({
                "turn_id": turn_id,
                "attempt": attempt,
                "delay_ms": delay_ms,
                "reason": reason,
            }),
            AgentDelivery::Reliable,
        ),
        AgentEvent::CompactionStarted { turn_id, reason } => (
            Notification::CompactionStarted.name(),
            json!({
                "turn_id": turn_id,
                "reason": compaction_reason_label(reason),
            }),
            AgentDelivery::Reliable,
        ),
        AgentEvent::Compaction {
            turn_id,
            reason,
            new_checkpoint_seq,
            degraded,
            summary_chars,
        } => (
            Notification::CompactionFinished.name(),
            json!({
                "turn_id": turn_id,
                "reason": compaction_reason_label(reason),
                "new_checkpoint_seq": new_checkpoint_seq,
                "degraded": degraded,
                "summary_chars": summary_chars,
            }),
            AgentDelivery::Reliable,
        ),
        AgentEvent::CompactionFailed {
            turn_id,
            reason,
            detail,
        } => (
            Notification::CompactionFailed.name(),
            json!({
                "turn_id": turn_id,
                "reason": compaction_reason_label(reason),
                "detail": detail,
            }),
            AgentDelivery::Reliable,
        ),
        AgentEvent::FileSent {
            turn_id,
            call_id,
            artifact_id,
            path,
            filename,
            media_type,
            encoding,
            byte_len,
            sha256,
            caption,
        } => {
            let mut body = json!({
                "turn_id": turn_id,
                "call_id": call_id,
                "artifact_id": artifact_id,
                "path": path,
                "filename": filename,
                "media_type": media_type,
                "encoding": encoding,
                "byte_len": byte_len,
                "sha256": sha256,
            });
            if let Some(caption) = caption {
                body["caption"] = json!(caption);
            }
            (Notification::FileSent.name(), body, AgentDelivery::Reliable)
        }
        AgentEvent::TurnStarted { .. }
        | AgentEvent::MessageStart { .. }
        | AgentEvent::MessageDelta { .. }
        | AgentEvent::MessageEnd { .. }
        | AgentEvent::ReasoningDelta { .. }
        | AgentEvent::ToolCallStarted { .. }
        | AgentEvent::ToolCallFinished { .. }
        | AgentEvent::SubagentProgress { .. }
        | AgentEvent::StreamReset { .. }
        | AgentEvent::Suspended { .. }
        | AgentEvent::ToolJudged { .. }
        | AgentEvent::TurnFinished { .. }
        | AgentEvent::Gap { .. }
        | AgentEvent::TurnsUndone { .. }
        | AgentEvent::TurnsRedone { .. }
        | AgentEvent::InteractionAnswered { .. }
        | AgentEvent::PermissionModeChanged { .. }
        | AgentEvent::UserMessage { .. } => return None,
    };
    payload["instance_id"] = json!(instance_id);
    payload["event_seq"] = json!(event_seq);
    payload["stream_seq"] = json!(stream_seq);
    Some((method, payload, delivery))
}

fn is_judge_wait(interaction: &PendingInteraction) -> bool {
    interaction.kind == JUDGE_INTERACTION_KIND
}

/// Cleans a label another connection chose: one line with no control characters, at most
/// [`MAX_LABEL_CHARS`] characters.
pub(crate) fn clean_label(label: &str) -> String {
    strip_controls(label, false)
        .chars()
        .take(MAX_LABEL_CHARS)
        .collect()
}

fn strip_controls(text: &str, keep_lines: bool) -> String {
    text.chars()
        .filter(|&c| match c {
            '\n' | '\t' => keep_lines,
            '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{200e}' | '\u{200f}' => false,
            c => !c.is_control(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use borril_kernel::state::ContextUsage;
    use borril_kernel::{
        CompactionReason, FailureCode, HeadMoveReport, JudgeDecision, JudgeVerdict, OnSteerPolicy,
        PermissionMode, TokenUsage,
    };
    use borril_runtime::{GapChannel, ToolProgress, TurnSpend};
    use serde_json::{Value, json};

    const GOLDENS: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/agent_event_wire.json"
    );

    fn interaction(kind: &str) -> PendingInteraction {
        PendingInteraction {
            interaction_id: "i1".into(),
            kind: kind.into(),
            prompt: "May I?".into(),
            payload: json!({ "call_id": "c1" }),
            on_steer: OnSteerPolicy::Keep,
        }
    }

    fn usage() -> TokenUsage {
        TokenUsage {
            input_tokens: 10,
            output_tokens: 5,
            ..TokenUsage::default()
        }
    }

    fn report() -> HeadMoveReport {
        HeadMoveReport {
            op_id: "op1".into(),
            marker_seq: 9,
            from_seq: 3,
            to_seq: 8,
            turn_ids: vec!["t1".into()],
            side_effects: vec![],
        }
    }

    fn every_variant() -> Vec<(&'static str, AgentEvent)> {
        let t = || "t1".to_string();
        vec![
            (
                "turn_started",
                AgentEvent::TurnStarted {
                    turn_id: t(),
                    port_id: "chat".into(),
                },
            ),
            (
                "message_start",
                AgentEvent::MessageStart {
                    turn_id: t(),
                    item_id: "m1".into(),
                    stream_gen: 0,
                },
            ),
            (
                "message_delta",
                AgentEvent::MessageDelta {
                    turn_id: t(),
                    item_id: "m1".into(),
                    stream_gen: 0,
                    delta: "Hel".into(),
                },
            ),
            (
                "message_end",
                AgentEvent::MessageEnd {
                    turn_id: t(),
                    item_id: "m1".into(),
                    stream_gen: 0,
                    text: "Hello".into(),
                },
            ),
            (
                "reasoning_delta",
                AgentEvent::ReasoningDelta {
                    turn_id: t(),
                    item_id: "r1".into(),
                    stream_gen: 0,
                    delta: "Think".into(),
                },
            ),
            (
                "tool_call_args_delta",
                AgentEvent::ToolCallArgsDelta {
                    turn_id: t(),
                    call_id: "c1".into(),
                    tool_name: "read".into(),
                    index: 0,
                    stream_gen: 0,
                    delta: "{\"pa".into(),
                },
            ),
            (
                "tool_call_started",
                AgentEvent::ToolCallStarted {
                    turn_id: t(),
                    item_id: "tool_c1".into(),
                    call_id: "c1".into(),
                    tool_name: "read".into(),
                    args: json!({ "path": "a.txt" }),
                },
            ),
            (
                "tool_call_progress",
                AgentEvent::ToolCallProgress {
                    turn_id: t(),
                    item_id: "tool_c1".into(),
                    call_id: "c1".into(),
                    tool_name: "read".into(),
                    progress: ToolProgress::text("half way"),
                },
            ),
            (
                "tool_call_finished",
                AgentEvent::ToolCallFinished {
                    turn_id: t(),
                    item_id: "tool_c1".into(),
                    call_id: "c1".into(),
                    tool_name: "read".into(),
                    result: json!("contents"),
                    is_error: false,
                    duration_ms: 12,
                    details: Some(json!([{ "kind": "file", "path": "a.txt" }])),
                },
            ),
            (
                "usage",
                AgentEvent::Usage {
                    turn_id: t(),
                    step_index: 0,
                    provider: "scripted".into(),
                    model: "model".into(),
                    usage: usage(),
                    cost_usd: 0.5,
                    turn_spend: TurnSpend::default(),
                    context: Some(ContextUsage {
                        tokens: 100,
                        compaction_threshold: 800,
                        context_window: 1000,
                    }),
                },
            ),
            (
                "retrying",
                AgentEvent::Retrying {
                    turn_id: t(),
                    attempt: 1,
                    delay_ms: 500,
                    reason: "overloaded".into(),
                },
            ),
            (
                "compaction_started",
                AgentEvent::CompactionStarted {
                    turn_id: t(),
                    reason: CompactionReason::Threshold,
                },
            ),
            (
                "compaction",
                AgentEvent::Compaction {
                    turn_id: t(),
                    reason: CompactionReason::Manual,
                    new_checkpoint_seq: 7,
                    degraded: false,
                    summary_chars: 120,
                },
            ),
            (
                "compaction_failed",
                AgentEvent::CompactionFailed {
                    turn_id: String::new(),
                    reason: CompactionReason::Idle,
                    detail: "declined".into(),
                },
            ),
            (
                "subagent_progress",
                AgentEvent::SubagentProgress {
                    turn_id: t(),
                    subagent_id: "s1".into(),
                    status: "running".into(),
                },
            ),
            (
                "stream_reset",
                AgentEvent::StreamReset {
                    turn_id: t(),
                    stream_gen: 1,
                    reason: "retry".into(),
                },
            ),
            (
                "suspended",
                AgentEvent::Suspended {
                    turn_id: t(),
                    interaction: interaction("approval"),
                },
            ),
            (
                "tool_judged",
                AgentEvent::ToolJudged {
                    turn_id: t(),
                    call_id: "c1".into(),
                    tool_name: "write".into(),
                    decision: JudgeDecision {
                        verdict: JudgeVerdict::Approve,
                        reason: "the user asked for it".into(),
                        host_attached: true,
                    },
                },
            ),
            (
                "turn_finished",
                AgentEvent::TurnFinished {
                    turn_id: t(),
                    outcome: TurnOutcome::Completed {
                        output: json!("Hello"),
                        usage: usage(),
                    },
                },
            ),
            (
                "gap",
                AgentEvent::Gap {
                    missed: 3,
                    channel: GapChannel::Events,
                },
            ),
            ("turns_undone", AgentEvent::TurnsUndone { report: report() }),
            ("turns_redone", AgentEvent::TurnsRedone { report: report() }),
            (
                "interaction_answered",
                AgentEvent::InteractionAnswered {
                    turn_id: t(),
                    interaction_id: "i1".into(),
                    approved: true,
                    answers: None,
                    by: Some("left terminal".into()),
                    principal: Some("alice".into()),
                },
            ),
            (
                "interaction_answered_dialog",
                AgentEvent::InteractionAnswered {
                    turn_id: t(),
                    interaction_id: "ask_c1".into(),
                    approved: false,
                    answers: Some(vec![
                        DialogAnswer::choose("db", ["postgres"]).with_text("on port 5433"),
                    ]),
                    by: Some("left terminal".into()),
                    principal: None,
                },
            ),
            (
                "turn_finished_failed",
                AgentEvent::TurnFinished {
                    turn_id: t(),
                    outcome: TurnOutcome::Failed {
                        code: FailureCode::ModelFatal,
                        detail: "key revoked".into(),
                        usage: usage(),
                    },
                },
            ),
            (
                "turn_finished_suspended",
                AgentEvent::TurnFinished {
                    turn_id: t(),
                    outcome: TurnOutcome::Suspended {
                        interaction: interaction("approval"),
                        usage: usage(),
                    },
                },
            ),
            (
                "turn_finished_gate_failed",
                AgentEvent::TurnFinished {
                    turn_id: t(),
                    outcome: TurnOutcome::GateFailed {
                        last_draft: json!("draft"),
                        diagnostics: "not JSON".into(),
                        usage: usage(),
                    },
                },
            ),
            (
                "turn_finished_budget_exhausted",
                AgentEvent::TurnFinished {
                    turn_id: t(),
                    outcome: TurnOutcome::BudgetExhausted {
                        output: json!("Out of budget."),
                        usage: usage(),
                    },
                },
            ),
            (
                "user_message_schedule",
                AgentEvent::UserMessage {
                    turn_id: t(),
                    text: "Check the build".into(),
                    attachments: vec![],
                    source: MessageSource::Schedule,
                    steer: false,
                },
            ),
            (
                "user_message_proactive",
                AgentEvent::UserMessage {
                    turn_id: t(),
                    text: "Remind them".into(),
                    attachments: vec![],
                    source: MessageSource::Proactive,
                    steer: false,
                },
            ),
            (
                "user_message_agent_steer",
                AgentEvent::UserMessage {
                    turn_id: t(),
                    text: "Also this".into(),
                    attachments: vec![],
                    source: MessageSource::Agent {
                        from: "planner:ada".into(),
                    },
                    steer: true,
                },
            ),
            (
                "user_message_host",
                AgentEvent::UserMessage {
                    turn_id: t(),
                    text: "Hi".into(),
                    attachments: vec![],
                    source: MessageSource::Host {
                        by: None,
                        principal: None,
                    },
                    steer: false,
                },
            ),
            (
                "permission_mode_changed",
                AgentEvent::PermissionModeChanged {
                    mode: PermissionMode::Plan,
                },
            ),
            (
                "user_message",
                AgentEvent::UserMessage {
                    turn_id: t(),
                    text: "Fix the bug".into(),
                    attachments: vec![AttachmentSummary {
                        kind: "image".into(),
                        media_type: Some("image/png".into()),
                        filename: Some("shot.png".into()),
                    }],
                    source: MessageSource::Client {
                        by: Some("left terminal".into()),
                        principal: Some("alice".into()),
                    },
                    steer: false,
                },
            ),
            (
                "file_sent",
                AgentEvent::FileSent {
                    turn_id: t(),
                    call_id: "c1".into(),
                    artifact_id: "art_1".into(),
                    path: "%/report.md".into(),
                    filename: "report.md".into(),
                    media_type: "text/markdown; charset=utf-8".into(),
                    encoding: "utf-8".into(),
                    byte_len: 42,
                    sha256: "abc123".into(),
                    caption: Some("Summary report".into()),
                },
            ),
        ]
    }

    #[test]
    fn every_relayed_variant_keeps_its_wire_shape() {
        let actual: serde_json::Map<String, Value> = every_variant()
            .into_iter()
            .map(|(name, event)| {
                let relayed = wire_agent_event(event).expect("relayed");
                (name.to_string(), serde_json::to_value(relayed).unwrap())
            })
            .collect();
        let actual = Value::Object(actual);
        if std::env::var_os("BORRIL_BLESS").is_some() {
            std::fs::write(
                GOLDENS,
                serde_json::to_string_pretty(&actual).unwrap() + "\n",
            )
            .unwrap();
        }
        let expected: Value = serde_json::from_str(
            &std::fs::read_to_string(GOLDENS)
                .expect("run with BORRIL_BLESS=1 to write the goldens"),
        )
        .unwrap();
        assert_eq!(
            actual, expected,
            "an AgentEvent's wire shape changed: if that is deliberate, rerun with \
             BORRIL_BLESS=1 and update the Python SDK and the CLI"
        );
    }

    const DIALOG_GOLDENS: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/dialogs_wire.json"
    );

    #[test]
    fn every_interaction_keeps_the_dialog_clients_derive_from_it() {
        let interactions = vec![
            PendingInteraction {
                interaction_id: "approve_c1".into(),
                kind: borril_kernel::TOOL_APPROVAL_KIND.into(),
                prompt: "Approve tool 'write'?".into(),
                payload: json!({ "tool_name": "write", "call_id": "c1", "args": {"path": "a"} }),
                on_steer: OnSteerPolicy::Keep,
            },
            PendingInteraction {
                interaction_id: "plan_c3".into(),
                kind: borril_kernel::PLAN_APPROVAL_KIND.into(),
                prompt: "Approve this plan and leave plan mode?".into(),
                payload: json!({ "tool_name": "propose_plan", "call_id": "c3", "plan": "1. Edit" }),
                on_steer: OnSteerPolicy::Keep,
            },
            PendingInteraction {
                interaction_id: "ask_c4".into(),
                kind: borril_kernel::ASK_USER_KIND.into(),
                prompt: "Logo colour".into(),
                payload: json!({ "tool_name": "ask_user", "call_id": "c4", "dialog": {
                    "id": "ask_c4", "title": "Logo colour", "body": "",
                    "questions": [{"id": "colour", "text": "Which colour?",
                        "options": [{"id": "red", "label": "Red"}, {"id": "blue", "label": "Blue", "description": "Calm"}],
                        "multi_select": true, "allow_free_text": true, "recommended": "blue"}]
                }}),
                on_steer: OnSteerPolicy::Keep,
            },
            interaction(JUDGE_INTERACTION_KIND),
        ];
        let actual = Value::Array(
            interactions
                .into_iter()
                .map(|i| {
                    json!({
                        "interaction": i,
                        "dialog": borril_kernel::interaction_dialog(&i),
                    })
                })
                .collect(),
        );
        if std::env::var_os("BORRIL_BLESS").is_some() {
            std::fs::write(
                DIALOG_GOLDENS,
                serde_json::to_string_pretty(&actual).unwrap() + "\n",
            )
            .unwrap();
        }
        let expected: Value = serde_json::from_str(
            &std::fs::read_to_string(DIALOG_GOLDENS)
                .expect("run with BORRIL_BLESS=1 to write the goldens"),
        )
        .unwrap();
        assert_eq!(
            actual, expected,
            "a dialog derived from an interaction changed: if that is deliberate, rerun with \
             BORRIL_BLESS=1 and update interaction_dialog in the Python SDK, whose test reads \
             this file"
        );
    }

    #[test]
    fn the_broadcast_filter_matches_the_formatted_events() {
        let pricing = borril_providers::PricingRegistry::default();
        for (name, event) in every_variant() {
            let formatted =
                format_agent_event("coder:ada", event.clone(), 1, 1, &pricing).is_some();
            assert_eq!(has_agent_notification(&event), formatted, "{name}");
        }
    }

    #[test]
    fn a_judge_wait_never_reaches_a_wire_client() {
        assert!(
            wire_agent_event(AgentEvent::Suspended {
                turn_id: "t1".into(),
                interaction: interaction(JUDGE_INTERACTION_KIND),
            })
            .is_none()
        );
        assert!(
            wire_agent_event(AgentEvent::TurnFinished {
                turn_id: "t1".into(),
                outcome: TurnOutcome::Suspended {
                    interaction: interaction(JUDGE_INTERACTION_KIND),
                    usage: usage(),
                },
            })
            .is_none()
        );
        assert!(
            wire_agent_event(AgentEvent::Suspended {
                turn_id: "t1".into(),
                interaction: interaction("approval"),
            })
            .is_some()
        );
    }

    #[test]
    fn labels_and_text_from_other_connections_lose_their_escapes() {
        let label = format!(
            "\u{1b}]0;pwned\u{7}\u{1b}[2J\u{202e}evil{}",
            "x".repeat(100)
        );
        let Some(AgentEvent::InteractionAnswered { by: Some(by), .. }) =
            wire_agent_event(AgentEvent::InteractionAnswered {
                turn_id: "t1".into(),
                interaction_id: "i1".into(),
                approved: true,
                answers: None,
                by: Some(label.clone()),
                principal: None,
            })
        else {
            panic!("relayed");
        };
        assert!(
            by.chars().all(|c| !c.is_control() && c != '\u{202e}'),
            "{by:?}"
        );
        assert_eq!(by.chars().count(), MAX_LABEL_CHARS);

        let Some(AgentEvent::UserMessage {
            text,
            source,
            attachments,
            ..
        }) = wire_agent_event(AgentEvent::UserMessage {
            turn_id: "t1".into(),
            text: "line one\n\tline two\u{1b}[31m\u{9b}red".into(),
            attachments: vec![AttachmentSummary {
                kind: "text".into(),
                media_type: Some("text/plain\u{1b}[2J".into()),
                filename: Some(label.clone()),
            }],
            source: MessageSource::Agent {
                from: format!("{label}\nnext"),
            },
            steer: true,
        })
        else {
            panic!("relayed");
        };
        assert_eq!(text, "line one\n\tline two[31mred");
        assert_eq!(attachments[0].media_type.as_deref(), Some("text/plain[2J"));
        let name = attachments[0].filename.as_deref().unwrap();
        assert!(name.chars().all(|c| !c.is_control()), "{name:?}");
        assert_eq!(name.chars().count(), MAX_LABEL_CHARS);
        let MessageSource::Agent { from } = source else {
            panic!("{source:?}");
        };
        assert!(from.chars().all(|c| !c.is_control()), "{from:?}");
        assert!(from.chars().count() <= MAX_LABEL_CHARS);
    }
}
