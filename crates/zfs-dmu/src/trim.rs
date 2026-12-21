//! TRIM and initialization: the two background passes over a leaf vdev's
//! *free* space (`zpool trim`, `zpool initialize`).
//!
//! Both walk the metaslabs of every leaf and touch only the ranges that no
//! block uses. TRIM tells the device that those ranges hold nothing (an
//! SSD can erase them ahead of time, a thin-provisioned LUN can give them
//! back); on a file vdev, libzpool punches holes in the file
//! (`fallocate(PUNCH_HOLE)`), so the file's disk usage shrinks.
//! Initialization does the opposite: it writes a pattern (`0xdeadbeef`) over
//! the free space, so that a thin-provisioned device allocates all of it
//! upfront and the first real writes do not pay for it.

use std::ffi::CString;

use zfs_dmu_sys as sys;

use crate::error::{Error, Result};
use crate::health::VdevStatus;
use crate::pool::{NvList, Pool};

/// What to do with a per-leaf background operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeafCommand {
    /// Start (or resume a suspended operation).
    Start,
    /// Stop and forget the progress.
    Cancel,
    /// Stop, keeping the progress: the next `Start` resumes from there.
    Suspend,
}

#[derive(Clone, Copy)]
enum Op {
    Trim { rate: u64 },
    Initialize,
}

impl Op {
    fn name(self) -> &'static str {
        match self {
            Op::Trim { .. } => "spa_vdev_trim",
            Op::Initialize => "spa_vdev_initialize",
        }
    }
}

fn is_leaf(v: &VdevStatus) -> bool {
    matches!(v.kind.as_str(), "file" | "disk")
}

impl Pool {
    /// Run `cmd` on the manual TRIM of every leaf vdev, at most `rate`
    /// bytes per second per leaf (0: as fast as possible). Starting returns
    /// once the TRIM threads run; [`Pool::wait_trim`] waits for them, and
    /// each leaf's progress is in [`VdevStatus::trim`].
    ///
    /// Fails with `EBUSY` if a TRIM is already running (or a RAID-Z
    /// expansion), `ESRCH` when canceling or suspending a TRIM that is not
    /// running, `EROFS` on an offline leaf.
    pub fn trim(&self, cmd: LeafCommand, rate: u64) -> Result<()> {
        self.leaf_op(Op::Trim { rate }, cmd)
    }

    /// Run `cmd` on the initialization of every leaf vdev: write a pattern
    /// over all free space. Progress is in [`VdevStatus::initialize`].
    /// Starting fails with `EBUSY` while an initialization runs; after one
    /// completed, starting again runs a new pass (`zpool initialize`
    /// refuses that, libzpool does not).
    pub fn initialize(&self, cmd: LeafCommand) -> Result<()> {
        self.leaf_op(Op::Initialize, cmd)
    }

    /// Wait until no leaf has an active TRIM; return the leaves' progress.
    pub fn wait_trim(&self) -> Result<Vec<(String, crate::LeafProgress)>> {
        self.wait_leaves(|v| v.trim)
    }

    /// Wait until no leaf is being initialized; return the leaves' progress.
    pub fn wait_initialize(&self) -> Result<Vec<(String, crate::LeafProgress)>> {
        self.wait_leaves(|v| v.initialize)
    }

    fn wait_leaves(
        &self,
        f: impl Fn(&VdevStatus) -> crate::LeafProgress,
    ) -> Result<Vec<(String, crate::LeafProgress)>> {
        loop {
            let tree = self.vdev_tree()?;
            let leaves: Vec<_> = tree
                .leaves()
                .into_iter()
                .filter(|v| is_leaf(v))
                .map(|v| (v.path.clone().unwrap_or_default(), f(v)))
                .collect();
            if leaves.iter().all(|(_, p)| !p.is_active()) {
                return Ok(leaves);
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    fn leaf_op(&self, op: Op, cmd: LeafCommand) -> Result<()> {
        let name = op.name();
        let code = match (op, cmd) {
            (Op::Trim { .. }, LeafCommand::Start) => sys::POOL_TRIM_START,
            (Op::Trim { .. }, LeafCommand::Cancel) => sys::POOL_TRIM_CANCEL,
            (Op::Trim { .. }, LeafCommand::Suspend) => sys::POOL_TRIM_SUSPEND,
            (Op::Initialize, LeafCommand::Start) => sys::POOL_INITIALIZE_START,
            (Op::Initialize, LeafCommand::Cancel) => sys::POOL_INITIALIZE_CANCEL,
            (Op::Initialize, LeafCommand::Suspend) => sys::POOL_INITIALIZE_SUSPEND,
        } as u64;
        let tree = self.vdev_tree()?;
        let guids: Vec<u64> = tree
            .leaves()
            .into_iter()
            .filter(|v| is_leaf(v))
            .map(|v| v.guid)
            .collect();
        if guids.is_empty() {
            return Err(Error::invalid(name, "the pool has no leaf vdev"));
        }
        let vdevs = NvList::new();
        for g in &guids {
            // The keys are only labels; libzpool reads the values.
            let k = CString::new(g.to_string()).unwrap();
            vdevs.add_u64(k.as_bytes_with_nul(), *g);
        }
        let errs = NvList::new();
        let failed = self.with_spa(|spa| unsafe {
            match op {
                Op::Trim { rate } => sys::spa_vdev_trim(spa, vdevs.0, code, rate, 0, 0, errs.0),
                Op::Initialize => sys::spa_vdev_initialize(spa, vdevs.0, code, errs.0),
            }
        });
        if failed == 0 {
            return Ok(());
        }
        // Report the first leaf's error, with every failing leaf listed.
        let mut first = 0i64;
        let mut which = Vec::new();
        for (g, v) in guids
            .iter()
            .zip(tree.leaves().into_iter().filter(|v| is_leaf(v)))
        {
            let k = CString::new(g.to_string()).unwrap();
            let mut e = 0i64;
            if unsafe { sys::nvlist_lookup_int64(errs.0, k.as_ptr(), &mut e) } == 0 {
                if first == 0 {
                    first = e;
                }
                which.push(v.path.clone().unwrap_or_else(|| g.to_string()));
            }
        }
        Err(
            Error::from_errno(name, if first == 0 { 5 } else { first as i32 })
                .with_detail(format!("failed on {}", which.join(", "))),
        )
    }
}
