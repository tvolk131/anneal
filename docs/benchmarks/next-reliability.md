# Multi-workspace Cargo reliability, retention and integrity study

A bounded, repeatable offline regression study of the real `anneal` CLI running
up to three concurrent 3-crate Cargo workspaces (`corelib` → `fmtlib` → `appbin`)
against one isolated disposable store under a hard 750 MiB scratch cap. All runs
below are **local-only** measurements on Darwin arm64 (macOS Seatbelt
`loud-best-effort`) inside the Nix development shell using debug builds — no
physical-host or cross-machine claims are made.

## What this covers beyond `scripts/soak` and wave studies

- **Concurrent multi-workspace real Cargo:** up to 3 workspaces execute
  simultaneously against one shared store under `--machine-jobs 2 --jobs 1`
  (incremental developer loop with upstream/leaf edits and selected test
  checkpoints, mid-Cargo `SIGKILL`/`SIGTERM` interruption with immediate
  restart, and concurrent peer `anneal test` with auto-GC contention).
- **Independent cold oracle:** every workspace revision is checked against an
  independent offline native `cargo run --offline --locked` / `cargo test`
  invocation (with isolated `CARGO_TARGET_DIR`) plus a fresh-store
  `anneal run --exec-mode hermetic` check.
- **Cross-workspace GC vs warm baselines:** Workspace B runs `cache gc --max-bytes 0`
  on the shared store while Workspace A holds local warm trees, then Workspace A
  edits and rebuilds incrementally.
- **Corrupt-blob GC and integrity probes:** bit-flipping CAS output blobs on
  both rebuilt and unrebuilt entries, corrupting snapshot manifest blobs,
  corrupting action entries and warm manifests/trees, and checking quarantine
  durability alongside leftover active entries under zero-budget GC.
- **Stale records and crash debris:** corrupt active action files, aged vs fresh
  action/CAS staging files with symlink sentinels, empty abandoned tree staging
  directories, dormant producer claims, and read-only (`0555`) subdirectories
  left inside orphaned sandboxes.

## Baseline vs candidate evidence

| Run | Binary (sha256 prefix) | Mode / seed | Wall | Rounds / conc. | Interrupts (KILL/TERM, missed) | Cold oracle checks | Peak root disk | Result |
|---|---|---|---:|---|---|---:|---:|---|
| [baseline](history.zip "ZIP member next-reliability-baseline.json") | `target/next/before/anneal` (`ca470983af238eb7`) | standard / 1 | 140.52 s | 6 / 3 | 3 / 3 (0 missed) | 31 | 8.31 MiB | **fail** (5 store bugs) |
| [candidate](history.zip "ZIP member next-reliability-candidate.json") | `target/debug/anneal` (`a1fc3dcffc96b0be`) | standard / 1 | 205.57 s | 6 / 3 | 3 / 3 (0 missed) | 31 | 8.59 MiB | **pass** (0 failures) |
| [candidate seed 2](history.zip "ZIP member next-reliability-candidate-seed2.json") | `target/debug/anneal` (`a1fc3dcffc96b0be`) | quick / 2 | 111.51 s | 2 / 3 | 1 / 1 (0 missed) | 14 | 2.48 MiB | **pass** (0 failures) |

Notes on both baseline and candidate sustained runs:

- Every `SIGKILL` (`scope: group` and `scope: cli`) landed mid-Cargo with an
  active `cargo-writers` lock still held after CLI exit (`writer_after=true`),
  and every immediate first-attempt recovery succeeded and matched the
  independent cold oracle.
- Every `SIGTERM` drained in ≤ 0.13 s with zero surviving process groups and
  zero locked `cargo-writers` or claim files.
- Peak disposable scratch stayed under 9 MiB (hard cap: 750 MiB). Zero-budget
  final cleanup returned evictable store bytes to `0 B`, subsequent rebuilds
  re-executed cleanly matching the cold oracle, and all disposable roots were
  removed (`root_removed: true`).

## Verified store issues found and fixed

All five baseline failures were verified in `crates/anneal-store/src/` and fixed
without touching the executor, `claims.rs`, or `warm.rs`:

1. **Corrupt CAS output or snapshot manifest blobs wedged GC (`crates/anneal-store/src/gc.rs`):**
   - *Baseline:* `tree_children()` called `cas.open_blob(digest)?` and `gc_inner()`
     called `SnapshotStore::manifest_referenced_blobs(cas, &s.manifest)?` without
     catching `anneal_cas::is_corruption(&e)`. A single damaged regular blob in
     any action or snapshot caused `anneal cache gc --dry-run`, `cache gc --max-bytes 0`,
     and `try_maintain()` to abort with `corrupt CAS blob ...: SHA-256 mismatch`.
   - *Fix:* treat typed `CorruptionError` during tree/snapshot reference marking
     as having no extractable children so GC and automatic maintenance continue
     and can evict damaged entries, while still aborting before sweep on genuine
     I/O errors or symlink/structural tampering.
