# Verification completeness against real upstream CI and injected regressions

This differential study evaluates how accurately `anneal audit` and `anneal coverage`
surface unmodeled verification gaps across **14 digest-pinned upstream projects**
(10 core corpus projects plus 4 wave projects spanning Rust, Python, TypeScript/JavaScript,
C, and polyglot workspaces), and tests **8 realistic semantic regressions** where plain
`anneal verify` returns a false green (`ok: true`, `complete: true`).

All measurements compare the frozen baseline CLI (`target/field/before/anneal`,
SHA-256 `ebbbd545bff9deca...`) against the candidate build (`target/debug/anneal`,
SHA-256 `c6a2c7038e1a8627...`) on macOS arm64. Raw sanitized evidence is stored in
[`field-coverage.json`](field.zip).

## Headline differential results

| Metric | Before | After | Delta |
| --- | ---: | ---: | ---: |
| Pinned upstream projects evaluated | 14 | 14 | — |
| Workflows / `tox.ini` with detected `ci_workflow_gap` (out of 27 declared) | 14 | **24** | **+10 workflows** |
| Total `ci_workflow_gap` verification steps discovered | 55 | **158** | **+103 steps** |
| Uncovered source files accurately flagged (`anneal coverage`) | 199 | **212** | **+13 nested-crate files** |
| Injected semantic regressions reproducing `anneal verify` false green | 8 / 8 | 8 / 8 | — |
| False-green blind spots surfaced by `audit` / `coverage` | **0 / 8** | **8 / 8** | **+8 / 8 caught** |
| Peak disposable scratch under `target/field/coverage` | — | **25.46 MiB** | Well under 1 GiB cap |

The 3 declared verification files with zero remaining `ci_workflow_gap` after the change
are `.github/workflows/tests.yaml` in `click` and `jinja` (which delegate to `tox run -e ...`,
whose actual commands are audited directly in `tox.ini`) and `bottle`'s secondary config.

## Per-repository CI and coverage inventory

Every repository was extracted from its SHA-256-verified corpus tarball into disposable
scratch, adopted with its exact corpus scenario setup patches and edits, and inspected
read-only with `audit --strict --json` and `coverage --json`.

| Repository | Languages | Declared CI files | Workflows w/ gaps (before → after) | CI gap steps (before → after) | Uncovered / Total sources (before → after) | Strict blockers (before → after) |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| `aho-corasick` (`BurntSushi/aho-corasick`) | Rust | 1 | 1 → 1 | 8 → 8 | **0 → 8** / 40 | 11 → 19 |
| `click` (`pallets/click`) | Python | 2 | 1 → 1 | 4 → 4 | 24 → 24 / 70 | 13 → 13 |
| `ipywidgets` (`jupyter-widgets/ipywidgets`) | Py/TS/Ncl | 5 | **1 → 5** | **2 → 20** | 41 → 41 / 200 | 29 → 34 |
| `fastapi` (`fastapi/full-stack-fastapi-template`) | Py/TS/Ncl | 4 | **1 → 4** | **1 → 6** | 14 → 14 / 131 | 7 → 10 |
| `ripgrep` (`BurntSushi/ripgrep`) | Rust | 2 | 2 → 2 | **6 → 7** | 3 → 3 / 100 | 5 → 5 |
| `serde-json` (`serde-rs/json`) | Rust | 1 | 1 → 1 | **18 → 24** | **0 → 2** / 70 | 5 → 7 |
| `jinja` (`pallets/jinja`) | Python | 2 | 1 → 1 | 2 → 2 | 11 → 11 / 60 | 5 → 5 |
| `unified` (`unifiedjs/unified`) | TypeScript | 1 | 1 → 1 | 3 → 3 | 0 → 0 / 20 | 2 → 2 |
| `remark` (`remarkjs/remark`) | TypeScript | 1 | 1 → 1 | 3 → 3 | 0 → 0 / 10 | 2 → 2 |
| `lz4` (`lz4/lz4`) | C | 1 | **0 → 1** | **0 → 32** | 63 → 63 / 92 | 4 → 5 |
| `semver` (`dtolnay/semver`) | Rust | 1 | 1 → 1 | **5 → 13** | **0 → 3** / 19 | 4 → 5 |
| `xxhash` (`Cyan4973/xxHash`) | C | 2 | **0 → 2** | **0 → 33** | 36 → 36 / 50 | 7 → 9 |
| `bottle` (`bottlepy/bottle`) | Python | 2 | 1 → 1 | 1 → 1 | 2 → 2 / 32 | 3 → 3 |
| `jmespath` (`jmespath/jmespath.py`) | Python | 2 | 2 → 2 | 2 → 2 | 5 → 5 / 19 | 7 → 7 |

