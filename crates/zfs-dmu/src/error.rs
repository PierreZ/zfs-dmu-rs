use std::fmt;
use std::io;

/// Result alias used throughout the crate.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// An error returned by libzpool, or a misuse caught on the Rust side before
/// it could reach libzpool (which would otherwise `abort()` the process).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    op: &'static str,
    errno: i32,
    detail: Option<String>,
}

impl Error {
    pub(crate) fn from_errno(op: &'static str, errno: i32) -> Self {
        Error {
            op,
            errno,
            detail: None,
        }
    }

    pub(crate) fn invalid(op: &'static str, detail: impl Into<String>) -> Self {
        Error {
            op,
            errno: libc_errno::EINVAL,
            detail: Some(detail.into()),
        }
    }

    pub(crate) fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    /// The libzpool (or libc) function that failed.
    pub fn op(&self) -> &'static str {
        self.op
    }

    /// The raw `errno` value. ZFS reuses some errnos with its own meaning:
    /// `EBADE` is a checksum error (`ECKSUM`), `EBADR` is `EFRAGS`, ...
    pub fn errno(&self) -> i32 {
        self.errno
    }

    /// `true` when the error means "does not exist" (`ENOENT`).
    pub fn is_not_found(&self) -> bool {
        self.errno == libc_errno::ENOENT
    }

    /// `true` when the error means "already exists" (`EEXIST`).
    pub fn is_already_exists(&self) -> bool {
        self.errno == libc_errno::EEXIST
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match zfs_errno_name(self.errno) {
            Some(name) => write!(f, "{} failed: {name} ({})", self.op, self.errno)?,
            None => write!(
                f,
                "{} failed: {}",
                self.op,
                io::Error::from_raw_os_error(self.errno)
            )?,
        }
        if let Some(d) = &self.detail {
            write!(f, " ({d})")?;
        }
        Ok(())
    }
}

impl std::error::Error for Error {}

impl From<Error> for io::Error {
    fn from(e: Error) -> Self {
        io::Error::new(io::Error::from_raw_os_error(e.errno).kind(), e)
    }
}

/// ZFS-specific error codes (`zfs_errno_t` in `sys/fs/zfs.h`), and the
/// errnos ZFS gives its own meaning to.
const ZFS_ERRNOS: &[&str] = &[
    "ZFS_ERR_CHECKPOINT_EXISTS",
    "ZFS_ERR_DISCARDING_CHECKPOINT",
    "ZFS_ERR_NO_CHECKPOINT",
    "ZFS_ERR_DEVRM_IN_PROGRESS",
    "ZFS_ERR_VDEV_TOO_BIG",
    "ZFS_ERR_IOC_CMD_UNAVAIL",
    "ZFS_ERR_IOC_ARG_UNAVAIL",
    "ZFS_ERR_IOC_ARG_REQUIRED",
    "ZFS_ERR_IOC_ARG_BADTYPE",
    "ZFS_ERR_WRONG_PARENT",
    "ZFS_ERR_FROM_IVSET_GUID_MISSING",
    "ZFS_ERR_FROM_IVSET_GUID_MISMATCH",
    "ZFS_ERR_SPILL_BLOCK_FLAG_MISSING",
    "ZFS_ERR_UNKNOWN_SEND_STREAM_FEATURE",
    "ZFS_ERR_EXPORT_IN_PROGRESS",
    "ZFS_ERR_BOOKMARK_SOURCE_NOT_ANCESTOR",
    "ZFS_ERR_STREAM_TRUNCATED",
    "ZFS_ERR_STREAM_LARGE_BLOCK_MISMATCH",
    "ZFS_ERR_RESILVER_IN_PROGRESS",
    "ZFS_ERR_REBUILD_IN_PROGRESS",
    "ZFS_ERR_BADPROP",
    "ZFS_ERR_VDEV_NOTSUP",
    "ZFS_ERR_NOT_USER_NAMESPACE",
    "ZFS_ERR_RESUME_EXISTS",
    "ZFS_ERR_CRYPTO_NOTSUP",
    "ZFS_ERR_RAIDZ_EXPAND_IN_PROGRESS",
    "ZFS_ERR_ASHIFT_MISMATCH",
    "ZFS_ERR_STREAM_LARGE_MICROZAP",
    "ZFS_ERR_TOO_MANY_SITOUTS",
];

fn zfs_errno_name(errno: i32) -> Option<&'static str> {
    match errno {
        52 => Some("ECKSUM (checksum error)"),              // EBADE
        53 => Some("EFRAGS (not enough contiguous space)"), // EBADR
        85 => Some("ERESTART (transaction group full, retry)"),
        1024.. => ZFS_ERRNOS.get((errno - 1024) as usize).copied(),
        _ => None,
    }
}

/// Turn a libzpool `int` return code into a `Result`.
pub(crate) fn check(op: &'static str, rc: i32) -> Result<()> {
    if rc == 0 {
        Ok(())
    } else {
        Err(Error::from_errno(op, rc))
    }
}

/// The handful of errno values we need, without pulling in `libc`.
pub(crate) mod libc_errno {
    pub const ENOENT: i32 = 2;
    pub const EIO: i32 = 5;
    pub const ESRCH: i32 = 3;
    pub const EEXIST: i32 = 17;
    pub const EAGAIN: i32 = 11;
    pub const EACCES: i32 = 13;
    /// ZFS's `ECKSUM`.
    pub const EBADE: i32 = 52;
    pub const EBUSY: i32 = 16;
    pub const EINVAL: i32 = 22;
    pub const EOVERFLOW: i32 = 75;
}
