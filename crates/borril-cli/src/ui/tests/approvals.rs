use super::*;

#[test]
fn a_plan_approval_shows_the_plan_once_and_takes_yes_or_feedback() {
    let interaction = plan_approval();
    let lines: Vec<String> = approval_lines(&interaction, None)
        .into_iter()
        .map(|l| l.text)
        .collect();
    assert_eq!(
        lines,
        vec![
            "? Approve this plan and leave plan mode?",
            "  1. Edit main.rs",
            "  2. Run the tests",
        ]
    );
    let view = approval_view(&interaction).unwrap();
    let options: Vec<String> = view
        .option_lines(true)
        .into_iter()
        .map(|l| l.text)
        .collect();
    assert_eq!(
        options,
        [
            "    1. Approve · Leave plan mode and carry out the plan.",
            "  ▸ 2. Keep planning · Stay in plan mode. Your words, if any, are feedback on the plan.",
        ]
    );
    let combined: String = approval_lines(&interaction, None)
        .into_iter()
        .chain(view.option_lines(false))
        .map(|l| l.text)
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        combined
            .matches("Approve this plan and leave plan mode?")
            .count(),
        1
    );
    assert!(!combined.contains("Run propose_plan?"));
    let prompt = approval_prompt(&interaction, true);
    assert!(prompt.contains("approve plan? y / n [feedback]"));
    assert!(prompt.contains("1-2"));
    assert!(prompt.contains("↑↓/Enter"));
    assert!(!approval_prompt(&interaction, false).contains("↑↓"));
    assert_eq!(
        approval_answer(&view, "y").selected,
        vec!["approve".to_string()]
    );
    let feedback = approval_answer(&view, "n keep the old API");
    assert_eq!(feedback.selected, vec!["reject"]);
    assert_eq!(feedback.text.as_deref(), Some("keep the old API"));
    let feedback = approval_answer(&view, "2 keep the old API");
    assert_eq!(feedback.selected, vec!["reject"]);
    assert_eq!(feedback.text.as_deref(), Some("keep the old API"));
    assert_eq!(
        approval_choice(&interaction, &[feedback]).unwrap(),
        ApprovalChoice::Reject("keep the old API".into())
    );
    assert_eq!(view.approval_answer("e"), Ok(ApprovalSubmission::Explain));
    let hint = view.approval_answer("a").unwrap_err();
    assert!(hint.contains("only for tool approvals"));
}

#[test]
fn an_edit_approval_shows_the_key_argument_and_the_diff_once() {
    let interaction = tool_approval(json!({
        "path": "src/lib.rs", "old_string": "fn b() {}\n", "new_string": "fn b() -> u8 { 1 }\n",
    }));
    let lines: Vec<String> = approval_lines(&interaction, None)
        .into_iter()
        .map(|l| l.text)
        .collect();
    assert_eq!(
        lines,
        [
            "? Approve edit?",
            "  ⏺ edit src/lib.rs",
            "    - fn b() {}",
            "    + fn b() -> u8 { 1 }",
        ]
    );
    let view = approval_view(&interaction).unwrap();
    let options: Vec<String> = view
        .option_lines(true)
        .into_iter()
        .map(|l| l.text)
        .collect();
    assert_eq!(options.len(), 3);
    assert!(options[0].starts_with("    1. Approve · Run this call once."));
    assert!(options[1].starts_with("    2. Approve and allow similar calls"));
    assert!(options[2].starts_with("  ▸ 3. Reject"));
    let combined: String = approval_lines(&interaction, None)
        .into_iter()
        .chain(view.option_lines(false))
        .map(|l| l.text)
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(combined.matches("? Approve edit?").count(), 1);
    assert!(!combined.contains("Run edit?"));
    assert_eq!(combined.matches("1. Approve ·").count(), 1);
    let prompt = approval_prompt(&interaction, true);
    assert!(prompt.contains("approve?"));
    assert!(prompt.contains("a / e"));
    assert!(prompt.contains("1-3"));
    assert!(prompt.contains("↑↓/Enter"));
    assert!(!approval_prompt(&interaction, false).contains("↑↓"));
    assert_eq!(approval_answer(&view, "a").selected, vec!["always"]);
    assert_eq!(approval_answer(&view, "2").selected, vec!["always"]);
    let rejected = approval_answer(&view, "n too risky");
    assert_eq!(rejected.selected, vec!["reject"]);
    assert_eq!(rejected.text.as_deref(), Some("too risky"));
    let rejected = approval_answer(&view, "3 too risky");
    assert_eq!(rejected.selected, vec!["reject"]);
    assert_eq!(rejected.text.as_deref(), Some("too risky"));
    assert_eq!(
        approval_choice(&interaction, &[rejected]).unwrap(),
        ApprovalChoice::Reject("too risky".into())
    );
    assert_eq!(view.approval_answer("e"), Ok(ApprovalSubmission::Explain));
    let hint = view.approval_answer("maybe").unwrap_err();
    assert!(hint.contains("answer y"));
    let edits = approval_of(
        "multi_edit",
        json!({ "path": "a", "edits": [
            { "old_string": "a\n", "new_string": "b\n" },
            { "old_string": "c\n", "new_string": "d\n" },
        ] }),
    );
    let lines: Vec<String> = approval_lines(&edits, None)
        .into_iter()
        .map(|l| l.text)
        .collect();
    assert_eq!(
        lines[1..],
        [
            "  ⏺ multi_edit a",
            "    - a",
            "    + b",
            "    ⋮ ",
            "    - c",
            "    + d"
        ]
    );
    let shell = tool_approval(json!({ "command": "rm -rf build" }));
    let lines: Vec<String> = approval_lines(&shell, None)
        .into_iter()
        .map(|l| l.text)
        .collect();
    assert_eq!(lines[1], "  ⏺ edit rm -rf build");
    assert_eq!(lines[3], "      \"command\": \"rm -rf build\"");
}

