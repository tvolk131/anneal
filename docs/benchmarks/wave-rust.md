# Incremental Rust builds and checkpoint costs

This note records the production optimizations implemented on top of
[`warm-next.md`](warm-next.md) to reduce large Rust workspace leaf and fanout
test edit overhead without relaxing any soundness or isolation invariant.

## 96-crate release comparison on macOS arm64

The [release records](history.zip "ZIP member wave-rust-release.jsonl") cover 2,571 Rust files, a
workspace build script, a proc macro, and 34 locked registry crates. The
fanout edit changes 42 local crates. Each cell is the median of two rounds
with four jobs. The baseline and candidate ran in separate batches under
changing host load. Native Cargo ran alongside the candidate in alternating
order. The sample is too small for stable tail estimates.

| Edit | Before | Candidate | Native Cargo | Checkpoint + cleanup, before and after | CPU, before and after |
| --- | ---: | ---: | ---: | ---: | ---: |
| Leaf test | 3.59 s | 2.77 s | 1.29 s | 1,434 → 372 ms | 2.10 → 2.53 s |
| Fanout | 14.13 s | 7.81 s | 3.07 s | 5,950 → 1,193 ms | 10.62 → 12.34 s |

The candidate passed the failing leaf and fanout edits and the subsequent
recovery. Both edit paths still exceed the 1.5× native target. Lower wall
time came with higher CPU use. The checkpoint and cleanup columns sum the
two phase medians because the candidate performs part of cleanup during
checkpointing. A later change shares at most seven additional worker threads across
the executor’s overlapping checkpoint loops. The caller always participates.
The timings above predate this cap.

A [second candidate run with the cap](history.zip "ZIP member wave-rust-capped.jsonl") repeated the same
96-crate workload, again for two rounds. Leaf edits took 2.87 s versus 1.07 s
native and fanout edits took 6.88 s versus 3.61 s native. Checkpoint plus
cleanup was 442 ms and 1,728 ms. CPU was 2.55 s and 12.38 s. Both failure
checks and recovery passed. Variation in the native control illustrates
why the difference between candidate runs cannot be attributed to the cap.

## Linux arm64 and filesystems without cloning

The Docker test volume could not clone the previous checkpoint. The
dependency-reuse benchmark correctly refused to count a fallback as a
dependency hit. A separate [release run in standard incremental mode](history.zip "ZIP member wave-rust-linux.jsonl")
used 32 crates, 471 source files, 13 fanout crates, four jobs and two rounds.
The baseline and candidate ran in separate batches. Native Cargo alternated
with the candidate.

| Edit | Baseline | Candidate | Native |
|---|---:|---:|---:|
| Leaf | 2.645 s | 2.429 s | 0.788 s |
| Fanout | 2.436 s | 2.621 s | 1.159 s |

Both failing edits and recovery produced the expected verdicts. After a
compile failure on a filesystem without cloning, the old checkpoint has
been consumed and the next compile must start cold. The Linux test checks
this explicitly. On a clone-capable volume the checkpoint survives.
The standard incremental run does not measure dependency checkpoint reuse.

## Root-cause findings from `warm-next`

On the 96-crate workspace (2,571 Rust files, 42 fanout crates), `warm-next` had
already eliminated unchanged workspace compiler wrapper launches (`94 -> 0` on
leaf, `53 -> 0` on fanout), leaving four dominant non-Cargo overheads:

1. **Repeated single-threaded `WarmManifest::private_inventory` / `hash_tree` walks**
   (`crates/anneal-store/src/warm.rs`): each warm edit walked `slot/` twice
   (restore + publish), `crates/` three times (`test_sources::refresh`, `staged`,
   `put_back`), and `vendor/` once (`test_vendor::take`) sequentially on one
   thread, plus sequential `fs::metadata` calls over all declared inputs in
   `WarmManifest::record`.
2. **Sequential per-unit checkpoint restore & in-place save**
   (`crates/anneal-exec/src/test_compile.rs`, `test_dependencies.rs`):
   fanout edits sequentially ran `classify_fp_dir`, `validate_dep_info`,
   `retain`, `restore_mtimes`, `restore_incremental_selective`, `sessions`,
   `save_in_place` (`remove_dir_all` + `rename` + `trim_unit_sessions` +
   `detach_objects` per dirty unit), and `sync_target_in_place`
   (`dir_files_unchanged`, `build/`, and `deps/` clones/removals).
3. **Single-threaded sandbox `target/` teardown** (`teardown_ms` 206 ms leaf /
   508 ms fanout on 96×26): `drop(sandbox)` unlinked all cloned artifacts in
   `cwd/target` sequentially after the test exited.
