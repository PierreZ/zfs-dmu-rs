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

use crate::error::{check, Error, Result};
use crate::objset::{tag_ptr, zap_key, Objset};
use crate::types::ObjectType;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    Existing(u64),
    New,
}

#[derive(Debug, Clone)]
enum Hold {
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
}

#[derive(Clone, Copy)]
enum Kind {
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

fn covers(h_off: u64, h_len: u64, off: u64, len: u64) -> bool {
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
    os: &'os Objset<'os>,
    tx: NonNull<sys::dmu_tx_t>,
    holds: Vec<Hold>,
    new_objects: u32,
    new_zaps: u32,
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
            new_objects: 0,
            new_zaps: 0,
            error: None,
            netfree: false,
        }
    }

    /// Validate the object number and check that the object exists and is
    /// (or is not) a ZAP, so that errors are reported precisely and
    /// libzpool's VERIFYs on the object type cannot trigger.
    fn check_existing(&self, op: &'static str, object: u64, kind: Kind) -> Result<()> {
        check_object(op, object)?;
        let info = self.os.object_info(object).map_err(|e| {
            Error::from_errno(op, e.errno()).with_detail(format!("object {object}"))
        })?;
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

    fn fail(&mut self, e: Error) {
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
            new_objects_left: me.new_objects,
            new_zaps_left: me.new_zaps,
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
    os: &'os Objset<'os>,
    tx: NonNull<sys::dmu_tx_t>,
    holds: Vec<Hold>,
    new_objects_left: u32,
    new_zaps_left: u32,
    created: Vec<u64>,
    created_zaps: Vec<u64>,
    freed: Vec<u64>,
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

    fn require(&self, op: &'static str, ok: bool, what: impl FnOnce() -> String) -> Result<()> {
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
        if !block_size.is_power_of_two()
            || !(sys::SPA_MINBLOCKSIZE..=sys::SPA_MAXBLOCKSIZE).contains(&block_size)
        {
            return Err(Error::invalid(
                OP,
                format!("invalid block size {block_size}"),
            ));
        }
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
    /// Only writes are logged. An object created in a transaction group
    /// that never synced is gone after a crash, and so are its logged
    /// writes: create objects with `commit_sync` (or let their txg sync)
    /// before relying on the log for them. The ZPL logs creations too
    /// (`TX_CREATE`).
    pub fn write_logged(&mut self, object: u64, offset: u64, data: &[u8]) -> Result<()> {
        self.write_impl(object, offset, data)?;
        let zil = self
            .os
            .zil
            .as_ref()
            .expect("a writable objset has an intent log");
        unsafe { zil.log_write(self.os.raw(), self.tx.as_ptr(), object, offset, data) };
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
        let _guard = self.os.buf_lock.write().unwrap_or_else(|e| e.into_inner());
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
        let len = self.os.object_info(object)?.bonus_size as usize;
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
        let _guard = self.os.buf_lock.write().unwrap_or_else(|e| e.into_inner());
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
        let _guard = self.os.buf_lock.write().unwrap_or_else(|e| e.into_inner());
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
        let _guard = self.os.buf_lock.write().unwrap_or_else(|e| e.into_inner());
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
        self.require("zap_remove", self.zap_declared(zap, false), || {
            format!("removing from ZAP {zap}")
        })?;
        check("zap_remove", unsafe {
            sys::zap_remove(self.os.raw(), zap, key.as_ptr(), self.tx.as_ptr())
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
