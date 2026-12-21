//! Pool health: per-vdev error counters (what `zpool status` shows) and
//! scrubs.
//!
//! Every block pointer carries the checksum of the block it points to, so
//! ZFS detects corruption on every read. When the block has another copy (a
//! mirror, `copies=2`, or the ditto copies of metadata), the read is served
//! from a good copy and the bad one is rewritten: *self-healing*. A scrub
//! reads every allocated block of the pool to do the same proactively.

use std::ffi::CStr;
use std::os::raw::c_char;
use std::ptr;

use zfs_dmu_sys as sys;

use crate::error::{check, Result};
use crate::pool::Pool;

/// Where data starts on a leaf vdev: the two front labels (256 KiB each)
/// and the 3.5 MiB boot area (`VDEV_LABEL_START_SIZE`). The offset in a
/// DVA is relative to this point, so on a file or disk vdev (or a mirror
/// child), the block lives at byte `VDEV_LABEL_START_SIZE + dva.offset`.
pub const VDEV_LABEL_START_SIZE: u64 = 4 << 20;

/// One vdev of the pool's vdev tree, with its error counters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VdevStatus {
    /// `root`, `mirror`, `file`, `disk`, ...
    pub kind: String,
    /// Path of a leaf vdev.
    pub path: Option<String>,
    /// The vdev's GUID (unique in the pool).
    pub guid: u64,
    /// The allocation class of a top-level vdev: `special`, `dedup` or
    /// `log` (`alloc_bias`), `None` for normal vdevs.
    pub class: Option<String>,
    /// `ONLINE`, `DEGRADED`, `FAULTED`, ...
    pub state: &'static str,
    /// Bytes allocated on this vdev (top-level vdevs only).
    pub allocated: u64,
    /// I/O errors on reads.
    pub read_errors: u64,
    /// I/O errors on writes.
    pub write_errors: u64,
    /// Blocks read from this vdev whose checksum did not match.
    pub checksum_errors: u64,
    /// Bytes rewritten on this vdev to repair it.
    pub self_healed_bytes: u64,
    /// Bytes read from this vdev since the pool was imported
    /// (`vs_bytes[ZIO_TYPE_READ]`).
    pub bytes_read: u64,
    /// Bytes written to this vdev since the pool was imported
    /// (`vs_bytes[ZIO_TYPE_WRITE]`).
    pub bytes_written: u64,
    /// Progress of the last manual TRIM of a leaf vdev ([`Pool::trim`]).
    pub trim: LeafProgress,
    /// Progress of the last initialization of a leaf vdev
    /// ([`Pool::initialize`]).
    pub initialize: LeafProgress,
    /// Child vdevs (the leaves of a mirror, the top-level vdevs of the root).
    pub children: Vec<VdevStatus>,
}

/// Progress of a per-leaf background operation: a manual TRIM or an
/// initialization (`vs_trim_*` / `vs_initialize_*` in `vdev_stat_t`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LeafProgress {
    /// `none`, `active`, `canceled`, `suspended` or `complete`.
    pub state: &'static str,
    /// Bytes of free space processed so far.
    pub bytes_done: u64,
    /// Free space to process (estimated when the operation started).
    pub bytes_estimate: u64,
}

impl LeafProgress {
    /// Is the operation running?
    pub fn is_active(&self) -> bool {
        self.state == "active"
    }
}

fn leaf_state(s: u64) -> &'static str {
    // vdev_trim_state_t and vdev_initializing_state_t share their values.
    match s as sys::vdev_trim_state_t {
        sys::VDEV_TRIM_NONE => "none",
        sys::VDEV_TRIM_ACTIVE => "active",
        sys::VDEV_TRIM_CANCELED => "canceled",
        sys::VDEV_TRIM_SUSPENDED => "suspended",
        sys::VDEV_TRIM_COMPLETE => "complete",
        _ => "unknown",
    }
}

impl VdevStatus {
    /// This vdev and all its descendants, depth first.
    pub fn walk(&self) -> Vec<&VdevStatus> {
        let mut out = vec![self];
        for c in &self.children {
            out.extend(c.walk());
        }
        out
    }

