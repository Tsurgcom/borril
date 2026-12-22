use super::*;

#[test]
fn menu_rows_are_styled_and_the_footer_shows_scroll_position() {
    let menu = Menu {
        kind: MenuKind::Command,
        items: vec![
            MenuItem {
                name: "compact".into(),
                hint: Some("[instructions]".into()),
                description: "Summarize older history now".into(),
            },
            MenuItem {
                name: "help".into(),
                hint: Some("[NAME]".into()),
                description: "Show commands and keys".into(),
            },
        ],
        selected: 1,
        total: 12,
        offset: 8,
        name_width: 7,
        hint_width: 14,
    };
    let lines = menu_lines(&menu, 50);
    assert!(lines[0].text.starts_with("  /compact"));
    assert!(lines[1].text.starts_with("▸ /help"));
    assert!(lines[1].text.contains("Show commands and keys"));
    let selected = lines[1].spans.iter().find(|s| s.text == "/help").unwrap();
    assert_eq!(selected.style.hue, crate::theme::Hue::Accent);
    assert!(lines.last().unwrap().text.contains("10/12"));
    assert!(lines.iter().all(|l| l.text.width() <= 50));
}

#[test]
fn menu_columns_stay_fixed_when_scrolling_or_filtering() {
    let commands = [
        MenuItem {
            name: "connect".into(),
            hint: Some("[K]".into()),
            description: "Connect a provider".into(),
        },
        MenuItem {
            name: "reasoning".into(),
            hint: Some("[NOTE]".into()),
            description: "Show or hide reasoning".into(),
        },
    ];
    let first = Menu {
        kind: MenuKind::Command,
        items: vec![commands[0].clone()],
        selected: 0,
        total: 2,
        offset: 0,
        name_width: 9,
        hint_width: 6,
    };
    let second = Menu {
        kind: MenuKind::Command,
        items: vec![commands[1].clone()],
        selected: 0,
        total: 2,
        offset: 1,
        name_width: 9,
        hint_width: 6,
    };
    let first_lines = menu_lines(&first, 80);
    let second_lines = menu_lines(&second, 80);
    let first_column = first_lines[0].text.find("Connect a provider").unwrap();
    let second_column = second_lines[0].text.find("Show or hide reasoning").unwrap();
    assert_eq!(first_column, second_column);

    let argument = Menu {
        kind: MenuKind::Argument,
        items: vec![
            MenuItem {
                name: "ask".into(),
                hint: None,
                description: "current · Ask before calls the rules do not allow".into(),
            },
            MenuItem {
                name: "allow-all".into(),
                hint: None,
                description: "Run everything except floors and rules".into(),
            },
        ],
        selected: 1,
        total: 3,
        offset: 1,
        name_width: 9,
        hint_width: 0,
    };
    let lines = menu_lines(&argument, 80);
    assert!(lines[0].text.starts_with("  ask"));
    assert!(lines[1].text.starts_with("▸ allow-all"));
    assert!(!lines[1].text.contains("/allow-all"));
    assert!(
        lines[1]
            .text
            .contains("Run everything except floors and rules")
    );
}

#[test]
fn model_selector_marks_default_current_until_a_model_is_overridden() {
    let mut status: borril_runtime::ModelStatus = serde_json::from_value(json!({
        "current": { "provider": "zeta", "model": "base", "reasoning_effort": "high" },
        "definition": { "provider": "alpha", "model": "own", "reasoning_effort": "low" },
        "overridden": false,
        "allowed": [
            { "provider": "alpha", "model": "own", "reasoning_efforts": ["low"], "priced": true },
            { "provider": "zeta", "model": "base",
              "reasoning_efforts": ["low", "high"], "priced": true }
        ],
    }))
    .unwrap();
    let (mut ui, _) = test_ui(Output::Rich { color: false }, 24);
    ui.model_status = Some(status.clone());
    assert_eq!(ui.current_model_name().as_deref(), Some("default"));
    assert!(ui.open_selector("model", ui.current_model_name().as_deref()));
    let menu = ui.editor.menu().unwrap();
    assert_eq!(menu.items[menu.selected].name, "default");
    assert_eq!(
        menu.items[menu.selected].description,
        "current · agent's own model: alpha/own low"
    );

    status.overridden = true;
    ui.model_status = Some(status);
    assert_eq!(ui.current_model_name().as_deref(), Some("zeta/base"));
    assert!(ui.open_selector("model", ui.current_model_name().as_deref()));
    let menu = ui.editor.menu().unwrap();
    assert_eq!(menu.items[menu.selected].name, "zeta/base");
    assert_eq!(
        menu.items[menu.selected].description,
        "current · efforts: low, high"
    );
}

