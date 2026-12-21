//! The ZFS Intent Log: how `fsync` can be fast on a copy-on-write
//! filesystem.
//!
//! Making a write durable by waiting for its transaction group means
//! writing out the whole txg: every dirty block, the indirect blocks above
//! them, the MOS, the uberblock. The intent log writes a small record
//! instead, in a chain of log blocks, and waits for that alone. After a
//! crash, the records past the last synced txg are replayed.
//!
//! 1. latency: `commit_sync` (wait for the txg) versus `write_logged` +
//!    `commit_log` (wait for the log record);
//! 2. a crash: a child process logs a few appends to a journal object,
//!    commits the log and aborts before its txg syncs; the next open
//!    replays them.
//!
//! ```text
//! zfs-dmu-zil
//! ```

use std::path::Path;
use std::process::Command;
use std::time::Instant;

use zfs_dmu::{ObjectType, Objset, Pool, Result, ROOT_ZAP};

const ENTRY: usize = 64;

fn entry(i: u64) -> [u8; ENTRY] {
    let mut e = [b' '; ENTRY];
    let s = format!("journal entry #{i:04}: balance += {}", i * 7 % 100);
    e[..s.len()].copy_from_slice(s.as_bytes());
    e[ENTRY - 1] = b'\n';
    e
}

/// A journal object, created and synced so that it exists after a crash
/// (only writes are logged, not object creations).
fn journal(os: &Objset) -> Result<u64> {
    let mut tx = os.tx();
    tx.hold_new_object()
        .hold_zap(ROOT_ZAP, true, Some("journal"));
    let mut tx = tx.assign()?;
    let obj = tx.create_object_with(ObjectType::UINT8_DATA, 4096, 0)?;
    tx.zap_add_u64(ROOT_ZAP, "journal", obj)?;
    tx.commit_sync();
    Ok(obj)
}

fn append(os: &Objset, obj: u64, i: u64, logged: bool) -> Result<u64> {
    let off = i * ENTRY as u64;
    let mut tx = os.tx();
    tx.hold_write(obj, off, ENTRY as u64);
    let mut tx = tx.assign()?;
    if logged {
        tx.write_logged(obj, off, &entry(i))?;
    } else {
        tx.write(obj, off, &entry(i))?;
    }
    Ok(tx.commit())
}

fn latency(dir: &Path) -> Result<()> {
    println!("== 1. making 200 small appends durable, one at a time");
    let vdev = Pool::create_file_vdev(dir.join("lat"), 256 << 20)?;
    let pool = Pool::create("zil-latency", &[vdev])?;
    pool.create_objset("os")?;
    let os = pool.open_objset("os")?;
    let obj = journal(&os)?;
    // The first log commit of an objset creates its log chain, which
    // itself waits for a txg.
    append(&os, obj, 0, true)?;
    os.commit_log()?;

    let n = 200u64;
    let t = Instant::now();
    for i in 0..n {
        let mut tx = os.tx();
        tx.hold_write(obj, i * ENTRY as u64, ENTRY as u64);
        let mut tx = tx.assign()?;
        tx.write(obj, i * ENTRY as u64, &entry(i))?;
        tx.commit_sync();
    }
    let txg = t.elapsed() / n as u32;
    let before = pool.last_synced_txg();
    let t = Instant::now();
    for i in n..2 * n {
        append(&os, obj, i, true)?;
        os.commit_log()?;
    }
    let zil = t.elapsed() / n as u32;
    println!("  commit_sync (wait for the whole txg):  {txg:>10.2?} per append");
    println!("  commit_log  (wait for one log record): {zil:>10.2?} per append");
    println!(
        "  {:.0}x faster; txgs synced during the logged appends: {} (the data is\n  written out later, with the next txg, like any other write)",
        txg.as_secs_f64() / zil.as_secs_f64(),
        pool.last_synced_txg() - before
    );
    println!("  (on a real pool the gap is the latency of one small write versus");
    println!("   a full txg; a separate log device, a SLOG, shrinks it further)\n");
    drop(os);
    pool.destroy()
}

fn crash_child(dir: &Path) -> Result<()> {
    let vdev = Pool::create_file_vdev(dir.join("crash"), 256 << 20)?;
    let pool = Pool::create("zil-crash", &[vdev])?;
    pool.create_objset("os")?;
    let os = pool.open_objset("os")?;
    let obj = journal(&os)?;
    append(&os, obj, 0, true)?;
    os.commit_log()?; // creates the log chain
    let mut last = 0;
    for i in 1..=5 {
        last = append(&os, obj, i, true)?;
    }
    os.commit_log()?;
    println!("  [child] entries 1-5 logged and committed to the intent log (txg {last})");
    append(&os, obj, 6, false)?;
    println!("  [child] entry 6 written without logging");
    println!(
        "  [child] last synced txg {}: aborting before txg {last} syncs",
        pool.last_synced_txg()
    );
    std::process::abort();
}

fn crash(dir: &Path) -> Result<()> {
    println!("== 2. a crash after commit_log");
    let status = Command::new(std::env::current_exe().unwrap())
        .arg("--crash-child")
        .arg(dir)
        .status()
        .unwrap();
    println!("  child died: {status}");
    let pool = Pool::import("zil-crash", &[dir])?;
    let os = pool.open_objset("os")?;
    println!("  reopened: {} log records replayed", os.replayed_records());
    let obj = os.zap_lookup_u64(ROOT_ZAP, "journal")?;
    let text = os.read_vec(obj, 0, 7 * ENTRY)?;
    for (i, line) in text.chunks(ENTRY).enumerate() {
        let line = String::from_utf8_lossy(line);
        let line = line.trim_end();
        println!(
            "    #{i}: {}",
            if line.trim_matches('\0').is_empty() {
                "(gone: it was never logged)"
            } else {
                line
            }
        );
    }
    assert_eq!(&text[5 * ENTRY..6 * ENTRY], &entry(5));
    assert!(text[6 * ENTRY..].iter().all(|&b| b == 0));
    drop(os);
    pool.destroy()
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() == 3 && args[1] == "--crash-child" {
        return crash_child(Path::new(&args[2]));
    }
    let dir = tempfile::tempdir().unwrap();
    latency(dir.path())?;
    crash(dir.path())
}
