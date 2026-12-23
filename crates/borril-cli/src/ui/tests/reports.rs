use super::*;
use crate::completions::Prices;

#[test]
fn an_export_is_private_never_overwrites_and_is_skipped_when_nothing_is_stored() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("borril-export-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    assert!(
        write_export(&dir, "someone-new", 1, &serde_json::Value::Null)
            .unwrap()
            .is_none()
    );
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    let export = json!({ "messages": ["my db password is hunter2-xyz"] });
    let path = write_export(&dir, "a/b", 2, &export).unwrap().unwrap();
    assert_eq!(path, dir.join("borril-export-a_b-2.json"));
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    assert!(write_export(&dir, "a/b", 2, &export).is_err());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn the_model_list_marks_the_current_model_and_its_efforts() {
    let status = json!({
        "current": { "provider": "anthropic", "model": "claude-opus-5-5", "reasoning_effort": "high" },
        "definition": { "provider": "anthropic", "model": "claude-sonnet-5-5" },
        "overridden": true,
        "allowed": [
            { "provider": "anthropic", "model": "claude-sonnet-5-5", "priced": true },
            { "provider": "anthropic", "model": "claude-opus-5-5",
              "reasoning_efforts": ["low", "high"], "priced": true },
            { "provider": "soup", "model": "router/large", "priced": false },
        ],
    });
    let price = "$4 in, $20 out".to_string();
    let prices = Prices::from([("anthropic/claude-opus-5-5".to_string(), price)]);
    let lines: Vec<String> = model_lines(&status, &prices)
        .into_iter()
        .map(|(l, _)| l)
        .collect();
    assert_eq!(
        lines[0],
        "model anthropic/claude-opus-5-5 high (switched from anthropic/claude-sonnet-5-5)"
    );
    assert_eq!(
        lines[1],
        "    default  agent's own model: anthropic/claude-sonnet-5-5"
    );
    assert_eq!(lines[2], "    anthropic/claude-sonnet-5-5");
    assert_eq!(
        lines[3],
        "  ▸ anthropic/claude-opus-5-5  $4 in, $20 out  efforts: low, high"
    );
    assert_eq!(lines[4], "    soup/router/large");
    assert!(lines[5].contains("/effort"));

    let own = json!({
        "current": { "provider": "anthropic", "model": "claude-sonnet-5-5" },
        "definition": { "provider": "anthropic", "model": "claude-sonnet-5-5" },
        "overridden": false,
        "allowed": [
            { "provider": "anthropic", "model": "claude-sonnet-5-5", "priced": true },
        ],
    });
    let lines: Vec<String> = model_lines(&own, &Prices::new())
        .into_iter()
        .map(|(l, _)| l)
        .collect();
    assert_eq!(
        lines[1],
        "  ▸ default  agent's own model: anthropic/claude-sonnet-5-5"
    );
    assert_eq!(lines[2], "    anthropic/claude-sonnet-5-5");
    assert_eq!(
        lines[1].matches('▸').count() + lines[2].matches('▸').count(),
        1
    );
}

#[test]
fn a_switch_reports_the_compaction_and_the_cold_prefix() {
    let switch = json!({
        "previous": { "provider": "anthropic", "model": "claude-sonnet-5-5" },
        "current": { "provider": "anthropic", "model": "claude-haiku-5-5" },
        "overridden": true,
        "compacts_before_next_turn": true,
        "cold_prefix_tokens": 42_000,
        "cold_prefix_cost_microdollars": 52_500,
    });
    let lines = model_lines(&switch, &Prices::new());
    assert_eq!(
        lines[0],
        (
            "⇄ model anthropic/claude-haiku-5-5 from the next turn".to_string(),
            false
        )
    );
    assert!(lines[1].1);
    assert_eq!(
        lines[2].0,
        "  the next turn reads 42.0k prompt tokens without a cache hit, about $0.0525"
    );
    let effort_only = json!({
        "previous": { "provider": "a", "model": "m", "reasoning_effort": "high" },
        "current": { "provider": "a", "model": "m", "reasoning_effort": "low" },
        "cold_prefix_tokens": 0,
    });
    let lines = model_lines(&effort_only, &Prices::new());
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].0, "⇄ effort a/m low from the next turn");
    assert!(!lines[0].0.contains("model"));
}

