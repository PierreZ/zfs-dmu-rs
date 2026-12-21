//! End-to-end tests: real pools on sparse files in a temporary directory.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use tempfile::TempDir;
use zfs_dmu::{ObjectType, Pool, Visit, OBJECT_END, ROOT_ZAP};

const VDEV_SIZE: u64 = 256 << 20;

/// Each test gets its own directory and pool name: libzpool's pool namespace
/// is per process and tests run concurrently.
fn fresh_pool(test: &str) -> (TempDir, Pool) {
    static N: AtomicUsize = AtomicUsize::new(0);
    let dir = tempfile::tempdir().unwrap();
    let vdev = Pool::create_file_vdev(dir.path().join("vdev0"), VDEV_SIZE).unwrap();
    let name = format!("t{}-{}", N.fetch_add(1, Ordering::SeqCst), test);
    let pool = Pool::create(&name, &[vdev]).unwrap();
    (dir, pool)
}

#[test]
fn write_read_object() {
    let (_dir, pool) = fresh_pool("rw");
    pool.create_objset("os").unwrap();
    let os = pool.open_objset("os").unwrap();

    let data = b"hello, dmu";
    let mut tx = os.tx();
    tx.hold_new_object()
        .hold_new_object_write(0, data.len() as u64);
    let mut tx = tx.assign().unwrap();
    let obj = tx.create_object(ObjectType::UINT8_DATA).unwrap();
    tx.write(obj, 0, data).unwrap();
    let txg = tx.commit_sync();
    assert!(txg > 0);
    assert!(pool.last_synced_txg() >= txg);

    assert_eq!(os.read_vec(obj, 0, data.len()).unwrap(), data);
    // Past the end reads as zeroes.
    assert_eq!(os.read_vec(obj, 1 << 20, 4).unwrap(), [0; 4]);

    let info = os.object_info(obj).unwrap();
    assert_eq!(info.object_type, ObjectType::UINT8_DATA);
    assert_eq!(info.data_block_size, zfs_dmu::DEFAULT_BLOCK_SIZE);
    assert!(os.exists(obj).unwrap());
    assert!(!os.exists(obj + 1000).unwrap());
}

#[test]
fn objset_has_root_zap() {
    let (_dir, pool) = fresh_pool("root");
    pool.create_objset("os").unwrap();
    let os = pool.open_objset("os").unwrap();
    let info = os.object_info(ROOT_ZAP).unwrap();
    assert_eq!(info.object_type, ObjectType::ROOT_ZAP);
    assert_eq!(os.zap_count(ROOT_ZAP).unwrap(), 0);
}

#[test]
fn undeclared_operations_are_rejected() {
    let (_dir, pool) = fresh_pool("undeclared");
    pool.create_objset("os").unwrap();
    let os = pool.open_objset("os").unwrap();

    let mut tx = os.tx();
    tx.hold_new_object().hold_new_object_write(0, 10);
    let mut tx = tx.assign().unwrap();
    let obj = tx.create_object(ObjectType::UINT8_DATA).unwrap();
    // Beyond the declared range.
    let e = tx.write(obj, 5, b"0123456789").unwrap_err();
    assert_eq!(e.errno(), 22);
    // A second object was not reserved.
    assert!(tx.create_object(ObjectType::UINT8_DATA).is_err());
    // Nothing declared on the root ZAP.
    assert!(tx.zap_add_u64(ROOT_ZAP, "x", 1).is_err());
    assert!(tx.free_object(obj).is_err());
    tx.write(obj, 0, b"0123456789").unwrap();
    tx.commit();

    // Writes to an existing object need a hold on that object.
    let mut tx = os.tx();
    tx.hold_write(obj, 0, 4);
    let mut tx = tx.assign().unwrap();
    assert!(tx.write(obj, 2, b"abcd").is_err());
    tx.write(obj, 0, b"abcd").unwrap();
    drop(tx); // commits
    assert_eq!(os.read_vec(obj, 0, 10).unwrap(), b"abcd456789");

    // Oversized holds fail at assign time, and the tx is aborted.
    let mut tx = os.tx();
    tx.hold_write(obj, 0, zfs_dmu::MAX_ACCESS + 1);
    assert!(tx.assign().is_err());
}

#[test]
fn unassigned_tx_is_aborted() {
    let (_dir, pool) = fresh_pool("abort");
    pool.create_objset("os").unwrap();
    let os = pool.open_objset("os").unwrap();
    for _ in 0..100 {
        let mut tx = os.tx();
        tx.hold_new_object();
        drop(tx);
    }
    os.sync();
    assert_eq!(
        os.objects().collect::<Result<Vec<_>, _>>().unwrap(),
        vec![ROOT_ZAP]
    );
}

#[test]
fn zap_directory() {
    let (_dir, pool) = fresh_pool("zap");
    pool.create_objset("os").unwrap();
    let os = pool.open_objset("os").unwrap();

    // A new ZAP, linked from the root ZAP, filled in the same transaction.
    let mut tx = os.tx();
    tx.hold_new_zap().hold_zap(ROOT_ZAP, true, Some("dir"));
    let mut tx = tx.assign().unwrap();
    let dir = tx.create_zap(ObjectType::ZAP_DATA).unwrap();
    tx.zap_add_u64(ROOT_ZAP, "dir", dir).unwrap();
    for i in 0..2000u64 {
        // Enough entries to turn the micro ZAP into a fat ZAP.
        tx.zap_add_u64(dir, &format!("key-{i:05}"), i * 3).unwrap();
    }
    tx.zap_update_bytes(dir, "blob", b"some bytes").unwrap();
    tx.zap_update_u64s(dir, "array", &[1, 2, 3]).unwrap();
    assert!(tx
        .zap_add_u64(dir, "key-00000", 7)
        .unwrap_err()
        .is_already_exists());
    tx.commit();

    assert_eq!(os.zap_lookup_u64(ROOT_ZAP, "dir").unwrap(), dir);
    assert_eq!(os.zap_lookup_u64(dir, "key-01234").unwrap(), 1234 * 3);
    assert_eq!(os.zap_lookup_bytes(dir, "blob").unwrap(), b"some bytes");
    assert_eq!(os.zap_lookup_u64s(dir, "array").unwrap(), vec![1, 2, 3]);
    assert!(os.zap_lookup_u64(dir, "nope").unwrap_err().is_not_found());
    assert_eq!(os.zap_count(dir).unwrap(), 2002);

    let mut names: Vec<_> = os.zap_entries(dir).map(|e| e.unwrap()).collect();
    names.sort_by(|a, b| a.name.cmp(&b.name));
    assert_eq!(names.len(), 2002);
    let k = names.iter().find(|e| e.name == "key-00010").unwrap();
    assert_eq!(k.first_integer, 30);
    assert_eq!(k.value.integer_size, 8);

    let mut tx = os.tx();
    tx.hold_zap(dir, false, Some("blob"));
    let mut tx = tx.assign().unwrap();
    tx.zap_remove(dir, "blob").unwrap();
    assert!(tx.zap_remove(dir, "blob").unwrap_err().is_not_found());
    tx.commit();
    assert!(!os.zap_contains(dir, "blob").unwrap());
}

#[test]
fn bonus_buffer() {
    let (_dir, pool) = fresh_pool("bonus");
    pool.create_objset("os").unwrap();
    let os = pool.open_objset("os").unwrap();

    let mut tx = os.tx();
    tx.hold_new_object();
    let mut tx = tx.assign().unwrap();
    let obj = tx
        .create_object_with(ObjectType::UINT8_DATA, 4096, 64)
        .unwrap();
    tx.write_bonus(obj, &42u64.to_le_bytes()).unwrap();
    assert!(tx.write_bonus(obj, &[0; 65]).is_err());
    tx.commit();

    let bonus = os.read_bonus(obj).unwrap();
    assert_eq!(bonus.len(), 64);
    assert_eq!(&bonus[..8], &42u64.to_le_bytes());

    let mut tx = os.tx();
    tx.hold_bonus(obj);
    let mut tx = tx.assign().unwrap();
    tx.write_bonus(obj, &43u64.to_le_bytes()).unwrap();
    tx.commit();
    assert_eq!(&os.read_bonus(obj).unwrap()[..8], &43u64.to_le_bytes());
    assert_eq!(os.object_info(obj).unwrap().bonus_size, 64);
}

#[test]
fn large_object_and_frees() {
    let (_dir, pool) = fresh_pool("large");
    pool.create_objset("os").unwrap();
    let os = pool.open_objset("os").unwrap();

    let block = 128 * 1024;
    let data: Vec<u8> = (0..8 * block).map(|i| (i % 251) as u8).collect();
    let mut tx = os.tx();
    tx.hold_new_object()
        .hold_new_object_write(0, data.len() as u64);
    let mut tx = tx.assign().unwrap();
    let obj = tx.create_object(ObjectType::UINT8_DATA).unwrap();
    tx.write(obj, 0, &data).unwrap();
    tx.commit_sync();
    assert_eq!(os.read_vec(obj, 0, data.len()).unwrap(), data);
    let info = os.object_info(obj).unwrap();
    assert_eq!(info.max_offset, data.len() as u64);
    assert_eq!(info.fill_count, 8);

    // Punch a hole in the second block.
    let mut tx = os.tx();
    tx.hold_free(obj, block as u64, block as u64);
    let mut tx = tx.assign().unwrap();
    tx.free_range(obj, block as u64, block as u64).unwrap();
    tx.commit_sync();
    assert_eq!(
        os.read_vec(obj, block as u64, block).unwrap(),
        vec![0; block]
    );
    assert_eq!(os.read_vec(obj, 0, block).unwrap(), &data[..block]);
    assert_eq!(os.object_info(obj).unwrap().fill_count, 7);

    // Free the whole object, in its own net-free transaction.
    let mut tx = os.tx();
    tx.hold_free(obj, 0, OBJECT_END).mark_netfree();
    let mut tx = tx.assign().unwrap();
    tx.free_object(obj).unwrap();
    tx.commit_sync();
    assert!(!os.exists(obj).unwrap());
}

#[test]
fn objects_iterator() {
    let (_dir, pool) = fresh_pool("iter");
    pool.create_objset("os").unwrap();
    let os = pool.open_objset("os").unwrap();
    let mut tx = os.tx();
    for _ in 0..10 {
        tx.hold_new_object();
    }
    let mut tx = tx.assign().unwrap();
    let mut created: Vec<u64> = (0..10)
        .map(|_| tx.create_object(ObjectType::UINT64_DATA).unwrap())
        .collect();
    tx.commit_sync();
    created.push(ROOT_ZAP);
    created.sort();
    let listed: Vec<u64> = os.objects().map(|o| o.unwrap()).collect();
    assert_eq!(listed, created);
}

#[test]
fn commit_callbacks() {
    let (_dir, pool) = fresh_pool("cb");
    pool.create_objset("os").unwrap();
    let os = pool.open_objset("os").unwrap();
    let (send, recv) = mpsc::channel();
    let mut tx = os.tx();
    tx.hold_new_object();
    let mut tx = tx.assign().unwrap();
    tx.create_object(ObjectType::UINT8_DATA).unwrap();
    let txg = tx.txg();
    tx.on_commit(move |res| send.send(res).unwrap());
    tx.commit();
    let res = recv
        .recv_timeout(Duration::from_secs(60))
        .expect("callback never ran");
    assert!(res.is_ok());
    assert!(pool.last_synced_txg() >= txg);
}

#[test]
fn export_and_import() {
    let (dir, pool) = fresh_pool("import");
    let name = pool.name().to_owned();
    let guid = pool.guid();
    pool.create_objset("os").unwrap();
    let obj = {
        let os = pool.open_objset("os").unwrap();
        let mut tx = os.tx();
        tx.hold_new_object()
            .hold_new_object_write(0, 11)
            .hold_zap(ROOT_ZAP, true, Some("obj"));
        let mut tx = tx.assign().unwrap();
        let obj = tx.create_object(ObjectType::UINT8_DATA).unwrap();
        tx.write(obj, 0, b"persistent!").unwrap();
        tx.zap_add_u64(ROOT_ZAP, "obj", obj).unwrap();
        tx.commit();
        obj
    };
    pool.export().unwrap();

    let pool = Pool::import(&name, &[dir.path()]).unwrap();
    assert_eq!(pool.guid(), guid);
    let os = pool.open_objset("os").unwrap();
    assert_eq!(os.zap_lookup_u64(ROOT_ZAP, "obj").unwrap(), obj);
    assert_eq!(os.read_vec(obj, 0, 11).unwrap(), b"persistent!");
    drop(os);
    pool.destroy().unwrap();

    assert!(Pool::import(&name, &[dir.path()]).is_err());
}

#[test]
fn snapshots_are_immutable() {
    let (_dir, pool) = fresh_pool("snap");
    pool.create_objset("os").unwrap();
    let obj = {
        let os = pool.open_objset("os").unwrap();
        let mut tx = os.tx();
        tx.hold_new_object().hold_new_object_write(0, 6);
        let mut tx = tx.assign().unwrap();
        let obj = tx.create_object(ObjectType::UINT8_DATA).unwrap();
        tx.write(obj, 0, b"before").unwrap();
        tx.commit_sync();
        obj
    };
    pool.snapshot("os", "s1").unwrap();
    {
        let os = pool.open_objset("os").unwrap();
        let mut tx = os.tx();
        tx.hold_write(obj, 0, 6);
        let mut tx = tx.assign().unwrap();
        tx.write(obj, 0, b"after!").unwrap();
        tx.commit_sync();
        assert_eq!(os.read_vec(obj, 0, 6).unwrap(), b"after!");
    }
    {
        let snap = pool.open_objset_readonly("os@s1").unwrap();
        assert!(snap.is_snapshot());
        assert_eq!(snap.read_vec(obj, 0, 6).unwrap(), b"before");
        // Read-only objsets refuse transactions.
        let mut tx = snap.tx();
        tx.hold_write(obj, 0, 6);
        assert_eq!(tx.assign().err().unwrap().errno(), 30);
    }
    pool.destroy_snapshot("os", "s1").unwrap();
    pool.destroy_objset("os").unwrap();
    assert!(pool.open_objset("os").unwrap_err().is_not_found());
}

#[test]
fn concurrent_writers() {
    let (_dir, pool) = fresh_pool("threads");
    pool.create_objset("os").unwrap();
    let os = pool.open_objset("os").unwrap();
    std::thread::scope(|s| {
        for t in 0..4u64 {
            let os = &os;
            s.spawn(move || {
                for i in 0..50u64 {
                    let key = format!("t{t}-{i}");
                    let mut tx = os.tx();
                    tx.hold_new_object().hold_new_object_write(0, 8).hold_zap(
                        ROOT_ZAP,
                        true,
                        Some(&key),
                    );
                    let mut tx = tx.assign().unwrap();
                    let obj = tx.create_object(ObjectType::UINT64_DATA).unwrap();
                    tx.write(obj, 0, &(t * 1000 + i).to_le_bytes()).unwrap();
                    tx.zap_add_u64(ROOT_ZAP, &key, obj).unwrap();
                    tx.commit();
                }
            });
        }
    });
    assert_eq!(os.zap_count(ROOT_ZAP).unwrap(), 200);
    let obj = os.zap_lookup_u64(ROOT_ZAP, "t3-49").unwrap();
    assert_eq!(os.read_vec(obj, 0, 8).unwrap(), 3049u64.to_le_bytes());
}

#[test]
fn mirror_pool() {
    let dir = tempfile::tempdir().unwrap();
    let a = Pool::create_file_vdev(dir.path().join("a"), VDEV_SIZE).unwrap();
    let b = Pool::create_file_vdev(dir.path().join("b"), VDEV_SIZE).unwrap();
    let pool = Pool::create_with_layout("mirror-test", &[a, b], zfs_dmu::Layout::Mirror).unwrap();
    pool.create_objset("os").unwrap();
    pool.destroy().unwrap();
}

#[test]
fn bad_inputs() {
    let dir = tempfile::tempdir().unwrap();
    assert!(Pool::create_file_vdev(dir.path().join("small"), 1 << 20).is_err());
    let v = Pool::create_file_vdev(dir.path().join("v"), VDEV_SIZE).unwrap();
    assert!(Pool::create("1bad", &[&v]).is_err());
    assert!(Pool::create("ok", &[std::path::Path::new("relative")]).is_err());
    let empty: [&std::path::Path; 0] = [];
    assert!(Pool::create("ok", &empty).is_err());
    assert!(Pool::import("missing", &[dir.path()]).unwrap_err().errno() != 0);
}

#[test]
fn reserved_objects_and_freed_dnodes_are_rejected() {
    let (_dir, pool) = fresh_pool("reserved");
    pool.create_objset("os").unwrap();
    let os = pool.open_objset("os").unwrap();

    // Object 0 is the meta-dnode, numbers >= 2^48 are reserved.
    for bad in [0, zfs_dmu::MAX_OBJECT, u64::MAX] {
        let mut tx = os.tx();
        tx.hold_write(bad, 0, 8);
        assert_eq!(tx.assign().err().unwrap().errno(), 22, "object {bad}");
        let mut tx = os.tx();
        tx.hold_free(bad, 0, OBJECT_END);
        assert!(tx.assign().is_err());
        let mut tx = os.tx();
        tx.hold_zap(bad, true, None);
        assert!(tx.assign().is_err());
        let mut tx = os.tx();
        tx.hold_bonus(bad);
        assert!(tx.assign().is_err());
    }

    // A hold on an object that does not exist fails at assign time.
    let mut tx = os.tx();
    tx.hold_write(12345, 0, 8);
    let r = tx.assign();
    assert!(r.as_ref().unwrap_err().is_not_found(), "{r:?}");

    // Once freed in a transaction, an object cannot be touched again in it.
    let mut tx = os.tx();
    tx.hold_new_object().hold_new_object_write(0, 8);
    let mut tx = tx.assign().unwrap();
    let obj = tx.create_object(ObjectType::UINT8_DATA).unwrap();
    tx.commit_sync();
    let mut tx = os.tx();
    tx.hold_free(obj, 0, OBJECT_END)
        .hold_write(obj, 0, 8)
        .hold_bonus(obj);
    let mut tx = tx.assign().unwrap();
    tx.free_object(obj).unwrap();
    assert!(tx.write(obj, 0, b"zombie!!").is_err());
    assert!(tx.free_object(obj).is_err());
    assert!(tx.free_range(obj, 0, 8).is_err());
    tx.commit_sync();
    assert!(!os.exists(obj).unwrap());
}

