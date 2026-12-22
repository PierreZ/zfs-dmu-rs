//! Tests of the replicated log, on several pools of the same process.

use std::collections::BTreeSet;
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicUsize, Ordering};

use tempfile::TempDir;
use zfs_dmu::{Pool, Visit, VDEV_LABEL_START_SIZE};
use zfs_log_store::{ChunkId, ChunkStore, Error, HealReport, Options, Position, ReplicatedLog};

struct Pools {
    dir: TempDir,
    pools: Vec<Pool>,
}

fn pools(test: &str, n: usize) -> Pools {
    static N: AtomicUsize = AtomicUsize::new(0);
    let dir = tempfile::tempdir().unwrap();
    let run = N.fetch_add(1, Ordering::SeqCst);
    let pools = (0..n).map(|i| {
        let vdev = Pool::create_file_vdev(dir.path().join(format!("vdev{i}")), 256 << 20).unwrap();
        Pool::create(&format!("rl{run}-{test}-{i}"), &[vdev]).unwrap()
    });
    let pools = pools.collect();
    Pools { dir, pools }
}

fn small() -> Options {
    Options {
        chunk_capacity: 256 << 10,
        block_size: 16 << 10,
    }
}

impl Pools {
    fn stores(&self) -> Vec<ChunkStore<'_>> {
        let create = |p| ChunkStore::create(p, "s", small()).unwrap();
        self.pools.iter().map(create).collect()
    }
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() >> 8) as usize % n
    }
}

