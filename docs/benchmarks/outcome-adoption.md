# Graduated Survey Adoption & Native Parity (`graduates` Cohort)

Seven substantial, digest-pinned repositories from the 79-repo discovery-only survey ([survey/catalog.toml](../../scripts/fixtures/corpus/survey/catalog.toml)) have been graduated into genuine executable Anneal adoption with isolated native parity verification.

- **Zero overlap with existing 32 integrations:** Disjoint from `core` (10 repos, [catalog.toml](../../scripts/fixtures/corpus/catalog.toml)) and `wave` (22 repos, [wave/catalog.toml](../../scripts/fixtures/corpus/wave/catalog.toml)), bringing total executable upstream coverage to **39 distinct repositories**.
- **Zero pin duplication:** Every graduated repo reuses its exact 40-hex commit and 64-hex archive SHA-256 `github_repository` declaration (`//:survey_<id>`) in [survey/sources/BUILD.anneal](../../scripts/fixtures/corpus/survey/sources/BUILD.anneal).
- **Three first-class locked ecosystems:** Rust (`cargo_workspace`: 3 repos), Python/uv (`python_workspace`: 3 repos), and Node/npm (`npm_workspace`: 1 repo).
- **Evidence & inventory:**
  - Catalog & scenarios: [scripts/fixtures/corpus/graduates/catalog.toml](../../scripts/fixtures/corpus/graduates/catalog.toml)
  - Reviewed inventory: [outcome-adoption-inventory.json](outcome-adoption-inventory.json)
  - Sanitized per-repo trial log: [outcome-adoption.jsonl](outcome-adoption.jsonl)
  - CI harness & offline tests: [scripts/outcome-adoption/](../../scripts/outcome-adoption/)

## Executed Run Summary

All **7 graduated repositories** passed both Anneal replay (`full-baseline` -> semantic fault edit -> `affected` verify expecting real test failures -> byte-exact revert -> `compare_clean_vs_warm`) and Seatbelt-isolated native parity (`clean` -> identical semantic fault -> `recovery`) on `macOS-27.2.1-arm64-arm-64bit-Mach-O` inside `nix develop` (`rustc 1.95.0`, `python 3.13.13`, `uv 0.11.16`, `node v22.22.3`, `pnpm 11.1.2`):

- **Binary & toolchain:** prebuilt `target/outcomes/before/anneal` (`sha256:217954ea1f47`), sibling `anneal-rustc-wrapper` (`sha256:8532899f05c8`), `ANNEAL_TOOLCHAIN_MANIFEST` (`sha256:87bf77241a27`).
- **Active test case parity:** **4,994 active (non-skipped) cases** in Anneal == **4,994 active cases** in isolated native (`5,002` total Anneal vs `5,003` total native; the sole `-1` skipped-only delta is `anyhow:compiletest::ui`, a nightly-only `trybuild` case always ignored on stable `rustc 1.95.0` and excluded via `cargo_workspace(exclude_integration_tests = ["anyhow:compiletest"])`).
- **Semantic fault detection:** **7/7** failed `mode = "affected"` in Anneal (**193** failing cases, `native_checks_count = 0`) and also failed in the native suite under Seatbelt (**189** failing cases; on Rust `anyhow` and `bytes`, Anneal runs independent integration/doc test actions and reports all failing suites [`2` and `7` cases], whereas native `cargo test --locked --offline` stops after the first failing test binary [`1` and `4` cases]).
- **Recovery & warm-vs-clean parity:** **7/7** matched clean vs warm verdicts, targets, and case counts after revert, with **100%** cache hits on Rust (`47/47`, `84/84`, `76/76`) and high warm reuse on Python/Node (`19/20`, `29/30`, `47/48`, `216/218`).
- **Scratch budget:** Serial one-project-at-a-time execution under `target/outcomes/adoption/work` stayed strictly **<= 750 MiB** across all 7 repos (peak **698.7 MiB** on `anyhow`, **696.1 MiB** on `flask`, down to **78.5 MiB** on `pluggy`).

## Per-Repository Results

