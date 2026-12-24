//! How a store's schema is upgraded, shared by SQLite and PostgreSQL.

use super::shared::SCHEMA_VERSION;
use std::path::PathBuf;

/// What each schema added, for `borrild upgrade --check` and its report.
pub const SCHEMA_STEPS: &[(i32, &str)] = &[
    (16, "per-instance permission mode and cleared-taint marker"),
    (
        17,
        "per-user daily spend caps, and indexes for spend by user and by subagent root",
    ),
    (
        18,
        "whether each artifact's source was trusted, and the model and reasoning effort the host or the user chose for each instance, and log entries that hold the session context frozen for each context epoch",
    ),
    (
        19,
        "no instance taint: the taint columns are dropped, waiting approvals of tainted calls become ordinary tool approvals, and memory writes a tainted turn had not had approved are dropped from its suspension",
    ),
    (
        20,
        "the first event seq of each instance, so a session recreated after erasure continues above every event seq its id had before, and an index that finds the stored answer to an interaction",
    ),
    (
        21,
        "a spend ledger per user, so the daily spend cap keeps counting model calls of discarded subagents and deleted sessions; it starts with the last 24 hours of traces",
    ),
    (
        22,
        "per-instance notebook documents, so agents can persist, edit, search, and pin UTF-8 text documents inside the store",
    ),
    (
        23,
        "receipts of running tool calls, so recovery can tell that an interrupted call took effect, and client tokens, each of which lets one user's client reach one session",
    ),
];

/// The schema this build reads and writes.
pub const CURRENT_SCHEMA_VERSION: i32 = SCHEMA_VERSION;

/// The steps that take a store from version `from` to `to`, oldest first.
pub fn steps_between(from: i32, to: i32) -> Vec<String> {
    ((from + 1)..=to)
        .map(|version| {
            let what = SCHEMA_STEPS
                .iter()
                .find(|(v, _)| *v == version)
                .map_or("earlier schema changes", |(_, what)| what);
            format!("schema {version}: {what}")
        })
        .collect()
}

pub(crate) fn newer_message(what: &str, version: i32) -> String {
    format!(
        "{what} has schema {version}, newer than this build's {SCHEMA_VERSION}: it was written by a newer Borril, so upgrade Borril to use it"
    )
}

pub(crate) fn empty_message(what: &str) -> String {
    format!(
        "{what} is missing or holds no Borril store, so there is nothing to read: start the agent once with write access to create it"
    )
}

pub(crate) fn older_message(what: &str, version: i32) -> String {
    format!(
        "{what} has schema {version} and needs upgrading to {SCHEMA_VERSION}: run borrild upgrade --db {what}, or open it once with a development borrild or borril repl, which back it up and upgrade it"
    )
}

pub(crate) fn explicit_message(what: &str, version: i32) -> String {
    format!(
        "{what} has schema {version} and this build uses {SCHEMA_VERSION}; it is not upgraded on open here: run borrild upgrade --db {what} (add --check to see the steps first), then start again"
    )
}

/// Where a store stands against this build's schema.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SchemaStatus {
    /// The database's schema; 0 for a file with no Borril tables yet.
    pub current: i32,
    /// The schema this build uses.
    pub target: i32,
}

/// What an upgrade did: [`SqliteStore::upgrade_file`] or `PostgresStore::upgrade`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpgradeReport {
    /// The version before the upgrade.
    pub from: i32,
    /// The version after it.
    pub to: i32,
    /// The verified copy a SQLite upgrade took first; `None` for PostgreSQL or when nothing
    /// changed.
    pub backup: Option<PathBuf>,
    /// The upgrade steps that ran, oldest first.
    pub steps: Vec<String>,
}

const TAINTED_TOOL_APPROVAL_KIND: &str = "tainted_tool_approval";
const ON_STEER_KEEP: &str = "Keep";

fn rename_tainted_approvals(value: &mut serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(map) => {
            let mut changed = false;
            if map.get("kind").and_then(serde_json::Value::as_str)
                == Some(TAINTED_TOOL_APPROVAL_KIND)
                && map
                    .get("interaction_id")
                    .and_then(serde_json::Value::as_str)
                    .is_some()
            {
                map.insert(
                    "kind".into(),
                    borril_kernel::dialog::TOOL_APPROVAL_KIND.into(),
                );
                map.insert("on_steer".into(), ON_STEER_KEEP.into());
                changed = true;
            }
            for item in map.values_mut() {
                changed |= rename_tainted_approvals(item);
            }
            changed
        }
        serde_json::Value::Array(items) => items.iter_mut().fold(false, |changed, item| {
            rename_tainted_approvals(item) | changed
        }),
        _ => false,
    }
}

/// Rewrites stored JSON from before schema 19 so that a waiting approval of a tainted call is an
/// ordinary tool approval under the same interaction ID, or returns `None` when it holds none.
pub(crate) fn json_without_tainted_approvals(
    stored: &str,
) -> Result<Option<String>, serde_json::Error> {
    if !stored.contains(TAINTED_TOOL_APPROVAL_KIND) {
        return Ok(None);
    }
    let mut value: serde_json::Value = serde_json::from_str(stored)?;
    if !rename_tainted_approvals(&mut value) {
        return Ok(None);
    }
    serde_json::to_string(&value).map(Some)
}