#[test]
fn zap_operations_on_non_zap_objects_fail_cleanly() {
    let (_dir, pool) = fresh_pool("notzap");
    pool.create_objset("os").unwrap();
    let os = pool.open_objset("os").unwrap();
    let mut tx = os.tx();
    tx.hold_new_object();
    let mut tx = tx.assign().unwrap();
    let obj = tx.create_object(ObjectType::UINT8_DATA).unwrap();
    // Created in this tx as a plain object: not a ZAP.
    assert!(tx.zap_add_u64(obj, "k", 1).is_err());
    tx.commit_sync();

    // Declaring a ZAP hold on a non-ZAP object is refused at assign time
    // (libzpool would VERIFY-fail on it).
    let mut tx = os.tx();
    tx.hold_zap(obj, true, Some("k"));
    assert_eq!(tx.assign().unwrap_err().errno(), 22);
    assert!(os.zap_lookup_u64(obj, "k").is_err());
    assert!(os.zap_count(obj).is_err());
    assert!(os.zap_entries(obj).next().unwrap().is_err());

    // Creating a ZAP needs a ZAP type, and objects need a valid type.
    let mut tx = os.tx();
    tx.hold_new_zap().hold_new_object();
    let mut tx = tx.assign().unwrap();
    assert!(tx.create_zap(ObjectType::UINT8_DATA).is_err());
    assert!(tx.create_object(ObjectType::NONE).is_err());
    assert!(tx.create_object(ObjectType(0x80 | 0x1f)).is_err());
    assert!(tx.create_object(ObjectType(0x1ff)).is_err());
    assert!(tx
        .create_object_with(ObjectType::UINT8_DATA, 1000, 0)
        .is_err());
    assert!(tx
        .create_object_with(ObjectType::UINT8_DATA, 4096, zfs_dmu::MAX_BONUS_LEN + 1)
        .is_err());
}

#[test]
fn names_are_validated() {
    let (_dir, pool) = fresh_pool("names");
    for bad in [
        "",
        "a b@",
        "x@y",
        "has%percent",
        "trailing/",
        "a//b",
        &"x".repeat(300),
    ] {
        let r = pool.create_objset(bad);
        assert_eq!(
            r.as_ref().err().map(|e| e.errno()),
            Some(22),
            "{bad:?}: {r:?}"
        );
    }
    let r = pool.create_objset("good-name_1.2:3");
    assert!(r.is_ok(), "{r:?}");
    // OTHER objsets cannot have children (only ZPL filesystems can).
    let e = pool.create_objset("good-name_1.2:3/child").unwrap_err();
    assert!(e.to_string().contains("ZFS_ERR_WRONG_PARENT"), "{e}");
    assert!(pool
        .create_objset("missing/child")
        .unwrap_err()
        .is_not_found());
    assert!(pool.snapshot("good-name_1.2:3", "bad@snap").is_err());
    assert!(pool.snapshot("good-name_1.2:3", "").is_err());
    pool.snapshot("good-name_1.2:3", "ok").unwrap();
    assert!(pool.open_objset_readonly("good-name_1.2:3@ok").is_ok());
    assert!(pool.destroy_objset("").is_err());

    let dir = tempfile::tempdir().unwrap();
    let v = Pool::create_file_vdev(dir.path().join("v"), VDEV_SIZE).unwrap();
    for bad in [
        "mirror", "raidz", "draid", "-x", "1a", "a/b", "a@b", "a%b", "a!b",
    ] {
        assert!(Pool::create(bad, &[&v]).is_err(), "{bad:?}");
    }
}

/// Deterministic xorshift, so failures can be replayed with the printed seed.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn seed() -> u64 {
    std::env::var("ZFS_DMU_TEST_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos() as u64
                | 1
        })
}

/// Random writes, frees and reads on a few objects, checked against an
/// in-memory model, with syncs and full export/import cycles in between.
#[test]
fn randomized_against_model() {
    const SPAN: u64 = 4 << 20;
    const OBJECTS: usize = 3;
    let seed = seed();
    eprintln!("randomized_against_model: ZFS_DMU_TEST_SEED={seed}");
    let mut rng = Rng(seed);

    let (dir, pool) = fresh_pool("model");
    let name = pool.name().to_owned();
    pool.create_objset("os").unwrap();
    let mut pool = Some(pool);

    let block_sizes = [512u32, 4096, 128 * 1024];
    let mut objs = Vec::new();
    {
        let os = pool.as_ref().unwrap().open_objset("os").unwrap();
        let mut tx = os.tx();
        for _ in 0..OBJECTS {
            tx.hold_new_object();
        }
        let mut tx = tx.assign().unwrap();
        for bs in block_sizes {
            objs.push(
                tx.create_object_with(ObjectType::UINT8_DATA, bs, 0)
                    .unwrap(),
            );
        }
        tx.commit();
    }
    let mut model = vec![vec![0u8; SPAN as usize]; OBJECTS];

    for round in 0..6 {
        let p = pool.as_ref().unwrap();
        let os = p.open_objset("os").unwrap();
        for _ in 0..60 {
            let i = rng.below(OBJECTS as u64) as usize;
            let obj = objs[i];
            let off = rng.below(SPAN);
            let len = rng.below((SPAN - off).min(300_000)) + 1;
            match rng.below(10) {
                0..=4 => {
                    let byte = rng.next() as u8;
                    let data: Vec<u8> = (0..len).map(|k| byte.wrapping_add(k as u8)).collect();
                    let mut tx = os.tx();
                    tx.hold_write(obj, off, len);
                    let mut tx = tx.assign().unwrap();
                    tx.write(obj, off, &data).unwrap();
                    tx.commit();
                    model[i][off as usize..(off + len) as usize].copy_from_slice(&data);
                }
                5..=6 => {
                    let mut tx = os.tx();
                    tx.hold_free(obj, off, len);
                    let mut tx = tx.assign().unwrap();
                    tx.free_range(obj, off, len).unwrap();
                    tx.commit();
                    model[i][off as usize..(off + len) as usize].fill(0);
                }
                7 => os.sync(),
                _ => {
                    let got = os.read_vec(obj, off, len as usize).unwrap();
                    assert!(
                        got == model[i][off as usize..(off + len) as usize],
                        "seed {seed}: mismatch in object {obj} at {off}+{len}"
                    );
                }
            }
        }
        // Full comparison, then a reboot of the pool every other round.
        for (i, &obj) in objs.iter().enumerate() {
            assert!(
                os.read_vec(obj, 0, SPAN as usize).unwrap() == model[i],
                "seed {seed}: object {obj} differs after round {round}"
            );
        }
        drop(os);
        if round % 2 == 1 {
            pool.take().unwrap().export().unwrap();
            pool = Some(Pool::import(&name, &[dir.path()]).unwrap());
        }
    }
    let p = pool.take().unwrap();
    let os = p.open_objset("os").unwrap();
    for (i, &obj) in objs.iter().enumerate() {
        assert!(os.read_vec(obj, 0, SPAN as usize).unwrap() == model[i]);
    }
}

/// A ZAP checked against a BTreeMap through random adds, updates, removes
/// and reimports (exercises micro -> fat ZAP upgrades and leaf splits).
#[test]
fn randomized_zap_against_model() {
    use std::collections::BTreeMap;
    let seed = seed();
    eprintln!("randomized_zap_against_model: ZFS_DMU_TEST_SEED={seed}");
    let mut rng = Rng(seed ^ 0x9e3779b97f4a7c15);
    let (dir, pool) = fresh_pool("zapmodel");
    let name = pool.name().to_owned();
    pool.create_objset("os").unwrap();
    let mut pool = Some(pool);
    let mut model = BTreeMap::<String, u64>::new();

    for _round in 0..4 {
        let p = pool.as_ref().unwrap();
        let os = p.open_objset("os").unwrap();
        for _ in 0..40 {
            let mut tx = os.tx();
            tx.hold_zap(ROOT_ZAP, true, None);
            let mut tx = tx.assign().unwrap();
            for _ in 0..rng.below(50) {
                // Short names stay micro-ZAP friendly, long ones force a fat ZAP.
                let key = if rng.below(20) == 0 {
                    format!("long-{}-{}", "k".repeat(60), rng.below(500))
                } else {
                    format!("k{}", rng.below(1500))
                };
                match rng.below(3) {
                    0 | 1 => {
                        let v = rng.next();
                        tx.zap_update_u64(ROOT_ZAP, &key, v).unwrap();
                        model.insert(key, v);
                    }
                    _ => {
                        let r = tx.zap_remove(ROOT_ZAP, &key);
                        assert_eq!(r.is_ok(), model.remove(&key).is_some(), "seed {seed}");
                    }
                }
            }
            tx.commit();
        }
        assert_eq!(
            os.zap_count(ROOT_ZAP).unwrap(),
            model.len() as u64,
            "seed {seed}"
        );
        let mut listed: Vec<(String, u64)> = os
            .zap_entries(ROOT_ZAP)
            .map(|e| e.map(|e| (e.name, e.first_integer)).unwrap())
            .collect();
        listed.sort();
        let expected: Vec<(String, u64)> = model.iter().map(|(k, v)| (k.clone(), *v)).collect();
        assert!(listed == expected, "seed {seed}: ZAP differs from model");
        drop(os);
        pool.take().unwrap().export().unwrap();
        pool = Some(Pool::import(&name, &[dir.path()]).unwrap());
    }
}

fn new_object_with(os: &zfs_dmu::Objset, data: &[u8], block_size: u32) -> u64 {
    let mut tx = os.tx();
    tx.hold_new_object()
        .hold_new_object_write(0, data.len() as u64);
    let mut tx = tx.assign().unwrap();
    let ty = if os.is_encrypted() {
        ObjectType::UINT8_ENC_DATA
    } else {
        ObjectType::UINT8_DATA
    };
    let obj = tx.create_object_with(ty, block_size, 0).unwrap();
    tx.write(obj, 0, data).unwrap();
    tx.commit_sync();
    obj
}

fn overwrite(os: &zfs_dmu::Objset, obj: u64, off: u64, data: &[u8]) {
    let mut tx = os.tx();
    tx.hold_write(obj, off, data.len() as u64);
    let mut tx = tx.assign().unwrap();
    tx.write(obj, off, data).unwrap();
    tx.commit_sync();
}

fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut r = Rng(seed | 1);
    (0..len).map(|_| r.next() as u8).collect()
}

#[test]
fn traverse_block_tree() {
    use zfs_dmu::Visit;
    let (_dir, pool) = fresh_pool("traverse");
    pool.create_objset("os").unwrap();
    let os = pool.open_objset("os").unwrap();
    // 8 incompressible 4 KiB blocks: needs one level of indirection.
    let obj = new_object_with(&os, &noise(8 * 4096, 1), 4096);
    let info = os.dataset_info();

    let mut blocks = Vec::new();
    os.traverse(0, |bp| {
        blocks.push(bp.clone());
        Visit::Continue
    })
    .unwrap();

    // The objset root comes first (pre-order).
    assert!(blocks[0].bookmark.is_objset_root());
    assert!(blocks.iter().all(|b| b.bookmark.objset == info.id));
    let data: Vec<_> = blocks
        .iter()
        .filter(|b| b.bookmark.object == obj && b.bookmark.level == 0 && !b.hole)
        .collect();
    assert_eq!(data.len(), 8);
    // Holes are reported too: the rest of the indirect block's 1024 slots.
    assert!(blocks
        .iter()
        .any(|b| b.bookmark.object == obj && b.hole && b.dvas.is_empty()));
    for (i, b) in data.iter().enumerate() {
        assert_eq!(b.bookmark.blkid, i as u64);
        assert_eq!(b.lsize, 4096);
        assert!(!b.hole && !b.embedded);
        assert_eq!(b.object_type, ObjectType::UINT8_DATA);
        assert!(!b.dvas.is_empty() && b.dvas[0].asize >= 4096);
        assert!(b.birth_txg > 0 && b.birth_txg <= pool.last_synced_txg());
        assert_ne!(b.cksum, [0; 4]);
        assert_eq!(b.checksum.name(), "fletcher4");
    }
    let indirect: Vec<_> = blocks
        .iter()
        .filter(|b| b.bookmark.object == obj && b.bookmark.level == 1 && !b.hole)
        .collect();
    assert_eq!(indirect.len(), 1);
    assert_eq!(indirect[0].fill, 8);
    // Metadata (indirect blocks) gets two copies by default.
    assert_eq!(indirect[0].dvas.len(), 2);

    // SkipChildren and Stop.
    let mut n = 0;
    os.traverse(0, |bp| {
        n += 1;
        if bp.bookmark.is_objset_root() {
            Visit::SkipChildren
        } else {
            Visit::Continue
        }
    })
    .unwrap();
    assert_eq!(n, 1);
    let mut n = 0;
    os.traverse(0, |_| {
        n += 1;
        if n == 3 {
            Visit::Stop
        } else {
            Visit::Continue
        }
    })
    .unwrap();
    assert_eq!(n, 3);

    // Incremental: only blocks born after `since` are visited.
    let since = pool.last_synced_txg();
    overwrite(&os, obj, 3 * 4096, &noise(4096, 2));
    let mut changed = Vec::new();
    os.traverse(since, |bp| {
        if bp.bookmark.object == obj && bp.bookmark.level == 0 && !bp.hole {
            changed.push(bp.bookmark.blkid);
        }
        Visit::Continue
    })
    .unwrap();
    assert_eq!(changed, vec![3]);
}

#[test]
fn small_blocks_are_embedded() {
    let (_dir, pool) = fresh_pool("embedded");
    pool.create_objset("os").unwrap();
    let os = pool.open_objset("os").unwrap();
    // 4 KiB of a repeated byte compresses to a few bytes: stored inside the
    // block pointer (embedded_data feature), no separate block.
    let obj = new_object_with(&os, &[b'e'; 4096], 4096);
    let mut found = None;
    os.traverse(0, |bp| {
        if bp.bookmark.object == obj && bp.bookmark.level == 0 && !bp.hole {
            found = Some(bp.clone());
        }
        zfs_dmu::Visit::Continue
    })
    .unwrap();
    let bp = found.unwrap();
    assert!(bp.embedded, "{bp:?}");
    assert!(bp.dvas.is_empty());
    assert_eq!(bp.lsize, 4096);
    assert_eq!(os.read_vec(obj, 0, 4096).unwrap(), vec![b'e'; 4096]);
}

#[test]
fn changed_objects_and_seek() {
    let (_dir, pool) = fresh_pool("changed");
    pool.create_objset("os").unwrap();
    let os = pool.open_objset("os").unwrap();
    // 100 objects -> 4 blocks of 32 dnodes.
    let mut tx = os.tx();
    for _ in 0..100 {
        tx.hold_new_object();
    }
    let mut tx = tx.assign().unwrap();
    let objs: Vec<u64> = (0..100)
        .map(|_| {
            tx.create_object_with(ObjectType::UINT8_DATA, 4096, 0)
                .unwrap()
        })
        .collect();
    tx.commit_sync();
    let since = pool.last_synced_txg();
    let target = objs[90];
    overwrite(&os, target, 8192, &noise(4096, 3));
    overwrite(&os, target, 40960, &noise(4096, 4));

    let changed: Vec<u64> = os
        .objects_changed_since(since)
        .map(|o| o.unwrap())
        .collect();
    assert!(changed.contains(&target));
    // Only the dnode block of `target` was rewritten: the first 64 objects
    // are skipped.
    assert!(changed.iter().all(|&o| o >= 64), "{changed:?}");
    assert!(changed.len() <= 32);

    // SEEK_DATA / SEEK_HOLE.
    assert_eq!(os.next_data(target, 0).unwrap(), Some(8192));
    assert_eq!(os.next_hole(target, 8192).unwrap(), Some(12288));
    assert_eq!(os.next_data(target, 12288).unwrap(), Some(40960));
    assert_eq!(os.next_hole(target, 40960).unwrap(), Some(45056));
    assert_eq!(os.next_data(target, 45056).unwrap(), None);
}

#[test]
fn clones_and_promote() {
    let (_dir, pool) = fresh_pool("clones");
    pool.create_objset("base").unwrap();
    let obj = {
        let os = pool.open_objset("base").unwrap();
        new_object_with(&os, &noise(1 << 20, 5), 128 * 1024)
    };
    pool.snapshot("base", "s").unwrap();
    pool.clone_snapshot("base", "s", "clone").unwrap();
    {
        let clone = pool.open_objset("clone").unwrap();
        // Shares everything with the snapshot until written.
        assert_eq!(clone.read_vec(obj, 0, 16).unwrap(), noise(1 << 20, 5)[..16]);
        overwrite(&clone, obj, 0, b"clone was here");
        let base = pool.open_objset("base").unwrap();
        assert_eq!(base.read_vec(obj, 0, 16).unwrap(), noise(1 << 20, 5)[..16]);
        // The clone only owns what it rewrote.
        assert!(clone.dataset_info().written_bytes.unwrap() < 1 << 20);
    }
    // The origin snapshot is pinned by the clone...
    assert!(pool.destroy_snapshot("base", "s").is_err());
    // ...until the clone is promoted: then base can go away entirely.
    pool.promote("clone").unwrap();
    pool.destroy_objset("base").unwrap();
    let clone = pool.open_objset("clone").unwrap();
    assert_eq!(clone.read_vec(obj, 0, 14).unwrap(), b"clone was here");
    drop(clone);
    let snap = pool.open_objset_readonly("clone@s").unwrap();
    assert_eq!(snap.read_vec(obj, 0, 16).unwrap(), noise(1 << 20, 5)[..16]);
}

