//! Walk every object of an objset and print its dnode, a little like
//! `zdb -dd`. Point it at a pool created by another example (for instance
//! the kv store), or run it without arguments to inspect a freshly made one.
//!
//! ```text
//! zfs-dmu-inspect                      # demo pool
//! zfs-dmu-inspect <dir> <pool> <objset>  # e.g. /tmp/kv kv kv
//! ```

use zfs_dmu::{ObjectType, Objset, Pool, Result, ROOT_ZAP};

fn dump(os: &Objset) -> Result<()> {
    println!(
        "objset {} (referenced {} KiB)",
        os.name(),
        os.space().0 >> 10
    );
    println!(
        "{:>8} {:<22} {:>6} {:>8} {:>6} {:>10} {:>10} {:>6} {:<16}",
        "object", "type", "lvls", "dblk", "bonus", "max_off", "on-disk", "fill", "zap entries"
    );
    for obj in os.objects() {
        let obj = obj?;
        let i = os.object_info(obj)?;
        let zap = if i.object_type.is_zap() {
            os.zap_count(obj)?.to_string()
        } else {
            "-".into()
        };
        println!(
            "{:>8} {:<22} {:>6} {:>8} {:>6} {:>10} {:>10} {:>6} {:<16}",
            obj,
            format!("{:?}", i.object_type),
            i.indirection,
            i.data_block_size,
            i.bonus_size,
            i.max_offset,
            i.physical_bytes,
            i.fill_count,
            zap
        );
    }
    if os.object_info(ROOT_ZAP)?.object_type.is_zap() {
        println!("\nroot ZAP (object {ROOT_ZAP}) entries:");
        for e in os.zap_entries(ROOT_ZAP).take(20) {
            let e = e?;
            println!(
                "  {:<24} -> {} x {}-byte int(s), first = {}",
                e.name, e.value.num_integers, e.value.integer_size, e.first_integer
            );
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let [dir, pool, objset] = &args[..] {
        let pool = Pool::import(pool, &[dir])?;
        let os = pool.open_objset_readonly(objset)?;
        dump(&os)?;
        drop(os);
        return pool.export();
    }

    let dir = tempfile::tempdir().unwrap();
    let vdev = Pool::create_file_vdev(dir.path().join("vdev"), 256 << 20)?;
    let pool = Pool::create("inspect", &[vdev])?;
    pool.create_objset("os")?;
    let os = pool.open_objset("os")?;
    let mut tx = os.tx();
    tx.hold_new_object()
        .hold_new_object()
        .hold_new_zap()
        .hold_new_object_write(0, 1 << 20)
        .hold_zap(ROOT_ZAP, true, None);
    let mut tx = tx.assign()?;
    let a = tx.create_object(ObjectType::UINT8_DATA)?;
    let b = tx.create_object_with(ObjectType::UINT64_DATA, 512, 64)?;
    let z = tx.create_zap(ObjectType::ZAP_DATA)?;
    tx.write(a, 0, &vec![1u8; 1 << 20])?;
    tx.write(b, 0, &[2u8; 4096])?;
    for (k, v) in [("a", a), ("b", b), ("z", z)] {
        tx.zap_add_u64(ROOT_ZAP, k, v)?;
    }
    tx.zap_add_u64(z, "hello", 1)?;
    tx.commit_sync();
    dump(&os)?;
    drop(os);
    pool.destroy()
}