/// Record number `seq`, up to about 20 kB.
fn record(seq: u64) -> Vec<u8> {
    let mut rng = Rng(seq.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let len = rng.below(20_000);
    let noise = (0..len).map(|_| rng.next() as u8);
    seq.to_le_bytes().into_iter().chain(noise).collect()
}

fn seqs(log: &ReplicatedLog) -> Vec<u64> {
    let entries = log.entries().map(|e| {
        let (_, r) = e.unwrap();
        let seq = u64::from_le_bytes(r[..8].try_into().unwrap());
        assert!(r == record(seq));
        seq
    });
    entries.collect()
}

/// Every store has the same chunks, with the same bytes.
fn assert_identical(stores: &[ChunkStore]) {
    for s in &stores[1..] {
        assert_eq!(s.chunks(), stores[0].chunks());
        for id in s.chunks() {
            let (a, b) = (stores[0].block_sums(id), s.block_sums(id));
            assert_eq!(a.unwrap().diff(&b.unwrap()).unwrap(), [], "chunk {id}");
        }
    }
}

#[test]
fn replicates_and_rolls() {
    let p = pools("roll", 3);
    let stores = p.stores();
    let mut log = ReplicatedLog::open(stores.iter().collect(), 2).unwrap();
    let at: Vec<_> = (0..100).map(|i| log.append(&record(i)).unwrap()).collect();
    assert!(at.windows(2).all(|w| w[0] < w[1]));
    assert!(at[99].chunk > at[0].chunk, "several chunks");
    assert_eq!(log.read(at[42]).unwrap(), record(42));
    assert_eq!(seqs(&log), (0..100).collect::<Vec<_>>());
    assert_identical(&stores);
    // A clean reopening changes nothing.
    drop(log);
    let mut log = ReplicatedLog::open(stores.iter().collect(), 2).unwrap();
    assert_eq!(seqs(&log).len(), 100);
    assert_eq!(log.heal().unwrap(), HealReport::default());
    log.append(&record(100)).unwrap();
    assert_eq!(seqs(&log).len(), 101);

    assert!(ReplicatedLog::open(stores.iter().collect(), 1).is_err());
    assert!(ReplicatedLog::open(stores.iter().collect(), 4).is_err());
}

#[test]
fn goes_on_without_a_store_and_heals_it() {
    let p = pools("lost", 3);
    let stores = p.stores();
    let mut log = ReplicatedLog::open(stores.iter().collect(), 2).unwrap();
    let last = (0..10).map(|i| log.append(&record(i)).unwrap()).last();
    // A store loses the chunk that takes the appends.
    stores[1].delete(last.unwrap().chunk).unwrap();
    let at = log.append(&record(10)).unwrap();
    assert_eq!(at.chunk, last.unwrap().chunk, "two stores have it");
    assert_eq!(log.read(at).unwrap(), record(10));
    let next = log.append(&record(11)).unwrap();
    assert!(next.chunk > at.chunk, "the log moved on");

    // Another one is away for a while.
    log.set_up(2, false).unwrap();
    for i in 12..60 {
        log.append(&record(i)).unwrap();
    }
    log.set_up(2, true).unwrap();
    log.append(&record(60)).unwrap();
    let want: Vec<_> = (0..61).collect();
    assert_eq!(seqs(&log), want);
    let report = log.heal().unwrap();
    assert!(report.copied_chunks > 0 && report.failed_chunks.is_empty());
    assert_identical(&stores);
    assert_eq!(log.heal().unwrap(), HealReport::default());

    // Any one store can go now.
    for i in 0..3 {
        log.set_up(i, false).unwrap();
        assert_eq!(seqs(&log), want);
        log.set_up(i, true).unwrap();
    }
}

#[test]
fn a_new_writer_fences_the_old_one() {
    let p = pools("fence", 3);
    let stores = p.stores();
    let refs = || stores.iter().collect::<Vec<_>>();
    let mut old = ReplicatedLog::open(refs(), 2).unwrap();
    let first = old.append(&record(0)).unwrap();
    // Store 0 does not know about the new writer.
    let mut new = ReplicatedLog::open_with(refs(), vec![false, true, true], 2).unwrap();
    assert!(new.epoch() > old.epoch());
    let fenced = Error::Fenced(new.epoch());
    assert_eq!(old.append(&record(100)), Err(fenced.clone()));
    assert_eq!(old.append(&record(101)), Err(fenced.clone()));
    assert_eq!(old.trim(ChunkId(9)), Err(fenced.clone()));
    assert_eq!(old.heal(), Err(fenced));
    assert_eq!(old.read(first).unwrap(), record(0), "reading still works");
    new.append(&record(1)).unwrap();
    // What the old one left in store 0 is not in the log.
    assert!(stores[0].info(first.chunk).unwrap().records > 1);
    new.set_up(0, true).unwrap();
    new.append(&record(2)).unwrap();
    new.heal().unwrap();
    assert_eq!(seqs(&new), [0, 1, 2]);
    assert_identical(&stores);

    // The stores remember.
    let epoch = new.epoch();
    drop((old, new));
    drop(stores);
    let store = ChunkStore::open(&p.pools[1], "s").unwrap();
    assert_eq!(store.epoch(), epoch);
    assert_eq!(store.fence(epoch), Err(Error::Fenced(epoch)));
    let append = |e| store.at_epoch(e, |s| s.create_chunk());
    assert_eq!(append(epoch - 1), Err(Error::Fenced(epoch)));
    append(epoch).unwrap();
}

/// An old writer still changes a store that missed the takeover. The next
/// recovery sees that store, and must not believe it.
#[test]
fn an_old_writer_does_not_mislead_a_recovery() {
    let p = pools("mislead", 3);
    let stores = p.stores();
    let refs = || stores.iter().collect::<Vec<_>>();
    let mut old = ReplicatedLog::open(refs(), 2).unwrap();
    old.append(&record(0)).unwrap();
    // Seal this chunk everywhere: only the next one is in doubt.
    old.heal().unwrap();
    let mut new = ReplicatedLog::open_with(refs(), vec![false, true, true], 2).unwrap();
    let at = new.append(&record(1)).unwrap();
    // The old one loses store 1, and settles the log with what it sees.
    old.set_up(1, false).unwrap();
    let copy = stores[0].info(at.chunk).unwrap();
    assert!(copy.sealed && copy.records == 1);
    assert_eq!(new.append(&record(2)).unwrap().chunk, at.chunk);
    drop(new);
    let log = ReplicatedLog::open_with(refs(), vec![true, true, false], 2).unwrap();
    assert_eq!(seqs(&log), [0, 1, 2]);
}

/// Writers that take over from each other all the time.
#[test]
fn racing_writers() {
    let p = pools("race", 3);
    let stores = p.stores();
    let committed = std::sync::Mutex::new(Vec::new());
    let takeovers = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for w in 0..3u64 {
            let (stores, committed, takeovers) = (&stores, &committed, &takeovers);
            s.spawn(move || {
                let mut rng = Rng(w + 1);
                let mut seq = w << 32;
                for _ in 0..25 {
                    std::thread::sleep(std::time::Duration::from_millis(rng.below(200) as u64));
                    let mut log = match ReplicatedLog::open(stores.iter().collect(), 2) {
                        Ok(log) => log,
                        Err(Error::Fenced(_)) => continue,
                        Err(e) => panic!("{e}"),
                    };
                    takeovers.fetch_add(1, Ordering::Relaxed);
                    for _ in 0..rng.below(40) {
                        seq += 1;
                        match log.append(&record(seq)) {
                            Ok(at) => committed.lock().unwrap().push((at, seq)),
                            Err(Error::Fenced(_)) => break,
                            Err(e) => panic!("{e}"),
                        }
                    }
                }
            });
        }
    });
    let mut log = ReplicatedLog::open(stores.iter().collect(), 2).unwrap();
    let mut committed = committed.into_inner().unwrap();
    committed.sort();
    println!(
        "{} takeovers, {} records",
        takeovers.into_inner(),
        committed.len()
    );
    assert!(committed.len() > 20);
    for &(at, seq) in &committed {
        assert!(log.read(at).unwrap() == record(seq), "{at:?}");
    }
    let all = seqs(&log);
    assert_eq!(all.iter().collect::<BTreeSet<_>>().len(), all.len());
    for w in 0..3 {
        let own: Vec<_> = all.iter().filter(|&&s| s >> 32 == w).collect();
        assert!(own.windows(2).all(|p| p[0] < p[1]));
    }
    log.heal().unwrap();
    assert_identical(&stores);
}