#[test]
fn selector_menus_keep_approval_and_effort_order_through_the_editor() {
    for current in [None, Some(PermissionMode::Plan)] {
        let mut options = HashMap::new();
        options.insert(
            "approvals:0".to_string(),
            crate::completions::approval_items(current, None),
        );
        options.insert(
            "effort:0".to_string(),
            crate::completions::effort_items(None),
        );
        let mut editor = Editor::new();
        editor.set_argument_items(options);

        editor.set_text("/approvals ");
        let menu = editor.menu().unwrap();
        let names: Vec<&str> = menu.items.iter().map(|item| item.name.as_str()).collect();
        assert_eq!(names, ["ask", "auto", "allow-all"]);
        let lines: Vec<String> = menu_lines(&menu, 80)
            .into_iter()
            .map(|line| line.text)
            .collect();
        assert!(lines[0].starts_with("▸ ask"));
        assert!(lines[1].starts_with("  auto"));
        assert!(lines[2].starts_with("  allow-all"));

        editor.set_text("/effort ");
        let menu = editor.menu().unwrap();
        let names: Vec<&str> = menu.items.iter().map(|item| item.name.as_str()).collect();
        assert_eq!(names, ["none", "low", "medium", "high", "max", "adaptive"]);
        let lines: Vec<String> = menu_lines(&menu, 80)
            .into_iter()
            .map(|line| line.text)
            .collect();
        assert!(lines[0].starts_with("▸ none"));
        assert!(lines[5].starts_with("  adaptive"));
    }
}

#[test]
fn model_effort_completion_uses_the_model_in_the_first_argument() {
    let status: borril_runtime::ModelStatus = serde_json::from_value(json!({
        "current": { "provider": "anthropic", "model": "opus", "reasoning_effort": "high" },
        "definition": { "provider": "anthropic", "model": "opus" },
        "overridden": false,
        "allowed": [
            { "provider": "anthropic", "model": "opus",
              "reasoning_efforts": ["low", "high"], "priced": true },
            { "provider": "anthropic", "model": "sonnet",
              "reasoning_efforts": ["low", "medium"], "priced": true }
        ],
    }))
    .unwrap();
    let (mut ui, _) = test_ui(Output::Rich { color: true }, 24);
    ui.model_status = Some(status);
    let names = |ui: &Ui<SharedWriter>| -> Vec<String> {
        ui.editor
            .menu()
            .unwrap()
            .items
            .iter()
            .map(|item| item.name.clone())
            .collect()
    };

    ui.editor.set_text("/model sonnet ");
    ui.sync_completions();
    assert_eq!(names(&ui), ["low", "medium"]);
    assert!(
        ui.editor
            .menu()
            .unwrap()
            .items
            .iter()
            .all(|item| item.description.is_empty())
    );

    ui.editor.set_text("/model anthropic/sonnet ");
    ui.sync_completions();
    assert_eq!(names(&ui), ["low", "medium"]);

    ui.editor.set_text("/model sonnet m");
    ui.sync_completions();
    assert_eq!(names(&ui), ["medium"]);
    assert_eq!(
        ui.editor.handle(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Tab,
            crossterm::event::KeyModifiers::NONE,
        )),
        Action::None
    );
    assert_eq!(ui.editor.text(), "/model sonnet medium ");

    ui.editor.set_text("/model opus ");
    ui.sync_completions();
    let menu = ui.editor.menu().unwrap();
    assert_eq!(
        menu.items
            .iter()
            .map(|item| item.name.as_str())
            .collect::<Vec<_>>(),
        ["low", "high"]
    );
    assert_eq!(menu.items[1].description, "current");

    ui.editor.set_text("/model default ");
    ui.sync_completions();
    assert!(ui.editor.menu().is_none());
    assert_eq!(
        ui.editor.handle(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Enter,
            crossterm::event::KeyModifiers::NONE,
        )),
        Action::Submit("/model default ".into())
    );

    ui.editor.set_text("/model missing ");
    ui.sync_completions();
    let menu = ui.editor.menu().unwrap();
    assert_eq!(
        menu.items
            .iter()
            .map(|item| item.name.as_str())
            .collect::<Vec<_>>(),
        ["none", "low", "medium", "high", "max", "adaptive"]
    );
    assert!(menu.items.iter().all(|item| item.description.is_empty()));

    ui.editor.set_text("/effort ");
    ui.sync_completions();
    let menu = ui.editor.menu().unwrap();
    assert_eq!(
        menu.items
            .iter()
            .map(|item| item.name.as_str())
            .collect::<Vec<_>>(),
        ["low", "high"]
    );
    assert_eq!(menu.items[1].description, "current");
}