## Eight injected semantic regressions (false-green detection)

In each trial below, a clean baseline `anneal verify --full --json` passed (`ok: true`,
`complete: true`), a realistic edit was injected, and affected `anneal verify --json`
still returned **`ok: true`, `complete: true`** (a verified false green). The candidate
build surfaces all **8 / 8** blind spots that the baseline missed (**0 / 8**).

| Trial | Repository & edited file | Regression class | `verify` false green | Before signal | After signal |
| --- | --- | --- | --- | --- | --- |
| 1 | `aho-corasick` `aho-corasick-debug/main.rs` | Compile break in standalone nested Cargo crate | Confirmed (`ok: true`) | Coverage falsely claimed `test` | Coverage accurately marks `uncovered` (+7 sibling nested crates) |
| 2 | `serde-json` `tests/crate/test.rs` | Type break in standalone `no_std` compatibility crate | Confirmed (`ok: true`) | Coverage falsely claimed `test` | Coverage accurately marks `uncovered` (+`fuzz/` uncovered) |
| 3 | `semver` `src/serde.rs` (+ `fuzz/parse_version.rs`) | Type break behind optional `serde` Cargo feature | Confirmed (`ok: true`) | Generic `cargo check`; `fuzz/parse_version.rs` claimed `test` | Pinpoints `cargo check --features serde`, `cargo miri`, `cargo fuzz`; `fuzz/parse_version.rs` marked `uncovered` |
| 4 | `fastapi` `backend/app/core/security.py` | Password auth bypass (`verify_password` returns `True`) missed by 1-file pytest subset | Confirmed (`ok: true`) | 0 CI gaps in `test-backend.yml` | Catches unfiltered `pytest` gap in `test-backend.yml` via static expansion of `tests-start.sh` → `test.sh` (`coverage run -m pytest`) |
| 5 | `fastapi` `backend/app/utils.py` | Unused import + return type mismatch (`-> int`) | Confirmed (`ok: true`) | 0 CI gaps in `lint-backend.yml` | Catches `mypy` and `ruff` gaps in `lint-backend.yml` via static expansion of `backend/scripts/lint.sh` |
| 6 | `lz4` `tests/frametest.c` | Syntax break in unmodeled upstream C frame test harness | Confirmed (`ok: true`) | 0 CI gaps in `.github/workflows/ci.yml` | Catches 32 unmodeled CI steps (`make test-frametest`, `make c_standards_c90`, `cmake --build`, `meson test`, `tests/unicode_lint.sh`) |
| 7 | `xxhash` `tests/collisions/main.c` | Syntax break in unmodeled upstream C collision test | Confirmed (`ok: true`) | 0 CI gaps in `.github/workflows/ci.yml` | Catches 33 unmodeled CI steps across `ci.yml` and `cmake-cross-compile-test.yml` (`make`, `cmake --build`) |
| 8 | `ipywidgets` `packages/base/src/widget.ts` | TypeScript syntax break in unmodeled JS/TS workspace | Confirmed (`ok: true`) | 0 CI gaps in `lint.yml` & `build.yml`; missed `jlpm` & `sphinx` in `tests.yml` | Catches 20 CI steps across 5 workflows (`jlpm run lint:check`, `jlpm run build`, `jlpm run test:unit:firefox:headless`, `sphinx-build`, `packages/schema/generate-spec.py`) |

## What actually blocks a handoff

A [separate candidate replay](field-policy.json) ran a clean full verification
and then, for each injected change, ordinary affected verification followed by
strict affected verification in the same disposable checkout. All eight clean
runs passed. All eight changed checkouts returned success and `complete: true`
under ordinary verification. All eight then exited 1 under strict verification
with `ci_workflow_gap` and `uncovered_sources` among the blockers.

