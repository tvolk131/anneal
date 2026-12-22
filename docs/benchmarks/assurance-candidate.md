# Performance & Production Assurance Benchmarks

> **Status:** Reproducible local end-to-end assurance and shared-CAS concurrency measurements on `macOS-27.2.1-arm64-arm-64bit-Mach-O` using `<repo>/target/assurance/anneal` (`anneal 0.0.0`). [Sanitized records](assurance-candidate.jsonl) and [summary](preflight.zip "ZIP member assurance-candidate-summary.json").

Harness: [scripts/bench-assurance/run.py](../../scripts/bench-assurance/run.py) (offline unit tests: [scripts/bench-assurance/test_bench_assurance.py](../../scripts/bench-assurance/test_bench_assurance.py)).

This run exercised the integrated CLI. The [earlier baseline](assurance.md) predates admission controls. Each table compares modes in this run. Host load and the small sample count limit latency comparisons.

## Environment and measured binary

| Component | Observed value |
| --- | --- |
| Host | `macOS-27.2.1-arm64-arm-64bit-Mach-O` (`arm64`, 14 CPUs) |
| Host load average (preflight) | `33.1 / 25.71 / 30.21` |
| Anneal binary | `<repo>/target/assurance/anneal` (`anneal 0.0.0`) |
| Anneal binary SHA-256 | `cd4b399d49bfa785f5aac19da0d22d4efacad9ecf2b22bb4844f412ce446d44c` |
| `anneal-rustc-wrapper` SHA-256 | `344d2ca2e079509b0837fae0a4c7dee81dfcc0b0f039ac9350630abfe5dc2024` |
| Nix toolchain manifest | `5rbkp94lkcnj0z6iwhzzpzy3l3l372wp-anneal-toolchains.json` (SHA-256 `87bf77241a272156…`) |
| Toolchain binaries | ar: `LLVM (http://llvm.org/):`; cc: `clang version 21.1.8`; git: `git version 2.54.0`; python3: `Python 3.13.13` |
| Workload bounds | workers `[1, 3, 6]`, payload `512 KiB`, scratch cap `1536 MiB`, largest scratch sample between builds `5.53 MiB`, total wall `146.23 s` |

## Preflight capability matrix (no silent skipping)

Every assurance flag is empirically probed against `--help` and a real workspace build before benchmarking. Unsupported flags are explicitly recorded with exit code and diagnostic output (and fail non-zero when `--require-candidate-flags` is set).

| Capability | Status | `--help` | Probe rc | Preflight finding |
| --- | --- | --- | ---: | --- |
| `baseline` | **SUPPORTED** | yes | 0 | Baseline cold + warm build succeeded |
| `recheck_cache` | **SUPPORTED** | yes | 0 | Verified `--recheck-cache` advertised in --help and re-executed cached target cold (executed=1, local_hits=0) |
| `cache_sample_percent` | **SUPPORTED** | yes | 0 | Verified `--cache-sample-percent` advertised in --help; 100% re-executed ({'executed': 1, 'local_hits': 0, 'remote_hits': 0, 'skipped': 0}) and 0% hit cache ({'executed': 0, 'local_hits': 1, 'remote_hits': 0, 'skipped': 0}) |
| `local_assurance_validated` | **SUPPORTED** | yes | 0 | Verified `--local-assurance validated` advertised in --help and succeeded on warm probe (summary={'executed': 1, 'local_hits': 0, 'remote_hits': 0, 'skipped': 0}) |

## Fresh cold control verification baseline

Every build variant is independently built cold in an isolated workspace and isolated store to establish ground-truth output SHA-256 digests and execution counts.

| Control variant | Target | Cold wall | Executed / Hits | Count check | Outputs captured |
| --- | --- | ---: | ---: | --- | ---: |
| `base` | `//:bundle` | 619.9 ms | 14 / 0 | pass | 2 |
| `cutoff_base` | `//:cutoff_bundle` | 595.8 ms | 7 / 0 | pass | 2 |
| `cutoff_changed_r1` | `//:cutoff_bundle` | 704.4 ms | 7 / 0 | pass | 2 |
| `disjoint_mod0` | `//:bundle` | 692.3 ms | 14 / 0 | pass | 2 |
| `disjoint_mod1` | `//:bundle` | 670.3 ms | 14 / 0 | pass | 2 |
| `disjoint_mod2` | `//:bundle` | 769.9 ms | 14 / 0 | pass | 2 |
| `disjoint_mod3` | `//:bundle` | 734.2 ms | 14 / 0 | pass | 2 |
| `disjoint_mod4` | `//:bundle` | 765.1 ms | 14 / 0 | pass | 2 |
| `disjoint_mod5` | `//:bundle` | 872.5 ms | 14 / 0 | pass | 2 |
| `leaf_mod0_r1` | `//:bundle` | 684.9 ms | 14 / 0 | pass | 2 |
| `shared_r1` | `//:bundle` | 849.4 ms | 14 / 0 | pass | 2 |

