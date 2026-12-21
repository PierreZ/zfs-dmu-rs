//! DMU transactions.
//!
//! Every modification of an objset happens inside a transaction (`dmu_tx_t`),
//! in three steps:
//!
//! 1. **Declare** ([`TxBuilder`]): say up-front which objects and byte
//!    ranges the transaction may touch (`dmu_tx_hold_*`). The DMU uses this
//!    to reserve space and to apply the write throttle *before* anything is
//!    modified, because a transaction that has started modifying cannot fail.
//! 2. **Assign** ([`TxBuilder::assign`]): attach the transaction to the
//!    currently open transaction group (txg), waiting if it is full. This is
//!    the only step that can fail (`ENOSPC`, `EDQUOT`, pool suspended...).
//! 3. **Modify, then commit** ([`Tx`]): perform the declared modifications,
//!    then `dmu_tx_commit`. There is no rollback: an assigned transaction
//!    always commits, and its changes become durable when its txg syncs.
//!
//! Modifying something that was not declared corrupts the DMU's accounting
//! (and trips `VERIFY`s that abort the process), so [`Tx`] checks every
//! operation against the holds declared on the builder and returns `EINVAL`
//! instead.

use std::ffi::CString;
use std::os::raw::{c_int, c_void};
use std::ptr::{self, NonNull};

use zfs_dmu_sys as sys;

use crate::bclone::WriterGuard;
use crate::blocks::{Checksum, Compression};
use crate::error::{check, Error, Result};
use crate::objset::{tag_ptr, zap_key, Objset};
use crate::sa::{SaAttr, SaAttrDef, SA_MASTER_KEY};
use crate::types::ObjectType;
use crate::ROOT_ZAP;

/// "Until the end of the object", for [`TxBuilder::hold_free`] and
/// [`Tx::free_range`].
pub const OBJECT_END: u64 = sys::DMU_OBJECT_END;

/// Default data block size of objects created by [`Tx::create_object`]:
/// 128 KiB, the default `recordsize` of a ZFS filesystem.
pub const DEFAULT_BLOCK_SIZE: u32 = 128 * 1024;

/// Largest bonus buffer for an object with a regular 512-byte dnode
/// (`DN_OLD_MAX_BONUSLEN`).
pub const MAX_BONUS_LEN: u16 = 320;

/// Largest dnode (`DNODE_MAX_SIZE`, 16 KiB), with the `large_dnode` feature.
pub const MAX_DNODE_SIZE: u32 = 16 << 10;

/// Largest bonus buffer a dnode of `dnode_size` bytes can hold
/// (`DN_BONUS_SIZE`): the dnode minus its 64-byte core and one block
/// pointer. 320 bytes for a classic 512-byte dnode, 16192 for a 16 KiB one.
pub const fn max_bonus_len(dnode_size: u32) -> u32 {
    dnode_size - 64 - 128
}

/// How many times [`TxBuilder::assign`] waits for room (a txg sync, the
/// write throttle, a busy dnode) before giving up with `ERESTART`.
pub const MAX_ASSIGN_WAITS: u32 = 1000;

const ERESTART: i32 = 85;

/// Largest range a single write hold may cover (`DMU_MAX_ACCESS`, 64 MiB).
pub const MAX_ACCESS: u64 = sys::DMU_MAX_ACCESS as u64;

/// Smallest and largest indirect block shifts (`DN_MIN_INDBLKSHIFT`,
/// `DN_MAX_INDBLKSHIFT`: 4 KiB to 128 KiB indirect blocks).
pub const MIN_INDIRECT_SHIFT: u8 = 12;
/// See [`MIN_INDIRECT_SHIFT`].
pub const MAX_INDIRECT_SHIFT: u8 = 17;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Target {
    Existing(u64),
    New,
}

#[derive(Debug, Clone)]
pub(crate) enum Hold {
    Write {
        target: Target,
        offset: u64,
        len: u64,
    },
    Bonus(Target),
    Free {
        object: u64,
        offset: u64,
        len: u64,
    },
    Zap {
        target: Target,
        add: bool,
    },
    Sa(Target),
    Clone {
        object: u64,
        offset: u64,
        len: u64,
    },
}

#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Any,
    Zap,
    Data,
}

/// Largest object number a DMU object can have (`DN_MAX_OBJECT`, 2^48).
pub const MAX_OBJECT: u64 = 1 << 48;

/// Object 0 is the meta-dnode (the array of every dnode of the objset) and
/// numbers past 2^48 are reserved (user/group/project accounting objects
/// are "negative" numbers). Modifying either through the object API would
/// corrupt the objset, so they are rejected.
pub(crate) fn check_object(op: &'static str, object: u64) -> Result<()> {
    if object == 0 || object >= MAX_OBJECT {
        Err(Error::invalid(
            op,
            format!("{object} is not a valid object number"),
        ))
    } else {
        Ok(())
    }
}

fn check_block_size(op: &'static str, block_size: u32) -> Result<()> {
    if !block_size.is_power_of_two()
        || !(sys::SPA_MINBLOCKSIZE..=sys::SPA_MAXBLOCKSIZE).contains(&block_size)
    {
        return Err(Error::invalid(
            op,
            format!("invalid block size {block_size}"),
        ));
    }
    Ok(())
}

/// The root ZAP entry that points to the SA master node is libzpool's to
/// trust: pointing it elsewhere, or removing it while SA objects exist,
/// leaves objects whose layouts cannot be found (a VERIFY failure).
fn check_sa_master_key(op: &'static str, zap: u64, name: &str) -> Result<()> {
    if zap == ROOT_ZAP && name == SA_MASTER_KEY {
        return Err(Error::invalid(
            op,
            format!("{SA_MASTER_KEY} in the root ZAP is managed by Objset::sa_setup"),
        ));
    }
    Ok(())
}

pub(crate) fn covers(h_off: u64, h_len: u64, off: u64, len: u64) -> bool {
    let h_end = if h_len == OBJECT_END {
        u64::MAX
    } else {
        h_off.saturating_add(h_len)
    };
    let end = if len == OBJECT_END {
        u64::MAX
    } else {
        off.saturating_add(len)
    };
    off >= h_off && end <= h_end
}

/// A transaction being declared. Created with [`Objset::tx`].
///
/// Dropping it without calling [`TxBuilder::assign`] aborts the transaction
/// (`dmu_tx_abort`), which is always safe since nothing was modified yet.
pub struct TxBuilder<'os> {
    pub(crate) os: &'os Objset<'os>,
    pub(crate) tx: NonNull<sys::dmu_tx_t>,
    pub(crate) holds: Vec<Hold>,
    pub(crate) writers: WriterGuard<'os>,
    new_objects: u32,
    new_zaps: u32,
    new_sa_objects: u32,
    error: Option<Error>,
    netfree: bool,
}

impl<'os> TxBuilder<'os> {
    pub(crate) fn new(os: &'os Objset<'os>) -> Self {
        let tx = unsafe { sys::dmu_tx_create(os.raw()) };
        TxBuilder {
            os,
            tx: NonNull::new(tx).expect("dmu_tx_create returned NULL"),
            holds: Vec::new(),
            writers: WriterGuard::new(&os.writers),
            new_objects: 0,
            new_zaps: 0,
            new_sa_objects: 0,
            error: None,
            netfree: false,
        }
    }

