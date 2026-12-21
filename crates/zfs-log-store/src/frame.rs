//! The on-disk format of a record, and the scanner that walks a chunk.
//!
//! ```text
//! | magic: u32 | payload length: u32 | crc32: u32 | payload ... |
//! ```
//!
//! Integers are little-endian and records are packed. The CRC covers the
//! chunk id, the offset of the record in the chunk, the payload length and
//! the payload, so a valid record can only be found where it was written.

use zfs_dmu::Objset;

use crate::store::MAX_APPEND;
use crate::{ChunkId, Result};

/// Size of the header in front of each record, in bytes.
pub const HEADER_LEN: usize = 12;

const MAGIC: u32 = 0x4b4e_4843; // "CHNK"

const FIRST_READ: usize = 4 << 10;
const LARGEST_READ: usize = 1 << 20;

fn crc(chunk: ChunkId, offset: u64, payload: &[u8]) -> u32 {
    let mut h = crc32fast::Hasher::new();
    h.update(&chunk.0.to_le_bytes());
    h.update(&offset.to_le_bytes());
    h.update(&(payload.len() as u32).to_le_bytes());
    h.update(payload);
    h.finalize()
}

/// Append to `out` the frame of a record that goes at `offset` of `chunk`.
pub(crate) fn encode(out: &mut Vec<u8>, chunk: ChunkId, offset: u64, payload: &[u8]) {
    out.extend_from_slice(&MAGIC.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&crc(chunk, offset, payload).to_le_bytes());
    out.extend_from_slice(payload);
}

/// Payload length and CRC, if `header` can be a record header.
fn decode_header(header: &[u8]) -> Option<(usize, u32)> {
    let word = |i: usize| u32::from_le_bytes(header[i..i + 4].try_into().unwrap());
    let len = word(4) as usize;
    (word(0) == MAGIC && len <= MAX_APPEND - HEADER_LEN).then(|| (len, word(8)))
}

/// Reads the records of a chunk one after the other, with read-ahead.
pub(crate) struct Scanner {
    object: u64,
    chunk: ChunkId,
    pos: u64,
    limit: u64,
    buf: Vec<u8>,
    buf_start: u64,
    read_size: usize,
}

impl Scanner {
    /// Scan `object` from `pos`, never reading at or past `limit`.
    pub(crate) fn new(object: u64, chunk: ChunkId, pos: u64, limit: u64) -> Self {
        Scanner {
            object,
            chunk,
            pos,
            limit,
            buf: Vec::new(),
            buf_start: pos,
            read_size: FIRST_READ,
        }
    }

    /// Offset of the next record: the end of the last valid one.
    pub(crate) fn pos(&self) -> u64 {
        self.pos
    }

    /// The `len` bytes at the current position plus `skip`, or `None` if
    /// they go past the limit.
    fn bytes(&mut self, os: &Objset<'_>, skip: usize, len: usize) -> Result<Option<&[u8]>> {
        let start = self.pos + skip as u64;
        let end = start + len as u64;
        if end > self.limit {
            return Ok(None);
        }
        if start < self.buf_start || end > self.buf_start + self.buf.len() as u64 {
            let want = (len.max(self.read_size) as u64).min(self.limit - start) as usize;
            self.buf.resize(want, 0);
            // Nothing valid is buffered if the read fails half-way.
            let read = os.read(self.object, start, &mut self.buf);
            if read.is_err() {
                self.buf.clear();
            }
            read?;
            self.buf_start = start;
            self.read_size = (self.read_size * 4).min(LARGEST_READ);
        }
        let at = (start - self.buf_start) as usize;
        Ok(Some(&self.buf[at..at + len]))
    }

    /// The next record and its offset, or `None` if there is no valid record
    /// at the current position.
    pub(crate) fn next(&mut self, os: &Objset<'_>) -> Result<Option<(u64, Vec<u8>)>> {
        let (offset, chunk) = (self.pos, self.chunk);
        let Some((len, want)) = self.bytes(os, 0, HEADER_LEN)?.and_then(decode_header) else {
            return Ok(None);
        };
        let payload = match self.bytes(os, HEADER_LEN, len)? {
            Some(p) if crc(chunk, offset, p) == want => p.to_vec(),
            _ => return Ok(None),
        };
        self.pos += (HEADER_LEN + len) as u64;
        Ok(Some((offset, payload)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_round_trip() {
        let mut out = Vec::new();
        encode(&mut out, ChunkId(3), 4096, b"payload");
        let (len, sum) = decode_header(&out[..HEADER_LEN]).unwrap();
        assert_eq!(&out[HEADER_LEN..], b"payload");
        assert_eq!(len, 7);
        assert_eq!(sum, crc(ChunkId(3), 4096, b"payload"));
        // The same bytes are not valid anywhere else.
        assert_ne!(sum, crc(ChunkId(3), 4097, b"payload"));
        assert_ne!(sum, crc(ChunkId(4), 4096, b"payload"));
    }

    #[test]
    fn zeroes_and_huge_lengths_are_not_headers() {
        assert_eq!(decode_header(&[0; HEADER_LEN]), None);
        let mut h = MAGIC.to_le_bytes().to_vec();
        h.extend_from_slice(&u32::MAX.to_le_bytes());
        h.extend_from_slice(&[0; 4]);
        assert_eq!(decode_header(&h), None);
    }
}
