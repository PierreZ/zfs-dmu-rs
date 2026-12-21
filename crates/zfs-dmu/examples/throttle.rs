//! The write throttle: what happens when a writer produces dirty data
//! faster than the pool can sync it.
//!
//! The same sequential write (256 MiB in 128 KiB transactions) runs three
//! times, with a smaller `zfs_dirty_data_max` each time. For each run it
//! shows how long `dmu_tx_assign` took (the throttle delays transactions
//! there, before anything is modified) and how many txgs the write was
//! spread over.
//!
//! - With plenty of room (the default, 10% of RAM), assigning almost never
//!   waits, until it suddenly does: the writer runs ahead at memory speed
//!   and then stalls for a long time while a big txg syncs.
//! - With a moderate limit, transactions are delayed a little each past
//!   60% of it, so the writer settles at the speed the pool syncs: small
//!   waits, small txgs, no long stall.
//! - With a tiny limit, the throttle chokes the writer: many small txgs,
//!   each paying the fixed cost of a sync.
//!
//! ```text
//! zfs-dmu-throttle [MiB]     # default 256
//! ```

use std::time::{Duration, Instant};

use zfs_dmu::{tunables, ObjectType, Objset, Pool, Result};

const MIB: u64 = 1 << 20;
const CHUNK: usize = 128 << 10;

struct Run {
    elapsed: Duration,
    waits: Vec<Duration>,
    txgs: u64,
}

fn run(os: &Objset, total: u64) -> Result<Run> {
    let data = vec![0x5au8; CHUNK];
    let mut b = os.tx();
    b.hold_new_object();
    let mut tx = b.assign()?;
    let obj = tx.create_object_with(ObjectType::UINT8_DATA, CHUNK as u32, 0)?;
    tx.commit_sync();

    let (mut first, mut last) = (0, 0);
    let mut waits = Vec::new();
    let start = Instant::now();
    let mut off = 0;
    while off < total {
        let mut b = os.tx();
        b.hold_write(obj, off, CHUNK as u64);
        let t = Instant::now();
        let mut tx = b.assign()?;
        waits.push(t.elapsed());
        // Make every block different, or compression (lz4 by default on
        // our pools) would squeeze the data to nothing.
        let mut block = data.clone();
        block[..8].copy_from_slice(&off.to_le_bytes());
        tx.write(obj, off, &block)?;
        if first == 0 {
            first = tx.txg();
        }
        last = tx.txg();
        tx.commit();
        off += CHUNK as u64;
    }
    os.sync();
    let elapsed = start.elapsed();
    os.destroy_object(obj)?;
    os.sync();
    waits.sort();
    Ok(Run {
        elapsed,
        waits,
        txgs: last - first + 1,
    })
}

fn pct(w: &[Duration], p: f64) -> Duration {
    w[((w.len() - 1) as f64 * p) as usize]
}

fn main() -> Result<()> {
    let total = std::env::args()
        .nth(1)
        .map(|a| a.parse::<u64>().expect("size in MiB"))
        .unwrap_or(256)
        * MIB;
    let dir = tempfile::tempdir().expect("cannot create a temporary directory");
    let vdev = Pool::create_file_vdev(dir.path().join("throttle.img"), 4 * total.max(64 * MIB))?;
    let pool = Pool::create("throttle", &[vdev])?;
    pool.create_objset("os")?;
    // Incompressible enough: no compression at all, to keep it simple.
    pool.set_property("os", "compression", "off")?;
    let os = pool.open_objset("os")?;

    let default = tunables::dirty_data_max();
    println!(
        "writing {} MiB in {} KiB transactions; delay starts at {}% of dirty_data_max\n",
        total / MIB,
        CHUNK >> 10,
        tunables::delay_min_dirty_percent()
    );
    println!(
        "{:>16} {:>8} {:>9} {:>5}   {:>9} {:>9} {:>9}  {:>7}",
        "dirty_data_max", "time", "MiB/s", "txgs", "p50 wait", "p99 wait", "max wait", ">1 ms"
    );
    for limit in [default, 32 * MIB, 4 * MIB] {
        tunables::set_dirty_data_max(limit);
        let r = run(&os, total)?;
        let slow = r
            .waits
            .iter()
            .filter(|w| **w > Duration::from_millis(1))
            .count();
        println!(
            "{:>12} MiB {:>7.2}s {:>9.1} {:>5}   {:>9.1?} {:>9.1?} {:>9.1?}  {:>6.1}%",
            limit / MIB,
            r.elapsed.as_secs_f64(),
            total as f64 / MIB as f64 / r.elapsed.as_secs_f64(),
            r.txgs,
            pct(&r.waits, 0.5),
            pct(&r.waits, 0.99),
            r.waits.last().unwrap(),
            100.0 * slow as f64 / r.waits.len() as f64
        );
    }
    tunables::set_dirty_data_max(default);
    println!(
        "\nTypical shape (numbers vary by machine): the default limit lets the writer\n\
         run ahead, then stall for tens of ms at once; a moderate limit spreads that\n\
         cost over many tiny waits and syncs smaller txgs; a tiny one makes so many\n\
         txgs that their fixed cost dominates."
    );
    drop(os);
    pool.destroy()
}
