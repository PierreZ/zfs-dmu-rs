//! A tiny persistent key-value store built directly on the DMU.
//!
//! Layout inside the objset `<pool>/kv`:
//!
//! * the root ZAP (object 1) maps every key to an object number;
//! * each value lives in its own `UINT8_DATA` object, and its length is
//!   kept in the object's bonus buffer.
//!
//! ```text
//! zfs-dmu-kv <dir> put <key> <value>
//! zfs-dmu-kv <dir> get <key>
//! zfs-dmu-kv <dir> del <key>
//! zfs-dmu-kv <dir> list
//! zfs-dmu-kv <dir> stat <key>
//! ```
//!
//! `<dir>` holds the pool's vdev (`<dir>/kv.img`, created on first use). The
//! pool is exported when the command ends, so `zdb -e -p <dir> kv` can look
//! at it afterwards.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use zfs_dmu::{ObjectType, Objset, Pool, Result, OBJECT_END, ROOT_ZAP};

const POOL: &str = "kv";
const OBJSET: &str = "kv";
const VDEV_SIZE: u64 = 1 << 30;

fn open_pool(dir: &Path) -> Result<Pool> {
    let vdev: PathBuf = dir.join("kv.img");
    if vdev.exists() {
        Pool::import(POOL, &[dir])
    } else {
        std::fs::create_dir_all(dir).expect("cannot create the directory");
        let vdev = Pool::create_file_vdev(&vdev, VDEV_SIZE)?;
        let pool = Pool::create(POOL, &[vdev])?;
        pool.create_objset(OBJSET)?;
        Ok(pool)
    }
}

fn put(os: &Objset, key: &str, value: &[u8]) -> Result<()> {
    let old = match os.zap_lookup_u64(ROOT_ZAP, key) {
        Ok(o) => Some(o),
        Err(e) if e.is_not_found() => None,
        Err(e) => return Err(e),
    };
    let len = value.len() as u64;

    // One transaction: new value object + root ZAP update + old value freed.
    // Either all of it reaches the disk, or none of it.
    let mut tx = os.tx();
    tx.hold_new_object()
        .hold_new_object_write(0, len)
        .hold_zap(ROOT_ZAP, true, Some(key));
    if let Some(old) = old {
        tx.hold_free(old, 0, OBJECT_END);
    }
    let mut tx = tx.assign()?;
    let obj = tx.create_object_with(ObjectType::UINT8_DATA, 128 * 1024, 8)?;
    tx.write(obj, 0, value)?;
    tx.write_bonus(obj, &len.to_le_bytes())?;
    tx.zap_update_u64(ROOT_ZAP, key, obj)?;
    if let Some(old) = old {
        tx.free_object(old)?;
    }
    tx.commit_sync();
    Ok(())
}

fn value_len(os: &Objset, obj: u64) -> Result<u64> {
    let bonus = os.read_bonus(obj)?;
    Ok(u64::from_le_bytes(bonus[..8].try_into().unwrap()))
}

fn get(os: &Objset, key: &str) -> Result<Vec<u8>> {
    let obj = os.zap_lookup_u64(ROOT_ZAP, key)?;
    os.read_vec(obj, 0, value_len(os, obj)? as usize)
}

fn del(os: &Objset, key: &str) -> Result<()> {
    let obj = os.zap_lookup_u64(ROOT_ZAP, key)?;
    let mut tx = os.tx();
    tx.hold_zap(ROOT_ZAP, false, Some(key))
        .hold_free(obj, 0, OBJECT_END);
    let mut tx = tx.assign()?;
    tx.zap_remove(ROOT_ZAP, key)?;
    tx.free_object(obj)?;
    tx.commit_sync();
    Ok(())
}

fn run(args: &[String]) -> Result<ExitCode> {
    let usage = || {
        eprintln!("usage: zfs-dmu-kv <dir> (put <key> <value> | get <key> | del <key> | stat <key> | list)");
        Ok(ExitCode::from(2))
    };
    let (dir, cmd) = match args {
        [dir, cmd, ..] => (Path::new(dir), cmd.as_str()),
        _ => return usage(),
    };
    let pool = open_pool(dir)?;
    let os = pool.open_objset(OBJSET)?;
    match (cmd, &args[2..]) {
        ("put", [k, v]) => put(&os, k, v.as_bytes())?,
        ("get", [k]) => match get(&os, k) {
            Ok(v) => println!("{}", String::from_utf8_lossy(&v)),
            Err(e) if e.is_not_found() => {
                eprintln!("{k}: not found");
                return Ok(ExitCode::from(1));
            }
            Err(e) => return Err(e),
        },
        ("del", [k]) => del(&os, k)?,
        ("stat", [k]) => {
            let obj = os.zap_lookup_u64(ROOT_ZAP, k)?;
            println!("object {obj}, {} bytes", value_len(&os, obj)?);
            println!("{:#?}", os.object_info(obj)?);
        }
        ("list", []) => {
            let mut entries: Vec<_> = os.zap_entries(ROOT_ZAP).collect::<Result<_>>()?;
            entries.sort_by(|a, b| a.name.cmp(&b.name));
            for e in entries {
                println!("{}\t(object {})", e.name, e.first_integer);
            }
        }
        _ => return usage(),
    }
    drop(os);
    pool.export()?;
    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}
