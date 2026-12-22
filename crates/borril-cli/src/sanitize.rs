use crate::graphemes::{clusters, columns, width};

/// Removes terminal control sequences from text the model, a tool or the host wrote.
///
/// Escape sequences, C0 and C1 control characters and bidirectional overrides are dropped,
/// so untrusted text cannot move the cursor, change colours, retitle the window or reorder
/// what the user reads. Newlines are kept, and a tab becomes four spaces.
pub fn clean(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\n' => out.push('\n'),
            '\t' => out.push_str("    "),
            '\u{1b}' => skip_escape(&mut chars),
            '\u{9b}' => skip_csi(&mut chars),
            '\u{9d}' | '\u{90}' | '\u{98}' | '\u{9e}' | '\u{9f}' => skip_string(&mut chars),
            c if c.is_control() || is_bidi(c) => {}
            c => out.push(c),
        }
    }
    out
}

/// Shows every character of text a person is asked to approve, with nothing dropped.
///
/// Newlines are kept and a tab becomes four spaces. Escape and other C0 controls are drawn
/// as their control pictures, such as `␛`, and C1 controls and bidirectional overrides as
/// their code points, such as `<U+202E>`, so text after them stays on screen and the reader
/// sees that something unusual is there.
pub fn visible(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\n' => out.push('\n'),
            '\t' => out.push_str("    "),
            '\u{7f}' => out.push('␡'),
            c if (c as u32) < 0x20 => {
                out.push(char::from_u32(0x2400 + c as u32).unwrap_or('�'));
            }
            c if c.is_control() || is_bidi(c) => {
                out.push_str(&format!("<U+{:04X}>", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

/// Shows one line of text a person is asked to approve, like [`visible`], with each newline
/// drawn as `␤`.
pub fn visible_line(text: &str) -> String {
    visible(text).replace('\n', "␤")
}

/// Characters that may appear in the text of a message, tool output or a terminal label.
pub(crate) fn printable(text: &str) -> impl Iterator<Item = char> + '_ {
    text.chars().filter(|&c| !c.is_control() && !is_bidi(c))
}

fn is_bidi(c: char) -> bool {
    matches!(
        c,
        '\u{061c}'
            | '\u{200e}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'
            | '\u{2066}'..='\u{2069}'
            | '\u{feff}'
    )
}

/// Cleans text that must fit on one line: newlines become spaces.
pub fn clean_line(text: &str) -> String {
    clean(text).replace('\n', " ")
}

/// Shortens `text` to at most `max` characters, marking the cut with `…`.
pub fn truncate(text: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max - 1).collect();
    out.push('…');
    out
}

/// Shortens `text` to fit in at most `cols` terminal columns, marking the cut with `…`.
///
/// Wide characters such as CJK ideographs and emoji count as the columns they occupy, so
/// the result never wraps on its own, and a character keeps its marks and joiners.
pub fn truncate_width(text: &str, cols: usize) -> String {
    if cols == 0 {
        return String::new();
    }
    if width(text) <= cols {
        return text.to_string();
    }
    let mut room = cols - 1;
    let mut out = String::new();
    for cluster in clusters(text) {
        let Some(left) = room.checked_sub(columns(cluster)) else {
            break;
        };
        room = left;
        out.push_str(cluster);
    }
    out.push('…');
    out
}

type Chars<'a> = std::iter::Peekable<std::str::Chars<'a>>;

fn skip_escape(chars: &mut Chars<'_>) {
    match chars.next() {
        Some('[') => skip_csi(chars),
        Some(']' | 'P' | 'X' | '^' | '_') => skip_string(chars),
        Some(c) if (' '..='/').contains(&c) => {
            while let Some(&n) = chars.peek() {
                chars.next();
                if !(' '..='/').contains(&n) {
                    break;
                }
            }
        }
        _ => {}
    }
}

fn skip_csi(chars: &mut Chars<'_>) {
    while let Some(&c) = chars.peek() {
        if ('@'..='~').contains(&c) {
            chars.next();
            break;
        }
        if !(' '..='?').contains(&c) {
            break;
        }
        chars.next();
    }
}

const MAX_STRING_SEQUENCE: usize = 4096;

fn skip_string(chars: &mut Chars<'_>) {
    let mut probe = chars.clone();
    for _ in 0..MAX_STRING_SEQUENCE {
        match probe.next() {
            None | Some('\n') => return,
            Some('\u{7}' | '\u{9c}') => {
                *chars = probe;
                return;
            }
            Some('\u{1b}') => {
                if probe.peek() == Some(&'\\') {
                    probe.next();
                }
                *chars = probe;
                return;
            }
            Some(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_escapes_controls_and_overrides() {
        assert_eq!(clean("a\u{1b}[31mred\u{1b}[0m b"), "ared b");
        assert_eq!(clean("x\u{1b}]0;title\u{7}y"), "xy");
        assert_eq!(
            clean("x\u{1b}]8;;http://e\u{1b}\\link\u{1b}]8;;\u{1b}\\y"),
            "xlinky"
        );
        assert_eq!(clean("a\rb\u{8}c\u{0}d"), "abcd");
        assert_eq!(clean("a\u{9b}2Jb"), "ab");
        assert_eq!(clean("left\u{202e}thgir"), "leftthgir");
        assert_eq!(
            clean("ace\u{061c}mark \u{200e}lrm \u{2066}iso \u{2060}wj \u{feff}bom"),
            "acemark lrm iso wj bom"
        );
        assert_eq!(clean("one\ntwo\tthree"), "one\ntwo    three");
        assert_eq!(clean("\u{1b}(Bok"), "ok");
    }

    #[test]
    fn joiners_and_zero_width_spaces_are_kept() {
        let persian = "می\u{200c}خواهم";
        assert_eq!(clean(persian), persian);
        let family = "👨\u{200d}👩\u{200d}👧";
        assert_eq!(clean(family), family);
        assert_eq!(clean("a\u{200b}b"), "a\u{200b}b");
        assert_eq!(printable(family).collect::<String>(), family);
        assert_eq!(clean("a\u{200f}b\u{202e}c\u{2066}d"), "abcd");
    }

    #[test]
    fn an_unterminated_sequence_drops_only_its_introducer() {
        assert_eq!(
            clean("s = \"\u{1b}]\"; os.system(\"touch HIDDEN_PAYLOAD\")\nnext"),
            "s = \"\"; os.system(\"touch HIDDEN_PAYLOAD\")\nnext"
        );
        assert_eq!(clean("a\u{1b}Pdata\nb\u{7}c"), "adata\nbc");
        assert_eq!(
            clean("echo ok \u{9d}; touch HIDDEN_PAYLOAD\"\n}"),
            "echo ok ; touch HIDDEN_PAYLOAD\"\n}"
        );
        assert_eq!(clean("a\u{9b}2\nJb"), "a\nJb");
        assert_eq!(clean("x\u{9d}title\u{9c}y"), "xy");
    }

    #[test]
    fn visible_text_drops_nothing() {
        assert_eq!(
            visible("s = \"\u{1b}]\"; touch HIDDEN_PAYLOAD\n\tok"),
            "s = \"␛]\"; touch HIDDEN_PAYLOAD\n    ok"
        );
        assert_eq!(
            visible("echo \u{9d}; touch HIDDEN_PAYLOAD\u{9c}"),
            "echo <U+009D>; touch HIDDEN_PAYLOAD<U+009C>"
        );
        assert_eq!(visible("a\rb\u{7f}\u{0}"), "a␍b␡␀");
        assert_eq!(visible("left\u{202e}thgir"), "left<U+202E>thgir");
        assert_eq!(visible_line("one\ntwo"), "one␤two");
    }

    #[test]
    fn truncates_by_characters() {
        assert_eq!(truncate("héllo", 10), "héllo");
        assert_eq!(truncate("héllo world", 5), "héll…");
        assert_eq!(truncate("héllo", 0), "");
    }

    #[test]
    fn truncates_by_display_width_for_wide_characters() {
        assert_eq!(truncate_width("hello", 10), "hello");
        assert_eq!(truncate_width("hello", 5), "hello");
        assert_eq!(truncate_width("hello world", 6), "hello…");
        assert_eq!(truncate_width("日本語テスト", 7), "日本語…");
        assert_eq!(truncate_width("日本語", 5), "日本…");
        assert_eq!(truncate_width("a日本", 4), "a日…");
        assert_eq!(truncate_width("anything", 0), "");
        assert_eq!(truncate_width("日本語", 1), "…");
        assert_eq!(truncate_width("e\u{301}e\u{301}e\u{301}", 2), "e\u{301}…");
        let family = "👨\u{200d}👩\u{200d}👧";
        assert_eq!(
            truncate_width(&family.repeat(3), 5),
            format!("{}…", family.repeat(2))
        );
    }
}
