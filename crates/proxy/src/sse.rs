//! Incremental Server-Sent Events parsing and framing.

use bytes::Bytes;

/// One parsed SSE frame.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SseFrame {
    pub event: Option<String>,
    pub data: String,
}

/// Largest single SSE frame accepted (an unterminated frame past this is an error).
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// Splits a byte stream into complete raw frames (including the blank-line
/// separator) in O(n): each byte is scanned once, and the buffer is bounded by
/// [`MAX_FRAME_BYTES`].
#[derive(Debug, Default)]
pub struct FrameSplitter {
    buf: Vec<u8>,
    /// Bytes of `buf` already scanned for a separator.
    scanned: usize,
    overflow: bool,
}

impl FrameSplitter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed bytes; returns `(frame_len_without_separator, raw_frame_with_separator)` pairs.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<(usize, Vec<u8>)> {
        if self.overflow {
            return Vec::new();
        }
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        let mut start = 0;
        // Resume one byte early: a separator may straddle the previous chunk boundary.
        let mut i = self.scanned.saturating_sub(2).max(start);
        while i < self.buf.len() {
            if self.buf[i] == b'\n' {
                let sep = if self.buf.get(i + 1) == Some(&b'\n') {
                    Some(2)
                } else if self.buf.get(i + 1) == Some(&b'\r') && self.buf.get(i + 2) == Some(&b'\n')
                {
                    Some(3)
                } else {
                    None
                };
                if let Some(sep) = sep {
                    let end = i + sep;
                    out.push((i - start, self.buf[start..end].to_vec()));
                    start = end;
                    i = end;
                    continue;
                }
            }
            i += 1;
        }
        if start > 0 {
            self.buf.drain(..start);
        }
        self.scanned = self.buf.len();
        if self.buf.len() > MAX_FRAME_BYTES {
            self.overflow = true;
            self.buf.clear();
            self.scanned = 0;
        }
        out
    }

    /// True once an unterminated frame exceeded [`MAX_FRAME_BYTES`].
    pub fn overflowed(&self) -> bool {
        self.overflow
    }

    /// Remaining (unterminated) bytes.
    pub fn take_rest(&mut self) -> Vec<u8> {
        self.scanned = 0;
        std::mem::take(&mut self.buf)
    }
}

/// Incremental parser: feed arbitrary byte chunks, get complete frames.
#[derive(Debug, Default)]
pub struct SseParser {
    split: FrameSplitter,
}

impl SseParser {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, chunk: &[u8]) -> Vec<SseFrame> {
        self.split
            .push(chunk)
            .into_iter()
            .filter_map(|(len, raw)| parse_frame(&raw[..len]))
            .collect()
    }

    /// True once an unterminated frame exceeded [`MAX_FRAME_BYTES`].
    pub fn overflowed(&self) -> bool {
        self.split.overflowed()
    }

    /// Flush a trailing frame that was not terminated by a blank line.
    pub fn finish(&mut self) -> Option<SseFrame> {
        let raw = self.split.take_rest();
        if raw.iter().all(|b| b.is_ascii_whitespace()) {
            return None;
        }
        parse_frame(&raw)
    }
}

/// Parse one raw frame (without its blank-line separator).
pub fn parse_frame(raw: &[u8]) -> Option<SseFrame> {
    let text = String::from_utf8_lossy(raw);
    let mut event = None;
    let mut data: Vec<&str> = Vec::new();
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() || line.starts_with(':') {
            continue;
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        match field {
            "event" => event = Some(value.to_string()),
            "data" => data.push(value),
            _ => {}
        }
    }
    if event.is_none() && data.is_empty() {
        return None;
    }
    Some(SseFrame {
        event,
        data: data.join("\n"),
    })
}

/// Encode one SSE frame.
pub fn frame(event: Option<&str>, data: &str) -> Bytes {
    let mut s = String::with_capacity(data.len() + 32);
    if let Some(e) = event {
        s.push_str("event: ");
        s.push_str(e);
        s.push('\n');
    }
    for line in data.split('\n') {
        s.push_str("data: ");
        s.push_str(line);
        s.push('\n');
    }
    s.push('\n');
    Bytes::from(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_split_chunks_and_crlf() {
        let mut p = SseParser::new();
        assert!(p.push(b"event: a\nda").is_empty());
        let f = p.push(b"ta: {\"x\":1}\n\nevent: b\r\ndata: 2\r\n\r\n: comment\n\ndata: tail");
        assert_eq!(f.len(), 2);
        assert_eq!(f[0].event.as_deref(), Some("a"));
        assert_eq!(f[0].data, "{\"x\":1}");
        assert_eq!(f[1].data, "2");
        assert_eq!(p.finish().unwrap().data, "tail");
    }

    #[test]
    fn byte_by_byte_and_split_separators() {
        let input = b"data: a\n\ndata: b\r\n\r\nevent: x\ndata: c\n\n";
        let mut p = SseParser::new();
        let mut got = Vec::new();
        for b in input.iter() {
            got.extend(p.push(std::slice::from_ref(b)));
        }
        assert_eq!(
            got.iter().map(|f| f.data.as_str()).collect::<Vec<_>>(),
            vec!["a", "b", "c"]
        );
        assert!(p.finish().is_none());
    }

    #[test]
    fn unterminated_frame_is_bounded() {
        let mut p = SseParser::new();
        let big = vec![b'x'; 1024 * 1024];
        for _ in 0..(MAX_FRAME_BYTES / big.len() + 2) {
            assert!(p.push(&big).is_empty());
        }
        assert!(p.overflowed());
        assert!(p.finish().is_none());
    }

    #[test]
    fn splitter_returns_raw_frames() {
        let mut s = FrameSplitter::new();
        let mut out = s.push(b"data: 1\n\nda");
        out.extend(s.push(b"ta: 2\n\n"));
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].1, b"data: 1\n\n");
        assert_eq!(out[1].1, b"data: 2\n\n");
        assert_eq!(out[1].0, 7);
    }

    #[test]
    fn frame_roundtrip() {
        let b = frame(Some("x"), "1\n2");
        let mut p = SseParser::new();
        let f = p.push(&b);
        assert_eq!(f[0].data, "1\n2");
    }
}
