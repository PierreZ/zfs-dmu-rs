//! Removing a top-level vdev (`zpool remove`).
//!
//! A block pointer is never rewritten in place, so ZFS cannot update the
//! DVAs that point at the vdev being removed. Instead, the removal copies
//! every allocated segment of that vdev to the others and records where
//! each one went, in an *indirect mapping*. The vdev then stays in the
//! vdev tree as an `indirect` vdev with no disk behind it: a read of an old
//! DVA goes through the mapping. Frees shrink the mapping over time (the
//! *obsolete* segments), and new writes never land there.

use std::path::Path;

use zfs_dmu_sys as sys;

use crate::error::{check, Error, Result};
use crate::pool::Pool;

/// State of the last (or current) device removal (`pool_removal_stat_t`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemovalStatus {
    /// `scanning` (copying), `finished` or `canceled`.
    pub state: &'static str,
    /// Index of the removed top-level vdev (its DVAs keep this number).
    pub vdev: u64,
    /// Bytes to copy off the vdev.
    pub to_copy: u64,
    /// Bytes copied so far.
    pub copied: u64,
    /// Memory used by the indirect mappings of every removed vdev.
    pub mapping_memory: u64,
}

impl RemovalStatus {
    /// Is the removal still copying?
    pub fn is_running(&self) -> bool {
        self.state == "scanning"
    }
}

impl Pool {
    /// Remove the top-level vdev that contains the leaf `member` (the whole
    /// mirror, for a mirror child), `zpool remove`. Normal, special and
    /// dedup vdevs are evacuated in the background ([`Pool::wait_removal`]);
    /// a log vdev is simply dropped once its log blocks are gone.
    ///
    /// libzpool refuses (with `EINVAL`) to remove anything when the pool
    /// has a RAID-Z or dRAID top-level vdev, or vdevs of different sector
    /// sizes; `EBUSY` while another removal runs or a resilver is needed,
    /// `ENOSPC` if the rest of the pool cannot hold the data, and
    /// `ZFS_ERR_CHECKPOINT_EXISTS` while the pool has a checkpoint.
    pub fn remove_vdev(&self, member: impl AsRef<Path>) -> Result<()> {
        const OP: &str = "spa_vdev_remove";
        let member = member.as_ref();
        let guid = self.leaf_guid(OP, member)?;
        let tree = self.vdev_tree()?;
        let top = tree
            .children
            .iter()
            .find(|t| t.walk().iter().any(|v| v.guid == guid))
            .ok_or_else(|| {
                Error::invalid(
                    OP,
                    format!("{} is not in a top-level vdev", member.display()),
                )
            })?;
        if tree
            .children
            .iter()
            .filter(|t| t.kind != "indirect" && t.kind != "hole")
            .count()
            < 2
        {
            return Err(Error::invalid(
                OP,
                "cannot remove the pool's only top-level vdev",
            ));
        }
        let top_guid = top.guid;
        check(
            OP,
            self.with_spa(|spa| unsafe {
                // spa_vdev_remove ASSERTs that the pool is writable.
                if sys::spa_writeable(spa) == 0 {
                    return 30; // EROFS
                }
                sys::spa_vdev_remove(spa, top_guid, 0)
            }),
        )
    }

    /// Stop the running removal (`zpool remove -s`). The data already
    /// copied is freed again and the vdev stays in service.
    pub fn cancel_removal(&self) -> Result<()> {
        check(
            "spa_vdev_remove_cancel",
            self.with_spa(|spa| unsafe { sys::spa_vdev_remove_cancel(spa) }),
        )
    }

    /// The pool's last device removal, if it ever had one.
    pub fn removal_status(&self) -> Option<RemovalStatus> {
        // Read from the stats config (`spa_get_stats`), which libzpool
        // fills under the config lock, rather than from the live spa.
        let prs = self
            .with_vdev_tree_nvlist(|root| unsafe {
                let mut arr: *mut u64 = std::ptr::null_mut();
                let mut n: sys::uint_t = 0;
                let rc = sys::nvlist_lookup_uint64_array(
                    root,
                    sys::ZPOOL_CONFIG_REMOVAL_STATS.as_ptr() as *const _,
                    &mut arr,
                    &mut n,
                );
                (rc == 0 && (n as usize) * 8 >= std::mem::size_of::<sys::pool_removal_stat_t>())
                    .then(|| *(arr as *const sys::pool_removal_stat_t))
            })
            .ok()
            .flatten()?;
        let state = match prs.prs_state as sys::dsl_scan_state_t {
            sys::DSS_SCANNING => "scanning",
            sys::DSS_FINISHED => "finished",
            sys::DSS_CANCELED => "canceled",
            _ => return None,
        };
        Some(RemovalStatus {
            state,
            vdev: prs.prs_removing_vdev,
            to_copy: prs.prs_to_copy,
            copied: prs.prs_copied,
            mapping_memory: prs.prs_mapping_memory,
        })
    }

    /// Wait until no removal is copying, and return the last one.
    pub fn wait_removal(&self) -> Option<RemovalStatus> {
        loop {
            let st = self.removal_status();
            if !matches!(st, Some(s) if s.is_running()) {
                // The vdev leaves the tree in the txg after the copy.
                self.sync();
                return self.removal_status();
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}
