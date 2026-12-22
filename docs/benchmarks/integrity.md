# Paired CAS Hash-on-Use Integrity Benchmarks

> **Status:** Interleaved AB/BA paired CAS hash-on-use benchmark on `macOS-27.2.1-arm64-arm-64bit-Mach-O` comparing frozen baseline `<repo>/target/assurance/anneal` against candidate `<repo>/target/integrity/latest/anneal`. [Sanitized records](integrity.jsonl) and [summary](preflight.zip "ZIP member integrity-summary.json").

Harness: [scripts/bench-integrity/run.py](../../scripts/bench-integrity/run.py) (offline tests: [scripts/bench-integrity/test_bench_integrity.py](../../scripts/bench-integrity/test_bench_integrity.py)).

## Key observations

- **[INFO] Cross-binary digest equivalence verified across all 11 fresh cold controls:** Baseline and candidate emitted bit-identical SHA-256 output digests (and verified CAS blob bytes) for every large-file, directory-tree, and mixed-shard variant.
- **[HIGH] [baseline] Default mode silently served corrupted CAS bytes on 6/6 probes:** Silent corruption observed on: `corrupt_concurrent_large`, `corrupt_large_input_blob`, `corrupt_large_output_blob`, `corrupt_tree_input_member_blob`, `corrupt_tree_manifest_blob`, `corrupt_tree_output_member_blob`.
- **[INFO] [candidate] Default mode detected and recovered in-place on 6/6 CAS corruption probes:** Zero silent corruptions; in-place recovery verified on: `corrupt_concurrent_large`, `corrupt_large_input_blob`, `corrupt_large_output_blob`, `corrupt_tree_input_member_blob`, `corrupt_tree_manifest_blob`, `corrupt_tree_output_member_blob`.
- **[INFO] Paired candidate vs baseline latency deltas (default mode):** `large_file` warm: +29.2 ms (+63.0%, 1.63x); `large_file` edit: +78.7 ms (+34.4%, 1.34x); `many_file_tree` warm: +88.2 ms (+160.3%, 2.60x); `many_file_tree` edit: +257.0 ms (+37.8%, 1.38x).
- **[INFO] Paired shared-CAS multi-agent concurrency deltas (default mode):** `concurrent_warm_large` (6w): +96.3 ms (+145.8%, 2.46x); `concurrent_warm_tree` (6w): +163.7 ms (+229.6%, 3.30x); `concurrent_disjoint_mixed` (6w): +521.8 ms (+48.3%, 1.48x).

## Environment and measured binaries

