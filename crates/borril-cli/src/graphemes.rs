//! Characters as a reader sees them, and the terminal columns they take.
//!
//! Everything that wraps, cuts, selects or moves through text goes by these, so a letter keeps
//! its accents and a joined emoji is never split or measured two ways.

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const JOINER: char = '\u{200d}';

fn is_regional(c: char) -> bool {
    ('\u{1f1e6}'..='\u{1f1ff}').contains(&c)
}

fn is_skin_tone(c: char) -> bool {
    ('\u{1f3fb}'..='\u{1f3ff}').contains(&c)
}

fn first_len(text: &str) -> usize {
    let mut chars = text.char_indices();
    let Some((_, first)) = chars.next() else {
        return 0;
    };
    let mut previous = first;
    let mut half_flag = is_regional(first);
    for (at, c) in chars {
        let joined = (half_flag && is_regional(c))
            || c.width() == Some(0) && !previous.is_control()
            || previous == JOINER && !c.is_alphanumeric()
            || is_skin_tone(c);
        if !joined {
            return at;
        }
        half_flag = false;
        previous = c;
    }
    text.len()
}

/// The characters of a text, from [`clusters`].
#[derive(Clone, Debug)]
pub struct Clusters<'a> {
    rest: &'a str,
}

impl<'a> Iterator for Clusters<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<&'a str> {
        let bytes = self.rest.as_bytes();
        let len = match bytes {
            [] => return None,
            [first, second, ..] if first.is_ascii() && second.is_ascii() => 1,
            _ => first_len(self.rest),
        };
        let (cluster, rest) = self.rest.split_at(len);
        self.rest = rest;
        Some(cluster)
    }
}

/// Splits text into characters as a reader sees them: each keeps the combining marks,
/// joiners, modifiers and flag halves that belong to it.
pub fn clusters(text: &str) -> Clusters<'_> {
    Clusters { rest: text }
}

/// How many terminal columns one of the [`clusters`] takes; a control character takes none.
pub fn columns(cluster: &str) -> usize {
    match cluster.as_bytes() {
        [byte] => usize::from(!byte.is_ascii_control()),
        _ if cluster.starts_with(char::is_control) => 0,
        _ => cluster.width(),
    }
}

/// How many terminal columns `text` takes on one row.
pub fn width(text: &str) -> usize {
    clusters(text).map(columns).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_character_keeps_its_marks_joiners_modifiers_and_flag_halves() {
        for whole in [
            "e\u{301}",
            "👨\u{200d}👩\u{200d}👧",
            "🏃\u{200d}♀\u{fe0f}",
            "👍\u{1f3fd}",
            "❤\u{fe0f}",
            "🇳🇴",
        ] {
            let text = format!("a{whole}{whole}b");
            assert_eq!(
                clusters(&text).collect::<Vec<_>>(),
                ["a", whole, whole, "b"],
                "{whole:?}"
            );
        }
        assert_eq!(clusters("a\u{200d}b").count(), 2);
        assert_eq!(clusters("\n\u{301}").count(), 2);
        assert_eq!(clusters("").next(), None);
    }

    #[test]
    fn widths_are_terminal_columns() {
        assert_eq!(width("plain"), 5);
        assert_eq!(width("日本"), 4);
        assert_eq!(width("cafe\u{301}"), 4);
        assert_eq!(width("👨\u{200d}👩\u{200d}👧"), 2);
        assert_eq!(width("❤\u{fe0f}"), 2);
        assert_eq!(width("🇳🇴"), 2);
        assert_eq!(width("a\u{7}\u{9b}b"), 2);
    }
}