| # | Graduate (`upstream` @ rev) | Ecosystem / Rule | Active Cases (Anneal vs Native) | Skipped (Anneal vs Native) | Fault Failed (Anneal vs Native) | Warm Hits | Warm vs Clean (Anneal) | Native Clean | Peak Scratch (Anneal / Native) | CI Gaps | Status |
| --- | --- | --- | ---: | ---: | ---: | ---: | --- | ---: | --- | ---: | --- |
| 1 | `dialoguer` (`console-rs/dialoguer` @ `37ad35d0a40e`) | rust / `cargo_workspace` | 41 vs 41 | 0 vs 0 | 1 vs 1 | 47 / 47 | 0.12 s vs 6.06 s | 3.18 s | 452.0 / 133.4 MiB | 3 | PASS |
| 2 | `anyhow` (`dtolnay/anyhow` @ `d31ea48146d7`) | rust / `cargo_workspace` | 99 vs 99 | 1 vs 2 | 2 vs 1 | 84 / 84 | 0.26 s vs 25.23 s | 11.49 s | 698.7 / 195.2 MiB | 3 | PASS |
| 3 | `bytes` (`tokio-rs/bytes` @ `67edc2b999d6`) | rust / `cargo_workspace` | 1,328 vs 1,328 | 0 vs 0 | 7 vs 4 | 76 / 76 | 0.49 s vs 25.05 s | 31.42 s | 403.2 / 210.3 MiB | 3 | PASS |
| 4 | `pluggy` (`pytest-dev/pluggy` @ `b282bc0d92e1`) | python-uv / `python_workspace` | 212 vs 212 | 0 vs 0 | 1 vs 1 | 19 / 20 | 1.46 s vs 3.91 s | 0.67 s | 78.5 / 34.4 MiB | 2 | PASS |
| 5 | `attrs` (`python-attrs/attrs` @ `89350d09c375`) | python-uv / `python_workspace` | 1,407 vs 1,407 | 7 vs 7 | 68 vs 68 | 29 / 30 | 6.36 s vs 10.75 s | 5.74 s | 517.1 / 237.0 MiB | 2 | PASS |
| 6 | `flask` (`pallets/flask` @ `49943b5a9441`) | python-uv / `python_workspace` | 493 vs 493 | 0 vs 0 | 24 vs 24 | 47 / 48 | 14.96 s vs 29.81 s | 3.19 s | 696.1 / 348.0 MiB | 3 | PASS |
| 7 | `commander` (`tj/commander.js` @ `6d7d1143f1a6`) | node-npm / `npm_workspace` | 1,414 vs 1,414 | 0 vs 0 | 90 vs 90 | 216 / 218 | 13.73 s vs 18.71 s | 1.44 s | 415.7 / 123.9 MiB | 3 | PASS |

Timings are single-host observations on a shared macOS arm64 machine and should not be used to rank tools. In `commander`, Anneal also executes the full upstream `npm run check` (`tsc` JS + TS, `tsd`, `eslint`, `prettier --check .`) as a build action on every verification.

### Semantic Faults Verified (Identical in Anneal & Native)

1. **`dialoguer` (`src/theme/render.rs`)**: Change `buf.rsplit('\n')` to `buf.split('\n')` in prompt last-line width calculation -> fails `theme::render::tests::input_prompt_width_uses_last_line`.
2. **`anyhow` (`src/error.rs`)**: Invert `Error::is` (`is_some()` -> `is_none()`) -> fails `test_downcast_ref` (plus integration assertions in Anneal).
3. **`bytes` (`src/bytes.rs`)**: Off-by-one truncation in `Bytes::slice` (`end - begin` -> `(end - begin).saturating_sub(1)`) -> fails `bytes` integration & doc tests.
4. **`pluggy` (`src/pluggy/_tracing.py`)**: Change `TagTracer._format_message` tag separator `':'` -> `','` -> fails `testing/test_tracer.py::test_simple` without breaking `pytest`'s own `pluggy` runtime.
5. **`attrs` (`src/attr/validators.py`)**: Invert `instance_of` validator check (`if not isinstance(...)` -> `if isinstance(...)`) -> fails 68 cases across validator/functional/setattr/pickle suites.
6. **`flask` (`src/flask/helpers.py`)**: Invert `get_debug_flag()` boolean result -> fails 24 cases across CLI, helpers, logging, templating, and error handling suites.
7. **`commander` (`lib/option.js`)**: Break `Option.is` (`||` -> `&&`) while keeping `npm run check` (`tsc`/`tsd`/`eslint`/`prettier`) passing -> fails 90 `node --test` cases.

