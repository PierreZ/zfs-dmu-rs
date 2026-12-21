//! RAID-Z: parity, its cost per block size, losing disks, and expansion.
//!
//! A RAID-Z vdev stripes each block over its disks with `parity` parity
//! sectors per row, like RAID-5/6, but with variable-width stripes: every
//! block is its own full stripe, so there is no read-modify-write of
//! parity. The price is padding: small blocks pay much more parity than
//! large ones.
//!
//! ```text
//! zfs-dmu-raidz
//! ```

use std::fs::OpenOptions;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use zfs_dmu::{Layout, ObjectType, Objset, Pool, Result, Visit, VDEV_LABEL_START_SIZE};

const MIB: u64 = 1 << 20;
const DISK: u64 = 256 * MIB;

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

fn disks(dir: &Path, prefix: &str, n: usize) -> Result<Vec<PathBuf>> {
    (0..n)
        .map(|i| Pool::create_file_vdev(dir.join(format!("{prefix}{i}")), DISK))
        .collect()
}

fn new_object(os: &Objset, block_size: u32, data: &[u8]) -> Result<u64> {
    let mut b = os.tx();
    b.hold_new_object()
        .hold_new_object_write(0, data.len() as u64);
    let mut tx = b.assign()?;
    let obj = tx.create_object_with(ObjectType::UINT8_DATA, block_size, 0)?;
    tx.write(obj, 0, data)?;
    tx.commit_sync();
    Ok(obj)
}

/// Bytes allocated on the disks (data + parity + padding: the DVAs'
/// `asize`) per byte of data.
fn cost(os: &Objset, block_size: u32, seed: u64) -> Result<f64> {
    let data = noise(4 * MIB as usize, seed);
    let obj = new_object(os, block_size, &data)?;
    os.sync();
    let mut asize = 0;
    os.traverse(0, |bp| {
        if bp.bookmark.object == obj && bp.bookmark.level == 0 && !bp.hole {
            asize += bp.allocated();
        }
        Visit::Continue
    })?;
    Ok(asize as f64 / data.len() as f64)
}

/// Overwrite a disk between its front and back labels.
fn wipe(disk: &Path) {
    let f = OpenOptions::new().write(true).open(disk).unwrap();
    let junk = vec![0x5a; MIB as usize];
    let mut off = VDEV_LABEL_START_SIZE;
    while off + 2 * MIB <= DISK {
        f.write_at(&junk, off).unwrap();
        off += MIB;
    }
}

fn main() -> Result<()> {
    let dir = tempfile::tempdir().expect("cannot create a temporary directory");

    println!("1. what parity costs, per block size (4 disks, 512 B sectors)");
    println!("   {:>8} {:>8} {:>8}", "block", "raidz1", "raidz2");
    let mut pools = Vec::new();
    for parity in [1u8, 2] {
        let d = disks(dir.path(), &format!("cost{parity}-"), 4)?;
        let pool =
            Pool::create_with_layout(&format!("cost{parity}"), &d, Layout::Raidz { parity })?;
        pool.create_objset("os")?;
        pool.set_property("os", "compression", "off")?;
        pools.push(pool);
    }
    for (i, bs) in [512u32, 4096, 16384, 131072, 1 << 20]
        .into_iter()
        .enumerate()
    {
        let mut row = format!("   {:>6} K", bs as f64 / 1024.0);
        for pool in &pools {
            let os = pool.open_objset("os")?;
            row += &format!(" {:>7.2}x", cost(&os, bs, i as u64 + 1)?);
        }
        println!("{row}");
    }
    println!("   (ideal: 1.33x and 2.00x; a block of one sector still needs its parity sectors,");
    println!("    and every allocation is rounded up to a multiple of parity + 1 sectors)");
    for p in pools {
        p.destroy()?;
    }

    println!("\n2. raidz2 loses two whole disks");
    let d = disks(dir.path(), "r2-", 4)?;
    let pool = Pool::create_with_layout("r2", &d, Layout::Raidz { parity: 2 })?;
    pool.create_objset("os")?;
    let data = noise(16 * MIB as usize, 7);
    let obj = new_object(&pool.open_objset("os")?, 131072, &data)?;
    pool.export()?;
    wipe(&d[0]);
    wipe(&d[2]);
    println!("  wiped disks r2-0 and r2-2 (pool exported)");
    let pool = Pool::import("r2", &[dir.path()])?;
    pool.scrub()?;
    let scan = pool.wait_scan();
    println!(
        "  scrub: repaired {:.1} MiB, {} unrecoverable errors",
        scan.repaired as f64 / MIB as f64,
        scan.errors
    );
    let ok = pool.open_objset("os")?.read_vec(obj, 0, data.len())? == data;
    println!("  16 MiB read back intact: {ok}");

    println!("\n3. raidz expansion: a fifth disk");
    let cap = pool.capacity_bytes();
    let os = pool.open_objset("os")?;
    pool.set_property("os", "compression", "off")?;
    let before = cost(&os, 131072, 11)?;
    let e = Pool::create_file_vdev(dir.path().join("r2-4"), DISK)?;
    pool.expand_raidz(&d[0], &e)?;
    let st = pool.wait_raidz_expansion().expect("an expansion");
    println!(
        "  expansion {}: reflowed {:.1} MiB onto 5 disks, while the pool stayed online",
        st.state,
        st.reflowed as f64 / MIB as f64
    );
    pool.sync();
    println!(
        "  capacity {:.0} MiB -> {:.0} MiB",
        cap as f64 / MIB as f64,
        pool.capacity_bytes() as f64 / MIB as f64
    );
    let after = cost(&os, 131072, 12)?;
    println!("  128K blocks written before: {before:.2}x, written after: {after:.2}x (ideal 5/3 = 1.67x)");
    println!("  (old blocks keep their 2+2 layout until rewritten; capacity is still computed");
    println!("   with the original 2/4 data ratio, so it under-reports the new space)");
    let ok = os.read_vec(obj, 0, data.len())? == data;
    println!("  the 16 MiB written before the expansion read back intact: {ok}");
    drop(os);
    pool.destroy()?;

    println!("\n4. raidz1 cannot lose two disks");
    let d = disks(dir.path(), "r1-", 4)?;
    let pool = Pool::create_with_layout("r1", &d, Layout::Raidz { parity: 1 })?;
    pool.create_objset("os")?;
    let obj = new_object(&pool.open_objset("os")?, 131072, &data)?;
    pool.export()?;
    wipe(&d[1]);
    wipe(&d[3]);
    println!("  wiped disks r1-1 and r1-3 (pool exported)");
    match Pool::import("r1", &[dir.path()]) {
        Ok(pool) => {
            match pool
                .open_objset("os")
                .and_then(|os| os.read_vec(obj, 0, data.len()))
            {
                Ok(v) => println!("  read back, intact: {}", v == data),
                Err(e) => println!("  read failed: {e}"),
            }
            pool.destroy()?;
        }
        Err(e) => println!("  import -> {e}: the pool's own metadata is gone too"),
    }
    println!("  (an error, never wrong data: checksums catch every bad reconstruction)");
    Ok(())
}
