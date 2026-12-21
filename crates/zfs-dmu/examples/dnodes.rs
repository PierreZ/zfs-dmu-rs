//! Large dnodes: keep small per-object metadata inside the dnode itself.
//!
//! 2000 objects each carry 1 KiB of metadata, stored two ways:
//! - classic 512-byte dnodes, metadata in the object's first data block
//!   (one extra block, one extra I/O and one extra block pointer per object);
//! - 2 KiB dnodes, metadata in the bonus buffer, which lives in the dnode
//!   block next to the dnode.
//!
//! ```text
//! zfs-dmu-dnodes
//! ```

use std::time::Instant;

use zfs_dmu::{max_bonus_len, ObjectType, Objset, Pool, Result, Visit};

const OBJECTS: usize = 2000;
const META: usize = 1024;

fn meta(i: usize) -> Vec<u8> {
    let mut x = (i as u64).wrapping_mul(0x9e3779b97f4a7c15) + 1;
    (0..META)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

#[derive(Default, Debug)]
struct Census {
    dnode_blocks: usize,
    data_blocks: usize,
}

fn census(os: &Objset) -> Result<Census> {
    let mut c = Census::default();
    os.traverse(0, |bp| {
        let b = &bp.bookmark;
        if !bp.hole && !b.is_dnode_visit() && b.level == 0 {
            if b.is_dnode_block() {
                c.dnode_blocks += 1;
            } else if b.object > 1 {
                c.data_blocks += 1;
            }
        }
        Visit::Continue
    })?;
    Ok(c)
}

fn main() -> Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let vdev = Pool::create_file_vdev(dir.path().join("vdev"), 512 << 20)?;
    let mut pool = Pool::create("dnodes", &[vdev])?;

    println!("{OBJECTS} objects with {META} B of metadata each\n");
    println!("layout                          objects/dnode-block  dnode blocks  data blocks  on disk   read all (cold)");
    for (label, dnode_size) in [
        ("512 B dnode + data block", 512u32),
        ("2 KiB dnode, bonus buffer", 2048),
    ] {
        let name = format!("dn{dnode_size}");
        pool.create_objset(&name)?;
        let os = pool.open_objset(&name)?;
        let before = pool.allocated_bytes();
        let mut objs = Vec::with_capacity(OBJECTS);
        for chunk in (0..OBJECTS).collect::<Vec<_>>().chunks(100) {
            let mut tx = os.tx();
            for _ in chunk {
                tx.hold_new_object();
            }
            if dnode_size == 512 {
                // Covers the first META bytes of every new object.
                tx.hold_new_object_write(0, META as u64);
            }
            let mut tx = tx.assign()?;
            for &i in chunk {
                let m = meta(i);
                let obj = if dnode_size == 512 {
                    let o = tx.create_object_with(ObjectType::UINT8_DATA, 4096, 0)?;
                    tx.write(o, 0, &m)?;
                    o
                } else {
                    assert!(META as u32 <= max_bonus_len(dnode_size));
                    let o = tx.create_object_dnsize(
                        ObjectType::UINT8_DATA,
                        4096,
                        META as u32,
                        dnode_size,
                    )?;
                    tx.write_bonus(o, &m)?;
                    o
                };
                objs.push(obj);
            }
            tx.commit();
        }
        os.sync();
        let allocated = pool.allocated_bytes() - before;
        let c = census(&os)?;
        drop(os);

        // Read every object's metadata back with a cold cache.
        // Export + import empties the ARC for this pool.
        pool.export()?;
        pool = Pool::import("dnodes", &[dir.path()])?;
        let os = pool.open_objset_readonly(&name)?;
        let start = Instant::now();
        for (i, &o) in objs.iter().enumerate() {
            let got = if dnode_size == 512 {
                os.read_vec(o, 0, META)?
            } else {
                os.read_bonus(o)?
            };
            assert_eq!(got, meta(i));
        }
        let secs = start.elapsed().as_secs_f64();
        println!(
            "{label:<32} {:>19}  {:>12}  {:>11}  {:>5} KiB  {:>6.0} ms",
            16384 / dnode_size,
            c.dnode_blocks,
            c.data_blocks,
            allocated >> 10,
            secs * 1e3
        );
        drop(os);
    }
    println!("\n(each object's dnode is read anyway to find it: with a large dnode the");
    println!(" metadata comes with it, without a second block to allocate and read.");
    println!(" It costs more space here: dnode blocks are metadata, stored twice, and");
    println!(" this metadata is random, so it does not compress)");
    pool.destroy()
}