    /// Validate the object number and check that the object exists and is
    /// (or is not) a ZAP, so that errors are reported precisely and
    /// libzpool's VERIFYs on the object type cannot trigger.
    pub(crate) fn check_existing(&self, op: &'static str, object: u64, kind: Kind) -> Result<()> {
        check_object(op, object)?;
        let info = self.os.object_info(object).map_err(|e| {
            Error::from_errno(op, e.errno()).with_detail(format!("object {object}"))
        })?;
        if info.object_type.is_sa_internal() {
            return Err(Error::invalid(
                op,
                format!(
                    "object {object} is a {:?}, managed by libzpool's SA code",
                    info.object_type
                ),
            ));
        }
        let zap = info.object_type.is_zap();
        match kind {
            Kind::Zap if !zap => Err(Error::invalid(
                op,
                format!("object {object} is a {:?}, not a ZAP", info.object_type),
            )),
            // Raw writes or partial frees would silently corrupt the ZAP
            // (every later ZAP call on it then fails with EIO).
            Kind::Data if zap => Err(Error::invalid(
                op,
                format!("object {object} is a ZAP: change it with the zap_* calls"),
            )),
            _ => Ok(()),
        }
    }

    pub(crate) fn fail(&mut self, e: Error) {
        if self.error.is_none() {
            self.error = Some(e);
        }
    }

    /// Declare a write of `len` bytes at `offset` of an existing `object`.
    ///
    /// `len` is limited to [`MAX_ACCESS`]; declare several holds for bigger
    /// writes (or split them over several transactions).
    pub fn hold_write(&mut self, object: u64, offset: u64, len: u64) -> &mut Self {
        if let Err(e) = self.check_existing("dmu_tx_hold_write", object, Kind::Data) {
            self.fail(e);
            return self;
        }
        self.hold_write_target(Target::Existing(object), offset, len)
    }

    fn hold_write_target(&mut self, target: Target, offset: u64, len: u64) -> &mut Self {
        if len > MAX_ACCESS {
            self.fail(Error::invalid(
                "dmu_tx_hold_write",
                format!("a single write hold is limited to {MAX_ACCESS} bytes"),
            ));
            return self;
        }
        if offset.checked_add(len).is_none() {
            self.fail(Error::invalid(
                "dmu_tx_hold_write",
                "offset + len overflows",
            ));
            return self;
        }
        let obj = match target {
            Target::Existing(o) => o,
            Target::New => sys::DMU_NEW_OBJECT,
        };
        unsafe { sys::dmu_tx_hold_write(self.tx.as_ptr(), obj, offset, len as c_int) };
        if let Target::Existing(o) = target {
            self.writers.add(o);
        }
        self.holds.push(Hold::Write {
            target,
            offset,
            len,
        });
        self
    }

    /// Declare a modification of the bonus buffer of an existing `object`.
    pub fn hold_bonus(&mut self, object: u64) -> &mut Self {
        if let Err(e) = self.check_existing("dmu_tx_hold_bonus", object, Kind::Any) {
            self.fail(e);
            return self;
        }
        unsafe { sys::dmu_tx_hold_bonus(self.tx.as_ptr(), object) };
        self.holds.push(Hold::Bonus(Target::Existing(object)));
        self
    }

    /// Declare that `len` bytes at `offset` of `object` will be freed
    /// (punched into a hole). Use `0, OBJECT_END` to free the whole object
    /// with [`Tx::free_object`].
    pub fn hold_free(&mut self, object: u64, offset: u64, len: u64) -> &mut Self {
        if let Err(e) = self.check_existing(
            "dmu_tx_hold_free",
            object,
            // Freeing a whole ZAP is fine, punching holes in one is not.
            if offset == 0 && len == OBJECT_END {
                Kind::Any
            } else {
                Kind::Data
            },
        ) {
            self.fail(e);
            return self;
        }
        if len != OBJECT_END && offset.checked_add(len).is_none() {
            self.fail(Error::invalid("dmu_tx_hold_free", "offset + len overflows"));
            return self;
        }
        // dmu_tx_hold_free's estimate grows with the length of the range,
        // allocated or not: a hold over a terabyte of holes reserves tens
        // of GiB, which the pool can never grant, and dmu_tx_assign with
        // DMU_TX_WAIT then waits for it forever. Past the object's last
        // block there is nothing to free, so ask for "to the end" instead
        // (bounded by the object's size). The recorded hold keeps the range
        // the caller asked for.
        let max_offset = self.os.object_info(object).map_or(0, |i| i.max_offset);
        let declared = if len != OBJECT_END && offset + len > max_offset {
            OBJECT_END
        } else {
            len
        };
        unsafe { sys::dmu_tx_hold_free(self.tx.as_ptr(), object, offset, declared) };
        self.writers.add(object);
        self.holds.push(Hold::Free {
            object,
            offset,
            len,
        });
        self
    }

    /// Declare a modification of the ZAP `object`: `add` is true when entries
    /// may be added (or updated), false when they are only removed. `name`
    /// is an optional hint of the key that will be touched, which lets the
    /// DMU reserve less space.
    pub fn hold_zap(&mut self, object: u64, add: bool, name: Option<&str>) -> &mut Self {
        // dmu_tx_hold_zap VERIFYs that the object is a ZAP.
        if let Err(e) = self.check_existing("dmu_tx_hold_zap", object, Kind::Zap) {
            self.fail(e);
            return self;
        }
        self.hold_zap_target(Target::Existing(object), add, name)
    }

    fn hold_zap_target(&mut self, target: Target, add: bool, name: Option<&str>) -> &mut Self {
        let key = match name.map(|n| zap_key("dmu_tx_hold_zap", n)).transpose() {
            Ok(k) => k,
            Err(e) => {
                self.fail(e);
                return self;
            }
        };
        let obj = match target {
            Target::Existing(o) => o,
            Target::New => sys::DMU_NEW_OBJECT,
        };
        unsafe {
            sys::dmu_tx_hold_zap(
                self.tx.as_ptr(),
                obj,
                add as c_int,
                key.as_ref().map_or(ptr::null(), |k: &CString| k.as_ptr()),
            )
        };
        self.holds.push(Hold::Zap { target, add });
        self
    }

    /// Reserve the allocation of one new object (and its bonus buffer). Each
    /// [`Tx::create_object`] consumes one reservation.
    pub fn hold_new_object(&mut self) -> &mut Self {
        unsafe { sys::dmu_tx_hold_bonus(self.tx.as_ptr(), sys::DMU_NEW_OBJECT) };
        self.holds.push(Hold::Bonus(Target::New));
        self.new_objects += 1;
        self
    }

    /// Declare a write of `len` bytes at `offset` in objects created by this
    /// transaction.
    pub fn hold_new_object_write(&mut self, offset: u64, len: u64) -> &mut Self {
        self.hold_write_target(Target::New, offset, len)
    }