#[test]
fn selectors_need_a_visible_menu_before_changing_the_input() {
    for command in ["theme", "model", "effort", "approvals"] {
        let (mut ui, _) = test_ui(Output::Plain, 24);
        assert!(!ui.open_selector(command, Some("ask")));
        assert_eq!(ui.editor.text(), "");

        let (mut ui, _) = test_ui(Output::Rich { color: false }, 4);
        assert!(!ui.open_selector(command, Some("ask")));
        assert_eq!(ui.editor.text(), "");

        let (mut ui, _) = test_ui(Output::Rich { color: true }, 24);
        let current = match command {
            "theme" => Some("ansi"),
            "model" => Some("default"),
            "effort" => Some("low"),
            "approvals" => Some("ask"),
            _ => None,
        };
        assert!(ui.open_selector(command, current));
        assert_eq!(ui.editor.text(), format!("/{command} "));
        assert!(ui.editor.menu().is_some());
    }
}

#[tokio::test]
async fn plain_output_handles_theme_and_approvals_without_a_menu() {
    let (mut ui, writer) = test_ui(Output::Plain, 24);
    ui.theme_command("");
    assert_eq!(ui.editor.text(), "");
    ui.screen.frame().unwrap();
    let text = writer.text();
    assert!(text.contains("themes"));
    assert!(text.contains("ansi"));

    let (mut ui, writer) = test_ui(Output::Plain, 24);
    ui.status.mode = Some(PermissionMode::Ask);
    ui.approvals_command("").await;
    assert_eq!(ui.editor.text(), "");
    ui.screen.frame().unwrap();
    let text = writer.text();
    assert!(text.contains("approvals ask"));
    assert!(text.contains("ask, auto or allow-all"));
    assert!(!text.contains('✗'));

    let (mut ui, writer) = test_ui(Output::Plain, 24);
    ui.status.mode = Some(PermissionMode::Auto);
    ui.approvals_command("allow_all").await;
    assert_eq!(ui.status.mode, Some(PermissionMode::Auto));
    ui.screen.frame().unwrap();
    let text = writer.text();
    assert!(text.contains("takes ask, auto or allow-all, got allow_all"));
    assert_eq!(parse_approval_mode("allow_all"), None);
    assert_eq!(
        parse_approval_mode(" ALLOW-ALL "),
        Some(PermissionMode::AllowAll)
    );
    assert_eq!(
        approval_choices(None, false),
        "approvals: choose ask, auto or allow-all"
    );
}

#[tokio::test]
async fn permission_mode_events_refresh_the_approval_choice_marker() {
    let (mut ui, _) = test_ui(Output::Rich { color: true }, 24);
    ui.render(borril_runtime::AgentEvent::PermissionModeChanged {
        mode: PermissionMode::Auto,
    })
    .await;
    ui.editor.set_text("/approvals ");
    let menu = ui.editor.menu().unwrap();
    let names: Vec<&str> = menu.items.iter().map(|item| item.name.as_str()).collect();
    assert_eq!(names, ["ask", "auto", "allow-all"]);
    let auto = menu.items.iter().find(|item| item.name == "auto").unwrap();
    assert_eq!(
        auto.description,
        "current · A judge model decides calls ask would put to you"
    );
    let current = ui.current_approval_name();
    assert!(ui.open_selector("approvals", current));
    let menu = ui.editor.menu().unwrap();
    assert_eq!(menu.kind, MenuKind::Argument);
    assert_eq!(menu.items[menu.selected].name, "auto");
    assert!(
        menu.items[menu.selected]
            .description
            .starts_with("current · ")
    );
    ui.approvals_command("allow_all").await;
    assert_eq!(ui.status.mode, Some(PermissionMode::Auto));
}

