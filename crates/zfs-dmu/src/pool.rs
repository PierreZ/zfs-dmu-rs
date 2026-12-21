//! Storage pools (the SPA layer).

use std::ffi::{CStr, CString};
use std::fs::OpenOptions;
use std::os::raw::{c_char, c_int, c_void};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr;

use zfs_dmu_sys as sys;

use crate::error::{check, Error, Result};
use crate::objset::Objset;
use crate::runtime;

/// Smallest vdev ZFS accepts (`SPA_MINDEVSIZE`, 64 MiB).
pub const MIN_VDEV_SIZE: u64 = sys::SPA_MINDEVSIZE as u64;

/// Object number of the root ZAP that [`Pool::create_objset`] puts in every
/// objset it creates. It plays the role the master node plays for ZPL: a
/// well-known entry point from which every other object can be found again.
pub const ROOT_ZAP: u64 = 1;

/// How the vdevs of a new pool are arranged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Layout {
    /// Every vdev is its own top-level vdev; data is striped across them.
    #[default]
    Stripe,
    /// One top-level mirror holding every vdev.
    Mirror,
    /// One top-level RAID-Z vdev holding every vdev, with `parity` (1 to 3)
    /// disks' worth of parity: any `parity` disks can fail. Needs at least
    /// `parity + 1` vdevs.
    Raidz {
        /// 1 (`raidz1`), 2 (`raidz2`) or 3 (`raidz3`).
        parity: u8,
    },
    /// One top-level dRAID vdev (`draid<parity>:<data>d:<spares>s`):
    /// fixed-width redundancy groups of `data + parity` sectors, rotated
    /// over every disk, plus `spares` disks' worth of distributed spare
    /// space. Needs at least `data + parity + spares` vdevs (at most 255).
    Draid {
        /// 1 to 3.
        parity: u8,
        /// Data disks per redundancy group (at least 1).
        data: u8,
        /// Distributed spares (0 to 100).
        spares: u8,
    },
}

/// An imported storage pool.
///
/// Dropping a `Pool` exports it (best effort, errors are ignored): every dirty
/// transaction group is written out and the vdev labels are marked as
/// exported, so the pool can be imported again later by this or another
/// process (or by `zpool import -d <dir>`). Call [`Pool::export`] to see the
/// error, or [`Pool::destroy`] to destroy the pool instead.
///
/// Pool names live in a process-wide namespace: two `Pool`s with the same
/// name cannot be imported at the same time.
#[derive(Debug)]
pub struct Pool {
    name: CString,
    exported: bool,
}

// The SPA is fully thread-safe: it is the kernel's.
unsafe impl Send for Pool {}
unsafe impl Sync for Pool {}

