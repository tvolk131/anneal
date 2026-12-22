# Repeatable workspace acceptance checks (cmark and large Rust)

This suite packages two repeatable end-to-end acceptance checks into a single
runner, [`scripts/accept-workspaces.py`](../../scripts/accept-workspaces.py),
using existing frozen release binaries, pinned fixture patches, and offline
local caches:

1. **Real `cmark 0.31.1`** with all generated lookup tables and C/Python
   headers kept out of Git: real C compilation, libraries, tests, and CLI
   link-resolution behavior in the managed graph, native `anneal setup`
   lifecycle and hand-edit protection, and authoritative source edits to both
   Unicode data and Nickel metadata.
2. **Large multi-crate Rust workspace** (32 local crates + 34 pinned crates.io
   packages, 161 `.rs` files, local proc-macro, workspace `build.rs`, 3
   simultaneous isolated Git worktrees): affected verification (`plan` +
   `verify --quick`), simultaneous conflicting mixed pass/fail worktrees with
   exact outcome parity against native Cargo, in-flight `SIGTERM` cancellation
   cleanup and peer recovery, and `anneal cache gc --warm-max-age-days 0`
   warm-tree prune recovery.

All **9 structured check records** in
[`accept-workspaces.jsonl`](accept-workspaces.jsonl) passed in **152.01 s** on
macOS arm64 using the frozen release CLI and sibling wrapper.

## cmark acceptance results

Starting from verified upstream `cmark 0.31.1` (Git tree
`cb73a022b4e7c52efda430d1dd4c9776de0953c8`), the runner applies
[`cmark-c2.patch`](../../scripts/fixtures/accept-workspaces/cmark-c2.patch) and
[`cmark-out-of-git.patch`](../../scripts/fixtures/accept-workspaces/cmark-out-of-git.patch),
then removes `src/case_fold.inc` and `src/entities.inc` from Git alongside
`.gitignore`d `src/generated/cmark_options.h` and
`test/generated/cmark_constants.py` (`src/cmark_version.h` and
`src/cmark_export.h` are generated in-graph only).

| Check | Outcome | Key evidence |
| --- | --- | --- |
| `hygiene_and_owners` | Pass | 0/6 generated tables/headers tracked in Git or present on disk; `anneal owners` resolves `src/generated/cmark_options.h -> //config:cmark_options_h` and `src/case_fold.inc -> //tools:case_fold_inc` prior to setup |
| `managed_build_and_behavior` | Pass | Cold `verify --full`: 33/33 executed in 20.18 s with all generated files absent; repeat `verify --full`: 33/33 local hits in 0.28 s; checkout still has 0 generated files; `anneal run //:cmark` reports `0.31.1`, renders Markdown, and leaves `U+1C89 <-> U+1C8A` unresolved (`FEATURE=0`) |
| `setup_and_native_compile` | Pass | Pre-setup native `cc` and Python imports fail; `setup --check` flags all 4 ignored files `STALE` and skips tracked `//:tracked_generated`; `setup` writes all 4 read-only with clean `git status`; tables match upstream Python generators byte for byte; native `cc` compile/link passes `FEATURE=0`; hand-editing `src/generated/cmark_options.h` is detected by `verify --full` as `edited_generated` even when all 33 actions hit cache, and `setup` preserves the edit |
| `edit_case_folding_table` | Pass | 1-line edit to `data/CaseFolding.txt` (`1C89; C; 1C8A;`); affected `verify`: 20 executed, 9 cached in 22.75 s; `anneal run //:cmark` resolves `U+1C89 <-> U+1C8A` in both directions (`FEATURE=1`); `setup --check` flags only `src/case_fold.inc` stale; `setup` refreshes only `src/case_fold.inc` (byte-exact); native `cc` rebuild resolves both directions; `git status` shows only `M data/CaseFolding.txt` |
| `edit_nickel_header_and_tracked_boundary` | Pass | Option doc edit in `config/cmark.ncl` triggers `//man:cmark_3_drift_test`, flags only `src/generated/cmark_options.h` in `setup --check`, refreshes `src/generated/cmark_options.h` with updated text via `setup`, and flags tracked `man/man3/cmark.3` via `materialize --check`; reverting restores clean verification |

## Large Rust workspace acceptance results

Reusing the deterministic DAG generator, offline registry seeder/auditor, and
batch harness from [`scripts/bench-large-edits.py`](../../scripts/bench-large-edits.py)
plus lock/sandbox/stats helpers from [`scripts/stress-worktrees.py`](../../scripts/stress-worktrees.py),
the runner creates a 32-local-crate + 34-registry-crate workspace (161 `.rs`
files, 13-crate fanout cone, 19 independent crates, local proc-macro
`ws-macros`, workspace `build.rs` in `ws-build-info`) across 3 simultaneous
isolated Git worktrees (`alpha`, `bravo`, `charlie`) with `--machine-jobs 6`.

### Affected verification (`verify_affected`)

* **Clean tree:** `anneal verify --json` returned `ok: true` with 0 actions in
  279.6 ms.
* **Leaf edit (`crates/ws-app/src/edit_target.rs`):** `anneal plan --json`
  focused exclusively on `//:ws[test:unit:ws-app]`. `anneal verify --quick`
  caught the failing assertion (exit 1) and passed after repair (exit 0).
* **Fanout-only edit (`crates/ws-fanout/src/edit_target.rs` only):** without
  touching `ws-app`, `anneal plan --json` selected all 13 affected member tests
  including `//:ws[test:unit:ws-app]`, and `anneal verify --quick` caught the
  downstream `ws-app` assertion failure (exit 1) before passing after repair.
* **Independent crate edit (`crates/ws-dom-04/src/m00.rs`):** `anneal plan --json`
  selected its 13-crate cone and excluded `//:ws[test:unit:ws-fanout]`.