| Component | Value |
| --- | --- |
| Host | `macOS-27.2.1-arm64-arm-64bit-Mach-O` (`arm64`, 14 CPUs) |
| Host load average (preflight) | `13.6 / 10.95 / 13.5` |
| `baseline` binary | `<repo>/target/assurance/anneal` (`anneal 0.0.0`, SHA-256 `cd4b399d49bfa785…`) |
| `baseline` discovered integrity flags | `--verify-macro-inputs` |
| `baseline` `cache` subcommands | `gc, help, quarantine, serve, stats` |
| `candidate` binary | `<repo>/target/integrity/latest/anneal` (`anneal 0.0.0`, SHA-256 `e36e6a34e37beb0c…`) |
| `candidate` discovered integrity flags | `--verify-macro-inputs` |
| `candidate` `cache` subcommands | `evidence, gc, help, quarantine, serve, stats` |
| Workload shape | large files `3 × 24 MiB` (72 MiB), tree `1024+256` files, workers `[1, 3, 6]` |
| Resource bounds | scratch cap `1536 MiB` (<= 2048 MiB), peak scratch `153.83 MiB`, peak store phys `102.2 MiB`, total wall `386.38 s` |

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
| `baseline` | `large_base` | `//:large_bundle` | 597.8 ms | 3/0 | 2 out + 0 tree | pass |
| `baseline` | `large_edit` | `//:large_bundle` | 449.7 ms | 3/0 | 2 out + 0 tree | pass |
| `baseline` | `mixed_base` | `//:mixed_bundle` | 1356.2 ms | 10/0 | 2 out + 0 tree | pass |
| `baseline` | `mixed_disjoint_0` | `//:mixed_bundle` | 1518.2 ms | 10/0 | 2 out + 0 tree | pass |
| `baseline` | `mixed_disjoint_1` | `//:mixed_bundle` | 1590.7 ms | 10/0 | 2 out + 0 tree | pass |
| `baseline` | `mixed_disjoint_2` | `//:mixed_bundle` | 1279.0 ms | 10/0 | 2 out + 0 tree | pass |
| `baseline` | `mixed_disjoint_3` | `//:mixed_bundle` | 1308.0 ms | 10/0 | 2 out + 0 tree | pass |
| `baseline` | `mixed_disjoint_4` | `//:mixed_bundle` | 1354.8 ms | 10/0 | 2 out + 0 tree | pass |
| `baseline` | `mixed_disjoint_5` | `//:mixed_bundle` | 1305.3 ms | 10/0 | 2 out + 0 tree | pass |
| `baseline` | `tree_base` | `//:tree_bundle` | 1261.0 ms | 2/0 | 2 out + 256 tree | pass |
| `baseline` | `tree_edit` | `//:tree_bundle` | 1129.2 ms | 2/0 | 2 out + 256 tree | pass |
| `candidate` | `large_base` | `//:large_bundle` | 529.5 ms | 3/0 | 2 out + 0 tree | pass |
| `candidate` | `large_edit` | `//:large_bundle` | 605.1 ms | 3/0 | 2 out + 0 tree | pass |
| `candidate` | `mixed_base` | `//:mixed_bundle` | 2369.4 ms | 10/0 | 2 out + 0 tree | pass |
| `candidate` | `mixed_disjoint_0` | `//:mixed_bundle` | 2659.2 ms | 10/0 | 2 out + 0 tree | pass |
| `candidate` | `mixed_disjoint_1` | `//:mixed_bundle` | 2044.5 ms | 10/0 | 2 out + 0 tree | pass |
| `candidate` | `mixed_disjoint_2` | `//:mixed_bundle` | 2080.8 ms | 10/0 | 2 out + 0 tree | pass |
| `candidate` | `mixed_disjoint_3` | `//:mixed_bundle` | 2098.2 ms | 10/0 | 2 out + 0 tree | pass |
| `candidate` | `mixed_disjoint_4` | `//:mixed_bundle` | 1978.9 ms | 10/0 | 2 out + 0 tree | pass |
| `candidate` | `mixed_disjoint_5` | `//:mixed_bundle` | 1947.5 ms | 10/0 | 2 out + 0 tree | pass |
| `candidate` | `tree_base` | `//:tree_bundle` | 2088.4 ms | 2/0 | 2 out + 256 tree | pass |
| `candidate` | `tree_edit` | `//:tree_bundle` | 2003.4 ms | 2/0 | 2 out + 256 tree | pass |

## Single-worker lifecycle: large files & many-file directory trees

Separate `anneal reproducibility check` setup timings for `strict_validated` mode:

- `baseline` `//:large_bundle`: 1054.5 ms (977.7–1103.9) (n=6)
- `baseline` `//:tree_bundle`: 3168.4 ms (2906.6–4129.8) (n=6)
- `candidate` `//:large_bundle`: 1203.7 ms (1105.7–1513.6) (n=6)
- `candidate` `//:tree_bundle`: 4889.4 ms (4462.7–5500.8) (n=6)

### Paired comparison (`candidate` vs `baseline`)

