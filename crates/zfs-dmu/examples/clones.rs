//! Clones: writable copies of a snapshot that cost nothing until written,
//! and `promote`, which flips the origin/clone relationship.
//!
//! ```text
//! zfs-dmu-clones
//! ```

use zfs_dmu::{ObjectType, Pool, Result, ROOT_ZAP};

fn main() -> Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let vdev = Pool::create_file_vdev(dir.path().join("vdev"), 1 << 30)?;
    let pool = Pool::create("clones", &[vdev])?;
    pool.create_objset("golden")?;

    // A "golden image": a 16 MiB object.
    let size = 16 << 20;
    let obj = {
        let os = pool.open_objset("golden")?;
        let mut tx = os.tx();
        tx.hold_new_object()
            .hold_new_object_write(0, size as u64)
            .hold_zap(ROOT_ZAP, true, Some("image"));
        let mut tx = tx.assign()?;
        let obj = tx.create_object(ObjectType::UINT8_DATA)?;
        let mut x = 1u64;
        let data: Vec<u8> = (0..size)
            .map(|_| {
                x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
                (x >> 56) as u8
            })
            .collect();
        tx.write(obj, 0, &data)?;
        tx.zap_add_u64(ROOT_ZAP, "image", obj)?;
        tx.commit_sync();
        obj
    };
    pool.snapshot("golden", "v1")?;

    // Ten clones, instantly, sharing every block.
    for i in 0..10 {
        pool.clone_snapshot("golden", "v1", &format!("vm{i}"))?;
    }
    let (_, avail_before) = pool.open_objset("vm0")?.space();
    println!("10 clones of golden@v1 created");

    // Each clone customises a few KiB.
    for i in 0..10 {
        let os = pool.open_objset(&format!("vm{i}"))?;
        let mut tx = os.tx();
        tx.hold_write(obj, 0, 64);
        let mut tx = tx.assign()?;
        tx.write(obj, 0, format!("hostname=vm{i}").as_bytes())?;
        tx.commit_sync();
    }
    let vm3 = pool.open_objset("vm3")?;
    let i = vm3.dataset_info();
    println!(
        "vm3 references {} MiB but only wrote {} KiB of its own",
        i.referenced_bytes >> 20,
        i.written_bytes.unwrap_or(0) >> 10
    );
    println!(
        "vm3 reads: {:?}",
        String::from_utf8_lossy(&vm3.read_vec(obj, 0, 9)?)
    );
    let (_, avail_after) = vm3.space();
    println!(
        "pool space used by the 10 customisations: {} KiB",
        avail_before.saturating_sub(avail_after) >> 10
    );
    drop(vm3);

    let snap = pool.open_objset_readonly("golden@v1")?;
    println!("golden@v1 has {} clones", snap.dataset_info().num_clones);
    drop(snap);

    // The snapshot is pinned by its clones.
    println!(
        "destroy golden@v1: {:?}",
        pool.destroy_snapshot("golden", "v1")
            .unwrap_err()
            .to_string()
    );

    // Promote vm0: golden@v1 moves under vm0 (as vm0@v1), golden becomes a
    // clone of it, and can be destroyed.
    pool.promote("vm0")?;
    pool.destroy_objset("golden")?;
    let snap = pool.open_objset_readonly("vm0@v1")?;
    println!(
        "after promote vm0 + destroy golden: vm0@v1 exists, with {} clones",
        snap.dataset_info().num_clones
    );
    drop(snap);
    pool.destroy()
}