    /// Reserve the creation of one new ZAP object, to which entries will be
    /// added in this transaction. Each [`Tx::create_zap`] consumes one
    /// reservation.
    pub fn hold_new_zap(&mut self) -> &mut Self {
        self.hold_zap_target(Target::New, true, None);
        self.new_zaps += 1;
        self
    }

    /// Declare a change of the system attributes of an existing `object`
    /// (`dmu_tx_hold_sa`, allowing the attributes to grow into a spill
    /// block). Needs [`Objset::sa_setup`] first.
    pub fn hold_sa(&mut self, object: u64) -> &mut Self {
        const OP: &str = "dmu_tx_hold_sa";
        if let Err(e) = self.check_existing(OP, object, Kind::Data) {
            self.fail(e);
            return self;
        }
        let tx = self.tx.as_ptr();
        // dmu_tx_hold_sa only uses the handle during the call.
        let r = self.os.with_sa_handle(OP, object, |hdl| {
            unsafe { sys::dmu_tx_hold_sa(tx, hdl as *mut sys::sa_handle, 1) };
            Ok(())
        });
        match r {
            Ok(()) => self.holds.push(Hold::Sa(Target::Existing(object))),
            Err(e) => self.fail(e),
        }
        self
    }

    /// Reserve the creation of one object with system attributes
    /// (`dmu_tx_hold_sa_create`). Each [`Tx::create_sa_object`] consumes
    /// one reservation; the attributes of the new objects can then be
    /// changed in the same transaction. Needs [`Objset::sa_setup`] first.
    pub fn hold_new_sa_object(&mut self) -> &mut Self {
        const OP: &str = "dmu_tx_hold_sa_create";
        // dmu_tx_hold_sa_create dereferences the objset's SA state.
        if let Err(e) = self.os.with_sa_table(OP, |_| Ok(())) {
            self.fail(e);
            return self;
        }
        // Any size past the old bonus length also reserves the spill block,
        // so attributes of any size fit.
        unsafe { sys::dmu_tx_hold_sa_create(self.tx.as_ptr(), crate::sa::SA_BONUS_LEN + 1) };
        self.holds.push(Hold::Sa(Target::New));
        self.new_sa_objects += 1;
        self
    }

    /// Mark the transaction as one that frees more space than it uses
    /// (`dmu_tx_mark_netfree`), so it can be assigned even when the pool is
    /// almost full. Only do this for transactions that only free.
    pub fn mark_netfree(&mut self) -> &mut Self {
        unsafe { sys::dmu_tx_mark_netfree(self.tx.as_ptr()) };
        self.netfree = true;
        self
    }

    /// Assign the transaction to the open txg, waiting for room if needed
    /// (like `dmu_tx_assign(tx, DMU_TX_WAIT)`). Unlike libzpool, which waits
    /// forever, it fails with `ERESTART` after [`MAX_ASSIGN_WAITS`] waits: a
    /// transaction that reserves more than the pool can ever grant (for
    /// example a free over a huge range of a sparse object) would otherwise
    /// hang.
    pub fn assign(self) -> Result<Tx<'os>> {
        self.assign_with(sys::DMU_TX_WAIT)
    }

    /// Assign the transaction only if that can be done without waiting
    /// (`DMU_TX_NOWAIT`). Fails with `ERESTART` (85) when the txg is full or
    /// the write throttle kicks in; the caller is expected to retry later.
    pub fn try_assign(self) -> Result<Tx<'os>> {
        self.assign_with(sys::DMU_TX_NOWAIT)
    }

    fn assign_with(mut self, flags: sys::dmu_tx_flag_t) -> Result<Tx<'os>> {
        if let Some(e) = self.error.take() {
            return Err(e); // Drop aborts.
        }
        if self.os.is_readonly() {
            return Err(Error::from_errno("dmu_tx_assign", 30 /* EROFS */));
        }
        if flags == sys::DMU_TX_WAIT {
            // dmu_tx_assign(DMU_TX_WAIT) retries forever, and a transaction
            // whose reservation the pool can never grant (more space or
            // memory than there is) never gets through: the caller hangs.
            // Do the same retry loop ourselves (try, dmu_tx_wait, try
            // again: what dmu_tx_assign does internally), but give up
            // after MAX_ASSIGN_WAITS waits.
            let mut waits = 0;
            loop {
                let rc = unsafe { sys::dmu_tx_assign(self.tx.as_ptr(), sys::DMU_TX_NOWAIT) };
                if rc != ERESTART {
                    check("dmu_tx_assign", rc)?;
                    break;
                }
                if waits == MAX_ASSIGN_WAITS {
                    return Err(Error::from_errno("dmu_tx_assign", rc).with_detail(format!(
                        "still not assignable after waiting for {MAX_ASSIGN_WAITS} txgs: the \
                         holds reserve more than the pool can grant; split the work"
                    )));
                }
                waits += 1;
                unsafe { sys::dmu_tx_wait(self.tx.as_ptr()) };
            }
        } else {
            check("dmu_tx_assign", unsafe {
                sys::dmu_tx_assign(self.tx.as_ptr(), flags)
            })?;
        }
        let me = std::mem::ManuallyDrop::new(self);
        Ok(Tx {
            os: me.os,
            tx: me.tx,
            holds: unsafe { ptr::read(&me.holds) },
            writers: unsafe { ptr::read(&me.writers) },
            new_objects_left: me.new_objects,
            new_zaps_left: me.new_zaps,
            new_sa_objects_left: me.new_sa_objects,
            created: Vec::new(),
            created_zaps: Vec::new(),
            freed: Vec::new(),
            committed: false,
        })
    }
}

impl Drop for TxBuilder<'_> {
    fn drop(&mut self) {
        unsafe { sys::dmu_tx_abort(self.tx.as_ptr()) };
    }
}

/// An assigned transaction. Obtained from [`TxBuilder::assign`].
///
/// Every method checks that the operation was declared on the builder.
/// Dropping a `Tx` commits it: an assigned transaction cannot be rolled back.
pub struct Tx<'os> {
    pub(crate) os: &'os Objset<'os>,
    pub(crate) tx: NonNull<sys::dmu_tx_t>,
    pub(crate) holds: Vec<Hold>,
    // Released when the fields drop, after Drop::drop has committed.
    pub(crate) writers: WriterGuard<'os>,
    new_objects_left: u32,
    new_zaps_left: u32,
    new_sa_objects_left: u32,
    created: Vec<u64>,
    created_zaps: Vec<u64>,
    pub(crate) freed: Vec<u64>,
    committed: bool,
}

// A transaction can be committed from another thread than the one that
// created it, but must not be used from two threads at once.
unsafe impl Send for Tx<'_> {}

impl<'os> Tx<'os> {
    /// The transaction group this transaction belongs to. Its changes are on
    /// disk once [`Objset::wait_synced`] of that txg returns.
    pub fn txg(&self) -> u64 {
        unsafe { sys::dmu_tx_get_txg(self.tx.as_ptr()) }
    }

    fn target_ok(&self, object: u64, t: Target) -> bool {
        // A freed dnode cannot be touched again in the same transaction:
        // libzpool would VERIFY-fail looking it up.
        if self.freed.contains(&object) {
            return false;
        }
        match t {
            Target::Existing(o) => o == object,
            Target::New => self.created.contains(&object),
        }
    }

