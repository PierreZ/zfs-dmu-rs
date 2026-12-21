//! Send streams: `zfs send` and `zfs receive`, straight on the DMU.
//!
//! A send stream serializes the difference between two snapshots (or a
//! whole snapshot) as a sequence of records: `BEGIN`, then `OBJECT`,
//! `FREEOBJECTS`, `WRITE`, `FREE`, ... and `END`. Thanks to birth txgs, an
//! incremental stream only visits blocks born after the base snapshot (see
//! `docs/dmu.md`, section 7). Receiving replays the records into a new
//! dataset (or on top of the base snapshot) in another pool, or the same
//! one, and creates the snapshot at the end.

use std::ffi::CString;
use std::io::Write;
use std::os::raw::{c_int, c_void};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::ptr;

use zfs_dmu_sys as sys;

use crate::error::{check, libc_errno, Error, Result};
use crate::pool::Pool;

/// Size of one stream record header (`sizeof (dmu_replay_record_t)`).
/// `sys/zfs_ioctl.h`, which defines the record, is not installed; the
/// layout is part of the stream format, so it does not change.
const DRR_RECORD_SIZE: usize = 312;

struct Sink<'a> {
    out: &'a mut dyn Write,
    bytes: u64,
    error: Option<std::io::Error>,
}

unsafe extern "C" fn send_out(
    _os: *mut sys::objset_t,
    buf: *mut c_void,
    len: c_int,
    arg: *mut c_void,
) -> c_int {
    let sink = &mut *(arg as *mut Sink<'_>);
    let data = std::slice::from_raw_parts(buf as *const u8, len as usize);
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sink.out.write_all(data)));
    match res {
        Ok(Ok(())) => {
            sink.bytes += len as u64;
            0
        }
        Ok(Err(e)) => {
            let errno = e.raw_os_error().unwrap_or(libc_errno::EIO);
            sink.error = Some(e);
            errno
        }
        Err(_) => libc_errno::EIO,
    }
}

impl Pool {
    fn snapshot_cname(&self, op: &'static str, snapshot: &str) -> Result<CString> {
        if !snapshot.contains('@') {
            return Err(Error::invalid(
                op,
                format!("{snapshot:?} is not a snapshot"),
            ));
        }
        let full = self.dataset_name(op, snapshot)?;
        crate::pool::check_snapshot_name(op, full.to_str().unwrap())?;
        Ok(full)
    }

    /// Write a send stream of `<pool>/<snapshot>` (`"dataset@snap"`) to
    /// `out`, like `zfs send -Lec`: a full stream, or with `from`
    /// (`"dataset@base"`, an earlier snapshot of the same dataset) an
    /// incremental one. Blocks are sent as stored: compressed, embedded, and
    /// large blocks are kept as they are. Returns the stream size in bytes.
    pub fn send(&self, snapshot: &str, from: Option<&str>, out: &mut dyn Write) -> Result<u64> {
        const OP: &str = "dmu_send";
        let to = self.snapshot_cname(OP, snapshot)?;
        let from = from.map(|f| self.snapshot_cname(OP, f)).transpose()?;
        let mut sink = Sink {
            out,
            bytes: 0,
            error: None,
        };
        let mut params = sys::dmu_send_outparams_t {
            dso_outfunc: Some(send_out),
            dso_arg: &mut sink as *mut Sink<'_> as *mut c_void,
            dso_dryrun: 0,
        };
        let mut off: sys::offset_t = 0;
        let rc = unsafe {
            sys::dmu_send(
                to.as_ptr(),
                from.as_ref().map_or(ptr::null(), |f| f.as_ptr()),
                1, // embedok: keep embedded block pointers
                1, // large_block_ok
                1, // compressok: send compressed blocks as they are
                0, // rawok (encryption)
                0, // savedok (resumable receives)
                0,
                0,
                ptr::null(),
                -1, // outfd: unused, the output goes through send_out
                &mut off,
                &mut params,
            )
        };
        if let Some(e) = sink.error.take() {
            return Err(Error::from_errno(OP, rc).with_detail(e.to_string()));
        }
        check(OP, rc)?;
        Ok(sink.bytes)
    }

