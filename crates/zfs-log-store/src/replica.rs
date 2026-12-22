//! One log on several chunk stores.
//!
//! The log is the chunks of the stores, in the order of their ids. Every
//! store has the same chunks, with the same bytes. A record is *committed*
//! once `min_copies` stores, a majority, have it on disk.
//!
//! Chunks make failures simple. When a store misses an append, the log seals
//! the chunk where it is and goes on with a new chunk. So only the last chunk
//! ever needs an agreement on its length, and everything before it is
//! immutable: repairing a copy is only copying bytes.
//!
//! Each writer takes an *epoch*, greater than the previous ones, and records
//! it in the stores before anything else. They refuse the changes of older
//! writers from then on. A chunk keeps the epoch of the writer that created or
//! sealed it, so that a store that missed a change of writer cannot mislead
//! the next one: what a later writer did always wins.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::store::{check_append, encode_all};
use crate::{ChunkId, ChunkInfo, ChunkStore, Error, Result, HEADER_LEN, MAX_APPEND};

/// Copy a chunk in appends of about this size.
const COPY_BATCH: usize = 4 << 20;

/// Where a record is in a [`ReplicatedLog`]. Later records are greater.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Position {
    /// The chunk.
    pub chunk: ChunkId,
    /// Offset in the chunk.
    pub offset: u64,
}

/// What [`ReplicatedLog::heal`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HealReport {
    /// Damaged ranges written back in place, from another copy.
    pub repaired_ranges: u64,
    /// Copies of chunks that were missing or wrong, and were written again.
    pub copied_chunks: u64,
    /// Chunks that no set of replicas could heal completely.
    pub failed_chunks: Vec<ChunkId>,
}

/// The chunk that takes the appends.
struct Tail {
    id: ChunkId,
    len: u64,
    /// Indexes of the stores that have all of it.
    members: Vec<usize>,
}

/// The final length of a chunk, and the epoch of the writer that chose it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Seal {
    epoch: u64,
    len: u64,
}

/// An append-only log replicated on several [`ChunkStore`]s.
///
/// Opening the log takes it over: the previous `ReplicatedLog` on these
/// stores, if there is still one, fails with [`Error::Fenced`] from its next
/// change on. Nothing else may change these stores.
pub struct ReplicatedLog<'s, 'pool> {
    stores: Vec<&'s ChunkStore<'pool>>,
    up: Vec<bool>,
    min_copies: usize,
    tail: Option<Tail>,
    /// The end of the log is not agreed on: recover it before an append.
    unsettled: bool,
    /// Sealing a chunk failed halfway. An epoch seals a chunk at one length
    /// only, so trying again takes a new one.
    halfway: bool,
    epoch: u64,
    /// Whether each store has recorded this epoch.
    held: Vec<bool>,
    /// Epoch of the writer that took over, or zero.
    fenced: AtomicU64,
}

impl<'s, 'pool> ReplicatedLog<'s, 'pool> {
    /// Open the log that `stores` hold together, all empty for a new one.
    /// Takes over from the previous writer, and settles the end of the log.
    ///
    /// Fails with [`Error::Fenced`] if another writer does the same at the
    /// same time. It may be that both fail: try again after a random delay.
    ///
    /// `min_copies` must be a majority of the stores, so that any two sets of
    /// that many stores share one. It must be the same every time.
    pub fn open(stores: Vec<&'s ChunkStore<'pool>>, min_copies: usize) -> Result<Self> {
        let up = vec![true; stores.len()];
        Self::open_with(stores, up, min_copies)
    }

    /// Like [`ReplicatedLog::open`], but without the stores where `up` is
    /// false. They must be listed all the same.
    pub fn open_with(
        stores: Vec<&'s ChunkStore<'pool>>,
        up: Vec<bool>,
        min_copies: usize,
    ) -> Result<Self> {
        if min_copies * 2 <= stores.len() || min_copies > stores.len() || up.len() != stores.len() {
            return Err(Error::Invalid(
                "min_copies must be a majority of the stores",
            ));
        }
        if stores.windows(2).any(|w| w[0].options() != w[1].options()) {
            return Err(Error::Invalid("the stores have different options"));
        }
        // A previous writer has its epoch in `min_copies` stores, so in one
        // of these at least.
        let in_use = stores.iter().zip(&up).filter(|(_, &up)| up);
        let last = in_use.map(|(s, _)| s.epoch()).max().unwrap_or(0);
        let mut log = ReplicatedLog {
            epoch: last + 1,
            held: vec![false; stores.len()],
            fenced: AtomicU64::new(0),
            stores,
            up,
            min_copies,
            tail: None,
            unsettled: true,
            halfway: false,
        };
        log.enough(log.up().len())?;
        for i in log.up() {
            match log.take(i) {
                Err(e @ Error::Fenced(_)) => return Err(e),
                Err(_) => log.up[i] = false,
                Ok(()) => {}
            }
        }
        log.settle()?;
        Ok(log)
    }

