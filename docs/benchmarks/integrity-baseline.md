# CAS Hash-on-Use Integrity Benchmarks (Baseline)

> **Status:** Single-binary baseline CAS hash-on-use measurement on `macOS-27.2.1-arm64-arm-64bit-Mach-O` using `<repo>/target/assurance/anneal` (`anneal 0.0.0`). [Sanitized records](integrity-baseline.jsonl) and [summary](preflight.zip "ZIP member integrity-baseline-summary.json").

Harness: [scripts/bench-integrity/run.py](../../scripts/bench-integrity/run.py) (offline tests: [scripts/bench-integrity/test_bench_integrity.py](../../scripts/bench-integrity/test_bench_integrity.py)).

## Key observations

- **[HIGH] [baseline] Default mode silently served corrupted CAS bytes on 6/6 probes:** Silent corruption observed on: `corrupt_concurrent_large`, `corrupt_large_input_blob`, `corrupt_large_output_blob`, `corrupt_tree_input_member_blob`, `corrupt_tree_manifest_blob`, `corrupt_tree_output_member_blob`.
- **[INFO] [baseline] Measured use-time hashing cost (`strict_validated` vs `default`):** `large_file` warm strict vs default: 30.6 -> 83.1 ms (+52.4 ms, 2.71x); `many_file_tree` warm strict vs default: 45.5 -> 93.8 ms (+48.3 ms, 2.06x).

## Environment and measured binaries

| Component | Value |
| --- | --- |
| Host | `macOS-27.2.1-arm64-arm-64bit-Mach-O` (`arm64`, 14 CPUs) |
| Host load average (preflight) | `13.89 / 8.39 / 14.49` |
| `baseline` binary | `<repo>/target/assurance/anneal` (`anneal 0.0.0`, SHA-256 `cd4b399d49bfa785…`) |
| `baseline` discovered integrity flags | `--verify-macro-inputs` |
| `baseline` `cache` subcommands | `gc, help, quarantine, serve, stats` |
| Workload shape | large files `3 × 24 MiB` (72 MiB), tree `1024+256` files, workers `[1, 3, 6]` |
| Resource bounds | scratch cap `1536 MiB` (<= 2048 MiB), peak scratch `101.15 MiB`, peak store phys `102.18 MiB`, total wall `194.03 s` |

## Preflight capability matrix (no hidden skipping)

| Role | Capability | Status | Probe rc | Preflight finding |
| --- | --- | --- | ---: | --- |
| `baseline` | `baseline` | **SUPPORTED** | 0 | Baseline cold + warm build succeeded |
| `baseline` | `tree_outputs` | **SUPPORTED** | 0 | Directory tree (`out_dirs`) cold + warm build succeeded |
| `baseline` | `recheck_cache` | **SUPPORTED** | 0 | Verified `--recheck-cache` advertised in --help and re-executed cached target (executed=1, local_hits=0) |
| `baseline` | `cache_sample_percent` | **SUPPORTED** | 0 | Verified `--cache-sample-percent` advertised in --help; 100% re-executed ({'executed': 1, 'local_hits': 0, 'remote_hits': 0, 'skipped': 0}) and 0% hit cache ({'executed': 0, 'local_hits': 1, 'remote_hits': 0, 'skipped': 0}) |
| `baseline` | `local_assurance_validated` | **SUPPORTED** | 0 | Verified `--local-assurance validated` advertised in --help and succeeded on probe build (summary={'executed': 1, 'local_hits': 0, 'remote_hits': 0, 'skipped': 0}) |

## Fresh cold controls & on-disk CAS digest verification

| Role | Control variant | Target | Cold wall | Exec/Hits | Disk blobs verified | Status |
| --- | --- | --- | ---: | ---: | ---: | --- |
| `baseline` | `large_base` | `//:large_bundle` | 348.2 ms | 3/0 | 2 out + 0 tree | pass |
| `baseline` | `large_edit` | `//:large_bundle` | 334.2 ms | 3/0 | 2 out + 0 tree | pass |
| `baseline` | `mixed_base` | `//:mixed_bundle` | 1129.8 ms | 10/0 | 2 out + 0 tree | pass |
| `baseline` | `mixed_disjoint_0` | `//:mixed_bundle` | 1195.7 ms | 10/0 | 2 out + 0 tree | pass |
| `baseline` | `mixed_disjoint_1` | `//:mixed_bundle` | 1228.1 ms | 10/0 | 2 out + 0 tree | pass |
| `baseline` | `mixed_disjoint_2` | `//:mixed_bundle` | 1249.1 ms | 10/0 | 2 out + 0 tree | pass |
| `baseline` | `mixed_disjoint_3` | `//:mixed_bundle` | 1266.5 ms | 10/0 | 2 out + 0 tree | pass |
| `baseline` | `mixed_disjoint_4` | `//:mixed_bundle` | 1184.9 ms | 10/0 | 2 out + 0 tree | pass |
| `baseline` | `mixed_disjoint_5` | `//:mixed_bundle` | 1155.3 ms | 10/0 | 2 out + 0 tree | pass |
| `baseline` | `tree_base` | `//:tree_bundle` | 933.1 ms | 2/0 | 2 out + 256 tree | pass |
| `baseline` | `tree_edit` | `//:tree_bundle` | 987.8 ms | 2/0 | 2 out + 256 tree | pass |

