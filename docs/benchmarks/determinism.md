# Execution strategy & determinism benchmarks

> **Status:** Paired execution-strategy measurements on `macOS-27.2.1-arm64-arm-64bit-Mach-O` using `target/determinism/anneal` (`--execution-policy` verified by preflight). Raw sanitized records: [determinism.jsonl](determinism.jsonl); aggregated summary: [determinism-summary.json](preflight.zip).

Harness: [scripts/bench-determinism/run.py](../../scripts/bench-determinism/run.py) (offline tests: [scripts/bench-determinism/test_bench_determinism.py](../../scripts/bench-determinism/test_bench_determinism.py)).

## Environment and measured binaries

| Component | Observed value |
| --- | --- |
| Host | `macOS-27.2.1-arm64-arm-64bit-Mach-O` (`arm64`, 14 CPUs) |
| Host load average (at preflight) | `12.59 / 11.06 / 12.14` |
| Anneal binary | `target/determinism/anneal` (`anneal 0.0.0`) |
| Anneal binary SHA-256 | `d9bee531bf97c4f3bb97e0106ef199ccc1b75aa3ea53362855807dd7373753e0` |
| `anneal-rustc-wrapper` SHA-256 | `344d2ca2e079509b0837fae0a4c7dee81dfcc0b0f039ac9350630abfe5dc2024` |
| Nix toolchain manifest | `5rbkp94lkcnj0z6iwhzzpzy3l3l372wp-anneal-toolchains.json` (SHA-256 `87bf77241a272156…`) |
| Native tools | ar: `LLVM (http://llvm.org/):`; cc: `clang version 21.1.8`; node: `v22.22.3`; python3: `Python 3.13.13` |
| Temp disk cap per trial | `1024 MiB` (serial execution, immediate purge) |

## Preflight capability matrix

Every strategy is empirically probed before benchmarking. Unsupported policies are recorded explicitly and never silently compared through ignored environment variables.

| Strategy | Status | Direct probe | Scenario forwarding | Preflight finding |
| --- | --- | --- | --- | --- |
| `native` | **SUPPORTED** | pass | n/a | All native baseline tools (python3, node, cc, ar) available (offline workflows only; upstream scenarios use anneal scenario) |
| `native-normalized` | **SUPPORTED** | pass | n/a | Native tools with cooperative normalized env (SOURCE_DATE_EPOCH/TZ/LC_ALL/LANG/ZERO_AR_DATE); offline workflows only |
| `anneal-baseline` | **SUPPORTED** | pass | pass | Baseline Anneal invocation without --execution-policy flag |
| `anneal-standard` | **SUPPORTED** | pass | pass | Verified `--execution-policy standard` + ANNEAL_EXECUTION_POLICY=standard (direct + scenario forwarding confirmed) |
| `anneal-normalized` | **SUPPORTED** | pass | pass | Verified `--execution-policy normalized` + ANNEAL_EXECUTION_POLICY=normalized (direct + scenario forwarding confirmed) |
| `anneal-hermit` | **UNSUPPORTED** | no | no | Hermit requires Linux x86_64; host is Darwin arm64 (unavailable); CLI probe returned rc=2: error: hermit execution backend requires Linux x86_64, but this host is macos/aarch64 (refusing to emulate or fall back; see docs/hermit.md) |

## Upstream workflows (`anneal scenario`)

Selected pinned upstream scenarios from `scripts/fixtures/corpus/scenarios/*.toml` run serially (one project at a time) with per-trial isolated `TMPDIR` purged immediately after each trial and interleaved strategy ordering across rounds.