| Mode | Workload | Phase | Baseline median (min–max) | Candidate median (min–max) | Delta (cand vs base) | Verified (B / C) |
| --- | --- | --- | ---: | ---: | ---: | --- |
| `default` | `large_file` | `cold` | 449.3 ms (444.4–482.8) | 460.1 ms (427.1–484.0) | +10.9 ms (+2.4%, 1.02x) | 3/3 / 3/3 |
| `default` | `large_file` | `warm` | 46.4 ms (32.3–61.8) | 75.6 ms (67.0–89.1) | +29.2 ms (+63.0%, 1.63x) | 3/3 / 3/3 |
| `default` | `large_file` | `edit` | 228.6 ms (216.8–264.9) | 307.4 ms (285.8–361.0) | +78.7 ms (+34.4%, 1.34x) | 3/3 / 3/3 |
| `default` | `large_file` | `recheck_cache` | 441.6 ms (438.0–520.4) | 520.8 ms (473.1–735.2) | +79.2 ms (+17.9%, 1.18x) | 3/3 / 3/3 |
| `default` | `many_file_tree` | `cold` | 1155.0 ms (1151.5–1260.9) | 1773.2 ms (1743.4–2000.8) | +618.2 ms (+53.5%, 1.53x) | 3/3 / 3/3 |
| `default` | `many_file_tree` | `warm` | 55.0 ms (55.0–63.3) | 143.2 ms (107.9–166.2) | +88.2 ms (+160.3%, 2.60x) | 3/3 / 3/3 |
| `default` | `many_file_tree` | `edit` | 680.4 ms (651.7–755.4) | 937.4 ms (902.3–1238.8) | +257.0 ms (+37.8%, 1.38x) | 3/3 / 3/3 |
| `default` | `many_file_tree` | `recheck_cache` | 1055.7 ms (1022.3–1084.3) | 1227.2 ms (1219.7–1592.9) | +171.5 ms (+16.2%, 1.16x) | 3/3 / 3/3 |
| `strict_validated` | `large_file` | `cold` | 534.4 ms (446.4–540.3) | 535.6 ms (532.9–588.3) | +1.2 ms (+0.2%, 1.00x) | 3/3 / 3/3 |
| `strict_validated` | `large_file` | `warm` | 107.9 ms (80.8–108.9) | 96.3 ms (78.8–98.2) | -11.6 ms (-10.7%, 0.89x) | 3/3 / 3/3 |
| `strict_validated` | `large_file` | `edit` | 295.0 ms (277.4–404.8) | 357.7 ms (308.3–364.6) | +62.6 ms (+21.2%, 1.21x) | 3/3 / 3/3 |
| `strict_validated` | `many_file_tree` | `cold` | 1402.7 ms (1267.1–1728.0) | 2050.0 ms (1829.0–2545.0) | +647.3 ms (+46.1%, 1.46x) | 3/3 / 3/3 |
| `strict_validated` | `many_file_tree` | `warm` | 106.1 ms (103.5–135.2) | 132.9 ms (130.9–140.1) | +26.9 ms (+25.3%, 1.25x) | 3/3 / 3/3 |
| `strict_validated` | `many_file_tree` | `edit` | 757.3 ms (714.0–921.5) | 1138.0 ms (978.0–1312.6) | +380.8 ms (+50.3%, 1.50x) | 3/3 / 3/3 |

## Probabilistic sampling (`--cache-sample-percent` on 10-action `//:mixed_bundle`)

| Sample % | Baseline wall (obs rate) | Candidate wall (obs rate) | Delta (cand vs base) | Verified (B / C) |
| ---: | ---: | ---: | ---: | --- |
| `0%` | 63.4 ms (61.2–65.6) (0.0%) | 104.9 ms (104.4–105.4) (0.0%) | +41.5 ms (+65.3%, 1.65x) | 2/2 / 2/2 |
| `10%` | 613.7 ms (466.0–761.4) (20.0%) | 252.5 ms (247.4–257.6) (10.0%) | -361.2 ms (-58.9%, 0.41x) | 2/2 / 2/2 |
| `25%` | 738.8 ms (705.0–772.6) (45.0%) | 380.1 ms (211.0–549.2) (10.0%) | -358.7 ms (-48.5%, 0.51x) | 2/2 / 2/2 |
| `100%` | 1578.3 ms (1405.3–1751.3) (100.0%) | 1876.4 ms (1817.8–1935.1) (100.0%) | +298.2 ms (+18.9%, 1.19x) | 2/2 / 2/2 |

