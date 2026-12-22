//! Unified diffs drawn with coloured gutters and line numbers.

use crate::highlight::{CodeState, Highlighter};
use crate::sanitize::clean_line;
use crate::screen::{Line, Span};
use crate::theme::{Back, Hue, Style};
use std::path::Path;

fn is_metadata(line: &str) -> bool {
    const PREFIXES: [&str; 11] = [
        "diff ",
        "index ",
        "new file mode",
        "deleted file mode",
        "old mode",
        "new mode",
        "similarity index",
        "rename from",
        "rename to",
        "copy from",
        "copy to",
    ];
    PREFIXES.iter().any(|prefix| line.starts_with(prefix))
}

const MUTED: Style = Style::hue(Hue::Muted).dim();

/// A line of a diff: its number, its sign and its text.
pub(crate) type Row<'a> = (Option<u64>, char, &'a str);

/// One version of the file within a hunk: the number of its next line, and how many of its
/// lines the hunk still has.
#[derive(Clone, Copy)]
struct Side {
    next: u64,
    left: u64,
}

impl Side {
    fn parse(range: &str) -> Option<Self> {
        let (start, count) = range.split_once(',').unwrap_or((range, "1"));
        Some(Self {
            next: start.parse().ok()?,
            left: count.parse().ok()?,
        })
    }

    fn advance(&mut self) {
        self.next = self.next.saturating_add(1);
        self.left = self.left.saturating_sub(1);
    }
}

/// A hunk being read. A combined diff, of a merge, has an old version for each parent.
struct Hunk {
    old: Vec<Side>,
    new: Side,
}

impl Hunk {
    fn parse(line: &str) -> Option<Self> {
        let (ats, body) = line.split_at(line.len() - line.trim_start_matches('@').len());
        if ats.len() < 2 {
            return None;
        }
        let mut old = Vec::new();
        let mut new = None;
        for range in body[..body.find(ats)?].split_whitespace() {
            match range.strip_prefix('-') {
                Some(range) => old.push(Side::parse(range)?),
                None => new = Some(Side::parse(range.strip_prefix('+')?)?),
            }
        }
        let known = old.len() == 1 || ats.len() > 2 && !old.is_empty();
        known.then_some(Self { old, new: new? })
    }

    fn is_over(&self) -> bool {
        self.old
            .iter()
            .chain([&self.new])
            .all(|side| side.left == 0)
    }

    /// Reads the next line, which has a mark for each parent: a line of the result is new to
    /// the parents marked `+`, and one that is gone was in the parents marked `-`.
    fn row<'a>(&mut self, raw: &'a str) -> Row<'a> {
        let (marks, text) = split_marks(raw, self.old.len());
        let sign = sign_of(marks);
        let had = if sign == '-' { '-' } else { ' ' };
        let old = self.old.iter_mut().zip(marks.chars());
        let old: Vec<&mut Side> = old
            .filter_map(|(side, mark)| (mark == had).then_some(side))
            .collect();
        let number = if sign == '-' {
            old[0].next
        } else {
            self.new.next
        };
        old.into_iter().for_each(Side::advance);
        if sign != '-' {
            self.new.advance();
        }
        (Some(number), sign, text)
    }
}

/// Splits a line into its marks, one for each parent, and its text. A line without them is
/// text that did not change.
fn split_marks(raw: &str, parents: usize) -> (&str, &str) {
    let is_mark = |c: char| matches!(c, '+' | '-' | ' ');
    [parents, 1]
        .into_iter()
        .filter_map(|count| raw.split_at_checked(count))
        .find(|(marks, _)| marks.chars().all(is_mark))
        .unwrap_or((" ", raw))
}

fn sign_of(marks: &str) -> char {
    ['-', '+']
        .into_iter()
        .find(|sign| marks.contains(*sign))
        .unwrap_or(' ')
}

fn is_git_diff_start(line: &str) -> bool {
    line.starts_with("diff --git ")
        || line.starts_with("diff --cc ")
        || line.starts_with("diff --combined ")
}

