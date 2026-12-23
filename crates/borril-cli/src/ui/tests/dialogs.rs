use super::*;

#[tokio::test]
async fn overlong_free_text_and_rejection_keep_the_dialog_waiting() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let long = "x".repeat(borril_kernel::dialog::MAX_ANSWER_TEXT_CHARS + 1);
    for output in [Output::Plain, Output::Full] {
        let (mut ui, writer) = test_ui(output, 24);
        let dialog = Dialog {
            id: "ask_c1".into(),
            title: "Pick".into(),
            body: String::new(),
            questions: vec![DialogQuestion {
                id: "answer".into(),
                text: "What now?".into(),
                options: vec![
                    DialogOption {
                        id: "one".into(),
                        label: "One".into(),
                        description: None,
                    },
                    DialogOption {
                        id: "two".into(),
                        label: "Two".into(),
                        description: None,
                    },
                ],
                multi_select: false,
                allow_free_text: true,
                recommended: None,
            }],
        };
        let interaction = PendingInteraction {
            interaction_id: "ask_c1".into(),
            kind: ASK_USER_KIND.into(),
            prompt: "Pick?".into(),
            payload: json!({ "dialog": dialog }),
            on_steer: OnSteerPolicy::Keep,
        };
        ui.mode = Mode::Approve(interaction.clone(), approval_view(&interaction));
        let before = writer.text().len();
        assert!(ui.answer_line(&long).is_none());
        assert!(matches!(ui.mode, Mode::Approve(..)));
        ui.refresh();
        ui.screen.frame().unwrap();
        let text = writer.text();
        let added = &text[before..];
        assert!(added.contains("4001"), "{added:?}");
        assert!(!added.contains('✓'), "{added:?}");
        assert_eq!(
            approval_answer(ui.dialog_view().unwrap(), "").selected,
            vec!["one"]
        );

        let approval = tool_approval(json!({ "command": "ls" }));
        ui.mode = Mode::Approve(approval.clone(), approval_view(&approval));
        let before = writer.text().len();
        ui.answer_approval(&format!("n {long}")).await;
        assert!(matches!(ui.mode, Mode::Approve(..)));
        ui.refresh();
        ui.screen.frame().unwrap();
        let text = writer.text();
        let added = &text[before..];
        assert!(added.contains("4001"), "{added:?}");
        assert!(!added.contains('✓'), "{added:?}");
        assert_eq!(
            approval_answer(ui.dialog_view().unwrap(), "").selected,
            vec!["reject"]
        );
        let expected = if output == Output::Plain {
            None
        } else {
            Some(Action::Submit(String::new()))
        };
        assert_eq!(
            ui.dialog_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            expected
        );
    }
}

#[test]
fn a_short_terminal_keeps_the_selected_dialog_option_visible() {
    let interaction = tool_approval(json!({ "command": "rm -rf build" }));
    let (mut ui, writer) = test_ui(Output::Full, 4);
    ui.mode = Mode::Approve(interaction.clone(), approval_view(&interaction));
    ui.refresh();
    ui.screen.frame().unwrap();
    let text = writer.text();
    assert!(text.contains("3. Reject"), "{text:?}");
    assert!(
        text.contains("2. Approve and allow similar calls"),
        "{text:?}"
    );
    assert!(!text.contains("1. Approve"), "{text:?}");
}

#[test]
fn modified_enter_does_not_submit_dialogs_or_confirmations() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let interaction = tool_approval(json!({ "command": "rm -rf build" }));
    let (mut ui, _) = test_ui(Output::Full, 24);
    ui.mode = Mode::Approve(interaction.clone(), approval_view(&interaction));
    for modifiers in [
        KeyModifiers::SHIFT,
        KeyModifiers::ALT,
        KeyModifiers::CONTROL,
    ] {
        let key = KeyEvent::new(KeyCode::Enter, modifiers);
        assert_eq!(ui.dialog_key(key), None, "{modifiers:?}");
        assert!(matches!(ui.mode, Mode::Approve(..)));
        assert_eq!(ui.editor.handle(key), Action::None);
        assert_eq!(ui.editor.text(), "\n");
        ui.editor.set_text("");
        assert_eq!(
            approval_answer(ui.dialog_view().unwrap(), "").selected,
            vec!["reject"]
        );
    }
    for mode in [Mode::ConfirmDelete, Mode::Recover] {
        ui.mode = mode;
        let key = KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT);
        assert_eq!(ui.dialog_key(key), None);
        assert!(matches!(ui.mode, Mode::ConfirmDelete | Mode::Recover));
        assert_eq!(ui.editor.handle(key), Action::None);
        assert_eq!(ui.editor.text(), "\n");
        ui.editor.set_text("");
    }
}

