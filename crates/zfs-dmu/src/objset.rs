//! Object sets: a namespace of DMU objects.

use std::ffi::{CStr, CString};
use std::marker::PhantomData;
use std::os::raw::c_void;
use std::ptr::{self, NonNull};

use zfs_dmu_sys as sys;

use crate::error::{check, Error, Result};
use crate::tx::TxBuilder;
use crate::types::ObjectInfo;
use crate::zap::{ZapEntries, ZapValueInfo};
use crate::Pool;

/// An owned object set (`objset_t`): a flat namespace of objects, numbered
/// from 1, each one an array of bytes plus a small "bonus" buffer.
///
/// Created with [`Pool::open_objset`]; dropping it disowns the objset.
/// The lifetime ties it to its [`Pool`], which cannot be exported while
/// an objset is open.
///
/// Reads go straight to the DMU (and the ARC). Writes go through
/// transactions, see [`Objset::tx`].
pub struct Objset<'pool> {
    os: NonNull<sys::objset_t>,
    name: CString,
    readonly: bool,
    // The address of this box is the "tag" that identifies our hold on the
    // objset (libzpool tracks holders by tag when reference tracking is on).
    tag: Box<u8>,
    _pool: PhantomData<&'pool Pool>,
}

// The DMU is designed for concurrent access from many kernel threads: reads,
// transaction creation and commits on the same objset may happen from any
// thread at the same time.
unsafe impl Send for Objset<'_> {}
unsafe impl Sync for Objset<'_> {}

impl<'pool> Objset<'pool> {
    pub(crate) fn own(_pool: &'pool Pool, name: CString, readonly: bool) -> Result<Self> {
        let tag = Box::new(0u8);
        let mut os = ptr::null_mut();
        check("dmu_objset_own", unsafe {
            sys::dmu_objset_own(
                name.as_ptr(),
                sys::DMU_OST_OTHER,
                readonly as sys::boolean_t,
                1, // key_required: we never load encryption keys, so no encrypted objsets.
                tag_ptr(&tag),
                &mut os,
            )
        })
        .map_err(|e| e.with_detail(name.to_string_lossy().into_owned()))?;
        Ok(Objset {
            os: NonNull::new(os).expect("dmu_objset_own returned NULL"),
            name,
            readonly,
            tag,
            _pool: PhantomData,
        })
    }

    pub(crate) fn raw(&self) -> *mut sys::objset_t {
        self.os.as_ptr()
    }

    /// Full name of the objset (`pool/dataset` or `pool/dataset@snapshot`).
    pub fn name(&self) -> &str {
        self.name.to_str().unwrap_or("<non-utf8>")
    }

    /// Was this objset opened read-only?
    pub fn is_readonly(&self) -> bool {
        self.readonly
    }

    /// Is this a snapshot?
    pub fn is_snapshot(&self) -> bool {
        unsafe { sys::dmu_objset_is_snapshot(self.raw()) != 0 }
    }

