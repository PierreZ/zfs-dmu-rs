# zfs-dmu-rs

![CI](https://github.com/PierreZ/zfs-dmu-rs/actions/workflows/build.yml/badge.svg)

Experiments with the **ZFS DMU** (Data Management Unit), the transactional
object store at the heart of ZFS, driven from Rust.

The crates link OpenZFS's `libzpool`, which is the real ZFS kernel code (SPA,
ZIO, ARC, DMU, DSL, ZAP) built as a userspace library, the one `ztest` and
`zdb` run on. A normal process can create pools on plain files, then
allocate objects, write them in transactions, build ZAPs, take snapshots and
export the pool. No kernel module and no root are needed, and the pools are
ordinary ZFS pools that `zdb` (and `zpool import -d`) can read.

**New to the DMU? Read [docs/dmu.md](docs/dmu.md)**. It covers the stack; vdevs
(mirrors, RAID-Z, dRAID, allocation classes, checkpoints); block pointers and
self-healing; dnodes and per-object layout; object sets, properties and
encryption; dbufs; transactions, txgs and the intent log; copy-on-write,
snapshots, clones, block cloning and send streams; the ZAP; system
attributes; libzpool; and how each maps to this API.

This is an experimentation playground, not a published crate.

## Quick start

Only the Nix flake is supported. It pins OpenZFS 2.4.5, Rust and libclang.

```sh
nix run github:PierreZ/zfs-dmu-rs#hello   # or, in a checkout: nix run .#hello
nix develop                               # shell with cargo, clippy, zdb, ...
cargo test
cargo run --example tree
nix flake check -L                        # build, tests, clippy, fmt, docs, all examples
```

## Examples

Each one is a self-contained experiment on a fresh file-backed pool. Run it
with `nix run .#<name>`, or `cargo run --example <name>` in `nix develop`.

| Example | What it shows |
|---|---|
| [`hello`](crates/zfs-dmu/examples/hello.rs) | Pool, objset, one object: write, sync, read back |
| [`objects`](crates/zfs-dmu/examples/objects.rs) | Block sizes, the indirect block tree growing, holes, frees, compression |
| [`snapshots`](crates/zfs-dmu/examples/snapshots.rs) | Copy-on-write: O(1) snapshots that keep old data readable |
| [`txg`](crates/zfs-dmu/examples/txg.rs) | Transaction groups, commit callbacks, and a crash test (only synced txgs survive) |
| [`tree`](crates/zfs-dmu/examples/tree.rs) | A tiny filesystem: directories as ZAPs, files as objects, sizes in bonus buffers |
| [`kv`](crates/zfs-dmu/examples/kv.rs) | A persistent key-value CLI: `nix run .#kv -- /tmp/kv put k v`, then `get`, `list`, `del`, `stat` |
| [`inspect`](crates/zfs-dmu/examples/inspect.rs) | Walk every object and print its dnode, like `zdb -dd` (also on the kv pool: `inspect /tmp/kv kv kv`) |
| [`concurrency`](crates/zfs-dmu/examples/concurrency.rs) | Many threads committing at once, batched into shared txgs |
| [`blocks`](crates/zfs-dmu/examples/blocks.rs) | Walk the block tree: DVAs, sizes, compression, checksums, birth txgs, embedded blocks, COW up to the root |
| [`changes`](crates/zfs-dmu/examples/changes.rs) | What changed since a txg, like `zfs send -i`: birth-txg pruning, changed objects, SEEK_DATA/SEEK_HOLE |
| [`clones`](crates/zfs-dmu/examples/clones.rs) | Writable clones of a snapshot sharing blocks, space accounting, and `promote` |
| [`rollback`](crates/zfs-dmu/examples/rollback.rs) | Listing snapshots, rolling a dataset back (and further back), renaming datasets and snapshots |
| [`properties`](crates/zfs-dmu/examples/properties.rs) | `zfs set` from the DMU's side: compression algorithms compared, checksums, `copies`, dedup |
| [`encryption`](crates/zfs-dmu/examples/encryption.rs) | Native encryption: what the disk sees, which object types are (not) encrypted, loading and unloading keys |
| [`attributes`](crates/zfs-dmu/examples/attributes.rs) | System attributes, the ZPL's inode format: registry, layouts, spill blocks |
| [`dnodes`](crates/zfs-dmu/examples/dnodes.rs) | Large dnodes: per-object metadata in the bonus buffer instead of a data block, and what it buys |
| [`selfheal`](crates/zfs-dmu/examples/selfheal.rs) | Corrupt vdev files behind ZFS's back: mirror reads self-heal, a scrub repairs the rest, `copies=1` versus `copies=2` |
| [`resilver`](crates/zfs-dmu/examples/resilver.rs) | Attach, offline/online, replace, detach, add and split disks on a live pool; incremental resilvers from dirty time logs |
| [`replicate`](crates/zfs-dmu/examples/replicate.rs) | `zfs send \| zfs receive` between two pools: full and incremental streams, decoded record by record |
| [`dbufs`](crates/zfs-dmu/examples/dbufs.rs) | Borrowing and modifying dbufs in place (`dmu_buf_hold`, `dmu_buf_will_dirty`), and what "dirty" means |
| [`zil`](crates/zfs-dmu/examples/zil.rs) | The intent log: `fsync`-style durability in a fraction of a txg sync, then a crash and its replay |
| [`throttle`](crates/zfs-dmu/examples/throttle.rs) | The write throttle: `dmu_tx_assign` waits and txg sizes under three `zfs_dirty_data_max` settings |
| [`checkpoint`](crates/zfs-dmu/examples/checkpoint.rs) | Pool checkpoints: space held after frees, refused vdev changes, `import --rewind-to-checkpoint`, discard |
| [`reflink`](crates/zfs-dmu/examples/reflink.rs) | Block cloning (`cp --reflink`) through the BRT: free copies, partial restores from a snapshot, the rules |
| [`layout`](crates/zfs-dmu/examples/layout.rs) | Per-object block size, indirect block size, checksum and compression, and what each choice costs |
| [`raidz`](crates/zfs-dmu/examples/raidz.rs) | RAID-Z: parity cost per block size, two lost disks, expansion with a fifth disk |
| [`draid`](crates/zfs-dmu/examples/draid.rs) | dRAID: distributed spares and sequential rebuilds, compared with a RAID-Z resilver |
| [`trim`](crates/zfs-dmu/examples/trim.rs) | TRIM punching holes in a sparse-file vdev, initialization filling it |
| [`removal`](crates/zfs-dmu/examples/removal.rs) | Removing a disk: data copied off, old block pointers read through an indirect mapping |
| [`classes`](crates/zfs-dmu/examples/classes.rs) | Allocation classes: metadata and small blocks on a special vdev, synchronous writes on a log vdev, `sync=disabled` |
| [`logstore`](crates/zfs-log-store/examples/logstore.rs) | An append-only log store: rolling and trimming chunks, durable append latency, crash recovery, a log replicated on three pools ([design](docs/log-store.md)) |
| [`bench`](crates/zfs-dmu/examples/bench.rs) | Rough throughput: sequential and random writes, ARC and cold reads, empty transactions (`nix run .#bench -- 1024`) |

