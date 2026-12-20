//! Walk the block tree of an objset and print every block pointer: where it
//! lives (DVAs), its sizes, compression, checksum and birth txg. A small
//! `zdb -ddddd`, built on `traverse_dataset`.
//!
//! It also shows three things block pointers make visible:
//! - metadata gets two copies (two DVAs), user data one;
//! - tiny compressible blocks are *embedded* in the block pointer itself;
//! - rewriting a block gives it a new location and a new birth txg (COW),
//!   and its parents up to the root are rewritten too.
//!
//! ```text
//! zfs-dmu-blocks
//! ```

use zfs_dmu::{BlockPointer, ObjectType, Objset, Pool, Result, Visit};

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

fn describe(bp: &BlockPointer) -> String {
    let b = &bp.bookmark;
    let what = if b.is_objset_root() {
        "objset root".to_string()
    } else if b.is_accounting_object() {
        let name = match b.object as i64 {
            -1 => "userused",
            -2 => "groupused",
            _ => "projectused",
        };
        format!("{name} L{} #{}", b.level, b.blkid)
    } else if b.is_dnode_block() {
        format!("dnodes  L{} #{}", b.level, b.blkid)
    } else {
        format!("obj {:<3} L{} #{}", b.object, b.level, b.blkid)
    };
    let place = if bp.embedded {
        format!("EMBEDDED ({} B of data inside the bp)", bp.lsize)
    } else {
        bp.dvas
            .iter()
            .map(|d| format!("<{}:{:#x}:{:#x}>", d.vdev, d.offset, d.asize))
            .collect::<Vec<_>>()
            .join(" ")
    };
    format!(
        "{what:<20} {:<16} {:>6}L/{:>6}P {:<6} {:<9} birth {:<3} fill {:<4} {place}",
        format!("{:?}", bp.object_type),
        bp.lsize,
        bp.psize,
        bp.compression.name(),
        bp.checksum.name(),
        bp.birth_txg,
        bp.fill,
    )
}

fn dump(os: &Objset, since: u64) -> Result<()> {
    os.traverse(since, |bp| {
        // Skip holes and the per-dnode callbacks (they repeat dnode blocks).
        if !bp.hole && !bp.bookmark.is_dnode_visit() {
            println!("  {}", describe(bp));
        }
        Visit::Continue
    })
}

fn main() -> Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let vdev = Pool::create_file_vdev(dir.path().join("vdev"), 256 << 20)?;
    let pool = Pool::create("blocks", &[vdev])?;
    pool.create_objset("os")?;
    let os = pool.open_objset("os")?;

    let mut tx = os.tx();
    tx.hold_new_object()
        .hold_new_object()
        .hold_new_object_write(0, 6 * 4096);
    let mut tx = tx.assign()?;
    // 6 incompressible 4 KiB blocks: more than the 3 block pointers of a
    // dnode, so the object gets an indirect block.
    let data = tx.create_object_with(ObjectType::UINT8_DATA, 4096, 0)?;
    tx.write(data, 0, &noise(6 * 4096, 7))?;
    // One block of a repeated byte: compresses to a few bytes, embedded.
    let tiny = tx.create_object_with(ObjectType::UINT8_DATA, 4096, 0)?;
    tx.write(tiny, 0, &[b'!'; 4096])?;
    tx.commit_sync();

    println!(
        "objset {} (id {}): every non-hole block pointer",
        os.name(),
        os.dataset_info().id
    );
    println!("  DVA = <vdev:offset:allocated size>; L/P = logical/physical size\n");
    dump(&os, 0)?;

    let before = pool.last_synced_txg();
    let mut tx = os.tx();
    tx.hold_write(data, 4 * 4096, 4096);
    let mut tx = tx.assign()?;
    tx.write(data, 4 * 4096, &noise(4096, 8))?;
    let txg = tx.commit_sync();
    println!("\nrewrote block #4 of object {data} in txg {txg}; blocks born after txg {before}:");
    dump(&os, before)?;
    println!("\n(block #4, its indirect block, the dnode block and the objset root all moved:");
    println!(" copy-on-write never overwrites a live block, it rewrites the path to the root)");

    drop(os);
    pool.destroy()
}