#[tokio::test]
async fn empty_enter_answers_confirmations_and_recovery_in_rich_and_plain() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    for output in [Output::Plain, Output::Full] {
        let (mut ui, writer) = test_ui(output, 24);
        for (mode, expected) in [
            (Mode::ConfirmDelete, "kept the conversation"),
            (
                Mode::ConfirmRestore(plan(&[("a.rs", FileChangeKind::Create)], &[])),
                "files left as they are",
            ),
            (Mode::Recover, "left the turn as it ended"),
        ] {
            ui.mode = mode;
            let before = writer.text().len();
            let action = ui
                .dialog_key(enter)
                .unwrap_or_else(|| panic!("{output:?} answers on Enter"));
            assert_eq!(action, Action::Submit(String::new()));
            ui.on_action(action).await;
            assert!(matches!(ui.mode, Mode::Normal));
            ui.refresh();
            ui.screen.frame().unwrap();
            let text = writer.text();
            assert!(
                text[before..].contains(expected),
                "{output:?}: {:?}",
                &text[before..]
            );
        }
        ui.mode = Mode::ConfirmDelete;
        ui.editor.set_text("n");
        assert_eq!(ui.dialog_key(enter), None);
        ui.editor.set_text("");
    }
}

#[test]
fn plain_empty_enter_leaves_approvals_questions_and_trust_waiting() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use std::sync::atomic::{AtomicBool, Ordering};
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    let (mut ui, _) = test_ui(Output::Plain, 24);
    ui.who = Some(crate::identity::Who {
        user: "me".into(),
        source: "test".into(),
        writable: true,
        foreign: false,
    });

    let approval = tool_approval(json!({ "command": "rm -rf build" }));
    ui.mode = Mode::Approve(approval.clone(), approval_view(&approval));
    assert_eq!(ui.dialog_key(enter), None);
    assert!(matches!(ui.mode, Mode::Approve(..)));
    assert_eq!(ui.editor.handle(enter), Action::None);

    let dialog = Dialog {
        id: "ask_plain".into(),
        title: "Pick".into(),
        body: String::new(),
        questions: vec![simple_question(
            "answer",
            "What now?",
            &[("one", "One"), ("two", "Two")],
            false,
            false,
        )],
    };
    let interaction = ask_interaction(dialog);
    ui.mode = Mode::Approve(interaction.clone(), approval_view(&interaction));
    assert_eq!(ui.dialog_key(enter), None);
    assert!(matches!(ui.mode, Mode::Approve(..)));
    assert_eq!(ui.editor.handle(enter), Action::None);

    let trusted = Arc::new(AtomicBool::new(false));
    let answered = Arc::new(AtomicBool::new(false));
    let dialog = trust_dialog();
    let prompt = trust_prompt(dialog.clone(), trusted.clone(), answered.clone());
    ui.mode = Mode::Trust(prompt, crate::dialog::DialogView::new(dialog));
    assert_eq!(ui.dialog_key(enter), None);
    assert!(matches!(ui.mode, Mode::Trust(..)));
    assert_eq!(ui.editor.handle(enter), Action::None);
    assert!(!trusted.load(Ordering::SeqCst));
    assert!(!answered.load(Ordering::SeqCst));
}

#[test]
fn approvals_and_confirmations_start_on_the_safe_choice_and_arrows_move_the_highlight() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let interaction = tool_approval(json!({ "command": "rm -rf build" }));
    let (mut ui, _) = test_ui(Output::Full, 24);
    ui.mode = Mode::Approve(interaction.clone(), approval_view(&interaction));
    assert_eq!(
        approval_answer(ui.dialog_view().unwrap(), "").selected,
        vec!["reject"]
    );
    assert_eq!(
        ui.dialog_key(key(KeyCode::Enter)),
        Some(Action::Submit(String::new()))
    );
    assert_eq!(ui.dialog_key(key(KeyCode::Up)), Some(Action::None));
    assert!(
        ui.dialog_view().unwrap().option_lines(true)[1]
            .text
            .starts_with("  ▸ 2.")
    );
    assert_eq!(
        approval_answer(ui.dialog_view().unwrap(), "").selected,
        vec!["always"]
    );
    assert_eq!(ui.dialog_key(key(KeyCode::Up)), Some(Action::None));
    assert!(
        ui.dialog_view().unwrap().option_lines(true)[0]
            .text
            .starts_with("  ▸ 1.")
    );
    assert_eq!(
        approval_answer(ui.dialog_view().unwrap(), "").selected,
        vec!["approve"]
    );

    let dialog = Dialog {
        id: "switch".into(),
        title: "Switch?".into(),
        body: String::new(),
        questions: vec![DialogQuestion {
            id: "confirm".into(),
            text: "Re-send?".into(),
            options: vec![
                DialogOption {
                    id: "switch".into(),
                    label: "Switch".into(),
                    description: None,
                },
                DialogOption {
                    id: "keep".into(),
                    label: "Keep the current model".into(),
                    description: None,
                },
            ],
            multi_select: false,
            allow_free_text: false,
            recommended: None,
        }],
    };
    let mut confirm = confirm_view(dialog, "switch");
    assert!(
        confirm.option_lines(true)[1]
            .text
            .starts_with("  ▸ 2. Keep the current model")
    );
    assert_eq!(
        confirm.submit(""),
        Ok(Step::Done(vec![DialogAnswer::choose("confirm", ["keep"])]))
    );
}