/// Copying takes several records at a time, up to the size of an append.
#[test]
fn heals_large_records() {
    let p = pools("large", 2);
    let create = |p| ChunkStore::create(p, "s", Options::default()).unwrap();
    let stores: Vec<_> = p.pools.iter().map(create).collect();
    let mut log = ReplicatedLog::open(stores.iter().collect(), 2).unwrap();
    log.append(&vec![1; 3 << 20]).unwrap();
    let at = log.append(&vec![2; 15 << 20]).unwrap();
    // Seal the chunk.
    log.heal().unwrap();
    stores[1].delete(at.chunk).unwrap();
    // One copy is not enough: an error, not a gap.
    let refused = Error::NotEnoughCopies { have: 1, need: 2 };
    assert_eq!(log.read(at), Err(refused.clone()));
    assert_eq!(log.entries().next(), Some(Err(refused)));
    let report = log.heal().unwrap();
    assert_eq!((report.copied_chunks, report.failed_chunks), (1, vec![]));
    assert_identical(&stores);
}

#[test]
fn without_a_majority_nothing_is_committed() {
    let p = pools("minority", 3);
    let stores = p.stores();
    let mut log = ReplicatedLog::open(stores.iter().collect(), 2).unwrap();
    log.append(&record(0)).unwrap();
    log.set_up(0, false).unwrap();
    log.set_up(1, false).unwrap();
    let refused = Err(Error::NotEnoughCopies { have: 1, need: 2 });
    assert_eq!(log.append(&record(1)), refused);
    log.set_up(1, true).unwrap();
    log.append(&record(2)).unwrap();
    assert_eq!(seqs(&log), [0, 2]);
}

/// The writer died with a record in some of the stores only.
#[test]
fn a_new_writer_settles_the_end() {
    for holders in [&[0][..], &[2], &[0, 1]] {
        let p = pools("settle", 3);
        let stores = p.stores();
        let mut log = ReplicatedLog::open(stores.iter().collect(), 2).unwrap();
        let at = (0..5).map(|i| log.append(&record(i)).unwrap()).last();
        drop(log);
        for &i in holders {
            stores[i].append(at.unwrap().chunk, &record(5)).unwrap();
        }
        // The store that is away may be the only one that has the record:
        // it was not committed then, and it must not come back.
        let up = vec![false, true, true];
        let log = ReplicatedLog::open_with(stores.iter().collect(), up, 2).unwrap();
        let mut want: Vec<_> = (0..5).collect();
        if holders != [0] {
            want.push(5);
        }
        assert_eq!(seqs(&log), want, "{holders:?}");
        drop(log);
        let mut log = ReplicatedLog::open(stores.iter().collect(), 2).unwrap();
        assert_eq!(seqs(&log), want, "{holders:?}");
        log.heal().unwrap();
        assert_eq!(seqs(&log), want, "{holders:?}");
        assert_identical(&stores);
    }
}

