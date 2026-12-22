use super::input_box::input_box;
use super::plain::plain_row;
use super::wrap::{row_width, wrap, wrap_marked};
use super::*;
use crate::terminfo::{Charset, Terminfo};
use crate::theme::{Back, Hue, Style};

fn live(prompt: &str, input: &str, cursor: usize) -> Live {
    Live {
        prompt: prompt.into(),
        name: "ada".into(),
        input: input.into(),
        cursor,
        ..Live::default()
    }
}

fn texts(rows: &[Row]) -> Vec<String> {
    rows.iter()
        .map(|r| r.iter().map(|s| s.text.as_str()).collect::<String>())
        .collect()
}

fn rich(out: &mut Vec<u8>, cols: usize, rows: usize) -> Screen<&mut Vec<u8>> {
    Screen::new(
        out,
        cols,
        rows,
        Output::Rich { color: true },
        Theme::default(),
    )
}

fn screen_text(screen: &mut Screen<&mut Vec<u8>>) -> Vec<String> {
    let (rows, _) = screen.compose();
    texts(&rows)
        .into_iter()
        .map(|r| r.trim_end().to_string())
        .collect()
}

fn numbered(n: usize) -> Vec<Line> {
    (0..n)
        .map(|i| Line::new(format!("line {i}"), Tone::Plain))
        .collect()
}

#[test]
fn the_box_takes_the_width_less_one_with_joints_on_the_colon() {
    let mut l = live("> ", "", 0);
    l.placeholder = Some("Send a message to coach".into());
    let laid = input_box(&l, 39, 5, true, None);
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
    let typed = input_box(&live("> ", "hi", 2), 39, 5, true, None);
    let text = typed.rows[1].iter().find(|s| s.text == "hi").unwrap();
    assert_eq!(text.style, Style::default());
}