#[test]
fn dataset_info_tracks_snapshots() {
    let (_dir, pool) = fresh_pool("dsinfo");
    pool.create_objset("os").unwrap();
    let os = pool.open_objset("os").unwrap();
    let before = os.dataset_info();
    assert_eq!(before.prev_snapshot, None);
    new_object_with(&os, &noise(256 * 1024, 6), 128 * 1024);
    let after = os.dataset_info();
    assert!(after.referenced_bytes >= before.referenced_bytes + 256 * 1024);
    drop(os);
    pool.snapshot("os", "a").unwrap();
    let snap = pool.open_objset_readonly("os@a").unwrap();
    let si = snap.dataset_info();
    let os = pool.open_objset("os").unwrap();
    let oi = os.dataset_info();
    assert_eq!(oi.prev_snapshot.as_deref(), Some(snap.name()));
    assert_eq!(oi.written_bytes, Some(0));
    assert_ne!(si.guid, oi.guid);
    assert!(si.creation_txg > oi.creation_txg);
    assert!(si.referenced_bytes >= 256 * 1024);
}

/// Non-hole level-0 block pointers of `object`.
fn data_blocks(os: &zfs_dmu::Objset, object: u64) -> Vec<zfs_dmu::BlockPointer> {
    let mut out = Vec::new();
    os.traverse(0, |bp| {
        if bp.bookmark.object == object && bp.bookmark.level == 0 && !bp.hole {
            out.push(bp.clone());
        }
        zfs_dmu::Visit::Continue
    })
    .unwrap();
    out
}

#[test]
fn properties_change_how_blocks_are_written() {
    let (_dir, pool) = fresh_pool("props");
    pool.create_objset("os").unwrap();
    assert_eq!(pool.property("os", "compression").unwrap(), "on");
    // Inherited from the root dataset; aliases work.
    pool.set_property("", "compress", "gzip-9").unwrap();
    assert_eq!(pool.property("os", "compression").unwrap(), "gzip-9");
    pool.set_property("os", "checksum", "sha256").unwrap();
    pool.set_property("os", "copies", "3").unwrap();
    pool.set_property("os", "recordsize", "64K").unwrap();
    assert_eq!(pool.property("os", "recordsize").unwrap(), "65536");
    assert_eq!(pool.property("os", "copies").unwrap(), "3");

    let os = pool.open_objset("os").unwrap();
    // Compressible, but not so much that it fits in an embedded block pointer.
    let text: Vec<u8> = (0..3000)
        .flat_map(|i| {
            format!("line {i}: the quick brown fox jumps over the lazy dog\n").into_bytes()
        })
        .collect();
    let a = new_object_with(&os, &text, 128 << 10);
    let bps = data_blocks(&os, a);
    assert!(!bps.is_empty());
    for bp in &bps {
        assert_eq!(bp.compression.name(), "gzip-9");
        assert_eq!(bp.checksum.name(), "sha256");
        assert_eq!(bp.dvas.len(), 3, "copies=3 gives three DVAs");
        assert!(bp.psize < bp.lsize);
    }

    // Changing a property applies to new writes on the open objset; old
    // blocks keep what they were written with.
    pool.set_property("os", "compression", "zstd").unwrap();
    pool.set_property("os", "copies", "1").unwrap();
    let b = new_object_with(&os, &text, 128 << 10);
    for bp in data_blocks(&os, b) {
        assert_eq!(bp.compression.name(), "zstd");
        assert!(!bp.embedded);
        assert_eq!(bp.dvas.len(), 1);
    }
    assert_eq!(data_blocks(&os, a)[0].compression.name(), "gzip-9");
    assert_eq!(os.read_vec(b, 0, text.len()).unwrap(), text);

    for (name, value) in [
        ("compression", "bogus"),
        ("recordsize", "1000"),
        ("recordsize", "32M"),
        ("copies", "4"),
        ("copies", "0"),
        ("mountpoint", "/mnt"),
        ("nosuchprop", "1"),
    ] {
        let e = pool.set_property("os", name, value).unwrap_err();
        assert_eq!(e.errno(), 22, "{name}={value}");
    }
}

#[test]
fn dedup_shares_identical_blocks() {
    let (_dir, pool) = fresh_pool("dedup");
    pool.create_objset("os").unwrap();
    pool.set_property("os", "dedup", "on").unwrap();
    let os = pool.open_objset("os").unwrap();
    let data = noise(4 * 4096, 42);
    let a = new_object_with(&os, &data, 4096);
    let b = new_object_with(&os, &data, 4096);
    let (ba, bb) = (data_blocks(&os, a), data_blocks(&os, b));
    assert_eq!(ba.len(), 4);
    for (x, y) in ba.iter().zip(&bb) {
        assert!(x.dedup && y.dedup);
        assert_eq!(x.dvas[0], y.dvas[0], "same data, same place on disk");
    }
    assert_eq!(os.read_vec(b, 0, data.len()).unwrap(), data);
}

#[test]
fn large_dnodes_hold_big_bonus_buffers() {
    use zfs_dmu::{max_bonus_len, MAX_DNODE_SIZE};
    let (_dir, pool) = fresh_pool("dnsize");
    pool.create_objset("os").unwrap();
    let os = pool.open_objset("os").unwrap();
    let meta = noise(3000, 9);

    let mut tx = os.tx();
    tx.hold_new_object().hold_new_object();
    let mut tx = tx.assign().unwrap();
    for (dn, bonus) in [(1000, 0), (4096, 4096), (MAX_DNODE_SIZE * 2, 0)] {
        let e = tx
            .create_object_dnsize(ObjectType::UINT8_DATA, 4096, bonus, dn)
            .unwrap_err();
        assert_eq!(e.errno(), 22, "dnode {dn} bonus {bonus}");
    }
    let big = tx
        .create_object_dnsize(ObjectType::UINT8_DATA, 4096, max_bonus_len(4096), 4096)
        .unwrap();
    let next = tx.create_object(ObjectType::UINT8_DATA).unwrap();
    tx.commit_sync();
    // A 4 KiB dnode takes 8 slots of 512 bytes.
    assert!(next >= big + 8, "big={big} next={next}");

    let info = os.object_info(big).unwrap();
    assert_eq!(info.dnode_size, 4096);
    assert_eq!(info.bonus_size, max_bonus_len(4096) as u64);

    let mut tx = os.tx();
    tx.hold_bonus(big);
    let mut tx = tx.assign().unwrap();
    tx.write_bonus(big, &meta).unwrap();
    tx.commit_sync();
    let bonus = os.read_bonus(big).unwrap();
    assert_eq!(bonus.len(), max_bonus_len(4096) as usize);
    assert_eq!(&bonus[..meta.len()], &meta[..]);
}

#[test]
fn mirror_self_heals_and_scrub_repairs() {
    use std::os::unix::fs::FileExt;
    use zfs_dmu::{Layout, VDEV_LABEL_START_SIZE};
    static N: AtomicUsize = AtomicUsize::new(0);
    let dir = tempfile::tempdir().unwrap();
    let a = Pool::create_file_vdev(dir.path().join("a"), VDEV_SIZE).unwrap();
    let b = Pool::create_file_vdev(dir.path().join("b"), VDEV_SIZE).unwrap();
    let name = format!("heal{}", N.fetch_add(1, Ordering::SeqCst));
    let pool = Pool::create_with_layout(&name, &[&a, &b], Layout::Mirror).unwrap();
    let tree = pool.vdev_tree().unwrap();
    assert_eq!(tree.kind, "root");
    assert_eq!(tree.children[0].kind, "mirror");
    assert_eq!(tree.leaves().len(), 2);
    assert!(tree.walk().iter().all(|v| v.state == "ONLINE"));
    assert_eq!(pool.scan_status().state, "none");

    pool.create_objset("os").unwrap();
    let os = pool.open_objset("os").unwrap();
    let data = noise(8 * 4096, 3);
    let obj = new_object_with(&os, &data, 4096);
    let dvas: Vec<_> = data_blocks(&os, obj)
        .into_iter()
        .map(|bp| bp.dvas[0])
        .collect();
    assert_eq!(dvas.len(), 8);
    drop(os);
    pool.export().unwrap();

    // Corrupt every data block on one side, behind ZFS's back.
    let f = std::fs::OpenOptions::new().write(true).open(&b).unwrap();
    for d in &dvas {
        f.write_at(&[0xa5; 512], VDEV_LABEL_START_SIZE + d.offset)
            .unwrap();
    }
    drop(f);

    let pool = Pool::import(&name, &[dir.path()]).unwrap();
    pool.scrub().unwrap();
    let scan = pool.wait_scan();
    assert_eq!(scan.function, "scrub");
    assert_eq!(scan.state, "finished");
    assert_eq!(scan.errors, 0);
    assert!(scan.repaired >= 8 * 4096, "{scan:?}");
    let leaves = pool.vdev_tree().unwrap();
    let leaves = leaves.leaves();
    let bad = leaves
        .iter()
        .find(|v| v.path.as_deref() == Some(b.to_str().unwrap()))
        .unwrap();
    assert_eq!(bad.checksum_errors, 8);
    let os = pool.open_objset("os").unwrap();
    assert_eq!(os.read_vec(obj, 0, data.len()).unwrap(), data);
    drop(os);
    pool.destroy().unwrap();
}

#[test]
fn send_and_receive_full_and_incremental() {
    let (dir, src) = fresh_pool("send-src");
    let (_dir2, dst) = fresh_pool("send-dst");
    src.create_objset("os").unwrap();
    let os = src.open_objset("os").unwrap();
    let v1 = noise(300_000, 5);
    let obj = new_object_with(&os, &v1, 4096);
    src.snapshot("os", "s1").unwrap();
    overwrite(&os, obj, 8192, &[7; 4096]);
    src.snapshot("os", "s2").unwrap();
    drop(os);

    let full = dir.path().join("full.zstream");
    let incr = dir.path().join("incr.zstream");
    let n_full = src
        .send("os@s1", None, &mut std::fs::File::create(&full).unwrap())
        .unwrap();
    let n_incr = src
        .send(
            "os@s2",
            Some("os@s1"),
            &mut std::fs::File::create(&incr).unwrap(),
        )
        .unwrap();
    assert_eq!(n_full, std::fs::metadata(&full).unwrap().len());
    assert!(n_full > v1.len() as u64);
    assert!(n_incr < 64 << 10, "incremental is small: {n_incr}");

    // Bad names and wrong order fail cleanly.
    let mut sink = Vec::new();
    assert_eq!(src.send("os", None, &mut sink).unwrap_err().errno(), 22);
    assert!(src.send("os@nope", None, &mut sink).is_err());
    assert!(dst.receive("copy@s2", &incr).is_err(), "no base yet");
    assert!(dst.receive("copy@x", dir.path().join("missing")).is_err());

    dst.receive("copy@s1", &full).unwrap();
    dst.receive("copy@s2", &incr).unwrap();
    let s1 = dst.open_objset_readonly("copy@s1").unwrap();
    assert_eq!(s1.read_vec(obj, 0, v1.len()).unwrap(), v1);
    drop(s1);
    let copy = dst.open_objset("copy").unwrap();
    let mut v2 = v1.clone();
    v2[8192..8192 + 4096].fill(7);
    assert_eq!(copy.read_vec(obj, 0, v2.len()).unwrap(), v2);
    assert!(
        copy.object_info(zfs_dmu::ROOT_ZAP)
            .unwrap()
            .object_type
            .is_zap(),
        "the root ZAP came along"
    );
}

#[test]
fn borrow_and_modify_blocks_in_place() {
    let (_dir, pool) = fresh_pool("dbuf");
    pool.create_objset("os").unwrap();
    let os = pool.open_objset("os").unwrap();
    let data = noise(4 * 4096, 11);
    let obj = new_object_with(&os, &data, 4096);

    // Borrow: the block containing the offset, as stored.
    let (off, first) = os
        .with_block(obj, 5000, |off, b| (off, b[..16].to_vec()))
        .unwrap();
    assert_eq!(off, 4096);
    assert_eq!(first, &data[4096..4096 + 16]);
    // Past the end: a hole, zeroes.
    assert!(os
        .with_block(obj, 1 << 20, |_, b| b.iter().all(|&x| x == 0))
        .unwrap());
    assert_eq!(os.with_block(999, 0, |_, _| ()).unwrap_err().errno(), 2);
    assert_eq!(
        os.with_block(zfs_dmu::ROOT_ZAP, 0, |_, _| ())
            .unwrap_err()
            .errno(),
        22
    );

    // Modify in place: needs a write hold over the whole block.
    let mut tx = os.tx();
    tx.hold_write(obj, 8192 + 100, 8);
    let mut tx = tx.assign().unwrap();
    assert_eq!(
        tx.modify_block(obj, 8192, |_, _| ()).unwrap_err().errno(),
        22,
        "partial hold"
    );
    drop(tx);
    let mut tx = os.tx();
    tx.hold_write(obj, 8192, 4096);
    let mut tx = tx.assign().unwrap();
    let off = tx
        .modify_block(obj, 8192 + 100, |off, b| {
            b[100..108].copy_from_slice(&42u64.to_le_bytes());
            off
        })
        .unwrap();
    assert_eq!(off, 8192);
    // Visible to readers right away, before the txg syncs.
    assert_eq!(
        os.read_vec(obj, 8292, 8).unwrap(),
        42u64.to_le_bytes().to_vec()
    );
    tx.commit_sync();
    let mut expect = data.clone();
    expect[8292..8300].copy_from_slice(&42u64.to_le_bytes());
    assert_eq!(os.read_vec(obj, 0, expect.len()).unwrap(), expect);
}

#[test]
fn borrowed_blocks_never_tear() {
    let (_dir, pool) = fresh_pool("tear");
    pool.create_objset("os").unwrap();
    let os = pool.open_objset("os").unwrap();
    let obj = new_object_with(&os, &[0u8; 65536], 65536);
    std::thread::scope(|s| {
        let os = &os;
        s.spawn(move || {
            for k in 1..=200u8 {
                let mut tx = os.tx();
                tx.hold_write(obj, 0, 65536);
                let mut tx = tx.assign().unwrap();
                tx.write(obj, 0, &[k; 65536]).unwrap();
                tx.commit();
            }
        });
        for _ in 0..3 {
            s.spawn(move || {
                for _ in 0..500 {
                    os.with_block(obj, 0, |_, b| {
                        let first = b[0];
                        assert!(b.iter().all(|&x| x == first), "torn block");
                    })
                    .unwrap();
                }
            });
        }
    });
}

#[test]
fn zaps_cannot_be_corrupted_through_raw_data_calls() {
    use zfs_dmu::{OBJECT_END, ROOT_ZAP};
    let (_dir, pool) = fresh_pool("zapguard");
    pool.create_objset("os").unwrap();
    let os = pool.open_objset("os").unwrap();

    // Raw write / partial free holds on a ZAP are refused.
    let mut tx = os.tx();
    tx.hold_write(ROOT_ZAP, 0, 512);
    assert_eq!(tx.assign().unwrap_err().errno(), 22);
    let mut tx = os.tx();
    tx.hold_free(ROOT_ZAP, 0, 512);
    assert_eq!(tx.assign().unwrap_err().errno(), 22);
    // A ZAP type is not a plain object.
    let mut tx = os.tx();
    tx.hold_new_object()
        .hold_new_object_write(0, 512)
        .hold_new_zap();
    let mut tx = tx.assign().unwrap();
    let e = tx
        .create_object_with(ObjectType::ZAP_DATA, 4096, 0)
        .unwrap_err();
    assert_eq!(e.errno(), 22);
    // A ZAP created in this tx cannot be written raw either, even though
    // the "new object" write hold covers it.
    let z = tx.create_zap(ObjectType::ZAP_DATA).unwrap();
    assert_eq!(tx.write(z, 0, &[0; 512]).unwrap_err().errno(), 22);
    tx.commit_sync();

    // Snapshot names are not dataset names.
    pool.snapshot("os", "s").unwrap();
    for name in ["os@s", "new@x", "os#b"] {
        assert_eq!(
            pool.set_property(name, "compression", "lz4")
                .unwrap_err()
                .errno(),
            22
        );
        assert_eq!(pool.create_objset(name).unwrap_err().errno(), 22);
    }

    // A whole-object free hold is fine; free_range on it is not, but
    // free_object is.
    let mut tx = os.tx();
    tx.hold_free(z, 0, OBJECT_END);
    let mut tx = tx.assign().unwrap();
    assert_eq!(tx.free_range(z, 0, OBJECT_END).unwrap_err().errno(), 22);
    tx.free_object(z).unwrap();
    tx.commit_sync();
    assert!(!os.exists(z).unwrap());
    // The root ZAP is intact.
    assert!(!os.zap_contains(ROOT_ZAP, "x").unwrap());
}

#[test]
fn logged_writes_commit_without_a_txg_sync() {
    let (_dir, pool) = fresh_pool("zil");
    pool.create_objset("os").unwrap();
    let os = pool.open_objset("os").unwrap();
    assert_eq!(os.replayed_records(), 0);
    let obj = new_object_with(&os, &[0u8; 4096], 4096);
    warm_up_log(&os, obj);
    let big = noise(300_000, 3); // larger than a WR_COPIED record
    let mut tx = os.tx();
    tx.hold_write(obj, 0, 8)
        .hold_write(obj, 8192, big.len() as u64);
    let mut tx = tx.assign().unwrap();
    tx.write_logged(obj, 0, b"logged!!").unwrap();
    tx.write_logged(obj, 8192, &big).unwrap();
    // The usual hold checks apply.
    assert_eq!(tx.write_logged(obj, 4096, b"x").unwrap_err().errno(), 22);
    let txg = tx.txg();
    tx.commit();
    os.commit_log().unwrap();
    assert!(
        pool.last_synced_txg() < txg,
        "commit_log did not sync the txg"
    );
    assert_eq!(os.read_vec(obj, 0, 8).unwrap(), b"logged!!");
    drop(os);
    let ro = pool.open_objset_readonly("os").unwrap();
    assert_eq!(ro.commit_log().unwrap_err().errno(), 30);
}

