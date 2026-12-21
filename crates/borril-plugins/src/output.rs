use borril_kernel::LineMasker;
use std::collections::VecDeque;
use std::io::{self, Read};

pub(crate) const MAX_PARTIAL_LINE: usize = 4096;

pub(crate) fn after_newline(bytes: &[u8], from: usize) -> usize {
    bytes[from.min(bytes.len())..]
        .iter()
        .position(|b| *b == b'\n')
        .map_or(from, |at| from + at + 1)
}

fn token_byte(b: &u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'+' | b'/' | b'=' | b'.')
}

pub(crate) fn tail(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let cut = text.len() - max;
    let bytes = text.as_bytes();
    let mut start = after_newline(bytes, cut);
    if start == cut {
        start += bytes[cut..].iter().take_while(|b| token_byte(b)).count();
    }
    while !text.is_char_boundary(start) {
        start += 1;
    }
    format!("[{} earlier bytes not shown]\n{}", start, &text[start..])
}

pub(crate) fn progress_chunk(chunk: &[u8]) -> String {
    let keep = match chunk.len().checked_sub(4096) {
        Some(cut) if cut > 0 => after_newline(chunk, cut),
        _ => 0,
    };
    String::from_utf8_lossy(&chunk[keep..]).into_owned()
}

pub(crate) struct ProgressMasker {
    masker: LineMasker,
    partial: Vec<u8>,
    long_line: bool,
}

impl ProgressMasker {
    pub(crate) fn new() -> Self {
        Self {
            masker: LineMasker::text(),
            partial: Vec::new(),
            long_line: false,
        }
    }

    pub(crate) fn push(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut start = 0;
        if self.long_line {
            if let Some(at) = bytes.iter().position(|b| *b == b'\n') {
                self.long_line = false;
                out.push(b'\n');
                start = at + 1;
            } else {
                return out;
            }
        }
        self.partial.extend_from_slice(&bytes[start..]);
        while let Some(at) = self.partial.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.partial.drain(..=at).collect();
            let text = String::from_utf8_lossy(&line);
            out.extend_from_slice(self.masker.mask_line(&text).as_bytes());
        }
        if self.partial.len() >= MAX_PARTIAL_LINE {
            let line = std::mem::take(&mut self.partial);
            let text = String::from_utf8_lossy(&line);
            let masked = self.masker.mask_line(&text);
            out.extend_from_slice(masked.as_bytes());
            self.long_line = true;
        }
        out
    }
}

pub(crate) struct StreamMasker {
    masker: LineMasker,
    partial: Vec<u8>,
}

impl StreamMasker {
    pub(crate) fn new() -> Self {
        Self {
            masker: LineMasker::text(),
            partial: Vec::new(),
        }
    }

    pub(crate) fn push(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        self.partial.extend_from_slice(bytes);
        while let Some(at) = self.partial.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.partial.drain(..=at).collect();
            self.mask_into(&line, &mut out);
        }
        if self.partial.len() >= MAX_PARTIAL_LINE {
            let mut cut = self.partial.len()
                - self
                    .partial
                    .iter()
                    .rev()
                    .take_while(|b| token_byte(b))
                    .count();
            while cut > 0 && cut < self.partial.len() && (self.partial[cut] & 0xC0) == 0x80 {
                cut -= 1;
            }
            if cut == 0 {
                cut = self.partial.len();
            }
            let line: Vec<u8> = self.partial.drain(..cut).collect();
            self.mask_into(&line, &mut out);
        }
        out
    }

    pub(crate) fn finish(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        let line = std::mem::take(&mut self.partial);
        if !line.is_empty() {
            self.mask_into(&line, &mut out);
        }
        out
    }

    fn mask_into(&mut self, line: &[u8], out: &mut Vec<u8>) {
        let text = String::from_utf8_lossy(line);
        out.extend_from_slice(self.masker.mask_line(&text).as_bytes());
    }
}

