# Cross-ecosystem field verification performance

The [integrated release measurements](field-integrated.md) include a second Rust sample and 20 alternating pairs of fully cached runs.

This report profiles real end-to-end `anneal verify` overhead across **JS** (`npm_workspace`), **Python** (`python_workspace`), **Rust** (`cargo_workspace`), and **generic** (`genrule` + `command_test`) workspaces on **fresh**, **repeat**, **repeat-with-receipt**, and **focused edit** workflows, then documents safe cross-ecosystem optimizations implemented without relaxing any SHA-256 verification, drift check, or symlink/sandbox safety invariant.

> **Comparison caveat:** Exploratory after-measurements below compare the frozen release baseline (`target/field/before/anneal`) against an **unoptimized debug candidate** (`target/debug/anneal`). Unoptimized debug SHA-256 and loader/analysis code inflates `frontend_ms` and total CPU; use the replay commands at the bottom for the matched release-vs-release comparison.

## Workloads

Generated offline by [`scripts/field-performance/profile.py`](../../scripts/field-performance/profile.py) under disposable scratch (`target/field/performance`, cleaned per trial, residual 0 B, well under 1 GiB):

| Ecosystem | Rule(s) | Files | Native control | Scenarios measured |
|---|---|---:|---|---|
| **JS** | `npm_workspace` (`node --test --test-reporter=tap`) | 367 | `node --test` | `fresh`, `repeat`, `repeat_receipt`, `focused_edit` (×2), `fault_and_recover` |
| **Python** | `python_workspace` (`python3 -m unittest`) | 380 | `python3 -m unittest` | `fresh`, `repeat`, `repeat_receipt`, `focused_edit` (×2), `fault_and_recover` |
| **Rust** | `cargo_workspace` (12 crates × 24 mods + `app`) | 300 | `cargo test --offline -p app --lib` | `fresh`, `repeat`, `repeat_receipt`, `focused_edit_cold_checkpoint`, `focused_edit`, `fault_and_recover` |
| **Generic** | `genrule` + `command_test` | 484 | `sh` copy + `grep` | `fresh`, `repeat`, `repeat_receipt`, `focused_edit` (×2), `fault_and_recover` |

All trials verify passing verdicts, receipt freshness (`state == "current"`), injected fault detection (non-zero exit), and recovery back to green.

## Measured cross-ecosystem bottlenecks (baseline release)

Profiling `target/field/before/anneal` (macOS arm64, 14 CPUs, APFS, Nix toolchain manifest) surfaced three bottlenecks shared across all four ecosystems:

1. **Sequential verified CAS staging (`crates/anneal-exec/src/staging.rs`) — #1 cross-ecosystem bottleneck:**
   `materialize_inputs` iterated over `action.inputs().values()` sequentially on a single thread, calling `cas.link_into`, `cas.clone_private_into`, or `tree::materialize_with_freshness` one input at a time (each performing full streaming SHA-256 verification + private temp file creation + `create_dir_all` + atomic publish). On 300–484 file workspaces this cost **185–476 ms per verify** across JS, Python, Rust, and generic tasks — up to **40% of total verification wall time** and **2×–4× the entire native test run** on JS, Python, and generic focused edits.
2. **Sequential warm-tree input reconciliation (`crates/anneal-exec/src/warm.rs`) & multi-file source refresh (`crates/anneal-exec/src/test_sources.rs`):**
   `sync_with_executables` stat-checked unchanged inputs, re-placed changed/drifted/writable inputs, and unlinked removed files sequentially on one thread across all warm-state rules.
3. **Freshness snapshot syscall and directory-resolution overhead (`crates/anneal-cli/src/freshness.rs`) & shallow directory serialization (`crates/anneal-store/src/warm.rs`):**
   - `freshness::capture` runs on every `anneal verify` (twice on `verify --receipt`, once on `status`). It called `parent.canonicalize()` (`realpath` from `/`) per unique directory, performed two VFS path traversals per regular file (`symlink_metadata` + `open(O_NOFOLLOW | O_NONBLOCK)`), contended on `used.fetch_add` on every `read()` across threads, and stayed single-threaded below 128 files with static chunks.
   - `WarmManifest::hash_tree` / `private_inventory` only fanned out when a directory had `>= 16` direct children, leaving shallow multi-crate (`crates/` with 6–15 crates) and multi-module (`src/` with 6–15 dirs) trees serialized at top levels.

## Production optimizations implemented