impl Pool {
    /// Create a sparse file usable as a file vdev.
    ///
    /// `size` must be at least [`MIN_VDEV_SIZE`]. The file must not exist yet.
    pub fn create_file_vdev(path: impl AsRef<Path>, size: u64) -> Result<PathBuf> {
        let path = path.as_ref();
        if size < MIN_VDEV_SIZE {
            return Err(Error::invalid(
                "create_file_vdev",
                format!("a vdev must be at least {MIN_VDEV_SIZE} bytes"),
            ));
        }
        let f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|e| io_err("create_file_vdev", e))?;
        f.set_len(size).map_err(|e| io_err("create_file_vdev", e))?;
        std::path::absolute(path).map_err(|e| io_err("create_file_vdev", e))
    }

    /// Create a new pool striped over `vdevs` (files or block devices).
    ///
    /// Paths must be absolute: they are recorded in the vdev labels.
    /// The pool is created with `cachefile=none`.
    pub fn create<P: AsRef<Path>>(name: &str, vdevs: &[P]) -> Result<Pool> {
        Self::create_with_layout(name, vdevs, Layout::Stripe)
    }

    /// Create a new pool, choosing how vdevs are arranged.
    pub fn create_with_layout<P: AsRef<Path>>(
        name: &str,
        vdevs: &[P],
        layout: Layout,
    ) -> Result<Pool> {
        runtime::init();
        let cname = pool_name("spa_create", name)?;
        let root = vdev_root("spa_create", vdevs, layout)?;

        let props = no_cachefile_props();
        // Like `zpool create`: enable every feature this libzpool knows
        // (lz4, embedded_data, large_blocks, spacemap_v2, ...). Without
        // them spa_create makes a pool with only the legacy behaviours.
        unsafe {
            let table = &*ptr::addr_of!(sys::spa_feature_table);
            for f in table.iter() {
                let uname = CStr::from_ptr(f.fi_uname).to_string_lossy();
                let key = CString::new(format!("feature@{uname}")).unwrap();
                sys::fnvlist_add_uint64(props.0, key.as_ptr(), 0);
            }
        }
        check("spa_create", unsafe {
            sys::spa_create(
                cname.as_ptr(),
                root.0,
                props.0,
                ptr::null_mut(),
                ptr::null_mut(),
            )
        })?;
        Ok(Pool {
            name: cname,
            exported: false,
        })
    }

    /// Import an exported pool by scanning `search_dirs` for its vdevs.
    ///
    /// This is `zpool import -d <dir> <name>`: every file or block device in
    /// the directories is probed for ZFS labels. If the ZFS kernel module is
    /// loaded and already has a pool with this name imported, the import is
    /// refused.
    pub fn import<P: AsRef<Path>>(name: &str, search_dirs: &[P]) -> Result<Pool> {
        Self::import_with_flags(name, search_dirs, sys::ZFS_IMPORT_NORMAL as u64)
    }

    pub(crate) fn import_with_flags<P: AsRef<Path>>(
        name: &str,
        search_dirs: &[P],
        flags: u64,
    ) -> Result<Pool> {
        runtime::init();
        let cname = pool_name("spa_import", name)?;
        if search_dirs.is_empty() {
            return Err(Error::invalid(
                "zpool_find_config",
                "no directory to search",
            ));
        }
        let dirs: Vec<CString> = search_dirs
            .iter()
            .map(|d| path_cstring("zpool_find_config", d.as_ref()))
            .collect::<Result<_>>()?;
        let mut dir_ptrs: Vec<*mut c_char> = dirs.iter().map(|d| d.as_ptr() as *mut _).collect();

        let mut args = sys::importargs_t {
            path: dir_ptrs.as_mut_ptr(),
            paths: dir_ptrs.len() as c_int,
            poolname: cname.as_ptr(),
            ..Default::default()
        };
        let mut handle = sys::libpc_handle_t {
            lpc_ops: &CONFIG_OPS,
            lpc_printerr: 0,
            ..Default::default()
        };
        let mut config: *mut sys::nvlist_t = ptr::null_mut();
        let rc =
            unsafe { sys::zpool_find_config(&mut handle, cname.as_ptr(), &mut config, &mut args) };
        if rc != 0 {
            let desc = unsafe { CStr::from_ptr(sys::libpc_error_description(&mut handle)) };
            return Err(Error::from_errno("zpool_find_config", rc)
                .with_detail(desc.to_string_lossy().into_owned()));
        }
        let config = NvList(config);
        // libzutil also returns destroyed pools (`zpool import -D` filters
        // them in the command itself): treat them as absent.
        let mut state = 0u64;
        let rc = unsafe {
            sys::nvlist_lookup_uint64(config.0, cstr_ptr(sys::ZPOOL_CONFIG_POOL_STATE), &mut state)
        };
        if rc == 0 && state == sys::POOL_STATE_DESTROYED as u64 {
            return Err(
                Error::from_errno("zpool_find_config", crate::error::libc_errno::ENOENT)
                    .with_detail(format!("pool {name:?} was destroyed")),
            );
        }
        let props = no_cachefile_props();
        check("spa_import", unsafe {
            sys::spa_import(cname.as_ptr() as *mut _, config.0, props.0, flags)
        })?;
        Ok(Pool {
            name: cname,
            exported: false,
        })
    }

    /// The pool name.
    pub fn name(&self) -> &str {
        self.name.to_str().expect("pool names are validated UTF-8")
    }

    /// The pool GUID.
    pub fn guid(&self) -> u64 {
        self.with_spa(|spa| unsafe { sys::spa_guid(spa) })
    }

    /// The last transaction group written to disk.
    pub fn last_synced_txg(&self) -> u64 {
        self.with_spa(|spa| unsafe { sys::spa_last_synced_txg(spa) })
    }

    /// Bytes allocated on the pool's vdevs (`metaslab_class_get_alloc` over
    /// the normal, special and dedup allocation classes), as of the last
    /// synced txg. Unlike a dataset's `used`, this sees dedup: a block
    /// referenced three times is allocated once.
    pub fn allocated_bytes(&self) -> u64 {
        self.with_spa(|spa| unsafe {
            sys::metaslab_class_get_alloc(sys::spa_normal_class(spa))
                + sys::metaslab_class_get_alloc(sys::spa_special_class(spa))
                + sys::metaslab_class_get_alloc(sys::spa_dedup_class(spa))
        })
    }

    /// Size of the pool's usable space in bytes (`spa_get_dspace`).
    pub fn capacity_bytes(&self) -> u64 {
        self.with_spa(|spa| unsafe { sys::spa_get_dspace(spa) })
    }

    /// Pool-wide dedup ratio, in percent (`zpool list`'s DEDUP column × 100;
    /// 100 when nothing is deduplicated).
    pub fn dedup_ratio_percent(&self) -> u64 {
        self.with_spa(|spa| unsafe { sys::ddt_get_pool_dedup_ratio(spa) })
    }

    /// Stop writing transaction groups to the disk, for good
    /// (`spa_freeze`). They still go through their states, and look synced,
    /// but only the intent log is written.
    ///
    /// This is for crash tests, like those of `ztest`: whatever happens
    /// after this is only on disk if [`Objset::commit_log`] put it in the
    /// log. The process must then die without exporting the pool.
    pub fn freeze(&self) {
        self.with_spa(|spa| unsafe { sys::spa_freeze(spa) })
    }

    /// Wait until everything committed so far is on disk.
    pub fn sync(&self) {
        self.with_spa(|spa| unsafe { sys::txg_wait_synced(sys::spa_get_dsl(spa), 0) })
    }

    /// A `Pool` for a pool libzpool has just imported under `name`.
    pub(crate) fn imported(name: CString) -> Pool {
        Pool {
            name,
            exported: false,
        }
    }

    pub(crate) fn with_spa<T>(&self, f: impl FnOnce(*mut sys::spa_t) -> T) -> T {
        let tag = self as *const Self as *const c_void;
        let mut spa = ptr::null_mut();
        // Cannot fail: the pool is imported for as long as `self` lives.
        let rc = unsafe { sys::spa_open(self.name.as_ptr(), &mut spa, tag) };
        assert_eq!(rc, 0, "spa_open on an imported pool failed");
        let out = f(spa);
        unsafe { sys::spa_close(spa, tag) };
        out
    }

    /// Full dataset name for `name` inside this pool (`""` is the pool's root
    /// dataset).
    pub(crate) fn dataset_name(&self, op: &'static str, name: &str) -> Result<CString> {
        let full = if name.is_empty() {
            self.name().to_owned()
        } else {
            format!("{}/{}", self.name(), name)
        };
        // entity_namecheck accepts datasets, snapshots and bookmarks.
        namecheck(op, "dataset", sys::entity_namecheck, &full)
    }

    pub(crate) fn filesystem_name(&self, op: &'static str, name: &str) -> Result<CString> {
        // dataset_namecheck also accepts "ds@snap"; a filesystem name
        // has neither a snapshot nor a bookmark part.
        if name.contains(['@', '#']) {
            return Err(Error::invalid(
                op,
                format!("{name:?} is a snapshot or bookmark, not a dataset"),
            ));
        }
        let full = self.dataset_name(op, name)?;
        namecheck(
            op,
            "dataset",
            sys::dataset_namecheck,
            full.to_str().unwrap(),
        )
    }

    /// Create a new objset (a dataset of type `DMU_OST_OTHER`, i.e. a raw
    /// object store that no ZPL or zvol code will interpret) named
    /// `<pool>/<name>`.
    ///
    /// `name` must be a direct child of the pool's root dataset: `OTHER`
    /// objsets cannot have children (`ZFS_ERR_WRONG_PARENT`).
    ///
    /// The objset is created with a ZAP at object [`ROOT_ZAP`] (created in the
    /// same transaction group as the objset itself), so you always have a
    /// place to record where your other objects are.
    pub fn create_objset(&self, name: &str) -> Result<()> {
        if name.is_empty() {
            return Err(Error::invalid(
                "dmu_objset_create",
                "the root dataset already exists",
            ));
        }
        let full = self.filesystem_name("dmu_objset_create", name)?;
        check("dmu_objset_create", unsafe {
            sys::dmu_objset_create(
                full.as_ptr(),
                sys::DMU_OST_OTHER,
                0,
                ptr::null_mut(),
                Some(create_root_zap),
                ptr::null_mut(),
            )
        })
    }

    /// Open (own) the objset `<pool>/<name>` for reading and writing.
    ///
    /// Owning is exclusive: a second `open_objset` of the same objset fails
    /// with `EBUSY` until the first [`Objset`] is dropped.
    pub fn open_objset(&self, name: &str) -> Result<Objset<'_>> {
        let full = self.dataset_name("dmu_objset_own", name)?;
        Objset::own(self, full, false)
    }

    /// Open the objset `<pool>/<name>` read-only. Snapshots
    /// (`"dataset@snap"`) can only be opened this way.
    pub fn open_objset_readonly(&self, name: &str) -> Result<Objset<'_>> {
        let full = self.dataset_name("dmu_objset_own", name)?;
        Objset::own(self, full, true)
    }

    /// Take a snapshot `<pool>/<dataset>@<snapshot>`.
    ///
    /// Thanks to copy-on-write this is O(1): the snapshot keeps the current
    /// root block pointer of the objset, and blocks it references are no
    /// longer freed when the live objset overwrites them.
    pub fn snapshot(&self, dataset: &str, snapshot: &str) -> Result<()> {
        let fs = self.filesystem_name("dmu_objset_snapshot_one", dataset)?;
        namecheck(
            "dmu_objset_snapshot_one",
            "snapshot",
            sys::snapshot_namecheck,
            &format!("{}@{snapshot}", fs.to_str().unwrap()),
        )?;
        let snap = CString::new(snapshot).unwrap();
        check("dmu_objset_snapshot_one", unsafe {
            sys::dmu_objset_snapshot_one(fs.as_ptr(), snap.as_ptr())
        })
    }

    /// Create the objset `<pool>/<clone>` as a writable clone of the
    /// snapshot `<pool>/<dataset>@<snapshot>`: it starts out sharing every
    /// block with the snapshot (O(1), no copy), and diverges as it is
    /// written. The snapshot cannot be destroyed while the clone exists,
    /// unless the clone is [promoted](Pool::promote).
    pub fn clone_snapshot(&self, dataset: &str, snapshot: &str, clone: &str) -> Result<()> {
        let origin = self.dataset_name("dsl_dataset_clone", &format!("{dataset}@{snapshot}"))?;
        namecheck(
            "dsl_dataset_clone",
            "snapshot",
            sys::snapshot_namecheck,
            origin.to_str().unwrap(),
        )?;
        let target = self.filesystem_name("dsl_dataset_clone", clone)?;
        check("dsl_dataset_clone", unsafe {
            sys::dsl_dataset_clone(target.as_ptr(), origin.as_ptr())
        })
    }

    /// Promote the clone `<pool>/<clone>`: the snapshots it was cloned from
    /// (and the ones before) move to the clone, which becomes the origin,
    /// and the original dataset becomes a clone of it. This is what makes it
    /// possible to destroy the original dataset afterwards.
    pub fn promote(&self, clone: &str) -> Result<()> {
        let name = self.filesystem_name("dsl_dataset_promote", clone)?;
        let mut conflict = [0 as c_char; 256];
        let rc = unsafe { sys::dsl_dataset_promote(name.as_ptr(), conflict.as_mut_ptr()) };
        if rc != 0 {
            let c = unsafe { CStr::from_ptr(conflict.as_ptr()) };
            let e = Error::from_errno("dsl_dataset_promote", rc);
            return Err(if c.to_bytes().is_empty() {
                e
            } else {
                e.with_detail(format!("conflicting snapshot {}", c.to_string_lossy()))
            });
        }
        Ok(())
    }

    /// Destroy the objset `<pool>/<name>` (it must have no snapshots and not
    /// be open).
    pub fn destroy_objset(&self, name: &str) -> Result<()> {
        if name.is_empty() {
            return Err(Error::invalid(
                "dsl_destroy_head",
                "cannot destroy the root dataset",
            ));
        }
        let full = self.filesystem_name("dsl_destroy_head", name)?;
        check("dsl_destroy_head", unsafe {
            sys::dsl_destroy_head(full.as_ptr())
        })
    }

    /// Destroy the snapshot `<pool>/<dataset>@<snapshot>`.
    pub fn destroy_snapshot(&self, dataset: &str, snapshot: &str) -> Result<()> {
        let full = self.dataset_name("dsl_destroy_snapshot", &format!("{dataset}@{snapshot}"))?;
        namecheck(
            "dsl_destroy_snapshot",
            "snapshot",
            sys::snapshot_namecheck,
            full.to_str().unwrap(),
        )?;
        check("dsl_destroy_snapshot", unsafe {
            sys::dsl_destroy_snapshot(full.as_ptr(), 0)
        })
    }

    /// Export the pool, reporting errors (see the type-level docs).
    pub fn export(mut self) -> Result<()> {
        self.exported = true;
        check("spa_export", unsafe {
            sys::spa_export(self.name.as_ptr(), ptr::null_mut(), 0, 0)
        })
    }

    /// Destroy the pool. Its vdevs are left in place but their labels are
    /// marked as destroyed.
    pub fn destroy(mut self) -> Result<()> {
        self.exported = true;
        check("spa_destroy", unsafe {
            sys::spa_destroy(self.name.as_ptr())
        })
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        if !self.exported {
            unsafe {
                sys::spa_export(self.name.as_ptr(), ptr::null_mut(), 0, 0);
            }
        }
    }
}

