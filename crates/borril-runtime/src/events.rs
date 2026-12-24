use borril_kernel::state::ContextUsage;
use borril_kernel::{
    CompactionReason, HeadMoveReport, HostEvent, JudgeDecision, PendingInteraction, PermissionMode,
    TokenUsage, TurnCost, TurnOutcome,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GapChannel {
    Delta,
    Host,
    Events,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolProgress {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default)]
    pub data: Value,
}

impl ToolProgress {
    pub fn text(message: impl Into<String>) -> Self {
        Self {
            message: Some(message.into()),
            data: Value::Null,
        }
    }

    pub fn json(data: Value) -> Self {
        Self {
            message: None,
            data,
        }
    }

    pub fn with_data(mut self, data: Value) -> Self {
        self.data = data;
        self
    }
}

/// Where a message that starts or steers a turn came from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MessageSource {
    /// The host, named by its label when it gave one.
    Host {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<String>,
        /// The end user the request acted for, when it named one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        principal: Option<String>,
    },
    /// A client connection, named by its label when it gave one.
    Client {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<String>,
        /// The end user the request acted for, when it named one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        principal: Option<String>,
    },
    /// A schedule of the instance fired.
    Schedule,
    /// A proactive wake decided to speak.
    Proactive,
    /// Another agent sent it over the message bus.
    Agent { from: String },
}

impl MessageSource {
    /// The source of a message that `origin` sent.
    pub fn of(origin: &Origin) -> Self {
        let by = origin.by.clone();
        let principal = origin.principal.clone();
        if origin.client {
            Self::Client { by, principal }
        } else {
            Self::Host { by, principal }
        }
    }
}

/// Who sent a message or answered an interaction through the runtime.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Origin {
    /// The sending connection's label, such as an attached terminal's.
    pub by: Option<String>,
    /// The end user the request acted for.
    pub principal: Option<String>,
    /// Whether a client connection sent it, rather than the host.
    pub client: bool,
}

impl Origin {
    /// An origin named only by a label.
    pub fn by(by: impl Into<String>) -> Self {
        Self {
            by: Some(by.into()),
            ..Self::default()
        }
    }
}

/// One attachment of a message, without its content.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentSummary {
    /// `text`, `image` or `document`.
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
}

