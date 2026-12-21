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

use zfs_dmu_sys as sys;

use crate::error::libc_errno;

/// The open intent log of an objset.
pub(crate) struct Zil {
    pub(crate) zilog: *mut sys::zilog_t,
    // zil_sums_t, over-allocated: its size comes from our bindings, and
    // libzpool only needs it to stay put while the log is open.
    sums: Box<[u64]>,
    pub(crate) replayed: u64,
    pub(crate) skipped: u64,
}

impl Zil {
    /// `zil_open` + `zil_replay`, as zvols do when they are opened.
    pub(crate) unsafe fn open(os: *mut sys::objset_t) -> Zil {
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
            replayed: state.replayed,
            skipped: state.skipped,
        }
    }

    pub(crate) unsafe fn close(&mut self) {
        sys::zil_close(self.zilog);
        sys::zil_sums_fini(self.sums.as_mut_ptr() as *mut sys::zil_sums_t);
    }

    /// Log a write that was just done in `tx` (the `zvol_log_write` recipe):
    /// small writes carry their data in the record (`WR_COPIED`), larger ones
    /// are copied from the DMU when the log block is written
    /// (`WR_NEED_COPY`).
    pub(crate) unsafe fn log_write(
        &self,
        os: *mut sys::objset_t,
        tx: *mut sys::dmu_tx_t,
        object: u64,
        offset: u64,
        data: &[u8],
    ) {
        let hdr = std::mem::size_of::<sys::lr_write_t>();
        let copied = data.len() as u64 <= sys::zil_max_copied_data(self.zilog);
        let itx = sys::zil_itx_create(
            sys::TX_WRITE as u64,
            hdr + if copied { data.len() } else { 0 },
        );
        (*itx).itx_wr_state = if copied {
            sys::WR_COPIED
        } else {
            sys::WR_NEED_COPY
        };
        (*itx).itx_private = os as *mut c_void;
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

/// Fill in the data of a `WR_NEED_COPY` record when its log block is
/// written (`zvol_get_data` for immediate writes). We never create
/// `WR_INDIRECT` records (`buf == NULL`), which would need `dmu_sync`.
unsafe extern "C" fn get_data(
    arg: *mut c_void,
    _gen: u64,
    lr: *mut sys::lr_write_t,
    buf: *mut c_char,
    _lwb: *mut sys::lwb,
    _zio: *mut sys::zio_t,
) -> c_int {
    if buf.is_null() {
        return 95; // ENOTSUP: the ZIL falls back to waiting for the txg
    }
    sys::dmu_read(
        arg as *mut sys::objset_t,
        (*lr).lr_foid,
        (*lr).lr_offset,
        (*lr).lr_length,
        buf as *mut c_void,
        sys::DMU_READ_NO_PREFETCH,
    )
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
    if (lrw.lr_common.lrc_reclen as usize) < hdr + len as usize {
        return libc_errno::EINVAL; // no data: never logged by this crate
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