#[tokio::test]
async fn read_only_views_show_every_question_but_plain_prompts_stay_sequential() {
    let dialog = Dialog {
        id: "ask_multi".into(),
        title: "Setup".into(),
        body: String::new(),
        questions: vec![
            simple_question(
                "first",
                "Type a name?",
                &[("default", "Default"), ("other", "Other")],
                false,
                true,
            ),
            simple_question(
                "second",
                "Which extras?",
                &[("backups", "Backups"), ("metrics", "Metrics")],
                true,
                false,
            ),
        ],
    };
    let interaction = ask_interaction(dialog);
    let (mut ui, writer) = test_ui(Output::Full, 24);
    ui.who = Some(crate::identity::Who {
        user: "bob".into(),
        source: "test".into(),
        writable: false,
        foreign: true,
    });
    ui.await_answer(interaction.clone());
    assert!(matches!(ui.mode, Mode::Normal));
    ui.refresh();
    ui.screen.frame().unwrap();
    let text = writer.text();
    assert!(text.contains("(1/2) Type a name?"), "{text:?}");
    assert!(text.contains("1. Default"), "{text:?}");
    assert!(text.contains("(2/2) Which extras?"), "{text:?}");
    assert!(text.contains("1. [ ] Backups"), "{text:?}");

    let (mut ui, writer) = test_ui(Output::Plain, 24);
    ui.who = Some(crate::identity::Who {
        user: "ada".into(),
        source: "test".into(),
        writable: true,
        foreign: false,
    });
    ui.await_answer(interaction);
    ui.screen.frame().unwrap();
    let first = writer.text();
    assert!(first.contains("(1/2) Type a name?"), "{first:?}");
    assert!(!first.contains("(2/2) Which extras?"), "{first:?}");
    assert!(ui.answer_line("1").is_none());
    ui.screen.frame().unwrap();
    let next = writer.text();
    assert!(next.contains("(2/2) Which extras?"), "{next:?}");
}

#[test]
fn the_trust_dialog_starts_on_the_option_that_does_not_trust() {
    use std::sync::atomic::AtomicBool;
    let (mut ui, _) = test_ui(Output::Full, 24);
    ui.who = Some(crate::identity::Who {
        user: "ada".into(),
        source: "test".into(),
        writable: true,
        foreign: false,
    });
    let mut dialog = trust_dialog();
    dialog.questions[0].options.reverse();
    dialog.questions[0].recommended = None;
    let prompt = trust_prompt(
        dialog,
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    ui.show_trust(prompt);
    let view = ui.dialog_view().unwrap();
    assert_eq!(approval_answer(view, "").selected, vec!["skip"]);
}

#[test]
fn dialog_answers_skip_chat_shortcuts_the_menu_and_history() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    let (mut ui, _) = test_ui(Output::Full, 24);
    ui.set_commands(Vec::new());
    ui.editor.set_text("my draft");
    ui.set_mode(Mode::ConfirmDelete);
    ui.editor.set_busy(true);
    for typed in [">> n", "n \\", "/"] {
        ui.editor.set_text(typed);
        assert!(ui.editor.menu().is_none(), "{typed:?}");
        let tab = KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(ui.editor.handle(tab), Action::None, "{typed:?}");
        assert_eq!(ui.editor.handle(enter), Action::Submit(typed.into()));
    }
    assert!(ui.editor.history().is_empty());
    ui.take_mode();
    assert_eq!(ui.editor.text(), "my draft");
    ui.editor.set_text("/");
    assert!(ui.editor.menu().is_some());
}