## Single-worker lifecycle: large files & many-file directory trees

Separate `anneal reproducibility check` setup timings for `strict_validated` mode:

- `baseline` `//:large_bundle`: 997.1 ms (861.6–1098.4) (n=6)
- `baseline` `//:tree_bundle`: 2866.0 ms (2558.2–3816.1) (n=6)

| Mode | Workload | Phase | Pass | Median wall (min–max) | Exec/Hits | Deep digest check | Peak RSS | Store phys |
| --- | --- | --- | ---: | ---: | ---: | --- | ---: | ---: |
| `default` | `large_file` | `cold` | 3/3 | 406.3 ms (324.1–416.4) | 3/0 (3/0) | 3/3 deep, 3/3 count | 78.5 MiB | 72.03 MiB |
| `default` | `large_file` | `warm` | 3/3 | 30.6 ms (30.6–41.0) | 0/3 (0/3) | 3/3 deep, 3/3 count | 21.3 MiB | 72.03 MiB |
| `default` | `large_file` | `edit` | 3/3 | 214.1 ms (189.4–237.1) | 1/2 (1/2) | 3/3 deep, 3/3 count | 46.0 MiB | 96.04 MiB |
| `default` | `large_file` | `recheck_cache` | 3/3 | 400.7 ms (362.8–417.1) | 3/0 (3/0) | 3/3 deep, 3/3 count | 69.7 MiB | 72.03 MiB |
| `default` | `many_file_tree` | `cold` | 3/3 | 1123.3 ms (984.7–1519.6) | 2/0 (2/0) | 3/3 deep, 3/3 count | 21.9 MiB | 101.14 MiB |
| `default` | `many_file_tree` | `warm` | 3/3 | 45.5 ms (45.0–51.5) | 0/2 (0/2) | 3/3 deep, 3/3 count | 21.8 MiB | 101.14 MiB |
| `default` | `many_file_tree` | `edit` | 3/3 | 673.1 ms (538.0–741.9) | 1/1 (1/1) | 3/3 deep, 3/3 count | 22.3 MiB | 102.17 MiB |
| `default` | `many_file_tree` | `recheck_cache` | 3/3 | 955.5 ms (788.4–1018.2) | 2/0 (2/0) | 3/3 deep, 3/3 count | 22.4 MiB | 101.14 MiB |
| `strict_validated` | `large_file` | `cold` | 3/3 | 466.7 ms (410.8–519.9) | 3/0 (3/0) | 3/3 deep, 3/3 count | 78.9 MiB | 72.04 MiB |
| `strict_validated` | `large_file` | `warm` | 3/3 | 83.1 ms (60.7–89.0) | 0/3 (0/3) | 3/3 deep, 3/3 count | 21.4 MiB | 72.04 MiB |
| `strict_validated` | `large_file` | `edit` | 3/3 | 289.9 ms (246.8–304.8) | 1/2 (1/2) | 3/3 deep, 3/3 count | 46.0 MiB | 96.05 MiB |
| `strict_validated` | `many_file_tree` | `cold` | 3/3 | 1128.4 ms (1074.6–1223.5) | 2/0 (2/0) | 3/3 deep, 3/3 count | 22.0 MiB | 101.16 MiB |
| `strict_validated` | `many_file_tree` | `warm` | 3/3 | 93.8 ms (83.6–104.9) | 0/2 (0/2) | 3/3 deep, 3/3 count | 21.9 MiB | 101.16 MiB |
| `strict_validated` | `many_file_tree` | `edit` | 3/3 | 658.1 ms (624.5–761.2) | 1/1 (1/1) | 3/3 deep, 3/3 count | 22.3 MiB | 102.18 MiB |

### Intra-binary `strict_validated` vs `default` overhead

