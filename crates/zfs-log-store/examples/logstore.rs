//! An append-only log store on the DMU (see `docs/log-store.md`).
//!
//! 1. a log made of chunks: append, roll to the next chunk when one is full,
//!    trim the oldest;
//! 2. the cost of a durable append: one intent log write, versus a whole
//!    transaction group;
//! 3. group commit: more writers share the log writes;
//! 4. write amplification: the bytes that reach the disk for each byte
//!    appended;
//! 5. a crash: a child process is killed after a sync, before its
//!    transaction group reached the disk. Opening the store finds the
//!    records again;
//! 6. three copies: a log on three pools goes on when one of them is away,
//!    and heals it when it is back. A new writer takes over from the first.
//!
//! ```text
//! zfs-dmu-logstore
//! ```

use std::collections::VecDeque;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use zfs_dmu::Pool;
use zfs_log_store::{ChunkId, ChunkStore, Error, Options, ReplicatedLog, Result};

/// The layer above a chunk store, reduced to the minimum: a queue of chunks.
struct Log<'s, 'pool> {
    store: &'s ChunkStore<'pool>,
    chunks: VecDeque<ChunkId>,
    /// Chunks created ahead: rolling does not wait for a creation.
    spare: Vec<ChunkId>,
}

impl Log<'_, '_> {
    fn append(&mut self, record: &[u8]) -> Result<(ChunkId, u64)> {
        if let Some(&c) = self.chunks.back() {
            match self.store.append(c, record) {
                Err(Error::ChunkFull(_)) => self.store.seal(c)?,
                r => return Ok((c, r?)),
            };
        }
        if self.spare.is_empty() {
            self.spare = self.store.create_chunks(8)?;
            self.spare.reverse();
        }
        let c = self.spare.pop().unwrap();
        self.chunks.push_back(c);
        Ok((c, self.store.append(c, record)?))
    }

    fn trim(&mut self, keep: usize) -> Result<()> {
        while self.chunks.len() > keep {
            self.store.delete(self.chunks.pop_front().unwrap())?;
        }
        Ok(())
    }
}

fn rolling(pool: &Pool) -> Result<()> {
    println!("== 1. a log made of chunks");
    let options = Options {
        chunk_capacity: 1 << 20,
        ..Options::default()
    };
    let store = ChunkStore::create(pool, "rolling", options)?;
    let mut log = Log {
        store: &store,
        chunks: VecDeque::new(),
        spare: Vec::new(),
    };
    for i in 0..50_000 {
        log.append(
            format!("event {i:06}: something happened, and we want to remember it").as_bytes(),
        )?;
    }
    for &c in &log.chunks {
        let i = store.info(c)?;
        let state = if i.sealed { "sealed" } else { "open" };
        println!(
            "  chunk {c}: {:>5} records, {:>7} bytes, {state}",
            i.records, i.len
        );
    }
    log.trim(2)?;
    let oldest = log.chunks[0];
    let (_, first) = store.records(oldest, 0)?.next().unwrap()?;
    println!(
        "  trimmed to 2 chunks: the log now starts at {:?}\n",
        String::from_utf8_lossy(&first)
    );
    Ok(())
}

fn latency(pool: &Pool) -> Result<()> {
    println!("== 2. the cost of a durable 4 KiB append (one writer)");
    let store = ChunkStore::create(pool, "latency", Options::default())?;
    let c = store.create_chunk()?;
    let record = [0x5a; 4096];
    store.append(c, &record)?;
    store.sync(c)?; // the first sync creates the log chain, in a txg

    let run = |n: u32, durable: &dyn Fn() -> Result<()>| -> Result<(Duration, Duration)> {
        let mut t = Vec::new();
        for _ in 0..n {
            let start = Instant::now();
            store.append(c, &record)?;
            durable()?;
            t.push(start.elapsed());
        }
        t.sort();
        Ok((t[t.len() / 2], t[t.len() * 99 / 100]))
    };
    let (p50, p99) = run(300, &|| {
        store.objset().sync();
        Ok(())
    })?;
    println!("  waiting for the txg:    p50 {p50:>9.1?}  p99 {p99:>9.1?}");
    let (p50, p99) = run(2000, &|| store.sync(c).map(|_| ()))?;
    println!("  ChunkStore::sync (ZIL): p50 {p50:>9.1?}  p99 {p99:>9.1?}");
    let (p50, p99) = run(2000, &|| Ok(()))?;
    println!("  not durable yet:        p50 {p50:>9.1?}  p99 {p99:>9.1?}\n");
    Ok(())
}

fn group_commit(pool: &Pool) -> Result<()> {
    println!("== 3. writers with a chunk each, every 4 KiB append synced");
    let store = ChunkStore::create(pool, "group", Options::default())?;
    for writers in [1, 4, 16] {
        let chunks = store.create_chunks(writers)?;
        store.append(chunks[0], b"warm up")?;
        store.sync(chunks[0])?;
        let each = 1000;
        let start = Instant::now();
        std::thread::scope(|s| {
            let threads: Vec<_> = chunks
                .iter()
                .map(|&c| {
                    let store = &store;
                    s.spawn(move || -> Result<()> {
                        for _ in 0..each {
                            store.append(c, &[0x5a; 4096])?;
                            store.sync(c)?;
                        }
                        Ok(())
                    })
                })
                .collect();
            threads.into_iter().try_for_each(|t| t.join().unwrap())
        })?;
        let rate = (writers * each) as f64 / start.elapsed().as_secs_f64();
        println!("  {writers:>2} writers: {rate:>7.0} durable appends/s");
    }
    println!();
    Ok(())
}

