use super::*;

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
        screen.print([line.clone()]);
        screen.set_live(live("> ", "", 0));
        screen.frame().unwrap();
    }
    let text = String::from_utf8_lossy(&out).into_owned();
    assert!(text.contains("\u{1b}[48;5;22m"), "{text:?}");
    let mut out = Vec::new();
    {
        let mut screen = rich(&mut out, 21, 10);
        screen.set_capabilities(Capabilities {
            colors: Colors::Rgb,
            ..Capabilities::default()
        });
        screen.print([line.clone()]);
        screen.set_live(live("> ", "", 0));
        screen.frame().unwrap();
    }
    let text = String::from_utf8_lossy(&out).into_owned();
    assert!(
        text.contains("\u{1b}[48;2;6;58;18m\u{1b}[38;5;253mlet x"),
        "{text:?}"
    );
    let mut out = Vec::new();
    {
        let mut screen = rich(&mut out, 21, 10);
        screen.set_capabilities(Capabilities {
            colors: Colors::Basic,
            ..Capabilities::default()
        });
        screen.print([line]);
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
            colors: Colors::Basic,
            light: None,
        });
        screen.set_live(live("> ", "", 0));
        screen.frame().unwrap();
    }
    let text = String::from_utf8_lossy(&out).into_owned();
    let entered = format!("{ENTER_FULL_SCREEN}\u{1b})0");
    assert!(text.contains(&entered), "{text:?}");
    assert!(text.contains("\u{1b}(0lqqqqqw"), "{text:?}");
    assert!(text.contains("\u{1b}(0x\u{1b}(B"), "{text:?}");
    assert!(!text.contains('┌') && !text.contains('─'), "{text:?}");
    let mut out = Vec::new();
    {
        let mut screen = rich(&mut out, 21, 10);
        screen.set_capabilities(Capabilities {
            charset: Charset::Ascii,
            colors: Colors::Basic,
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
        l.tail = lines(&["first", "second"]);
        screen.set_live(l.clone());
        screen.frame().unwrap();
        l.tail[1] = Line::new("second!", Tone::Plain);
        screen.set_live(l.clone());
        screen.frame().unwrap();
        screen.frame().unwrap();
    }
    let text = String::from_utf8(out).unwrap();
    assert_eq!(text.matches(BEGIN_SYNC).count(), 2, "{text:?}");
    assert_eq!(text.matches(ENTER_FULL_SCREEN).count(), 1);
    let second = text.split(END_SYNC).nth(1).unwrap();
    assert!(
        !second.contains("first") && second.contains("second!"),
        "{second:?}"
    );
    assert!(!second.contains('┌'), "{second:?}");
    assert!(
        second.find("\u{1b}[?25l") < second.find("second!"),
        "the cursor is hidden while rows are drawn: {second:?}"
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
        screen.print(lines(&["kept"]));
        let mut l = live("> ", "draft", 5);
        l.tail = lines(&["unfinished"]);
        screen.set_live(l);
        screen.frame().unwrap();
        assert!(state.is_title_set() && state.is_alternate());
        screen.finish().unwrap();
    }
    assert!(!state.is_title_set() && !state.is_alternate());
    let text = String::from_utf8(out).unwrap();
    let leave = text.rfind(LEAVE_FULL_SCREEN).unwrap();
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
    assert_eq!(text.matches(ENTER_FULL_SCREEN).count(), 2);
    assert_eq!(text.matches(LEAVE_FULL_SCREEN).count(), 1);
    assert_eq!(text.matches('┌').count(), 2);
}

#[test]
fn the_title_returns_after_another_program_used_the_terminal() {
    let mut out = Vec::new();
    let state = crate::terminal::ScreenState::new();
    {
        let mut screen = rich(&mut out, 30, 10);
        screen.set_state(state.clone());
        screen.set_title(crate::terminal::title_sequence("coach", None));
        screen.set_live(live("> ", "", 0));
        screen.frame().unwrap();
        screen.suspend().unwrap();
        state.set_title(false);
        screen.frame().unwrap();
        screen.set_title(crate::terminal::title_sequence("coach", None));
        screen.frame().unwrap();
    }
    let text = String::from_utf8(out).unwrap();
    assert_eq!(text.matches("\u{1b}]2;coach\u{7}").count(), 2, "{text:?}");
}

#[test]
fn control_characters_never_reach_the_terminal() {
    let mut out = Vec::new();
    {
        let mut screen = rich(&mut out, 40, 10);
        screen.print(lines(&["a\u{1b}]0;x\u{7}b"]));
        screen.frame().unwrap();
    }
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("a]0;xb"), "{text:?}");
    assert!(!text.contains("\u{1b}]0"), "{text:?}");
}

#[test]
fn plain_output_has_no_escapes() {
    let mut out = Vec::new();
    {
        let mut screen = plain(&mut out, 40);
        screen.set_live(live("> ", "hi", 2));
        screen.print([Line::styled(vec![Span::new(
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
        let mut screen = plain(&mut out, 40);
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
        let mut screen = plain(&mut out, 20);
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
        let mut screen = plain(&mut out, 5);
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
        let mut screen = plain(&mut out, 20);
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