| Workload | Phase | Default median | Strict median | Delta |
| --- | --- | ---: | ---: | ---: |
| `large_file` | `cold` | 406.3 ms | 466.7 ms | +60.4 ms (+14.9%, 1.15x) |
| `large_file` | `warm` | 30.6 ms | 83.1 ms | +52.4 ms (+171.1%, 2.71x) |
| `large_file` | `edit` | 214.1 ms | 289.9 ms | +75.7 ms (+35.4%, 1.35x) |
| `many_file_tree` | `cold` | 1123.3 ms | 1128.4 ms | +5.1 ms (+0.5%, 1.00x) |
| `many_file_tree` | `warm` | 45.5 ms | 93.8 ms | +48.3 ms (+106.1%, 2.06x) |
| `many_file_tree` | `edit` | 673.1 ms | 658.1 ms | -15.0 ms (-2.2%, 0.98x) |

## Probabilistic sampling (`--cache-sample-percent` on 10-action `//:mixed_bundle`)

| Role | Sample % | Pass | Median wall (min–max) | Delta vs 0% | Exec / Hits | Observed rate | Deep verified |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| `baseline` | `0%` | 4/4 | 91.3 ms (65.4–115.3) | +0.0 ms (+0.0%) | 0 / 40 | 0.0% | 4/4 |
| `baseline` | `10%` | 4/4 | 496.0 ms (71.4–901.2) | +404.8 ms (+443.5%) | 6 / 34 | 15.0% | 4/4 |
| `baseline` | `25%` | 4/4 | 561.6 ms (526.3–912.4) | +470.3 ms (+515.4%) | 11 / 29 | 27.5% | 4/4 |
| `baseline` | `100%` | 4/4 | 1425.2 ms (1222.5–1576.1) | +1333.9 ms (+1461.7%) | 40 / 0 | 100.0% | 4/4 |

## Shared-CAS multi-agent concurrency (<= 6 workers)

