use super::*;

#[test]
fn the_box_takes_the_width_less_one_with_joints_on_the_colon() {
    let mut l = live("> ", "", 0);
    l.placeholder = Some("Send a message to coach".into());
    let laid = input_box(&l, 39, 5, true);
    assert_eq!(
        texts(&laid.rows),
        [
            "┌─────┬───────────────────────────────┐",
            "│ ada : Send a message to coach       │",
            "└─────┴───────────────────────────────┘",
        ]
    );
    for row in &laid.rows {
        assert_eq!(row_width(row), 39);
    }
    let top = texts(&laid.rows)[0].chars().position(|c| c == '┬');
    let colon = texts(&laid.rows)[1].chars().position(|c| c == ':');
    assert_eq!(top, colon);
    assert_eq!((laid.cursor_row, laid.cursor_col), (1, 8));
    let placeholder = laid.rows[1]
        .iter()
        .find(|s| s.text.starts_with("Send"))
        .unwrap();
    assert_eq!(placeholder.style, Style::hue(Hue::Border));
    assert!(
        laid.rows[0]
            .iter()
            .all(|s| s.style == Style::hue(Hue::Border))
    );
    let typed = input_box(&live("> ", "hi", 2), 39, 5, true);
    let text = typed.rows[1]
        .iter()
        .find(|s| s.text.starts_with("hi"))
        .unwrap();
    assert_eq!(text.style, Style::default());
}

#[test]
fn a_label_sits_in_the_top_border_when_it_fits() {
    let mut laid = input_box(&live("> ", "", 0), 39, 5, true);
    laid.set_label("copied");
    assert_eq!(
        texts(&laid.rows)[0],
        "┌─────┬────────────────────── copied ─┐"
    );
    assert_eq!(row_width(&laid.rows[0]), 39);
    let mut narrow = input_box(&live("> ", "", 0), 16, 5, true);
    let before = narrow.clone();
    narrow.set_label("↓ 1234 more");
    assert_eq!(narrow, before);
    let mut flat = input_box(&live("> ", "", 0), 39, 1, false);
    let before = flat.clone();
    flat.set_label("copied");
    assert_eq!(flat, before);
}

#[test]
fn multi_line_drafts_grow_align_under_the_text_and_scroll_to_the_cursor() {
    let laid = input_box(&live("> ", "one\ntwo", 7), 20, 5, true);
    assert_eq!(
        texts(&laid.rows),
        [
            "┌─────┬────────────┐",
            "│ ada : one        │",
            "│       two        │",
            "└─────┴────────────┘",
        ]
    );
    assert_eq!((laid.cursor_row, laid.cursor_col), (2, 11));
    let tall = "x\n".repeat(9) + "end";
    let laid = input_box(&live("> ", &tall, tall.chars().count()), 20, 3, true);
    assert_eq!(laid.rows.len(), 5);
    assert_eq!(texts(&laid.rows)[3], "│       end        │");
    assert_eq!(laid.cursor_row, 3);
    let laid = input_box(&live("> ", &tall, 0), 20, 3, true);
    assert_eq!(texts(&laid.rows)[1], "│ ada : x          │");
    assert_eq!((laid.cursor_row, laid.cursor_col), (1, 8));
    let wrapped = input_box(&live("> ", &"y".repeat(20), 20), 20, 5, true);
    assert_eq!(
        texts(&wrapped.rows)[1..4],
        [
            "│ ada : yyyyyyyyyy │",
            "│       yyyyyyyyyy │",
            "│                  │"
        ]
    );
    assert_eq!((wrapped.cursor_row, wrapped.cursor_col), (3, 8));
}

#[test]
fn a_draft_wraps_between_words_with_the_cursor_on_its_character() {
    let draft = "some words  to wrap, 日本語 and averyveryverylongword\n\n  then more";
    let laid = input_box(&live("> ", "one two three", 13), 20, 5, true);
    assert_eq!(texts(&laid.rows)[1], "│ ada : one two    │");
    assert_eq!(texts(&laid.rows)[2], "│       three      │");
    for cols in 14..40 {
        for (cursor, under) in draft.chars().enumerate() {
            let laid = input_box(&live("> ", draft, cursor), cols, 30, true);
            assert!(laid.rows.iter().all(|row| row_width(row) == cols));
            let row = &texts(&laid.rows)[laid.cursor_row];
            let shown = row.chars().scan(0, |col, c| {
                let at = *col;
                *col += crate::graphemes::width(&c.to_string());
                Some((at, c))
            });
            let shown = shown.into_iter().find(|(col, _)| *col == laid.cursor_col);
            if !under.is_whitespace() {
                assert_eq!(shown.unwrap().1, under, "{cursor} of {cols}: {row}");
            }
        }
    }
}

