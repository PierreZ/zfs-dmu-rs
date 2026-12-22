use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

use zfs_dmu::{ObjectType, Objset, Pool, OBJECT_END, ROOT_ZAP};

use crate::error::{is_damage, is_rot};
use crate::frame::{count_records, encode, Scanner, Step};
use crate::sums::{self, BlockSums};
use crate::{ChunkId, Error, Result, HEADER_LEN};

/// Largest append, records and headers included (16 MiB).
pub const MAX_APPEND: usize = 16 << 20;

/// Most chunks [`ChunkStore::create_chunks`] creates at once.
pub const MAX_CREATE: usize = 1024;

// Entries of the objset's root ZAP.
const KEY_FORMAT: &str = "log-store-format";
const KEY_CHUNKS: &str = "chunks";
const KEY_TRASH: &str = "trash";
const KEY_NEXT_ID: &str = "next-chunk";
/// Absent until the first trim.
const KEY_FIRST: &str = "first-chunk";
/// Absent until the first fence.
const KEY_EPOCH: &str = "epoch";
const KEY_CAPACITY: &str = "chunk-capacity";
const KEY_BLOCK_SIZE: &str = "block-size";

const FORMAT: u64 = 2;

/// Most bytes [`ChunkStore::repair`] writes in one transaction.
const REPAIR_BATCH: u64 = 8 << 20;

/// `Chunk::frozen_at` of a healthy chunk.
const NOT_FROZEN: u64 = u64::MAX;

/// Parameters of a store, fixed when it is created.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    /// Largest size of a chunk in bytes, record headers included. An append
    /// that would go past it fails with [`Error::ChunkFull`].
    pub chunk_capacity: u64,
    /// Block size of the chunk objects: a power of two, from 4 KiB to 1 MiB.
    pub block_size: u32,
}

impl Default for Options {
    /// 64 MiB chunks of 128 KiB blocks.
    fn default() -> Self {
        Options {
            chunk_capacity: 64 << 20,
            block_size: 128 << 10,
        }
    }
}

/// The state of a chunk, see [`ChunkStore::info`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkInfo {
    /// The chunk.
    pub id: ChunkId,
    /// Length in bytes, record headers included: where the next record goes.
    pub len: u64,
    /// The chunk is known to be durable up to this offset. This only follows
    /// [`ChunkStore::sync`] and [`ChunkStore::seal`]: transaction groups
    /// syncing in the background may have made more of it durable.
    pub durable_len: u64,
    /// Number of records.
    pub records: u64,
    /// Is the chunk sealed?
    pub sealed: bool,
    /// Is the chunk frozen, because opening the store found an unreadable
    /// block where the end of the chunk should be? What can still be read
    /// is served, but the chunk refuses appends until it is
    /// [repaired](ChunkStore::repair). Damage elsewhere in a chunk does not
    /// freeze it, and only shows when it is read.
    pub frozen: bool,
    /// The [epoch](ChunkStore::fence) of the store when the chunk was sealed,
    /// or created if it is not sealed.
    pub epoch: u64,
    /// The DMU object that holds the chunk, for `zdb` and friends.
    pub object: u64,
}

/// What [`ChunkStore::open`] had to do.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Recovery {
    /// Intent log records replayed by the DMU.
    pub replayed_log_records: u64,
    /// Intent log records that the DMU could not replay, because they
    /// continue a block that is unreadable. Their chunks are frozen.
    pub skipped_log_records: u64,
    /// Chunks that had records past their checkpointed length.
    pub recovered_chunks: u64,
    /// Records found past the checkpointed lengths.
    pub recovered_records: u64,
    /// Bytes of those records, headers included.
    pub recovered_bytes: u64,
    /// Chunks where something was found after the last valid record, and
    /// erased: an append cut short, or appends that follow a missing one.
    /// None of them was synced.
    pub torn_chunks: u64,
    /// Chunks that could not be recovered because a block is unreadable, see
    /// [`ChunkInfo::frozen`].
    pub frozen_chunks: u64,
    /// Deletions that were interrupted, and are now complete.
    pub finished_deletes: u64,
}

/// The bonus buffer of a chunk object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Meta {
    id: ChunkId,
    len: u64,
    records: u64,
    sealed: bool,
    epoch: u64,
}

const META_LEN: usize = 40;

impl Meta {
    fn encode(&self) -> [u8; META_LEN] {
        let mut b = [0; META_LEN];
        let sealed = self.sealed as u64;
        let words = [self.id.0, self.len, self.records, sealed, self.epoch];
        for (dst, v) in b.chunks_exact_mut(8).zip(words) {
            dst.copy_from_slice(&v.to_le_bytes());
        }
        b
    }

    fn decode(b: &[u8]) -> Option<Meta> {
        if b.len() != META_LEN {
            return None;
        }
        let word = |i: usize| u64::from_le_bytes(b[i * 8..i * 8 + 8].try_into().unwrap());
        Some(Meta {
            id: ChunkId(word(0)),
            len: word(1),
            records: word(2),
            sealed: word(3) != 0,
            epoch: word(4),
        })
    }
}

struct Chunk {
    id: ChunkId,
    object: u64,
    /// Serializes appends and seals.
    writer: Mutex<()>,
    // Written with `writer` held, read by anyone.
    len: AtomicU64,
    records: AtomicU64,
    sealed: AtomicBool,
    epoch: AtomicU64,
    durable: AtomicU64,
    /// Where the unreadable end of a frozen chunk starts.
    frozen_at: AtomicU64,
    /// Held shared by every operation on the object, exclusively by its
    /// deletion, which sets it to true.
    deleted: RwLock<bool>,
}