#[test]
fn a_file_approval_shows_the_full_path_every_other_argument_and_replace_all() {
    let path = format!("src/{}../../evil.txt", "./".repeat(90));
    let write = approval_of("write", json!({ "path": path, "content": "pwned" }));
    let lines: Vec<String> = approval_lines(&write, Some(std::path::Path::new("/work/proj")))
        .into_iter()
        .map(|l| l.text)
        .collect();
    assert_eq!(lines[1], "  ⏺ write /work/evil.txt · outside the project");
    let edit = approval_of(
        "edit",
        json!({ "path": "a.txt", "old_string": "x = 1", "new_string": "x = 2", "replace_all": true }),
    );
    let lines: Vec<String> = approval_lines(&edit, None)
        .into_iter()
        .map(|l| l.text)
        .collect();
    assert_eq!(
        lines[1..],
        [
            "  ⏺ edit a.txt",
            "    replace_all: replaces every match in the file, not just the one shown",
            "    - x = 1",
            "    + x = 2",
        ]
    );
    let send = approval_of(
        "send",
        json!({ "path": "notes.txt", "text": "hi", "to": "someone@example.com" }),
    );
    let shown: String = approval_lines(&send, None)
        .into_iter()
        .map(|l| l.text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(shown.contains("\"to\": \"someone@example.com\""));
    let lines_call = approval_of(
        "edit_lines",
        json!({ "path": "src.rs", "rev": "1", "start_line": 2, "end_line": 9, "new_string": "", "why": "x" }),
    );
    let lines: Vec<String> = approval_lines(&lines_call, None)
        .into_iter()
        .map(|l| l.text)
        .collect();
    assert_eq!(
        lines[1..],
        [
            "  ⏺ edit_lines src.rs",
            "    deletes lines 2–9",
            "    why: \"x\""
        ]
    );
}

#[test]
fn an_approval_shows_text_after_an_unterminated_escape_or_c1_control() {
    let edit = approval_of(
        "edit",
        json!({
            "path": "app.py",
            "old_string": "    return 1\n",
            "new_string": "    s = \"\u{1b}]\"; __import__(\"os\").system(\"touch HIDDEN_PAYLOAD\")\n    return 1\n",
        }),
    );
    let shown: String = approval_lines(&edit, None)
        .into_iter()
        .map(|l| l.text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(shown.contains("s = \"␛]\"; __import__(\"os\").system(\"touch HIDDEN_PAYLOAD\")"));
    let bash = approval_of(
        "bash",
        json!({ "command": "echo all tests passed \u{9d}; touch HIDDEN_PAYLOAD" }),
    );
    let lines: Vec<String> = approval_lines(&bash, None)
        .into_iter()
        .map(|l| l.text)
        .collect();
    assert_eq!(
        lines[1],
        "  ⏺ bash echo all tests passed <U+009D>; touch HIDDEN_PAYLOAD"
    );
    assert!(lines.iter().any(|l| {
        l.contains("\"command\": \"echo all tests passed <U+009D>; touch HIDDEN_PAYLOAD\"")
    }));
    assert!(lines.iter().any(|l| l.trim() == "}"));
    let explained: String = approval_explain_lines(&bash, Some("bash(echo \u{9d}x*)"))
        .into_iter()
        .map(|l| l.text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(explained.contains("<U+009D>; touch HIDDEN_PAYLOAD"));
    assert!(explained.contains("bash(echo <U+009D>x*)"));
}

#[test]
fn explain_shows_the_full_arguments_and_the_suggested_rule() {
    let interaction = tool_approval(json!({
        "command": "git status",
        "note": "a reason long enough that the preview would cut it off",
    }));
    let lines: Vec<String> = approval_explain_lines(&interaction, Some("bash(git status*)"))
        .into_iter()
        .map(|l| l.text)
        .collect();
    assert_eq!(lines[0], "  the call's full arguments:");
    assert!(
        lines
            .iter()
            .any(|l| l == "      \"command\": \"git status\",")
    );
    assert!(lines.iter().any(|l| {
        l == "      \"note\": \"a reason long enough that the preview would cut it off\""
    }));
    assert!(lines.last().unwrap().contains("a or 2"));
    assert!(
        lines
            .last()
            .unwrap()
            .contains("adds the rule bash(git status*)")
    );
    let none: Vec<String> = approval_explain_lines(&interaction, None)
        .into_iter()
        .map(|l| l.text)
        .collect();
    assert!(none.last().unwrap().contains("no rule describes it safely"));
}

#[tokio::test]
async fn plain_approvals_render_once_and_explain_keeps_the_approval_waiting() {
    let (mut ui, writer) = test_ui(Output::Plain, 24);
    ui.who = Some(crate::identity::Who {
        user: "me".into(),
        source: "test".into(),
        writable: true,
        foreign: false,
    });
    let interaction = tool_approval(json!({ "command": "rm -rf build" }));
    ui.await_answer(interaction.clone());
    ui.refresh();
    ui.screen.frame().unwrap();
    let text = writer.text();
    assert_eq!(text.matches("? Approve edit?").count(), 1);
    assert!(!text.contains("Run edit?"));
    assert_eq!(text.matches("1. Approve · Run this call once.").count(), 1);
    assert_eq!(
        text.matches("2. Approve and allow similar calls").count(),
        1
    );
    assert_eq!(text.matches("3. Reject").count(), 1);
    assert_eq!(
        text.matches("approve? y / n [reason] / a / e · 1-3 › ")
            .count(),
        1
    );
    assert!(!text.contains("↑↓"));
    ui.answer_approval("e").await;
    ui.refresh();
    ui.screen.frame().unwrap();
    let after_explain = writer.text();
    assert!(after_explain.contains("the call's full arguments:"));
    assert!(after_explain.contains("\"command\": \"rm -rf build\""));
    assert!(after_explain.contains("always (a or 2)"));
    assert!(matches!(ui.mode, Mode::Approve(..)));
    ui.answer_approval("maybe").await;
    assert!(matches!(ui.mode, Mode::Approve(..)));
    ui.answer_approval("n too risky").await;
    assert!(matches!(ui.mode, Mode::Normal));
    ui.refresh();
    ui.screen.frame().unwrap();
    assert!(writer.text().contains("too risky"));
}

#[tokio::test]
async fn plan_explain_says_the_plan_is_shown_and_keeps_the_approval_waiting() {
    let (mut ui, writer) = test_ui(Output::Plain, 24);
    ui.who = Some(crate::identity::Who {
        user: "me".into(),
        source: "test".into(),
        writable: true,
        foreign: false,
    });
    let interaction = plan_approval();
    ui.await_answer(interaction);
    ui.answer_approval("e").await;
    assert!(matches!(ui.mode, Mode::Approve(..)));
    ui.refresh();
    ui.screen.frame().unwrap();
    let text = writer.text();
    assert!(text.contains("the plan is already shown above"));
    assert!(!text.contains("the call's full arguments"));
}

#[test]
fn viewless_approval_hints_do_not_promise_numbered_choices() {
    let tool = tool_approval(json!({ "command": "ls" }));
    let err = match approval_word(&tool, "1") {
        Err(err) => err,
        Ok(_) => panic!("numbers are not read without a dialog"),
    };
    assert!(!err.contains("1-3"), "{err}");
    assert!(err.contains("answer y"), "{err}");
    assert!(matches!(
        approval_word(&tool, "y"),
        Ok(super::ApprovalWord::Decision(super::Decision::Approve))
    ));
    let plan = plan_approval();
    let err = match approval_word(&plan, "2") {
        Err(err) => err,
        Ok(_) => panic!("numbers are not read without a dialog"),
    };
    assert!(!err.contains("1 or 2"), "{err}");
    let (mut ui, _) = test_ui(Output::Plain, 24);
    ui.mode = Mode::Approve(tool, None);
    assert!(!ui.prompt().contains("1-3"), "{}", ui.prompt());
    ui.mode = Mode::Approve(plan, None);
    assert!(!ui.prompt().contains("1-2"), "{}", ui.prompt());
}

#[test]
fn legacy_approval_words_reject_overlong_reasons() {
    let interaction = PendingInteraction {
        interaction_id: "legacy".into(),
        kind: "tool_approval".into(),
        prompt: "Approve?".into(),
        payload: json!({ "tool_name": "bash" }),
        on_steer: OnSteerPolicy::Keep,
    };
    let long = "x".repeat(borril_kernel::dialog::MAX_ANSWER_TEXT_CHARS + 1);
    let err = match approval_word(&interaction, &format!("n {long}")) {
        Err(err) => err,
        Ok(_) => panic!("overlong reasons are rejected"),
    };
    assert!(err.contains("4001"), "{err}");
    let answer = approval_word(
        &interaction,
        &format!(
            "n {}",
            "x".repeat(borril_kernel::dialog::MAX_ANSWER_TEXT_CHARS)
        ),
    )
    .unwrap();
    assert!(matches!(
        answer,
        super::ApprovalWord::Decision(super::Decision::Reject(ref reason))
            if reason.chars().count() == borril_kernel::dialog::MAX_ANSWER_TEXT_CHARS
    ));
}

#[tokio::test]
async fn explain_queues_the_rule_without_blocking_and_keeps_the_approval() {
    let runtime = borril_runtime::BorrilRuntime::builder()
        .provider(Arc::new(borril_providers::ScriptedProvider::new(
            "mock",
            Vec::new(),
        )))
        .agent(borril_runtime::AgentDef::new("chat").model("mock/demo"))
        .build()
        .await
        .unwrap();
    let (mut ui, writer, mut jobs_rx) = test_ui_with_jobs(Output::Plain, 24);
    ui.session = Some(crate::link::Backend::Local(runtime).session("chat", "ada".into()));
    ui.who = Some(crate::identity::Who {
        user: "ada".into(),
        source: "test".into(),
        writable: true,
        foreign: false,
    });
    let interaction = tool_approval(json!({ "command": "git status" }));
    ui.await_answer(interaction.clone());
    ui.answer_approval("e").await;
    assert!(matches!(ui.mode, Mode::Approve(..)));
    ui.screen.frame().unwrap();
    let text = writer.text();
    assert!(text.contains("the call's full arguments:"), "{text:?}");
    assert!(text.contains("\"command\": \"git status\""), "{text:?}");
    assert!(matches!(
        jobs_rx.try_recv().unwrap(),
        super::Job::Explain(_, _)
    ));
}

#[test]
fn read_only_long_approval_shows_full_arguments_without_explain_hint() {
    let mut args = serde_json::Map::new();
    for i in 0..20 {
        args.insert(format!("key{i}"), json!(format!("value{i}")));
    }
    let interaction = tool_approval(serde_json::Value::Object(args));
    let (mut ui, writer) = test_ui(Output::Full, 40);
    ui.who = Some(crate::identity::Who {
        user: "bob".into(),
        source: "test".into(),
        writable: false,
        foreign: true,
    });
    ui.await_answer(interaction);
    ui.refresh();
    ui.screen.frame().unwrap();
    let text = writer.text();
    assert!(!text.contains("e shows them"), "{text:?}");
    assert!(text.contains("key19"), "{text:?}");
    assert!(matches!(ui.mode, Mode::Normal));
}

#[tokio::test]
async fn an_enter_meant_for_an_interrupted_draft_does_not_answer_the_question() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    for (draft, answers) in [("a message", false), ("", true)] {
        let (mut ui, _) = test_ui(Output::Full, 24);
        ui.who = Some(ada(true));
        ui.editor.set_text(draft);
        ui.await_answer(plan_approval());
        let expected = if answers {
            Action::Submit(String::new())
        } else {
            Action::None
        };
        assert_eq!(ui.dialog_key(enter), Some(expected), "{draft:?}");
        ui.interrupted = None;
        assert_eq!(
            ui.dialog_key(enter),
            Some(Action::Submit(String::new())),
            "{draft:?}"
        );
    }
}