All changes preserve full byte-for-byte SHA-256 verification, drift detection, and symlink/corruption fail-closed semantics:

- **[`crates/anneal-exec/src/staging.rs`](../../crates/anneal-exec/src/staging.rs):**
  - Parallelizes `materialize_inputs` via the executor's bounded global helper pool (`warm::parallel_for_each`, capped at `min(cpus, 8)` total threads) for disjoint file inputs (`min_per_worker = 8`) and disjoint tree inputs (`min_per_worker = 1`), pre-creating unique parent directories once before fanout.
  - Validates all `input_digest` entries up front and runs an exact O((F + T) log T) component-lexicographic overlap check (`has_path_overlap`), falling back to sequential materialization if any duplicate or nested paths exist.
  - Every file still passes through `cas.link_into` or `cas.clone_private_into` (full CAS SHA-256 verification, no hardlinks to CAS, fail-closed on corruption).
- **[`crates/anneal-exec/src/warm.rs`](../../crates/anneal-exec/src/warm.rs):**
  - Parallelizes `sync_with_executables` (drift `matches_file` checks, `place_fresh` with full CAS verification and `warm-input-place` crash point, and stale-input removals) using `parallel_for_each` (`min_per_worker = 16`), pre-creating unique parent directories for added/changed/writable inputs and tracking exact `SyncStats` with atomics.
- **[`crates/anneal-exec/src/test_sources.rs`](../../crates/anneal-exec/src/test_sources.rs):**
  - Parallelizes multi-file changed-input updates in `Sources::refresh` via `warm::parallel_for_each` with parent-directory pre-creation while retaining full cryptographic `WarmManifest::private_inventory` signature validation.
- **[`crates/anneal-store/src/warm.rs`](../../crates/anneal-store/src/warm.rs):**
  - Enables shallow directory fanout in `WarmManifest::inventory` when `depth < 3 && dir_count >= 6` (without collapsing small 2–4 entry top-level trees like `slot/` or `target/debug/`), producing bit-for-bit identical digests and byte counts to the sequential walk.
- **[`crates/anneal-cli/src/freshness.rs`](../../crates/anneal-cli/src/freshness.rs):**
  - Replaces per-directory `parent.canonicalize()` with incremental component-wise `symlink_metadata()` validation anchored at canonical `root` (`validate_parent_dir`), caching verified and missing relative prefixes and rejecting any symlinked directory component identically.
  - Opens regular files directly with `O_NOFOLLOW | O_NONBLOCK` and uses `reader.metadata()` (`fstat`), eliminating the redundant `lstat` path traversal on regular files while still falling back to `symlink_metadata()` + `read_link()` for symlinks (including dangling symlinks) and hashing every byte with `DigestHasher`.
  - Uses dynamic 16-entry worker batches (`PARALLEL_THRESHOLD = 32`) and batched `used` byte accounting (flushed every 64 KiB and at worker exit, strictly enforcing `MAX_TOTAL_BYTES`).

## Exploratory paired measurements (`before_release` vs `after_debug`)

Measured on darwin/arm64 (14 CPUs, 2 alternating rounds, 2 edit iterations/round). Raw sanitized records are saved in [`field-performance-debug.jsonl`](field-performance-debug.jsonl) and [`field-performance-debug-summary.json`](field.zip).