## Single-worker lifecycle, early cutoff, and `--recheck-cache` overhead

Offline 14-action C+Python build DAG (`//:bundle`) and 7-action early-cutoff DAG (`//:cutoff_bundle`: 1 `deterministic = False` upstream emitting volatile runtime stderr telemetry + canonical outputs feeding 6 `deterministic = True` downstream C/link actions).

| Phase | Rounds (Pass) | Median wall (min–max) | Executed / Hits (Expected) | Control match | Peak RSS | Store phys | Claims | Quarantined |
| --- | ---: | ---: | ---: | --- | ---: | ---: | ---: | ---: |
| `cold` | 4/4 | 742.6 ms (699.8–826.8) | 14 / 0 (14/0) | 4/4 digest, 4/4 count | 59.6 MiB | 1.29 MiB | 14 | 0 |
| `warm_noop` | 4/4 | 77.3 ms (59.8–83.3) | 0 / 14 (0/14) | 4/4 digest, 4/4 count | 23.2 MiB | 1.29 MiB | 14 | 0 |
| `recheck_cache` | 4/4 | 688.4 ms (651.3–781.4) | 14 / 0 (14/0) | 4/4 digest, 4/4 count | 59.5 MiB | 1.29 MiB | 14 | 0 |
| `edit_leaf` | 4/4 | 554.3 ms (544.0–712.5) | 4 / 10 (4/10) | 4/4 digest, 4/4 count | 59.3 MiB | 1.88 MiB | 18 | 0 |
| `edit_shared` | 4/4 | 682.0 ms (669.3–809.5) | 14 / 0 (14/0) | 4/4 digest, 4/4 count | 59.6 MiB | 3.12 MiB | 32 | 0 |
| `nondet_cutoff_cold` | 4/4 | 614.0 ms (594.5–625.4) | 7 / 0 (7/0) | 4/4 digest, 4/4 count | 59.3 MiB | 3.71 MiB | 38 | 0 |
| `nondet_cutoff_stable` | 4/4 | 116.1 ms (103.2–132.6) | 1 / 6 (1/6) | 4/4 digest, 4/4 count | 22.6 MiB | 3.71 MiB | 38 | 0 |
| `nondet_cutoff_changed` | 4/4 | 611.1 ms (578.0–642.3) | 7 / 0 (7/0) | 4/4 digest, 4/4 count | 59.4 MiB | 4.27 MiB | 44 | 0 |

### Single-worker derived ratios

- **Warm no-op vs cold speedup:** `9.60x`
- **`--recheck-cache` overhead vs `warm_noop`:** `+611.1 ms` (`8.90x` warm latency)
- **`--recheck-cache` vs `cold`:** `-54.2 ms` (`-7.3%`)
- **Localized leaf edit (`4/14` actions rebuilt) vs `cold`:** `74.6%` of cold wall time
- **Nondeterministic upstream early-cutoff savings (`nondet_cutoff_stable` vs `nondet_cutoff_cold`):** `-497.9 ms` (`-81.1%`; changed-spec negative control is `5.26x` stable)

## Candidate assurance modes (`--cache-sample-percent` & `--local-assurance validated`)

### `--cache-sample-percent`

| Sample % | Rounds (Pass) | Median wall (min–max) | Delta vs `warm_noop` | Executed / Hits | Observed rate | Control match | Quarantined |
| ---: | ---: | ---: | ---: | ---: | ---: | --- | ---: |
| `10%` | 5/5 | 172.0 ms (124.7–412.4) | +94.7 ms (+122.4%) | 12 / 58 | 17.1% | 5/5 | 0 |
| `25%` | 5/5 | 347.6 ms (161.4–571.5) | +270.3 ms (+349.5%) | 19 / 51 | 27.1% | 5/5 | 0 |
| `100%` | 5/5 | 796.9 ms (679.6–872.9) | +719.6 ms (+930.5%) | 70 / 0 | 100.0% | 5/5 | 0 |

