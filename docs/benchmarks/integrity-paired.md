# Paired CAS Hash-on-Use Integrity Benchmarks

> **Status:** Interleaved AB/BA paired CAS hash-on-use benchmark on `macOS-27.2.1-arm64-arm-64bit-Mach-O` comparing frozen baseline `<repo>/target/assurance/anneal` against candidate `<repo>/target/integrity/anneal`. [Sanitized records](integrity-paired.jsonl) and [summary](preflight.zip "ZIP member integrity-paired-summary.json").

Harness: [scripts/bench-integrity/run.py](../../scripts/bench-integrity/run.py) (offline tests: [scripts/bench-integrity/test_bench_integrity.py](../../scripts/bench-integrity/test_bench_integrity.py)).

## Key observations

- **[INFO] Cross-binary digest equivalence verified across all 11 fresh cold controls:** Baseline and candidate emitted bit-identical SHA-256 output digests (and verified CAS blob bytes) for every large-file, directory-tree, and mixed-shard variant.
- **[HIGH] [baseline] Default mode silently served corrupted CAS bytes on 6/6 probes:** Silent corruption observed on: `corrupt_concurrent_large`, `corrupt_large_input_blob`, `corrupt_large_output_blob`, `corrupt_tree_input_member_blob`, `corrupt_tree_manifest_blob`, `corrupt_tree_output_member_blob`.
- **[INFO] [candidate] Default mode detected and recovered in-place on 6/6 CAS corruption probes:** Zero silent corruptions; in-place recovery verified on: `corrupt_concurrent_large`, `corrupt_large_input_blob`, `corrupt_large_output_blob`, `corrupt_tree_input_member_blob`, `corrupt_tree_manifest_blob`, `corrupt_tree_output_member_blob`.
- **[INFO] Paired candidate vs baseline latency deltas (default mode):** `large_file` warm: +67.5 ms (+261.1%, 3.61x); `large_file` edit: +89.9 ms (+53.5%, 1.53x); `many_file_tree` warm: +49.4 ms (+152.2%, 2.52x); `many_file_tree` edit: +491.0 ms (+104.3%, 2.04x).
- **[INFO] Paired shared-CAS multi-agent concurrency deltas (default mode):** `concurrent_warm_large` (6w): +75.4 ms (+137.8%, 2.38x); `concurrent_warm_tree` (6w): +90.2 ms (+165.5%, 2.65x); `concurrent_disjoint_mixed` (6w): +1247.2 ms (+161.1%, 2.61x).

## Environment and measured binaries

| Component | Value |
| --- | --- |
| Host | `macOS-27.2.1-arm64-arm-64bit-Mach-O` (`arm64`, 14 CPUs) |
| Host load average (preflight) | `23.26 / 16.78 / 16.84` |
| `baseline` binary | `<repo>/target/assurance/anneal` (`anneal 0.0.0`, SHA-256 `cd4b399d49bfa785…`) |
| `baseline` discovered integrity flags | `--verify-macro-inputs` |
| `baseline` `cache` subcommands | `gc, help, quarantine, serve, stats` |
| `candidate` binary | `<repo>/target/integrity/anneal` (`anneal 0.0.0`, SHA-256 `f1d072606c53ec71…`) |
| `candidate` discovered integrity flags | `--verify-macro-inputs` |
| `candidate` `cache` subcommands | `evidence, gc, help, quarantine, serve, stats` |
| Workload shape | large files `3 × 24 MiB` (72 MiB), tree `1024+256` files, workers `[1, 3, 6]` |
| Resource bounds | scratch cap `1536 MiB` (<= 2048 MiB), peak scratch `153.84 MiB`, peak store phys `102.2 MiB`, total wall `392.35 s` |

## Preflight capability matrix (no hidden skipping)