    /// The leaf vdevs (the ones with a path).
    pub fn leaves(&self) -> Vec<&VdevStatus> {
        self.walk()
            .into_iter()
            .filter(|v| v.children.is_empty())
            .collect()
    }
}

/// State of the last (or current) scrub or resilver (`pool_scan_stat_t`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ScanStatus {
    /// `none`, `scrub`, `resilver`, `errorscrub`.
    pub function: &'static str,
    /// `none`, `scanning`, `finished`, `canceled`.
    pub state: &'static str,
    /// Bytes the scan has to look at.
    pub to_examine: u64,
    /// Bytes checked so far.
    pub examined: u64,
    /// Bytes repaired (`zpool status`: "repaired ...").
    pub repaired: u64,
    /// Blocks that could not be repaired.
    pub errors: u64,
}

impl ScanStatus {
    /// Is a scan running?
    pub fn is_running(&self) -> bool {
        self.state == "scanning"
    }
}

pub(crate) fn state_name(s: u64) -> &'static str {
    match s as sys::vdev_state_t {
        sys::VDEV_STATE_CLOSED => "CLOSED",
        sys::VDEV_STATE_OFFLINE => "OFFLINE",
        sys::VDEV_STATE_REMOVED => "REMOVED",
        sys::VDEV_STATE_CANT_OPEN => "UNAVAIL",
        sys::VDEV_STATE_FAULTED => "FAULTED",
        sys::VDEV_STATE_DEGRADED => "DEGRADED",
        sys::VDEV_STATE_HEALTHY => "ONLINE",
        _ => "UNKNOWN",
    }
}

fn key(k: &[u8]) -> *const c_char {
    assert_eq!(k.last(), Some(&0));
    k.as_ptr() as *const c_char
}

unsafe fn lookup_str(nv: *mut sys::nvlist_t, k: &[u8]) -> Option<String> {
    let mut s: *const c_char = ptr::null();
    (sys::nvlist_lookup_string(nv, key(k), &mut s) == 0 && !s.is_null())
        .then(|| CStr::from_ptr(s).to_string_lossy().into_owned())
}

unsafe fn vdev_status(nv: *mut sys::nvlist_t) -> VdevStatus {
    let mut st = VdevStatus {
        kind: lookup_str(nv, sys::ZPOOL_CONFIG_TYPE).unwrap_or_default(),
        path: lookup_str(nv, sys::ZPOOL_CONFIG_PATH),
        class: lookup_str(nv, sys::ZPOOL_CONFIG_ALLOCATION_BIAS),
        guid: {
            let mut g = 0u64;
            sys::nvlist_lookup_uint64(nv, key(sys::ZPOOL_CONFIG_GUID), &mut g);
            g
        },
        state: "UNKNOWN",
        allocated: 0,
        read_errors: 0,
        write_errors: 0,
        checksum_errors: 0,
        self_healed_bytes: 0,
        bytes_read: 0,
        bytes_written: 0,
        trim: LeafProgress::default(),
        initialize: LeafProgress::default(),
        children: Vec::new(),
    };
    let mut arr: *mut u64 = ptr::null_mut();
    let mut n: sys::uint_t = 0;
    if sys::nvlist_lookup_uint64_array(nv, key(sys::ZPOOL_CONFIG_VDEV_STATS), &mut arr, &mut n) == 0
        && n as usize * 8 >= std::mem::size_of::<sys::vdev_stat_t>()
    {
        let vs = &*(arr as *const sys::vdev_stat_t);
        st.state = state_name(vs.vs_state);
        st.allocated = vs.vs_alloc;
        st.read_errors = vs.vs_read_errors;
        st.write_errors = vs.vs_write_errors;
        st.checksum_errors = vs.vs_checksum_errors;
        st.self_healed_bytes = vs.vs_self_healed;
        // enum zio_type: ZIO_TYPE_NULL, ZIO_TYPE_READ, ZIO_TYPE_WRITE, ...
        st.bytes_read = vs.vs_bytes[1];
        st.bytes_written = vs.vs_bytes[2];
        st.trim = LeafProgress {
            state: leaf_state(vs.vs_trim_state),
            bytes_done: vs.vs_trim_bytes_done,
            bytes_estimate: vs.vs_trim_bytes_est,
        };
        st.initialize = LeafProgress {
            state: leaf_state(vs.vs_initialize_state),
            bytes_done: vs.vs_initialize_bytes_done,
            bytes_estimate: vs.vs_initialize_bytes_est,
        };
    }
    let mut kids: *mut *mut sys::nvlist_t = ptr::null_mut();
    let mut nk: sys::uint_t = 0;
    if sys::nvlist_lookup_nvlist_array(nv, key(sys::ZPOOL_CONFIG_CHILDREN), &mut kids, &mut nk) == 0
    {
        for i in 0..nk as usize {
            st.children.push(vdev_status(*kids.add(i)));
        }
    }
    st
}

