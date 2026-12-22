# An append-only log store on the DMU

[`crates/zfs-log-store`](../crates/zfs-log-store) stores append-only *chunks*
in a ZFS objset.

```sh
nix run .#logstore
```

## 1. Scope

This is the storage engine of one machine, the lowest layer of a log system.
Naming logs belongs to the layers above. `ReplicatedLog` (section 7) is a
first such layer: one log, cut into chunks, on several stores. The engine offers few operations: create a chunk, append to it,
make it durable, read any record, seal it, delete it as a whole. Nothing is
overwritten.

## 2. Principles

- **Records are self-contained.** Each one carries its length and a CRC that
  also covers the chunk id and the offset. One intent log write makes data
  and metadata durable together.
- **Every transaction group is a checkpoint.** The length, record count and
  sealed flag of a chunk are in its bonus buffer, changed in the same
  transaction as the data.
- **Recovery is checkpoint, then scan.** Replay the intent log, then walk the
  records from the checkpointed length.
- **Chunk metadata lives in memory**, loaded by `open`.
- **Chunks can be created ahead**, with `create_chunks(n)`, so that moving to
  a new chunk does not wait for the disk.
- **ZFS does the rest**: allocation, caching, block checksums, compression,
  mirrors and RAID-Z.

The DMU already checksums every block, so the CRCs are not there to detect a
bad disk. They are there **to find where the chunk ends after a crash**.

**The main cost is a double write.** A synced append is written to the intent
log at once, then to its final place with the transaction group. Large appends
avoid most of it: the whole blocks they cover go straight to their final
place, and the log only gets a pointer to them (`WR_INDIRECT`). Only the
partial blocks at both ends are written twice. Batching appends up to a few
blocks before a `sync` is what makes the difference (section 8). With a log
vdev (SLOG), ZFS prefers to write everything there first, for the latency.

## 3. Layout

```text
root ZAP (object 1)
 ├─ log-store-format, chunk-capacity, block-size, next-chunk
 ├─ chunks ─▶ ZAP: chunk id ─▶ object
 └─ trash  ─▶ ZAP: chunk id ─▶ object being freed

chunk object
 ├─ bonus buffer: id, length, records, sealed         (32 bytes)
 └─ data: | magic | length | crc32 | payload | magic | length | ...
```

Records are packed, without padding: the DMU accepts writes of any
size at any offset. The price is that the last, partly filled block of a
chunk is written again by each transaction group that appends to it.

## 4. Operations

- **Append**: one transaction writes the records at the end of the object,
  updates the bonus buffer, and logs the data (`Tx::write_logged`). Readers
  see it at once. It is *not durable yet*.
- **Sync**: `zil_commit`. It returns when the log blocks are on disk.
  Concurrent callers share them.
- **Create**, **seal**: wait for a transaction group, a few milliseconds.
  Both are rare, and creations can be done ahead.
- **Delete**: writes the log if the chunk has unsynced appends (section 5),
  moves the chunk to the trash ZAP in one transaction, frees the
  data in as many as it takes, then frees the object and its trash entry
  together. `open` finishes a deletion that was interrupted.

Two rules keep recovery correct:

1. **A chunk is on disk before its first append.** The intent log replays
   writes, not object creations.
2. **Every append is logged**, even if nobody ever calls `sync`. If some
   appends skipped the log, the replay would leave gaps before records that
   were synced.

## 5. Recovery

The intent log only contains data. After its replay, the bonus buffer is as
old as the last transaction group, and the object may hold more records than
it says:

```text
        length in the bonus buffer            real end
                  ▼                              ▼
| rec | rec | rec | rec | rec | rec | rec | rec  | torn | 0 0 0 ...
└── last txg ─────┘└── replayed from the log ────┘
```

`open` walks the records from the checkpointed length while they are valid,
erases whatever comes next, and saves the new length. The work is proportional
to what was written since the last transaction group, not to the size of the
chunk. Sealed chunks need no scan.

