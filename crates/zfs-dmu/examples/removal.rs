//! Removing a disk from a pool (`zpool remove`): the data moves off it,
//! but the block pointers that point at it never change.
//!
//! Block pointers are immutable (copy-on-write), so ZFS cannot rewrite the
//! DVAs that name the removed vdev. It copies the vdev's allocated
//! segments to the other vdevs and keeps an *indirect mapping* from old
//! offsets to new ones; the vdev becomes an `indirect` vdev with no disk.
//!
//! ```text
//! zfs-dmu-removal
//! ```

use std::collections::BTreeMap;

use zfs_dmu::{ObjectType, Objset, Pool, Result, Visit};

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

fn show_tree(pool: &Pool) -> Result<()> {
    for (i, top) in pool.vdev_tree()?.children.iter().enumerate() {
        let name = top
            .path
            .as_deref()
            .and_then(|p| p.rsplit('/').next())
            .unwrap_or("-");
        println!(
            "    vdev {i}: {:<9} {:<5} {:>3} MiB allocated",
            top.kind,
            name,
            top.allocated / MIB
        );
    }
    Ok(())
}

/// Number of data blocks of the objset whose first DVA names each vdev.
fn dvas_per_vdev(os: &Objset) -> Result<BTreeMap<u64, u64>> {
    os.sync();
    let mut per = BTreeMap::new();
    os.traverse(0, |bp| {
        if bp.level == 0 && !bp.hole && bp.object_type == ObjectType::UINT8_DATA {
            if let Some(d) = bp.dvas.first() {
                *per.entry(d.vdev).or_insert(0) += 1;
            }
        }
        Visit::Continue
    })?;
    Ok(per)
}

fn main() -> Result<()> {
    let dir = tempfile::tempdir().expect("cannot create a temporary directory");
    let disk = |n: &str| Pool::create_file_vdev(dir.path().join(n), 256 << 20);
    let pool = Pool::create("removal", &[disk("a")?, disk("b")?])?;
    pool.create_objset("os")?;
    pool.set_property("os", "compression", "off")?;
    let os = pool.open_objset("os")?;

    let data: Vec<Vec<u8>> = (0..6).map(|i| noise(8 << 20, i + 1)).collect();
    let objs: Vec<u64> = data
        .iter()
        .map(|d| new_object(&os, d))
        .collect::<Result<_>>()?;
    pool.sync();
    println!("1. a striped pool of two disks, 48 MiB written");
    show_tree(&pool)?;
    println!(
        "    data blocks per vdev (first DVA): {:?}",
        dvas_per_vdev(&os)?
    );

    println!("\n2. zpool remove b");
    pool.remove_vdev(dir.path().join("b"))?;
    let st = pool.wait_removal().expect("a removal ran");
    println!(
        "    removal {}: {} of {} MiB copied, the mapping uses {} bytes\n     \
         (one 24-byte entry per contiguous segment copied)",
        st.state,
        st.copied / MIB,
        st.to_copy / MIB,
        st.mapping_memory
    );
    show_tree(&pool)?;
    println!(
        "    data blocks per vdev (first DVA): {:?}  <- unchanged: vdev 1 is now indirect",
        dvas_per_vdev(&os)?
    );
    for (obj, d) in objs.iter().zip(&data) {
        let mut back = vec![0; d.len()];
        os.read(*obj, 0, &mut back)?;
        assert_eq!(&back, d);
    }
    println!("    every object reads back: old DVAs are translated through the mapping");

    println!("\n3. the disk is gone for good");
    drop(os);
    pool.export()?;
    std::fs::remove_file(dir.path().join("b")).unwrap();
    let pool = Pool::import("removal", &[dir.path()])?;
    let os = pool.open_objset("os")?;
    let mut back = vec![0; data[0].len()];
    os.read(objs[0], 0, &mut back)?;
    assert_eq!(back, data[0]);
    println!("    with file b deleted, the pool imports and reads fine");

    println!("\n4. rewritten blocks are written to vdev 0 only, the old ones become obsolete");
    let before = pool.removal_status().unwrap().mapping_memory;
    for (obj, d) in objs.iter().zip(&data) {
        let mut b = os.tx();
        b.hold_write(*obj, 0, d.len() as u64);
        let mut tx = b.assign()?;
        tx.write(*obj, 0, &noise(d.len(), 99))?;
        tx.commit();
    }
    for _ in 0..4 {
        pool.sync();
    }
    show_tree(&pool)?;
    println!(
        "    data blocks per vdev (first DVA): {:?}",
        dvas_per_vdev(&os)?
    );
    println!(
        "    mapping memory: {before} -> {} bytes (a mapping is condensed only once it is over\n     \
         zfs_condense_min_mapping_bytes, 128 KiB, and 25% obsolete)",
        pool.removal_status().unwrap().mapping_memory
    );

    drop(os);
    pool.destroy()
}
