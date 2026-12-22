# Performance & Production Assurance Benchmarks

> **Status:** Reproducible local end-to-end assurance and shared-CAS concurrency measurements on `macOS-27.2.1-arm64-arm-64bit-Mach-O` using `<repo>/target/determinism/anneal` (`anneal 0.0.0`). [Sanitized records](assurance.jsonl) and [summary](preflight.zip "ZIP member assurance-summary.json").

Harness: [scripts/bench-assurance/run.py](../../scripts/bench-assurance/run.py) (offline unit tests: [scripts/bench-assurance/test_bench_assurance.py](../../scripts/bench-assurance/test_bench_assurance.py)).

This frozen build predates admission controls. See the [integrated measurements](assurance-candidate.md) for validation and sampling.

## Environment and measured binary

| Component | Observed value |
| --- | --- |
| Host | `macOS-27.2.1-arm64-arm-64bit-Mach-O` (`arm64`, 14 CPUs) |
| Host load average (preflight) | `24.15 / 18.92 / 29.69` |
| Anneal binary | `<repo>/target/determinism/anneal` (`anneal 0.0.0`) |
| Anneal binary SHA-256 | `cb7c45b977ae9b6aa4db509af7094162d8806d2fb0feb065a9c1a862d68edd61` |
| `anneal-rustc-wrapper` SHA-256 | `344d2ca2e079509b0837fae0a4c7dee81dfcc0b0f039ac9350630abfe5dc2024` |
| Nix toolchain manifest | `5rbkp94lkcnj0z6iwhzzpzy3l3l372wp-anneal-toolchains.json` (SHA-256 `87bf77241a272156…`) |
| Toolchain binaries | ar: `LLVM (http://llvm.org/):`; cc: `clang version 21.1.8`; git: `git version 2.54.0`; python3: `Python 3.13.13` |
| Workload bounds | workers `[1, 3, 6]`, payload `512 KiB`, scratch cap `1536 MiB`, largest scratch sample between builds `5.52 MiB`, total wall `78.95 s` |

## Preflight capability matrix (no silent skipping)

Every assurance flag is empirically probed against `--help` and a real workspace build before benchmarking. Unsupported flags are explicitly recorded with exit code and diagnostic output (and fail non-zero when `--require-candidate-flags` is set).

| Capability | Status | `--help` | Probe rc | Preflight finding |
| --- | --- | --- | ---: | --- |
| `baseline` | **SUPPORTED** | yes | 0 | Baseline cold + warm build succeeded |
| `recheck_cache` | **SUPPORTED** | yes | 0 | Verified `--recheck-cache` advertised in --help and re-executed cached target cold (executed=1, local_hits=0) |
| `cache_sample_percent` | **UNSUPPORTED** | no | 2 | `--cache-sample-percent` unsupported by binary (help=False, rc=2): error: unexpected argument '--cache-sample-percent' found \| Usage: anneal --store-dir <DIR\|local> <COMMAND> \| For more information, try '--help'. |
| `local_assurance_validated` | **UNSUPPORTED** | no | 2 | `--local-assurance validated` unsupported by binary (help=False, rc=2): error: unexpected argument '--local-assurance' found \| Usage: anneal --store-dir <DIR\|local> <COMMAND> \| For more information, try '--help'. |

## Fresh cold control verification baseline

Every build variant is independently built cold in an isolated workspace and isolated store to establish ground-truth output SHA-256 digests and execution counts.

| Control variant | Target | Cold wall | Executed / Hits | Count check | Outputs captured |
| --- | --- | ---: | ---: | --- | ---: |
| `base` | `//:bundle` | 621.6 ms | 14 / 0 | pass | 2 |
| `cutoff_base` | `//:cutoff_bundle` | 600.3 ms | 7 / 0 | pass | 2 |
| `cutoff_changed_r1` | `//:cutoff_bundle` | 552.9 ms | 7 / 0 | pass | 2 |
| `disjoint_mod0` | `//:bundle` | 700.9 ms | 14 / 0 | pass | 2 |
| `disjoint_mod1` | `//:bundle` | 608.5 ms | 14 / 0 | pass | 2 |
| `disjoint_mod2` | `//:bundle` | 710.7 ms | 14 / 0 | pass | 2 |
| `disjoint_mod3` | `//:bundle` | 588.8 ms | 14 / 0 | pass | 2 |
| `disjoint_mod4` | `//:bundle` | 1307.7 ms | 14 / 0 | pass | 2 |
| `disjoint_mod5` | `//:bundle` | 1786.5 ms | 14 / 0 | pass | 2 |
| `leaf_mod0_r1` | `//:bundle` | 641.0 ms | 14 / 0 | pass | 2 |
| `shared_r1` | `//:bundle` | 636.2 ms | 14 / 0 | pass | 2 |