#[test]
fn narrow_and_short_terminals_degrade_cleanly() {
    let mut l = live("> ", "hello", 5);
    l.name = "abcdefghijklmnopqrstuvwx".into();
    let laid = input_box(&l, 30, 3, true);
    assert!(
        texts(&laid.rows)[1].contains('…'),
        "{:?}",
        texts(&laid.rows)
    );
    for row in &laid.rows {
        assert_eq!(row_width(row), 30);
    }
    let tiny = input_box(&l, 12, 3, true);
    assert_eq!(texts(&tiny.rows)[1], "│ hello    │");
    assert_eq!(tiny.cursor_col, 7);
    let flat = input_box(&live("> ", "hi", 2), 20, 1, false);
    assert_eq!(texts(&flat.rows), ["ada : hi"]);
    assert_eq!((flat.cursor_row, flat.cursor_col), (0, 8));
    let sliver = input_box(&live("> ", "hi", 2), 3, 1, true);
    assert!(sliver.rows.iter().all(|r| row_width(r) <= 3));
}

#[test]
fn every_terminal_size_gets_a_whole_frame_with_the_cursor_inside() {
    for cols in 1..40 {
        for rows in 1..14 {
            let mut out = Vec::new();
            let mut screen = rich(&mut out, cols, rows);
            screen.print(numbered(50));
            let mut l = live("> ", "a long draft that wraps 日本語", 27);
            l.status = Some(Line::new("model", Tone::Dim));
            l.dock = block(&["● working"]);
            l.menu = block(&["/help", "footer"]);
            l.menu.focus = Some(0);
            l.note = Some("copied".into());
            screen.set_live(l);
            let frame = compose(&mut screen);
            assert_eq!(frame.rows.len(), rows, "{cols}x{rows}");
            assert!(
                frame.rows.iter().all(|r| row_width(r) < cols.max(2)),
                "{cols}x{rows}"
            );
            let (row, col) = frame.cursor;
            assert!(row < rows && col < cols, "{cols}x{rows}");
            screen.select_start(0, 0, true);
            screen.select_extend(9, 9);
            screen.page(false);
            screen.frame().unwrap();
        }
    }
}

/// The rows of a frame above the input box, and whether the one before `pinned` is empty.
fn above(screen: &mut Screen<&mut Vec<u8>>, pinned: &str) -> (Vec<String>, bool) {
    let mut shown = screen_text(screen);
    let at = shown.iter().position(|row| row.contains(pinned)).unwrap();
    shown.truncate(at);
    let gap = shown.pop().unwrap().is_empty();
    (shown, gap)
}

#[test]
fn one_empty_row_parts_the_transcript_from_whatever_is_pinned() {
    for (cols, rows) in [(80, 24), (24, 24), (80, 8), (24, 8)] {
        let mut out = Vec::new();
        let mut screen = rich(&mut out, cols, rows);
        screen.print(numbered(50));
        let mut l = live("> ", "", 0);
        let mut shapes = vec![(l.clone(), "┌")];
        l.menu = block(&["/help"]);
        shapes.push((l.clone(), "/help"));
        l.dock = block(&["● working"]);
        shapes.push((l.clone(), "● working"));
        for (l, pinned) in shapes {
            screen.set_live(l);
            screen.follow();
            let (shown, gap) = above(&mut screen, pinned);
            assert!(gap, "{cols}x{rows} {pinned}: {shown:?}");
            assert_eq!(shown.last().unwrap(), "line 49", "{cols}x{rows} {pinned}");
            screen.frame().unwrap();
            assert_eq!(screen.hit(shown.len() as u16 - 1), Hit::Transcript);
            assert_eq!(screen.hit(shown.len() as u16), Hit::Other);
            screen.wheel(false);
            let (shown, gap) = above(&mut screen, pinned);
            assert!(gap, "{cols}x{rows} {pinned}: {shown:?}");
            assert_eq!(shown.last().unwrap(), "line 46", "{cols}x{rows} {pinned}");
        }
    }
}