## Real Unsupported CI Gaps Discovered

Every repository records concrete, machine-readable `[[integrations.ci_gaps]]` entries in [catalog.toml](../../scripts/fixtures/corpus/graduates/catalog.toml) (19 total across 7 repos). Four systemic Anneal adoption gaps stood out:

1. **`python_workspace` `--no-install-project` `.dist-info` gap (3/3 Python repos):** Because `python_workspace` syncs dependencies with `uv sync --no-install-project`, local package `.dist-info` metadata is absent in the test environment, causing `importlib.metadata.PackageNotFoundError` in `pluggy` (`testing/test_details.py`, 5 of 17 tests), `attrs` (`tests/test_packaging.py`, 5 tests), and `flask` (`tests/test_cli.py::test_get_version`, 1 test).
2. **`anneal init` non-`.py` test fixture omission (`flask`):** `anneal init` populated `python_workspace.srcs` with `.py` files only, omitting 20 template, static, and `.env`/`.flaskenv` fixture files under `tests/` and causing 47/494 failures until those 20 paths were declared manually in `BUILD.anneal`.
3. **Executable fixture permissions vs local source sweep symlinks (`commander`):**
   - *Baseline archive materialization (`source_permissions_baseline`):* `target/outcomes/before/anneal` stripped `+x` executable bits when materializing extensionless scripts under `tests/fixtures/pm*`, failing 15 tests (`default executable command` [3], no-suffix lookup [3], signals [8], `exitOverride` [1]).
   - *Local source sweeps (`local_sweep_symlinks`):* Even on newer Anneal builds where archive materialization preserves `+x` (confirmed during Linux managed replay), Anneal's local source sweeps still skip symlinks (`tests/fixtures/pmlink` and double-symlink fixtures), leaving 2 symlink lookup tests (`when subcommand file is symlink then lookup succeeds` and `when subcommand file is double symlink then lookup succeeds`) unsupported.
4. **Rust library lockfile omission & nightly targets (`anyhow`, `bytes`):** Upstream Rust libraries intentionally omit and `.gitignore` `Cargo.lock` (requiring reviewed lockfile patches in `setup.patches`), and `bytes`'s `benches/*.rs` uses nightly `#![feature(test)]` (requiring `exclude = ["benches"]`), while `anyhow:compiletest` (`trybuild`) is nightly-only (`exclude_integration_tests = ["anyhow:compiletest"]`). Multi-feature (`no_std`, `--all-features`), MSRV, Miri/Loom, tox/mypy/pyright, and multi-OS/multi-Node CI matrices remain outside single-target starter adoption.

## Concrete Empirical Limits

