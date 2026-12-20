//! End-to-end tests: real pools on sparse files in a temporary directory.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use tempfile::TempDir;
use zfs_dmu::{ObjectType, Pool, OBJECT_END, ROOT_ZAP};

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