    /// Start a transaction. Declare what it will modify on the returned
    /// [`TxBuilder`], then [`TxBuilder::assign`] it.
    pub fn tx(&self) -> TxBuilder<'_> {
        TxBuilder::new(self)
    }

    /// Read `buf.len()` bytes of `object` at `offset`.
    ///
    /// Holes, and anything past the end of the object, read as zeroes.
    pub fn read(&self, object: u64, offset: u64, buf: &mut [u8]) -> Result<()> {
        if offset.checked_add(buf.len() as u64).is_none() {
            return Err(Error::invalid("dmu_read", "offset + len overflows"));
        }
        check("dmu_read", unsafe {
            sys::dmu_read(
                self.raw(),
                object,
                offset,
                buf.len() as u64,
                buf.as_mut_ptr() as *mut c_void,
                sys::DMU_READ_PREFETCH,
            )
        })
    }

    /// Read `len` bytes of `object` at `offset` into a new vector.
    pub fn read_vec(&self, object: u64, offset: u64, len: usize) -> Result<Vec<u8>> {
        let mut v = vec![0u8; len];
        self.read(object, offset, &mut v)?;
        Ok(v)
    }

    /// Information about `object`, from its dnode.
    pub fn object_info(&self, object: u64) -> Result<ObjectInfo> {
        let mut doi = sys::dmu_object_info_t::default();
        check("dmu_object_info", unsafe {
            sys::dmu_object_info(self.raw(), object, &mut doi)
        })?;
        Ok(ObjectInfo::from(&doi))
    }

    /// Does `object` exist?
    pub fn exists(&self, object: u64) -> Result<bool> {
        match self.object_info(object) {
            Ok(_) => Ok(true),
            Err(e) if e.is_not_found() => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Iterate over the allocated object numbers, in increasing order
    /// (`dmu_object_next`).
    ///
    /// The iterator reads the on-disk state, so objects allocated in a
    /// transaction group that has not synced yet may be missing: call
    /// [`Objset::sync`] first if that matters.
    pub fn objects(&self) -> Objects<'_, 'pool> {
        Objects {
            os: self,
            next: 0,
            done: false,
        }
    }

    /// Copy the bonus buffer of `object`.
    pub fn read_bonus(&self, object: u64) -> Result<Vec<u8>> {
        crate::tx::check_object("dmu_bonus_hold", object)?;
        let mut db = ptr::null_mut();
        check("dmu_bonus_hold", unsafe {
            sys::dmu_bonus_hold(self.raw(), object, tag_ptr(&self.tag), &mut db)
        })?;
        let out = unsafe {
            let db = &*db;
            std::slice::from_raw_parts(db.db_data as *const u8, db.db_size as usize).to_vec()
        };
        unsafe { sys::dmu_buf_rele(db, tag_ptr(&self.tag)) };
        Ok(out)
    }

    /// Look up a `u64` stored under `name` in the ZAP `zap`.
    pub fn zap_lookup_u64(&self, zap: u64, name: &str) -> Result<u64> {
        let key = zap_key("zap_lookup", name)?;
        let mut v = 0u64;
        check("zap_lookup", unsafe {
            sys::zap_lookup(
                self.raw(),
                zap,
                key.as_ptr(),
                8,
                1,
                &mut v as *mut u64 as *mut c_void,
            )
        })?;
        Ok(v)
    }

    /// Look up an array of `u64` stored under `name` in the ZAP `zap`.
    pub fn zap_lookup_u64s(&self, zap: u64, name: &str) -> Result<Vec<u64>> {
        let key = zap_key("zap_lookup", name)?;
        let info = self.zap_value_info_c(zap, &key)?;
        if info.integer_size != 8 {
            return Err(Error::invalid("zap_lookup", "entry is not an array of u64"));
        }
        let mut v = vec![0u64; info.num_integers as usize];
        check("zap_lookup", unsafe {
            sys::zap_lookup(
                self.raw(),
                zap,
                key.as_ptr(),
                8,
                info.num_integers,
                v.as_mut_ptr() as *mut c_void,
            )
        })?;
        Ok(v)
    }

    /// Look up a byte string stored under `name` in the ZAP `zap`.
    pub fn zap_lookup_bytes(&self, zap: u64, name: &str) -> Result<Vec<u8>> {
        let key = zap_key("zap_lookup", name)?;
        let info = self.zap_value_info_c(zap, &key)?;
        if info.integer_size != 1 {
            return Err(Error::invalid("zap_lookup", "entry is not a byte string"));
        }
        let mut v = vec![0u8; info.num_integers as usize];
        check("zap_lookup", unsafe {
            sys::zap_lookup(
                self.raw(),
                zap,
                key.as_ptr(),
                1,
                info.num_integers,
                v.as_mut_ptr() as *mut c_void,
            )
        })?;
        Ok(v)
    }

    /// Does `name` exist in the ZAP `zap`?
    pub fn zap_contains(&self, zap: u64, name: &str) -> Result<bool> {
        match self.zap_value_info(zap, name) {
            Ok(_) => Ok(true),
            Err(e) if e.is_not_found() => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Shape of the value stored under `name` (`zap_length`).
    pub fn zap_value_info(&self, zap: u64, name: &str) -> Result<ZapValueInfo> {
        let key = zap_key("zap_length", name)?;
        self.zap_value_info_c(zap, &key)
    }

    fn zap_value_info_c(&self, zap: u64, key: &CStr) -> Result<ZapValueInfo> {
        let (mut integer_size, mut num_integers) = (0u64, 0u64);
        check("zap_length", unsafe {
            sys::zap_length(
                self.raw(),
                zap,
                key.as_ptr(),
                &mut integer_size,
                &mut num_integers,
            )
        })?;
        Ok(ZapValueInfo {
            integer_size: integer_size as u8,
            num_integers,
        })
    }

    /// Number of entries in the ZAP `zap`.
    pub fn zap_count(&self, zap: u64) -> Result<u64> {
        let mut n = 0;
        check("zap_count", unsafe {
            sys::zap_count(self.raw(), zap, &mut n)
        })?;
        Ok(n)
    }

    /// Iterate over the entries of the ZAP `zap` (in hash order).
    pub fn zap_entries(&self, zap: u64) -> ZapEntries<'_> {
        ZapEntries::new(self.raw(), zap)
    }

    /// Wait until every transaction committed so far on this pool is on
    /// disk (`txg_wait_synced(pool, 0)`).
    pub fn sync(&self) {
        unsafe { sys::txg_wait_synced(sys::dmu_objset_pool(self.raw()), 0) }
    }

    /// Wait until transaction group `txg` is on disk.
    pub fn wait_synced(&self, txg: u64) {
        unsafe { sys::txg_wait_synced(sys::dmu_objset_pool(self.raw()), txg) }
    }

    /// Space accounting of the objset: `(referenced, available)` bytes.
    pub fn space(&self) -> (u64, u64) {
        let (mut refd, mut avail, mut usedobjs, mut availobjs) = (0, 0, 0, 0);
        unsafe {
            sys::dmu_objset_space(
                self.raw(),
                &mut refd,
                &mut avail,
                &mut usedobjs,
                &mut availobjs,
            )
        };
        (refd, avail)
    }
}

impl std::fmt::Debug for Objset<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Objset")
            .field("name", &self.name())
            .field("readonly", &self.readonly)
            .finish()
    }
}

