use borril_kernel::{LineMasker, MASK, MIN_SECRET_CHARS};
use std::collections::VecDeque;
use std::io::{self, Read};

pub(crate) const MAX_PARTIAL_LINE: usize = 4096;
const MAX_LINE: usize = 1 << 20;
const MAX_HELD_KEY: usize = 64 * 1024;
const MAX_ESCAPE_STRING: usize = 4096;
const TOKEN_LENGTHS: std::ops::RangeInclusive<usize> = 16..=1024;

pub(crate) fn after_newline(bytes: &[u8], from: usize) -> usize {
    bytes[from.min(bytes.len())..]
        .iter()
        .position(|b| *b == b'\n')
        .map_or(from, |at| from + at + 1)
}

fn token_byte(b: &u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'+' | b'/' | b'=' | b'.')
}

fn token_len(bytes: &[u8]) -> usize {
    bytes.iter().take_while(|b| token_byte(b)).count()
}

fn char_start(bytes: &[u8], from: usize) -> usize {
    let continued = |b: &&u8| (**b & 0xC0) == 0x80;
    from + bytes[from..].iter().take(3).take_while(continued).count()
}

fn complete_chars(bytes: &[u8]) -> usize {
    for back in 1..=bytes.len().min(3) {
        let at = bytes.len() - back;
        let width = match bytes[at] {
            0x80..=0xBF => continue,
            0xC0..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xFF => 4,
            _ => 1,
        };
        return if width > back { at } else { bytes.len() };
    }
    bytes.len()
}

fn after_partial_token(bytes: &[u8]) -> usize {
    let first = token_len(bytes);
    let gap = bytes[first..]
        .iter()
        .take(4)
        .take_while(|b| matches!(b, b' ' | b'\t' | b':' | b'"' | b'\''))
        .count();
    let next = token_len(&bytes[first + gap..]);
    let named = bytes[first..first + gap].contains(&b':');
    if gap > 0 && (named || TOKEN_LENGTHS.contains(&next)) {
        first + gap + next
    } else {
        char_start(bytes, first)
    }
}

fn before_partial_token(bytes: &[u8]) -> usize {
    let end = bytes.len() - bytes.iter().rev().take_while(|b| token_byte(b)).count();
    complete_chars(&bytes[..end])
}

fn partial_line_limit(len: usize) -> usize {
    (len / 8).clamp(64, MAX_PARTIAL_LINE)
}

fn repeat_marker(bytes: &[u8]) -> usize {
    let line = &bytes[..after_newline(bytes, 0)];
    let repeats = line.strip_prefix(b"[repeated ").and_then(|rest| {
        rest.strip_suffix(b" more times]\n")
            .or_else(|| rest.strip_suffix(b" more time]\n"))
    });
    match repeats {
        Some(n) if !n.is_empty() && n.iter().all(u8::is_ascii_digit) => line.len(),
        _ => 0,
    }
}

pub(crate) fn clean_start(bytes: &[u8]) -> usize {
    let limit = partial_line_limit(bytes.len());
    match bytes.iter().position(|b| *b == b'\n') {
        Some(at) if at < limit || bytes.len() - at > limit => {
            at + 1 + repeat_marker(&bytes[at + 1..])
        }
        None if bytes.len() <= limit => bytes.len(),
        _ => after_partial_token(bytes),
    }
}

fn clean_end(bytes: &[u8]) -> usize {
    let limit = partial_line_limit(bytes.len());
    match bytes.iter().rposition(|b| *b == b'\n') {
        Some(at) if bytes.len() - at <= limit || at >= limit => at + 1,
        None if bytes.len() <= limit => 0,
        _ => before_partial_token(bytes),
    }
}

pub(crate) fn tail(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let cut = text.len() - max;
    let kept = &text.as_bytes()[cut..];
    let start = match clean_start(kept) {
        start if start < kept.len() || kept.contains(&b'\n') => cut + start,
        _ => cut + after_partial_token(kept),
    };
    format!("[{} earlier bytes not shown]\n{}", start, &text[start..])
}

pub(crate) fn progress_chunk(chunk: &[u8]) -> String {
    let keep = match chunk.len().checked_sub(4096) {
        Some(cut) if cut > 0 => char_start(chunk, after_newline(chunk, cut)),
        _ => 0,
    };
    String::from_utf8_lossy(&chunk[keep..]).into_owned()
}

pub(crate) struct KnownSecrets(Vec<String>);

