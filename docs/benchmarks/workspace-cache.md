# Reusing workspace compiler outputs on Rust test edits

The [previous run](warm-edits.md) avoided compiling registry dependencies,
but each warm edit still compiled and linked the workspace build script.
Cargo had to run the script because it can read files outside its declared
dependencies. Its **executable** can be reused separately.

With [audited dependency reuse](../cargo-check.md#reusing-registry-builds-between-edits)
enabled, the compiler wrapper now checks unchanged workspace libraries and
standalone build script executables in the local store. The compiler's
incremental files stay private. Cargo still starts each edit with fresh
workspace fingerprints and runs workspace build scripts. The selected test
binary and units that may consume procedural macros remain outside the new
cache. This option defaults to off.

## Ten simultaneous edits

Five rounds of edits to the small `report` fixture with 34 registry dependencies.
Each round changes a function and its assertion in ten isolated worktrees.
The table gives median batch wall time and total child CPU across all ten.
The [batch records](workspace-cache.jsonl) include individual results.

| Configuration | Wall | CPU | Workspace compiler hits per batch |
| --- | ---: | ---: | ---: |
| Anneal `934726a` | 2.692 s | 13.58 s | 0 |
| Anneal with workspace reuse | 1.896 s | 9.42 s | 10 |
| Native Cargo | 0.995 s | 5.21 s | — |

All 50 timed Anneal edits reused the build script executable. Median
per-worker compile time fell from 1,645 to 1,017 ms. The direct test phase
fell from 181 to 156 ms. Buffering the captured launch record avoids
issuing a system call for each byte of Cargo's environment. On this Mac,
the first execution of a freshly linked native test binary alone took
about 140 ms in a separate launch probe.

Checkpoint time fell from 576 to 468 ms in these sweeps. Cloning
files, checking inventories and deleting old outputs still cost time,
especially when many workers issue filesystem operations at once.
An experiment moved old checkpoints into private scratch for concurrent
deletion during publication and test execution. In twelve ten-worker
batches alternating in ABBA order on the same worktrees, the median wall
time was 2.88 s with synchronous deletion and 2.91 s with concurrent
deletion. CPU rose from 10.76 to 11.93 s. Anneal keeps synchronous
cleanup. The retained changes avoid a redundant source stat pass and
prefer private file clones when detaching hard-linked compiler objects.

Two additional batches per configuration flipped the expected result in
each worktree. All 60 outcomes matched, including the unique assertion
values in each failing test. The [CLI regression tests](../../crates/anneal-cli/tests/shared_store.rs)
also cover an undeclared workspace build script read, a compile-time
include, a same-length edit and revert, adding a conflicting module path,
and a clean verification bypass.

## Larger workspace

The [large fixture](large-edits.md) generates 96 local crates, 2,571 Rust
files, one workspace build script and a procedural macro, alongside the
same 34 registry packages. Each row gives medians of three warm edits
in one checkout. The [per-run records](workspace-cache-large.jsonl) contain a
repeat of the baseline with corrected Cargo settings and the new build.
The latter also includes both deliberate failures and the recovery test.

| Change | Anneal `934726a` | Anneal updated | Native Cargo | Anneal CPU before → after | Workspace hits / misses |
| --- | ---: | ---: | ---: | ---: | ---: |
| Leaf test | 8.039 s | 2.764 s | 0.705 s | 17.31 → 4.04 s | 94 / 0 |
| Dependency affecting 42 crates | 10.273 s | 4.551 s | 1.784 s | 17.41 → 11.40 s | 53 / 41 |

The Cargo column uses the runs paired with the updated binary. In the
repeat paired with `934726a`, native Cargo took 1.118 s
and 2.355 s. Both runs used eight Anneal machine slots.
The original [baseline study](large-edits.md) ran under heavier contention.
Its wall times should be compared only within that study.

The selected test itself bypasses the compiler cache, so the 41 misses
on the dependency edit plus that test agree with Cargo's 42 compiled
units. Both tools detected the incorrect leaf and dependency results and
passed after the repair.

Even with 94 hits the leaf edit spent 1.59 s in the Cargo phase and
0.77 s handling checkpoints. Cargo still schedules workspace units,
which start wrappers, check digests and restore outputs. The dependency
edit spent 2.43 s in Cargo and 1.54 s handling checkpoints. Reducing
unnecessary incremental file transfers and workspace compiler launches
is the next opportunity. The workload uses generated Rust sources and
real registry packages. It does not measure a production monorepo.

## Method and limitations

December 15, 2026 on an Apple M4 Pro with 14 logical CPUs, APFS, Rust 1.95.0
and the Nix toolchain manifest. Release binaries, offline registry caches,
debug incremental tests, separate stores for each sweep. Priming was
excluded. The final sweeps alternate Cargo and Anneal. Baseline Anneal ran
separately. Other builds and tests were active. The observed differences
are machine-specific, and timing alone cannot isolate the effect of each
change. Compiler counts and deliberately failing tests give independent
checks. Linux was tested for correctness only.

Earlier measurements set `RUSTC_WRAPPER` and `RUSTC_WORKSPACE_WRAPPER` to
empty strings. Cargo 1.95 tried to fingerprint an empty path and repeated
its compiler probes. The final harness removes both variables. With
`CARGO_LOG=cargo::util::rustc=trace`, the second native invocation reported
a compiler information cache hit. Native figures here use this correction.
Anneal supplies its own wrapper inside the sealed environment.

## Reproduction

Save the release CLI and sibling wrapper for `934726a` in `$BASE` and
the updated pair in `$NEW`. Use the updated scripts in the project Nix shell
with the locked registry packages already in the local Cargo cache.

```sh
cargo build --locked --offline --release -p anneal-cli -p anneal-rustc-wrapper
python3 scripts/bench-edit-agents.py "$BASE/anneal" --agents 10 --rounds 5 \
  --machine-jobs 13 --declared --reuse-test-dependencies --tools anneal \
  --offline --verify-conflicts --output baseline-10.jsonl
python3 scripts/bench-edit-agents.py "$NEW/anneal" --agents 10 --rounds 5 \
  --machine-jobs 13 --declared --reuse-test-dependencies \
  --offline --verify-conflicts --output final-10.jsonl
python3 scripts/bench-large-edits.py "$NEW/anneal" --modes cargo,dependencies \
  --machine-jobs 8 --rounds 3 --label workspace-cache --output large-final.jsonl
python3 scripts/bench-large-edits.py "$BASE/anneal" --modes cargo,dependencies \
  --machine-jobs 8 --rounds 3 --label baseline-repeat --skip-fail-recovery \
  --output large-baseline.jsonl
```

The compact ten-worker records omit unrelated counters. Baseline binary
digests are in the [previous report](warm-edits.md). Final SHA-256 digests

* CLI `d92d1112a0e9a9e414a714fccec9980f13b13f14feb4100ee59609787f1d5945`
* Wrapper `d434afb0c37d6719432c959fd1b34de335098f2d50cbb2a6b0f17a2fe6400a41`
