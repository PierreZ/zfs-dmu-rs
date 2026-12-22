use std::fmt;
use std::ops::Range;

use crate::ChunkId;

/// Result alias used throughout the crate.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Why a store operation failed.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// The DMU refused the operation, or an I/O failed.
    Dmu(zfs_dmu::Error),
    /// No such chunk, or it was deleted.
    NoChunk(ChunkId),
    /// The chunk is sealed: it does not accept appends any more.
    Sealed(ChunkId),
    /// The append does not fit in the chunk. Seal it and use another one.
    ChunkFull(ChunkId),
    /// No valid record starts at this offset of the chunk.
    NoRecord(ChunkId, u64),
    /// These bytes of the chunk are lost: a block could not be read back
    /// (and the pool has no other copy), or a record does not match its CRC.
    /// The range starts and ends at record boundaries. See
    /// [`ChunkStore::repair`](crate::ChunkStore::repair).
    Damaged(ChunkId, Range<u64>),
    /// The chunk ends at this offset, not where the append was meant to go.
    WrongOffset(ChunkId, u64),
    /// Not enough replicas to go on: `have` of the `need` copies.
    NotEnoughCopies {
        /// Replicas that did it.
        have: usize,
        /// Replicas it takes.
        need: usize,
    },
    /// Replicas sealed this chunk at different lengths, and there is no
    /// majority: more replicas are needed to tell which one is right.
    Conflict(ChunkId),
    /// An argument is out of range.
    Invalid(&'static str),
    /// The objset is not a chunk store, or its metadata makes no sense.
    Format(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Dmu(e) => e.fmt(f),
            Error::NoChunk(c) => write!(f, "chunk {c} does not exist"),
            Error::Sealed(c) => write!(f, "chunk {c} is sealed"),
            Error::ChunkFull(c) => write!(f, "chunk {c} is full"),
            Error::NoRecord(c, off) => write!(f, "no valid record at offset {off} of chunk {c}"),
            Error::Damaged(c, r) => {
                write!(f, "bytes {} to {} of chunk {c} are damaged", r.start, r.end)
            }
            Error::WrongOffset(c, len) => write!(f, "chunk {c} ends at offset {len}"),
            Error::NotEnoughCopies { have, need } => {
                write!(f, "{have} replicas out of the {need} needed")
            }
            Error::Conflict(c) => write!(f, "replicas disagree on where chunk {c} ends"),
            Error::Invalid(what) => write!(f, "invalid argument: {what}"),
            Error::Format(what) => write!(f, "not a valid chunk store: {what}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Dmu(e) => Some(e),
            _ => None,
        }
    }
}

/// Is this error a block that cannot be read back, as opposed to a misuse or
/// a full pool?
pub(crate) fn is_damage(e: &zfs_dmu::Error) -> bool {
    const EIO: i32 = 5;
    is_rot(e) || e.errno() == EIO
}

/// Is this error a checksum mismatch: the block was read, and is wrong? An
/// I/O error may go away, this will not.
pub(crate) fn is_rot(e: &zfs_dmu::Error) -> bool {
    const ECKSUM: i32 = 52; // EBADE
    e.errno() == ECKSUM
}

impl From<zfs_dmu::Error> for Error {
    fn from(e: zfs_dmu::Error) -> Self {
        Error::Dmu(e)
    }
}
