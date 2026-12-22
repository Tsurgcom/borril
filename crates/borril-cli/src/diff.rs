//! Unified diffs drawn with coloured gutters and line numbers.

use crate::sanitize::clean_line;
use crate::screen::{Line, Span};
use crate::theme::{Back, Hue, Style};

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

struct Hunk {
    old_starts: Vec<u64>,
    old_counts: Vec<u64>,
    new_start: u64,
    new_count: u64,
}

fn parse_range(text: &str) -> Option<(u64, u64)> {
    let mut parts = text.trim().split(',');
    let start = parts.next()?.trim().parse::<u64>().ok()?;
    let count = match parts.next() {
        Some(raw) => raw.trim().parse::<u64>().ok()?,
        None => 1,
    };
    Some((start, count))
}

fn hunk_start(line: &str) -> Option<Hunk> {
    let ats = line.chars().take_while(|c| *c == '@').count();
    if ats < 2 {
        return None;
    }
    let opening: String = std::iter::repeat_n('@', ats).collect();
    let body = line.get(ats..)?;
    let end = body.find(&opening)?;
    let ranges = &body[..end];
    let mut old_starts = Vec::new();
    let mut old_counts = Vec::new();
    let mut new_start = None;
    let mut new_count = None;
    for token in ranges.split_whitespace() {
        if let Some(rest) = token.strip_prefix('-') {
            let (start, count) = parse_range(rest)?;
            old_starts.push(start);
            old_counts.push(count);
        } else {
            let rest = token.strip_prefix('+')?;
            let (start, count) = parse_range(rest)?;
            new_start = Some(start);
            new_count = Some(count);
        }
    }
    if old_counts.is_empty() || new_start.is_none() || new_count.is_none() {
        return None;
    }
    if ats == 2 && old_counts.len() != 1 {
        return None;
    }
    Some(Hunk {
        old_starts,
        old_counts,
        new_start: new_start?,
        new_count: new_count?,
    })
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

fn parsed(diff: &str) -> Vec<(Option<u64>, char, &str)> {
    let lines: Vec<&str> = diff.lines().collect();
    let mut rows = Vec::new();
    let mut old_numbers: Vec<u64> = Vec::new();
    let mut new_number = 0u64;
    let mut remaining_old: Vec<u64> = Vec::new();
    let mut remaining_new = 0u64;
    let mut in_hunk = false;
    let mut had_hunk = false;
    let mut in_git_header = false;
    let mut i = 0;
    while i < lines.len() {
        let raw = lines[i];
        let hunk = hunk_start(raw);
        if in_hunk
            && ((remaining_new == 0 && remaining_old.iter().all(|count| *count == 0))
                || hunk.is_some())
        {
            in_hunk = false;
        }
        if !in_hunk {
            if is_git_diff_start(raw) {
                in_git_header = true;
                i += 1;
                continue;
            }
            if in_git_header && (is_metadata(raw) || raw.starts_with("\\ ")) {
                i += 1;
                continue;
            }
            if raw.starts_with("--- ") && i + 1 < lines.len() && lines[i + 1].starts_with("+++ ") {
                let next = lines[i + 1];
                let looks_git =
                    git_header_path(raw, "--- ", "a/") && git_header_path(next, "+++ ", "b/");
                let followed_by_hunk = lines
                    .get(i + 2)
                    .is_some_and(|line| hunk_start(line).is_some());
                if in_git_header || looks_git || followed_by_hunk {
                    in_git_header = true;
                    i += 2;
                    continue;
                }
            }
            if let Some(hunk) = hunk {
                if had_hunk {
                    rows.push((None, '⋮', ""));
                }
                had_hunk = true;
                in_git_header = false;
                in_hunk = true;
                old_numbers = hunk.old_starts;
                new_number = hunk.new_start;
                remaining_old = hunk.old_counts;
                remaining_new = hunk.new_count;
                i += 1;
                continue;
            }
            if raw.starts_with("\\ ") {
                i += 1;
                continue;
            }
            in_git_header = false;
        } else if raw.starts_with("\\ ") {
            i += 1;
            continue;
        }
        let parents = remaining_old.len();
        if parents > 1 {
            let chars: Vec<char> = raw.chars().collect();
            if chars.len() >= parents
                && chars[..parents]
                    .iter()
                    .all(|c| matches!(c, ' ' | '+' | '-'))
            {
                let prefix: Vec<char> = chars[..parents].to_vec();
                let offset = raw
                    .char_indices()
                    .nth(parents)
                    .map_or(raw.len(), |(index, _)| index);
                let text = &raw[offset..];
                let sign = if prefix.iter().all(|c| *c == '+') {
                    '+'
                } else if prefix.iter().all(|c| *c == '-') {
                    '-'
                } else if prefix.contains(&'+') && !prefix.contains(&'-') {
                    '+'
                } else if prefix.contains(&'-') && !prefix.contains(&'+') {
                    '-'
                } else if prefix.iter().all(|c| *c == ' ') {
                    ' '
                } else {
                    '+'
                };
                let number = if sign == '-' {
                    old_numbers.first().copied()
                } else {
                    Some(new_number)
                };
                if sign != '+'
                    && let Some(old) = old_numbers.first_mut()
                {
                    *old = old.saturating_add(1);
                }
                if sign != '-' {
                    new_number = new_number.saturating_add(1);
                }
                for (index, c) in prefix.iter().enumerate() {
                    if *c != '+'
                        && let Some(count) = remaining_old.get_mut(index)
                    {
                        *count = count.saturating_sub(1);
                    }
                }
                if !prefix.iter().all(|c| *c == '-') {
                    remaining_new = remaining_new.saturating_sub(1);
                }
                rows.push((number, sign, text));
                i += 1;
                continue;
            }
        }
        let (sign, text) = match raw.chars().next() {
            Some(c @ ('+' | '-' | ' ')) => (c, &raw[1..]),
            _ => (' ', raw),
        };
        let number = if !old_numbers.is_empty() || new_number > 0 {
            if sign == '-' {
                old_numbers.first().copied()
            } else {
                Some(new_number)
            }
        } else {
            None
        };
        if !old_numbers.is_empty() || new_number > 0 {
            match sign {
                '+' => {
                    new_number = new_number.saturating_add(1);
                }
                '-' => {
                    if let Some(old) = old_numbers.first_mut() {
                        *old = old.saturating_add(1);
                    }
                }
                _ => {
                    if let Some(old) = old_numbers.first_mut() {
                        *old = old.saturating_add(1);
                    }
                    new_number = new_number.saturating_add(1);
                }
            }
        }
        if in_hunk {
            match sign {
                '+' => {
                    remaining_new = remaining_new.saturating_sub(1);
                }
                '-' => {
                    if let Some(count) = remaining_old.first_mut() {
                        *count = count.saturating_sub(1);
                    }
                }
                _ => {
                    if let Some(count) = remaining_old.first_mut() {
                        *count = count.saturating_sub(1);
                    }
                    remaining_new = remaining_new.saturating_sub(1);
                }
            }
        }
        rows.push((number, sign, text));
        i += 1;
    }
    rows
}

/// Counts the added and removed lines of a unified diff.
pub fn stats(diff: &str) -> (usize, usize) {
    let mut added = 0;
    let mut removed = 0;
    for (_, sign, _) in parsed(diff) {
        if sign == '+' {
            added += 1;
        } else if sign == '-' {
            removed += 1;
        }
    }
    (added, removed)
}

/// Draws a unified diff, at most `max` lines of it with a note of how many more there are.
///
/// Added and removed lines keep their text in the default colour on an added or removed
/// background that fills the row, with a `+` or `-` marker so colour is never the only sign,
/// and, when the diff has hunk headers, the line number in the new file, or in the old one for
/// a removal.
pub fn render(diff: &str, max: usize) -> Vec<Line> {
    render_rows(parsed(diff), max)
}

/// Draws diff lines given as their number, sign and text, like [`render`], with nothing
/// parsed out of the text.
pub fn render_rows<T: AsRef<str>>(rows: Vec<(Option<u64>, char, T)>, max: usize) -> Vec<Line> {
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
            let back = match sign {
                '+' => Back::Added,
                '-' => Back::Removed,
                _ => Back::None,
            };
            let mut spans = Vec::new();
            if width > 0 {
                let n = number.map_or(String::new(), |n| n.to_string());
                spans.push(Span::new(
                    format!("{n:>width$} "),
                    Style::hue(Hue::Muted).dim(),
                ));
            }
            spans.push(Span::new(
                format!("{sign} "),
                Style::hue(hue).bold().on(back),
            ));
            spans.push(Span::new(
                clean_line(text.as_ref()),
                Style::default().on(back),
            ));
            Line::styled(spans)
        })
        .collect();
    if total > max {
        let remaining = total - max;
        let noun = if remaining == 1 { "line" } else { "lines" };
        lines.push(Line::styled(vec![Span::new(
            format!("… {remaining} more {noun}"),
            Style::hue(Hue::Muted).dim(),
        )]));
    }
    lines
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
        assert_eq!(lines[1].spans[1].style.hue, Hue::Removed);
        assert_eq!(lines[2].spans[1].style.hue, Hue::Added);
        assert_eq!(lines[1].spans[2].style, Style::default().on(Back::Removed));
        assert_eq!(lines[2].spans[2].style, Style::default().on(Back::Added));
        assert_eq!(lines[2].spans[1].style.back, Back::Added);
        assert_eq!(lines[0].spans[2].style, Style::default());
        assert_eq!(lines[0].spans[0].style.back, Back::None);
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
        let rows = vec![
            (Some(1), ' ', "a"),
            (Some(2), '-', "--- a/x"),
            (Some(2), '+', "+++ b/x"),
            (None, '⋮', ""),
            (Some(9), '+', "c"),
        ];
        assert_eq!(
            texts(&render_rows(rows, 10)),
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
