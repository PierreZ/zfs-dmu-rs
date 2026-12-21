//! Dataset management in the DSL: listing datasets and snapshots, rollback,
//! renames.

use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};
use std::ptr;

use zfs_dmu_sys as sys;

use crate::error::{check, libc_errno, Error, Result};
use crate::objset::{dataset_info_of, DatasetInfo};
use crate::pool::namecheck;
use crate::Pool;

/// A snapshot of a dataset, see [`Pool::snapshots`].
#[derive(Debug, Clone)]
pub struct Snapshot {
    /// Short name (the part after `@`).
    pub name: String,
    /// Its properties at the time of the listing.
    pub info: DatasetInfo,
}

unsafe extern "C" fn collect_name(name: *const c_char, arg: *mut c_void) -> c_int {
    let names = unsafe { &mut *(arg as *mut Vec<String>) };
    names.push(
        unsafe { CStr::from_ptr(name) }
            .to_string_lossy()
            .into_owned(),
    );
    0
}

impl Pool {
    /// Run `dmu_objset_find` from `root` and return every name it visits.
    fn find_names(&self, root: &CStr, flags: u32) -> Result<Vec<String>> {
        let mut names: Vec<String> = Vec::new();
        check("dmu_objset_find", unsafe {
            sys::dmu_objset_find(
                root.as_ptr(),
                Some(collect_name),
                &mut names as *mut Vec<String> as *mut c_void,
                flags as c_int,
            )
        })?;
        Ok(names)
    }

    /// Names of the datasets in the pool, relative to the pool: `""` for the
    /// root dataset, then every objset, sorted. Snapshots are not included,
    /// see [`Pool::snapshots`].
    pub fn datasets(&self) -> Result<Vec<String>> {
        let root = self.dataset_name("dmu_objset_find", "")?;
        let prefix = format!("{}/", self.name());
        let mut names: Vec<String> = self
            .find_names(&root, sys::DS_FIND_CHILDREN)?
            .into_iter()
            .map(|n| {
                n.strip_prefix(&prefix)
                    .map(str::to_owned)
                    .unwrap_or_default()
            })
            .collect();
        names.sort();
        Ok(names)
    }

    /// The snapshots of `<pool>/<dataset>`, oldest first (by creation txg).
    ///
    /// Each snapshot is held only while its properties are read: a snapshot
    /// destroyed during the listing is left out.
    pub fn snapshots(&self, dataset: &str) -> Result<Vec<Snapshot>> {
        let fs = self.filesystem_name("dmu_objset_find", dataset)?;
        let fs_str = fs.to_str().unwrap().to_owned();
        let names = self.find_names(&fs, sys::DS_FIND_SNAPSHOTS)?;
        let tag = self as *const Self as *const c_void;
        let mut out = Vec::new();
        for full in names {
            let Some(short) = full.strip_prefix(&format!("{fs_str}@")) else {
                continue;
            };
            let cfull = CString::new(full.as_str()).unwrap();
            let info = self.with_spa(|spa| unsafe {
                let dp = sys::spa_get_dsl(spa);
                sys::dsl_pool_config_enter(dp, tag);
                let mut ds = ptr::null_mut();
                let rc = sys::dsl_dataset_hold(dp, cfull.as_ptr(), tag, &mut ds);
                let info = (rc == 0).then(|| {
                    let info = dataset_info_of(ds, true);
                    sys::dsl_dataset_rele(ds, tag);
                    info
                });
                sys::dsl_pool_config_exit(dp, tag);
                (rc, info)
            });
            match info {
                (_, Some(info)) => out.push(Snapshot {
                    name: short.to_owned(),
                    info,
                }),
                (libc_errno::ENOENT, None) => continue,
                (rc, None) => return Err(Error::from_errno("dsl_dataset_hold", rc)),
            }
        }
        out.sort_by_key(|s| s.info.creation_txg);
        Ok(out)
    }