#[derive(Clone, Copy)]
enum EscapeState {
    Normal,
    Esc,
    Csi,
    Osc,
    OscEsc,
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
                    b']' => self.state = EscapeState::Osc,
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
                    if (0x40..=0x7e).contains(&b) {
                        self.state = EscapeState::Normal;
                    }
                }
                EscapeState::Osc => {
                    if b == 0x07 {
                        self.state = EscapeState::Normal;
                    } else if b == 0x1b {
                        self.state = EscapeState::OscEsc;
                    }
                }
                EscapeState::OscEsc => {
                    if b == b'\\' {
                        self.state = EscapeState::Normal;
                    } else if b != 0x1b {
                        self.state = EscapeState::Osc;
                    }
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

pub(crate) fn collect_output(
    mut reader: impl Read,
    max: usize,
    align_lines: bool,
    mut on_chunk: impl FnMut(&[u8]),
) -> (String, usize) {
    let head_cap = (max * 3) / 10;
    let tail_cap = max - head_cap;
    let mut head: Vec<u8> = Vec::new();
    let mut tail: VecDeque<u8> = VecDeque::new();
    let mut total = 0usize;
    let mut filter = TerminalNoiseFilter::new();
    let mut push_clean = |mut chunk: &[u8]| {
        total += chunk.len();
        if head.len() < head_cap {
            let take = (head_cap - head.len()).min(chunk.len());
            head.extend_from_slice(&chunk[..take]);
            chunk = &chunk[take..];
        }
        tail.extend(chunk);
        if tail.len() > tail_cap {
            let excess = tail.len() - tail_cap;
            tail.drain(..excess);
        }
    };
    let mut buf = [0u8; 8192];
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        on_chunk(&buf[..n]);
        filter.push(&buf[..n], &mut push_clean);
    }
    filter.finish(&mut push_clean);
    let tail: Vec<u8> = tail.into();
    if total <= max {
        head.extend_from_slice(&tail);
        return (String::from_utf8_lossy(&head).into_owned(), total);
    }
    let (head_end, tail_start) = if align_lines {
        let head_end = match head.iter().rposition(|b| *b == b'\n') {
            Some(at) => at + 1,
            None if head.len() > MAX_PARTIAL_LINE => {
                head.len() - head.iter().rev().take_while(|b| token_byte(b)).count()
            }
            None => 0,
        };
        let tail_start = match tail.iter().position(|b| *b == b'\n') {
            Some(at) => at + 1,
            None if tail.len() > MAX_PARTIAL_LINE => {
                tail.iter().take_while(|b| token_byte(b)).count()
            }
            None => tail.len(),
        };
        (head_end, tail_start)
    } else {
        (
            head.len() - head.iter().rev().take_while(|b| token_byte(b)).count(),
            tail.iter().take_while(|b| token_byte(b)).count(),
        )
    };
    let (head, tail) = (&head[..head_end], &tail[tail_start..]);
    let text = format!(
        "{}\n[output truncated: {} of {total} bytes omitted]\n{}",
        String::from_utf8_lossy(head),
        total - head.len() - tail.len(),
        String::from_utf8_lossy(tail)
    );
    (text, total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collect_output_prioritizes_tail_over_head() {
        let payload: String = (1..=200)
            .map(|i| format!("line-{i:04}-payload-content\n"))
            .collect();
        let (text, total) = collect_output(payload.as_bytes(), 1000, true, |_| {});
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
    fn a_cut_that_drops_a_private_key_begin_line_still_masks_its_body() {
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
        let (text, total) = collect_output(input.as_bytes(), 16_000, true, |_| {});
        assert_eq!(total, input.len());
        assert!(text.contains("[output truncated:"), "{text}");
        assert!(!text.contains("BEGIN"), "{text}");
        let masked = borril_kernel::mask_text(&text);
        assert!(masked.contains("-----END RSA PRIVATE KEY-----"), "{masked}");
        for line in &body {
            assert!(!masked.contains(line.as_str()), "{line} in {masked}");
        }
        assert!(masked.contains("log 0219 request served"), "{masked}");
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
        let (text, total) = collect_output(input.as_bytes(), 16_000, true, |_| {});
        assert_eq!(total, input.len());
        assert!(text.starts_with("xxxx"), "{}", &text[..40]);
        assert!(!text.contains("ghp_"), "{text}");
        assert!(!text.contains(&token[token.len() - 10..]), "{text}");
        let (head, rest) = text.split_once("\n[output truncated: ").unwrap();
        let omitted: usize = rest.split(' ').next().unwrap().parse().unwrap();
        let kept_tail = rest.split_once("omitted]\n").unwrap().1;
        assert_eq!(omitted, total - head.len() - kept_tail.len());
        assert!(kept_tail.starts_with(" zzz"), "{}", &kept_tail[..40]);
        let solid = "A".repeat(30_000);
        let (text, _) = collect_output(solid.as_bytes(), 16_000, true, |_| {});
        assert!(!text.contains('A'), "{text}");
        let cut = tail(&format!("{} {token} done", "w".repeat(100)), 30);
        assert!(!cut.contains("ghp_"), "{cut}");
        assert!(!cut.contains(&token[20..]), "{cut}");
        assert!(cut.ends_with(" done"), "{cut}");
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
        let mut masker = StreamMasker::new();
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
        let mut masker = StreamMasker::new();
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
        let (cleaned, _) = collect_output(raw.as_bytes(), 4096, true, |_| {});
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
        let (cleaned, total) = collect_output(raw.as_bytes(), 1024, true, |_| {});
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
        let (cleaned, total) = collect_output(OneByteReader(raw), 1024, true, |_| {});
        assert_eq!(cleaned, "hello\nstep 2\nend");
        assert_eq!(total, cleaned.len());
    }
}
