use super::*;

fn showing<'a>(
    out: &'a mut Vec<u8>,
    (cols, rows): (usize, usize),
    texts: &[&str],
) -> Screen<&'a mut Vec<u8>> {
    let mut screen = rich(out, cols, rows);
    screen.set_live(live("> ", "", 0));
    screen.print(lines(texts));
    screen.frame().unwrap();
    screen
}

fn inverted(screen: &mut Screen<&mut Vec<u8>>) -> String {
    compose(screen)
        .rows
        .iter()
        .flatten()
        .filter(|span| span.style.inverse)
        .map(|span| span.text.as_str())
        .collect()
}

fn word_at(text: &str, col: u16) -> Option<String> {
    let mut out = Vec::new();
    let mut screen = showing(&mut out, (90, 10), &[text]);
    screen.select_start(col, 0, true);
    screen.selected_text()
}

#[test]
fn dragging_selects_text_that_is_copied_with_osc_52() {
    let mut out = Vec::new();
    {
        let mut screen = showing(&mut out, (12, 10), &["hello world again", "next"]);
        screen.select_start(6, 0, false);
        screen.select_extend(3, 2);
        let rows = compose(&mut screen).rows;
        assert!(rows[0].iter().any(|s| s.style.inverse && s.text == "world"));
        let text = screen.selected_text().unwrap();
        assert_eq!(text, "world again\nnext");
        screen.copy(&text).unwrap();
        screen.select_start(1, 0, false);
        assert_eq!(screen.selected_text(), None);
    }
    let text = String::from_utf8(out).unwrap();
    assert!(
        text.ends_with("\u{1b}]52;c;d29ybGQgYWdhaW4KbmV4dA==\u{7}"),
        "{text:?}"
    );
}

#[test]
fn dragging_backwards_selects_the_same_text() {
    let mut out = Vec::new();
    let mut screen = showing(&mut out, (30, 10), &["one two", "three"]);
    screen.select_start(2, 1, false);
    screen.select_extend(4, 0);
    assert_eq!(screen.selected_text().as_deref(), Some("two\nthr"));
}

#[test]
fn dragging_below_a_short_transcript_copies_only_its_text() {
    let mut out = Vec::new();
    let mut screen = showing(&mut out, (30, 12), &["only"]);
    screen.select_start(0, 0, false);
    screen.select_extend(9, 6);
    assert_eq!(screen.selected_text().as_deref(), Some("only"));
}

#[test]
fn an_empty_transcript_has_nothing_to_select() {
    let mut out = Vec::new();
    let mut screen = showing(&mut out, (30, 12), &[]);
    screen.select_start(0, 0, false);
    screen.select_extend(9, 6);
    assert_eq!(screen.selected_text(), None);
}

#[test]
fn dragging_along_the_top_row_does_not_scroll() {
    let mut out = Vec::new();
    let mut screen = rich(&mut out, 30, 10);
    screen.set_live(live("> ", "", 0));
    screen.print(numbered(40));
    screen.frame().unwrap();
    let top = screen_text(&mut screen)[0].clone();
    screen.select_start(0, 0, false);
    screen.select_extend(2, 0);
    screen.select_extend(3, 0);
    assert!(!screen.select_scrolls());
    assert_eq!(screen_text(&mut screen)[0], top);
    assert_eq!(screen.selected_text().as_deref(), Some("line"));
}

#[test]
fn a_pointer_resting_past_an_edge_keeps_selecting() {
    let mut out = Vec::new();
    let mut screen = rich(&mut out, 30, 10);
    screen.set_live(live("> ", "", 0));
    screen.print(numbered(40));
    screen.frame().unwrap();
    screen.select_start(6, 5, false);
    screen.select_extend(0, 0);
    for _ in 0..100 {
        let more = screen_text(&mut screen)[0] != "line 0";
        assert_eq!(screen.select_scrolls(), more);
        screen.select_on();
    }
    let text = screen.selected_text().unwrap();
    assert!(text.starts_with("line 0\nline 1\n"), "{text:?}");
    assert!(text.ends_with("line 37\nline 38"), "{text:?}");
    assert!(!screen.following());

    screen.scroll_to_top();
    screen.frame().unwrap();
    screen.select_start(0, 0, false);
    screen.select_extend(6, 9);
    while screen.select_scrolls() {
        screen.select_on();
    }
    let text = screen.selected_text().unwrap();
    assert!(text.starts_with("line 0\n"), "{text:?}");
    assert!(text.ends_with("\nline 39"), "{text:?}");
    assert!(screen.following(), "the drag ended at the bottom");
}

