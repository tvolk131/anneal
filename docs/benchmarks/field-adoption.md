# First-Use Field Adoption Study Across 79 Pinned Public Repositories

This study measures Anneal's first-use onboarding funnel (`describe`, `init --dry-run --json`, `doctor`, `init`, post-init `describe`, post-init `doctor`) across **79 real, unfamiliar public GitHub repositories** pinned by exact 40-character commit SHA and archive SHA-256 in [corpus.json](../../scripts/field-adoption/corpus.json).

Sanitized per-repository measurements and before/after deltas are recorded in [field-adoption.json](field.zip).

## Scope and Safety Boundary

- **Public source downloads only:** 84 candidate repositories were evaluated via read-only `git ls-remote` + `codeload.github.com` tarballs under strict caps (`<= 20 MiB` compressed, `<= 120 MiB` unpacked, `<= 25,000` entries). Five oversized candidates (`elysia`, `pydantic-ai`, `fastmcp`, `biome`, `rolldown`) were rejected cleanly by the bounds, leaving **79 pinned repositories** (`131.3 MiB` cached archives).
- **Safe extraction & zero untrusted execution:** Every archive is SHA-256 verified before extraction with Python 3.13 `tarfile.extractall(..., filter="data")` plus traversal/size checks. The harness never executes repository code, build scripts, `cargo`, `npm`, `pnpm`, `uv`, `pytest`, or `anneal verify` on untrusted checkouts.
- **Static readiness is not executed verification:** A repository classified as `ready_for_verify_with_test` passed static `init`, Starlark graph loading (`describe --json`), test-capable target configuration, and zero prerequisite warnings from workspace `doctor --json`. Actual offline `anneal verify` can still fail later on host/platform wheels, native C libraries (`-sys` crates), network-dependent tests, or runtime services.
- **Bounded serial scratch:** Repositories are extracted serially under `target/field/adoption/work/<id>` and deleted immediately after inspection. Live peak scratch measured while extracted trees were on disk was **186.21 MiB** (residual **158.64 MiB**), well within the `800 MiB` cap.
- **Host & binaries (macOS arm64, Nix dev shell supplying `rustc 1.95.0`, `node v22.22.3`, `pnpm 11.1.2`, `python 3.13.13`):**
  - **Before (frozen baseline):** `target/field/before/anneal` (`sha256: ebbbd545bff9deca...`, release binary, 79 repos in `227.47 s`).
  - **After (candidate debug build):** `target/debug/anneal` (`sha256: aceef872aa4b61e5...`, unoptimized debug binary, 79 repos in `204.85 s`). Timings are single host observations on a shared machine and are not comparable between release and debug binaries.

## Adoption Funnel (79 Pinned Repositories)

