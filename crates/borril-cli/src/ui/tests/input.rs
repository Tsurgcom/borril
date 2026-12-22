use super::*;

fn mouse(kind: crossterm::event::MouseEventKind, row: u16) -> crossterm::event::MouseEvent {
    crossterm::event::MouseEvent {
        kind,
        column: 2,
        row,
        modifiers: crossterm::event::KeyModifiers::NONE,
    }
}

#[test]
fn nothing_is_left_to_redraw_once_the_note_of_a_copy_is_gone() {
    let (mut ui, _writer) = test_ui(Output::Full, 12);
    let now = std::time::Instant::now();
    ui.note = Some(("copied", now + std::time::Duration::from_secs(60)));
    ui.draw().unwrap();
    assert!(ui.wait().is_some());
    assert_eq!(ui.screen.live().note.as_deref(), Some("copied"));
    ui.note = Some(("copied", now));
    ui.draw().unwrap();
    assert_eq!(ui.screen.live().note, None);
    assert_eq!(ui.wait(), None);
}

#[test]
fn the_wheel_and_page_keys_scroll_the_transcript_and_leave_the_draft_alone() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEventKind};
    let (mut ui, writer) = test_ui(Output::Full, 12);
    ui.editor.set_text("half a thought");
    ui.print(
        (0..60)
            .map(|i| Line::new(format!("line {i}"), Tone::Plain))
            .collect(),
    );
    ui.refresh();
    ui.screen.frame().unwrap();
    assert!(ui.on_mouse(mouse(MouseEventKind::ScrollUp, 1)).unwrap());
    assert!(!ui.screen.following());
    ui.on_scroll_key(super::ScrollKey::Bottom);
    assert!(ui.screen.following());
    let page = KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE);
    assert_eq!(super::scroll_key(&page), Some(super::ScrollKey::PageUp));
    let top = KeyEvent::new(KeyCode::Home, KeyModifiers::CONTROL);
    assert_eq!(super::scroll_key(&top), Some(super::ScrollKey::Top));
    let home = KeyEvent::new(KeyCode::Home, KeyModifiers::NONE);
    assert_eq!(super::scroll_key(&home), None);
    let up = KeyEvent::new(KeyCode::Up, KeyModifiers::NONE);
    assert_eq!(super::scroll_key(&up), None);
    ui.on_scroll_key(super::ScrollKey::PageUp);
    assert!(!ui.screen.following());
    assert_eq!(ui.editor.text(), "half a thought");
    ui.refresh();
    ui.screen.frame().unwrap();
    assert!(writer.text().contains("more"), "{:?}", writer.text());

    ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 0))
        .unwrap();
    ui.on_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), 1))
        .unwrap();
    ui.on_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 1))
        .unwrap();
    assert!(
        writer.text().contains("\u{1b}]52;c;"),
        "{:?}",
        writer.text()
    );
    assert_eq!(ui.editor.text(), "half a thought");

    let (mut plain, _) = test_ui(Output::Plain, 12);
    assert!(!plain.on_mouse(mouse(MouseEventKind::ScrollUp, 1)).unwrap());
}

fn drawn(ui: &mut Ui<SharedWriter>) {
    ui.refresh();
    ui.screen.frame().unwrap();
}

fn item(name: &str) -> MenuItem {
    MenuItem {
        name: name.into(),
        hint: None,
        description: String::new(),
    }
}

#[test]
fn a_drag_that_ends_over_the_menu_still_copies_and_leaves_the_menu_alone() {
    use crossterm::event::{MouseButton, MouseEventKind};
    let (mut ui, writer) = test_ui(Output::Full, 16);
    ui.print(vec![Line::new("some text", Tone::Plain)]);
    ui.editor.set_commands(vec![item("help"), item("model")]);
    ui.editor.set_text("/");
    drawn(&mut ui);
    let menu_row = (0..16)
        .find(|row| ui.screen.hit(*row) == crate::screen::Hit::Menu(1))
        .unwrap();
    ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 0))
        .unwrap();
    ui.on_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), menu_row))
        .unwrap();
    assert_eq!(ui.editor.menu().unwrap().selected, 0);
    ui.on_mouse(mouse(MouseEventKind::Up(MouseButton::Left), menu_row))
        .unwrap();
    assert!(!ui.screen.selecting());
    assert!(writer.text().contains("\u{1b}]52;c;"));
    assert_eq!(ui.editor.text(), "/");

    assert!(ui.on_mouse(mouse(MouseEventKind::Moved, menu_row)).unwrap());
    assert_eq!(ui.editor.menu().unwrap().selected, 1);
    for row in [menu_row, 0] {
        assert!(!ui.on_mouse(mouse(MouseEventKind::Moved, row)).unwrap());
    }
}

