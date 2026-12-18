//! Fence scrubbing and runaway-output watches for provider streams, plus the shared collector.

use borril_kernel::{StopReason, TokenUsage};
use borril_providers::{ProviderError, ProviderEvent};
use futures::StreamExt;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug)]
pub struct FenceScrubber {
    tags: Vec<(String, String)>,
    active_open: Option<String>,
    active_close: Option<String>,
    enclosed_buf: String,
    pending: String,
}

impl Default for FenceScrubber {
    fn default() -> Self {
        Self::new(&[])
    }
}

impl FenceScrubber {
    pub fn new(tag_names: &[&str]) -> Self {
        let tags = tag_names
            .iter()
            .filter(|n| !n.is_empty())
            .map(|name| (format!("<{name}>"), format!("</{name}>")))
            .collect();
        Self {
            tags,
            active_open: None,
            active_close: None,
            enclosed_buf: String::new(),
            pending: String::new(),
        }
    }

    pub fn from_tags(tag_names: &[String]) -> Self {
        let refs: Vec<&str> = tag_names.iter().map(String::as_str).collect();
        Self::new(&refs)
    }

    pub fn with_reasoning_tags() -> Self {
        Self::new(&["think", "citation", "memory-context"])
    }

    pub fn push(&mut self, chunk: &str) -> String {
        if self.tags.is_empty() {
            return chunk.to_string();
        }
        self.pending.push_str(chunk);
        let mut out = String::new();

        loop {
            if let Some(close_tag) = self.active_close.clone() {
                if let Some(pos) = self.pending.find(&close_tag) {
                    let after = pos + close_tag.len();
                    self.pending.drain(..after);
                    self.active_open = None;
                    self.active_close = None;
                    self.enclosed_buf.clear();
                    continue;
                }
                let keep = longest_partial_prefix_suffix(&self.pending, &[&close_tag]);
                let move_len = self.pending.len().saturating_sub(keep);
                if move_len > 0 {
                    self.enclosed_buf.push_str(&self.pending[..move_len]);
                    self.pending.drain(..move_len);
                }
                break;
            } else {
                let earliest = self
                    .tags
                    .iter()
                    .filter_map(|(open, close)| {
                        self.pending
                            .find(open)
                            .map(|idx| (idx, open.clone(), close.clone()))
                    })
                    .min_by_key(|(idx, _, _)| *idx);

                if let Some((idx, open, close)) = earliest {
                    out.push_str(&self.pending[..idx]);
                    let after = idx + open.len();
                    self.pending.drain(..after);
                    self.active_open = Some(open);
                    self.active_close = Some(close);
                    self.enclosed_buf.clear();
                    continue;
                }

                let open_refs: Vec<&str> = self.tags.iter().map(|(o, _)| o.as_str()).collect();
                let keep = longest_partial_prefix_suffix(&self.pending, &open_refs);
                let emit_len = self.pending.len().saturating_sub(keep);
                out.push_str(&self.pending[..emit_len]);
                self.pending.drain(..emit_len);
                break;
            }
        }

        out
    }

    pub fn finish(&mut self) -> String {
        if let Some(open) = self.active_open.take() {
            self.active_close = None;
            let mut restored = open;
            restored.push_str(&std::mem::take(&mut self.enclosed_buf));
            restored.push_str(&std::mem::take(&mut self.pending));
            return restored;
        }
        std::mem::take(&mut self.pending)
    }
}

fn longest_partial_prefix_suffix(buf: &str, needles: &[&str]) -> usize {
    let mut best = 0;
    for needle in needles {
        let max_len = buf.len().min(needle.len().saturating_sub(1));
        for len in (1..=max_len).rev() {
            let start = buf.len() - len;
            if buf.is_char_boundary(start)
                && needle.is_char_boundary(len)
                && buf[start..] == needle[..len]
            {
                best = best.max(len);
                break;
            }
        }
    }
    best
}

#[derive(Clone, Debug)]
pub struct RunawayStreamWatch {
    min_check_bytes: usize,
    next_check_bytes: usize,
    buffer: String,
    max_tail_bytes: usize,
}

impl Default for RunawayStreamWatch {
    fn default() -> Self {
        Self::new(16 * 1024, 64 * 1024)
    }
}

impl RunawayStreamWatch {
    pub fn new(min_check_bytes: usize, max_tail_bytes: usize) -> Self {
        Self {
            min_check_bytes,
            next_check_bytes: min_check_bytes,
            buffer: String::new(),
            max_tail_bytes,
        }
    }

    pub fn observe(&mut self, chunk: &str) -> Option<String> {
        self.buffer.push_str(chunk);
        if self.buffer.len() > self.max_tail_bytes {
            let mut trim = self.buffer.len() - self.max_tail_bytes;
            while trim < self.buffer.len() && !self.buffer.is_char_boundary(trim) {
                trim += 1;
            }
            self.buffer.drain(..trim);
        }

        if self.buffer.len() < self.next_check_bytes {
            return None;
        }
        self.next_check_bytes = (self.next_check_bytes.saturating_mul(2))
            .min(self.max_tail_bytes)
            .max(self.min_check_bytes);

        let window = 64usize;
        if self.buffer.len() < window * 12 {
            return None;
        }
        let mut start = self.buffer.len() - window;
        while start < self.buffer.len() && !self.buffer.is_char_boundary(start) {
            start += 1;
        }
        let anchor = &self.buffer[start..];
        if anchor.trim().len() < 16 {
            return None;
        }
        let occurrences = self.buffer.matches(anchor).count();
        if occurrences >= 10 {
            return Some(format!(
                "Runaway stream repetition detected ({occurrences} copies of trailing {}-byte segment)",
                anchor.len()
            ));
        }
        None
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct CollectedProviderStream {
    pub(crate) text: String,
    pub(crate) usage: TokenUsage,
    pub(crate) stop_reason: Option<StopReason>,
    pub(crate) tool_call_started: bool,
    pub(crate) tool_call_ready: bool,
    pub(crate) cancelled: bool,
    pub(crate) error: Option<ProviderError>,
}

pub(crate) async fn collect_provider_stream<S>(
    stream: &mut S,
    scrubber: &mut FenceScrubber,
    cancel: &CancellationToken,
) -> CollectedProviderStream
where
    S: futures::Stream<Item = ProviderEvent> + Unpin,
{
    let mut collected = CollectedProviderStream::default();
    loop {
        let next = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                collected.cancelled = true;
                break;
            }
            event = stream.next() => event,
        };
        match next {
            None => break,
            Some(ProviderEvent::TextDelta(chunk)) => {
                collected.text.push_str(&scrubber.push(&chunk));
            }
            Some(ProviderEvent::Usage(usage)) => collected.usage = usage,
            Some(ProviderEvent::Completed { usage, stop_reason }) => {
                collected.usage = usage;
                collected.stop_reason = Some(stop_reason);
                break;
            }
            Some(ProviderEvent::Error(error)) => {
                collected.error = Some(error);
                break;
            }
            Some(ProviderEvent::ToolCallStarted { .. }) => collected.tool_call_started = true,
            Some(ProviderEvent::ToolCallReady { .. }) => collected.tool_call_ready = true,
            Some(_) => {}
        }
    }
    collected.text.push_str(&scrubber.finish());
    collected
}
