use super::*;

fn history(screen: &mut Screen<&mut Vec<u8>>) -> usize {
    screen.full().unwrap().scrollback.conversation().0.len()
}

#[test]
fn the_box_and_status_stay_pinned_while_the_transcript_scrolls() {
    let mut out = Vec::new();
    let mut screen = rich(&mut out, 30, 10);
    let mut l = live("> ", "draft", 5);
    l.status = Some(Line::new("model", Tone::Dim));
    screen.set_live(l);
    screen.print(numbered(40));
    let shown = screen_text(&mut screen);
    assert_eq!(shown[4], "line 39");
    assert_eq!(shown[7], "│ ada : draft               │");
    assert_eq!(shown[9], "model");
    screen.page(false);
    let shown = screen_text(&mut screen);
    assert!(!screen.following());
    assert_eq!(shown[0], "line 31");
    assert!(shown[6].contains("↓ 4 more"), "{shown:?}");
    assert_eq!(shown[7], "│ ada : draft               │");
    screen.print(numbered(3));
    let shown = screen_text(&mut screen);
    assert_eq!(shown[0], "line 31", "new output must not move the view");
    assert!(shown[6].contains("↓ 7 more"), "{shown:?}");
    screen.wheel(true);
    screen.wheel(true);
    screen.wheel(true);
    let shown = screen_text(&mut screen);
    assert!(screen.following());
    assert_eq!(shown[4], "line 2");
    assert!(!shown[6].contains("more"));
    screen.scroll_to_top();
    assert_eq!(screen_text(&mut screen)[0], "line 0");
    screen.follow();
    assert_eq!(screen_text(&mut screen)[4], "line 2");
}

#[test]
fn the_tail_scrolls_with_the_transcript_and_the_dock_stays_above_the_box() {
    let mut out = Vec::new();
    let mut screen = rich(&mut out, 30, 10);
    screen.print(numbered(2));
    let mut l = live("> ", "", 0);
    l.tail = lines(&["streaming"]);
    l.dock = block(&["● working"]);
    screen.set_live(l);
    let shown = screen_text(&mut screen);
    assert_eq!(shown[..3], ["line 0", "line 1", "streaming"]);
    assert_eq!(shown[6], "● working");
    assert!(shown[7].starts_with('┌'));
}

#[test]
fn resizing_keeps_the_line_at_the_top() {
    let mut out = Vec::new();
    let mut screen = rich(&mut out, 40, 10);
    screen.set_live(live("> ", "", 0));
    screen.print((0..200).map(|i| Line::new(format!("{i:03} {}", "w".repeat(30)), Tone::Plain)));
    compose(&mut screen);
    screen.scroll(-50);
    let before = screen_text(&mut screen)[0].clone();
    screen.resize(20, 10);
    screen.frame().unwrap();
    let after = screen_text(&mut screen);
    assert_eq!(after[0][..3], before[..3], "{after:?}");
}

#[test]
fn resizing_back_and_forth_returns_to_the_same_rows() {
    let mut out = Vec::new();
    let mut screen = rich(&mut out, 41, 10);
    screen.set_live(live("> ", "", 0));
    screen.print((0..20).map(|i| {
        let text: String = (0..200)
            .map(|c| char::from(b'a' + (c / 8 % 26) as u8))
            .collect();
        Line::new(format!("{i:02}{text}"), Tone::Plain)
    }));
    screen.frame().unwrap();
    screen.scroll(-37);
    let before = screen_text(&mut screen);
    for cols in [121, 23, 77, 41] {
        screen.resize(cols, 10);
        screen.frame().unwrap();
    }
    assert_eq!(screen_text(&mut screen), before);
}

#[test]
fn a_resize_keeps_the_place_in_a_reply_that_is_still_streaming() {
    let mut out = Vec::new();
    let mut screen = rich(&mut out, 41, 10);
    let mut l = live("> ", "", 0);
    l.tail = (0..30)
        .map(|i| Line::new(format!("{i:02} {}", "w".repeat(50)), Tone::Plain))
        .collect();
    screen.set_live(l);
    screen.print(numbered(5));
    screen.frame().unwrap();
    screen.scroll(-20);
    let before = screen_text(&mut screen)[0].clone();
    assert!(before.starts_with(|c: char| c.is_ascii_digit()), "{before}");
    screen.resize(21, 10);
    screen.frame().unwrap();
    let after = screen_text(&mut screen)[0].clone();
    assert_eq!(after[..2], before[..2]);
}

#[test]
fn the_oldest_lines_are_dropped_past_the_limit() {
    let mut out = Vec::new();
    let mut screen = rich(&mut out, 40, 10);
    screen.set_live(live("> ", "", 0));
    screen.print(numbered(HISTORY_LINES + 10));
    assert_eq!(history(&mut screen), HISTORY_LINES + 10 - HISTORY_DROP);
    let shown = screen_text(&mut screen);
    assert_eq!(shown[5], format!("line {}", HISTORY_LINES + 9));
    screen.scroll_to_top();
    assert_eq!(screen_text(&mut screen)[0], format!("line {HISTORY_DROP}"));
}

#[test]
fn printing_more_than_the_limit_at_once_still_keeps_to_it() {
    let mut out = Vec::new();
    let mut screen = rich(&mut out, 40, 10);
    screen.set_live(live("> ", "", 0));
    screen.print(numbered(HISTORY_LINES + 3 * HISTORY_DROP));
    assert!(history(&mut screen) <= HISTORY_LINES);
}

#[test]
fn a_scrolled_up_view_stays_put_while_older_lines_are_dropped() {
    let mut out = Vec::new();
    let mut screen = rich(&mut out, 40, 10);
    screen.set_live(live("> ", "", 0));
    screen.print(numbered(HISTORY_LINES));
    screen.frame().unwrap();
    screen.scroll(-100);
    let before = screen_text(&mut screen)[..6].to_vec();
    screen.print(numbered(10));
    assert_eq!(screen_text(&mut screen)[..6], before[..]);
}

#[test]
fn clearing_starts_an_empty_view_that_can_scroll_back() {
    let mut out = Vec::new();
    let mut screen = rich(&mut out, 30, 10);
    screen.set_live(live("> ", "", 0));
    screen.print(numbered(3));
    screen.clear().unwrap();
    assert!(screen_text(&mut screen)[0].is_empty());
    screen.print(lines(&["after"]));
    assert_eq!(screen_text(&mut screen)[0], "after");
    screen.scroll(-3);
    assert_eq!(screen_text(&mut screen)[0], "line 0");
}

#[test]
fn a_cleared_view_still_shows_new_output_once_the_cleared_lines_are_dropped() {
    let mut out = Vec::new();
    let mut screen = rich(&mut out, 40, 10);
    screen.set_live(live("> ", "", 0));
    screen.print(numbered(3));
    screen.clear().unwrap();
    screen.print(numbered(HISTORY_LINES + 10));
    assert_eq!(
        screen_text(&mut screen)[5],
        format!("line {}", HISTORY_LINES + 9)
    );
}