impl Chunk {
    fn new(object: u64, m: Meta) -> Arc<Chunk> {
        Arc::new(Chunk {
            id: m.id,
            object,
            writer: Mutex::new(()),
            len: AtomicU64::new(m.len),
            records: AtomicU64::new(m.records),
            sealed: AtomicBool::new(m.sealed),
            epoch: AtomicU64::new(m.epoch),
            durable: AtomicU64::new(m.len),
            frozen_at: AtomicU64::new(NOT_FROZEN),
            deleted: RwLock::new(false),
        })
    }

    fn meta(&self) -> Meta {
        Meta {
            id: self.id,
            len: self.len.load(Ordering::Acquire),
            records: self.records.load(Ordering::Acquire),
            sealed: self.sealed.load(Ordering::Acquire),
            epoch: self.epoch.load(Ordering::Acquire),
        }
    }

    fn frozen(&self) -> bool {
        self.frozen_at.load(Ordering::Acquire) != NOT_FROZEN
    }

    /// An error if the chunk is frozen: its end is not known for sure.
    fn check_not_frozen(&self) -> Result<()> {
        match self.frozen_at.load(Ordering::Acquire) {
            NOT_FROZEN => Ok(()),
            at => Err(Error::Damaged(
                self.id,
                at..self.len.load(Ordering::Acquire),
            )),
        }
    }

    /// Keep the chunk from being deleted while the guard lives.
    fn alive(&self) -> Result<RwLockReadGuard<'_, bool>> {
        let g = self.deleted.read().unwrap_or_else(PoisonError::into_inner);
        if *g {
            return Err(Error::NoChunk(self.id));
        }
        Ok(g)
    }
}

type ChunkMap = BTreeMap<ChunkId, Arc<Chunk>>;

/// An append-only chunk store in an objset of a pool.
///
/// All methods take `&self` and can be called from many threads. Appends to
/// one chunk are serialized; appends to different chunks run in parallel.
pub struct ChunkStore<'pool> {
    os: Objset<'pool>,
    options: Options,
    chunks_zap: u64,
    trash_zap: u64,
    /// Every chunk, in memory.
    chunks: RwLock<ChunkMap>,
    /// Id of the next chunk; held while creating chunks.
    next_id: Mutex<u64>,
    first_id: AtomicU64,
    epoch: AtomicU64,
    /// Shared by the changes of the current writer, exclusive to replace it.
    epoch_lock: RwLock<()>,
    recovery: Recovery,
}

impl<'pool> ChunkStore<'pool> {
    /// Create the objset `<pool>/<name>` and an empty store in it.
    pub fn create(pool: &'pool Pool, name: &str, options: Options) -> Result<Self> {
        check_options(&options)?;
        pool.create_objset(name)?;
        Self::format(pool.open_objset(name)?, options)
    }

    /// Turn a new, empty objset into a store. This is [`ChunkStore::create`]
    /// for an objset that was created differently, for example encrypted.
    pub fn format(os: Objset<'pool>, options: Options) -> Result<Self> {
        check_options(&options)?;
        if os.zap_count(ROOT_ZAP)? != 0 {
            return Err(Error::Invalid("the objset is not empty"));
        }
        let mut tx = os.tx();
        tx.hold_new_zap()
            .hold_new_zap()
            .hold_zap(ROOT_ZAP, true, None);
        let mut tx = tx.assign()?;
        let zap_type = if os.is_encrypted() {
            ObjectType::ZAP_ENC_METADATA
        } else {
            ObjectType::ZAP_METADATA
        };
        for (key, value) in [
            (KEY_CHUNKS, tx.create_zap(zap_type)?),
            (KEY_TRASH, tx.create_zap(zap_type)?),
            (KEY_NEXT_ID, 1),
            (KEY_CAPACITY, options.chunk_capacity),
            (KEY_BLOCK_SIZE, options.block_size as u64),
            (KEY_FORMAT, FORMAT),
        ] {
            tx.zap_add_u64(ROOT_ZAP, key, value)?;
        }
        tx.commit_sync();
        Self::load(os)
    }

    /// Open the store in `<pool>/<name>`, recovering from a crash if there
    /// was one (see [`ChunkStore::recovery`]).
    pub fn open(pool: &'pool Pool, name: &str) -> Result<Self> {
        Self::load(pool.open_objset(name)?)
    }

    /// Open a store read-only, typically from a snapshot (`"store@snap"`).
    /// Changing it fails with an `EROFS` DMU error. Nothing is recovered: of
    /// a store that crashed, this shows the last synced transaction group.
    pub fn open_readonly(pool: &'pool Pool, name: &str) -> Result<Self> {
        Self::load(pool.open_objset_readonly(name)?)
    }

