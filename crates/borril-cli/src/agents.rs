//! Read-only views of the agents a database holds, for `borril agents`.
//!
//! The database is opened read-only, without its file lock, migrations, a runtime or any
//! background work, so these views are safe while a host serves the same database.

use crate::graphemes;
use crate::history::{self, Message, Speaker};
use crate::sanitize::clean_line;
use crate::status::{dollars, tokens};
use borril_kernel::InstanceId;
use borril_runtime::{BorrilStore, InstanceInspection, InstanceListQuery, SqliteStore};
use serde_json::{Value, json};
use std::path::Path;

const PAGE: usize = 500;

/// Opens a database for reading only.
///
/// # Errors
///
/// Returns a message when the file does not exist, cannot be read, or has another
/// schema version.
pub fn open(db: &Path) -> Result<SqliteStore, String> {
    if !db.is_file() {
        return Err(format!("no database at {}", db.display()));
    }
    SqliteStore::open_file_read_only(db).map_err(|e| e.to_string())
}

/// Every agent in the store, or those of `template`, most recently active first.
///
/// # Errors
///
/// Returns a message when the store cannot be read.
pub async fn list(
    store: &dyn BorrilStore,
    template: Option<&str>,
) -> Result<Vec<InstanceInspection>, String> {
    let mut rows = Vec::new();
    loop {
        let page = store
            .list_instances(&InstanceListQuery {
                template_id: template.map(str::to_string),
                lifecycle: None,
                limit: PAGE,
                offset: rows.len(),
                ..Default::default()
            })
            .await
            .map_err(|e| e.to_string())?;
        let len = page.len();
        rows.extend(page);
        if len < PAGE {
            return Ok(rows);
        }
    }
}

/// The user of an inspected instance: its key.
pub fn user_of(row: &InstanceInspection) -> String {
    borrild::wire::parse_instance_id(&row.instance_id)
        .map(|id| id.key)
        .unwrap_or_else(|_| row.instance_id.clone())
}

/// A one-word state: `running`, `waiting`, or the stored lifecycle.
pub fn state(row: &InstanceInspection) -> String {
    if row.active_turn.is_some() {
        "running".into()
    } else if row.suspended_interaction.is_some() {
        "waiting".into()
    } else {
        clean_line(&row.lifecycle)
    }
}

/// How long ago `then_ms` was, coarsely: `just now`, `45s ago`, `12m ago`, `3h ago`, `4d ago`.
pub fn ago(then_ms: u64, now_ms: u64) -> String {
    if then_ms == 0 {
        return "never".into();
    }
    let secs = now_ms.saturating_sub(then_ms) / 1_000;
    match secs {
        0..=4 => "just now".into(),
        5..=59 => format!("{secs}s ago"),
        60..=3_599 => format!("{}m ago", secs / 60),
        3_600..=86_399 => format!("{}h ago", secs / 3_600),
        _ => format!("{}d ago", secs / 86_400),
    }
}

/// Renders the agents as an aligned table.
pub fn table(rows: &[InstanceInspection], now_ms: u64) -> Vec<String> {
    let header = [
        "AGENT",
        "USER",
        "STATUS",
        "LAST ACTIVE",
        "ENTRIES",
        "COST",
        "WAITING FOR",
    ];
    let mut cells: Vec<Vec<String>> = vec![header.iter().map(|h| h.to_string()).collect()];
    for row in rows {
        cells.push(vec![
            clean_line(&row.template_id),
            clean_line(&user_of(row)),
            clean_line(&state(row)),
            clean_line(&ago(row.last_active_at_ms, now_ms)),
            row.frame_entry_count.to_string(),
            clean_line(&dollars(row.usage_summary.total_cost_usd)),
            row.suspended_interaction
                .as_ref()
                .map_or_else(|| "-".into(), |p| clean_line(&p.kind)),
        ]);
    }
    aligned(&cells)
}

/// Pads the cells of each row so the columns line up.
pub(crate) fn aligned(cells: &[Vec<String>]) -> Vec<String> {
    let columns = cells.first().map_or(0, Vec::len);
    let widths: Vec<usize> = (0..columns)
        .map(|c| {
            cells
                .iter()
                .map(|r| graphemes::width(&r[c]))
                .max()
                .unwrap_or(0)
        })
        .collect();
    cells
        .iter()
        .map(|r| {
            r.iter()
                .zip(&widths)
                .map(|(cell, &w)| {
                    let pad = w.saturating_sub(graphemes::width(cell));
                    format!("{cell}{}", " ".repeat(pad))
                })
                .collect::<Vec<_>>()
                .join("  ")
                .trim_end()
                .to_string()
        })
        .collect()
}

