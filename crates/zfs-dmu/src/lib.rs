//! Manipulate the ZFS DMU from Rust.
//!
//! The DMU (Data Management Unit) is the transactional object store at the
//! heart of ZFS: below it, the SPA turns blocks into redundant, checksummed,
//! copy-on-write I/O on vdevs; above it, the ZPL (POSIX filesystems) and
//! zvols (block devices) are "just" two ways of laying data out in DMU
//! objects. This crate lets you be a third one.
//!
//! It runs the real OpenZFS code in your process through `libzpool` (the
//! same library `ztest` and `zdb` use), on pools backed by plain files or
//! block devices. No kernel module and no root are needed, and pools created
//! here are ordinary ZFS pools that `zdb -e` can inspect.
//!
//! See `docs/dmu.md` in the repository for an explanation of the DMU itself.
//!
//! # Map
//!
//! * [`Pool`]: create, import, export and destroy pools; objsets, snapshots,
//!   clones and promote; listing ([`Pool::datasets`], [`Pool::snapshots`]),
//!   [`Pool::rollback`] and renames; native encryption
//!   ([`Pool::create_encrypted_objset`], [`Pool::load_key`]); dataset properties ([`Pool::set_property`]); send
//!   streams ([`Pool::send`], [`Pool::receive`]); vdev health and scrubs
//!   ([`Pool::vdev_tree`], [`Pool::scrub`]); attaching, replacing and adding
//!   disks ([`Pool::attach`], [`Pool::replace`], [`Pool::add_vdevs`],
//!   [`Pool::expand_raidz`], [`Pool::add_class_vdevs`]); pool
//!   checkpoints ([`Pool::checkpoint`], [`Pool::import_rewind_to_checkpoint`]).
//! * [`Objset`]: reads ([`Objset::read`], zero-copy [`Objset::with_block`]),
//!   [`Objset::object_info`], object and ZAP iteration, block tree traversal
//!   ([`Objset::traverse`]), change detection, the intent log
//!   ([`Objset::commit_log`]), system attributes ([`Objset::sa_setup`],
//!   [`Objset::sa_lookup`]).
//! * [`TxBuilder`] then [`Tx`]: declare holds, assign, then create objects
//!   and ZAPs, write ([`Tx::write`], [`Tx::write_logged`],
//!   [`Tx::modify_block`]), clone blocks ([`Tx::clone_range`]), free, update ZAPs, bonus buffers and system
//!   attributes ([`Tx::sa_update`]), commit.
//! * [`blocks`]: decoded block pointers. [`zap`]: ZAP entries.
//!   [`tunables`]: write throttle and txg tunables.
//! * [`sys`]: the raw libzpool bindings, for everything else.
//!
//! # Example
//!
//! ```no_run
//! use zfs_dmu::{ObjectType, Pool, ROOT_ZAP};
//!
//! # fn main() -> zfs_dmu::Result<()> {
//! let vdev = Pool::create_file_vdev("/tmp/zfs-dmu-demo.img", 256 << 20)?;
//! let pool = Pool::create("demo", &[vdev])?;
//! pool.create_objset("store")?;
//! let os = pool.open_objset("store")?;
//!
//! // 1. declare, 2. assign, 3. modify + commit.
//! let mut tx = os.tx();
//! tx.hold_new_object()
//!     .hold_new_object_write(0, 5)
//!     .hold_zap(ROOT_ZAP, true, Some("greeting"));
//! let mut tx = tx.assign()?;
//! let obj = tx.create_object(ObjectType::UINT8_DATA)?;
//! tx.write(obj, 0, b"hello")?;
//! tx.zap_add_u64(ROOT_ZAP, "greeting", obj)?;
//! tx.commit_sync();
//!
//! let obj = os.zap_lookup_u64(ROOT_ZAP, "greeting")?;
//! assert_eq!(os.read_vec(obj, 0, 5)?, b"hello");
//! # Ok(()) }
//! ```
//!
//! # Caveats
//!
//! * libzpool is a process-wide singleton: [`init`] boots it once, and it is
//!   never shut down. Pool names share one namespace per process.
//! * libzpool `abort()`s on internal inconsistencies (`VERIFY`). The safe
//!   API validates its inputs so that this cannot be triggered from safe
//!   code, as far as we know.
//! * Never open a pool here while the ZFS kernel module has it imported.
//! * libzpool has no stable ABI: the bindings are generated for the OpenZFS
//!   version found at build time (2.4.x is what the flake pins and tests).

#![warn(missing_docs)]

mod bclone;
pub mod blocks;
mod checkpoint;
mod crypto;
mod datasets;
mod error;
mod health;
mod objset;
mod pool;
mod props;
mod raidz;
mod ranges;
mod removal;
mod runtime;
mod sa;
mod send;
mod trim;
pub mod tunables;
mod tx;
mod types;
mod vdevs;
pub mod zap;
mod zil;

pub use bclone::CloneStats;
pub use blocks::{BlockPointer, Bookmark, Checksum, Compression, Dva, Visit};
pub use checkpoint::CheckpointStatus;
pub use crypto::{Encryption, WRAPPING_KEY_LEN};
pub use datasets::Snapshot;
pub use error::{Error, Result};
pub use health::{LeafProgress, ScanStatus, VdevStatus, VDEV_LABEL_START_SIZE};
pub use objset::{DatasetInfo, Objects, Objset};
pub use pool::{Layout, Pool, MIN_VDEV_SIZE, ROOT_ZAP};
pub use props::SETTABLE_PROPERTIES;
pub use raidz::{RaidzExpansion, RebuildStatus};
pub use removal::RemovalStatus;
pub use runtime::init;
pub use sa::{SaAttr, SaAttrDef, SaByteswap, SA_MASTER_KEY, SA_MAX_ATTR_LEN, SA_MAX_TOTAL_LEN};
pub use trim::LeafCommand;
pub use tx::{
    max_bonus_len, Tx, TxBuilder, DEFAULT_BLOCK_SIZE, MAX_ACCESS, MAX_ASSIGN_WAITS, MAX_BONUS_LEN,
    MAX_DNODE_SIZE, MAX_INDIRECT_SHIFT, MAX_OBJECT, MIN_INDIRECT_SHIFT, OBJECT_END,
};
pub use types::{ObjectInfo, ObjectType};
pub use vdevs::{ClassSpace, VdevClass};
pub use zap::{ZapEntries, ZapEntry, ZapValueInfo};

/// The raw bindings, for anything the safe API does not cover yet.
pub use zfs_dmu_sys as sys;
