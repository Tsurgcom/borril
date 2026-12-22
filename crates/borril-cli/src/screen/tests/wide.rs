use super::*;

const FAMILY: &str = "👨\u{200d}👩\u{200d}👧";
const HEART: &str = "❤\u{fe0f}";
const FLAG: &str = "🇳🇴";

#[test]
fn a_character_of_several_code_points_is_never_split_between_rows() {
    for cluster in [FAMILY, HEART, FLAG, "👍\u{1f3fd}", "e\u{301}"] {
        for lead in 0..6 {
            let text = format!("{}{cluster}{cluster}end", "x".repeat(lead));
            for line in [
                Line::new(text.clone(), Tone::Plain),
                Line::new(text, Tone::Plain).prose(2),
            ] {
                let rows = texts(&wrap(&line, 5));
                let whole: usize = rows.iter().map(|r| r.matches(cluster).count()).sum();
                assert_eq!(whole, 2, "{cluster:?} after {lead}: {rows:?}");
            }
        }
    }
}

#[test]
fn rows_and_the_box_measure_joined_characters_the_same_way() {
    for cluster in [FAMILY, HEART, FLAG, "👍\u{1f3fd}", "日"] {
        let text = cluster.repeat(9);
        for row in wrap(&Line::new(text.clone(), Tone::Plain), 7) {
            assert!(row_width(&row) <= 7, "{cluster:?}");
        }
        let end = text.chars().count();
        let laid = input_box(&live("> ", &text, end), 40, 5, true);
        for row in &laid.rows {
            assert_eq!(row_width(row), 40, "{cluster:?}");
        }
        assert_eq!(laid.cursor_col, 8 + 18, "{cluster:?}");
    }
}

#[test]
fn prose_breaks_between_words_and_code_anywhere() {
    let text = "the quick brown fox jumps over";
    assert_eq!(
        texts(&wrap(&Line::new(text, Tone::Plain).prose(0), 12)),
        ["the quick", "brown fox", "jumps over"]
    );
    assert_eq!(
        texts(&wrap(&Line::new(text, Tone::Plain), 12)),
        ["the quick br", "own fox jump", "s over"]
    );
    let item = Line::new("• the quick brown", Tone::Plain).prose(2);
    assert_eq!(texts(&wrap(&item, 11)), ["• the quick", "  brown"]);
    let long = Line::new("see https://a.example/long/path ok", Tone::Plain).prose(0);
    assert_eq!(
        texts(&wrap(&long, 12)),
        ["see", "https://a.ex", "ample/long/p", "ath ok"]
    );
    let mixed = Line::new("a 日本語日本語 b", Tone::Plain).prose(0);
    assert_eq!(texts(&wrap(&mixed, 7)), ["a 日本", "語日本", "語 b"]);
}

#[test]
fn text_wrapped_between_words_is_selected_exactly() {
    let mut out = Vec::new();
    let mut screen = rich(&mut out, 12, 12);
    screen.set_live(live("> ", "", 0));
    screen.print([Line::new("• the quick  brown fox", Tone::Plain).prose(2)]);
    screen.frame().unwrap();
    assert_eq!(
        screen_text(&mut screen)[..3],
        ["• the quick", "  brown fox", ""]
    );
    screen.select_start(6, 0, false);
    screen.select_extend(6, 1);
    assert_eq!(screen.selected_text().as_deref(), Some("quick  brown"));
}