/// `dmu_objset_create` callback: runs in syncing context, inside the
/// transaction that creates the objset.
pub(crate) unsafe extern "C" fn create_root_zap(
    os: *mut sys::objset_t,
    arg: *mut c_void,
    _cr: *mut sys::cred_t,
    tx: *mut sys::dmu_tx_t,
) {
    // A non-null argument means an encrypted objset (see crypto.rs): its
    // root ZAP must be of an encrypting type, or its keys would be stored
    // in plaintext.
    let ty = if arg.is_null() {
        crate::ObjectType::ROOT_ZAP
    } else {
        crate::ObjectType::ENC_ROOT_ZAP
    };
    let rc = sys::zap_create_claim(os, ROOT_ZAP, ty.0, sys::DMU_OT_NONE, 0, tx);
    // Same as the ZPL creating its master node: this cannot fail in a fresh
    // objset, and there is no way to report an error from syncing context.
    assert_eq!(rc, 0, "zap_create_claim of the root ZAP failed");
}

/// Our own `pool_config_ops_t`. libzpool's `pool_active` asks the kernel module
/// (`/dev/zfs`) whether a pool is imported, and fails when the module is not
/// loaded, which makes discovery fail. When there is no module, nothing can be
/// active, so we answer that directly.
static CONFIG_OPS: sys::pool_config_ops_t = sys::pool_config_ops_t {
    pco_refresh_config: Some(refresh_config),
    pco_pool_active: Some(pool_active),
};