## Shared-CAS multi-agent concurrency (<= 6 workers)

| Mode | Scenario | Workers | Baseline makespan (amp) | Candidate makespan (amp) | Delta (cand vs base) | All OK (B/C) | Verified (B/C) |
| --- | --- | ---: | ---: | ---: | ---: | --- | --- |
| `default` | `concurrent_cold_large` | 1 | 471.2 ms (471.2–471.2) (1.00x) | 455.2 ms (455.2–455.2) (1.00x) | -16.0 ms (-3.4%, 0.97x) | 1/1 / 1/1 | 1/1 / 1/1 |
| `default` | `concurrent_cold_large` | 3 | 511.3 ms (511.3–511.3) (1.00x) | 573.8 ms (573.8–573.8) (1.00x) | +62.4 ms (+12.2%, 1.12x) | 1/1 / 1/1 | 1/1 / 1/1 |
| `default` | `concurrent_cold_large` | 6 | 467.6 ms (467.6–467.6) (1.00x) | 603.5 ms (603.5–603.5) (1.00x) | +136.0 ms (+29.1%, 1.29x) | 1/1 / 1/1 | 1/1 / 1/1 |
| `default` | `concurrent_warm_large` | 1 | 39.0 ms (39.0–39.0) (0.00x) | 68.3 ms (68.3–68.3) (0.00x) | +29.3 ms (+74.9%, 1.75x) | 1/1 / 1/1 | 1/1 / 1/1 |
| `default` | `concurrent_warm_large` | 3 | 54.4 ms (54.4–54.4) (0.00x) | 93.7 ms (93.7–93.7) (0.00x) | +39.3 ms (+72.3%, 1.72x) | 1/1 / 1/1 | 1/1 / 1/1 |
| `default` | `concurrent_warm_large` | 6 | 66.1 ms (66.1–66.1) (0.00x) | 162.4 ms (162.4–162.4) (0.00x) | +96.3 ms (+145.8%, 2.46x) | 1/1 / 1/1 | 1/1 / 1/1 |
| `default` | `concurrent_cold_tree` | 1 | 1319.8 ms (1319.8–1319.8) (1.00x) | 1933.9 ms (1933.9–1933.9) (1.00x) | +614.0 ms (+46.5%, 1.47x) | 1/1 / 1/1 | 1/1 / 1/1 |
| `default` | `concurrent_cold_tree` | 3 | 1317.8 ms (1317.8–1317.8) (1.00x) | 1827.1 ms (1827.1–1827.1) (1.00x) | +509.3 ms (+38.6%, 1.39x) | 1/1 / 1/1 | 1/1 / 1/1 |
| `default` | `concurrent_cold_tree` | 6 | 1410.4 ms (1410.4–1410.4) (1.00x) | 1952.7 ms (1952.7–1952.7) (1.00x) | +542.3 ms (+38.5%, 1.38x) | 1/1 / 1/1 | 1/1 / 1/1 |
| `default` | `concurrent_warm_tree` | 1 | 57.4 ms (57.4–57.4) (0.00x) | 127.9 ms (127.9–127.9) (0.00x) | +70.5 ms (+122.9%, 2.23x) | 1/1 / 1/1 | 1/1 / 1/1 |
| `default` | `concurrent_warm_tree` | 3 | 81.9 ms (81.9–81.9) (0.00x) | 141.4 ms (141.4–141.4) (0.00x) | +59.5 ms (+72.6%, 1.73x) | 1/1 / 1/1 | 1/1 / 1/1 |
| `default` | `concurrent_warm_tree` | 6 | 71.3 ms (71.3–71.3) (0.00x) | 235.0 ms (235.0–235.0) (0.00x) | +163.7 ms (+229.6%, 3.30x) | 1/1 / 1/1 | 1/1 / 1/1 |
| `default` | `concurrent_disjoint_mixed` | 1 | 552.8 ms (552.8–552.8) (1.00x) | 895.5 ms (895.5–895.5) (1.00x) | +342.7 ms (+62.0%, 1.62x) | 1/1 / 1/1 | 1/1 / 1/1 |
| `default` | `concurrent_disjoint_mixed` | 3 | 651.1 ms (651.1–651.1) (3.00x) | 1142.2 ms (1142.2–1142.2) (3.00x) | +491.1 ms (+75.4%, 1.75x) | 1/1 / 1/1 | 1/1 / 1/1 |
| `default` | `concurrent_disjoint_mixed` | 6 | 1081.2 ms (1081.2–1081.2) (6.00x) | 1603.0 ms (1603.0–1603.0) (6.00x) | +521.8 ms (+48.3%, 1.48x) | 1/1 / 1/1 | 1/1 / 1/1 |
| `strict_validated` | `concurrent_warm_large` | 1 | 80.5 ms (80.5–80.5) (0.00x) | 128.9 ms (128.9–128.9) (0.00x) | +48.4 ms (+60.2%, 1.60x) | 1/1 / 1/1 | 1/1 / 1/1 |
| `strict_validated` | `concurrent_warm_large` | 3 | 129.5 ms (129.5–129.5) (0.00x) | 135.0 ms (135.0–135.0) (0.00x) | +5.5 ms (+4.2%, 1.04x) | 1/1 / 1/1 | 1/1 / 1/1 |
| `strict_validated` | `concurrent_warm_large` | 6 | 157.3 ms (157.3–157.3) (0.00x) | 128.7 ms (128.7–128.7) (0.00x) | -28.6 ms (-18.2%, 0.82x) | 1/1 / 1/1 | 1/1 / 1/1 |
| `strict_validated` | `concurrent_warm_tree` | 1 | 98.7 ms (98.7–98.7) (0.00x) | 147.1 ms (147.1–147.1) (0.00x) | +48.4 ms (+49.0%, 1.49x) | 1/1 / 1/1 | 1/1 / 1/1 |
| `strict_validated` | `concurrent_warm_tree` | 3 | 187.3 ms (187.3–187.3) (0.00x) | 139.9 ms (139.9–139.9) (0.00x) | -47.4 ms (-25.3%, 0.75x) | 1/1 / 1/1 | 1/1 / 1/1 |
| `strict_validated` | `concurrent_warm_tree` | 6 | 179.3 ms (179.3–179.3) (0.00x) | 175.8 ms (175.8–175.8) (0.00x) | -3.5 ms (-1.9%, 0.98x) | 1/1 / 1/1 | 1/1 / 1/1 |