fn amplification(pool: &Pool) -> Result<()> {
    println!("== 4. bytes written to the disk per byte appended, every append synced");
    let written = || -> Result<u64> {
        pool.sync();
        let tree = pool.vdev_tree()?;
        Ok(tree.leaves().iter().map(|v| v.bytes_written).sum())
    };
    // Compression must not hide anything: xorshift noise.
    let mut x = 0x9e37_79b9_7f4a_7c15_u64;
    let mut noise = Vec::new();
    while noise.len() < 1 << 20 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        noise.extend_from_slice(&x.to_le_bytes());
    }
    let store = ChunkStore::create(pool, "amplification", Options::default())?;
    for kib in [4, 64, 256, 1000] {
        let c = store.create_chunk()?;
        store.append(c, b"warm up")?;
        store.sync(c)?;
        let before = written()?;
        let record = &noise[..kib << 10];
        let n = (16 << 20) / record.len();
        for _ in 0..n {
            store.append(c, record)?;
            store.sync(c)?;
        }
        let ratio = (written()? - before) as f64 / (n * record.len()) as f64;
        println!("  {kib:>4} KiB appends: {ratio:.2}");
        store.delete(c)?;
    }
    println!();
    Ok(())
}

fn crash_child(dir: &Path) -> Result<()> {
    let vdev = Pool::create_file_vdev(dir.join("crash"), 256 << 20)?;
    let pool = Pool::create("logstore-crash", &[vdev])?;
    let store = ChunkStore::create(&pool, "store", Options::default())?;
    let c = store.create_chunk()?;
    store.append(c, b"record 0")?;
    store.sync(c)?;
    store.objset().sync();
    for i in 1..=1000 {
        store.append(c, format!("record {i}").as_bytes())?;
    }
    store.sync(c)?;
    println!(
        "  [child] 1001 records synced, last txg on disk is {}: aborting",
        pool.last_synced_txg()
    );
    std::process::abort();
}

fn crash(dir: &Path) -> Result<()> {
    println!("== 5. a crash");
    let status = Command::new(std::env::current_exe().unwrap())
        .arg("--crash-child")
        .arg(dir)
        .status()
        .unwrap();
    println!("  child died: {status}");
    let pool = Pool::import("logstore-crash", &[dir])?;
    let start = Instant::now();
    let store = ChunkStore::open(&pool, "store")?;
    let took = start.elapsed();
    let r = store.recovery();
    println!(
        "  opened in {took:.1?}: {} log records replayed, {} records found past the checkpoint",
        r.replayed_log_records, r.recovered_records
    );
    let c = store.chunks()[0];
    let records = store.records(c, 0)?.collect::<Result<Vec<_>>>()?;
    println!(
        "  chunk {c} has {} records, the last one is {:?}",
        records.len(),
        String::from_utf8_lossy(&records.last().unwrap().1)
    );
    assert_eq!(records.len(), 1001);
    drop(store);
    Ok(pool.destroy()?)
}

fn replication(dir: &Path) -> Result<()> {
    println!("== 6. three copies, two needed to commit");
    let mut pools = Vec::new();
    for i in 0..3 {
        let vdev = Pool::create_file_vdev(dir.join(format!("replica{i}")), 512 << 20)?;
        pools.push(Pool::create(&format!("logstore-replica{i}"), &[vdev])?);
    }
    let options = Options {
        chunk_capacity: 4 << 20,
        ..Options::default()
    };
    let mut stores = Vec::new();
    for pool in &pools {
        stores.push(ChunkStore::create(pool, "store", options)?);
    }
    let mut log = ReplicatedLog::open(stores.iter().collect(), 2)?;
    let run = |log: &mut ReplicatedLog, what: &str| -> Result<()> {
        let mut t = Vec::new();
        for _ in 0..1500 {
            let start = Instant::now();
            log.append(&[0x5a; 4096])?;
            t.push(start.elapsed());
        }
        t.sort();
        let (p50, p99) = (t[t.len() / 2], t[t.len() * 99 / 100]);
        println!("  {what:<22} p50 {p50:>9.1?}  p99 {p99:>9.1?}");
        Ok(())
    };
    run(&mut log, "4 KiB, 3 stores:")?;
    log.set_up(1, false)?;
    run(&mut log, "4 KiB, store 1 away:")?;
    log.set_up(1, true)?;
    let start = Instant::now();
    let report = log.heal()?;
    println!(
        "  store 1 is back: {} chunks copied in {:.1?}",
        report.copied_chunks,
        start.elapsed()
    );
    let mut blocks = 0;
    for id in stores[0].chunks() {
        let sums = stores[0].block_sums(id)?;
        blocks += sums.blocks();
        for s in &stores[1..] {
            assert_eq!(sums.diff(&s.block_sums(id)?)?, []);
        }
    }
    println!("  the {blocks} blocks have the same checksums in the 3 pools");
    assert_eq!(log.entries().filter(|e| e.is_ok()).count(), 3000);
    let start = Instant::now();
    let mut new = ReplicatedLog::open(stores.iter().collect(), 2)?;
    println!("  a second writer took over in {:.1?}", start.elapsed());
    new.append(b"from the new writer")?;
    let refused = log.append(b"from the old writer").unwrap_err();
    println!("  the first one is refused: {refused}");
    drop((log, new));
    drop(stores);
    for pool in pools {
        pool.destroy()?;
    }
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() == 3 && args[1] == "--crash-child" {
        return crash_child(Path::new(&args[2]));
    }
    let dir = tempfile::tempdir().unwrap();
    let vdev = Pool::create_file_vdev(dir.path().join("vdev"), 1 << 30)?;
    let pool = Pool::create("logstore", &[vdev])?;
    rolling(&pool)?;
    latency(&pool)?;
    group_commit(&pool)?;
    amplification(&pool)?;
    pool.destroy()?;
    crash(dir.path())?;
    println!();
    replication(dir.path())
}