| Funnel Stage | Before (`target/field/before/anneal`) | After (`target/debug/anneal`) | Delta |
| --- | ---: | ---: | ---: |
| `init --dry-run --json` succeeded (exit 0) | 79 / 79 (100.0%) | 79 / 79 (100.0%) | 0 |
| Scaffolded at least one `BUILD` / `BUILD.anneal` target | 50 / 79 (63.3%) | 50 / 79 (63.3%) | 0 |
| Post-init `describe --json` loaded generated graph cleanly | 50 / 50 (100.0%) | 50 / 50 (100.0%) | 0 |
| Post-init `doctor --json` exited ok (`ok: true`) | 50 / 50 (100.0%) | 50 / 50 (100.0%) | 0 |
| Post-init load errors (`scaffolded_load_error`) | 0 | 0 | 0 |
| Configured with >= 1 test-capable target | 48 / 79 (60.8%) | 47 / 79 (59.5%) | -1\* |
| **Static `ready_for_verify_with_test`** (0 `doctor` prereq warnings) | **28 / 79 (35.4%)** | **29 / 79 (36.7%)** | **+1** (`pluggy`) |
| `scaffolded_needs_prereq` (graph valid, concrete lock/pin prereq) | 21 / 79 (26.6%) | 21 / 79 (26.6%) | 0 |
| `scaffolded_build_only` (graph valid, 0 test targets) | 1 / 79 (1.3%) | 0 / 79 (0.0%) | -1 (`pluggy`) |
| `not_scaffolded_supported_ecosystem` (blocked in Rust/JS/Python) | 24 / 79 (30.4%) | 24 / 79 (30.4%) | 0 |
| `not_scaffolded_unmodeled_ecosystem` (Go/CMake, honestly declined) | 5 / 79 (6.3%) | 5 / 79 (6.3%) | 0 |
| `BUILD` / `build/` collisions handled via `BUILD.anneal` | 6 collisions (13 repos used `BUILD.anneal`) | 6 collisions (13 repos used `BUILD.anneal`) | 0 |
| Parsed CI checks covered by starter targets | 126 / 497 (25.4%) across 28/62 repos | 127 / 497 (25.6%) across 29/62 repos | +1 (`pluggy`) |
| Total starter targets emitted (`cargo` / `pnpm` / `python` / `npm` / `nickel`) | 174 (`25 / 14 / 12 / 1 / 122`) | 52 (`25 / 14 / 12 / 1 / 0`) | -122 spurious `nickel_eval` |

\* Configured test-capable targets moved `48 -> 47` for two opposing safety-positive reasons: `+1` (`pytest-dev/pluggy` now infers `pytest` for `testing/test_*.py`) and `-2` (`nitrojs/nitro` and `vueuse/vueuse` no longer wire indirect watch-mode `vitest` scripts that would hang in non-interactive verification, while keeping their safe `typecheck` scripts).

## Breakdown by Observed Ecosystem vs CI Verification

Observed ecosystem is classified statically from repository manifests and lockfiles (independent of Anneal). All 79 repositories contained GitHub Actions workflows; Anneal's static workflow parser extracted **497** concrete CI check invocations across **62** repositories (`212` test, `204` build, `47` lint, `19` format, `15` typecheck).

| Observed Primary Ecosystem | Repos | Ready (Static) | Needs Prereq | Not Scaffolded | With Test Target (After) | Parsed CI Checks Covered (After) | Primary Blockers / Gaps |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| `rust` | 16 | 8 | 8 | 0 | 16 / 16 | 76 / 139 (54.7%) | 8/16 Rust libraries lack `Cargo.lock` and ignore it in `.gitignore`; CI clippy/fmt/feature-matrix uncovered |
| `node-pnpm` | 15 | 2 | 12 | 1 | 11 / 15 | 11 / 123 (8.9%) | 12/15 pin a `pnpm@X.Y.Z` differing from Nix `pnpm@11.1.2`; 4 watch-mode `vitest` scripts; `build`/lint scripts manual |
| `python-uv` | 15 | 11 | 0 | 4 | 11 / 15 | 6 / 18 (33.3%) | 3/15 lock sdist-only PyPI packages (`forbiddenfruit`, `evdev`); 1/15 locks a `git` source (`litestar`) |
| `polyglot` | 9 | 7 | 1 | 1 | 8 / 9 | 32 / 72 (44.4%) | Secondary ecosystems often lack `uv.lock` or use `yarn.lock`; `napi-rs` lacks `Cargo.lock`; `gh-cli` is Go + npm |
| `node-unlocked` | 9 | 0 | 0 | 9 | 0 / 9 | 0 / 55 (0.0%) | No committed `pnpm-lock.yaml` or `package-lock.json` (`express`, `chalk`, `got`, `execa`, `ky`, `kleur`, `picocolors`, `fastify`, `eslint`) |
| `python-non-uv` | 5 | 0 | 0 | 5 | 0 / 5 | 0 / 9 (0.0%) | No `uv.lock` (`httpx`, `requests`, `cleo` w/ `poetry.lock`, `packaging`, `sqlite-utils`) |
| `node-npm` | 3 | 1 | 0 | 2 | 1 / 3 | 2 / 36 (5.6%) | `commander` ready; `marked` has local/non-registry lockfile entry; `axios` uses `.npmrc` |
| `node-yarn` | 2 | 0 | 0 | 2 | 0 / 2 | 0 / 9 (0.0%) | Yarn (`prettier`, `immer`) is not a built-in rule yet |
| `go` | 3 | 0 | 0 | 3 | 0 / 3 | 0 / 2 (0.0%) | Go (`fzf`, `gum`, `cobra`) honestly unmodeled; 0 hallucinated targets |
| `cmake` | 2 | 0 | 0 | 2 | 0 / 2 | 0 / 34 (0.0%) | CMake (`fmt`, `spdlog`) honestly unmodeled; 0 hallucinated targets |
| **Total** | **79** | **29** | **21** | **29** | **47 / 79** | **127 / 497 (25.6%)** | |

