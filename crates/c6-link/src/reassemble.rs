//! Putting chunked messages back together.

use std::collections::HashMap;

use c6_proto::LinkChunk;

/// Partial messages by stream id. Pieces of one stream arrive in order (one
/// flow, one HTTP/2 stream); pieces of different streams interleave.
#[derive(Default)]
pub struct Reassembler {
    partial: HashMap<u64, Vec<u8>>,
    bytes: usize,
    max: usize,
}

/// More partial data than the largest message allows: a broken peer.
#[derive(Debug)]
pub struct TooLarge;

impl std::fmt::Display for TooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("chunked messages exceed the message size limit")
    }
}

impl std::error::Error for TooLarge {}

impl Reassembler {
    /// `max`: the most partial bytes held at once (the message size limit
    /// times the streams that may interleave).
    pub fn new(max: usize) -> Self {
        Self { partial: HashMap::new(), bytes: 0, max }
    }

    /// Adds a piece; returns the whole encoded message once its last piece arrives.
    pub fn push(&mut self, chunk: LinkChunk) -> Result<Option<Vec<u8>>, TooLarge> {
        self.bytes += chunk.data.len();
        if self.bytes > self.max {
            return Err(TooLarge);
        }
        let buf = self.partial.entry(chunk.stream_id).or_default();
        buf.extend_from_slice(&chunk.data);
        if !chunk.last {
            return Ok(None);
        }
        let whole = self.partial.remove(&chunk.stream_id).unwrap_or_default();
        self.bytes -= whole.len();
        Ok(Some(whole))
    }
}
