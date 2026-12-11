# Build Cache

Dev containers compile through kache, a cache for
rustc and C compiler outputs, shared by every checkout in the container. A new worktree should
build from the cache in seconds. That only works if a compile's cache key and output do not
depend on which checkout it ran in. This page lists the rules that keep that true, how the cache
keys work, and how to find what broke it when a new worktree compiles instead of hitting.

Measured with `cargo test --workspace --no-run` in a second fresh worktree, after a first one
built the same code:

| State | Time | Compiled |
|---|---|---|
| Before these rules | 21 min | 1,058 units |
| + fixed build date (`SOURCE_DATE_EPOCH`) | 8.5 min | 160 |
| + OpenSSL removed | 200 s | 33 (every test executable) |
| + jemalloc paths fixed, jemalloc only in `irys` | 20 s | 3 |

## Rules

| Don't | Do | Why |
|---|---|---|
| `env!("CARGO_MANIFEST_DIR")`, `concat!(env!("CARGO_MANIFEST_DIR"), …)` in compiled code | `std::env::var_os("CARGO_MANIFEST_DIR")` at run time (cargo test, nextest and `cargo xtask` set it), `irys_testing_utils::workspace_root()`, or a relative `include_str!("../…")` | The absolute path ends up in the output, so kache keeps it local to that checkout |
| Build scripts that record the current time | Use `SOURCE_DATE_EPOCH` (set to 0 in `.cargo/config.toml`) | A new value on every run changes the key of the crate and of everything that depends on it. reth-node-core's version stamp did this to the whole reth graph |
| C or C++ dependencies built in `OUT_DIR` with their own configure/make | A prefix map for their build directory, or no such dependency | Their debug info records the per-checkout `OUT_DIR`. See jemalloc below |
| A feature of a shared crate, turned on for the `irys` binary only (allocator, …) | A direct dependency of `irys-node` | A workspace build turns a feature on for every crate that shares the dependency, so every test binary gets it |
| A new `tests/foo.rs` | A module in `tests/integration/`. Exception: a test that sets process-global state (a global meter provider, …) keeps its own file | Each `tests/*.rs` file is its own executable, linking the whole crate graph again. One binary runs all its tests in one process under `cargo test` |
| A `[[bin]]` or `[lib]` with no tests left at the default | `test = false` | Otherwise `cargo test` builds and links an executable for it that runs nothing |
| `SOURCE_DATE_EPOCH`, `EXTRA_CFLAGS`, `RUSTFLAGS` in your shell | Leave them unset | A shell value replaces `.cargo/config.toml`'s, and changes keys for everything that reads it |

## How kache keys work

These are the parts that matter here (kache 2.4). The scripts in `scripts/build-cache/` parse
kache's trace lines and its `stats` JSON: check them after a kache upgrade.

- **A rustc unit's key** covers its source contents, flags, dependency keys and the environment
  variables it reads. Times do not count, so touching a file does not change its key.
- **An executable's key** also covers a hash of the bytes of every native static library it
  links (`native_archive:` lines in the key trace). If a library differs between checkouts, every
  executable linking it misses, even though nothing about the Rust code changed. Vendored
  OpenSSL and jemalloc both embedded their build directory this way.
- **Checkout paths.** An output that contains the checkout's absolute path outside `target/` is
  stored under a key bound to that checkout, so no other worktree can use it. So is a unit whose
  rustc reads `CARGO_MANIFEST_DIR` at compile time. Paths inside `target/` are ignored in that
  check, but they still change a native library's bytes.
- **Results** in `kache stats`: `local_hit` (restored), `miss` (compiled, new output), `dup`
  (compiled, then found byte-identical output already stored under another key). Many `dup`s in a
  new worktree mean a key input differs while the output doesn't: a path, an environment value,
  or a linked library's hash.

## Diagnosing

Tools are in `scripts/build-cache/`.

1. **Reproduce.** `scripts/build-cache/cross-worktree-check.sh` makes two scratch worktrees at
   HEAD with your uncommitted changes, builds the tests in one and then the other, and lists what
   the second compiled, by compile time. Each worktree needs about 20G and is removed afterwards;
   run with `KEEP=1` to keep both for step 3.
   Expect only three build-script runs of under a second each: `eyre`, `workspace-hack` and
   `irys-c`.