impl KnownSecrets {
    pub(crate) fn new(values: &[String]) -> Self {
        let mut parts: Vec<String> = values
            .iter()
            .flat_map(|value| value.lines())
            .filter(|line| line.trim().chars().count() >= MIN_SECRET_CHARS)
            .map(str::to_string)
            .collect();
        parts.sort_by_key(|part| std::cmp::Reverse(part.len()));
        Self(parts)
    }

    pub(crate) fn mask(&self, mut text: String) -> String {
        for part in &self.0 {
            if text.contains(part.as_str()) {
                text = text.replace(part.as_str(), MASK);
            }
        }
        text
    }
}

pub(crate) struct StreamMasker {
    known: KnownSecrets,
    masker: LineMasker,
    held: Vec<u8>,
    partial: Vec<u8>,
    skipped: usize,
}

impl StreamMasker {
    pub(crate) fn new(known: &[String]) -> Self {
        Self {
            known: KnownSecrets::new(known),
            masker: LineMasker::text(),
            held: Vec::new(),
            partial: Vec::new(),
            skipped: 0,
        }
    }

    pub(crate) fn push(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let Some(last) = bytes.iter().rposition(|b| *b == b'\n') else {
            self.partial.extend_from_slice(bytes);
            self.skip_long_line(&mut out);
            return out;
        };
        let (mut whole, rest) = bytes.split_at(last + 1);
        if self.skipped > 0 {
            let (end, after) = whole.split_at(after_newline(whole, 0));
            self.partial.extend_from_slice(end);
            self.end_long_line(&mut out);
            whole = after;
        }
        self.held.append(&mut self.partial);
        self.held.extend_from_slice(whole);
        let kept = Some(trailing_key_lines(&self.held)).filter(|len| *len <= MAX_HELD_KEY);
        self.release(self.held.len() - kept.unwrap_or(0), &mut out);
        self.partial.extend_from_slice(rest);
        self.skip_long_line(&mut out);
        out
    }

    pub(crate) fn finish(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        if self.skipped > 0 {
            self.end_long_line(&mut out);
        }
        self.held.append(&mut self.partial);
        self.release(self.held.len(), &mut out);
        out
    }

    fn release(&mut self, len: usize, out: &mut Vec<u8>) {
        if len == 0 {
            return;
        }
        let text: Vec<u8> = self.held.drain(..len).collect();
        let text = self.known.mask(String::from_utf8_lossy(&text).into_owned());
        out.extend_from_slice(self.masker.mask_str(&text).as_bytes());
    }

    fn skip_long_line(&mut self, out: &mut Vec<u8>) {
        if self.partial.len() <= MAX_LINE {
            return;
        }
        self.release(self.held.len(), out);
        let dropped = self.partial.len() - MAX_PARTIAL_LINE;
        let start: Vec<u8> = self.partial.drain(..dropped).collect();
        self.masker.mask_line(&String::from_utf8_lossy(&start));
        self.skipped += dropped;
    }

    fn end_long_line(&mut self, out: &mut Vec<u8>) {
        let line = std::mem::take(&mut self.partial);
        self.masker.mask_line(&String::from_utf8_lossy(&line));
        let end = line.strip_suffix(b"\n").unwrap_or(&line);
        let len = std::mem::take(&mut self.skipped) + end.len();
        out.extend_from_slice(format!("[a line of {len} bytes is not shown]").as_bytes());
        out.extend_from_slice(&line[end.len()..]);
    }
}

fn trailing_key_lines(text: &[u8]) -> usize {
    let mut len = 0;
    let mut last = 0;
    for line in text.split_inclusive(|b| *b == b'\n').rev() {
        if base64_line(line, 40..=100) {
            len += last + line.len();
            last = 0;
        } else if len == 0 && last == 0 && base64_line(line, 1..=39) {
            last = line.len();
        } else {
            break;
        }
    }
    len
}

#[derive(Clone, Copy)]
enum EscapeState {
    Normal,
    Esc,
    Csi,
    Osc(usize),
    OscEsc(usize),
}

struct TerminalNoiseFilter {
    state: EscapeState,
    line: Vec<u8>,
    pending_cr: bool,
}

impl TerminalNoiseFilter {
    fn new() -> Self {
        Self {
            state: EscapeState::Normal,
            line: Vec::new(),
            pending_cr: false,
        }
    }

