//! dbufs: the DMU's in-memory blocks, used directly.
//!
//! `dmu_read` and `dmu_write` copy between your buffer and the dbufs that
//! cache each block. `Objset::with_block` (`dmu_buf_hold`) lends you the
//! dbuf's bytes instead, and `Tx::modify_block` (`dmu_buf_will_dirty`) lets
//! you change them in place. This example measures both and shows what
//! "dirty" means.
//!
//! ```text
//! zfs-dmu-dbufs [size-in-MiB]     # default 64
//! ```

use std::time::Instant;

use zfs_dmu::{ObjectType, Pool, Result};

fn noise(len: usize, mut x: u64) -> Vec<u8> {
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

fn main() -> Result<()> {
    let mib: usize = std::env::args()
        .nth(1)
        .map(|a| a.parse().expect("size in MiB"))
        .unwrap_or(64);
    let dir = tempfile::tempdir().unwrap();
    let vdev = Pool::create_file_vdev(dir.path().join("vdev"), 1 << 30)?;
    let pool = Pool::create("dbufs", &[vdev])?;
    pool.create_objset("os")?;
    let os = pool.open_objset("os")?;

    let size = mib << 20;
    let block = 128 << 10;
    let mut tx = os.tx();
    tx.hold_new_object()
        .hold_new_object()
        .hold_new_object_write(0, size as u64);
    let mut tx = tx.assign()?;
    let big = tx.create_object(ObjectType::UINT8_DATA)?;
    tx.write(big, 0, &noise(size, 1))?;
    let counters = tx.create_object_with(ObjectType::UINT64_DATA, 4096, 0)?;
    tx.write(counters, 0, &[0; 4096])?;
    tx.commit_sync();

    println!("== {mib} MiB that is in the ARC, in 128 KiB blocks");
    let mut buf = vec![0u8; block];
    let rate = |d: std::time::Duration| size as f64 / d.as_secs_f64() / (1 << 30) as f64;
    let blocks = || (0..size).step_by(block).map(|o| o as u64);
    // Warm up the dbuf cache once.
    for off in blocks() {
        os.read(big, off, &mut buf)?;
    }
    let t = Instant::now();
    for off in blocks() {
        os.read(big, off, &mut buf)?;
    }
    let copy = t.elapsed();
    let t = Instant::now();
    let mut touched = 0u64;
    for off in blocks() {
        touched += os.with_block(big, off, |_, b| b.len() as u64)?;
    }
    let borrow = t.elapsed();
    assert_eq!(touched, size as u64);
    println!(
        "  get the bytes, dmu_read (copy out):    {:7.2} GiB/s",
        rate(copy)
    );
    println!(
        "  get the bytes, dmu_buf_hold (borrow):  {:7.2} GiB/s",
        rate(borrow)
    );

    let sum = |b: &[u8]| b.iter().map(|&x| x as u64).sum::<u64>();
    let t = Instant::now();
    let mut s1 = 0;
    for off in blocks() {
        os.read(big, off, &mut buf)?;
        s1 += sum(&buf);
    }
    let copy_sum = t.elapsed();
    let t = Instant::now();
    let mut s2 = 0;
    for off in blocks() {
        s2 += os.with_block(big, off, |_, b| sum(b))?;
    }
    let borrow_sum = t.elapsed();
    assert_eq!(s1, s2);
    println!(
        "  copy out, then sum every byte:         {:7.2} GiB/s",
        rate(copy_sum)
    );
    println!(
        "  borrow, sum every byte in place:       {:7.2} GiB/s",
        rate(borrow_sum)
    );
    println!("  (borrowing skips the memcpy: the win for consumers that pass data along,");
    println!("   like Lustre's zero-copy bulk I/O. For per-byte work the copy is cheap");
    println!("   next to the work itself, and here in-place summing even came out slower,");
    println!("   probably because memcpy leaves the block in the CPU cache)\n");

    println!("== 20000 increments of counters in one 4 KiB block, one tx each");
    let n = 20_000u64;
    let t = Instant::now();
    for i in 0..n {
        let slot = (i % 512) * 8;
        let mut tx = os.tx();
        tx.hold_write(counters, 0, 4096);
        let mut tx = tx.assign()?;
        let mut v = [0u8; 8];
        os.read(counters, slot, &mut v)?;
        tx.write(counters, slot, &(u64::from_le_bytes(v) + 1).to_le_bytes())?;
        tx.commit();
    }
    let rmw = t.elapsed();
    let t = Instant::now();
    for i in 0..n {
        let slot = ((i % 512) * 8) as usize;
        let mut tx = os.tx();
        tx.hold_write(counters, 0, 4096);
        let mut tx = tx.assign()?;
        tx.modify_block(counters, 0, |_, b| {
            let v = u64::from_le_bytes(b[slot..slot + 8].try_into().unwrap());
            b[slot..slot + 8].copy_from_slice(&(v + 1).to_le_bytes());
        })?;
        tx.commit();
    }
    let inplace = t.elapsed();
    os.sync();
    let total: u64 = os
        .read_vec(counters, 0, 4096)?
        .chunks(8)
        .map(|c| u64::from_le_bytes(c.try_into().unwrap()))
        .sum();
    assert_eq!(total, 2 * n);
    let tps = |d: std::time::Duration| n as f64 / d.as_secs_f64();
    println!("  dmu_read + dmu_write:        {:>8.0} tx/s", tps(rmw));
    println!("  dmu_buf_will_dirty in place: {:>8.0} tx/s", tps(inplace));
    println!("  all {} increments are there", 2 * n);
    println!("  (the transaction itself dominates; in-place saves the lookups and copies)\n");

    println!("== dirty data is visible at once, the snapshot keeps the old block");
    pool.snapshot("os", "before")?;
    let mut tx = os.tx();
    tx.hold_write(counters, 0, 4096);
    let mut tx = tx.assign()?;
    tx.modify_block(counters, 0, |_, b| {
        b[..8].copy_from_slice(&u64::MAX.to_le_bytes())
    })?;
    let txg = tx.txg();
    tx.commit();
    let first = |os: &zfs_dmu::Objset| -> Result<u64> {
        os.with_block(counters, 0, |_, b| {
            u64::from_le_bytes(b[..8].try_into().unwrap())
        })
    };
    println!(
        "  committed in txg {txg}, last synced txg {}",
        pool.last_synced_txg()
    );
    println!(
        "  live objset reads {:#x} (the dbuf's dirty data)",
        first(&os)?
    );
    let snap = pool.open_objset_readonly("os@before")?;
    println!(
        "  os@before reads   {:#x} (its own dbuf, the old block)",
        first(&snap)?
    );
    drop(snap);
    drop(os);
    pool.destroy()
}