#[test]
fn multi_line_drafts_grow_align_under_the_text_and_scroll_to_the_cursor() {
    let laid = input_box(&live("> ", "one\ntwo", 7), 20, 5, true, None);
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
    let laid = input_box(&live("> ", &tall, tall.chars().count()), 20, 3, true, None);
    assert_eq!(laid.rows.len(), 5);
    assert_eq!(texts(&laid.rows)[3], "│       end        │");
    assert_eq!(laid.cursor_row, 3);
    let laid = input_box(&live("> ", &tall, 0), 20, 3, true, None);
    assert_eq!(texts(&laid.rows)[1], "│ ada : x          │");
    assert_eq!((laid.cursor_row, laid.cursor_col), (1, 8));
    let wrapped = input_box(&live("> ", &"y".repeat(20), 20), 20, 5, true, None);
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
fn narrow_and_short_terminals_degrade_cleanly() {
    let mut l = live("> ", "hello", 5);
    l.name = "abcdefghijklmnopqrstuvwx".into();
    let laid = input_box(&l, 30, 3, true, None);
    assert!(
        texts(&laid.rows)[1].contains('…'),
        "{:?}",
        texts(&laid.rows)
    );
    for row in &laid.rows {
        assert_eq!(row_width(row), 30);
    }
    let tiny = input_box(&l, 12, 3, true, None);
    assert_eq!(texts(&tiny.rows)[1], "│ hello    │");
    assert_eq!(tiny.cursor_col, 7);
    let flat = input_box(&live("> ", "hi", 2), 20, 1, false, None);
    assert_eq!(texts(&flat.rows), ["ada : hi"]);
    assert_eq!((flat.cursor_row, flat.cursor_col), (0, 8));
    let sliver = input_box(&live("> ", "hi", 2), 3, 1, true, None);
    assert!(sliver.rows.iter().all(|r| row_width(r) <= 3));
    for (cols, rows) in [(80, 24), (40, 10), (20, 6), (10, 3), (4, 2), (1, 1)] {
        let mut out = Vec::new();
        let mut screen = rich(&mut out, cols, rows);
        screen.print(&numbered(50));
        let mut l = live("> ", "a long draft that wraps", 23);
        l.status = Some(Line::new("model", Tone::Dim));
        l.menu = vec![
            Line::new("/help", Tone::Plain),
            Line::new("footer", Tone::Dim),
        ];
        l.menu_selected = Some(0);
        screen.set_live(l);
        let (drawn, cursor) = screen.compose();
        assert_eq!(drawn.len(), rows, "{cols}x{rows}");
        assert!(
            drawn.iter().all(|r| row_width(r) < cols.max(2)),
            "{cols}x{rows}"
        );
        assert!(cursor.0 < rows && cursor.1 < cols.max(1), "{cols}x{rows}");
    }
}

#[test]
fn the_box_and_status_stay_pinned_while_the_transcript_scrolls() {
    let mut out = Vec::new();
    let mut screen = rich(&mut out, 30, 10);
    let mut l = live("> ", "draft", 5);
    l.status = Some(Line::new("model", Tone::Dim));
    screen.set_live(l);
    screen.print(&numbered(40));
    let shown = screen_text(&mut screen);
    assert_eq!(shown[5], "line 39");
    assert_eq!(shown[7], "│ ada : draft               │");
    assert_eq!(shown[9], "model");
    screen.page(false);
    let shown = screen_text(&mut screen);
    assert!(!screen.following());
    assert_eq!(shown[0], "line 29");
    assert!(shown[6].contains("↓ 5 more"), "{shown:?}");
    assert_eq!(shown[7], "│ ada : draft               │");
    screen.print(&numbered(3));
    let shown = screen_text(&mut screen);
    assert_eq!(shown[0], "line 29", "new output must not move the view");
    assert!(shown[6].contains("↓ 8 more"), "{shown:?}");
    screen.wheel(true);
    screen.wheel(true);
    screen.wheel(true);
    let shown = screen_text(&mut screen);
    assert!(screen.following());
    assert_eq!(shown[5], "line 2");
    assert!(!shown[6].contains("more"));
    screen.scroll_to_top();
    assert_eq!(screen_text(&mut screen)[0], "line 0");
    screen.follow();
    assert_eq!(screen_text(&mut screen)[5], "line 2");
}

#[test]
fn the_tail_scrolls_with_the_transcript_and_the_dock_stays_above_the_box() {
    let mut out = Vec::new();
    let mut screen = rich(&mut out, 30, 10);
    screen.print(&numbered(2));
    let mut l = live("> ", "", 0);
    l.tail = vec![Line::new("streaming", Tone::Plain)];
    l.dock = vec![Line::new("● working", Tone::Plain)];
    screen.set_live(l);
    let shown = screen_text(&mut screen);
    assert_eq!(shown[..3], ["line 0", "line 1", "streaming"]);
    assert_eq!(shown[6], "● working");
    assert!(shown[7].starts_with('┌'));
}

#[test]
fn a_dialog_keeps_its_selected_option_and_a_menu_its_selection_when_rows_are_short() {
    let mut out = Vec::new();
    let mut screen = rich(&mut out, 30, 9);
    let mut l = live("> ", "", 0);
    l.dock = (0..8)
        .map(|i| Line::new(format!("option {i}"), Tone::Plain))
        .collect();
    l.dock_keep = vec![6, 0];
    l.status = Some(Line::new("model", Tone::Dim));
    screen.set_live(l);
    let shown = screen_text(&mut screen);
    assert!(shown.contains(&"option 6".to_string()), "{shown:?}");
    assert!(shown.contains(&"option 0".to_string()), "{shown:?}");
    assert_eq!(shown[8], "model");
    let mut l = live("> ", "/", 1);
    l.menu = (0..10)
        .map(|i| Line::new(format!("item {i}"), Tone::Plain))
        .collect();
    l.menu.push(Line::new("footer", Tone::Dim));
    l.menu_selected = Some(7);
    screen.set_live(l);
    let shown = screen_text(&mut screen);
    let at = shown.iter().position(|r| r == "item 7").unwrap();
    assert!(shown.contains(&"footer".to_string()), "{shown:?}");
    screen.drawn = vec![Row::new(); 9];
    assert_eq!(screen.hit(at as u16), Hit::Menu(7));
    assert_eq!(screen.hit(8), Hit::Other);
}

#[test]
fn resizing_rewraps_once_and_keeps_the_line_at_the_top() {
    let mut out = Vec::new();
    let mut screen = rich(&mut out, 40, 10);
    screen.set_live(live("> ", "", 0));
    let long: Vec<Line> = (0..200)
        .map(|i| Line::new(format!("{i:03} {}", "w".repeat(30)), Tone::Plain))
        .collect();
    screen.print(&long);
    screen.compose();
    screen.scroll(-50);
    let before = screen_text(&mut screen)[0].clone();
    screen.resize(20, 10);
    screen.frame().unwrap();
    let after = screen_text(&mut screen);
    assert_eq!(after[0][..3], before[..3], "{after:?}");
    assert_eq!(screen.end, 400);
    assert!(screen.cache.len() <= 20);
}

#[test]
fn many_lines_are_cheap_and_the_oldest_are_dropped_past_the_limit() {
    let mut out = Vec::new();
    let mut screen = rich(&mut out, 40, 10);
    screen.set_live(live("> ", "", 0));
    screen.print(&numbered(HISTORY_LINES + 10));
    assert_eq!(screen.history.len(), HISTORY_LINES + 10 - HISTORY_DROP);
    assert_eq!(screen.base, HISTORY_DROP);
    let shown = screen_text(&mut screen);
    assert_eq!(shown[6], format!("line {}", HISTORY_LINES + 9));
    assert!(screen.cache.len() <= 10);
    screen.scroll_to_top();
    assert_eq!(screen_text(&mut screen)[0], format!("line {HISTORY_DROP}"));
}

#[test]
fn diff_rows_fill_their_background_and_write_it() {
    let line = Line::styled(vec![
        Span::new("+ ", Style::hue(Hue::Added).bold().on(Back::Added)),
        Span::new("let x = 1;", Style::default().on(Back::Added)),
    ]);
    let rows = wrap(&line, 20);
    assert_eq!(row_width(&rows[0]), 20);
    assert_eq!(
        rows[0].last().unwrap().style,
        Style::default().on(Back::Added)
    );
    let mut out = Vec::new();
    {
        let mut screen = rich(&mut out, 21, 10);
        screen.set_capabilities(Capabilities {
            light: Some(false),
            ..Capabilities::default()
        });
        screen.print(std::slice::from_ref(&line));
        screen.set_live(live("> ", "", 0));
        screen.frame().unwrap();
    }
    let text = String::from_utf8_lossy(&out).into_owned();
    assert!(text.contains("\u{1b}[48;5;22m"), "{text:?}");
    let mut out = Vec::new();
    {
        let mut screen = rich(&mut out, 21, 10);
        screen.set_capabilities(Capabilities {
            colors_256: false,
            ..Capabilities::default()
        });
        screen.print(&[line]);
        screen.set_live(live("> ", "", 0));
        screen.frame().unwrap();
    }
    let text = String::from_utf8_lossy(&out).into_owned();
    assert!(text.contains("\u{1b}[48;5;2m+ "), "{text:?}");
    assert!(!text.contains("\u{1b}[38;5;10m"), "{text:?}");
}

#[test]
fn acs_terminals_get_line_drawing_through_smacs_and_rmacs() {
    let info = Terminfo {
        colors: Some(8),
        smacs: Some(b"\x1b(0".to_vec()),
        rmacs: Some(b"\x1b(B".to_vec()),
        acsc: Some(b"jjkkllmmqqxxwwvv~~".to_vec()),
        enacs: Some(b"\x1b)0".to_vec()),
    };
    let mut out = Vec::new();
    {
        let mut screen = rich(&mut out, 21, 10);
        screen.set_capabilities(Capabilities {
            charset: Charset::detect(false, Some(&info)),
            colors_256: false,
            light: None,
        });
        screen.set_live(live("> ", "", 0));
        screen.frame().unwrap();
    }
    let text = String::from_utf8_lossy(&out).into_owned();
    assert!(text.contains("\u{1b}[?1049h\u{1b})0"), "{text:?}");
    assert!(text.contains("\u{1b}(0lqqqqqw"), "{text:?}");
    assert!(text.contains("\u{1b}(0x\u{1b}(B"), "{text:?}");
    assert!(!text.contains('┌') && !text.contains('─'), "{text:?}");
    let mut out = Vec::new();
    {
        let mut screen = rich(&mut out, 21, 10);
        screen.set_capabilities(Capabilities {
            charset: Charset::Ascii,
            colors_256: false,
            light: None,
        });
        screen.set_live(live("> ", "", 0));
        screen.frame().unwrap();
    }
    let text = String::from_utf8_lossy(&out).into_owned();
    assert!(text.contains("+-----+"), "{text:?}");
    assert!(text.contains('|'), "{text:?}");
}

#[test]
fn only_changed_rows_are_rewritten_inside_one_synchronized_update() {
    let mut out = Vec::new();
    {
        let mut screen = rich(&mut out, 30, 10);
        let mut l = live("> ", "", 0);
        l.tail = vec![
            Line::new("first", Tone::Plain),
            Line::new("second", Tone::Plain),
        ];
        screen.set_live(l.clone());
        screen.frame().unwrap();
        l.tail[1] = Line::new("second!", Tone::Plain);
        screen.set_live(l.clone());
        screen.frame().unwrap();
        screen.frame().unwrap();
    }
    let text = String::from_utf8(out).unwrap();
    assert_eq!(text.matches(BEGIN_SYNC).count(), 2, "{text:?}");
    assert_eq!(text.matches(ENTER_ALTERNATE).count(), 1);
    let second = text.split(END_SYNC).nth(1).unwrap();
    assert!(
        !second.contains("first") && second.contains("second!"),
        "{second:?}"
    );
    assert!(!second.contains('┌'), "{second:?}");
}

#[test]
fn dragging_selects_text_that_is_copied_with_osc_52() {
    let mut out = Vec::new();
    {
        let mut screen = rich(&mut out, 12, 10);
        screen.set_live(live("> ", "", 0));
        screen.print(&[
            Line::new("hello world again", Tone::Plain),
            Line::new("next", Tone::Plain),
        ]);
        screen.frame().unwrap();
        screen.select_start(6, 0);
        screen.select_extend(3, 2);
        let (rows, _) = screen.compose();
        assert!(rows[0].iter().any(|s| s.style.inverse && s.text == "world"));
        let text = screen.selected_text().unwrap();
        assert_eq!(text, "world again\nnext");
        screen.copy(&text).unwrap();
        screen.select_start(1, 0);
        assert_eq!(screen.selected_text(), None);
    }
    let text = String::from_utf8(out).unwrap();
    assert!(
        text.ends_with("\u{1b}]52;c;d29ybGQgYWdhaW4KbmV4dA==\u{7}"),
        "{text:?}"
    );
}

#[test]
fn finishing_leaves_the_alternate_screen_then_prints_the_transcript() {
    let mut out = Vec::new();
    let state = crate::terminal::ScreenState::new();
    {
        let mut screen = rich(&mut out, 30, 10);
        screen.set_state(state.clone());
        screen.set_title(crate::terminal::title_sequence("one", None));
        screen.print(&[Line::new("kept", Tone::Plain)]);
        screen.set_live(live("> ", "draft", 5));
        screen.frame().unwrap();
        assert!(state.is_title_set() && state.is_alternate());
        screen.finish().unwrap();
    }
    assert!(!state.is_title_set() && !state.is_alternate());
    let text = String::from_utf8(out).unwrap();
    let leave = text.rfind(LEAVE_ALTERNATE).unwrap();
    let title = text.rfind(crate::terminal::title_reset_sequence()).unwrap();
    let kept = text.rfind("kept\r\n").unwrap();
    assert!(leave < title && title < kept, "{text:?}");
    assert!(!text[leave..].contains("draft"), "{text:?}");
}

#[test]
fn suspending_leaves_the_alternate_screen_and_the_next_frame_redraws() {
    let mut out = Vec::new();
    {
        let mut screen = rich(&mut out, 30, 10);
        screen.set_live(live("> ", "", 0));
        screen.frame().unwrap();
        screen.suspend().unwrap();
        screen.frame().unwrap();
    }
    let text = String::from_utf8(out).unwrap();
    assert_eq!(text.matches(ENTER_ALTERNATE).count(), 2);
    assert_eq!(text.matches(LEAVE_ALTERNATE).count(), 1);
    assert_eq!(text.matches('┌').count(), 2);
}

#[test]
fn clearing_starts_an_empty_view_that_can_scroll_back() {
    let mut out = Vec::new();
    let mut screen = rich(&mut out, 30, 10);
    screen.set_live(live("> ", "", 0));
    screen.print(&numbered(3));
    screen.clear().unwrap();
    assert!(screen_text(&mut screen)[0].is_empty());
    screen.print(&[Line::new("after", Tone::Plain)]);
    assert_eq!(screen_text(&mut screen)[0], "after");
    screen.scroll(-3);
    assert_eq!(screen_text(&mut screen)[0], "line 0");
}

#[test]
fn control_characters_never_reach_the_terminal() {
    let mut out = Vec::new();
    {
        let mut screen = rich(&mut out, 40, 10);
        screen.print(&[Line::new("a\u{1b}]0;x\u{7}b", Tone::Plain)]);
        screen.frame().unwrap();
    }
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("a]0;xb"), "{text:?}");
    assert!(!text.contains("\u{1b}]0"), "{text:?}");
}