## Single-worker lifecycle, early cutoff, and `--recheck-cache` overhead

Offline 14-action C+Python build DAG (`//:bundle`) and 7-action early-cutoff DAG (`//:cutoff_bundle`: 1 `deterministic = False` upstream emitting volatile runtime stderr telemetry + canonical outputs feeding 6 `deterministic = True` downstream C/link actions).

| Phase | Rounds (Pass) | Median wall (min–max) | Executed / Hits (Expected) | Control match | Peak RSS | Store phys | Claims | Quarantined |
| --- | ---: | ---: | ---: | --- | ---: | ---: | ---: | ---: |
| `cold` | 4/4 | 758.3 ms (649.6–1222.2) | 14 / 0 (14/0) | 4/4 digest, 4/4 count | 59.6 MiB | 1.29 MiB | 14 | 0 |
| `warm_noop` | 4/4 | 74.3 ms (44.2–116.2) | 0 / 14 (0/14) | 4/4 digest, 4/4 count | 23.1 MiB | 1.29 MiB | 14 | 0 |
| `recheck_cache` | 4/4 | 801.7 ms (552.5–1143.7) | 14 / 0 (14/0) | 4/4 digest, 4/4 count | 59.5 MiB | 1.29 MiB | 14 | 0 |
| `edit_leaf` | 4/4 | 589.7 ms (571.1–692.5) | 4 / 10 (4/10) | 4/4 digest, 4/4 count | 59.5 MiB | 1.88 MiB | 18 | 0 |
| `edit_shared` | 4/4 | 742.6 ms (685.2–1040.1) | 14 / 0 (14/0) | 4/4 digest, 4/4 count | 59.7 MiB | 3.12 MiB | 32 | 0 |
| `nondet_cutoff_cold` | 4/4 | 663.4 ms (640.6–768.7) | 7 / 0 (7/0) | 4/4 digest, 4/4 count | 59.3 MiB | 3.71 MiB | 38 | 0 |
| `nondet_cutoff_stable` | 4/4 | 117.6 ms (103.6–129.7) | 1 / 6 (1/6) | 4/4 digest, 4/4 count | 22.4 MiB | 3.71 MiB | 38 | 0 |
| `nondet_cutoff_changed` | 4/4 | 653.0 ms (594.6–726.2) | 7 / 0 (7/0) | 4/4 digest, 4/4 count | 59.3 MiB | 4.27 MiB | 44 | 0 |

### Single-worker derived ratios

- **Warm no-op vs cold speedup:** `10.20x`
- **`--recheck-cache` overhead vs `warm_noop`:** `+727.4 ms` (`10.79x` warm latency)
- **`--recheck-cache` vs `cold`:** `+43.4 ms` (`+5.7%`)
- **Localized leaf edit (`4/14` actions rebuilt) vs `cold`:** `77.8%` of cold wall time
- **Nondeterministic upstream early-cutoff savings (`nondet_cutoff_stable` vs `nondet_cutoff_cold`):** `-545.8 ms` (`-82.3%`; changed-spec negative control is `5.55x` stable)

## Candidate assurance modes (`--cache-sample-percent` & `--local-assurance validated`)

### `--cache-sample-percent`

- **Status:** `UNSUPPORTED` on measured binary (probe rc=`2`). Reason: `--cache-sample-percent` unsupported by binary (help=False, rc=2): error: unexpected argument '--cache-sample-percent' found | Usage: anneal --store-dir <DIR|local> <COMMAND> | For more information, try '--help'.
- **Candidate gate:** Re-run with `--require-cache-sample-percent` against a candidate binary to benchmark `10,25,100`% sweeps without silent skipping.

### `--local-assurance validated`

- **Status:** `UNSUPPORTED` on measured binary. Reason: `--local-assurance validated` unsupported by binary (help=False, rc=2): error: unexpected argument '--local-assurance' found | Usage: anneal --store-dir <DIR|local> <COMMAND> | For more information, try '--help'.
- **Candidate gate:** Re-run with `--require-local-assurance-validated` against a candidate binary to measure admission and hashing overhead and tamper detection.

## Shared-CAS concurrency over independent workspaces (1 / 3 / 6 workers)