unsafe extern "C" fn refresh_config(
    handle: *mut c_void,
    tryconfig: *mut sys::nvlist_t,
) -> *mut sys::nvlist_t {
    let f = sys::libzpool_config_ops
        .pco_refresh_config
        .expect("libzpool refresh_config");
    f(handle, tryconfig)
}

unsafe extern "C" fn pool_active(
    handle: *mut c_void,
    name: *const c_char,
    guid: u64,
    isactive: *mut sys::boolean_t,
) -> c_int {
    if !Path::new("/dev/zfs").exists() {
        *isactive = 0;
        return 0;
    }
    let f = sys::libzpool_config_ops
        .pco_pool_active
        .expect("libzpool pool_active");
    f(handle, name, guid, isactive)
}

pub(crate) fn no_cachefile_props() -> NvList {
    let props = NvList::new();
    props.add_str_ptr(
        unsafe { sys::zpool_prop_to_name(sys::ZPOOL_PROP_CACHEFILE) },
        c"none",
    );
    props
}

pub(crate) type NameCheck =
    unsafe extern "C" fn(*const c_char, *mut sys::namecheck_err_t, *mut c_char) -> c_int;

/// Validate a name with the same rules as `zpool(8)` / `zfs(8)`. libzpool
/// itself trusts its callers here, and some invalid names trip assertions.
pub(crate) fn namecheck(
    op: &'static str,
    kind: &str,
    check: NameCheck,
    name: &str,
) -> Result<CString> {
    let c = CString::new(name)
        .map_err(|_| Error::invalid(op, format!("{kind} name contains a NUL byte")))?;
    let mut why: sys::namecheck_err_t = 0;
    let mut what: c_char = 0;
    // '%' passes namecheck because ZFS uses it for internal temporary
    // datasets (`%recv`); zfs(8) refuses it in user-supplied names.
    if name.contains('%') || unsafe { check(c.as_ptr(), &mut why, &mut what) } != 0 {
        return Err(Error::invalid(op, format!("invalid {kind} name {name:?}")));
    }
    Ok(c)
}