### Conflicting simultaneous isolated worktrees and Cargo parity

All 5 concurrent 3-worktree waves achieved **100% outcome parity** between
native Cargo (private `CARGO_TARGET_DIR` per worktree) and Anneal
(`reuse_test_dependencies=True`, shared `ANNEAL_STORE_DIR`). Failing worktrees
matched their own unique assertion tokens and never leaked peer tokens.

| Wave | Outcomes (`alpha / bravo / charlie`) | Cargo wall (compiled/agent) | Anneal wall (`workspace_hits` / `misses` per agent) | Parity |
| --- | --- | ---: | ---: | --- |
| `leaf_pass` | `pass / pass / pass` | 0.791 s (`1 / 1 / 1`) | 2.003 s (`30,30,30` / `1,0,0`) | Match |
| `fanout_pass` | `pass / pass / pass` | 1.22 s (`13 / 13 / 13`) | 2.495 s (`18,18,18` / `12,12,12`) | Match |
| `conflict_fail_leaf` | `pass / fail / pass` | 0.668 s (`1 / 1 / 1`) | 2.013 s (`30,30,30` / `0,0,0`) | Match |
| `conflict_fail_fanout` | `fail / pass / fail` | 1.207 s (`13 / 13 / 13`) | 2.44 s (`18,18,18` / `12,12,12`) | Match |
| `conflict_recover` | `pass / pass / pass` | 1.163 s (`13 / 13 / 13`) | 2.721 s (`18,18,18` / `12,12,12`) | Match |

On fanout edits, Anneal's 12 workspace compiler misses plus the uncached
`ws-app` test binary match Cargo's 13 compiled units per worktree, while the 18
independent workspace crates hit cache across all three worktrees.

### Cancellation and warm-tree prune recovery

* **In-flight `SIGTERM`:** An active fanout build on `alpha` was interrupted
  after spawning 3 descendant processes (`returncode: 130`). Zero descendants
  survived, zero sandboxes were left behind, and zero store/claim lock files
  remained locked. Both `alpha` and peer `bravo` immediately passed in 2.096 s.
* **Warm-tree prune (`anneal cache gc --warm-max-age-days 0`):** Pruned all 15
  warm trees (`warm_trees: 15 -> 0`) while retaining 2,579 shared CAS blobs and
  829 action records. A subsequent leaf edit on `alpha` recovered in 2.518 s
  with 74 compiler cache hits (30 workspace test hits) and 1 miss.

## Conditions, hashes, and explicit gaps

Measured December 15, 2026 on macOS arm64 (14 logical CPUs, Python 3.13.13,
Nix toolchain manifest `daa169wpa3i04qdyz9ai3ln3p53ifmlh-anneal-toolchains.json`,
offline Cargo registry cache). Frozen release binaries:

* CLI (`target/release/anneal`): `89f99e6b3cd9e6503ae63452b2dc572ee7d4cadb784ef923e14f13034fa410fd`
* Wrapper (`target/release/anneal-rustc-wrapper`): `d434afb0c37d6719432c959fd1b34de335098f2d50cbb2a6b0f17a2fe6400a41`
* `cmark-0.31.1.tar.gz`: `3da93db5469c30588cfeb283d9d62edfc6ded9eb0edc10a4f5bbfb7d722ea802`
* `cmark-c2.patch`: `ce7ddb8270bd605ac29d42c156ac5d0ae036e2dd827f80944392025bece6fd25`
* `cmark-out-of-git.patch`: `2d8e79c669e4532f58ad743b53c0dabcffdee674ee7c729c6bd2e5221eb230ce`

### Explicit gaps

1. **`cmake` / `ctest` absent on host:** `cmake` was not installed on `PATH` on
   this host, so the post-setup native cmark verification used direct Nix `cc`
   compilation, linking, and bidirectional link-resolution execution rather
   than `cmake -S . -B build` and the 9-suite `ctest` runner. (All 9 upstream
   CTest equivalents still ran inside Anneal's managed graph.)
2. **Generated large Rust topology:** The Rust suite uses the deterministic
   multi-layer generator from `scripts/bench-large-edits.py` (32 local crates +
   34 real crates.io crates by default, scaled down from 96 crates to keep the
   acceptance check lightweight and timeboxed) rather than a third-party
   production Rust monorepo.
3. **Cross-worktree fanout swap cache reuse:** In `conflict_recover`, `bravo`
   switched to `alpha`'s earlier passing fanout tag (`acc-fan-alpha`) and
   verified cleanly, but observed 12 workspace compiler misses (same as fresh
   fanout edits) rather than cross-worktree workspace-crate cache hits.
4. **Scope of recovery & platform coverage:** Cancellation recovery exercised
   `SIGTERM` on macOS arm64. `SIGKILL`, sustained compiler-slot exhaustion
   under heavy concurrency, and Linux/Docker parity (covered separately for
   genrules by [`concurrent-recovery.md`](concurrent-recovery.md)) are outside
   this lightweight runner.

## Reproduction

Run inside `nix develop` (or with Python 3.11+ and the Nix toolchain manifest)
with the locked registry crates cached under `~/.cargo`:

```sh
python3 -m unittest -v scripts/test_accept_workspaces.py
python3 scripts/accept-workspaces.py --fetch --jsonl target/accept-workspaces/replay.jsonl
# Subsequent offline runs (tarball cached in target/accept-workspaces/tarballs/):
python3 scripts/accept-workspaces.py --jsonl target/accept-workspaces/replay.jsonl
```

Use `--binary target/debug/anneal` to exercise a frozen debug build,
`--suite cmark` or `--suite rust` to run one workspace independently, and
`--rust-crates 64 --rust-modules 15` to scale the Rust workspace up.
