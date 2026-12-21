//! dRAID: fixed-width redundancy groups rotated over all disks, and
//! distributed spares that every disk helps rebuild.
//!
//! With RAID-Z, replacing a failed disk means writing a whole disk's worth
//! of data to the one new disk: the rebuild is as slow as that disk. dRAID
//! reserves spare space on every disk instead, and permutes its
//! redundancy groups over all of them, so a rebuild onto the distributed
//! spare reads from and writes to every surviving disk at once.
//!
//! ```text
//! zfs-dmu-draid
//! ```

use std::path::{Path, PathBuf};
use std::time::Instant;

use zfs_dmu::{Layout, ObjectType, Objset, Pool, Result};

const MIB: f64 = 1048576.0;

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

fn disks(dir: &Path, prefix: &str, n: usize) -> Result<Vec<PathBuf>> {
    (0..n)
        .map(|i| Pool::create_file_vdev(dir.join(format!("{prefix}{i}")), 256 << 20))
        .collect()
}

fn new_object(os: &Objset, data: &[u8]) -> Result<u64> {
    let mut b = os.tx();
    b.hold_new_object()
        .hold_new_object_write(0, data.len() as u64);
    let mut tx = b.assign()?;
    let obj = tx.create_object_with(ObjectType::UINT8_DATA, 131072, 0)?;
    tx.write(obj, 0, data)?;
    tx.commit_sync();
    Ok(obj)
}

/// Bytes written so far to every leaf, in disk order.
fn leaf_writes(pool: &Pool, disks: &[PathBuf]) -> Result<Vec<u64>> {
    let tree = pool.vdev_tree()?;
    let leaves = tree.walk();
    Ok(disks
        .iter()
        .map(|d| {
            leaves
                .iter()
                .find(|v| v.path.as_deref() == d.to_str())
                .map_or(0, |v| v.bytes_written)
        })
        .collect())
}

fn show_writes(before: &[u64], after: &[u64]) {
    let cells: Vec<String> = before
        .iter()
        .zip(after)
        .map(|(b, a)| format!("{:>5.1}", a.saturating_sub(*b) as f64 / MIB))
        .collect();
    println!("  MiB written per disk: [{}]", cells.join(" "));
}

fn main() -> Result<()> {
    let dir = tempfile::tempdir().expect("cannot create a temporary directory");
    let data = noise(48 << 20, 5);

    println!("1. raidz2 on 6 disks: a failed disk is resilvered onto one new disk");
    let d = disks(dir.path(), "rz", 6)?;
    let pool = Pool::create_with_layout("rz", &d, Layout::Raidz { parity: 2 })?;
    pool.create_objset("os")?;
    pool.set_property("os", "compression", "off")?;
    new_object(&pool.open_objset("os")?, &data)?;
    pool.offline(&d[2], false)?;
    let new = Pool::create_file_vdev(dir.path().join("rz-new"), 256 << 20)?;
    let mut all = d.clone();
    all.push(new.clone());
    let before = leaf_writes(&pool, &all)?;
    let t = Instant::now();
    pool.replace(&d[2], &new)?;
    pool.wait_scan();
    println!(
        "  disk rz2 offline, replaced by rz-new: resilver took {:.0?}",
        t.elapsed()
    );
    show_writes(&before, &leaf_writes(&pool, &all)?);
    println!("  (every rebuilt byte lands on rz-new, the last column)");
    pool.destroy()?;

    println!("\n2. draid2:3d:1s on 7 disks: the distributed spare is on every disk");
    let d = disks(dir.path(), "dr", 7)?;
    let pool = Pool::create_with_layout(
        "dr",
        &d,
        Layout::Draid {
            parity: 2,
            data: 3,
            spares: 1,
        },
    )?;
    pool.create_objset("os")?;
    pool.set_property("os", "compression", "off")?;
    let obj = new_object(&pool.open_objset("os")?, &data)?;
    pool.offline(&d[2], false)?;
    let t = Instant::now();
    pool.replace_with_distributed_spare(&d[2], 0)?;
    let st = pool.wait_rebuild().expect("a rebuild");
    println!(
        "  disk dr2 offline, replaced by draid2-0-0: sequential rebuild {} in {:.0?} ({:.0} MiB scanned)",
        st.state,
        t.elapsed(),
        st.scanned as f64 / MIB
    );
    let scan = pool.wait_scan();
    println!(
        "  then a scrub verifies the checksums the sequential rebuild skipped: {} errors",
        scan.errors
    );
    pool.offline(&d[0], false)?;
    pool.offline(&d[5], false)?;
    pool.export()?;
    let pool = Pool::import("dr", &[dir.path()])?;
    let ok = pool.open_objset("os")?.read_vec(obj, 0, data.len())? == data;
    println!("  dr0 and dr5 offline too (3 of 7 disks gone, parity 2), pool re-imported:");
    println!("  48 MiB read back intact: {ok} (the spare space holds dr2's columns)");
    pool.online(&d[0])?;
    pool.online(&d[5])?;
    pool.wait_scan();

    println!("\n3. a new disk arrives: replace dr2 for good, the spare is freed");
    let new = Pool::create_file_vdev(dir.path().join("dr-new"), 256 << 20)?;
    pool.replace(&d[2], &new)?;
    pool.wait_scan();
    pool.sync();
    let tree = pool.vdev_tree()?;
    let names: Vec<String> = tree.children[0]
        .children
        .iter()
        .map(|c| {
            c.path
                .as_deref()
                .map(|p| {
                    Path::new(p)
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .into_owned()
                })
                .unwrap_or_else(|| c.kind.clone())
        })
        .collect();
    println!("  draid children now: {}", names.join(" "));
    pool.destroy()
}
