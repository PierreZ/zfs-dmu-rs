# CLAUDE.md

Experiments driving the ZFS DMU from Rust through OpenZFS's userspace
`libzpool`. Not published to crates.io (all crates are `publish = false`).

## Build and test

Only the Nix flake is supported: it pins OpenZFS (currently 2.4.5), Rust and
libclang. Never install ZFS through apt or brew for this repo.

- `nix develop -c cargo test`: the integration tests create real pools on
  sparse files in temp dirs (no root, no kernel module).
- `nix develop -c cargo clippy --workspace --all-targets -- -D warnings`
- `nix develop -c cargo fmt --all`
- `nix flake check -L`: everything CI runs (build, tests in the sandbox,
  clippy, fmt, rustdoc with `-D warnings`, and every example).
- `nix run .#<example>`: one app per example.

After adding a file, `git add` it before any `nix` command: flakes only see
tracked files.

## Layout

- `crates/zfs-dmu-sys`: bindgen at build time (`build.rs`, `wrapper.h`).
  Paths come from `pkg-config libzfs`. Links `zpool` and `nvpair`, never
  `zfs` (libzfs duplicates libzutil). Extend the allowlist in `build.rs` to
  expose more symbols. Do not include `sys/dmu_objset.h`, `sys/dmu_impl.h` or
  `sys/spa_impl.h`: they need `sys/zfs_ioctl.h`, which is not installed.
  Symbols from such headers are declared by hand in `src/lib.rs`
  (`spa_config_path`).
- `crates/zfs-dmu`: the safe API (`pool.rs`, `objset.rs`, `tx.rs`, `zap.rs`,
  `blocks.rs`, `bclone.rs`, `crypto.rs`, `sa.rs`, `datasets.rs`, `props.rs`, `health.rs`, `vdevs.rs`, `raidz.rs`, `trim.rs`, `removal.rs`, `checkpoint.rs`, `tunables.rs`, `send.rs`, `zil.rs`, `ranges.rs`, `types.rs`),
  with tests in `tests/dmu.rs` and examples in `examples/`.
- `crates/zfs-log-store`: an append-only chunk store on the public API of
  `zfs-dmu` only (`forbid(unsafe_code)`). Design in
  `docs/log-store.md`. Two rules recovery depends on: chunks are synced
  before their first append, and every append goes through `write_logged`.
  `ReplicatedLog` (`replica.rs`) relies on copies being prefixes of each
  other: only add to them with `append_raw`, at their exact end. Every change of
  a store goes through `ReplicatedLog::change`, which checks the epoch. Reproduce a
  failure of `random_failures` with `ZFS_LOG_STORE_SEED=<seed>`.
- `docs/dmu.md`: the DMU explanation. Keep its mapping table (section 12) and
  example links in sync with the API.

## Invariants of the safe API

- `runtime::init()` boots libzpool once per process and never shuts it down.
  It points `spa_config_path` at an impossible path, and pools use
  `cachefile=none`. Never touch `/etc/zfs/zpool.cache`.
- Transactions use typestate: `TxBuilder` (holds only, `Drop` = `dmu_tx_abort`)
  then `Tx` (assigned, `Drop` = `dmu_tx_commit`). Every `Tx` mutation must be
  checked against the recorded holds and return `EINVAL` when one is missing:
  an undeclared modification trips `VERIFY` in libzpool and aborts the process.
- Anything that could hit a libzpool `VERIFY`/`ASSERT` must be validated on
  the Rust side first (sizes, block sizes, bonus length, names, object types).
- libzpool is a `ZFS_DEBUG` build: `ASSERT`s are live and some struct layouts
  depend on that flag. Never read internal struct fields from Rust; call
  accessors (`dsl_get_*`, `spa_*`) and keep DSL types opaque in `build.rs`.
- `Pool::create` enables every feature from `spa_feature_table`, like
  `zpool create`. Tests rely on lz4 and embedded_data.
- Lifetimes: `Tx` < `Objset` < `Pool`. `Objset::drop` runs `txg_wait_callbacks`
  before disowning, because commit callbacks own boxed Rust closures.
- Every writable `Objset` opens its intent log and replays it in `own()`
  (`zil.rs`); `Drop` closes it after `txg_wait_callbacks`, before disowning.
- Borrowed dbuf bytes (`with_block`) are protected by `Objset::buf_lock`, and
  blocks that the intent log is writing out (`dmu_sync`, for `WR_INDIRECT`) by
  `ranges.rs`: any new call that modifies or frees object data in place must
  hold `Objset::lock_data`, which takes both.
- `Pool::import` uses our own `pool_config_ops` (see `pool.rs`): libzpool's
  `pool_active` fails without `/dev/zfs`.
- In an encrypted objset, only object types with `DMU_OT_IS_ENCRYPTED` are
  allowed (`Tx::check_encrypted_type`): libzpool silently stores the others
  in plaintext.
- System attributes (`sa.rs`): every SA call needs `Objset::sa_setup` first
  (libzpool dereferences `os_sa`), SA objects are only created through
  `Tx::create_sa_object` (a zeroed SA header must never reach
  `sa_handle_get` without the placeholder layouts 0 and 1 that
  `Tx::sa_create_master` writes), and the SA master, registry and layout
  ZAPs, and `SA_ATTRS` in the root ZAP, are never writable through the API.
- `random_api_misuse_never_aborts` fuzzes the safe API with invalid holds
  and arguments. A libzpool abort or hang it finds is a bug in the Rust
  checks: reproduce with `ZFS_DMU_TEST_SEED=<seed> FUZZ_LOG=1`, then fix it
  on the Rust side.
- Block cloning (`bclone.rs`): `Tx::clone_range` refuses a source object
  that another live transaction may write or free (`Objset::writers`,
  registered by `hold_write`/`hold_free`/`hold_clone` and the long frees).
  Any new call that frees or overwrites object data must register there.
- Nothing may read block pointers of a live objset while a transaction group
  syncs (`StillPool` in `objset.rs`, used by `traverse`): reading a block that
  is still being written makes `arc_write_done` abort.
- Tests share one libzpool per process and run in parallel: every test needs
  a unique pool name (`fresh_pool` in `tests/dmu.rs`).

## Adding an example

Make it self-contained (a fresh pool in a `tempfile` dir, destroyed at the
end, no required arguments), then add it to three places: the `names` list in
`apps` and the loop in `checks.examples` in `flake.nix`, and the table in
`README.md`. Link it from the relevant section of `docs/dmu.md`.

## Updating OpenZFS

`nix flake update`, then `nix flake check -L`. libzpool has no stable ABI, so
expect signature changes in the generated bindings: fix the safe layer and
check `docs/dmu.md` for anything that changed (constants, defaults).
