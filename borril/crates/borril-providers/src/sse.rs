pub const DEFAULT_MAX_EVENT_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug)]
pub struct SseParser {
    buf: Vec<u8>,
    scanned: usize,
    skip_lf: bool,
    at_start: bool,
    current_event: Option<String>,
    current_data: Option<String>,
    data_lines: usize,
    max_event_bytes: usize,
}

impl Default for SseParser {
    fn default() -> Self {
        Self::with_max_event_bytes(DEFAULT_MAX_EVENT_BYTES)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SseError {
    EventTooLarge { limit: usize },
}

impl std::fmt::Display for SseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SseError::EventTooLarge { limit } => {
                write!(f, "SSE event exceeded the {limit}-byte limit")
            }
        }
    }
}

impl std::error::Error for SseError {}

impl SseParser {
    pub fn with_max_event_bytes(max_event_bytes: usize) -> Self {
        Self {
            buf: Vec::new(),
            scanned: 0,
            skip_lf: false,
            at_start: true,
            current_event: None,
            current_data: None,
            data_lines: 0,
            max_event_bytes: max_event_bytes.max(1024),
        }
    }

    pub fn max_event_bytes(&self) -> usize {
        self.max_event_bytes
    }

    pub fn push(&mut self, chunk: &[u8]) -> Vec<SseEvent> {
        let mut out = Vec::new();
        if self.push_into(chunk, &mut out).is_err() {
            self.reset();
        }
        out
    }

    pub fn push_checked(&mut self, chunk: &[u8]) -> Result<Vec<SseEvent>, SseError> {
        let mut out = Vec::new();
        if let Err(err) = self.push_into(chunk, &mut out) {
            self.reset();
            return Err(err);
        }
        Ok(out)
    }

    fn reset(&mut self) {
        self.buf.clear();
        self.scanned = 0;
        self.skip_lf = false;
        self.current_event = None;
        self.current_data = None;
        self.data_lines = 0;
    }

    fn push_into(&mut self, mut chunk: &[u8], out: &mut Vec<SseEvent>) -> Result<(), SseError> {
        if self.skip_lf && !chunk.is_empty() {
            if chunk[0] == b'\n' {
                chunk = &chunk[1..];
            }
            self.skip_lf = false;
        }
        self.buf.extend_from_slice(chunk);
        if self.at_start {
            if self.buf.len() < 3 && b"\xEF\xBB\xBF".starts_with(&self.buf) {
                return Ok(());
            }
            if self.buf.starts_with(b"\xEF\xBB\xBF") {
                self.buf.drain(..3);
            }
            self.at_start = false;
        }

        let mut line_start = 0usize;
        let mut i = self.scanned;
        while i < self.buf.len() {
            let b = self.buf[i];
            if b == b'\n' || b == b'\r' {
                let line_end = i;
                if line_end - line_start > self.max_event_bytes {
                    return Err(SseError::EventTooLarge {
                        limit: self.max_event_bytes,
                    });
                }
                let mut next = i + 1;
                if b == b'\r' {
                    if next < self.buf.len() {
                        if self.buf[next] == b'\n' {
                            next += 1;
                        }
                    } else {
                        self.skip_lf = true;
                    }
                }
                let line = String::from_utf8_lossy(&self.buf[line_start..line_end]).into_owned();
                self.process_line(&line, out)?;
                line_start = next;
                i = next;
            } else {
                i += 1;
            }
        }
        if line_start > 0 {
            self.buf.drain(..line_start);
        }
        self.scanned = self.buf.len();
        if self.buf.len() > self.max_event_bytes {
            return Err(SseError::EventTooLarge {
                limit: self.max_event_bytes,
            });
        }
        Ok(())
    }

    pub fn finish(&mut self) -> Vec<SseEvent> {
        let mut out = Vec::new();
        if self.at_start {
            if self.buf.starts_with(b"\xEF\xBB\xBF") {
                self.buf.drain(..3);
            }
            self.at_start = false;
        }
        if !self.buf.is_empty() {
            let rest = std::mem::take(&mut self.buf);
            self.scanned = 0;
            if rest.len() <= self.max_event_bytes {
                let line = String::from_utf8_lossy(&rest).into_owned();
                let _ = self.process_line(&line, &mut out);
            }
        }
        if let Some(ev) = self.flush_event() {
            out.push(ev);
        }
        out
    }

    fn process_line(&mut self, line: &str, out: &mut Vec<SseEvent>) -> Result<(), SseError> {
        if line.is_empty() {
            if let Some(ev) = self.flush_event() {
                out.push(ev);
            }
            return Ok(());
        }
        if line.starts_with(':') {
            return Ok(());
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        match field {
            "event" => self.current_event = Some(value.to_string()),
            "data" => {
                let data = self.current_data.get_or_insert_with(String::new);
                if self.data_lines > 0 {
                    data.push('\n');
                }
                data.push_str(value);
                self.data_lines += 1;
                if data.len() > self.max_event_bytes {
                    return Err(SseError::EventTooLarge {
                        limit: self.max_event_bytes,
                    });
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn flush_event(&mut self) -> Option<SseEvent> {
        let event = self.current_event.take();
        self.data_lines = 0;
        let data = self.current_data.take()?;
        Some(SseEvent { event, data })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_lf_crlf_and_bare_cr_byte_by_byte() {
        let input = b"\xEF\xBB\xBF: heartbeat\r\nevent: ping\rdata: first\rdata: second\r\r\nevent: empty\ndata:\n\ndata: utf8 \xF0\x9F\x9A\x80\n\n";
        let mut parser = SseParser::default();
        let mut events = Vec::new();
        for &byte in input {
            events.extend(parser.push_checked(&[byte]).unwrap());
        }
        events.extend(parser.finish());
        assert_eq!(
            events,
            vec![
                SseEvent {
                    event: Some("ping".into()),
                    data: "first\nsecond".into(),
                },
                SseEvent {
                    event: Some("empty".into()),
                    data: String::new(),
                },
                SseEvent {
                    event: None,
                    data: "utf8 🚀".into(),
                },
            ]
        );
    }

    #[test]
    fn enforces_max_event_bytes_on_line_and_accumulated_data() {
        let mut parser = SseParser::with_max_event_bytes(1024);
        let huge_line = vec![b'a'; 1025];
        let err = parser.push_checked(&huge_line).unwrap_err();
        assert_eq!(err, SseError::EventTooLarge { limit: 1024 });

        let mut parser2 = SseParser::with_max_event_bytes(1024);
        let chunk = format!("data: {}\n", "x".repeat(600));
        assert!(parser2.push_checked(chunk.as_bytes()).unwrap().is_empty());
        let err2 = parser2.push_checked(chunk.as_bytes()).unwrap_err();
        assert_eq!(err2, SseError::EventTooLarge { limit: 1024 });
    }

    #[test]
    fn event_without_data_line_is_not_dispatched() {
        let mut parser = SseParser::default();
        let evs = parser
            .push_checked(b"event: only_name\n\ndata: ok\n\n")
            .unwrap();
        assert_eq!(
            evs,
            vec![SseEvent {
                event: None,
                data: "ok".into(),
            }]
        );
    }
}