fn git_header_path(line: &str, prefix: &str, side: &str) -> bool {
    let Some(path) = line.strip_prefix(prefix) else {
        return false;
    };
    let path = path.split('\t').next().unwrap_or(path).trim_end();
    path == "/dev/null" || path.starts_with(side)
}

/// Whether `lines` begin with the `---` and `+++` lines that name a file, rather than with a
/// removed and an added line that look like them.
fn is_file_header(lines: &[&str], in_header: bool) -> bool {
    let [old, new, rest @ ..] = lines else {
        return false;
    };
    let named = git_header_path(old, "--- ", "a/") && git_header_path(new, "+++ ", "b/");
    let followed = || rest.first().is_some_and(|line| Hunk::parse(line).is_some());
    old.starts_with("--- ") && new.starts_with("+++ ") && (in_header || named || followed())
}

/// Reads the lines of a unified diff, without its headers, for [`render_rows`].
pub(crate) fn parsed(diff: &str) -> Vec<Row<'_>> {
    let lines: Vec<&str> = diff.lines().collect();
    let mut rows = Vec::new();
    let mut hunk: Option<Hunk> = None;
    let mut in_header = false;
    let mut at = 0;
    while let Some(raw) = lines.get(at) {
        let rest = &lines[at..];
        at += 1;
        if raw.starts_with("\\ ") {
            continue;
        }
        let next = Hunk::parse(raw);
        if next.is_some() || hunk.as_ref().is_none_or(Hunk::is_over) {
            if is_git_diff_start(raw) {
                in_header = true;
                continue;
            }
            if in_header && is_metadata(raw) {
                continue;
            }
            if is_file_header(rest, in_header) {
                in_header = true;
                at += 1;
                continue;
            }
            in_header = false;
            if next.is_some() {
                if hunk.is_some() {
                    rows.push((None, '⋮', ""));
                }
                hunk = next;
                continue;
            }
        }
        rows.push(match &mut hunk {
            Some(hunk) => hunk.row(raw),
            None => {
                let (marks, text) = split_marks(raw, 1);
                (None, sign_of(marks), text)
            }
        });
    }
    rows
}

/// Counts the added and removed lines of a unified diff.
pub fn stats(diff: &str) -> (usize, usize) {
    let rows = parsed(diff);
    let count = |sign| rows.iter().filter(|row| row.1 == sign).count();
    (count('+'), count('-'))
}

/// Highlights the code of a diff, reading the old and the new version of the file each on its
/// own, so a string opened in a removed line does not run on into the added ones.
pub struct DiffCode<'a> {
    highlighter: &'a Highlighter,
    fresh: CodeState,
    old: CodeState,
    new: CodeState,
}

impl<'a> DiffCode<'a> {
    /// Highlights by the name of the file at `path`, or not at all, as `None`, when there is no
    /// highlighter or no grammar for it.
    pub fn new(highlighter: Option<&'a Highlighter>, path: &str) -> Option<Self> {
        let highlighter = highlighter?;
        let path = Path::new(path);
        let language = path.extension().or_else(|| path.file_name())?;
        let fresh = highlighter.start(language.to_str()?)?;
        Some(Self {
            highlighter,
            old: fresh.clone(),
            new: fresh.clone(),
            fresh,
        })
    }

    fn line(&mut self, sign: char, text: &str) -> Vec<Span> {
        match sign {
            '-' => self.highlighter.line(&mut self.old, text),
            '+' => self.highlighter.line(&mut self.new, text),
            '⋮' => {
                self.old = self.fresh.clone();
                self.new = self.fresh.clone();
                Vec::new()
            }
            _ => {
                self.highlighter.line(&mut self.old, text);
                self.highlighter.line(&mut self.new, text)
            }
        }
    }
}

/// Draws a unified diff, at most `max` lines of it with a note of how many more there are.
///
/// Added and removed lines have an added or removed background that fills the row, stronger
/// behind the number and the `+` or `-` marker so colour is never the only sign, and, when the diff has hunk headers, the
/// line number in the new file, or in the old one for a removal.
pub fn render(diff: &str, max: usize) -> Vec<Line> {
    render_rows(parsed(diff), None, max, "")
}

