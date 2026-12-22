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
fn the_wheel_and_page_keys_scroll_the_transcript_and_leave_the_draft_alone() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEventKind};
    let (mut ui, writer) = test_ui(Output::Rich { color: false }, 12);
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

#[test]
fn the_box_names_the_user_and_invites_a_message_to_the_agent() {
    let (mut ui, _) = test_ui(Output::Rich { color: false }, 24);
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
    let (mut ui, _writer) = test_ui(Output::Rich { color: false }, 24);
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