    pub(crate) fn require(
        &self,
        op: &'static str,
        ok: bool,
        what: impl FnOnce() -> String,
    ) -> Result<()> {
        if ok {
            Ok(())
        } else {
            Err(Error::invalid(
                op,
                format!("not declared on the TxBuilder: {}", what()),
            ))
        }
    }

    fn take_new_object(&mut self, op: &'static str) -> Result<()> {
        if self.new_objects_left == 0 {
            return Err(Error::invalid(
                op,
                "no new object reserved (TxBuilder::hold_new_object)",
            ));
        }
        self.new_objects_left -= 1;
        Ok(())
    }

    // A ZAP needs its own reservation: zap_create dirties the new object's
    // first block, which only `dmu_tx_hold_zap(DMU_NEW_OBJECT)` covers. A
    // plain `hold_new_object` (a bonus hold) is not enough, and libzpool
    // would abort with "dirtying dbuf ... but not tx_held".
    fn take_new_zap(&mut self, op: &'static str) -> Result<()> {
        if self.new_zaps_left == 0 {
            return Err(Error::invalid(
                op,
                "no new ZAP reserved (TxBuilder::hold_new_zap)",
            ));
        }
        self.new_zaps_left -= 1;
        Ok(())
    }

    /// Allocate a new object of type `ty`, with [`DEFAULT_BLOCK_SIZE`] blocks
    /// and no bonus buffer. Returns its object number.
    pub fn create_object(&mut self, ty: ObjectType) -> Result<u64> {
        self.create_object_with(ty, DEFAULT_BLOCK_SIZE, 0)
    }

    /// Allocate a new object of type `ty`, choosing its data block size (a
    /// power of two between 512 B and 16 MiB) and the size of its bonus
    /// buffer (at most [`MAX_BONUS_LEN`]).
    pub fn create_object_with(
        &mut self,
        ty: ObjectType,
        block_size: u32,
        bonus_len: u16,
    ) -> Result<u64> {
        self.create_object_dnsize(ty, block_size, bonus_len as u32, 512)
    }

    /// Like [`Tx::create_object_with`], with a *large dnode*: `dnode_size`
    /// is a power of two from 512 B to [`MAX_DNODE_SIZE`], and the bonus
    /// buffer can grow to [`max_bonus_len`]`(dnode_size)`. A large dnode
    /// occupies several consecutive 512-byte dnode slots in the meta-dnode,
    /// so small metadata lives right in the dnode block instead of in a
    /// separate block (this is what `dnodesize=auto` does for ZPL xattrs).
    pub fn create_object_dnsize(
        &mut self,
        ty: ObjectType,
        block_size: u32,
        bonus_len: u32,
        dnode_size: u32,
    ) -> Result<u64> {
        const OP: &str = "dmu_object_alloc";
        ty.validate_alloc(OP)?;
        self.check_encrypted_type(OP, ty)?;
        if ty.is_zap() {
            // An object of a ZAP type that zap_create did not initialize
            // would pass the ZAP hold checks and then fail every ZAP call.
            return Err(Error::invalid(
                OP,
                format!("{ty:?} is a ZAP type: use Tx::create_zap"),
            ));
        }
        check_block_size(OP, block_size)?;
        if !dnode_size.is_power_of_two() || !(512..=MAX_DNODE_SIZE).contains(&dnode_size) {
            return Err(Error::invalid(
                OP,
                format!("invalid dnode size {dnode_size}"),
            ));
        }
        let max = max_bonus_len(dnode_size);
        if bonus_len > max {
            return Err(Error::invalid(
                OP,
                format!("bonus buffer larger than {max} for a {dnode_size}-byte dnode"),
            ));
        }
        self.take_new_object(OP)?;
        // The bonus buffer is encrypted with the dnode block only if its
        // own type is an encrypting one.
        let bonus_type = if bonus_len == 0 {
            ObjectType::NONE
        } else if self.os.is_encrypted() {
            ObjectType::UINT8_ENC_METADATA
        } else {
            ObjectType::UINT8_METADATA
        };
        let obj = unsafe {
            sys::dmu_object_alloc_dnsize(
                self.os.raw(),
                ty.0,
                block_size as c_int,
                bonus_type.0,
                bonus_len as c_int,
                dnode_size as c_int,
                self.tx.as_ptr(),
            )
        };
        self.created.push(obj);
        Ok(obj)
    }

    /// In an encrypted objset, refuse a type whose blocks would be written
    /// in plaintext: libzpool accepts it silently, and only authenticates
    /// such blocks.
    fn check_encrypted_type(&self, op: &'static str, ty: ObjectType) -> Result<()> {
        if self.os.is_encrypted() && !ty.is_encrypted() {
            return Err(Error::invalid(
                op,
                format!(
                    "{ty:?} is not encrypted on disk, even in an encrypted objset: \
                     use an ObjectType::*_ENC_* type"
                ),
            ));
        }
        Ok(())
    }

    /// Create a new, empty ZAP object (a "micro ZAP", upgraded to a "fat
    /// ZAP" automatically as it grows). Returns its object number.
    pub fn create_zap(&mut self, ty: ObjectType) -> Result<u64> {
        const OP: &str = "zap_create";
        if !ty.is_zap() {
            return Err(Error::invalid(OP, format!("{ty:?} is not a ZAP type")));
        }
        if ty.is_sa_internal() {
            return Err(Error::invalid(
                OP,
                format!("{ty:?} objects are created by libzpool's SA code"),
            ));
        }
        self.check_encrypted_type(OP, ty)?;
        self.take_new_zap(OP)?;
        let obj =
            unsafe { sys::zap_create(self.os.raw(), ty.0, sys::DMU_OT_NONE, 0, self.tx.as_ptr()) };
        self.created.push(obj);
        self.created_zaps.push(obj);
        Ok(obj)
    }

    /// Write `data` at `offset` of `object`.
    pub fn write(&mut self, object: u64, offset: u64, data: &[u8]) -> Result<()> {
        self.write_impl(object, offset, data)
    }

    /// Like [`Tx::write`], and also append the write to the objset's intent
    /// log (a `TX_WRITE` record, as zvols log their writes). Once
    /// [`Objset::commit_log`](crate::Objset::commit_log) returns, the write
    /// survives a crash even if this transaction group never syncs: it is
    /// replayed when the objset is next opened.
    ///
    /// The data of whole blocks of at least 32 KiB is not written twice: the
    /// block goes to its final place when the log is committed, and the
    /// record only points to it (`WR_INDIRECT`). As in the ZPL, a pool with a
    /// log vdev writes the data there instead.
    ///
    /// Only writes are logged. An object created in a transaction group
    /// that never synced is gone after a crash, and so are its logged
    /// writes: create objects with `commit_sync` (or let their txg sync)
    /// before relying on the log for them. The ZPL logs creations too
    /// (`TX_CREATE`).
    pub fn write_logged(&mut self, object: u64, offset: u64, data: &[u8]) -> Result<()> {
        let block_size = self.os.object_info(object)?.data_block_size.into();
        self.write_impl(object, offset, data)?;
        let zil = self
            .os
            .zil
            .as_ref()
            .expect("a writable objset has an intent log");
        unsafe { zil.log_write(self.tx.as_ptr(), object, block_size, offset, data) };
        Ok(())
    }

