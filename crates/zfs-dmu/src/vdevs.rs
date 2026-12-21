//! Changing a pool's vdevs: `zpool add`, `attach`, `replace`, `detach`,
//! `offline` and `online`.
//!
//! Each leaf vdev keeps a *dirty time log* (DTL): the txgs for which it
//! missed writes, because it was offline, unreachable, or new. A
//! *resilver* is a scan that walks the block tree, skipping every block
//! born outside those txgs (the birth txg in each block pointer makes that
//! cheap), and rewrites the rest on the vdevs that lack it. Attaching a new
//! mirror side gives it a DTL covering all of history; bringing a vdev back
//! online only resilvers what it missed.

use std::path::Path;
use std::ptr;

use zfs_dmu_sys as sys;

use crate::error::{check, Error, Result};
use crate::pool::{leaf_nvlist, no_cachefile_props, pool_name, vdev_root, Layout, NvList, Pool};

/// The allocation class of a top-level vdev (`alloc_bias`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VdevClass {
    /// Ordinary data vdevs.
    Normal,
    /// Metadata (indirect blocks, dnodes, ZAPs, ...), and data blocks up to
    /// the dataset's `special_small_blocks`: a small, fast vdev (SSD in
    /// front of disks). Falls back to the normal class when full.
    Special,
    /// The dedup table only.
    Dedup,
    /// A separate intent log ("SLOG"): ZIL blocks, written by every
    /// synchronous commit and freed a txg or two later.
    Log,
}

/// Bytes allocated per allocation class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClassSpace {
    /// Normal (data) vdevs.
    pub normal: u64,
    /// Special vdevs.
    pub special: u64,
    /// Dedup vdevs.
    pub dedup: u64,
    /// Log vdevs.
    pub log: u64,
}

impl Pool {
    /// Add top-level vdevs to the pool (`zpool add`, `spa_vdev_add`):
    /// `vdevs` each as its own top-level vdev ([`Layout::Stripe`]) or
    /// together as one new mirror ([`Layout::Mirror`]). New writes are
    /// spread over every top-level vdev, favouring the emptiest; existing
    /// data does not move. Top-level vdevs cannot be removed again here.
    pub fn add_vdevs<P: AsRef<Path>>(&self, vdevs: &[P], layout: Layout) -> Result<()> {
        const OP: &str = "spa_vdev_add";
        let root = vdev_root(OP, vdevs, layout)?;
        check(
            OP,
            self.with_spa(|spa| unsafe { sys::spa_vdev_add(spa, root.0, 1) }),
        )
    }

    /// Add `vdevs` as new top-level vdevs of an allocation class
    /// (`zpool add <pool> special|dedup|log ...`): `layout` arranges them
    /// as for [`Pool::add_vdevs`] (a log can only be a disk or a mirror). See
    /// [`VdevClass`] for what goes where, and [`Pool::class_allocated`].
    pub fn add_class_vdevs<P: AsRef<Path>>(
        &self,
        vdevs: &[P],
        layout: Layout,
        class: VdevClass,
    ) -> Result<()> {
        const OP: &str = "spa_vdev_add";
        // zpool refuses these too: the ZIL allocates single log blocks.
        if class == VdevClass::Log && matches!(layout, Layout::Raidz { .. } | Layout::Draid { .. })
        {
            return Err(Error::invalid(
                OP,
                "a log vdev can only be a disk or a mirror",
            ));
        }
        let root = vdev_root(OP, vdevs, layout)?;
        let bias = match class {
            VdevClass::Normal => None,
            VdevClass::Special => Some(sys::VDEV_ALLOC_BIAS_SPECIAL.as_slice()),
            VdevClass::Dedup => Some(sys::VDEV_ALLOC_BIAS_DEDUP.as_slice()),
            VdevClass::Log => Some(sys::VDEV_ALLOC_BIAS_LOG.as_slice()),
        };
        // Mark every top-level vdev, as zpool's make_root_vdev does.
        unsafe {
            let mut kids: *mut *mut sys::nvlist_t = ptr::null_mut();
            let mut n: sys::uint_t = 0;
            check(
                OP,
                sys::nvlist_lookup_nvlist_array(
                    root.0,
                    key(sys::ZPOOL_CONFIG_CHILDREN),
                    &mut kids,
                    &mut n,
                ),
            )?;
            for i in 0..n as usize {
                let top = *kids.add(i);
                sys::fnvlist_add_uint64(
                    top,
                    key(sys::ZPOOL_CONFIG_IS_LOG),
                    u64::from(class == VdevClass::Log),
                );
                if let Some(b) = bias {
                    sys::fnvlist_add_string(top, key(sys::ZPOOL_CONFIG_ALLOCATION_BIAS), key(b));
                }
            }
        }
        check(
            OP,
            self.with_spa(|spa| unsafe { sys::spa_vdev_add(spa, root.0, 1) }),
        )
    }

