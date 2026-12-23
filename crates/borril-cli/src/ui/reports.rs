//! What the results of `/model`, `/effort`, `/undo`, `/redo` and `/checkpoints` read as.

use crate::completions::Prices;
use crate::editor::MenuItem;
use crate::sanitize::clean_line;
use borril_runtime::{CheckpointTarget, FileChangeKind, RestorePlan, SkipReason};
use serde_json::Value;

fn model_value_name(model: &Value) -> String {
    match serde_json::from_value::<borril_kernel::ModelRef>(model.clone()) {
        Ok(model) => clean_line(&crate::status::model_name(&model)),
        Err(_) => "an unknown model".to_string(),
    }
}

/// Describes the result of `/model` or `/effort`: the models an agent allows with the current
/// one marked, or what a switch changed and what it costs.
///
/// Each line comes with whether it is a notice the user should not miss.
pub(super) fn model_lines(result: &Value, prices: &Prices) -> Vec<(String, bool)> {
    let mut lines = Vec::new();
    if let Some(allowed) = result.get("allowed").and_then(Value::as_array) {
        let current = result.get("current").cloned().unwrap_or(Value::Null);
        let definition = result.get("definition").cloned().unwrap_or(Value::Null);
        let switched = result.get("overridden").and_then(Value::as_bool) == Some(true);
        lines.push((
            format!(
                "model {}{}",
                model_value_name(&current),
                if switched {
                    format!(" (switched from {})", model_value_name(&definition))
                } else {
                    String::new()
                }
            ),
            false,
        ));
        lines.push((
            clean_line(&format!(
                "  {} default  agent's own model: {}",
                if switched { " " } else { "▸" },
                model_value_name(&definition)
            )),
            false,
        ));
        for model in allowed {
            let provider = model.get("provider").and_then(Value::as_str).unwrap_or("");
            let name = model.get("model").and_then(Value::as_str).unwrap_or("");
            let is_current = switched
                && current.get("provider").and_then(Value::as_str) == Some(provider)
                && current.get("model").and_then(Value::as_str) == Some(name);
            let efforts: Vec<&str> = model
                .get("reasoning_efforts")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            let efforts = if efforts.is_empty() {
                String::new()
            } else {
                format!("  efforts: {}", efforts.join(", "))
            };
            let name = format!("{provider}/{name}");
            let price = prices
                .get(&name)
                .map(|price| format!("  {price}"))
                .unwrap_or_default();
            lines.push((
                clean_line(&format!(
                    "  {} {name}{price}{efforts}",
                    if is_current { "▸" } else { " " }
                )),
                false,
            ));
        }
        lines.push((
            "switch with /model NAME [effort], /effort LEVEL, or /model default".to_string(),
            false,
        ));
        return lines;
    }
    let current = result.get("current").cloned().unwrap_or(Value::Null);
    let previous = result.get("previous").cloned().unwrap_or(Value::Null);
    let same_model = match (
        previous.get("provider").and_then(Value::as_str),
        previous.get("model").and_then(Value::as_str),
        current.get("provider").and_then(Value::as_str),
        current.get("model").and_then(Value::as_str),
    ) {
        (
            Some(previous_provider),
            Some(previous_model),
            Some(current_provider),
            Some(current_model),
        ) => previous_provider == current_provider && previous_model == current_model,
        _ => false,
    };
    let subject = if same_model { "effort" } else { "model" };
    lines.push((
        format!(
            "⇄ {subject} {} from the next turn",
            model_value_name(&current)
        ),
        false,
    ));
    if result
        .get("compacts_before_next_turn")
        .and_then(Value::as_bool)
        == Some(true)
    {
        lines.push((
            "  the history is over the new model's threshold and is summarized first".to_string(),
            true,
        ));
    }
    let cold = result
        .get("cold_prefix_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if cold > 0 {
        let cost = result
            .get("cold_prefix_cost_microdollars")
            .and_then(Value::as_u64)
            .map(|micro| format!(", about {}", crate::status::dollars(micro as f64 / 1e6)))
            .unwrap_or_default();
        lines.push((
            format!(
                "  the next turn reads {} prompt tokens without a cache hit{cost}",
                crate::status::tokens(cold)
            ),
            false,
        ));
    }
    lines
}

/// Describes an undo or redo report: how many turns moved and what stays done.
pub(super) fn head_move_lines(verb: &str, report: &Value) -> Vec<(String, bool)> {
    let turns = report
        .get("turn_ids")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let mut lines = vec![(
        format!(
            "{} {verb} {turns} turn{}",
            if verb == "undid" { "↶" } else { "↷" },
            if turns == 1 { "" } else { "s" }
        ),
        false,
    )];
    if verb != "undid" {
        return lines;
    }
    for effect in report
        .get("side_effects")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let text = match effect.get("kind").and_then(Value::as_str) {
            Some("tool_call") => format!(
                "  ⚠ {} ran{} and is not undone",
                clean_line(
                    effect
                        .get("tool_name")
                        .and_then(Value::as_str)
                        .unwrap_or("a tool")
                ),
                if effect.get("is_error").and_then(Value::as_bool) == Some(true) {
                    " (with an error)"
                } else {
                    ""
                }
            ),
            Some("profile_patch") => "  ⚠ a profile change stays in the profile".to_string(),
            _ => "  ⚠ a side effect stays done".to_string(),
        };
        lines.push((text, true));
    }
    lines
}

