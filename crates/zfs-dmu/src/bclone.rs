//! Block cloning: `cp --reflink` / `copy_file_range` at the DMU level.
//!
//! With the `block_cloning` feature, a range of an object can be copied by
//! copying its *block pointers* instead of its data: the destination's
//! level-0 block pointers become copies of the source's, and the **block
//! reference table** (BRT, `module/zfs/brt.c`) counts the extra references
//! so that a block is only freed when the last of them goes. Nothing is
//! read, nothing is written but metadata, whatever the size of the range.
//!
//! The source blocks must already be on disk: a block written or freed in a
//! transaction group that has not synced yet cannot be cloned
//! (`dmu_read_l0_bps` returns `EAGAIN`).

use std::collections::HashMap;
use std::ptr;
use std::sync::Mutex;

use zfs_dmu_sys as sys;

use crate::error::{check, libc_errno, Error, Result};
use crate::objset::{tag_ptr, Objset};
use crate::pool::Pool;
use crate::tx::{check_object, Hold, Kind, Tx, TxBuilder, MAX_ACCESS};

const EXDEV: i32 = 18;

/// Objects of an objset that some live transaction (a [`TxBuilder`] or a
/// [`Tx`] that has not been dropped yet) or a long free may write or free.
///
/// A clone takes references to the source's block pointers as they are
/// when it runs, and the BRT applies those references when the clone's txg
/// syncs, before that txg's frees. A free recorded by a transaction of an
/// *earlier* txg that is still open would sync first and free a block the
/// clone is about to reference. The ZPL prevents this with range locks held
/// for the whole life of each transaction; here, a clone refuses (`EBUSY`)
/// a source object that another live transaction may modify.
#[derive(Default)]
pub(crate) struct Writers(Mutex<HashMap<u64, usize>>);

impl Writers {
    fn count(&self, object: u64) -> usize {
        let map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        map.get(&object).copied().unwrap_or(0)
    }
}

/// This transaction's registrations in [`Writers`], released on drop (after
/// the transaction committed or aborted).
pub(crate) struct WriterGuard<'a> {
    writers: &'a Writers,
    objects: Vec<u64>,
}

impl<'a> WriterGuard<'a> {
    pub(crate) fn new(writers: &'a Writers) -> Self {
        WriterGuard {
            writers,
            objects: Vec::new(),
        }
    }

    pub(crate) fn add(&mut self, object: u64) {
        let mut map = self.writers.0.lock().unwrap_or_else(|e| e.into_inner());
        *map.entry(object).or_insert(0) += 1;
        self.objects.push(object);
    }

    fn own(&self, object: u64) -> usize {
        self.objects.iter().filter(|&&o| o == object).count()
    }
}

impl Drop for WriterGuard<'_> {
    fn drop(&mut self) {
        let mut map = self.writers.0.lock().unwrap_or_else(|e| e.into_inner());
        for o in self.objects.drain(..) {
            if let Some(n) = map.get_mut(&o) {
                *n -= 1;
                if *n == 0 {
                    map.remove(&o);
                }
            }
        }
    }
}

/// Pool-wide block cloning counters (`brt_get_used`, `brt_get_saved`,
/// `brt_get_ratio`): what `zpool get bcloneused,bclonesaved,bcloneratio`
/// prints. They change when the clone's transaction group syncs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CloneStats {
    /// Bytes of blocks that are referenced more than once.
    pub used: u64,
    /// Bytes that the extra references would take without cloning.
    pub saved: u64,
    /// `(used + saved) / used`, in percent (100 when nothing is cloned).
    pub ratio_percent: u64,
}

impl Pool {
    /// The block reference table's counters.
    pub fn clone_stats(&self) -> CloneStats {
        self.with_spa(|spa| unsafe {
            CloneStats {
                used: sys::brt_get_used(spa),
                saved: sys::brt_get_saved(spa),
                ratio_percent: sys::brt_get_ratio(spa),
            }
        })
    }
}