## Concrete Blocker Ranking (Repos Affected)

| Blocker Code | Before | After | Category |
| --- | ---: | ---: | --- |
| `node_pnpm_version_mismatch` | 12 | 12 | Ecosystem prereq (detected in `init` after fix: `0 -> 12`) |
| `node_missing_lockfile` (explicit guidance) | 0 | 12 | Unlocked `package.json` (previously silent skips) |
| `node_unlocked_silent_skip` | 13 | 3\* | Silent skip fallback (`trpc`/`eslint`/`napi-rs` non-root member cases) |
| `python_missing_uv_lock` | 10 | 10 | Python repo or nested subpackage without `uv.lock` |
| `cargo_missing_lockfile` | 9 | 9 | Rust libraries omitting `Cargo.lock` |
| `cargo_lockfile_gitignored` | 9 | 9 | 100% of missing-`Cargo.lock` Rust repos also ignore `Cargo.lock` in `.gitignore` |
| `unmodeled_go` | 5 | 5 | Go `go.mod` honestly reported as unmodeled |
| `python_legacy_manifest` | 5 | 5 | `requirements.txt` / `setup.py` without `pyproject.toml`/`uv.lock` |
| `node_watch_mode_script_skipped` | 2 | 4 | Direct (`trpc`, `antfu-ni`) + delegated (`nitro`, `vueuse`) bare `vitest` |
| `node_yarn_unmodeled` | 4 | 4 | `yarn.lock` workspaces not auto-scaffolded |
| `unmodeled_cmake` | 3 | 3 | CMake projects honestly reported as unmodeled |
| `node_no_safe_verifiable_script` | 3 | 3 | Locked JS package with no safe one-shot test/check script |
| `node_npm_lockfile_entry_unsupported` | 3 | 3 | Non-registry tarball, local link, or missing SHA-512 in `package-lock.json` |
| `python_uv_sdist_no_wheel` | 3 | 3 | `uv.lock` contains sdist-only registry package (`--no-build` constraint) |
| `cargo_escaping_path_dep` | 2 | 2 | Excluded/nested helper crate (`benches`, `fuzz`, `ci/highlander`) with `path = ".."` |
| `scan_depth_or_dir_cap` | 2 | 2 | Directory scan reached 512-dir / depth-4 safety cap (`vite`, `prettier`) |
| `invalid_package_dir_name` | 1 | 1 | Test fixture dirs (`pnpm@6`, `yarn@berry`) rejected safely |
| `node_bun_unmodeled` | 1 | 1 | `bun.lock` subpackage |
| `node_npm_npmrc_or_shrinkwrap` | 1 | 1 | `.npmrc` present (`axios`) |
| `python_uv_unsupported_source` | 1 | 1 | `git` dependency in `uv.lock` (`litestar` -> `advanced-alchemy`) |

\* The 3 remaining `node_unlocked_silent_skip` entries are intentionally suppressed members of enclosing skipped JS workspaces where `report.rs` still lists the member in `skipped_projects` without duplicating the parent's note.

## Evidence-Backed Safe `init` Improvements Implemented