| Mode | Scenario | Workers | All OK | Makespan median (min–max) | Worker med / max | Throughput | Exec / Hits (amp) | Sum / Live RSS | Store phys | Verified |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| `default` | `concurrent_cold_large` | 1 | 3/3 | 459.7 ms (395.0–593.0) | 458.2 / 458.2 ms | 2.17 b/s | 3/0 (1.00x) | 78.5 / 110.5 MiB | 72.03 MiB | 3/3 deep |
| `default` | `concurrent_cold_large` | 3 | 3/3 | 390.8 ms (370.1–448.0) | 384.2 / 389.0 ms | 7.68 b/s | 3/6 (1.00x) | 139.2 / 176.1 MiB | 72.03 MiB | 3/3 deep |
| `default` | `concurrent_cold_large` | 6 | 3/3 | 420.1 ms (402.0–445.2) | 409.6 / 416.2 ms | 14.28 b/s | 3/15 (1.00x) | 231.2 / 265.9 MiB | 72.03 MiB | 3/3 deep |
| `default` | `concurrent_warm_large` | 1 | 3/3 | 41.4 ms (40.6–57.4) | 40.2 / 40.2 ms | 24.18 b/s | 0/3 (0.00x) | 21.4 / 17.2 MiB | 72.03 MiB | 3/3 deep |
| `default` | `concurrent_warm_large` | 3 | 3/3 | 53.8 ms (47.6–56.6) | 48.5 / 50.8 ms | 55.72 b/s | 0/9 (0.00x) | 64.0 / 58.8 MiB | 72.03 MiB | 3/3 deep |
| `default` | `concurrent_warm_large` | 6 | 3/3 | 72.0 ms (66.4–131.4) | 53.0 / 62.1 ms | 83.30 b/s | 0/18 (0.00x) | 127.8 / 44.0 MiB | 72.03 MiB | 3/3 deep |
| `default` | `concurrent_cold_tree` | 1 | 3/3 | 1116.2 ms (1096.8–1296.4) | 1114.4 / 1114.4 ms | 0.90 b/s | 2/0 (1.00x) | 21.6 / 39.6 MiB | 77.13 MiB | 3/3 deep |
| `default` | `concurrent_cold_tree` | 3 | 3/3 | 1276.6 ms (1139.7–1294.4) | 1264.4 / 1274.6 ms | 2.35 b/s | 2/4 (1.00x) | 63.6 / 77.5 MiB | 77.13 MiB | 3/3 deep |
| `default` | `concurrent_cold_tree` | 6 | 3/3 | 1270.0 ms (1194.6–1628.0) | 1235.0 / 1259.6 ms | 4.72 b/s | 2/10 (1.00x) | 126.5 / 134.0 MiB | 77.13 MiB | 3/3 deep |
| `default` | `concurrent_warm_tree` | 1 | 3/3 | 54.5 ms (42.3–69.1) | 53.3 / 53.3 ms | 18.36 b/s | 0/2 (0.00x) | 21.4 / 21.6 MiB | 77.13 MiB | 3/3 deep |
| `default` | `concurrent_warm_tree` | 3 | 3/3 | 67.5 ms (62.8–81.8) | 50.2 / 60.7 ms | 44.44 b/s | 0/6 (0.00x) | 64.3 / 55.5 MiB | 77.13 MiB | 3/3 deep |
| `default` | `concurrent_warm_tree` | 6 | 3/3 | 79.4 ms (66.4–81.9) | 57.9 / 59.5 ms | 75.53 b/s | 0/12 (0.00x) | 128.4 / 75.4 MiB | 77.13 MiB | 3/3 deep |
| `default` | `concurrent_disjoint_mixed` | 1 | 3/3 | 503.1 ms (480.0–612.8) | 502.4 / 502.4 ms | 1.99 b/s | 2/8 (1.00x) | 23.7 / 42.0 MiB | 79.99 MiB | 3/3 deep |
| `default` | `concurrent_disjoint_mixed` | 3 | 3/3 | 639.6 ms (633.3–676.4) | 630.9 / 638.4 ms | 4.69 b/s | 6/24 (3.00x) | 69.5 / 114.9 MiB | 81.53 MiB | 3/3 deep |
| `default` | `concurrent_disjoint_mixed` | 6 | 3/3 | 881.6 ms (818.2–923.8) | 855.3 / 870.4 ms | 6.81 b/s | 12/48 (6.00x) | 138.8 / 205.3 MiB | 83.84 MiB | 3/3 deep |
| `strict_validated` | `concurrent_warm_large` | 1 | 3/3 | 69.9 ms (68.1–70.8) | 68.3 / 68.3 ms | 14.31 b/s | 0/3 (0.00x) | 21.4 / 16.6 MiB | 77.15 MiB | 3/3 deep |
| `strict_validated` | `concurrent_warm_large` | 3 | 3/3 | 85.9 ms (85.8–127.4) | 76.7 / 81.2 ms | 34.92 b/s | 0/9 (0.00x) | 64.2 / 60.5 MiB | 77.15 MiB | 3/3 deep |
| `strict_validated` | `concurrent_warm_large` | 6 | 3/3 | 111.7 ms (107.1–126.8) | 95.0 / 103.1 ms | 53.74 b/s | 0/18 (0.00x) | 128.3 / 68.1 MiB | 77.15 MiB | 3/3 deep |
| `strict_validated` | `concurrent_warm_tree` | 1 | 3/3 | 95.2 ms (90.0–95.9) | 94.3 / 94.3 ms | 10.50 b/s | 0/2 (0.00x) | 21.5 / 19.8 MiB | 77.15 MiB | 3/3 deep |
| `strict_validated` | `concurrent_warm_tree` | 3 | 3/3 | 133.2 ms (122.7–143.5) | 121.5 / 128.4 ms | 22.53 b/s | 0/6 (0.00x) | 64.5 / 56.9 MiB | 77.15 MiB | 3/3 deep |
| `strict_validated` | `concurrent_warm_tree` | 6 | 3/3 | 200.0 ms (198.1–216.9) | 167.1 / 179.9 ms | 30.00 b/s | 0/12 (0.00x) | 128.9 / 114.1 MiB | 77.15 MiB | 3/3 deep |

## CAS corruption detection & recovery (size-preserving 1-byte bit-flips)