    /// Receive the send stream in the file `stream` as the snapshot
    /// `<pool>/<target>` (`"dataset@snap"`), like `zfs receive`.
    ///
    /// For a full stream, `dataset` must not exist; it is created. For an
    /// incremental stream, `dataset` must exist, its latest snapshot must be
    /// the stream's base, and it must not have been modified since.
    pub fn receive(&self, target: &str, stream: impl AsRef<Path>) -> Result<()> {
        const OP: &str = "dmu_recv";
        let full = self.snapshot_cname(OP, target)?;
        let s = full.to_str().unwrap();
        let (fs, snap) = s.split_once('@').unwrap();
        let tofs = CString::new(fs).unwrap();
        let tosnap = CString::new(snap).unwrap();
        let path = CString::new(stream.as_ref().as_os_str().as_bytes())
            .map_err(|_| Error::invalid(OP, "path contains a NUL byte"))?;

        let mut fp: *mut sys::zfs_file_t = ptr::null_mut();
        check(OP, unsafe {
            sys::zfs_file_open(
                path.as_ptr(),
                0, /* O_RDONLY */
                0,
                ptr::null_mut(),
                &mut fp,
            )
        })?;
        let res = unsafe { receive_from(&tofs, &tosnap, fp) };
        unsafe { sys::zfs_file_close(fp) };
        res
    }
}

unsafe fn receive_from(tofs: &CString, tosnap: &CString, fp: *mut sys::zfs_file_t) -> Result<()> {
    const OP: &str = "dmu_recv_begin";
    // Like zfs_ioc_recv: the caller reads the BEGIN record, dmu_recv reads
    // the rest of the stream from the file.
    let mut begin = [0u64; DRR_RECORD_SIZE / 8];
    let mut resid: isize = 0;
    check(
        OP,
        sys::zfs_file_read(
            fp,
            begin.as_mut_ptr() as *mut c_void,
            DRR_RECORD_SIZE,
            &mut resid,
        ),
    )?;
    let drr_type = begin[0] as u32;
    if resid != 0 || (drr_type != 0 && drr_type.swap_bytes() != 0) {
        return Err(Error::invalid(OP, "not a send stream (no BEGIN record)"));
    }
    let mut drc: Box<sys::dmu_recv_cookie_t> = Box::new(std::mem::zeroed());
    let mut off: sys::offset_t = DRR_RECORD_SIZE as sys::offset_t;
    let rc = sys::dmu_recv_begin(
        tofs.as_ptr(),
        tosnap.as_ptr(),
        begin.as_mut_ptr() as *mut sys::dmu_replay_record_t,
        0, // force
        0, // heal
        0, // resumable
        ptr::null_mut(),
        ptr::null_mut(),
        ptr::null(),
        &mut *drc,
        fp,
        &mut off,
    );
    if rc != 0 {
        // The messages libzfs prints for the same errors.
        let detail = match rc {
            26 => "destination has been modified since the stream's base snapshot",
            19 => "the stream's base snapshot does not exist on the destination",
            17 => "destination already exists (full stream) or has that snapshot",
            1033 => "the parent of the destination is not a filesystem",
            _ => "",
        };
        let e = Error::from_errno(OP, rc);
        return Err(if detail.is_empty() {
            e
        } else {
            e.with_detail(detail)
        });
    }
    // dmu_recv_stream cleans up after itself on error.
    check("dmu_recv_stream", sys::dmu_recv_stream(&mut *drc, &mut off))?;
    check(
        "dmu_recv_end",
        sys::dmu_recv_end(&mut *drc, ptr::null_mut()),
    )
}