/// The first `commit_log` of an objset creates its log chain, which waits
/// for a txg sync (`zil_create`); later ones do not.
fn warm_up_log(os: &zfs_dmu::Objset, obj: u64) {
    let mut tx = os.tx();
    tx.hold_write(obj, 0, 1);
    let mut tx = tx.assign().unwrap();
    tx.write_logged(obj, 0, &[0]).unwrap();
    tx.commit();
    os.commit_log().unwrap();
}

/// Runs in a child process (see `logged_writes_survive_a_crash`).
#[test]
#[ignore]
fn zil_crash_child() {
    let Ok(dir) = std::env::var("ZFS_DMU_ZIL_CHILD") else {
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    let vdev = Pool::create_file_vdev(dir.join("vdev0"), VDEV_SIZE).unwrap();
    let pool = Pool::create("zilcrash", &[vdev]).unwrap();
    pool.create_objset("os").unwrap();
    let os = pool.open_objset("os").unwrap();
    let obj = new_object_with(&os, &[0u8; 5 * 4096], 4096);
    warm_up_log(&os, obj);
    let mut tx = os.tx();
    tx.hold_write(obj, 0, 5 * 4096);
    let mut tx = tx.assign().unwrap();
    tx.write_logged(obj, 0, b"durable").unwrap();
    tx.write_logged(obj, 4096, &noise(8000, 4)).unwrap();
    tx.write(obj, 16384, b"not logged").unwrap();
    tx.commit();
    os.commit_log().unwrap();
    std::process::abort();
}

#[test]
fn logged_writes_survive_a_crash() {
    let dir = tempfile::tempdir().unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "zil_crash_child", "--nocapture"])
        .env("ZFS_DMU_ZIL_CHILD", dir.path())
        .stderr(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(!status.success(), "the child aborts");

    let pool = Pool::import("zilcrash", &[dir.path()]).unwrap();
    let os = pool.open_objset("os").unwrap();
    assert!(os.replayed_records() >= 2, "{}", os.replayed_records());
    let obj = 2; // the first object after the root ZAP
    assert_eq!(os.read_vec(obj, 0, 7).unwrap(), b"durable");
    assert_eq!(os.read_vec(obj, 4096, 8000).unwrap(), noise(8000, 4));
    assert_eq!(os.read_vec(obj, 16384, 10).unwrap(), vec![0; 10]);
    drop(os);
    // Replay happens once: the log is empty afterwards.
    let os = pool.open_objset("os").unwrap();
    assert_eq!(os.replayed_records(), 0);
    drop(os);
    pool.destroy().unwrap();
}

#[test]
fn list_rollback_and_rename() {
    let (_dir, pool) = fresh_pool("rollback");
    pool.create_objset("a").unwrap();
    pool.create_objset("b").unwrap();
    assert_eq!(pool.datasets().unwrap(), ["", "a", "b"]);
    assert!(pool.snapshots("a").unwrap().is_empty());

    // Nothing to roll back to yet.
    let err = pool.rollback("a").unwrap_err();
    assert_eq!(err.errno(), 3, "{err}");

    let obj = {
        let os = pool.open_objset("a").unwrap();
        new_object_with(&os, b"version 1", 4096)
    };
    // Snapshot in the open txg: rollback has to wait for it to sync (EAGAIN).
    pool.snapshot("a", "v1").unwrap();
    {
        let os = pool.open_objset("a").unwrap();
        overwrite(&os, obj, 0, b"version 2");
    }
    pool.sync();
    pool.snapshot("a", "v2").unwrap();
    {
        let os = pool.open_objset("a").unwrap();
        overwrite(&os, obj, 0, b"version 3");
        // Busy while open.
        assert_eq!(pool.rollback("a").unwrap_err().errno(), 16);
        assert_eq!(pool.rename("a", "c").unwrap_err().errno(), 16);
    }

    let snaps = pool.snapshots("a").unwrap();
    let names: Vec<_> = snaps.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["v1", "v2"]);
    assert!(snaps[0].info.creation_txg < snaps[1].info.creation_txg);

    assert_eq!(pool.rollback("a").unwrap(), "v2");
    let read = |pool: &Pool, ds: &str| {
        let os = pool.open_objset_readonly(ds).unwrap();
        os.read_vec(obj, 0, 9).unwrap()
    };
    assert_eq!(read(&pool, "a"), b"version 2");
    // Only the latest snapshot is a target: drop v2 to go back to v1.
    pool.destroy_snapshot("a", "v2").unwrap();
    assert_eq!(pool.rollback("a").unwrap(), "v1");
    assert_eq!(read(&pool, "a"), b"version 1");

    // Renames: snapshots follow their dataset.
    pool.rename("a", "c").unwrap();
    assert_eq!(pool.datasets().unwrap(), ["", "b", "c"]);
    pool.rename_snapshot("c", "v1", "first").unwrap();
    assert_eq!(read(&pool, "c@first"), b"version 1");
    assert!(pool.rename("c", "b").unwrap_err().is_already_exists());
    assert!(pool.rename("", "x").is_err());
    assert!(pool.rename("c", "x@y").is_err());
    assert!(pool.rename_snapshot("c", "first", "bad/name").is_err());
    assert!(pool.rename("missing", "y").unwrap_err().is_not_found());
}

#[test]
fn encrypted_objsets_need_their_key() {
    let dir = tempfile::tempdir().unwrap();
    let vdev = Pool::create_file_vdev(dir.path().join("vdev0"), VDEV_SIZE).unwrap();
    let name = "crypt-test";
    let pool = Pool::create(name, std::slice::from_ref(&vdev)).unwrap();
    let key = [7u8; zfs_dmu::WRAPPING_KEY_LEN];
    pool.create_encrypted_objset("secret", zfs_dmu::Encryption::Aes256Gcm, &key)
        .unwrap();
    pool.create_objset("plain").unwrap();
    // Uncompressed, so plaintext would be visible as-is on disk.
    pool.set_property("secret", "compression", "off").unwrap();
    pool.set_property("plain", "compression", "off").unwrap();
    assert_eq!(
        pool.property("secret", "encryption").unwrap(),
        "aes-256-gcm"
    );
    assert_eq!(pool.property("plain", "encryption").unwrap(), "off");

    {
        let os = pool.open_objset("secret").unwrap();
        assert!(os.is_encrypted());
        assert!(!pool.open_objset("plain").unwrap().is_encrypted());
        // Types that would be stored in plaintext are refused.
        let mut tx = os.tx();
        tx.hold_new_object().hold_new_zap().hold_new_zap();
        let mut tx = tx.assign().unwrap();
        assert!(tx.create_object(ObjectType::UINT8_DATA).is_err());
        assert!(tx.create_zap(ObjectType::ZAP_DATA).is_err());
        assert!(ObjectType::PLAIN_FILE_CONTENTS.is_encrypted());
        assert!(!ObjectType::ZAP_METADATA.is_encrypted());
        tx.create_zap(ObjectType::ZAP_ENC_DATA).unwrap();
    }

    let marker = b"MARKER-0123456789-the-plaintext-";
    let data: Vec<u8> = marker.iter().copied().cycle().take(64 * 1024).collect();
    let mut objs = Vec::new();
    for ds in ["secret", "plain"] {
        let os = pool.open_objset(ds).unwrap();
        objs.push(new_object_with(&os, &data, 128 * 1024));
    }
    pool.export().unwrap();

    // On disk: the plaintext is there for "plain", never for "secret".
    let raw = std::fs::read(&vdev).unwrap();
    let hits = raw.windows(marker.len()).filter(|w| *w == marker).count();
    assert_eq!(
        hits,
        64 * 1024 / marker.len(),
        "only the plain copy is readable"
    );

    let pool = Pool::import(name, &[dir.path()]).unwrap();
    // Keys are not persistent: after an import the objset is locked.
    let err = pool.open_objset("secret").unwrap_err();
    assert_eq!(err.errno(), 13, "{err}");
    assert_eq!(pool.load_key("secret", &[8u8; 32]).unwrap_err().errno(), 13);
    pool.load_key("secret", &key).unwrap();
    assert!(pool
        .load_key("secret", &key)
        .unwrap_err()
        .is_already_exists());
    {
        let os = pool.open_objset("secret").unwrap();
        assert_eq!(os.read_vec(objs[0], 0, data.len()).unwrap(), data);
        assert_eq!(pool.unload_key("secret").unwrap_err().errno(), 16);
    }
    pool.unload_key("secret").unwrap();
    assert_eq!(pool.open_objset("secret").unwrap_err().errno(), 13);
    // Plain objsets have no key.
    assert!(pool.load_key("plain", &key).is_err());
    pool.destroy().unwrap();
}

#[test]
fn new_zaps_need_their_own_reservation() {
    let (_dir, pool) = fresh_pool("newzap");
    pool.create_objset("os").unwrap();
    let os = pool.open_objset("os").unwrap();
    // A bonus hold on a new object does not cover zap_create (libzpool
    // used to abort with "dirtying dbuf ... but not tx_held").
    let mut tx = os.tx();
    tx.hold_new_object();
    let mut tx = tx.assign().unwrap();
    assert_eq!(tx.create_zap(ObjectType::ZAP_DATA).unwrap_err().errno(), 22);
    tx.create_object(ObjectType::UINT8_DATA).unwrap();
    tx.commit();
    // And a ZAP reservation is not an object reservation.
    let mut tx = os.tx();
    tx.hold_new_zap();
    let mut tx = tx.assign().unwrap();
    assert!(tx.create_object(ObjectType::UINT8_DATA).is_err());
    tx.create_zap(ObjectType::ZAP_DATA).unwrap();
    tx.commit();
}

#[test]
fn sending_an_encrypted_dataset_decrypts_it() {
    let (dir, src) = fresh_pool("encsend-src");
    let (_dir2, dst) = fresh_pool("encsend-dst");
    let key = [3u8; zfs_dmu::WRAPPING_KEY_LEN];
    src.create_encrypted_objset("vault", zfs_dmu::Encryption::Aes128Gcm, &key)
        .unwrap();
    src.set_property("vault", "compression", "off").unwrap();
    let marker = b"SEND-MARKER-0123456789abcdefghij";
    let data: Vec<u8> = marker.iter().copied().cycle().take(32 * 1024).collect();
    let obj = {
        let os = src.open_objset("vault").unwrap();
        new_object_with(&os, &data, 128 * 1024)
    };
    src.snapshot("vault", "s1").unwrap();

    // A regular stream carries plaintext, so it needs the key...
    let stream = dir.path().join("s1.zstream");
    src.send(
        "vault@s1",
        None,
        &mut std::fs::File::create(&stream).unwrap(),
    )
    .unwrap();
    let bytes = std::fs::read(&stream).unwrap();
    assert!(bytes.windows(marker.len()).any(|w| w == marker));
    src.unload_key("vault").unwrap();
    assert!(src.send("vault@s1", None, &mut Vec::new()).is_err());

    // ...and is received as an unencrypted dataset.
    dst.receive("copy@s1", &stream).unwrap();
    assert_eq!(dst.property("copy", "encryption").unwrap(), "off");
    let copy = dst.open_objset_readonly("copy").unwrap();
    assert_eq!(copy.read_vec(obj, 0, data.len()).unwrap(), data);
}

/// Random holds followed by random operations, many of them invalid
/// (missing holds, wrong object kinds, freed or reserved objects, absurd
/// offsets and sizes). Errors are expected; what must never happen is a
/// libzpool VERIFY/ASSERT, which would abort the whole test process, or a
/// hang. `FUZZ_LOG=1` prints every hold and operation, to find the culprit
/// of a failing `ZFS_DMU_TEST_SEED`.
#[test]
fn random_api_misuse_never_aborts() {
    let seed = seed();
    eprintln!("random_api_misuse_never_aborts: ZFS_DMU_TEST_SEED={seed}");
    let mut rng = Rng(seed ^ 0x5851f42d4c957f2d);
    let (_dir, pool) = fresh_pool("misuse");
    pool.create_objset("os").unwrap();
    let os = pool.open_objset("os").unwrap();
    let sa = os.sa_setup(&sa_defs()).unwrap();
    let master = os.zap_lookup_u64(ROOT_ZAP, zfs_dmu::SA_MASTER_KEY).unwrap();
    let layouts = os.zap_lookup_u64(master, "LAYOUTS").unwrap();
    let mut known: Vec<u64> = vec![ROOT_ZAP, master, layouts];
    let sa_value =
        |rng: &mut Rng| vec![5u8; [0, 1, 7, 8, 16, 300, 5000, 70_000][rng.below(8) as usize]];
    let types = [
        ObjectType::UINT8_DATA,
        ObjectType::UINT64_METADATA,
        ObjectType::ZAP_DATA,
        ObjectType::ZAP_METADATA,
        ObjectType::PLAIN_FILE_CONTENTS,
        ObjectType::DIRECTORY_CONTENTS,
        ObjectType::NONE,
        ObjectType(0xff),
    ];
    let pick_obj = |rng: &mut Rng, known: &[u64]| match rng.below(16) {
        0 => 0,
        1 => rng.below(64),
        2 => u64::MAX - rng.below(4),
        3 => 1 << 48,
        _ => known[rng.below(known.len() as u64) as usize],
    };
    let pick_off = |rng: &mut Rng| match rng.below(16) {
        0 => u64::MAX - rng.below(1 << 20),
        1 => 1 << 60,
        2 | 3 => rng.below(32) * 131072,
        _ => rng.below(1 << 22),
    };
    let pick_len = |rng: &mut Rng| match rng.below(16) {
        0 => 0,
        1 => u64::MAX,
        2 => 1 << 40,
        _ => rng.below(300_000) + 1,
    };
    let pick_name = |rng: &mut Rng| match rng.below(16) {
        0 => String::new(),
        1 => "x".repeat(300),
        _ => format!("k{}", rng.below(20)),
    };

    let (mut failed_assigns, mut ops, mut oks) = (0, 0, 0);
    for _ in 0..2000 {
        // Most holds and operations target the same object and range, so
        // that a good share of operations is actually covered by a hold.
        let focus = (
            pick_obj(&mut rng, &known),
            pick_off(&mut rng),
            pick_len(&mut rng),
        );
        let mut b = os.tx();
        for _ in 0..rng.below(4) + 1 {
            let (o, off, len) = if rng.below(3) > 0 {
                focus
            } else {
                (
                    pick_obj(&mut rng, &known),
                    pick_off(&mut rng),
                    pick_len(&mut rng),
                )
            };
            let kind = rng.below(11);
            if std::env::var_os("FUZZ_LOG").is_some() {
                let info = os.object_info(o).ok().map(|i| {
                    (
                        i.data_block_size,
                        i.indirection,
                        i.max_offset,
                        i.object_type,
                    )
                });
                eprintln!("hold {kind} on {o} off {off} len {len} {info:?}");
            }
            match kind {
                0 => {
                    b.hold_write(o, off, len);
                }
                1 => {
                    b.hold_free(o, off, len);
                }
                2 => {
                    b.hold_bonus(o);
                }
                3 => {
                    let n = pick_name(&mut rng);
                    b.hold_zap(
                        o,
                        rng.below(2) == 0,
                        (rng.below(2) == 0).then_some(n.as_str()),
                    );
                }
                4 => {
                    b.hold_new_object();
                }
                5 => {
                    b.hold_new_zap();
                }
                6 => {
                    b.hold_new_object_write(off, len);
                }
                7 => {
                    b.hold_sa(o);
                }
                8 => {
                    b.hold_new_sa_object();
                }
                9 => {
                    b.hold_clone(o, off, len);
                }
                _ => {
                    b.mark_netfree();
                }
            }
        }
        if std::env::var_os("FUZZ_LOG").is_some() {
            eprintln!(
                "assign: allocated {} of {}",
                pool.allocated_bytes(),
                pool.capacity_bytes()
            );
        }
        let Ok(mut tx) = b.assign() else {
            failed_assigns += 1;
            continue;
        };
        for _ in 0..rng.below(5) + 1 {
            let (o, off, len) = if rng.below(3) > 0 {
                focus
            } else {
                (
                    pick_obj(&mut rng, &known),
                    pick_off(&mut rng),
                    pick_len(&mut rng),
                )
            };
            let flen = len;
            let len = len.min(200_000) as usize;
            if std::env::var_os("FUZZ_LOG").is_some() {
                let info = os.object_info(o).ok().map(|i| {
                    (
                        i.data_block_size,
                        i.indirection,
                        i.max_offset,
                        i.object_type,
                    )
                });
                eprintln!("op on {o} off {off} len {flen} info {info:?}");
            }
            let r = match rng.below(20) {
                0 => tx
                    .create_object_with(
                        types[rng.below(types.len() as u64) as usize],
                        [512, 4096, 131072, 3000, 0][rng.below(5) as usize],
                        [0u16, 64, 320, 1000][rng.below(4) as usize],
                    )
                    .map(|n| known.push(n)),
                1 => tx
                    .create_zap(types[rng.below(types.len() as u64) as usize])
                    .map(|n| known.push(n)),
                2 => tx.write(o, off, &vec![0xab; len]),
                3 => tx.write_logged(o, off, &vec![0xcd; len.min(70_000)]),
                4 => tx.write_bonus(o, &vec![1; [0usize, 8, 320, 4000][rng.below(4) as usize]]),
                5 => tx.free_range(o, off, flen),
                6 => tx.free_object(o),
                7 => tx.modify_block(o, off, |_, b| b.fill(7)),
                8 => tx.zap_add_u64(o, &pick_name(&mut rng), 1),
                9 => tx.zap_update_u64s(o, &pick_name(&mut rng), &vec![2; len % 2000]),
                10 => tx.zap_update_bytes(o, &pick_name(&mut rng), &vec![3; len % 9000]),
                11 => tx.zap_remove(o, &pick_name(&mut rng)),
                12 => {
                    let src = pick_obj(&mut rng, &known);
                    let src_off = if rng.below(2) == 0 {
                        off
                    } else {
                        pick_off(&mut rng)
                    };
                    tx.clone_range(&os, src, src_off, o, off, flen)
                }
                13 => {
                    let attrs: Vec<(zfs_dmu::SaAttr, Vec<u8>)> = (0..rng.below(4))
                        .map(|_| (sa[rng.below(4) as usize], sa_value(&mut rng)))
                        .collect();
                    let refs: Vec<(zfs_dmu::SaAttr, &[u8])> =
                        attrs.iter().map(|(a, v)| (*a, v.as_slice())).collect();
                    tx.create_sa_object(
                        types[rng.below(types.len() as u64) as usize],
                        [512, 4096, 3000][rng.below(3) as usize],
                        &refs,
                    )
                    .map(|n| known.push(n))
                }
                14 => tx.sa_update(o, sa[rng.below(4) as usize], &sa_value(&mut rng)),
                15 => tx.sa_remove(o, sa[rng.below(4) as usize]),
                16 => tx.set_block_size(
                    o,
                    [512, 4096, 131072, 1 << 20, 3000, 0, 32 << 20][rng.below(7) as usize],
                    [0, 9, 12, 14, 17, 18][rng.below(6) as usize],
                ),
                17 => tx.set_checksum(o, zfs_dmu::Checksum(rng.below(18) as u8)),
                18 => tx.set_compression(o, zfs_dmu::Compression(rng.below(20) as u8)),
                _ => tx.zap_update_u64(o, &pick_name(&mut rng), 4),
            };
            ops += 1;
            oks += r.is_ok() as u32;
        }
        match rng.below(10) {
            0 => {
                tx.commit_sync();
            }
            _ => {
                tx.commit();
            }
        }
        // Reads with absurd arguments must fail cleanly too.
        let o = pick_obj(&mut rng, &known);
        let _ = os.read_vec(
            o,
            pick_off(&mut rng),
            (pick_len(&mut rng) % 100_000) as usize,
        );
        let _ = os.object_info(o);
        let _ = os.read_bonus(o);
        let _ = os.zap_lookup_u64(o, &pick_name(&mut rng));
        let _ = os.with_block(o, pick_off(&mut rng), |_, b| b.len());
        let _ = os.sa_attrs(o);
        let _ = os.next_data(o, pick_off(&mut rng));
        if rng.below(20) == 0 {
            os.sync();
        }
    }
    let _ = os.commit_log();
    eprintln!("{failed_assigns} refused assigns, {oks}/{ops} operations succeeded");
}

