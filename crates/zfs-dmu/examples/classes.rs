//! Allocation classes: a special vdev for metadata and small blocks, and a
//! separate intent log (SLOG) for synchronous writes.
//!
//! A pool's top-level vdevs belong to allocation classes. The special
//! class (typically a mirror of SSDs in front of disks) gets every metadata
//! block and the data blocks up to `special_small_blocks`. A log vdev gets
//! the intent log, written by every `fsync`-like commit and freed a txg or
//! two later.
//!
//! ```text
//! zfs-dmu-classes
//! ```

use std::time::Instant;

use zfs_dmu::{Layout, ObjectType, Objset, Pool, Result, VdevClass, ROOT_ZAP};

const MIB: f64 = 1048576.0;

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

fn delta(pool: &Pool, what: &str, f: impl FnOnce() -> Result<()>) -> Result<()> {
    pool.sync();
    let a = pool.class_allocated();
    f()?;
    pool.sync();
    let b = pool.class_allocated();
    println!(
        "  {what:<44} normal {:>+6.1} MiB   special {:>+6.1} MiB",
        (b.normal as f64 - a.normal as f64) / MIB,
        (b.special as f64 - a.special as f64) / MIB,
    );
    Ok(())
}

/// Bytes written to each top-level vdev so far.
fn written(pool: &Pool) -> Result<Vec<u64>> {
    Ok(pool
        .vdev_tree()?
        .children
        .iter()
        .map(|c| c.bytes_written)
        .collect())
}

fn main() -> Result<()> {
    let dir = tempfile::tempdir().expect("cannot create a temporary directory");
    let disk = |n: &str| Pool::create_file_vdev(dir.path().join(n), 256 << 20);
    let pool = Pool::create("classes", &[disk("hdd")?])?;
    pool.add_class_vdevs(
        &[disk("ssd0")?, disk("ssd1")?],
        Layout::Mirror,
        VdevClass::Special,
    )?;
    pool.add_class_vdevs(&[disk("nvme")?], Layout::Stripe, VdevClass::Log)?;
    println!("pool: hdd (normal), mirror ssd0+ssd1 (special), nvme (log)");
    for top in pool.vdev_tree()?.children {
        println!(
            "  top-level {:<6} class {}",
            top.kind,
            top.class.as_deref().unwrap_or("normal")
        );
    }
    pool.create_objset("os")?;
    pool.set_property("os", "compression", "off")?;
    let os = pool.open_objset("os")?;

    println!("\n1. metadata goes to the special class, data does not");
    delta(&pool, "a 32 MiB object, 128K blocks", || {
        new_object(&os, 131072, &noise(32 << 20, 1)).map(drop)
    })?;
    delta(&pool, "a ZAP with 20000 entries (all metadata)", || {
        let mut b = os.tx();
        b.hold_new_zap().hold_zap(ROOT_ZAP, true, Some("index"));
        let mut tx = b.assign()?;
        let zap = tx.create_zap(ObjectType::ZAP_METADATA)?;
        tx.zap_add_u64(ROOT_ZAP, "index", zap)?;
        tx.commit_sync();
        for chunk in 0..20 {
            let mut b = os.tx();
            for i in 0..1000 {
                b.hold_zap(zap, true, Some(&format!("key-{chunk}-{i}")));
            }
            let mut tx = b.assign()?;
            for i in 0..1000u64 {
                tx.zap_add_u64(zap, &format!("key-{chunk}-{i}"), i)?;
            }
        }
        Ok(())
    })?;

    println!("\n2. special_small_blocks=16K: small data blocks join the metadata");
    pool.set_property("os", "special_small_blocks", "16K")?;
    delta(&pool, "a 4 MiB object, 4K blocks", || {
        new_object(&os, 4096, &noise(4 << 20, 2)).map(drop)
    })?;
    delta(&pool, "a 4 MiB object, 128K blocks", || {
        new_object(&os, 131072, &noise(4 << 20, 3)).map(drop)
    })?;

    println!("\n3. synchronous writes go to the log vdev");
    let obj = new_object(&os, 4096, &[0])?;
    let fsync_loop = |n: u64, seed: u64| -> Result<std::time::Duration> {
        let t = Instant::now();
        for i in 0..n {
            let mut b = os.tx();
            b.hold_write(obj, i * 4096, 4096);
            let mut tx = b.assign()?;
            tx.write_logged(obj, i * 4096, &noise(4096, seed + i))?;
            tx.commit();
            os.commit_log()?;
        }
        Ok(t.elapsed())
    };
    // The first commit creates the log chain, which waits for a txg.
    fsync_loop(1, 100)?;
    let before = written(&pool)?;
    let took = fsync_loop(200, 200)?;
    let after = written(&pool)?;
    let names = ["hdd", "special", "nvme"];
    println!(
        "  200 x (4 KiB logged write + commit_log) in {:.0?} ({:.0?} per commit), written:",
        took,
        took / 200
    );
    for (i, n) in names.iter().enumerate() {
        println!(
            "    {n:<8} {:>6.2} MiB",
            (after[i] - before[i]) as f64 / MIB
        );
    }
    println!("  (the txgs had not synced yet: everything durable so far is on nvme)");

    println!("\n4. sync=disabled: commit_log returns at once, and promises nothing");
    pool.set_property("os", "sync", "disabled")?;
    let before = written(&pool)?;
    let took = fsync_loop(200, 400)?;
    let after = written(&pool)?;
    println!(
        "  200 commits in {:.0?}; nvme written: {:.2} MiB (a crash now loses them)",
        took,
        (after[2] - before[2]) as f64 / MIB
    );

    drop(os);
    pool.destroy()
}