Independent git workspaces (`ws_0..ws_{W-1}`), each with its own `.anneal/local/`, sharing one `--store-dir` CAS and launched simultaneously behind a synchronized barrier.

| Scenario | Workers | Rounds (All OK) | Makespan median (min–max) | Worker median / max | Throughput | Total exec / hits | Exec amp | Sum `wait4` / Live RSS | Store phys | Claims | Control match |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| `concurrent_cold_identical` | 1 | 3/3 | 898.8 ms (698.1–1060.4) | 885.0 / 885.0 ms | 1.11 b/s | 14 / 0 | **1.00x** | 59.6 / 125.8 MiB | 1.29 MiB | 14 | 3/3 digest, 3/3 count |
| `concurrent_cold_identical` | 3 | 3/3 | 1102.8 ms (832.0–1444.6) | 1072.5 / 1083.2 ms | 2.72 b/s | 14 / 28 | **1.00x** | 123.3 / 174.7 MiB | 1.29 MiB | 14 | 3/3 digest, 3/3 count |
| `concurrent_cold_identical` | 6 | 3/3 | 800.0 ms (784.5–1251.3) | 749.9 / 768.3 ms | 7.50 b/s | 14 / 70 | **1.00x** | 219.8 / 334.7 MiB | 1.29 MiB | 14 | 3/3 digest, 3/3 count |
| `concurrent_warm_noop` | 1 | 3/3 | 64.3 ms (61.0–71.1) | 49.9 / 49.9 ms | 15.55 b/s | 0 / 14 | **0.00x** | 23.1 / 17.3 MiB | 1.29 MiB | 14 | 3/3 digest, 3/3 count |
| `concurrent_warm_noop` | 3 | 3/3 | 80.0 ms (77.2–86.9) | 60.7 / 64.4 ms | 37.52 b/s | 0 / 42 | **0.00x** | 69.3 / 58.7 MiB | 1.29 MiB | 14 | 3/3 digest, 3/3 count |
| `concurrent_warm_noop` | 6 | 3/3 | 179.7 ms (90.4–393.1) | 131.0 / 148.2 ms | 33.38 b/s | 0 / 84 | **0.00x** | 138.6 / 105.1 MiB | 1.29 MiB | 14 | 3/3 digest, 3/3 count |
| `concurrent_disjoint_edits` | 1 | 3/3 | 554.8 ms (529.0–739.4) | 541.4 / 541.4 ms | 1.80 b/s | 4 / 10 | **1.00x** | 59.6 / 85.6 MiB | 2.46 MiB | 24 | 3/3 digest, 3/3 count |
| `concurrent_disjoint_edits` | 3 | 3/3 | 598.6 ms (595.1–609.7) | 551.9 / 577.9 ms | 5.01 b/s | 12 / 30 | **3.00x** | 178.3 / 196.9 MiB | 3.63 MiB | 32 | 3/3 digest, 3/3 count |
| `concurrent_disjoint_edits` | 6 | 3/3 | 799.9 ms (747.2–829.8) | 747.1 / 777.3 ms | 7.50 b/s | 24 / 60 | **6.00x** | 356.9 / 505.2 MiB | 5.39 MiB | 44 | 3/3 digest, 3/3 count |
| `concurrent_nondet_cutoff` | 1 | 3/3 | 121.7 ms (120.3–129.5) | 109.9 / 109.9 ms | 8.22 b/s | 1 / 6 | **1.00x** | 22.2 / 24.1 MiB | 1.88 MiB | 20 | 3/3 digest, 3/3 count |
| `concurrent_nondet_cutoff` | 3 | 3/3 | 136.9 ms (131.3–139.2) | 120.4 / 120.8 ms | 21.91 b/s | 3 / 18 | **3.00x** | 65.5 / 76.9 MiB | 1.88 MiB | 20 | 3/3 digest, 3/3 count |
| `concurrent_nondet_cutoff` | 6 | 3/3 | 175.4 ms (174.7–197.1) | 136.9 / 160.3 ms | 34.21 b/s | 6 / 36 | **6.00x** | 130.6 / 145.4 MiB | 1.88 MiB | 20 | 3/3 digest, 3/3 count |
| `concurrent_recheck_cache` | 1 | 3/3 | 753.8 ms (699.8–804.5) | 742.9 / 742.9 ms | 1.33 b/s | 14 / 0 | **1.00x** | 59.6 / 133.4 MiB | 1.29 MiB | 14 | 3/3 digest, 3/3 count |
| `concurrent_recheck_cache` | 3 | 3/3 | 999.8 ms (864.6–1030.8) | 895.7 / 982.8 ms | 3.00 b/s | 42 / 0 | **3.00x** | 178.7 / 460.6 MiB | 1.29 MiB | 14 | 3/3 digest, 3/3 count |
| `concurrent_recheck_cache` | 6 | 3/3 | 1424.2 ms (1297.6–1724.3) | 1272.8 / 1380.8 ms | 4.21 b/s | 84 / 0 | **6.00x** | 357.4 / 811.7 MiB | 1.29 MiB | 14 | 3/3 digest, 3/3 count |

