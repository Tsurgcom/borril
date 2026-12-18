//! The recent conversation of an agent, as the user and the agent wrote it.

use crate::sanitize::clean;
use borril_kernel::frame::{FrameEntry, FrameEntryKind, HiddenRanges};
use serde_json::Value;
use std::future::Future;

const PAGE: usize = 500;

/// Who wrote a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Speaker {
    /// The person.
    User,
    /// The agent.
    Agent,
}

/// One message of the conversation, cleaned for the terminal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    /// Position in the conversation log.
    pub seq: u64,
    /// Who wrote it.
    pub speaker: Speaker,
    /// What was written, without control sequences.
    pub text: String,
}

pub(crate) fn user_text(payload: &Value) -> Option<String> {
    match payload {
        Value::String(s) => Some(s.clone()),
        Value::Object(map) => ["message", "text", "content"]
            .into_iter()
            .find_map(|k| map.get(k).and_then(Value::as_str))
            .map(str::to_string),
        _ => None,
    }
}

/// The user and agent messages of `entries`, without undone ones, tool traffic or notices.
pub fn messages(entries: &[FrameEntry]) -> Vec<Message> {
    let hidden = HiddenRanges::from_markers(entries);
    entries
        .iter()
        .filter(|e| !hidden.hides(e))
        .filter_map(|e| {
            let (speaker, text) = match &e.kind {
                FrameEntryKind::UserInput { payload, .. } => (Speaker::User, user_text(payload)?),
                FrameEntryKind::AssistantText { text, .. } => (Speaker::Agent, text.clone()),
                FrameEntryKind::AssistantToolCalls {
                    text: Some(text), ..
                } => (Speaker::Agent, text.clone()),
                _ => return None,
            };
            let text = clean(text.trim());
            (!text.is_empty()).then_some(Message {
                seq: e.seq,
                speaker,
                text,
            })
        })
        .collect()
}

/// The messages of the last `exchanges` exchanges, each starting with a user message.
pub fn last_exchanges(messages: &[Message], exchanges: usize) -> &[Message] {
    if exchanges == 0 {
        return &messages[messages.len()..];
    }
    let starts: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| m.speaker == Speaker::User)
        .map(|(i, _)| i)
        .collect();
    let from = match starts.len().checked_sub(exchanges) {
        Some(i) => starts[i],
        None => 0,
    };
    &messages[from..]
}

/// Reads every log entry after `after_seq`, a page at a time, with `fetch(after, limit)`.
///
/// # Errors
///
/// Returns the first error `fetch` returns.
pub async fn read_all<F, Fut, E>(after_seq: u64, mut fetch: F) -> Result<Vec<FrameEntry>, E>
where
    F: FnMut(u64, usize) -> Fut,
    Fut: Future<Output = Result<Vec<FrameEntry>, E>>,
{
    let mut all = Vec::new();
    let mut after = after_seq;
    loop {
        let page = fetch(after, PAGE).await?;
        let len = page.len();
        if let Some(last) = page.last() {
            after = last.seq;
        }
        all.extend(page);
        if len < PAGE {
            return Ok(all);
        }
    }
}

/// Formats a message as `you: …` or `agent: …` lines.
pub fn render(message: &Message) -> Vec<String> {
    let who = match message.speaker {
        Speaker::User => "you",
        Speaker::Agent => "agent",
    };
    message
        .text
        .lines()
        .enumerate()
        .map(|(i, line)| {
            if i == 0 {
                format!("{who}: {line}")
            } else {
                format!("{:width$}  {line}", "", width = who.len())
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use borril_kernel::frame::EntryMetadata;
    use serde_json::json;

    fn entry(seq: u64, kind: FrameEntryKind) -> FrameEntry {
        FrameEntry {
            seq,
            turn_id: format!("t{seq}"),
            kind,
            metadata: EntryMetadata::default(),
        }
    }

    fn user(seq: u64, text: &str) -> FrameEntry {
        entry(
            seq,
            FrameEntryKind::UserInput {
                port_id: "chat".into(),
                payload: json!(text),
                attachments: Vec::new(),
            },
        )
    }

    fn agent(seq: u64, text: &str) -> FrameEntry {
        entry(
            seq,
            FrameEntryKind::AssistantText {
                text: text.into(),
                reasoning_blocks: Vec::new(),
            },
        )
    }

    #[test]
    fn only_visible_user_and_agent_text_is_kept_and_cleaned() {
        let entries = vec![
            user(1, "hi"),
            agent(2, "hello\u{1b}[2J there"),
            entry(
                3,
                FrameEntryKind::SystemNotice {
                    text: "note".into(),
                },
            ),
            user(4, "undone"),
            agent(5, "undone too"),
            entry(
                6,
                FrameEntryKind::Rewind {
                    from_seq: 4,
                    to_seq: 5,
                },
            ),
            entry(
                7,
                FrameEntryKind::UserInput {
                    port_id: "chat".into(),
                    payload: json!({ "message": "again" }),
                    attachments: Vec::new(),
                },
            ),
        ];
        let got = messages(&entries);
        let texts: Vec<_> = got.iter().map(|m| m.text.as_str()).collect();
        assert_eq!(texts, ["hi", "hello there", "again"]);
        assert_eq!(got[1].speaker, Speaker::Agent);
        assert_eq!(render(&got[1]), ["agent: hello there"]);
    }

    #[test]
    fn the_last_exchanges_start_at_a_user_message() {
        let all = messages(&[
            agent(1, "welcome"),
            user(2, "a"),
            agent(3, "b"),
            user(4, "c"),
            agent(5, "d"),
        ]);
        let last: Vec<_> = last_exchanges(&all, 1).iter().map(|m| m.seq).collect();
        assert_eq!(last, [4, 5]);
        assert_eq!(last_exchanges(&all, 9).len(), 5);
        assert!(last_exchanges(&all, 0).is_empty());
    }

    #[tokio::test]
    async fn reading_pages_until_a_short_page() {
        let all: Vec<FrameEntry> = (1..=1_200).map(|s| user(s, "x")).collect();
        let read = read_all(0, |after, limit| {
            let page: Vec<FrameEntry> = all
                .iter()
                .filter(|e| e.seq > after)
                .take(limit)
                .cloned()
                .collect();
            async move { Ok::<_, ()>(page) }
        })
        .await
        .unwrap();
        assert_eq!(read.len(), 1_200);
    }
}