#[test]
fn a_restore_plan_lists_the_files_and_asks_harder_when_it_overwrites_user_edits() {
    let clean = plan(
        &[
            ("a.rs", FileChangeKind::Modify),
            ("new.rs", FileChangeKind::Delete),
        ],
        &[],
    );
    let lines: Vec<String> = restore_plan_lines(&clean)
        .into_iter()
        .map(|l| l.0)
        .collect();
    assert_eq!(
        lines,
        [
            "  files the agent changed: 2 to put back",
            "    ~ a.rs",
            "    - new.rs"
        ]
    );
    assert_eq!(restore_prompt(&clean), "also restore 2 files? [y/N] › ");
    assert!(restore_answer(&clean, " Y "));
    assert!(!restore_answer(&clean, ""));
    assert!(!restore_answer(&clean, "a"));

    let conflicted = plan(&[("a.rs", FileChangeKind::Create)], &["mine.rs"]);
    let lines = restore_plan_lines(&conflicted);
    assert_eq!(lines[1].0, "    + a.rs");
    assert!(lines[2].1, "conflicts are warnings");
    assert_eq!(lines[3].0, "    ! mine.rs");
    assert!(restore_prompt(&conflicted).contains("[a]ll / [N]o"));
    assert!(!restore_answer(&conflicted, "y"));
    assert!(restore_answer(&conflicted, "all"));

    let mut nested = plan(&[("a.rs", FileChangeKind::Modify)], &[]);
    nested.skipped.push(borril_runtime::SkippedPath {
        path: "vendor/lib".into(),
        reason: borril_runtime::SkipReason::NestedRepository,
    });
    let lines = restore_plan_lines(&nested);
    assert_eq!(
        lines[2],
        (
            "  ⚠ not restored: vendor/lib (a nested git repository; its files are not \
             checkpointed)"
                .to_string(),
            true
        )
    );
}

#[test]
fn undo_restores_to_before_its_first_turn_and_redo_to_after_its_last() {
    let report = json!({ "turn_ids": ["t1", "t2"] });
    assert_eq!(
        restore_target("undo", &report),
        Some(borril_runtime::CheckpointTarget::before("t1"))
    );
    assert_eq!(
        restore_target("redo", &report),
        Some(borril_runtime::CheckpointTarget::after("t2"))
    );
    assert_eq!(restore_target("undo", &json!({})), None);
}

#[test]
fn a_finished_restore_and_the_checkpoint_list_read_plainly() {
    let mut done = plan(&[("a.rs", FileChangeKind::Modify)], &[]);
    done.applied = true;
    assert_eq!(restored_lines(&done)[0].0, "⟲ restored 1 file");
    let blocked = plan(&[], &["a.rs"]);
    assert_eq!(
        restored_lines(&blocked)[0].0,
        "nothing restored: a.rs changed again meanwhile"
    );
    assert_eq!(checkpoint_lines(&json!([])), ["no file checkpoints yet"]);
    let listed = checkpoint_lines(&json!([
        { "turn_id": "t1", "before": true, "after": true, "changed": ["a", "b", "c", "d", "e"] },
        { "turn_id": "t2", "before": true, "after": false, "changed": [] },
    ]));
    assert_eq!(
        listed,
        [
            "file checkpoints for 2 turns:",
            "    1. a, b, c, … 2 more",
            "    2. unfinished"
        ]
    );
}