impl Drop for Objset<'_> {
    fn drop(&mut self) {
        // Commit callbacks reference Rust closures: make sure every one of
        // them ran before the objset (and possibly the pool) goes away.
        unsafe {
            sys::txg_wait_callbacks(sys::dmu_objset_pool(self.raw()));
            sys::dmu_objset_disown(self.raw(), 1, tag_ptr(&self.tag));
        }
    }
}

/// Iterator over allocated object numbers, see [`Objset::objects`].
pub struct Objects<'a, 'pool> {
    os: &'a Objset<'pool>,
    next: u64,
    done: bool,
}

impl Iterator for Objects<'_, '_> {
    type Item = Result<u64>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let rc = unsafe { sys::dmu_object_next(self.os.raw(), &mut self.next, 0, 0) };
        match rc {
            0 => Some(Ok(self.next)),
            crate::error::libc_errno::ESRCH | crate::error::libc_errno::ENOENT => {
                // No more objects.
                self.done = true;
                None
            }
            e => {
                self.done = true;
                Some(Err(Error::from_errno("dmu_object_next", e)))
            }
        }
    }
}

pub(crate) fn tag_ptr(tag: &u8) -> *const c_void {
    tag as *const u8 as *const c_void
}

pub(crate) fn zap_key(op: &'static str, name: &str) -> Result<CString> {
    // ZAP_MAXNAMELEN is 256 including the NUL for regular ZAPs.
    if name.len() >= 256 {
        return Err(Error::invalid(op, "ZAP keys are limited to 255 bytes"));
    }
    CString::new(name).map_err(|_| Error::invalid(op, "ZAP key contains a NUL byte"))
}
