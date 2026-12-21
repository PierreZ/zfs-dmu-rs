# The ZFS DMU, explained

This document explains the **DMU** (Data Management Unit), the transactional
object store at the heart of ZFS, and how this repository lets you drive it
from Rust. It is written against OpenZFS 2.4 (the version the flake pins);
file and symbol names refer to the [OpenZFS source tree](https://github.com/openzfs/zfs).

Every concept below links to a runnable example. Run any of them with
`nix run .#<name>` (or `cargo run --example <name>` inside `nix develop`).

- [1. Where the DMU sits](#1-where-the-dmu-sits)
- [2. From disks to a tree of blocks: the SPA](#2-from-disks-to-a-tree-of-blocks-the-spa)
- [3. Objects and dnodes](#3-objects-and-dnodes)
- [4. Object sets](#4-object-sets), [properties](#properties),
  [native encryption](#native-encryption)
- [5. dbufs and the ARC](#5-dbufs-and-the-arc)
- [6. Transactions and transaction groups](#6-transactions-and-transaction-groups), [the intent log](#the-intent-log-zil)
- [7. Copy-on-write, snapshots and space](#7-copy-on-write-snapshots-and-space):
  [block pointers](#block-pointers-seen-from-rust),
  [finding what changed](#finding-what-changed), [clones](#clones),
  [rollback and renames](#rollback-and-renames), [send streams](#send-streams)
- [8. The ZAP](#8-the-zap)
- [9. The bonus buffer](#9-the-bonus-buffer), [large dnodes](#large-dnodes),
  [system attributes](#system-attributes-sa)
- [10. How the ZPL, zvols and Lustre use the DMU](#10-how-the-zpl-zvols-and-lustre-use-the-dmu)
- [11. Running kernel code in userspace: libzpool](#11-running-kernel-code-in-userspace-libzpool)
- [12. The DMU API, and its Rust mapping](#12-the-dmu-api-and-its-rust-mapping)
- [13. Pitfalls](#13-pitfalls)
- [14. Further reading](#14-further-reading)

---

## 1. Where the DMU sits

ZFS is a stack of layers. Read it from the bottom up:

```
            consumers   ┌─────────┐  ┌─────────┐  ┌──────────────┐  ┌───────────┐
                        │   ZPL   │  │  ZVOL   │  │ Lustre (OSD) │  │ this repo │
                        │ (POSIX) │  │ (block) │  │              │  │           │
                        └────┬────┘  └────┬────┘  └──────┬───────┘  └─────┬─────┘
                             │  ZIL (intent log), ZAP, SA (system attributes)
                        ┌────┴────────────┴──────────────┴────────────────┴─────┐
 datasets, snapshots ── │ DSL: Dataset and Snapshot Layer                       │
                        ├───────────────────────────────────────────────────────┤
 objects, txs ───────── │ DMU: Data Management Unit                             │
                        │   objsets · dnodes · dbufs · transactions             │
                        ├───────────────────────────────────────────────────────┤
 caching ────────────── │ ARC: Adaptive Replacement Cache (+ L2ARC)             │
                        ├───────────────────────────────────────────────────────┤
 I/O pipeline ───────── │ ZIO: checksums, compression, encryption, dedup, gang  │
                        ├───────────────────────────────────────────────────────┤
 storage ────────────── │ SPA: Storage Pool Allocator · vdevs · metaslabs        │
                        └───────────────────────────────────────────────────────┘
                              files            disks           mirrors / raidz
```

- The **SPA** turns a set of devices (vdevs) into one pool of blocks. It
  allocates space, and owns redundancy (mirror, raidz, draid) and the pool's
  root (the uberblock).
- The **ZIO** pipeline is how every block reaches the disk: compress, encrypt,
  checksum, allocate, write. Reads run it the other way, verifying checksums
  and self-healing from redundant copies.
- The **ARC** caches blocks in memory.
- The **DMU** sits on top of these. It presents the pool as **object sets**
  that contain **objects**. An object is a sparse array of bytes plus a small
  "bonus" buffer. The DMU guarantees that changes are **transactional**:
  a group of modifications reaches the disk entirely or not at all.
- Everything else is built on objects. The DSL keeps the list of datasets
  and their properties in objects. A ZFS filesystem (the ZPL) is a set of
  objects: one per file, one ZAP per directory. A zvol is one big object.

The DMU's contract is small. Most of the cleverness of ZFS (checksums,
copy-on-write, snapshots, compression) happens below it or because of it, so
any DMU consumer gets those for free. This repository is such a consumer:
the examples build a key-value store and a tiny filesystem directly on DMU
objects.

## 2. From disks to a tree of blocks: the SPA

You need a little SPA background to understand what a DMU commit really does.

**Vdevs.** A pool is a tree of virtual devices. Leaves are disks or files.
Interior vdevs (mirror, raidz) add redundancy. Each top-level vdev is cut into
**metaslabs** (a few hundred per vdev), which are the units of space
allocation. *Example: [`hello`](../crates/zfs-dmu/examples/hello.rs) creates a
pool on one sparse file, and the `mirror_pool` test uses a two-file mirror.*

**Block pointers.** ZFS never addresses data by "disk + offset" alone. A
128-byte `blkptr_t` (`include/sys/spa.h`) holds:

- up to three **DVAs** (data virtual addresses: vdev + offset + size), which
  are the copies of the block;
- the logical and physical (compressed) sizes, and the compression algorithm;
- the **checksum** of the block's contents (256 bits);
- the **birth txg**, the transaction group in which the block was written;
- the block's type and level in its tree, and a fill count.

Because a parent block stores the checksum of each child, the whole pool is a
**Merkle tree**. A block is trusted only if its checksum matches the one held
by its parent. Silent corruption is therefore detected, and repaired from
another copy when one exists.

**Self-healing and scrubs.** *Example:
[`selfheal`](../crates/zfs-dmu/examples/selfheal.rs).* The example scribbles
over blocks of a vdev file while the pool is exported, then imports it again:

- On a two-way mirror with one side damaged, every read still returns the
  right data. A mirror spreads reads over its children. A block read from the
  bad side fails its checksum, is re-read from the good side, and the bad copy
  is rewritten (`vs_checksum_errors` and `vs_self_healed` grow on that vdev).
  Blocks that happened to be read from the good side stay corrupt on the
  other side: ZFS only checks what it reads.
- A **scrub** (`spa_scan(POOL_SCAN_SCRUB)`, `Pool::scrub`) reads every copy
  of every allocated block, by walking the block tree from the uberblock, and
  repairs whatever has a good copy left. It runs in syncing context, a slice
  per txg. The example damages even blocks on one side and odd blocks on the
  other, and the scrub repairs all of them.
- On a single disk with `copies=1`, a damaged block is lost. The read fails
  with `ECKSUM`: ZFS never hands out a block whose checksum does not match.
  With `copies=2` the same damage heals, because the second DVA is another
  copy on the same disk.

A DVA's offset is relative to the start of the vdev's data area, after the
two front labels and the boot area (`VDEV_LABEL_START_SIZE`, 4 MiB). On a
file vdev or a mirror child, the block is at byte `4 MiB + offset`. The
error counters (`Pool::vdev_tree`, from `spa_get_stats`, the nvlist that
`zpool status` prints) live in memory and start at zero on each import.

**RAID-Z.** *Example: [`raidz`](../crates/zfs-dmu/examples/raidz.rs), test
`raidz_survives_lost_disks_and_expands`.* A RAID-Z vdev
(`Layout::Raidz { parity }`, `vdev_raidz.c`) spreads each block over its
disks in rows of `ndisks - parity` data sectors plus `parity` parity
sectors (XOR, then Reed-Solomon style syndromes for raidz2 and raidz3). Unlike
RAID-5, the stripe width varies: every block is a full stripe of its own,
so a write never has to read old parity (no "write hole"). The cost lands on
small blocks. A block of one sector still needs `parity` parity sectors, and
each allocation is rounded up to a multiple of `parity + 1` sectors, so
that no hole is left that is too small to use. With 4 disks and 512-byte
sectors, the example measures the DVAs' `asize`:

| Block | raidz1 | raidz2 |
|---|---|---|
| 512 B | 2.00x | 3.00x |
| 4 KiB | 1.50x | 2.25x |
| 128 KiB | 1.34x | 2.00x |

With 4 KiB-sector disks (`ashift=12`) every row moves up 8x: a 4 KiB block costs what a 512 B one costs here, and a 32 KiB block what a 4 KiB one does.
That is why small `recordsize`/`volblocksize` and RAID-Z mix badly. Since the
DVA `asize` includes parity, ZFS reports space *deflated* by the vdev's
ideal data ratio (`vdev_deflate_ratio`). `dmu_object_info`'s physical size
and `zfs list` show 1.0x for large blocks, and the padding of small blocks
shows up as unexpectedly high usage.

A raidz2 survives two lost disks. In the example two of four disks are
overwritten and a scrub rebuilds 16 MiB from the other two. A raidz1 with
two lost disks cannot even be imported (`EIO`), because the pool's own
metadata is gone with them. **RAID-Z expansion** (OpenZFS 2.3,
`spa_vdev_attach` on the raidz vdev itself, `Pool::expand_raidz`) adds a
disk to a RAID-Z vdev. A background task reflows every allocated sector onto
the wider layout while the pool stays online (`Pool::raidz_expansion`,
`Pool::wait_raidz_expansion`). The reflow moves sectors but does not
re-stripe blocks: existing blocks keep their old data-to-parity ratio (2+2
in the example, 2.00x), and only new writes use the wider rows (3+2, 1.68x).
The pool's capacity is still computed with the original ratio, so it
under-reports the space actually gained.

**dRAID.** *Example: [`draid`](../crates/zfs-dmu/examples/draid.rs), test
`draid_distributed_spare_rebuild`.* dRAID (`Layout::Draid`,
`vdev_draid.c`, OpenZFS 2.1) fixes the redundancy group width
(`data + parity` sectors, padded to full width, so it pays more for small
blocks than RAID-Z). It rotates the groups over every disk with a
precomputed permutation, and reserves `spares` disks' worth of
**distributed spare** space on all of them. Replacing a failed disk by a
distributed spare (`draid<p>-<top>-<n>`,
`Pool::replace_with_distributed_spare`) starts a **sequential rebuild**
(`vdev_rebuild.c`, `Pool::wait_rebuild`): it copies allocated space in
offset order, reading from and writing to every surviving disk at once,
without walking the block tree or checking checksums. A scrub then follows
automatically to verify them. A RAID-Z resilver writes everything to the
one new disk instead: 15 MiB in the example, while the other disks write
about 2 MiB each. The example shows that the spare really holds the failed
disk's columns: with two more disks offline (three of seven gone, parity 2),
the data still reads back. Replacing the failed disk with a new one later
(`Pool::replace`) frees the spare again.

**Allocation classes.** *Example:
[`classes`](../crates/zfs-dmu/examples/classes.rs), test
`allocation_classes`.* Each top-level vdev belongs to an allocation class
(`alloc_bias` in its config, `Pool::add_class_vdevs`). The metaslab
allocator picks the class of each block when it allocates it
(`spa_preferred_class`, from the block's type, level and size):

- **special** (typically an SSD mirror in front of disks) gets every
  metadata block (indirect blocks, dnodes, ZAPs, the MOS) and the data blocks
  up to the dataset's `special_small_blocks`. In the example, a 32 MiB object
  with 128K blocks lands entirely on the normal class, while a 20000-entry ZAP
  lands entirely on the special class. With `special_small_blocks=16K`, a
  4K-block object follows the metadata. A full special class spills over to
  the normal one.
- **dedup** holds only the dedup table.
- **log** (a "SLOG") holds intent log blocks. `zio_alloc_zil` tries it first,
  then space reserved on the special and normal vdevs. In the example, 200
  logged 4 KiB writes, each followed by `commit_log`, write 1.6 MiB to the
  log vdev and nothing else until the txg syncs.

`Pool::class_allocated` (`metaslab_class_get_alloc`) shows the space per
class, and `VdevStatus::bytes_written` shows the traffic per vdev.

**TRIM and initialization.** *Example:
[`trim`](../crates/zfs-dmu/examples/trim.rs), test `trim_and_initialize`.*
Freeing a block only updates the metaslab's space map: the device never
hears about it. Two background passes walk the free space of every leaf vdev
instead (`vdev_trim.c`, `vdev_initialize.c`), one thread per leaf, metaslab
by metaslab, skipping what is allocated:

- a **manual TRIM** (`zpool trim`, `spa_vdev_trim`, `Pool::trim`) tells
  the device that the free ranges hold nothing. On a file vdev, libzpool
  punches holes in the file (`fallocate(PUNCH_HOLE)`), so the example can
  watch it: 128 MiB written then destroyed leave the sparse file at
  129 MiB, and the TRIM brings it down to about 31 MiB. The `autotrim` pool
  property does the same continuously, but only on recently freed ranges,
  batched over `zfs_trim_txg_batch` (32) txgs and skipping ranges of
  32 KiB or less, so an occasional manual TRIM still helps.
- **initialization** (`zpool initialize`, `spa_vdev_initialize`,
  `Pool::initialize`) writes a pattern (`0xdeadbeef`) over the free space,
  so that a thin-provisioned device allocates it before real writes need it.
  In the example the file grows to 403 MiB of its 512 MiB.

Both can be suspended (progress kept) or canceled, and report per-leaf
progress in `vdev_stat_t` (`VdevStatus::trim`, `VdevStatus::initialize`).

**Changing disks: resilvering.** *Example:
[`resilver`](../crates/zfs-dmu/examples/resilver.rs), test
`attach_offline_replace_detach_add`.* Every leaf vdev keeps a **dirty time
log** (DTL): the ranges of txgs for which it is missing writes, because it
was offline, unreachable, or did not exist yet. A **resilver** is a scan
like a scrub, with one difference: it skips every block whose birth txg is
outside the DTLs, and since the birth txg of a whole subtree is bounded by
the one in its parent's block pointer, it skips entire subtrees without
reading them. The example shows the consequences:

- `zpool attach` (`spa_vdev_attach`, `Pool::attach`) turns a disk into a
  mirror, or adds a side to one. The new side's DTL covers all of history,
  so it gets every block.
- `zpool offline` (`vdev_offline`, `Pool::offline`) keeps the pool running
  on the other sides, `DEGRADED`. Bringing the disk back (`vdev_online`,
  `Pool::online`) resilvers only the txgs it missed: in the example, 6 MiB
  out of 30.
- `zpool replace` (`Pool::replace`) attaches the new disk under a
  temporary `replacing` vdev, resilvers it, and detaches the old one once
  the resilver is done (an async task, `spa_vdev_resilver_done`).
- `zpool detach` (`spa_vdev_detach`) and `zpool add` (`spa_vdev_add`,
  `Pool::add_vdevs`) shrink a mirror and add a top-level vdev. Existing
  data stays where it is; the allocator favours the emptier top-level vdev
  for new writes, which is how a pool rebalances over time.
- `zpool split` (`spa_vdev_split_mirror`, `Pool::split`) takes one disk out
  of every mirror and makes a new pool of them, with a new GUID: an instant,
  full copy of the pool, as of the split's txg.

These are the same functions the `zpool` ioctls call, and they refuse what
would lose data (offlining the last good copy: `EBUSY`; a smaller disk:
`EOVERFLOW`; detaching from a non-mirror: `ENOTSUP`).

**Removing a disk.** *Example:
[`removal`](../crates/zfs-dmu/examples/removal.rs), tests `device_removal`
and `device_removal_refused_with_raidz`.* Block pointers are immutable, so
`zpool remove` (`spa_vdev_remove`, `Pool::remove_vdev`, `vdev_removal.c`)
cannot rewrite the DVAs that name the vdev it removes. It copies the vdev's
allocated segments to the other vdevs instead, in syncing context, and
records where each segment went in an **indirect mapping** (one 24-byte entry
per contiguous segment: 72 bytes for 24 MiB in the example). The vdev stays
in the tree as an `indirect` vdev with no disk behind it, and keeps its
index: every old DVA still names it, and `vdev_indirect.c` translates the
read. The example deletes the file afterwards and the pool still imports and
reads everything. Frees and rewrites make segments *obsolete*; the mapping is
condensed once it is over `zfs_condense_min_mapping_bytes` (128 KiB) and 25%
obsolete. The design forbids what the mapping cannot express: no removal
when the pool has a RAID-Z or dRAID vdev or mixed sector sizes, and no new
RAID-Z vdev once a vdev was removed (`EINVAL`), and none while a checkpoint
exists. A log vdev is simply dropped once its blocks are freed.

**The uberblock.** The root of the tree is the *uberblock*. Each vdev has four
copies of the **label** (two at the start of the device, two at the end), and
each label holds a 128 KiB ring of uberblocks. Every transaction group that
syncs writes a new uberblock into the next slot of the ring. On import, ZFS
picks the valid uberblock with the highest txg. This is the commit point of
the whole pool. *Example: `zdb -l <vdev>` on any pool created by the examples
prints the labels. The [`txg`](../crates/zfs-dmu/examples/txg.rs) example
kills its process mid-flight and shows that the pool comes back at the last
uberblock.*

**Checkpoints: a whole-pool undo.** *Example:
[`checkpoint`](../crates/zfs-dmu/examples/checkpoint.rs), test
`checkpoint_and_rewind`.* `zpool checkpoint` (`spa_checkpoint`,
`Pool::checkpoint`) saves the current uberblock in the MOS and stops the
allocator from reusing any block that uberblock can reach. Frees after the
checkpoint go to a per-vdev *checkpoint space map* instead of back to the
free space: in the example, destroying a 16 MiB dataset frees nothing, and
`spa_checkpoint_get_stats` (`Pool::checkpoint_status`) reports 16 MiB held.
Importing with `ZFS_IMPORT_CHECKPOINT` (`zpool import
--rewind-to-checkpoint`, `Pool::import_rewind_to_checkpoint`) loads the
saved uberblock instead of the newest one, which brings back datasets,
data, properties and everything else as of the checkpoint, and consumes
it. `spa_checkpoint_discard` (`Pool::discard_checkpoint`) drops it instead:
a background task walks the checkpoint space maps and returns their blocks
to the free space (`Pool::wait_checkpoint_discarded`). Unlike a snapshot,
a checkpoint covers the pool's own metadata, so while one exists, changes to
the vdev layout that it could not undo are refused with
`ZFS_ERR_CHECKPOINT_EXISTS`: attach, detach, split, removal and reguid.
Adding a top-level vdev is allowed: the rewind simply forgets it.

## 3. Objects and dnodes

An **object** is identified by a 64-bit number inside an object set. Object
numbers are small integers handed out by `dmu_object_alloc` (at most 2^48 per
objset). An object is described by its **dnode**, `dnode_phys_t`
(`include/sys/dnode.h`). A dnode is 512 bytes by default, or up to 16 KiB with
the `large_dnode` feature, and contains:

| Field | Meaning |
|---|---|
| `dn_type` | Object type (`dmu_object_type_t`): plain file, directory ZAP, `UINT8_DATA`, ... |
| `dn_datablkszsec` | Data block size, from 512 B to 16 MiB (above 128 KiB needs `large_blocks`) |
| `dn_indblkshift` | Indirect block size (128 KiB by default) |
| `dn_nlevels` | Height of the block tree (1 = the dnode points straight at data blocks) |
| `dn_nblkptr` | Number of block pointers in the dnode (1 to 3) |
| `dn_maxblkid` | Highest allocated block number |
| `dn_bonustype`, `dn_bonuslen` | Type and size of the bonus buffer |
| `dn_checksum`, `dn_compress` | Per-object override, usually "inherit" |
| `dn_blkptr[]` | The roots of the block tree |
| bonus area | Bytes the consumer owns: `512 - 64 (core) - 128 × nblkptr` (320 with one block pointer) |

**The block tree.** An object is a sparse array of fixed-size *data blocks*.
Block `n` covers bytes `[n × blksz, (n+1) × blksz)`. The dnode's block pointers
point either at data blocks (`nlevels == 1`) or at *indirect blocks*. An
indirect block is an array of block pointers: a 128 KiB indirect block holds
1024 of them. Each extra level therefore multiplies the reachable size by 1024.
Unwritten regions are **holes**. They have no blocks, read as zeroes, and use
no space. Freeing a range (`dmu_free_range`) punches holes.

*Example: [`objects`](../crates/zfs-dmu/examples/objects.rs) writes 4 KiB
blocks at growing offsets and prints the tree growing:*

```
empty object                                 levels=1 blocks=0   max_offset=4096
one block at offset 0                        levels=1 blocks=1   max_offset=4096
one more block at 8 KiB (dnode has 3 bps)    levels=1 blocks=2   max_offset=12288
a 4th block: needs an indirect level         levels=2 blocks=3   max_offset=16384
block 1024: 2 levels reach 3 x 1024 blocks   levels=2 blocks=4   max_offset=4198400
block 2M (8 GiB): a 3rd level, still sparse  levels=3 blocks=5   max_offset=8589938688
after freeing the 8 GiB block                levels=3 blocks=4   max_offset=8589938688
```

**Block size.** A data block size is fixed per object once the object holds
more than one block. Choose it for the access pattern: large for streaming,
small for random updates of small records. A partial write of a block is a
read-modify-write of that whole block. The ZPL starts each file with a small
block and grows it while the file has a single block, up to `recordsize`,
with `dmu_object_set_blocksize` (`Tx::set_block_size`). That call returns
`ENOTSUP` once the object has a second block. In this crate the default is
128 KiB, with `create_object_with` to choose another size. With compression
on (the default, lz4), the unused tail of a block costs almost nothing on
disk.

**Per-object layout.** *Example:
[`layout`](../crates/zfs-dmu/examples/layout.rs), test
`per_object_block_size_checksum_and_compression`.* In the example, 256
scattered 4 KiB page writes put 1.4 MiB on disk with 4 KiB blocks and
27 MiB with 128 KiB blocks. The indirect block size can also be chosen
(`Tx::set_block_size`'s `indirect_shift`, 4 KiB to 128 KiB) while the object
has no indirect blocks. For a sparse object, 4 KiB indirects mean more
levels but a fraction of the bytes to cache. The 128 KiB indirects of a
mostly-empty tree compress to almost nothing on disk, but are cached whole.
Finally, `dn_checksum` and `dn_compress` override the objset's properties for
the object's future writes (`Tx::set_checksum`, `Tx::set_compression`);
`dmu_write_policy` picks them up when each block is written. Only the
algorithms that existed before feature flags are accepted there:
`fletcher2/4`, `sha256`, `lzjb`, `gzip-N` and `zle`, not `lz4`, `zstd`,
`sha512`, `skein`, `edonr` or `blake3`. libzpool ASSERTs on the others,
because a send stream carries each object's algorithms. The Rust API
refuses them with `EINVAL`.

**Object types** do not change how the DMU stores bytes. They tell ZFS:

- whether the object is **metadata** (it gets an extra ditto copy under the
  default `redundant_metadata=all`, and is accounted as metadata in the ARC);
- how to **byteswap** it when a pool moves between little- and big-endian
  hosts (as bytes, as `u64`s, or as a ZAP);
- whether it is **encrypted** in an encrypted dataset.

The legacy types are a fixed table (`dmu_ot[]` in `module/zfs/dmu.c`). The
"new style" types (`DMU_OTN_*`: `UINT8_DATA`, `UINT64_METADATA`, `ZAP_DATA`,
...) encode these three properties as bits, so a new consumer can describe its
objects without touching that table. Prefer the new-style types.

## 4. Object sets

An **object set** (`objset_t`, on disk `objset_phys_t`) is a namespace of
objects. Its main field is the **meta-dnode**: the dnode of a special object
whose contents are the array of every other dnode in the set. Dnode `n` lives
at offset `n × 512` of the meta-dnode's data, packed 32 to a 16 KiB block.
Object 0 is that meta-dnode, and allocating an object means finding a free
slot in this array. Since the meta-dnode is an ordinary object, it gets block
trees, holes, checksums and copy-on-write like any other.

The objset types are:

| Type | Used for |
|---|---|
| `DMU_OST_META` | The **MOS** (Meta Object Set): one per pool, rooted in the uberblock. It holds the DSL's own objects: the dataset directory, properties, space maps, the snapshot lists. |
| `DMU_OST_ZFS` | A ZFS filesystem (the ZPL interprets it) |
| `DMU_OST_ZVOL` | A zvol |
| `DMU_OST_OTHER` | Anything else. This crate creates only these, so that no ZPL or zvol code ever tries to interpret our objects. |

The **DSL** (`dsl_dir`, `dsl_dataset`) ties objsets to names (`pool/a/b`),
properties, quotas, snapshots and clones. A dataset's objset is reached
through a block pointer stored in a MOS object. So the whole pool is still one
Merkle tree: uberblock → MOS → dataset → objset → meta-dnode → dnode → blocks.

**Hold versus own.** `dmu_objset_hold` takes a reference that keeps the objset
alive, which is enough to read it. `dmu_objset_own` also gives exclusive
ownership: only one owner at a time, the way a mounted filesystem owns its
dataset. Writers own their objset. `Pool::open_objset` owns, and returns
`EBUSY` if the objset is already owned.

**Our root ZAP.** Every objset needs a well-known entry point, since object
numbers are allocated dynamically. The ZPL uses its *master node*, always
object 1, created when the objset is created. `Pool::create_objset` does the
same: it passes a callback to `dmu_objset_create`, and in the creating
transaction that callback claims object 1 as a ZAP (`zap_create_claim`).
That object is `zfs_dmu::ROOT_ZAP`.

*Example: [`inspect`](../crates/zfs-dmu/examples/inspect.rs) walks every
object of an objset with `dmu_object_next` and prints its dnode, like a
miniature `zdb -dd`.*

### Properties

*Example: [`properties`](../crates/zfs-dmu/examples/properties.rs).*

Dataset properties (`zfs set`) live in a ZAP in the MOS, managed by the DSL
(`dsl_prop.c`). Children inherit them. An objset registers callbacks for the
ones the DMU uses (`dmu_objset_open_impl`), so a change takes effect for the
next block written, on an objset that is already open. `dmu_write_policy`
reads them for every block it writes:

| Property | What the DMU does with it |
|---|---|
| `compression` | Algorithm for data blocks (metadata is always lz4 when enabled). Blocks that do not shrink by at least 12.5% are stored uncompressed. |
| `checksum` | Checksum of every block pointer below the objset. `sha256`, `sha512`, `skein`, `blake3` are cryptographically strong, which dedup requires. |
| `copies` | Number of DVAs for data blocks (1 to 3), even on a single disk. Metadata gets one more, up to 3. |
| `dedup` | Look up every new block's checksum in the dedup table (DDT). On a hit, add a reference instead of writing. |
| `recordsize` | The ZPL's maximum block size. The DMU itself takes the block size per object, at allocation. |
| `redundant_metadata`, `primarycache`, `secondarycache`, `dnodesize` | Extra metadata copies, what the ARC/L2ARC cache, default dnode size for the ZPL |

Every block pointer records its own compression, checksum and copies, so
blocks written before a change stay readable as they are. In this crate
`Pool::set_property(dataset, name, value)` takes the same names and values as
`zfs set`, validates them (libzpool's `dsl_props_set` trusts its caller), and
`Pool::property(dataset, name)` returns the effective value. The example
writes the same 8 MiB of log lines with each setting:

```text
compression       on disk      ratio
off             8.01 MiB    1.00x
lz4             3.39 MiB    2.36x
gzip-9          1.91 MiB    4.18x
zstd            1.98 MiB    4.04x
zstd-19         1.56 MiB    5.12x

dedup   objects   blocks   dedup'd bps   on disk (logical 24.00 MiB)
off           3      192             0     24.02 MiB
on            3      192           192      8.04 MiB
```

Dataset space accounting (`used`, `referenced`) charges every reference to a
block, deduplicated or not. Only pool-wide allocation (`Pool::allocated_bytes`,
`metaslab_class_get_alloc`) and the dedup ratio (`Pool::dedup_ratio_percent`)
show what dedup saved.

### Native encryption

*Example: [`encryption`](../crates/zfs-dmu/examples/encryption.rs).*

ZFS encrypts below the dbufs, in the write pipeline (`zio_encrypt`), one
block at a time. Through an owned objset you read and write plaintext; the
disk gets AES-CCM or AES-GCM ciphertext. Each encrypted dataset has a random
*master key*, stored in the MOS wrapped by the user's *wrapping key*.
Loading the wrapping key (`spa_keystore_load_wkey`, `Pool::load_key`)
unwraps the master key into an in-memory keystore. Until then
`dmu_objset_own(..., decrypt = B_TRUE, ...)` fails with `EACCES`. Keys are
never persistent: after an import every encrypted objset is locked again.
`Pool::create_encrypted_objset` takes a raw 32-byte wrapping key (what `zfs`
derives from a passphrase with PBKDF2), and `Pool::property` reads
`encryption`, `keystatus` and `keyformat` from the dataset's crypto key
object (`dsl_dataset_crypt_stats`), since they are not stored properties.

**Not every block is encrypted.** `dmu_write_policy` encrypts a block only if
its object type says so: the `ot_encrypt` column of `dmu_ot[]` for legacy
types, the `DMU_OT_ENCRYPTED` bit for new ones (`DMU_OT_IS_ENCRYPTED`).
Blocks of other types are only *authenticated*: stored in plaintext, with a
MAC in the block pointer. The ZPL's file contents, directories and SA
objects are encrypted types. `DMU_OTN_UINT8_DATA` and `DMU_OTN_ZAP_METADATA`
are not. libzpool accepts them in an encrypted objset without a word, and
the example shows what that means: those bytes sit on disk in clear text.
The safe API refuses non-encrypting types in an encrypted objset
(`ObjectType::is_encrypted`), offers the `*_ENC_*` variants, gives encrypted
objsets an encrypted root ZAP, and uses an encrypted bonus type there
(bonus buffers are encrypted inside the dnode block only if their own type
is). `BlockPointer::encrypted` and `authenticated` decode `BP_USES_CRYPT`.
An encrypted block pointer has only two DVAs: the third slot holds the salt
and IV, and the last two checksum words are the MAC.

Sending an encrypted dataset with `Pool::send` decrypts it: the stream
carries plaintext, needs the key loaded, and is received as an unencrypted
dataset. `zfs send -w` (raw, `rawok`) sends the ciphertext and the wrapped
keys instead, but OpenZFS only receives raw streams of ZPL filesystems and
zvols: `dsl_crypto_recv_raw_objset_check` rejects `DMU_OST_OTHER` with
`EINVAL`. Raw replication of these objsets is therefore not possible, and
this crate does not offer it.

## 5. dbufs and the ARC

In memory, the DMU caches object blocks as **dbufs** (`dmu_buf_impl_t`, with
the public part `dmu_buf_t`: object, offset, size, data pointer). A dbuf is
the DMU's view of one block of one object. Its data comes from an **ARC**
buffer, so two dbufs (for example the live dataset and a snapshot) can share
the same cached block.

- `dmu_buf_hold` / `dmu_bonus_hold` return a dbuf with a reference (a *hold*)
  identified by a **tag** pointer. Every hold must be released with
  `dmu_buf_rele` and the same tag. In debug builds, ZFS tracks holders by tag,
  which finds leaks.
- `dmu_read` and `dmu_write` are convenience wrappers that hold the dbufs
  covering a range, copy, and release.
- **Dirty records.** When a dbuf is modified in transaction group *T*, the DMU
  does not overwrite the cached block. It attaches a *dirty record* for *T*
  holding the new contents. One dbuf can carry dirty records for up to three
  txgs at once (open, quiescing, syncing). This is how writers keep going
  while an older txg is being written out.
- `dmu_buf_will_dirty(db, tx)` must be called before modifying a held buffer
  in place. That is how `Tx::write_bonus` updates the bonus buffer.

*Example: [`dbufs`](../crates/zfs-dmu/examples/dbufs.rs).*
`Objset::with_block(object, offset, |block_offset, bytes| ..)` is
`dmu_buf_hold`: the closure borrows the dbuf's bytes, with no copy.
`Tx::modify_block(object, offset, |block_offset, bytes| ..)` is
`dmu_buf_hold` + `dmu_buf_will_dirty`: the closure changes the block in
place, in the transaction. It needs a write hold over the whole block. The
example shows three things:

- Getting a block's bytes by borrowing is several times faster than copying
  them out. Crunching every byte is another matter: there the copy is cheap
  compared to the work.
- Changing a counter in place saves a lookup and two copies per transaction,
  but the transaction itself costs more than both.
- Dirty data is what readers see. A block modified in the open txg reads
  back modified right away, long before it is on disk. The DMU has no
  isolation between transactions: consumers serialize with their own locks,
  as the ZPL does with range locks. A snapshot has its own dbufs and still
  reads the old block.

In C nothing stops a writer from changing a block while another thread reads
it. In Rust a borrowed `&[u8]` must not change underneath, so each `Objset`
has a lock: writes to object data (`write`, `modify_block`, `free_range`,
`free_object`) take it exclusively, and `with_block` takes it shared. ZAP
objects are refused by both, because the ZAP code has its own locking.

The ARC evicts clean buffers under memory pressure, using its adaptive mix of
recency and frequency. Dirty data cannot be evicted until it has synced, and
the write throttle (next section) bounds how much of it can accumulate.

*Example: [`bench`](../crates/zfs-dmu/examples/bench.rs) measures the
difference: reads served by the ARC run several times faster than the same
reads after the pool is exported and imported again (a cold cache), and an
empty transaction costs a few microseconds.*

## 6. Transactions and transaction groups

This is the core of the DMU's design. *Examples:
[`txg`](../crates/zfs-dmu/examples/txg.rs) and
[`concurrency`](../crates/zfs-dmu/examples/concurrency.rs).*

### Transaction groups (txgs)

ZFS does not write each change as it happens. It batches every change into a
**transaction group**, identified by an increasing 64-bit number. At any time
there are up to three active txgs (`module/zfs/txg.c`):

1. **open**: accepting new transactions;
2. **quiescing**: closed to new transactions, waiting for the ones already
   assigned to it to commit;
3. **syncing**: being written to disk by the sync thread (`spa_sync`).

A txg is closed when it is old enough (`zfs_txg_timeout`, 5 seconds by
default), when it holds enough dirty data (`zfs_dirty_data_sync_percent` of
`zfs_dirty_data_max`), or when someone waits for it (`txg_wait_synced`).
Syncing a txg means: write every dirty block to a **new** location
(copy-on-write), which changes the block pointers in the parents, so write the
parents too, up to the MOS. It may take several passes, since allocating space
dirties space maps, which are themselves objects. Finally a new uberblock is
written. Once that uberblock is on disk, the txg is durable, and the pool on
disk moved atomically from state *T-1* to state *T*.

Because the old blocks are never overwritten, a crash at any moment leaves the
pool at the last complete uberblock. ZFS has no fsck: there is nothing to
repair, because the on-disk state is always consistent.

### Transactions (`dmu_tx_t`)

A transaction is the unit of atomicity a consumer sees. Every change belongs to
exactly one transaction, and every transaction belongs to exactly one txg. The
lifecycle (see the big comment above `dmu_tx_assign` in `include/sys/dmu.h`)
is:

```
dmu_tx_create(os)
    dmu_tx_hold_write(tx, obj, off, len)       ┐
    dmu_tx_hold_free(tx, obj, off, len)        │  1. declare what you will
    dmu_tx_hold_zap(tx, zapobj, add, name)     │     modify. Nothing is
    dmu_tx_hold_bonus(tx, obj)                 ┘     modified yet.
dmu_tx_assign(tx, DMU_TX_WAIT)                    2. join the open txg.
    ── on error: dmu_tx_abort(tx); maybe retry       The only step that fails.
dmu_object_alloc / dmu_write / zap_add / ...      3. modify.
dmu_tx_commit(tx)                                 4. done; no rollback.
```

**Why declare up-front?** Once a transaction has modified something, it cannot
fail, since there is no undo. So everything that can fail must happen before
the first modification:

- **Space.** From the holds, the DMU estimates the worst-case space the
  transaction will consume: the data blocks, plus every indirect block up to
  the dnode, plus the dnode block, plus some MOS overhead. If the pool (or a
  quota) cannot cover it, `dmu_tx_assign` fails with `ENOSPC` or `EDQUOT`,
  and the caller aborts cleanly.
- **The write throttle.** The pool limits how much dirty data can wait in
  memory (`zfs_dirty_data_max`, 10% of RAM by default). Past
  `zfs_delay_min_dirty_percent` (60%) of that limit, `dmu_tx_assign` *delays*
  new transactions in proportion to the excess, so writers slow down smoothly
  to the speed of the disks instead of hitting a wall. At the limit it blocks.
  With `DMU_TX_NOWAIT` it returns `ERESTART` instead, and the caller retries
  later. That is `TxBuilder::try_assign`.
  *Example: [`throttle`](../crates/zfs-dmu/examples/throttle.rs)* writes
  256 MiB three times, with the default limit, 32 MiB and 4 MiB
  (`zfs_dmu::tunables::set_dirty_data_max`), and prints how long each
  `dmu_tx_assign` waited. With the default, the writer runs ahead at memory
  speed and then stalls for tens of milliseconds at once while a big txg
  syncs. With 32 MiB, the delays are spread over many sub-millisecond waits,
  txgs are smaller, and throughput is the best of the three. With 4 MiB, the
  throttle chokes the writer into hundreds of tiny txgs, each paying the
  fixed cost of a sync.
- **Consistency of the accounting.** A modification outside the declared holds
  breaks the space estimate. Debug builds of ZFS `VERIFY` this and panic. The
  Rust `Tx` checks every operation against the holds and returns `EINVAL`
  before calling into libzpool.

`DMU_NEW_OBJECT` is used in holds for objects that do not exist yet:
`dmu_tx_hold_bonus(tx, DMU_NEW_OBJECT)` reserves an object allocation, and
`dmu_tx_hold_write(tx, DMU_NEW_OBJECT, off, len)` covers writes to objects
created in the transaction. These are `hold_new_object` and
`hold_new_object_write` in the Rust API.

**Commit is not durability.** After `dmu_tx_commit`, the changes are visible to
every reader at once, but they are in memory only. They become durable when
the txg syncs. To know when, you can:

- wait: `txg_wait_synced(dp, txg)`. That is `Tx::commit_sync`,
  `Objset::wait_synced` and `Pool::sync`.
- be called back: `dmu_tx_callback_register(tx, cb, arg)` runs `cb` when the
  txg is on disk, or with an error if it never gets there. That is
  `Tx::on_commit`. Lustre uses this to tell clients when their requests are
  safe.

The [`txg`](../crates/zfs-dmu/examples/txg.rs) example commits a change
without waiting, then calls `abort()` on its own process before the txg syncs.
After re-import, the synced change is there, the unsynced one is gone, and the
pool is consistent. The ZPL closes this gap for `fsync` and `O_SYNC` with the
**ZIL** (ZFS Intent Log), which logs individual operations to stable storage
immediately and replays them after a crash. The DMU itself has no log, and this
crate does not use the ZIL: durability is per txg.

**Batching.** Many transactions share a txg, so their cost is amortised: the
indirect blocks, dnode blocks and MOS updates are written once per txg, not
once per transaction. In the `txg` example, 500 small transactions land in a
single txg. The `concurrency` example runs 8 threads committing concurrently,
and the DMU lets them proceed in parallel into the same txgs.

**Keep transactions small.** A single hold covers at most `DMU_MAX_ACCESS`
(64 MiB). Large operations, such as freeing a huge object, are split into
several transactions (`dmu_free_long_range` does this). A free that releases
more space than it consumes can be marked `dmu_tx_mark_netfree`, which lets it
through even when the pool is almost full. That is how you can still delete
files on a full pool. Lustre runs frees in their own transactions for this
reason.

### The intent log (ZIL)

*Example: [`zil`](../crates/zfs-dmu/examples/zil.rs).*

Waiting for a txg to make one write durable is expensive: the whole txg is
written out (every dirty block, the indirect blocks above them, the MOS, the
uberblock), and txgs are spaced seconds apart. For `fsync` and synchronous
writes, the ZPL and zvols use the **ZFS Intent Log** (`zil.c`) instead.
Every objset has one, rooted in its `objset_phys_t` (`os_zil_header`).

- In the same transaction as the change, the consumer creates a *log record*
  (`zil_itx_create`, an `itx_t` holding e.g. an `lr_write_t`) and hands it to
  the log (`zil_itx_assign`). This only queues it in memory.
- `zil_commit` writes the queued records into *log write blocks* (lwbs), a
  chain of blocks each pointing to the next, and waits for that I/O only.
  Small writes carry their data in the record (`WR_COPIED`). Larger ones are
  copied from the DMU when the log block is written (`WR_NEED_COPY`, through
  the consumer's `get_data` callback). Huge ones are written in place with
  `dmu_sync` and only their block pointer is logged (`WR_INDIRECT`).
- When the txg syncs, its records are obsolete and their log blocks are
  freed.
- After a crash, `spa_load` *claims* the log blocks of every objset, and the
  consumer *replays* the records when it next opens the objset
  (`zil_replay`, with one replay function per record type). Each replayed
  change is redone in a new transaction, and `zil_replaying` records the
  progress so that a crash during replay is safe too.

In this crate every writable `Objset` opens its log (`zil_open`) and
replays it (`zil_replay`), as a zvol does. `Tx::write_logged` is `Tx::write`
plus a `TX_WRITE` record, `Objset::commit_log` is `zil_commit`, and
`Objset::replayed_records` says what the last open replayed. In the example
a durable append costs about 0.3 ms instead of about 6 ms with
`commit_sync`, on a pool backed by a file. A child process then logs five
journal entries, writes a sixth without logging, and aborts. After the
import, the five entries come back from the log and the sixth is gone.

For a complete user of the log, with crash recovery, see the
[log store](log-store.md) (example
[`logstore`](../crates/zfs-log-store/examples/logstore.rs)).

Things to know:

- **The first `zil_commit` of an objset waits for a txg**: creating the log
  chain (`zil_create`) updates the objset's ZIL header, which must reach the
  disk first.
- **Only what is logged is replayed.** This crate logs writes, not object
  creations. The ZPL logs every namespace operation (`TX_CREATE`,
  `TX_REMOVE`, `TX_RENAME`, ...) because a file whose creation is lost cannot
  get its writes back. Here, create objects with `commit_sync` before you
  rely on the log for them. A replayed write to an object that no longer
  exists is skipped.
- **An error during replay drops the rest of the log**, for every object.
  This crate skips the write instead when it continues a block that cannot be
  read back (`Objset::skipped_records`).
- **A log vdev takes the log blocks** when the pool has one (see
  "Allocation classes" in section 2); otherwise they are allocated from
  space reserved on the normal vdevs (`embedded_log` class).
- **`sync=disabled` turns `zil_commit` into a no-op**: `commit_log` returns
  at once and nothing is durable before the txg syncs. The `classes`
  example shows 200 commits in 3 ms.
- **`WR_NEED_COPY` records carry the data as of the commit**, not as of the
  write. A later unlogged write to the same range ends up in the log. If the
  range was freed meanwhile, the log gets zeroes.
- **`WR_INDIRECT` avoids writing the data twice.** `write_logged` uses it for
  whole blocks of at least 32 KiB, following ZFS's own policy
  (`zil_write_state`), and not when there is a log vdev. `dmu_sync` writes the
  block at once from its dbuf, and the txg later only adopts the block
  pointer. The block must not change or be freed during that I/O: the ZPL has
  range locks for this, and this crate a smaller version (`ranges.rs`). The
  price is on the read side of a crash: if such a block is unreadable, the
  replay stops there, before this crate has a say.

## 7. Copy-on-write, snapshots and space

*Example: [`snapshots`](../crates/zfs-dmu/examples/snapshots.rs).*

Since ZFS never overwrites a live block, keeping an old version of the tree
costs nothing more than keeping its root. A **snapshot** is exactly that: the
DSL records the dataset's current objset block pointer as a read-only dataset
(`pool/ds@snap`). Taking one is O(1).

The question is when a block can be freed. Every block pointer carries its
**birth txg**. When the live dataset frees or overwrites a block born *after*
the most recent snapshot, nobody else can reference it, so it is freed at once.
When the block is older, the most recent snapshot still references it, and it
goes on that snapshot's **deadlist** instead. Destroying a snapshot walks the
deadlists to find the blocks that no remaining snapshot needs. This birth-time
scheme is why snapshots and clones are cheap, and why `zfs send -i` can find
changed blocks quickly: it skips any subtree whose birth txg is older than the
base snapshot.

In the example, the first MiB of an 8 MiB object is overwritten after a
snapshot. The live objset sees the new bytes, `data@v1` still reads the old
ones, and both share the 7 untouched MiB.

### Block pointers, seen from Rust

*Example: [`blocks`](../crates/zfs-dmu/examples/blocks.rs).*

`Objset::traverse` wraps `traverse_dataset` and hands every block pointer to a
closure, decoded into a `BlockPointer`: up to three DVAs
(`<vdev:offset:allocated size>`), logical and physical size, compression,
checksum, logical and physical birth txg, fill count, and the bookmark
(objset, object, level, blkid) saying where in the tree it sits. A run on a
fresh objset shows the structure from section 2 directly:

```text
objset root          OBJSET   4096L/ 512P lz4 fletcher4 birth 6 fill 3 <0:0x14a00:0x200> <0:0x100ea00:0x200>
dnodes  L5 #0        DNODE  131072L/1024P lz4 fletcher4 birth 6 fill 3 ...
...
dnodes  L0 #0        DNODE   16384L/ 512P lz4 fletcher4 birth 6 fill 3 ...
obj 1   L0 #0        ZAP_METADATA 512L/0P lz4 off     birth 5 fill 0 EMBEDDED
obj 2   L1 #0        UINT8_DATA 131072L/1024P lz4 ...   birth 6 fill 6 (two DVAs)
obj 2   L0 #0..#5    UINT8_DATA   4096L/4096P off ...   birth 6 fill 1 (one DVA)
```

Things worth noticing:

- **Metadata has two copies, data one.** Indirect blocks, dnode blocks and
  the objset root get an extra DVA (`copies` is bumped for metadata).
- **The meta-dnode is deep.** Its tree has six levels so that 2^48 objects
  fit, even when only three are allocated. Each level above L0 compresses to
  1 KiB because it is mostly empty block pointers.
- **Tiny blocks are embedded.** With the `embedded_data` feature, a block
  that compresses to 112 bytes or less is stored *inside* the block pointer
  (no DVA, no checksum). The root ZAP and a 4 KiB block of one repeated
  byte both end up there.
- **Fill counts** say how many non-hole L0 blocks (or allocated dnodes)
  are below a pointer. They let traversal and `dmu_offset_next` skip empty
  subtrees.
- **COW moves the whole path.** Rewriting one 4 KiB block gives it a new DVA
  and birth txg, and also the L1 above it, the dnode block holding its
  dnode, the six meta-dnode levels, and the objset root.

`traverse_dataset` also reports holes (all-zero block pointers, inside
indirect blocks that exist) and calls back once per dnode at level -3
(`ZB_DNODE_LEVEL`) with the dnode block's pointer: filter them with
`bp.hole` and `bookmark.is_dnode_visit()`. Returning `Visit::SkipChildren`
prunes a subtree; `Visit::Stop` ends the walk.

Pools are created with every feature this libzpool supports enabled, as
`zpool create` does (lz4, embedded_data, large_blocks, ...). Without that,
`spa_create` makes a pool with only the legacy on-disk behaviours: no lz4
(compression falls back to lzjb) and no embedded blocks.

### Finding what changed

*Example: [`changes`](../crates/zfs-dmu/examples/changes.rs).*

Birth txgs make incremental work cheap. Three tools, from coarse to fine:

- `Objset::objects_changed_since(txg)` (`dmu_object_next` with a txg) skips
  every dnode *block* not rewritten since `txg`. It returns the objects that
  share a dnode block with a changed one too (32 dnodes of 512 bytes per
  16 KiB block), so treat it as a superset.
- `Objset::traverse(since_txg, ..)` skips every subtree whose birth txg is not
  newer. This is how `zfs send -i` finds changed blocks: in the example, a
  2000-object objset with three modified objects needs about 0.4% of the
  block pointers a full walk visits.
- `Objset::next_data` / `next_hole` (`dmu_offset_next`) are `SEEK_DATA` /
  `SEEK_HOLE` inside one object, answered from the indirect blocks without
  reading data. The object must have no dirty data (sync first).

### Clones

*Example: [`clones`](../crates/zfs-dmu/examples/clones.rs).*

A clone (`Pool::clone_snapshot`, `dsl_dataset_clone`) is a new writable
dataset whose objset starts as a copy of a snapshot's root block pointer.
Every block is shared until one side overwrites it, so a clone costs nothing
until it diverges; `Objset::dataset_info()` (`dsl_get_*`) shows `referenced`
staying the same while `used`/`unique` grow only with the new blocks.
The snapshot cannot be destroyed while a clone depends on it.
`Pool::promote` (`dsl_dataset_promote`) reverses the dependency: the clone
takes over the snapshot (and those before it), and the old origin becomes
the clone. This is how you "keep" a clone and drop the original.

### Block cloning (BRT)

*Example: [`reflink`](../crates/zfs-dmu/examples/reflink.rs), tests
`block_cloning`, `block_cloning_against_model`.*

A dataset clone shares a whole objset. **Block cloning** (the
`block_cloning` feature, OpenZFS 2.2) shares a range of blocks between two
objects: it is what `cp --reflink` and `copy_file_range` do on the ZPL. The
destination's level-0 block pointers become copies of the source's, and the
**block reference table** (BRT, `module/zfs/brt.c`) counts the extra
references, per vdev, keyed by DVA offset. When a block is freed, ZFS first
looks it up in the BRT (`brt_maybe_exists`, `brt_entry_decref`): if it is
still referenced elsewhere, only the count goes down. Nothing is read and
no data is written, so in the example cloning 64 MiB takes about a
millisecond and allocates nothing; `zpool get bcloneused,bclonesaved`
(`brt_get_used`, `brt_get_saved`, `Pool::clone_stats`) count the sharing.

From the DMU, a clone is two calls (see `zfs_clone_range`):

1. `dmu_read_l0_bps` copies the source's block pointers. It returns
   `EAGAIN` for a block written or freed in a txg that has not synced yet:
   its final block pointer does not exist yet.
2. In a transaction declared with `dmu_tx_hold_clone_by_dnode`,
   `dmu_brt_clone` overrides the destination's dbufs with those block
   pointers (`dr_brtwrite`, like a write whose block is already on disk)
   and queues BRT increments (`brt_pending_add`). They are applied at the
   very start of the txg's sync (`brt_pending_apply`), before any free of
   that txg, so a clone and a free of the source in the same txg are safe.

In Rust, `TxBuilder::hold_clone` declares the destination range and
`Tx::clone_range` does both steps. The source can be another objset of the
pool or a snapshot (restoring part of a file from a snapshot without
copying it), but not another pool. libzpool checks very little here, so the
Rust side refuses what would trip an `ASSERT`:

- the destination block size must equal the source's (`EXDEV`), and offsets
  and length must be multiples of it (`EINVAL`; a misaligned hold already
  asserts in `dmu_tx_count_clone`);
- encrypted blocks only clone within their own objset (`EXDEV`): the ZPL
  also allows other datasets that share the same key;
- only data blocks: metadata and ZAPs are refused.

One rule is about time rather than arguments. The BRT increments of a txg
apply before that txg's frees but after the frees of every *earlier* txg.
A transaction of an earlier txg that is still open and frees (or
overwrites) a source block after the clone read its pointer would free a
block the clone is about to reference. The ZPL prevents this with range
locks held for the whole life of each transaction. `Tx::clone_range` checks
instead that no other live transaction declared a write or free on the
source object (`EBUSY`).

### Rollback and renames

*Example: [`rollback`](../crates/zfs-dmu/examples/rollback.rs).*

Rollback (`Pool::rollback`, `dsl_dataset_rollback`) is the inverse of a
snapshot, and just as cheap: in one sync task the live dataset gets a copy of
its latest snapshot's root block pointer, and every block born since that
snapshot is freed. Only the latest snapshot is a valid target; `zfs rollback
-r` destroys the newer ones first. Two rules come from the sync task's check
function: the dataset must not be owned (an open `Objset` makes it `EBUSY`),
and the snapshot must not have been taken in the txg that is still open
(`EAGAIN`; `Pool::rollback` waits for a sync and retries once).

`Pool::snapshots` lists a dataset's snapshots with `dmu_objset_find`
(`DS_FIND_SNAPSHOTS`) and reads each one's properties under a short
`dsl_dataset_hold`. A snapshot's `unique` bytes are what destroying it would
free. Right after a rollback, the snapshot it rolled back to has no unique
bytes left: the live dataset now references every one of its blocks.

Renames (`Pool::rename` with `dsl_dir_rename`, and `Pool::rename_snapshot`
with `dsl_dataset_rename_snapshot`) only rewrite names in the MOS: the
child-name ZAP of the parent dsl_dir, or the dataset's snapshot-name ZAP.
Object numbers and blocks do not change, and snapshots follow their dataset.
The safe API refuses to rename an open objset (`dsl_dataset_long_held`),
because the `Objset` would keep its old name.

### Send streams

*Example: [`replicate`](../crates/zfs-dmu/examples/replicate.rs).*

`zfs send` is a DMU feature (`dmu_send.c`): it walks a snapshot's block tree
(`traverse_dataset`, from the base snapshot's txg for an incremental) and
writes a stream of records: `BEGIN`, then per object an `OBJECT` record (its
dnode: type, block size, bonus buffer) followed by `WRITE` / `FREE` records
for its data, `FREEOBJECTS` for ranges of unallocated object numbers, and
`END`. Each record is a 312-byte `dmu_replay_record_t`, some followed by a
payload. With the `-Lec` flags, which this crate always uses, large blocks,
compressed blocks and embedded block pointers are sent as they are stored,
with no decompression. `zfs receive` (`dmu_recv.c`) replays the records in a
new dataset, or in a clone of the base snapshot that is swapped in at the
end, and creates the snapshot.

In this crate, `Pool::send("ds@snap", Some("ds@base"), &mut impl Write)`
produces a stream and `Pool::receive("ds@snap", path)` consumes one, without
the ioctl layer. The example replicates a dataset to a second pool and
decodes the incremental stream:

```text
OBJECT          object 2 type 0x80 blksz 131072 bonus 0 B dnode 512 B
FREE            object 2 offset 4194304 length to the end
WRITE           object 2 offset 1048576 size 131072
FREEOBJECTS     objects 4..+1
OBJECT          object 5 type 0x80 blksz 131072 bonus 0 B dnode 512 B
WRITE           object 5 offset 0 size 131072 (sent compressed: 1024 B)
```

Rewriting 64 KiB of a 4 MiB object sends one 128 KiB block, because the
block is the unit. A deleted object becomes a `FREEOBJECTS` range. An
incremental receive needs the destination to still be at the base snapshot:
if it changed (or got a later snapshot), `dmu_recv_begin` fails with
`ETXTBSY`, and `zfs receive -F` would roll it back first.

## 8. The ZAP

*Examples: [`kv`](../crates/zfs-dmu/examples/kv.rs) and
[`tree`](../crates/zfs-dmu/examples/tree.rs).*

The **ZAP** (ZFS Attribute Processor, `module/zfs/zap*.c`) is a hash table
stored in an object. It maps names (up to 255 bytes) to values: arrays of 1-,
2-, 4- or 8-byte integers, at most 8 KiB in total. Nearly every name-to-thing
mapping in ZFS is a ZAP: directories (name → object number), dataset
properties, the child-dataset and snapshot lists in the MOS, the pool
directory (object 1 of the MOS), the feature flags.

It comes in two formats, and ZFS switches between them automatically:

- **micro ZAP**: a single block of 64-byte entries, each a `u64` value plus a
  name of up to 49 bytes. It is compact and fast, and most directories are
  micro ZAPs.
- **fat ZAP**: once an entry does not fit (a longer name, a value that is not
  a single `u64`) or the block is full (128 KiB by default), the object is
  converted to an extensible hash table: a pointer table indexed by hash
  prefix, leaf blocks with chained entries, and a header block.

The ZAP is built entirely on DMU primitives. Its updates take part in your
transaction, and the `dmu_tx_hold_zap(tx, obj, add, name)` hold lets the DMU
estimate how many ZAP blocks the operation could touch.

In this crate, `Tx::zap_add_u64`, `zap_update_u64(s)`, `zap_update_bytes` and
`zap_remove` write, while `Objset::zap_lookup_*`, `zap_count` and
`zap_entries` (a `zap_cursor_t`, iterating in hash order) read. The `zap_directory` test inserts 2000
entries plus a byte-string value, which forces the micro-to-fat upgrade.

The `tree` example builds a small filesystem namespace: directories are ZAPs
whose entries pack the child's object number with a type tag in the top bits,
the same trick ZPL directory entries use (`ZFS_DIRENT_OBJ` /
`ZFS_DIRENT_TYPE`).

## 9. The bonus buffer

*Examples: [`kv`](../crates/zfs-dmu/examples/kv.rs) (the value length lives in
the bonus) and the `bonus_buffer` test.*

The bonus buffer is a small byte area inside the dnode itself (up to 320 bytes
with 512-byte dnodes, more with large dnodes, below). It is read together with the dnode, so it costs no extra
I/O, which makes it the natural home for per-object metadata. The ZPL stores
the inode there (`znode_phys_t`, nowadays as **system attributes**, a
self-describing format managed by `module/zfs/sa.c`, which can overflow into a
*spill block*). The DSL stores dataset and dir records there.

You read it with `dmu_bonus_hold` and modify it in a transaction that holds
`dmu_tx_hold_bonus`, after `dmu_buf_will_dirty`. Its length and type are
chosen at allocation time (`dmu_object_alloc(..., bonus_type, bonus_len, tx)`).
In this crate, `Tx::create_object_with(type, block_size, bonus_len)` sets them,
`Tx::write_bonus` writes and `Objset::read_bonus` reads.

### Large dnodes

*Example: [`dnodes`](../crates/zfs-dmu/examples/dnodes.rs).*

With the `large_dnode` feature, a dnode can be 1, 2, 4, 8 or 16 KiB. It takes
that many consecutive 512-byte *slots* in the meta-dnode, and everything past
the core and the first block pointer becomes bonus space:
`dnode_size - 64 - 128` bytes, so 1856 bytes for 2 KiB and 16192 for 16 KiB
(`zfs_dmu::max_bonus_len`). The ZPL uses this (`dnodesize=auto`) to keep
extended attributes inside the dnode instead of in a spill block.
`Tx::create_object_dnsize(type, block_size, bonus_len, dnode_size)`
allocates one.

The example stores 1 KiB of metadata for each of 2000 objects, once as the
first data block of objects with classic dnodes, once in the bonus buffer of
2 KiB dnodes. Reading it all back with a cold cache is about 6 times faster
with large dnodes. Each object's dnode has to be read anyway, and with a
large dnode the metadata comes with it, with no second block to find,
read and verify. The price is density: a 16 KiB dnode block holds 8 such
dnodes instead of 32. Dnode blocks are metadata, so they are also stored
twice.

Note that a dnode's bonus dbuf spans the whole bonus area, which can be
larger than the bonus length the object was created with. `read_bonus` and
`write_bonus` stick to the object's bonus length (`ObjectInfo::bonus_size`).

### System attributes (SA)

*Example: [`attributes`](../crates/zfs-dmu/examples/attributes.rs); tests
`system_attributes*`.*

A raw bonus buffer is a fixed struct: adding a field to the ZPL's old
`znode_phys_t` meant an on-disk format change. System attributes replace it
with a self-describing format (`module/zfs/sa.c`), and that is what every
modern ZPL file uses.

- **Registry.** An objset registers *named attributes* once, each with a
  length (or 0 for "variable") and a byteswap rule. The ZPL registers about
  thirty (`zfs_attr_table` in `zfs_sa.c`: `ZPL_MODE`, `ZPL_SIZE`,
  `ZPL_MTIME`, `ZPL_SYMLINK`, `ZPL_DXATTR`...). libzpool numbers them and
  stores name → (number, length, byteswap) in a *registry* ZAP.
- **Layouts.** Each object stores any subset of the attributes. The bonus
  buffer (bonus type `DMU_OT_SA`) starts with an 8-byte header holding a
  magic number, the header size and a *layout number*, followed by the
  lengths of the variable-size attributes, then the values, 8-byte aligned.
  A layout is the ordered list of attributes present; the *layouts* ZAP maps
  layout numbers to lists, and new combinations get new numbers on the fly.
- **Spill blocks.** When the attributes outgrow the bonus buffer, the last
  128 bytes of the bonus area become a block pointer to a *spill block*
  (up to 128 KiB, `DMU_OT_SA` too), which has its own header and layout. The
  ZPL keeps small xattrs as SA (`xattr=sa`), and large dnodes exist mostly
  to keep them out of spill blocks.
- **Master node.** The registry and layout ZAPs hang off an *SA master node*
  ZAP, which the ZPL links from its master node under `SA_ATTRS`. This crate
  links it from the root ZAP under the same key (`zfs_dmu::SA_MASTER_KEY`).

Updates go through an `sa_handle_t` (`sa_handle_get`, then `sa_update`,
`sa_remove`, `sa_bulk_update`), in a transaction that holds
`dmu_tx_hold_sa(tx, hdl, may_grow)`. That hold covers the bonus buffer, the
spill block if the attributes may grow, and the registry and layout ZAPs if
a new attribute or a new layout may have to be recorded. A fixed-size
attribute is rewritten in place; anything else makes libzpool repack the
whole bonus buffer (and spill block) under the new layout.

In this crate: `Objset::sa_setup(&[SaAttrDef])` registers the attributes and
returns `SaAttr` handles; `TxBuilder::hold_new_sa_object` and
`Tx::create_sa_object(type, block_size, &[(attr, value)])` create an object
with its first attributes (`dmu_tx_hold_sa_create`, `dmu_object_alloc` with a
`DMU_OT_SA` bonus, `sa_replace_all_by_template`); `TxBuilder::hold_sa`,
`Tx::sa_update` and `Tx::sa_remove` change them; `Objset::sa_lookup` and
`Objset::sa_attrs` read them.

libzpool's SA code has been written for the ZPL, and assumes it in a few
places, which the crate works around or guards against:

- A brand new object's bonus buffer is all zeroes, which libzpool reads as
  layout 1, "empty", and `ASSERT`s that this layout is known. It registers
  layouts 0 (legacy znode) and 1 (empty) only for ZPL objsets, in memory, and
  numbers new layouts by counting the known ones. So the crate creates the
  layouts ZAP itself, with empty layouts 0 and 1 in it, when it creates the
  master node: `sa_setup` loads them like any other, and real layouts start
  at 2. It creates the registry at the same time, with the attributes of that
  first `sa_setup` in it: the SA holds only cover linking a new registry
  into the master node when the layout table is missing too, so a registry
  created later would trip a `VERIFY` (the misuse fuzzer found this one),
  and `sa_setup` refuses an empty registry.
- The attribute table is per `objset_t` and built by the first `sa_setup`
  only; later calls get the same table whatever list they pass, until the
  objset is evicted. The crate therefore fixes the list registered on a
  dataset for the rest of the process, and checks it against the on-disk
  registry (whose lengths would silently win).
- Writing a fixed-size attribute with another length, removing an absent
  attribute, attributes past the 128 KiB spill block (libzpool returns
  `EFBIG` only after it has started repacking, and `VERIFY`s the spill
  resize) or a raw write over the SA header are all `ASSERT` or `VERIFY`
  failures. They are refused with `EINVAL` (`ENOENT` for the absent one),
  the registry, layouts and master node cannot be modified or freed
  directly, and an object's last attribute cannot be removed.
- `zdb -dddd` on an SA object of a non-ZPL objset crashes: zdb only calls
  `sa_setup` for ZPL objsets, then dumps every SA bonus buffer as a znode.

## 10. How the ZPL, zvols and Lustre use the DMU

Looking at real consumers is the best way to learn the idioms.

- **ZPL** (`module/zfs/zfs_*.c`, `module/os/*/zfs/zfs_vnops*.c`): one object
  per file or directory, metadata as system attributes in the bonus buffer,
  directories as ZAPs, a *master node* ZAP at object 1 that points at the root
  directory and other global objects, and the ZIL for synchronous semantics.
  `zfs_write` is a good read: it declares holds, assigns with the throttle,
  writes, updates the SA, logs to the ZIL, and commits.
- **ZVOL** (`module/zfs/zvol.c`): one data object (object 1) holding the whole
  block device, plus a ZAP for properties. Its intent log code
  (`zvol_log_write`, `zvol_replay_write`, `zvol_get_data`) is the smallest
  complete ZIL consumer, and the model for `Tx::write_logged` here.
- **Lustre's OSD-ZFS** (`lustre/osd-zfs` in the Lustre tree): a production
  object store that uses the DMU directly, the closest thing to what this
  repository does. Its idioms:
  - a *declare* phase per operation (`osd_declare_write`, ...) that only adds
    holds, then `dmu_tx_assign`, then the execution phase. That is the
    `TxBuilder` / `Tx` split here.
  - commit callbacks (`dmu_tx_callback_register`) to learn when a transaction
    is durable, and `txg_wait_callbacks` before teardown. `Objset`'s `Drop`
    does the same.
  - ZAPs everywhere, for its object index and directories.
  - object destruction in separate `netfree` transactions.

## 11. Running kernel code in userspace: libzpool

The DMU is kernel code, but OpenZFS also builds it as a userspace library,
**libzpool**. It is the same `module/zfs/*.c` compiled against a small
emulation of kernel services (`lib/libzpool/kernel.c`,
`include/sys/zfs_context.h`): threads are pthreads, `kmem_alloc` is
`umem`/malloc, taskqs are thread pools, and vdevs are files or block devices
opened with `open(2)`. That is how `ztest` (the ZFS stress test), `zdb` and
`zhack` work. They manipulate real pools with no kernel module.

This repository links libzpool, so a Rust process gets a complete ZFS stack:
SPA, ZIO, ARC, DMU, DSL and ZAP. There is no ZPL, so no POSIX layer. In
practice:

- `kernel_init(SPA_MODE_READ | SPA_MODE_WRITE)` boots the stack: the ARC,
  taskqs, the txg threads, and so on. It runs once per process; `zfs_dmu::init`
  does it, and every constructor calls `init` first. Before booting,
  `spa_config_path` is pointed at a path that cannot exist, so the process
  never reads or writes `/etc/zfs/zpool.cache`. Pools are created with
  `cachefile=none` and found again by scanning directories.
- Pools are created with `spa_create` from an nvlist describing the vdev tree.
  They are imported with `zpool_find_config` (label scanning, the same code as
  `zpool import -d`) followed by `spa_import`. libzpool's stock
  `pool_active` callback asks the kernel (`/dev/zfs`) whether a pool is in use
  and fails when no module is loaded, so this crate wraps it: with no module,
  nothing can be active.
- Pools are exported on drop (`spa_export`), which syncs everything and marks
  the labels exported. The pools are ordinary ZFS pools: `zdb -e -p <dir>`
  reads them, and the kernel can import them (`zpool import -d <dir>`) once no
  process has them open.

Limits:

- **No stable ABI.** libzpool's interface changes between OpenZFS releases. The
  bindings are generated at build time against the headers found through
  `pkg-config`, and the flake pins one version (2.4.5).
- **`abort()` on misuse.** libzpool keeps the kernel's `VERIFY`s, and the
  nixpkgs build is a debug build (`ZFS_DEBUG`), so its `ASSERT`s run too. A
  violated invariant aborts the whole process. The safe API validates
  arguments to avoid this.
- **Debug struct layouts.** Some internal structures (`dsl_dataset_t`, for
  one) have extra fields in a debug build, and the installed headers do not
  say which build you have. Reading their fields from another language gives
  garbage. Use the accessor functions (`dsl_get_*`, `spa_*`, `dmu_objset_*`).
- **Missing headers.** `sys/zfs_ioctl.h` is not installed, and the headers
  that include it (`sys/dmu_objset.h`, `sys/dmu_impl.h`, `sys/spa_impl.h`)
  cannot be used. The few things needed from them are declared by hand, for
  example the send stream record, which is passed through as opaque bytes.
- **One process per pool.** Nothing prevents two processes, or a process and
  the kernel module, from importing the same pool at once, and doing so
  corrupts it. Multi-modifier protection (MMP) exists for shared storage but is
  off by default.
- **One libzpool per process.** It holds global state, and pool names share one
  namespace per process.
- **No root needed.** File vdevs only need normal file permissions. The test
  suite runs inside the Nix build sandbox as an unprivileged user.

## 12. The DMU API, and its Rust mapping

| C (libzpool) | Rust (`zfs-dmu`) | Notes |
|---|---|---|
| `kernel_init` | `zfs_dmu::init()` | Once per process, implicit |
| `spa_create` | `Pool::create`, `Pool::create_with_layout` | vdev nvlist built for you; `cachefile=none` |
| `zpool_find_config` + `spa_import` | `Pool::import(name, &[dir])` | Scans directories for labels; refuses destroyed pools |
| `spa_export` / `spa_destroy` | `Pool::export` / `Pool::destroy`; export on `Drop` | |
| `txg_wait_synced(spa_get_dsl(spa), 0)` | `Pool::sync`, `Objset::sync` | |
| `dmu_objset_create(DMU_OST_OTHER)` | `Pool::create_objset` | Also claims object 1 as the root ZAP |
| `dmu_objset_own` / `dmu_objset_disown` | `Pool::open_objset(_readonly)` / `Drop for Objset` | Drop waits for commit callbacks first |
| `dmu_objset_snapshot_one` | `Pool::snapshot` | Open with `open_objset_readonly("ds@snap")` |
| `dsl_destroy_head` / `dsl_destroy_snapshot` | `Pool::destroy_objset` / `destroy_snapshot` | |
| `dmu_tx_create` + `dmu_tx_hold_*` | `Objset::tx()` → `TxBuilder::hold_*` | Holds are recorded for checking |
| `dmu_tx_abort` | `Drop for TxBuilder` | Always safe before assign |
| `dmu_tx_assign(WAIT / NOWAIT)` | `TxBuilder::assign` / `try_assign` | Returns a `Tx` |
| `dmu_object_alloc` | `Tx::create_object(_with)` | Needs `hold_new_object` |
| `dmu_object_alloc_dnsize` | `Tx::create_object_dnsize` | Large dnodes, bonus up to `max_bonus_len(size)` |
| `dsl_props_set` / `dsl_prop_get_integer` | `Pool::set_property` / `Pool::property` | Allowlist in `SETTABLE_PROPERTIES`, values validated |
| `dmu_send` | `Pool::send(snap, from, &mut impl Write)` | Like `zfs send -Lec`, full or incremental |
| `dmu_recv_begin` / `dmu_recv_stream` / `dmu_recv_end` | `Pool::receive(snap, path)` | Like `zfs receive` (no `-F`) |
| `spa_get_stats` (vdev tree + `vdev_stat_t`) | `Pool::vdev_tree` → `VdevStatus` | State, read/write/checksum errors, self-healed bytes |
| `spa_scan(POOL_SCAN_SCRUB)` / `spa_scan_get_stats` | `Pool::scrub`, `scan_status`, `wait_scan` | `wait_scan` forces txg syncs |
| `spa_vdev_attach` / `spa_vdev_detach` / `spa_vdev_add` | `Pool::attach`, `Pool::replace`, `Pool::detach`, `Pool::add_vdevs` | Leaves addressed by path; resilver via `wait_scan` |
| `vdev_offline` / `vdev_online` | `Pool::offline`, `Pool::online` | DTLs make the resilver incremental |
| `spa_vdev_attach` on a raidz vdev, `spa_raidz_expand_get_stats` | `Pool::expand_raidz`, `Pool::raidz_expansion`, `Pool::wait_raidz_expansion` | Stats read from the `spa_get_stats` config |
| `spa_vdev_add` with `alloc_bias` / `is_log` | `Pool::add_class_vdevs(vdevs, layout, VdevClass)` | special, dedup or log; a log is a disk or a mirror |
| `metaslab_class_get_alloc(spa_{normal,special,dedup,log}_class)` | `Pool::class_allocated` | |
| `spa_vdev_remove`, `spa_vdev_remove_cancel`, `ZPOOL_CONFIG_REMOVAL_STATS` | `Pool::remove_vdev`, `Pool::cancel_removal`, `Pool::removal_status`, `Pool::wait_removal` | Removes the top-level vdev holding the given leaf |
| `spa_vdev_trim`, `spa_vdev_initialize` | `Pool::trim(LeafCommand, rate)`, `Pool::initialize(LeafCommand)`, `Pool::wait_trim`, `Pool::wait_initialize` | Every file/disk leaf; progress in `VdevStatus::trim` / `initialize` |
| `spa_vdev_attach(replacing, rebuild)` with a `dspare` leaf, `vdev_rebuild_stat_t` | `Pool::replace_with_distributed_spare`, `Pool::rebuild_status`, `Pool::wait_rebuild` | Sequential rebuild, then an automatic scrub |
| `spa_vdev_split_mirror` | `Pool::split(new_name)` | Last disk of each mirror; new pool returned imported |
| `spa_checkpoint` / `spa_checkpoint_discard` / `spa_checkpoint_get_stats` | `Pool::checkpoint`, `Pool::discard_checkpoint`, `Pool::checkpoint_status` | Discard is asynchronous: `Pool::wait_checkpoint_discarded` |
| `spa_import` with `ZFS_IMPORT_CHECKPOINT` | `Pool::import_rewind_to_checkpoint` | Consumes the checkpoint |
| `metaslab_class_get_alloc`, `ddt_get_pool_dedup_ratio` | `Pool::allocated_bytes`, `Pool::dedup_ratio_percent` | Pool-wide, as of the last synced txg |
| `zap_create` | `Tx::create_zap` | Needs `hold_new_zap` |
| `dmu_write` | `Tx::write` | Checked against write holds |
| `dmu_free_range` / `dmu_object_free` | `Tx::free_range` / `Tx::free_object` | Checked against free holds |
| `dmu_free_long_range` / `dmu_free_long_object` | `Objset::free_long_range` / `Objset::destroy_object` | Own transactions, chunked, not atomic |
| `dmu_bonus_hold` + `dmu_buf_will_dirty` | `Tx::write_bonus`, `Objset::read_bonus` | |
| `sa_setup` | `Objset::sa_setup(&[SaAttrDef])` → `Vec<SaAttr>` | Creates the master node; list fixed per process |
| `dmu_tx_hold_sa_create` + `dmu_object_alloc(DMU_OT_SA)` + `sa_replace_all_by_template` | `TxBuilder::hold_new_sa_object`, `Tx::create_sa_object` | At least one attribute |
| `dmu_tx_hold_sa` + `sa_update` / `sa_remove` | `TxBuilder::hold_sa`, `Tx::sa_update` / `sa_remove` | Lengths and totals checked first |
| `sa_lookup` / `sa_size` | `Objset::sa_lookup`, `Objset::sa_attrs` | |
| `zap_add` / `zap_update` / `zap_remove` | `Tx::zap_add_u64`, `zap_update_*`, `zap_remove` | Checked against ZAP holds |
| `zap_lookup` / `zap_length` / `zap_count` / `zap_cursor_*` | `Objset::zap_lookup_*`, `zap_value_info`, `zap_count`, `zap_entries` | |
| `dmu_tx_callback_register` | `Tx::on_commit` | Runs on a sync thread |
| `zfs_dirty_data_max`, `zfs_delay_*`, `zfs_txg_timeout` | `zfs_dmu::tunables` | Process-wide, like module parameters |
| `dmu_tx_commit` | `Tx::commit`, `Tx::commit_sync`, `Drop for Tx` | An assigned tx always commits |
| `zil_open` + `zil_replay` / `zil_close` | `Pool::open_objset` / `Drop for Objset` | Replays `TX_WRITE` records; `Objset::replayed_records` |
| `zil_itx_create` + `zil_itx_assign` | `Tx::write_logged` | `WR_COPIED`, `WR_NEED_COPY`, or `WR_INDIRECT` for whole large blocks |
| `spa_freeze` | `Pool::freeze` | Crash tests: only the intent log reaches the disk from here |
| `zil_commit` | `Objset::commit_log` | Durable without waiting for the txg |
| `dmu_read` | `Objset::read`, `read_vec` | Holes read as zeroes |
| `dmu_buf_hold` / `dmu_buf_rele` | `Objset::with_block(obj, off, f)` | Borrow a block, zero copy |
| `dmu_buf_hold` + `dmu_buf_will_dirty` | `Tx::modify_block(obj, off, f)` | Modify in place; hold must cover the block |
| `dmu_object_info` | `Objset::object_info` → `ObjectInfo` | |
| `dmu_object_next` | `Objset::objects()`, `objects_changed_since(txg)` | On-disk state: sync first |
| `dmu_offset_next` | `Objset::next_data`, `next_hole` | `SEEK_DATA` / `SEEK_HOLE`; no dirty data |
| `traverse_dataset` | `Objset::traverse(since_txg, f)` → `BlockPointer`, `Visit` | Reports holes and level -3 dnode visits |
| `dsl_dataset_clone` / `dsl_dataset_promote` | `Pool::clone_snapshot` / `Pool::promote` | |
| `dmu_object_set_blocksize` | `Tx::set_block_size(obj, size, indirect_shift)` | Write hold at offset 0; `ENOTSUP` past one block |
| `dmu_object_set_checksum` / `dmu_object_set_compress` | `Tx::set_checksum`, `Tx::set_compression` | Pre-feature-flag algorithms only |
| `dmu_tx_hold_clone_by_dnode`, `dmu_read_l0_bps` + `dmu_brt_clone` | `TxBuilder::hold_clone`, `Tx::clone_range` | Same block size, aligned, source synced (`EAGAIN`) |
| `brt_get_used` / `brt_get_saved` / `brt_get_ratio` | `Pool::clone_stats` | `zpool get bcloneused,bclonesaved,bcloneratio` |
| `dsl_dataset_rollback` | `Pool::rollback` | Latest snapshot only; dataset must be closed |
| `dsl_dir_rename` / `dsl_dataset_rename_snapshot` | `Pool::rename` / `Pool::rename_snapshot` | Refused while open |
| `dmu_objset_create` with `dsl_crypto_params_t` | `Pool::create_encrypted_objset` | Raw 32-byte wrapping key |
| `spa_keystore_load_wkey` / `spa_keystore_unload_wkey` | `Pool::load_key` / `Pool::unload_key` | `EACCES` on a wrong key, `EBUSY` while open |
| `DMU_OT_IS_ENCRYPTED` | `ObjectType::is_encrypted`, `Objset::is_encrypted` | Other types are refused in encrypted objsets |
| `dmu_objset_find` | `Pool::datasets`, `Pool::snapshots` → `Snapshot` | Snapshots oldest first |
| `dsl_get_*` under `dsl_pool_config_enter` | `Objset::dataset_info()` → `DatasetInfo` | referenced, used, unique, compressratio, origin... |

Lifetimes encode the ownership rules: a `Tx` cannot outlive its `Objset`, and
an `Objset` cannot outlive its `Pool`, so a pool cannot be exported while an
objset is open. `Pool` and `Objset` are `Send + Sync` because the DMU is
designed for concurrent use. `Tx` is `Send` but not `Sync`.

Everything else in libzpool is reachable through `zfs_dmu::sys` (the raw
bindings).

## 13. Pitfalls

- **Declare everything.** Every byte you write and every ZAP you touch needs a
  hold. The Rust API returns `EINVAL` when a hold is missing. In C you corrupt
  the space accounting or hit a `VERIFY`.
- **Assigned means committed.** There is no rollback after `dmu_tx_assign`.
  Validate everything (the existence of a key, sizes) *before* assigning, or
  make the operation idempotent.
- **Commit ≠ durable.** Use `commit_sync`, `wait_synced` or `on_commit` when it
  matters, or log the write and `commit_log` it. A crash loses the open and
  quiescing txgs, except what the intent log replays.
- **Block size matters.** Random small writes into 128 KiB blocks turn into
  read-modify-write of whole blocks. Pick the block size per object.
- **Big frees take several transactions.** A free hold reserves memory for
  the level-1 blocks of its range, so a huge or very sparse object may not
  be freeable in one transaction. `dmu_free_long_range` and
  `dmu_free_long_object` (`Objset::free_long_range`, `Objset::destroy_object`)
  do the work in chunks, each in its own `netfree` transaction, the way the
  ZPL deletes large files. They are not atomic.
- **Object numbers are reused.** After `free_object`, a later allocation can
  return the same number. Keep references in ZAPs consistent within the same
  transaction, as the `kv` and `tree` examples do.
- **`OTHER` objsets are leaves.** Only ZPL filesystems can have child
  datasets: `create_objset("a/b")` under an `OTHER` objset fails with
  `ZFS_ERR_WRONG_PARENT`. Snapshots and clones work.
- **Type-check before you hold.** `dmu_tx_hold_zap` on an object that is not
  a ZAP is a `VERIFY` failure in libzpool, and so is a write to an object
  freed earlier in the same transaction. The Rust API checks both: holds
  look the object up first, and `Tx` remembers what it freed.
- **A ZAP is only a ZAP through the ZAP code.** `dmu_write` or
  `dmu_free_range` on a ZAP object does not crash anything. It silently
  corrupts the ZAP, and every later `zap_*` call on it fails with `EIO`. An
  object allocated with a ZAP type by `dmu_object_alloc` (rather than
  `zap_create`) is just as broken. The Rust API refuses raw writes, partial
  frees and borrowed blocks on ZAP objects, and plain allocations with a ZAP
  type.
- **libzpool asserts are live.** The nixpkgs build has `ZFS_DEBUG`, so every
  `ASSERT` runs, and some internal struct layouts differ from a non-debug
  build. Never read fields of `dsl_dataset_t`, `dsl_pool_t` and friends:
  use accessor functions (`dsl_get_*`, `spa_*`). The bindings keep those
  types opaque for that reason.
- **Encrypted objsets store some types in plaintext.** See
  [native encryption](#native-encryption): only types with
  `DMU_OT_IS_ENCRYPTED` are encrypted, the rest is authenticated only. The
  Rust API refuses those types in encrypted objsets.
- **A new ZAP needs a ZAP hold.** `zap_create` dirties the new object's first
  block, which `dmu_tx_hold_bonus(DMU_NEW_OBJECT)` does not cover: libzpool
  aborts with "dirtying dbuf ... but not tx_held". Hold it with
  `dmu_tx_hold_zap(tx, DMU_NEW_OBJECT, B_TRUE, NULL)` (`hold_new_zap`). The
  Rust API keeps object and ZAP reservations apart.
- **The empty ZAP key is not a key.** A micro ZAP marks its free chunks with
  an empty name, so `zap_add(..., "")` trips an `ASSERT` in `mzap_addent`.
  The Rust API refuses empty keys.
- **Do not free past the end.** `dmu_free_range` over a range that ends
  beyond the object's last block zeroes a "partial tail block" the block
  tree cannot address (an `ASSERT` in `dbuf_dirty`). The ZPL clamps every
  free to the file size first, and so does `Tx::free_range`.
- **An oversized transaction waits forever.** `dmu_tx_hold_free` charges
  memory for every level-1 block in the range, holes or not, so a hold over
  a terabyte reserves tens of GiB. `dmu_tx_assign(DMU_TX_WAIT)` then retries
  forever, because the reservation can never be granted. The Rust API clamps
  free holds to the object's size, and `TxBuilder::assign` gives up with
  `ERESTART` after `MAX_ASSIGN_WAITS` waits instead of hanging.
- **`objects()` reads synced state.** Objects allocated in a txg that has not
  synced may be missing from the iteration.

## 14. Further reading

- *ZFS On-Disk Specification* (Sun Microsystems, 2006). It predates many
  features but still describes dnodes, block pointers, the MOS and the ZAP
  accurately.
- `include/sys/dmu.h`: the DMU's public interface, with the best comments in
  the tree, especially the one above `dmu_tx_assign`.
- `module/zfs/dmu_tx.c`, `module/zfs/txg.c`, `module/zfs/dsl_pool.c` (the
  write throttle) and `module/zfs/spa.c` (`spa_sync`).
- `cmd/ztest.c`: the canonical libzpool program, which exercises every DMU
  interface.
- Matt Ahrens, *"ZFS write throttle"* blog posts and the comments in
  `dsl_pool.c`.
- Lustre `lustre/osd-zfs/`: a production DMU consumer outside ZFS itself.