2. **Separate the cases.** A unit compiled in the second worktree is either a cascade (one of its
   dependencies got a new key) or a root cause. Look at the lowest crates in the list first: if
   `reth_node_core` compiled, everything above it did too.
3. **Diff the key inputs.** `scripts/build-cache/key-diff.sh <checkout-a> <checkout-b>
   <crate_name> [cargo args]` runs the build in both checkouts with `KACHE_LOG=trace` and diffs
   the `[key:<crate_name>]` lines, with each checkout's path replaced by `<checkout>`. Touch the
   crate's source in both first so cargo reruns rustc (kache only computes a key when cargo calls
   it). For a test executable, pass `test --no-run -p <package>`.
   - An `env:` line differs: a build script or `env!` reads a value that changes. Fix the value
     (see `SOURCE_DATE_EPOCH`) or stop reading it.
   - A `native_archive:` line differs: a static library differs between checkouts. Step 4.
   - Identical keys but still a miss: the output contains the checkout path. Step 4.
4. **Find the path.** `scripts/build-cache/scan-paths.sh [checkout]` lists the static libraries
   from build scripts that contain the checkout's path, and the executables that contain it
   outside `target/`. To see where in a library, extract a member (`ar x`) and check its sections
   (`readelf -p .debug_str <member>.o`). One copy per object file in `.debug_str` is the
   `DW_AT_comp_dir` of debug info. Many copies in `.rodata` are `__FILE__` strings.
5. **`kache explain <crate>`** says why one crate missed against its previous build, and `kache
   stats --root <checkout> --format json` has every event (`scripts/build-cache/kache-events.py
   <checkout>` summarises it).

## Fixes already in place

- **`.cargo/config.toml` `[env]`:** `SOURCE_DATE_EPOCH = "0"` gives reth-node-core's vergen build
  stamp a fixed date. `Dockerfile.release` sets the same value. So Reth's long version, its
  client-version row in the database and the Prometheus `build_timestamp` label show 1970-01-01.
  Identify a build by its git SHA.
- **jemalloc:** tikv-jemalloc-sys copies jemalloc into `OUT_DIR` and runs its configure and make
  there. jemalloc always adds `-g3`, whatever the cargo profile says, so its debug info recorded
  that directory: 62 copies, one per object. jemalloc's configure appends `EXTRA_CFLAGS` to its own
  Makefile only, and make expands `$(CURDIR)` to the build directory, so `EXTRA_CFLAGS =
  "-ffile-prefix-map=$(CURDIR)=."` in `[env]` makes those paths relative. The library is now
  byte-identical across checkouts, debug info included. No other dependency in the build reads
  `EXTRA_CFLAGS`. cargo does not rebuild jemalloc when the variable changes, so an existing target
  dir keeps the old library until `cargo clean -p tikv-jemalloc-sys`.
- **jemalloc only in `irys`:** the only `#[global_allocator]` is in `crates/node/src/main.rs`. It
  used `reth-cli-util/jemalloc`, and reth depends on reth-cli-util, so every test binary linked
  jemalloc without using it. `irys-node` now depends on `tikv-jemallocator` directly. `cargo test`
  does not build `irys-node`, so no test binary links jemalloc.
- **OpenSSL removed.** openssl-sys and irys-c each built a vendored OpenSSL whose
  `libcrypto.a` embedded its `OUT_DIR` (`ENGINESDIR`, `MODULESDIR`, `__FILE__`).
- **Smaller test executables:** dependencies have no debug info in dev builds
  (`[profile.dev.package."*"] debug = false`), integration tests are one executable per crate, and
  targets with no tests set `test = false`. `cargo test --workspace --no-run` went from 60
  executables to 39, and dependency debug info no longer fills each one (irys_chain_tests: 310M of
  debug sections before, 74M after). Each change to a low crate relinks and
  caches all of them, so this sets most of the disk and cache traffic in the edit-test loop.
  For dependency line numbers in one build, pass
  `--config 'profile.dev.package."*".debug="line-tables-only"'`.
