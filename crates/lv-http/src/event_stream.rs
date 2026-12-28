//! AWS `application/vnd.amazon.eventstream` framing (used by Bedrock streaming).
//!
//! Each message: total length (u32) · headers length (u32) · prelude CRC32 · headers · payload ·
//! message CRC32, all big-endian. Both CRCs are verified.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventStreamMessage {
    /// String-valued headers (`:event-type`, `:message-type`, …). Non-string headers are skipped.
    pub headers: Vec<(String, String)>,
    pub payload: Vec<u8>,
}

impl EventStreamMessage {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }
}

#[derive(Debug, Default)]
pub struct EventStreamDecoder {
    buf: Vec<u8>,
}

const PRELUDE: usize = 12;
const MAX_MESSAGE: usize = 16 * 1024 * 1024;

impl EventStreamDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds bytes and returns every complete message, or an error for corrupt framing.
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<EventStreamMessage>, String> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        loop {
            if self.buf.len() < PRELUDE {
                break;
            }
            let total = u32::from_be_bytes(self.buf[0..4].try_into().unwrap()) as usize;
            let headers_len = u32::from_be_bytes(self.buf[4..8].try_into().unwrap()) as usize;
            let prelude_crc = u32::from_be_bytes(self.buf[8..12].try_into().unwrap());
            if crc32fast::hash(&self.buf[0..8]) != prelude_crc {
                return Err("event-stream prelude checksum mismatch".into());
            }
            if total < PRELUDE + 4 + headers_len || total > MAX_MESSAGE {
                return Err(format!("invalid event-stream message length {total}"));
            }
            if self.buf.len() < total {
                break;
            }
            let msg: Vec<u8> = self.buf.drain(..total).collect();
            let message_crc = u32::from_be_bytes(msg[total - 4..].try_into().unwrap());
            if crc32fast::hash(&msg[..total - 4]) != message_crc {
                return Err("event-stream message checksum mismatch".into());
            }
            let headers = parse_headers(&msg[PRELUDE..PRELUDE + headers_len])?;
            let payload = msg[PRELUDE + headers_len..total - 4].to_vec();
            out.push(EventStreamMessage { headers, payload });
        }
        Ok(out)
    }

    pub fn has_partial(&self) -> bool {
        !self.buf.is_empty()
    }
}

fn parse_headers(mut b: &[u8]) -> Result<Vec<(String, String)>, String> {
    let truncated = || "truncated event-stream header".to_string();
    let mut headers = Vec::new();
    while !b.is_empty() {
        let name_len = *b.first().ok_or_else(truncated)? as usize;
        let name = String::from_utf8_lossy(b.get(1..1 + name_len).ok_or_else(truncated)?).into_owned();
        b = &b[1 + name_len..];
        let kind = *b.first().ok_or_else(truncated)?;
        b = &b[1..];
        let fixed = match kind {
            0 | 1 => 0,
            2 => 1,
            3 => 2,
            4 => 4,
            5 | 8 => 8,
            9 => 16,
            6 | 7 => {
                let len = u16::from_be_bytes(b.get(0..2).ok_or_else(truncated)?.try_into().unwrap()) as usize;
                let value = b.get(2..2 + len).ok_or_else(truncated)?;
                if kind == 7 {
                    headers.push((name, String::from_utf8_lossy(value).into_owned()));
                }
                b = &b[2 + len..];
                continue;
            }
            other => return Err(format!("unknown event-stream header type {other}")),
        };
        b = b.get(fixed..).ok_or_else(truncated)?;
    }
    Ok(headers)
}

/// Encodes a message with string headers (used by tests and the mock provider).
pub fn encode_message(headers: &[(&str, &str)], payload: &[u8]) -> Vec<u8> {
    let mut h = Vec::new();
    for (k, v) in headers {
        h.push(k.len() as u8);
        h.extend_from_slice(k.as_bytes());
        h.push(7);
        h.extend_from_slice(&(v.len() as u16).to_be_bytes());
        h.extend_from_slice(v.as_bytes());
    }
    let total = PRELUDE + h.len() + payload.len() + 4;
    let mut m = Vec::with_capacity(total);
    m.extend_from_slice(&(total as u32).to_be_bytes());
    m.extend_from_slice(&(h.len() as u32).to_be_bytes());
    let prelude_crc = crc32fast::hash(&m);
    m.extend_from_slice(&prelude_crc.to_be_bytes());
    m.extend_from_slice(&h);
    m.extend_from_slice(payload);
    let crc = crc32fast::hash(&m);
    m.extend_from_slice(&crc.to_be_bytes());
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_at_every_split_point() {
        let a = encode_message(&[(":event-type", "contentBlockDelta"), (":message-type", "event")], br#"{"x":1}"#);
        let b = encode_message(&[(":event-type", "messageStop")], b"{}");
        let all = [a.clone(), b].concat();
        for split in 0..=all.len() {
            let mut d = EventStreamDecoder::new();
            let mut msgs = d.push(&all[..split]).unwrap();
            msgs.extend(d.push(&all[split..]).unwrap());
            assert_eq!(msgs.len(), 2, "split {split}");
            assert_eq!(msgs[0].header(":event-type"), Some("contentBlockDelta"));
            assert_eq!(msgs[0].payload, br#"{"x":1}"#);
            assert_eq!(msgs[1].header(":event-type"), Some("messageStop"));
            assert!(!d.has_partial());
        }
    }

    #[test]
    fn non_string_headers_are_skipped() {
        // Hand-built header block: a bool-true header, then an int32 header, then a string header.
        let mut h = vec![1, b'a', 0];
        h.extend_from_slice(&[1, b'b', 4, 0, 0, 0, 7]);
        h.extend_from_slice(&[1, b'c', 7, 0, 2, b'h', b'i']);
        assert_eq!(parse_headers(&h).unwrap(), vec![("c".to_string(), "hi".to_string())]);
    }

    #[test]
    fn corrupt_messages_are_rejected() {
        let mut m = encode_message(&[(":event-type", "x")], b"{}");
        let last = m.len() - 5;
        m[last] ^= 0xff;
        assert!(EventStreamDecoder::new().push(&m).unwrap_err().contains("message checksum"));
        let mut m = encode_message(&[], b"{}");
        m[1] ^= 0xff;
        assert!(EventStreamDecoder::new().push(&m).unwrap_err().contains("prelude"));
    }
}