| Role | Capability | Status | Probe rc | Preflight finding |
| --- | --- | --- | ---: | --- |
| `baseline` | `baseline` | **SUPPORTED** | 0 | Baseline cold + warm build succeeded |
| `baseline` | `tree_outputs` | **SUPPORTED** | 0 | Directory tree (`out_dirs`) cold + warm build succeeded |
| `baseline` | `recheck_cache` | **SUPPORTED** | 0 | Verified `--recheck-cache` advertised in --help and re-executed cached target (executed=1, local_hits=0) |
| `baseline` | `cache_sample_percent` | **SUPPORTED** | 0 | Verified `--cache-sample-percent` advertised in --help; 100% re-executed ({'executed': 1, 'local_hits': 0, 'remote_hits': 0, 'skipped': 0}) and 0% hit cache ({'executed': 0, 'local_hits': 1, 'remote_hits': 0, 'skipped': 0}) |
| `baseline` | `local_assurance_validated` | **SUPPORTED** | 0 | Verified `--local-assurance validated` advertised in --help and succeeded on probe build (summary={'executed': 1, 'local_hits': 0, 'remote_hits': 0, 'skipped': 0}) |
| `candidate` | `baseline` | **SUPPORTED** | 0 | Baseline cold + warm build succeeded |
| `candidate` | `tree_outputs` | **SUPPORTED** | 0 | Directory tree (`out_dirs`) cold + warm build succeeded |
| `candidate` | `recheck_cache` | **SUPPORTED** | 0 | Verified `--recheck-cache` advertised in --help and re-executed cached target (executed=1, local_hits=0) |
| `candidate` | `cache_sample_percent` | **SUPPORTED** | 0 | Verified `--cache-sample-percent` advertised in --help; 100% re-executed ({'executed': 1, 'local_hits': 0, 'remote_hits': 0, 'skipped': 0}) and 0% hit cache ({'executed': 0, 'local_hits': 1, 'remote_hits': 0, 'skipped': 0}) |
| `candidate` | `local_assurance_validated` | **SUPPORTED** | 0 | Verified `--local-assurance validated` advertised in --help and succeeded on probe build (summary={'executed': 1, 'local_hits': 0, 'remote_hits': 0, 'skipped': 0}) |

## Fresh cold controls & on-disk CAS digest verification

- **Cross-binary digest equivalence (`baseline` vs `candidate`):** PASS (100% identical) across `11` variants.

| Role | Control variant | Target | Cold wall | Exec/Hits | Disk blobs verified | Status |
| --- | --- | --- | ---: | ---: | ---: | --- |
| `baseline` | `large_base` | `//:large_bundle` | 377.1 ms | 3/0 | 2 out + 0 tree | pass |
| `baseline` | `large_edit` | `//:large_bundle` | 445.7 ms | 3/0 | 2 out + 0 tree | pass |
| `baseline` | `mixed_base` | `//:mixed_bundle` | 1292.1 ms | 10/0 | 2 out + 0 tree | pass |
| `baseline` | `mixed_disjoint_0` | `//:mixed_bundle` | 1348.1 ms | 10/0 | 2 out + 0 tree | pass |
| `baseline` | `mixed_disjoint_1` | `//:mixed_bundle` | 1264.5 ms | 10/0 | 2 out + 0 tree | pass |
| `baseline` | `mixed_disjoint_2` | `//:mixed_bundle` | 1365.2 ms | 10/0 | 2 out + 0 tree | pass |
| `baseline` | `mixed_disjoint_3` | `//:mixed_bundle` | 1265.2 ms | 10/0 | 2 out + 0 tree | pass |
| `baseline` | `mixed_disjoint_4` | `//:mixed_bundle` | 1133.5 ms | 10/0 | 2 out + 0 tree | pass |
| `baseline` | `mixed_disjoint_5` | `//:mixed_bundle` | 1067.8 ms | 10/0 | 2 out + 0 tree | pass |
| `baseline` | `tree_base` | `//:tree_bundle` | 1259.7 ms | 2/0 | 2 out + 256 tree | pass |
| `baseline` | `tree_edit` | `//:tree_bundle` | 1126.8 ms | 2/0 | 2 out + 256 tree | pass |
| `candidate` | `large_base` | `//:large_bundle` | 372.0 ms | 3/0 | 2 out + 0 tree | pass |
| `candidate` | `large_edit` | `//:large_bundle` | 436.4 ms | 3/0 | 2 out + 0 tree | pass |
| `candidate` | `mixed_base` | `//:mixed_bundle` | 2764.6 ms | 10/0 | 2 out + 0 tree | pass |
| `candidate` | `mixed_disjoint_0` | `//:mixed_bundle` | 3032.3 ms | 10/0 | 2 out + 0 tree | pass |
| `candidate` | `mixed_disjoint_1` | `//:mixed_bundle` | 2847.2 ms | 10/0 | 2 out + 0 tree | pass |
| `candidate` | `mixed_disjoint_2` | `//:mixed_bundle` | 2498.3 ms | 10/0 | 2 out + 0 tree | pass |
| `candidate` | `mixed_disjoint_3` | `//:mixed_bundle` | 2398.4 ms | 10/0 | 2 out + 0 tree | pass |
| `candidate` | `mixed_disjoint_4` | `//:mixed_bundle` | 2812.6 ms | 10/0 | 2 out + 0 tree | pass |
| `candidate` | `mixed_disjoint_5` | `//:mixed_bundle` | 2588.1 ms | 10/0 | 2 out + 0 tree | pass |
| `candidate` | `tree_base` | `//:tree_bundle` | 1942.2 ms | 2/0 | 2 out + 256 tree | pass |
| `candidate` | `tree_edit` | `//:tree_bundle` | 1921.2 ms | 2/0 | 2 out + 256 tree | pass |

