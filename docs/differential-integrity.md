# Continuous Differential Integrity Testing

Anneal's differential integrity suite continuously exercises **reproducible seeded sequences** of realistic workspace edits, timestamp tricks, concurrent builds, corrupted/missing CAS blobs, corrupted action-cache entries, interrupted writes and process crashes, garbage collection, remote cache corruption, and misdeclared determinism — comparing every persistent regime against an **independent fresh cold hermetic oracle** at every step.

## Owned Components

| Component | Purpose |
|---|---|
| [`crates/anneal-cli/tests/integrity_differential.rs`](../crates/anneal-cli/tests/integrity_differential.rs) | Bounded Rust integration regression suite (`cargo test --locked -p anneal-cli --test integrity_differential`), runnable in CI on every PR and against any binary via `ANNEAL_DIFF_BIN`. |
| [`scripts/differential/model.py`](../scripts/differential/model.py) | Shared `SplitMix64` deterministic PRNG (golden vector `SplitMix64(101) = 0xd1024a5fad64d717`), synthetic multi-package workspace DAG (`genrule`, `out_dirs` trees, `tar_pkg`, `command_test`, misdeclared `flaky` target), seeded step planner, and JSON `ReproBundle` format. |
| [`scripts/differential/runner.py`](../scripts/differential/runner.py) | Continuous differential runner supporting bounded `--mode ci`, longer soak `--mode stress` (seed count and/or `--duration-secs`), exact `--mode replay`, live `anneal cache serve`, JSON reporting, automatic failure repro bundles, and bounded temporary disk cleanup. |
| [`scripts/differential/test_differential.py`](../scripts/differential/test_differential.py) | Fast stdlib `unittest` suite validating PRNG determinism, planner coverage, store fault helpers, repro round-trips, and CLI exit contracts. |

---

## Integrity Contract

Every step in a differential trace checks four invariants:

1. **Cold-oracle equivalence:** For each workspace state, a brand-new temporary workspace and local store (`--exec-mode hermetic`) produces the ground-truth observation: exit codes, JSON `ok`, exported `//app:bundle` bytes, packaged `//app:pkg` (`tar_pkg`) bytes, and `//app:check` per-action `test_exit`. Warm incremental local, shared-store checkouts (`A` and `B`), concurrent workers, and remote-cache regimes must match the cold oracle identically.
2. **Default local byte verification & self-healing:** Default local cache hits verify stored bytes (including leaf output blobs, upstream dependency blobs, `out_dirs` tree manifests and child blobs, and source blobs referenced through warm `digest-cache`). On corruption or missing blobs or corrupt action-cache entries, Anneal re-executes, rewrites/heals the corrupted store object so a follow-up build cleanly records a local cache hit (`executed == 0`, `local_hits >= 1`), and matches the cold oracle byte-for-byte.
3. **Zero false quarantine:** Self-healing corrupted/missing CAS blobs, corrupted action entries, orphaned temp debris, crashes, and concurrent deterministic builds must **never** record a false quarantine (`anneal cache quarantine --json` stays empty on deterministic stores).
4. **True-positive quarantine & sibling isolation:** Misdeclared determinism (`deterministic = True` on a nondeterministic action) is detected by `--recheck-cache` and `--cache-sample-percent 100` (with optional `--quarantine-family`), persists across `cache gc`, bypasses cache on subsequent runs, and never taints innocent deterministic sibling targets in the same store.

---

## Fault Matrix