/// The compact JSON object `agents list --json` prints for one agent.
pub fn row_json(row: &InstanceInspection) -> Value {
    json!({
        "agent": row.template_id,
        "user": user_of(row),
        "instance_id": row.instance_id,
        "status": state(row),
        "lifecycle": row.lifecycle,
        "last_active_at_ms": row.last_active_at_ms,
        "entries": row.frame_entry_count,
        "cost_usd": row.usage_summary.total_cost_usd,
        "model_override": row.model_override,
        "waiting_for": row.suspended_interaction.as_ref().map(|p| json!({
            "interaction_id": p.interaction_id,
            "kind": p.kind,
            "prompt": p.prompt,
        })),
    })
}

/// Whether older parts of the conversation were replaced by a summary.
pub fn compacted(row: &InstanceInspection) -> bool {
    row.compaction_summary.is_some() || row.checkpoint_seq > 0
}

/// Renders one agent's state, usage and pending approval.
pub fn details(row: &InstanceInspection, now_ms: u64) -> Vec<String> {
    let usage = &row.usage_summary;
    let status = clean_line(&state(row));
    let lifecycle = clean_line(&row.lifecycle);
    let status_line = if status == lifecycle {
        format!("status    {status}")
    } else {
        format!("status    {status} ({lifecycle})")
    };
    let mut lines = vec![
        format!("agent     {}", clean_line(&row.template_id)),
        format!("user      {}", clean_line(&user_of(row))),
        status_line,
        format!(
            "active    {}",
            clean_line(&ago(row.last_active_at_ms, now_ms))
        ),
        format!(
            "log       {} entries{}",
            row.frame_entry_count,
            if compacted(row) {
                ", earlier conversation summarized"
            } else {
                ""
            }
        ),
        format!(
            "usage     in {} out {} · {}",
            tokens(usage.tokens_in),
            tokens(usage.tokens_out),
            clean_line(&dollars(usage.total_cost_usd))
        ),
    ];
    if let Some(mode) = row.permission_mode {
        lines.push(format!("mode      {}", crate::status::mode_name(mode)));
    }
    lines.push(match &row.model_override {
        Some(model) => format!(
            "model     {} (switched from the agent's)",
            clean_line(&crate::status::model_name(model))
        ),
        None => "model     the agent's own".to_string(),
    });
    if row.mailbox_queued + row.mailbox_claimed > 0 {
        lines.push(format!(
            "queued    {} waiting, {} running",
            row.mailbox_queued, row.mailbox_claimed
        ));
    }
    if let Some(p) = &row.suspended_interaction {
        lines.push(format!(
            "waiting   {}: {}",
            clean_line(&p.kind),
            clean_line(&p.prompt)
        ));
    }
    lines
}

/// The conversation of `id`, as messages.
///
/// # Errors
///
/// Returns a message when the store cannot be read.
pub async fn messages(store: &dyn BorrilStore, id: &InstanceId) -> Result<Vec<Message>, String> {
    let entries = history::read_all(0, |after, limit| store.list_frame_entries(id, after, limit))
        .await
        .map_err(|e| e.to_string())?;
    Ok(history::messages(&entries))
}