### `--local-assurance validated`

Before timing strict builds, the harness runs two independent cold builds via `anneal reproducibility check` in each new store. Validation records evidence without seeding the cache. Edits receive no new evidence. Setup costs are separate.

- `//:bundle` validation took 1314.0 ms (1022.9–1527.3) across 14 checks.
- `//:cutoff_bundle` validation took 1078.4 ms (906.2–1393.4) across 13 checks.

| Phase | Default median | Validated median | Delta | Delta % |
| --- | ---: | ---: | ---: | ---: |
| `cold` | 742.6 ms | 747.3 ms | +4.7 ms | +0.6% |
| `warm_noop` | 77.3 ms | 61.8 ms | -15.5 ms | -20.0% |
| `recheck_cache` | 688.4 ms | 677.6 ms | -10.8 ms | -1.6% |
| `edit_leaf` | 554.3 ms | 598.5 ms | +44.2 ms | +8.0% |
| `edit_shared` | 682.0 ms | 732.9 ms | +50.9 ms | +7.5% |
| `nondet_cutoff_cold` | 614.0 ms | 628.7 ms | +14.6 ms | +2.4% |
| `nondet_cutoff_stable` | 116.1 ms | 122.1 ms | +6.0 ms | +5.2% |
| `nondet_cutoff_changed` | 611.1 ms | 623.9 ms | +12.8 ms | +2.1% |

## Shared-CAS concurrency over independent workspaces (1 / 3 / 6 workers)

Independent git workspaces (`ws_0..ws_{W-1}`), each with its own `.anneal/local/`, sharing one `--store-dir` CAS and launched simultaneously behind a synchronized barrier.

| Scenario | Workers | Rounds (All OK) | Makespan median (min–max) | Worker median / max | Throughput | Total exec / hits | Exec amp | Sum `wait4` / Live RSS | Store phys | Claims | Control match |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| `concurrent_cold_identical` | 1 | 3/3 | 763.5 ms (740.0–852.7) | 746.8 / 746.8 ms | 1.31 b/s | 14 / 0 | **1.00x** | 59.5 / 144.6 MiB | 1.29 MiB | 14 | 3/3 digest, 3/3 count |
| `concurrent_cold_identical` | 3 | 3/3 | 718.7 ms (709.1–739.3) | 695.6 / 700.1 ms | 4.17 b/s | 14 / 28 | **1.00x** | 151.1 / 219.4 MiB | 1.29 MiB | 14 | 3/3 digest, 3/3 count |
| `concurrent_cold_identical` | 6 | 3/3 | 834.3 ms (804.3–864.3) | 800.8 / 808.9 ms | 7.19 b/s | 14 / 70 | **1.00x** | 247.5 / 349.8 MiB | 1.29 MiB | 14 | 3/3 digest, 3/3 count |
| `concurrent_warm_noop` | 1 | 3/3 | 76.1 ms (74.0–83.3) | 63.1 / 63.1 ms | 13.14 b/s | 0 / 14 | **0.00x** | 23.2 / 23.8 MiB | 1.29 MiB | 14 | 3/3 digest, 3/3 count |
| `concurrent_warm_noop` | 3 | 3/3 | 106.9 ms (105.6–109.7) | 81.5 / 90.5 ms | 28.07 b/s | 0 / 42 | **0.00x** | 69.8 / 52.9 MiB | 1.29 MiB | 14 | 3/3 digest, 3/3 count |
| `concurrent_warm_noop` | 6 | 3/3 | 127.1 ms (120.0–127.2) | 98.1 / 104.0 ms | 47.20 b/s | 0 / 84 | **0.00x** | 139.4 / 60.6 MiB | 1.29 MiB | 14 | 3/3 digest, 3/3 count |
| `concurrent_disjoint_edits` | 1 | 3/3 | 634.0 ms (632.9–689.7) | 620.6 / 620.6 ms | 1.58 b/s | 4 / 10 | **1.00x** | 59.4 / 67.2 MiB | 2.46 MiB | 24 | 3/3 digest, 3/3 count |
| `concurrent_disjoint_edits` | 3 | 3/3 | 660.8 ms (600.9–732.9) | 640.7 / 643.2 ms | 4.54 b/s | 12 / 30 | **3.00x** | 178.2 / 230.4 MiB | 3.63 MiB | 32 | 3/3 digest, 3/3 count |
| `concurrent_disjoint_edits` | 6 | 3/3 | 658.1 ms (656.1–669.6) | 625.0 / 642.8 ms | 9.12 b/s | 24 / 60 | **6.00x** | 357.0 / 467.8 MiB | 5.39 MiB | 44 | 3/3 digest, 3/3 count |
| `concurrent_nondet_cutoff` | 1 | 3/3 | 123.4 ms (113.9–137.2) | 110.7 / 110.7 ms | 8.10 b/s | 1 / 6 | **1.00x** | 22.3 / 19.8 MiB | 1.88 MiB | 20 | 3/3 digest, 3/3 count |
| `concurrent_nondet_cutoff` | 3 | 3/3 | 150.8 ms (150.4–168.5) | 128.3 / 133.7 ms | 19.90 b/s | 3 / 18 | **3.00x** | 65.9 / 61.8 MiB | 1.88 MiB | 20 | 3/3 digest, 3/3 count |
| `concurrent_nondet_cutoff` | 6 | 3/3 | 176.0 ms (162.5–205.1) | 129.1 / 145.5 ms | 34.10 b/s | 6 / 36 | **6.00x** | 131.5 / 88.8 MiB | 1.88 MiB | 20 | 3/3 digest, 3/3 count |
| `concurrent_recheck_cache` | 1 | 3/3 | 716.7 ms (700.0–804.8) | 702.6 / 702.6 ms | 1.40 b/s | 14 / 0 | **1.00x** | 59.5 / 222.5 MiB | 1.29 MiB | 14 | 3/3 digest, 3/3 count |
| `concurrent_recheck_cache` | 3 | 3/3 | 983.5 ms (950.5–996.6) | 918.2 / 961.2 ms | 3.05 b/s | 42 / 0 | **3.00x** | 178.7 / 420.3 MiB | 1.29 MiB | 14 | 3/3 digest, 3/3 count |
| `concurrent_recheck_cache` | 6 | 3/3 | 1189.7 ms (1142.1–1264.8) | 1157.6 / 1174.6 ms | 5.04 b/s | 84 / 0 | **6.00x** | 357.4 / 901.5 MiB | 1.29 MiB | 14 | 3/3 digest, 3/3 count |

