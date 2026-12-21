//! The ZFS Intent Log (ZIL): durability without waiting for a txg.
//!
//! A transaction group takes seconds to reach the disk. When a caller needs
//! a write to be durable *now* (`fsync`, `O_SYNC`, a database commit), the
//! ZPL and zvols do not force a txg sync: they append a small *log record*
//! describing the change to the objset's intent log, and `zil_commit`
//! writes the pending records in a chain of log blocks. After a crash, the
//! records written after the last synced txg are *replayed* when the
//! objset is next opened.
//!
//! Here the log records are writes (`TX_WRITE`, like zvols): see
//! `Tx::write_logged`, `Objset::commit_log` and `Objset::replayed_records`.

use std::os::raw::{c_char, c_int, c_void};
use std::ptr;
use std::sync::Arc;

use zfs_dmu_sys as sys;

use crate::error::libc_errno;
use crate::ranges::RangeLocks;

/// The open intent log of an objset.
pub(crate) struct Zil {
    pub(crate) zilog: *mut sys::zilog_t,
    // zil_sums_t, over-allocated: its size comes from our bindings, and
    // libzpool only needs it to stay put while the log is open.
    sums: Box<[u64]>,
    // What `get_data` needs. Boxed: every itx points to it, until the log is
    // closed.
    ctx: Box<LogCtx>,
    pub(crate) replayed: u64,
    pub(crate) skipped: u64,
}

struct LogCtx {
    os: *mut sys::objset_t,
    ranges: Arc<RangeLocks>,
}

impl Zil {
    /// `zil_open` + `zil_replay`, as zvols do when they are opened.
    pub(crate) unsafe fn open(os: *mut sys::objset_t, ranges: Arc<RangeLocks>) -> Zil {
        let words = std::mem::size_of::<sys::zil_sums_t>() / 8 * 2 + 16;
        let mut sums = vec![0u64; words].into_boxed_slice();
        sys::zil_sums_init(sums.as_mut_ptr() as *mut sys::zil_sums_t);
        let zilog = sys::zil_open(
            os,
            Some(get_data),
            sums.as_mut_ptr() as *mut sys::zil_sums_t,
        );
        let mut state = ReplayState {
            os,
            zilog,
            replayed: 0,
            skipped: 0,
        };
        let mut vector: [sys::zil_replay_func_t; sys::TX_MAX_TYPE as usize] =
            [Some(replay_unsupported); sys::TX_MAX_TYPE as usize];
        vector[sys::TX_WRITE as usize] = Some(replay_write);
        sys::zil_replay(
            os,
            &mut state as *mut ReplayState as *mut c_void,
            vector.as_ptr(),
        );
        Zil {
            zilog,
            sums,
            ctx: Box::new(LogCtx { os, ranges }),
            replayed: state.replayed,
            skipped: state.skipped,
        }
    }

    pub(crate) unsafe fn close(&mut self) {
        sys::zil_close(self.zilog);
        sys::zil_sums_fini(self.sums.as_mut_ptr() as *mut sys::zil_sums_t);
    }

    /// Log a write that was just done in `tx`.
    ///
    /// Whole blocks are logged as `WR_INDIRECT` when ZFS's own policy
    /// (`zil_write_state`: blocks of at least 32 KiB, no log vdev) agrees:
    /// committing the log writes the block to its final place, and only a
    /// block pointer to the log. The rest is logged with its data.
    pub(crate) unsafe fn log_write(
        &self,
        tx: *mut sys::dmu_tx_t,
        object: u64,
        block_size: u64,
        offset: u64,
        data: &[u8],
    ) {
        let end = offset + data.len() as u64;
        let first = offset.next_multiple_of(block_size);
        let last = end - end % block_size;
        let state = sys::zil_write_state(self.zilog, block_size, block_size as u32, 0, 1);
        if first >= last || state != sys::WR_INDIRECT {
            return self.log_piece(tx, object, offset, data, false);
        }
        let part = |from: u64, to: u64| &data[(from - offset) as usize..(to - offset) as usize];
        if offset < first {
            self.log_piece(tx, object, offset, part(offset, first), false);
        }
        for b in (first..last).step_by(block_size as usize) {
            self.log_piece(tx, object, b, part(b, b + block_size), true);
        }
        if last < end {
            self.log_piece(tx, object, last, part(last, end), false);
        }
    }

    /// One `TX_WRITE` record (the `zvol_log_write` recipe): the block itself
    /// is written by [`get_data`] (`WR_INDIRECT`), or small writes carry
    /// their data in the record (`WR_COPIED`), and larger ones are copied
    /// from the DMU when the log block is written (`WR_NEED_COPY`).
    unsafe fn log_piece(
        &self,
        tx: *mut sys::dmu_tx_t,
        object: u64,
        offset: u64,
        data: &[u8],
        indirect: bool,
    ) {
        let hdr = std::mem::size_of::<sys::lr_write_t>();
        let copied = !indirect && data.len() as u64 <= sys::zil_max_copied_data(self.zilog);
        let itx = sys::zil_itx_create(
            sys::TX_WRITE as u64,
            hdr + if copied { data.len() } else { 0 },
        );
        (*itx).itx_wr_state = if indirect {
            sys::WR_INDIRECT
        } else if copied {
            sys::WR_COPIED
        } else {
            sys::WR_NEED_COPY
        };
        (*itx).itx_private = &*self.ctx as *const LogCtx as *mut c_void;
        (*itx).itx_oid = object;
        (*itx).itx_gen = 0;
        let lr = &mut (*itx).itx_lr as *mut sys::lr_t as *mut sys::lr_write_t;
        (*lr).lr_foid = object;
        (*lr).lr_offset = offset;
        (*lr).lr_length = data.len() as u64;
        (*lr).lr_flags = 0;
        ptr::write_bytes(&mut (*lr).lr_blkptr, 0, 1);
        if copied {
            ptr::copy_nonoverlapping(data.as_ptr(), (lr as *mut u8).add(hdr), data.len());
        }
        sys::zil_itx_assign(self.zilog, itx, tx);
    }
}