impl AttachmentSummary {
    /// Summarises `part`, leaving its content out.
    pub fn of(part: &borril_kernel::ContentPart) -> Self {
        match part {
            borril_kernel::ContentPart::Text { text } => Self {
                kind: "text".into(),
                media_type: None,
                filename: text
                    .strip_prefix("<file path=\"")
                    .and_then(|rest| rest.split_once("\">"))
                    .map(|(path, _)| path.to_string())
                    .filter(|path| !path.is_empty()),
            },
            borril_kernel::ContentPart::Image { media_type, .. } => Self {
                kind: "image".into(),
                media_type: Some(media_type.clone()),
                filename: None,
            },
            borril_kernel::ContentPart::Document {
                media_type,
                filename,
                ..
            } => Self {
                kind: "document".into(),
                media_type: Some(media_type.clone()),
                filename: filename.clone(),
            },
            borril_kernel::ContentPart::Audio { media_type, .. } => Self {
                kind: "audio".into(),
                media_type: Some(media_type.clone()),
                filename: None,
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    TurnStarted {
        turn_id: String,
        port_id: String,
    },
    MessageStart {
        turn_id: String,
        item_id: String,
        stream_gen: u64,
    },
    MessageDelta {
        turn_id: String,
        item_id: String,
        stream_gen: u64,
        delta: String,
    },
    MessageEnd {
        turn_id: String,
        item_id: String,
        stream_gen: u64,
        text: String,
    },
    ReasoningDelta {
        turn_id: String,
        item_id: String,
        stream_gen: u64,
        delta: String,
    },
    /// A piece of a tool call's arguments as the model generates them.
    ///
    /// Display data only: deltas are not redacted, may stop short when the stream resets, and
    /// are never used to run the call. The complete arguments arrive on
    /// [`ToolCallStarted`](Self::ToolCallStarted), with the same `call_id`.
    ToolCallArgsDelta {
        turn_id: String,
        call_id: String,
        tool_name: String,
        /// Position of the call among the calls of this model reply.
        index: usize,
        /// The model stream generation; a [`StreamReset`](Self::StreamReset) discards the
        /// arguments streamed under an older one.
        stream_gen: u64,
        /// The next piece of the arguments' JSON text.
        delta: String,
    },
    ToolCallStarted {
        turn_id: String,
        item_id: String,
        call_id: String,
        tool_name: String,
        args: Value,
    },
    ToolCallProgress {
        turn_id: String,
        item_id: String,
        call_id: String,
        tool_name: String,
        progress: ToolProgress,
    },
    ToolCallFinished {
        turn_id: String,
        item_id: String,
        call_id: String,
        tool_name: String,
        result: Value,
        is_error: bool,
        duration_ms: u64,
        /// Display details the tool attached, never sent to the model. See
        /// [`ToolDetail`](borril_kernel::ToolDetail).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        details: Option<Value>,
    },
    Usage {
        turn_id: String,
        step_index: u32,
        provider: String,
        model: String,
        usage: TokenUsage,
        cost_usd: f64,
        #[serde(default)]
        turn_spend: crate::store::TurnSpend,
        /// How full the context was for this call: its estimated input against the window.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<ContextUsage>,
    },
    Retrying {
        turn_id: String,
        attempt: u8,
        delay_ms: u64,
        reason: String,
    },
    /// The history is being compacted. `turn_id` is empty outside a turn.
    CompactionStarted {
        turn_id: String,
        reason: CompactionReason,
    },
    /// A compaction finished and its summary replaced the older history.
    Compaction {
        turn_id: String,
        reason: CompactionReason,
        new_checkpoint_seq: u64,
        degraded: bool,
        summary_chars: usize,
    },
    /// A compaction failed or was declined; the history is unchanged.
    CompactionFailed {
        turn_id: String,
        reason: CompactionReason,
        detail: String,
    },
    SubagentProgress {
        turn_id: String,
        subagent_id: String,
        status: String,
    },
    StreamReset {
        turn_id: String,
        stream_gen: u64,
        reason: String,
    },
    Suspended {
        turn_id: String,
        interaction: PendingInteraction,
    },
    ToolJudged {
        turn_id: String,
        call_id: String,
        tool_name: String,
        decision: JudgeDecision,
    },
    TurnFinished {
        turn_id: String,
        outcome: TurnOutcome,
        /// What the turn cost, its subagents included. Absent for turns that ended before it was
        /// recorded and for a crashed turn that was given up.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cost: Option<TurnCost>,
    },
    Gap {
        missed: u64,
        channel: GapChannel,
    },
    TurnsUndone {
        report: HeadMoveReport,
    },
    TurnsRedone {
        report: HeadMoveReport,
    },
    /// Someone answered the question the turn was waiting on, and the turn goes on.
    ///
    /// The first valid answer wins, from the host or any attached client; every subscriber
    /// gets this, so an interface that also showed the question can mark it answered.
    InteractionAnswered {
        turn_id: String,
        interaction_id: String,
        /// Whether the answer let the call or plan go ahead. Always `false` for an answer to
        /// a question, which never approves anything.
        approved: bool,
        /// The answers, when a question the model asked with `ask_user` was answered.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        answers: Option<Vec<borril_kernel::DialogAnswer>>,
        /// Who answered, when the answer named itself, such as an attached terminal.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<String>,
        /// The end user the answering request acted for, when it named one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        principal: Option<String>,
    },
    /// The session's permission mode changed: set by the host or a client, or left when a
    /// plan was approved. `mode` is the mode the session's next call is decided in.
    PermissionModeChanged {
        mode: PermissionMode,
    },
    /// The message that started a turn, right after its [`TurnStarted`](Self::TurnStarted),
    /// or a steer the running turn accepted.
    ///
    /// Lets every client show what was asked, whoever asked it. Secrets the runtime's output
    /// hygiene knows are redacted from `text`.
    UserMessage {
        turn_id: String,
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<AttachmentSummary>,
        source: MessageSource,
        /// Whether the message steers a running turn instead of starting one.
        #[serde(default)]
        steer: bool,
    },
    /// The model delivered a file to the host with `send_file`, stored as a durable turn
    /// artifact. Fetch the bytes with [`BorrilRuntime::load_artifact`](crate::BorrilRuntime::load_artifact)
    /// using `artifact_id`.
    FileSent {
        turn_id: String,
        call_id: String,
        artifact_id: String,
        path: String,
        filename: String,
        media_type: String,
        #[serde(default = "default_utf8_encoding")]
        encoding: String,
        byte_len: usize,
        sha256: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        caption: Option<String>,
    },
}

fn default_utf8_encoding() -> String {
    "utf-8".into()
}

impl AgentEvent {
    pub fn turn_id(&self) -> Option<&str> {
        match self {
            Self::TurnStarted { turn_id, .. }
            | Self::MessageStart { turn_id, .. }
            | Self::MessageDelta { turn_id, .. }
            | Self::MessageEnd { turn_id, .. }
            | Self::ReasoningDelta { turn_id, .. }
            | Self::ToolCallArgsDelta { turn_id, .. }
            | Self::ToolCallStarted { turn_id, .. }
            | Self::ToolCallProgress { turn_id, .. }
            | Self::ToolCallFinished { turn_id, .. }
            | Self::Usage { turn_id, .. }
            | Self::Retrying { turn_id, .. }
            | Self::CompactionStarted { turn_id, .. }
            | Self::Compaction { turn_id, .. }
            | Self::CompactionFailed { turn_id, .. }
            | Self::SubagentProgress { turn_id, .. }
            | Self::StreamReset { turn_id, .. }
            | Self::Suspended { turn_id, .. }
            | Self::ToolJudged { turn_id, .. }
            | Self::InteractionAnswered { turn_id, .. }
            | Self::UserMessage { turn_id, .. }
            | Self::FileSent { turn_id, .. }
            | Self::TurnFinished { turn_id, .. } => Some(turn_id.as_str()),
            Self::Gap { .. }
            | Self::TurnsUndone { .. }
            | Self::TurnsRedone { .. }
            | Self::PermissionModeChanged { .. } => None,
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::TurnFinished { .. } | Self::Suspended { .. })
    }

    pub fn from_host_event(ev: &HostEvent) -> Option<Self> {
        match ev {
            HostEvent::TurnStarted { turn_id, port_id } => Some(Self::TurnStarted {
                turn_id: turn_id.clone(),
                port_id: port_id.clone(),
            }),
            HostEvent::StreamReset {
                turn_id,
                stream_gen,
                reason,
            } => Some(Self::StreamReset {
                turn_id: turn_id.clone(),
                stream_gen: *stream_gen,
                reason: reason.clone(),
            }),
            HostEvent::SubagentProgress {
                turn_id,
                subagent_id,
                status,
            } => Some(Self::SubagentProgress {
                turn_id: turn_id.clone(),
                subagent_id: subagent_id.clone(),
                status: status.clone(),
            }),
            HostEvent::GateRetrying {
                turn_id,
                attempt,
                diagnostics,
            } => Some(Self::Retrying {
                turn_id: turn_id.clone(),
                attempt: *attempt,
                delay_ms: 0,
                reason: diagnostics.clone(),
            }),
            HostEvent::TurnSuspended {
                turn_id,
                interaction,
            } => Some(Self::Suspended {
                turn_id: turn_id.clone(),
                interaction: interaction.clone(),
            }),
            HostEvent::TurnFinished {
                turn_id,
                outcome,
                cost,
            } => Some(Self::TurnFinished {
                turn_id: turn_id.clone(),
                outcome: outcome.clone(),
                cost: *cost,
            }),
            HostEvent::TurnsUndone(report) => Some(Self::TurnsUndone {
                report: report.clone(),
            }),
            HostEvent::TurnsRedone(report) => Some(Self::TurnsRedone {
                report: report.clone(),
            }),
            HostEvent::ToolJudged {
                turn_id,
                call_id,
                tool_name,
                decision,
            } => Some(Self::ToolJudged {
                turn_id: turn_id.clone(),
                call_id: call_id.clone(),
                tool_name: tool_name.clone(),
                decision: decision.clone(),
            }),
            HostEvent::ToolSettled {
                turn_id,
                call_id,
                tool_name,
                result,
                is_error,
            } => Some(Self::ToolCallFinished {
                turn_id: turn_id.clone(),
                item_id: format!("tool_{call_id}"),
                call_id: call_id.clone(),
                tool_name: tool_name.clone(),
                result: result.clone(),
                is_error: *is_error,
                duration_ms: 0,
                details: None,
            }),
            HostEvent::FileSent {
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
            } => Some(Self::FileSent {
                turn_id: turn_id.clone(),
                call_id: call_id.clone(),
                artifact_id: artifact_id.clone(),
                path: path.clone(),
                filename: filename.clone(),
                media_type: media_type.clone(),
                encoding: encoding.clone(),
                byte_len: *byte_len,
                sha256: sha256.clone(),
                caption: caption.clone(),
            }),
            HostEvent::StreamFlushBarrier { .. }
            | HostEvent::InteractionAnswered { .. }
            | HostEvent::ToolStarted { .. }
            | HostEvent::ToolFinished { .. }
            | HostEvent::ProactiveCheckFailed { .. } => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct SequencedAgentEvent {
    pub seq: u64,
    pub event: AgentEvent,
    /// Whether the event restates a [`HostEvent`] that the host stream also carries.
    pub from_host_event: bool,
}

pub fn host_event_turn_id(ev: &HostEvent) -> &str {
    match ev {
        HostEvent::TurnStarted { turn_id, .. }
        | HostEvent::StreamFlushBarrier { turn_id, .. }
        | HostEvent::StreamReset { turn_id, .. }
        | HostEvent::ToolStarted { turn_id, .. }
        | HostEvent::ToolFinished { turn_id, .. }
        | HostEvent::ToolSettled { turn_id, .. }
        | HostEvent::SubagentProgress { turn_id, .. }
        | HostEvent::GateRetrying { turn_id, .. }
        | HostEvent::TurnSuspended { turn_id, .. }
        | HostEvent::TurnFinished { turn_id, .. }
        | HostEvent::ToolJudged { turn_id, .. }
        | HostEvent::InteractionAnswered { turn_id, .. }
        | HostEvent::FileSent { turn_id, .. }
        | HostEvent::ProactiveCheckFailed {
            check_id: turn_id, ..
        } => turn_id.as_str(),
        HostEvent::TurnsUndone(report) | HostEvent::TurnsRedone(report) => report.op_id.as_str(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use borril_kernel::ContentPart;

    #[test]
    fn text_file_attachments_keep_their_mentioned_path() {
        let part = ContentPart::Text {
            text: "<file path=\"notes.md\">\nhello\n</file>".into(),
        };
        assert_eq!(
            AttachmentSummary::of(&part).filename.as_deref(),
            Some("notes.md")
        );
        let plain = ContentPart::Text {
            text: "plain text".into(),
        };
        assert_eq!(AttachmentSummary::of(&plain).filename, None);
    }
}