4. **Redundant K1 manifest writes during fanout compiler misses**
   (`crates/anneal-exec/src/rustc_cache.rs`): every dirty workspace crate on
   fanout re-inserted an unchanged K1 manifest blob and `ActionCache` entry
   synchronously while blocking Cargo's downstream DAG layers.
5. **Conservative deletion fallback** (`test_dependencies.rs`, `test_sources.rs`):
   deleting any `.rs` file previously fell back to cold source staging and
   registry-only target reuse.

## Changes implemented

* **Bit-identical parallel `WarmManifest::hash_tree` / `private_inventory` and
  parallel `WarmManifest::record`** ([`crates/anneal-store/src/warm.rs`](../../crates/anneal-store/src/warm.rs)):
  parallelizes directory walks across up to 8 scoped threads when a shallow
  directory has `>= 16` entries, feeding identical byte buffers into
  `DigestHasher` in exact sorted order (verified bit-for-bit identical to the
  sequential walk, preserving compatibility with `maintenance.rs` and existing
  stores). Also parallelizes `WarmManifest::record` and pre-sizes `serialize()`.
* **Parallel checkpoint restore, concurrent `save_in_place` + `sync_target_in_place`,
  and parallel post-test `target/` cleanup**
  ([`crates/anneal-exec/src/warm.rs`](../../crates/anneal-exec/src/warm.rs),
  [`crates/anneal-exec/src/test_compile.rs`](../../crates/anneal-exec/src/test_compile.rs),
  [`crates/anneal-exec/src/test_dependencies.rs`](../../crates/anneal-exec/src/test_dependencies.rs)):
  * Parallelized `classify_fp_dir`, `validate_dep_info`, `retain`, `restore_mtimes`,
    `restore_incremental_selective`, `sessions`, `restore_linked` mtime updates,
    and `sync_target_in_place` (`.fingerprint/`, `build/`, `deps/` — reading
    `slot_build` / `slot_deps` entries once to eliminate per-file `try_exists`
    stats).
  * Overlapped `slot/incremental` unit updates (`remove_dir_all` + `rename` +
    `trim_unit_sessions` + `detach_objects`) concurrently with
    `sync_target_in_place` on `slot/target` (disjoint trees; `incremental` is
    explicitly excluded from `slot/target/debug`).
  * Added symlink-safe `warm::remove_dir_contents_parallel` run after
    `execute(test)` (when `test.outputs().is_empty()`) so `drop(sandbox)` no
    longer unlinks thousands of `cwd/target` artifacts sequentially.
  * Supported pure `.rs` deletions safely in `test_dependencies::diff_inputs`
    (any crate referencing a deleted file in `.d` is stripped with transitive
    dependents; additions still fall back conservatively to catch `E0761`).
* **Incremental additions/deletions and zero-edit walk skip in `test_sources`**
  ([`crates/anneal-exec/src/test_sources.rs`](../../crates/anneal-exec/src/test_sources.rs)):
  handles file additions and deletions (with normal-component validation and
  empty parent-dir pruning) after verifying the full cryptographic tree
  signature, and reuses the verified inventory in `staged()` when `refresh()`
  made no mutations.
* **Skip redundant verified K1 manifest writes in `rustc_cache`**
  ([`crates/anneal-exec/src/rustc_cache.rs`](../../crates/anneal-exec/src/rustc_cache.rs)):
  checks `actions().lookup(&manifest_key)` + `has_verified(&expected_digest)`
  before rewriting identical K1 manifest blobs/entries on warm fanout misses.

## Reduced-workload measurement (macOS, 32 crates × 14 modules)

Measured December 16, 2026 on macOS (Apple M4 Pro, APFS, Rust 1.95.0, Nix
toolchain manifest, shared host `loadavg_1m` 51–70) using
[`scripts/bench-large-edits.py`](../../scripts/bench-large-edits.py) with
`--crates 32 --modules-per-crate 14 --rounds 2 --machine-jobs 8` (471 Rust
files, 13 fanout crates, peak scratch `0.84 GiB`). Raw records are saved in
[`wave-rust-reduced.jsonl`](history.zip).

> These exploratory runs used a debug candidate and a release baseline. Use the matched release results above for comparisons.