What comes next is usually nothing, or the first blocks of a large append: it
is logged as one record per whole block, and the crash can fall between two of
them. `open` also expects a **valid record
after a gap**, because nothing in `zil_commit` promises that two unsynced
appends of different transaction groups are logged in order. No promise is
broken then, since a `sync` that covers the second append covers the first one
too. But the orphan must go: left on the disk, it would show up again behind a
later append that ends where it starts.

Deleting a chunk needs care for the same reason. The log copies large appends
(over 7.6 KB) from the object *when the log is written*, not when they are
appended. If the deletion has freed the data by then, the log gets zeroes, and
a crash that undoes the deletion brings back a chunk with a hole in its
unsynced end. So `delete` writes the log first if the chunk has unsynced
appends.

What the caller can rely on after a crash:

- every record appended before a successful `sync` of its chunk is there;
- other records may be there, always as a prefix of what was appended;
- a deleted chunk may be back, whole, if the crash came within the few
  seconds before its transaction group reached the disk.

This is tested by killing a process (`SIGKILL`) that appends, syncs, seals
and deletes from four threads, eight times on the same pool, and checking
every promise it made (`every_synced_record_survives_kill`). Removing the
`zil_commit` from `sync` makes the test fail. **It does not cover power
loss**: after a kill, the page cache under the file vdev is still there.

A second test does not depend on luck: `Pool::freeze` (`spa_freeze`) stops
transaction groups from reaching the disk, so what comes back after the crash
can only come from the intent log.

## 6. Rotted blocks

With a mirror, RAID-Z or `copies=2`, ZFS repairs a bad block when it reads
it, and the store never knows. Without a good copy the read fails, and the
rule is that **damage costs the records it touches, and nothing else**:

- `records` returns `Error::Damaged` with the range that is lost, then goes on
  with the first valid record after it. It can find it because a record's CRC
  covers its offset: scanning for a header finds true records only, not
  copies of records inside a payload. `verify` lists the ranges of a chunk.
- `open` does not fail because of a bad chunk. If the damage is where the
  chunk ends, the real end is unknown: the chunk is *frozen*. It can be read
  around the damage, but takes no appends.
- The intent log replay skips a write that continues an unreadable block.
  Before, that error ended the replay, and every *other* chunk lost its
  records from the last few seconds.
- `repair` writes back a damaged range from the bytes of a good copy
  (`read_raw` on a replica). It checks that they are valid records for this
  chunk and offset, and only writes where there is damage. The unreadable
  block is replaced whole, so the DMU never has to read it. A frozen chunk
  whose end is repaired accepts appends again.

For two stores to hold interchangeable bytes, a chunk needs the same id in
both: `create_chunks_from` lets the caller choose it.

What is left: a rotted *intent log* block, or a large append's block that only
the log points to, ends the replay. The records after it are lost if the
machine also crashes before the next transaction group. Snapshots keep pointing to the damaged blocks after a
repair.

### Copies that diverged

Rot is not the only way for two copies of a chunk to differ: one can have
missed an append. `block_sums` tells without reading either copy. ZFS already
has the checksum of every block in the block above it, so comparing a 64 MiB
chunk takes 512 checksums, and `BlockSums::diff` gives the ranges to fetch.

The two checks complete each other. Rot leaves the checksum as it was, so
`block_sums` does not see it, and a scrub does. A copy that diverged is
perfectly valid for ZFS, so a scrub does not see it, and `block_sums` does.
The checksums cover the compressed blocks: both stores need the same block
size, dataset properties and sector size. Encrypted copies never match.

## 7. Several copies

`ReplicatedLog` keeps one log on several stores, each on its own pool. The log
is the chunks of the stores, in the order of their ids, with the same bytes
everywhere. A record is **committed** once `min_copies` stores have it on
disk: a majority, for example two out of three.

