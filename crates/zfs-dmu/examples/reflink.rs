//! Block cloning: `cp --reflink` without a filesystem.
//!
//! With the `block_cloning` pool feature, copying a range of an object can
//! copy its block pointers instead of its data. The block reference table
//! (BRT) counts how many times each block is referenced, so a block is only
//! freed with its last reference. This example copies a 64 MiB "disk
//! image" for free, diverges the copy, restores a damaged range from a
//! snapshot, copies across datasets, and shows the rules libzpool enforces.
//!
//! ```text
//! zfs-dmu-reflink
//! ```

use std::time::Instant;

use zfs_dmu::{ObjectType, Objset, Pool, Result, OBJECT_END};

const MIB: u64 = 1 << 20;
const BS: u32 = 128 << 10;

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
    let obj = tx.create_object_with(ObjectType::UINT8_DATA, BS, 0)?;
    tx.write(obj, 0, data)?;
    tx.commit_sync();
    Ok(obj)
}

fn write(os: &Objset, obj: u64, off: u64, data: &[u8]) -> Result<()> {
    let mut b = os.tx();
    b.hold_write(obj, off, data.len() as u64);
    let mut tx = b.assign()?;
    tx.write(obj, off, data)
}

/// `cp --reflink`: one transaction, a clone hold on the destination.
fn reflink(
    dst: &Objset,
    dst_obj: u64,
    dst_off: u64,
    src: &Objset,
    src_obj: u64,
    src_off: u64,
    len: u64,
) -> Result<()> {
    let mut b = dst.tx();
    b.hold_clone(dst_obj, dst_off, len);
    let mut tx = b.assign()?;
    tx.clone_range(src, src_obj, src_off, dst_obj, dst_off, len)
}

fn report(pool: &Pool, what: &str) {
    pool.sync();
    let s = pool.clone_stats();
    println!(
        "  {what:<40} allocated {:>6.1} MiB | BRT: {:>5.1} MiB shared, {:>5.1} MiB saved, ratio {}.{:02}x",
        pool.allocated_bytes() as f64 / MIB as f64,
        s.used as f64 / MIB as f64,
        s.saved as f64 / MIB as f64,
        s.ratio_percent / 100,
        s.ratio_percent % 100,
    );
}

fn show_err(what: &str, r: Result<()>) {
    match r {
        Ok(()) => println!("  {what:<40} -> ok"),
        Err(e) => println!("  {what:<40} -> {e}"),
    }
}

fn main() -> Result<()> {
    let dir = tempfile::tempdir().expect("cannot create a temporary directory");
    let vdev = Pool::create_file_vdev(dir.path().join("reflink.img"), 512 << 20)?;
    let pool = Pool::create("reflink", &[vdev])?;
    pool.create_objset("vms")?;
    pool.create_objset("backup")?;
    let vms = pool.open_objset("vms")?;

    println!("1. a 64 MiB disk image (incompressible)");
    let image = noise(64 * MIB as usize, 42);
    let base = new_object(&vms, &image)?;
    report(&pool, "base image written");

    println!("\n2. cp --reflink base -> vm1");
    let vm1 = new_object(&vms, &[0])?;
    let t = Instant::now();
    reflink(&vms, vm1, 0, &vms, base, 0, image.len() as u64)?;
    println!(
        "  cloned 64 MiB in {:?} (only block pointers were copied)",
        t.elapsed()
    );
    report(&pool, "after the clone");
    assert_eq!(vms.read_vec(vm1, 0, image.len())?, image);

    println!("\n3. vm1 boots and writes 4 MiB: only those blocks diverge");
    write(&vms, vm1, 16 * MIB, &noise(4 * MIB as usize, 7))?;
    report(&pool, "after 4 MiB of new writes in vm1");
    assert_eq!(vms.read_vec(base, 0, image.len())?, image);

    println!("\n4. restore a damaged range of vm1 from a snapshot");
    pool.snapshot("vms", "monday")?;
    let monday_vm1 = vms.read_vec(vm1, 0, 8 * MIB as usize)?;
    write(&vms, vm1, 0, &vec![0xde; 8 * MIB as usize])?;
    println!("  oops: vm1's first 8 MiB overwritten with 0xde");
    pool.sync();
    let snap = pool.open_objset_readonly("vms@monday")?;
    reflink(&vms, vm1, 0, &snap, vm1, 0, 8 * MIB)?;
    drop(snap);
    assert_eq!(vms.read_vec(vm1, 0, 8 * MIB as usize)?, monday_vm1);
    println!("  first 8 MiB cloned back from vms@monday: identical to monday's");
    report(&pool, "after the restore");

    println!("\n5. clone into another dataset of the same pool");
    let backup = pool.open_objset("backup")?;
    let copy = new_object(&backup, &[0])?;
    reflink(&backup, copy, 0, &vms, base, 0, image.len() as u64)?;
    report(&pool, "backup/base cloned from vms/base");

    println!("\n6. the rules");
    let fresh = new_object(&vms, &noise(MIB as usize, 3))?;
    {
        let mut b = vms.tx();
        b.hold_write(fresh, 0, 4096);
        let mut tx = b.assign()?;
        tx.write(fresh, 0, &[1; 4096])?;
    }
    show_err(
        "source written, txg not synced yet",
        reflink(&vms, vm1, 0, &vms, fresh, 0, u64::from(BS)),
    );
    pool.sync();
    show_err(
        "same clone after a sync",
        reflink(&vms, vm1, 0, &vms, fresh, 0, u64::from(BS)),
    );
    show_err(
        "offset not a multiple of the block size",
        reflink(&vms, vm1, 4096, &vms, fresh, 4096, u64::from(BS)),
    );
    let small = {
        let mut b = vms.tx();
        b.hold_new_object();
        let mut tx = b.assign()?;
        tx.create_object_with(ObjectType::UINT8_DATA, 4096, 0)?
    };
    show_err(
        "into an object with 4K blocks",
        reflink(&vms, small, 0, &vms, fresh, 0, u64::from(BS)),
    );
    {
        let mut other = vms.tx();
        other.hold_write(fresh, 0, 1);
        show_err(
            "source held by another open tx",
            reflink(&vms, vm1, 0, &vms, fresh, 0, u64::from(BS)),
        );
    }

    println!("\n7. frees: a block goes with its last reference");
    println!("  (vms@monday still references base and vm1 as they were on monday)");
    for (os, obj, what) in [
        (&vms, base, "vms/base freed"),
        (&backup, copy, "backup/base freed"),
        (&vms, vm1, "vms/vm1 freed"),
    ] {
        let mut b = os.tx();
        b.hold_free(obj, 0, OBJECT_END);
        let mut tx = b.assign()?;
        tx.free_object(obj)?;
        tx.commit();
        report(&pool, what);
    }
    pool.destroy_snapshot("vms", "monday")?;
    report(&pool, "vms@monday destroyed");

    drop((vms, backup));
    pool.destroy()
}
