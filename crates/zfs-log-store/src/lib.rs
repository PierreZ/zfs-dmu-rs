//! An append-only chunk store on the ZFS DMU.
//!
//! This is the storage engine at the bottom of a log system. It knows nothing
//! about files or streams. It stores *chunks*, which are created,
//! appended to, sealed, read at random and deleted as a whole.
//!
//! See `docs/log-store.md` in the repository for the design.
//!
//! * One chunk is one DMU object. Its bonus buffer holds the chunk's length,
//!   record count and sealed flag, updated in the same transaction as the
//!   data, so every synced transaction group is a consistent checkpoint.
//! * One append is one contiguous write of self-contained records (header,
//!   CRC, payload), also logged to the intent log. [`ChunkStore::sync`]
//!   makes it durable without waiting for a transaction group.
//! * [`ChunkStore::open`] recovers: the intent log is replayed, then each
//!   open chunk is scanned from its checkpointed length to find the records
//!   the checkpoint does not know about.
//!
//! # Example
//!
//! ```no_run
//! use zfs_dmu::Pool;
//! use zfs_log_store::{ChunkStore, Options};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let vdev = Pool::create_file_vdev("/tmp/log-store.img", 256 << 20)?;
//! let pool = Pool::create("logs", &[vdev])?;
//! let store = ChunkStore::create(&pool, "store", Options::default())?;
//!
//! let chunk = store.create_chunk()?;
//! let at = store.append(chunk, b"hello")?;
//! store.sync(chunk)?; // durable from here
//! assert_eq!(store.read(chunk, at)?, b"hello");
//!
//! store.seal(chunk)?; // immutable from here
//! store.delete(chunk)?; // space reclaimed as a whole
//! # Ok(()) }
//! ```

#![warn(missing_docs)]
#![forbid(unsafe_code)]

mod error;
mod frame;
mod replica;
mod store;
mod sums;

pub use error::{Error, Result};
pub use frame::HEADER_LEN;
pub use replica::{Entries, HealReport, Position, ReplicatedLog};
pub use store::{ChunkInfo, ChunkStore, Options, Records, Recovery, MAX_APPEND, MAX_CREATE};
pub use sums::BlockSums;

/// Identifies a chunk. Ids are allocated in increasing order and never
/// reused, even after the chunk is deleted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ChunkId(pub u64);

impl std::fmt::Display for ChunkId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}