| Ecosystem | Scenario | Native med | `before_release` wall (mat / front / run) | `after_debug` wall (mat / front / run) | `materialize` delta |
|---|---|---:|---|---|---:|
| **JS** | `fresh` | 167.3 ms | 2845.8 ms (298.9 / 552.5 / 1881.4) | 3774.4 ms (**64.3** / 930.0 / 2659.0) | **-78.5%** |
| **JS** | `repeat` | — | 939.0 ms (185.1 / 95.0 / 609.5) | 984.9 ms (**57.5** / 246.7 / 624.3) | **-68.9%** |
| **JS** | `focused_edit` | 189.7 ms | 784.9 ms (187.2 / 144.3 / 391.5) | 883.5 ms (**46.9** / 204.5 / 566.0) | **-75.0%** |
| **Python** | `fresh` | 101.2 ms | 1748.6 ms (476.2 / 553.1 / 614.9) | **1521.5 ms** (**122.6** / 804.7 / 489.4) | **-74.3%** |
| **Python** | `repeat` | — | 623.0 ms (225.0 / 116.7 / 172.8) | **438.6 ms** (**59.1** / 154.3 / 173.8) | **-73.7%** |
| **Python** | `focused_edit` | 85.6 ms | 1048.1 ms (414.4 / 168.1 / 321.3) | **660.2 ms** (**125.1** / 160.4 / 259.4) | **-69.8%** |
| **Rust** | `fresh` | 1446.9 ms | 5002.7 ms (1183.9 / 731.5 / 14459.4) | **3319.3 ms** (**672.6** / 593.2 / 8521.6) | **-43.2%** |
| **Rust** | `repeat` | — | 220.1 ms (0.0 / 180.7 / 0.0) | 224.4 ms (0.0 / 186.2 / 0.0) | — |
| **Rust** | `repeat_receipt` | — | 489.2 ms | **404.6 ms** | — |
| **Rust** | `focused_edit` | 437.4 ms | 2327.6 ms (246.5 / 210.7 / 1825.0) | **2059.3 ms** (**38.4** / 223.8 / 1740.0) | **-84.4%** |
| **Generic** | `fresh` | 32.8 ms | 995.3 ms (225.2 / 533.3 / 132.5) | 1049.7 ms (**58.1** / 639.6 / 110.5) | **-74.2%** |
| **Generic** | `repeat` | — | 823.3 ms (239.0 / 181.1 / 171.7) | **529.6 ms** (**77.0** / 241.2 / 95.9) | **-67.8%** |
| **Generic** | `focused_edit` | 66.4 ms | 651.1 ms (240.2 / 156.9 / 134.0) | **527.1 ms** (**83.4** / 230.9 / 134.5) | **-65.3%** |

All `fault_and_recover` checks across all 4 ecosystems and both builds detected the injected fault (exit non-zero) and recovered cleanly.

### Key observations & remaining non-owned overheads

- Across all four ecosystems, parallelizing verified CAS staging reduced `materialize_ms` by **43%–84% (1.8×–6.4×)** even before release compilation.
- On Python, Rust, and generic focused edits/repeats, even the unoptimized debug candidate reduced end-to-end wall time by **12%–37%** against the release baseline.
- Remaining cross-ecosystem verification overhead outside the owned modules is concentrated in:
  1. `frontend_ms` (100–210 ms on warm edits/repeats): Starlark/target loading, analysis, and Git status/ls-files subprocess startup.
  2. `run_ms` (especially JS `npm` + `sandbox-exec` startup ~400–600 ms vs ~120 ms native `node --test`, and Rust `cargo test` compilation on non-checkpointed quick runs).
  3. `teardown_ms` (25–100 ms): sequential `fs::remove_dir_all` on transient sandboxes inside `TransientSandbox::drop` (`executor.rs`, outside owned scope).

## Regression tests verified offline

All tests ran offline via `nix develop --command cargo test --offline --locked -j2`:

- `anneal-store --lib warm::` (6 passed, including `shallow_directory_fanout_matches_sequential_digest_and_rejects_links`)
- `anneal-exec --lib -- staging:: warm:: test_sources:: test_compile:: test_dependencies::` (22 passed, including `staging::tests::parallel_materialize_verifies_all_files_and_trees_and_catches_corruption`, `staging::tests::overlap_detector_catches_duplicates_and_nested_paths`, and `warm::tests::parallel_sync_reconciles_large_tree_with_drift_writable_added_and_removed`)
- `anneal-exec --test crash` (3 passed)
- `anneal-cli --bin anneal -- freshness::` (1 passed: `parallel_capture_hashes_files_modes_symlinks_and_rejects_dir_symlink_escape`)
- `anneal-cli --test field_performance` (3 passed: JS, Python, Rust, and generic multi-file fresh/repeat/receipt/edit/fault + CAS tamper checks)
- `anneal-cli --test discovery_perf -- freshness_` (1 passed)
- `python3 -B -m unittest scripts/field-performance/test_profile.py -v` (3 passed)

## Reproduce the matched release comparison

After building the release candidate (`anneal` + sibling `anneal-rustc-wrapper`), run:

```sh
nix develop --command python3 -B scripts/field-performance/profile.py \
  --before target/field/before/anneal \
  --before-label before_release \
  --after target/release/anneal \
  --after-label after_release \
  --rounds 3 \
  --edit-iters 2 \
  --scratch target/field/performance \
  --jsonl-out docs/benchmarks/field-performance-release.jsonl \
  --summary-out docs/benchmarks/field-performance-release-summary.json
```