### Concurrency scaling ratios relative to 1 worker

| Scenario | 3w makespan vs 1w | 6w makespan vs 1w | 6w worker-lat vs 1w | 6w exec amp |
| --- | ---: | ---: | ---: | ---: |
| `concurrent_cold_identical` | 1.23x | 0.89x | 0.85x | 1.00x |
| `concurrent_warm_noop` | 1.24x | 2.80x | 2.62x | 0.00x |
| `concurrent_disjoint_edits` | 1.08x | 1.44x | 1.38x | 6.00x |
| `concurrent_nondet_cutoff` | 1.12x | 1.44x | 1.25x | 6.00x |
| `concurrent_recheck_cache` | 1.33x | 1.89x | 1.71x | 6.00x |

## Operational assurance & storage hygiene probes

### 1. Misdeclared nondeterministic target & durable quarantine

- Cold cache seed succeeded: `True`; warm pre-recheck hit served: `True`
- `--recheck-cache` detected conflict and failed closed: `True` (rc=`2`)
- Durable quarantine entries recorded (`anneal cache quarantine --json`): `1`
- Subsequent normal build refused cached hit and ran cold: `True`

### 2. Silent 1-byte size-preserving CAS bit-flip integrity

| Mode | Blob tampered | Build rc | Executed / Hits | Detected or repaired | Served corrupted hit |
| --- | --- | ---: | ---: | --- | --- |
| `default` (`Verify::Stats`) | `ceeee01059a7d3f8…` → `115ed62816085964…` | 0 | 0 / 14 | `False` | **`True`** |
| `--local-assurance validated` | UNSUPPORTED | n/a | n/a | n/a | n/a (`--local-assurance validated` unsupported by binary (help=False, rc=2): error: unexpected argument '--local-assurance' found | Usage: anneal --store-dir <DIR|local> <COMMAND> | For more information, try '--help'.) |

### 3. `store/claims/` accumulation & `anneal cache gc` reclamation

| Snapshot | `claims/` files | Actions | Blobs | Store logical | Store physical | GC wall |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Before GC (base + 5 leaf edits) | 34 | 34 | 57 | 3.91 MiB | 4.22 MiB | n/a |
| After `anneal cache gc` | 0 | 34 | 42 | 3.90 MiB | 4.16 MiB | 16.5 ms |
| After `anneal cache gc --max-bytes 2M` | 0 | 12 | 15 | 1.65 MiB | 1.75 MiB | 27.8 ms |

## Hard operational issues & measured recommendations

### 1. [HIGH] `--recheck-cache` bypasses cross-workspace coalescing and causes W× stampede under concurrency

- **Measured evidence:** Single-worker `--recheck-cache` costs 10.79x warm no-op latency (+727.4 ms) because it cold-rebuilds every cacheable product. Worse, at 6 concurrent workspaces on a shared CAS, normal cold builds coalesce via `ProducerClaim` to 1.00x work (800.0 ms makespan), whereas `--recheck-cache` bypasses `lookup_or_claim` and amplifies execution to 6.00x (1424.2 ms makespan).
- **Operational recommendation:** Never enable blanket `--recheck-cache` across concurrent developer or agent worktrees. Use probabilistic `--cache-sample-percent` (e.g., 5–10% on warm loops) or run full `--recheck-cache` on a single serialized canary worker per store.

### 2. [HIGH] Default `Verify::Stats` silently serves 1-byte size-preserving CAS corruption as a cache hit

- **Measured evidence:** Flipping 1 byte inside cached `bundle.bin` (`ceeee01059a7d3f8` -> `115ed62816085964`) while preserving `st_size` produced a green cache hit (`executed=0, local_hits=14`) with corrupted bytes intact on disk. Candidate `--local-assurance validated` is NOT supported on this binary, leaving no built-in use-time SHA-256 read verification path.
- **Operational recommendation:** Use `--local-assurance validated` with prior replay evidence and use-time hashing for release, promotion, and shared-CI runners where local disk or NFS corruption must fail closed; keep fast `Verify::Stats` for interactive dev loops paired with periodic sampled rechecks.

