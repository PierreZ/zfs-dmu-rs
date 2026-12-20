//! Self-healing: corrupt blocks on purpose, behind ZFS's back, and watch the
//! checksums in the block pointers catch it.
//!
//! 1. A two-way mirror: one side is scribbled over; reads still return the
//!    right data, and the bad copies that were read are rewritten.
//! 2. A scrub reads every copy and repairs the rest.
//! 3. Both sides damaged on different blocks: still fully repairable.
//! 4. A single disk: with `copies=1` a corrupted block is lost (and ZFS
//!    says so instead of returning garbage); with `copies=2` it heals.
//!
//! ```text
//! zfs-dmu-selfheal
//! ```

use std::fs::OpenOptions;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use zfs_dmu::{
    Dva, Layout, ObjectType, Objset, Pool, Result, VdevStatus, Visit, VDEV_LABEL_START_SIZE,
};

const BLOCK: usize = 128 << 10;
const BLOCKS: usize = 8;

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

/// Write an incompressible object and return it with the DVAs of its data
/// blocks (one `Vec<Dva>` per block, one DVA per copy).
fn write_object(os: &Objset, seed: u64) -> Result<(u64, Vec<u8>, Vec<Vec<Dva>>)> {
    let data = noise(BLOCK * BLOCKS, seed);
    let mut tx = os.tx();
    tx.hold_new_object()
        .hold_new_object_write(0, data.len() as u64);
    let mut tx = tx.assign()?;
    let obj = tx.create_object_with(ObjectType::UINT8_DATA, BLOCK as u32, 0)?;
    tx.write(obj, 0, &data)?;
    tx.commit_sync();
    let mut dvas = Vec::new();
    os.traverse(0, |bp| {
        if bp.bookmark.object == obj && bp.bookmark.level == 0 && !bp.hole {
            dvas.push(bp.dvas.clone());
        }
        Visit::Continue
    })?;
    Ok((obj, data, dvas))
}

/// Overwrite the first 4 KiB of a block on a leaf vdev file.
fn scribble(vdev: &Path, dva: &Dva) {
    let f = OpenOptions::new().write(true).open(vdev).unwrap();
    f.write_at(&[0xde; 4096], VDEV_LABEL_START_SIZE + dva.offset)
        .unwrap();
}

fn read_raw(vdev: &Path, dva: &Dva) -> Vec<u8> {
    let f = OpenOptions::new().read(true).open(vdev).unwrap();
    let mut buf = vec![0; 4096];
    f.read_exact_at(&mut buf, VDEV_LABEL_START_SIZE + dva.offset)
        .unwrap();
    buf
}

fn status(pool: &Pool) -> Result<()> {
    fn show(v: &VdevStatus, depth: usize) {
        let name = v
            .path
            .as_deref()
            .and_then(|p| Path::new(p).file_name())
            .map(|f| f.to_string_lossy().into_owned())
            .unwrap_or_else(|| v.kind.clone());
        println!(
            "    {:indent$}{name:<12} {:<8} read {:>2}  write {:>2}  cksum {:>2}  healed {:>4} KiB",
            "",
            v.state,
            v.read_errors,
            v.write_errors,
            v.checksum_errors,
            v.self_healed_bytes >> 10,
            indent = depth * 2
        );
        for c in &v.children {
            show(c, depth + 1);
        }
    }
    show(&pool.vdev_tree()?, 0);
    Ok(())
}

fn scrub(pool: &Pool) -> Result<()> {
    pool.scrub()?;
    let scan = pool.wait_scan();
    println!(
        "  scrub {}: examined {} KiB, repaired {} KiB, {} unrecoverable",
        scan.state,
        scan.examined >> 10,
        scan.repaired >> 10,
        scan.errors
    );
    assert_eq!(scan.errors, 0);
    status(pool)
}

