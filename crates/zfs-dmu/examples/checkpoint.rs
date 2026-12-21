//! Pool checkpoints: a pool-wide undo button (`zpool checkpoint`).
//!
//! A checkpoint keeps the current uberblock and forbids the reuse of every
//! block allocated at that moment. Everything done afterwards, even
//! destroying a dataset, can then be undone by importing the pool "rewound
//! to the checkpoint". The price is space: what is freed after the
//! checkpoint stays allocated until the checkpoint is discarded.
//!
//! ```text
//! zfs-dmu-checkpoint
//! ```

use zfs_dmu::{ObjectType, Objset, Pool, Result, ROOT_ZAP};

const MIB: u64 = 1 << 20;

fn put(os: &Objset, name: &str, data: &[u8]) -> Result<()> {
    let mut b = os.tx();
    b.hold_new_object()
        .hold_new_object_write(0, data.len() as u64)
        .hold_zap(ROOT_ZAP, true, Some(name));
    let mut tx = b.assign()?;
    let obj = tx.create_object_with(ObjectType::UINT8_DATA, 128 << 10, 0)?;
    tx.write(obj, 0, data)?;
    // The ZAP entry holds [object, length]: an object's size is rounded up
    // to its block size, so the exact length has to live somewhere else.
    tx.zap_update_u64s(ROOT_ZAP, name, &[obj, data.len() as u64])?;
    tx.commit();
    Ok(())
}

fn get(os: &Objset, name: &str) -> Result<Vec<u8>> {
    let entry = os.zap_lookup_u64s(ROOT_ZAP, name)?;
    os.read_vec(entry[0], 0, entry[1] as usize)
}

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

fn report(pool: &Pool, what: &str) {
    pool.sync();
    let ck = pool.checkpoint_status();
    println!(
        "  {what:<44} allocated {:>5.1} MiB, checkpoint: {:<10} holding {:>5.1} MiB",
        pool.allocated_bytes() as f64 / MIB as f64,
        ck.state,
        ck.space as f64 / MIB as f64
    );
}

fn main() -> Result<()> {
    let dir = tempfile::tempdir().expect("cannot create a temporary directory");
    let vdev = Pool::create_file_vdev(dir.path().join("ckpt.img"), 256 << 20)?;
    let pool = Pool::create("ckpt", &[vdev])?;
    pool.create_objset("prod")?;
    pool.create_objset("archive")?;
    let config = b"version = 1\nmode = stable\n".to_vec();
    let archive = noise(16 * MIB as usize, 1);
    put(&pool.open_objset("prod")?, "config", &config)?;
    put(&pool.open_objset("archive")?, "2025", &archive)?;
    println!("1. before the upgrade");
    report(&pool, "prod/config + 16 MiB archive");

    pool.checkpoint()?;
    report(&pool, "checkpoint taken");

    println!("\n2. the upgrade goes wrong");
    put(
        &pool.open_objset("prod")?,
        "config",
        b"version = 2\nmode = ???\n",
    )?;
    pool.destroy_objset("archive")?;
    report(&pool, "config rewritten, archive destroyed");
    println!("  (destroying the archive freed nothing: its 16 MiB are held by the checkpoint)");
    println!(
        "  attaching a disk now -> {}",
        pool.attach(
            dir.path().join("ckpt.img"),
            Pool::create_file_vdev(dir.path().join("new.img"), 256 << 20)?
        )
        .unwrap_err()
    );

    println!("\n3. export, import --rewind-to-checkpoint");
    pool.export()?;
    let pool = Pool::import_rewind_to_checkpoint("ckpt", &[dir.path()])?;
    let prod = pool.open_objset("prod")?;
    println!(
        "  prod/config is back to {:?}",
        String::from_utf8_lossy(&get(&prod, "config")?)
    );
    drop(prod);
    let back = get(&pool.open_objset("archive")?, "2025")?;
    assert_eq!(back, archive);
    println!("  the destroyed archive is back, all 16 MiB of it");
    report(&pool, "after the rewind (checkpoint consumed)");

    println!("\n4. a checkpoint that is not needed after all");
    pool.checkpoint()?;
    pool.destroy_objset("archive")?;
    report(&pool, "checkpoint, then archive destroyed");
    pool.discard_checkpoint()?;
    pool.wait_checkpoint_discarded();
    report(&pool, "checkpoint discarded: the space is free");

    pool.destroy()
}