## Single-worker lifecycle: large files & many-file directory trees

Separate `anneal reproducibility check` setup timings for `strict_validated` mode:

- `baseline` `//:large_bundle`: 806.5 ms (717.8–1050.0) (n=6)
- `baseline` `//:tree_bundle`: 2205.3 ms (2139.4–2840.7) (n=6)
- `candidate` `//:large_bundle`: 804.5 ms (757.3–905.2) (n=6)
- `candidate` `//:tree_bundle`: 3686.1 ms (3145.6–4374.4) (n=6)

### Paired comparison (`candidate` vs `baseline`)

| Mode | Workload | Phase | Baseline median (min–max) | Candidate median (min–max) | Delta (cand vs base) | Verified (B / C) |
| --- | --- | --- | ---: | ---: | ---: | --- |
| `default` | `large_file` | `cold` | 333.4 ms (288.1–354.0) | 390.6 ms (372.6–404.7) | +57.2 ms (+17.2%, 1.17x) | 3/3 / 3/3 |
| `default` | `large_file` | `warm` | 25.9 ms (24.7–27.5) | 93.4 ms (90.8–96.8) | +67.5 ms (+261.1%, 3.61x) | 3/3 / 3/3 |
| `default` | `large_file` | `edit` | 167.9 ms (163.6–170.1) | 257.8 ms (242.8–266.3) | +89.9 ms (+53.5%, 1.53x) | 3/3 / 3/3 |
| `default` | `large_file` | `recheck_cache` | 326.0 ms (318.2–330.2) | 453.3 ms (407.7–453.4) | +127.3 ms (+39.0%, 1.39x) | 3/3 / 3/3 |
| `default` | `many_file_tree` | `cold` | 895.6 ms (845.8–927.1) | 1552.7 ms (1459.9–1720.4) | +657.1 ms (+73.4%, 1.73x) | 3/3 / 3/3 |
| `default` | `many_file_tree` | `warm` | 32.5 ms (31.9–34.7) | 81.9 ms (76.4–82.0) | +49.4 ms (+152.2%, 2.52x) | 3/3 / 3/3 |
| `default` | `many_file_tree` | `edit` | 470.8 ms (464.4–512.2) | 961.8 ms (846.4–978.9) | +491.0 ms (+104.3%, 2.04x) | 3/3 / 3/3 |
| `default` | `many_file_tree` | `recheck_cache` | 768.6 ms (696.6–889.0) | 1197.9 ms (1084.9–1281.2) | +429.3 ms (+55.9%, 1.56x) | 3/3 / 3/3 |
| `strict_validated` | `large_file` | `cold` | 353.9 ms (352.6–356.4) | 427.6 ms (414.7–442.0) | +73.7 ms (+20.8%, 1.21x) | 3/3 / 3/3 |
| `strict_validated` | `large_file` | `warm` | 54.0 ms (53.7–56.3) | 93.4 ms (90.6–95.0) | +39.4 ms (+72.8%, 1.73x) | 3/3 / 3/3 |
| `strict_validated` | `large_file` | `edit` | 221.6 ms (216.1–232.0) | 289.8 ms (282.6–295.3) | +68.2 ms (+30.8%, 1.31x) | 3/3 / 3/3 |
| `strict_validated` | `many_file_tree` | `cold` | 954.1 ms (853.1–1120.5) | 1601.8 ms (1433.5–1646.5) | +647.7 ms (+67.9%, 1.68x) | 3/3 / 3/3 |
| `strict_validated` | `many_file_tree` | `warm` | 71.3 ms (68.7–83.3) | 79.9 ms (73.2–81.2) | +8.6 ms (+12.0%, 1.12x) | 3/3 / 3/3 |
| `strict_validated` | `many_file_tree` | `edit` | 541.0 ms (485.8–616.9) | 1006.9 ms (866.2–1060.1) | +465.9 ms (+86.1%, 1.86x) | 3/3 / 3/3 |