/// The JSON object `agents history --json` prints for one message.
pub fn message_json(message: &Message) -> Value {
    json!({
        "seq": message.seq,
        "speaker": match message.speaker {
            Speaker::User => "user",
            Speaker::Agent => "agent",
        },
        "text": message.text,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn details_name_a_switched_model() {
        let mut switched = row("assistant:alice", 0);
        switched.model_override = Some(borril_kernel::ModelRef {
            provider: "anthropic".into(),
            model: "claude-opus-5-5".into(),
            reasoning_effort: Some(borril_kernel::ReasoningEffort::Low),
        });
        assert!(details(&switched, 0).contains(
            &"model     anthropic/claude-opus-5-5 low (switched from the agent's)".into()
        ));
        assert!(details(&row("assistant:bob", 0), 0).contains(&"model     the agent's own".into()));
        assert_eq!(
            row_json(&switched)["model_override"]["model"],
            "claude-opus-5-5"
        );
    }

    fn row(id: &str, active_ms: u64) -> InstanceInspection {
        serde_json::from_value(json!({
            "instance_id": id,
            "template_id": id.split_once(':').unwrap().0,
            "lifecycle": "hibernated",
            "resident": false,
            "fence": 1,
            "history_version": 1,
            "last_active_at_ms": active_ms,
            "mailbox_queued": 0,
            "mailbox_claimed": 0,
            "latest_event_seq": 0,
            "frame_entry_count": 4,
            "suspended_interaction": null,
            "active_turn": null,
            "active_subagents": 0,
            "usage_summary": serde_json::to_value(borril_runtime::MetricsSummary::default()).unwrap(),
            "core_profile": serde_json::to_value(borril_kernel::CoreProfile::default()).unwrap(),
        }))
        .unwrap()
    }

    #[test]
    fn ages_are_coarse() {
        let now = 10_000_000_000;
        assert_eq!(ago(now - 1_000, now), "just now");
        assert_eq!(ago(now - 45_000, now), "45s ago");
        assert_eq!(ago(now - 12 * 60_000, now), "12m ago");
        assert_eq!(ago(now - 3 * 3_600_000, now), "3h ago");
        assert_eq!(ago(now - 4 * 86_400_000, now), "4d ago");
        assert_eq!(ago(0, now), "never");
    }

    #[test]
    fn the_table_aligns_columns_and_cleans_names() {
        let now = 10_000_000_000;
        let lines = table(
            &[
                row("coach:ada", now - 60_000),
                row("coach:b\u{1b}[2Job", now),
            ],
            now,
        );
        assert!(lines[0].starts_with("AGENT  USER"), "{}", lines[0]);
        assert!(
            lines[1].starts_with("coach  ada   hibernated  1m ago"),
            "{}",
            lines[1]
        );
        assert!(lines[2].contains("bob"));
        assert!(!lines[2].contains('\u{1b}'));
        let json = row_json(&row("coach:ada", 5));
        assert_eq!(json["user"], "ada");
        assert_eq!(json["waiting_for"], Value::Null);
    }

    #[test]
    fn the_table_aligns_by_display_width() {
        let now = 10_000_000_000;
        let mut cjk = row("coach:ada", now - 60_000);
        cjk.template_id = "代理".into();
        let mut emoji = row("coach:bo", now - 120_000);
        emoji.template_id = "🙂bot".into();
        let lines = table(&[cjk, emoji], now);
        let column = |line: &str, needle: &str| {
            let at = line.find(needle).unwrap();
            graphemes::width(&line[..at])
        };
        assert!(lines[1].starts_with("代理   ada"), "{}", lines[1]);
        assert!(lines[2].starts_with("🙂bot  bo"), "{}", lines[2]);
        assert_eq!(column(&lines[0], "USER"), column(&lines[1], "ada"));
        let at = lines[2].rfind("bo").unwrap();
        assert_eq!(column(&lines[0], "USER"), graphemes::width(&lines[2][..at]));
    }

    #[test]
    fn a_cleaned_lifecycle_has_no_escape_sequences() {
        let now = 10_000_000_000;
        let mut cleaned = row("coach:ada", now);
        cleaned.lifecycle = "hib\u{1b}[2Jernated".into();
        assert_eq!(state(&cleaned), "hibernated");
        let lines = table(std::slice::from_ref(&cleaned), now);
        assert!(lines[1].contains("hibernated"), "{}", lines[1]);
        assert!(!lines[1].contains('\u{1b}'));
        assert!(
            !details(&cleaned, now)
                .iter()
                .any(|line| line.contains('\u{1b}'))
        );
    }

    #[test]
    fn details_do_not_repeat_a_matching_lifecycle() {
        let now = 10_000_000_000;
        let lines = details(&row("coach:ada", now), now);
        assert!(lines.contains(&"status    hibernated".to_string()));
        assert!(
            !lines
                .iter()
                .any(|line| line.contains("hibernated (hibernated)"))
        );
        let mut waiting = row("coach:ada", now);
        waiting.lifecycle = "suspended".into();
        waiting.suspended_interaction = Some(
            serde_json::from_value(json!({
                "interaction_id": "i1",
                "kind": "approval",
                "prompt": "run?",
                "payload": {},
                "on_steer": "Cancel",
            }))
            .unwrap(),
        );
        let lines = details(&waiting, now);
        assert!(lines.contains(&"status    waiting (suspended)".to_string()));
    }

    #[test]
    fn details_show_the_permission_mode_and_running_work() {
        let now = 10_000_000_000;
        let plain = details(&row("coach:ada", now), now);
        assert!(!plain.iter().any(|line| line.starts_with("mode ")));
        assert!(!plain.iter().any(|line| line.starts_with("subagents ")));
        let mut busy = row("coach:ada", now);
        busy.permission_mode = Some(borril_kernel::PermissionMode::Plan);
        busy.active_subagents = 2;
        busy.mailbox_queued = 1;
        busy.mailbox_claimed = 3;
        let lines = details(&busy, now);
        assert!(lines.contains(&"mode      plan".to_string()));
        assert!(!lines.iter().any(|line| line.starts_with("subagents ")));
        assert!(lines.contains(&"queued    1 waiting, 3 running".to_string()));
    }
}