    /// The number of this writer: greater than that of any previous one.
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Fence off the previous writers from store `i`.
    fn take(&mut self, i: usize) -> Result<()> {
        if !self.held[i] {
            self.stores[i].fence(self.epoch)?;
            self.held[i] = true;
        }
        Ok(())
    }

    /// Take a new epoch, greater than `above`, if the stores still have the
    /// current one.
    fn renew(&mut self, above: u64) -> Result<()> {
        let mut current = self.up();
        current.retain(|&i| self.held[i] && self.stores[i].epoch() == self.epoch);
        if current.len() < self.min_copies {
            let other = self.up().into_iter().map(|i| self.stores[i].epoch());
            if let Some(epoch) = other.max().filter(|&e| e > self.epoch) {
                self.fenced.store(epoch, Ordering::Relaxed);
            }
            return self.enough(current.len());
        }
        self.epoch = self.epoch.max(above) + 1;
        self.held.fill(false);
        for i in self.up() {
            match self.take(i) {
                Err(Error::Fenced(epoch)) => {
                    self.fenced.store(epoch, Ordering::Relaxed);
                    return Err(Error::Fenced(epoch));
                }
                Err(_) => self.up[i] = false,
                Ok(()) => {}
            }
        }
        Ok(())
    }

    /// Change store `i`, unless another writer took over. Every change goes
    /// through this.
    fn change<T>(&self, i: usize, f: impl FnOnce(&ChunkStore) -> Result<T>) -> Result<T> {
        let done = self.stores[i].at_epoch(self.epoch, f);
        if let Err(Error::Fenced(epoch)) = done {
            self.fenced.store(epoch, Ordering::Relaxed);
        }
        done
    }

    fn check_not_fenced(&self) -> Result<()> {
        match self.fenced.load(Ordering::Relaxed) {
            0 => Ok(()),
            epoch => Err(Error::Fenced(epoch)),
        }
    }

    /// Stop using a store, or use it again. A store that comes back takes
    /// part in the next chunk; [`ReplicatedLog::heal`] gives it what it
    /// missed.
    ///
    /// If this fails, the store stays out of use.
    pub fn set_up(&mut self, store: usize, up: bool) -> Result<()> {
        if self.up[store] != up {
            if up {
                self.check_not_fenced()?;
                match self.take(store) {
                    // Someone tried to take the log over, and only got here.
                    Err(Error::Fenced(epoch)) => {
                        self.tail = None;
                        self.unsettled = true;
                        self.renew(epoch)?;
                        self.take(store)?;
                    }
                    r => r?,
                }
            }
            self.up[store] = up;
            self.tail = None;
            self.unsettled = true;
            // If this fails, the next append tries again. Until then, the
            // end of the log cannot be read.
            let _ = self.settle();
        }
        Ok(())
    }

    fn up(&self) -> Vec<usize> {
        (0..self.stores.len()).filter(|&i| self.up[i]).collect()
    }

    fn enough(&self, have: usize) -> Result<()> {
        self.check_not_fenced()?;
        if have < self.min_copies {
            let need = self.min_copies;
            return Err(Error::NotEnoughCopies { have, need });
        }
        Ok(())
    }

    /// Append one record. See [`ReplicatedLog::append_batch`].
    pub fn append(&mut self, record: &[u8]) -> Result<Position> {
        Ok(self.append_batch(&[record])?[0])
    }