## Probabilistic sampling (`--cache-sample-percent` on 10-action `//:mixed_bundle`)

| Sample % | Baseline wall (obs rate) | Candidate wall (obs rate) | Delta (cand vs base) | Verified (B / C) |
| ---: | ---: | ---: | ---: | --- |
| `0%` | 39.8 ms (38.2–48.2) (0.0%) | 102.9 ms (100.3–110.6) (0.0%) | +63.2 ms (+158.9%, 2.59x) | 4/4 / 4/4 |
| `10%` | 360.7 ms (43.8–375.8) (10.0%) | 921.8 ms (842.6–1163.7) (15.0%) | +561.1 ms (+155.6%, 2.56x) | 4/4 / 4/4 |
| `25%` | 358.4 ms (136.4–420.8) (15.0%) | 1105.8 ms (535.5–1283.1) (32.5%) | +747.4 ms (+208.5%, 3.08x) | 4/4 / 4/4 |
| `100%` | 1005.4 ms (971.0–1063.1) (100.0%) | 1950.3 ms (1904.3–2077.3) (100.0%) | +944.8 ms (+94.0%, 1.94x) | 4/4 / 4/4 |

## Shared-CAS multi-agent concurrency (<= 6 workers)

| Mode | Scenario | Workers | Baseline makespan (amp) | Candidate makespan (amp) | Delta (cand vs base) | All OK (B/C) | Verified (B/C) |
| --- | --- | ---: | ---: | ---: | ---: | --- | --- |
| `default` | `concurrent_cold_large` | 1 | 348.8 ms (347.9–351.0) (1.00x) | 433.1 ms (388.1–482.7) (1.00x) | +84.3 ms (+24.2%, 1.24x) | 3/3 / 3/3 | 3/3 / 3/3 |
| `default` | `concurrent_cold_large` | 3 | 383.1 ms (381.6–433.1) (1.00x) | 485.1 ms (483.8–540.6) (1.00x) | +102.0 ms (+26.6%, 1.27x) | 3/3 / 3/3 | 3/3 / 3/3 |
| `default` | `concurrent_cold_large` | 6 | 361.4 ms (318.7–449.0) (1.00x) | 580.3 ms (543.3–682.2) (1.00x) | +219.0 ms (+60.6%, 1.61x) | 3/3 / 3/3 | 3/3 / 3/3 |
| `default` | `concurrent_warm_large` | 1 | 32.3 ms (28.5–33.0) (0.00x) | 104.7 ms (97.2–107.5) (0.00x) | +72.4 ms (+223.8%, 3.24x) | 3/3 / 3/3 | 3/3 / 3/3 |
| `default` | `concurrent_warm_large` | 3 | 36.6 ms (31.4–42.3) (0.00x) | 114.7 ms (114.7–114.9) (0.00x) | +78.1 ms (+213.5%, 3.13x) | 3/3 / 3/3 | 3/3 / 3/3 |
| `default` | `concurrent_warm_large` | 6 | 54.7 ms (46.4–59.5) (0.00x) | 130.1 ms (127.0–134.7) (0.00x) | +75.4 ms (+137.8%, 2.38x) | 3/3 / 3/3 | 3/3 / 3/3 |
| `default` | `concurrent_cold_tree` | 1 | 948.5 ms (834.0–948.9) (1.00x) | 1712.3 ms (1590.0–1747.7) (1.00x) | +763.8 ms (+80.5%, 1.80x) | 3/3 / 3/3 | 3/3 / 3/3 |
| `default` | `concurrent_cold_tree` | 3 | 982.7 ms (867.4–1070.5) (1.00x) | 1814.3 ms (1669.3–1861.4) (1.00x) | +831.5 ms (+84.6%, 1.85x) | 3/3 / 3/3 | 3/3 / 3/3 |
| `default` | `concurrent_cold_tree` | 6 | 986.1 ms (911.4–1020.6) (1.00x) | 1859.8 ms (1835.0–1891.3) (1.00x) | +873.6 ms (+88.6%, 1.89x) | 3/3 / 3/3 | 3/3 / 3/3 |
| `default` | `concurrent_warm_tree` | 1 | 39.6 ms (36.7–43.6) (0.00x) | 88.5 ms (86.8–105.8) (0.00x) | +49.0 ms (+123.8%, 2.24x) | 3/3 / 3/3 | 3/3 / 3/3 |
| `default` | `concurrent_warm_tree` | 3 | 45.2 ms (43.5–51.0) (0.00x) | 123.2 ms (122.8–124.9) (0.00x) | +78.0 ms (+172.8%, 2.73x) | 3/3 / 3/3 | 3/3 / 3/3 |
| `default` | `concurrent_warm_tree` | 6 | 54.5 ms (53.8–66.3) (0.00x) | 144.7 ms (137.2–162.5) (0.00x) | +90.2 ms (+165.5%, 2.65x) | 3/3 / 3/3 | 3/3 / 3/3 |
| `default` | `concurrent_disjoint_mixed` | 1 | 410.6 ms (402.3–445.0) (1.00x) | 945.8 ms (910.5–1048.5) (1.00x) | +535.2 ms (+130.3%, 2.30x) | 3/3 / 3/3 | 3/3 / 3/3 |
| `default` | `concurrent_disjoint_mixed` | 3 | 536.0 ms (492.5–536.9) (3.00x) | 1091.8 ms (1056.0–1303.0) (3.00x) | +555.7 ms (+103.7%, 2.04x) | 3/3 / 3/3 | 3/3 / 3/3 |
| `default` | `concurrent_disjoint_mixed` | 6 | 774.3 ms (669.0–788.4) (6.00x) | 2021.5 ms (1703.9–2066.7) (6.00x) | +1247.2 ms (+161.1%, 2.61x) | 3/3 / 3/3 | 3/3 / 3/3 |
| `strict_validated` | `concurrent_warm_large` | 1 | 60.8 ms (57.5–81.2) (0.00x) | 115.6 ms (101.1–182.6) (0.00x) | +54.9 ms (+90.3%, 1.90x) | 3/3 / 3/3 | 3/3 / 3/3 |
| `strict_validated` | `concurrent_warm_large` | 3 | 63.5 ms (62.9–77.8) (0.00x) | 121.4 ms (114.0–138.1) (0.00x) | +57.9 ms (+91.3%, 1.91x) | 3/3 / 3/3 | 3/3 / 3/3 |
| `strict_validated` | `concurrent_warm_large` | 6 | 73.5 ms (73.1–89.9) (0.00x) | 128.2 ms (126.5–131.8) (0.00x) | +54.7 ms (+74.3%, 1.74x) | 3/3 / 3/3 | 3/3 / 3/3 |
| `strict_validated` | `concurrent_warm_tree` | 1 | 82.1 ms (79.1–86.1) (0.00x) | 101.0 ms (89.7–101.8) (0.00x) | +18.9 ms (+23.0%, 1.23x) | 3/3 / 3/3 | 3/3 / 3/3 |
| `strict_validated` | `concurrent_warm_tree` | 3 | 87.8 ms (86.0–90.6) (0.00x) | 107.2 ms (102.1–111.6) (0.00x) | +19.5 ms (+22.2%, 1.22x) | 3/3 / 3/3 | 3/3 / 3/3 |
| `strict_validated` | `concurrent_warm_tree` | 6 | 111.9 ms (110.0–113.5) (0.00x) | 153.1 ms (136.5–189.5) (0.00x) | +41.1 ms (+36.8%, 1.37x) | 3/3 / 3/3 | 3/3 / 3/3 |

