//! TRIM and initialization, watched from the outside: the vdev is a sparse
//! file, so its disk usage (`du`) shows which ranges ZFS has written and
//! which ones it has given back.
//!
//! Freeing blocks does not shrink the file: ZFS only updates its space
//! maps. A manual TRIM walks the free space of every leaf and, on a file
//! vdev, punches holes where nothing lives. Initialization does the
//! opposite and fills the free space with a pattern.
//!
//! ```text
//! zfs-dmu-trim
//! ```

use std::os::unix::fs::MetadataExt;
use std::path::Path;

use zfs_dmu::{LeafCommand, ObjectType, Objset, Pool, Result};

const MIB: u64 = 1 << 20;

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

/// Bytes the file really occupies on the host file system.
fn du(path: &Path) -> u64 {
    std::fs::metadata(path)
        .map(|m| m.blocks() * 512)
        .unwrap_or(0)
}

fn show(pool: &Pool, vdev: &Path, what: &str) -> Result<()> {
    println!(
        "  {what:<46} file uses {:>4} MiB   pool allocated {:>4} MiB",
        du(vdev) / MIB,
        pool.vdev_tree()?.children[0].allocated / MIB,
    );
    Ok(())
}

fn new_object(os: &Objset, data: &[u8]) -> Result<u64> {
    let mut b = os.tx();
    b.hold_new_object()
        .hold_new_object_write(0, data.len() as u64);
    let mut tx = b.assign()?;
    let obj = tx.create_object_with(ObjectType::UINT8_DATA, 131072, 0)?;
    tx.write(obj, 0, data)?;
    tx.commit();
    Ok(obj)
}

fn main() -> Result<()> {
    let dir = tempfile::tempdir().expect("cannot create a temporary directory");
    let vdev = dir.path().join("disk");
    let pool = Pool::create("trim", &[Pool::create_file_vdev(&vdev, 512 << 20)?])?;
    pool.create_objset("os")?;
    pool.set_property("os", "compression", "off")?;
    let os = pool.open_objset("os")?;
    println!("a 512 MiB pool on a sparse file\n");
    show(&pool, &vdev, "fresh pool")?;

    println!("\n1. writing grows the file, freeing does not shrink it");
    let objs: Vec<u64> = (0..8)
        .map(|i| new_object(&os, &noise(16 << 20, i + 1)))
        .collect::<Result<_>>()?;
    pool.sync();
    show(&pool, &vdev, "after writing 8 objects of 16 MiB")?;
    for &o in &objs {
        os.destroy_object(o)?;
    }
    // Freed space is held back for a few txgs (TXG_DEFER_SIZE) before
    // the allocator, or TRIM, may reuse it.
    for _ in 0..4 {
        pool.sync();
    }
    show(&pool, &vdev, "after destroying them")?;

    println!("\n2. a manual TRIM punches holes in the free space");
    pool.trim(LeafCommand::Start, 0)?;
    for (path, p) in pool.wait_trim()? {
        println!(
            "  {}: TRIM {}, {} MiB of free space trimmed",
            Path::new(&path).file_name().unwrap().to_string_lossy(),
            p.state,
            p.bytes_done / MIB
        );
    }
    show(&pool, &vdev, "after TRIM")?;
    println!(
        "  (what stays: the labels at both ends, the pool's metadata, and a few\n   \
         ranges this pass did not reach; a second TRIM does not change it)"
    );
    match pool.trim(LeafCommand::Cancel, 0) {
        Err(e) => println!("  canceling a finished TRIM: {e}"),
        Ok(()) => println!("  canceling a finished TRIM worked?"),
    }

    println!("\n3. initialization writes a pattern over all free space");
    pool.initialize(LeafCommand::Start)?;
    pool.initialize(LeafCommand::Suspend)?;
    let p = pool.vdev_tree()?.leaves()[0].initialize;
    println!(
        "  suspended: {}, {} of {} MiB done",
        p.state,
        p.bytes_done / MIB,
        p.bytes_estimate / MIB
    );
    pool.initialize(LeafCommand::Start)?;
    let leaves = pool.wait_initialize()?;
    println!("  resumed and {}", leaves[0].1.state);
    show(&pool, &vdev, "after initialization")?;
    // zpool(8) refuses to initialize a leaf again; libzpool just starts
    // over (the pattern is already there, so the file does not grow).
    pool.initialize(LeafCommand::Start)?;
    pool.wait_initialize()?;
    show(&pool, &vdev, "after initializing again")?;

    println!("\n4. and TRIM gives it back again");
    pool.trim(LeafCommand::Start, 0)?;
    pool.wait_trim()?;
    show(&pool, &vdev, "after a second TRIM")?;

    drop(os);
    pool.destroy()
}