#[test]
fn marks_count_controls_and_wide_characters_never_overflow() {
    let controlled = input_box(&live("> ", "a\r\rb", 3), 20, 3, false, None);
    assert_eq!(texts(&controlled.rows), ["ada : ab"]);
    assert_eq!(controlled.cursor_col, 7);
    let tabbed = input_box(&live("> ", "a\tb", 2), 20, 3, false, None);
    assert_eq!(texts(&tabbed.rows), ["ada : a    b"]);
    assert_eq!(tabbed.cursor_col, 11);
    assert_eq!(plain_row("> ", "a\tb", 20), "> a    b");
    let (rows, at) = wrap_marked(&[Span::new("日本", Style::default())], 1, Some(0));
    assert!(rows.iter().all(|row| row_width(row) <= 1));
    assert_eq!(at, (0, 0));
    let wide = input_box(&live("> ", "日本語", 3), 12, 3, true, None);
    assert!(wide.rows.iter().all(|row| row_width(row) == 12));
}

#[test]
fn plain_output_has_no_escapes() {
    let mut out = Vec::new();
    {
        let mut screen = Screen::new(&mut out, 40, 20, Output::Plain, Theme::default());
        screen.set_live(live("> ", "hi", 2));
        screen.print(&[Line::styled(vec![Span::new(
            "bold",
            Style::default().bold(),
        )])]);
        screen.frame().unwrap();
        assert_eq!(screen.hit(0), Hit::Other);
        screen.set_live(live("> ", "h", 1));
        screen.frame().unwrap();
        screen.finish().unwrap();
    }
    let text = String::from_utf8(out).unwrap();
    assert!(!text.contains('\u{1b}'), "{text:?}");
    assert!(text.starts_with("bold\r\n> hi"), "{text:?}");
}

