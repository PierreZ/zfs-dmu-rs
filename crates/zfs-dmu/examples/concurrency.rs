//! The DMU is built for concurrency: many threads can run transactions on
//! the same objset at once, and they are batched into the same txgs.
//!
//! ```text
//! zfs-dmu-concurrency [threads] [tx-per-thread]
//! ```

use std::collections::BTreeSet;
use std::sync::Mutex;
use std::time::Instant;

use zfs_dmu::{ObjectType, Pool, Result, ROOT_ZAP};

fn main() -> Result<()> {
    let mut args = std::env::args()
        .skip(1)
        .map(|a| a.parse::<u64>().expect("a number"));
    let threads = args.next().unwrap_or(8);
    let per_thread = args.next().unwrap_or(500);

    let dir = tempfile::tempdir().unwrap();
    let vdev = Pool::create_file_vdev(dir.path().join("vdev"), 1 << 30)?;
    let pool = Pool::create("concurrency", &[vdev])?;
    pool.create_objset("os")?;
    let os = pool.open_objset("os")?;

    let txgs = Mutex::new(BTreeSet::new());
    let start = Instant::now();
    std::thread::scope(|s| {
        for t in 0..threads {
            let (os, txgs) = (&os, &txgs);
            s.spawn(move || -> Result<()> {
                let payload = vec![t as u8; 4096];
                for i in 0..per_thread {
                    let key = format!("t{t:02}-{i:05}");
                    let mut tx = os.tx();
                    tx.hold_new_object()
                        .hold_new_object_write(0, payload.len() as u64)
                        .hold_zap(ROOT_ZAP, true, Some(&key));
                    let mut tx = tx.assign()?;
                    let obj = tx.create_object(ObjectType::UINT8_DATA)?;
                    tx.write(obj, 0, &payload)?;
                    tx.zap_add_u64(ROOT_ZAP, &key, obj)?;
                    txgs.lock().unwrap().insert(tx.txg());
                    tx.commit();
                }
                Ok(())
            });
        }
    });
    let committed = start.elapsed();
    pool.sync();
    let synced = start.elapsed();

    let total = threads * per_thread;
    println!("{threads} threads x {per_thread} transactions = {total} objects + ZAP entries");
    println!(
        "committed in {committed:?} ({:.0} tx/s), on disk after {synced:?}",
        total as f64 / committed.as_secs_f64()
    );
    let txgs = txgs.into_inner().unwrap();
    println!("they landed in {} txgs: {:?}", txgs.len(), txgs);
    assert_eq!(os.zap_count(ROOT_ZAP)?, total);
    drop(os);
    pool.destroy()
}