    /// Append records next to each other, and return their positions. They
    /// are committed on return: on disk in `min_copies` stores at least.
    ///
    /// After [`Error::NotEnoughCopies`] nobody knows: the records may be in
    /// the log or not once enough stores are back. After [`Error::Fenced`]
    /// neither, but the new writer knows.
    pub fn append_batch(&mut self, records: &[&[u8]]) -> Result<Vec<Position>> {
        self.check_not_fenced()?;
        let size = check_append(records)? as u64;
        let capacity = self.stores[0].options().chunk_capacity;
        if size > capacity {
            return Err(Error::Invalid("the append is larger than a chunk"));
        }
        if self.tail.as_ref().is_some_and(|t| t.len + size > capacity) {
            self.finish_tail()?;
        }
        self.settle()?;
        let tail = match self.tail.take() {
            Some(t) => t,
            None => self.new_tail()?,
        };
        let mut raw = Vec::new();
        let offsets = encode_all(&mut raw, tail.id, tail.len, records);
        let log = &*self;
        let acks: Vec<bool> = std::thread::scope(|s| {
            let append = |i: usize| {
                let done = log.change(i, |s| s.append_raw(tail.id, tail.len, &raw));
                // If another writer takes over before this, it finds the
                // records in the store.
                done.and_then(|()| log.stores[i].sync(tail.id)).is_ok()
            };
            let (first, others) = tail.members.split_first().unwrap();
            let others: Vec<_> = others.iter().map(|&i| s.spawn(move || append(i))).collect();
            let mut acks = vec![append(*first)];
            acks.extend(others.into_iter().map(|t| t.join().unwrap_or(false)));
            acks
        });
        let acked = acks.iter().filter(|&&a| a).count();
        if acked < tail.members.len() {
            self.unsettled = true;
        }
        if acked < self.min_copies {
            self.enough(acked)?;
        }
        let chunk = tail.id;
        if !self.unsettled {
            let len = tail.len + size;
            self.tail = Some(Tail { len, ..tail });
        } else {
            // The records are committed, whether this works or not. If not,
            // the next append tries again.
            let _ = self.settle();
        }
        let position = |offset| Position { chunk, offset };
        Ok(offsets.into_iter().map(position).collect())
    }

    /// Seal the last chunk: the next append goes to a new one.
    fn finish_tail(&mut self) -> Result<()> {
        if self.tail.take().is_some() {
            self.unsettled = true;
        }
        self.settle()
    }

    fn new_tail(&mut self) -> Result<Tail> {
        let up = self.up();
        let id = up.iter().map(|&i| self.stores[i].next_chunk()).max();
        let id = id.unwrap_or(ChunkId(0));
        let mut members = up;
        members.retain(|&i| self.change(i, |s| s.create_chunks_from(id, 1)).is_ok());
        if members.len() < self.min_copies {
            // Some stores have the chunk: seal it before going on.
            self.unsettled = true;
        }
        self.enough(members.len())?;
        let len = 0;
        Ok(Tail { id, len, members })
    }

    /// The first chunk of the log: older ones are trimmed.
    pub fn first_chunk(&self) -> ChunkId {
        let first = self.up().into_iter().map(|i| self.stores[i].first_chunk());
        first.max().unwrap_or(ChunkId(0))
    }

    /// The chunks that the stores in use have, trimmed ones excluded.
    fn chunks(&self) -> BTreeSet<ChunkId> {
        let first = self.first_chunk();
        let all = self.up().into_iter().flat_map(|i| self.stores[i].chunks());
        all.filter(|&id| id >= first).collect()
    }

    /// The seal of a chunk, if `min_copies` stores have the same one, of the
    /// same epoch. The length never changes again.
    fn settled(&self, id: ChunkId) -> Option<Seal> {
        let (seal, votes) = self.most_common_seal(id)?;
        (votes >= self.min_copies).then_some(seal)
    }

    fn most_common_seal(&self, id: ChunkId) -> Option<(Seal, usize)> {
        let infos = self.up().into_iter().map(|i| self.stores[i].info(id));
        let sealed = infos.flatten().filter(|i| i.sealed);
        let seals = sealed.map(|ChunkInfo { epoch, len, .. }| Seal { epoch, len });
        let seals: Vec<Seal> = seals.collect();
        let votes = |s: &Seal| seals.iter().filter(|&o| o == s).count();
        seals.iter().map(|s| (*s, votes(s))).max_by_key(|&(_, v)| v)
    }

    /// Make the stores agree on every chunk: seal, at the same length and in
    /// `min_copies` stores at least, those that are not settled.
    fn settle(&mut self) -> Result<()> {
        if !self.unsettled {
            return Ok(());
        }
        self.enough(self.up().len())?;
        if self.halfway {
            self.renew(0)?;
            self.halfway = false;
        }
        for id in self.chunks() {
            if self.settled(id).is_none() {
                self.settle_chunk(id)?;
            }
        }
        self.unsettled = false;
        Ok(())
    }

