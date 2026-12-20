//! Transactions and transaction groups (txgs).
//!
//! Every transaction joins the currently open txg. Txgs move through three
//! states (open -> quiescing -> syncing); a txg is durable once its sync
//! has written a new uberblock. This example shows:
//!
//! 1. many transactions sharing one txg;
//! 2. commit callbacks, fired when the txg is on disk;
//! 3. what survives a crash: it kills itself (abort) right after
//!    committing a transaction without waiting for its txg, then re-imports
//!    the pool in a fresh process. Only synced txgs are there; the pool is
//!    consistent either way, without fsck or log replay.
//!
//! ```text
//! zfs-dmu-txg
//! ```

use std::path::Path;
use std::process::Command;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use zfs_dmu::{ObjectType, Pool, ROOT_ZAP};

fn main() -> zfs_dmu::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("--crash-phase") => crash_phase(Path::new(&args[2])),
        Some("--check-phase") => check_phase(Path::new(&args[2])),
        _ => demo(),
    }
}

fn demo() -> zfs_dmu::Result<()> {
    let dir = tempfile::tempdir().unwrap();

    // 1 + 2: many transactions, few txgs, callbacks on durability.
    {
        let vdev = Pool::create_file_vdev(dir.path().join("vdev"), 256 << 20)?;
        let pool = Pool::create("txg", &[vdev])?;
        pool.create_objset("os")?;
        let os = pool.open_objset("os")?;

        let (send, recv) = mpsc::channel();
        let start = Instant::now();
        let mut txgs = std::collections::BTreeMap::<u64, u32>::new();
        for i in 0..500u64 {
            let mut tx = os.tx();
            tx.hold_zap(ROOT_ZAP, true, None);
            let mut tx = tx.assign()?;
            tx.zap_add_u64(ROOT_ZAP, &format!("k{i}"), i)?;
            *txgs.entry(tx.txg()).or_default() += 1;
            if i % 100 == 0 {
                let send = send.clone();
                let txg = tx.txg();
                tx.on_commit(move |res| {
                    let _ = send.send((i, txg, res.is_ok(), start.elapsed()));
                });
            }
            tx.commit();
        }
        println!("500 transactions, spread over txgs: {txgs:?}");
        println!("(each txg syncs at most every few seconds, or when full)");
        pool.sync();
        drop(send);
        for (i, txg, ok, at) in recv {
            println!("callback for tx #{i}: txg {txg} durable={ok} after {at:?}");
        }
        drop(os);
        pool.destroy()?;
    }

    // 3: crash consistency, in child processes.
    let exe = std::env::current_exe().unwrap();
    let status = Command::new(&exe)
        .arg("--crash-phase")
        .arg(dir.path())
        .status()
        .unwrap();
    println!("child process died: {status}");
    let status = Command::new(&exe)
        .arg("--check-phase")
        .arg(dir.path())
        .status()
        .unwrap();
    assert!(status.success());
    Ok(())
}

fn crash_phase(dir: &Path) -> zfs_dmu::Result<()> {
    let vdev = Pool::create_file_vdev(dir.join("crash"), 256 << 20)?;
    let pool = Pool::create("crash", &[vdev])?;
    pool.create_objset("os")?;
    let os = pool.open_objset("os")?;

    let mut tx = os.tx();
    tx.hold_new_object()
        .hold_zap(ROOT_ZAP, true, Some("synced"));
    let mut tx = tx.assign()?;
    let obj = tx.create_object(ObjectType::UINT8_DATA)?;
    tx.zap_add_u64(ROOT_ZAP, "synced", obj)?;
    let txg = tx.commit_sync();
    println!("[child] 'synced' committed in txg {txg} and waited for");

    let mut tx = os.tx();
    tx.hold_zap(ROOT_ZAP, true, Some("lost"));
    let mut tx = tx.assign()?;
    tx.zap_add_u64(ROOT_ZAP, "lost", 1)?;
    let txg = tx.commit();
    println!(
        "[child] 'lost' committed in txg {txg}, visible: {}",
        os.zap_contains(ROOT_ZAP, "lost")?
    );
    println!("[child] pulling the plug before txg {txg} syncs");
    std::thread::sleep(Duration::from_millis(10));
    std::process::abort();
}

fn check_phase(dir: &Path) -> zfs_dmu::Result<()> {
    // The pool was never exported: its labels still say "active". Nothing
    // else has it imported, so it can be imported again.
    let pool = Pool::import("crash", &[dir])?;
    let os = pool.open_objset("os")?;
    println!(
        "[check] after re-import, last synced txg {}",
        pool.last_synced_txg()
    );
    println!(
        "[check] 'synced' present: {}",
        os.zap_contains(ROOT_ZAP, "synced")?
    );
    println!(
        "[check] 'lost'   present: {}",
        os.zap_contains(ROOT_ZAP, "lost")?
    );
    drop(os);
    pool.destroy()
}
