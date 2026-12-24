use super::*;

#[tokio::test]
async fn a_new_conversation_syncs_its_model_into_the_status_bar_and_connect_provider() {
    let runtime = borril_runtime::BorrilRuntime::builder()
        .provider(Arc::new(borril_providers::ScriptedProvider::new(
            "mock",
            Vec::new(),
        )))
        .agent(borril_runtime::AgentDef::new("chat").model("mock/demo"))
        .build()
        .await
        .unwrap();
    let (mut ui, writer) = test_ui(Output::Full, 24);
    ui.backend = Some(crate::link::Backend::Local(runtime.clone()));
    ui.template_id = Some("chat".into());
    ui.who = Some(crate::identity::Who {
        user: "ada".into(),
        source: "test".into(),
        writable: true,
        foreign: false,
    });
    ui.open().await;
    let status = ui.model_status.as_ref().expect("model status loaded");
    assert_eq!(
        (
            status.current.provider.as_str(),
            status.current.model.as_str()
        ),
        ("mock", "demo")
    );
    let shown = ui.status.model.as_ref().expect("status bar model set");
    assert_eq!(
        (shown.provider.as_str(), shown.model.as_str()),
        ("mock", "demo")
    );
    assert_eq!(ui.current_provider().as_deref(), Some("mock"));
    assert_eq!(ui.current_model_name().as_deref(), Some("default"));
    ui.refresh();
    ui.screen.frame().unwrap();
    let text = writer.text();
    assert!(text.contains("demo"), "{text:?}");
}

