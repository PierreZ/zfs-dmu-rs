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
        write!(
            f,
            "{} failed: {}",
            self.op,
            io::Error::from_raw_os_error(self.errno)
        )?;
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
    pub const ESRCH: i32 = 3;
    pub const EEXIST: i32 = 17;
    pub const EINVAL: i32 = 22;
    pub const EOVERFLOW: i32 = 75;
}
