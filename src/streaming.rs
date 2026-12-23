//! Incremental framing for server-sent events and newline-delimited JSON.
//!
//! The SSE decoder is extracted from zamsse `sse.rs`; the NDJSON decoder is new.

use crate::error::{Error, Result};
#[cfg(any(test, feature = "http"))]
use crate::provider::ProviderId;

/// Receives text deltas as they arrive.
pub type Sink<'a> = &'a mut (dyn FnMut(&str) + Send);

/// Server-sent-events decoder. Handles split UTF-8 / CRLF, comments and multi-line data.
#[derive(Default)]
pub struct Sse {
    line: Vec<u8>,
    data: Vec<u8>,
    skip_lf: bool,
}

impl Sse {
    /// Feed bytes. `event` receives each complete event's data payload and returns
    /// `Some` to stop (terminal event). `limit` bounds one line / event.
    pub fn push<T>(
        &mut self,
        bytes: &[u8],
        limit: usize,
        mut event: impl FnMut(&[u8]) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        let oversized = || Error::TooLarge {
            what: "stream event",
            limit,
        };
        for &byte in bytes {
            if std::mem::take(&mut self.skip_lf) && byte == b'\n' {
                continue;
            }
            if byte != b'\n' && byte != b'\r' {
                self.line.push(byte);
                if self.line.len() > limit {
                    return Err(oversized());
                }
                continue;
            }
            self.skip_lf = byte == b'\r';
            if self.line.is_empty() && !self.data.is_empty() {
                let output = event(self.data.trim_ascii_end());
                self.data.clear();
                if let Some(done) = output? {
                    return Ok(Some(done));
                }
            }
            if let Some(data) = self.line.strip_prefix(b"data:") {
                let data = data.strip_prefix(b" ").unwrap_or(data);
                if self.data.len().saturating_add(data.len()) >= limit {
                    return Err(oversized());
                }
                self.data.extend_from_slice(data);
                self.data.push(b'\n');
            }
            self.line.clear();
        }
        Ok(None)
    }
}

/// Newline-delimited JSON decoder (Ollama streaming).
#[derive(Default)]
pub struct Ndjson {
    buffer: Vec<u8>,
}

impl Ndjson {
    /// Feed bytes; `record` gets each non-blank line and returns `Some` to stop.
    pub fn push<T>(
        &mut self,
        bytes: &[u8],
        limit: usize,
        mut record: impl FnMut(&[u8]) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        self.buffer.extend_from_slice(bytes);
        let mut consumed = 0;
        while let Some(end) = self.buffer[consumed..].iter().position(|&b| b == b'\n') {
            let line = &self.buffer[consumed..consumed + end];
            consumed += end + 1;
            if !line.iter().all(u8::is_ascii_whitespace)
                && let Some(done) = record(line)?
            {
                return Ok(Some(done));
            }
        }
        self.buffer.drain(..consumed);
        if self.buffer.len() > limit {
            return Err(Error::TooLarge {
                what: "stream record",
                limit,
            });
        }
        Ok(None)
    }
}

/// Accumulates streamed text under a size limit while forwarding deltas to a sink.
#[cfg(any(test, feature = "http"))]
pub(crate) struct Collector<'a, 'b> {
    pub text: String,
    limit: usize,
    sink: Option<&'a mut (dyn FnMut(&str) + Send + 'b)>,
}

#[cfg(any(test, feature = "http"))]
impl<'a, 'b> Collector<'a, 'b> {
    pub fn new(limit: usize, sink: Option<&'a mut (dyn FnMut(&str) + Send + 'b)>) -> Self {
        Self {
            text: String::new(),
            limit,
            sink,
        }
    }

    pub fn push(&mut self, delta: &str) -> Result<()> {
        if delta.is_empty() {
            return Ok(());
        }
        if self.text.len().saturating_add(delta.len()) > self.limit {
            return Err(Error::TooLarge {
                what: "response",
                limit: self.limit,
            });
        }
        self.text.push_str(delta);
        if let Some(sink) = self.sink.as_deref_mut() {
            sink(delta);
        }
        Ok(())
    }
}

#[cfg(any(test, feature = "http"))]
pub(crate) fn malformed(provider: ProviderId) -> Error {
    Error::protocol(provider, "malformed stream event")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect(wire: &[u8], chunk: usize, limit: usize) -> Result<Vec<serde_json::Value>> {
        let mut sse = Sse::default();
        let mut events = Vec::new();
        for part in wire.chunks(chunk) {
            sse.push(part, limit, |data| {
                events
                    .push(serde_json::from_slice(data).map_err(|_| malformed(ProviderId::OpenAi))?);
                Ok(None::<()>)
            })?;
        }
        Ok(events)
    }

    #[test]
    fn frames_comments_multiline_data_and_split_crlf_and_utf8() {
        let wire = ": keepalive\r\n\r\ndata: {\"text\":\"café\",\r\ndata: \"done\":true}\r\n\r\n"
            .as_bytes();
        for chunk in [1, 2, 3, 100] {
            assert_eq!(
                collect(wire, chunk, 1024).unwrap(),
                [serde_json::json!({"text":"café","done":true})]
            );
        }
    }

    #[test]
    fn rejects_malformed_and_oversized_events() {
        assert!(matches!(
            collect(b"data: {nope\n\n", 4, 1024),
            Err(Error::Protocol { .. })
        ));
        assert!(matches!(
            collect(b"data: way too long for the limit\n\n", 4, 10),
            Err(Error::TooLarge { .. })
        ));
        let mut sse = Sse::default();
        assert!(sse.push(b"data: x\n", 8, |_| Ok(None::<()>)).is_ok());
        assert!(
            sse.push(b"data: long long\n", 8, |_| Ok(None::<()>))
                .is_err()
        );
    }

    #[test]
    fn incomplete_trailing_event_is_not_delivered() {
        assert!(collect(b"data: {\"a\":1}\n", 3, 64).unwrap().is_empty());
    }

    #[test]
    fn stops_at_the_terminal_event() {
        let mut sse = Sse::default();
        let out = sse.push(b"data: a\n\ndata: [DONE]\n\ndata: late\n\n", 64, |d| {
            Ok((d == b"[DONE]").then_some(()))
        });
        assert_eq!(out.unwrap(), Some(()));
    }

    #[test]
    fn ndjson_splits_records_across_chunks_and_bounds_partial_lines() {
        let mut nd = Ndjson::default();
        let mut seen = Vec::new();
        for part in [&b"{\"a\":1}\n\n{\"b\""[..], &b":2}\n"[..]] {
            nd.push(part, 64, |l| {
                seen.push(l.to_vec());
                Ok(None::<()>)
            })
            .unwrap();
        }
        assert_eq!(seen, [b"{\"a\":1}".to_vec(), b"{\"b\":2}".to_vec()]);
        assert!(
            Ndjson::default()
                .push(&[b'x'; 100], 10, |_| Ok(None::<()>))
                .is_err()
        );
    }

    #[test]
    fn collector_enforces_its_limit() {
        let mut got = String::new();
        let mut sink = |s: &str| got.push_str(s);
        let mut c = Collector::new(5, Some(&mut sink));
        c.push("abc").unwrap();
        assert!(c.push("def").is_err());
        drop(c);
        assert_eq!(got, "abc");
    }
}