#[tokio::test]
async fn read_only_view_does_not_show_or_apply_project_trust() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let runtime = borril_runtime::BorrilRuntime::builder()
        .provider(Arc::new(borril_providers::ScriptedProvider::new(
            "mock",
            Vec::new(),
        )))
        .agent(borril_runtime::AgentDef::new("chat").model("mock/demo"))
        .build()
        .await
        .unwrap();
    let trusted = Arc::new(AtomicBool::new(false));
    let answered = Arc::new(AtomicBool::new(false));
    let dialog = trust_dialog();
    let prompt = trust_prompt(dialog, trusted.clone(), answered.clone());
    let (mut ui, writer, mut jobs_rx) = test_ui_with_jobs(Output::Full, 24);
    ui.opts.trust = Some(prompt);
    ui.on_ready(crate::ui::Ready {
        clients: Default::default(),
        backend: crate::link::Backend::Local(runtime),
        template_id: "chat".into(),
        who: crate::identity::Who {
            user: "bob".into(),
            source: "test".into(),
            writable: false,
            foreign: true,
        },
        db: ":memory:".into(),
    })
    .await;
    assert!(ui.pending_trust.is_none());
    assert!(matches!(ui.mode, Mode::Normal));
    assert!(!trusted.load(Ordering::SeqCst));
    assert!(!answered.load(Ordering::SeqCst));

    let dialog = trust_dialog();
    let prompt = trust_prompt(dialog, trusted.clone(), answered.clone());
    ui.pending_trust = Some(prompt);
    ui.refresh();
    assert!(ui.pending_trust.is_none());
    assert!(matches!(ui.mode, Mode::Normal));

    let dialog = trust_dialog();
    let prompt = trust_prompt(dialog.clone(), trusted.clone(), answered.clone());
    ui.mode = Mode::Trust(prompt, crate::dialog::DialogView::new(dialog));
    ui.on_action(Action::Submit("2".into())).await;
    assert!(matches!(ui.mode, Mode::Normal));
    assert!(!trusted.load(Ordering::SeqCst));
    assert!(!answered.load(Ordering::SeqCst));

    ui.refresh();
    ui.screen.frame().unwrap();
    let text = writer.text();
    assert!(text.contains("hooks are not trusted"), "{text:?}");
    assert!(!text.contains("Trust these hooks?"), "{text:?}");
    assert!(!text.contains("Run this project's hooks?"), "{text:?}");
    assert!(jobs_rx.try_recv().is_err());
}

#[tokio::test]
async fn read_only_sessions_print_pending_questions_and_options_once() {
    let dialog = Dialog {
        id: "ask_c1".into(),
        title: "Pick".into(),
        body: String::new(),
        questions: vec![simple_question(
            "answer",
            "What now?",
            &[("one", "One"), ("two", "Two")],
            false,
            true,
        )],
    };
    let ask = ask_interaction(dialog);
    let approval = tool_approval(json!({ "command": "rm -rf build" }));
    for (interaction, question, first_option) in [
        (
            &approval,
            "? Approve edit?",
            "1. Approve · Run this call once.",
        ),
        (&ask, "What now?", "1. One"),
    ] {
        let (mut ui, writer) = test_ui(Output::Full, 24);
        ui.who = Some(crate::identity::Who {
            user: "bob".into(),
            source: "test".into(),
            writable: false,
            foreign: true,
        });
        ui.await_answer(interaction.clone());
        assert!(matches!(ui.mode, Mode::Normal));
        ui.refresh();
        ui.screen.frame().unwrap();
        let text = writer.text();
        assert_eq!(text.matches(question).count(), 1, "{text:?}");
        assert_eq!(text.matches(first_option).count(), 1, "{text:?}");
        assert!(!text.contains("↑↓"), "{text:?}");
    }
    for (output, interaction, question, first_option) in [
        (
            Output::Full,
            &approval,
            "? Approve edit?",
            "1. Approve · Run this call once.",
        ),
        (Output::Plain, &ask, "What now?", "1. One"),
    ] {
        let (mut ui, writer) = test_ui(output, 24);
        ui.who = Some(crate::identity::Who {
            user: "me".into(),
            source: "test".into(),
            writable: true,
            foreign: false,
        });
        ui.await_answer(interaction.clone());
        assert!(matches!(ui.mode, Mode::Approve(..)));
        ui.refresh();
        ui.screen.frame().unwrap();
        let text = writer.text();
        assert_eq!(text.matches(question).count(), 1, "{output:?}: {text:?}");
        assert_eq!(
            text.matches(first_option).count(),
            1,
            "{output:?}: {text:?}"
        );
    }
}