    /// Choose the length of a chunk, and seal it in `min_copies` stores at
    /// least.
    fn settle_chunk(&mut self, id: ChunkId) -> Result<Seal> {
        // Epoch, sealed or not, length.
        let mut copies = Vec::new();
        for i in self.up() {
            match self.stores[i].info(id) {
                // The end of this copy is not known: it does not count.
                Ok(info) if info.frozen => {}
                Ok(info) => copies.push((info.epoch, info.sealed, info.len)),
                Err(Error::NoChunk(_)) => copies.push((0, false, 0)),
                Err(_) => {}
            }
        }
        // Whatever is committed or settled is in one of any `min_copies`
        // stores, and none of them takes changes from older writers any more.
        // The last writer that touched the chunk knew what was settled before
        // it: only its copies matter. If it sealed one, that length may be
        // settled. If not, the longest has all that it committed. The records
        // that it did not commit are now: nobody was told otherwise.
        self.enough(copies.len())?;
        let (_, _, len) = copies.into_iter().max().unwrap_or_default();
        let epoch = self.epoch;
        let seal = Seal { epoch, len };
        self.halfway = true;
        let up = self.up().into_iter();
        let done = up.filter(|&i| self.complete(i, id, seal).is_ok()).count();
        self.enough(done)?;
        self.halfway = false;
        Ok(seal)
    }

    /// Give store `i` the whole of a chunk, and seal it.
    fn complete(&self, i: usize, id: ChunkId, seal: Seal) -> Result<()> {
        let Seal { epoch, len } = seal;
        let mut have = match self.stores[i].info(id) {
            Ok(info) if info.sealed && info.len == len => len,
            // It has records that are not in the log, or an unknown end.
            // There is nothing to save in it: the other copies have it all.
            Ok(info) if info.sealed || info.frozen || info.len > len => {
                self.change(i, |s| {
                    s.delete(id)?;
                    s.recreate_chunk(id)
                })?;
                0
            }
            Ok(info) => info.len,
            Err(Error::NoChunk(_)) => {
                self.change(i, |s| s.recreate_chunk(id))?;
                0
            }
            Err(e) => return Err(e),
        };
        while have < len {
            let raw = self.fetch(id, have, len, Some(i))?;
            self.change(i, |s| s.append_raw(id, have, &raw))?;
            have += raw.len() as u64;
        }
        self.change(i, |s| s.seal_at(id, epoch).map(|_| ()))
    }

    /// Whole records of a chunk from offset `at`, some or all up to `len`,
    /// each from the first store that can read it.
    fn fetch(&self, id: ChunkId, at: u64, len: u64, not: Option<usize>) -> Result<Vec<u8>> {
        let mut raw = Vec::new();
        while at + (raw.len() as u64) < len && raw.len() < COPY_BATCH {
            let offset = at + raw.len() as u64;
            let record = self.read_from(id, offset, not)?;
            if !raw.is_empty() && raw.len() + HEADER_LEN + record.len() > MAX_APPEND {
                break;
            }
            encode_all(&mut raw, id, at, &[&record]);
        }
        Ok(raw)
    }

    fn read_from(&self, id: ChunkId, offset: u64, not: Option<usize>) -> Result<Vec<u8>> {
        let mut err = Error::NoRecord(id, offset);
        for i in self.up() {
            if Some(i) == not {
                continue;
            }
            match self.stores[i].read(id, offset) {
                Ok(record) => return Ok(record),
                // A store that misses the record says less than one that
                // has it and cannot read it.
                Err(Error::NoRecord(..) | Error::NoChunk(_)) => {}
                Err(e) => err = e,
            }
        }
        Err(err)
    }

    /// Where the log ends in a chunk. An error if the chunk is not in the
    /// log, or if too few copies are left to know.
    fn end_of(&self, id: ChunkId) -> Result<u64> {
        match &self.tail {
            Some(t) if t.id == id => return Ok(t.len),
            _ if !self.chunks().contains(&id) => return Err(Error::NoChunk(id)),
            _ => {}
        }
        let need = self.min_copies;
        match self.most_common_seal(id) {
            Some((seal, votes)) if votes >= need => Ok(seal.len),
            other => {
                let have = other.map_or(0, |(_, votes)| votes);
                Err(Error::NotEnoughCopies { have, need })
            }
        }
    }

    /// Read the record at a position, from the first store that has it
    /// intact.
    pub fn read(&self, at: Position) -> Result<Vec<u8>> {
        if at.offset >= self.end_of(at.chunk)? {
            return Err(Error::NoRecord(at.chunk, at.offset));
        }
        self.read_from(at.chunk, at.offset, None)
    }

