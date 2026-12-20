//! Rough throughput numbers for the DMU running in userspace on a file
//! vdev: sequential writes, random small overwrites, cached and uncached
//! reads, and transaction rate. Not a rigorous benchmark: the file lives in
//! the host's page cache, and libzpool uses the ARC on top of it.
//!
//! ```text
//! zfs-dmu-bench [size-in-MiB]     # default 256
//! ```

use std::time::Instant;

use zfs_dmu::{ObjectType, Pool, Result};

fn rate(bytes: u64, secs: f64) -> String {
    format!("{:>8.1} MiB/s", bytes as f64 / secs / (1 << 20) as f64)
}

fn main() -> Result<()> {
    let mib: u64 = std::env::args()
        .nth(1)
        .map(|a| a.parse().expect("a number"))
        .unwrap_or(256);
    let size = mib << 20;
    let chunk = 8u64 << 20;
    let dir = tempfile::tempdir().unwrap();
    let vdev = Pool::create_file_vdev(dir.path().join("vdev"), (size * 3).max(1 << 30))?;
    let pool = Pool::create("bench", &[vdev])?;
    pool.create_objset("os")?;
    let os = pool.open_objset("os")?;

    // Pseudo-random data so compression does not cheat.
    let mut x = 88172645463325252u64;
    let buf: Vec<u8> = (0..chunk)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect();

    // Sequential write, 128 KiB blocks, 8 MiB per transaction.
    let mut tx = os.tx();
    tx.hold_new_object();
    let mut tx = tx.assign()?;
    let obj = tx.create_object(ObjectType::UINT8_DATA)?;
    tx.commit();
    let t = Instant::now();
    let mut off = 0;
    while off < size {
        let mut tx = os.tx();
        tx.hold_write(obj, off, chunk);
        let mut tx = tx.assign()?;
        tx.write(obj, off, &buf)?;
        tx.commit();
        off += chunk;
    }
    let committed = t.elapsed().as_secs_f64();
    os.sync();
    let synced = t.elapsed().as_secs_f64();
    println!(
        "sequential write {mib} MiB:  {} committed, {} on disk",
        rate(size, committed),
        rate(size, synced)
    );

    // Cached read (ARC).
    let t = Instant::now();
    let mut out = vec![0u8; chunk as usize];
    let mut off = 0;
    while off < size {
        os.read(obj, off, &mut out)?;
        off += chunk;
    }
    println!(
        "sequential read (ARC):    {}",
        rate(size, t.elapsed().as_secs_f64())
    );

    // Random 4 KiB overwrites inside 128 KiB blocks: each one is a
    // read-modify-write of a whole block.
    let n = 2000u64;
    let t = Instant::now();
    for i in 0..n {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let off = (x % (size / 4096)) * 4096;
        let mut tx = os.tx();
        tx.hold_write(obj, off, 4096);
        let mut tx = tx.assign()?;
        tx.write(obj, off, &buf[(i as usize % 1000) * 4096..][..4096])?;
        tx.commit();
    }
    os.sync();
    let secs = t.elapsed().as_secs_f64();
    println!(
        "random 4 KiB overwrites:  {:>8.0} tx/s (each dirties a 128 KiB block; {} logical, synced)",
        n as f64 / secs,
        rate(n * 4096, secs).trim()
    );

    // Uncached read: export + import empties the ARC for this pool.
    drop(os);
    let name = pool.name().to_owned();
    pool.export()?;
    let pool = Pool::import(&name, &[dir.path()])?;
    let os = pool.open_objset("os")?;
    let t = Instant::now();
    let mut off = 0;
    while off < size {
        os.read(obj, off, &mut out)?;
        off += chunk;
    }
    println!(
        "sequential read (cold):   {}  (checksums verified, decompressed)",
        rate(size, t.elapsed().as_secs_f64())
    );

    // Empty transactions: the fixed cost of declare/assign/commit.
    let t = Instant::now();
    let n = 20_000;
    for _ in 0..n {
        let mut tx = os.tx();
        tx.hold_bonus(obj);
        tx.assign()?.commit();
    }
    println!(
        "empty transactions:       {:>8.0} tx/s",
        n as f64 / t.elapsed().as_secs_f64()
    );

    drop(os);
    pool.destroy()
}