fn plural(n: usize, word: &str) -> String {
    format!("{n} {word}{}", if n == 1 { "" } else { "s" })
}

/// The checkpoint that matches the conversation after `/undo` or `/redo` reported `report`:
/// before the first turn undone, or after the last turn redone.
pub(super) fn restore_target(command: &str, report: &Value) -> Option<CheckpointTarget> {
    let turns = report.get("turn_ids").and_then(Value::as_array)?;
    match command {
        "undo" => turns.first()?.as_str().map(CheckpointTarget::before),
        "redo" => turns.last()?.as_str().map(CheckpointTarget::after),
        _ => None,
    }
}

/// Describes what restoring files after an undo or redo would change, and what blocks it.
pub(super) fn restore_plan_lines(plan: &RestorePlan) -> Vec<(String, bool)> {
    let mut lines = vec![(
        format!(
            "  files the agent changed: {} to put back",
            plan.changes.len()
        ),
        false,
    )];
    for change in &plan.changes {
        let mark = match change.kind {
            FileChangeKind::Modify => "~",
            FileChangeKind::Create => "+",
            FileChangeKind::Delete => "-",
        };
        lines.push((format!("    {mark} {}", clean_line(&change.path)), false));
    }
    lines.extend(skipped_lines(plan).into_iter().map(|l| (l, true)));
    if !plan.conflicts.is_empty() {
        lines.push((
            format!(
                "  ⚠ {} changed outside the agent since; restoring overwrites them:",
                plural(plan.conflicts.len(), "file")
            ),
            true,
        ));
        for path in &plan.conflicts {
            lines.push((format!("    ! {}", clean_line(path)), true));
        }
    }
    lines
}

/// Describes the paths a restore leaves as they are, such as nested repositories.
pub(super) fn skipped_lines(plan: &RestorePlan) -> Vec<String> {
    plan.skipped
        .iter()
        .map(|s| {
            let why = match s.reason {
                SkipReason::NestedRepository => {
                    "a nested git repository; its files are not checkpointed"
                }
                SkipReason::TooLarge => "too large to checkpoint",
                SkipReason::UnsupportedName => "its name is not valid UTF-8",
            };
            format!("  ⚠ not restored: {} ({why})", clean_line(&s.path))
        })
        .collect()
}

/// The question asked before files are restored.
pub(super) fn restore_prompt(plan: &RestorePlan) -> String {
    let files = plural(plan.changes.len() + plan.conflicts.len(), "file");
    if plan.conflicts.is_empty() {
        format!("also restore {files}? [y/N] › ")
    } else {
        format!("also restore {files}, overwriting the changes outside the agent? [a]ll / [N]o › ")
    }
}

/// Whether `answer` agrees to the restore `plan` asks about. With conflicts, only `a` or
/// `all` agrees, because restoring them overwrites the user's own changes.
pub(super) fn restore_answer(plan: &RestorePlan, answer: &str) -> bool {
    let answer = answer.trim().to_lowercase();
    if plan.conflicts.is_empty() {
        matches!(answer.as_str(), "y" | "yes")
    } else {
        matches!(answer.as_str(), "a" | "all")
    }
}

/// Describes a finished restore.
pub(super) fn restored_lines(plan: &RestorePlan) -> Vec<(String, bool)> {
    if plan.applied {
        vec![(
            format!("⟲ restored {}", plural(plan.changes.len(), "file")),
            false,
        )]
    } else if !plan.conflicts.is_empty() {
        vec![(
            format!(
                "nothing restored: {} changed again meanwhile",
                plan.conflicts
                    .iter()
                    .map(|p| clean_line(p))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            true,
        )]
    } else {
        vec![("files already match".to_string(), false)]
    }
}

/// Describes the turns `/checkpoints` lists, oldest first.
pub(super) fn checkpoint_lines(result: &Value) -> Vec<String> {
    let turns = result.as_array().cloned().unwrap_or_default();
    if turns.is_empty() {
        return vec!["no file checkpoints yet".to_string()];
    }
    let mut lines = vec![format!(
        "file checkpoints for {}:",
        plural(turns.len(), "turn")
    )];
    for (i, turn) in turns.iter().enumerate() {
        let changed: Vec<String> = turn
            .get("changed")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(clean_line)
            .collect();
        let detail = if turn.get("after").and_then(Value::as_bool) != Some(true) {
            "unfinished".to_string()
        } else if changed.is_empty() {
            "no files changed".to_string()
        } else if changed.len() > 4 {
            format!("{}, … {} more", changed[..3].join(", "), changed.len() - 3)
        } else {
            changed.join(", ")
        };
        lines.push(format!("  {:>3}. {detail}", i + 1));
    }
    lines
}

pub(super) fn compact_json(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

pub(super) fn effort_choices(current: Option<&str>, items: &[MenuItem]) -> String {
    let choices = items
        .iter()
        .map(|item| item.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    match current {
        Some(current) => format!("effort {current} · choose {choices}"),
        None => format!("effort: choose {choices}"),
    }
}