## CAS corruption detection & recovery (size-preserving 1-byte bit-flips)

| Mode | Probe | Baseline outcome (wall) | Candidate outcome (wall) | Baseline recovery | Candidate recovery |
| --- | --- | --- | --- | ---: | ---: |
| `default` | `corrupt_large_output_blob` | **`SILENT_CORRUPTION`** (49.3 ms) | **`auto_recovered_in_place`** (375.0 ms) | unrecovered | 375.0 ms |
| `default` | `corrupt_large_input_blob` | **`SILENT_CORRUPTION`** (212.1 ms) | **`auto_recovered_in_place`** (464.8 ms) | unrecovered | 464.8 ms |
| `default` | `corrupt_tree_output_member_blob` | **`SILENT_CORRUPTION`** (49.8 ms) | **`auto_recovered_in_place`** (890.1 ms) | unrecovered | 890.1 ms |
| `default` | `corrupt_tree_input_member_blob` | **`SILENT_CORRUPTION`** (541.1 ms) | **`auto_recovered_in_place`** (1353.2 ms) | unrecovered | 1353.2 ms |
| `default` | `corrupt_tree_manifest_blob` | **`SILENT_CORRUPTION`** (445.0 ms) | **`auto_recovered_in_place`** (867.9 ms) | unrecovered | 867.9 ms |
| `default` | `corrupt_concurrent_large` | **`SILENT_CORRUPTION`** (61.9 ms) | **`auto_recovered_in_place`** (369.3 ms) | unrecovered | n/a |
| `strict_validated` | `corrupt_large_output_blob` | `failed_closed_clean_store_required` (82.2 ms) | **`auto_recovered_in_place`** (401.7 ms) | 490.6 ms | 401.7 ms |
| `strict_validated` | `corrupt_large_input_blob` | `failed_closed_clean_store_required` (68.2 ms) | **`auto_recovered_in_place`** (482.5 ms) | 501.5 ms | 482.5 ms |
| `strict_validated` | `corrupt_tree_output_member_blob` | `failed_closed_clean_store_required` (91.2 ms) | **`auto_recovered_in_place`** (903.9 ms) | 1147.7 ms | 903.9 ms |
| `strict_validated` | `corrupt_tree_input_member_blob` | `failed_closed_clean_store_required` (64.9 ms) | **`auto_recovered_in_place`** (1269.5 ms) | 1097.4 ms | 1269.5 ms |
| `strict_validated` | `corrupt_tree_manifest_blob` | `failed_closed_clean_store_required` (564.1 ms) | **`auto_recovered_in_place`** (918.2 ms) | 1548.2 ms | 918.2 ms |
| `strict_validated` | `corrupt_concurrent_large` | `failed_closed_clean_store_required` (73.7 ms) | **`auto_recovered_in_place`** (424.0 ms) | n/a | n/a |
| `sample_100` | `corrupt_large_output_blob` | `failed_closed_clean_store_required` (389.7 ms) | **`auto_recovered_in_place`** (464.6 ms) | 756.8 ms | 464.6 ms |
| `sample_100` | `corrupt_large_input_blob` | `failed_closed_clean_store_required` (172.2 ms) | **`auto_recovered_in_place`** (409.4 ms) | 469.8 ms | 409.4 ms |
| `sample_100` | `corrupt_tree_output_member_blob` | `failed_closed_clean_store_required` (816.4 ms) | **`auto_recovered_in_place`** (1113.3 ms) | 1753.4 ms | 1113.3 ms |
| `sample_100` | `corrupt_tree_input_member_blob` | `failed_closed_clean_store_required` (314.9 ms) | **`auto_recovered_in_place`** (1261.9 ms) | 1274.0 ms | 1261.9 ms |
| `sample_100` | `corrupt_tree_manifest_blob` | **`SILENT_CORRUPTION`** (764.5 ms) | **`auto_recovered_in_place`** (1134.6 ms) | unrecovered | 1134.6 ms |

