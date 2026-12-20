//! Copy-on-write in action: snapshots are free, and keep old data alive.
//!
//! ```text
//! zfs-dmu-snapshots
//! ```

use zfs_dmu::{ObjectType, Pool, ROOT_ZAP};

fn main() -> zfs_dmu::Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let vdev = Pool::create_file_vdev(dir.path().join("vdev"), 1 << 30)?;
    let pool = Pool::create("snaps", &[vdev])?;
    pool.create_objset("data")?;

    let size = 8 << 20;
    let obj = {
        let os = pool.open_objset("data")?;
        let mut tx = os.tx();
        tx.hold_new_object()
            .hold_new_object_write(0, size as u64)
            .hold_zap(ROOT_ZAP, true, Some("file"));
        let mut tx = tx.assign()?;
        let obj = tx.create_object(ObjectType::UINT8_DATA)?;
        // Incompressible-ish data so space numbers mean something.
        let data: Vec<u8> = (0..size)
            .map(|i| (i as u32).wrapping_mul(2654435761) as u8 ^ (i >> 13) as u8)
            .collect();
        tx.write(obj, 0, &data)?;
        tx.zap_add_u64(ROOT_ZAP, "file", obj)?;
        tx.commit_sync();
        println!("v1 written: referenced {} KiB", os.space().0 >> 10);
        obj
    };

    // O(1): records the current root block pointer of the objset.
    pool.snapshot("data", "v1")?;
    println!("snapshot data@v1 taken");

    {
        let os = pool.open_objset("data")?;
        // Overwrite the first MiB. COW: new blocks are written elsewhere and
        // the old ones are kept because data@v1 still references them.
        let mut tx = os.tx();
        tx.hold_write(obj, 0, 1 << 20);
        let mut tx = tx.assign()?;
        tx.write(obj, 0, &vec![0x42; 1 << 20])?;
        tx.commit_sync();
        println!(
            "v2: overwrote 1 MiB with a constant (compresses to ~nothing); live objset references {} KiB",
            os.space().0 >> 10
        );
        println!("    live first bytes: {:02x?}", os.read_vec(obj, 0, 4)?);
    }

    {
        let snap = pool.open_objset_readonly("data@v1")?;
        println!(
            "data@v1 first bytes: {:02x?} (unchanged)",
            snap.read_vec(obj, 0, 4)?
        );
        println!("data@v1 references {} KiB", snap.space().0 >> 10);
        println!(
            "data@v1 has the same objects: {:?}",
            snap.objects().collect::<Result<Vec<_>, _>>()?
        );
    }

    pool.destroy_snapshot("data", "v1")?;
    println!("snapshot destroyed: the blocks only it referenced are freed");
    pool.destroy()
}