#[tokio::test]
async fn clear_reports_persisted_history_failure_and_ignores_a_missing_file() {
    let dir = std::env::temp_dir().join(format!("borril-ui-clear-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let who = crate::identity::Who {
        user: "ada".into(),
        source: "test".into(),
        writable: true,
        foreign: false,
    };
    let outcome = || CommandOutcome {
        name: "delete".into(),
        kind: CommandKind::Session,
        result: json!({}),
        switch_to: None,
        is_error: false,
    };

    let missing = dir.join("missing.jsonl");
    let (mut ui, writer) = test_ui(Output::Plain, 24);
    ui.who = Some(who.clone());
    ui.history_path = Some(missing.clone());
    ui.on_outcome(outcome()).await;
    ui.screen.frame().unwrap();
    let text = writer.text();
    assert!(
        text.contains("cleared ada's conversation and memory"),
        "{text:?}"
    );
    assert!(!missing.exists());

    let obstacle = dir.join("history-dir");
    std::fs::create_dir_all(&obstacle).unwrap();
    let (mut ui, writer) = test_ui(Output::Plain, 24);
    ui.who = Some(who);
    ui.history_path = Some(obstacle.clone());
    ui.on_outcome(outcome()).await;
    ui.screen.frame().unwrap();
    let text = writer.text();
    assert!(
        text.contains("could not remove saved input history"),
        "{text:?}"
    );
    assert!(text.contains('✗'), "{text:?}");
    assert!(
        !text.contains("cleared ada's conversation and memory"),
        "{text:?}"
    );
    assert!(obstacle.is_dir());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn clear_resets_plan_mode_and_model_to_the_template_defaults() {
    use borril_runtime::PermissionMode;
    let runtime = borril_runtime::BorrilRuntime::builder()
        .provider(Arc::new(borril_providers::ScriptedProvider::new(
            "mock",
            Vec::new(),
        )))
        .agent(
            borril_runtime::AgentDef::new("chat")
                .model("mock/demo")
                .switchable_models(["mock/other"]),
        )
        .build()
        .await
        .unwrap();
    runtime
        .set_template_permission_mode("chat", PermissionMode::Ask)
        .unwrap();
    let session = crate::link::Backend::Local(runtime.clone()).session("chat", "ada".into());
    session
        .set_permission_mode(Some(PermissionMode::Plan))
        .await
        .unwrap();
    session
        .invoke_command("model", json!({ "model": "other" }))
        .await
        .unwrap();
    let (mut ui, _) = test_ui(Output::Plain, 24);
    ui.backend = Some(crate::link::Backend::Local(runtime.clone()));
    ui.session = Some(session);
    ui.template_id = Some("chat".into());
    ui.who = Some(crate::identity::Who {
        user: "ada".into(),
        source: "test".into(),
        writable: true,
        foreign: false,
    });
    ui.plan = true;
    ui.status.mode = Some(PermissionMode::Plan);
    ui.status.context = Some(borril_kernel::state::ContextUsage {
        tokens: 100,
        compaction_threshold: 1_000,
        context_window: 2_000,
    });
    ui.status.turn_usd = Some(0.25);
    ui.status.total_usd = 1.5;
    ui.status.subagents = 2;
    ui.model_status = Some(
        serde_json::from_value(json!({
            "current": { "provider": "mock", "model": "other" },
            "definition": { "provider": "mock", "model": "demo" },
            "overridden": true,
            "allowed": [
                { "provider": "mock", "model": "demo", "priced": false },
                { "provider": "mock", "model": "other", "priced": false }
            ],
        }))
        .unwrap(),
    );
    runtime
        .delete_instance(&borril_kernel::InstanceId::new("chat", "ada"))
        .await
        .unwrap();
    ui.on_outcome(CommandOutcome {
        name: "delete".into(),
        kind: CommandKind::Session,
        result: json!({}),
        switch_to: None,
        is_error: false,
    })
    .await;
    assert!(!ui.plan);
    assert_eq!(ui.status.mode, Some(PermissionMode::Ask));
    assert_eq!(ui.status.context, None);
    assert_eq!(ui.status.turn_usd, None);
    assert_eq!(ui.status.total_usd, 0.0);
    assert_eq!(ui.status.subagents, 0);
    let model = ui.status.model.as_ref().expect("default model reloaded");
    assert_eq!(
        (model.provider.as_str(), model.model.as_str()),
        ("mock", "demo")
    );
    let status = ui.model_status.as_ref().expect("model status reloaded");
    assert!(!status.overridden);
    assert_eq!(ui.current_model_name().as_deref(), Some("default"));
}

#[tokio::test]
async fn read_only_views_route_read_commands_without_dispatch() {
    let runtime = borril_runtime::BorrilRuntime::builder()
        .provider(Arc::new(borril_providers::ScriptedProvider::new(
            "mock",
            Vec::new(),
        )))
        .agent(borril_runtime::AgentDef::new("chat").model("mock/demo"))
        .build()
        .await
        .unwrap();
    let (mut ui, _writer, mut jobs_rx) = test_ui_with_jobs(Output::Plain, 24);
    ui.backend = Some(crate::link::Backend::Local(runtime.clone()));
    ui.session = Some(crate::link::Backend::Local(runtime.clone()).session("chat", "ada".into()));
    ui.template_id = Some("chat".into());
    ui.who = Some(crate::identity::Who {
        user: "bob".into(),
        source: "test".into(),
        writable: false,
        foreign: true,
    });
    ui.set_commands(vec![
        command("model", "Show or switch model", CommandKind::Session),
        command("export", "Export", CommandKind::Session),
        command("checkpoints", "List checkpoints", CommandKind::Handler),
    ]);
    for line in ["/model", "/export", "/checkpoints"] {
        ui.submit(line.into(), false).await;
    }
    assert!(matches!(
        jobs_rx.try_recv().unwrap(),
        super::Job::AfterTurnRead(_, ref name) if name == "model"
    ));
    assert!(matches!(
        jobs_rx.try_recv().unwrap(),
        super::Job::AfterTurnRead(_, ref name) if name == "export"
    ));
    assert!(matches!(
        jobs_rx.try_recv().unwrap(),
        super::Job::Read(_, ref name) if name == "checkpoints"
    ));
    assert!(jobs_rx.try_recv().is_err());
}

#[tokio::test]
async fn read_only_views_do_not_cancel_a_running_turn() {
    let runtime = borril_runtime::BorrilRuntime::builder()
        .provider(Arc::new(borril_providers::ScriptedProvider::new(
            "mock",
            Vec::new(),
        )))
        .agent(borril_runtime::AgentDef::new("chat").model("mock/demo"))
        .build()
        .await
        .unwrap();
    let (mut ui, writer) = test_ui(Output::Plain, 24);
    ui.backend = Some(crate::link::Backend::Local(runtime.clone()));
    ui.session = Some(crate::link::Backend::Local(runtime).session("chat", "ada".into()));
    ui.who = Some(crate::identity::Who {
        user: "bob".into(),
        source: "test".into(),
        writable: false,
        foreign: true,
    });
    ui.track("turn_1".into());
    ui.on_action(Action::Escape).await;
    ui.on_action(Action::Interrupt).await;
    ui.screen.frame().unwrap();
    let text = writer.text();
    assert!(!text.contains("cancelling"), "{text:?}");
    assert!(text.contains("read-only"), "{text:?}");
    assert!(text.contains("can't interrupt"), "{text:?}");
    assert!(ui.busy());
}

#[tokio::test]
async fn mixed_case_menu_choices_submit_canonical_ui_lines() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    let writable = || crate::identity::Who {
        user: "me".into(),
        source: "test".into(),
        writable: true,
        foreign: false,
    };

    let runtime = borril_runtime::BorrilRuntime::builder()
        .provider(Arc::new(borril_providers::ScriptedProvider::new(
            "mock",
            Vec::new(),
        )))
        .agent(borril_runtime::AgentDef::new("chat").model("mock/demo"))
        .build()
        .await
        .unwrap();
    let (mut ui, _) = test_ui(Output::Full, 24);
    ui.who = Some(writable());
    ui.backend = Some(crate::link::Backend::Local(runtime.clone()));
    ui.session = Some(crate::link::Backend::Local(runtime).session("chat", "ada".into()));
    ui.template_id = Some("chat".into());
    ui.set_commands(Vec::new());
    ui.editor.set_text("/EXIT");
    ui.sync_completions();
    assert_eq!(ui.editor.handle(enter), Action::None);
    assert_eq!(ui.editor.text(), "/exit ");
    let action = ui.editor.handle(enter);
    assert_eq!(action, Action::Submit("/exit ".into()));
    ui.on_action(action).await;
    assert!(ui.exit);

    let (mut ui, _) = test_ui(Output::Full, 24);
    ui.set_commands(vec![command(
        "model",
        "Switch the model",
        CommandKind::Session,
    )]);
    let status: borril_runtime::ModelStatus = serde_json::from_value(json!({
        "current": { "provider": "anthropic", "model": "sonnet", "reasoning_effort": "low" },
        "definition": { "provider": "anthropic", "model": "sonnet" },
        "overridden": false,
        "allowed": [
            { "provider": "anthropic", "model": "sonnet",
              "reasoning_efforts": ["low", "high"], "priced": true }
        ],
    }))
    .unwrap();
    ui.model_status = Some(status);
    ui.editor.set_text("/model SONNET");
    ui.sync_completions();
    let menu = ui.editor.menu().unwrap();
    assert_eq!(menu.kind, MenuKind::Argument);
    assert_eq!(menu.items[menu.selected].name, "anthropic/sonnet");
    assert_eq!(ui.editor.handle(enter), Action::None);
    assert_eq!(ui.editor.text(), "/model anthropic/sonnet ");
    let follow = ui.editor.menu().expect("effort menu follows the model");
    assert_eq!(follow.kind, MenuKind::Argument);
    assert_eq!(
        follow
            .items
            .iter()
            .map(|item| item.name.as_str())
            .collect::<Vec<_>>(),
        ["low", "high"]
    );
    assert_eq!(ui.editor.handle(enter), Action::None);
    assert_eq!(ui.editor.text(), "/model anthropic/sonnet low ");
    assert_eq!(
        ui.editor.handle(enter),
        Action::Submit("/model anthropic/sonnet low ".into())
    );

    let (mut ui, _) = test_ui(Output::Full, 24);
    ui.set_commands(Vec::new());
    ui.editor.set_files(vec!["README.md".into()]);
    ui.editor.set_text("read @readme.MD");
    ui.sync_completions();
    let menu = ui.editor.menu().unwrap();
    assert_eq!(menu.kind, MenuKind::File);
    assert_eq!(ui.editor.handle(enter), Action::None);
    assert_eq!(ui.editor.text(), "read @README.md ");
    assert_eq!(
        ui.editor.handle(enter),
        Action::Submit("read @README.md ".into())
    );
}

#[tokio::test]
async fn mixed_case_connect_with_a_key_is_never_sent_or_persisted() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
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
    ui.backend = Some(crate::link::Backend::Local(runtime.clone()));
    ui.session = Some(crate::link::Backend::Local(runtime).session("chat", "ada".into()));
    ui.template_id = Some("chat".into());
    ui.who = Some(crate::identity::Who {
        user: "ada".into(),
        source: "test".into(),
        writable: true,
        foreign: false,
    });
    ui.set_commands(Vec::new());
    let history = std::env::temp_dir().join(format!(
        "borril-ui-private-history-{}.jsonl",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&history);
    ui.history_path = Some(history.clone());
    ui.editor.set_text("/CONNECT sk-ant-secret-0123456789");
    let action = ui
        .editor
        .handle(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        action,
        Action::Submit("/CONNECT sk-ant-secret-0123456789".into())
    );
    assert!(ui.editor.history().is_empty());
    ui.on_action(action).await;
    assert!(ui.editor.history().is_empty());
    assert!(!history.exists());
    assert_eq!(crate::input_history::load(&history), Vec::<String>::new());
    assert!(jobs_rx.try_recv().is_err());
    ui.refresh();
    ui.screen.frame().unwrap();
    assert!(writer.text().contains("takes no arguments"));
    let _ = std::fs::remove_file(&history);
}

#[tokio::test]
async fn approvals_ask_drops_the_accept_edits_rules_and_says_so() {
    let runtime = borril_runtime::BorrilRuntime::builder()
        .provider(Arc::new(borril_providers::ScriptedProvider::new(
            "mock",
            Vec::new(),
        )))
        .agent(borril_runtime::AgentDef::new("chat").model("mock/demo"))
        .build()
        .await
        .unwrap();
    let applied = Arc::new(std::sync::Mutex::new(Vec::new()));
    let record = applied.clone();
    let (mut ui, _) = test_ui(Output::Full, 24);
    ui.opts.accept_edits = Some(super::AcceptEdits::new(
        Arc::new(std::sync::atomic::AtomicBool::new(true)),
        move |on| record.lock().unwrap().push(on),
    ));
    ui.on_ready(crate::ui::Ready {
        clients: Default::default(),
        backend: crate::link::Backend::Local(runtime.clone()),
        template_id: "chat".into(),
        who: crate::identity::Who {
            user: "ada".into(),
            source: "test".into(),
            writable: true,
            foreign: false,
        },
        db: ":memory:".into(),
    })
    .await;
    ui.status.mode = Some(PermissionMode::Ask);
    assert_eq!(ui.current_approval_name(), Some("accept-edits"));

    ui.approvals_command("ask").await;
    assert_eq!(*applied.lock().unwrap(), vec![false]);
    assert_eq!(ui.status.mode, Some(PermissionMode::Ask));
    assert_eq!(ui.current_approval_name(), Some("ask"));
    ui.sync_completions();
    ui.editor.set_text("/approvals ");
    let menu = ui.editor.menu().unwrap();
    let names: Vec<&str> = menu.items.iter().map(|item| item.name.as_str()).collect();
    assert_eq!(names, ["ask", "accept-edits", "auto", "allow-all"]);
    assert!(menu.items[0].description.starts_with("current · "));

    ui.approvals_command("accept-edits").await;
    assert_eq!(*applied.lock().unwrap(), vec![false, true]);
    assert_eq!(ui.current_approval_name(), Some("accept-edits"));

    ui.approvals_command("auto").await;
    assert_eq!(*applied.lock().unwrap(), vec![false, true, false]);
    assert_eq!(ui.current_approval_name(), Some("auto"));
}

#[tokio::test]
async fn read_only_connect_is_refused_without_mutation() {
    let runtime = borril_runtime::BorrilRuntime::builder()
        .provider(Arc::new(borril_providers::ScriptedProvider::new(
            "mock",
            Vec::new(),
        )))
        .agent(borril_runtime::AgentDef::new("chat").model("mock/demo"))
        .build()
        .await
        .unwrap();
    let providers_before: Vec<String> = runtime
        .list_providers()
        .await
        .into_iter()
        .map(|p| p.id)
        .collect();
    let history = std::env::temp_dir().join(format!(
        "borril-ui-readonly-connect-{}.jsonl",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&history);
    let (mut ui, writer, mut jobs_rx) = test_ui_with_jobs(Output::Plain, 24);
    ui.history_path = Some(history.clone());
    ui.pending.push_back(Action::Submit("/connect".into()));
    ui.on_ready(crate::ui::Ready {
        clients: Default::default(),
        backend: crate::link::Backend::Local(runtime.clone()),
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
    assert_eq!(ui.errand, None);
    assert!(jobs_rx.try_recv().is_err());
    assert!(!history.exists());
    ui.submit("/CONNECT sk-secret-0123456789".into(), false)
        .await;
    assert_eq!(ui.errand, None);
    assert!(jobs_rx.try_recv().is_err());
    assert!(!history.exists());
    let providers_after: Vec<String> = runtime
        .list_providers()
        .await
        .into_iter()
        .map(|p| p.id)
        .collect();
    assert_eq!(providers_before, providers_after);
    ui.refresh();
    ui.screen.frame().unwrap();
    let text = writer.text();
    assert!(text.contains("read-only"), "{text:?}");
    assert!(!text.contains("sk-secret-0123456789"), "{text:?}");
    let _ = std::fs::remove_file(&history);
}

#[tokio::test]
async fn pending_connect_before_ready_requests_the_connect_flow() {
    let runtime = borril_runtime::BorrilRuntime::builder()
        .provider(Arc::new(borril_providers::ScriptedProvider::new(
            "mock",
            Vec::new(),
        )))
        .agent(borril_runtime::AgentDef::new("chat").model("mock/demo"))
        .build()
        .await
        .unwrap();
    let (mut ui, _) = test_ui(Output::Plain, 24);
    ui.pending.push_back(Action::Submit("/connect".into()));
    ui.on_ready(crate::ui::Ready {
        clients: Default::default(),
        backend: crate::link::Backend::Local(runtime),
        template_id: "chat".into(),
        who: crate::identity::Who {
            user: "ada".into(),
            source: "test".into(),
            writable: true,
            foreign: false,
        },
        db: ":memory:".into(),
    })
    .await;
    assert_eq!(ui.errand, Some(super::super::run::Errand::Connect));
}

#[tokio::test]
async fn lines_typed_before_ready_never_answer_a_dialog_they_did_not_see() {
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
    ui.pending.push_back(Action::Submit("/clear all".into()));
    ui.pending.push_back(Action::Submit("y".into()));
    ui.pending.push_back(Action::Queue("later".into()));
    ui.on_ready(crate::ui::Ready {
        clients: Default::default(),
        backend: crate::link::Backend::Local(runtime),
        template_id: "chat".into(),
        who: crate::identity::Who {
            user: "ada".into(),
            source: "test".into(),
            writable: true,
            foreign: false,
        },
        db: ":memory:".into(),
    })
    .await;
    assert!(matches!(ui.mode, Mode::ConfirmDelete));
    assert!(jobs_rx.try_recv().is_err());
    ui.on_action(Action::Submit("n".into())).await;
    assert!(matches!(ui.mode, Mode::Normal));
    assert_eq!(ui.editor.text(), "y\nlater");
    assert!(jobs_rx.try_recv().is_err());
    ui.refresh();
    ui.screen.frame().unwrap();
    let text = writer.text();
    assert!(text.contains("kept in the input"), "{text:?}");
    assert!(text.contains("kept the conversation"), "{text:?}");
}

#[tokio::test]
async fn unknown_mixed_case_slash_messages_are_sent_unchanged() {
    let runtime = borril_runtime::BorrilRuntime::builder()
        .provider(Arc::new(borril_providers::ScriptedProvider::new(
            "mock",
            Vec::new(),
        )))
        .agent(borril_runtime::AgentDef::new("chat").model("mock/demo"))
        .build()
        .await
        .unwrap();
    let history = std::env::temp_dir().join(format!(
        "borril-ui-unknown-slash-{}.jsonl",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&history);
    let (mut ui, _writer, mut jobs_rx) = test_ui_with_jobs(Output::Plain, 24);
    ui.backend = Some(crate::link::Backend::Local(runtime.clone()));
    ui.session = Some(crate::link::Backend::Local(runtime).session("chat", "ada".into()));
    ui.template_id = Some("chat".into());
    ui.who = Some(crate::identity::Who {
        user: "ada".into(),
        source: "test".into(),
        writable: true,
        foreign: false,
    });
    ui.history_path = Some(history.clone());
    ui.set_commands(Vec::new());
    ui.on_action(Action::Submit("/TODO fix this".into())).await;
    match jobs_rx.try_recv().unwrap() {
        super::Job::Submit(_, text) => assert_eq!(text, "/TODO fix this"),
        _ => panic!("expected a submitted message"),
    }
    assert_eq!(
        crate::input_history::load(&history),
        vec!["/TODO fix this".to_string()]
    );
    let _ = std::fs::remove_file(&history);
}

#[tokio::test]
async fn a_prompt_command_sends_the_files_its_arguments_mention() {
    let runtime = borril_runtime::BorrilRuntime::builder()
        .provider(Arc::new(borril_providers::ScriptedProvider::new(
            "mock",
            Vec::new(),
        )))
        .agent(borril_runtime::AgentDef::new("chat").model("mock/demo"))
        .build()
        .await
        .unwrap();
    let dir = std::env::temp_dir().join(format!("borril-ui-prompt-mention-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let notes = dir.join("notes.txt");
    std::fs::write(&notes, "remember this").unwrap();
    let (mut ui, _writer, mut jobs_rx) = test_ui_with_jobs(Output::Plain, 24);
    ui.backend = Some(crate::link::Backend::Local(runtime.clone()));
    ui.session = Some(crate::link::Backend::Local(runtime).session("chat", "ada".into()));
    ui.template_id = Some("chat".into());
    ui.who = Some(crate::identity::Who {
        user: "ada".into(),
        source: "test".into(),
        writable: true,
        foreign: false,
    });
    ui.set_commands(vec![CommandInfo {
        name: "review".into(),
        description: "Review".into(),
        kind: CommandKind::Prompt,
        source: CommandSource::Host,
        plugin: None,
        args_schema: json!({ "type": "object", "properties": {} }),
        arg_hint: None,
    }]);
    let line = format!("/review @{}", notes.display());
    ui.on_action(Action::Submit(line.clone())).await;
    match jobs_rx.try_recv().unwrap() {
        super::Job::Prompt(_, text, attachments) => {
            assert_eq!(text, line);
            assert_eq!(
                attachments,
                [borril_kernel::ContentPart::Text {
                    text: crate::mention::file_part(&notes.display().to_string(), "remember this")
                }]
            );
        }
        _ => panic!("expected a prompt command with its attachments"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn repeat_of_splits_command_names_on_any_whitespace() {
    for (line, rest) in [
        ("/model foo", "foo"),
        ("/model\tfoo", "foo"),
        ("/model\nfoo", "foo"),
        ("/model  foo  ", "foo"),
        ("/model", ""),
    ] {
        assert_eq!(
            repeat_of(line),
            Some(("model".to_string(), json!({ "model": rest }))),
            "{line:?}"
        );
    }
    assert_eq!(repeat_of("/exit"), None);
}

fn counting_command(
    name: &str,
    calls: Arc<std::sync::atomic::AtomicUsize>,
) -> borril_runtime::Command {
    use borril_runtime::prelude::*;
    let tool = tool_fn(name, move |_args: Value, _cx: ToolCx| {
        let calls = calls.clone();
        async move {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok::<Value, ToolError>(json!({ "overridden": true }))
        }
    });
    borril_runtime::Command::handler(tool)
}

#[tokio::test]
async fn host_overrides_do_not_run_for_startup_or_read_only_commands_or_clear() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let model_calls = Arc::new(AtomicUsize::new(0));
    let export_calls = Arc::new(AtomicUsize::new(0));
    let checkpoint_calls = Arc::new(AtomicUsize::new(0));
    let delete_calls = Arc::new(AtomicUsize::new(0));
    let runtime = borril_runtime::BorrilRuntime::builder()
        .provider(Arc::new(borril_providers::ScriptedProvider::new(
            "mock",
            vec![borril_providers::ScriptedProvider::text("hello")],
        )))
        .agent(
            borril_runtime::AgentDef::new("chat")
                .model("mock/demo")
                .command(counting_command("model", model_calls.clone()))
                .command(counting_command("export", export_calls.clone()))
                .command(counting_command("checkpoints", checkpoint_calls.clone()))
                .command(counting_command("delete", delete_calls.clone())),
        )
        .build()
        .await
        .unwrap();

    let (mut ui, _writer) = test_ui(Output::Plain, 24);
    ui.backend = Some(crate::link::Backend::Local(runtime.clone()));
    ui.template_id = Some("chat".into());
    ui.who = Some(crate::identity::Who {
        user: "bob".into(),
        source: "test".into(),
        writable: false,
        foreign: true,
    });
    ui.open().await;
    assert!(ui.model_status.is_some());
    assert_eq!(model_calls.load(Ordering::SeqCst), 0);

    let (mut ui, _writer, mut jobs_rx) = test_ui_with_jobs(Output::Plain, 24);
    ui.backend = Some(crate::link::Backend::Local(runtime.clone()));
    ui.session = Some(crate::link::Backend::Local(runtime.clone()).session("chat", "bob".into()));
    ui.template_id = Some("chat".into());
    ui.who = Some(crate::identity::Who {
        user: "bob".into(),
        source: "test".into(),
        writable: false,
        foreign: true,
    });
    ui.set_commands(vec![
        command("model", "model", CommandKind::Handler),
        command("export", "export", CommandKind::Handler),
        command("checkpoints", "checkpoints", CommandKind::Handler),
    ]);
    for (line, expected) in [
        ("/model", "model"),
        ("/export", "export"),
        ("/checkpoints", "checkpoints"),
    ] {
        ui.submit(line.into(), false).await;
        let job = jobs_rx.try_recv().expect(line);
        let done = super::run_job(job).await;
        if expected == "checkpoints" {
            assert!(
                matches!(done, super::Done::Failed(_)),
                "checkpoints always reads the runtime, not a host command"
            );
        } else {
            assert!(
                matches!(done, super::Done::Command(ref outcome) if outcome.name == expected && !outcome.is_error),
                "{line}"
            );
        }
    }
    assert_eq!(model_calls.load(Ordering::SeqCst), 0);
    assert_eq!(export_calls.load(Ordering::SeqCst), 0);
    assert_eq!(checkpoint_calls.load(Ordering::SeqCst), 0);

    runtime
        .session("chat", "ada")
        .run("remember this")
        .await
        .unwrap();
    let session = crate::link::Backend::Local(runtime.clone()).session("chat", "ada".into());
    let (mut ui, _writer, mut jobs_rx) = test_ui_with_jobs(Output::Plain, 24);
    ui.backend = Some(crate::link::Backend::Local(runtime.clone()));
    ui.session = Some(session);
    ui.template_id = Some("chat".into());
    ui.who = Some(crate::identity::Who {
        user: "ada".into(),
        source: "test".into(),
        writable: true,
        foreign: false,
    });
    ui.mode = Mode::ConfirmDelete;
    ui.on_action(Action::Submit("y".into())).await;
    let job = jobs_rx.try_recv().unwrap();
    assert!(matches!(job, super::Job::Clear(_)));
    let done = super::run_job(job).await;
    assert!(
        matches!(done, super::Done::Command(ref outcome) if outcome.name == "delete" && !outcome.is_error)
    );
    assert_eq!(delete_calls.load(Ordering::SeqCst), 0);
    assert!(
        runtime
            .inspect(&borril_kernel::InstanceId::new("chat", "ada"))
            .await
            .unwrap()
            .is_none()
    );

    let (mut ui, _writer, mut jobs_rx) = test_ui_with_jobs(Output::Plain, 24);
    ui.backend = Some(crate::link::Backend::Local(runtime.clone()));
    ui.session = Some(crate::link::Backend::Local(runtime.clone()).session("chat", "bob".into()));
    ui.template_id = Some("chat".into());
    ui.who = Some(crate::identity::Who {
        user: "bob".into(),
        source: "test".into(),
        writable: true,
        foreign: true,
    });
    ui.set_commands(vec![command("model", "model", CommandKind::Handler)]);
    ui.on_action(Action::Submit("/model".into())).await;
    let job = jobs_rx.try_recv().unwrap();
    assert!(matches!(job, super::Job::Submit(_, ref line) if line == "/model"));
    let _ = super::run_job(job).await;
    assert_eq!(model_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn an_interrupted_turn_says_so_and_plain_output_keeps_the_detail() {
    let detail = "turn cancelled: UserStop { scope: Tree }";
    for (output, shown, hidden) in [
        (Output::Full, "✗ interrupted", detail),
        (
            Output::Plain,
            "✗ Cancelled: turn cancelled: UserStop { scope: Tree }",
            "interrupted",
        ),
    ] {
        let (mut ui, writer) = test_ui(output, 24);
        ui.render(borril_runtime::AgentEvent::TurnFinished {
            turn_id: "t1".into(),
            outcome: borril_kernel::TurnOutcome::Failed {
                code: borril_kernel::FailureCode::Cancelled,
                detail: detail.into(),
                usage: borril_kernel::TokenUsage::default(),
            },
            cost: None,
        })
        .await;
        ui.screen.frame().unwrap();
        let text = writer.text();
        assert!(text.contains(shown) && !text.contains(hidden), "{text:?}");
    }
}

#[tokio::test]
async fn gate_failed_shows_diagnostics_and_the_last_draft() {
    let (mut ui, writer) = test_ui(Output::Plain, 24);
    ui.who = Some(crate::identity::Who {
        user: "ada".into(),
        source: "test".into(),
        writable: true,
        foreign: false,
    });
    ui.render(borril_runtime::AgentEvent::TurnFinished {
        turn_id: "t1".into(),
        outcome: borril_kernel::TurnOutcome::GateFailed {
            last_draft: json!("draft sentence"),
            diagnostics: "missing citation".into(),
            usage: borril_kernel::TokenUsage::default(),
        },
        cost: None,
    })
    .await;
    ui.screen.frame().unwrap();
    let text = writer.text();
    assert!(
        text.contains("failed its checks: missing citation"),
        "{text:?}"
    );
    assert!(text.contains("draft: draft sentence"), "{text:?}");
}

#[tokio::test]
async fn clearing_the_conversation_leaves_the_editor_idle() {
    let (mut ui, _writer) = test_ui(Output::Plain, 24);
    ui.editor.set_busy(true);
    ui.busy_since = Some(std::time::Instant::now());
    ui.reload_after_clear().await;
    assert!(!ui.editor.is_busy());
    assert!(ui.busy_since.is_none());
}

#[tokio::test]
async fn leaving_during_a_reply_prints_the_unfinished_part_once() {
    let runtime = chat_runtime().await;
    for output in [Output::Full, Output::Plain] {
        for drawn in [true, false] {
            let (mut ui, writer) = test_ui(output, 24);
            ui.on_ready(ready(&runtime, true)).await;
            ui.render(borril_runtime::AgentEvent::MessageDelta {
                turn_id: "t1".into(),
                item_id: "m1".into(),
                stream_gen: 0,
                delta: "The answer so".into(),
            })
            .await;
            if drawn {
                ui.draw().unwrap();
            }
            writer.0.lock().unwrap().clear();
            ui.close().unwrap();
            let text = writer.text();
            assert_eq!(text.matches("The answer so").count(), 1, "{text:?}");
        }
    }
}

#[tokio::test]
async fn a_joined_turn_that_ends_unseen_still_shows_its_reply_once() {
    let runtime = borril_runtime::BorrilRuntime::builder()
        .provider(Arc::new(borril_providers::ScriptedProvider::new(
            "mock",
            vec![vec![
                borril_providers::ProviderEvent::TextDelta("Recovered.".into()),
                borril_providers::ProviderEvent::Completed {
                    stop_reason: borril_kernel::StopReason::EndTurn,
                    usage: borril_kernel::TokenUsage::default(),
                },
            ]],
        )))
        .agent(borril_runtime::AgentDef::new("chat").model("mock/demo"))
        .build()
        .await
        .unwrap();
    runtime.session("chat", "ada").run("wait").await.unwrap();
    let session = crate::link::Backend::Local(runtime.clone()).session("chat", "ada".into());
    let asked = session.entries(0, 100).await.unwrap()[0].seq;
    let finished = borril_runtime::AgentEvent::TurnFinished {
        turn_id: "t1".into(),
        outcome: borril_kernel::TurnOutcome::Failed {
            code: borril_kernel::FailureCode::Cancelled,
            detail: "stand-in".into(),
            usage: borril_kernel::TokenUsage::default(),
        },
        cost: None,
    };
    for announced in [false, true] {
        let (mut ui, writer) = test_ui(Output::Plain, 24);
        ui.session = Some(session.clone());
        ui.joined = Some(asked);
        if announced {
            ui.render(borril_runtime::AgentEvent::MessageEnd {
                turn_id: "t1".into(),
                item_id: "m1".into(),
                stream_gen: 0,
                text: "Recovered.".into(),
            })
            .await;
        }
        ui.render(finished.clone()).await;
        ui.screen.frame().unwrap();
        let text = writer.text();
        assert_eq!(
            text.matches("Recovered.").count(),
            1,
            "{announced} {text:?}"
        );
    }
}
