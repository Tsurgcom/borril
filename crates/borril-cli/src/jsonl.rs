//! The lines `--jsonl` prints: one JSON object per line on stdout, flushed as it is written.
//!
//! A run prints a `start` line, an `event` line for each event wire clients may see, and a
//! `result` line that carries the `--json` report. A run that fails before its turn starts
//! prints an `error` line instead.

use borril_runtime::AgentEvent;
use serde_json::{Map, Value, json};
use std::io::{self, Write};

/// What a one-turn command prints on stdout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Output {
    /// The reply as plain text, streamed.
    Text,
    /// One JSON report after the turn.
    Json,
    /// JSON lines, streamed.
    Jsonl,
}

/// Returns the first line: which agent, user and model run, and the versions that print.
pub fn start_line(agent: &str, user: &str, model: Option<&str>) -> Value {
    json!({
        "type": "start",
        "agent": agent,
        "user": user,
        "model": model,
        "protocol_version": borrild::wire::PROTOCOL_VERSION,
        "borril_version": env!("CARGO_PKG_VERSION"),
    })
}

/// Returns the line for an event, in the shape `agent.event` gives wire clients, or `None`
/// when wire clients must not see it.
pub fn event_line(event: AgentEvent) -> Option<Value> {
    let event = borrild::wire_agent_event(event)?;
    Some(json!({ "type": "event", "event": event }))
}

/// Returns the last line: the `--json` report with `"type": "result"` added.
pub fn result_line(report: &Value) -> Value {
    let mut line = Map::new();
    line.insert("type".into(), json!("result"));
    if let Value::Object(fields) = report {
        line.extend(fields.clone());
    }
    Value::Object(line)
}

/// Returns the line for a run that failed before its turn could start or finish.
pub fn error_line(message: &str) -> Value {
    json!({ "type": "error", "message": message })
}

/// Writes one line and flushes it.
///
/// # Errors
///
/// Returns the writer's error, as when stdout's reader has gone.
pub fn write_line(out: &mut impl Write, line: &Value) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(line).map_err(io::Error::other)?;
    bytes.push(b'\n');
    out.write_all(&bytes)?;
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    const WIRE_GOLDENS: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../borrild/tests/fixtures/agent_event_wire.json"
    );

    fn lines(bytes: &[u8]) -> Vec<Value> {
        let text = std::str::from_utf8(bytes).unwrap();
        assert!(text.ends_with('\n'));
        text.lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    #[test]
    fn every_line_is_one_object_ending_in_a_newline() {
        let mut out = Vec::new();
        write_line(&mut out, &json!({ "type": "x", "text": "a\nb\u{1b}" })).unwrap();
        write_line(&mut out, &error_line("boom")).unwrap();
        assert_eq!(out.iter().filter(|&&b| b == b'\n').count(), 2);
        let parsed = lines(&out);
        assert_eq!(parsed[0]["text"], "a\nb\u{1b}");
        assert_eq!(parsed[1], json!({ "type": "error", "message": "boom" }));
    }

    #[test]
    fn the_start_line_names_the_agent_user_model_and_versions() {
        assert_eq!(
            start_line("coder", "ada", Some("mock/demo-1")),
            json!({
                "type": "start",
                "agent": "coder",
                "user": "ada",
                "model": "mock/demo-1",
                "protocol_version": borrild::wire::PROTOCOL_VERSION,
                "borril_version": env!("CARGO_PKG_VERSION"),
            })
        );
    }

    #[test]
    fn the_result_line_is_the_json_report_with_a_type() {
        let report = json!({ "user": "ada", "status": "suspended", "payload": { "a": 1 } });
        let line = result_line(&report);
        assert_eq!(line["type"], "result");
        let mut rest = line.as_object().unwrap().clone();
        rest.remove("type");
        assert_eq!(Value::Object(rest), report);
    }

    #[test]
    fn every_event_line_carries_the_wire_shape() {
        let goldens: Map<String, Value> =
            serde_json::from_str(&std::fs::read_to_string(WIRE_GOLDENS).unwrap()).unwrap();
        for name in [
            "message_start",
            "message_delta",
            "message_end",
            "tool_call_started",
            "tool_call_finished",
            "suspended",
            "turn_finished",
        ] {
            assert!(goldens.contains_key(name), "{name} left the wire goldens");
        }
        for (name, wire) in goldens {
            let event: AgentEvent = serde_json::from_value(wire.clone())
                .unwrap_or_else(|e| panic!("{name} no longer reads as an AgentEvent: {e}"));
            let line = event_line(event).expect("the goldens hold only relayed events");
            assert_eq!(
                line,
                json!({ "type": "event", "event": wire }),
                "--jsonl's {name} line differs from the wire's"
            );
        }
    }
}