2. **Stale corrupt and quarantined active action entries survived GC (`crates/anneal-store/src/action_cache.rs`, `gc.rs`):**
   - *Baseline:* `list_entries()` skipped unparseable/corrupt action entries and
     any leftover active file whose key was durably quarantined, so even
     `cache gc --max-bytes 0` never cleaned them.
   - *Fix:* added `ActionCache::list_entries_for_gc()` and `remove_regular_entry()`
     to identify and sweep regular corrupt/superseded active entry files under
     the shard lock (previewed in `--dry-run`, never removing quarantine records
     or symlinks).
3. **Aged abandoned action-cache staging files survived GC (`crates/anneal-store/src/action_cache.rs`, `gc.rs`):**
   - *Baseline:* `publish_record()` used generic `.tmp.<rand>` names and GC only
     reclaimed aged staging files under `store/objects/`, leaving crashed
     `actions/` staging files forever.
   - *Fix:* standardized `publish_record()` on exclusive `.tmp.<pid>.<nonce>`
     names matching `assurance.rs`, `challenge.rs`, `progress.rs`, and
     `anneal-cas`, and swept regular `.tmp.<pid>.<nonce>` files ≥ 24 h old in
     real action shard trees through `sweep_staging_file()`.
4. **Empty abandoned tree staging envelopes survived GC (`crates/anneal-store/src/trees.rs`):**
   - *Baseline:* a crash after `fs::rename(stage, &dest)` left an empty
     `store/trees/.tmp-XXXXXX` directory that `sweep_tree_mounts()` ignored.
   - *Fix:* attempt non-recursive `fs::remove_dir()` on `.tmp-XXXXXX` envelopes
     when `view` is absent, reclaiming empty staging dirs without disturbing
     non-empty foreign directories such as `.tmp-backup/keep`.
5. **Read-only (`0555`) subdirectories inside orphaned sandboxes survived boot recovery (`crates/anneal-store/src/lib.rs`, `gc.rs`):**
   - *Baseline:* `Store::recover()` silently ignored `PermissionDenied` from
     `fs::remove_dir_all()` on orphaned sandboxes containing `0555` subdirs.
   - *Fix:* added `remove_dir_all_resilient()` which retries after relaxing
     `u+rwx` strictly on real directories (`symlink_metadata().is_dir()`, never
     following symlinks) for boot recovery and warm tree pruning.

### Snapshot reference handling

The measured candidate caught hash failures at the GC call site. The
integrated implementation handles them in
[`SnapshotStore::manifest_referenced_blobs`](../../crates/anneal-snapshot/src/lib.rs)
so every caller gets an empty reference list for missing or corrupt manifests.
The regression test also replaces a blob with a directory and verifies that a
filesystem error still stops the mark phase.

## Repeatable offline commands

```sh
# 1. Offline harness unit tests (stdlib only, no binary, no network):
python3 -m unittest -v scripts/next-reliability/test_reliability.py

# 2. Store reliability regression tests (offline):
nix develop --command cargo test --locked --offline -j2 -p anneal-store

# 3. Full bounded multi-workspace Cargo reliability study (<= 750 MiB, <= 3 workspaces):
source target/field/nix-shell.sh
python3 scripts/next-reliability/study.py \
  --anneal target/debug/anneal --mode standard --seed 1 \
  --parent target/next/reliability --json-out docs/benchmarks/next-reliability-candidate.json

# 4. Existing soak smoke gate (regression check):
source target/field/nix-shell.sh
python3 scripts/soak/soak.py \
  --anneal target/debug/anneal --mode smoke --seed 1 --parent target/next/reliability
```

## Safety bounds and limitations

- **Isolation & caps:** every file written or removed lives under one fresh
  `mkdtemp` root inside `--parent` (`target/next/reliability`), enforced by
  `_inside()` and unit-tested. Config validation rejects `scratch_cap > 750 MiB`
  and `concurrency > 3`. Signals target only harness-owned sessions; every
  child process group is terminated in `finally`.
- **Local-only scope:** measured on one local Darwin arm64 developer machine
  with debug binaries under macOS Seatbelt (`loud-best-effort`). Results do not
  establish Linux namespace enforcement, multi-host remote caching, or physical
  host durability under power loss.
- **macOS Cargo rebuild divergence:** on macOS, re-executing `cargo_workspace build`
  in a new sandbox path after corrupting `target/debug/appbin` produces distinct
  Mach-O bytes, triggering Anneal's conflict quarantine on the first rebuild
  (refusing to serve corrupt bytes) and succeeding cleanly on immediate retry
  matching the cold oracle. Deterministic genrule outputs heal in place on the
  first attempt and serve verified local hits thereafter.
- **Simulated aging:** 24-hour automatic GC stamps and grace periods are
  exercised by backdating mtimes inside the harness-owned disposable store.
