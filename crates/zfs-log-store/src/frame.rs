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

use crate::error::is_damage;
use crate::store::MAX_APPEND;
use crate::{ChunkId, Error, Result};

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

/// Check that `raw` is a sequence of whole records that belongs at `start` of
/// `chunk`, and count them.
pub(crate) fn count_records(chunk: ChunkId, start: u64, raw: &[u8]) -> Option<u64> {
    let (mut at, mut n) = (0, 0);
    while at < raw.len() {
        let (len, want) = decode_header(raw.get(at..at + HEADER_LEN)?)?;
        let payload = raw.get(at + HEADER_LEN..at + HEADER_LEN + len)?;
        if crc(chunk, start + at as u64, payload) != want {
            return None;
        }
        at += HEADER_LEN + len;
        n += 1;
    }
    Some(n)
}

/// What is at the current position of a [`Scanner`].
pub(crate) enum Step {
    /// A valid record, with its offset. The scanner moved past it.
    Record(u64, Vec<u8>),
    /// Something that is not a record.
    Garbage,
    /// A block that cannot be read back.
    Unreadable,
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
    unreadable_end: u64,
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
            unreadable_end: 0,
        }
    }

    /// End of the last unreadable block that [`Scanner::resync`] crossed.
    pub(crate) fn unreadable_end(&self) -> u64 {
        self.unreadable_end
    }

    /// Offset of the next record: the end of the last valid one.
    pub(crate) fn pos(&self) -> u64 {
        self.pos
    }

    /// The `len` bytes at the current position plus `skip`, or `None` if
    /// they go past the limit.
    fn bytes(
        &mut self,
        os: &Objset<'_>,
        skip: usize,
        len: usize,
    ) -> Result<Option<&[u8]>, zfs_dmu::Error> {
        let start = self.pos + skip as u64;
        let end = start + len as u64;
        if end > self.limit {
            return Ok(None);
        }
        if start < self.buf_start || end > self.buf_start + self.buf.len() as u64 {
            let ahead = (len.max(self.read_size) as u64).min(self.limit - start) as usize;
            self.buf_start = start;
            self.buf.resize(ahead, 0);
            let mut read = os.read(self.object, start, &mut self.buf);
            if read.as_ref().is_err_and(is_damage) && ahead > len {
                // Maybe the damage is only in the read-ahead.
                self.buf.truncate(len);
                read = os.read(self.object, start, &mut self.buf);
            }
            if let Err(e) = read {
                self.buf.clear();
                return Err(e);
            }
            self.read_size = (self.read_size * 4).min(LARGEST_READ);
        }
        let at = (start - self.buf_start) as usize;
        Ok(Some(&self.buf[at..at + len]))
    }

    /// Read what is at the current position.
    pub(crate) fn step(&mut self, os: &Objset<'_>) -> Result<Step> {
        match self.try_step(os) {
            Err(e) if is_damage(&e) => Ok(Step::Unreadable),
            r => Ok(r?),
        }
    }

    fn try_step(&mut self, os: &Objset<'_>) -> Result<Step, zfs_dmu::Error> {
        let (offset, chunk) = (self.pos, self.chunk);
        let Some((len, want)) = self.bytes(os, 0, HEADER_LEN)?.and_then(decode_header) else {
            return Ok(Step::Garbage);
        };
        let payload = match self.bytes(os, HEADER_LEN, len)? {
            Some(p) if crc(chunk, offset, p) == want => p.to_vec(),
            _ => return Ok(Step::Garbage),
        };
        self.pos += (HEADER_LEN + len) as u64;
        Ok(Step::Record(offset, payload))
    }

    /// Move to the next valid record after the current position, however far,
    /// or to the limit if there is none. Return whether there is one.
    ///
    /// A record is only valid at the offset it was written at, so a payload
    /// that contains a copy of some record is not mistaken for one.
    pub(crate) fn resync(&mut self, os: &Objset<'_>, block_size: u64) -> Result<bool> {
        let magic = MAGIC.to_le_bytes();
        let mut from = self.pos + 1;
        // The last bytes of the previous block, for a header across the two.
        let mut carry: Vec<u8> = Vec::new();
        while from < self.limit {
            let end = ((from / block_size + 1) * block_size).min(self.limit);
            let mut block = vec![0; (end - from) as usize];
            match os.read(self.object, from, &mut block) {
                Ok(()) => {}
                Err(e) if is_damage(&e) => {
                    carry.clear();
                    self.unreadable_end = end;
                    from = end;
                    continue;
                }
                Err(e) => return Err(e.into()),
            }
            let base = from - carry.len() as u64;
            carry.extend_from_slice(&block);
            for (i, w) in carry.windows(magic.len()).enumerate() {
                if w == magic {
                    let at = base + i as u64;
                    let mut probe = Scanner::new(self.object, self.chunk, at, self.limit);
                    if let Step::Record(..) = probe.step(os)? {
                        self.pos = at;
                        return Ok(true);
                    }
                }
            }
            carry.drain(..carry.len().saturating_sub(magic.len() - 1));
            from = end;
        }
        self.pos = self.limit;
        Ok(false)
    }

    /// The next record. Damage is an error, once: the scanner then goes on
    /// with the first valid record after it.
    pub(crate) fn next(&mut self, os: &Objset<'_>, block_size: u64) -> Result<(u64, Vec<u8>)> {
        let start = self.pos;
        match self.step(os)? {
            Step::Record(offset, payload) => Ok((offset, payload)),
            Step::Garbage | Step::Unreadable => {
                self.resync(os, block_size)?;
                Err(Error::Damaged(self.chunk, start..self.pos))
            }
        }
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