    /// Roll `<pool>/<dataset>` back to its most recent snapshot, discarding
    /// every change made since, and return the name of that snapshot.
    ///
    /// Like `zfs rollback` without `-r`, only the latest snapshot is a valid
    /// target: destroy the newer ones first to go further back. The dataset
    /// must not be open (`EBUSY`), and must have a snapshot (`ESRCH`).
    pub fn rollback(&self, dataset: &str) -> Result<String> {
        let fs = self.filesystem_name("dsl_dataset_rollback", dataset)?;
        let mut attempt = 0;
        loop {
            let result = unsafe { sys::fnvlist_alloc() };
            let rc = unsafe {
                sys::dsl_dataset_rollback(fs.as_ptr(), ptr::null(), ptr::null_mut(), result)
            };
            let mut s: *mut c_char = ptr::null_mut();
            let found = rc == 0
                && unsafe {
                    sys::nvlist_lookup_string(result, c"target".as_ptr(), &mut s as *mut _ as _)
                } == 0;
            let target = if found {
                unsafe { CStr::from_ptr(s) }.to_string_lossy().into_owned()
            } else {
                String::new()
            };
            unsafe { sys::fnvlist_free(result) };
            match rc {
                0 => {
                    // Report the short snapshot name, like `snapshots()`.
                    return Ok(target
                        .split_once('@')
                        .map(|(_, s)| s.to_owned())
                        .unwrap_or(target));
                }
                // The latest snapshot was taken in the open txg: rolling back
                // to it would create blocks born inside its range. Let the
                // txg sync and try again.
                libc_errno::EAGAIN if attempt == 0 => {
                    attempt += 1;
                    self.sync();
                }
                libc_errno::ESRCH => {
                    return Err(Error::from_errno("dsl_dataset_rollback", rc)
                        .with_detail("the dataset has no snapshot to roll back to"))
                }
                libc_errno::EBUSY => {
                    return Err(Error::from_errno("dsl_dataset_rollback", rc)
                        .with_detail("the dataset is open"))
                }
                _ => return Err(Error::from_errno("dsl_dataset_rollback", rc)),
            }
        }
    }

    /// `EBUSY` if `full` (a dataset or snapshot name) is owned, typically by
    /// an open [`Objset`](crate::Objset), whose name would go stale. Racy by
    /// nature: it is a guard for the common mistake, not a lock.
    fn refuse_if_open(&self, op: &'static str, full: &CStr) -> Result<()> {
        let tag = self as *const Self as *const c_void;
        let (rc, held) = self.with_spa(|spa| unsafe {
            let dp = sys::spa_get_dsl(spa);
            sys::dsl_pool_config_enter(dp, tag);
            let mut ds = ptr::null_mut();
            let rc = sys::dsl_dataset_hold(dp, full.as_ptr(), tag, &mut ds);
            let held = rc == 0 && {
                let held = sys::dsl_dataset_long_held(ds) != 0;
                sys::dsl_dataset_rele(ds, tag);
                held
            };
            sys::dsl_pool_config_exit(dp, tag);
            (rc, held)
        });
        check(op, rc)?;
        if held {
            return Err(Error::from_errno(op, libc_errno::EBUSY)
                .with_detail(format!("{} is open", full.to_string_lossy())));
        }
        Ok(())
    }

    /// Rename the objset `<pool>/<old>` to `<pool>/<new>`. Its snapshots
    /// follow it. The objset must not be open (`EBUSY`).
    pub fn rename(&self, old: &str, new: &str) -> Result<()> {
        if old.is_empty() || new.is_empty() {
            return Err(Error::invalid(
                "dsl_dir_rename",
                "the root dataset is named after the pool and cannot be renamed",
            ));
        }
        let from = self.filesystem_name("dsl_dir_rename", old)?;
        let to = self.filesystem_name("dsl_dir_rename", new)?;
        self.refuse_if_open("dsl_dir_rename", &from)?;
        check("dsl_dir_rename", unsafe {
            sys::dsl_dir_rename(from.as_ptr(), to.as_ptr())
        })
    }

    /// Rename the snapshot `<pool>/<dataset>@<old>` to `@<new>`. The
    /// snapshot must not be open (`EBUSY`).
    pub fn rename_snapshot(&self, dataset: &str, old: &str, new: &str) -> Result<()> {
        let op = "dsl_dataset_rename_snapshot";
        let fs = self.filesystem_name(op, dataset)?;
        let fs_str = fs.to_str().unwrap();
        let from = namecheck(
            op,
            "snapshot",
            sys::snapshot_namecheck,
            &format!("{fs_str}@{old}"),
        )?;
        namecheck(
            op,
            "snapshot",
            sys::snapshot_namecheck,
            &format!("{fs_str}@{new}"),
        )?;
        self.refuse_if_open(op, &from)?;
        let (o, n) = (CString::new(old).unwrap(), CString::new(new).unwrap());
        check(op, unsafe {
            sys::dsl_dataset_rename_snapshot(fs.as_ptr(), o.as_ptr(), n.as_ptr(), 0)
        })
    }
}
