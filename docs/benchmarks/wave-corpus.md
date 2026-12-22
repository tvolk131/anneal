# Expanded Upstream Correctness Corpus (`wave` Cohort)

Anneal's real-world upstream acceptance lab now spans **32 distinct, digest-pinned upstream repositories** across two separately selectable cohorts:

- **`core` cohort (10 repositories, preserved unmodified):** `BurntSushi/aho-corasick`, `pallets/click`, `jupyter-widgets/ipywidgets`, `fastapi/full-stack-fastapi-template`, `BurntSushi/ripgrep`, `serde-rs/json`, `pallets/jinja`, `unifiedjs/unified`, `remarkjs/remark`, `lz4/lz4`. See [corpus.md](corpus.md) and [catalog.toml](../../scripts/fixtures/corpus/catalog.toml).
- **`wave` cohort (22 newly added repositories):** defined in [wave/catalog.toml](../../scripts/fixtures/corpus/wave/catalog.toml) and [wave/sources/BUILD.anneal](../../scripts/fixtures/corpus/wave/sources/BUILD.anneal), keeping the existing `core` catalog, saved [corpus.jsonl](corpus.jsonl), [determinism.jsonl](determinism.jsonl), and [certification.toml](../../scripts/rule-assurance/certification.toml) fixture hashes intact.

## Integrated candidate

The [macOS release replay](history.zip "ZIP member wave-corpus-candidate.jsonl") used the same 22 pinned fixtures and seed as the original run. All 22 benign edits passed, all 22 injected faults were detected (68 failing cases), and clean and warm results agreed for each project. The initial verification stages reported 1,069 cases, including 16 skips. This build includes the checkpoint worker cap and the audit directory fix. The later storage changes are covered by the [storage experiments](wave-storage.md). The full replay used the original residual scratch measurement described below.

## Executed Run Summary (`wave` Cohort)

All **22 wave repositories** passed **176 replay steps** (8 steps per repo) on macOS arm64 using the frozen release binary `target/wave/before/anneal` (`sha256: 82a30933...a18f4`) inside `nix develop --command` with reproducible edit seed `--edit-seed 20261216`.

- **Baseline test cases:** **1,069** reported cases (16 skips; 0 failures) across the 22 wave repos (**5,269** total across all 32 repos when combined with the 4,200 core cases).
- **Reproducible seeded benign edits:** 22/22 passed `mode = "affected"` verification after injecting a deterministic comment edit (`--edit-seed 20261216`) into each repo's primary source file, then reverted cleanly.
- **Deterministic fault injection:** 22/22 failed `mode = "affected"` verification with real test failures (**68** failing cases total; zero unrelated/compile errors; zero host or `[[verify.native]]` checks).
- **Repair & clean-vs-warm parity:** 22/22 matched clean vs warm verdicts, targets, action outcomes, and case counts with `warm.local_hits >= 1` and `warm.executed <= clean.executed`. Twelve repos additionally asserted byte-exact `compare_outputs` digest equality on `tar_pkg` / `genrule` artifacts.
- The original run recorded only residual scratch after each CLI invocation. It cannot establish peak usage.

- **Evidence:** Sanitized structured records saved to [wave-corpus.jsonl](wave-corpus.jsonl) with matching fixture SHA-256 digests and zero host home-path leaks.

## Results (`wave` Cohort, `--edit-seed 20261216`)

