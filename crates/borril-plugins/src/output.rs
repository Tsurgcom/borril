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

pub(crate) fn tail(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut start = after_newline(text.as_bytes(), text.len() - max);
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
    let mut buf = [0u8; 8192];
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        on_chunk(&buf[..n]);
        total += n;
        let mut chunk = &buf[..n];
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
    }
    let tail: Vec<u8> = tail.into();
    if total <= max {
        head.extend_from_slice(&tail);
        return (String::from_utf8_lossy(&head).into_owned(), total);
    }
    if !align_lines {
        return (
            format!(
                "{}\n[output truncated: {} of {total} bytes omitted]\n{}",
                String::from_utf8_lossy(&head),
                total - head.len() - tail.len(),
                String::from_utf8_lossy(&tail)
            ),
            total,
        );
    }
    let partial = |len: usize| if len > MAX_PARTIAL_LINE { 0 } else { len };
    let head_end = head
        .iter()
        .rposition(|b| *b == b'\n')
        .map_or(head.len() - partial(head.len()), |at| at + 1);
    let tail_start = tail
        .iter()
        .position(|b| *b == b'\n')
        .map_or(partial(tail.len()), |at| at + 1);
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
}
