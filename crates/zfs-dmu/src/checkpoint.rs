//! Pool checkpoints (`zpool checkpoint`): a pool-wide undo point.
//!
//! A checkpoint saves the current uberblock and stops the pool from
//! reusing any block that was allocated at that moment: frees made after
//! it go to a separate *checkpoint space map* instead of becoming free
//! space. The pool can then be rewound to exactly that state at import time,
//! undoing everything since, including destroyed datasets. Discarding the
//! checkpoint releases the held blocks, in the background.
//!
//! While a checkpoint exists, attaching, detaching and splitting vdevs
//! (and removing them, or changing the pool GUID) are refused with
//! `ZFS_ERR_CHECKPOINT_EXISTS`: the rewind needs the vdevs the checkpointed
//! uberblock knows. Adding a top-level vdev is allowed.

use std::ffi::CString;
use std::path::Path;

use zfs_dmu_sys as sys;

use crate::error::{check, Result};
use crate::pool::Pool;

/// State of a pool's checkpoint (`pool_checkpoint_stat_t`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckpointStatus {
    /// `none`, `exists` or `discarding`.
    pub state: &'static str,
    /// When the checkpoint (or its discard) started, seconds since the
    /// epoch.
    pub start_time: u64,
    /// Space held by the checkpoint: blocks freed since it was taken, that
    /// cannot be reused while it exists.
    pub space: u64,
}

impl Pool {
    /// Take a checkpoint of the pool (`spa_checkpoint`). Fails with
    /// `ZFS_ERR_CHECKPOINT_EXISTS` if there already is one.
    pub fn checkpoint(&self) -> Result<()> {
        let name = CString::new(self.name()).expect("validated pool name");
        check("spa_checkpoint", unsafe {
            sys::spa_checkpoint(name.as_ptr())
        })
    }

    /// Discard the checkpoint (`spa_checkpoint_discard`): the blocks it
    /// holds are freed in the background; see [`Pool::wait_checkpoint_discarded`].
    pub fn discard_checkpoint(&self) -> Result<()> {
        let name = CString::new(self.name()).expect("validated pool name");
        check("spa_checkpoint_discard", unsafe {
            sys::spa_checkpoint_discard(name.as_ptr())
        })
    }

    /// The pool's checkpoint, if any.
    pub fn checkpoint_status(&self) -> CheckpointStatus {
        let mut pcs = sys::pool_checkpoint_stat_t::default();
        let rc = self.with_spa(|spa| unsafe { sys::spa_checkpoint_get_stats(spa, &mut pcs) });
        let state = match (rc, pcs.pcs_state as sys::checkpoint_state_t) {
            (0, sys::CS_CHECKPOINT_EXISTS) => "exists",
            (0, sys::CS_CHECKPOINT_DISCARDING) => "discarding",
            _ => "none",
        };
        CheckpointStatus {
            state,
            start_time: pcs.pcs_start_time,
            space: pcs.pcs_space,
        }
    }

    /// Wait until a discarded checkpoint is completely gone. The discard
    /// makes progress in txg syncs, so this keeps forcing them.
    pub fn wait_checkpoint_discarded(&self) {
        while self.checkpoint_status().state == "discarding" {
            self.sync();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// Import an exported pool rewound to its checkpoint
    /// (`zpool import --rewind-to-checkpoint`): every change made after the
    /// checkpoint is lost, and the checkpoint itself is consumed.
    pub fn import_rewind_to_checkpoint<P: AsRef<Path>>(
        name: &str,
        search_dirs: &[P],
    ) -> Result<Pool> {
        Pool::import_with_flags(name, search_dirs, sys::ZFS_IMPORT_CHECKPOINT as u64)
    }
}