    /// Bytes allocated in each allocation class (`metaslab_class_get_alloc`),
    /// as of the last synced txg.
    pub fn class_allocated(&self) -> ClassSpace {
        self.with_spa(|spa| unsafe {
            ClassSpace {
                normal: sys::metaslab_class_get_alloc(sys::spa_normal_class(spa)),
                special: sys::metaslab_class_get_alloc(sys::spa_special_class(spa)),
                dedup: sys::metaslab_class_get_alloc(sys::spa_dedup_class(spa)),
                log: sys::metaslab_class_get_alloc(sys::spa_log_class(spa)),
            }
        })
    }

    /// Mirror the leaf vdev `existing` onto `new` (`zpool attach`): a
    /// single vdev becomes a two-way mirror, a mirror gains a side. `new`
    /// must be at least as large. A resilver copies every block onto it in
    /// the background ([`Pool::wait_scan`]).
    pub fn attach(&self, existing: impl AsRef<Path>, new: impl AsRef<Path>) -> Result<()> {
        self.attach_impl("spa_vdev_attach", existing.as_ref(), new.as_ref(), false)
    }

    /// Replace the leaf vdev `old` by `new` (`zpool replace`): `new` is
    /// attached under a temporary `replacing` vdev, resilvered, and `old`
    /// is detached automatically once the resilver completes.
    pub fn replace(&self, old: impl AsRef<Path>, new: impl AsRef<Path>) -> Result<()> {
        self.attach_impl("spa_vdev_attach", old.as_ref(), new.as_ref(), true)
    }

    fn attach_impl(&self, op: &'static str, old: &Path, new: &Path, replacing: bool) -> Result<()> {
        let guid = self.leaf_guid(op, old)?;
        let leaf = leaf_nvlist(op, new)?;
        let root = NvList::new();
        root.add_str(
            sys::ZPOOL_CONFIG_TYPE,
            crate::pool::cstr(sys::VDEV_TYPE_ROOT),
        );
        root.add_nvlist_array(sys::ZPOOL_CONFIG_CHILDREN, std::slice::from_ref(&leaf));
        check(
            op,
            self.with_spa(|spa| unsafe {
                sys::spa_vdev_attach(spa, guid, root.0, replacing as i32, 0)
            }),
        )
    }

    /// Remove the leaf vdev `path` from its mirror (`zpool detach`). Fails
    /// if that would leave some data without a copy.
    pub fn detach(&self, path: impl AsRef<Path>) -> Result<()> {
        const OP: &str = "spa_vdev_detach";
        let guid = self.leaf_guid(OP, path.as_ref())?;
        check(
            OP,
            self.with_spa(|spa| unsafe { sys::spa_vdev_detach(spa, guid, 0, 0) }),
        )
    }

    /// Take the leaf vdev `path` offline (`zpool offline`, with `-t` when
    /// `temporary`: it comes back online at the next import). Refused with
    /// `EBUSY` if some data would become unreachable. Writes keep going to
    /// the other sides, and the vdev's DTL records the txgs it misses.
    pub fn offline(&self, path: impl AsRef<Path>, temporary: bool) -> Result<()> {
        const OP: &str = "vdev_offline";
        let guid = self.leaf_guid(OP, path.as_ref())?;
        let flags = if temporary {
            sys::ZFS_OFFLINE_TEMPORARY as u64
        } else {
            0
        };
        check(
            OP,
            self.with_spa(|spa| unsafe { sys::vdev_offline(spa, guid, flags) }),
        )
    }