1. **Why no `node-pnpm` survey repo graduated under the 750 MiB cap:** All four smallest `node-pnpm` candidates in the 79-repo survey were empirically measured and exceeded 750 MiB during `pnpm_workspace` execution: `consola` (**773.0 MiB**), `ofetch` (**934.4 MiB**), `antfu-ni` (**951.0 MiB**), and `h3` (**>1,000 MiB**). `pnpm_workspace` fetches all cross-platform optional native bindings (`@esbuild/*`, `@oxc-*/*`, `@rollup/*` across every OS/arch) and stages CAS, `.pnpm-store`, and sandbox `node_modules` concurrently. Additionally, 12 of 15 `node-pnpm` survey repos pin a `packageManager` version differing from Nix's `pnpm@11.1.2`.
2. **Larger Rust CLIs under 750 MiB:** Single-run `verify` on `fd` peaked at **688.4–724.9 MiB** and `zoxide` at **731.0 MiB**; `compare_clean_vs_warm` (holding warm + clean stores simultaneously) exceeds 750 MiB.
3. **`anneal scenario` does not forward `--debug-info` or `--jobs` to inner `verify` subprocesses:** `crates/anneal-cli/src/scenario/runner.rs` invokes inner `anneal verify` without propagating outer `--debug-info none` or `--jobs`. For Rust graduates, setting `CARGO_PROFILE_{DEV,TEST}_DEBUG=0`, `CARGO_PROFILE_{DEV,TEST}_BUILD_OVERRIDE_DEBUG=0`, and `CARGO_PROFILE_{DEV,TEST}_STRIP=symbols` (plus `CARGO_BUILD_JOBS=2` and `CARGO_PROFILE_{DEV,TEST}_CODEGEN_UNITS=1` on `anyhow`) inside `cargo_workspace(env = {...})` kept `anyhow` stably at **698.7 MiB** on macOS (down from >900 MiB unstripped). On Linux CI, ELF debug/intermediate artifacts are larger (`flask` ~966 MiB, `anyhow` ~934 MiB before stripping), so Linux managed replay should pass `--max-scratch-mib 2048`.
4. **Native isolation scope:** On macOS, native test runs execute under `sandbox-exec` (Seatbelt: outbound & inbound network denied, writes restricted to the per-repo scratch directory and `/dev/null`, sensitive host `~/.ssh`/`~/.aws`/`~/.netrc`/etc. reads denied, all caches/stores redirected, `PYTHONDONTWRITEBYTECODE=1` to prevent same-second `.pyc` cache staleness on fault->revert, and `.venv/bin/python` symlink preserved without dereferencing). On Linux, `run.py` falls back to `env_only` isolation unless `--skip-native` is passed; Linux managed verification runs Anneal's own enforced sandbox via `--skip-native`.
5. **Process-group teardown:** `run_bounded` spawns subprocesses in a new session (`start_new_session=True`), terminates the entire process group via `os.killpg` on timeout/budget overage (handling macOS `EPERM` exit races and Linux zombie reaping), and retries transient `ENOTEMPTY`/`EBUSY` during `force_rmtree`.

## Reproducibility & CI CLI

```sh
# 1. Offline validation, inventory freshness, and unit tests (no network, no binary)
nix develop --command python3 -B -m unittest discover -s scripts/outcome-adoption -p 'test_*.py' -v
nix develop --command python3 -B scripts/outcome-adoption/run.py validate --check-inventory
nix develop --command python3 -B scripts/outcome-adoption/run.py list
nix develop --command python3 -B scripts/outcome-adoption/run.py inventory --check
nix develop --command python3 -B scripts/outcome-adoption/run.py run --dry-run

# 2. Full serial macOS Anneal + Seatbelt-isolated native parity capture (<= 750 MiB)
nix develop --command python3 -B scripts/outcome-adoption/run.py run \
  --anneal target/debug/anneal \
  --scratch-dir target/outcomes/adoption/work \
  --max-scratch-mib 750 \
  --timeout 360 \
  --jobs 1 \
  --debug-info none \
  --resume-jsonl \
  --jsonl target/outcomes/adoption/macos-graduates.jsonl

# 3. Managed Linux CI replay (--skip-native, 2048 MiB scratch budget)
nix develop --command python3 -B scripts/outcome-adoption/run.py run \
  --anneal target/debug/anneal \
  --skip-native \
  --max-scratch-mib 2048 \
  --scratch-dir target/outcomes/adoption/work \
  --jsonl target/outcomes/adoption/linux-graduates.jsonl

# 4. Sharded CI execution (e.g. 2 parallel runners)
nix develop --command python3 -B scripts/outcome-adoption/run.py run \
  --anneal target/debug/anneal --shard 1/2 --max-scratch-mib 750
```

## Scheduled checks

The [weekly workflow](../../.github/workflows/corpus.yml) runs these seven
scenarios separately from the read-only survey and the 32 core and wave
scenarios. The [acceptance check](../../scripts/outcomes/acceptance.py)
combines four shards per platform, verifies the source and fixture hashes,
and checks the baseline, fault and repair for every project. macOS requires
a native comparison under Seatbelt. Linux runs managed checks only.

The [Linux arm64 results](outcomes-graduates-linux.jsonl) use the updated
CLI and the same fixtures as the macOS study. All seven projects matched
the macOS active test counts. Peak sampled scratch was 965 MiB for Flask.