    fn load(os: Objset<'pool>) -> Result<Self> {
        let root = |key: &str| {
            os.zap_lookup_u64(ROOT_ZAP, key).map_err(|e| {
                if e.is_not_found() {
                    Error::Format(format!("{key} is missing from the root ZAP"))
                } else {
                    e.into()
                }
            })
        };
        let format = root(KEY_FORMAT)?;
        if format != FORMAT {
            return Err(Error::Format(format!("unknown format version {format}")));
        }
        let options = Options {
            chunk_capacity: root(KEY_CAPACITY)?,
            block_size: root(KEY_BLOCK_SIZE)?
                .try_into()
                .map_err(|_| Error::Format("block size out of range".into()))?,
        };
        let (chunks_zap, trash_zap) = (root(KEY_CHUNKS)?, root(KEY_TRASH)?);
        let next_id = Mutex::new(root(KEY_NEXT_ID)?);
        let optional = |key| match os.zap_lookup_u64(ROOT_ZAP, key) {
            Err(e) if e.is_not_found() => Ok(0),
            r => r,
        };
        let (first_id, epoch) = (optional(KEY_FIRST)?, optional(KEY_EPOCH)?);
        let mut store = ChunkStore {
            options,
            chunks_zap,
            trash_zap,
            chunks: RwLock::default(),
            next_id,
            first_id: AtomicU64::new(first_id),
            epoch: AtomicU64::new(epoch),
            epoch_lock: RwLock::new(()),
            recovery: Recovery {
                replayed_log_records: os.replayed_records(),
                skipped_log_records: os.skipped_records(),
                ..Recovery::default()
            },
            os,
        };
        store.recover()?;
        Ok(store)
    }

    fn recover(&mut self) -> Result<()> {
        let mut done = std::mem::take(&mut self.recovery);
        if !self.os.is_readonly() {
            for (id, object) in self.directory(self.trash_zap)? {
                self.reclaim(id, object)?;
                done.finished_deletes += 1;
            }
        }
        let mut chunks = ChunkMap::new();
        let mut repaired = false;
        for (id, object) in self.directory(self.chunks_zap)? {
            let (chunk, changed) = self.recover_chunk(id, object, &mut done)?;
            repaired |= changed;
            chunks.insert(id, chunk);
        }
        if repaired {
            self.os.sync();
        }
        *self.chunks.get_mut().unwrap() = chunks;
        self.recovery = done;
        // A trim that was interrupted after it was recorded.
        let first = self.first_chunk();
        if !self.os.is_readonly() && first.0 != 0 {
            self.trim(first)?;
        }
        Ok(())
    }

    /// Load a chunk, and find its end. Also says if something was written.
    ///
    /// The bonus buffer is as of the last synced txg, but the intent log
    /// replay may have added appends after that: only their data is logged.
    /// Find them by walking the records from the checkpointed length.
    ///
    /// A chunk that cannot be read is no reason to refuse the others: it is
    /// frozen, and left as it is on disk.
    fn recover_chunk(
        &self,
        id: ChunkId,
        object: u64,
        done: &mut Recovery,
    ) -> Result<(Arc<Chunk>, bool)> {
        let frozen = |meta: Meta, at: u64, done: &mut Recovery| {
            done.frozen_chunks += 1;
            let chunk = Chunk::new(object, meta);
            chunk.frozen_at.store(at, Ordering::Release);
            Ok((chunk, false))
        };
        let bonus = match self.os.read_bonus(object) {
            Err(e) if is_damage(&e) => Vec::new(),
            r => r?,
        };
        let Some(mut meta) =
            Meta::decode(&bonus).filter(|m| m.id == id && m.len <= self.options.chunk_capacity)
        else {
            let nothing = Meta {
                id,
                len: 0,
                records: 0,
                sealed: false,
                epoch: 0,
            };
            return frozen(nothing, 0, done);
        };
        if self.os.is_readonly() || meta.sealed {
            return Ok((Chunk::new(object, meta), false));
        }

        let capacity = self.options.chunk_capacity;
        let checkpoint = meta.len;
        // Past this offset, nothing was ever written.
        let written = self.os.object_info(object)?.max_offset.min(capacity);
        let mut scan = Scanner::new(object, id, checkpoint, written);
        let mut records = 0;
        let last = loop {
            match scan.step(&self.os)? {
                Step::Record(..) => records += 1,
                other => break other,
            }
        };
        let tail = scan.pos();
        let mut unreadable = matches!(last, Step::Unreadable);
        // Whatever follows the last valid record was appended, but never
        // synced: an append that was cut short, or one that is whole while
        // the append before it is missing. Nothing in `zil_commit` promises
        // that appends of two transaction groups are logged in order, until
        // a sync covers both. Rot is not in this case, since ZFS checksums
        // every block: it makes a block unreadable.
        let mut torn = false;
        if let Step::Garbage = last {
            match self.anything_in(object, tail..written) {
                Err(e) if is_damage(&e) => unreadable = true,
                r => torn = r?,
            }
        }
        // The exception is a gap that the replay left by skipping a write
        // next to an unreadable block. What is after it may be synced.
        let gap =
            torn && done.skipped_log_records > 0 && scan.resync(&self.os, self.block_size())?;
        if unreadable || gap {
            let mut end = tail;
            let mut more = !unreadable || scan.resync(&self.os, self.block_size())?;
            while more {
                while let Step::Record(..) = scan.step(&self.os)? {
                    records += 1;
                }
                end = scan.pos();
                more = scan.resync(&self.os, self.block_size())?;
            }
            // An unreadable block was written, so it is part of the chunk.
            meta.len = end.max(scan.unreadable_end()).max(tail + 1).min(capacity);
            meta.records += records;
            // The damage may start before the checkpoint: find the record
            // boundary, which is what `repair` wants.
            let mut at = tail;
            let mut scan = Scanner::new(object, id, 0, meta.len);
            while scan.pos() < meta.len {
                match scan.next(&self.os, self.block_size()) {
                    Err(Error::Damaged(_, r)) if r.contains(&tail) => at = r.start,
                    Ok(_) | Err(Error::Damaged(..)) => {}
                    Err(e) => return Err(e),
                }
            }
            let (chunk, _) = frozen(meta, at, done)?;
            chunk.durable.store(checkpoint, Ordering::Release);
            return Ok((chunk, false));
        }
        if records == 0 && !torn {
            return Ok((Chunk::new(object, meta), false));
        }
        done.recovered_chunks += (records > 0) as u64;
        done.recovered_records += records;
        done.recovered_bytes += tail - checkpoint;
        done.torn_chunks += torn as u64;
        meta.len = tail;
        meta.records += records;
        let mut tx = self.os.tx();
        tx.hold_bonus(object);
        if torn {
            tx.hold_free(object, tail, OBJECT_END);
        }
        let mut tx = tx.assign()?;
        if torn {
            tx.free_range(object, tail, OBJECT_END)?;
        }
        tx.write_bonus(object, &meta.encode())?;
        tx.commit();
        Ok((Chunk::new(object, meta), true))
    }