/// Like `random_api_misuse_never_aborts`, but every operation comes with
/// exactly the holds it needs, so nearly all of them reach libzpool: writes
/// at extreme offsets (deep, sparse block trees), unaligned frees across
/// levels, bonus buffers of every size, long ZAP keys, object reuse.
/// Written data is read back.
#[test]
fn random_valid_operations_never_abort() {
    let seed = seed();
    eprintln!("random_valid_operations_never_abort: ZFS_DMU_TEST_SEED={seed}");
    let mut rng = Rng(seed ^ 0x2545f4914f6cdd1d);
    let (_dir, pool) = fresh_pool("validops");
    pool.create_objset("os").unwrap();
    let os = pool.open_objset("os").unwrap();
    let mut objs: Vec<u64> = Vec::new();
    let mut zaps: Vec<u64> = vec![ROOT_ZAP];
    let log = std::env::var_os("FUZZ_LOG").is_some();
    let (mut ops, mut oks) = (0u32, 0u32);
    let offset = |rng: &mut Rng| match rng.below(8) {
        0 => (1u64 << rng.below(63)) - rng.below(4096).min(1),
        1 => rng.below(1 << 40),
        _ => rng.below(1 << 24),
    };
    for _ in 0..1500 {
        let kind = if objs.is_empty() { 0 } else { rng.below(9) };
        let obj = objs
            .get(rng.below(objs.len().max(1) as u64) as usize)
            .copied();
        let zap = zaps[rng.below(zaps.len() as u64) as usize];
        if log {
            eprintln!("kind {kind} obj {obj:?} zap {zap}");
        }
        let mut b = os.tx();
        let r: zfs_dmu::Result<()> = match kind {
            0 => {
                let bs = 1u32 << (9 + rng.below(9));
                let bonus = rng.below(321) as u16;
                b.hold_new_object();
                b.assign().and_then(|mut tx| {
                    let o = tx.create_object_with(ObjectType::UINT8_DATA, bs, bonus)?;
                    objs.push(o);
                    tx.commit();
                    Ok(())
                })
            }
            1 | 2 => {
                let o = obj.unwrap();
                let off = offset(&mut rng);
                let len = rng.below(200_000) + 1;
                let off = off.min(u64::MAX - len);
                b.hold_write(o, off, len);
                let data: Vec<u8> = (0..len).map(|i| (i as u8) ^ 0x5a).collect();
                b.assign().and_then(|mut tx| {
                    if log {
                        eprintln!("  write {o} at {off} len {len}");
                    }
                    tx.write(o, off, &data)?;
                    tx.commit();
                    let back = os.read_vec(o, off, len as usize)?;
                    assert!(back == data, "seed {seed}: read back differs");
                    Ok(())
                })
            }
            3 => {
                let o = obj.unwrap();
                let off = offset(&mut rng);
                let len = match rng.below(3) {
                    0 => OBJECT_END,
                    1 => rng.below(1 << 30) + 1,
                    _ => rng.below(300_000) + 1,
                };
                let len = if len == OBJECT_END {
                    len
                } else {
                    len.min(u64::MAX - off)
                };
                if rng.below(3) == 0 {
                    drop(b);
                    os.free_long_range(o, off, len)
                } else {
                    b.hold_free(o, off, len);
                    b.assign().and_then(|mut tx| {
                        if log {
                            eprintln!("  free {o} at {off} len {len}");
                        }
                        tx.free_range(o, off, len)?;
                        tx.commit();
                        Ok(())
                    })
                }
            }
            4 => {
                let o = obj.unwrap();
                drop(b);
                // Sparse objects with blocks at extreme offsets cannot be
                // freed in one transaction: destroy_object chunks the work.
                let r = if rng.below(2) == 0 {
                    os.destroy_object(o)
                } else {
                    let mut b = os.tx();
                    b.hold_free(o, 0, OBJECT_END);
                    b.assign().and_then(|mut tx| {
                        tx.free_object(o)?;
                        tx.commit();
                        Ok(())
                    })
                };
                if r.is_ok() {
                    objs.retain(|&x| x != o);
                }
                r
            }
            5 => {
                let o = obj.unwrap();
                b.hold_bonus(o);
                let n = rng.below(321) as usize;
                b.assign().and_then(|mut tx| {
                    tx.write_bonus(o, &vec![9; n])?;
                    tx.commit();
                    Ok(())
                })
            }
            6 => {
                let key = if rng.below(4) == 0 {
                    "k".repeat(rng.below(255) as usize + 1)
                } else {
                    format!("key{}", rng.below(3000))
                };
                b.hold_zap(zap, true, Some(&key));
                let v = rng.next();
                let blob = vec![7u8; rng.below(9000) as usize];
                b.assign().and_then(|mut tx| {
                    if rng.below(2) == 0 {
                        tx.zap_update_u64(zap, &key, v)?;
                    } else {
                        tx.zap_update_bytes(zap, &key, &blob)?;
                    }
                    tx.commit();
                    Ok(())
                })
            }
            7 => {
                let key = format!("key{}", rng.below(3000));
                b.hold_zap(zap, false, Some(&key));
                b.assign().map(|mut tx| {
                    let _ = tx.zap_remove(zap, &key);
                    tx.commit();
                })
            }
            _ => {
                b.hold_new_zap();
                b.assign().and_then(|mut tx| {
                    zaps.push(tx.create_zap(ObjectType::ZAP_DATA)?);
                    tx.commit();
                    Ok(())
                })
            }
        };
        ops += 1;
        oks += r.is_ok() as u32;
        if log {
            if let Err(e) = &r {
                eprintln!("  -> {e}");
            }
        }
        if rng.below(50) == 0 {
            os.sync();
        }
    }
    eprintln!("{oks}/{ops} operations succeeded");
}

#[test]
fn long_frees_and_destroy_object() {
    let (_dir, pool) = fresh_pool("longfree");
    pool.create_objset("os").unwrap();
    let os = pool.open_objset("os").unwrap();
    // 512-byte blocks and data at 1 EiB: a deep, almost empty block tree.
    let obj = {
        let mut tx = os.tx();
        tx.hold_new_object();
        let mut tx = tx.assign().unwrap();
        let o = tx
            .create_object_with(ObjectType::UINT8_DATA, 512, 0)
            .unwrap();
        tx.commit();
        o
    };
    for off in [0u64, 1 << 30, 1 << 60] {
        overwrite(&os, obj, off, b"far away");
    }
    assert!(os.object_info(obj).unwrap().indirection >= 6);
    // The long variants chunk the work into transactions of their own.
    os.free_long_range(obj, 1, 1 << 40).unwrap();
    assert_eq!(os.read_vec(obj, 0, 8).unwrap(), b"f\0\0\0\0\0\0\0");
    assert_eq!(os.read_vec(obj, 1 << 60, 8).unwrap(), b"far away");
    os.destroy_object(obj).unwrap();
    assert!(!os.exists(obj).unwrap());
    // Guards: reserved numbers, ZAP ranges.
    assert!(os.destroy_object(0).is_err());
    assert!(os.free_long_range(ROOT_ZAP, 0, 10).is_err());
}

fn sa_defs() -> Vec<zfs_dmu::SaAttrDef> {
    use zfs_dmu::{SaAttrDef, SaByteswap};
    vec![
        SaAttrDef::fixed("mode", 8, SaByteswap::U64),
        SaAttrDef::fixed("times", 16, SaByteswap::U64),
        SaAttrDef::variable("name", SaByteswap::U8),
        SaAttrDef::variable("xattr", SaByteswap::U8),
    ]
}

#[test]
fn system_attributes() {
    let (dir, pool) = fresh_pool("sa");
    let name = pool.name().to_owned();
    pool.create_objset("os").unwrap();
    let os = pool.open_objset("os").unwrap();

    // Nothing works before sa_setup.
    {
        let mut b = os.tx();
        b.hold_new_sa_object();
        assert_eq!(b.assign().unwrap_err().errno(), 22);
    }
    assert!(os.sa_setup(&[]).is_err());
    let a = os.sa_setup(&sa_defs()).unwrap();
    let (mode, times, fname, xattr) = (a[0], a[1], a[2], a[3]);
    assert_eq!(os.sa_attr("name").unwrap(), fname);
    assert_eq!(os.sa_attr("nope").unwrap_err().errno(), 2);
    // Same list again: fine. Another list: refused.
    os.sa_setup(&sa_defs()).unwrap();
    assert_eq!(os.sa_setup(&sa_defs()[..2]).unwrap_err().errno(), 22);
    let master = os.zap_lookup_u64(ROOT_ZAP, zfs_dmu::SA_MASTER_KEY).unwrap();
    assert_eq!(
        os.object_info(master).unwrap().object_type,
        ObjectType::SA_MASTER_NODE
    );

    let mut b = os.tx();
    b.hold_new_sa_object()
        .hold_new_sa_object()
        .hold_zap(ROOT_ZAP, true, Some("file"));
    let mut tx = b.assign().unwrap();
    // Validation happens before anything is allocated.
    assert!(tx
        .create_sa_object(ObjectType::PLAIN_FILE_CONTENTS, 4096, &[])
        .is_err());
    assert!(tx
        .create_sa_object(ObjectType::PLAIN_FILE_CONTENTS, 4096, &[(mode, &[0u8; 4])])
        .is_err());
    assert!(tx
        .create_sa_object(
            ObjectType::PLAIN_FILE_CONTENTS,
            4096,
            &[(mode, &[0u8; 8]), (mode, &[0u8; 8])]
        )
        .is_err());
    let file = tx
        .create_sa_object(
            ObjectType::PLAIN_FILE_CONTENTS,
            4096,
            &[(mode, &0o100644u64.to_le_bytes()), (fname, b"hello.txt")],
        )
        .unwrap();
    // The new object can be changed in the same transaction.
    tx.sa_update(file, times, &[1u8; 16]).unwrap();
    tx.zap_add_u64(ROOT_ZAP, "file", file).unwrap();
    // Only two reservations... one is left, then none.
    tx.create_sa_object(ObjectType::PLAIN_FILE_CONTENTS, 4096, &[(mode, &[0; 8])])
        .unwrap();
    assert!(tx
        .create_sa_object(ObjectType::PLAIN_FILE_CONTENTS, 4096, &[(mode, &[0; 8])])
        .is_err());
    tx.commit_sync();

    let info = os.object_info(file).unwrap();
    assert_eq!(info.bonus_type, ObjectType::SA);
    assert_eq!(os.sa_lookup(file, fname).unwrap(), b"hello.txt");
    assert_eq!(os.sa_lookup(file, times).unwrap(), [1u8; 16]);
    assert_eq!(os.sa_lookup(file, xattr).unwrap_err().errno(), 2);
    assert_eq!(os.sa_attrs(file).unwrap().len(), 3);

    // Undeclared changes are refused.
    {
        let mut tx = os.tx().assign().unwrap();
        assert_eq!(tx.sa_update(file, mode, &[0; 8]).unwrap_err().errno(), 22);
        assert_eq!(tx.sa_remove(file, fname).unwrap_err().errno(), 22);
    }

    // Grow past the bonus buffer into a spill block, then shrink back.
    let big = noise(20_000, 7);
    let mut b = os.tx();
    b.hold_sa(file);
    let mut tx = b.assign().unwrap();
    tx.sa_update(file, xattr, &big).unwrap();
    assert_eq!(tx.sa_update(file, mode, &[0; 7]).unwrap_err().errno(), 22);
    assert_eq!(
        tx.sa_update(file, xattr, &vec![0; zfs_dmu::SA_MAX_ATTR_LEN + 1])
            .unwrap_err()
            .errno(),
        22
    );
    tx.commit_sync();
    assert_eq!(os.sa_lookup(file, xattr).unwrap(), big);
    assert_eq!(os.sa_lookup(file, fname).unwrap(), b"hello.txt");

    let mut b = os.tx();
    b.hold_sa(file);
    let mut tx = b.assign().unwrap();
    tx.sa_update(file, fname, b"renamed.txt").unwrap();
    tx.sa_remove(file, xattr).unwrap();
    assert_eq!(tx.sa_remove(file, xattr).unwrap_err().errno(), 2);
    tx.sa_remove(file, times).unwrap();
    tx.sa_remove(file, fname).unwrap();
    // The last attribute stays.
    assert_eq!(tx.sa_remove(file, mode).unwrap_err().errno(), 22);
    tx.commit_sync();
    assert_eq!(os.sa_attrs(file).unwrap().len(), 1);

    // libzpool's SA bookkeeping cannot be reached by the raw calls.
    {
        let mut b = os.tx();
        b.hold_bonus(file).hold_zap(ROOT_ZAP, true, None);
        let mut tx = b.assign().unwrap();
        assert_eq!(tx.write_bonus(file, b"oops").unwrap_err().errno(), 22);
        assert_eq!(
            tx.zap_update_u64(ROOT_ZAP, zfs_dmu::SA_MASTER_KEY, 1)
                .unwrap_err()
                .errno(),
            22
        );
        assert_eq!(
            tx.zap_remove(ROOT_ZAP, zfs_dmu::SA_MASTER_KEY)
                .unwrap_err()
                .errno(),
            22
        );
    }
    {
        let mut b = os.tx();
        b.hold_zap(master, true, None);
        assert_eq!(b.assign().unwrap_err().errno(), 22);
        let mut b = os.tx();
        b.hold_free(master, 0, OBJECT_END);
        assert_eq!(b.assign().unwrap_err().errno(), 22);
        assert_eq!(os.destroy_object(master).unwrap_err().errno(), 22);
        let mut b = os.tx();
        b.hold_new_zap();
        let mut tx = b.assign().unwrap();
        assert!(tx.create_zap(ObjectType::SA_ATTR_LAYOUTS).is_err());
    }
    // SA calls on a non-SA object fail cleanly.
    {
        let plain = new_object_with(&os, b"data", 512);
        assert_eq!(os.sa_lookup(plain, mode).unwrap_err().errno(), 22);
        let mut b = os.tx();
        b.hold_sa(plain);
        assert_eq!(b.assign().unwrap_err().errno(), 22);
    }
    // Close to the limit fits (in a spill block); past it is refused.
    {
        let mut b = os.tx();
        b.hold_new_sa_object().hold_new_sa_object();
        let mut tx = b.assign().unwrap();
        let v = noise(60_000, 3);
        let w = vec![0u8; 62_000];
        assert!(tx
            .create_sa_object(
                ObjectType::PLAIN_FILE_CONTENTS,
                4096,
                &[(fname, &w), (xattr, &w)]
            )
            .is_err());
        let full = tx
            .create_sa_object(
                ObjectType::PLAIN_FILE_CONTENTS,
                4096,
                &[(fname, &v), (xattr, &v)],
            )
            .unwrap();
        tx.commit_sync();
        assert_eq!(os.sa_lookup(full, xattr).unwrap(), v);
        let mut b = os.tx();
        b.hold_sa(full);
        let mut tx = b.assign().unwrap();
        assert_eq!(
            tx.sa_update(full, xattr, &[0; 63_000]).unwrap_err().errno(),
            22
        );
        tx.sa_update(full, mode, &[9; 8]).unwrap();
    }
    drop(os);
    pool.export().unwrap();

    // The registry is on disk now; the attributes survive an import.
    let pool = Pool::import(&name, &[dir.path()]).unwrap();
    let os = pool.open_objset("os").unwrap();
    let a = os.sa_setup(&sa_defs()).unwrap();
    assert_eq!(os.sa_lookup(file, a[0]).unwrap(), 0o100644u64.to_le_bytes());
    drop(os);
    pool.destroy().unwrap();
}

