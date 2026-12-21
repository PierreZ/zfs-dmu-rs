//! Rolling a dataset back in time: list snapshots, roll back to the latest
//! one, destroy it to go further back, then rename datasets and snapshots.
//!
//! The dataset is a tiny configuration store (a ZAP of key -> bytes) that
//! gets "deployed" three times, the last two deployments being bad.
//!
//! ```text
//! zfs-dmu-rollback
//! ```

use zfs_dmu::{Objset, Pool, ROOT_ZAP};

fn deploy(os: &Objset, settings: &[(&str, &str)], blob: usize) -> zfs_dmu::Result<()> {
    let mut tx = os.tx();
    for (k, _) in settings {
        tx.hold_zap(ROOT_ZAP, true, Some(k));
    }
    tx.hold_zap(ROOT_ZAP, true, Some("blob"));
    let mut tx = tx.assign()?;
    for (k, v) in settings {
        tx.zap_update_bytes(ROOT_ZAP, k, v.as_bytes())?;
    }
    // Something big, so the snapshot space accounting has numbers to show
    // (a ZAP value holds at most ZAP_MAXVALUELEN, 8 KiB).
    let noise: Vec<u8> = (0..blob)
        .map(|i| (i as u32).wrapping_mul(2654435761) as u8)
        .collect();
    tx.zap_update_bytes(ROOT_ZAP, "blob", &noise)?;
    tx.commit_sync();
    Ok(())
}

fn show(pool: &Pool, label: &str) -> zfs_dmu::Result<()> {
    let os = pool.open_objset_readonly("config")?;
    let mut keys: Vec<String> = os
        .zap_entries(ROOT_ZAP)
        .map(|e| e.map(|e| e.name))
        .collect::<zfs_dmu::Result<_>>()?;
    keys.sort();
    let pairs: Vec<String> = keys
        .iter()
        .filter(|k| *k != "blob")
        .map(|k| {
            let v = os.zap_lookup_bytes(ROOT_ZAP, k).unwrap_or_default();
            format!("{k}={}", String::from_utf8_lossy(&v))
        })
        .collect();
    println!("{label:<28} {}", pairs.join(" "));
    Ok(())
}

fn list(pool: &Pool) -> zfs_dmu::Result<()> {
    println!(
        "  {:<10} {:>6} {:>12} {:>14}",
        "snapshot", "txg", "referenced", "unique (used)"
    );
    for s in pool.snapshots("config")? {
        println!(
            "  {:<10} {:>6} {:>10} B {:>12} B",
            s.name, s.info.creation_txg, s.info.referenced_bytes, s.info.unique_bytes
        );
    }
    Ok(())
}

fn main() -> zfs_dmu::Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let vdev = Pool::create_file_vdev(dir.path().join("vdev"), 256 << 20)?;
    let pool = Pool::create("rollback", &[vdev])?;
    pool.create_objset("config")?;

    {
        let os = pool.open_objset("config")?;
        deploy(&os, &[("replicas", "3"), ("timeout", "30s")], 6000)?;
    }
    pool.snapshot("config", "deploy-1")?;
    show(&pool, "deploy-1:")?;

    {
        let os = pool.open_objset("config")?;
        deploy(&os, &[("replicas", "5"), ("timeout", "3s")], 7000)?;
    }
    pool.snapshot("config", "deploy-2")?;
    show(&pool, "deploy-2:")?;

    {
        let os = pool.open_objset("config")?;
        deploy(&os, &[("replicas", "0"), ("timeout", "-1")], 8000)?;
        // Rolling back needs exclusive access: an open objset is busy.
        let err = pool.rollback("config").unwrap_err();
        println!("rollback while open -> {err}");
    }
    show(&pool, "live (deploy-3, broken):")?;

    println!("\nsnapshots, oldest first (each one keeps alive the blocks it alone references):");
    list(&pool)?;

    // dsl_dataset_rollback: the live dataset's root block pointer becomes a
    // copy of the latest snapshot's, and everything written since is freed.
    let to = pool.rollback("config")?;
    println!();
    show(&pool, &format!("rolled back to {to}:"))?;

    // Only the latest snapshot is a valid target. To go further back, the
    // newer snapshots have to go first (`zfs rollback -r` does exactly this).
    pool.destroy_snapshot("config", "deploy-2")?;
    let to = pool.rollback("config")?;
    show(&pool, &format!("deploy-2 destroyed, back to {to}:"))?;
    list(&pool)?;

    // Renames are metadata-only DSL operations; snapshots follow the dataset.
    pool.create_objset("scratch")?;
    pool.rename("config", "config-stable")?;
    pool.rename_snapshot("config-stable", "deploy-1", "known-good")?;
    println!("\nafter renames, datasets: {:?}", pool.datasets()?);
    let names: Vec<String> = pool
        .snapshots("config-stable")?
        .into_iter()
        .map(|s| s.name)
        .collect();
    println!("snapshots of config-stable: {names:?}");

    pool.destroy()
}
