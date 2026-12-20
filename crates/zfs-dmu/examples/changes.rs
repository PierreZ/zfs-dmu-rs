//! What changed between two snapshots? The way `zfs send -i` and `zfs diff`
//! answer it: by birth txg, without comparing any data.
//!
//! Every block pointer records the txg its block was born in. Everything
//! born after the first snapshot's creation txg changed since then; any
//! subtree whose root is older is skipped without being read. This example
//! modifies a few objects out of thousands and finds them, plus the exact
//! blocks, from the second snapshot.
//!
//! ```text
//! zfs-dmu-changes
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use zfs_dmu::{ObjectType, Pool, Result, Visit};

fn main() -> Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let vdev = Pool::create_file_vdev(dir.path().join("vdev"), 1 << 30)?;
    let pool = Pool::create("changes", &[vdev])?;
    pool.create_objset("data")?;

    // 2000 objects of 64 KiB each.
    let objs: Vec<u64> = {
        let os = pool.open_objset("data")?;
        let mut objs = Vec::new();
        for chunk in 0..20 {
            let mut tx = os.tx();
            for _ in 0..100 {
                tx.hold_new_object();
            }
            tx.hold_new_object_write(0, 64 * 1024);
            let mut tx = tx.assign()?;
            for i in 0..100u64 {
                let obj = tx.create_object_with(ObjectType::UINT8_DATA, 16 * 1024, 0)?;
                let fill = vec![(chunk * 100 + i) as u8; 64 * 1024];
                tx.write(obj, 0, &fill)?;
                objs.push(obj);
            }
            tx.commit();
        }
        os.sync();
        objs
    };
    pool.snapshot("data", "monday")?;

    // Modify 3 objects (one block each, at different offsets) and append to one.
    let touched = [
        (objs[10], 0u64),
        (objs[1234], 32 * 1024),
        (objs[1999], 48 * 1024),
    ];
    {
        let os = pool.open_objset("data")?;
        for &(obj, off) in &touched {
            let mut tx = os.tx();
            tx.hold_write(obj, off, 100);
            let mut tx = tx.assign()?;
            tx.write(obj, off, &[0xff; 100])?;
            tx.commit();
        }
        os.sync();
    }
    pool.snapshot("data", "tuesday")?;

    let monday = pool.open_objset_readonly("data@monday")?;
    let tuesday = pool.open_objset_readonly("data@tuesday")?;
    let since = monday.dataset_info().creation_txg;
    println!(
        "data@monday created in txg {since}, data@tuesday in txg {}",
        tuesday.dataset_info().creation_txg
    );

    // 1. Changed objects: dnode blocks born after `since`.
    let t = Instant::now();
    let changed: Vec<u64> = tuesday
        .objects_changed_since(since)
        .collect::<Result<_>>()?;
    println!(
        "\nobjects in dnode blocks rewritten since monday: {} of {} (in {:?})",
        changed.len(),
        objs.len(),
        t.elapsed()
    );
    println!("(dnodes are stored 32 per block, so neighbours of a changed object come along)");

    // 2. Changed data blocks: traverse only what was born after `since`.
    let t = Instant::now();
    let mut visited = 0;
    let mut blocks: BTreeMap<u64, BTreeSet<u64>> = BTreeMap::new();
    tuesday.traverse(since, |bp| {
        visited += 1;
        let b = bp.bookmark;
        if b.level == 0 && b.object != 0 && !bp.hole {
            blocks
                .entry(b.object)
                .or_default()
                .insert(b.blkid * bp.lsize);
        }
        Visit::Continue
    })?;
    println!(
        "\nincremental traversal visited {visited} block pointers in {:?}:",
        t.elapsed()
    );
    for (obj, offsets) in &blocks {
        println!("  object {obj:<5} changed data block(s) at offset(s) {offsets:?}");
    }
    let found: BTreeSet<u64> = blocks.keys().copied().collect();
    let expected: BTreeSet<u64> = touched.iter().map(|t| t.0).collect();
    assert_eq!(found, expected);

    let mut all = 0;
    tuesday.traverse(0, |_| {
        all += 1;
        Visit::Continue
    })?;
    println!("\na full traversal visits {all} block pointers: the incremental one skipped {:.1}% of the tree", 100.0 * (all - visited) as f64 / all as f64);
    println!(
        "data@tuesday wrote {} bytes since data@monday",
        tuesday.dataset_info().written_bytes.unwrap_or(0)
    );

    drop((monday, tuesday));
    pool.destroy()
}
