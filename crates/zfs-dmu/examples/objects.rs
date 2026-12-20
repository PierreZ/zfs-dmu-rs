//! How the DMU lays out an object: block size, indirect blocks, holes.
//!
//! An object is a sparse array of fixed-size blocks, addressed through a
//! tree of indirect blocks rooted in the dnode. This example writes at
//! growing offsets and prints how the tree grows (`indirection`), how many
//! blocks are really allocated (`fill_count`) and how much space it takes.
//!
//! ```text
//! zfs-dmu-objects
//! ```

use zfs_dmu::{ObjectInfo, ObjectType, Objset, Pool};

fn show(what: &str, info: &ObjectInfo) {
    println!(
        "{what:<44} levels={} blocks={:<3} max_offset={:<14} on-disk={} B",
        info.indirection, info.fill_count, info.max_offset, info.physical_bytes
    );
}

fn write_at(os: &Objset, obj: u64, offset: u64, data: &[u8]) -> zfs_dmu::Result<()> {
    let mut tx = os.tx();
    tx.hold_write(obj, offset, data.len() as u64);
    let mut tx = tx.assign()?;
    tx.write(obj, offset, data)?;
    tx.commit_sync();
    Ok(())
}

fn main() -> zfs_dmu::Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let vdev = Pool::create_file_vdev(dir.path().join("vdev"), 1 << 30)?;
    let pool = Pool::create("objects", &[vdev])?;
    pool.create_objset("os")?;
    let os = pool.open_objset("os")?;

    // 4 KiB data blocks: with 128 KiB indirect blocks, each indirect block
    // holds 1024 block pointers (128 bytes each), so every level multiplies
    // the addressable size by 1024. The dnode itself has room for 3 block
    // pointers at the top of the tree.
    let mut tx = os.tx();
    tx.hold_new_object();
    let mut tx = tx.assign()?;
    let obj = tx.create_object_with(ObjectType::UINT8_DATA, 4096, 0)?;
    tx.commit_sync();
    show("empty object", &os.object_info(obj)?);

    let block = vec![0xabu8; 4096];
    write_at(&os, obj, 0, &block)?;
    show("one block at offset 0", &os.object_info(obj)?);

    write_at(&os, obj, 2 * 4096, &block)?;
    show(
        "one more block at 8 KiB (dnode has 3 bps)",
        &os.object_info(obj)?,
    );

    write_at(&os, obj, 3 * 4096, &block)?;
    show(
        "a 4th block: needs an indirect level",
        &os.object_info(obj)?,
    );

    write_at(&os, obj, 1024 * 4096, &block)?;
    show(
        "block 1024: 2 levels reach 3 x 1024 blocks",
        &os.object_info(obj)?,
    );

    write_at(&os, obj, 1 << 33, &block)?;
    show(
        "block 2M (8 GiB): a 3rd level, still sparse",
        &os.object_info(obj)?,
    );

    // Holes read as zeroes and take no space.
    assert_eq!(os.read_vec(obj, 1 << 20, 8)?, [0; 8]);

    // Punch the 8 GiB block back out.
    let mut tx = os.tx();
    tx.hold_free(obj, 1 << 33, 4096);
    let mut tx = tx.assign()?;
    tx.free_range(obj, 1 << 33, 4096)?;
    tx.commit_sync();
    show("after freeing the 8 GiB block", &os.object_info(obj)?);

    // Compression: highly compressible data takes much less than its
    // logical size (the default compression of a new pool is lz4).
    let mut tx = os.tx();
    tx.hold_new_object().hold_new_object_write(0, 1 << 20);
    let mut tx = tx.assign()?;
    let zeros = tx.create_object(ObjectType::UINT8_DATA)?;
    tx.write(zeros, 0, &vec![b'z'; 1 << 20])?;
    tx.commit_sync();
    show("1 MiB of 'z' in 128 KiB blocks", &os.object_info(zeros)?);

    drop(os);
    pool.destroy()
}