#[test]
fn rot_is_read_around_then_repaired() {
    let p = pools("rot", 2);
    let stores = p.stores();
    let mut log = ReplicatedLog::open(stores.iter().collect(), 2).unwrap();
    let at: Vec<_> = (0..20).map(|i| log.append(&record(i)).unwrap()).collect();
    drop(log);
    drop(stores);
    // Damage one block of the first store, behind the back of ZFS.
    let object = {
        let s = ChunkStore::open(&p.pools[0], "s").unwrap();
        s.objset().sync();
        s.info(at[5].chunk).unwrap().object
    };
    let mut dva = None;
    let os = p.pools[0].open_objset("s").unwrap();
    os.traverse(0, |bp| {
        let b = &bp.bookmark;
        if (b.object, b.level, b.blkid) == (object, 0, at[5].offset / (16 << 10)) {
            dva = Some(bp.dvas[0].offset);
        }
        Visit::Continue
    })
    .unwrap();
    drop(os);
    let vdev = std::fs::OpenOptions::new()
        .write(true)
        .open(p.dir.path().join("vdev0"))
        .unwrap();
    vdev.write_all_at(&[0xde; 512], VDEV_LABEL_START_SIZE + dva.unwrap())
        .unwrap();
    // Forget what is in memory.
    let mut p = p;
    let name = p.pools[0].name().to_string();
    p.pools.remove(0).export().unwrap();
    let pool = Pool::import(&name, &[p.dir.path()]).unwrap();
    p.pools.insert(0, pool);

    let open = |i: usize| ChunkStore::open(&p.pools[i], "s").unwrap();
    let stores = [open(0), open(1)];
    assert!(!stores[0].verify(at[5].chunk).unwrap().is_empty());
    let mut log = ReplicatedLog::open(stores.iter().collect(), 2).unwrap();
    assert_eq!(seqs(&log), (0..20).collect::<Vec<_>>());
    let report = log.heal().unwrap();
    assert_eq!(report.repaired_ranges, 1, "{report:?}");
    assert!(stores[0].verify(at[5].chunk).unwrap().is_empty());
    assert_identical(&stores);
}

#[test]
fn trimmed_chunks_do_not_come_back() {
    let p = pools("trim", 3);
    let stores = p.stores();
    let mut log = ReplicatedLog::open(stores.iter().collect(), 2).unwrap();
    let at: Vec<_> = (0..60).map(|i| log.append(&record(i)).unwrap()).collect();
    log.set_up(0, false).unwrap();
    let first = at[40].chunk;
    log.trim(first).unwrap();
    let kept: Vec<_> = (0..60).filter(|&i| at[i as usize].chunk >= first).collect();
    assert_eq!(seqs(&log), kept);
    assert!(stores[0].chunks()[0] < first);
    log.set_up(0, true).unwrap();
    assert_eq!(seqs(&log), kept);
    assert_eq!(log.read(at[0]), Err(Error::NoChunk(at[0].chunk)));
    log.heal().unwrap();
    assert_identical(&stores);
    assert_eq!(stores[0].chunks()[0], first);
    assert!(stores[0].recreate_chunk(ChunkId(1)).is_err());
    // The stores remember, even all emptied.
    let end = ChunkId(at[59].chunk.0 + 1);
    assert!(matches!(
        log.trim(ChunkId(end.0 + 1)),
        Err(Error::Invalid(_))
    ));
    log.trim(end).unwrap();
    assert_eq!(seqs(&log), []);
    drop(log);
    drop(stores);
    let stores: Vec<_> = p
        .pools
        .iter()
        .map(|p| ChunkStore::open(p, "s").unwrap())
        .collect();
    let mut log = ReplicatedLog::open(stores.iter().collect(), 2).unwrap();
    assert!(log.append(b"next").unwrap().chunk >= end);
}