Five targeted, strictly read-only/non-destructive improvements were implemented in [init.rs](../../crates/anneal-cli/src/init.rs) and [report.rs](../../crates/anneal-cli/src/init/report.rs), affecting **27 of 79** repositories cleanly with zero regressions:

1. **Prevent broken `cargo_workspace` exclusions from nested `.ncl` fixtures and Cargo member crates:**
   - *Evidence:* On `tweag/nickel` and `tweag/topiary`, `anneal init` previously emitted **122** `nickel_eval` targets inside Cargo member crates (`topiary-config/`) and test/benchmark fixture trees (`cli/tests/integration/inputs/`, `core/benches/...`, `topiary-cli/tests/samples/...`). Because `compute_cargo_excludes` automatically excludes nested planned packages, this would exclude member crates and test fixtures from the root `cargo_workspace`, breaking `cargo test`.
   - *Fix:* Skip auto-scaffolding `.ncl` files inside test/benchmark/fixture/example directories or subdirectories belonging to a Cargo workspace member crate, while preserving root `.ncl` files and standalone sibling config directories (e.g. `config/app.ncl`).
   - *Measured delta:* `tweag/nickel` `116 -> 1` target; `tweag/topiary` `8 -> 1` target.
2. **Infer `pytest` for Python `testing/` directories (`pytest-dev/pluggy`):**
   - *Evidence:* `pytest-dev/pluggy` locked `pytest` in `uv.lock` and stored its suite in `testing/test_*.py`, causing `init` to emit a build-only target with `0/1` CI coverage.
   - *Fix:* Recognize `testing/` and `*/testing/` test files in `infer_python_test_args` when `pytest` is locked in `uv.lock`.
   - *Measured delta:* `pluggy` moved from `scaffolded_build_only` -> `ready_for_verify_with_test`, CI coverage `0/1 -> 1/1`.
3. **Replace silent skips on unlocked `package.json` with lockfile guidance (12 repos):**
   - *Evidence:* All 9 standalone unlocked Node repositories (`express`, `chalk`, `got`, `execa`, `ky`, `kleur`, `picocolors`, `fastify`, `eslint`) previously received zero `init` notes, zero unconfigured `doctor` warnings, and misleading `next_step` advice ("Declare safe one-shot scripts...").
   - *Fix:* Emit an explicit lockfile note in `inspect_node_dir` for standalone unlocked `package.json` (still suppressing members of enclosing skipped workspaces) and map it in `report.rs` to concrete `pnpm install` / `npm install --package-lock-only` guidance.
   - *Measured delta:* 12 repositories switched from silent skips to concrete `node_missing_lockfile` guidance.
4. **Reject single-hop delegated watch-mode `vitest` scripts (`nitrojs/nitro`, `vueuse/vueuse`):**
   - *Evidence:* `vueuse` (`"test": "nr test:unit --project=server"` -> `"test:unit": "vitest --project unit"`) and `nitro` (`"test": "... && pnpm test:rollup ..."` -> `"test:rollup": "NITRO_BUILDER=rollup pnpm vitest"`) bypassed direct watch-mode detection.
   - *Fix:* Check single-hop script delegation (`nr`, `pnpm [run]`, `npm run`, `yarn [run]`) against `package.json`'s `scripts` map unless the calling segment explicitly overrides with `run` / `--run` / `--no-watch` / `--watch=false` (preserving `vuejs/pinia`'s `pnpm run test:vitest run`).
   - *Measured delta:* Prevented 2 real non-interactive verification hangs (`nitro`, `vueuse`) while preserving their safe `typecheck` scripts.