Strict policy inspects the entire graph. These findings can also block an
unchanged checkout. This exercise establishes that the policy refuses to
certify the incomplete coverage. Detecting each specific defect requires
adding and running the missing verification steps. The older binary could
already block some repositories for other findings. The 0/8 and 8/8 figures
above refer to the specific missing checks or uncovered paths.

Replay from a Nix shell with
`python3 -B scripts/field-coverage/policy.py --anneal target/debug/anneal --out /tmp/policy.json`.

## Evidence-backed production changes

All changes are confined to the read-only `audit` and `coverage` modules and execute zero
project scripts:

1. **Nested standalone package exclusion in [`audit/coverage.rs`](../../crates/anneal-cli/src/audit/coverage.rs):**
   Sweeping `cargo_workspace`, `npm_workspace`, and `pnpm_workspace` targets no longer claim
   coverage over descendant directories containing independent `Cargo.toml` or `package.json`
   manifests outside their declared workspace membership (`[workspace].members` /
   `[workspace].exclude` / `workspaces` / `pnpm-workspace.yaml`). All 9 real workspace
   members in `ripgrep` remain covered, while 13 previously misclassified files across
   `aho-corasick` (8), `serde-json` (2), and `semver` (3) are now reported `uncovered`.
2. **Deep static CI workflow analysis in [`audit/ci.rs`](../../crates/anneal-cli/src/audit/ci.rs):**
   - Joins `\` shell line continuations in `run: |`, folds `run: >` scalars, preserves quoted
     space-separated arguments (e.g. `--features "std alloc"`), honors workflow/job-level
     `defaults.run.working-directory`, and resolves `cd ..` cleanly.
   - Strips common CI wrappers (`uv run`, `poetry run`, `docker compose run`, `coverage run`,
     `xvfb-run`, `timeout`, `arch`, `env`) and statically expands repo-local shell scripts
     invoked by CI (bounded to 64 KiB, max depth 2, symlink-safe, zero execution).
   - Distinguishes filtered `pytest` invocations (single `.py` file, `-k`, `-m`, `::`) from
     unfiltered suite runs so a single-file smoke test never silences a full CI pytest gap.
   - Recognizes `make` (honoring `-C` and ignoring `clean`/`--version`), `cmake --build`,
     `meson test`, `jlpm` / `yarn` verification shorthands, `python -m sphinx`, `node --test`,
     `cargo miri`/`fuzz`/`docs-rs`/`outdated`, and standalone verification scripts (while
     ignoring setup/install/report-merge noise and emitting only allow-listed flags so secrets
     never leak).
3. **Structural JS script matching in [`audit/workflows.rs`](../../crates/anneal-cli/src/audit/workflows.rs) and deduplicated strict blockers in [`audit.rs`](../../crates/anneal-cli/src/audit.rs):**
   Replaced substring matching (`cmd.contains(script)`) with structural command recognition
   so commands like `test -f package.json` do not falsely cover `package.json` `"test"`,
   and deduplicated `anneal audit --strict` blockers consistently with `gap_snapshot`.

## Limitations and scope

- `anneal coverage` remains a **static declared-path estimate**, not runtime line coverage.
  Files listed in a target's `srcs` (such as `fastapi/backend/app/core/security.py` or
  `ipywidgets/packages/base/src/widget.ts`) still show a declared path to their owning
  target; catching that the target only runs a filtered pytest file or metadata check relies
  on `anneal audit`'s CI workflow gap analysis alongside `anneal coverage`.
- Static CI recognition covers a bounded, allow-listed subset of GitHub Actions and `tox.ini`
  commands (with `evidence` capped at 32 steps per workflow). Dynamic matrix expressions,
  external composite GitHub Actions, and custom host-only Docker services still require
  human review.
- Verification trials ran on macOS arm64 using the local Anneal sandbox (`LoudBestEffort`);
  audit and coverage checks are platform-independent and completely read-only.

## Repeat

```sh
nix develop --command cargo test --offline -j2 -p anneal-cli --test audit --test field_coverage
nix develop --command cargo test --offline -j2 -p anneal-cli --bin anneal audit
nix develop --command python3 -B scripts/field-coverage/run.py \
  --before target/field/before/anneal \
  --after target/debug/anneal \
  --scratch-dir target/field/coverage \
  --json-out docs/benchmarks/field-coverage.json
```