## CAS corruption detection & recovery (size-preserving 1-byte bit-flips)

| Mode | Probe | Baseline outcome (wall) | Candidate outcome (wall) | Baseline recovery | Candidate recovery |
| --- | --- | --- | --- | ---: | ---: |
| `default` | `corrupt_large_output_blob` | **`SILENT_CORRUPTION`** (77.0 ms) | **`auto_recovered_in_place`** (348.7 ms) | unrecovered | 348.7 ms |
| `default` | `corrupt_large_input_blob` | **`SILENT_CORRUPTION`** (261.8 ms) | **`auto_recovered_in_place`** (467.5 ms) | unrecovered | 467.5 ms |
| `default` | `corrupt_tree_output_member_blob` | **`SILENT_CORRUPTION`** (87.2 ms) | **`auto_recovered_in_place`** (815.6 ms) | unrecovered | 815.6 ms |
| `default` | `corrupt_tree_input_member_blob` | **`SILENT_CORRUPTION`** (659.1 ms) | **`auto_recovered_in_place`** (1401.8 ms) | unrecovered | 1401.8 ms |
| `default` | `corrupt_tree_manifest_blob` | **`SILENT_CORRUPTION`** (731.6 ms) | **`auto_recovered_in_place`** (905.7 ms) | unrecovered | 905.7 ms |
| `default` | `corrupt_concurrent_large` | **`SILENT_CORRUPTION`** (106.8 ms) | **`auto_recovered_in_place`** (365.9 ms) | unrecovered | n/a |
| `strict_validated` | `corrupt_large_output_blob` | `failed_closed_clean_store_required` (107.4 ms) | **`auto_recovered_in_place`** (381.9 ms) | 612.0 ms | 381.9 ms |
| `strict_validated` | `corrupt_large_input_blob` | `failed_closed_clean_store_required` (83.8 ms) | **`auto_recovered_in_place`** (508.5 ms) | 568.2 ms | 508.5 ms |
| `strict_validated` | `corrupt_tree_output_member_blob` | `failed_closed_clean_store_required` (118.1 ms) | **`auto_recovered_in_place`** (914.8 ms) | 1510.5 ms | 914.8 ms |
| `strict_validated` | `corrupt_tree_input_member_blob` | `failed_closed_clean_store_required` (113.4 ms) | **`auto_recovered_in_place`** (1711.0 ms) | 1496.6 ms | 1711.0 ms |
| `strict_validated` | `corrupt_tree_manifest_blob` | `failed_closed_clean_store_required` (966.7 ms) | **`auto_recovered_in_place`** (1013.2 ms) | 2598.3 ms | 1013.2 ms |
| `strict_validated` | `corrupt_concurrent_large` | `failed_closed_clean_store_required` (114.1 ms) | **`auto_recovered_in_place`** (655.4 ms) | n/a | n/a |
| `sample_100` | `corrupt_large_output_blob` | `failed_closed_clean_store_required` (634.8 ms) | **`auto_recovered_in_place`** (484.2 ms) | 1070.5 ms | 484.2 ms |
| `sample_100` | `corrupt_large_input_blob` | `failed_closed_clean_store_required` (223.5 ms) | **`auto_recovered_in_place`** (501.1 ms) | 786.9 ms | 501.1 ms |
| `sample_100` | `corrupt_tree_output_member_blob` | `failed_closed_clean_store_required` (1151.1 ms) | **`auto_recovered_in_place`** (1677.0 ms) | 2490.8 ms | 1677.0 ms |
| `sample_100` | `corrupt_tree_input_member_blob` | `failed_closed_clean_store_required` (467.2 ms) | **`auto_recovered_in_place`** (1330.0 ms) | 2095.7 ms | 1330.0 ms |
| `sample_100` | `corrupt_tree_manifest_blob` | **`SILENT_CORRUPTION`** (1081.4 ms) | **`auto_recovered_in_place`** (1366.9 ms) | unrecovered | 1366.9 ms |