5. **Surface active `ANNEAL_TOOLCHAIN_MANIFEST` `pnpm` version mismatches at `init` time (12/15 pnpm repos):**
   - *Evidence:* 12 of 15 `node-pnpm` repositories pinned a `packageManager: "pnpm@X.Y.Z"` version differing from the active Nix toolchain (`pnpm@11.1.2`), previously only surfaced after scaffolding via `doctor`.
   - *Fix:* Add a pure read-only metadata check (never executing `pnpm`) in `report.rs` that surfaces a high-severity `pnpm_version` gap and `next_steps` alignment instruction directly in `anneal init --dry-run --json` and `anneal init`.
   - *Measured delta:* `init_pnpm_version_gap_repos` moved `0 -> 12` (100% parity with `doctor`).

## Transparently Labeled Remaining Gaps

1. **No executed `verify` on the 79-repo field sample:** By design (safety constraint against running untrusted code unsandboxed), this study proves discovery, non-destructive scaffolding, Starlark graph loadability, and static readiness, NOT runtime test passage across all 79 repos.
2. **Ecosystem lockfile & rule coverage limits:**
   - **Rust libraries (8/16):** Most public Rust library crates omit and `.gitignore` `Cargo.lock`, requiring a one-time `cargo generate-lockfile` + `.gitignore` adjustment before offline `cargo_workspace` verification.
   - **Node `pnpm` version drift (12/15):** Real-world pnpm repositories pin exact `pnpm@10.x`/`11.x`/`12.x` versions; offline verification requires aligning the provisioned Node/pnpm toolchain with `packageManager`.
   - **Node non-pnpm ecosystems (13/14):** Unlocked npm repos (9), Yarn workspaces (2), `.npmrc` (1), and non-registry `package-lock.json` entries (1) remain outside automatic scaffolding.
   - **Python sdist/git & non-uv (9/20):** `python_workspace` intentionally requires offline-pinned binary wheels in `uv.lock` (`--no-build`), leaving non-uv repos (5), sdist-only PyPI dependencies (3), and `git` dependencies (1) to incremental migration or native `anneal plan`.
3. **CI parity gap (`127 / 497 = 25.6%`):** Starter targets focus on safe core build/test verification. Uncovered CI checks are predominantly `build` scripts with unconfirmed output directories (`204`), linters/formatters (`clippy`, `rustfmt`, `eslint`, `oxlint`, `oxfmt`, `ruff`, `mypy`: `66`), and custom Cargo feature-matrix jobs (`--all-features` / `--no-default-features`).
4. **Report truncation flag granularity:** `AdoptionReport.scan_truncated` combines directory-scan truncation (`2` repos: `vite`, `prettier`) with `adoption.rs`'s 512-file import-scanner cap (`20` additional repos, `22` total). The two caps should ideally be distinguished in future schema updates.

## Offline Verification and Replay

All offline tests and field study scripts run inside `nix develop --command` without Docker, release builds, or untrusted code execution:

```sh
# 1. Offline Rust integration tests (5 new field-adoption tests + 26 existing init/adoption tests)
nix develop --command cargo test -j2 --offline -p anneal-cli \
  --test field_adoption --test wave_adoption --test init_onboarding --test init_guided --test adoption

# 2. Offline Python harness unit tests (manifest SHA-256 schema, tar traversal guard, classifier, sanitizer)
nix develop --command python3 -B -m unittest discover -s scripts/field-adoption -p 'test_*.py' -v

# 3. Replay the 79-repo study against any Anneal binary (add --fetch if archives are not yet cached)
nix develop --command python3 -B scripts/field-adoption/run_field_study.py \
  --binary target/field/before/anneal \
  --label before \
  --json-out target/field/adoption/before.json

nix develop --command python3 -B scripts/field-adoption/run_field_study.py \
  --binary target/debug/anneal \
  --label after \
  --json-out target/field/adoption/after.json

# 4. Compare before vs after and regenerate sanitized docs/benchmarks/field-adoption.json
nix develop --command python3 -B scripts/field-adoption/analyze_results.py \
  target/field/adoption/before.json target/field/adoption/after.json

nix develop --command python3 -B scripts/field-adoption/generate_evidence.py \
  --before target/field/adoption/before.json \
  --after target/field/adoption/after.json \
  --out docs/benchmarks/field-adoption.json
```
