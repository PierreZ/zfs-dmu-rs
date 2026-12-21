//! Object sets: a namespace of DMU objects.

use std::ffi::{CStr, CString};
use std::marker::PhantomData;
use std::os::raw::c_void;
use std::ptr::{self, NonNull};
use std::sync::{Arc, RwLock};

use zfs_dmu_sys as sys;

use crate::blocks::{visit_trampoline, BlockPointer, TraverseState, Visit, STOP};
use crate::error::{check, Error, Result};
use crate::ranges::RangeLocks;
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
    encrypted: bool,
    // The address of this box is the "tag" that identifies our hold on the
    // objset (libzpool tracks holders by tag when reference tracking is on).
    tag: Box<u8>,
    // Borrowed dbuf data (`with_block`) must not change underneath the
    // borrower. Writes to object data take this exclusively for the
    // duration of the copy into the dbufs; borrowers take it shared.
    pub(crate) buf_lock: RwLock<()>,
    // Blocks that the intent log is writing out, which must not change
    // either: see `lock_data`, which takes both.
    pub(crate) ranges: Arc<RangeLocks>,
    // Objects that live transactions may write or free (block cloning).
    pub(crate) writers: crate::bclone::Writers,
    // The intent log, open on every writable objset.
    pub(crate) zil: Option<crate::zil::Zil>,
    // System attributes registered with `sa_setup`.
    pub(crate) sa: std::sync::Mutex<Option<crate::sa::SaTable>>,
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
                1, // decrypt: an encrypted objset needs its key loaded (EACCES otherwise)
                tag_ptr(&tag),
                &mut os,
            )
        })
        .map_err(|e| {
            let n = name.to_string_lossy();
            if e.errno() == crate::error::libc_errno::EACCES {
                e.with_detail(format!(
                    "{n} is encrypted and its key is not loaded (Pool::load_key)"
                ))
            } else {
                e.with_detail(n.into_owned())
            }
        })?;
        let os = NonNull::new(os).expect("dmu_objset_own returned NULL");
        let encrypted = unsafe {
            let dp = sys::dmu_objset_pool(os.as_ptr());
            sys::dsl_pool_config_enter(dp, tag_ptr(&tag));
            let crypt =
                crate::props::crypt_stat(sys::dmu_objset_ds(os.as_ptr()), sys::ZFS_PROP_ENCRYPTION);
            sys::dsl_pool_config_exit(dp, tag_ptr(&tag));
            crypt != sys::ZIO_CRYPT_OFF as u64
        };
        // Like a zvol being opened: open the intent log, and replay what a
        // crash left in it.
        let ranges = Arc::new(RangeLocks::default());
        let zil = if readonly {
            None
        } else {
            Some(unsafe { crate::zil::Zil::open(os.as_ptr(), ranges.clone()) })
        };
        Ok(Objset {
            os,
            name,
            readonly,
            encrypted,
            tag,
            buf_lock: RwLock::new(()),
            ranges,
            writers: Default::default(),
            zil,
            sa: std::sync::Mutex::new(None),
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

    /// Is this objset encrypted? Only objects of an encrypting type
    /// ([`ObjectType::is_encrypted`](crate::ObjectType::is_encrypted)) can be
    /// created in it.
    pub fn is_encrypted(&self) -> bool {
        self.encrypted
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
            txg: 0,
        }
    }

    /// Iterate over the objects whose dnode changed after transaction group
    /// `txg` (`dmu_object_next` with a birth-txg filter).
    ///
    /// This is how incremental `zfs send` and `zfs diff` find what changed:
    /// a dnode block whose birth txg is older than `txg` cannot contain a
    /// modified dnode, so whole ranges of objects are skipped without being
    /// read. The granularity is a block of 32 dnodes, so unchanged
    /// neighbours of a changed object may be returned too. Freed objects are
    /// not returned. Reads the on-disk state.
    pub fn objects_changed_since(&self, txg: u64) -> Objects<'_, 'pool> {
        Objects {
            os: self,
            next: 0,
            done: false,
            txg,
        }
    }

    /// Offset of the first byte of data at or after `offset` in `object`
    /// (`SEEK_DATA`, via `dmu_offset_next`), or `None` past the last data.
    /// The granularity is the object's block size. Waits for dirty data of
    /// the object to sync first.
    pub fn next_data(&self, object: u64, offset: u64) -> Result<Option<u64>> {
        self.offset_next(object, offset, false)
    }

    /// Offset of the first hole at or after `offset` in `object`
    /// (`SEEK_HOLE`). There is always a hole at the end of an object.
    pub fn next_hole(&self, object: u64, offset: u64) -> Result<Option<u64>> {
        self.offset_next(object, offset, true)
    }

    fn offset_next(&self, object: u64, offset: u64, hole: bool) -> Result<Option<u64>> {
        let mut off = offset;
        let rc =
            unsafe { sys::dmu_offset_next(self.raw(), object, hole as sys::boolean_t, &mut off) };
        match rc {
            0 => Ok(Some(off)),
            crate::error::libc_errno::ESRCH => Ok(None),
            e => Err(Error::from_errno("dmu_offset_next", e)),
        }
    }

    /// The dataset record behind this objset (`dsl_dataset_phys_t`), read
    /// through libzpool's `dsl_get_*` accessors.
    pub fn dataset_info(&self) -> DatasetInfo {
        let tag = tag_ptr(&self.tag);
        unsafe {
            let dp = sys::dmu_objset_pool(self.raw());
            let ds = sys::dmu_objset_ds(self.raw());
            sys::dsl_pool_config_enter(dp, tag);
            let info = dataset_info_of(ds, self.is_snapshot());
            sys::dsl_pool_config_exit(dp, tag);
            info
        }
    }

    /// Walk the block tree of this objset, calling `f` for every block
    /// pointer born after transaction group `since_txg` (0 = all blocks), in
    /// pre-order: a parent before its children (`traverse_dataset`).
    ///
    /// The traversal reads the on-disk state, so [`Objset::sync`] first to
    /// include recent changes. Unless this is a snapshot, the traversal waits
    /// for the transaction group being synced, and no other one syncs until
    /// it ends: use a snapshot for a long traversal of a busy pool.
    ///
    /// `f` runs on the calling thread but inside libzpool: it must not start
    /// transactions or wait for syncs. For the same reason as
    /// [`Objset::sync`], do not call this with a transaction open.
    pub fn traverse<F>(&self, since_txg: u64, mut f: F) -> Result<()>
    where
        F: FnMut(&BlockPointer) -> Visit,
    {
        let _still = if self.is_snapshot() {
            None
        } else {
            Some(StillPool::new(self)?)
        };
        let mut state = TraverseState {
            f: &mut f,
            stopped: false,
            panicked: None,
        };
        let rc = unsafe {
            sys::traverse_dataset(
                sys::dmu_objset_ds(self.raw()),
                since_txg,
                (sys::TRAVERSE_PRE | sys::TRAVERSE_PREFETCH_METADATA) as i32,
                Some(visit_trampoline),
                &mut state as *mut TraverseState as *mut c_void,
            )
        };
        if let Some(p) = state.panicked.take() {
            std::panic::resume_unwind(p);
        }
        if state.stopped && rc == STOP {
            return Ok(());
        }
        check("traverse_dataset", rc)
    }

    /// Make every write logged so far with [`Tx::write_logged`](crate::Tx)
    /// durable, without waiting for its transaction group (`zil_commit`).
    /// This is what `fsync` does on a ZFS filesystem: it writes the pending
    /// log records to the intent log and waits for that I/O only.
    pub fn commit_log(&self) -> Result<()> {
        let zil = self
            .zil
            .as_ref()
            .ok_or_else(|| Error::from_errno("zil_commit", 30).with_detail("read-only objset"))?;
        check("zil_commit", unsafe { sys::zil_commit(zil.zilog, 0) })
    }

    /// Number of intent log records replayed when this objset was opened:
    /// logged writes that were committed with [`Objset::commit_log`] but
    /// whose transaction group never reached the disk (a crash).
    pub fn replayed_records(&self) -> u64 {
        self.zil.as_ref().map_or(0, |z| z.replayed)
    }

    /// Number of intent log records that could not be replayed when this
    /// objset was opened, because they change part of a block that cannot be
    /// read back (`ECKSUM` or `EIO`). These writes are lost; the others were
    /// replayed.
    pub fn skipped_records(&self) -> u64 {
        self.zil.as_ref().map_or(0, |z| z.skipped)
    }

    /// Borrow the block of `object` that contains `offset`, without copying
    /// it: `f` gets the block's offset in the object and its bytes, straight
    /// from the dbuf (and so from the ARC). This is `dmu_buf_hold` +
    /// `dmu_buf_rele`, the primitive `dmu_read` is built on.
    ///
    /// The block is held for the duration of `f`, and writes to this objset
    /// (`Tx::write`, `free_range`, ...) wait until it returns. A hole reads
    /// as zeroes. ZAP objects are refused: their blocks are only meaningful
    /// through the ZAP code, which has its own locking.
    pub fn with_block<R>(
        &self,
        object: u64,
        offset: u64,
        f: impl FnOnce(u64, &[u8]) -> R,
    ) -> Result<R> {
        const OP: &str = "dmu_buf_hold";
        crate::tx::check_object(OP, object)?;
        if self.object_info(object)?.object_type.is_zap() {
            return Err(Error::invalid(OP, format!("object {object} is a ZAP")));
        }
        let _guard = self.buf_lock.read().unwrap_or_else(|e| e.into_inner());
        let mut db = ptr::null_mut();
        check(OP, unsafe {
            sys::dmu_buf_hold(
                self.raw(),
                object,
                offset,
                tag_ptr(&self.tag),
                &mut db,
                sys::DMU_READ_PREFETCH,
            )
        })?;
        struct Rele(*mut sys::dmu_buf_t, *const c_void);
        impl Drop for Rele {
            fn drop(&mut self) {
                unsafe { sys::dmu_buf_rele(self.0, self.1) }
            }
        }
        let _rele = Rele(db, tag_ptr(&self.tag));
        let (off, data) = unsafe {
            let db = &*db;
            (
                db.db_offset,
                std::slice::from_raw_parts(db.db_data as *const u8, db.db_size as usize),
            )
        };
        Ok(f(off, data))
    }

    /// Copy the bonus buffer of `object`: the `bonus_len` bytes chosen
    /// when it was created ([`ObjectInfo::bonus_size`](crate::ObjectInfo)).
    pub fn read_bonus(&self, object: u64) -> Result<Vec<u8>> {
        crate::tx::check_object("dmu_bonus_hold", object)?;
        let len = self.object_info(object)?.bonus_size as usize;
        let mut db = ptr::null_mut();
        check("dmu_bonus_hold", unsafe {
            sys::dmu_bonus_hold(self.raw(), object, tag_ptr(&self.tag), &mut db)
        })?;
        let out = unsafe {
            let db = &*db;
            // The bonus dbuf spans every byte the dnode could hold, which
            // for large dnodes is more than the object's bonus length.
            let n = len.min(db.db_size as usize);
            std::slice::from_raw_parts(db.db_data as *const u8, n).to_vec()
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

    /// Free `len` bytes at `offset` of a data object, however large the
    /// range (`dmu_free_long_range`). Unlike [`Tx::free_range`](crate::Tx::free_range),
    /// this runs its own transactions, one chunk of level-1 blocks at a
    /// time: a free over a huge range of a sparse object reserves too much to
    /// ever be assigned as a single transaction. Not atomic: a crash can
    /// leave part of the range freed.
    pub fn free_long_range(&self, object: u64, offset: u64, len: u64) -> Result<()> {
        const OP: &str = "dmu_free_long_range";
        self.check_long_free(OP, object, false)?;
        let _guard = self.lock_data(object, offset, len);
        let mut writers = crate::bclone::WriterGuard::new(&self.writers);
        writers.add(object);
        check(OP, unsafe {
            sys::dmu_free_long_range(self.raw(), object, offset, len)
        })
    }

    /// Free an object and all its data, however large
    /// (`dmu_free_long_object`): the data goes in chunks, in transactions of
    /// its own, then the object itself. Use it instead of
    /// [`Tx::free_object`](crate::Tx::free_object) for objects too big or too
    /// sparse to free in one transaction. Works on ZAPs too.
    pub fn destroy_object(&self, object: u64) -> Result<()> {
        const OP: &str = "dmu_free_long_object";
        self.check_long_free(OP, object, true)?;
        let _guard = self.lock_data(object, 0, u64::MAX);
        let mut writers = crate::bclone::WriterGuard::new(&self.writers);
        writers.add(object);
        check(OP, unsafe { sys::dmu_free_long_object(self.raw(), object) })
    }

    fn check_long_free(&self, op: &'static str, object: u64, zap_ok: bool) -> Result<()> {
        if self.readonly {
            return Err(Error::from_errno(op, 30 /* EROFS */));
        }
        crate::tx::check_object(op, object)?;
        let info = self
            .object_info(object)
            .map_err(|e| e.with_detail(format!("object {object}")))?;
        if info.object_type.is_sa_internal() {
            return Err(Error::invalid(
                op,
                format!("object {object} is managed by libzpool's SA code"),
            ));
        }
        if !zap_ok && info.object_type.is_zap() {
            return Err(Error::invalid(
                op,
                format!("object {object} is a ZAP: use destroy_object or the zap_* calls"),
            ));
        }
        Ok(())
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
            if let Some(zil) = self.zil.as_mut() {
                zil.close();
            }
            sys::dmu_objset_disown(self.raw(), 1, tag_ptr(&self.tag));
        }
    }
}

/// Accounting and history of the dataset behind an objset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatasetInfo {
    /// Object number of the dataset in the MOS (the objset id of its blocks).
    pub id: u64,
    /// Dataset GUID.
    pub guid: u64,
    /// Txg in which the dataset (or snapshot) was created.
    pub creation_txg: u64,
    /// Creation time, seconds since the epoch.
    pub creation_time: u64,
    /// Bytes referenced (allocated, after compression and copies).
    pub referenced_bytes: u64,
    /// Bytes referenced before compression.
    pub logical_referenced_bytes: u64,
    /// Bytes used by the dataset and its snapshots.
    pub used_bytes: u64,
    /// For a snapshot: bytes only it references (freed if it is destroyed).
    pub unique_bytes: u64,
    /// Bytes available to the dataset.
    pub available_bytes: u64,
    /// Compression ratio, in percent (100 = no gain).
    pub compress_ratio_percent: u64,
    /// For a snapshot: number of clones made from it.
    pub num_clones: u64,
    /// Full name of the most recent snapshot before this dataset's current
    /// state, if any.
    pub prev_snapshot: Option<String>,
    /// Bytes written since that snapshot (`written` property).
    pub written_bytes: Option<u64>,
}