    fn push(&mut self, bytes: &[u8], mut emit: impl FnMut(&[u8])) {
        for &b in bytes {
            match self.state {
                EscapeState::Normal => {
                    if b == 0x1b {
                        self.state = EscapeState::Esc;
                    } else {
                        self.push_plain(b, &mut emit);
                    }
                }
                EscapeState::Esc => match b {
                    b'[' => self.state = EscapeState::Csi,
                    b']' => self.state = EscapeState::Osc(0),
                    _ => {
                        self.state = EscapeState::Normal;
                        self.push_plain(0x1b, &mut emit);
                        if b == 0x1b {
                            self.state = EscapeState::Esc;
                        } else {
                            self.push_plain(b, &mut emit);
                        }
                    }
                },
                EscapeState::Csi => {
                    if b == b'\n' || (0x40..=0x7e).contains(&b) {
                        self.state = EscapeState::Normal;
                    }
                    if b == b'\n' {
                        self.push_plain(b, &mut emit);
                    }
                }
                EscapeState::Osc(len) | EscapeState::OscEsc(len)
                    if b == b'\n' || len >= MAX_ESCAPE_STRING =>
                {
                    self.state = EscapeState::Normal;
                    self.push_plain(b, &mut emit);
                }
                EscapeState::Osc(len) => {
                    self.state = match b {
                        0x07 => EscapeState::Normal,
                        0x1b => EscapeState::OscEsc(len + 1),
                        _ => EscapeState::Osc(len + 1),
                    };
                }
                EscapeState::OscEsc(len) => {
                    self.state = match b {
                        b'\\' | 0x07 => EscapeState::Normal,
                        0x1b => EscapeState::OscEsc(len + 1),
                        _ => EscapeState::Osc(len + 1),
                    };
                }
            }
        }
    }

    fn push_plain(&mut self, b: u8, emit: &mut impl FnMut(&[u8])) {
        if b == b'\r' {
            self.pending_cr = true;
            return;
        }
        if b == b'\n' {
            self.pending_cr = false;
            self.line.push(b'\n');
            emit(&self.line);
            self.line.clear();
            return;
        }
        if self.pending_cr {
            self.pending_cr = false;
            self.line.clear();
        }
        self.line.push(b);
        if self.line.len() >= MAX_PARTIAL_LINE {
            emit(&self.line);
            self.line.clear();
        }
    }

    fn finish(&mut self, mut emit: impl FnMut(&[u8])) {
        if matches!(self.state, EscapeState::Esc) {
            self.push_plain(0x1b, &mut emit);
            self.state = EscapeState::Normal;
        }
        self.pending_cr = false;
        if !self.line.is_empty() {
            emit(&self.line);
            self.line.clear();
        }
    }
}

#[derive(Default)]
struct RepeatCollapser {
    line: Vec<u8>,
    repeats: usize,
    continued: bool,
}

impl RepeatCollapser {
    fn push(&mut self, piece: &[u8], emit: &mut impl FnMut(&[u8])) {
        let ends = piece.ends_with(b"\n");
        let whole = ends && !self.continued;
        if whole && piece == self.line {
            self.repeats += 1;
            return;
        }
        self.finish(emit);
        self.continued = !ends;
        self.line.clear();
        if whole && !base64_line(piece, 40..=usize::MAX) {
            self.line.extend_from_slice(piece);
        }
        emit(piece);
    }

    fn finish(&mut self, emit: &mut impl FnMut(&[u8])) {
        let repeats = std::mem::take(&mut self.repeats);
        if repeats == 0 {
            return;
        }
        let plural = if repeats == 1 { "" } else { "s" };
        let marker = format!("[repeated {repeats} more time{plural}]\n");
        if marker.len() < repeats * self.line.len() {
            emit(marker.as_bytes());
        } else {
            for _ in 0..repeats {
                emit(&self.line);
            }
        }
    }
}

fn base64_line(line: &[u8], lengths: std::ops::RangeInclusive<usize>) -> bool {
    let line = line.trim_ascii();
    lengths.contains(&line.len())
        && line
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
}

pub(crate) fn collapse_repeats(text: &str) -> String {
    let mut out = Vec::with_capacity(text.len());
    let mut emit = |piece: &[u8]| out.extend_from_slice(piece);
    let mut collapser = RepeatCollapser::default();
    for line in text.split_inclusive('\n') {
        collapser.push(line.as_bytes(), &mut emit);
    }
    collapser.finish(&mut emit);
    String::from_utf8_lossy(&out).into_owned()
}

struct Ends {
    head_cap: usize,
    tail_cap: usize,
    head: Vec<u8>,
    tail: VecDeque<u8>,
    seen: usize,
}