| # | Repository | Ref | Lang / Rules | Cases (Skip) | Seeded Benign | Fault Cases Failed | Warm Hits | Warm vs Clean | Output Parity | Status |
| --- | --- | --- | --- | ---: | --- | ---: | ---: | --- | --- | --- |
| 1 | `rust-shlex` (`comex/rust-shlex`) | `1.3.0` | rust / `cargo_workspace` | 11 (0) | PASS | 1 | 5 | 0.08 s vs 1.16 s | — | PASS |
| 2 | `rust-fnv` (`servo/rust-fnv`) | `v1.0.7` | rust / `cargo_workspace` | 3 (0) | PASS | 1 | 5 | 0.05 s vs 0.83 s | — | PASS |
| 3 | `rustc-hash` (`rust-lang/rustc-hash`) | `v2.1.5` | rust / `cargo_workspace` | 10 (0) | PASS | 2 | 37 | 0.08 s vs 4.49 s | — | PASS |
| 4 | `semver` (`dtolnay/semver`) | `1.0.28` | rust / `cargo_workspace` | 38 (0) | PASS | 2 | 110 | 0.73 s vs 40.36 s | — | PASS |
| 5 | `itoa` (`dtolnay/itoa`) | `1.0.19` | rust / `cargo_workspace` | 13 (0) | PASS | 3 | 112 | 0.47 s vs 39.52 s | — | PASS |
| 6 | `cjson` (`DaveGamble/cJSON`) | `v1.7.19` | c / `genrule`, `command_test`, `tar_pkg` | 5 (0) | PASS | 3 | 2 | 3.76 s vs 4.27 s | `tar_pkg` | PASS |
| 7 | `xxhash` (`Cyan4973/xxHash`) | `v0.8.4` | c / `genrule`, `command_test`, `tar_pkg` | 4 (0) | PASS | 2 | 2 | 0.38 s vs 1.96 s | `genrule`, `tar_pkg` | PASS |
| 8 | `inih` (`benhoyt/inih`) | `master` | c / `genrule`, `command_test` | 3 (0) | PASS | 3 | 1 | 2.10 s vs 2.67 s | — | PASS |
| 9 | `tiny-aes-c` (`kokke/tiny-AES-c`) | `v1.0.0` | c / `genrule`, `command_test` | 3 (0) | PASS | 3 | 1 | 2.41 s vs 1.65 s | — | PASS |
| 10 | `tiny-regex-c` (`kokke/tiny-regex-c`) | `master` | c / `genrule`, `command_test` | 2 (0) | PASS | 1 | 1 | 6.67 s vs 7.47 s | — | PASS |
| 11 | `parson` (`kgabis/parson`) | `master` | c / `genrule`, `command_test` | 362 (0) | PASS | 1 | 1 | 1.02 s vs 1.26 s | — | PASS |
| 12 | `jsmn` (`zserge/jsmn`) | `v1.1.0` | c / `genrule`, `command_test`, `tar_pkg` | 32 (0) | PASS | 22 | 2 | 1.47 s vs 1.04 s | `tar_pkg` | PASS |
| 13 | `sds` (`antirez/sds`) | `2.0.0` | c / `genrule`, `command_test` | 44 (0) | PASS | 2 | 1 | 0.64 s vs 0.65 s | — | PASS |
| 14 | `tomli` (`hukkin/tomli`) | `2.5.0` | python / `command_test`, `tar_pkg` | 16 (1) | PASS | 3 | 1 | 0.23 s vs 0.34 s | `tar_pkg` | PASS |
| 15 | `colorama` (`tartley/colorama`) | `0.4.6` | python / `command_test`, `tar_pkg` | 52 (14) | PASS | 3 | 1 | 0.19 s vs 0.37 s | `tar_pkg` | PASS |
| 16 | `bottle` (`bottlepy/bottle`) | `0.13.5` | python / `command_test`, `tar_pkg` | 359 (0) | PASS | 3 | 1 | 0.65 s vs 0.67 s | `tar_pkg` | PASS |
| 17 | `jmespath` (`jmespath/jmespath.py`) | `1.1.0` | python / `command_test`, `tar_pkg` | 72 (1) | PASS | 2 | 1 | 0.24 s vs 0.54 s | `tar_pkg` | PASS |
| 18 | `trough` (`wooorm/trough`) | `2.2.0` | javascript / `command_test`, `tar_pkg` | 32 (0) | PASS | 7 | 1 | 0.31 s vs 0.32 s | `tar_pkg` | PASS |
| 19 | `comma-separated-tokens` (`wooorm/comma-separated-tokens`) | `2.0.3` | javascript / `command_test`, `tar_pkg` | 3 (0) | PASS | 1 | 1 | 0.26 s vs 0.26 s | `tar_pkg` | PASS |
| 20 | `space-separated-tokens` (`wooorm/space-separated-tokens`) | `2.0.2` | javascript / `command_test`, `tar_pkg` | 3 (0) | PASS | 1 | 1 | 0.26 s vs 0.28 s | `tar_pkg` | PASS |
| 21 | `zwitch` (`wooorm/zwitch`) | `2.0.4` | javascript / `command_test`, `tar_pkg` | 1 (0) | PASS | 1 | 1 | 0.25 s vs 0.24 s | `tar_pkg` | PASS |
| 22 | `longest-streak` (`wooorm/longest-streak`) | `3.1.0` | javascript / `command_test`, `tar_pkg` | 1 (0) | PASS | 1 | 1 | 0.21 s vs 0.21 s | `tar_pkg` | PASS |

Timings are single observations on a shared macOS arm64 host and should not be used to rank tools.

## Combined 32-Repo Coverage Breakdown