#[test]
fn a_drag_that_starts_outside_the_transcript_selects_nothing() {
    use crossterm::event::{MouseButton, MouseEventKind};
    let (mut ui, writer) = test_ui(Output::Full, 16);
    ui.print(vec![Line::new("some text", Tone::Plain)]);
    drawn(&mut ui);
    for (kind, row) in [
        (MouseEventKind::Down(MouseButton::Left), 14),
        (MouseEventKind::Drag(MouseButton::Left), 0),
        (MouseEventKind::Up(MouseButton::Left), 0),
    ] {
        ui.on_mouse(mouse(kind, row)).unwrap();
        assert!(!ui.screen.selecting());
    }
    assert!(!writer.text().contains("\u{1b}]52;"));
}

#[test]
fn a_click_in_the_message_moves_the_cursor_there() {
    use crossterm::event::{MouseButton, MouseEventKind};
    let (mut ui, _writer) = test_ui(Output::Full, 16);
    ui.editor.set_text("first\nsecond");
    drawn(&mut ui);
    let mut reached = std::collections::BTreeSet::new();
    for row in 0..16 {
        for column in 0..80 {
            let mut click = mouse(MouseEventKind::Down(MouseButton::Left), row);
            click.column = column;
            if ui.on_mouse(click).unwrap() {
                reached.insert(ui.editor.cursor());
            }
        }
    }
    assert_eq!(reached, (0..=12).collect());
}

#[test]
fn a_double_click_copies_the_word_and_says_so_until_a_key_is_pressed() {
    use crossterm::event::{MouseButton, MouseEventKind};
    let (mut ui, writer) = test_ui(Output::Full, 16);
    ui.print(vec![Line::new("some text", Tone::Plain)]);
    drawn(&mut ui);
    let click = |ui: &mut Ui<SharedWriter>| {
        ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 0))
            .unwrap();
        ui.on_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 0))
            .unwrap();
    };
    click(&mut ui);
    assert!(!writer.text().contains("\u{1b}]52;"));
    assert_eq!(ui.note, None);
    click(&mut ui);
    assert!(writer.text().contains("\u{1b}]52;c;c29tZQ==\u{7}"));
    drawn(&mut ui);
    assert!(writer.text().contains("─ copied ─┐"));
    click(&mut ui);
    assert_eq!(writer.text().matches("\u{1b}]52;").count(), 1);
}

#[test]
fn the_box_names_the_user_and_invites_a_message_to_the_agent() {
    let (mut ui, _) = test_ui(Output::Full, 24);
    ui.who = Some(crate::identity::Who {
        user: "a-very-long-user-name-that-needs-cutting".into(),
        source: "--user".into(),
        writable: true,
        foreign: false,
    });
    ui.template_id = Some("coach".into());
    ui.refresh();
    let live = ui.screen.live().clone();
    assert_eq!(live.name, "a-very-long-…eds-cutting");
    assert_eq!(live.placeholder.as_deref(), Some("Send a message to coach"));
    ui.editor.set_text("/he");
    ui.refresh();
    assert_eq!(ui.screen.live().clone().placeholder, None);
    ui.editor.set_text("");
    ui.who.as_mut().unwrap().writable = false;
    ui.refresh();
    assert_eq!(
        ui.screen.live().clone().placeholder.as_deref(),
        Some("Read-only view")
    );
    ui.who.as_mut().unwrap().writable = true;
    ui.set_mode(Mode::ConfirmDelete);
    ui.refresh();
    let placeholder = ui.screen.live().clone().placeholder.unwrap();
    assert!(
        placeholder.starts_with("clear this agent's"),
        "{placeholder}"
    );
    assert!(placeholder.ends_with("[y/N]"), "{placeholder}");
}

#[tokio::test]
async fn pasting_an_at_sign_starts_listing_the_project_files() {
    let (mut ui, _writer) = test_ui(Output::Full, 24);
    let (files, mut listed) = tokio::sync::mpsc::unbounded_channel::<Vec<String>>();
    ui.files = files;
    ui.on_paste("no mention here");
    assert!(!ui.listing_files);
    ui.on_paste(" see @");
    assert!(ui.listing_files);
    let sent = tokio::time::timeout(std::time::Duration::from_secs(30), listed.recv())
        .await
        .expect("the file listing was never sent");
    ui.files_listed(sent.unwrap());
    assert!(!ui.listing_files);
    ui.editor.files_changed();
    ui.on_paste("x @");
    assert!(ui.listing_files);
}