fn mirror(dir: &Path) -> Result<()> {
    println!("== 1. a two-way mirror, one side scribbled over");
    let a = Pool::create_file_vdev(dir.join("a"), 256 << 20)?;
    let b = Pool::create_file_vdev(dir.join("b"), 256 << 20)?;
    let pool = Pool::create_with_layout("heal", &[&a, &b], Layout::Mirror)?;
    pool.create_objset("os")?;
    let os = pool.open_objset("os")?;
    let (obj, data, blocks) = write_object(&os, 1)?;
    drop(os);
    pool.export()?;

    for dvas in &blocks {
        scribble(&b, &dvas[0]);
    }
    println!("  corrupted the first 4 KiB of all {BLOCKS} data blocks on 'b' (pool exported)");

    let healed = |a: &Path, b: &Path| {
        blocks
            .iter()
            .filter(|d| read_raw(a, &d[0]) == read_raw(b, &d[0]))
            .count()
    };
    let pool = Pool::import("heal", &[dir])?;
    let os = pool.open_objset("os")?;
    let ok = os.read_vec(obj, 0, data.len())? == data;
    println!(
        "  read the object back: {}",
        if ok { "correct" } else { "WRONG" }
    );
    assert!(ok);
    pool.sync();
    status(&pool)?;
    drop(os);
    pool.export()?;
    println!(
        "  blocks identical on both sides again: {}/{BLOCKS}",
        healed(&a, &b)
    );
    println!("  (a mirror spreads reads over its children: the blocks read from 'b'");
    println!("   failed their checksum, were re-read from 'a' and rewritten on 'b'.");
    println!("   The ones read from 'a' were never looked at on 'b': still corrupt)\n");

    println!("== 2. a scrub reads every copy of every block");
    println!("  (error counters live in memory: they start at zero on every import)");
    let pool = Pool::import("heal", &[dir])?;
    scrub(&pool)?;
    pool.export()?;
    println!(
        "  blocks identical on both sides again: {}/{BLOCKS}\n",
        healed(&a, &b)
    );

    println!("== 3. both sides damaged, on different blocks");
    for (i, dvas) in blocks.iter().enumerate() {
        scribble(if i % 2 == 0 { &a } else { &b }, &dvas[0]);
    }
    println!("  corrupted even blocks on 'a', odd blocks on 'b'");
    let pool = Pool::import("heal", &[dir])?;
    scrub(&pool)?;
    let os = pool.open_objset("os")?;
    assert_eq!(os.read_vec(obj, 0, data.len())?, data);
    println!("  every block still had one good copy: all repaired");
    drop(os);
    pool.destroy()?;
    println!();
    Ok(())
}

fn single(dir: &Path) -> Result<()> {
    println!("== 4. a single disk: copies=1 versus copies=2");
    let v: PathBuf = Pool::create_file_vdev(dir.join("single"), 256 << 20)?;
    let pool = Pool::create("single", &[&v])?;
    let mut objs = Vec::new();
    for copies in ["1", "2"] {
        let name = format!("copies{copies}");
        pool.create_objset(&name)?;
        pool.set_property(&name, "copies", copies)?;
        let os = pool.open_objset(&name)?;
        objs.push((name, write_object(&os, 7)?));
    }
    pool.export()?;
    for (_, (_, _, blocks)) in &objs {
        for dvas in blocks {
            scribble(&v, &dvas[0]);
        }
    }
    println!("  corrupted the first copy of every data block in both objsets");
    let pool = Pool::import("single", &[dir])?;
    for (name, (obj, data, _)) in &objs {
        let os = pool.open_objset(name)?;
        match os.read_vec(*obj, 0, data.len()) {
            Ok(got) => {
                assert_eq!(&got, data);
                println!("  {name}: read correct data (second copy, first one repaired)");
            }
            Err(e) => println!("  {name}: read failed: {e} (no other copy: the data is gone)"),
        }
    }
    pool.sync();
    status(&pool)?;
    println!("  (ZFS never returns a block whose checksum does not match: without");
    println!("   redundancy you get an error, never silently corrupted data)");
    pool.destroy()
}

fn main() -> Result<()> {
    let dir = tempfile::tempdir().unwrap();
    mirror(dir.path())?;
    let dir2 = tempfile::tempdir().unwrap();
    single(dir2.path())
}