/// Draws diff lines given as their number, sign and text, like [`render`], with nothing
/// parsed out of the text, and highlights them with `code`. A `hint` follows the note of how
/// many more there are.
pub fn render_rows<T: AsRef<str>>(
    rows: Vec<(Option<u64>, char, T)>,
    mut code: Option<DiffCode<'_>>,
    max: usize,
    hint: &str,
) -> Vec<Line> {
    let width = rows
        .iter()
        .filter_map(|r| r.0)
        .max()
        .map_or(0, |n| n.to_string().len());
    let total = rows.len();
    let mut lines: Vec<Line> = rows
        .into_iter()
        .take(max)
        .map(|(number, sign, text)| {
            let (gutter, back) = match sign {
                '+' => (Style::default().on(Back::AddedGutter), Back::Added),
                '-' => (Style::default().on(Back::RemovedGutter), Back::Removed),
                _ => (MUTED, Back::None),
            };
            let mut spans = Vec::new();
            if width > 0 {
                let n = number.map_or(String::new(), |n| n.to_string());
                spans.push(Span::new(format!("{n:>width$} "), gutter));
            }
            spans.push(Span::new(format!("{sign} "), gutter.bold()));
            let text = clean_line(text.as_ref());
            let mut text = match &mut code {
                Some(code) => code.line(sign, &text),
                None => vec![Span::new(text, Style::default())],
            };
            if text.is_empty() {
                text.push(Span::new("", Style::default()));
            }
            for span in &mut text {
                span.style.back = back;
            }
            spans.extend(text);
            Line::styled(spans)
        })
        .collect();
    if total > max {
        lines.push(more_lines(total - max, hint));
    }
    lines
}