pub(crate) fn check_snapshot_name(op: &'static str, name: &str) -> Result<CString> {
    namecheck(op, "snapshot", sys::snapshot_namecheck, name)
}

pub(crate) fn pool_name(op: &'static str, name: &str) -> Result<CString> {
    namecheck(op, "pool", sys::pool_namecheck, name)
}

fn path_cstring(op: &'static str, p: &Path) -> Result<CString> {
    CString::new(p.as_os_str().as_bytes())
        .map_err(|_| Error::invalid(op, "path contains a NUL byte"))
}

fn io_err(op: &'static str, e: std::io::Error) -> Error {
    Error::from_errno(
        op,
        e.raw_os_error().unwrap_or(crate::error::libc_errno::EINVAL),
    )
    .with_detail(e.to_string())
}

/// The `nvroot` of a vdev tree: a root vdev whose children are the
/// top-level vdevs built from `vdevs` (what `zpool create` and `zpool add`
/// pass to the kernel).
pub(crate) fn vdev_root<P: AsRef<Path>>(
    op: &'static str,
    vdevs: &[P],
    layout: Layout,
) -> Result<NvList> {
    if vdevs.is_empty() {
        return Err(Error::invalid(op, "at least one vdev is needed"));
    }
    if layout == Layout::Mirror && vdevs.len() < 2 {
        return Err(Error::invalid(op, "a mirror needs at least two vdevs"));
    }
    if let Layout::Raidz { parity } = layout {
        if !(1..=3).contains(&parity) {
            return Err(Error::invalid(
                op,
                format!("RAID-Z parity must be 1 to 3, got {parity}"),
            ));
        }
        if vdevs.len() < usize::from(parity) + 1 {
            return Err(Error::invalid(
                op,
                format!("raidz{parity} needs at least {} vdevs", parity + 1),
            ));
        }
    }

    if let Layout::Draid {
        parity,
        data,
        spares,
    } = layout
    {
        let (p, d, s, n) = (
            u64::from(parity),
            u64::from(data),
            u64::from(spares),
            vdevs.len() as u64,
        );
        if !(1..=3).contains(&p) || d == 0 || s > 100 || n > 255 || n < p + d + s {
            return Err(Error::invalid(
                op,
                format!(
                    "draid{p}:{d}d:{s}s needs parity 1 to 3, at least one data disk, at most 100 \
                     spares, and {} to 255 vdevs (got {n})",
                    p + d + s
                ),
            ));
        }
    }

    let leaves = vdevs
        .iter()
        .map(|v| leaf_nvlist(op, v.as_ref()))
        .collect::<Result<Vec<_>>>()?;

    let children = match layout {
        Layout::Stripe => leaves,
        Layout::Mirror => {
            let mirror = NvList::new();
            mirror.add_str(sys::ZPOOL_CONFIG_TYPE, cstr(sys::VDEV_TYPE_MIRROR));
            mirror.add_u64(sys::ZPOOL_CONFIG_IS_LOG, 0);
            mirror.add_nvlist_array(sys::ZPOOL_CONFIG_CHILDREN, &leaves);
            vec![mirror]
        }
        Layout::Raidz { parity } => {
            let raidz = NvList::new();
            raidz.add_str(sys::ZPOOL_CONFIG_TYPE, cstr(sys::VDEV_TYPE_RAIDZ));
            raidz.add_u64(sys::ZPOOL_CONFIG_NPARITY, u64::from(parity));
            raidz.add_u64(sys::ZPOOL_CONFIG_IS_LOG, 0);
            raidz.add_nvlist_array(sys::ZPOOL_CONFIG_CHILDREN, &leaves);
            vec![raidz]
        }
        Layout::Draid {
            parity,
            data,
            spares,
        } => {
            let (p, d, s) = (u64::from(parity), u64::from(data), u64::from(spares));
            // The smallest number of groups that fills a whole row of the
            // non-spare disks (zpool's draid_config_by_type).
            let width = leaves.len() as u64 - s;
            let mut groups = 1;
            while groups * (d + p) % width != 0 {
                groups += 1;
            }
            let draid = NvList::new();
            draid.add_str(sys::ZPOOL_CONFIG_TYPE, cstr(sys::VDEV_TYPE_DRAID));
            draid.add_u64(sys::ZPOOL_CONFIG_NPARITY, p);
            draid.add_u64(sys::ZPOOL_CONFIG_DRAID_NDATA, d);
            draid.add_u64(sys::ZPOOL_CONFIG_DRAID_NSPARES, s);
            draid.add_u64(sys::ZPOOL_CONFIG_DRAID_NGROUPS, groups);
            draid.add_u64(sys::ZPOOL_CONFIG_IS_LOG, 0);
            draid.add_nvlist_array(sys::ZPOOL_CONFIG_CHILDREN, &leaves);
            vec![draid]
        }
    };
    let root = NvList::new();
    root.add_str(sys::ZPOOL_CONFIG_TYPE, cstr(sys::VDEV_TYPE_ROOT));
    root.add_nvlist_array(sys::ZPOOL_CONFIG_CHILDREN, &children);

    Ok(root)
}

