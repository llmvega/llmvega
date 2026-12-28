//! Incremental Server-Sent Events decoder (WHATWG spec, minus reconnection).
//!
//! Bytes are buffered until a full line is available, so events and UTF-8 sequences split
//! across network chunks decode correctly.

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SseEvent {
    /// The `event:` field; `None` means the default `message` type.
    pub event: Option<String>,
    pub data: String,
    pub id: Option<String>,
}

#[derive(Debug, Default)]
pub struct SseDecoder {
    buf: Vec<u8>,
    event: Option<String>,
    data: Vec<String>,
    id: Option<String>,
    /// A `\r` ended the previous chunk; skip a leading `\n` in the next one.
    pending_cr: bool,
}

impl SseDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds bytes and returns every event they complete.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<SseEvent> {
        let mut chunk = chunk;
        if self.pending_cr {
            self.pending_cr = false;
            if chunk.first() == Some(&b'\n') {
                chunk = &chunk[1..];
            }
        }
        self.buf.extend_from_slice(chunk);
        let mut events = Vec::new();
        let mut start = 0;
        let mut i = 0;
        while i < self.buf.len() {
            let b = self.buf[i];
            if b == b'\n' || b == b'\r' {
                let line = String::from_utf8_lossy(&self.buf[start..i]).into_owned();
                if b == b'\r' {
                    if i + 1 < self.buf.len() {
                        if self.buf[i + 1] == b'\n' {
                            i += 1;
                        }
                    } else {
                        self.pending_cr = true;
                    }
                }
                if let Some(ev) = self.process_line(&line) {
                    events.push(ev);
                }
                start = i + 1;
            }
            i += 1;
        }
        self.buf.drain(..start);
        events
    }

    /// Flushes a final event that was not terminated by a blank line.
    pub fn finish(&mut self) -> Option<SseEvent> {
        if !self.buf.is_empty() {
            let line = String::from_utf8_lossy(&std::mem::take(&mut self.buf)).into_owned();
            if let Some(ev) = self.process_line(&line) {
                return Some(ev);
            }
        }
        self.dispatch()
    }

    fn process_line(&mut self, line: &str) -> Option<SseEvent> {
        if line.is_empty() {
            return self.dispatch();
        }
        if line.starts_with(':') {
            return None;
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        match field {
            "event" => self.event = Some(value.to_string()),
            "data" => self.data.push(value.to_string()),
            "id" => self.id = Some(value.to_string()),
            _ => {}
        }
        None
    }

    fn dispatch(&mut self) -> Option<SseEvent> {
        if self.data.is_empty() && self.event.is_none() {
            return None;
        }
        let ev = SseEvent { event: self.event.take(), data: self.data.join("\n"), id: self.id.take() };
        self.data.clear();
        Some(ev)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_all(chunks: &[&[u8]]) -> Vec<SseEvent> {
        let mut d = SseDecoder::new();
        let mut out: Vec<SseEvent> = chunks.iter().flat_map(|c| d.push(c)).collect();
        out.extend(d.finish());
        out
    }

    #[test]
    fn basic_events() {
        let evs = decode_all(&[b"data: a\n\nevent: ping\ndata: {}\n\n"]);
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[0].data, "a");
        assert_eq!(evs[1].event.as_deref(), Some("ping"));
    }

    #[test]
    fn multiline_data_comments_and_ids() {
        let evs = decode_all(&[b": keep-alive\nid: 7\ndata: line1\ndata: line2\n\n"]);
        assert_eq!(evs, vec![SseEvent { event: None, data: "line1\nline2".into(), id: Some("7".into()) }]);
    }

    #[test]
    fn crlf_and_split_crlf() {
        assert_eq!(decode_all(&[b"data: x\r\n\r\n"])[0].data, "x");
        let evs = decode_all(&[b"data: x\r", b"\n\r", b"\n"]);
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].data, "x");
    }

    #[test]
    fn every_split_point_decodes_identically() {
        let input = "event: message_start\ndata: {\"t\":\"héllo 🌍\"}\n\ndata: [DONE]\n\n".as_bytes();
        let whole = decode_all(&[input]);
        assert_eq!(whole.len(), 2);
        for split in 1..input.len() {
            let (a, b) = input.split_at(split);
            assert_eq!(decode_all(&[a, b]), whole, "split at {split}");
        }
        let bytewise: Vec<&[u8]> = input.chunks(1).collect();
        assert_eq!(decode_all(&bytewise), whole);
    }

    #[test]
    fn unterminated_final_event_is_flushed() {
        let evs = decode_all(&[b"data: tail"]);
        assert_eq!(evs[0].data, "tail");
    }
}