    /// Iterate over the committed records, oldest first. It ends after the
    /// first error.
    pub fn entries(&self) -> Entries<'_, 's, 'pool> {
        Entries {
            log: self,
            chunks: self.chunks().into_iter().collect::<Vec<_>>().into_iter(),
            at: None,
            failed: false,
        }
    }

    /// Delete every chunk before `first`, which is at most the one after the
    /// last. Durable in `min_copies` stores on return. The others follow in
    /// [`ReplicatedLog::heal`]. If this fails, it may still happen later.
    pub fn trim(&mut self, first: ChunkId) -> Result<()> {
        self.check_not_fenced()?;
        if self.tail.as_ref().is_some_and(|t| t.id < first) {
            self.finish_tail()?;
        }
        self.settle()?;
        // The stores may not all know the writers that came after this one.
        // This one can only delete what it knows.
        let last = self.chunks().pop_last();
        if first > last.map_or(self.first_chunk(), |id| ChunkId(id.0 + 1)) {
            return Err(Error::Invalid("trim past the end of the log"));
        }
        let up = self.up().into_iter();
        let done = up
            .filter(|&i| self.change(i, |s| s.trim(first)).is_ok())
            .count();
        self.enough(done)
    }

    /// Bring every store in use up to date with the others: trims it missed,
    /// chunks it does not have or has wrong, and damaged blocks. The chunk
    /// that takes appends is sealed first.
    ///
    /// This reads every copy of every chunk, but what ZFS has in memory is
    /// not read from the disks: run [`Pool::scrub`](zfs_dmu::Pool::scrub) on
    /// the pools first to find all the damage.
    pub fn heal(&mut self) -> Result<HealReport> {
        self.finish_tail()?;
        let first = self.first_chunk();
        let mut report = HealReport::default();
        for i in self.up() {
            self.change(i, |s| s.trim(first))?;
        }
        for id in self.chunks() {
            let Ok(seal) = self.settle_again(id, &mut report) else {
                report.failed_chunks.push(id);
                continue;
            };
            let mut healthy = true;
            for i in self.up() {
                healthy &= self.heal_copy(i, id, seal, &mut report).is_ok();
            }
            if !healthy {
                report.failed_chunks.push(id);
            }
        }
        self.check_not_fenced()?;
        Ok(report)
    }

    /// The seal of a chunk, settled again if so many copies were lost that it
    /// no longer is.
    fn settle_again(&mut self, id: ChunkId, report: &mut HealReport) -> Result<Seal> {
        if let Some(seal) = self.settled(id) {
            return Ok(seal);
        }
        if self.halfway {
            self.renew(0)?;
            self.halfway = false;
        }
        let mut lost = self.up();
        lost.retain(|&i| self.stores[i].info(id).is_err());
        let seal = self.settle_chunk(id)?;
        lost.retain(|&i| self.stores[i].info(id).is_ok());
        report.copied_chunks += lost.len() as u64;
        Ok(seal)
    }

    fn heal_copy(&self, i: usize, id: ChunkId, seal: Seal, report: &mut HealReport) -> Result<()> {
        let store = self.stores[i];
        let same = |s: &ChunkStore| s.info(id).is_ok_and(|i| i.sealed && i.len == seal.len);
        let copied = !same(store);
        self.complete(i, id, seal)?;
        if copied {
            report.copied_chunks += 1;
            return Ok(());
        }
        for range in store.verify(id)? {
            let mut raw = Vec::new();
            while range.start + (raw.len() as u64) < range.end {
                let at = range.start + raw.len() as u64;
                raw.extend(self.fetch(id, at, range.end, Some(i))?);
            }
            self.change(i, |s| s.repair(id, range.start, &raw))?;
            report.repaired_ranges += 1;
        }
        Ok(())
    }
}

/// Iterator over the records of a log, see [`ReplicatedLog::entries`].
pub struct Entries<'l, 's, 'pool> {
    log: &'l ReplicatedLog<'s, 'pool>,
    chunks: std::vec::IntoIter<ChunkId>,
    at: Option<Position>,
    failed: bool,
}

impl Iterator for Entries<'_, '_, '_> {
    type Item = Result<(Position, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        loop {
            if let Some(at) = self.at {
                match self.log.read(at) {
                    Ok(r) => {
                        let offset = at.offset + (HEADER_LEN + r.len()) as u64;
                        self.at = Some(Position { offset, ..at });
                        return Some(Ok((at, r)));
                    }
                    // The end of the chunk.
                    Err(Error::NoRecord(id, offset)) if self.log.end_of(id) == Ok(offset) => {}
                    Err(e) => {
                        self.failed = true;
                        return Some(Err(e));
                    }
                }
            }
            let chunk = self.chunks.next()?;
            self.at = Some(Position { chunk, offset: 0 });
        }
    }
}