#[test]
fn a_blank_line_at_the_end_does_not_widen_the_gap() {
    let mut out = Vec::new();
    let mut screen = rich(&mut out, 30, 12);
    screen.set_live(live("> ", "", 0));
    screen.print(numbered(50));
    screen.print(lines(&["", ""]));
    let (shown, gap) = above(&mut screen, "┌");
    assert!(gap);
    assert_eq!(shown.last().unwrap(), "line 49");
    screen.scroll(-2);
    assert!(
        screen_text(&mut screen)[9].contains("↓ 2 more"),
        "the blank lines are not counted"
    );
    screen.scroll(2);
    assert!(screen.following());
    let mut l = live("> ", "", 0);
    l.tail = lines(&["reply", ""]);
    screen.set_live(l);
    let (shown, gap) = above(&mut screen, "┌");
    assert!(gap);
    assert_eq!(shown[shown.len() - 4..], ["line 49", "", "", "reply"]);
}

#[test]
fn a_terminal_too_short_for_borders_has_no_gap() {
    let mut out = Vec::new();
    let mut screen = rich(&mut out, 30, 7);
    let mut l = live("> ", "", 0);
    l.status = Some(Line::new("model", Tone::Dim));
    screen.set_live(l);
    screen.print(numbered(50));
    let shown = screen_text(&mut screen);
    assert_eq!(shown[4], "line 49");
    assert!(shown[5].starts_with("ada :"), "{shown:?}");
}

#[test]
fn decoration_that_opens_the_transcript_is_not_printed_on_exit() {
    let mut out = Vec::new();
    let mut screen = rich(&mut out, 30, 12);
    screen.print_opening(lines(&["ART", ""]));
    screen.print(lines(&["header"]));
    assert_eq!(screen_text(&mut screen)[..3], ["ART", "", "header"]);
    screen.finish().unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(!text.contains("ART") && !text.contains("earlier"), "{text}");
    assert!(text.contains("header"), "{text}");
}

#[test]
fn a_dialog_keeps_its_selected_option_and_a_menu_its_selection_when_rows_are_short() {
    let mut out = Vec::new();
    let mut screen = rich(&mut out, 30, 9);
    let mut l = live("> ", "", 0);
    let options: Vec<String> = (0..8).map(|i| format!("option {i}")).collect();
    let options: Vec<&str> = options.iter().map(String::as_str).collect();
    l.dock = block(&options);
    l.dock.focus = Some(6);
    l.dock.keep = Some(0);
    l.status = Some(Line::new("model", Tone::Dim));
    screen.set_live(l);
    let shown = screen_text(&mut screen);
    assert!(shown.contains(&"option 6".to_string()), "{shown:?}");
    assert!(shown.contains(&"option 0".to_string()), "{shown:?}");
    assert_eq!(shown[8], "model");
    let mut l = live("> ", "/", 1);
    let items: Vec<String> = (0..10).map(|i| format!("item {i}")).collect();
    let mut items: Vec<&str> = items.iter().map(String::as_str).collect();
    items.push("footer");
    l.menu = block(&items);
    l.menu.focus = Some(7);
    l.menu.keep = Some(10);
    screen.set_live(l);
    let shown = screen_text(&mut screen);
    let at = shown.iter().position(|r| r == "item 7").unwrap();
    assert!(shown.contains(&"footer".to_string()), "{shown:?}");
    screen.frame().unwrap();
    assert_eq!(screen.hit(at as u16), Hit::Menu(7));
    assert_eq!(screen.hit(8), Hit::Other);
}

#[test]
fn marks_count_controls_and_wide_characters_never_overflow() {
    let controlled = input_box(&live("> ", "a\r\rb", 3), 20, 3, false);
    assert_eq!(texts(&controlled.rows), ["ada : ab"]);
    assert_eq!(controlled.cursor_col, 7);
    let tabbed = input_box(&live("> ", "a\tb", 2), 20, 3, false);
    assert_eq!(texts(&tabbed.rows), ["ada : a    b"]);
    assert_eq!(tabbed.cursor_col, 11);
    assert_eq!(input_row("> ", "a\tb", 20), "> a    b");
    let rows = wrap(&Line::new("日本", Tone::Plain), 1);
    assert!(rows.iter().all(|row| row_width(row) <= 1));
    let wide = input_box(&live("> ", "日本語", 3), 12, 3, true);
    assert!(wide.rows.iter().all(|row| row_width(row) == 12));
}