#[test]
fn approval_selector_keeps_safety_order_and_marks_nothing_in_plan_mode() {
    let (mut ui, _) = test_ui(Output::Rich { color: true }, 24);
    ui.status.mode = Some(PermissionMode::Plan);
    ui.sync_completions();
    assert_eq!(ui.current_approval_name(), None);
    ui.editor.set_text("/approvals ");
    let menu = ui.editor.menu().unwrap();
    let names: Vec<&str> = menu.items.iter().map(|item| item.name.as_str()).collect();
    assert_eq!(names, ["ask", "auto", "allow-all"]);
    assert!(
        menu.items
            .iter()
            .all(|item| !item.description.starts_with("current"))
    );
    assert!(ui.open_selector("approvals", ui.current_approval_name()));
    let menu = ui.editor.menu().unwrap();
    assert_eq!(menu.kind, MenuKind::Argument);
    assert_eq!(menu.selected, 0);
    assert_eq!(menu.items[0].name, "ask");
    assert!(
        menu.items
            .iter()
            .all(|item| !item.description.starts_with("current"))
    );
}

#[test]
fn short_menus_hit_test_only_rendered_item_rows() {
    let mut editor = Editor::new();
    editor.set_commands(
        (0..12)
            .map(|i| MenuItem {
                name: format!("cmd{i:02}"),
                hint: None,
                description: String::new(),
            })
            .collect(),
    );
    editor.set_text("/");
    editor.set_menu_rows(2);
    let menu = editor.menu().unwrap();
    assert_eq!(menu.items.len(), 2);
    assert_eq!(hit_menu_row(Some(0), menu.items.len()), Some(0));
    assert_eq!(hit_menu_row(Some(1), menu.items.len()), Some(1));
    assert_eq!(hit_menu_row(Some(2), menu.items.len()), None);
    assert_eq!(hit_menu_row(Some(3), menu.items.len()), None);
    assert_eq!(hit_menu_row(None, menu.items.len()), None);

    assert!(editor.select_menu_row(1));
    assert!(editor.accept_menu_row(1));
    assert_eq!(editor.text(), "/cmd01 ");

    editor.set_text("/");
    editor.set_menu_rows(0);
    assert!(editor.menu().is_none());
    assert!(!editor.accept_menu_row(0));
    assert!(!editor.select_menu_row(0));
    assert_eq!(editor.text(), "/");
}

#[test]
fn bare_effort_lists_choices_when_no_selector_can_open() {
    let status: borril_runtime::ModelStatus = serde_json::from_value(json!({
        "current": { "provider": "anthropic", "model": "opus", "reasoning_effort": "high" },
        "definition": { "provider": "anthropic", "model": "opus" },
        "overridden": false,
        "allowed": [{
            "provider": "anthropic",
            "model": "opus",
            "reasoning_efforts": ["low", "high"],
            "priced": true
        }],
    }))
    .unwrap();
    for (output, rows) in [(Output::Plain, 24), (Output::Rich { color: false }, 4)] {
        let (mut ui, writer) = test_ui(output, rows);
        ui.model_status = Some(status.clone());
        assert!(ui.open_model_or_effort_selector("effort", Some("high")));
        assert_eq!(ui.editor.text(), "");
        ui.refresh();
        ui.screen.frame().unwrap();
        let text = writer.text();
        assert!(
            text.contains("effort high · choose low, high"),
            "{output:?}: {text:?}"
        );
        assert!(!text.contains('✗'), "{output:?}: {text:?}");
    }

    let (mut ui, _) = test_ui(Output::Rich { color: true }, 24);
    ui.model_status = Some(status);
    assert!(ui.open_model_or_effort_selector("effort", Some("high")));
    assert_eq!(ui.editor.text(), "/effort ");
    assert!(ui.editor.menu().is_some());
    assert_eq!(
        effort_choices(
            None,
            &[MenuItem {
                name: "low".into(),
                hint: None,
                description: String::new(),
            }]
        ),
        "effort: choose low"
    );
}