## Disk & memory pressure summary

| Metric | Observed value |
| --- | --- |
| Hard scratch cap | `1536 MiB` (<= 2048 MiB) |
| Observed peak scratch usage | `153.83 MiB` |
| Peak shared-CAS physical usage | `102.2 MiB` |
| Peak single-worker RSS (`wait4`) | `79.8 MiB` |
| Peak sampled concurrent aggregate RSS | `266.66 MiB` |
| Peak sum of per-worker `wait4` max RSS | `233.73 MiB` |
| Total end-to-end runtime | `386.38 s` |

## Reproduce

```sh
# Offline harness unit & schema tests (no network, no Rust builds)
nix develop --command python3 -B -m unittest discover -s scripts/bench-integrity -p 'test_*.py'

# Baseline-only measurement on frozen pre-change target/assurance/anneal
nix develop --command python3 -B scripts/bench-integrity/run.py --baseline target/assurance/anneal --jsonl docs/benchmarks/integrity-baseline.jsonl --summary-json docs/benchmarks/integrity-baseline-summary.json --report-md docs/benchmarks/integrity-baseline.md

# Paired comparison with a freshly built candidate
nix develop --command python3 -B scripts/bench-integrity/run.py --baseline target/assurance/anneal --candidate target/debug/anneal --require-candidate-flags --single-rounds 3 --concurrency-rounds 1 --sample-rounds 2 --large-file-mib 24 --tree-files 1024 --tree-out-files 256 --workers 1,3,6 --sample-percents 10,25,100 --max-scratch-mib 1536 --jsonl docs/benchmarks/integrity.jsonl --summary-json docs/benchmarks/integrity-summary.json --report-md docs/benchmarks/integrity.md
```
