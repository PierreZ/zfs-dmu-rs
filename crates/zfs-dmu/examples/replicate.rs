//! Replication with send streams, like `zfs send | zfs receive`: a full
//! stream, then incremental ones, from a primary pool to a backup pool.
//! The streams are decoded record by record to show what they carry.
//!
//! ```text
//! zfs-dmu-replicate
//! ```

use std::collections::BTreeMap;
use std::path::Path;

use zfs_dmu::{ObjectType, Objset, Pool, Result, ROOT_ZAP};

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

const RECORD: usize = 312;

fn u32_at(r: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(r[off..off + 4].try_into().unwrap())
}
fn u64_at(r: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(r[off..off + 8].try_into().unwrap())
}

/// Decode a send stream: every record is a 312-byte `dmu_replay_record_t`
/// (`sys/zfs_ioctl.h`), some followed by a payload. Returns a line per
/// record (when `verbose`) and a count per record type.
fn decode(stream: &[u8], verbose: bool) -> BTreeMap<&'static str, (usize, u64)> {
    let mut stats = BTreeMap::new();
    let mut pos = 0;
    while pos + RECORD <= stream.len() {
        let r = &stream[pos..pos + RECORD];
        let (name, payload, what) = match u32_at(r, 0) {
            0 => ("BEGIN", u32_at(r, 4) as u64, String::new()),
            1 => {
                let bonus = u32_at(r, 28) as u64;
                (
                    "OBJECT",
                    bonus.div_ceil(8) * 8,
                    format!(
                        "object {} type {:#x} blksz {} bonus {} B dnode {} B",
                        u64_at(r, 8),
                        u32_at(r, 16),
                        u32_at(r, 24),
                        bonus,
                        r[34].max(1) as u32 * 512
                    ),
                )
            }
            2 => (
                "FREEOBJECTS",
                0,
                format!("objects {}..+{}", u64_at(r, 8), u64_at(r, 16)),
            ),
            3 => {
                let (lsize, comp, csize) = (u64_at(r, 32), r[50], u64_at(r, 96));
                (
                    "WRITE",
                    if comp != 0 { csize } else { lsize },
                    format!(
                        "object {} offset {} size {}{}",
                        u64_at(r, 8),
                        u64_at(r, 24),
                        lsize,
                        if comp != 0 {
                            format!(" (sent compressed: {csize} B)")
                        } else {
                            String::new()
                        }
                    ),
                )
            }
            4 => (
                "FREE",
                0,
                format!(
                    "object {} offset {} length {}",
                    u64_at(r, 8),
                    u64_at(r, 16),
                    match u64_at(r, 24) {
                        u64::MAX => "to the end".to_string(),
                        n => n.to_string(),
                    }
                ),
            ),
            5 => ("END", 0, String::new()),
            7 => {
                let (len, csize) = (u64_at(r, 16), u64_at(r, 40));
                ("SPILL", if csize != 0 { csize } else { len }, String::new())
            }
            8 => {
                let psize = u32_at(r, 52) as u64;
                (
                    "WRITE_EMBEDDED",
                    psize.div_ceil(8) * 8,
                    format!(
                        "object {} offset {}: {} B stored inside the block pointer",
                        u64_at(r, 8),
                        u64_at(r, 16),
                        psize
                    ),
                )
            }
            9 => ("OBJECT_RANGE", 0, String::new()),
            t => ("OTHER", 0, format!("type {t}")),
        };
        if verbose {
            println!("    {name:<15} {what}");
        }
        let e = stats.entry(name).or_insert((0, 0));
        e.0 += 1;
        e.1 += payload;
        pos += RECORD + payload as usize;
    }
    stats
}

fn summary(label: &str, stream: &[u8]) {
    println!("  {label}: {} bytes", stream.len());
    for (name, (n, payload)) in decode(stream, false) {
        println!("    {n:>5} x {name:<15} {payload:>9} payload bytes");
    }
}

fn put(os: &Objset, name: &str, data: &[u8]) -> Result<u64> {
    let mut tx = os.tx();
    tx.hold_new_object()
        .hold_new_object_write(0, data.len() as u64)
        .hold_zap(ROOT_ZAP, true, Some(name));
    let mut tx = tx.assign()?;
    let obj = tx.create_object(ObjectType::UINT8_DATA)?;
    tx.write(obj, 0, data)?;
    tx.zap_add_u64(ROOT_ZAP, name, obj)?;
    tx.commit_sync();
    Ok(obj)
}

