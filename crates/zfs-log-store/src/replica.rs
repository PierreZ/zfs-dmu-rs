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

use std::collections::BTreeSet;

use crate::store::{check_append, encode_all};
use crate::{ChunkId, ChunkStore, Error, Result, HEADER_LEN, MAX_APPEND};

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

/// An append-only log replicated on several [`ChunkStore`]s.
///
/// There must be only one `ReplicatedLog` at a time for a set of stores, and
/// nothing else may use these stores: nothing here stops a second writer.
pub struct ReplicatedLog<'s, 'pool> {
    stores: Vec<&'s ChunkStore<'pool>>,
    up: Vec<bool>,
    min_copies: usize,
    tail: Option<Tail>,
    /// The end of the log is not agreed on: recover it before an append.
    unsettled: bool,
}

impl<'s, 'pool> ReplicatedLog<'s, 'pool> {
    /// Open the log that `stores` hold together, all empty for a new one.
    /// Settles the end of the log if the previous writer crashed.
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
        let mut log = ReplicatedLog {
            stores,
            up,
            min_copies,
            tail: None,
            unsettled: true,
        };
        log.settle()?;
        Ok(log)
    }

    /// Stop using a store, or use it again. A store that comes back takes
    /// part in the next chunk; [`ReplicatedLog::heal`] gives it what it
    /// missed.
    pub fn set_up(&mut self, store: usize, up: bool) {
        if self.up[store] != up {
            self.up[store] = up;
            self.tail = None;
            self.unsettled = true;
            // If this fails, the next append tries again. Until then, the
            // end of the log cannot be read.
            let _ = self.settle();
        }
    }

    fn up(&self) -> Vec<usize> {
        (0..self.stores.len()).filter(|&i| self.up[i]).collect()
    }

    fn enough(&self, have: usize) -> Result<()> {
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
    /// the log or not once enough stores are back.
    pub fn append_batch(&mut self, records: &[&[u8]]) -> Result<Vec<Position>> {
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
        let stores = &self.stores;
        let acks: Vec<bool> = std::thread::scope(|s| {
            let append = |i: usize| {
                let store = stores[i];
                let done = store.append_raw(tail.id, tail.len, &raw);
                done.and_then(|()| store.sync(tail.id)).is_ok()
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
        self.enough(acked)?;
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
        members.retain(|&i| self.stores[i].create_chunks_from(id, 1).is_ok());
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

    /// The length of a chunk that `min_copies` stores sealed. It never
    /// changes again.
    fn settled_len(&self, id: ChunkId) -> Option<u64> {
        let sealed = self.sealed_lens(id);
        let votes = |len: u64| sealed.iter().filter(|&&l| l == len).count();
        sealed
            .iter()
            .copied()
            .find(|&l| votes(l) >= self.min_copies)
    }

    fn sealed_lens(&self, id: ChunkId) -> Vec<u64> {
        let infos = self.up().into_iter().map(|i| self.stores[i].info(id));
        infos
            .flatten()
            .filter(|i| i.sealed)
            .map(|i| i.len)
            .collect()
    }

    /// Make the stores agree on every chunk: seal, at the same length and in
    /// `min_copies` stores at least, those that are not settled.
    fn settle(&mut self) -> Result<()> {
        if !self.unsettled {
            return Ok(());
        }
        self.enough(self.up().len())?;
        for id in self.chunks() {
            if self.settled_len(id).is_none() {
                self.settle_chunk(id)?;
            }
        }
        self.unsettled = false;
        Ok(())
    }

    fn settle_chunk(&self, id: ChunkId) -> Result<()> {
        // A sealed copy was as long as the longest one that a majority had,
        // so it has all that is committed. If the seal was not finished,
        // finish it. Two different ones mean that two recoveries were
        // interrupted, each without the store of the other.
        let sealed: BTreeSet<u64> = self.sealed_lens(id).into_iter().collect();
        if sealed.len() > 1 {
            return Err(Error::Conflict(id));
        }
        let mut lens = Vec::new();
        for i in self.up() {
            match self.stores[i].info(id) {
                // The end of this copy is not known: it does not count.
                Ok(info) if info.frozen => {}
                Ok(info) => lens.push(info.len),
                Err(Error::NoChunk(_)) => lens.push(0),
                Err(_) => {}
            }
        }
        // Whatever is committed is in one of any `min_copies` stores. The
        // copies are prefixes of each other, so the longest has it all. The
        // records that were not committed are now: nobody was told otherwise.
        self.enough(lens.len())?;
        let len = sealed.first().or(lens.iter().max()).copied().unwrap_or(0);
        let copies = self.up().into_iter();
        let done = copies.filter(|&i| self.complete(i, id, len).is_ok());
        self.enough(done.count())
    }

    /// Give store `i` the whole of a chunk, and seal it.
    fn complete(&self, i: usize, id: ChunkId, len: u64) -> Result<()> {
        let store = self.stores[i];
        let mut have = match store.info(id) {
            Ok(info) if info.sealed && info.len == len => return Ok(()),
            // It has records that are not in the log, or an unknown end.
            // There is nothing to save in it: the other copies have it all.
            Ok(info) if info.sealed || info.frozen || info.len > len => {
                store.delete(id)?;
                store.recreate_chunk(id)?;
                0
            }
            Ok(info) => info.len,
            Err(Error::NoChunk(_)) => {
                store.recreate_chunk(id)?;
                0
            }
            Err(e) => return Err(e),
        };
        while have < len {
            let raw = self.fetch(id, have, len, Some(i))?;
            store.append_raw(id, have, &raw)?;
            have += raw.len() as u64;
        }
        store.seal(id)?;
        Ok(())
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
        let have = self.sealed_lens(id).len();
        let need = self.min_copies;
        match self.settled_len(id) {
            Some(len) => Ok(len),
            None if have >= need => Err(Error::Conflict(id)),
            None => Err(Error::NotEnoughCopies { have, need }),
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

    /// Delete every chunk before `first`. Durable in `min_copies` stores on
    /// return. The others follow in [`ReplicatedLog::heal`].
    pub fn trim(&mut self, first: ChunkId) -> Result<()> {
        if self.tail.as_ref().is_some_and(|t| t.id < first) {
            self.finish_tail()?;
        }
        let up = self.up().into_iter();
        let done = up.filter(|&i| self.stores[i].trim(first).is_ok()).count();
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
            self.stores[i].trim(first)?;
        }
        for id in self.chunks() {
            let Ok(len) = self.settle_again(id, &mut report) else {
                report.failed_chunks.push(id);
                continue;
            };
            let mut healthy = true;
            for i in self.up() {
                healthy &= self.heal_copy(i, id, len, &mut report).is_ok();
            }
            if !healthy {
                report.failed_chunks.push(id);
            }
        }
        Ok(report)
    }

    /// The length of a chunk, settled again if so many copies were lost that
    /// it no longer is.
    fn settle_again(&self, id: ChunkId, report: &mut HealReport) -> Result<u64> {
        if let Some(len) = self.settled_len(id) {
            return Ok(len);
        }
        let mut lost = self.up();
        lost.retain(|&i| self.stores[i].info(id).is_err());
        self.settle_chunk(id)?;
        lost.retain(|&i| self.stores[i].info(id).is_ok());
        report.copied_chunks += lost.len() as u64;
        self.settled_len(id).ok_or(Error::Conflict(id))
    }

    fn heal_copy(&self, i: usize, id: ChunkId, len: u64, report: &mut HealReport) -> Result<()> {
        let store = self.stores[i];
        let good = |s: &ChunkStore| s.info(id).is_ok_and(|i| i.sealed && i.len == len);
        if !good(store) {
            self.complete(i, id, len)?;
            report.copied_chunks += 1;
            return Ok(());
        }
        for range in store.verify(id)? {
            let mut raw = Vec::new();
            while range.start + (raw.len() as u64) < range.end {
                let at = range.start + raw.len() as u64;
                raw.extend(self.fetch(id, at, range.end, Some(i))?);
            }
            store.repair(id, range.start, &raw)?;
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