#[test]
fn system_attributes_against_model() {
    use std::collections::BTreeMap;
    let (_dir, pool) = fresh_pool("sa-model");
    pool.create_objset("os").unwrap();
    let os = pool.open_objset("os").unwrap();
    let attrs = os.sa_setup(&sa_defs()).unwrap();
    let mut rng = Rng(seed());
    let mut model: BTreeMap<u64, BTreeMap<usize, Vec<u8>>> = BTreeMap::new();
    let value = |rng: &mut Rng, i: usize| -> Vec<u8> {
        let len = match i {
            0 => 8,
            1 => 16,
            _ => [0, 1, 7, 100, 300, 1000, 5000][rng.below(7) as usize],
        };
        noise(len, rng.next())
    };
    for _ in 0..400 {
        let objs: Vec<u64> = model.keys().copied().collect();
        if objs.is_empty() || rng.below(5) == 0 {
            let i = rng.below(4) as usize;
            let v = value(&mut rng, i);
            let mut b = os.tx();
            b.hold_new_sa_object();
            let mut tx = b.assign().unwrap();
            let obj = tx
                .create_sa_object(ObjectType::UINT8_DATA, 4096, &[(attrs[i], &v)])
                .unwrap();
            tx.commit();
            model.insert(obj, BTreeMap::from([(i, v)]));
            continue;
        }
        let obj = objs[rng.below(objs.len() as u64) as usize];
        let i = rng.below(4) as usize;
        let mut b = os.tx();
        b.hold_sa(obj);
        let mut tx = b.assign().unwrap();
        let m = model.get_mut(&obj).unwrap();
        if rng.below(3) == 0 {
            let r = tx.sa_remove(obj, attrs[i]);
            match (m.contains_key(&i), m.len()) {
                (false, _) => assert_eq!(r.unwrap_err().errno(), 2),
                (true, 1) => assert_eq!(r.unwrap_err().errno(), 22),
                (true, _) => {
                    r.unwrap();
                    m.remove(&i);
                }
            }
        } else {
            let v = value(&mut rng, i);
            tx.sa_update(obj, attrs[i], &v).unwrap();
            m.insert(i, v);
        }
        tx.commit();
        if rng.below(20) == 0 {
            os.sync();
        }
    }
    os.sync();
    for (obj, m) in &model {
        let got: BTreeMap<usize, Vec<u8>> = os
            .sa_attrs(*obj)
            .unwrap()
            .into_iter()
            .map(|(a, v)| (a.index(), v))
            .collect();
        assert_eq!(&got, m, "object {obj}");
    }
}

#[test]
fn system_attributes_in_snapshots_and_encrypted_objsets() {
    let (_dir, pool) = fresh_pool("sa-snap");
    let key = [3u8; zfs_dmu::WRAPPING_KEY_LEN];
    pool.create_objset("plain").unwrap();
    pool.create_encrypted_objset("vault", zfs_dmu::Encryption::Aes256Gcm, &key)
        .unwrap();
    assert!(ObjectType::SA.is_encrypted());
    for (name, ty) in [
        ("plain", ObjectType::UINT8_DATA),
        ("vault", ObjectType::UINT8_ENC_DATA),
    ] {
        let os = pool.open_objset(name).unwrap();
        let a = os.sa_setup(&sa_defs()).unwrap();
        let mut b = os.tx();
        b.hold_new_sa_object().hold_zap(ROOT_ZAP, true, Some("obj"));
        let mut tx = b.assign().unwrap();
        if os.is_encrypted() {
            // The data type still has to be an encrypting one.
            assert!(tx
                .create_sa_object(ObjectType::UINT8_DATA, 4096, &[(a[2], b"x")])
                .is_err());
        }
        let big = noise(3000, 1);
        let obj = tx
            .create_sa_object(ty, 4096, &[(a[2], b"before"), (a[3], &big)])
            .unwrap();
        tx.zap_add_u64(ROOT_ZAP, "obj", obj).unwrap();
        tx.commit_sync();
        drop(os);
        pool.snapshot(name, "s").unwrap();

        let os = pool.open_objset(name).unwrap();
        let a = os.sa_setup(&sa_defs()).unwrap();
        let mut b = os.tx();
        b.hold_sa(obj);
        let mut tx = b.assign().unwrap();
        tx.sa_update(obj, a[2], b"after").unwrap();
        tx.commit_sync();
        assert_eq!(os.sa_lookup(obj, a[2]).unwrap(), b"after");

        // A snapshot is a read-only objset: lookups work, holds do not.
        let snap = pool.open_objset_readonly(&format!("{name}@s")).unwrap();
        let sa = snap.sa_setup(&sa_defs()).unwrap();
        assert_eq!(snap.sa_lookup(obj, sa[2]).unwrap(), b"before");
        assert_eq!(snap.sa_lookup(obj, sa[3]).unwrap(), big);
        let mut b = snap.tx();
        b.hold_sa(obj);
        assert!(b.assign().is_err());
    }
}