| Mode | Probe | Tampered artifact | Outcome | Detected | Attempt 1 (rc / wall / exec:hits) | Recovery wall | Post-recovery verified |
| --- | --- | --- | --- | --- | --- | ---: | --- |
| `default` | `corrupt_large_output_blob` | `large_out.bin` | **`silent_corruption`** | `False` | rc=0 / 67.7 ms / 0:3 | unrecovered | `False` |
| `default` | `corrupt_large_input_blob` | `large_a.bin (upstream input)` | **`silent_corruption`** | `False` | rc=0 / 277.8 ms / 1:2 | unrecovered | `False` |
| `default` | `corrupt_tree_output_member_blob` | `processed/out_04/proc_0004.bin` | **`silent_corruption`** | `False` | rc=0 / 71.0 ms / 0:2 | unrecovered | `False` |
| `default` | `corrupt_tree_input_member_blob` | `assets/dir_08/item_0008.bin` | **`silent_corruption`** | `False` | rc=0 / 724.7 ms / 1:1 | unrecovered | `False` |
| `default` | `corrupt_tree_manifest_blob` | `processed (tree manifest)` | **`silent_corruption`** | `False` | rc=0 / 561.1 ms / 1:1 | unrecovered | `False` |
| `default` | `corrupt_concurrent_large` | `large_out.bin` | **`silent_corruption`** | `False` | all_ok=True / 71.0 ms / 0:9 | n/a | `0/3 workers` |
| `strict_validated` | `corrupt_large_output_blob` | `large_out.bin` | `failed_closed_clean_store_required` | `True` | rc=2 / 89.0 ms / 0:0 | 604.6 ms | `True` |
| `strict_validated` | `corrupt_large_input_blob` | `large_a.bin (upstream input)` | `failed_closed_clean_store_required` | `True` | rc=2 / 72.2 ms / 0:0 | 545.3 ms | `True` |
| `strict_validated` | `corrupt_tree_output_member_blob` | `processed/out_04/proc_0004.bin` | `failed_closed_clean_store_required` | `True` | rc=2 / 129.7 ms / 0:0 | 1935.7 ms | `True` |
| `strict_validated` | `corrupt_tree_input_member_blob` | `assets/dir_08/item_0008.bin` | `failed_closed_clean_store_required` | `True` | rc=2 / 108.7 ms / 0:0 | 1382.5 ms | `True` |
| `strict_validated` | `corrupt_tree_manifest_blob` | `processed (tree manifest)` | `failed_closed_clean_store_required` | `True` | rc=2 / 601.4 ms / 0:0 | 1921.7 ms | `True` |
| `strict_validated` | `corrupt_concurrent_large` | `large_out.bin` | `failed_closed_clean_store_required` | `True` | all_ok=False / 101.4 ms / 0:0 | n/a | `0/3 workers` |
| `sample_100` | `corrupt_large_output_blob` | `large_out.bin` | `failed_closed_clean_store_required` | `True` | rc=2 / 449.8 ms / 0:0 | 905.2 ms | `True` |
| `sample_100` | `corrupt_large_input_blob` | `large_a.bin (upstream input)` | `failed_closed_clean_store_required` | `True` | rc=2 / 215.5 ms / 0:0 | 568.9 ms | `True` |
| `sample_100` | `corrupt_tree_output_member_blob` | `processed/out_04/proc_0004.bin` | `failed_closed_clean_store_required` | `True` | rc=2 / 1136.4 ms / 0:0 | 2295.8 ms | `True` |
| `sample_100` | `corrupt_tree_input_member_blob` | `assets/dir_08/item_0008.bin` | `failed_closed_clean_store_required` | `True` | rc=2 / 427.7 ms / 0:0 | 1688.9 ms | `True` |
| `sample_100` | `corrupt_tree_manifest_blob` | `processed (tree manifest)` | **`silent_corruption`** | `False` | rc=0 / 847.6 ms / 2:0 | unrecovered | `False` |

## Disk & memory pressure summary

| Metric | Observed value |
| --- | --- |
| Hard scratch cap | `1536 MiB` (<= 2048 MiB) |
| Observed peak scratch usage | `101.15 MiB` |
| Peak shared-CAS physical usage | `102.18 MiB` |
| Peak single-worker RSS (`wait4`) | `79.05 MiB` |
| Peak sampled concurrent aggregate RSS | `266.03 MiB` |
| Peak sum of per-worker `wait4` max RSS | `231.36 MiB` |
| Total end-to-end runtime | `194.03 s` |

## Reproduce

```sh
# Offline harness unit & schema tests (no network, no Rust builds)
nix develop --command python3 -B -m unittest discover -s scripts/bench-integrity -p 'test_*.py'

# Baseline-only measurement on frozen pre-change target/assurance/anneal
nix develop --command python3 -B scripts/bench-integrity/run.py --baseline target/assurance/anneal --jsonl docs/benchmarks/integrity-baseline.jsonl --summary-json docs/benchmarks/integrity-baseline-summary.json --report-md docs/benchmarks/integrity-baseline.md

# Final paired comparison (frozen baseline vs candidate target/integrity/anneal)
nix develop --command python3 -B scripts/bench-integrity/run.py --baseline target/assurance/anneal --candidate target/integrity/anneal --require-candidate-flags --jsonl docs/benchmarks/integrity.jsonl --summary-json docs/benchmarks/integrity-summary.json --report-md docs/benchmarks/integrity.md
```