/// Rewrites a suspension stored before schema 19 without its taint, or returns `None` when it
/// holds none.
///
/// A tainted turn's memory writes that were not approved are dropped, as that turn would have
/// dropped them on commit, and a waiting approval of a tainted call becomes an ordinary tool
/// approval under the same interaction ID.
pub(crate) fn suspension_without_taint(stored: &str) -> Result<Option<String>, serde_json::Error> {
    let mut snapshot: serde_json::Value = serde_json::from_str(stored)?;
    let Some(map) = snapshot.as_object_mut() else {
        return Ok(None);
    };
    let tainted = map.remove("tainted");
    let approved = map.remove("approved_profile_patches");
    let mut changed = tainted.is_some() || approved.is_some();
    if tainted.and_then(|t| t.as_bool()) == Some(true) {
        let approved: Vec<u64> = approved
            .and_then(|a| serde_json::from_value(a).ok())
            .unwrap_or_default();
        if let Some(serde_json::Value::Array(patches)) = map.get_mut("pending_profile_patches") {
            let kept = std::mem::take(patches)
                .into_iter()
                .enumerate()
                .filter(|(index, _)| approved.contains(&(*index as u64)))
                .map(|(_, patch)| patch)
                .collect();
            *patches = kept;
        }
    }
    changed |= rename_tainted_approvals(&mut snapshot);
    if !changed {
        return Ok(None);
    }
    serde_json::to_string(&snapshot).map(Some)
}

#[cfg(test)]
mod tests {
    use super::{json_without_tainted_approvals, suspension_without_taint};
    use serde_json::{Value, json};

    fn upgraded(stored: Value) -> Value {
        let text = suspension_without_taint(&stored.to_string())
            .unwrap()
            .expect("the suspension held taint");
        serde_json::from_str(&text).unwrap()
    }

    #[test]
    fn a_tainted_suspension_keeps_only_its_approved_memory_writes_and_asks_as_a_tool_approval() {
        let stored = json!({
            "tainted": true,
            "approved_profile_patches": [1],
            "pending_profile_patches": [{"slot": "facts", "op": "a"}, {"slot": "facts", "op": "b"}],
            "interaction": {
                "interaction_id": "taint_gate_c1",
                "kind": "tainted_tool_approval",
                "prompt": "Approve?",
                "payload": {"tool_name": "write_note"},
            },
        });
        let after = upgraded(stored);
        assert!(after.get("tainted").is_none());
        assert!(after.get("approved_profile_patches").is_none());
        assert_eq!(
            after["pending_profile_patches"],
            json!([{"slot": "facts", "op": "b"}])
        );
        assert_eq!(after["interaction"]["kind"], json!("tool_approval"));
        assert_eq!(after["interaction"]["on_steer"], json!("Keep"));
        assert_eq!(
            after["interaction"]["interaction_id"],
            json!("taint_gate_c1")
        );
    }

    #[test]
    fn a_tainted_approval_cancelled_on_steer_becomes_kept_and_nested_ones_are_rewritten() {
        let after = upgraded(json!({
            "tainted": true,
            "interaction": {
                "interaction_id": "taint_gate_c1",
                "kind": "tainted_tool_approval",
                "on_steer": "Cancel",
            },
            "batch_slots": [{
                "AwaitingResume": {
                    "interaction": {
                        "interaction_id": "taint_gate_c2",
                        "kind": "tainted_tool_approval",
                        "on_steer": "Cancel",
                    },
                },
            }],
            "other": {
                "interaction_id": "plan_1",
                "kind": "plan_approval",
                "on_steer": "Cancel",
            },
        }));
        assert_eq!(after["interaction"]["kind"], json!("tool_approval"));
        assert_eq!(after["interaction"]["on_steer"], json!("Keep"));
        assert_eq!(
            after["batch_slots"][0]["AwaitingResume"]["interaction"]["kind"],
            json!("tool_approval")
        );
        assert_eq!(
            after["batch_slots"][0]["AwaitingResume"]["interaction"]["on_steer"],
            json!("Keep")
        );
        assert_eq!(
            after["other"],
            json!({
                "interaction_id": "plan_1",
                "kind": "plan_approval",
                "on_steer": "Cancel",
            })
        );
    }

    #[test]
    fn a_tool_payload_that_mentions_tainted_tool_approval_is_left_alone() {
        let payload = json!({
            "kind": "tainted_tool_approval",
            "note": "data from a tool",
            "nested": [{"kind": "tainted_tool_approval", "interaction_id": 7}],
        });
        let after = upgraded(json!({
            "interaction": {
                "interaction_id": "taint_gate_c1",
                "kind": "tainted_tool_approval",
                "payload": {"output": payload.clone()},
            },
            "pending_profile_patches": [],
        }));
        assert_eq!(after["interaction"]["kind"], json!("tool_approval"));
        assert_eq!(after["interaction"]["payload"]["output"], payload);

        let only_payload = json!({
            "ToolFinished": {
                "content": payload,
            },
        });
        assert_eq!(
            json_without_tainted_approvals(&only_payload.to_string()).unwrap(),
            None
        );
    }

    #[test]
    fn an_untainted_suspension_keeps_its_memory_writes_and_one_without_taint_is_left_alone() {
        let after = upgraded(json!({
            "tainted": false,
            "pending_profile_patches": [{"slot": "facts", "op": "a"}],
        }));
        assert_eq!(
            after,
            json!({"pending_profile_patches": [{"slot": "facts", "op": "a"}]})
        );
        let clean = json!({"pending_profile_patches": []}).to_string();
        assert_eq!(suspension_without_taint(&clean).unwrap(), None);
    }
}