/// A leaf vdev: a file or a block device, by absolute path.
pub(crate) fn leaf_nvlist(op: &'static str, v: &Path) -> Result<NvList> {
    if !v.is_absolute() {
        return Err(Error::invalid(
            op,
            format!("vdev path {} is not absolute", v.display()),
        ));
    }
    let md = std::fs::metadata(v).map_err(|e| io_err(op, e))?;
    let kind = if md.is_file() {
        sys::VDEV_TYPE_FILE
    } else {
        sys::VDEV_TYPE_DISK
    };
    let leaf = NvList::new();
    leaf.add_str(sys::ZPOOL_CONFIG_TYPE, cstr(kind));
    leaf.add_str(sys::ZPOOL_CONFIG_PATH, &path_cstring(op, v)?);
    leaf.add_u64(sys::ZPOOL_CONFIG_IS_LOG, 0);
    Ok(leaf)
}

pub(crate) fn cstr(bytes: &'static [u8]) -> &'static CStr {
    CStr::from_bytes_with_nul(bytes).expect("bindgen string constants are NUL terminated")
}

/// Minimal owned `nvlist_t`.
pub(crate) struct NvList(pub(crate) *mut sys::nvlist_t);

impl NvList {
    pub(crate) fn new() -> Self {
        NvList(unsafe { sys::fnvlist_alloc() })
    }
    pub(crate) fn add_str(&self, key: &[u8], val: &CStr) {
        self.add_str_ptr(cstr_ptr(key), val)
    }
    fn add_str_ptr(&self, key: *const c_char, val: &CStr) {
        unsafe { sys::fnvlist_add_string(self.0, key, val.as_ptr()) }
    }
    pub(crate) fn add_u64(&self, key: &[u8], val: u64) {
        unsafe { sys::fnvlist_add_uint64(self.0, cstr_ptr(key), val) }
    }
    pub(crate) fn add_nvlist_array(&self, key: &[u8], vals: &[NvList]) {
        let ptrs: Vec<*const sys::nvlist_t> = vals.iter().map(|v| v.0 as *const _).collect();
        unsafe {
            sys::fnvlist_add_nvlist_array(self.0, cstr_ptr(key), ptrs.as_ptr(), ptrs.len() as _)
        }
    }
}

fn cstr_ptr(key: &[u8]) -> *const c_char {
    assert_eq!(key.last(), Some(&0));
    key.as_ptr() as *const c_char
}

impl Drop for NvList {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { sys::fnvlist_free(self.0) }
        }
    }
}
