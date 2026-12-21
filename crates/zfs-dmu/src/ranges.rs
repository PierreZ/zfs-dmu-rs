//! Keeps object data from changing while the intent log writes it out.
//!
//! `dmu_sync` writes a dirty block straight from its dbuf, for a
//! `WR_INDIRECT` log record. Changing or freeing the block before that I/O
//! completes breaks its checksum, or trips an `ASSERT`. The ZPL and zvols
//! protect against that with range locks; this is a small version of them.
//!
//! Log I/O completes without waiting for a transaction group or for any lock
//! of this crate, so a writer can wait for it with its transaction open.

use std::sync::{Condvar, Mutex, MutexGuard, PoisonError, RwLockWriteGuard};

use crate::Objset;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Range {
    object: u64,
    start: u64,
    end: u64,
}

impl Range {
    fn new(object: u64, offset: u64, len: u64) -> Range {
        Range {
            object,
            start: offset,
            end: offset.saturating_add(len),
        }
    }

    fn overlaps(&self, o: &Range) -> bool {
        self.object == o.object && self.start < o.end && o.start < self.end
    }
}

#[derive(Default)]
struct State {
    /// Ranges being changed or freed.
    changing: Vec<Range>,
    /// Blocks being written by the intent log.
    logging: Vec<Range>,
}

#[derive(Default)]
pub(crate) struct RangeLocks {
    state: Mutex<State>,
    released: Condvar,
}

fn remove(v: &mut Vec<Range>, r: Range) {
    if let Some(i) = v.iter().position(|x| *x == r) {
        v.swap_remove(i);
    }
}

impl RangeLocks {
    fn wait(&self, busy: impl Fn(&State) -> bool) -> MutexGuard<'_, State> {
        let s = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        self.released
            .wait_while(s, |s| busy(s))
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn start_logging(&self, object: u64, offset: u64, len: u64) {
        let r = Range::new(object, offset, len);
        self.wait(|s| s.changing.iter().any(|c| c.overlaps(&r)))
            .logging
            .push(r);
    }

    pub(crate) fn end_logging(&self, object: u64, offset: u64, len: u64) {
        let mut s = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        remove(&mut s.logging, Range::new(object, offset, len));
        self.released.notify_all();
    }
}

/// The right to change a range of an object's data, see
/// [`Objset::lock_data`].
pub(crate) struct DataGuard<'a> {
    _buf: RwLockWriteGuard<'a, ()>,
    locks: &'a RangeLocks,
    range: Range,
}

impl Drop for DataGuard<'_> {
    fn drop(&mut self) {
        let mut s = self
            .locks
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        remove(&mut s.changing, self.range);
        self.locks.released.notify_all();
    }
}

impl Objset<'_> {
    /// Wait until nobody borrows the data of this objset, and until the
    /// intent log is not writing this range out. Every call that changes or
    /// frees object data in place must hold this.
    pub(crate) fn lock_data(&self, object: u64, offset: u64, len: u64) -> DataGuard<'_> {
        // In this order: a thread waiting for `buf_lock` must not make the
        // intent log wait, since the borrower may be committing it.
        let buf = self
            .buf_lock
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let range = Range::new(object, offset, len);
        self.ranges
            .wait(|s| s.logging.iter().any(|l| l.overlaps(&range)))
            .changing
            .push(range);
        DataGuard {
            _buf: buf,
            locks: &self.ranges,
            range,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlap() {
        let r = Range::new(1, 100, 50);
        assert!(r.overlaps(&Range::new(1, 149, 1)));
        assert!(!r.overlaps(&Range::new(1, 150, 1)));
        assert!(!r.overlaps(&Range::new(1, 0, 100)));
        assert!(!r.overlaps(&Range::new(2, 100, 50)));
        // "To the end of the object".
        assert!(r.overlaps(&Range::new(1, 0, u64::MAX)));
        assert!(r.overlaps(&Range::new(1, 120, u64::MAX)));
    }
}