    fn write_impl(&mut self, object: u64, offset: u64, data: &[u8]) -> Result<()> {
        let len = data.len() as u64;
        let ok = self.holds.iter().any(|h| match *h {
            Hold::Write {
                target,
                offset: ho,
                len: hl,
            } => self.target_ok(object, target) && covers(ho, hl, offset, len),
            _ => false,
        });
        self.require("dmu_write", ok, || {
            format!("write of {len} bytes at {offset} in object {object}")
        })?;
        if self.created_zaps.contains(&object) {
            return Err(Error::invalid(
                "dmu_write",
                format!("object {object} is a ZAP: change it with the zap_* calls"),
            ));
        }
        let _guard = self.os.lock_data(object, offset, len);
        unsafe {
            sys::dmu_write(
                self.os.raw(),
                object,
                offset,
                len,
                data.as_ptr() as *const c_void,
                self.tx.as_ptr(),
                0,
            )
        };
        Ok(())
    }

    /// Replace the beginning of the bonus buffer of `object` with `data`.
    pub fn write_bonus(&mut self, object: u64, data: &[u8]) -> Result<()> {
        const OP: &str = "dmu_bonus_hold";
        let ok = self
            .holds
            .iter()
            .any(|h| matches!(*h, Hold::Bonus(t) if self.target_ok(object, t)));
        self.require(OP, ok, || format!("bonus of object {object}"))?;
        // The object's bonus length, not the dbuf size: for large dnodes
        // the bonus dbuf covers the whole dnode tail.
        let info = self.os.object_info(object)?;
        if info.bonus_type == ObjectType::SA {
            // A raw write would break the SA header, which libzpool then
            // parses with VERIFYs.
            return Err(Error::invalid(
                OP,
                format!("object {object} holds system attributes: use Tx::sa_update"),
            ));
        }
        let len = info.bonus_size as usize;
        let tag = 0u8;
        let mut db = ptr::null_mut();
        check(OP, unsafe {
            sys::dmu_bonus_hold(self.os.raw(), object, tag_ptr(&tag), &mut db)
        })?;
        let res = unsafe {
            let size = len.min((*db).db_size as usize);
            if data.len() > size {
                Err(Error::invalid(
                    OP,
                    format!(
                        "bonus buffer of object {object} is {size} bytes, got {}",
                        data.len()
                    ),
                ))
            } else {
                sys::dmu_buf_will_dirty(db, self.tx.as_ptr());
                ptr::copy_nonoverlapping(data.as_ptr(), (*db).db_data as *mut u8, data.len());
                Ok(())
            }
        };
        unsafe { sys::dmu_buf_rele(db, tag_ptr(&tag)) };
        res
    }

    /// Change the data block size of `object` to `block_size`, and its
    /// indirect block size to `1 << indirect_shift` (0 keeps it)
    /// (`dmu_object_set_blocksize`). This is how the ZPL grows the single
    /// block of a small file up to the `recordsize`.
    ///
    /// Only possible while the object has at most one block (block 0), and
    /// for the indirect size, while it has no indirect blocks: otherwise
    /// `ENOTSUP`. Declared with a write hold that covers offset 0, since
    /// block 0 is resized. ZAPs (whose block size is part of their format)
    /// are refused.
    pub fn set_block_size(
        &mut self,
        object: u64,
        block_size: u32,
        indirect_shift: u8,
    ) -> Result<()> {
        const OP: &str = "dmu_object_set_blocksize";
        let ok = self.holds.iter().any(|h| match *h {
            Hold::Write {
                target,
                offset,
                len,
            } => self.target_ok(object, target) && covers(offset, len, 0, 1),
            _ => false,
        });
        self.require(OP, ok, || format!("write at offset 0 of object {object}"))?;
        check_block_size(OP, block_size)?;
        let max = unsafe { sys::spa_maxblocksize(sys::dmu_objset_spa(self.os.raw())) } as u64;
        if u64::from(block_size) > max {
            return Err(Error::invalid(
                OP,
                format!("{block_size} is larger than this pool's maximum block size {max}"),
            ));
        }
        if indirect_shift != 0
            && !(MIN_INDIRECT_SHIFT..=MAX_INDIRECT_SHIFT).contains(&indirect_shift)
        {
            return Err(Error::invalid(
                OP,
                format!(
                    "indirect_shift must be 0 or {MIN_INDIRECT_SHIFT}..={MAX_INDIRECT_SHIFT}, \
                     got {indirect_shift}"
                ),
            ));
        }
        let info = self.os.object_info(object)?;
        if info.object_type.is_zap() || info.object_type.is_sa_internal() {
            return Err(Error::invalid(
                OP,
                format!("object {object} is a {:?}", info.object_type),
            ));
        }
        // Block 0 is reallocated: no borrowed dbuf bytes may be live.
        let _guard = self.os.lock_data(object, 0, OBJECT_END);
        check(OP, unsafe {
            sys::dmu_object_set_blocksize(
                self.os.raw(),
                object,
                u64::from(block_size),
                c_int::from(indirect_shift),
                self.tx.as_ptr(),
            )
        })
    }

    /// Set the checksum algorithm of `object`'s future writes
    /// (`dmu_object_set_checksum`), overriding the objset's `checksum`
    /// property; [`Checksum::INHERIT`] goes back to it. Blocks already
    /// written keep theirs: the algorithm is recorded in each block pointer.
    ///
    /// libzpool only accepts the algorithms older send streams can carry:
    /// `inherit`, `on`, `off`, `fletcher2`, `fletcher4` and `sha256`. Refused
    /// in encrypted objsets, whose MACs live in the checksum. Declared with
    /// a write or bonus hold on the object (the dnode is dirtied).
    pub fn set_checksum(&mut self, object: u64, checksum: Checksum) -> Result<()> {
        const OP: &str = "dmu_object_set_checksum";
        self.require_dnode_hold(OP, object)?;
        const OK: &[u32] = &[
            sys::ZIO_CHECKSUM_INHERIT,
            sys::ZIO_CHECKSUM_ON,
            sys::ZIO_CHECKSUM_OFF,
            sys::ZIO_CHECKSUM_FLETCHER_2,
            sys::ZIO_CHECKSUM_FLETCHER_4,
            sys::ZIO_CHECKSUM_SHA256,
        ];
        if !OK.contains(&u32::from(checksum.0)) {
            return Err(Error::invalid(
                OP,
                format!("{} cannot be set on an object", checksum.name()),
            ));
        }
        if self.os.is_encrypted() {
            return Err(Error::invalid(OP, "the objset is encrypted"));
        }
        unsafe {
            sys::dmu_object_set_checksum(self.os.raw(), object, checksum.0, self.tx.as_ptr())
        };
        Ok(())
    }

