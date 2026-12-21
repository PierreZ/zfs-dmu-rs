use std::fmt;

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

impl From<zfs_dmu::Error> for Error {
    fn from(e: zfs_dmu::Error) -> Self {
        Error::Dmu(e)
    }
}
