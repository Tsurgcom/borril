//! Unified diffs drawn with coloured gutters and line numbers.

use crate::sanitize::clean_line;
use crate::screen::{Line, Span};
use crate::theme::{Hue, Style};

/// Counts the added and removed lines of a unified diff.
pub fn stats(diff: &str) -> (usize, usize) {
    let mut added = 0;
    let mut removed = 0;
    for line in diff.lines() {
        if line.starts_with("+++") || line.starts_with("---") {
            continue;
        }
        if line.starts_with('+') {
            added += 1;
        } else if line.starts_with('-') {
            removed += 1;
        }
    }
    (added, removed)
}

fn hunk_start(line: &str) -> Option<(u64, u64)> {
    let body = line.strip_prefix("@@ -")?;
    let (old, rest) = body.split_once(" +")?;
    let new = rest.split_whitespace().next()?;
    let first = |s: &str| s.split(',').next()?.parse().ok();
    Some((first(old)?, first(new)?))
}

/// Draws a unified diff, at most `max` lines of it with a note of how many more there are.
///
/// Added and removed lines get a `+` or `-` gutter in their colour and, when the diff has
/// hunk headers, the line number in the new file, or in the old one for a removal.
pub fn render(diff: &str, max: usize) -> Vec<Line> {
    let mut rows: Vec<(Option<u64>, char, String)> = Vec::new();
    let mut numbers: Option<(u64, u64)> = None;
    let mut first_hunk = true;
    for raw in diff.lines() {
        if raw.starts_with("+++ ")
            || raw.starts_with("--- ")
            || raw.starts_with("diff ")
            || raw.starts_with("index ")
            || raw.starts_with("\\ ")
        {
            continue;
        }
        if let Some(start) = hunk_start(raw) {
            if !first_hunk {
                rows.push((None, '⋮', String::new()));
            }
            first_hunk = false;
            numbers = Some(start);
            continue;
        }
        let (sign, text) = match raw.chars().next() {
            Some(c @ ('+' | '-' | ' ')) => (c, &raw[1..]),
            _ => (' ', raw),
        };
        let number = numbers.map(|(old, new)| if sign == '-' { old } else { new });
        if let Some((old, new)) = &mut numbers {
            match sign {
                '+' => *new += 1,
                '-' => *old += 1,
                _ => {
                    *old += 1;
                    *new += 1;
                }
            }
        }
        rows.push((number, sign, clean_line(text)));
    }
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
            let hue = match sign {
                '+' => Hue::Added,
                '-' => Hue::Removed,
                _ => Hue::Muted,
            };
            let mut spans = Vec::new();
            if width > 0 {
                let n = number.map_or(String::new(), |n| n.to_string());
                spans.push(Span::new(
                    format!("{n:>width$} "),
                    Style::hue(Hue::Muted).dim(),
                ));
            }
            spans.push(Span::new(format!("{sign} "), Style::hue(hue).bold()));
            let style = if sign == ' ' || sign == '⋮' {
                Style::default()
            } else {
                Style::hue(hue)
            };
            spans.push(Span::new(text, style));
            Line::styled(spans)
        })
        .collect();
    if total > max {
        lines.push(Line::styled(vec![Span::new(
            format!("… {} more lines", total - max),
            Style::hue(Hue::Muted).dim(),
        )]));
    }
    lines
}

/// A unified diff of replacing `old` with `new`, without file headers.
pub fn unified(old: &str, new: &str) -> String {
    similar::TextDiff::from_lines(old, new)
        .unified_diff()
        .context_radius(3)
        .to_string()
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
        assert_eq!(lines[1].spans[2].style.hue, Hue::Removed);
        assert_eq!(lines[2].spans[2].style.hue, Hue::Added);
        assert_eq!(stats(DIFF), (3, 2));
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
        let made = unified("a\nb\nc\n", "a\nB\nc\n");
        assert_eq!(
            texts(&render(&made, 10)),
            ["1   a", "2 - b", "2 + B", "3   c"]
        );
    }
}
