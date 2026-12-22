//! What a drag over the transcript selects.
//!
//! Both ends are places in the text and not cells of the terminal, so a selection holds while
//! output streams, the view scrolls or the terminal is resized.

use super::line::{Row, push_text};
use crate::graphemes::{clusters, columns};
use std::ops::Range;

/// A place in the transcript: a line, numbered from the start of the session, and a byte in
/// its text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Place {
    pub line: usize,
    pub byte: usize,
}

/// A piece of one line, such as the character under the pointer or a word.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Piece {
    pub line: usize,
    pub bytes: Range<usize>,
}

impl Piece {
    pub fn start(&self) -> Place {
        Place {
            line: self.line,
            byte: self.bytes.start,
        }
    }

    fn end(&self) -> Place {
        Place {
            line: self.line,
            byte: self.bytes.end,
        }
    }
}

/// A selection being dragged: everything from the piece it began on to the one it reached.
#[derive(Clone, Debug)]
pub(super) struct Drag {
    /// The piece the drag began on.
    pub anchor: Piece,
    /// The piece it reached.
    pub head: Piece,
    /// Whether anything is selected yet; a click alone selects nothing.
    pub selects: bool,
    /// The pointer's column and row in the view.
    pub pointer: (usize, usize),
    /// Whether the view follows new output again when the drag ends.
    pub follows: bool,
}

impl Drag {
    /// The first and last place of the selected text, or `None` when nothing is selected.
    pub fn selected(&self) -> Option<(Place, Place)> {
        self.selects.then(|| {
            (
                self.anchor.start().min(self.head.start()),
                self.anchor.end().max(self.head.end()),
            )
        })
    }
}

/// The bytes of `text`, line number `line`, that a selection covers.
///
/// A line that is still changing may have become shorter since the drag passed it.
pub(super) fn covered((from, to): (Place, Place), line: usize, text: &str) -> Option<Range<usize>> {
    if line < from.line || line > to.line {
        return None;
    }
    let start = if line == from.line { from.byte } else { 0 };
    let end = if line == to.line { to.byte } else { text.len() };
    Some(text.floor_char_boundary(start)..text.floor_char_boundary(end))
}

/// The word around byte `at` of `text`, or `None` when no word is there.
///
/// Paths, addresses and names with punctuation inside count as one word; the punctuation that
/// ends a sentence does not.
pub(super) fn word_at(text: &str, at: usize) -> Option<Range<usize>> {
    let in_word = |c: char| c.is_alphanumeric() || "_-./~:@%+#=&?\u{200d}".contains(c);
    let is_word = |cluster: &str| cluster.chars().next().is_some_and(in_word);
    let mut word: Option<Range<usize>> = None;
    let mut start = 0;
    for cluster in clusters(text) {
        let end = start + cluster.len();
        if is_word(cluster) {
            word = Some(word.map_or(start, |word| word.start)..end);
        } else if start > at {
            break;
        } else {
            word = None;
        }
        start = end;
    }
    let word = word?;
    let kept = text[word.clone()].trim_end_matches(['.', ':', '?']).len();
    let word = word.start..word.start + kept;
    word.contains(&at).then_some(word)
}

/// Swaps foreground and background of the characters drawn in `cells`.
pub(super) fn invert(row: &Row, cells: Range<usize>) -> Row {
    let mut out = Row::new();
    let mut col = 0;
    for span in row {
        for cluster in clusters(&span.text) {
            let style = if cells.contains(&col) {
                span.style.inverse()
            } else {
                span.style
            };
            push_text(&mut out, cluster, style);
            col += columns(cluster);
        }
    }
    out
}