## The API in one screen

```rust
use zfs_dmu::{ObjectType, Pool, ROOT_ZAP};

let vdev = Pool::create_file_vdev("/tmp/demo.img", 256 << 20)?;
let pool = Pool::create("demo", &[vdev])?;   // exported on drop
pool.create_objset("store")?;                 // a DMU_OST_OTHER objset, with a root ZAP at object 1
let os = pool.open_objset("store")?;

// 1. declare what the transaction will touch
let mut tx = os.tx();
tx.hold_new_object()
    .hold_new_object_write(0, 5)
    .hold_zap(ROOT_ZAP, true, Some("greeting"));
// 2. assign it to the open transaction group (the only step that can fail)
let mut tx = tx.assign()?;
// 3. modify, then commit (and here wait for the txg to reach the disk)
let obj = tx.create_object(ObjectType::UINT8_DATA)?;
tx.write(obj, 0, b"hello")?;          // checked against the declared holds
tx.zap_add_u64(ROOT_ZAP, "greeting", obj)?;
tx.commit_sync();

let obj = os.zap_lookup_u64(ROOT_ZAP, "greeting")?;
assert_eq!(os.read_vec(obj, 0, 5)?, b"hello");
```

Also available: bonus buffers and large dnodes, frees and holes,
`object_info`, object and ZAP iteration, zero-copy block access, commit
callbacks, snapshots, clones and promote, block tree traversal (block
pointers, DVAs, birth txgs), incremental change detection, `zfs send` /
`zfs receive` streams, the intent log (logged writes, commit, replay), dataset properties (compression, checksum, copies,
dedup), scrubs and vdev error counters, import and export, mirrors, and the
raw bindings as `zfs_dmu::sys` for everything else.

## Layout

- [`crates/zfs-dmu-sys`](crates/zfs-dmu-sys): raw bindings, generated by
  bindgen at build time from the libzpool headers found through `pkg-config`.
  Links `libzpool` and `libnvpair`.
- [`crates/zfs-dmu`](crates/zfs-dmu): the safe API, tests and examples.
- [`crates/zfs-log-store`](crates/zfs-log-store): an append-only chunk store
  built on the safe API.
- [`docs/dmu.md`](docs/dmu.md): the DMU explained.
- [`docs/log-store.md`](docs/log-store.md): the design of the log store.
- [`flake.nix`](flake.nix): dev shell, package, apps (one per example), checks.

## Caveats

- libzpool `abort()`s on internal inconsistencies. The safe API checks its
  inputs (for example, every write must be covered by a declared hold) so this
  should not be reachable from safe code.
- Never open a pool here while the ZFS kernel module, or another process, has
  it imported.
- libzpool has no stable ABI. The bindings follow whatever OpenZFS the flake
  pins.

## License

Apache-2.0. OpenZFS is CDDL: it is linked dynamically, and no OpenZFS source
is vendored (bindings are generated at build time).
