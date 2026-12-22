use super::*;
use crate::cli::WORDMARK;
use crate::terminfo::{Charset, Terminfo};

fn opened(output: Output, (cols, rows): (usize, usize), charset: Charset) -> String {
    let (mut ui, writer) = test_ui(output, rows);
    ui.screen.resize(cols, rows);
    ui.opts.capabilities.charset = charset;
    ui.show_wordmark();
    ui.refresh();
    ui.screen.frame().unwrap();
    writer.text()
}

fn has_wordmark(text: &str) -> bool {
    WORDMARK.lines().all(|row| text.contains(row))
}

#[test]
fn the_wordmark_opens_the_transcript_where_the_terminal_can_show_it() {
    let columns = WORDMARK.lines().map(crate::graphemes::width).max().unwrap();
    for (size, shown) in [
        ((80, 24), true),
        ((columns + 1, 24), true),
        ((columns, 24), false),
        ((80, 14), true),
        ((80, 13), false),
        ((80, 6), false),
    ] {
        let text = opened(Output::Full, size, Charset::Unicode);
        assert_eq!(has_wordmark(&text), shown, "{size:?}");
        assert_eq!(text.contains('█'), shown, "{size:?}");
    }
    let line_drawing = Terminfo {
        colors: Some(8),
        smacs: Some(b"\x1b(0".to_vec()),
        rmacs: Some(b"\x1b(B".to_vec()),
        acsc: Some(b"jjkkllmmqqxx".to_vec()),
        enacs: None,
    };
    let acs = Charset::detect(false, Some(&line_drawing));
    assert!(matches!(acs, Charset::Acs(_)));
    for charset in [acs, Charset::Ascii] {
        assert!(!has_wordmark(&opened(Output::Full, (80, 24), charset)));
    }
    assert!(!has_wordmark(&opened(
        Output::Plain,
        (80, 24),
        Charset::Unicode
    )));
}

#[tokio::test]
async fn the_header_follows_the_wordmark_and_the_exit_print_starts_at_the_header() {
    let runtime = chat_runtime().await;
    let (mut ui, writer) = test_ui(Output::Full, 24);
    ui.show_wordmark();
    ui.on_ready(ready(&runtime, true)).await;
    ui.refresh();
    ui.screen.frame().unwrap();
    let text = writer.text();
    let last = WORDMARK.lines().last().unwrap();
    let after = &text[text.find(last).unwrap()..];
    assert!(after.contains("\u{1b}[7;1H● "), "{after:?}");
    writer.0.lock().unwrap().clear();
    ui.screen.finish().unwrap();
    let text = writer.text();
    assert!(!text.contains('█'), "{text:?}");
    assert!(text.contains("● "), "{text:?}");
    assert!(text.contains("New conversation"), "{text:?}");
}

#[tokio::test]
async fn clearing_does_not_repeat_the_wordmark() {
    let runtime = chat_runtime().await;
    let (mut ui, writer) = test_ui(Output::Full, 24);
    ui.show_wordmark();
    ui.on_ready(ready(&runtime, true)).await;
    ui.refresh();
    ui.screen.frame().unwrap();
    ui.screen.clear().unwrap();
    ui.reload_after_clear().await;
    writer.0.lock().unwrap().clear();
    ui.refresh();
    ui.screen.invalidate();
    ui.screen.frame().unwrap();
    assert!(!writer.text().contains('█'));
}