#[test]
fn an_undo_report_names_the_turns_and_what_stays_done() {
    let report = json!({
        "turn_ids": ["t1", "t2"],
        "side_effects": [
            { "kind": "tool_call", "turn_id": "t1", "call_id": "c1",
              "tool_name": "send\u{1b}[2Jmail", "is_error": false },
            { "kind": "profile_patch", "turn_id": "t2", "patch": {} },
        ],
    });
    let lines = head_move_lines("undid", &report);
    assert_eq!(lines[0], ("↶ undid 2 turns".to_string(), false));
    assert_eq!(lines[1].0, "  ⚠ sendmail ran and is not undone");
    assert!(lines[2].0.contains("profile change"));
    assert!(lines[1].1 && lines[2].1);
    assert_eq!(
        head_move_lines("redid", &json!({ "turn_ids": ["t1"] })),
        vec![("↷ redid 1 turn".to_string(), false)]
    );
}

#[test]
fn help_has_grouped_sections_shortcuts_and_fits_the_width() {
    let commands = vec![
        command(
            "theme",
            "Show or switch the terminal colour theme",
            CommandKind::Ui,
        ),
        command(
            "compact",
            "Summarize older history now",
            CommandKind::Session,
        ),
        command("help", "Show commands and keys", CommandKind::Ui),
        command(
            "notes:check",
            "Check the notes for spelling",
            CommandKind::Handler,
        ),
    ];
    let lines = help_lines(&commands, 60);
    let text: Vec<String> = lines.iter().map(|l| l.text.clone()).collect();
    assert_eq!(text[0], "Commands");
    assert!(text.iter().any(|l| l.contains("Agent commands")));
    assert!(text.iter().any(|l| l.contains("/compact")));
    assert!(text.iter().any(|l| l.contains("/notes:check")));
    assert!(text.iter().any(|l| l.contains("Ctrl+G")));
    assert!(text.iter().any(|l| l.contains("Ctrl+Z / Ctrl+Y")));
    assert!(!text.iter().any(|l| l.starts_with("  session")));
    let compact = text.iter().position(|l| l.contains("/compact")).unwrap();
    let help = text.iter().position(|l| l.contains("/help")).unwrap();
    let theme = text.iter().position(|l| l.contains("/theme")).unwrap();
    assert!(compact < help && help < theme);
    for line in &lines {
        assert!(
            line.text.width() <= 60,
            "{:?} is too wide for 60",
            line.text
        );
    }
    let narrow = help_lines(
        &[command(
            "supercalifragilistic",
            "averyveryveryverylongunbrokenword and more",
            CommandKind::Ui,
        )],
        5,
    );
    assert!(
        narrow.iter().all(|line| line.text.width() <= 5),
        "{narrow:?}"
    );
}

#[test]
fn the_busy_line_stays_on_one_row_and_sheds_hints_as_width_shrinks() {
    let wide = busy_line_for("running a_very_long_tool_name", 12, 2, 0, 120);
    assert!(wide.text.width() <= 120);
    assert!(wide.text.contains("alt+enter queues"));
    assert!(wide.text.contains("2 queued"));
    let medium = busy_line_for("running a_very_long_tool_name", 12, 2, 0, 40);
    assert!(medium.text.width() <= 40);
    assert!(!medium.text.contains("esc interrupts"));
    assert!(medium.text.contains("running"));
    let tiny = busy_line_for("running a_very_long_tool_name", 12, 2, 0, 12);
    assert_eq!(tiny.text.width(), 12);
    assert!(tiny.text.ends_with('…'));
    assert_eq!(busy_line_for("thinking", 0, 0, 0, 0).text, "");
    let filled = busy_line_for("thinking", 0, 0, 0, 40);
    let outline = busy_line_for("thinking", 0, 0, 1, 40);
    assert!(filled.text.starts_with("● thinking"), "{}", filled.text);
    assert!(outline.text.starts_with("○ thinking"), "{}", outline.text);
    assert_eq!(busy_line_for("thinking", 0, 0, 2, 40), filled);
    assert_eq!(filled.spans[0].style, Style::default());
    assert_eq!(outline.spans[0].style, Style::default());
}
