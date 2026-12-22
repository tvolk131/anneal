# Which upstream regressions did verification miss?

Native tools caught 163 of the edits in this sample. The original Anneal
configurations rejected 128 of them (78.53%). The other 35 passed both
affected and full verification. Adding the missing test suites, feature
flags and build configurations in eight disposable checkouts caught all
35 on replay. These figures describe the selected edits and configurations.

The baseline campaign ran on macOS arm64 in the Nix development shell.
It used a frozen Anneal binary (`217954ea1f470bfb…`) and Rust compiler
wrapper (`8532899f05c8d504…`). The [integrated replay](#replay-the-35-regressions)
uses a later CLI and records its own hashes.

- [Individual trials](outcome-mutations.jsonl) and [aggregate counts](outcome-mutations-summary.json)
- [Reproduced misses and the extra checks that caught them](outcome-mutations-repros.json)
- [Campaign runner](../../scripts/outcome-mutations/cli.py) and [additional test definitions](../../scripts/outcome-mutations/overlays.py)

## Headline results

| Metric | Result | Notes |
| --- | ---: | --- |
| Pinned upstream repositories / languages | **17 / 6** | Four core and 13 wave projects spanning Rust, C, C++, Python, JavaScript and TypeScript |
| Distinct semantic candidates enumerated | **4,405** | Python AST + Rust/C/C++/JS/TS lexer-aware + curated behavioral probes |
| Mutants planned / actually executed (`seed=20261217`, `per_repo=22`) | **305 / 302** | 3 controlled `invalid_patch` probes cleanly rejected pre-execution |
| Same-byte-length edits executed | **170 / 302** | Two complete pairs and one single edit were explicitly selected to stress cache invalidation |
| **Native-oracle repos (14 repos, 256 trials): independently confirmed `killed`** | **128** | Both ordinary `anneal verify` and independent native oracle failed |
| **Native-oracle repos: genuine `coverage_false_green`** | **35** | Ordinary and full verification passed, native failed. 34 also passed a separate clean-store run. |
| **Native-oracle repos: `equivalent_or_surviving`** | **85** | Both ordinary `anneal verify` and independent native oracle passed |
| **Native-oracle repos: baseline Anneal detection rate on oracle-killed** | **78.53%** | `128 / (128 + 35)` before overlays |
| **Locked-workspace repos without host-native oracle (3 repos, 49 trials)** | **47 / 2** | `47` `unconfirmed_kill` + `2` `unconfirmed_green` |
| Affected **`selection_miss`** (ordinary green, `--full` red) | **0 / 122** | Ordinary and full verification agreed in every recorded comparison |
| **`cache_problem`** (warm vs clean-store disagreement or stale repair) | **0 / 120** | No disagreement in the recorded clean-store comparisons. All 302 repairs passed. |
| **`anneal_only_failure`** (Anneal red, native oracle green) | **1** | `lz4` `lib/lz4.c:2104`: Anneal ran `roundTripTest` on 93 KB `lib/lz4.c` vs 5 KB `README.md` |
| **`unsupported`** lanes cleanly separated | **2** | Nightly `cargo-fuzz`/`libfuzzer-sys` (`semver/fuzz/`, `rust-shlex/fuzz/`) |
| **`invalid_patch`** probes cleanly separated | **3** | Missing anchor, empty no-op diff, nonexistent target path |
| **`infra_error`** (mutant-induced infinite-loop timeouts at 60s) | **2** | `inih` `ini.c:307` and `bottle` `bottle.py:568`; both repaired cleanly |
| **Post-revert repairs passing (`anneal verify --full`)** | **302 / 302** | `100%` clean recovery (`0` `repair_failed`, `0` `repair_cache_problem`) |
| **Fresh-checkout false-green reproductions confirmed** | **35 / 35** | `100%` reproduced across 8 repos (`21` in `"test"` files, `14` in `"uncovered"`) |
| **False greens closed by zero-shortcut additive overlays** | **35 / 35** | `100%` converted to `killed` + `repair=passed`; `0` shortcut violations |
| Peak sampled logical scratch (repro/overlay run, hermetic `semver`) | **457.9 MiB** | The 600 MiB budget is checked between trials. Temporary compilation peaks can exceed the samples. |

## How the checks work

The runner extracts each digest-verified archive into a temporary Git
workspace, applies the adoption steps from the corpus scenario, records
`anneal coverage --json` and requires a passing full verification.
For 14 repositories, it also requires the clean native suite to pass.

1. Apply one edit. Reject missing files, missing anchors, path escapes
   and no-op patches before execution. Keep nightly-only fuzz targets
   separate as unsupported.
2. Run the ordinary affected check with `anneal verify --json`.
   A passing result triggers full verification and, for 120 of 122
   passes, a comparison with an empty store. The two semver edits
   skipped that second comparison to bound disk use.
3. Compare against the native suite where available. A failure only
   under full verification indicates a selection issue. A fresh failure
   after a warm pass indicates a cache issue. A native failure after
   passing Anneal checks reveals missing coverage. Passing both suites
   leaves open whether the edit changes behavior.
4. Restore the original bytes and require full verification to pass.
   If it fails, compare against a fresh store to test for a stale result.

Click, unified and remark use locked dependency environments. Their
47 failures and two passes lack separate native confirmation and are
excluded from the 78.53% rate. The two timeouts are infrastructure
errors and also excluded.

### Mutation operator origins

| Origin | Count | Description |
| --- | ---: | --- |
| `lexer_generated` | 198 | Lexer-aware Rust, C, C++, JS, and TS `.d.ts` edits (skipping comments, strings, macros, `#include`, `#[cfg(test)] mod`, loops, `NULL` guards) |
| `ast_generated` | 78 | Exact Python `ast` span edits guaranteed syntactically valid (comparisons, boolean ops, arithmetic, branch inversions, returns, slices, mypy annotations) |
| `curated_behavioral` | 19 | Hand-reviewed nontrivial domain edits (JSON Pointer/Patch, LZ4 frame/HC, xxHash collisions, C++ `INIReader`, TOML fractional seconds, JMESPath functions, `semver` serde feature, cross-package `remark`) |
| `curated_cache_pair` | 5 | Consecutive same-length edits targeting rapid cache-invalidation stress (`semver`, `cjson`, `bottle`) |
| `curated_invalid_patch` | 3 | Controlled negative probes (missing anchor, no-op diff, missing file) |
| `curated_unsupported` | 2 | Controlled offline-unsupported nightly fuzz targets (`semver`, `rust-shlex`) |

---

## Per-language & per-repository breakdown

### By language

| Language | Total | Exec | Killed | Unconf. Kill | Equiv/Surv | Unconf. Green | Coverage FG | Sel. Miss | Cache Prob. | Anneal-Only | Unsupp. | Invalid | Infra | Repair Pass |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `c` | 119 | 119 | 35 | 0 | 65 | 0 | **17** | 0 | 0 | 1 | 0 | 0 | 1 | 119 / 119 |
| `python` | 88 | 86 | 45 | 21 | 7 | 1 | **11** | 0 | 0 | 0 | 0 | 2 | 1 | 86 / 86 |
| `rust` | 45 | 44 | 36 | 0 | 5 | 0 | **1** | 0 | 0 | 0 | 2 | 1 | 0 | 44 / 44 |
| `typescript` | 27 | 27 | 0 | 26 | 0 | 1 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 27 / 27 |
| `cpp` | 13 | 13 | 0 | 0 | 7 | 0 | **6** | 0 | 0 | 0 | 0 | 0 | 0 | 13 / 13 |
| `javascript` | 13 | 13 | 12 | 0 | 1 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 13 / 13 |
| **Total** | **305** | **302** | **128** | **47** | **85** | **2** | **35** | **0** | **0** | **1** | **2** | **3** | **2** | **302 / 302** |

### By repository

| Repository (`upstream`, `ref`) | Cohort | Rules | Oracle | Total | Killed | Unconf. K/G | Equiv/Surv | Coverage FG | Other (A/U/Inv/Inf) | Overlay Fix |
| --- | --- | --- | --- | ---: | ---: | ---: | ---: | ---: | --- | --- |
| `rust-shlex` (`comex/rust-shlex`, `1.3.0`) | wave | `cargo_workspace` | Native `cargo test` | 22 | 16 | 0 / 0 | 4 | 0 | 1U, 1Inv | — |
| `rust-fnv` (`servo/rust-fnv`, `v1.0.7`) | wave | `cargo_workspace` | Native `cargo test` | 1 | 1 | 0 / 0 | 0 | 0 | — | — |
| `semver` (`dtolnay/semver`, `1.0.28`) | wave | `cargo_workspace` | Native `cargo test` (3 cfg) | 22 | 19 | 0 / 0 | 1 | **1** | 1U | **1 / 1** |
| `cjson` (`DaveGamble/cJSON`, `v1.7.19`) | wave | `genrule`/`command_test`/`tar_pkg` | Native 19 Unity suites | 22 | 6 | 0 / 0 | 8 | **8** | — | **8 / 8** |
| `lz4` (`lz4/lz4`, `v1.10.0`) | core | `genrule`/`command_test` | Native C + `frametest` + CLI | 22 | 4 | 0 / 0 | 14 | **3** | 1A | **3 / 3** |
| `xxhash` (`Cyan4973/xxHash`, `v0.8.4`) | wave | `genrule`/`command_test`/`tar_pkg` | Native CLI + `XSUM_sanityCheck` + `collisions` | 22 | 2 | 0 / 0 | 16 | **4** | — | **4 / 4** |
| `inih` (`benhoyt/inih`, `master`) | wave | `genrule`/`command_test` | Native 7 C + 2 C++ baselines | 22 | 5 | 0 / 0 | 10 | **6** | 1Inf (timeout) | **6 / 6** |
| `jsmn` (`zserge/jsmn`, `v1.1.0`) | wave | `genrule`/`command_test`/`tar_pkg` | Native 4 flag modes | 22 | 13 | 0 / 0 | 7 | **2** | — | **2 / 2** |
| `sds` (`antirez/sds`, `2.0.0`) | wave | `genrule`/`command_test` | Native 44 `SDS_TEST_MAIN` | 22 | 5 | 0 / 0 | 17 | 0 | — | — |
| `tomli` (`hukkin/tomli`, `2.5.0`) | wave | `command_test`/`tar_pkg` | Native `test_error`+`misc`+`data` | 22 | 18 | 0 / 0 | 0 | **3** | 1Inv | **3 / 3** |
| `jmespath` (`jmespath/jmespath.py`, `1.1.0`) | wave | `command_test`/`tar_pkg` | Native unittest + `compliance/*.json` | 22 | 11 | 0 / 0 | 3 | **8** | — | **8 / 8** |
| `bottle` (`bottlepy/bottle`, `0.13.5`) | wave | `command_test`/`tar_pkg` | Native 359 unittest cases | 22 | 16 | 0 / 0 | 4 | 0 | 1Inv, 1Inf (timeout) | — |
| `click` (`pallets/click`, `8.1.8`) | core | `python_workspace`/`command_test` | Locked CAS (no host oracle) | 22 | 0 | 21 / 1 | 0 | 0 | — | — |
| `trough` (`wooorm/trough`, `2.2.0`) | wave | `command_test`/`tar_pkg` | Native `node --test` | 10 | 9 | 0 / 0 | 1 | 0 | — | — |
| `zwitch` (`wooorm/zwitch`, `2.0.4`) | wave | `command_test`/`tar_pkg` | Native `node --test` | 3 | 3 | 0 / 0 | 0 | 0 | — | — |
| `unified` (`unifiedjs/unified`, `11.0.5`) | core | `npm_workspace` | Locked CAS (no host oracle) | 22 | 0 | 21 / 1 | 0 | 0 | — | — |
| `remark` (`remarkjs/remark`, `1146b3a2`) | core | `pnpm_workspace` | Locked CAS (no host oracle) | 5 | 0 | 5 / 0 | 0 | 0 | — | — |

---

## How the extra checks caught the 35 missed edits

The runner reproduced all 35 misses in fresh checkouts, added the
[reviewed tests](../../scripts/outcome-mutations/overlays.py) and
repeated the edits. Every fault caused an executable check to fail.
All 35 repairs passed. The checks use the normal verification policy.

Of the 35 misses, 21 were in files that `anneal coverage` already
reported as `test`. The other 14 were in files marked `uncovered`.

### Summary by repository & overlay

| Repo | False Greens | `anneal coverage` before (`test` / `uncovered`) | Missing upstream verification surfaced | Additive overlay target (`scripts/outcome-mutations/overlays.py`) | Closed & Repaired |
| --- | ---: | ---: | --- | --- | ---: |
| `semver` | 1 | 1 / 0 | `--features serde` compilation/tests for `src/serde.rs` | `cargo_workspace //:semver-serde` (`features = ["serde"]`) | **1 / 1** |
| `cjson` | 8 | 2 / 6 | 11 core Unity suites (`misc_tests` etc.) + 3 `cJSON_Utils.c` suites (`json_patch_tests`, `old_utils_tests`, `misc_utils_tests`) | `command_test //:cjson_extended_and_utils_tests` | **8 / 8** |
| `lz4` | 3 | 2 / 1 | `tests/frametest.c` frame & CDict suite + HC `-9` CLI roundtrip | `command_test //:upstream_frametest_and_hc` (`-v -s1 -i3`) | **3 / 3** |
| `xxhash` | 4 | 3 / 1 | `XSUM_sanityCheck` (`xxhsum -b1 -i0`), XXH128 `-H2`, non-empty vectors, `tests/collisions/main.c` | `command_test //:xxhash_extended_sanity_and_collisions` | **4 / 4** |
| `inih` | 6 | 0 / 6 | C++ `cpp/INIReader.cpp` golden examples + 4 C compile-flag baselines | `command_test //:inih_extended_and_cpp_tests` | **6 / 6** |
| `jsmn` | 2 | 2 / 0 | `-DJSMN_PARENT_LINKS` and `-DJSMN_STRICT -DJSMN_PARENT_LINKS` build/test modes | `command_test //:jsmn_parent_links_tests` | **2 / 2** |
| `tomli` | 3 | 3 / 0 | `tests.test_data` (900+ official TOML 1.1 valid/invalid `toml-test` fixtures) | `command_test //:tomli_spec_data_tests` | **3 / 3** |
| `jmespath` | 8 | 8 / 0 | Official `tests/compliance/*.json` JMESPath conformance suite | `command_test //:jmespath_compliance_tests` | **8 / 8** |
| **Total** | **35** | **21 / 14** | 8 distinct real upstream coverage blind spots | 8 reviewed additive overlays | **35 / 35** |

### Examples of missed regressions

In semver, the edit to `src/serde.rs:11` introduced a type error in
`Serialize`. Default features left that code out of the build. The native
`cargo test --offline --features serde` caught it, as did the additional
`//:semver-serde` target.

In cJSON, changing a return value at `cJSON.c:3001` passed the five
original Unity suites. The upstream `misc_tests` suite failed. A separate
change in `cJSON_Utils.c` broke JSON Patch behavior, which the new target
also tests.

In JMESPath, changing `ceil` to round down passed the original checks.
The conformance suite evaluated `ceil(1.2)` and expected 2. It caught
that change and seven others. For three parser exceptions, the native
runner recorded the fallback label `jmespath_unittest` because there was
no explicit comparison failure message. The saved label alone does not
identify which native phase threw the exception.

The [35 reproductions](outcome-mutations-repros.json) record each edit,
the observed native failure and the Anneal action that caught it.

## Engineering findings and limits

- **Selection and caching.** The recorded comparisons show no selection
  or cache disagreements. The campaign included 170 edits that preserved
  byte length, including five dedicated cache checks across three groups.
- **Disk use.** On semver with the serde target, an exploratory hermetic
  build used 303.0 MiB of cache storage. After a one-line compile error,
  incremental verification used 306.3 MiB of cache storage and 588.1 MiB
  of warm state. These are logical sizes. The replay uses hermetic mode
  for semver to bound scratch use.
- **Cargo features.** The integrated CLI initially rejected a clean semver
  run because two feature variants shared a private output path. Verification
  now checks each variant's dependency closure separately.
- **LZ4 reproducibility.** An unseeded frame test changed verdicts on the
  same edit to `lib/lz4frame.c:896`. The native check, overlay and earlier
  regression suite now run `frametest -v -s1 -i3`. A separate edit at
  `lib/lz4.c:2104` failed only under Anneal. Its round-trip test used the
  larger `lib/lz4.c`, while the native test used `README.md`.
- **Timeouts.** The edits at `inih/ini.c:307` and `bottle/bottle.py:568`
  reached the 60-second limit. Both repairs passed. A timeout in a native
  command also disqualifies that result from confirming a regression.
- **Interrupted runs.** The baseline campaign resumed from saved rows
  after host cleanup removed Nix tools. The 35-edit gate requires a
  fresh replay and rejects partial runs.

## Replay the 35 regressions

The [fresh macOS arm64 replay](outcomes-mutations-replay.jsonl) caught all
35 reviewed edits and passed every repair. The [summary](outcomes-mutations-replay-summary.json)
records the integrated CLI hash, wrapper hash, 441 seconds elapsed and a
sampled peak of 457.32 MiB. Only previously missed edits were selected.
The full 305-trial campaign used the older binary.

Check the saved run offline, including the edit locations, failure labels
and complete repairs.

```sh
python3 -B scripts/outcome-mutations/replay.py
```

The [weekly macOS job](../../.github/workflows/corpus.yml) regenerates all
35 edits from the eight pinned archives and checks their IDs against the
[reviewed reproductions](outcome-mutations-repros.json). It applies the
additional checks in disposable checkouts. Every clean baseline must pass,
every edit must fail the expected action and its native check, and every
repair must pass full verification. This strengthens the test configurations
used by the study. The upstream projects and the original corpus fixtures
remain unchanged.

```sh
nix develop --command cargo build --locked -p anneal-cli -p anneal-rustc-wrapper
nix develop --command python3 -B scripts/outcome-mutations/cli.py --regressions --anneal target/debug/anneal
```

## Reproduce the broader campaign

```sh
# 1. Offline unit tests (classifier, zero-denominator null rate, mutators, sharding, sanitization, overlay shortcut audit)
nix develop -c python3 -B -m unittest discover -s scripts/outcome-mutations -p "test_*.py" -v

# 2. Offline dry-run & shortcut audit
nix develop -c python3 -B scripts/outcome-mutations/cli.py --dry-run --seed 20261217 --per-repo 22

# 3. CI-sharded execution with automatic resume and retries (e.g. shard 1 of 4)
nix develop -c python3 -B scripts/outcome-mutations/cli.py \
  --anneal target/debug/anneal --seed 20261217 --per-repo 22 --shard 1/4 --verify-timeout-s 60 \
  --max-scratch-mib 600 --retries 1 \
  --resume target/outcomes/mutations/shard1.jsonl \
  --jsonl-out target/outcomes/mutations/shard1.jsonl \
  --summary-out target/outcomes/mutations/shard1-summary.json

# 4. Full campaign + fresh-checkout false-green reproductions + additive overlay closure verification
nix develop -c python3 -B scripts/outcome-mutations/cli.py \
  --anneal target/debug/anneal --seed 20261217 --per-repo 22 --verify-timeout-s 60 \
  --max-scratch-mib 600 --confirm-false-greens \
  --resume target/outcomes/mutations/campaign.jsonl --keep-timeouts-on-resume \
  --jsonl-out target/outcomes/mutations/campaign.jsonl \
  --summary-out target/outcomes/mutations/campaign-summary.json \
  --repros-out target/outcomes/mutations/campaign-repros.json
```