| Dimension | `core` (10) | `wave` (22) | Combined (`all`, 32) |
| --- | ---: | ---: | ---: |
| Rust (`cargo_workspace`) | 3 | 5 | 8 |
| C (`genrule`, `command_test`, `tar_pkg`) | 1 | 8 | 9 |
| Python (`python_workspace` / Nix `python3` `command_test` + `tar_pkg`) | 4 (incl. 2 polyglot) | 4 | 8 |
| TypeScript / JavaScript (`npm_workspace`, `pnpm_workspace`, Nix `node --test` + `tar_pkg`) | 4 (incl. 2 polyglot) | 5 | 9 |
| Nickel (`nickel_eval`) | 2 (polyglot) | 0 | 2 |
| Distinct upstream GitHub repos | 10 | 22 | 32 |
| Pinned `github_repository` commit+SHA256 targets | 11 | 22 | 33 |

## Limitations and Notes

1. **Test execution scope:** Every wave repo runs real upstream tests in Anneal's network-denied sandbox, with explicit per-repo exclusions documented in `scope_notes` inside [wave/catalog.toml](../../scripts/fixtures/corpus/wave/catalog.toml) (for example, `tomli` omits the 900+ external `toml-test` fixture files to keep explicit `BUILD.anneal` source lists compact; `jmespath` omits pytest-only compliance tests; `cjson` runs 5 core Unity test binaries).
2. **Cacheable vs non-cacheable actions:** `command_test` actions are intentionally not cached across runs; warm cache reuse on Python/JS/C repos comes from their `genrule` and `tar_pkg` build targets (which also verify byte-exact `compare_outputs` digest equality across clean and warm builds), while Rust `cargo_workspace` repos reuse compiled crate artifacts and test binaries (5–112 warm local hits).
3. **Host platform & transient Node runner note:** Measurements were collected on macOS arm64 (Seatbelt `LoudBestEffort`). During the initial serial wave capture under concurrent sibling compilation load, `trough` stalled once inside Node 22's default process-isolated `node --test` runner; after cancelling and verifying `trough` 3/3 consecutive times (~2.4 s each), the run was completed cleanly via `--resume-jsonl` (which verified identical `anneal_sha256`, `toolchain_manifest_sha256`, `fixtures_sha256`, and `edit_seed`).
4. The current runner samples logical scratch bytes roughly once a second and once at exit. Observed overages stop the trial. Transient peaks between samples can be missed. A [four-project replay](history.zip "ZIP member wave-corpus-sampled.jsonl") covered Rust, C, Python and JavaScript, with a maximum observed 14.08 MiB. All four passed and were retained on resume. The older full-run files record residual bytes. Resume requires the same platform, CLI, compiler wrapper, manifest, seed, fixture hashes and scratch settings.
5. **Network requirement for replay:** Offline validation and unit tests require no network access. Replaying scenarios downloads digest-pinned GitHub archives (and crates.io packages for `rustc-hash`, `semver`, `itoa`) before executing all build/test steps with network access denied.

## Reproduce / Rerun Against an Integrated Candidate Binary

```sh
# 1. Offline validation + unit tests (no network, no builds)
nix develop --command python3 -B -m unittest discover -s scripts/corpus -p 'test_*.py'
nix develop --command python3 -B scripts/corpus/run.py --cohort all --validate-only
nix develop --command python3 -B scripts/corpus/run.py --cohort all --list

# 2. Rerun the 22-repo wave cohort against an integrated candidate binary
nix develop --command python3 -B scripts/corpus/run.py \
  --cohort wave \
  --anneal <PATH_TO_CANDIDATE_ANNEAL> \
  --edit-seed 20261216 \
  --max-scratch-mib 1536 \
  --timeout 300 \
  --jsonl target/wave/after-wave-corpus.jsonl

# 3. Rerun a fast subset (e.g. one per language)
nix develop --command python3 -B scripts/corpus/run.py \
  --cohort wave \
  --anneal <PATH_TO_CANDIDATE_ANNEAL> \
  --edit-seed 20261216 \
  --only rust-shlex,xxhash,bottle,trough

# 4. Rerun all 32 repos serially (core + wave), resumable on interruption
nix develop --command python3 -B scripts/corpus/run.py \
  --cohort all \
  --anneal <PATH_TO_CANDIDATE_ANNEAL> \
  --edit-seed 20261216 \
  --max-scratch-mib 1536 \
  --resume-jsonl \
  --jsonl target/wave/after-all-corpus.jsonl
```