### Concurrency scaling ratios relative to 1 worker

| Scenario | 3w makespan vs 1w | 6w makespan vs 1w | 6w worker-lat vs 1w | 6w exec amp |
| --- | ---: | ---: | ---: | ---: |
| `concurrent_cold_identical` | 0.94x | 1.09x | 1.07x | 1.00x |
| `concurrent_warm_noop` | 1.40x | 1.67x | 1.55x | 0.00x |
| `concurrent_disjoint_edits` | 1.04x | 1.04x | 1.01x | 6.00x |
| `concurrent_nondet_cutoff` | 1.22x | 1.43x | 1.17x | 6.00x |
| `concurrent_recheck_cache` | 1.37x | 1.66x | 1.65x | 6.00x |

### Concurrent builds after validation

| Scenario | Workers | Successful rounds | Makespan median (range) | Executed / hits | Matched controls |
| --- | ---: | ---: | ---: | ---: | ---: |
| `concurrent_nondet_cutoff` | 1 | 3/3 | 101.4 ms (93.6–132.7) | 1 / 6 | 3/3 |
| `concurrent_nondet_cutoff` | 3 | 3/3 | 117.4 ms (91.2–184.7) | 3 / 18 | 3/3 |
| `concurrent_nondet_cutoff` | 6 | 3/3 | 112.6 ms (99.6–114.5) | 6 / 36 | 3/3 |
| `concurrent_warm_noop` | 1 | 3/3 | 59.4 ms (52.8–81.0) | 0 / 14 | 3/3 |
| `concurrent_warm_noop` | 3 | 3/3 | 91.9 ms (74.1–101.1) | 0 / 42 | 3/3 |
| `concurrent_warm_noop` | 6 | 3/3 | 88.1 ms (86.6–94.9) | 0 / 84 | 3/3 |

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
| `--local-assurance validated` | `ceeee01059a7d3f8…` → `115ed62816085964…` | 2 | 0 / 0 | **`True`** | `False` |

### 3. `store/claims/` accumulation & `anneal cache gc` reclamation