impl Pool {
    /// The vdev tree with its state and error counters, as `zpool status`
    /// shows it (`spa_get_stats`).
    pub fn vdev_tree(&self) -> Result<VdevStatus> {
        self.with_vdev_tree_nvlist(|tree| unsafe { vdev_status(tree) })
    }

    /// Run `f` on the `vdev_tree` nvlist of the pool's current config
    /// (`spa_get_stats`): the stats libzpool fills in there are gathered
    /// under the config lock.
    pub(crate) fn with_vdev_tree_nvlist<T>(
        &self,
        f: impl FnOnce(*mut sys::nvlist_t) -> T,
    ) -> Result<T> {
        let mut config: *mut sys::nvlist_t = ptr::null_mut();
        let name = std::ffi::CString::new(self.name()).expect("validated pool name");
        check("spa_get_stats", unsafe {
            sys::spa_get_stats(name.as_ptr(), &mut config, ptr::null_mut(), 0)
        })?;
        let out = unsafe {
            let mut tree: *mut sys::nvlist_t = ptr::null_mut();
            let rc = sys::nvlist_lookup_nvlist(config, key(sys::ZPOOL_CONFIG_VDEV_TREE), &mut tree);
            let out = if rc == 0 { Some(f(tree)) } else { None };
            sys::nvlist_free(config);
            out
        };
        out.ok_or_else(|| crate::Error::from_errno("spa_get_stats", 2))
    }

    /// Start a scrub: read and verify every allocated block, repairing the
    /// ones that have a good copy elsewhere (`spa_scan(POOL_SCAN_SCRUB)`).
    /// It runs in the background, in syncing context; see
    /// [`Pool::wait_scan`].
    pub fn scrub(&self) -> Result<()> {
        check(
            "spa_scan",
            self.with_spa(|spa| unsafe { sys::spa_scan(spa, sys::POOL_SCAN_SCRUB) }),
        )
    }

    /// Progress of the last scrub or resilver.
    pub fn scan_status(&self) -> ScanStatus {
        let mut ps = sys::pool_scan_stat_t::default();
        let rc = self.with_spa(|spa| unsafe { sys::spa_scan_get_stats(spa, &mut ps) });
        if rc != 0 {
            return ScanStatus {
                function: "none",
                state: "none",
                ..Default::default()
            };
        }
        ScanStatus {
            function: match ps.pss_func as sys::pool_scan_func_t {
                sys::POOL_SCAN_SCRUB => "scrub",
                sys::POOL_SCAN_RESILVER => "resilver",
                sys::POOL_SCAN_ERRORSCRUB => "errorscrub",
                _ => "none",
            },
            state: match ps.pss_state as sys::dsl_scan_state_t {
                sys::DSS_SCANNING => "scanning",
                sys::DSS_FINISHED => "finished",
                sys::DSS_CANCELED => "canceled",
                sys::DSS_ERRORSCRUBBING => "errorscrubbing",
                _ => "none",
            },
            to_examine: ps.pss_to_examine,
            examined: ps.pss_examined,
            repaired: ps.pss_processed,
            errors: ps.pss_errors,
        }
    }

    /// Wait for a running scrub or resilver to finish, and return its final
    /// status. Scans make progress in each txg sync, so this keeps forcing
    /// syncs instead of waiting for the txg timeout.
    pub fn wait_scan(&self) -> ScanStatus {
        loop {
            let st = self.scan_status();
            if !st.is_running() {
                return st;
            }
            self.sync();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}