/// Iterator over allocated object numbers, see [`Objset::objects`].
pub struct Objects<'a, 'pool> {
    os: &'a Objset<'pool>,
    next: u64,
    done: bool,
    txg: u64,
}

impl Iterator for Objects<'_, '_> {
    type Item = Result<u64>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let rc = unsafe { sys::dmu_object_next(self.os.raw(), &mut self.next, 0, self.txg) };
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

/// Read the properties of a held dataset.
///
/// # Safety
/// `ds` must be a held `dsl_dataset_t` and the caller must hold the pool
/// configuration lock (`dsl_pool_config_enter`).
pub(crate) unsafe fn dataset_info_of(ds: *mut sys::dsl_dataset, is_snapshot: bool) -> DatasetInfo {
    unsafe {
        let mut prev = [0 as std::os::raw::c_char; 256];
        let prev_snapshot = if sys::dsl_get_prev_snap(ds, prev.as_mut_ptr()) == 0 {
            let p = CStr::from_ptr(prev.as_ptr()).to_string_lossy().into_owned();
            (!p.is_empty()).then_some(p)
        } else {
            None
        };
        let mut written = 0;
        let written_bytes = (sys::dsl_get_written(ds, &mut written) == 0).then_some(written);
        DatasetInfo {
            id: sys::dsl_get_objsetid(ds),
            guid: sys::dsl_get_guid(ds),
            creation_txg: sys::dsl_get_creationtxg(ds),
            creation_time: sys::dsl_get_creation(ds),
            referenced_bytes: sys::dsl_get_referenced(ds),
            logical_referenced_bytes: sys::dsl_get_logicalreferenced(ds),
            used_bytes: sys::dsl_get_used(ds),
            unique_bytes: sys::dsl_get_unique(ds),
            available_bytes: sys::dsl_get_available(ds),
            compress_ratio_percent: sys::dsl_get_compressratio(ds),
            // dsl_get_numclones ASSERTs that the dataset is a snapshot.
            num_clones: if is_snapshot {
                sys::dsl_get_numclones(ds)
            } else {
                0
            },
            prev_snapshot,
            written_bytes,
        }
    }
}

pub(crate) fn tag_ptr(tag: &u8) -> *const c_void {
    tag as *const u8 as *const c_void
}

pub(crate) fn zap_key(op: &'static str, name: &str) -> Result<CString> {
    // A micro ZAP marks free chunks with an empty name: adding "" to one
    // trips an ASSERT in mzap_addent (the key "already exists" in every
    // free chunk), and lookups of "" can never succeed.
    if name.is_empty() {
        return Err(Error::invalid(op, "ZAP keys cannot be empty"));
    }
    // ZAP_MAXNAMELEN is 256 including the NUL for regular ZAPs.
    if name.len() >= 256 {
        return Err(Error::invalid(op, "ZAP keys are limited to 255 bytes"));
    }
    CString::new(name).map_err(|_| Error::invalid(op, "ZAP key contains a NUL byte"))
}

/// While this lives, nothing changes on the disk: it holds a transaction
/// group open, and every earlier one is synced.
///
/// Block pointers on their way to the disk are visible before the blocks
/// they point to are written (`dmu_objset_write_ready` for the root).
/// Reading one of these blocks puts it in the ARC too early, and libzpool
/// aborts when the write completes (`arc_write_done`).
struct StillPool(*mut sys::dmu_tx_t);

impl StillPool {
    fn new(os: &Objset<'_>) -> Result<StillPool> {
        unsafe {
            let tx = sys::dmu_tx_create(os.raw());
            let rc = sys::dmu_tx_assign(tx, sys::DMU_TX_WAIT);
            if rc != 0 {
                sys::dmu_tx_abort(tx);
                return Err(Error::from_errno("dmu_tx_assign", rc));
            }
            let txg = sys::dmu_tx_get_txg(tx);
            sys::txg_wait_synced(sys::dmu_objset_pool(os.raw()), txg - 1);
            Ok(StillPool(tx))
        }
    }
}

impl Drop for StillPool {
    fn drop(&mut self) {
        unsafe { sys::dmu_tx_commit(self.0) }
    }
}
