//! RAID-Z expansion (`zpool attach <raidz> <disk>`, OpenZFS 2.3), and
//! dRAID's distributed spares with sequential rebuilds.
//!
//! A RAID-Z vdev of N disks can gain an (N+1)th disk. A background task
//! *reflows* every allocated sector onto the wider layout, one stripe at a
//! time, while the pool stays online. Data written before keeps its old
//! data-to-parity ratio: only blocks written afterwards use the wider
//! stripes.

use std::os::raw::c_char;
use std::path::Path;
use std::ptr;

use zfs_dmu_sys as sys;

use crate::error::{check, Error, Result};
use crate::pool::{cstr, leaf_nvlist, NvList, Pool};

/// Progress of the most recent RAID-Z expansion
/// (`pool_raidz_expand_stat_t`, what `zpool status` prints).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RaidzExpansion {
    /// `"scanning"` (reflowing), `"finished"` or `"canceled"`.
    pub state: &'static str,
    /// Index of the top-level vdev being expanded.
    pub vdev: u64,
    /// Bytes to move: what was allocated on the vdev.
    pub to_reflow: u64,
    /// Bytes moved so far.
    pub reflowed: u64,
    /// Waiting for a resilver to finish before going on.
    pub waiting_for_resilver: bool,
}

impl RaidzExpansion {
    /// Still reflowing?
    pub fn is_running(&self) -> bool {
        self.state == "scanning"
    }
}

fn key(k: &[u8]) -> *const c_char {
    k.as_ptr() as *const c_char
}

impl Pool {
    /// Add the disk `new` to the RAID-Z vdev that contains the disk `member`
    /// (`spa_vdev_attach` on the RAID-Z vdev itself). The vdev widens by one
    /// disk; the reflow runs in the background
    /// ([`Pool::wait_raidz_expansion`]). One expansion at a time, and not
    /// while a checkpoint exists.
    pub fn expand_raidz(&self, member: impl AsRef<Path>, new: impl AsRef<Path>) -> Result<()> {
        const OP: &str = "spa_vdev_attach";
        let member = member.as_ref();
        let tree = self.vdev_tree()?;
        let want = member.to_str();
        let raidz = tree
            .children
            .iter()
            .find(|top| {
                top.kind == "raidz" && top.children.iter().any(|c| c.path.as_deref() == want)
            })
            .ok_or_else(|| {
                Error::invalid(
                    OP,
                    format!(
                        "{} is not a disk of a RAID-Z vdev of this pool",
                        member.display()
                    ),
                )
            })?;
        let leaf = leaf_nvlist(OP, new.as_ref())?;
        let root = NvList::new();
        root.add_str(sys::ZPOOL_CONFIG_TYPE, cstr(sys::VDEV_TYPE_ROOT));
        root.add_nvlist_array(sys::ZPOOL_CONFIG_CHILDREN, std::slice::from_ref(&leaf));
        let guid = raidz.guid;
        check(
            OP,
            self.with_spa(|spa| unsafe { sys::spa_vdev_attach(spa, guid, root.0, 0, 0) }),
        )
    }

    /// The current or most recent RAID-Z expansion, if any.
    pub fn raidz_expansion(&self) -> Option<RaidzExpansion> {
        self.with_vdev_tree_nvlist(|tree| unsafe {
            let mut arr: *mut u64 = ptr::null_mut();
            let mut n: sys::uint_t = 0;
            let rc = sys::nvlist_lookup_uint64_array(
                tree,
                key(sys::ZPOOL_CONFIG_RAIDZ_EXPAND_STATS),
                &mut arr,
                &mut n,
            );
            if rc != 0 || (n as usize) * 8 < std::mem::size_of::<sys::pool_raidz_expand_stat_t>() {
                return None;
            }
            let p = &*(arr as *const sys::pool_raidz_expand_stat_t);
            Some(RaidzExpansion {
                state: match p.pres_state as sys::dsl_scan_state_t {
                    sys::DSS_SCANNING => "scanning",
                    sys::DSS_FINISHED => "finished",
                    sys::DSS_CANCELED => "canceled",
                    _ => "none",
                },
                vdev: p.pres_expanding_vdev,
                to_reflow: p.pres_to_reflow,
                reflowed: p.pres_reflowed,
                waiting_for_resilver: p.pres_waiting_for_resilver != 0,
            })
        })
        .ok()
        .flatten()
    }

