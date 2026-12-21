//! End-to-end tests: real pools on sparse files in a temporary directory.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tempfile::TempDir;
use zfs_dmu::{Encryption, Objset, Pool, WRAPPING_KEY_LEN};
use zfs_log_store::{ChunkId, ChunkStore, Error, Options, Recovery, HEADER_LEN, MAX_APPEND};

const VDEV_SIZE: u64 = 512 << 20;

fn fresh_pool(test: &str) -> (TempDir, Pool) {
    static N: AtomicUsize = AtomicUsize::new(0);
    let dir = tempfile::tempdir().unwrap();
    let vdev = Pool::create_file_vdev(dir.path().join("vdev0"), VDEV_SIZE).unwrap();
    let name = format!("ls{}-{}", N.fetch_add(1, Ordering::SeqCst), test);
    let pool = Pool::create(&name, &[vdev]).unwrap();
    (dir, pool)
}

fn small() -> Options {
    Options {
        chunk_capacity: 1 << 20,
        block_size: 16 << 10,
    }
}

/// xorshift64*: enough randomness for tests, and incompressible payloads.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| self.next() as u8).collect()
    }
}

fn all(store: &ChunkStore, id: ChunkId) -> Vec<(u64, Vec<u8>)> {
    store
        .records(id, 0)
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn append_read_iterate_reopen() {
    let (_dir, pool) = fresh_pool("basic");
    let store = ChunkStore::create(&pool, "s", small()).unwrap();
    let c = store.create_chunk().unwrap();
    assert!(all(&store, c).is_empty());

    let mut rng = Rng::new(1);
    let mut expected = Vec::new();
    for len in [0, 1, 11, 4096, 100, 16 << 10, 200_000, 3] {
        let payload = rng.bytes(len);
        expected.push((store.append(c, &payload).unwrap(), payload));
    }
    let batch = [&b"a"[..], b"", b"ccc"];
    let offsets = store.append_batch(c, &batch).unwrap();
    assert_eq!(offsets[1], offsets[0] + HEADER_LEN as u64 + 1);
    expected.extend(offsets.into_iter().zip(batch.map(<[u8]>::to_vec)));

    let check = |store: &ChunkStore| {
        assert_eq!(all(store, c), expected);
        for (off, payload) in &expected {
            assert_eq!(&store.read(c, *off).unwrap(), payload);
        }
        let from = expected[4].0;
        let tail: Vec<_> = store
            .records(c, from)
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(tail, expected[4..]);
        assert_eq!(store.info(c).unwrap().records, expected.len() as u64);
    };
    check(&store);
    assert_eq!(store.info(c).unwrap().durable_len, 0);
    let len = store.sync(c).unwrap();
    assert_eq!(store.info(c).unwrap().durable_len, len);

    drop(store);
    let store = ChunkStore::open(&pool, "s").unwrap();
    assert_eq!(store.recovery(), &Recovery::default(), "a clean shutdown");
    assert_eq!(store.options(), small());
    check(&store);
    // Appends go on where they stopped.
    assert_eq!(store.append(c, b"more").unwrap(), len);
}

#[test]
fn errors() {
    let (_dir, pool) = fresh_pool("errors");
    let store = ChunkStore::create(&pool, "s", small()).unwrap();
    let c = store.create_chunk().unwrap();
    let ghost = ChunkId(99);
    assert_eq!(store.append(ghost, b"x"), Err(Error::NoChunk(ghost)));
    assert_eq!(store.sync(ghost), Err(Error::NoChunk(ghost)));
    assert_eq!(store.delete(ghost), Err(Error::NoChunk(ghost)));

    // Only the offsets of records are readable.
    store.append(c, b"0123456789").unwrap();
    let len = store.info(c).unwrap().len;
    for off in [1, len - 1, len, len + 1, u64::MAX] {
        assert_eq!(store.read(c, off), Err(Error::NoRecord(c, off)));
    }
    assert!(store.records(c, u64::MAX).is_err());

    // Capacity: up to the last byte, and not one more.
    let room = (store.options().chunk_capacity - len) as usize - HEADER_LEN;
    let big = vec![7; room + 1];
    assert_eq!(store.append(c, &big), Err(Error::ChunkFull(c)));
    store.append(c, &big[..room]).unwrap();
    assert_eq!(store.append(c, b""), Err(Error::ChunkFull(c)));
    assert_eq!(all(&store, c).len(), 2);

    assert!(matches!(store.append_batch(c, &[]), Err(Error::Invalid(_))));
    let huge = vec![0; MAX_APPEND];
    assert!(matches!(store.append(c, &huge), Err(Error::Invalid(_))));
    assert!(matches!(store.create_chunks(0), Err(Error::Invalid(_))));

    for bad in [
        Options {
            block_size: 5000,
            ..small()
        },
        Options {
            chunk_capacity: 0,
            ..small()
        },
        Options {
            chunk_capacity: u64::MAX,
            ..small()
        },
    ] {
        assert!(ChunkStore::create(&pool, "bad", bad).is_err());
    }
    pool.create_objset("other").unwrap();
    assert!(matches!(
        ChunkStore::open(&pool, "other"),
        Err(Error::Format(_))
    ));
    assert!(ChunkStore::open(&pool, "s").is_err(), "already open");
}

#[test]
fn largest_append() {
    let (_dir, pool) = fresh_pool("large");
    let store = ChunkStore::create(&pool, "s", Options::default()).unwrap();
    let c = store.create_chunk().unwrap();
    let mut payload = vec![0u8; MAX_APPEND - HEADER_LEN];
    for (i, b) in payload.chunks_exact_mut(8).enumerate() {
        b.copy_from_slice(&(i as u64).to_le_bytes());
    }
    let at = store.append(c, &payload).unwrap();
    store.sync(c).unwrap();
    assert!(store.read(c, at).unwrap() == payload);
}

#[test]
fn sealed_chunks_are_immutable() {
    let (_dir, pool) = fresh_pool("seal");
    let store = ChunkStore::create(&pool, "s", small()).unwrap();
    let c = store.create_chunk().unwrap();
    store.append(c, b"last").unwrap();
    let len = store.seal(c).unwrap();
    assert_eq!(store.seal(c).unwrap(), len);
    assert_eq!(store.append(c, b"x"), Err(Error::Sealed(c)));
    assert_eq!(store.info(c).unwrap().durable_len, len);
    drop(store);
    let store = ChunkStore::open(&pool, "s").unwrap();
    assert!(store.info(c).unwrap().sealed);
    assert_eq!(store.append(c, b"x"), Err(Error::Sealed(c)));
    assert_eq!(all(&store, c), [(0, b"last".to_vec())]);
}

#[test]
fn delete_frees_space_and_never_reuses_ids() {
    let (_dir, pool) = fresh_pool("delete");
    let store = ChunkStore::create(&pool, "s", Options::default()).unwrap();
    let ids = store.create_chunks(3).unwrap();
    assert_eq!(ids, [ChunkId(1), ChunkId(2), ChunkId(3)]);
    let noise = Rng::new(2).bytes(1 << 20);
    for _ in 0..20 {
        store.append(ids[1], &noise).unwrap();
    }
    // Not synced: the log still has to copy this from the object.
    store.append(ids[2], &noise).unwrap();
    store.objset().sync();
    let before = pool.allocated_bytes();
    let mut open = store.records(ids[1], 0).unwrap();
    open.next().unwrap().unwrap();

    store.delete(ids[1]).unwrap();
    assert_eq!(open.next().unwrap(), Err(Error::NoChunk(ids[1])));
    assert!(open.next().is_none());
    assert_eq!(store.read(ids[1], 0), Err(Error::NoChunk(ids[1])));
    assert_eq!(store.chunks(), [ids[0], ids[2]]);

    store.append(ids[2], &noise).unwrap();
    store.delete(ids[2]).unwrap();
    store.append(ids[0], b"x").unwrap();
    store.sync(ids[0]).unwrap(); // with a logged write to a deleted chunk

    for _ in 0..4 {
        store.objset().sync(); // frees are spread over a few txgs
    }
    let freed = before.saturating_sub(pool.allocated_bytes());
    assert!(freed >= 20 << 20, "only {freed} bytes came back");
    drop(store);
    let store = ChunkStore::open(&pool, "s").unwrap();
    assert_eq!(store.recovery().finished_deletes, 0);
    assert_eq!(store.chunks(), [ids[0]]);
    assert_eq!(store.create_chunk().unwrap(), ChunkId(4));
}

#[test]
fn interrupted_delete_is_finished_on_open() {
    let (_dir, pool) = fresh_pool("trash");
    let store = ChunkStore::create(&pool, "s", small()).unwrap();
    let ids = store.create_chunks(2).unwrap();
    store.append(ids[0], b"x").unwrap();
    let object = store.info(ids[0]).unwrap().object;
    drop(store);
    // What a crash between the two halves of a deletion leaves.
    let os = pool.open_objset("s").unwrap();
    let chunks = os.zap_lookup_u64(zfs_dmu::ROOT_ZAP, "chunks").unwrap();
    let trash = os.zap_lookup_u64(zfs_dmu::ROOT_ZAP, "trash").unwrap();
    let name = format!("{:016x}", ids[0].0);
    let mut tx = os.tx();
    tx.hold_zap(chunks, false, None).hold_zap(trash, true, None);
    let mut tx = tx.assign().unwrap();
    tx.zap_remove(chunks, &name).unwrap();
    tx.zap_add_u64(trash, &name, object).unwrap();
    tx.commit();
    drop(os);

    let store = ChunkStore::open(&pool, "s").unwrap();
    assert_eq!(store.recovery().finished_deletes, 1);
    assert_eq!(store.chunks(), [ids[1]]);
    assert!(!store.objset().exists(object).unwrap());
    assert_eq!(store.objset().zap_count(trash).unwrap(), 0);
}

fn raw_write(os: &Objset, object: u64, offset: u64, data: &[u8]) {
    let mut tx = os.tx();
    tx.hold_write(object, offset, data.len() as u64);
    let mut tx = tx.assign().unwrap();
    tx.write(object, offset, data).unwrap();
    tx.commit();
}

/// Data past the checkpointed length, without the metadata: what the intent
/// log replay produces, including an append cut short at every length.
#[test]
fn recovery_keeps_whole_records_and_erases_torn_ones() {
    let (_dir, pool) = fresh_pool("torn");
    let store = ChunkStore::create(&pool, "s", small()).unwrap();
    let c = store.create_chunk().unwrap();
    let object = store.info(c).unwrap().object;
    store.append(c, b"checkpointed").unwrap();
    let checkpoint = store.info(c).unwrap().len;
    store.objset().sync();
    let bonus = store.objset().read_bonus(object).unwrap();
    let mut rng = Rng::new(3);
    let (a, b) = (rng.bytes(5000), rng.bytes(40_000));
    let at_a = store.append(c, &a).unwrap();
    let at_b = store.append(c, &b).unwrap();
    let end = store.info(c).unwrap().len;
    let mut raw = vec![0; (end - checkpoint) as usize];
    store.objset().read(object, checkpoint, &mut raw).unwrap();
    drop(store);

    let frame_b = (end - at_b) as usize;
    for cut in [
        0,
        1,
        HEADER_LEN,
        HEADER_LEN + 1,
        20_000,
        frame_b - 1,
        frame_b,
    ] {
        let os = pool.open_objset("s").unwrap();
        os.free_long_range(object, checkpoint, u64::MAX - checkpoint)
            .unwrap();
        let mut tx = os.tx();
        tx.hold_bonus(object);
        let mut tx = tx.assign().unwrap();
        tx.write_bonus(object, &bonus).unwrap();
        tx.commit();
        let upto = (at_b - checkpoint) as usize + cut;
        raw_write(&os, object, checkpoint, &raw[..upto]);
        drop(os);

        let store = ChunkStore::open(&pool, "s").unwrap();
        let whole = cut == frame_b;
        let want = Recovery {
            recovered_chunks: 1,
            recovered_records: 1 + whole as u64,
            recovered_bytes: if whole { end } else { at_b } - checkpoint,
            torn_chunks: (cut != 0 && !whole) as u64,
            ..Recovery::default()
        };
        assert_eq!(store.recovery(), &want, "cut at {cut}");
        assert_eq!(store.read(c, at_a).unwrap(), a);
        if whole {
            assert_eq!(store.read(c, at_b).unwrap(), b);
        } else {
            // No leftovers under the next append, or after it.
            assert_eq!(store.append(c, b"next").unwrap(), at_b);
            let after = store.info(c).unwrap().len;
            let rest = store.objset().read_vec(object, after, 60_000).unwrap();
            assert!(rest.iter().all(|&x| x == 0), "cut at {cut}");
        }
        assert_eq!(all(&store, c).len(), 3);
        drop(store);
        let store = ChunkStore::open(&pool, "s").unwrap();
        assert_eq!(store.recovery(), &Recovery::default(), "recovered once");
        assert_eq!(all(&store, c).len(), 3);
    }
}

#[test]
fn corruption_is_an_error_not_data() {
    let (_dir, pool) = fresh_pool("corrupt");
    let store = ChunkStore::create(&pool, "s", small()).unwrap();
    let c = store.create_chunk().unwrap();
    let at = store.append(c, &[1; 100]).unwrap();
    let next = store.append(c, b"fine").unwrap();
    let object = store.info(c).unwrap().object;
    raw_write(store.objset(), object, at + 50, &[2]);
    assert_eq!(store.read(c, at), Err(Error::NoRecord(c, at)));
    let mut records = store.records(c, 0).unwrap();
    assert!(records.next().unwrap().is_err());
    assert!(records.next().is_none());
    assert_eq!(store.read(c, next).unwrap(), b"fine");
}

#[test]
fn snapshots_and_encryption() {
    let (_dir, pool) = fresh_pool("snap");
    let key = [5u8; WRAPPING_KEY_LEN];
    pool.create_encrypted_objset("s", Encryption::Aes256Gcm, &key)
        .unwrap();
    let store = ChunkStore::format(pool.open_objset("s").unwrap(), small()).unwrap();
    let c = store.create_chunk().unwrap();
    store.append(c, b"before").unwrap();
    pool.snapshot("s", "snap").unwrap();
    store.append(c, b"after").unwrap();

    let snap = ChunkStore::open_readonly(&pool, "s@snap").unwrap();
    assert_eq!(all(&snap, c), [(0, b"before".to_vec())]);
    for r in [
        snap.append(c, b"x").map(|_| ()),
        snap.seal(c).map(|_| ()),
        snap.create_chunk().map(|_| ()),
        snap.delete(c),
    ] {
        assert!(matches!(r, Err(Error::Dmu(e)) if e.errno() == 30));
    }
    assert_eq!(all(&store, c).len(), 2);
}

#[test]
fn concurrent_appends_reads_and_deletes() {
    let (_dir, pool) = fresh_pool("threads");
    let store = ChunkStore::create(&pool, "s", Options::default()).unwrap();
    let shared = store.create_chunk().unwrap();
    let doomed = store.create_chunks(8).unwrap();
    const THREADS: u64 = 8;
    const EACH: u64 = 200;
    std::thread::scope(|s| {
        for t in 0..THREADS {
            let (store, doomed) = (&store, &doomed);
            s.spawn(move || {
                let mut rng = Rng::new(t);
                for i in 0..EACH {
                    let len = rng.below(3000) as usize;
                    let mut payload = [t.to_le_bytes(), i.to_le_bytes()].concat();
                    payload.extend(rng.bytes(len));
                    let at = store.append(shared, &payload).unwrap();
                    if i % 20 == 0 {
                        assert!(store.sync(shared).unwrap() > at);
                    }
                    assert_eq!(store.read(shared, at).unwrap(), payload);
                    // Races with the deletion below.
                    let d = doomed[rng.below(8) as usize];
                    match store.append(d, &payload) {
                        Ok(_) | Err(Error::NoChunk(_)) => {}
                        Err(e) => panic!("{e}"),
                    }
                }
                store.delete(doomed[t as usize]).unwrap();
            });
        }
    });
    assert_eq!(store.chunks(), [shared]);
    let mut seen = [0u64; THREADS as usize];
    for (_, p) in all(&store, shared) {
        let word = |i: usize| u64::from_le_bytes(p[i * 8..i * 8 + 8].try_into().unwrap());
        // Each thread's records are in the order it appended them.
        assert_eq!(seen[word(0) as usize], word(1));
        seen[word(0) as usize] += 1;
    }
    assert_eq!(seen, [EACH; THREADS as usize]);
}

// ---- Crash test: a child process writes until it is killed. ----

const CRASH_POOL: &str = "logstore-crash";
const WRITERS: u64 = 4;

fn crash_options() -> Options {
    Options {
        chunk_capacity: 2 << 20,
        block_size: 32 << 10,
    }
}

/// The payload of record `seq` of a chunk is a function of both, so the
/// parent can check any record it finds.
fn payload(chunk: ChunkId, seq: u64) -> Vec<u8> {
    let mut rng = Rng::new(chunk.0 << 32 | seq);
    let len = match rng.below(20) {
        0 => rng.below(400_000), // copied by the log from the object
        1..=4 => rng.below(20_000),
        _ => rng.below(500),
    };
    rng.bytes(len as usize)
}

/// Runs in a child process, see `every_synced_record_survives_kill`. Prints
/// a line for each promise the store made.
#[test]
#[ignore]
fn crash_child() {
    let Ok(dir) = std::env::var("ZFS_LOG_STORE_CHILD") else {
        return;
    };
    let pool = Pool::import(CRASH_POOL, &[dir]).unwrap();
    let store = ChunkStore::open(&pool, "s").unwrap();
    // One write per line: a killed process cannot leave a wrong promise.
    let say = |line: String| {
        std::io::stdout()
            .write_all(format!("\n@{line}\n").as_bytes())
            .unwrap()
    };
    std::thread::scope(|s| {
        for t in 0..WRITERS {
            let (store, say) = (&store, &say);
            s.spawn(move || {
                let mut rng = Rng::new(u64::from(std::process::id()) << 8 | t);
                loop {
                    let c = store.create_chunk().unwrap();
                    let mut seq = 0;
                    loop {
                        let n = 1 + rng.below(4);
                        let batch: Vec<_> = (seq..seq + n).map(|i| payload(c, i)).collect();
                        let refs: Vec<_> = batch.iter().map(|p| &p[..]).collect();
                        match store.append_batch(c, &refs) {
                            Ok(_) => seq += n,
                            Err(Error::ChunkFull(_)) => break,
                            Err(e) => panic!("{e}"),
                        }
                        if rng.below(3) == 0 {
                            store.sync(c).unwrap();
                            say(format!("synced {c} {seq}"));
                        }
                    }
                    match rng.below(3) {
                        0 => {
                            store.seal(c).unwrap();
                            say(format!("sealed {c} {seq}"));
                        }
                        1 => {
                            say(format!("deleting {c} 0"));
                            store.delete(c).unwrap();
                        }
                        _ => {}
                    }
                }
            });
        }
    });
}

#[test]
fn every_synced_record_survives_kill() {
    let dir = tempfile::tempdir().unwrap();
    let vdev = Pool::create_file_vdev(dir.path().join("vdev0"), 2 << 30).unwrap();
    let pool = Pool::create(CRASH_POOL, &[vdev]).unwrap();
    drop(ChunkStore::create(&pool, "s", crash_options()).unwrap());
    pool.export().unwrap();

    let mut rng = Rng::new(std::process::id().into());
    let mut promised: BTreeMap<u64, u64> = BTreeMap::new();
    let (mut replayed, mut recovered) = (0, 0);
    for round in 0..8 {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "crash_child", "--nocapture"])
            .env("ZFS_LOG_STORE_CHILD", dir.path())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        let reader = std::thread::spawn(move || {
            out.lines()
                .map_while(Result::ok)
                .filter(|l| l.starts_with('@'))
                .collect::<Vec<_>>()
        });
        std::thread::sleep(Duration::from_millis(700 + rng.below(1500)));
        assert!(child.try_wait().unwrap().is_none(), "the child failed");
        child.kill().unwrap(); // SIGKILL
        child.wait().unwrap();

        let (mut sealed, mut deleted) = (Vec::new(), Vec::new());
        let lines = reader.join().unwrap();
        for line in &lines {
            let f: Vec<_> = line[1..].split(' ').collect();
            let (id, n): (u64, u64) = (f[1].parse().unwrap(), f[2].parse().unwrap());
            match f[0] {
                "deleting" => deleted.push(id),
                kind => {
                    promised.insert(id, n);
                    if kind == "sealed" {
                        sealed.push(id);
                    }
                }
            }
        }

        let pool = Pool::import(CRASH_POOL, &[dir.path()]).unwrap();
        let store = ChunkStore::open(&pool, "s").unwrap();
        let r = store.recovery().clone();
        println!("round {round}: {} promises, {r:?}", lines.len());
        replayed += r.replayed_log_records;
        recovered += r.recovered_records;
        for id in store.chunks() {
            let records = all(&store, id);
            assert_eq!(records.len() as u64, store.info(id).unwrap().records);
            for (seq, (_, p)) in records.iter().enumerate() {
                assert!(*p == payload(id, seq as u64), "chunk {id} record {seq}");
            }
            let want = promised.remove(&id.0).unwrap_or(0);
            let have = records.len() as u64;
            assert!(have >= want, "chunk {id}: {have} of {want} records");
            // The kill can hit between the seal and its promise.
            assert!(store.info(id).unwrap().sealed || !sealed.contains(&id.0));
        }
        // Whatever was promised and is not there was being deleted.
        for id in promised.keys() {
            assert!(deleted.contains(id), "chunk {id} is gone");
        }
        promised.clear();
        // Start the next round with room, and with object numbers to reuse.
        for id in store.chunks() {
            store.delete(id).unwrap();
        }
        drop(store);
        pool.export().unwrap();
    }
    assert!(replayed > 0 && recovered > 0, "the kills never hit the log");
}