#[test]
fn attach_offline_replace_detach_add() {
    let dir = tempfile::tempdir().unwrap();
    let vdev = |n: &str, size| Pool::create_file_vdev(dir.path().join(n), size).unwrap();
    let a = vdev("a", VDEV_SIZE);
    let pool = Pool::create("vdevs-test", std::slice::from_ref(&a)).unwrap();
    pool.create_objset("os").unwrap();
    let os = pool.open_objset("os").unwrap();
    let data = noise(8 << 20, 11);
    let obj = new_object_with(&os, &data, 131072);
    os.sync();

    // Single vdev: nothing to fall back on.
    assert_eq!(pool.offline(&a, false).unwrap_err().errno(), 16);
    assert_eq!(pool.detach(&a).unwrap_err().errno(), 95 /* ENOTSUP */);
    assert_eq!(
        pool.attach(dir.path().join("nope"), &a)
            .unwrap_err()
            .errno(),
        2
    );
    // Too small to mirror `a`.
    let small = vdev("small", VDEV_SIZE / 2);
    assert!(pool.attach(&a, &small).is_err());

    // Attach: a becomes a mirror, b gets a full resilver.
    let b = vdev("b", VDEV_SIZE);
    pool.attach(&a, &b).unwrap();
    // `a` is in use: attaching it again is refused.
    assert!(pool.attach(&b, &a).is_err());
    let st = pool.wait_scan();
    assert_eq!(st.function, "resilver");
    assert_eq!(st.state, "finished");
    assert!(st.examined >= 8 << 20, "a full resilver: {st:?}");
    let tree = pool.vdev_tree().unwrap();
    assert_eq!(tree.children[0].kind, "mirror");
    assert_eq!(tree.leaves().len(), 2);

    // Offline b, write, online b: only the missed txgs are resilvered.
    pool.offline(&b, true).unwrap();
    assert_eq!(pool.vdev_tree().unwrap().children[0].state, "DEGRADED");
    // The last online side cannot go.
    assert_eq!(pool.offline(&a, false).unwrap_err().errno(), 16);
    let more = noise(1 << 20, 12);
    let obj2 = new_object_with(&os, &more, 131072);
    os.sync();
    assert_eq!(pool.online(&b).unwrap(), "ONLINE");
    let st = pool.wait_scan();
    assert_eq!(st.function, "resilver");
    // A full resilver would examine the 9 MiB of data and more; the missed
    // txgs hold the 1 MiB object plus the metadata rewritten with it.
    assert!(st.examined < (5 << 20), "only the new txgs: {st:?}");

    // Replace a by c: c is resilvered, then a is detached automatically.
    let c = vdev("c", VDEV_SIZE);
    pool.replace(&a, &c).unwrap();
    pool.wait_scan();
    let mut paths = Vec::new();
    for _ in 0..500 {
        pool.sync();
        paths = pool
            .vdev_tree()
            .unwrap()
            .leaves()
            .iter()
            .filter_map(|v| v.path.clone())
            .collect::<Vec<_>>();
        if paths.len() == 2 {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(paths.len(), 2, "{paths:?}");
    assert!(!paths.iter().any(|p| p.ends_with("/a")));

    // Detach b: back to a single vdev, c.
    pool.detach(&b).unwrap();
    assert_eq!(pool.vdev_tree().unwrap().leaves().len(), 1);

    // Add a second top-level vdev.
    let d = vdev("d", VDEV_SIZE);
    pool.add_vdevs(&[&d], zfs_dmu::Layout::Stripe).unwrap();
    assert_eq!(pool.vdev_tree().unwrap().children.len(), 2);
    let obj3 = new_object_with(&os, &data, 131072);
    os.sync();

    for (o, d) in [(obj, &data), (obj2, &more), (obj3, &data)] {
        assert_eq!(&os.read_vec(o, 0, d.len()).unwrap(), d);
    }
    drop(os);
    pool.export().unwrap();
    // The new layout is in the labels.
    let pool = Pool::import("vdevs-test", &[dir.path()]).unwrap();
    assert_eq!(pool.vdev_tree().unwrap().leaves().len(), 2);
    pool.destroy().unwrap();
}

#[test]
fn split_a_mirror_into_a_new_pool() {
    let dir = tempfile::tempdir().unwrap();
    let vdev = |n: &str| Pool::create_file_vdev(dir.path().join(n), VDEV_SIZE).unwrap();
    let (a, b, c, d) = (vdev("a"), vdev("b"), vdev("c"), vdev("d"));
    let pool = Pool::create_with_layout("split-src", &[&a, &b], zfs_dmu::Layout::Mirror).unwrap();
    pool.add_vdevs(&[&c, &d], zfs_dmu::Layout::Mirror).unwrap();
    pool.create_objset("os").unwrap();
    let data = noise(2 << 20, 21);
    let obj = {
        let os = pool.open_objset("os").unwrap();
        new_object_with(&os, &data, 131072)
    };
    // Name clash and bad names are refused.
    assert_eq!(pool.split("split-src").unwrap_err().errno(), 17);
    assert!(pool.split("bad/name").is_err());

    let copy = pool.split("split-copy").unwrap();
    assert_ne!(copy.guid(), pool.guid());
    let leaf_names = |p: &Pool| {
        let mut v: Vec<String> = p
            .vdev_tree()
            .unwrap()
            .leaves()
            .iter()
            .map(|l| {
                l.path
                    .clone()
                    .unwrap()
                    .rsplit('/')
                    .next()
                    .unwrap()
                    .to_owned()
            })
            .collect();
        v.sort();
        v
    };
    assert_eq!(leaf_names(&pool), ["a", "c"]);
    assert_eq!(leaf_names(&copy), ["b", "d"]);
    // No mirror left: a second split is refused.
    assert_eq!(pool.split("split-again").unwrap_err().errno(), 22);

    // Same data, independent from now on.
    {
        let os = pool.open_objset("os").unwrap();
        overwrite(&os, obj, 0, b"changed in the source");
        let os2 = copy.open_objset("os").unwrap();
        assert_eq!(os2.read_vec(obj, 0, data.len()).unwrap(), data);
    }
    copy.export().unwrap();
    let copy = Pool::import("split-copy", &[dir.path()]).unwrap();
    assert_eq!(
        copy.open_objset("os")
            .unwrap()
            .read_vec(obj, 0, 16)
            .unwrap(),
        data[..16]
    );
    copy.destroy().unwrap();
    pool.destroy().unwrap();
}

#[test]
fn checkpoint_and_rewind() {
    let dir = tempfile::tempdir().unwrap();
    let a = Pool::create_file_vdev(dir.path().join("a"), VDEV_SIZE).unwrap();
    let pool = Pool::create("ckpt-test", std::slice::from_ref(&a)).unwrap();
    pool.create_objset("keep").unwrap();
    pool.create_objset("doomed").unwrap();
    let data = noise(1 << 20, 31);
    let obj = new_object_with(&pool.open_objset("keep").unwrap(), &data, 131072);
    pool.sync();

    assert_eq!(pool.checkpoint_status().state, "none");
    // Discard path first.
    pool.checkpoint().unwrap();
    assert_eq!(pool.checkpoint().unwrap_err().errno(), 1024);
    pool.discard_checkpoint().unwrap();
    pool.wait_checkpoint_discarded();
    assert_eq!(pool.checkpoint_status().state, "none");

    pool.checkpoint().unwrap();
    assert_eq!(pool.checkpoint_status().state, "exists");
    // Attaching (and detaching, splitting) is refused while it exists.
    let b = Pool::create_file_vdev(dir.path().join("b"), VDEV_SIZE).unwrap();
    assert_eq!(pool.attach(&a, &b).unwrap_err().errno(), 1024);
    {
        let os = pool.open_objset("keep").unwrap();
        overwrite(&os, obj, 0, &[0u8; 1 << 20]);
    }
    pool.destroy_objset("doomed").unwrap();
    pool.sync();
    // The overwritten blocks are held by the checkpoint.
    assert!(pool.checkpoint_status().space > 0);
    pool.export().unwrap();

    let pool = Pool::import_rewind_to_checkpoint("ckpt-test", &[dir.path()]).unwrap();
    assert_eq!(pool.checkpoint_status().state, "none");
    pool.open_objset("doomed").unwrap();
    assert_eq!(
        pool.open_objset("keep")
            .unwrap()
            .read_vec(obj, 0, data.len())
            .unwrap(),
        data
    );
    pool.destroy().unwrap();
}

/// Clone `len` bytes in one transaction (the hold, then `clone_range`).
fn clone(
    dst: &zfs_dmu::Objset,
    src: &zfs_dmu::Objset,
    src_obj: u64,
    src_off: u64,
    dst_obj: u64,
    dst_off: u64,
    len: u64,
) -> zfs_dmu::Result<()> {
    let mut b = dst.tx();
    b.hold_clone(dst_obj, dst_off, len);
    let mut tx = b.assign()?;
    tx.clone_range(src, src_obj, src_off, dst_obj, dst_off, len)
}

#[test]
fn block_cloning() {
    const BS: u32 = 128 << 10;
    let (_dir, pool) = fresh_pool("bclone");
    pool.create_objset("a").unwrap();
    pool.create_objset("b").unwrap();
    let a = pool.open_objset("a").unwrap();
    let data = noise(4 << 20, 77);
    let src = new_object_with(&a, &data, BS);
    let dst = new_object_with(&a, &[0u8; 1], BS);
    pool.sync();
    let before = pool.allocated_bytes();
    assert_eq!(pool.clone_stats().used, 0);

    // Whole-object clone within the objset: same bytes, no new data.
    clone(&a, &a, src, 0, dst, 0, data.len() as u64).unwrap();
    pool.sync();
    assert_eq!(a.read_vec(dst, 0, data.len()).unwrap(), data);
    let stats = pool.clone_stats();
    assert_eq!(stats.used, data.len() as u64);
    assert_eq!(stats.saved, data.len() as u64);
    assert_eq!(stats.ratio_percent, 200);
    assert!(
        pool.allocated_bytes() < before + (1 << 20),
        "cloning copied data"
    );

    // Overwriting part of the clone leaves the source alone.
    overwrite(&a, dst, 0, &[1u8; BS as usize]);
    assert_eq!(a.read_vec(src, 0, data.len()).unwrap(), data);
    assert_eq!(a.read_vec(dst, 0, 4).unwrap(), [1u8; 4]);

    // Across objsets, and into a range past the end, and from a snapshot.
    pool.snapshot("a", "s1").unwrap();
    let b = pool.open_objset("b").unwrap();
    let bdst = new_object_with(&b, &[0u8; 1], BS);
    let snap = pool.open_objset_readonly("a@s1").unwrap();
    clone(
        &b,
        &snap,
        src,
        u64::from(BS),
        bdst,
        8 * u64::from(BS),
        u64::from(BS),
    )
    .unwrap();
    pool.sync();
    let back = b.read_vec(bdst, 8 * u64::from(BS), BS as usize).unwrap();
    assert_eq!(back, &data[BS as usize..2 * BS as usize]);
    drop(snap);

    // Freeing the source keeps the clone's blocks alive.
    {
        let mut t = a.tx();
        t.hold_free(src, 0, zfs_dmu::OBJECT_END);
        let mut t = t.assign().unwrap();
        t.free_object(src).unwrap();
        t.commit_sync();
    }
    pool.sync();
    assert_eq!(
        a.read_vec(dst, u64::from(BS), data.len() - BS as usize)
            .unwrap(),
        &data[BS as usize..]
    );

    // Refusals, all before libzpool sees the call.
    let fresh = new_object_with(&a, &noise(1 << 20, 5), BS);
    // Written in a txg that has not synced: EAGAIN.
    {
        let mut t = a.tx();
        t.hold_write(fresh, 0, 4096);
        let mut t = t.assign().unwrap();
        t.write(fresh, 0, &[9u8; 4096]).unwrap();
        t.commit();
    }
    let e = clone(&a, &a, fresh, 0, dst, 0, u64::from(BS)).unwrap_err();
    assert_eq!(e.errno(), 11, "{e}");
    pool.sync();
    clone(&a, &a, fresh, 0, dst, 0, u64::from(BS)).unwrap();
    // Misaligned, overlapping, undeclared, mismatched block sizes.
    assert_eq!(
        clone(&a, &a, fresh, 4096, dst, 0, u64::from(BS))
            .unwrap_err()
            .errno(),
        22
    );
    assert_eq!(
        clone(&a, &a, fresh, 0, fresh, 0, u64::from(BS))
            .unwrap_err()
            .errno(),
        22
    );
    {
        let mut t = a.tx();
        t.hold_clone(dst, 0, u64::from(BS));
        let mut t = t.assign().unwrap();
        let e = t.clone_range(&a, fresh, 0, dst, u64::from(BS), u64::from(BS));
        assert_eq!(e.unwrap_err().errno(), 22);
    }
    let small = new_object_with(&a, &[0u8; 1], 4096);
    assert_eq!(
        clone(&a, &a, fresh, 0, small, 0, u64::from(BS))
            .unwrap_err()
            .errno(),
        18
    );
    // Another live transaction may modify the source: EBUSY.
    {
        let mut other = a.tx();
        other.hold_write(fresh, 0, 1);
        assert_eq!(
            clone(&a, &a, fresh, 0, dst, 0, u64::from(BS))
                .unwrap_err()
                .errno(),
            16
        );
    }
    clone(&a, &a, fresh, 0, dst, 0, u64::from(BS)).unwrap();
    // A ZAP cannot be a source; a ZAP cannot be a destination.
    assert_eq!(
        clone(&a, &a, zfs_dmu::ROOT_ZAP, 0, dst, 0, u64::from(BS))
            .unwrap_err()
            .errno(),
        22
    );
    assert_eq!(
        clone(&a, &a, fresh, 0, zfs_dmu::ROOT_ZAP, 0, 512)
            .unwrap_err()
            .errno(),
        22
    );
}

#[test]
fn block_cloning_and_encryption() {
    let dir = tempfile::tempdir().unwrap();
    let vdev = Pool::create_file_vdev(dir.path().join("vdev0"), VDEV_SIZE).unwrap();
    let pool = Pool::create("bclone-crypt", std::slice::from_ref(&vdev)).unwrap();
    let key = [3u8; zfs_dmu::WRAPPING_KEY_LEN];
    pool.create_encrypted_objset("vault", zfs_dmu::Encryption::Aes256Gcm, &key)
        .unwrap();
    pool.create_objset("plain").unwrap();
    let vault = pool.open_objset("vault").unwrap();
    let plain = pool.open_objset("plain").unwrap();
    let data = noise(1 << 20, 9);
    let src = new_object_with(&vault, &data, 131072);
    let dst = new_object_with(&vault, &[0u8; 1], 131072);
    let pdst = new_object_with(&plain, &[0u8; 1], 131072);
    pool.sync();
    // Within the encrypted objset: fine.
    clone(&vault, &vault, src, 0, dst, 0, 1 << 20).unwrap();
    pool.sync();
    assert_eq!(vault.read_vec(dst, 0, 1 << 20).unwrap(), data);
    // Out of it: EXDEV.
    assert_eq!(
        clone(&plain, &vault, src, 0, pdst, 0, 1 << 20)
            .unwrap_err()
            .errno(),
        18
    );
    drop((vault, plain));
    pool.destroy().unwrap();
}

/// Random writes, frees and block clones between three objects, checked
/// against an in-memory model, across syncs and reimports. Clones of
/// blocks dirtied in the open txg exercise `EAGAIN`; writes over freshly
/// cloned blocks exercise the BRT's pending-entry removal.
#[test]
fn block_cloning_against_model() {
    const SPAN: u64 = 2 << 20;
    const BS: u64 = 4096;
    let seed = seed();
    eprintln!("block_cloning_against_model: ZFS_DMU_TEST_SEED={seed}");
    let mut rng = Rng(seed ^ 0xb10c);
    let (dir, pool) = fresh_pool("bclone-model");
    let name = pool.name().to_owned();
    pool.create_objset("os").unwrap();
    let mut pool = Some(pool);
    let objs: Vec<u64> = {
        let os = pool.as_ref().unwrap().open_objset("os").unwrap();
        (0..3)
            .map(|_| new_object_with(&os, &[0u8; 1], BS as u32))
            .collect()
    };
    let mut model = vec![vec![0u8; SPAN as usize]; objs.len()];
    let (mut clones, mut retried) = (0, 0);

    for round in 0..6 {
        let p = pool.as_ref().unwrap();
        let os = p.open_objset("os").unwrap();
        for _ in 0..80 {
            let i = rng.below(3) as usize;
            let obj = objs[i];
            match rng.below(10) {
                0..=2 => {
                    let off = rng.below(SPAN);
                    let len = rng.below((SPAN - off).min(100_000)) + 1;
                    let byte = rng.next() as u8;
                    let data: Vec<u8> = (0..len).map(|k| byte.wrapping_add(k as u8)).collect();
                    let mut tx = os.tx();
                    tx.hold_write(obj, off, len);
                    let mut tx = tx.assign().unwrap();
                    tx.write(obj, off, &data).unwrap();
                    tx.commit();
                    model[i][off as usize..(off + len) as usize].copy_from_slice(&data);
                }
                3 => {
                    let off = rng.below(SPAN);
                    let len = rng.below((SPAN - off).min(100_000)) + 1;
                    let mut tx = os.tx();
                    tx.hold_free(obj, off, len);
                    let mut tx = tx.assign().unwrap();
                    tx.free_range(obj, off, len).unwrap();
                    tx.commit();
                    model[i][off as usize..(off + len) as usize].fill(0);
                }
                4..=7 => {
                    let j = rng.below(3) as usize;
                    let blocks = SPAN / BS;
                    let n = rng.below(blocks.min(64)) + 1;
                    let so = rng.below(blocks - n + 1) * BS;
                    let d = rng.below(blocks - n + 1) * BS;
                    let len = n * BS;
                    if i == j && so < d + len && d < so + len {
                        continue;
                    }
                    let mut r = clone(&os, &os, objs[j], so, obj, d, len);
                    if matches!(&r, Err(e) if e.errno() == 11) {
                        retried += 1;
                        os.sync();
                        r = clone(&os, &os, objs[j], so, obj, d, len);
                    }
                    r.unwrap_or_else(|e| panic!("seed {seed}: clone failed: {e}"));
                    clones += 1;
                    let src = model[j][so as usize..(so + len) as usize].to_vec();
                    model[i][d as usize..(d + len) as usize].copy_from_slice(&src);
                }
                8 => os.sync(),
                _ => {
                    let off = rng.below(SPAN);
                    let len = rng.below((SPAN - off).min(300_000)) + 1;
                    let got = os.read_vec(obj, off, len as usize).unwrap();
                    assert!(
                        got == model[i][off as usize..(off + len) as usize],
                        "seed {seed}: mismatch in object {obj} at {off}+{len}"
                    );
                }
            }
        }
        for (i, &obj) in objs.iter().enumerate() {
            assert!(
                os.read_vec(obj, 0, SPAN as usize).unwrap() == model[i],
                "seed {seed}: object {obj} differs after round {round}"
            );
        }
        drop(os);
        if round % 2 == 1 {
            pool.take().unwrap().export().unwrap();
            pool = Some(Pool::import(&name, &[dir.path()]).unwrap());
        }
    }
    eprintln!("{clones} clones ({retried} after an EAGAIN)");
    let p = pool.take().unwrap();
    {
        let os = p.open_objset("os").unwrap();
        for (i, &obj) in objs.iter().enumerate() {
            assert!(os.read_vec(obj, 0, SPAN as usize).unwrap() == model[i]);
        }
        // Free everything: every BRT entry must go back to zero.
        for &obj in &objs {
            let mut tx = os.tx();
            tx.hold_free(obj, 0, zfs_dmu::OBJECT_END);
            let mut tx = tx.assign().unwrap();
            tx.free_object(obj).unwrap();
            tx.commit();
        }
    }
    p.sync();
    p.sync();
    assert_eq!(p.clone_stats().used, 0, "seed {seed}: BRT entries leaked");
}

/// Level-0 block pointers of `obj`, as of the last synced txg.
fn data_bps(os: &zfs_dmu::Objset, obj: u64) -> Vec<zfs_dmu::BlockPointer> {
    let mut out = Vec::new();
    os.traverse(0, |bp| {
        if bp.bookmark.object == obj && bp.bookmark.level == 0 && !bp.hole {
            out.push(bp.clone());
        }
        zfs_dmu::Visit::Continue
    })
    .unwrap();
    out
}

#[test]
fn per_object_block_size_checksum_and_compression() {
    use zfs_dmu::{Checksum, Compression};
    let (_dir, pool) = fresh_pool("objprops");
    pool.create_objset("os").unwrap();
    let os = pool.open_objset("os").unwrap();

    // Grow a single 512-byte block to 128 KiB, like a growing small file.
    let small = new_object_with(&os, b"tiny", 512);
    {
        let mut b = os.tx();
        b.hold_write(small, 0, 1);
        let mut tx = b.assign().unwrap();
        tx.set_block_size(small, 131072, 0).unwrap();
        tx.commit_sync();
    }
    assert_eq!(os.object_info(small).unwrap().data_block_size, 131072);
    assert_eq!(os.read_vec(small, 0, 4).unwrap(), b"tiny");
    // Now two blocks: the size is fixed for good.
    overwrite(&os, small, 200_000, b"x");
    let set = |obj: u64, bs: u32, ibs: u8| {
        let mut b = os.tx();
        b.hold_write(obj, 0, 1);
        let mut tx = b.assign()?;
        tx.set_block_size(obj, bs, ibs)
    };
    assert_eq!(set(small, 4096, 0).unwrap_err().errno(), 95);
    // Indirect block size, while there are no indirect blocks.
    let fresh = new_object_with(&os, b"", 4096);
    set(fresh, 4096, 12).unwrap();
    pool.sync();
    assert_eq!(os.object_info(fresh).unwrap().metadata_block_size, 4096);
    // Refusals before libzpool sees them.
    for (bs, ibs) in [(3000, 0), (64 << 20, 0), (4096, 9), (4096, 18)] {
        assert_eq!(set(fresh, bs, ibs).unwrap_err().errno(), 22, "{bs} {ibs}");
    }
    assert_eq!(set(ROOT_ZAP, 4096, 0).unwrap_err().errno(), 22);
    {
        let mut b = os.tx();
        b.hold_write(fresh, 4096, 1);
        let mut tx = b.assign().unwrap();
        assert_eq!(tx.set_block_size(fresh, 8192, 0).unwrap_err().errno(), 22);
        assert_eq!(
            tx.set_checksum(small, Checksum::SHA256)
                .unwrap_err()
                .errno(),
            22
        );
    }

    // Checksum and compression, recorded in every block pointer written
    // afterwards.
    let text: Vec<u8> = b"all work and no play makes jack a dull boy. "
        .iter()
        .cycle()
        .take(1 << 20)
        .copied()
        .collect();
    let obj = new_object_with(&os, b"", 131072);
    {
        let mut b = os.tx();
        b.hold_bonus(obj);
        let mut tx = b.assign().unwrap();
        tx.set_checksum(obj, Checksum::SHA256).unwrap();
        tx.set_compression(obj, Compression::from_name("gzip-9").unwrap())
            .unwrap();
        for bad in ["sha512", "blake3", "label", "zilog"] {
            let c = Checksum::from_name(bad).unwrap();
            assert_eq!(tx.set_checksum(obj, c).unwrap_err().errno(), 22, "{bad}");
        }
        for bad in ["lz4", "zstd", "empty"] {
            let c = Compression::from_name(bad).unwrap();
            assert_eq!(tx.set_compression(obj, c).unwrap_err().errno(), 22, "{bad}");
        }
        assert_eq!(
            tx.set_compression(obj, Compression(200))
                .unwrap_err()
                .errno(),
            22
        );
    }
    overwrite(&os, obj, 0, &text);
    pool.sync();
    let bps = data_bps(&os, obj);
    assert_eq!(bps.len(), 8);
    for bp in &bps {
        assert_eq!(bp.checksum.name(), "sha256");
        assert_eq!(bp.compression.name(), "gzip-9");
        assert!(bp.psize < bp.lsize);
    }
    assert_eq!(os.read_vec(obj, 0, text.len()).unwrap(), text);
    // Back to the objset's defaults (fletcher4, lz4) for new writes.
    {
        let mut b = os.tx();
        b.hold_write(obj, 0, 131072);
        let mut tx = b.assign().unwrap();
        tx.set_checksum(obj, Checksum::INHERIT).unwrap();
        tx.set_compression(obj, Compression::INHERIT).unwrap();
        tx.write(obj, 0, &text[..131072]).unwrap();
        tx.commit_sync();
    }
    let bps = data_bps(&os, obj);
    assert_eq!(bps[0].checksum.name(), "fletcher4");
    assert_eq!(bps[0].compression.name(), "lz4");
    assert_eq!(bps[1].checksum.name(), "sha256");
    assert_eq!(Checksum::from_name("nope"), None);
}

#[test]
fn raidz_survives_lost_disks_and_expands() {
    use std::os::unix::fs::FileExt;
    let dir = tempfile::tempdir().unwrap();
    let disks: Vec<_> = (0..4)
        .map(|i| Pool::create_file_vdev(dir.path().join(format!("d{i}")), VDEV_SIZE).unwrap())
        .collect();
    assert_eq!(
        Pool::create_with_layout("rz-bad", &disks[..2], zfs_dmu::Layout::Raidz { parity: 2 })
            .unwrap_err()
            .errno(),
        22
    );
    assert_eq!(
        Pool::create_with_layout("rz-bad", &disks, zfs_dmu::Layout::Raidz { parity: 4 })
            .unwrap_err()
            .errno(),
        22
    );
    let pool =
        Pool::create_with_layout("rz-test", &disks, zfs_dmu::Layout::Raidz { parity: 2 }).unwrap();
    let tree = pool.vdev_tree().unwrap();
    assert_eq!(tree.children.len(), 1);
    assert_eq!(tree.children[0].kind, "raidz");
    assert_eq!(tree.children[0].children.len(), 4);
    pool.create_objset("os").unwrap();
    pool.set_property("os", "compression", "off").unwrap();
    let data = noise(8 << 20, 4);
    let obj = new_object_with(&pool.open_objset("os").unwrap(), &data, 131072);
    pool.export().unwrap();

    // Wipe two whole disks (between the front and back labels).
    for d in &disks[..2] {
        let f = std::fs::OpenOptions::new().write(true).open(d).unwrap();
        let junk = vec![0x5a; 1 << 20];
        let mut off = 4 << 20;
        while off + (1 << 20) <= VDEV_SIZE - (1 << 20) {
            f.write_at(&junk, off).unwrap();
            off += 1 << 20;
        }
    }
    let pool = Pool::import("rz-test", &[dir.path()]).unwrap();
    assert_eq!(
        pool.open_objset("os")
            .unwrap()
            .read_vec(obj, 0, data.len())
            .unwrap(),
        data
    );
    pool.scrub().unwrap();
    let scan = pool.wait_scan();
    assert_eq!(scan.errors, 0);
    assert!(pool
        .vdev_tree()
        .unwrap()
        .walk()
        .iter()
        .any(|v| v.checksum_errors > 0));

    // Expansion: a fifth disk.
    assert!(pool.raidz_expansion().is_none());
    let e = Pool::create_file_vdev(dir.path().join("d4"), VDEV_SIZE).unwrap();
    let before = pool.capacity_bytes();
    assert_eq!(pool.expand_raidz(&e, &disks[0]).unwrap_err().errno(), 22);
    pool.expand_raidz(&disks[1], &e).unwrap();
    let st = pool.wait_raidz_expansion().unwrap();
    assert_eq!(st.state, "finished");
    assert!(st.reflowed > 0);
    assert_eq!(pool.vdev_tree().unwrap().children[0].children.len(), 5);
    pool.sync();
    assert!(pool.capacity_bytes() > before);
    assert_eq!(
        pool.open_objset("os")
            .unwrap()
            .read_vec(obj, 0, data.len())
            .unwrap(),
        data
    );
    pool.destroy().unwrap();
}

#[test]
fn allocation_classes() {
    use zfs_dmu::{Layout, VdevClass};
    let dir = tempfile::tempdir().unwrap();
    let mk = |n: &str| Pool::create_file_vdev(dir.path().join(n), VDEV_SIZE).unwrap();
    let pool = Pool::create("classes-test", &[mk("data")]).unwrap();
    pool.add_class_vdevs(&[mk("s0"), mk("s1")], Layout::Mirror, VdevClass::Special)
        .unwrap();
    pool.add_class_vdevs(&[mk("log")], Layout::Stripe, VdevClass::Log)
        .unwrap();
    assert_eq!(
        pool.add_class_vdevs(
            &[mk("l1"), mk("l2")],
            Layout::Raidz { parity: 1 },
            VdevClass::Log
        )
        .unwrap_err()
        .errno(),
        22
    );
    let tree = pool.vdev_tree().unwrap();
    let classes: Vec<_> = tree.children.iter().map(|c| c.class.as_deref()).collect();
    assert_eq!(classes, [None, Some("special"), Some("log")]);

    pool.create_objset("os").unwrap();
    pool.set_property("os", "special_small_blocks", "16K")
        .unwrap();
    assert_eq!(
        pool.property("os", "special_small_blocks").unwrap(),
        "16384"
    );
    assert_eq!(
        pool.set_property("os", "special_small_blocks", "3000")
            .unwrap_err()
            .errno(),
        22
    );
    pool.set_property("os", "compression", "off").unwrap();
    let os = pool.open_objset("os").unwrap();
    pool.sync();
    let base = pool.class_allocated();
    // Large blocks go to the normal class, small ones to the special one.
    new_object_with(&os, &noise(8 << 20, 1), 131072);
    pool.sync();
    let big = pool.class_allocated();
    assert!(big.normal - base.normal >= 8 << 20);
    // Saturating: old metadata is freed in the background, so a class that
    // gets nothing new can shrink.
    assert!(big.special.saturating_sub(base.special) < 1 << 20);
    new_object_with(&os, &noise(4 << 20, 2), 4096);
    pool.sync();
    let small = pool.class_allocated();
    assert!(small.special - big.special >= 3 << 20);
    assert!(small.normal.saturating_sub(big.normal) < 1 << 20);

    // Logged writes land on the log vdev. The first commit creates the
    // log chain, which waits for a txg (and so skips the log): warm up.
    let obj = new_object_with(&os, &[0u8; 1], 131072);
    let logged = |seed| {
        let mut b = os.tx();
        b.hold_write(obj, 0, 1 << 20);
        let mut tx = b.assign().unwrap();
        tx.write_logged(obj, 0, &noise(1 << 20, seed)).unwrap();
        tx.commit();
        os.commit_log().unwrap();
    };
    logged(3);
    let log_written = |p: &Pool| p.vdev_tree().unwrap().children[2].bytes_written;
    let before = log_written(&pool);
    logged(4);
    assert!(log_written(&pool) - before >= 1 << 20);
    drop(os);
    pool.destroy().unwrap();
}

#[test]
fn draid_distributed_spare_rebuild() {
    use zfs_dmu::Layout;
    let dir = tempfile::tempdir().unwrap();
    let disks: Vec<_> = (0..7)
        .map(|i| Pool::create_file_vdev(dir.path().join(format!("d{i}")), VDEV_SIZE).unwrap())
        .collect();
    let bad = Layout::Draid {
        parity: 2,
        data: 4,
        spares: 2,
    };
    assert_eq!(
        Pool::create_with_layout("dr-bad", &disks[..7], bad)
            .unwrap_err()
            .errno(),
        22
    );
    assert_eq!(
        Pool::create_with_layout(
            "dr-bad",
            &disks,
            Layout::Draid {
                parity: 0,
                data: 4,
                spares: 1
            }
        )
        .unwrap_err()
        .errno(),
        22
    );
    let pool = Pool::create_with_layout(
        "dr-test",
        &disks,
        Layout::Draid {
            parity: 2,
            data: 3,
            spares: 1,
        },
    )
    .unwrap();
    let tree = pool.vdev_tree().unwrap();
    assert_eq!(tree.children[0].kind, "draid");
    pool.create_objset("os").unwrap();
    let data = noise(16 << 20, 8);
    let obj = new_object_with(&pool.open_objset("os").unwrap(), &data, 131072);
    pool.sync();
    assert!(pool.rebuild_status().is_none());

    pool.offline(&disks[3], false).unwrap();
    assert_eq!(
        pool.replace_with_distributed_spare(&disks[3], 1)
            .unwrap_err()
            .errno(),
        22
    );
    pool.replace_with_distributed_spare(&disks[3], 0).unwrap();
    let st = pool.wait_rebuild().unwrap();
    assert_eq!(st.state, "complete");
    assert!(st.scanned >= 16 << 20);
    pool.wait_scan();
    assert_eq!(
        pool.open_objset("os")
            .unwrap()
            .read_vec(obj, 0, data.len())
            .unwrap(),
        data
    );
    pool.destroy().unwrap();
}

#[test]
fn trim_and_initialize() {
    use std::os::unix::fs::MetadataExt;
    use zfs_dmu::{Layout, LeafCommand};
    let dir = tempfile::tempdir().unwrap();
    let mk = |n: &str| Pool::create_file_vdev(dir.path().join(n), VDEV_SIZE).unwrap();
    let pool = Pool::create_with_layout("trim-test", &[mk("a"), mk("b")], Layout::Mirror).unwrap();
    let du = || std::fs::metadata(dir.path().join("a")).unwrap().blocks() * 512;
    pool.create_objset("os").unwrap();
    pool.set_property("os", "compression", "off").unwrap();
    let os = pool.open_objset("os").unwrap();

    // Nothing runs yet: canceling or suspending finds nothing.
    assert_eq!(pool.trim(LeafCommand::Cancel, 0).unwrap_err().errno(), 3);
    assert_eq!(
        pool.initialize(LeafCommand::Suspend).unwrap_err().errno(),
        3
    );

    let data: Vec<u8> = (0..32u32 << 20)
        .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8)
        .collect();
    let mut b = os.tx();
    b.hold_new_object()
        .hold_new_object_write(0, data.len() as u64);
    let mut tx = b.assign().unwrap();
    let obj = tx
        .create_object_with(ObjectType::UINT8_DATA, 131072, 0)
        .unwrap();
    tx.write(obj, 0, &data).unwrap();
    tx.commit_sync();
    let mut b = os.tx();
    b.hold_new_object().hold_new_object_write(0, 1 << 20);
    let mut tx = b.assign().unwrap();
    let keep = tx
        .create_object_with(ObjectType::UINT8_DATA, 131072, 0)
        .unwrap();
    tx.write(keep, 0, &data[5 << 20..6 << 20]).unwrap();
    tx.commit_sync();
    let written = du();
    assert!(written >= 32 << 20, "{written}");
    os.destroy_object(obj).unwrap();
    for _ in 0..4 {
        pool.sync();
    }
    assert!(du() >= 32 << 20, "freeing does not punch holes");

    pool.trim(LeafCommand::Start, 0).unwrap();
    let leaves = pool.wait_trim().unwrap();
    assert_eq!(leaves.len(), 2);
    for (_, p) in &leaves {
        assert_eq!(p.state, "complete");
        assert!(p.bytes_done >= 32 << 20, "{p:?}");
    }
    let trimmed = du();
    // A new pass may start right after one finished, even though the old
    // thread may still be exiting (libzpool says EBUSY until it has).
    for _ in 0..10 {
        pool.trim(LeafCommand::Start, 0).unwrap();
        pool.wait_trim().unwrap();
    }
    assert!(trimmed + (24 << 20) < written, "{trimmed} vs {written}");

    pool.initialize(LeafCommand::Start).unwrap();
    for (_, p) in pool.wait_initialize().unwrap() {
        assert_eq!(p.state, "complete");
        assert!(
            p.bytes_done > 0 && p.bytes_done <= p.bytes_estimate,
            "{p:?}"
        );
    }
    assert!(
        du() > trimmed + (32 << 20),
        "initialization fills free space"
    );
    // Live data survives both passes, on both sides of the mirror.
    pool.scrub().unwrap();
    let scan = pool.wait_scan();
    assert_eq!((scan.errors, scan.repaired), (0, 0));
    let mut back = vec![0u8; 1 << 20];
    os.read(keep, 0, &mut back).unwrap();
    assert_eq!(back, &data[5 << 20..6 << 20]);

    // An offline leaf cannot be trimmed; the other one still is.
    pool.offline(dir.path().join("b"), true).unwrap();
    let e = pool.trim(LeafCommand::Start, 0).unwrap_err();
    assert_eq!(e.errno(), 30, "{e}");
    pool.wait_trim().unwrap();
    drop(os);
    pool.destroy().unwrap();
}

#[test]
fn device_removal() {
    use zfs_dmu::Layout;
    let dir = tempfile::tempdir().unwrap();
    let mk = |n: &str| Pool::create_file_vdev(dir.path().join(n), VDEV_SIZE).unwrap();
    let pool = Pool::create("removal-test", &[mk("a"), mk("b")]).unwrap();
    assert!(pool.removal_status().is_none());
    assert_eq!(
        pool.cancel_removal().unwrap_err().errno(),
        55 /* ENOTACTIVE */
    );
    pool.create_objset("os").unwrap();
    let os = pool.open_objset("os").unwrap();
    let data: Vec<u8> = (0..24u32 << 20)
        .map(|i| (i.wrapping_mul(2654435761) >> 11) as u8)
        .collect();
    let mut b = os.tx();
    b.hold_new_object()
        .hold_new_object_write(0, data.len() as u64);
    let mut tx = b.assign().unwrap();
    let obj = tx
        .create_object_with(ObjectType::UINT8_DATA, 131072, 0)
        .unwrap();
    tx.write(obj, 0, &data).unwrap();
    tx.commit_sync();

    pool.remove_vdev(dir.path().join("b")).unwrap();
    let st = pool.wait_removal().unwrap();
    assert_eq!(st.state, "finished");
    assert_eq!(st.vdev, 1);
    assert!(st.copied > 0 && st.copied == st.to_copy, "{st:?}");
    let tree = pool.vdev_tree().unwrap();
    assert_eq!(tree.children[1].kind, "indirect");
    assert_eq!(tree.leaves().iter().filter(|v| v.path.is_some()).count(), 1);
    // The only top-level vdev left cannot go, nor can a removed one.
    assert_eq!(
        pool.remove_vdev(dir.path().join("a")).unwrap_err().errno(),
        22
    );
    assert_eq!(
        pool.remove_vdev(dir.path().join("b")).unwrap_err().errno(),
        2
    );

    // Old DVAs still name vdev 1 and read through the mapping, also after
    // the disk is deleted.
    drop(os);
    pool.export().unwrap();
    std::fs::remove_file(dir.path().join("b")).unwrap();
    let pool = Pool::import("removal-test", &[dir.path()]).unwrap();
    let os = pool.open_objset("os").unwrap();
    let mut on_removed = 0;
    os.traverse(0, |bp| {
        if bp.bookmark.object == obj && bp.dvas.iter().any(|d| d.vdev == 1) {
            on_removed += 1;
        }
        zfs_dmu::Visit::Continue
    })
    .unwrap();
    assert!(on_removed > 0);
    let mut back = vec![0; data.len()];
    os.read(obj, 0, &mut back).unwrap();
    assert!(back == data);
    pool.scrub().unwrap();
    assert_eq!(pool.wait_scan().errors, 0);

    // A checkpoint blocks removals.
    pool.add_vdevs(&[mk("c")], Layout::Stripe).unwrap();
    pool.checkpoint().unwrap();
    let e = pool.remove_vdev(dir.path().join("c")).unwrap_err();
    assert_eq!(e.errno(), 1024 /* ZFS_ERR_CHECKPOINT_EXISTS */, "{e}");
    pool.discard_checkpoint().unwrap();
    pool.wait_checkpoint_discarded();
    // Once a vdev was removed, RAID-Z vdevs can no longer be added.
    let e = pool
        .add_vdevs(&[mk("r0"), mk("r1")], Layout::Raidz { parity: 1 })
        .unwrap_err();
    assert_eq!(e.errno(), 22);
    pool.remove_vdev(dir.path().join("c")).unwrap();
    pool.wait_removal();
    drop(os);
    pool.destroy().unwrap();
}

#[test]
fn device_removal_refused_with_raidz() {
    use zfs_dmu::Layout;
    let dir = tempfile::tempdir().unwrap();
    let mk = |n: &str| Pool::create_file_vdev(dir.path().join(n), VDEV_SIZE).unwrap();
    let pool = Pool::create_with_layout(
        "removal-raidz",
        &[mk("r0"), mk("r1")],
        Layout::Raidz { parity: 1 },
    )
    .unwrap();
    pool.add_vdevs(&[mk("plain")], Layout::Stripe).unwrap();
    let e = pool.remove_vdev(dir.path().join("plain")).unwrap_err();
    assert_eq!(e.errno(), 22, "{e}");
    assert!(pool.removal_status().is_none());
    pool.destroy().unwrap();
}

fn bytes_written(pool: &Pool) -> u64 {
    let tree = pool.vdev_tree().unwrap();
    tree.leaves().iter().map(|v| v.bytes_written).sum()
}

#[test]
fn logged_whole_blocks_are_written_once() {
    let (dir, pool) = fresh_pool("indirect");
    pool.create_objset("os").unwrap();
    pool.set_property("os", "compression", "off").unwrap();
    const BS: u64 = 128 << 10;
    const LEN: u64 = 4 << 20;
    let cost = |pool: &Pool| {
        let os = pool.open_objset("os").unwrap();
        let obj = new_object_with(&os, &vec![1; 2 * BS as usize], BS as u32);
        warm_up_log(&os, obj);
        pool.sync();
        let start = bytes_written(pool);
        // Unaligned: the partial blocks at both ends are logged with data.
        let data = noise(LEN as usize, 5);
        let mut tx = os.tx();
        tx.hold_write(obj, 1000, LEN);
        let mut tx = tx.assign().unwrap();
        tx.write_logged(obj, 1000, &data).unwrap();
        tx.commit();
        os.commit_log().unwrap();
        let committed = bytes_written(pool) - start;
        pool.sync();
        assert!(os.read_vec(obj, 1000, LEN as usize).unwrap() == data);
        (committed, bytes_written(pool) - start)
    };
    let (committed, total) = cost(&pool);
    assert!(committed >= LEN, "the data is on disk after the commit");
    assert!(total < LEN * 13 / 10, "{total} bytes written for {LEN}");
    // With a log vdev, the data goes there first, then to its place.
    let log = Pool::create_file_vdev(dir.path().join("log"), VDEV_SIZE).unwrap();
    pool.add_class_vdevs(&[log], zfs_dmu::Layout::Stripe, zfs_dmu::VdevClass::Log)
        .unwrap();
    let (_, total) = cost(&pool);
    assert!(total > LEN * 19 / 10, "{total} bytes written for {LEN}");
}

/// Rewrites and frees racing with the log writing the same blocks out.
#[test]
fn logged_blocks_do_not_change_under_the_log() {
    let (_dir, pool) = fresh_pool("indirect-race");
    pool.create_objset("os").unwrap();
    let os = pool.open_objset("os").unwrap();
    const BS: u64 = 32 << 10;
    const BLOCKS: u64 = 4;
    let obj = new_object_with(&os, &vec![1; (BS * BLOCKS) as usize], BS as u32);
    std::thread::scope(|s| {
        for t in 0..6u64 {
            let os = &os;
            s.spawn(move || {
                for i in 0..300u64 {
                    let at = (t + i) % BLOCKS * BS;
                    let mut tx = os.tx();
                    match (t * 7 + i) % 5 {
                        0 => {
                            tx.hold_free(obj, at, BS);
                            tx.assign().unwrap().free_range(obj, at, BS).unwrap();
                        }
                        1 => {
                            tx.hold_write(obj, at, BS);
                            let mut tx = tx.assign().unwrap();
                            tx.modify_block(obj, at, |_, b| b.fill(t as u8)).unwrap();
                        }
                        _ => {
                            tx.hold_write(obj, at, BS);
                            let mut tx = tx.assign().unwrap();
                            let data = noise(BS as usize, t * 1000 + i + 1);
                            tx.write_logged(obj, at, &data).unwrap();
                        }
                    }
                    if i % 2 == 0 {
                        os.commit_log().unwrap();
                    }
                }
            });
        }
    });
    pool.sync();
    // Every checksum on the disk is right.
    pool.scrub().unwrap();
    assert_eq!(pool.wait_scan().errors, 0);
}

/// Runs in a child process, see `indirect_records_are_replayed`.
#[test]
#[ignore]
fn indirect_crash_child() {
    let Ok(dir) = std::env::var("ZFS_DMU_INDIRECT_CHILD") else {
        return;
    };
    let vdev = Pool::create_file_vdev(format!("{dir}/vdev0"), VDEV_SIZE).unwrap();
    let pool = Pool::create("indirectcrash", &[vdev]).unwrap();
    pool.create_objset("plain").unwrap();
    pool.create_encrypted_objset("crypt", zfs_dmu::Encryption::Aes256Gcm, &[7; 32])
        .unwrap();
    let plain = pool.open_objset("plain").unwrap();
    let crypt = pool.open_objset("crypt").unwrap();
    let mut objects = Vec::new();
    for os in [&plain, &crypt] {
        let ty = if os.is_encrypted() {
            ObjectType::UINT8_ENC_DATA
        } else {
            ObjectType::UINT8_DATA
        };
        let mut tx = os.tx();
        tx.hold_new_object();
        let mut tx = tx.assign().unwrap();
        let obj = tx.create_object_with(ty, 65536, 0).unwrap();
        tx.commit_sync();
        warm_up_log(os, obj);
        objects.push(obj);
    }
    assert_eq!(objects, [2, 2]);
    pool.freeze(); // only the log reaches the disk from here
    for os in [&plain, &crypt] {
        let mut tx = os.tx();
        tx.hold_write(2, 0, 1 << 20);
        let mut tx = tx.assign().unwrap();
        tx.write_logged(2, 100, &noise(500_000, 8)).unwrap();
        // A block of zeroes is a hole, even in the log.
        tx.write_logged(2, 10 * 65536, &[0; 65536]).unwrap();
        tx.write_logged(2, 11 * 65536, &[9; 65536]).unwrap();
        tx.commit();
        os.commit_log().unwrap();
    }
    std::process::abort();
}

#[test]
fn indirect_records_are_replayed() {
    let dir = tempfile::tempdir().unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "indirect_crash_child"])
        .env("ZFS_DMU_INDIRECT_CHILD", dir.path())
        .stderr(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(!status.success(), "the child aborts");
    let pool = Pool::import("indirectcrash", &[dir.path()]).unwrap();
    pool.load_key("crypt", &[7; 32]).unwrap();
    for name in ["plain", "crypt"] {
        let os = pool.open_objset(name).unwrap();
        // 6 whole blocks and 2 ends, then one block twice.
        assert_eq!(os.replayed_records(), 10, "{name}");
        assert!(os.read_vec(2, 100, 500_000).unwrap() == noise(500_000, 8));
        assert!(os.read_vec(2, 10 * 65536, 65536).unwrap() == [0; 65536]);
        assert!(os.read_vec(2, 11 * 65536, 65536).unwrap() == [9; 65536]);
    }
    pool.destroy().unwrap();
}

