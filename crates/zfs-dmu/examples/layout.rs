//! Per-object layout: block size, indirect block size, checksum and
//! compression, chosen object by object instead of dataset by dataset.
//!
//! A dataset's `recordsize`, `checksum` and `compression` properties are
//! only defaults: every dnode records its own data block size and indirect
//! block shift, and may override the checksum and compression of its future
//! writes (`dmu_object_set_blocksize`, `dmu_object_set_checksum`,
//! `dmu_object_set_compress`). This example shows what each choice costs.
//!
//! ```text
//! zfs-dmu-layout
//! ```

use zfs_dmu::{BlockPointer, Checksum, Compression, ObjectType, Objset, Pool, Result, Visit};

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

fn new_object(os: &Objset, block_size: u32) -> Result<u64> {
    let mut b = os.tx();
    b.hold_new_object();
    let mut tx = b.assign()?;
    let obj = tx.create_object_with(ObjectType::UINT8_DATA, block_size, 0)?;
    tx.commit_sync();
    Ok(obj)
}

fn write(os: &Objset, obj: u64, off: u64, data: &[u8]) -> Result<()> {
    let mut b = os.tx();
    b.hold_write(obj, off, data.len() as u64);
    let mut tx = b.assign()?;
    tx.write(obj, off, data)
}

/// Level-0 block pointers of `obj`, as of the last synced txg.
fn data_blocks(os: &Objset, obj: u64) -> Result<Vec<BlockPointer>> {
    let mut out = Vec::new();
    os.traverse(0, |bp| {
        if bp.bookmark.object == obj && bp.bookmark.level == 0 && !bp.hole {
            out.push(bp.clone());
        }
        Visit::Continue
    })?;
    Ok(out)
}

fn main() -> Result<()> {
    let dir = tempfile::tempdir().expect("cannot create a temporary directory");
    let vdev = Pool::create_file_vdev(dir.path().join("layout.img"), 512 << 20)?;
    let pool = Pool::create("layout", &[vdev])?;
    pool.create_objset("os")?;
    let os = pool.open_objset("os")?;

    println!("1. block size vs. small random writes (a database page file)");
    for bs in [4096u32, 131072] {
        let obj = new_object(&os, bs)?;
        write(&os, obj, 0, &noise(16 << 20, 1))?;
        pool.sync();
        let before = pool.vdev_tree()?.bytes_written;
        for i in 0..256u64 {
            // 4 KiB pages scattered over 16 MiB.
            let page = (i * 2654435761) % 4096;
            write(&os, obj, page * 4096, &noise(4096, i + 2))?;
        }
        pool.sync();
        let written = pool.vdev_tree()?.bytes_written - before;
        println!(
            "  {:>3} KiB blocks: 256 x 4 KiB page writes (1 MiB) -> {:>5.1} MiB written to disk",
            bs >> 10,
            written as f64 / 1048576.0,
        );
    }
    println!("  (a partial write rewrites its whole block, plus the indirect blocks above it)");

    println!("\n2. growing a small file's only block, like the ZPL");
    let file = new_object(&os, 512)?;
    write(&os, file, 0, b"hello")?;
    println!(
        "  created with {} B blocks, holds 5 bytes",
        os.object_info(file)?.data_block_size
    );
    for bs in [4096u32, 131072] {
        let mut b = os.tx();
        b.hold_write(file, 0, 1);
        let mut tx = b.assign()?;
        tx.set_block_size(file, bs, 0)?;
        tx.commit_sync();
        println!(
            "  set_block_size({bs:>6}) -> block size {}, data still {:?}",
            os.object_info(file)?.data_block_size,
            String::from_utf8_lossy(&os.read_vec(file, 0, 5)?)
        );
    }
    write(&os, file, 300_000, b"!")?;
    let mut b = os.tx();
    b.hold_write(file, 0, 1);
    let mut tx = b.assign()?;
    match tx.set_block_size(file, 1 << 20, 0) {
        Ok(()) => println!("  unexpected: resized a multi-block object"),
        Err(e) => println!("  with 3 blocks, set_block_size(1M) -> {e}"),
    }
    drop(tx);

    println!("\n3. indirect block size: smaller indirects for a sparse object");
    for shift in [17u8, 12] {
        let obj = new_object(&os, 4096)?;
        {
            let mut b = os.tx();
            b.hold_write(obj, 0, 1);
            let mut tx = b.assign()?;
            tx.set_block_size(obj, 4096, shift)?;
        }
        // 64 single blocks spread over 4 GiB.
        for i in 0..64u64 {
            write(&os, obj, i * (64 << 20), &noise(4096, i))?;
        }
        pool.sync();
        let info = os.object_info(obj)?;
        let (mut n, mut l, mut p) = (0, 0, 0);
        os.traverse(0, |bp| {
            if bp.bookmark.object == obj && bp.bookmark.level > 0 && !bp.hole {
                n += 1;
                l += bp.lsize;
                p += bp.psize;
            }
            Visit::Continue
        })?;
        println!(
            "  {:>3} KiB indirects: {} levels, {n:>3} indirect blocks, {:>5} KiB to cache, {:>3} KiB on disk",
            info.metadata_block_size >> 10,
            info.indirection,
            l >> 10,
            p >> 10,
        );
    }
    println!("  (mostly empty indirect blocks compress well on disk, but are cached whole)");

    println!("\n4. checksum and compression per object (dataset: fletcher4 + lz4)");
    let log: Vec<u8> = (0..20_000)
        .flat_map(|i| {
            format!(
                "2026-12-21T03:{:02}:{:02} INFO request {i} served\n",
                i / 60 % 60,
                i % 60
            )
            .into_bytes()
        })
        .collect();
    for (name, ck, cp) in [
        ("default", Checksum::INHERIT, Compression::INHERIT),
        (
            "archived log",
            Checksum::SHA256,
            Compression::from_name("gzip-9").unwrap(),
        ),
        ("scratch", Checksum::FLETCHER4, Compression::OFF),
    ] {
        let obj = new_object(&os, 131072)?;
        {
            let mut b = os.tx();
            b.hold_bonus(obj);
            let mut tx = b.assign()?;
            tx.set_checksum(obj, ck)?;
            tx.set_compression(obj, cp)?;
        }
        write(&os, obj, 0, &log)?;
        pool.sync();
        let bps = data_blocks(&os, obj)?;
        let (l, p): (u64, u64) = bps
            .iter()
            .fold((0, 0), |(l, p), b| (l + b.lsize, p + b.psize));
        println!(
            "  {name:<13} {:>9} + {:<7} {:>5} KiB -> {:>5} KiB on disk ({:.1}x)",
            bps[0].checksum.name(),
            bps[0].compression.name(),
            l >> 10,
            p >> 10,
            l as f64 / p as f64
        );
    }
    let obj = new_object(&os, 131072)?;
    let mut b = os.tx();
    b.hold_bonus(obj);
    let mut tx = b.assign()?;
    for (what, r) in [
        (
            "set_compression(lz4)",
            tx.set_compression(obj, Compression::from_name("lz4").unwrap()),
        ),
        (
            "set_checksum(blake3)",
            tx.set_checksum(obj, Checksum::from_name("blake3").unwrap()),
        ),
    ] {
        match r {
            Ok(()) => println!("  {what}: ok"),
            Err(e) => println!("  {what}: {e}"),
        }
    }
    println!("  (only algorithms that old send streams can describe are accepted per object)");
    drop(tx);

    drop(os);
    pool.destroy()
}
