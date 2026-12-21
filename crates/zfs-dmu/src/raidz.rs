//! RAID-Z expansion (`zpool attach <raidz> <disk>`, OpenZFS 2.3).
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