/// The note that stands for `count` lines that are not shown.
pub(crate) fn more_lines(count: usize, hint: &str) -> Line {
    let noun = if count == 1 { "line" } else { "lines" };
    Line::in_style(format!("… {count} more {noun}{hint}"), MUTED)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(lines: &[Line]) -> Vec<String> {
        lines.iter().map(|l| l.text.clone()).collect()
    }

    const DIFF: &str = "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -8,3 +8,4 @@ fn x\n fn a() {}\n-fn b() {}\n+fn b() -> u8 { 1 }\n+fn c() {}\n fn d() {}\n@@ -98,2 +99,2 @@\n-old\n+new\n";

    #[test]
    fn gutters_and_line_numbers_follow_the_hunks() {
        assert_eq!(
            texts(&render(DIFF, 50)),
            [
                " 8   fn a() {}",
                " 9 - fn b() {}",
                " 9 + fn b() -> u8 { 1 }",
                "10 + fn c() {}",
                "11   fn d() {}",
                "   ⋮ ",
                "98 - old",
                "99 + new",
            ]
        );
        let lines = render(DIFF, 50);
        for (row, gutter, text) in [
            (1, Back::RemovedGutter, Back::Removed),
            (2, Back::AddedGutter, Back::Added),
        ] {
            assert!(
                lines[row].spans[..2]
                    .iter()
                    .all(|span| span.style.back == gutter)
            );
            assert_eq!(lines[row].spans[2].style, Style::default().on(text));
        }
        assert_eq!(lines[0].spans[2].style, Style::default());
        assert_eq!(lines[0].spans[0].style.back, Back::None);
        assert_eq!(stats(DIFF), (3, 2));
    }

    #[test]
    fn code_is_highlighted_by_the_file_name_and_each_version_is_read_alone() {
        let highlighter = Highlighter::new();
        let code = |path| DiffCode::new(Some(&highlighter), path);
        assert!(code("notes.no-such-language").is_none());
        assert!(DiffCode::new(None, "a.py").is_none());
        let diff = "@@ -1,3 +1,3 @@\n import os\n-x = \"\"\"open\n+def f(): pass\n y = 1\n@@ -9 +9 @@\n+def g(): pass\n";
        let lines = render_rows(parsed(diff), code("src/a.py"), 20, "");
        assert_eq!(texts(&lines), texts(&render(diff, 20)));
        let hue = |line: usize, text: &str| {
            let span = lines[line].spans.iter().find(|s| s.text.contains(text));
            span.unwrap().style
        };
        assert_eq!(hue(1, "open"), Style::hue(Hue::String).on(Back::Removed));
        assert_eq!(hue(2, "def"), Style::hue(Hue::Keyword).on(Back::Added));
        assert_eq!(hue(3, "1"), Style::hue(Hue::Number));
        assert_eq!(hue(5, "def"), Style::hue(Hue::Keyword).on(Back::Added));
    }

    #[test]
    fn long_diffs_are_cut_with_a_count_and_bare_diffs_have_no_numbers() {
        let lines = texts(&render(DIFF, 3));
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[3], "… 5 more lines");
        assert_eq!(
            texts(&render("-old\n+new\u{1b}[2J\n", 10)),
            ["- old", "+ new"]
        );
        let rows = vec![
            (Some(1), ' ', "a"),
            (Some(2), '-', "--- a/x"),
            (Some(2), '+', "+++ b/x"),
            (None, '⋮', ""),
            (Some(9), '+', "c"),
        ];
        assert_eq!(
            texts(&render_rows(rows, None, 10, "")),
            ["1   a", "2 - --- a/x", "2 + +++ b/x", "  ⋮ ", "9 + c"]
        );
    }

    #[test]
    fn header_like_content_after_a_hunk_is_rendered_and_counted() {
        let diff = "@@ -1,2 +1,2 @@\n--- comment\n+++ value\n";
        assert_eq!(stats(diff), (1, 1));
        assert_eq!(texts(&render(diff, 10)), ["1 - -- comment", "1 + ++ value"]);
    }

    #[test]
    fn hunkless_git_file_headers_and_metadata_are_not_content() {
        let headers = "--- a/x\n+++ b/x\n";
        assert_eq!(stats(headers), (0, 0));
        assert!(render(headers, 10).is_empty());
        let dev_null = "--- /dev/null\n+++ b/x\n";
        assert_eq!(stats(dev_null), (0, 0));
        assert!(render(dev_null, 10).is_empty());
        let metadata = "diff --git a/x b/x\nindex 123..456 100644\nold mode 100644\nnew mode 100755\n--- a/x\n+++ b/x\n";
        assert_eq!(stats(metadata), (0, 0));
        assert!(render(metadata, 10).is_empty());
        let fragment = "--- a/x\n+++ b/x\n-old\n+new\n";
        assert_eq!(stats(fragment), (1, 1));
        assert_eq!(texts(&render(fragment, 10)), ["- old", "+ new"]);
    }

    #[test]
    fn bare_header_like_lines_are_content_when_there_is_no_git_context() {
        let diff = "--- comment\n+++ value\n";
        assert_eq!(stats(diff), (1, 1));
        assert_eq!(texts(&render(diff, 10)), ["- -- comment", "+ ++ value"]);

        let after_hunk = "@@ -1 +1 @@\n-old\n+new\n--- comment\n+++ value\n";
        assert_eq!(stats(after_hunk), (2, 2));
        assert_eq!(
            texts(&render(after_hunk, 10)),
            ["1 - old", "1 + new", "2 - -- comment", "2 + ++ value"]
        );

        let metadata_like = "index 9\nnext line\n";
        assert_eq!(stats(metadata_like), (0, 0));
        assert_eq!(
            texts(&render(metadata_like, 10)),
            ["  index 9", "  next line"]
        );
    }

    #[test]
    fn truncation_note_uses_singular_for_one_line() {
        assert_eq!(
            texts(&render("+one\n+two\n", 1)),
            ["+ one", "… 1 more line"]
        );
        assert_eq!(texts(&render("+one\n+two\n", 0)), ["… 2 more lines"]);
    }

    #[test]
    fn git_metadata_is_ignored_only_before_the_first_hunk() {
        let diff = "diff --git a/x b/x\nindex 123..456 100644\nnew file mode 100644\ndeleted file mode 100644\nold mode 100644\nnew mode 100755\nsimilarity index 90%\nrename from a\nrename to b\ncopy from c\ncopy to d\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-old\n+new\nindex 9\n";
        assert_eq!(stats(diff), (1, 1));
        assert_eq!(
            texts(&render(diff, 20)),
            ["1 - old", "1 + new", "2   index 9"]
        );
    }

    #[test]
    fn malformed_hunk_headers_do_not_panic() {
        let diff = "@@ -notanumber +1 @@\n@@ -1 + @@\n@@ -18446744073709551615 +18446744073709551615 @@\n+overflow\n";
        assert_eq!(stats(diff), (1, 0));
        let rendered = texts(&render(diff, 20));
        assert!(rendered.iter().any(|line| line.contains("overflow")));
        assert!(
            rendered
                .iter()
                .any(|line| line.contains("@@ -notanumber +1 @@"))
        );
    }

    #[test]
    fn multiple_files_keep_metadata_out_of_the_content_and_stats() {
        let diff = "diff --git a/one.rs b/one.rs\nindex 111..222 100644\n--- a/one.rs\n+++ b/one.rs\n@@ -1 +1 @@\n-old\n+new\ndiff --git a/two.rs b/two.rs\nindex 333..444 100644\n--- a/two.rs\n+++ b/two.rs\n@@ -1,2 +1,2 @@\n keep\n-gone\n+here\n";
        assert_eq!(stats(diff), (2, 2));
        let rendered = texts(&render(diff, 20));
        assert_eq!(
            rendered,
            [
                "1 - old", "1 + new", "  ⋮ ", "1   keep", "2 - gone", "2 + here"
            ]
        );
    }

    #[test]
    fn hostile_control_characters_are_cleaned_from_content() {
        let diff = "--- a\n+++ b\n@@ -1 +1 @@\n-evil\u{1b}[2J\u{202e}\u{7}\u{9b}2J\u{0}\n+safe\tvalue\u{1b}]0;title\u{7}\n";
        assert_eq!(stats(diff), (1, 1));
        let rendered = texts(&render(diff, 10));
        assert_eq!(rendered, ["1 - evil", "1 + safe    value"]);
        assert!(
            !rendered
                .iter()
                .any(|line| line.chars().any(|c| c.is_control()))
        );
    }

    #[test]
    fn a_combined_hunk_lasts_until_every_parent_is_read() {
        let diff = "diff --cc x\n@@@ -4,2 -7,2 +4,1 @@@\n- one\n -two\n--- a/y\n+++ b/y\n";
        assert_eq!(
            texts(&render(diff, 20)),
            ["4 - one", "7 - two", "5 - - a/y", "4 + + b/y"]
        );
        let merged = "@@@ -4,2 -7,1 +4,2 @@@\n +mine\n- theirs\n++both\n";
        assert_eq!(
            texts(&render(merged, 20)),
            ["4 + mine", "5 - theirs", "5 + both"]
        );
    }

    #[test]
    fn combined_diff_hunks_prefixes_and_stats_are_understood() {
        let diff = "diff --cc src/lib.rs\nindex 111,222..333\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@@ -1,2 -1,2 +1,3 @@@\n  fn a() {}\n- old one\n -old two\n++new line\n@@@ -10,1 -10,1 +11,1 @@@\n  context\n";
        assert_eq!(stats(diff), (1, 2));
        let rendered = texts(&render(diff, 20));
        assert!(
            rendered.iter().any(|line| line.ends_with("- old one")),
            "{rendered:?}"
        );
        assert!(
            rendered.iter().any(|line| line.ends_with("- old two")),
            "{rendered:?}"
        );
        assert!(
            rendered.iter().any(|line| line.ends_with("+ new line")),
            "{rendered:?}"
        );
        assert!(
            rendered.iter().any(|line| line.ends_with("  context")),
            "{rendered:?}"
        );
        assert!(!rendered.iter().any(|line| line.contains("@@@")));
    }
}