impl<'os> TxBuilder<'os> {
    /// Declare that `len` bytes at `offset` of the existing data `object`
    /// will be replaced by cloned blocks ([`Tx::clone_range`],
    /// `dmu_tx_hold_clone_by_dnode`).
    pub fn hold_clone(&mut self, object: u64, offset: u64, len: u64) -> &mut Self {
        const OP: &str = "dmu_tx_hold_clone";
        if let Err(e) = self.check_existing(OP, object, Kind::Data) {
            self.fail(e);
            return self;
        }
        if len > MAX_ACCESS {
            self.fail(Error::invalid(
                OP,
                format!("a single clone hold is limited to {MAX_ACCESS} bytes"),
            ));
            return self;
        }
        if offset.checked_add(len).is_none() {
            self.fail(Error::invalid(OP, "offset + len overflows"));
            return self;
        }
        let blksz = match self.os.object_info(object) {
            Ok(info) => info.data_block_size,
            Err(e) => {
                self.fail(e);
                return self;
            }
        };
        // dmu_tx_count_clone ASSERTs that the offset is block-aligned.
        if offset % u64::from(blksz) != 0 {
            self.fail(Error::invalid(
                OP,
                format!("offset {offset} is not a multiple of the {blksz}-byte block size"),
            ));
            return self;
        }
        let tag = 0u8;
        let mut dn = ptr::null_mut();
        let rc = unsafe { sys::dnode_hold(self.os.raw(), object, tag_ptr(&tag), &mut dn) };
        if rc != 0 {
            self.fail(Error::from_errno(OP, rc).with_detail(format!("object {object}")));
            return self;
        }
        unsafe {
            sys::dmu_tx_hold_clone_by_dnode(self.tx.as_ptr(), dn, offset, len, blksz);
            sys::dnode_rele(dn, tag_ptr(&tag));
        }
        self.holds.push(Hold::Clone {
            object,
            offset,
            len,
        });
        self.writers.add(object);
        self
    }
}