fn send(pool: &Pool, snap: &str, from: Option<&str>, file: &Path) -> Result<Vec<u8>> {
    let mut out = std::fs::File::create(file).unwrap();
    pool.send(snap, from, &mut out)?;
    Ok(std::fs::read(file).unwrap())
}

fn main() -> Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let primary = Pool::create(
        "primary",
        &[Pool::create_file_vdev(
            dir.path().join("primary"),
            256 << 20,
        )?],
    )?;
    let backup = Pool::create(
        "backup",
        &[Pool::create_file_vdev(
            dir.path().join("backup"),
            256 << 20,
        )?],
    )?;
    primary.create_objset("data")?;
    let os = primary.open_objset("data")?;

    // Monday: a 4 MiB image, a small text file, a highly compressible log.
    let image = noise(4 << 20, 1);
    let img = put(&os, "image", &image)?;
    put(&os, "motd", b"hello from the primary\n")?;
    let log = b"GET /index.html 200\n".repeat(20_000);
    let log_obj = put(&os, "access.log", &log)?;
    primary.snapshot("data", "mon")?;

    // Tuesday: rewrite 64 KiB of the image, delete the log, add a file.
    let mut tx = os.tx();
    tx.hold_write(img, 1 << 20, 64 << 10)
        .hold_free(log_obj, 0, u64::MAX)
        .hold_zap(ROOT_ZAP, true, Some("access.log"))
        .mark_netfree();
    let mut tx = tx.assign()?;
    tx.write(img, 1 << 20, &noise(64 << 10, 2))?;
    tx.free_object(log_obj)?;
    tx.zap_remove(ROOT_ZAP, "access.log")?;
    tx.commit_sync();
    put(&os, "notes", b"remember to rotate the logs\n")?;
    primary.snapshot("data", "tue")?;
    drop(os);

    println!("== full stream of data@mon");
    let full = send(&primary, "data@mon", None, &dir.path().join("mon.zstream"))?;
    summary("data@mon", &full);
    println!("  (the 400 KB log compresses to a few KB: blocks are sent as stored)");

    println!("\n== incremental stream data@mon -> data@tue, every record");
    let incr = send(
        &primary,
        "data@tue",
        Some("data@mon"),
        &dir.path().join("tue.zstream"),
    )?;
    decode(&incr, true);
    println!("  (motd did not change, but its dnode shares a dnode block with ones that");
    println!("   did, so it gets an OBJECT record; its data block is not resent)");
    println!(
        "  {} bytes instead of {}: only blocks born after data@mon are visited",
        incr.len(),
        full.len()
    );

    println!("\n== receive both into the backup pool");
    backup.receive("data@mon", dir.path().join("mon.zstream"))?;
    backup.receive("data@tue", dir.path().join("tue.zstream"))?;
    let copy = backup.open_objset_readonly("data@tue")?;
    let names: Vec<String> = copy
        .zap_entries(ROOT_ZAP)
        .map(|e| e.unwrap().name)
        .collect();
    println!("  backup/data@tue has {names:?}");
    let img2 = copy.zap_lookup_u64(ROOT_ZAP, "image")?;
    let got = copy.read_vec(img2, 0, image.len())?;
    assert_eq!(&got[..1 << 20], &image[..1 << 20]);
    assert_eq!(
        &got[1 << 20..(1 << 20) + (64 << 10)],
        &noise(64 << 10, 2)[..]
    );
    drop(copy);
    let mon = backup.open_objset_readonly("data@mon")?;
    assert!(mon.zap_contains(ROOT_ZAP, "access.log")?);
    println!("  backup/data@mon still has access.log: snapshots replicate too");
    drop(mon);

    println!("\n== a stream out of order is refused");
    let err = backup
        .receive("data@tue2", dir.path().join("tue.zstream"))
        .unwrap_err();
    println!("  receiving mon->tue again: {err}");
    println!("  (zfs receive -F would roll the backup back to data@mon first)");

    primary.destroy()?;
    backup.destroy()
}