| Category | Operations Exercised |
|---|---|
| **Realistic edits & timestamps** | Same-length edits with backdated mtimes (`1999-01-01`), mtime-only touches (verifying `executed == 0` local hit), tree-output edits, leaf-only partial invalidation, file add/delete + `BUILD` edits, failing test edits (`FAIL_TOKEN`), broken build edits, reversions to earlier states in history. |
| **CAS corruption & absence** | Leaf output blob overwrite / single-byte flip / truncation; upstream dependency blob corruption + downstream cache miss (cascading poisoning check); `out_dirs` tree child blob corruption; `anneal-tree-v1` tree manifest blob corruption; source input CAS blob corruption under warm `digest-cache`; deleted/missing CAS blobs. |
| **Action cache & local metadata** | Non-UTF-8, empty, and truncated/partial committed action-cache entries; corrupted `.anneal/local/digest-cache`; orphaned `.tmp.*` debris in `objects/` and `actions/`. |
| **Interrupted writes & crashes** | Deterministic crash injection via `ANNEAL_CRASH_AFTER=blob-put` and `ANNEAL_CRASH_AFTER=action-insert`; hard `SIGKILL` mid-flight on a running build; recovery + lock release + follow-up hit verification. |
| **Concurrency & shared store** | Concurrent cold/warm workers racing against a shared `--store-dir` (identical and mixed states, including mid-wave CAS corruption/deletion); concurrent same-workspace builds racing alongside a crash-injected peer. |
| **Remote cache & GC** | Live `anneal cache serve` read/write and read-only consumers, corrupted remote blob rejection and recovery, periodic `anneal cache gc` + `anneal cache stats`. |
| **Misdeclared determinism** | Nondeterministic `/dev/urandom` genrule marked `deterministic = True` alongside deterministic siblings; `--recheck-cache`, `--cache-sample-percent 100 --quarantine-family`, post-GC durability, input-edit family bypass, sibling self-heal without false quarantine. |

---

## Commands

### 1. Bounded CI commands (recommended to wire in `.github/workflows/ci.yml`)

In the `lint` job (fast, zero-build validation):

```sh
python3 -B -m unittest discover -s scripts/differential -p "test_*.py"
python3 -B scripts/differential/runner.py --validate-only
```

In the `test` job (macOS host and Linux sandbox container):

```sh
# Rust integration regression suite (also runs as part of `cargo test --locked --workspace`)
nix develop --command cargo test --offline --locked -j 2 -p anneal-cli --test integrity_differential

# Python bounded CI differential sweep (3 reproducible seeds, full fault coverage, ~20-30s)
nix develop --command python3 -B scripts/differential/runner.py \
  --mode ci \
  --anneal target/debug/anneal \
  --seeds 3 \
  --steps 14 \
  --ci-coverage \
  --max-temp-mb 128
```

### 2. Longer stress / soak command (nightly or manual `workflow_dispatch`)

Runs extended multi-seed traces with live `anneal cache serve`, concurrent waves, SIGKILL, crash injection, periodic GC, automatic failure repro bundles, and per-seed temporary cleanup:

```sh
nix develop --command python3 -B scripts/differential/runner.py \
  --mode stress \
  --anneal target/debug/anneal \
  --seed 1000 \
  --seeds 20 \
  --steps 25 \
  --concurrency 4 \
  --remote-cache \
  --max-temp-mb 256 \
  --repro-dir target/differential-repros \
  --json-out target/differential-stress.json
```

