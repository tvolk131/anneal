# Safe workspace fingerprint reuse and selective checkpoints on warm Rust test edits

The [previous run](workspace-cache.md) reused unchanged workspace libraries and
standalone build script executables through `anneal-rustc-wrapper`, but Cargo
still started every warm edit with all workspace fingerprints stripped and
cloned, validated, deleted and re-cloned the entire target and incremental
directories on every edit.

On the opted-in audited reuse path (`reuse_test_dependencies = True`,
`vendor_proc_macro_inputs` audited, clone-capable filesystem and native test
launch), Anneal now narrows both Cargo's scheduling work and checkpoint I/O
while preserving private sandboxes and invalidation safety:

* **Safe workspace fingerprint reuse** (`test_dependencies.rs`): non-selected
  workspace library and `build-script-build` units keep their Cargo fingerprints
  only when the workspace input path set is unchanged (zero added or removed
  files, catching module conflicts such as `E0761`), the unit's `.d` dep-info
  carries `# anneal:no-proc-macro-dependencies` (excluding all proc-macro
  consumers), and every prerequisite file under the workspace has an unchanged
  content digest across the edit. Source mtimes are restored only for those
  content-verified unchanged files, and only when the on-disk mtime differs so
  `test_sources` `ctime` inventories stay intact. The selected `--package`
  never reuses fingerprints across edits.
* **Workspace build script execution and `OUT_DIR` verification**: workspace
  `run-build-script-*` fingerprints are always stripped so every workspace
  `build.rs` executes inside the private sandbox on every edit. Anneal hashes
  each watched build script's `output` and `out/` directory before and after
  Cargo runs. If either changed, Anneal strips that package's library and build
  script state and re-runs Cargo immediately so even undeclared reads that
  mutate `output` or `OUT_DIR` cannot lag by one edit. When both are
  byte-identical, the saved `build/<pkg>-<run_id>` directory is preserved in
  place so unchanged `out/` mtimes stay consistent across consecutive edits.
* **Selective incremental transfers and in-place checkpoint updates**
  (`test_compile.rs`, `warm.rs`): incremental query directories for crates
  guaranteed Fresh over the `Cargo.lock` dependency graph are left untouched in
  the checkpoint slot instead of being cloned into the sandbox and scanned.
  After a successful compile, `slot/incremental` and `slot/target` are updated
  transactionally in place (after `txn.begin()` invalidates the commit record,
  and before `WarmManifest::private_inventory` validates the entire slot) so
  unchanged registry and workspace units are not deleted and re-cloned.
  Verified-tree clones use direct APFS `clonefile` without redundant directory
  mtime rewrites, and `detach_file` detaches hard-linked `.o` files via a
  sibling clone + rename instead of creating a temporary directory per file.

## Large workspace (96 local crates)

Three rounds per scenario on the generated 96-crate workspace (2,571 Rust files,
one workspace build script `ws-build-info` at the root of the crate DAG, one
local proc-macro `ws-macros`, and 34 locked crates.io packages) with 8 machine
slots. The [per-run records](history.zip "ZIP member warm-next-large.jsonl") include both `target/next-base/anneal`
and `target/warm-next/anneal`, paired native Cargo runs, and the deliberate
failure/recovery sequence.

| Change | Anneal `next-base` | Anneal `warm-next` | Native Cargo | Anneal CPU before → after | Workspace hits / misses before → after |
| --- | ---: | ---: | ---: | ---: | ---: |
| Leaf test (`ws-app`) | 5.617 s | 2.307 s | 0.683 s | 4.16 → 1.66 s | 94 / 0 → 0 / 0 |
| Dependency affecting 42 crates (`ws-fanout`) | 9.307 s | 6.332 s | 1.772 s | 11.18 → 9.48 s | 53 / 41 → 0 / 41 |

Phase medians (ms) for Anneal on the 96-crate workspace:

| Scenario | Build | Materialize | Compile | Checkpoint | Test | Teardown |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| Leaf | `next-base` | 94 | 1,971 | 2,493 | 214 | 215 |
| Leaf | `warm-next` | 60 | 1,351 | 369 | 207 | 206 |
| Fanout | `next-base` | 95 | 4,526 | 4,003 | 211 | 477 |
| Fanout | `warm-next` | 79 | 3,154 | 2,289 | 218 | 508 |

Unchanged workspace compiler wrapper launches dropped from 94 → 0 on leaf edits
and 53 → 0 on fanout edits across all timed rounds and recovery runs. Leaf
checkpoint time dropped by 85% (2,493 → 369 ms) and leaf CPU dropped by 60%
(4.16 → 1.66 s). Both `warm-next` and native Cargo caught the deliberate leaf
and fanout assertion failures (`fail_leaf`, `fail_fanout`) and passed after
repair (`recover`), with 0 unchanged workspace hits on all three.

## Ten simultaneous worktrees

Three rounds of simultaneous edits across ten isolated worktrees on the small
`report` fixture (34 registry dependencies, 1 workspace crate with a build
script) with 13 machine slots, plus two conflicting-failure batches per
configuration. The [batch records](history.zip "ZIP member warm-next.jsonl") contain individual worker
results.