    /// Set the compression algorithm of `object`'s future writes
    /// (`dmu_object_set_compress`), overriding the objset's `compression`
    /// property; [`Compression::INHERIT`] goes back to it.
    ///
    /// libzpool only accepts the algorithms older send streams can carry:
    /// `inherit`, `on`, `off`, `lzjb`, `gzip-1` to `gzip-9` and `zle`. Not
    /// `lz4` nor `zstd`. Declared with a write or bonus hold on the object.
    pub fn set_compression(&mut self, object: u64, compression: Compression) -> Result<()> {
        const OP: &str = "dmu_object_set_compress";
        self.require_dnode_hold(OP, object)?;
        let c = u32::from(compression.0);
        if c >= sys::ZIO_COMPRESS_LZ4 || c == sys::ZIO_COMPRESS_EMPTY {
            return Err(Error::invalid(
                OP,
                format!("{} cannot be set on an object", compression.name()),
            ));
        }
        unsafe {
            sys::dmu_object_set_compress(self.os.raw(), object, compression.0, self.tx.as_ptr())
        };
        Ok(())
    }

    /// A write or bonus hold on `object`, which must still exist.
    fn require_dnode_hold(&self, op: &'static str, object: u64) -> Result<()> {
        let ok = self.holds.iter().any(|h| match *h {
            Hold::Write { target, .. } | Hold::Bonus(target) => self.target_ok(object, target),
            _ => false,
        });
        self.require(op, ok, || format!("write or bonus of object {object}"))?;
        let info = self.os.object_info(object)?;
        if info.object_type.is_sa_internal() {
            return Err(Error::invalid(
                op,
                format!("object {object} is a {:?}", info.object_type),
            ));
        }
        Ok(())
    }

    /// Modify the block of `object` that contains `offset` in place: `f`
    /// gets the block's offset in the object and its bytes, already marked
    /// dirty in this transaction (`dmu_buf_hold` + `dmu_buf_will_dirty`).
    /// No copy in, no copy out: this is how the ZPL updates a block it
    /// already has in memory.
    ///
    /// The write hold must cover the *whole* block, since the block size is
    /// only known once it is held. ZAP objects are refused.
    pub fn modify_block<R>(
        &mut self,
        object: u64,
        offset: u64,
        f: impl FnOnce(u64, &mut [u8]) -> R,
    ) -> Result<R> {
        const OP: &str = "dmu_buf_will_dirty";
        check_object(OP, object)?;
        let info = self.os.object_info(object)?;
        if info.object_type.is_zap() {
            return Err(Error::invalid(OP, format!("object {object} is a ZAP")));
        }
        let bs = info.data_block_size as u64;
        let start = offset / bs * bs;
        let ok = self.holds.iter().any(|h| match *h {
            Hold::Write {
                target,
                offset: ho,
                len: hl,
            } => self.target_ok(object, target) && covers(ho, hl, start, bs),
            _ => false,
        });
        self.require(OP, ok, || {
            format!("write of the whole block [{start}, +{bs}) of object {object}")
        })?;
        let _guard = self.os.lock_data(object, start, bs);
        let tag = 0u8;
        let mut db = ptr::null_mut();
        check("dmu_buf_hold", unsafe {
            sys::dmu_buf_hold(
                self.os.raw(),
                object,
                offset,
                tag_ptr(&tag),
                &mut db,
                sys::DMU_READ_PREFETCH,
            )
        })?;
        let out = unsafe {
            debug_assert_eq!((*db).db_offset, start);
            debug_assert_eq!((*db).db_size, bs);
            sys::dmu_buf_will_dirty(db, self.tx.as_ptr());
            let data =
                std::slice::from_raw_parts_mut((*db).db_data as *mut u8, (*db).db_size as usize);
            let off = (*db).db_offset;
            // Release even if `f` panics.
            struct Rele(*mut sys::dmu_buf_t, *const c_void);
            impl Drop for Rele {
                fn drop(&mut self) {
                    unsafe { sys::dmu_buf_rele(self.0, self.1) }
                }
            }
            let _rele = Rele(db, tag_ptr(&tag));
            f(off, data)
        };
        Ok(out)
    }

    fn free_declared(&self, object: u64, offset: u64, len: u64) -> bool {
        !self.freed.contains(&object)
            && self.holds.iter().any(|h| match *h {
                Hold::Free {
                    object: o,
                    offset: ho,
                    len: hl,
                } => o == object && covers(ho, hl, offset, len),
                _ => false,
            })
    }

    /// Free `len` bytes at `offset` of `object` (they read back as zeroes).
    pub fn free_range(&mut self, object: u64, offset: u64, len: u64) -> Result<()> {
        self.require(
            "dmu_free_range",
            self.free_declared(object, offset, len),
            || format!("free of {len} bytes at {offset} in object {object}"),
        )?;
        let info = self.os.object_info(object)?;
        if info.object_type.is_zap() {
            return Err(Error::invalid(
                "dmu_free_range",
                format!("object {object} is a ZAP: use free_object or the zap_* calls"),
            ));
        }
        // Clamp the range to the object's blocks, like the ZPL clamps to
        // the file size. Past the last block there is nothing to free, but
        // dnode_free_range would still zero a "partial tail block" far
        // beyond what the block tree addresses, and trip an ASSERT in
        // dbuf_dirty. Turning the range into a free to the end of the object
        // is no better: that truncation dirties indirect blocks at the end
        // of the address space, outside the declared hold.
        let len = if len == OBJECT_END {
            len
        } else if offset >= info.max_offset {
            return Ok(());
        } else {
            len.min(info.max_offset - offset)
        };
        let _guard = self.os.lock_data(object, offset, len);
        check("dmu_free_range", unsafe {
            sys::dmu_free_range(self.os.raw(), object, offset, len, self.tx.as_ptr())
        })
    }

    /// Free `object` entirely. Needs `hold_free(object, 0, OBJECT_END)`.
    pub fn free_object(&mut self, object: u64) -> Result<()> {
        self.require(
            "dmu_object_free",
            self.free_declared(object, 0, OBJECT_END),
            || format!("free of the whole object {object}"),
        )?;
        let _guard = self.os.lock_data(object, 0, OBJECT_END);
        check("dmu_object_free", unsafe {
            sys::dmu_object_free(self.os.raw(), object, self.tx.as_ptr())
        })?;
        self.freed.push(object);
        Ok(())
    }

    fn zap_declared(&self, zap: u64, adding: bool) -> bool {
        self.holds.iter().any(|h| match *h {
            Hold::Zap { target, add } => (add || !adding) && self.target_ok(zap, target),
            _ => false,
        }) && (!self.created.contains(&zap) || self.created_zaps.contains(&zap))
    }

    #[allow(clippy::too_many_arguments)]
    fn zap_write(
        &mut self,
        op: &'static str,
        zap: u64,
        name: &str,
        int_size: c_int,
        num: u64,
        val: *const c_void,
        update: bool,
    ) -> Result<()> {
        let key = zap_key(op, name)?;
        check_sa_master_key(op, zap, name)?;
        self.require(op, self.zap_declared(zap, true), || {
            format!("adding to ZAP {zap}")
        })?;
        let rc = unsafe {
            if update {
                sys::zap_update(
                    self.os.raw(),
                    zap,
                    key.as_ptr(),
                    int_size,
                    num,
                    val,
                    self.tx.as_ptr(),
                )
            } else {
                sys::zap_add(
                    self.os.raw(),
                    zap,
                    key.as_ptr(),
                    int_size,
                    num,
                    val,
                    self.tx.as_ptr(),
                )
            }
        };
        check(op, rc)
    }