For time-boxed soaking (e.g., 10 minutes), add `--duration-secs 600` (seeds increment deterministically until the budget expires, cleaning up every seed's temporary sandbox immediately upon completion).

### 3. Reproducing any failure

- **Python repro bundle:** Every failure prints a one-line replay command:
  ```sh
  python3 -B scripts/differential/runner.py --mode replay \
    --anneal target/debug/anneal \
    --repro target/differential-repros/repro-seed-101-step-3-oracle_divergence.json
  ```
- **Python exact seed replay:**
  ```sh
  python3 -B scripts/differential/runner.py --mode replay \
    --anneal target/debug/anneal \
    --seed 101 --steps 4 --ci-coverage
  ```
- **Rust exact seed replay (or alternate binary):**
  ```sh
  ANNEAL_DIFF_SEED=101 nix develop --command cargo test --offline --locked -j 2 \
    -p anneal-cli --test integrity_differential \
    seeded_differential_edits_faults_and_oracle_equivalence -- --nocapture

  # Run the Rust suite against a specific binary (e.g., frozen baseline):
  ANNEAL_DIFF_BIN="$PWD/target/assurance/anneal" nix develop --command \
    cargo test --offline --locked -j 2 -p anneal-cli --test integrity_differential
  ```

---

## Baseline Findings (`target/assurance/anneal`)

Exercising the frozen baseline binary `target/assurance/anneal` immediately exposed six distinct local-integrity bugs (while non-corruption edits, timestamp tricks, missing-blob recovery, crash injection, concurrent shared-store waves, GC, and misdeclared-determinism quarantine passed with zero false positives):

1. **Silent corrupted leaf CAS blob served as local hit** (`seed=101 step=3 op=corrupt_leaf_blob`):
   Baseline returned exit `0` with `executed=0, local_hits=3` and exported truncated/corrupted bytes instead of verifying and re-executing. Even forcing `--recheck-cache` failed with `corrupt CAS blob ...: SHA-256 mismatch, rebuild in a clean store` because `Cas::put` skipped overwriting an existing corrupt blob.
2. **Cascading cache poisoning from corrupted upstream CAS blob** (`seed=101 step=4 op=corrupt_upstream_blob_downstream_miss`):
   When `//lib:core`'s cached CAS blob was corrupted and `//app:bundle` missed due to an edit, `//lib:core` served the poisoned bytes into `//app:bundle`, which then cached the poisoned output permanently under a clean action key.
3. **Unverified `out_dirs` tree child blob corruption** (`seed=101 step=5 op=corrupt_tree_child_blob`):
   Corrupting a child file blob inside `//assets:tree`'s `dist/` tree silently poisoned downstream `//app:bundle` outputs.
4. **Warm `digest-cache` serving corrupted source CAS blob** (`seed=101 step=6 op=corrupt_source_blob_warm_digest_cache`):
   With action entries cleared and `digest-cache` warm, `Cas::ingest_file` checked only blob existence (`cas.has`), feeding the corrupted source blob into the sandbox.
5. **Corrupt `anneal-tree-v1` manifest blob bricks subsequent builds** (`seed=202 step=1 op=corrupt_tree_manifest_blob`):
   Corrupting a tree manifest blob caused exit `2` across every subsequent build until the upstream tree's inputs changed.
6. **Corrupt or empty action-cache entry crashes build instead of self-healing** (`seed=101 step=8 op=corrupt_action_entry`, `seed=202 step=11`):
   Non-UTF-8 or empty committed action-cache entries exited with code `2` (`I/O error: stream did not contain valid UTF-8` / `empty cache entry`) instead of discarding and re-executing.

Reproduce the baseline findings deterministically:

```sh
python3 -B scripts/differential/runner.py --mode replay \
  --anneal target/assurance/anneal --seed 101 --steps 9 --ci-coverage --continue-on-failure

python3 -B scripts/differential/runner.py --mode replay \
  --anneal target/assurance/anneal --seed 202 --steps 12 --continue-on-failure
```

---

## Bounded Disk & Cleanup Guarantees

- Every cold oracle invocation runs in its own ephemeral `TemporaryDirectory` / `tempfile::TempDir` created and deleted within that single step.
- Every seed runs in a dedicated temporary sandbox destroyed immediately upon seed completion (so a 100-seed stress run uses only one seed's peak disk — typically `< 200 KiB` for the synthetic multi-package DAG).
- `--max-temp-mb` enforces an explicit per-seed disk ceiling (default `256 MiB`, recommended `128 MiB` in CI) and fails fast if temp usage ever spikes unexpectedly.
- Live `anneal cache serve` subprocesses are scoped with RAII / context-manager `Drop`/`__exit__` handlers sending `SIGTERM` (with `SIGKILL` fallback) and cleaning up server directories automatically.