#[test]
fn space_only_toggles_the_current_multi_select_question() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let dialog = Dialog {
        id: "ask_c2".into(),
        title: "Setup".into(),
        body: String::new(),
        questions: vec![
            simple_question(
                "first",
                "Type a name?",
                &[("default", "Default"), ("other", "Other")],
                false,
                true,
            ),
            simple_question(
                "second",
                "Which extras?",
                &[("backups", "Backups"), ("metrics", "Metrics")],
                true,
                false,
            ),
        ],
    };
    let interaction = ask_interaction(dialog);
    let (mut ui, _) = test_ui(Output::Full, 24);
    ui.mode = Mode::Approve(interaction.clone(), approval_view(&interaction));
    assert_eq!(ui.dialog_key(key(KeyCode::Char(' '))), None);
    assert_eq!(ui.editor.handle(key(KeyCode::Char(' '))), Action::None);
    assert_eq!(ui.editor.text(), " ");

    ui.editor.set_text("");
    assert!(ui.answer_line("1").is_none());
    assert_eq!(
        ui.dialog_view().unwrap().question_lines(true)[0].text,
        "  (2/2) Which extras?"
    );
    assert_eq!(ui.dialog_key(key(KeyCode::Char(' '))), Some(Action::None));
    assert!(
        ui.dialog_view().unwrap().question_lines(true)[1]
            .text
            .starts_with("  ▸ 1. [x] Backups")
    );
}

#[test]
fn the_draft_and_not_a_half_typed_answer_goes_to_the_next_interface() {
    let (mut ui, _) = test_ui(Output::Full, 24);
    ui.editor.set_text("draft");
    ui.keep_draft();
    assert_eq!(ui.opts.draft.take(), "draft");
    ui.set_mode(Mode::ConfirmDelete);
    ui.editor.set_text("partial");
    ui.keep_draft();
    let next = Ui::new(
        Screen::new(
            SharedWriter::default(),
            80,
            24,
            Output::Full,
            Theme::default(),
        ),
        ui.opts.clone(),
        ui.jobs.clone(),
        ui.files.clone(),
        ui.notes.clone(),
    );
    assert_eq!(next.editor.text(), "draft");
    assert_eq!(ui.opts.draft.take(), "");
}

#[test]
fn modal_modes_save_and_restore_the_normal_input_draft() {
    let (mut ui, _) = test_ui(Output::Full, 24);
    ui.editor.set_text("draft");
    ui.set_mode(Mode::ConfirmDelete);
    assert_eq!(ui.editor.text(), "");
    assert_eq!(ui.dialog_draft.as_deref(), Some("draft"));

    ui.editor.set_text("partial");
    let mode = ui.take_mode();
    assert!(matches!(mode, Mode::ConfirmDelete));
    assert!(matches!(ui.mode, Mode::Normal));
    assert_eq!(ui.editor.text(), "draft");
    assert!(ui.dialog_draft.is_none());

    ui.set_mode(Mode::Recover);
    assert_eq!(ui.editor.text(), "");
    ui.editor.set_text("partial");
    ui.set_mode(Mode::Normal);
    assert_eq!(ui.editor.text(), "draft");

    ui.mode = Mode::ConfirmDelete;
    ui.editor.set_text("partial");
    ui.set_mode(Mode::Normal);
    assert_eq!(ui.editor.text(), "");
}

#[tokio::test]
async fn declining_a_question_restores_the_draft_and_drops_partial_text() {
    let dialog = Dialog {
        id: "ask_c3".into(),
        title: "Pick".into(),
        body: String::new(),
        questions: vec![simple_question(
            "answer",
            "What now?",
            &[("one", "One")],
            false,
            true,
        )],
    };
    let interaction = ask_interaction(dialog);
    let (mut ui, _) = test_ui(Output::Full, 24);
    ui.who = Some(crate::identity::Who {
        user: "me".into(),
        source: "test".into(),
        writable: true,
        foreign: false,
    });
    ui.editor.set_text("draft");
    ui.await_answer(interaction);
    assert!(matches!(ui.mode, Mode::Approve(..)));
    assert_eq!(ui.editor.text(), "");
    ui.editor.set_text("partial answer");
    ui.on_action(Action::Escape).await;
    assert!(matches!(ui.mode, Mode::Normal));
    assert_eq!(ui.editor.text(), "draft");
    assert!(ui.dialog_draft.is_none());
}