| Snapshot | `claims/` files | Actions | Blobs | Store logical | Store physical | GC wall |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Before GC (base + 5 leaf edits) | 34 | 34 | 57 | 3.91 MiB | 4.22 MiB | n/a |
| After `anneal cache gc` | 0 | 34 | 42 | 3.90 MiB | 4.16 MiB | 14.5 ms |
| After `anneal cache gc --max-bytes 2M` | 0 | 12 | 15 | 1.65 MiB | 1.75 MiB | 18.1 ms |

## Hard operational issues & measured recommendations

### 1. [HIGH] `--recheck-cache` bypasses cross-workspace coalescing and causes W× stampede under concurrency

- **Measured evidence:** Single-worker `--recheck-cache` costs 8.90x warm no-op latency (+611.1 ms) because it cold-rebuilds every cacheable product. Worse, at 6 concurrent workspaces on a shared CAS, normal cold builds coalesce via `ProducerClaim` to 1.00x work (834.3 ms makespan), whereas `--recheck-cache` bypasses `lookup_or_claim` and amplifies execution to 6.00x (1189.7 ms makespan).
- **Operational recommendation:** Never enable blanket `--recheck-cache` across concurrent developer or agent worktrees. Use probabilistic `--cache-sample-percent` (e.g., 5–10% on warm loops) or run full `--recheck-cache` on a single serialized canary worker per store.

### 2. [HIGH] Default `Verify::Stats` silently serves 1-byte size-preserving CAS corruption as a cache hit

- **Measured evidence:** Flipping 1 byte inside cached `bundle.bin` (`ceeee01059a7d3f8` -> `115ed62816085964`) while preserving `st_size` produced a green cache hit (`executed=0, local_hits=14`) with corrupted bytes intact on disk. The validated run rejected the altered blob or restored its original digest.
- **Operational recommendation:** Use `--local-assurance validated` with prior replay evidence and use-time hashing for release, promotion, and shared-CI runners where local disk or NFS corruption must fail closed; keep fast `Verify::Stats` for interactive dev loops paired with periodic sampled rechecks.

### 3. [INFO] Shared-CAS cold stampede coalescing at 6 workers achieves 1.00x execution amplification

- **Measured evidence:** 6 simultaneous independent workspaces on an empty shared CAS executed a median of 14 actions total (vs 84 naive uncoalesced), completing in 834.3 ms with 3/3 rounds matching fresh cold controls across all 6 workers.
- **Operational recommendation:** Share one `--store-dir` across concurrent agent/developer worktrees and set `--machine-jobs` to bound peak compiler concurrency and RSS during disjoint edits.

### 4. [INFO] Content-based early cutoff eliminates 81.1% latency behind uncached nondeterministic upstreams

- **Measured evidence:** Marking volatile upstream generators `deterministic = False` while emitting canonical outputs re-executed only the 1 uncached upstream and served all 6 downstream C/link targets from cache (saving 497.9 ms), while still rebuilding all 7 actions when the logical spec changed.
- **Operational recommendation:** Quarantine unavoidable host/clock/API inputs into tiny `deterministic = False` upstream normalizer actions that emit canonical sorted outputs, keeping heavy downstream compile graphs `deterministic = True` and cacheable.

### 5. [MEDIUM] Unbounded `store/claims/` inode accumulation unless exclusive `anneal cache gc` runs periodically

- **Measured evidence:** After 6 builds (base + 5 leaf edits), `store/claims/` retained 34 zero-byte lock files (`store` logical 3.91 MiB / physical 4.22 MiB). Running `anneal cache gc` swept claims to 0 files in 14.5 ms; `--max-bytes 2M` trimmed store to 1.65 MiB logical (12 actions, 15 blobs).
- **Operational recommendation:** Schedule periodic `anneal cache gc --max-bytes <budget>` during quiet windows (or configure `--auto-gc-max-bytes`) on long-lived shared stores so `claims/` inodes and superseded edit blobs do not accumulate indefinitely.

## Disk & memory pressure summary

| Metric | Observed value |
| --- | --- |
| Hard scratch cap | `1536 MiB` (<= 2048 MiB) |
| Observed peak scratch usage | `5.53 MiB` |
| Peak shared-CAS physical usage | `5.39 MiB` |
| Peak single-worker RSS (`wait4`) | `59.75 MiB` |
| Peak sampled concurrent aggregate RSS (up to 6w) | `907.48 MiB` |
| Peak sum of per-worker `wait4` max RSS (6w) | `357.56 MiB` |
| Total end-to-end runtime | `146.23 s` |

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