## Disk & memory pressure summary

| Metric | Observed value |
| --- | --- |
| Hard scratch cap | `1536 MiB` (<= 2048 MiB) |
| Observed peak scratch usage | `153.84 MiB` |
| Peak shared-CAS physical usage | `102.2 MiB` |
| Peak single-worker RSS (`wait4`) | `79.02 MiB` |
| Peak sampled concurrent aggregate RSS | `268.16 MiB` |
| Peak sum of per-worker `wait4` max RSS | `254.5 MiB` |
| Total end-to-end runtime | `392.35 s` |

## Reproduce

```sh
# Offline harness unit & schema tests (no network, no Rust builds)
nix develop --command python3 -B -m unittest discover -s scripts/bench-integrity -p 'test_*.py'

# Baseline-only measurement on frozen pre-change target/assurance/anneal
nix develop --command python3 -B scripts/bench-integrity/run.py --baseline target/assurance/anneal --jsonl docs/benchmarks/integrity-baseline.jsonl --summary-json docs/benchmarks/integrity-baseline-summary.json --report-md docs/benchmarks/integrity-baseline.md

# Paired comparison with a freshly built candidate
nix develop --command python3 -B scripts/bench-integrity/run.py --baseline target/assurance/anneal --candidate target/debug/anneal --require-candidate-flags --single-rounds 3 --concurrency-rounds 3 --sample-rounds 4 --large-file-mib 24 --tree-files 1024 --tree-out-files 256 --workers 1,3,6 --sample-percents 10,25,100 --max-scratch-mib 1536 --jsonl docs/benchmarks/integrity-paired.jsonl --summary-json docs/benchmarks/integrity-paired-summary.json --report-md docs/benchmarks/integrity-paired.md
```