#[test]
fn a_wide_character_is_selected_from_either_of_its_cells() {
    let mut out = Vec::new();
    let mut screen = showing(&mut out, (30, 10), &["日本語 text"]);
    screen.select_start(1, 0, false);
    screen.select_extend(2, 0);
    assert_eq!(inverted(&mut screen), "日本");
    assert_eq!(screen.selected_text().as_deref(), Some("日本"));
}

#[test]
fn a_selection_keeps_the_marks_of_its_last_character() {
    let mut out = Vec::new();
    let mut screen = showing(&mut out, (30, 10), &["cafe\u{301} ole\u{301}"]);
    screen.select_start(0, 0, false);
    screen.select_extend(3, 0);
    assert_eq!(inverted(&mut screen), "cafe\u{301}");
    assert_eq!(screen.selected_text().as_deref(), Some("cafe\u{301}"));
}

#[test]
fn a_selection_holds_its_text_while_output_streams() {
    let mut out = Vec::new();
    let mut screen = rich(&mut out, 30, 10);
    let mut l = live("> ", "", 0);
    l.tail = lines(&["streaming reply"]);
    screen.set_live(l.clone());
    screen.print(numbered(40));
    screen.frame().unwrap();
    let before = screen_text(&mut screen);
    assert_eq!(before[6], "streaming reply");
    screen.select_start(0, 5, false);
    screen.select_extend(8, 6);
    screen.print(lines(&["streaming reply"]));
    screen.print(numbered(5));
    l.tail = lines(&["next"]);
    screen.set_live(l);
    let during = screen_text(&mut screen);
    assert_eq!(during[..7], before[..7], "the text under the pointer moved");
    assert_eq!(
        screen.selected_text().as_deref(),
        Some("line 39\nstreaming")
    );
    assert_eq!(
        screen_text(&mut screen)[6],
        "next",
        "the view follows again"
    );
}

#[test]
fn a_selection_ends_where_a_changing_line_became_shorter() {
    let mut out = Vec::new();
    let mut screen = rich(&mut out, 30, 10);
    let mut l = live("> ", "", 0);
    l.tail = lines(&["a **bold日", "more"]);
    screen.set_live(l.clone());
    screen.frame().unwrap();
    screen.select_start(0, 0, false);
    screen.select_extend(9, 0);
    l.tail = lines(&["a é日本"]);
    screen.set_live(l);
    screen.frame().unwrap();
    assert_eq!(screen.selected_text().as_deref(), Some("a é日本"));
}

#[test]
fn a_selection_survives_a_resize() {
    let mut out = Vec::new();
    let mut screen = showing(
        &mut out,
        (40, 12),
        &["the quick brown fox jumps", "over the lazy dog"],
    );
    screen.select_start(4, 0, false);
    screen.select_extend(3, 1);
    screen.resize(14, 12);
    screen.frame().unwrap();
    assert_eq!(
        screen.selected_text().as_deref(),
        Some("quick brown fox jumps\nover")
    );
}

#[test]
fn a_selection_loses_only_the_lines_that_are_dropped() {
    let mut out = Vec::new();
    let mut screen = rich(&mut out, 30, 12);
    screen.set_live(live("> ", "", 0));
    screen.print(numbered(HISTORY_LINES));
    screen.scroll_to_top();
    screen.frame().unwrap();
    screen.select_start(0, 0, false);
    screen.select_extend(3, 1);
    screen.print(numbered(1));
    screen.frame().unwrap();
    assert_eq!(screen.selected_text(), None);
}

#[test]
fn a_double_click_selects_a_word_a_path_or_an_address() {
    let text = "See src/ui/run.rs:42, (https://a.example/x?y=1). Don't, café 日本語!";
    let at = |part: &str| crate::graphemes::width(&text[..text.find(part).unwrap()]) as u16;
    assert_eq!(word_at(text, 0).as_deref(), Some("See"));
    assert_eq!(
        word_at(text, at("ui/run")).as_deref(),
        Some("src/ui/run.rs:42")
    );
    assert_eq!(
        word_at(text, at("example")).as_deref(),
        Some("https://a.example/x?y=1")
    );
    assert_eq!(word_at(text, at("café")).as_deref(), Some("café"));
    assert_eq!(word_at(text, at("本")).as_deref(), Some("日本語"));
    assert_eq!(word_at("ends here.", 6).as_deref(), Some("here"));
    assert_eq!(word_at("a (b)", 2).as_deref(), Some("("));
    assert_eq!(word_at("short", 40), None);
}

#[test]
fn dragging_on_after_a_double_click_extends_the_word() {
    let mut out = Vec::new();
    let mut screen = showing(&mut out, (40, 10), &["one two three four"]);
    screen.select_start(9, 0, true);
    screen.select_extend(5, 0);
    assert_eq!(screen.selected_text().as_deref(), Some("wo three"));
}