impl Tx<'_> {
    /// Make `len` bytes at `dst_offset` of `dst_object` (in this
    /// transaction's objset) share the blocks of `len` bytes at
    /// `src_offset` of `src_object` in `src` (`dmu_read_l0_bps` then
    /// `dmu_brt_clone`): `cp --reflink`, without reading or writing data.
    ///
    /// Declared with [`TxBuilder::hold_clone`] on the destination. The
    /// source may be this objset, another one of the same pool, or a
    /// snapshot. Rules, all checked before libzpool sees the call:
    ///
    /// * both objects have the same data block size, and the offsets and
    ///   `len` are multiples of it (`EXDEV` / `EINVAL`); an object made of
    ///   a single block whose size is not a power of two can only be cloned
    ///   whole, at offset 0;
    /// * the pool has the `block_cloning` feature, and an encrypted objset
    ///   only clones within itself (`EXDEV`);
    /// * no other live transaction may modify the source object (`EBUSY`,
    ///   see the module documentation), and the source blocks are on disk:
    ///   blocks written or freed in a txg that has not synced yet give
    ///   `EAGAIN` (sync, with [`Pool::sync`] or [`Tx::commit_sync`], and
    ///   retry).
    ///
    /// Holes in the source become holes in the destination. Clones are not
    /// logged in the intent log.
    pub fn clone_range(
        &mut self,
        src: &Objset,
        src_object: u64,
        src_offset: u64,
        dst_object: u64,
        dst_offset: u64,
        len: u64,
    ) -> Result<()> {
        const OP: &str = "dmu_brt_clone";
        let ok = self.holds.iter().any(|h| match *h {
            Hold::Clone {
                object,
                offset,
                len: hl,
            } => object == dst_object && crate::tx::covers(offset, hl, dst_offset, len),
            _ => false,
        });
        self.require(OP, ok && !self.freed.contains(&dst_object), || {
            format!("clone of {len} bytes at {dst_offset} in object {dst_object}")
        })?;
        if len == 0 {
            return Ok(());
        }
        let same_os = ptr::eq(src.raw(), self.os.raw());
        let spa = unsafe { sys::dmu_objset_spa(self.os.raw()) };
        if unsafe { sys::dmu_objset_spa(src.raw()) } != spa {
            return Err(
                Error::from_errno(OP, EXDEV).with_detail("the objsets are in different pools")
            );
        }
        if unsafe { sys::spa_feature_is_enabled(spa, sys::SPA_FEATURE_BLOCK_CLONING) } == 0 {
            return Err(Error::from_errno(OP, EXDEV)
                .with_detail("the pool does not have the block_cloning feature"));
        }
        if !same_os && (src.is_encrypted() || self.os.is_encrypted()) {
            return Err(Error::from_errno(OP, EXDEV)
                .with_detail("encrypted blocks can only be cloned within their own objset"));
        }
        check_object(OP, src_object)?;
        let src_info = src.object_info(src_object).map_err(|e| {
            Error::from_errno(OP, e.errno()).with_detail(format!("source object {src_object}"))
        })?;
        if src_info.object_type.is_metadata() || src_info.object_type.is_zap() {
            return Err(Error::invalid(
                OP,
                format!(
                    "source object {src_object} is a {:?}: only data blocks can be cloned",
                    src_info.object_type
                ),
            ));
        }
        let dst_info = self.os.object_info(dst_object)?;
        let blksz = u64::from(src_info.data_block_size);
        if u64::from(dst_info.data_block_size) != blksz {
            return Err(Error::from_errno(OP, EXDEV).with_detail(format!(
                "block sizes differ: {blksz} (source) and {} (destination)",
                dst_info.data_block_size
            )));
        }
        if src_offset.checked_add(len).is_none() || dst_offset.checked_add(len).is_none() {
            return Err(Error::invalid(OP, "offset + len overflows"));
        }
        if len > MAX_ACCESS {
            return Err(Error::invalid(
                OP,
                format!("a single clone is limited to {MAX_ACCESS} bytes"),
            ));
        }
        if blksz.is_power_of_two() {
            if src_offset % blksz != 0 || dst_offset % blksz != 0 || len % blksz != 0 {
                return Err(Error::invalid(
                    OP,
                    format!("offsets and length must be multiples of the {blksz}-byte block size"),
                ));
            }
        } else if src_offset != 0 || dst_offset != 0 || len != blksz {
            // A single block of a size that is not a power of two: any
            // access past it is a zfs_panic_recover in libzpool.
            return Err(Error::invalid(
                OP,
                format!("the block size {blksz} is not a power of two: clone the whole block at offset 0"),
            ));
        }
        if same_os
            && src_object == dst_object
            && src_offset < dst_offset + len
            && dst_offset < src_offset + len
        {
            return Err(Error::invalid(OP, "source and destination ranges overlap"));
        }
        let own = if same_os {
            self.writers.own(src_object)
        } else {
            0
        };
        if src.writers.count(src_object) > own {
            return Err(
                Error::from_errno(OP, libc_errno::EBUSY).with_detail(format!(
                    "another open transaction may write or free source object {src_object}"
                )),
            );
        }

        let _guard = self.os.buf_lock.write().unwrap_or_else(|e| e.into_inner());
        let mut nbps = (len / blksz) as usize;
        let mut bps: Vec<sys::blkptr_t> = vec![unsafe { std::mem::zeroed() }; nbps];
        let rc = unsafe {
            sys::dmu_read_l0_bps(
                src.raw(),
                src_object,
                src_offset,
                len,
                bps.as_mut_ptr(),
                &mut nbps,
            )
        };
        if rc == libc_errno::EAGAIN {
            return Err(Error::from_errno("dmu_read_l0_bps", rc).with_detail(
                "the source blocks were written or freed in a txg that has not synced yet: \
                 sync and retry",
            ));
        }
        check("dmu_read_l0_bps", rc)?;
        check(OP, unsafe {
            sys::dmu_brt_clone(
                self.os.raw(),
                dst_object,
                dst_offset,
                len,
                self.tx.as_ptr(),
                bps.as_ptr(),
                nbps,
            )
        })
    }
}