### 3. [INFO] Shared-CAS cold stampede coalescing at 6 workers achieves 1.00x execution amplification

- **Measured evidence:** 6 simultaneous independent workspaces on an empty shared CAS executed a median of 14 actions total (vs 84 naive uncoalesced), completing in 800.0 ms with 3/3 rounds matching fresh cold controls across all 6 workers.
- **Operational recommendation:** Share one `--store-dir` across concurrent agent/developer worktrees and set `--machine-jobs` to bound peak compiler concurrency and RSS during disjoint edits.

### 4. [INFO] Content-based early cutoff eliminates 82.3% latency behind uncached nondeterministic upstreams

- **Measured evidence:** Marking volatile upstream generators `deterministic = False` while emitting canonical outputs re-executed only the 1 uncached upstream and served all 6 downstream C/link targets from cache (saving 545.8 ms), while still rebuilding all 7 actions when the logical spec changed.
- **Operational recommendation:** Quarantine unavoidable host/clock/API inputs into tiny `deterministic = False` upstream normalizer actions that emit canonical sorted outputs, keeping heavy downstream compile graphs `deterministic = True` and cacheable.

### 5. [MEDIUM] Unbounded `store/claims/` inode accumulation unless exclusive `anneal cache gc` runs periodically

- **Measured evidence:** After 6 builds (base + 5 leaf edits), `store/claims/` retained 34 zero-byte lock files (`store` logical 3.91 MiB / physical 4.22 MiB). Running `anneal cache gc` swept claims to 0 files in 16.5 ms; `--max-bytes 2M` trimmed store to 1.65 MiB logical (12 actions, 15 blobs).
- **Operational recommendation:** Schedule periodic `anneal cache gc --max-bytes <budget>` during quiet windows (or configure `--auto-gc-max-bytes`) on long-lived shared stores so `claims/` inodes and superseded edit blobs do not accumulate indefinitely.

### 6. [INFO] Candidate assurance flags explicitly reported as unsupported on frozen baseline binary

- **Measured evidence:** Preflight probed `--cache-sample-percent`, `--local-assurance validated` against the measured binary and confirmed non-zero rejection; no candidate mode was silently skipped or faked.
- **Operational recommendation:** Re-run this exact harness against candidate builds with `--require-candidate-flags` to enforce capability presence and capture paired baseline-vs-candidate deltas.

## Disk & memory pressure summary

| Metric | Observed value |
| --- | --- |
| Hard scratch cap | `1536 MiB` (<= 2048 MiB) |
| Observed peak scratch usage | `5.52 MiB` |
| Peak shared-CAS physical usage | `5.39 MiB` |
| Peak single-worker RSS (`wait4`) | `59.73 MiB` |
| Peak sampled concurrent aggregate RSS (up to 6w) | `905.33 MiB` |
| Peak sum of per-worker `wait4` max RSS (6w) | `357.53 MiB` |
| Total end-to-end runtime | `78.95 s` |

## Reproduce

Run from the Anneal repository root inside `nix develop`:

```sh
# Offline unit & schema tests (no network, no Rust builds)
nix develop --command python3 -B -m unittest discover -s scripts/bench-assurance -p 'test_*.py'

# Preflight capability probe on frozen baseline binary
nix develop --command python3 -B scripts/bench-assurance/run.py --anneal target/determinism/anneal --preflight-only

# Full end-to-end measurement suite on frozen baseline binary
nix develop --command python3 -B scripts/bench-assurance/run.py --anneal target/determinism/anneal --workers 1,3,6 --single-rounds 4 --concurrency-rounds 3 --jsonl docs/benchmarks/assurance.jsonl --summary-json docs/benchmarks/assurance-summary.json --report-md docs/benchmarks/assurance.md

nix develop --command cargo build --locked -p anneal-cli -p anneal-rustc-wrapper
# Strict candidate verification (fails non-zero if --cache-sample-percent or --local-assurance validated is absent)
nix develop --command python3 -B scripts/bench-assurance/run.py --anneal target/debug/anneal --require-candidate-flags --workers 1,3,6 --single-rounds 4 --concurrency-rounds 3 --sample-percents 10,25,100 --sample-rounds 5 --jsonl docs/benchmarks/assurance-candidate.jsonl --summary-json docs/benchmarks/assurance-candidate-summary.json --report-md docs/benchmarks/assurance-candidate.md
```