    /// Bring the leaf vdev `path` back online (`zpool online`). If it
    /// missed writes, a resilver of just those txgs starts. Returns the
    /// vdev's new state (`ONLINE`, `DEGRADED`, ...).
    pub fn online(&self, path: impl AsRef<Path>) -> Result<&'static str> {
        const OP: &str = "vdev_online";
        let guid = self.leaf_guid(OP, path.as_ref())?;
        let mut state: sys::vdev_state_t = 0;
        check(
            OP,
            self.with_spa(|spa| unsafe { sys::vdev_online(spa, guid, 0, &mut state) }),
        )?;
        Ok(crate::health::state_name(state as u64))
    }

    /// Split the pool in two (`zpool split`): the last disk of every
    /// mirror leaves this pool and becomes a new pool, `new_name`, holding
    /// the same data as of now. Every top-level vdev must be a healthy
    /// mirror. The new pool is returned imported; it has a new GUID, and
    /// the two pools evolve independently from there.
    pub fn split(&self, new_name: &str) -> Result<Pool> {
        const OP: &str = "spa_vdev_split_mirror";
        let cname = pool_name(OP, new_name)?;
        // The leaf nvlists come from the pool's own config, like
        // `zpool split` does (they carry the GUIDs the split looks up).
        let mut config: *mut sys::nvlist_t = std::ptr::null_mut();
        check("spa_get_stats", unsafe {
            sys::spa_get_stats(
                std::ffi::CString::new(self.name())
                    .expect("validated pool name")
                    .as_ptr(),
                &mut config,
                std::ptr::null_mut(),
                0,
            )
        })?;
        let config = NvList(config);
        let mut leaves = Vec::new();
        unsafe {
            let mut tree = std::ptr::null_mut();
            check(
                "spa_get_stats",
                sys::nvlist_lookup_nvlist(config.0, key(sys::ZPOOL_CONFIG_VDEV_TREE), &mut tree),
            )?;
            for top in children(tree) {
                let mut kind: *const std::os::raw::c_char = std::ptr::null();
                sys::nvlist_lookup_string(top, key(sys::ZPOOL_CONFIG_TYPE), &mut kind);
                let is_mirror = !kind.is_null()
                    && std::ffi::CStr::from_ptr(kind).to_bytes_with_nul() == sys::VDEV_TYPE_MIRROR;
                let kids = children(top);
                let Some(&last) = kids.last().filter(|_| is_mirror) else {
                    return Err(Error::invalid(OP, "every top-level vdev must be a mirror"));
                };
                let mut dup = std::ptr::null_mut();
                check("nvlist_dup", sys::nvlist_dup(last, &mut dup, 0))?;
                leaves.push(NvList(dup));
            }
        }
        let root = NvList::new();
        root.add_str(
            sys::ZPOOL_CONFIG_TYPE,
            crate::pool::cstr(sys::VDEV_TYPE_ROOT),
        );
        root.add_nvlist_array(sys::ZPOOL_CONFIG_CHILDREN, &leaves);
        let newconfig = NvList::new();
        unsafe {
            sys::fnvlist_add_nvlist(newconfig.0, key(sys::ZPOOL_CONFIG_VDEV_TREE), root.0);
            sys::fnvlist_add_string(
                newconfig.0,
                key(sys::ZPOOL_CONFIG_POOL_NAME),
                cname.as_ptr(),
            );
        }
        let version = self.with_spa(|spa| unsafe { sys::spa_version(spa) });
        newconfig.add_u64(sys::ZPOOL_CONFIG_VERSION, version);
        let props = no_cachefile_props();
        check(
            OP,
            self.with_spa(|spa| unsafe {
                sys::spa_vdev_split_mirror(spa, cname.as_ptr(), newconfig.0, props.0, 0)
            }),
        )?;
        Ok(Pool::imported(cname))
    }

    /// GUID of the leaf vdev at `path`.
    pub(crate) fn leaf_guid(&self, op: &'static str, path: &Path) -> Result<u64> {
        let abs = std::path::absolute(path)
            .map_err(|e| Error::from_errno(op, e.raw_os_error().unwrap_or(22)))?;
        let want = abs.to_string_lossy();
        let tree = self.vdev_tree()?;
        tree.leaves()
            .into_iter()
            .find(|v| v.path.as_deref() == Some(&*want))
            .map(|v| v.guid)
            .ok_or_else(|| {
                Error::from_errno(op, 2 /* ENOENT */)
                    .with_detail(format!("no vdev {want} in pool {}", self.name()))
            })
    }
}

fn key(k: &[u8]) -> *const std::os::raw::c_char {
    assert_eq!(k.last(), Some(&0));
    k.as_ptr() as *const std::os::raw::c_char
}

/// The `children` array of a vdev nvlist (borrowed).
unsafe fn children(nv: *mut sys::nvlist_t) -> Vec<*mut sys::nvlist_t> {
    let mut kids: *mut *mut sys::nvlist_t = std::ptr::null_mut();
    let mut n: sys::uint_t = 0;
    if sys::nvlist_lookup_nvlist_array(nv, key(sys::ZPOOL_CONFIG_CHILDREN), &mut kids, &mut n) != 0
    {
        return Vec::new();
    }
    (0..n as usize).map(|i| *kids.add(i)).collect()
}