impl Ends {
    fn new(max: usize) -> Self {
        let head_cap = (max * 3) / 10;
        Self {
            head_cap,
            tail_cap: max - head_cap,
            head: Vec::new(),
            tail: VecDeque::new(),
            seen: 0,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        self.seen += bytes.len();
        let take = (self.head_cap - self.head.len()).min(bytes.len());
        let (head, tail) = bytes.split_at(take);
        self.head.extend_from_slice(head);
        self.tail.extend(tail);
        let excess = self.tail.len().saturating_sub(self.tail_cap);
        self.tail.drain(..excess);
    }

    fn finish(self, total: usize) -> (String, usize) {
        let (mut head, tail) = (self.head, Vec::from(self.tail));
        if self.seen == head.len() + tail.len() {
            head.extend_from_slice(&tail);
            return (String::from_utf8_lossy(&head).into_owned(), self.seen);
        }
        let (head, tail) = (&head[..clean_end(&head)], &tail[clean_start(&tail)..]);
        let text = format!(
            "{}\n[output truncated: {} of {total} bytes omitted]\n{}",
            String::from_utf8_lossy(head),
            total - head.len() - tail.len(),
            String::from_utf8_lossy(tail)
        );
        (text, total)
    }
}

pub(crate) fn collect_output(
    mut reader: impl Read,
    max: usize,
    known: &[String],
    mut on_chunk: impl FnMut(&[u8]),
) -> (String, usize) {
    let mut filter = TerminalNoiseFilter::new();
    let mut collapser = RepeatCollapser::default();
    let mut masker = StreamMasker::new(known);
    let mut ends = Ends::new(max);
    let mut whole: Vec<u8> = Vec::new();
    let mut total = 0usize;
    let mut keep = |clean: &[u8]| {
        total += clean.len();
        if total <= max {
            whole.extend_from_slice(clean);
        }
        ends.push(&masker.push(clean));
    };
    let mut clean: Vec<u8> = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        on_chunk(&buf[..n]);
        let mut emit = |bytes: &[u8]| clean.extend_from_slice(bytes);
        filter.push(&buf[..n], |piece| collapser.push(piece, &mut emit));
        keep(&clean);
        clean.clear();
    }
    let mut emit = |bytes: &[u8]| clean.extend_from_slice(bytes);
    filter.finish(|piece| collapser.push(piece, &mut emit));
    collapser.finish(&mut emit);
    keep(&clean);
    if total <= max {
        return (String::from_utf8_lossy(&whole).into_owned(), total);
    }
    ends.push(&masker.finish());
    ends.finish(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collect_output_prioritizes_tail_over_head() {
        let payload: String = (1..=200)
            .map(|i| format!("line-{i:04}-payload-content\n"))
            .collect();
        let (text, total) = collect_output(payload.as_bytes(), 1000, &[], |_| {});
        assert_eq!(total, payload.len());
        let (head, tail) = text
            .split_once("[output truncated:")
            .expect("truncation marker");
        assert!(
            tail.len() > head.len(),
            "expected 30/70 tail-weighted split, got head={} tail={}",
            head.len(),
            tail.len()
        );
        assert!(tail.contains("line-0200-payload-content"));
    }

    #[test]
    fn a_cut_near_a_private_key_shows_none_of_its_body() {
        let notes: String = (0..160)
            .map(|i| format!("note {i:04} some ordinary text here\n"))
            .collect();
        let body: Vec<String> = (0..50)
            .map(|i| format!("K{i:03}{}", "Ab3dEf9hQz7+Wx1/".repeat(4))[..64].to_string())
            .collect();
        let key = format!(
            "-----BEGIN RSA PRIVATE KEY-----\n{}\n-----END RSA PRIVATE KEY-----\n",
            body.join("\n")
        );
        let log: String = (0..220)
            .map(|i| format!("log {i:04} request served in 12ms with status ok\n"))
            .collect();
        let input = format!("{notes}{key}{log}");
        let (text, total) = collect_output(input.as_bytes(), 16_000, &[], |_| {});
        assert_eq!(total, input.len());
        assert!(text.contains("[output truncated:"), "{text}");
        assert!(text.contains("-----END RSA PRIVATE KEY-----"), "{text}");
        for line in &body {
            assert!(!text.contains(line.as_str()), "{line} in {text}");
        }
        assert!(text.contains("log 0219 request served"), "{text}");
    }

    fn secrets_in_a_line() -> Vec<(String, String)> {
        let body: Vec<String> = (0..2)
            .map(|i| format!("K{i:03}{}", "Ab3dEf9hQz7+Wx1/".repeat(4))[..64].to_string())
            .collect();
        let (escaped, lines, solid) = (body.join(r"\n"), body.join("\n"), body.concat());
        let begin = "-----BEGIN PRIVATE KEY-----";
        let end = "-----END PRIVATE KEY-----";
        [
            (
                "correcthorse99",
                r#" {"url":"postgres://ada:correcthorse99@db.internal/x"} "#.to_string(),
            ),
            (
                "p4ss!w0rd#with$marks",
                r#" "DB_PASSWORD": "p4ss!w0rd#with$marks" "#.to_string(),
            ),
            (
                "correct horse battery",
                r#" "DB_PASSWORD": "correct horse battery" "#.to_string(),
            ),
            (
                "opaque8f3kd93kfmq02",
                r#" "AUTH_TOKEN":"opaque8f3kd93kfmq02" "#.to_string(),
            ),
            (
                "ghp_Y2sAg5BANBJxTVJpeRATrFToJSYIaUzHytjI",
                " ghp_Y2sAg5BANBJxTVJpeRATrFToJSYIaUzHytjI ".to_string(),
            ),
            (
                "S3cr3tQueryValue",
                " https://api.internal/v1?access_token=S3cr3tQueryValue&page=2 ".to_string(),
            ),
            (
                "known to the host",
                " a value known to the host only ".to_string(),
            ),
            (
                escaped.as_str(),
                format!(r#" {{"private_key":"{begin}\n{escaped}\n{end}\n"}} "#),
            ),
            (lines.as_str(), format!("\n{begin}\n{lines}\n{end}\n")),
            (solid.as_str(), format!("\n{begin}\n{solid}\n{end}\n")),
        ]
        .into_iter()
        .map(|(secret, line)| (secret.to_string(), line))
        .collect()
    }

    fn assert_hidden(secret: &str, shown: &str, context: &str) {
        for part in secret.as_bytes().windows(6) {
            let part = std::str::from_utf8(part).unwrap();
            assert!(!shown.contains(part), "{context}: {part:?} in {shown}");
        }
    }

    #[test]
    fn no_cut_shows_part_of_a_secret() {
        let known = ["known to the host".to_string()];
        let filler = "w ".repeat(2000);
        for (secret, line) in secrets_in_a_line() {
            for end in ["", "\n"] {
                for at in 0..=line.len() + 1 {
                    let before = &filler[..1200 - at.min(1200)];
                    let after = &filler[..2800 + at - line.len()];
                    for input in [
                        format!("{before}{line}{filler}{end}"),
                        format!("{filler}{line}{after}{end}"),
                    ] {
                        let (text, _) = collect_output(input.as_bytes(), 4000, &known, |_| {});
                        assert!(text.contains("[output truncated: "), "{text}");
                        assert_hidden(&secret, &text, &format!("cut at {at}"));
                    }
                }
            }
        }
    }

    #[test]
    fn no_split_of_a_stream_shows_part_of_a_secret() {
        let known = ["known to the host".to_string()];
        let filler = "w ".repeat(MAX_PARTIAL_LINE / 2 - 20);
        for (secret, line) in secrets_in_a_line() {
            for end in ["", "\n"] {
                let input = format!("{filler}{line}{}{end}", &filler[..500]);
                for at in 0..=line.len() {
                    let (first, second) = input.as_bytes().split_at(filler.len() + at);
                    let mut masker = StreamMasker::new(&known);
                    let mut shown = masker.push(first);
                    assert_hidden(&secret, &String::from_utf8_lossy(&shown), "first");
                    shown.extend(masker.push(second));
                    shown.extend(masker.finish());
                    let shown = String::from_utf8(shown).unwrap();
                    let whole = input.replace(&known[0], MASK);
                    assert_eq!(shown, borril_kernel::mask_text(&whole), "split at {at}");
                    let cut = tail(&shown, 500 + line.len() - at);
                    assert_hidden(&secret, &cut, &format!("tail at {at}"));
                }
            }
        }
    }

    #[test]
    fn a_stream_masks_the_end_of_a_private_key_wherever_it_is_split() {
        let body: String = (0..3)
            .map(|i| {
                format!(
                    "{}\n",
                    &format!("K{i:03}{}", "Ab3dEf9hQz7+Wx1/".repeat(4))[..64]
                )
            })
            .collect();
        let input = format!("note one\n{body}QUJD\n-----END RSA PRIVATE KEY-----\nafter\n");
        let masked = borril_kernel::mask_text(&input);
        assert!(!masked.contains("K000") && !masked.contains("QUJD"));
        for at in 0..=input.len() {
            let mut masker = StreamMasker::new(&[]);
            let mut shown = masker.push(&input.as_bytes()[..at]);
            shown.extend(masker.push(&input.as_bytes()[at..]));
            shown.extend(masker.finish());
            assert_eq!(String::from_utf8(shown).unwrap(), masked, "split at {at}");
        }
    }

    #[test]
    fn a_known_secret_of_several_lines_is_hidden_line_by_line() {
        let known = ["first secret line\nsecond secret line".to_string()];
        let masked = KnownSecrets::new(&known).mask("a second secret line b".to_string());
        assert_eq!(masked, "a *** b");
    }

    #[test]
    fn a_line_too_long_to_mask_is_left_out_with_a_note() {
        let token = "ghp_Y2sAg5BANBJxTVJpeRATrFToJSYIaUzHytjI";
        let long = format!("{}{token}", "word ".repeat(MAX_LINE / 5 + 5000));
        for (end, after) in [("\nlast\n", "\nlast\n"), ("", "")] {
            let input = format!("first\n{long}{end}");
            let mut masker = StreamMasker::new(&[]);
            let mut shown = Vec::new();
            for chunk in input.as_bytes().chunks(8192) {
                shown.extend(masker.push(chunk));
            }
            shown.extend(masker.finish());
            let note = format!(
                "first\n[a line of {} bytes is not shown]{after}",
                long.len()
            );
            assert_eq!(String::from_utf8(shown).unwrap(), note);
        }
    }

    #[test]
    fn a_cut_inside_a_long_line_never_leaves_part_of_a_token() {
        let token = "ghp_Y2sAg5BANBJxTVJpeRATrFToJSYIaUzHytjI";
        let input = format!(
            "{} {token} {} {token} {}",
            "x".repeat(4770),
            "y".repeat(20_000),
            "z".repeat(11_200 - 21)
        );
        let (text, total) = collect_output(input.as_bytes(), 16_000, &[], |_| {});
        assert_eq!(total, input.len());
        assert!(text.starts_with("xxxx"), "{}", &text[..40]);
        assert!(!text.contains("ghp_"), "{text}");
        assert!(!text.contains(&token[token.len() - 10..]), "{text}");
        let (head, rest) = text.split_once("\n[output truncated: ").unwrap();
        let omitted: usize = rest.split(' ').next().unwrap().parse().unwrap();
        let kept_tail = rest.split_once("omitted]\n").unwrap().1;
        assert_eq!(omitted, total - head.len() - kept_tail.len());
        assert!(kept_tail.starts_with(" *** zzz"), "{}", &kept_tail[..40]);
        let solid = "A".repeat(30_000);
        let (text, _) = collect_output(solid.as_bytes(), 16_000, &[], |_| {});
        assert!(!text.contains('A'), "{text}");
        let cut = tail(&format!("{} {token} done", "w".repeat(100)), 30);
        assert!(!cut.contains("ghp_"), "{cut}");
        assert!(!cut.contains(&token[20..]), "{cut}");
        assert!(cut.ends_with(" done"), "{cut}");
    }

    #[test]
    fn a_long_line_that_ends_in_a_newline_keeps_its_two_ends() {
        let token = "ghp_Y2sAg5BANBJxTVJpeRATrFToJSYIaUzHytjI";
        let long = "word ".repeat(24_000);
        for input in [
            format!("start\n{long}{token} end\n"),
            format!("{long}\n{token} end\n"),
        ] {
            let (text, total) = collect_output(input.as_bytes(), 16_000, &[], |_| {});
            assert_eq!(total, input.len());
            let (head, rest) = text.split_once("\n[output truncated: ").unwrap();
            assert!(head.len() > 4_000, "{}", head.len());
            assert!(rest.len() > 10_000, "{}", rest.len());
            assert!(rest.ends_with(" end\n"), "{}", &rest[rest.len() - 60..]);
        }
        let cut = tail(&format!("start\n{long}end\n"), 16_000);
        assert!(cut.len() > 15_000, "{cut}");
        assert!(cut.ends_with("word end\n"), "{}", &cut[cut.len() - 60..]);
        assert_eq!(
            tail(&format!("{long}\nlast lines\nstay\n"), 20),
            format!(
                "[{} earlier bytes not shown]\nlast lines\nstay\n",
                long.len() + 1
            )
        );
        for max in [500, 1000, 4000, 8000] {
            let (text, _) = collect_output(long.as_bytes(), max, &[], |_| {});
            assert!(text.starts_with("word word"), "{max}: {text}");
            assert!(text.ends_with("word word "), "{max}: {text}");
            assert!(text.len() > max * 9 / 10, "{max}: {text}");
        }
    }

    #[test]
    fn a_repeat_marker_never_stands_without_its_line() {
        let before: String = (0..100)
            .map(|i| format!("before {i:04} filler text\n"))
            .collect();
        let repeated = "connection refused, retrying\n".repeat(500);
        for pad in 0..80 {
            let input = format!("{before}{repeated}{}\n", "y ".repeat(320 + pad / 2));
            let input = format!("{input}{}", "z".repeat(pad % 2));
            for shown in [
                collect_output(input.as_bytes(), 1024, &[], |_| {}).0,
                tail(&collapse_repeats(&input), 717),
            ] {
                let marker = shown.find("[repeated 499 more times]\n");
                let line = shown.find("connection refused, retrying\n");
                assert!(marker.is_none() || line.is_some(), "{pad}: {shown}");
            }
        }
        for max in 1..60 {
            let shown = tail("connection refused\n[repeated 5 more times]\n", max);
            let kept = shown
                .split_once("not shown]\n")
                .map_or("", |(_, kept)| kept);
            assert!(
                !kept.contains("times]") || kept.contains("refused"),
                "{shown}"
            );
        }
    }

    #[test]
    fn a_cut_never_splits_a_character() {
        let line = format!("{}\n", "漢字".repeat(20_000));
        let (text, _) = collect_output(line.as_bytes(), 16_000, &[], |_| {});
        assert!(!text.contains('\u{FFFD}'));
        assert!(text.len() > 15_000, "{}", text.len());
    }

    #[test]
    fn a_flush_never_splits_a_character() {
        let line = format!("{}\n", "漢字".repeat(20_000));
        for split in [MAX_PARTIAL_LINE, MAX_PARTIAL_LINE + 1, MAX_PARTIAL_LINE + 2] {
            let mut masker = StreamMasker::new(&[]);
            let mut out = masker.push(&line.as_bytes()[..split]);
            out.extend(masker.push(&line.as_bytes()[split..]));
            out.extend(masker.finish());
            assert!(String::from_utf8(out).unwrap() == line, "split at {split}");
        }
    }

    #[test]
    fn an_unterminated_escape_sequence_does_not_swallow_later_output() {
        for raw in [
            "a\n\x1b]0;title\nb\n",
            "a\n\x1b]0;title\x1b\nb\n",
            "a\n\x1b[12\nb\n",
        ] {
            let (text, _) = collect_output(raw.as_bytes(), 1024, &[], |_| {});
            assert_eq!(text, "a\n\nb\n", "{raw:?}");
        }
        let raw = format!("\x1b]0;{}b", "x".repeat(2 * MAX_ESCAPE_STRING));
        let (text, _) = collect_output(raw.as_bytes(), 1 << 20, &[], |_| {});
        assert!(text.ends_with("xb"), "{}", text.len());
        assert!(text.len() <= MAX_ESCAPE_STRING + 3, "{}", text.len());
    }

    #[test]
    fn a_runaway_loop_leaves_room_for_the_error_before_it() {
        let input = format!(
            "building\nerror: disk full\n{}done\n",
            "retrying\n".repeat(100_000)
        );
        let (text, total) = collect_output(input.as_bytes(), 1024, &[], |_| {});
        assert_eq!(
            text,
            "building\nerror: disk full\nretrying\n[repeated 99999 more times]\ndone\n"
        );
        assert_eq!(total, text.len());
    }

    #[test]
    fn repeats_are_collapsed_only_when_that_is_shorter() {
        for kept in [
            "a\n\n\nb\n",
            "x\nx\nx\n",
            "one\ntwo\none\ntwo\n",
            "tail\ntail",
        ] {
            let (text, _) = collect_output(kept.as_bytes(), 1024, &[], |_| {});
            assert_eq!(text, kept);
        }
        let line = "a line of ordinary output\n";
        let input = format!("{}a line of ordinary output", line.repeat(3));
        let (text, _) = collect_output(input.as_bytes(), 1024, &[], |_| {});
        assert_eq!(
            text,
            format!("{line}[repeated 2 more times]\na line of ordinary output")
        );
    }

    #[test]
    fn pieces_of_a_long_line_are_never_taken_for_repeats() {
        let input = format!(
            "{}\n{}\n{}",
            "x".repeat(3 * MAX_PARTIAL_LINE),
            "x".repeat(3 * MAX_PARTIAL_LINE),
            "\n".repeat(3)
        );
        let (text, total) = collect_output(input.as_bytes(), 1 << 20, &[], |_| {});
        assert!(text == input, "{total} of {}", input.len());
    }

    #[test]
    fn identical_key_lines_without_a_begin_line_stay_masked() {
        let body = "Ab3dEf9hQz7+Wx1/".repeat(4);
        let input = format!(
            "note\n{}-----END RSA PRIVATE KEY-----\n",
            format!("{body}\n").repeat(12)
        );
        let (text, _) = collect_output(input.as_bytes(), 4096, &[], |_| {});
        assert_eq!(text, input);
        let masked = borril_kernel::mask_text(&text);
        assert!(!masked.contains(&body), "{masked}");
    }

    #[test]
    fn a_streamed_key_body_stays_masked_in_chunks_without_begin_or_end() {
        let body: Vec<String> = (0..40)
            .map(|i| format!("K{i:03}{}", "Ab3dEf9hQz7+Wx1/".repeat(4))[..64].to_string())
            .collect();
        let input = format!(
            "start\n-----BEGIN RSA PRIVATE KEY-----\n{}\n-----END RSA PRIVATE KEY-----\nafter\n",
            body.join("\n")
        );
        let first = input.find("K005").unwrap() + 7;
        let second = input.find("K030").unwrap() + 3;
        let middle = &input[first..second];
        assert!(!middle.contains("-----"));
        assert!(borril_kernel::mask_text(middle).contains("K010"));
        let mut masker = StreamMasker::new(&[]);
        let chunks = [
            masker.push(&input.as_bytes()[..first]),
            masker.push(&input.as_bytes()[first..second]),
            masker.push(&input.as_bytes()[second..]),
            masker.finish(),
        ];
        for chunk in &chunks {
            let chunk = String::from_utf8_lossy(chunk);
            for line in &body {
                assert!(!chunk.contains(&line[..12]), "{chunk}");
            }
        }
        let joined: String = chunks
            .iter()
            .map(|c| String::from_utf8_lossy(c).into_owned())
            .collect();
        assert!(
            joined.starts_with("start\n-----BEGIN RSA PRIVATE KEY-----\n***\n"),
            "{joined}"
        );
        assert!(
            joined.ends_with("-----END RSA PRIVATE KEY-----\nafter\n"),
            "{joined}"
        );
    }

    #[test]
    fn a_stream_keeps_long_lines_and_a_final_partial_line() {
        let token = "ghp_Y2sAg5BANBJxTVJpeRATrFToJSYIaUzHytjI";
        let line = format!("{} {token} end", "word ".repeat(MAX_PARTIAL_LINE / 5));
        let mut masker = StreamMasker::new(&[]);
        let split = MAX_PARTIAL_LINE + 10;
        let mut out = masker.push(&line.as_bytes()[..split]);
        out.extend(masker.push(&line.as_bytes()[split..]));
        out.extend(masker.push(b"\nlast"));
        out.extend(masker.finish());
        let out = String::from_utf8(out).unwrap();
        assert!(!out.contains("ghp_"), "{out}");
        assert!(out.ends_with(" *** end\nlast"), "{out}");
        assert_eq!(out.matches("word").count(), MAX_PARTIAL_LINE / 5);
    }

    #[test]
    fn clean_terminal_noise_strips_ansi_and_collapses_cr_progress_bars() {
        let raw = "\x1b[1;32mCompiling\x1b[0m app v1.0\r\n\
                   Downloading 10%\rDownloading 50%\rDownloading 100%\n\
                   \x1b]0;window title\x07\x1b[31merror\x1b[0m: failed\n";
        let (cleaned, _) = collect_output(raw.as_bytes(), 4096, &[], |_| {});
        assert_eq!(
            cleaned,
            "Compiling app v1.0\nDownloading 100%\nerror: failed\n"
        );
    }

    #[test]
    fn heavy_cr_progress_and_ansi_noise_clean_before_truncation_cap() {
        let mut raw = String::new();
        for i in 0..1000 {
            raw.push_str(&format!(
                "\x1b[1;32mProgress\x1b[0m frame {i:04} [##########]\r"
            ));
        }
        raw.push_str("Progress complete\n");
        raw.push_str("\x1b[31merror[E0308]\x1b[0m: mismatched types at src/lib.rs:42\n");
        assert!(raw.len() > 32_000);
        let (cleaned, total) = collect_output(raw.as_bytes(), 1024, &[], |_| {});
        assert_eq!(
            cleaned,
            "Progress complete\nerror[E0308]: mismatched types at src/lib.rs:42\n"
        );
        assert_eq!(total, cleaned.len());
    }

    #[test]
    fn streaming_ansi_and_crlf_handle_chunk_boundaries() {
        struct OneByteReader<'a>(&'a [u8]);
        impl Read for OneByteReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.0.is_empty() || buf.is_empty() {
                    return Ok(0);
                }
                buf[0] = self.0[0];
                self.0 = &self.0[1..];
                Ok(1)
            }
        }
        let raw = b"\x1b[1;34mhello\x1b[0m\r\nstep 1\rstep 2\x1b]0;title\x1b\\\nend";
        let (cleaned, total) = collect_output(OneByteReader(raw), 1024, &[], |_| {});
        assert_eq!(cleaned, "hello\nstep 2\nend");
        assert_eq!(total, cleaned.len());
    }
}
