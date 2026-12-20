//! Raw FFI bindings to the ZFS DMU, as exposed by OpenZFS's `libzpool`.
//!
//! `libzpool` is the ZFS kernel code (SPA, DSL, DMU, ZAP, ARC, ZIO…) compiled
//! as a regular userspace shared library, on top of a small emulation of the
//! kernel primitives. It is what `ztest`, `zdb` and `zhack` are built on, and
//! it lets a normal process create, import and manipulate pools stored on
//! files or block devices without the ZFS kernel module.
//!
//! The bindings are generated at build time by `bindgen` against the headers
//! of the OpenZFS found through `pkg-config` (`libzfs.pc`). Everything here
//! is `unsafe`, and most libzpool functions `abort()` the process on misuse
//! (`VERIFY`/`ASSERT`). Prefer the safe [`zfs-dmu`](https://docs.rs/zfs-dmu)
//! crate.
//!
//! Only the userspace build of OpenZFS is supported: do not mix these with a
//! pool that the ZFS kernel module has imported at the same time.

#![allow(non_upper_case_globals)]
#![allow(non_camel_case_types)]
#![allow(non_snake_case)]
#![allow(dead_code)]
#![allow(clippy::all)]
#![allow(unknown_lints)]
#![allow(unnecessary_transmutes)]

include!(concat!(env!("OUT_DIR"), "/bindings.rs"));

/// `DMU_NEW_OBJECT` from `sys/dmu.h`: hold a not-yet-allocated object in a tx.
pub const DMU_NEW_OBJECT: u64 = u64::MAX;
/// `DMU_OBJECT_END` from `sys/dmu.h`: "to the end of the object" for frees.
pub const DMU_OBJECT_END: u64 = u64::MAX;

unsafe extern "C" {
    /// Path of the pool cache file (`/etc/zfs/zpool.cache` by default).
    ///
    /// Declared in `sys/spa_impl.h`, which is not part of the installed
    /// headers. libzpool reads it in `kernel_init()` to learn about pools and
    /// writes it whenever a pool without `cachefile=none` changes. Set it
    /// *before* `kernel_init()`.
    pub static mut spa_config_path: *mut ::std::os::raw::c_char;
}
