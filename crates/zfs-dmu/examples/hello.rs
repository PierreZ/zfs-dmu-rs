//! The smallest possible tour: create a pool on a file, an objset, one
//! object, write it, read it back.
//!
//! ```text
//! zfs-dmu-hello [dir]      # default: a fresh temporary directory
//! ```

use zfs_dmu::{ObjectType, Pool};

fn main() -> zfs_dmu::Result<()> {
    let dir = std::env::args()
        .nth(1)
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::env::temp_dir().join(format!("zfs-dmu-hello-{}", std::process::id()))
        });
    std::fs::create_dir_all(&dir).expect("cannot create directory");

    // A pool is made of vdevs; a sparse file is the simplest one.
    let vdev = Pool::create_file_vdev(dir.join("hello.img"), 256 << 20)?;
    let pool = Pool::create("hello", &[vdev])?;
    println!(
        "created pool {} (guid {:#x}) on {}",
        pool.name(),
        pool.guid(),
        dir.display()
    );

    // An objset is a namespace of objects. ZFS filesystems and zvols are
    // objsets; this one is a raw "OTHER" objset that only we interpret.
    pool.create_objset("demo")?;
    let os = pool.open_objset("demo")?;

    // Transactions: declare, assign, modify, commit.
    let msg = b"Hello from the DMU!";
    let mut tx = os.tx();
    tx.hold_new_object()
        .hold_new_object_write(0, msg.len() as u64);
    let mut tx = tx.assign()?;
    println!("transaction assigned to txg {}", tx.txg());
    let obj = tx.create_object(ObjectType::UINT8_DATA)?;
    tx.write(obj, 0, msg)?;
    let txg = tx.commit_sync();
    println!("object {obj} written, txg {txg} is on disk");

    let back = os.read_vec(obj, 0, msg.len())?;
    println!("read back: {:?}", String::from_utf8_lossy(&back));
    println!("{:#?}", os.object_info(obj)?);

    drop(os);
    pool.export()?;
    println!(
        "pool exported; inspect it with: zdb -e -p {} -dddd hello/demo {obj}",
        dir.display()
    );
    Ok(())
}
