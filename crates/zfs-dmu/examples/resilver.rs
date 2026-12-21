//! Changing a pool's disks while it is in use: attach, offline/online,
//! replace, detach, add. What a resilver copies, and why it is cheap.
//!
//! 1. A single disk is turned into a mirror: the new side gets every block
//!    (a full resilver).
//! 2. One side goes offline while writes continue, then comes back: its
//!    *dirty time log* says which txgs it missed, and the resilver skips
//!    every block born outside them, by looking at the birth txg in the
//!    block pointers.
//! 3. A disk is replaced by a new one: resilvered, then the old one is
//!    detached automatically.
//! 4. The pool grows by a second top-level vdev, a new mirror: new writes
//!    favour the emptier vdev, old data stays where it is.
//! 5. The pool is split: one side of each mirror leaves and becomes a new
//!    pool with the same data, instantly.
//!
//! ```text
//! zfs-dmu-resilver
//! ```

use std::path::{Path, PathBuf};

use zfs_dmu::{Layout, ObjectType, Objset, Pool, Result, ScanStatus, VdevStatus};

const MIB: usize = 1 << 20;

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

/// Write `mib` MiB of incompressible data in a new object.
fn write(os: &Objset, mib: usize, seed: u64) -> Result<(u64, Vec<u8>)> {
    let data = noise(mib * MIB, seed);
    let mut obj = 0;
    for (i, chunk) in data.chunks(8 * MIB).enumerate() {
        let off = (i * 8 * MIB) as u64;
        let mut b = os.tx();
        if i == 0 {
            b.hold_new_object()
                .hold_new_object_write(off, chunk.len() as u64);
        } else {
            b.hold_write(obj, off, chunk.len() as u64);
        }
        let mut tx = b.assign()?;
        if i == 0 {
            obj = tx.create_object_with(ObjectType::UINT8_DATA, 128 << 10, 0)?;
        }
        tx.write(obj, off, chunk)?;
        tx.commit();
    }
    os.sync();
    Ok((obj, data))
}

fn status(pool: &Pool, title: &str) -> Result<()> {
    fn show(v: &VdevStatus, depth: usize) {
        let name = v
            .path
            .as_deref()
            .and_then(|p| Path::new(p).file_name())
            .map(|f| f.to_string_lossy().into_owned())
            .unwrap_or_else(|| v.kind.clone());
        let alloc = if depth == 1 {
            format!("  {:>5.1} MiB allocated", v.allocated as f64 / MIB as f64)
        } else {
            String::new()
        };
        println!(
            "    {:indent$}{name:<12} {:<9}{alloc}",
            "",
            v.state,
            indent = depth * 2
        );
        for c in &v.children {
            show(c, depth + 1);
        }
    }
    println!("  {title}");
    show(&pool.vdev_tree()?, 0);
    Ok(())
}

fn scan(st: &ScanStatus) {
    println!(
        "  {} {}: examined {:.1} MiB, repaired {:.1} MiB",
        st.function,
        st.state,
        st.examined as f64 / MIB as f64,
        st.repaired as f64 / MIB as f64
    );
}

fn main() -> Result<()> {
    let dir = tempfile::tempdir().expect("cannot create a temporary directory");
    let disk = |name: &str| -> Result<PathBuf> {
        Pool::create_file_vdev(dir.path().join(name), 256 << 20)
    };
    let a = disk("a")?;
    let pool = Pool::create("resilver", std::slice::from_ref(&a))?;
    pool.create_objset("data")?;
    let os = pool.open_objset("data")?;
    let mut objects = vec![write(&os, 24, 1)?];
    println!("1. one disk, 24 MiB of data");
    status(&pool, "before:")?;

    let b = disk("b")?;
    pool.attach(&a, &b)?;
    let st = pool.wait_scan();
    println!("\n   zpool attach resilver a b");
    scan(&st);
    status(&pool, "after:")?;

    println!("\n2. b goes offline, 6 MiB are written, b comes back");
    pool.offline(&b, true)?;
    status(&pool, "while b is offline (writes go to a only):")?;
    objects.push(write(&os, 6, 2)?);
    let state = pool.online(&b)?;
    let st = pool.wait_scan();
    println!("  b is {state} again; its DTL covers only the txgs it missed:");
    scan(&st);
    println!(
        "  (about the 6 MiB written meanwhile, plus the metadata of those txgs,\n\
         \x20  not the 30 MiB in the pool)"
    );

    println!("\n3. a is replaced by c");
    let c = disk("c")?;
    pool.replace(&a, &c)?;
    status(&pool, "during the replacement:")?;
    let st = pool.wait_scan();
    scan(&st);
    // The old disk is detached by an async task once the resilver is done.
    for _ in 0..1000 {
        if pool.vdev_tree()?.leaves().len() == 2 {
            break;
        }
        pool.sync();
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    status(&pool, "after (a detached automatically):")?;

    println!("\n4. a second mirror (d, e) is added, then 16 MiB written");
    let (d, e) = (disk("d")?, disk("e")?);
    pool.add_vdevs(&[&d, &e], Layout::Mirror)?;
    objects.push(write(&os, 16, 3)?);
    status(&pool, "new writes go mostly to the empty vdev:")?;

    println!("\nguards:");
    println!(
        "  offline c and b (the last copy) -> {}",
        pool.offline(&c, false)
            .and_then(|_| pool.offline(&b, false))
            .unwrap_err()
    );
    pool.online(&c)?;
    pool.wait_scan();
    println!(
        "  attach a 64 MiB disk to b       -> {}",
        pool.attach(
            &b,
            Pool::create_file_vdev(dir.path().join("tiny"), 64 << 20)?
        )
        .unwrap_err()
    );
    println!(
        "  detach a disk that is not there -> {}",
        pool.detach(&a).unwrap_err()
    );

    println!("\n5. zpool split: the last disk of each mirror becomes a new pool");
    let copy = pool.split("resilver-copy")?;
    status(&pool, "resilver:")?;
    status(&copy, "resilver-copy (a new GUID, same blocks):")?;
    {
        let os2 = copy.open_objset("data")?;
        for (obj, data) in &objects {
            assert_eq!(&os2.read_vec(*obj, 0, data.len())?, data);
        }
    }
    copy.destroy()?;

    for (obj, data) in &objects {
        assert_eq!(&os.read_vec(*obj, 0, data.len())?, data);
    }
    println!(
        "\nall {} objects read back intact, from both pools",
        objects.len()
    );
    drop(os);
    pool.destroy()
}