struct ReplayState {
    os: *mut sys::objset_t,
    zilog: *mut sys::zilog_t,
    replayed: u64,
    skipped: u64,
}

/// A block on its way to the disk for a `WR_INDIRECT` record. libzpool only
/// knows its first field.
#[repr(C)]
struct IndirectWrite {
    zgd: sys::zgd_t,
    ranges: Arc<RangeLocks>,
    object: u64,
    offset: u64,
    len: u64,
}

/// Completion of an [`IndirectWrite`], on a zio thread (`zvol_get_done`).
unsafe extern "C" fn indirect_done(zgd: *mut sys::zgd_t, _error: c_int) {
    // An error reaches zil_commit through the parent zio.
    let w = Box::from_raw(zgd as *mut IndirectWrite);
    if !w.zgd.zgd_db.is_null() {
        sys::dmu_buf_rele(w.zgd.zgd_db, zgd as *const c_void);
    }
    w.ranges.end_logging(w.object, w.offset, w.len);
}

/// Called when the log block of a record is written, for its data
/// (`zvol_get_data`): copy it in the record (`WR_NEED_COPY`), or write the
/// block now and put its block pointer in the record (`WR_INDIRECT`,
/// `buf == NULL`).
///
/// With an error, the ZIL waits for the transaction group instead, or skips
/// the record if there is nothing left to log (`ENOENT`: the object was
/// freed; `EEXIST`: the txg synced meanwhile).
unsafe extern "C" fn get_data(
    arg: *mut c_void,
    _gen: u64,
    lr: *mut sys::lr_write_t,
    buf: *mut c_char,
    lwb: *mut sys::lwb,
    zio: *mut sys::zio_t,
) -> c_int {
    let ctx = &*(arg as *const LogCtx);
    let (object, offset, len) = ((*lr).lr_foid, (*lr).lr_offset, (*lr).lr_length);
    if !buf.is_null() {
        return sys::dmu_read(
            ctx.os,
            object,
            offset,
            len,
            buf as *mut c_void,
            sys::DMU_READ_NO_PREFETCH,
        );
    }
    ctx.ranges.start_logging(object, offset, len);
    let w = Box::into_raw(Box::new(IndirectWrite {
        zgd: sys::zgd_t {
            zgd_lwb: lwb,
            zgd_bp: ptr::addr_of_mut!((*lr).lr_blkptr),
            ..std::mem::zeroed()
        },
        ranges: ctx.ranges.clone(),
        object,
        offset,
        len,
    }));
    let zgd = w as *mut sys::zgd_t;
    let mut db = ptr::null_mut();
    let mut err = sys::dmu_buf_hold_noread(ctx.os, object, offset, zgd as *const c_void, &mut db);
    if err == 0 {
        (*zgd).zgd_db = db;
        err = if (*db).db_offset == offset && (*db).db_size == len {
            sys::dmu_sync(zio, (*lr).lr_common.lrc_txg, Some(indirect_done), zgd)
        } else {
            // The block size of the object changed since the write.
            libc_errno::EIO
        };
        if err == 0 {
            return 0; // indirect_done runs, or ran, on its own
        }
    }
    indirect_done(zgd, err);
    err
}

unsafe extern "C" fn replay_unsupported(
    _arg: *mut c_void,
    _lr: *mut c_void,
    _byteswap: sys::boolean_t,
) -> c_int {
    95 // ENOTSUP: only TX_WRITE records are ever logged here
}

/// Replay one `TX_WRITE` record (`zvol_replay_write`).
unsafe extern "C" fn replay_write(
    arg: *mut c_void,
    lr: *mut c_void,
    byteswap: sys::boolean_t,
) -> c_int {
    let st = &mut *(arg as *mut ReplayState);
    if byteswap != 0 {
        return 95; // written by a host of the other endianness: not supported
    }
    let lrw = &*(lr as *const sys::lr_write_t);
    let hdr = std::mem::size_of::<sys::lr_write_t>();
    let len = lrw.lr_length;
    // A record that is only a header is a WR_INDIRECT one. libzpool read its
    // block, and put the data after the header all the same.
    let reclen = lrw.lr_common.lrc_reclen as usize;
    if reclen != hdr && reclen < hdr + len as usize {
        return libc_errno::EINVAL;
    }
    let tx = sys::dmu_tx_create(st.os);
    sys::dmu_tx_hold_write(tx, lrw.lr_foid, lrw.lr_offset, len as c_int);
    let err = sys::dmu_tx_assign(tx, sys::DMU_TX_WAIT);
    if err != 0 {
        sys::dmu_tx_abort(tx);
        if err == libc_errno::ENOENT {
            // The object was created in a txg that never synced: only
            // writes are logged, not creations, so it is gone.
            return 0;
        }
        if err == libc_errno::EIO || err == libc_errno::EBADE {
            // The write covers part of a block that cannot be read back
            // (dmu_tx_hold_write reads it first). An error here would make
            // zil_replay drop the rest of the log, and lose the writes to
            // every other object: skip this one only.
            st.skipped += 1;
            return 0;
        }
        return err;
    }
    sys::dmu_write(
        st.os,
        lrw.lr_foid,
        lrw.lr_offset,
        len,
        (lr as *const u8).add(hdr) as *const c_void,
        tx,
        0,
    );
    sys::zil_replaying(st.zilog, tx);
    sys::dmu_tx_commit(tx);
    st.replayed += 1;
    0
}