| Scenario | Variant | Med Wall | Med CPU | `mat / comp / chk / test / tear` (ms) | `chk + tear` (ms) |
| --- | --- | ---: | ---: | --- | ---: |
| Leaf (`ws-app`) | Native Cargo (paired w/ before) | 0.696 s | 0.51 s | — | — |
| Leaf (`ws-app`) | `before-release-32x14` | 1.756 s | 1.35 s | `48 / 1118 / 198 / 193 / 116` | **314** |
| Leaf (`ws-app`) | Native Cargo (paired w/ after) | 0.916 s | 0.49 s | — | — |
| Leaf (`ws-app`) | `after-debug-32x14` (debug!) | 1.767 s | 1.50 s | `32 / 1196 / 206 / 161 / 9` | **215** (-32%) |
| Fanout (13 crates) | Native Cargo (paired w/ before) | 1.921 s | 1.74 s | — | — |
| Fanout (13 crates) | `before-release-32x14` | 2.821 s | 3.04 s | `36 / 1714 / 624 / 196 / 171` | **795** |
| Fanout (13 crates) | Native Cargo (paired w/ after) | 1.942 s | 1.70 s | — | — |
| Fanout (13 crates) | `after-debug-32x14` (debug!) | 2.777 s | 3.52 s | `38 / 2124 / 316 / 156 / 4` | **320** (-60%) |

Fail-recovery verification (all 6/6 outcomes verified `True`, zero stale verdicts):

| Step | `before-release` wall (`chk + tear` ms) | `after-debug` wall (`chk + tear` ms) |
| --- | ---: | ---: |
| `fail_leaf` | 2.603 s (`454 + 361 = 815`) | 1.905 s (`345 + 6 = 351`, -57%) |
| `fail_fanout` | 4.122 s (`1421 + 215 = 1636`) | 2.865 s (`282 + 7 = 289`, -82%) |
| `recover` | 3.809 s (`1351 + 311 = 1662`) | 2.822 s (`382 + 4 = 386`, -77%) |

Note that `warm::remove_dir_contents_parallel` executes inside `test_compile::run`
so its cost is included in `checkpoint_ms` in the `after` rows (moving teardown
work from `teardown_ms` into `checkpoint_ms`); `chk + tear` is the apples-to-apples
non-Cargo checkpoint+teardown total.

### Remaining gap toward 1.5x native (do not assume achieved)

* **Leaf edits** still exceed 1.5x native Cargo primarily due to `compile_ms`
  and macOS `sandbox-exec` overhead: unaudited workspace proc-macro consumers
  (`ws-codec`, blocking `ws-app`) intentionally recompile on every edit for
  soundness, workspace `build.rs` re-runs on every edit, and two `sandbox-exec`
  launches (`compile` + `test`) add ~320–400 ms on macOS.
* The 42-crate release fanout still took 2.54× the native time despite lower checkpoint and cleanup costs. Parallel hashing and cleanup increased aggregate CPU consumption.

## Regression tests added & verified

* `anneal-store`: `warm::tests::parallel_inventory_matches_sequential_and_rejects_links`
  (bit-for-bit equality vs. sequential walk, parallel `WarmManifest::record`,
  symlink and hardlink rejection inside parallel chunks).
* `anneal-exec`: `warm::tests::remove_dir_contents_parallel_clears_target_without_following_symlinks`,
  updated `test_sources::tests::only_intact_sources_move_between_sandboxes`
  (additions, deletions, truncated-manifest tampering rejection).
* `anneal-cli`: [`crates/anneal-cli/tests/wave_rust_warm.rs`](../../crates/anneal-cli/tests/wave_rust_warm.rs)
  (unreferenced `.rs` deletion keeps unaffected crates Fresh with `0`
  `workspace_test_hits`, referenced module deletion fails compile, `E0761`
  addition fails compile, `build.rs` `OUT_DIR` mutation caught, workspace
  proc-macro undeclared read caught, private deps mutation & planted symlink
  escape during parallel post-test cleanup cannot poison checkpoint or touch
  outside files).
* Existing [`crates/anneal-cli/tests/warm_next.rs`](../../crates/anneal-cli/tests/warm_next.rs)
  and all 28 unit tests in owned `anneal-exec` modules pass.

## Reproduce the release comparison

Keep each release CLI next to its matching compiler wrapper. Run these commands
in the Nix development shell with the locked registry crates already available.

```sh
python3 -B scripts/bench-large-edits.py target/wave/before/anneal \
  --modes dependencies --skip-fail-recovery --crates 96 --modules-per-crate 26 \
  --machine-jobs 4 --cargo-jobs 4 --rounds 2 --label before --output before.jsonl
python3 -B scripts/bench-large-edits.py target/wave/after/anneal \
  --modes cargo,dependencies --crates 96 --modules-per-crate 26 \
  --machine-jobs 4 --cargo-jobs 4 --rounds 2 --label after --output after.jsonl
cat before.jsonl after.jsonl > wave-rust-release.jsonl
```