| Project | Strategy | Rounds (Pass) | Total scenario | Baseline | Fault | Warm parity | Clean parity | Warm hits | Build digests (clean=warm) | Peak tmp |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- | ---: |
| `unified` (`unifiedjs/unified` 11.0.5) | `anneal-standard` | 2/2 | 13.65 s (11.27–16.03) | 2.59 s (2.40–2.78) | 1.48 s (1.44–1.53) | 1.38 s (1.27–1.49) | 2.76 s (2.48–3.03) | 17 | all match | 112.5 MiB |
| `unified` (`unifiedjs/unified` 11.0.5) | `anneal-normalized` | 2/2 | 11.02 s (10.03–12.02) | 2.41 s (2.19–2.63) | 1.27 s (1.20–1.35) | 1.27 s (1.16–1.39) | 2.72 s (2.63–2.80) | 17 | all match | 112.5 MiB |
| `lz4` (`lz4/lz4` v1.10.0) | `anneal-standard` | 2/2 | 22.29 s (21.43–23.16) | 4.23 s (3.87–4.59) | 4.00 s (3.92–4.07) | 3.95 s (3.75–4.14) | 4.15 s (3.99–4.31) | 2 | all match | 9.9 MiB |
| `lz4` (`lz4/lz4` v1.10.0) | `anneal-normalized` | 2/2 | 17.58 s (17.46–17.70) | 4.18 s (4.14–4.23) | 4.17 s (4.03–4.31) | 4.00 s (3.79–4.20) | 4.17 s (3.92–4.43) | 2 | all match | 9.9 MiB |
| `click` (`pallets/click` 8.1.8) | `anneal-standard` | 2/2 | 32.52 s (28.68–36.36) | 8.11 s (7.53–8.70) | 6.39 s (6.32–6.46) | 6.26 s (5.77–6.75) | 8.03 s (7.94–8.12) | 11 | diff (python_workspace env //tools/python:env) | 290.7 MiB |
| `click` (`pallets/click` 8.1.8) | `anneal-normalized` | 2/2 | 32.86 s (32.12–33.60) | 9.55 s (8.22–10.88) | 6.27 s (6.10–6.45) | 5.64 s (5.45–5.82) | 9.86 s (8.55–11.17) | 11 | diff (python_workspace env //tools/python:env) | 288.6 MiB |

_Note on build digests:_ excludes ephemeral test log outputs (`results.txt`, which include per-test wall-clock durations from `node --test` and `pytest`). Any remaining build-action digest differences between clean and warm runs are listed explicitly in the table above.

### Paired overhead: `anneal-normalized` vs `anneal-standard`

| Project | Total scenario delta | Clean verify delta | Warm verify delta | Clean build digests (`normalized` vs `standard`) |
| --- | ---: | ---: | ---: | --- |
| `unified` | -2626.5 ms (-19.2%) | -40.0 ms (-1.5%) | -106.0 ms (-7.7%) | identical |
| `lz4` | -4713.0 ms (-21.1%) | +25.5 ms (+0.6%) | +49.0 ms (+1.2%) | identical |
| `click` | +338.0 ms (+1.0%) | +1827.5 ms (+22.7%) | -621.0 ms (-9.9%) | differ (python_workspace env //tools/python:env) |

### Click follow-up after repairing Python environment metadata

The original measurements above exposed one variable build output. Two independent
installs differed in seven wheel `RECORD` files. Each still listed the hash and
size of a deleted `uv_cache.json`. The Python rule now removes those rows and
updates the hashes and sizes of rewritten launchers and direct URLs. All files
matched across two new installs.

A [separate post-fix replay](determinism-click-recheck.jsonl) ran the pinned
650-case Click scenario once per policy. Both caught the expected fault and
passed recovery. All build digests matched between cold and warm installs and
across policies. This extra round checks correctness and is excluded from the
timing comparisons above.

## Comparable repeated offline workflows

Measured offline with zero network access using the exact same Nix toolchains (1 discarded warmup + repeated interleaved paired rounds per workflow). Native strategies have no build cache and re-execute all steps on `warm_noop`.

### Offline workflow: `api-client`

| Phase | Strategy | Measured rounds (Pass) | Median wall (min–max) | Executed / Local hits | Build digests stable |
| --- | --- | ---: | ---: | ---: | --- |
| `cold` | `native` | 5/5 | 207.6 ms (176.5–224.4) | 3 / 0 | yes |
| `cold` | `native-normalized` | 5/5 | 217.4 ms (165.0–255.5) | 3 / 0 | yes |
| `cold` | `anneal-standard` | 5/5 | 1197.9 ms (867.6–1547.4) | 7 / 0 | yes |
| `cold` | `anneal-normalized` | 5/5 | 1230.5 ms (915.9–1517.8) | 7 / 0 | yes |
| `warm_noop` | `native` | 5/5 | 204.5 ms (166.6–268.9) | 3 / 0 | yes |
| `warm_noop` | `native-normalized` | 5/5 | 213.5 ms (157.0–253.0) | 3 / 0 | yes |
| `warm_noop` | `anneal-standard` | 5/5 | 85.3 ms (47.7–1007.2) | 0 / 7 | yes |
| `warm_noop` | `anneal-normalized` | 5/5 | 80.2 ms (43.3–161.0) | 0 / 7 | yes |

- `native-normalized` vs `native` (cold): +9.8 ms (+4.7%)
- `anneal-normalized` vs `anneal-standard` (cold): +32.6 ms (+2.7%)

### Offline workflow: `c-repro`

| Phase | Strategy | Measured rounds (Pass) | Median wall (min–max) | Executed / Local hits | Build digests stable |
| --- | --- | ---: | ---: | ---: | --- |
| `cold` | `native` | 5/5 | 303.5 ms (302.7–447.9) | 5 / 0 | no |
| `cold` | `native-normalized` | 5/5 | 289.3 ms (269.4–388.9) | 5 / 0 | yes |
| `cold` | `anneal-standard` | 5/5 | 585.8 ms (473.3–742.6) | 5 / 0 | no |
| `cold` | `anneal-normalized` | 5/5 | 536.7 ms (432.5–644.3) | 5 / 0 | yes |
| `warm_noop` | `native` | 5/5 | 273.5 ms (262.5–352.2) | 5 / 0 | no |
| `warm_noop` | `native-normalized` | 5/5 | 348.3 ms (263.8–410.1) | 5 / 0 | yes |
| `warm_noop` | `anneal-standard` | 5/5 | 75.6 ms (42.9–92.4) | 0 / 5 | no |
| `warm_noop` | `anneal-normalized` | 5/5 | 66.2 ms (46.2–124.6) | 0 / 5 | yes |

- `native-normalized` vs `native` (cold): -14.2 ms (-4.7%)
- `anneal-normalized` vs `anneal-standard` (cold): -49.1 ms (-8.4%)

## Cross-environment reproducibility probe (`c-repro`)

Two independent cold builds separated by >1.1 s across distinct ambient host environments (`TZ=America/Chicago LC_ALL=en_US.UTF-8` vs `TZ=Asia/Tokyo LC_ALL=C`). `libmath.o` (`__DATE__`/`__TIME__`), `libmath.a` (`ar rcs`), `repro_cli`, and `build_meta.json` test cooperative environment normalization; `clock_raw.txt` (`time.time_ns()`, ignoring `SOURCE_DATE_EPOCH`) explicitly demonstrates the uncooperative-syscall boundary that cooperative normalization does **not** claim to solve.

| Strategy | `libmath.o` | `libmath.a` | `repro_cli` | `build_meta.json` | Cooperative 4/4 | Uncooperative `clock_raw.txt` |
| --- | --- | --- | --- | --- | --- | --- |
| `native` | DIVERGED | DIVERGED | DIVERGED | DIVERGED | DIVERGED | DIVERGED |
| `native-normalized` | MATCH | MATCH | MATCH | MATCH | **MATCH** | DIVERGED |
| `anneal-standard` | DIVERGED | DIVERGED | DIVERGED | DIVERGED | DIVERGED | DIVERGED |
| `anneal-normalized` | MATCH | MATCH | MATCH | MATCH | **MATCH** | DIVERGED |

## Limitations and scope

- **Platform and Hermit availability:** Hermit requires Linux `x86_64` and is unavailable on macOS `arm64`. This report makes no empirical claims about Hermit overhead or behavior unless a Linux `x86_64` preflight probe explicitly succeeded.
- **Sandbox grade on macOS:** Anneal runs under macOS Seatbelt (`LoudBestEffort`), not Linux namespace enforcement.
- **Cooperative normalization boundary:** `--execution-policy normalized` sets cooperative deterministic defaults (`SOURCE_DATE_EPOCH=946684800`, `TZ=UTC`, `LC_ALL=C.UTF-8`, `LANG=C.UTF-8`, `ZERO_AR_DATE=1`). As the `clock_raw.txt` probe shows, uncooperative wall-clock calls (`time.time_ns()`), PIDs, ASLR, or thread races still vary without syscall-level interception.
- **Shared host variance & build profile:** Measurements on a shared workstation reflect host contention (load averages are recorded in the raw JSONL). Development-profile binaries carry higher CLI/orchestration overhead than release builds.
- **Temporary disk discipline:** Upstream scenarios run serially (one project at a time) with per-trial isolated `TMPDIR` purged immediately after each trial and a live 1024 MiB temporary scratch cap.

## Reproduce

Run from the Anneal repository root inside `nix develop`:

```sh
# Offline unit & schema tests (no network, no builds)
nix develop --command python3 -B -m unittest discover -s scripts/bench-determinism -p 'test_*.py'

# Preflight check on candidate binary
nix develop --command python3 -B scripts/bench-determinism/run.py --anneal target/determinism/anneal --preflight-only

# One-shot paired benchmark on candidate binary (standard vs normalized + native baselines; Hermit preflighted)
nix develop --command python3 -B scripts/bench-determinism/run.py --anneal target/determinism/anneal --require-paired-policies --projects unified,lz4,click --upstream-rounds 2 --offline-rounds 5 --jsonl docs/benchmarks/determinism.jsonl --summary-json docs/benchmarks/determinism-summary.json --report-md docs/benchmarks/determinism.md
```
