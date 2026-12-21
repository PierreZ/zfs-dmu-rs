//! A few libzpool tunables (the `zfs` kernel module parameters), for
//! experiments with the write throttle and txg timing.
//!
//! They are process-wide globals: changing one affects every pool open in
//! the process, immediately. libzpool reads them without locks, as the
//! kernel does for module parameters changed through sysfs.
//!
//! `zfs_dirty_data_sync_percent` (20: a txg sync starts early once dirty
//! data reaches 20% of [`dirty_data_max`]) is `static` in libzpool, so it
//! cannot be changed from here.

use zfs_dmu_sys as sys;

macro_rules! tunable {
    ($(#[$doc:meta])* $get:ident, $set:ident, $var:ident, $ty:ty) => {
        $(#[$doc])*
        pub fn $get() -> $ty {
        crate::runtime::init();
            // SAFETY: an aligned global, read like libzpool reads it.
            unsafe { std::ptr::read_volatile(std::ptr::addr_of!(sys::$var)) as $ty }
        }

        #[doc = concat!("Set the value returned by [`", stringify!($get), "`].")]
        pub fn $set(value: $ty) {
            crate::runtime::init();
            // SAFETY: an aligned global; libzpool tolerates concurrent
            // changes (it is a module parameter in the kernel).
            unsafe { std::ptr::write_volatile(std::ptr::addr_of_mut!(sys::$var), value as _) }
        }
    };
}

tunable!(
    /// Most dirty data the pool keeps in memory, in bytes
    /// (`zfs_dirty_data_max`, 10% of RAM by default). Transactions are
    /// delayed as dirty data approaches it, and wait when it is reached.
    dirty_data_max,
    set_dirty_data_max,
    zfs_dirty_data_max,
    u64
);
tunable!(
    /// Percentage of `dirty_data_max` past which every transaction is
    /// delayed a little, more as dirty data grows
    /// (`zfs_delay_min_dirty_percent`, 60 by default).
    delay_min_dirty_percent,
    set_delay_min_dirty_percent,
    zfs_delay_min_dirty_percent,
    u32
);
tunable!(
    /// Scale of the delay curve, in nanoseconds (`zfs_delay_scale`,
    /// 500000 by default): the delay at 80% dirty (halfway between the
    /// delay threshold and the maximum).
    delay_scale,
    set_delay_scale,
    zfs_delay_scale,
    u64
);
tunable!(
    /// Longest a txg stays open, in seconds (`zfs_txg_timeout`, 5 by
    /// default).
    txg_timeout,
    set_txg_timeout,
    zfs_txg_timeout,
    u32
);