    /// Is there anything but zeroes in a range of an object?
    fn anything_in(&self, object: u64, range: Range<u64>) -> Result<bool, zfs_dmu::Error> {
        let mut buf = vec![0; (range.end - range.start).min(1 << 20) as usize];
        let mut at = range.start;
        while at < range.end {
            let n = (range.end - at).min(buf.len() as u64) as usize;
            self.os.read(object, at, &mut buf[..n])?;
            if buf[..n].iter().any(|&b| b != 0) {
                return Ok(true);
            }
            at += n as u64;
        }
        Ok(false)
    }

    fn block_size(&self) -> u64 {
        self.options.block_size.into()
    }

    fn directory(&self, zap: u64) -> Result<Vec<(ChunkId, u64)>> {
        self.os
            .zap_entries(zap)
            .map(|e| {
                let e = e?;
                let id = u64::from_str_radix(&e.name, 16)
                    .map_err(|_| Error::Format(format!("bad chunk name {:?}", e.name)))?;
                Ok((ChunkId(id), e.first_integer))
            })
            .collect()
    }

    fn map(&self) -> RwLockReadGuard<'_, ChunkMap> {
        self.chunks.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn map_mut(&self) -> RwLockWriteGuard<'_, ChunkMap> {
        self.chunks.write().unwrap_or_else(PoisonError::into_inner)
    }

    fn chunk(&self, id: ChunkId) -> Result<Arc<Chunk>> {
        self.map().get(&id).cloned().ok_or(Error::NoChunk(id))
    }

    /// What opening this store had to repair.
    pub fn recovery(&self) -> &Recovery {
        &self.recovery
    }

    /// The options the store was created with.
    pub fn options(&self) -> Options {
        self.options
    }

    /// The objset under the store.
    pub fn objset(&self) -> &Objset<'pool> {
        &self.os
    }

    /// Create a chunk. Durable on return, which takes a transaction group
    /// sync: use [`ChunkStore::create_chunks`] to have some in advance.
    pub fn create_chunk(&self) -> Result<ChunkId> {
        Ok(self.create_chunks(1)?[0])
    }

    /// Create `n` chunks (at most [`MAX_CREATE`]) for the price of one.
    ///
    /// The chunks must exist on disk before the first append: the intent log
    /// replays writes, not object creations.
    pub fn create_chunks(&self, n: usize) -> Result<Vec<ChunkId>> {
        self.create_at(None, n, false)
    }

    /// Like [`ChunkStore::create_chunks`], with consecutive ids starting at
    /// `first`. For replicas: chunks with the same id and the same appends
    /// are identical byte for byte. Ids are never reused, so `first` must be
    /// greater than the id of any chunk ever created in this store.
    pub fn create_chunks_from(&self, first: ChunkId, n: usize) -> Result<Vec<ChunkId>> {
        self.create_at(Some(first), n, false)
    }

    /// Create an empty chunk with an id that this store does not have, but
    /// may have had. For a replica that lost its copy, or has a bad one and
    /// deleted it: the chunk must then get the same records as its other
    /// copies. The id must not be below [`ChunkStore::first_chunk`].
    pub fn recreate_chunk(&self, id: ChunkId) -> Result<()> {
        self.create_at(Some(id), 1, true).map(|_| ())
    }

    /// The epoch of the last writer that called [`ChunkStore::fence`]. Zero
    /// if there was none.
    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    /// Take the store over from the writers of earlier epochs: once this
    /// returns, their calls to [`ChunkStore::at_epoch`] have either finished
    /// or fail. Durable on return.
    ///
    /// `epoch` must be greater than the current one, or this fails with
    /// [`Error::Fenced`]. So only one writer can get a given epoch.
    pub fn fence(&self, epoch: u64) -> Result<()> {
        let _alone = self
            .epoch_lock
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        if epoch <= self.epoch() {
            return Err(Error::Fenced(self.epoch()));
        }
        let mut tx = self.os.tx();
        tx.hold_zap(ROOT_ZAP, true, Some(KEY_EPOCH));
        let mut tx = tx.assign()?;
        tx.zap_update_u64(ROOT_ZAP, KEY_EPOCH, epoch)?;
        tx.commit_sync();
        self.epoch.store(epoch, Ordering::Release);
        Ok(())
    }

    /// Run `f` if `epoch` is still the current one, or fail with
    /// [`Error::Fenced`]. No other writer can take over while it runs.
    ///
    /// Calls that do not go through this are not checked. `f` must not call
    /// this or [`ChunkStore::fence`] on the same store.
    pub fn at_epoch<T>(&self, epoch: u64, f: impl FnOnce(&Self) -> Result<T>) -> Result<T> {
        let _shared = self
            .epoch_lock
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        if self.epoch() != epoch {
            return Err(Error::Fenced(self.epoch()));
        }
        f(self)
    }

    /// The id that the next chunk gets by default.
    pub fn next_chunk(&self) -> ChunkId {
        ChunkId(*lock(&self.next_id))
    }

    /// The oldest chunk that this store can have, set by
    /// [`ChunkStore::trim`]. Zero if it was never trimmed.
    pub fn first_chunk(&self) -> ChunkId {
        ChunkId(self.first_id.load(Ordering::Acquire))
    }

    /// Delete every chunk whose id is below `first`, for good: the store
    /// remembers, so that none of them can come back from a crash or from a
    /// replica that was away. Durable on return.
    pub fn trim(&self, first: ChunkId) -> Result<()> {
        let mut next_id = lock(&self.next_id);
        if first > self.first_chunk() {
            let next = (*next_id).max(first.0);
            let mut tx = self.os.tx();
            tx.hold_zap(ROOT_ZAP, true, Some(KEY_FIRST)).hold_zap(
                ROOT_ZAP,
                true,
                Some(KEY_NEXT_ID),
            );
            let mut tx = tx.assign()?;
            tx.zap_update_u64(ROOT_ZAP, KEY_FIRST, first.0)?;
            tx.zap_update_u64(ROOT_ZAP, KEY_NEXT_ID, next)?;
            tx.commit_sync();
            *next_id = next;
            self.first_id.store(first.0, Ordering::Release);
        }
        drop(next_id);
        for id in self.chunks().into_iter().take_while(|&id| id < first) {
            match self.delete(id) {
                Ok(()) | Err(Error::NoChunk(_)) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn create_at(&self, first: Option<ChunkId>, n: usize, reuse: bool) -> Result<Vec<ChunkId>> {
        if !(1..=MAX_CREATE).contains(&n) {
            return Err(Error::Invalid("number of chunks to create"));
        }
        let mut next_id = lock(&self.next_id);
        let first = first.map_or(*next_id, |c| c.0);
        let used = first < *next_id;
        let allowed =
            reuse && ChunkId(first) >= self.first_chunk() && self.chunk(ChunkId(first)).is_err();
        if (used && !allowed) || first > u64::MAX - n as u64 {
            return Err(Error::Invalid("chunk ids are never reused"));
        }
        let mut tx = self.os.tx();
        tx.hold_zap(self.chunks_zap, true, None)
            .hold_zap(ROOT_ZAP, true, Some(KEY_NEXT_ID));
        for _ in 0..n {
            tx.hold_new_object();
        }
        let mut tx = tx.assign()?;
        // From here the ids are used, whatever happens.
        *next_id = (*next_id).max(first + n as u64);
        tx.zap_update_u64(ROOT_ZAP, KEY_NEXT_ID, *next_id)?;
        let data_type = if self.os.is_encrypted() {
            ObjectType::UINT8_ENC_DATA
        } else {
            ObjectType::UINT8_DATA
        };
        let mut new = Vec::with_capacity(n);
        for id in (first..).take(n).map(ChunkId) {
            let meta = Meta {
                id,
                len: 0,
                records: 0,
                sealed: false,
                // A copy to fill again says nothing until it is sealed.
                epoch: if reuse { 0 } else { self.epoch() },
            };
            let object =
                tx.create_object_with(data_type, self.options.block_size, META_LEN as u16)?;
            tx.write_bonus(object, &meta.encode())?;
            tx.zap_add_u64(self.chunks_zap, &key(id), object)?;
            new.push((id, Chunk::new(object, meta)));
        }
        tx.commit_sync();
        let ids = new.iter().map(|(id, _)| *id).collect();
        self.map_mut().extend(new);
        Ok(ids)
    }

    /// Append one record to a chunk, and return its offset, to be given to
    /// [`ChunkStore::read`]. Readers see it at once, but it is only durable
    /// after [`ChunkStore::sync`].
    pub fn append(&self, id: ChunkId, record: &[u8]) -> Result<u64> {
        Ok(self.append_batch(id, &[record])?[0])
    }

    /// Append records next to each other in one transaction, and return
    /// their offsets. After a crash before [`ChunkStore::sync`], any number
    /// of the first records may be there without the others.
    pub fn append_batch(&self, id: ChunkId, records: &[&[u8]]) -> Result<Vec<u64>> {
        let size = check_append(records)?;
        let chunk = self.chunk(id)?;
        let _alive = chunk.alive()?;
        let _writer = lock(&chunk.writer);
        let start = chunk.len.load(Ordering::Acquire);
        let mut data = Vec::with_capacity(size);
        let offsets = encode_all(&mut data, id, start, records);
        self.append_frames(&chunk, &data, records.len() as u64)?;
        Ok(offsets)
    }

    /// Append the bytes that another copy of the chunk has at `offset`:
    /// whole records, from [`ChunkStore::read_raw`]. This copy must end
    /// exactly there, or this fails with [`Error::WrongOffset`]: a replica
    /// cannot miss an append, nor get one twice.
    pub fn append_raw(&self, id: ChunkId, offset: u64, raw: &[u8]) -> Result<()> {
        if raw.is_empty() || raw.len() > MAX_APPEND {
            return Err(Error::Invalid("size of the append"));
        }
        let records = count_records(id, offset, raw)
            .ok_or(Error::Invalid("not the records of this chunk and offset"))?;
        let chunk = self.chunk(id)?;
        let _alive = chunk.alive()?;
        let _writer = lock(&chunk.writer);
        let len = chunk.len.load(Ordering::Acquire);
        if len != offset {
            return Err(Error::WrongOffset(id, len));
        }
        self.append_frames(&chunk, raw, records)
    }

    /// Append encoded records. The caller holds the writer lock of the chunk.
    fn append_frames(&self, chunk: &Chunk, data: &[u8], records: u64) -> Result<()> {
        let mut meta = chunk.meta();
        let id = meta.id;
        if meta.sealed {
            return Err(Error::Sealed(id));
        }
        chunk.check_not_frozen()?;
        let start = meta.len;
        let size = data.len() as u64;
        if start + size > self.options.chunk_capacity {
            return Err(Error::ChunkFull(id));
        }
        meta.len += size;
        meta.records += records;

        let mut tx = self.os.tx();
        tx.hold_write(chunk.object, start, size)
            .hold_bonus(chunk.object);
        let mut tx = tx.assign()?;
        // Every append is logged, so what the log replays has no gaps.
        tx.write_logged(chunk.object, start, data)?;
        tx.write_bonus(chunk.object, &meta.encode())?;
        tx.commit();
        chunk.records.store(meta.records, Ordering::Release);
        chunk.len.store(meta.len, Ordering::Release);
        Ok(())
    }

    /// Make every record appended so far to a chunk durable, and return the
    /// durable length. Concurrent calls share the log writes.
    pub fn sync(&self, id: ChunkId) -> Result<u64> {
        let chunk = self.chunk(id)?;
        let _alive = chunk.alive()?;
        let len = chunk.len.load(Ordering::Acquire);
        if chunk.durable.load(Ordering::Acquire) < len {
            self.os.commit_log()?;
            chunk.durable.fetch_max(len, Ordering::AcqRel);
        }
        Ok(len)
    }

    /// Forbid further appends to a chunk, and return its final length.
    /// Durable on return, along with every record of the chunk. Sealing a
    /// sealed chunk does nothing.
    pub fn seal(&self, id: ChunkId) -> Result<u64> {
        let sealed = self.info(id)?;
        if sealed.sealed {
            return Ok(sealed.len);
        }
        self.seal_at(id, self.epoch())
    }

    /// Seal a chunk with a given epoch, even if it has a seal of another one.
    pub(crate) fn seal_at(&self, id: ChunkId, epoch: u64) -> Result<u64> {
        let chunk = self.chunk(id)?;
        let _alive = chunk.alive()?;
        let _writer = lock(&chunk.writer);
        let mut meta = chunk.meta();
        if !meta.sealed || meta.epoch != epoch {
            chunk.check_not_frozen()?;
            meta.sealed = true;
            meta.epoch = epoch;
            let mut tx = self.os.tx();
            tx.hold_bonus(chunk.object);
            let mut tx = tx.assign()?;
            tx.write_bonus(chunk.object, &meta.encode())?;
            tx.commit_sync();
            chunk.durable.store(meta.len, Ordering::Release);
            chunk.epoch.store(epoch, Ordering::Release);
            chunk.sealed.store(true, Ordering::Release);
        }
        Ok(meta.len)
    }

    /// Read the record at `offset` of a chunk.
    pub fn read(&self, id: ChunkId, offset: u64) -> Result<Vec<u8>> {
        let chunk = self.chunk(id)?;
        let _alive = chunk.alive()?;
        let len = chunk.len.load(Ordering::Acquire);
        if offset >= len {
            return Err(Error::NoRecord(id, offset));
        }
        let mut scan = Scanner::new(chunk.object, id, offset, len);
        match scan.step(&self.os)? {
            Step::Record(_, payload) => Ok(payload),
            Step::Garbage => Err(Error::NoRecord(id, offset)),
            Step::Unreadable => {
                scan.resync(&self.os, self.block_size())?;
                Err(Error::Damaged(id, offset..scan.pos()))
            }
        }
    }

    /// Read bytes of a chunk as they are stored, headers included and
    /// nothing checked. On a healthy replica, this is what
    /// [`ChunkStore::repair`] needs.
    pub fn read_raw(&self, id: ChunkId, range: Range<u64>) -> Result<Vec<u8>> {
        let chunk = self.chunk(id)?;
        let _alive = chunk.alive()?;
        if range.start > range.end || range.end > chunk.len.load(Ordering::Acquire) {
            return Err(Error::Invalid("range past the end of the chunk"));
        }
        let len = (range.end - range.start) as usize;
        Ok(self.os.read_vec(chunk.object, range.start, len)?)
    }

    /// Read a whole chunk, and return the damaged ranges.
    ///
    /// Blocks that ZFS has in memory are not read from the disk again: to
    /// check what is on the disks, and to repair what a mirror or RAID-Z can
    /// repair, use [`Pool::scrub`].
    pub fn verify(&self, id: ChunkId) -> Result<Vec<Range<u64>>> {
        let mut damage = Vec::new();
        for r in self.records(id, 0)? {
            match r {
                Ok(_) => {}
                Err(Error::Damaged(_, range)) => damage.push(range),
                Err(e) => return Err(e),
            }
        }
        Ok(damage)
    }

    /// The checksums that ZFS keeps for the blocks of a chunk, to compare it
    /// with its copy in another store without reading either:
    /// [`BlockSums::diff`]. Waits for a transaction group, and appends to
    /// this chunk wait meanwhile.
    ///
    /// Copies have the same checksums if they have the same bytes, block
    /// size, dataset properties (checksum, compression) and pool sector
    /// size. This finds copies that *diverged*. It does not find rot, which
    /// leaves the checksum as it was: that is what makes it detectable, by
    /// [`Pool::scrub`] or [`ChunkStore::verify`].
    ///
    /// Not for encrypted stores: there, two copies never look the same.
    pub fn block_sums(&self, id: ChunkId) -> Result<BlockSums> {
        if self.os.is_encrypted() {
            return Err(Error::Invalid("the store is encrypted"));
        }
        let chunk = self.chunk(id)?;
        let _alive = chunk.alive()?;
        let _writer = lock(&chunk.writer);
        let len = chunk.len.load(Ordering::Acquire);
        if !self.os.is_readonly() {
            self.os.sync();
        }
        sums::collect(&self.os, id, chunk.object, len, self.block_size())
    }

    /// Write back damaged records, from a good copy of the chunk.
    ///
    /// `start` is the start of a range given by [`Error::Damaged`] or
    /// [`ChunkStore::verify`], and `raw` the bytes of that whole range in
    /// the good copy, from [`ChunkStore::read_raw`]. For the damaged end of
    /// a [frozen](ChunkInfo::frozen) chunk, whose real length is unknown,
    /// `raw` is everything the good copy has from `start`. If this was the
    /// only damage there, the chunk accepts appends again.
    ///
    /// Nothing else overwrites data in a store, so this is strict: `raw`
    /// must be valid records of this chunk at this offset, and only takes
    /// the place of bytes that are not. Durable on return. Snapshots keep
    /// the damaged blocks.
    pub fn repair(&self, id: ChunkId, start: u64, raw: &[u8]) -> Result<()> {
        let chunk = self.chunk(id)?;
        let _alive = chunk.alive()?;
        let _writer = lock(&chunk.writer);
        let len = chunk.len.load(Ordering::Acquire);
        let end = start.saturating_add(raw.len() as u64);
        if start >= len || end > self.options.chunk_capacity {
            return Err(Error::Invalid("range past the end of the chunk"));
        }
        if raw.is_empty() || count_records(id, start, raw).is_none() {
            return Err(Error::Invalid("not the records of this chunk and offset"));
        }
        let mut scan = Scanner::new(chunk.object, id, start, len);
        if let Step::Record(..) = scan.step(&self.os)? {
            return Err(Error::Invalid("no damage at this offset"));
        }
        let more = scan.resync(&self.os, self.block_size())?;
        if end != scan.pos() && (more || !chunk.frozen()) {
            return Err(Error::Invalid("not the size of the damaged range"));
        }

        let bs = self.block_size();
        let mut at = start - start % bs;
        while at < end {
            let batch_end = end.min(at + REPAIR_BATCH);
            let mut blocks = Vec::new();
            while at < batch_end {
                let mut block = vec![0; bs as usize];
                match self.os.read(chunk.object, at, &mut block) {
                    Ok(()) => {}
                    // A block is written back whole, or the DMU would have
                    // to read it. It has no valid record, so all of it is in
                    // the damaged range, or past the end of the chunk.
                    Err(e) if is_rot(&e) => {
                        if at < start {
                            return Err(Error::Invalid("the damage starts before this offset"));
                        }
                        block.fill(0);
                    }
                    Err(e) => return Err(e.into()),
                }
                let (from, to) = (start.max(at), end.min(at + bs));
                block[(from - at) as usize..(to - at) as usize]
                    .copy_from_slice(&raw[(from - start) as usize..(to - start) as usize]);
                blocks.push((at, block));
                at += bs;
            }
            let mut tx = self.os.tx();
            for (offset, block) in &blocks {
                tx.hold_write(chunk.object, *offset, block.len() as u64);
            }
            let mut tx = tx.assign()?;
            for (offset, block) in &blocks {
                tx.write(chunk.object, *offset, block)?;
            }
            tx.commit();
        }
        if chunk.frozen() {
            // Do what opening the store could not.
            let mut done = Recovery {
                skipped_log_records: self.recovery.skipped_log_records,
                ..Recovery::default()
            };
            let (new, _) = self.recover_chunk(id, chunk.object, &mut done)?;
            let meta = new.meta();
            chunk.records.store(meta.records, Ordering::Release);
            chunk.len.store(meta.len, Ordering::Release);
            chunk
                .frozen_at
                .store(new.frozen_at.load(Ordering::Acquire), Ordering::Release);
        }
        self.os.sync();
        if !chunk.frozen() {
            let len = chunk.len.load(Ordering::Acquire);
            chunk.durable.fetch_max(len, Ordering::AcqRel);
        }
        Ok(())
    }

    /// Iterate over the records of a chunk with their offsets, starting with
    /// the one at `from` (0 for the first). Records appended after this call
    /// are not returned.
    ///
    /// Damage is reported once, as an [`Error::Damaged`] item, and the
    /// iterator then goes on with the first valid record after it: stop at
    /// the first error, or skip it, as you prefer.
    pub fn records(&self, id: ChunkId, from: u64) -> Result<Records<'_, 'pool>> {
        let chunk = self.chunk(id)?;
        let len = chunk.len.load(Ordering::Acquire);
        if from > len {
            return Err(Error::NoRecord(id, from));
        }
        Ok(Records {
            store: self,
            scan: Scanner::new(chunk.object, id, from, len),
            chunk,
            end: len,
            failed: false,
        })
    }

    /// The state of a chunk.
    pub fn info(&self, id: ChunkId) -> Result<ChunkInfo> {
        let chunk = self.chunk(id)?;
        let _alive = chunk.alive()?;
        let _writer = lock(&chunk.writer);
        let m = chunk.meta();
        Ok(ChunkInfo {
            id,
            len: m.len,
            durable_len: chunk.durable.load(Ordering::Acquire),
            records: m.records,
            sealed: m.sealed,
            epoch: m.epoch,
            frozen: chunk.frozen(),
            object: chunk.object,
        })
    }

    /// The chunks of the store, oldest first.
    pub fn chunks(&self) -> Vec<ChunkId> {
        self.map().keys().copied().collect()
    }

    /// Delete a chunk, sealed or not, and free its space.
    ///
    /// The deletion is atomic, but only durable once its transaction group
    /// syncs: after a crash, the chunk can be back, whole.
    pub fn delete(&self, id: ChunkId) -> Result<()> {
        let chunk = self.chunk(id)?;
        {
            let mut deleted = chunk
                .deleted
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            if *deleted {
                return Err(Error::NoChunk(id));
            }
            // The log copies the data of large appends from the object when
            // it is written. Once that data is freed it copies zeroes, and a
            // crash that brings the chunk back would bring them too.
            if chunk.durable.load(Ordering::Acquire) < chunk.len.load(Ordering::Acquire) {
                self.os.commit_log()?;
            }
            let name = key(id);
            let mut tx = self.os.tx();
            tx.hold_zap(self.chunks_zap, false, Some(&name))
                .hold_zap(self.trash_zap, true, Some(&name))
                .mark_netfree();
            let mut tx = tx.assign()?;
            tx.zap_add_u64(self.trash_zap, &name, chunk.object)?;
            tx.zap_remove(self.chunks_zap, &name)?;
            tx.commit();
            *deleted = true;
            self.map_mut().remove(&id);
        }
        self.reclaim(id, chunk.object)
    }

    /// Free the object of a chunk that is in the trash.
    fn reclaim(&self, id: ChunkId, object: u64) -> Result<()> {
        // The data takes as many transactions as it needs. The object goes
        // in the same transaction as its trash entry: the entry must never
        // outlive it, because its number can be reused for a new chunk.
        self.os.free_long_range(object, 0, OBJECT_END)?;
        let name = key(id);
        let mut tx = self.os.tx();
        tx.hold_free(object, 0, OBJECT_END)
            .hold_zap(self.trash_zap, false, Some(&name))
            .mark_netfree();
        let mut tx = tx.assign()?;
        tx.free_object(object)?;
        tx.zap_remove(self.trash_zap, &name)?;
        tx.commit();
        Ok(())
    }
}

/// Size of an append in bytes, headers included.
pub(crate) fn check_append(records: &[&[u8]]) -> Result<usize> {
    let mut size = 0usize;
    for r in records {
        size = size.saturating_add(r.len()).saturating_add(HEADER_LEN);
    }
    if records.is_empty() || size > MAX_APPEND {
        return Err(Error::Invalid("size of the append"));
    }
    Ok(size)
}

/// Encode records at the end of `data`, which goes at `start` of a chunk, and
/// return their offsets.
pub(crate) fn encode_all(
    data: &mut Vec<u8>,
    id: ChunkId,
    start: u64,
    records: &[&[u8]],
) -> Vec<u64> {
    let mut offsets = Vec::with_capacity(records.len());
    for r in records {
        let offset = start + data.len() as u64;
        encode(data, id, offset, r);
        offsets.push(offset);
    }
    offsets
}

impl std::fmt::Debug for ChunkStore<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChunkStore")
            .field("objset", &self.os)
            .field("options", &self.options)
            .field("chunks", &self.map().len())
            .finish()
    }
}

/// Iterator over the records of a chunk, see [`ChunkStore::records`].
///
/// It ends with [`Error::NoChunk`] if the chunk is deleted meanwhile.
pub struct Records<'s, 'pool> {
    store: &'s ChunkStore<'pool>,
    chunk: Arc<Chunk>,
    scan: Scanner,
    end: u64,
    failed: bool,
}

impl Iterator for Records<'_, '_> {
    type Item = Result<(u64, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed || self.scan.pos() >= self.end {
            return None;
        }
        let r = self
            .chunk
            .alive()
            .and_then(|_alive| self.scan.next(&self.store.os, self.store.block_size()));
        self.failed = !matches!(r, Ok(_) | Err(Error::Damaged(..)));
        Some(r)
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn key(id: ChunkId) -> String {
    format!("{:016x}", id.0)
}

fn check_options(o: &Options) -> Result<()> {
    if !o.block_size.is_power_of_two() || !(4 << 10..=1 << 20).contains(&o.block_size) {
        return Err(Error::Invalid("block size"));
    }
    // The upper bound keeps offsets far from overflowing.
    if !(o.block_size as u64..=1 << 40).contains(&o.chunk_capacity) {
        return Err(Error::Invalid("chunk capacity"));
    }
    Ok(())
}