    /// Add `name -> value` to the ZAP `zap`. Fails with `EEXIST` if `name` is
    /// already there.
    pub fn zap_add_u64(&mut self, zap: u64, name: &str, value: u64) -> Result<()> {
        self.zap_write(
            "zap_add",
            zap,
            name,
            8,
            1,
            &value as *const u64 as *const c_void,
            false,
        )
    }

    /// Set `name -> value` in the ZAP `zap`, replacing any previous value.
    pub fn zap_update_u64(&mut self, zap: u64, name: &str, value: u64) -> Result<()> {
        self.zap_write(
            "zap_update",
            zap,
            name,
            8,
            1,
            &value as *const u64 as *const c_void,
            true,
        )
    }

    /// Set `name -> values` (an array of `u64`) in the ZAP `zap`.
    pub fn zap_update_u64s(&mut self, zap: u64, name: &str, values: &[u64]) -> Result<()> {
        if values.is_empty() {
            return Err(Error::invalid("zap_update", "empty value"));
        }
        self.zap_write(
            "zap_update",
            zap,
            name,
            8,
            values.len() as u64,
            values.as_ptr() as *const c_void,
            true,
        )
    }

    /// Set `name -> bytes` in the ZAP `zap`. ZAP values are meant to be
    /// small (at most 8 KiB, `ZAP_MAXVALUELEN`); store anything bigger in an
    /// object of its own and put its object number in the ZAP.
    pub fn zap_update_bytes(&mut self, zap: u64, name: &str, bytes: &[u8]) -> Result<()> {
        if bytes.is_empty() {
            return Err(Error::invalid("zap_update", "empty value"));
        }
        if bytes.len() > sys::ZAP_MAXVALUELEN as usize {
            return Err(
                Error::from_errno("zap_update", crate::error::libc_errno::EOVERFLOW).with_detail(
                    format!("ZAP values are limited to {} bytes", sys::ZAP_MAXVALUELEN),
                ),
            );
        }
        self.zap_write(
            "zap_update",
            zap,
            name,
            1,
            bytes.len() as u64,
            bytes.as_ptr() as *const c_void,
            true,
        )
    }

    /// Remove `name` from the ZAP `zap`. Fails with `ENOENT` if it is absent.
    pub fn zap_remove(&mut self, zap: u64, name: &str) -> Result<()> {
        let key = zap_key("zap_remove", name)?;
        check_sa_master_key("zap_remove", zap, name)?;
        self.require("zap_remove", self.zap_declared(zap, false), || {
            format!("removing from ZAP {zap}")
        })?;
        check("zap_remove", unsafe {
            sys::zap_remove(self.os.raw(), zap, key.as_ptr(), self.tx.as_ptr())
        })
    }

    fn take_new_sa_object(&mut self, op: &'static str) -> Result<()> {
        if self.new_sa_objects_left == 0 {
            return Err(Error::invalid(
                op,
                "no new SA object reserved (TxBuilder::hold_new_sa_object)",
            ));
        }
        self.new_sa_objects_left -= 1;
        Ok(())
    }

    fn sa_declared(&self, object: u64) -> bool {
        self.holds
            .iter()
            .any(|h| matches!(*h, Hold::Sa(t) if self.target_ok(object, t)))
    }

    /// Create the SA master node, its registry and layout ZAPs, and link it
    /// from the root ZAP. Used by `Objset::sa_setup`, with three
    /// `hold_new_zap` and a hold on the root ZAP.
    ///
    /// libzpool reads the bonus buffer of a brand new SA object (all zeroes,
    /// which it maps to layout 1, "empty") before the first attributes are
    /// written, and ASSERTs that this layout exists. It numbers new layouts
    /// by counting the known ones, and only registers layouts 0 (legacy
    /// znode) and 1 (empty) for ZPL objsets, in memory. For ours, the
    /// layout table is created here with an empty layout 0 and 1, which
    /// `sa_setup` then loads like any other: real layouts start at 2.
    ///
    /// The registry is created up front too, with `defs` registered as
    /// attributes 0, 1, 2...: `dmu_tx_hold_sa*` only hold the master node
    /// (to link a new registry into it) when the layout table does not
    /// exist yet, so a registry created later would modify the master node
    /// without a hold, a VERIFY failure. And `sa_setup` refuses an empty
    /// registry.
    pub(crate) fn sa_create_master(&mut self, defs: &[SaAttrDef]) -> Result<u64> {
        const OP: &str = "zap_create";
        self.require(OP, self.zap_declared(ROOT_ZAP, true), || {
            "adding to the root ZAP".into()
        })?;
        if self.new_zaps_left < 3 {
            return Err(Error::invalid(OP, "three new ZAPs must be reserved"));
        }
        self.new_zaps_left -= 3;
        let os = self.os.raw();
        let tx = self.tx.as_ptr();
        let create = |ty: ObjectType| unsafe { sys::zap_create(os, ty.0, sys::DMU_OT_NONE, 0, tx) };
        let master = create(ObjectType::SA_MASTER_NODE);
        let layouts = create(ObjectType::SA_ATTR_LAYOUTS);
        let registry = create(ObjectType::SA_ATTR_REGISTRATION);
        self.created.extend([master, layouts, registry]);
        self.created_zaps.extend([master, layouts, registry]);
        let add = |zap: u64, name: &str, int_size: c_int, num: u64, val: *const c_void| {
            let key = zap_key("zap_add", name)?;
            check("zap_add", unsafe {
                sys::zap_add(os, zap, key.as_ptr(), int_size, num, val, tx)
            })
        };
        let empty: [u16; 0] = [];
        add(layouts, "0", 2, 0, empty.as_ptr() as *const c_void)?;
        add(layouts, "1", 2, 0, empty.as_ptr() as *const c_void)?;
        add(
            master,
            "LAYOUTS",
            8,
            1,
            &layouts as *const u64 as *const c_void,
        )?;
        add(
            master,
            "REGISTRY",
            8,
            1,
            &registry as *const u64 as *const c_void,
        )?;
        for (i, d) in defs.iter().enumerate() {
            let v = crate::sa::encode_registration(i as u16, d);
            add(registry, &d.name, 8, 1, &v as *const u64 as *const c_void)?;
        }
        add(
            ROOT_ZAP,
            SA_MASTER_KEY,
            8,
            1,
            &master as *const u64 as *const c_void,
        )?;
        Ok(master)
    }