#[test]
fn plain_output_ignores_the_placeholder() {
    let mut out = Vec::new();
    {
        let mut screen = Screen::new(&mut out, 40, 20, Output::Plain, Theme::default());
        let mut l = live("> ", "hi", 2);
        l.placeholder = Some("type".into());
        screen.set_live(l);
        screen.frame().unwrap();
        screen.finish().unwrap();
    }
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("> hi"), "{text:?}");
    assert!(!text.contains("type"), "{text:?}");
}

#[test]
fn plain_clear_replaces_the_input_once() {
    let mut out = Vec::new();
    {
        let mut screen = Screen::new(&mut out, 20, 20, Output::Plain, Theme::default());
        screen.set_live(live("> ", "hi", 2));
        screen.frame().unwrap();
        screen.clear().unwrap();
    }
    let text = String::from_utf8(out).unwrap();
    assert_eq!(text, "> hi\r    \r> hi");
}

#[test]
fn plain_input_stays_on_one_row_and_erase_clears_it_without_wrapping() {
    let mut out = Vec::new();
    {
        let mut screen = Screen::new(&mut out, 5, 20, Output::Plain, Theme::default());
        screen.set_live(live("> ", "abcdefgh", 9));
        screen.frame().unwrap();
        screen.set_live(live("> ", "a", 2));
        screen.frame().unwrap();
    }
    let text = String::from_utf8(out).unwrap();
    assert_eq!(text, "…efgh\r     \r> a");
}

#[test]
fn plain_resize_redraws_the_visible_row_and_never_erases_wrapped_rows() {
    let mut out = Vec::new();
    {
        let mut screen = Screen::new(&mut out, 20, 20, Output::Plain, Theme::default());
        screen.set_live(live("> ", "abcdefgh", 9));
        screen.frame().unwrap();
        screen.resize(5, 20);
        screen.frame().unwrap();
        screen.resize(20, 20);
        screen.frame().unwrap();
    }
    let text = String::from_utf8(out).unwrap();
    assert_eq!(text, "> abcdefgh\r\n…efgh\r     \r> abcdefgh");
}
