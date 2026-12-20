//! Dataset properties change how the DMU writes blocks: compression,
//! checksum, copies, dedup. Each setting gets its own objset, the same data
//! is written to all of them, and the block pointers tell what happened.
//!
//! ```text
//! zfs-dmu-properties [size-in-MiB]     # default 8
//! ```

use std::time::Instant;

use zfs_dmu::{ObjectType, Pool, Result, Visit};

/// Something that looks like a log file: compressible, but not trivially.
fn log_lines(len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len + 128);
    let mut x = 0x9e3779b97f4a7c15u64;
    let levels = ["INFO", "WARN", "DEBUG", "ERROR"];
    let mut i = 0u64;
    while out.len() < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out.extend_from_slice(
            format!(
                "2026-12-21T01:{:02}:{:02}.{:03}Z {:<5} worker-{} request {:016x} took {}us\n",
                (i / 60000) % 60,
                (i / 1000) % 60,
                i % 1000,
                levels[(x % 4) as usize],
                x % 16,
                x,
                x % 10_000
            )
            .as_bytes(),
        );
        i += 7;
    }
    out.truncate(len);
    out
}

struct Stats {
    /// Bytes the pool allocated for this objset's writes.
    allocated: u64,
    blocks: usize,
    dvas: usize,
    dedup: usize,
    secs: f64,
}

/// Write `data` (`copies` times, as separate objects) into a fresh objset
/// configured with `props`, and look at the resulting block pointers. Each
/// run gets its own objset and nothing is freed in between, so the growth
/// of the pool's allocated space is exactly what this run wrote.
fn run(
    pool: &Pool,
    name: &str,
    props: &[(&str, &str)],
    data: &[u8],
    copies: usize,
) -> Result<Stats> {
    pool.create_objset(name)?;
    for (k, v) in props {
        pool.set_property(name, k, v)?;
    }
    let os = pool.open_objset(name)?;
    os.sync();
    let before = pool.allocated_bytes();
    let start = Instant::now();
    let mut objs = Vec::new();
    for _ in 0..copies {
        let mut tx = os.tx();
        tx.hold_new_object()
            .hold_new_object_write(0, data.len() as u64);
        let mut tx = tx.assign()?;
        let obj = tx.create_object(ObjectType::UINT8_DATA)?;
        tx.write(obj, 0, data)?;
        tx.commit();
        objs.push(obj);
    }
    os.sync();
    let secs = start.elapsed().as_secs_f64();
    let mut s = Stats {
        allocated: pool.allocated_bytes().saturating_sub(before),
        blocks: 0,
        dvas: 0,
        dedup: 0,
        secs,
    };
    os.traverse(0, |bp| {
        if objs.contains(&bp.bookmark.object) && bp.bookmark.level == 0 && !bp.hole {
            s.blocks += 1;
            s.dvas += bp.dvas.len();
            s.dedup += bp.dedup as usize;
        }
        Visit::Continue
    })?;
    Ok(s)
}

fn mib(b: u64) -> String {
    format!("{:7.2} MiB", b as f64 / (1 << 20) as f64)
}

fn main() -> Result<()> {
    let size_mib: usize = std::env::args()
        .nth(1)
        .map(|a| a.parse().expect("size in MiB"))
        .unwrap_or(8);
    let data = log_lines(size_mib << 20);
    let dir = tempfile::tempdir().unwrap();
    let vdev = Pool::create_file_vdev(dir.path().join("vdev"), 1 << 30)?;
    let pool = Pool::create("props", &[vdev])?;
    println!("{} MiB of log lines, 128 KiB blocks\n", size_mib);

    println!("\"on disk\" is what the pool allocated, metadata included\n");
    println!("compression       on disk      ratio   write+sync");
    for algo in [
        "off", "zle", "lzjb", "lz4", "gzip-1", "gzip-9", "zstd-1", "zstd", "zstd-19",
    ] {
        let s = run(
            &pool,
            &format!("c-{algo}"),
            &[("compression", algo)],
            &data,
            1,
        )?;
        println!(
            "{algo:<12} {}   {:5.2}x   {:6.0} ms",
            mib(s.allocated),
            data.len() as f64 / s.allocated as f64,
            s.secs * 1e3
        );
    }
    println!("(every block pointer records its own algorithm: changing the property");
    println!(" only affects new writes, old blocks stay readable as they are)\n");

    println!("checksum (compression=off)  write+sync");
    for algo in ["fletcher4", "sha256", "sha512", "skein", "blake3"] {
        let s = run(
            &pool,
            &format!("k-{algo}"),
            &[("compression", "off"), ("checksum", algo)],
            &data,
            1,
        )?;
        println!("{algo:<27} {:6.0} ms", s.secs * 1e3);
    }
    println!("(sha256 and friends are strong enough for dedup; fletcher4 is the fast default.");
    println!(" Timings are noise at this size: try `zfs-dmu-properties 256`)\n");

    println!("copies   blocks   DVAs   on disk");
    for copies in ["1", "2", "3"] {
        let s = run(
            &pool,
            &format!("n{copies}"),
            &[("copies", copies)],
            &data,
            1,
        )?;
        println!(
            "{copies:<8} {:>6}  {:>5}   {}",
            s.blocks,
            s.dvas,
            mib(s.allocated)
        );
    }
    println!("(copies=N stores every data block N times, even on a single disk)\n");

    println!(
        "dedup   objects   blocks   dedup'd bps   on disk (logical {})",
        mib(3 * data.len() as u64).trim()
    );
    for dedup in ["off", "on"] {
        let s = run(
            &pool,
            &format!("d-{dedup}"),
            &[("compression", "off"), ("dedup", dedup)],
            &data,
            3,
        )?;
        println!(
            "{dedup:<7} {:>7}   {:>6}   {:>11}   {}",
            3,
            s.blocks,
            s.dedup,
            mib(s.allocated)
        );
    }
    println!(
        "pool dedup ratio: {:.2}x",
        pool.dedup_ratio_percent() as f64 / 100.0
    );
    println!("(with dedup the three identical objects point at the same blocks, found");
    println!(" through the dedup table by checksum: written once, referenced three times)");

    pool.destroy()
}