    /// Allocate a new object of type `ty` whose bonus buffer holds system
    /// attributes, initialized with `attrs` (at least one). Needs
    /// [`TxBuilder::hold_new_sa_object`]. Returns its object number.
    pub fn create_sa_object(
        &mut self,
        ty: ObjectType,
        block_size: u32,
        attrs: &[(SaAttr, &[u8])],
    ) -> Result<u64> {
        const OP: &str = "sa_replace_all_by_template";
        ty.validate_alloc(OP)?;
        self.check_encrypted_type(OP, ty)?;
        if ty.is_zap() {
            return Err(Error::invalid(
                OP,
                format!("{ty:?} is a ZAP type: use Tx::create_zap"),
            ));
        }
        check_block_size(OP, block_size)?;
        if attrs.is_empty() {
            // An SA bonus buffer without a header is not valid, and
            // libzpool would parse it with VERIFYs.
            return Err(Error::invalid(
                OP,
                "an SA object needs at least one attribute",
            ));
        }
        let nums = self.os.with_sa_table(OP, |t| {
            let mut nums = Vec::with_capacity(attrs.len());
            for (i, (a, v)) in attrs.iter().enumerate() {
                if attrs[..i].iter().any(|(b, _)| b == a) {
                    return Err(Error::invalid(
                        OP,
                        format!("attribute #{} given twice", a.0),
                    ));
                }
                nums.push(t.check_value(OP, *a, v.len())?);
            }
            Ok(nums)
        })?;
        crate::sa::check_total(OP, attrs.iter().map(|(_, v)| v.len()))?;
        self.take_new_sa_object(OP)?;
        let _guard = self.os.buf_lock.write().unwrap_or_else(|e| e.into_inner());
        let obj = unsafe {
            sys::dmu_object_alloc(
                self.os.raw(),
                ty.0,
                block_size as c_int,
                ObjectType::SA.0,
                crate::sa::SA_BONUS_LEN,
                self.tx.as_ptr(),
            )
        };
        self.created.push(obj);
        let tx = self.tx.as_ptr();
        self.os.with_sa_handle(OP, obj, |hdl| {
            let mut bulk: Vec<sys::sa_bulk_attr_t> = attrs
                .iter()
                .zip(&nums)
                .map(|((_, v), &num)| sys::sa_bulk_attr_t {
                    sa_data: v.as_ptr() as *mut c_void,
                    sa_data_func: None,
                    sa_length: v.len() as u16,
                    sa_attr: num,
                    sa_addr: ptr::null_mut(),
                    sa_buftype: 0,
                    sa_size: 0,
                })
                .collect();
            check(OP, unsafe {
                sys::sa_replace_all_by_template(hdl, bulk.as_mut_ptr(), bulk.len() as c_int, tx)
            })
        })?;
        Ok(obj)
    }

    /// Set (add or replace) the system attribute `attr` of `object`. Needs
    /// [`TxBuilder::hold_sa`] (or `hold_new_sa_object` for an object created
    /// in this transaction).
    pub fn sa_update(&mut self, object: u64, attr: SaAttr, value: &[u8]) -> Result<()> {
        const OP: &str = "sa_update";
        let (num, nums) = self.os.with_sa_table(OP, |t| {
            Ok((t.check_value(OP, attr, value.len())?, t.nums.clone()))
        })?;
        self.require(OP, self.sa_declared(object), || {
            format!("system attributes of object {object}")
        })?;
        let tx = self.tx.as_ptr();
        let _guard = self.os.buf_lock.write().unwrap_or_else(|e| e.into_inner());
        self.os.with_sa_handle(OP, object, |hdl| {
            let present = unsafe { crate::sa::present_sizes(hdl, &nums)? };
            crate::sa::check_total(
                OP,
                present
                    .iter()
                    .filter(|(n, _)| *n != num)
                    .map(|&(_, s)| s)
                    .chain(std::iter::once(value.len())),
            )?;
            check(OP, unsafe {
                sys::sa_update(
                    hdl,
                    num,
                    value.as_ptr() as *mut c_void,
                    value.len() as u32,
                    tx,
                )
            })
        })
    }

    /// Remove the system attribute `attr` from `object`. Fails with
    /// `ENOENT` if the object does not have it, and with `EINVAL` if it is
    /// the object's last attribute. Needs [`TxBuilder::hold_sa`].
    pub fn sa_remove(&mut self, object: u64, attr: SaAttr) -> Result<()> {
        const OP: &str = "sa_remove";
        let (num, nums) = self
            .os
            .with_sa_table(OP, |t| Ok((t.get(OP, attr)?.1, t.nums.clone())))?;
        self.require(OP, self.sa_declared(object), || {
            format!("system attributes of object {object}")
        })?;
        let tx = self.tx.as_ptr();
        let _guard = self.os.buf_lock.write().unwrap_or_else(|e| e.into_inner());
        self.os.with_sa_handle(OP, object, |hdl| {
            let present = unsafe { crate::sa::present_sizes(hdl, &nums)? };
            // Removing a missing attribute breaks an ASSERT in
            // sa_modify_attrs (it counts one attribute less than it finds).
            if !present.iter().any(|&(n, _)| n == num) {
                return Err(Error::from_errno(OP, 2 /* ENOENT */));
            }
            if present.len() == 1 {
                return Err(Error::invalid(
                    OP,
                    format!("it is the last attribute of object {object}"),
                ));
            }
            check(OP, unsafe { sys::sa_remove(hdl, num, tx) })
        })
    }

    /// Run `f` once the transaction's txg is on disk (with `Ok(())`), or if
    /// it never makes it (with the error, typically `ECANCELED`).
    ///
    /// The callback runs on a ZFS sync thread: keep it short and never call
    /// back into this crate from it.
    pub fn on_commit<F>(&mut self, f: F)
    where
        F: FnOnce(Result<()>) + Send + 'static,
    {
        let boxed: Box<Box<dyn FnOnce(Result<()>) + Send>> = Box::new(Box::new(f));
        unsafe {
            sys::dmu_tx_callback_register(
                self.tx.as_ptr(),
                Some(commit_trampoline),
                Box::into_raw(boxed) as *mut c_void,
            )
        };
    }

    /// Commit the transaction and return its txg. The changes are visible to
    /// readers immediately, and durable once the txg syncs.
    pub fn commit(mut self) -> u64 {
        let txg = self.txg();
        self.committed = true;
        unsafe { sys::dmu_tx_commit(self.tx.as_ptr()) };
        txg
    }

    /// Commit the transaction and wait until it is on disk.
    pub fn commit_sync(self) -> u64 {
        let os = self.os;
        let txg = self.commit();
        os.wait_synced(txg);
        txg
    }
}

impl Drop for Tx<'_> {
    fn drop(&mut self) {
        if !self.committed {
            unsafe { sys::dmu_tx_commit(self.tx.as_ptr()) };
        }
    }
}

unsafe extern "C" fn commit_trampoline(data: *mut c_void, error: c_int) {
    let f: Box<Box<dyn FnOnce(Result<()>) + Send>> = Box::from_raw(data as *mut _);
    let res = if error == 0 {
        Ok(())
    } else {
        Err(Error::from_errno("dmu_tx commit", error))
    };
    // Never unwind into C.
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || f(res)));
}

impl std::fmt::Debug for TxBuilder<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TxBuilder")
            .field("objset", &self.os.name())
            .field("holds", &self.holds)
            .field("new_objects", &self.new_objects)
            .field("error", &self.error)
            .finish()
    }
}

impl std::fmt::Debug for Tx<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tx")
            .field("objset", &self.os.name())
            .field("txg", &self.txg())
            .field("holds", &self.holds)
            .field("created", &self.created)
            .field("freed", &self.freed)
            .finish()
    }
}