#[test]
fn traversal_skips_children_of_holes() {
    let (_dir, pool) = fresh_pool("skip-holes");
    pool.create_objset("os").unwrap();
    let os = pool.open_objset("os").unwrap();
    // A few blocks far apart: the indirect blocks above are mostly holes.
    let obj = new_object_with(&os, &[1; 4096], 4096);
    let mut tx = os.tx();
    tx.hold_write(obj, 1 << 30, 4096);
    let mut tx = tx.assign().unwrap();
    tx.write(obj, 1 << 30, &[2; 4096]).unwrap();
    tx.commit_sync();
    let mut holes = 0;
    os.traverse(0, |bp| {
        holes += bp.hole as u32;
        if bp.hole {
            Visit::SkipChildren
        } else {
            Visit::Continue
        }
    })
    .unwrap();
    assert!(holes > 0);
}

/// Reading a block that is still being written makes libzpool abort.
#[test]
fn traversal_of_a_busy_objset() {
    let (_dir, pool) = fresh_pool("traverse-busy");
    pool.create_objset("os").unwrap();
    let os = pool.open_objset("os").unwrap();
    let stop = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|s| {
        for t in 0..3 {
            let (os, stop) = (&os, &stop);
            s.spawn(move || {
                let mut i = 0;
                while !stop.load(Ordering::Relaxed) {
                    i += 1;
                    let obj = new_object_with(os, &noise(200_000, t * 1_000_000 + i), 16384);
                    os.free_long_range(obj, 0, OBJECT_END).unwrap();
                    let mut tx = os.tx();
                    tx.hold_free(obj, 0, OBJECT_END);
                    tx.assign().unwrap().free_object(obj).unwrap();
                }
            });
        }
        for _ in 0..200 {
            os.traverse(0, |_| Visit::Continue).unwrap();
        }
        stop.store(true, Ordering::Relaxed);
    });
}