/// Stores come and go, writers crash halfway through an append, copies are
/// lost. Committed records are never lost, duplicated or reordered, and what
/// a reader has seen never changes.
#[test]
fn random_failures() {
    let seed = match std::env::var("ZFS_LOG_STORE_SEED") {
        Ok(s) => s.parse().unwrap(),
        Err(_) => u64::from(std::process::id()),
    };
    println!("ZFS_LOG_STORE_SEED={seed}");
    let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let p = pools("random", 3);
    let stores = p.stores();
    let refs = || stores.iter().collect::<Vec<_>>();
    let mut log = ReplicatedLog::open(refs(), 2).unwrap();
    let mut up = [true; 3];
    let mut zombie = None;
    // Position of each committed record, by number.
    let mut committed: Vec<(u64, Position)> = Vec::new();
    let mut unknown = BTreeSet::new();
    let mut seen: Vec<u64> = Vec::new();
    let mut trimmed = ChunkId(0);
    let mut next = 0;
    for step in 0..400 {
        match rng.below(20) {
            0..=9 => {
                match log.append(&record(next)) {
                    Ok(at) => committed.push((next, at)),
                    Err(Error::NotEnoughCopies { .. }) => {
                        unknown.insert(next);
                    }
                    Err(e) => panic!("step {step}: {e}"),
                }
                next += 1;
            }
            10..=12 => {
                let i = rng.below(3);
                up[i] = !up[i];
                log.set_up(i, up[i]).unwrap();
            }
            13..=14 => {
                // Another writer takes over. The old one crashed, and its last
                // append reached some stores, or it is only slow, and does not
                // know that it is replaced.
                zombie = (rng.below(2) == 0).then_some(log);
                let infos = |id| stores.iter().flat_map(move |s| s.info(id));
                let last = stores.iter().filter_map(|s| s.chunks().pop()).max();
                let tail = last.filter(|&id| infos(id).all(|i| !i.sealed));
                if let Some(id) = tail.filter(|_| zombie.is_none()) {
                    let end = infos(id).map(|i| i.len).max().unwrap();
                    for (s, _) in stores.iter().zip(up).filter(|(_, up)| *up) {
                        // An append only goes where the previous ones went.
                        if s.info(id).is_ok_and(|i| i.len == end) && rng.below(2) == 0 {
                            // If it does not fit, no writer would try.
                            let _ = s.append(id, &record(next));
                        }
                    }
                }
                unknown.insert(next);
                next += 1;
                // Another set of stores may be there for the next writer.
                up = [true; 3];
                up[rng.below(3)] = rng.below(2) == 0;
                log = ReplicatedLog::open_with(refs(), up.to_vec(), 2).unwrap();
            }
            15..=16 if up == [true; 3] => {
                assert_eq!(log.heal().unwrap().failed_chunks, []);
                assert_identical(&stores);
                // Now that every store has everything, one can lose a copy
                // and another one can go away. While a store is behind, two
                // copies are all there is, and losing one more is too much.
                let i = rng.below(3);
                let chunks = stores[i].chunks();
                if !chunks.is_empty() && rng.below(2) == 0 {
                    stores[i].delete(chunks[rng.below(chunks.len())]).unwrap();
                }
            }
            18 => {
                if let Some(old) = &mut zombie {
                    let i = rng.below(3);
                    let _ = old.set_up(i, rng.below(2) == 0);
                    old.append(&record(next)).unwrap_err();
                    next += 1;
                    old.trim(trimmed).unwrap_err();
                }
            }
            17 if up.iter().filter(|u| **u).count() >= 2 => {
                if let Some((_, at)) = committed.get(committed.len() / 3) {
                    trimmed = trimmed.max(at.chunk);
                    log.trim(trimmed).unwrap();
                }
            }
            _ => {}
        }
        if up.iter().filter(|u| **u).count() < 2 || step % 5 != 0 {
            continue;
        }
        let have = seqs(&log);
        assert!(have.windows(2).all(|w| w[0] < w[1]), "step {step}: order");
        let all: BTreeSet<_> = have.iter().copied().collect();
        for (seq, at) in &committed {
            assert_eq!(all.contains(seq), at.chunk >= trimmed, "step {step}: {seq}");
        }
        for seq in &have {
            let known = committed.iter().any(|(s, _)| s == seq);
            assert!(known || unknown.contains(seq));
        }
        // What was read before is still there, and nothing appeared between.
        let (Some(first), Some(last)) = (have.first(), seen.last()) else {
            seen = have;
            continue;
        };
        let before: Vec<_> = seen.iter().filter(|s| *s >= first).collect();
        let now: Vec<_> = have.iter().filter(|s| *s <= last).collect();
        assert_eq!(before, now, "step {step}: the past changed");
        seen = have;
    }
    assert!(committed.len() > 50);
}