    /// Wait until no RAID-Z expansion is running, and return the last one.
    pub fn wait_raidz_expansion(&self) -> Option<RaidzExpansion> {
        loop {
            let st = self.raidz_expansion();
            if !st.is_some_and(|s| s.is_running()) {
                return st;
            }
            self.sync();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}

/// Progress of a sequential rebuild (`vdev_rebuild_stat_t`): how a
/// distributed spare (or `zpool replace -s`) is filled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RebuildStatus {
    /// `"active"`, `"complete"` or `"canceled"`.
    pub state: &'static str,
    /// Allocated bytes scanned so far.
    pub scanned: u64,
    /// Bytes to scan in total.
    pub estimated: u64,
    /// Time spent rebuilding, in milliseconds.
    pub scan_time_ms: u64,
}

impl Pool {
    /// Replace the disk `failed` of a dRAID vdev by its distributed spare
    /// number `spare` (`zpool replace <pool> <disk> draid<p>-<top>-<spare>`).
    /// The spare is space reserved on every disk of the vdev, so the
    /// rebuild reads from and writes to all of them at once. It is a
    /// *sequential* rebuild ([`Pool::wait_rebuild`]): it copies allocated
    /// space in offset order without verifying checksums, and a scrub
    /// follows to verify.
    pub fn replace_with_distributed_spare(
        &self,
        failed: impl AsRef<Path>,
        spare: u8,
    ) -> Result<()> {
        const OP: &str = "spa_vdev_attach";
        let failed = failed.as_ref();
        let guid = self.leaf_guid(OP, failed)?;
        let tree = self.vdev_tree()?;
        let top = tree
            .children
            .iter()
            .position(|t| t.kind == "draid" && t.walk().iter().any(|v| v.guid == guid))
            .ok_or_else(|| {
                Error::invalid(
                    OP,
                    format!("{} is not a disk of a dRAID vdev", failed.display()),
                )
            })?;
        let (parity, nspares) = self.with_vdev_tree_nvlist(|root| unsafe {
            let mut kids: *mut *mut sys::nvlist_t = ptr::null_mut();
            let mut n: sys::uint_t = 0;
            let (mut p, mut s) = (0u64, 0u64);
            if sys::nvlist_lookup_nvlist_array(
                root,
                key(sys::ZPOOL_CONFIG_CHILDREN),
                &mut kids,
                &mut n,
            ) == 0
                && top < n as usize
            {
                let t = *kids.add(top);
                sys::nvlist_lookup_uint64(t, key(sys::ZPOOL_CONFIG_NPARITY), &mut p);
                sys::nvlist_lookup_uint64(t, key(sys::ZPOOL_CONFIG_DRAID_NSPARES), &mut s);
            }
            (p, s)
        })?;
        if u64::from(spare) >= nspares {
            return Err(Error::invalid(
                OP,
                format!(
                    "this dRAID vdev has {nspares} distributed spares, there is no spare {spare}"
                ),
            ));
        }
        let name = std::ffi::CString::new(format!("draid{parity}-{top}-{spare}")).unwrap();
        let leaf = NvList::new();
        leaf.add_str(sys::ZPOOL_CONFIG_TYPE, cstr(sys::VDEV_TYPE_DRAID_SPARE));
        leaf.add_str(sys::ZPOOL_CONFIG_PATH, &name);
        leaf.add_u64(sys::ZPOOL_CONFIG_IS_LOG, 0);
        let root = NvList::new();
        root.add_str(sys::ZPOOL_CONFIG_TYPE, cstr(sys::VDEV_TYPE_ROOT));
        root.add_nvlist_array(sys::ZPOOL_CONFIG_CHILDREN, std::slice::from_ref(&leaf));
        check(
            OP,
            self.with_spa(|spa| unsafe { sys::spa_vdev_attach(spa, guid, root.0, 1, 1) }),
        )
    }

    /// The sequential rebuild of the first top-level vdev that has one.
    pub fn rebuild_status(&self) -> Option<RebuildStatus> {
        self.with_vdev_tree_nvlist(|root| unsafe {
            let mut kids: *mut *mut sys::nvlist_t = ptr::null_mut();
            let mut n: sys::uint_t = 0;
            if sys::nvlist_lookup_nvlist_array(
                root,
                key(sys::ZPOOL_CONFIG_CHILDREN),
                &mut kids,
                &mut n,
            ) != 0
            {
                return None;
            }
            (0..n as usize).find_map(|i| {
                let mut arr: *mut u64 = ptr::null_mut();
                let mut len: sys::uint_t = 0;
                let rc = sys::nvlist_lookup_uint64_array(
                    *kids.add(i),
                    key(sys::ZPOOL_CONFIG_REBUILD_STATS),
                    &mut arr,
                    &mut len,
                );
                if rc != 0 || (len as usize) * 8 < std::mem::size_of::<sys::vdev_rebuild_stat_t>() {
                    return None;
                }
                let r = &*(arr as *const sys::vdev_rebuild_stat_t);
                let state = match r.vrs_state as sys::vdev_rebuild_state_t {
                    sys::VDEV_REBUILD_ACTIVE => "active",
                    sys::VDEV_REBUILD_COMPLETE => "complete",
                    sys::VDEV_REBUILD_CANCELED => "canceled",
                    _ => return None,
                };
                Some(RebuildStatus {
                    state,
                    scanned: r.vrs_bytes_scanned,
                    estimated: r.vrs_bytes_est,
                    scan_time_ms: r.vrs_scan_time_ms,
                })
            })
        })
        .ok()
        .flatten()
    }

    /// Wait until no sequential rebuild is running, and return the last one.
    pub fn wait_rebuild(&self) -> Option<RebuildStatus> {
        self.sync();
        loop {
            let st = self.rebuild_status();
            if !matches!(st, Some(s) if s.state == "active") {
                return st;
            }
            self.sync();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}