Chunks make failures simple. When a store misses an append, the log does not
wait for it, and does not change its past either: it **seals the chunk and goes
on with a new one**. So the stores only ever have to agree on the length of the
last chunk. Everything before it is immutable, and repairing a copy is only
copying bytes.

Agreeing on the last chunk ("settling" it) happens after a failure, and when a
new writer opens the log:

1. `append_raw` only appends at the exact end of a copy, so the copies are
   prefixes of each other.
2. A committed record is in `min_copies` stores, and any other `min_copies`
   stores include one of those. So the longest copy among them has every
   committed record.
3. The others are completed from it, and `min_copies` at least are sealed at
   that length. It is final from then on.

The last append of a writer that crashed may be committed by this, or not. The
writer got no answer, and it will be one or the other for good.

`heal` brings a store up to date: trims it missed, chunks it does not have,
records that only it has and that were never committed, damaged blocks. Trims
are recorded in each store (`ChunkStore::trim`), so an old chunk cannot come
back with a store that was away.

What it does not do:

- **It tolerates `stores - min_copies` failures at a time**, and a store that
  lost data or was away counts as one until it is healed.
- **A single writer.** Nothing stops a second one. That takes a lease or an
  epoch that the stores check.
- **Everything runs in one process.** The tests show that the protocol is
  right, not that the failures are independent. For real replicas, the calls
  to `ChunkStore` would go over a network.
- If two recoveries are both interrupted in the middle of sealing, each
  without a store that the other had, the lengths can differ with no majority.
  The log then refuses to open (`Error::Conflict`) until more stores are back.
- A copy that is too long is deleted, then copied again, because a chunk cannot
  be truncated. If a recovery crashes between the two, that store has lost its
  copy, and counts as a failure until the next recovery or `heal`.

`random_failures` checks it with stores that come and go, writers that crash
in the middle of an append, lost copies and trims: committed records are never
lost, duplicated or reordered, and what a reader has seen never changes.

## 8. Numbers

From `nix run .#logstore`, on a file-backed pool in a small cloud VM. Take the
ratios, not the values: two runs differ by about a third.

| 4 KiB append, one writer | p50 | p99 |
|---|---|---|
| Durable, waiting for the transaction group | 6.2 ms | 9.9 ms |
| Durable, `ChunkStore::sync` | 0.54 ms | 1.6 ms |
| Not durable yet | 0.02 ms | 0.11 ms |

| Writers, one chunk each | Durable appends per second |
|---|---|
| 1 | 1 056 |
| 4 | 4 045 |
| 16 | 8 008 |

Bytes that reach the disk for each byte appended, on one vdev, with
incompressible data, 128 KiB blocks and a `sync` after each append:

| Append | Everything copied to the log | Whole blocks written in place |
|---|---|---|
| 4 KiB | 2.05 | 2.05 |
| 64 KiB | 2.07 | 2.07 |
| 256 KiB | 2.02 | 1.52 |
| 1000 KiB | 2.01 | 1.14 |

A smaller `block_size` (32 KiB at least) moves the gain to smaller appends, and
costs more metadata.

Three stores on three pools of the same disk, a record committed once two have
it, 4 KiB appends: p50 0.67 ms and p99 1.8 ms. With one store away: 0.57 ms and
1.1 ms. The log waits for every store in use, not only for the two fastest.

## 9. Limits, and where to go next

- `zfs-dmu` copies the data of an append under a lock of the whole objset
  (`Objset::buf_lock`), so appends to different chunks only overlap outside
  of that copy.
- `open` reads the metadata of every chunk, one object at a time.
- `sync=disabled` on the dataset turns `sync` into a no-op.
- Next, roughly by value: an epoch to keep a second writer out; appends to a
  `ReplicatedLog` that share the log writes, as those of one store do; several
  named logs in the same stores; a power-loss test that drops unflushed
  writes under the vdev.
