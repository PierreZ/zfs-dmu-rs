//! The process-wide libzpool "kernel".

use std::sync::Once;

use zfs_dmu_sys as sys;

static INIT: Once = Once::new();

/// A cache file path that can neither be read nor written (`/dev/null` is not
/// a directory), so libzpool never learns about, nor records, the pools of the
/// host's ZFS kernel module.
static NO_CACHEFILE: &std::ffi::CStr = c"/dev/null/zfs-dmu-rs/zpool.cache";

/// Boot the userspace ZFS kernel (`kernel_init(SPA_MODE_READ | SPA_MODE_WRITE)`).
///
/// This starts the ARC, the ZIO pipeline taskqs, the txg machinery and the
/// rest of the module state that the in-kernel ZFS sets up at `modprobe`
/// time. It is done once per process and never torn down: libzpool does not
/// support booting twice in the same process.
///
/// Before booting, the pool cache file is pointed at a path that cannot
/// exist, so the process starts with an empty pool namespace and never
/// touches `/etc/zfs/zpool.cache`. Pools are always found by scanning
/// directories (see [`crate::Pool::import`]).
///
/// You rarely need to call this yourself: every constructor in this crate
/// calls it first.
pub fn init() {
    INIT.call_once(|| unsafe {
        sys::spa_config_path = NO_CACHEFILE.as_ptr() as *mut _;
        sys::kernel_init((sys::SPA_MODE_READ | sys::SPA_MODE_WRITE) as i32);
    });
}
