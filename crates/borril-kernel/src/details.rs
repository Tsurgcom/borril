use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The largest serialized size, in bytes, of the details one tool call keeps.
///
/// Details over the cap are replaced by a single [`ToolDetail::Truncated`] that records their
/// original size.
pub const MAX_TOOL_DETAILS_BYTES: usize = 64 * 1024;

/// A piece of display data a tool attaches to its result for user interfaces.
///
/// Details are never sent to the model. A tool's details are one of these objects, a JSON
/// array of them, or any other JSON value a host's own interface understands. Interfaces
/// render the kinds they know, by their `type`, and may ignore the rest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolDetail {
    /// A change to one file, as a unified diff.
    Diff {
        /// The changed file.
        path: String,
        /// The change in unified diff format.
        diff: String,
    },
    /// A file, or a range of its lines, that the tool read or touched.
    File {
        /// The file.
        path: String,
        /// The first line, counted from 1.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        start_line: Option<u64>,
        /// The last line, inclusive.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        end_line: Option<u64>,
    },
    /// A command the tool ran.
    Command {
        /// The command line.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        command: Option<String>,
        /// The exit code, or `None` when the command was killed or did not finish.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i64>,
        /// How long the command ran, in milliseconds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
    },
    /// Output that was cut short.
    Truncated {
        /// The size in bytes before it was cut.
        original_bytes: u64,
        /// The artifact that holds the full output, when it was kept.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        artifact_id: Option<String>,
    },
}

impl ToolDetail {
    /// Returns the detail as JSON, tagged with its `type`.
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    /// Reads the details of the vocabulary from a tool's details, skipping anything else.
    ///
    /// Accepts one detail object or an array of them.
    pub fn parse_all(details: &Value) -> Vec<ToolDetail> {
        match details {
            Value::Array(items) => items
                .iter()
                .filter_map(|item| serde_json::from_value(item.clone()).ok())
                .collect(),
            Value::Object(_) => serde_json::from_value(details.clone())
                .ok()
                .into_iter()
                .collect(),
            _ => Vec::new(),
        }
    }
}

/// Returns the serialized size of `details` in bytes.
pub fn tool_details_len(details: &Value) -> usize {
    serde_json::to_vec(details).map_or(0, |bytes| bytes.len())
}

/// Applies the details cap: `null` becomes `None`, and details over
/// [`MAX_TOOL_DETAILS_BYTES`] become one [`ToolDetail::Truncated`] without an artifact.
pub fn cap_tool_details(details: Option<Value>) -> Option<Value> {
    let details = details.filter(|d| !d.is_null())?;
    let len = tool_details_len(&details);
    if len <= MAX_TOOL_DETAILS_BYTES {
        return Some(details);
    }
    Some(
        ToolDetail::Truncated {
            original_bytes: len as u64,
            artifact_id: None,
        }
        .to_value(),
    )
}