| Configuration | Med Wall | Med CPU | Per-worker Compile / Checkpoint (ms) | Workspace hits / batch | Conflict checks |
| --- | ---: | ---: | ---: | ---: | ---: |
| Anneal `next-base` | 2.790 s | 8.82 s | 1,608 / 562 | 10 | 20 / 20 |
| Anneal `warm-next` | 1.946 s | 8.79 s | 1,129 / 318 | 10 | 20 / 20 |
| Native Cargo | 0.882 s | 5.21 s | — | — | 20 / 20 |

Because `report` is the selected `--package`, its `build_script_build` still
runs through the compiler wrapper (10 workspace hits per batch). Avoiding
redundant `validate_clone` walks, detaching `.o` files without per-file
temporary directories, and leaving the 34 registry crates untouched in
`slot/target` cut per-worker checkpoint time by 43% (562 → 318 ms) and median
batch wall time by 30% (2.790 → 1.946 s). All 60 conflicting-failure checks
matched their unique per-worktree assertion tokens with zero cross-contamination.

## Correctness and deliberate failure coverage

In addition to the benchmark failure/recovery and conflict-verification runs,
[warm_next.rs](../../crates/anneal-cli/tests/warm_next.rs) verifies on a
multi-crate workspace that:

* consecutive leaf edits keep unchanged workspace libraries Fresh (`0` workspace
  wrapper hits) while `--case` switches without edits still hit `linked`;
* mutating a library in `target/debug/deps` from test code cannot poison the
  saved checkpoint;
* deliberate leaf failures, same-length dependency edits and reverts, broken
  compile errors, and adding a conflicting module path (`E0761`) are all caught
  and recover cleanly;
* undeclared workspace `build.rs` reads affecting `cargo:rustc-env`, undeclared
  workspace `build.rs` reads mutating only `OUT_DIR` (with identical stdout),
  compile-time `include_str!` files in `build.rs`, and undeclared workspace
  procedural macro reads are all caught without a one-edit lag; and
* `--verify-macro-inputs` bypasses checkpoints and compiler cache completely.

## Method, remaining gap and limitations

Measured December 15, 2026 on an Apple M4 Pro (14 logical CPUs, APFS, Rust
1.95.0, Nix toolchain manifest) with release binaries and offline registry
caches. Other workspace builds and tests were active on the host during both
sweeps (`loadavg_1m` ranged from 72–94 on the large workspace and 81–89 on the
ten-worker sweep), so absolute wall times reflect shared-host contention;
compiler hit/miss counts, CPU times, and phase breakdowns provide contention-resistant
comparisons alongside the paired native Cargo runs.

Remaining gap versus native Cargo:

* **Proc-macro consumers**: Anneal intentionally recompiles workspace crates
  that consume procedural macros (such as `ws-codec` in the 96-crate fixture) on
  every edit because an unaudited workspace macro can read arbitrary files.
* **Private checkpoint inventory and teardown**: Anneal still runs
  `WarmManifest::private_inventory` over the slot on restore and publish to
  guarantee tamper-free retention and `nlink == 1` isolation, clones a private
  `target/` into each fresh sandbox, and tears down the sandbox afterward.
* **Platform scope**: Fast directory `clonefile` and safe workspace fingerprint
  reuse require a clone-capable filesystem (measured on macOS APFS); non-CoW
  filesystems continue to use the existing incremental and private-artifact
  paths. The large fixture is generated Rust code with real crates.io
  dependencies and is not a production monorepo.

## Reproduction

```sh
nix develop --command cargo build --locked --offline --release -p anneal-cli -p anneal-rustc-wrapper
mkdir -p target/warm-next
cp target/release/anneal target/release/anneal-rustc-wrapper target/warm-next/

nix develop --command python3 scripts/bench-large-edits.py target/warm-next/anneal \
  --modes cargo,dependencies --machine-jobs 8 --rounds 3 --label warm-next \
  --output docs/benchmarks/warm-next-large-candidate.jsonl
nix develop --command python3 scripts/bench-large-edits.py target/next-base/anneal \
  --modes dependencies --machine-jobs 8 --rounds 3 --label next-base \
  --skip-fail-recovery --output docs/benchmarks/warm-next-large-base.jsonl

nix develop --command python3 scripts/bench-edit-agents.py target/warm-next/anneal \
  --agents 10 --rounds 3 --machine-jobs 13 --declared --reuse-test-dependencies \
  --offline --verify-conflicts --output docs/benchmarks/warm-next-10-candidate.jsonl
nix develop --command python3 scripts/bench-edit-agents.py target/next-base/anneal \
  --agents 10 --rounds 3 --machine-jobs 13 --declared --reuse-test-dependencies \
  --tools anneal --offline --verify-conflicts --output docs/benchmarks/warm-next-10-base.jsonl
```

Binary SHA-256 digests:

* `target/next-base/anneal`: `80b16b481f836f882746333b48771791e5bdb608fdb2c17c96352f3b159d92dd`
* `target/warm-next/anneal`: `31acf1e8747accd3bfe0041dfed6ef66296926f1ac78191370ab8a8ec5a9fd29`
* `anneal-rustc-wrapper` (both): `d434afb0c37d6719432c959fd1b34de335098f2d50cbb2a6b0f17a2fe6400a41`
