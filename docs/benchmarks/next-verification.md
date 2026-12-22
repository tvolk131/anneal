# Closing the eight field-coverage false greens with executable Anneal checks

This verification study turns all **8 real false greens** from
[`field-coverage.md`](field-coverage.md) and
[`scripts/field-coverage/{run,policy}.py`](../../scripts/field-coverage/run.py)
into real failing executable checks on their SHA-256-pinned upstream checkouts,
followed by verified passing repairs—without blanket `anneal verify --strict`
or grep-the-mutation shortcuts.

Independent replays on [macOS arm64](verification.zip "ZIP member next-verification.json") and
[Linux arm64](verification.zip "ZIP member next-linux-overlays.json") used the same seven pinned revisions
and the same eight edits. On both platforms the original checks missed all
eight regressions. With the overlays in place, every clean baseline and
repair passed. Each regression failed the same set of actions with the same
failure codes on both platforms.

The [Linux run](next-linux.md#additional-verification-checks) used enforced
sandboxing. The macOS run used best-effort Seatbelt sandboxing. The CLI
hashes start with `8f3cd11de8ba` and `217954ea1f47`, respectively.

## Headline results

| Metric | Result | Notes |
| --- | ---: | --- |
| Pinned upstream repositories / false-green trials | **7 / 8** | Exact 1-to-1 match with `scripts/field-coverage/run.py` |
| Pre-overlay false greens re-confirmed (`verify` `ok: true, complete: true`) | **8 / 8** | Unmodified corpus adoption state |
| Overlaid clean baselines passing (`verify --full`, no `--strict`) | **8 / 8** | 0 policy blockers; all required actions & case counts asserted |
| Overlaid injected regressions caught (`verify`, no `--strict`) | **8 / 8** | Real compiler, typechecker, linter, C harness, or pytest failures |
| Overlaid repairs passing (`verify --full`, no `--strict`) | **8 / 8** | All required actions & test counts return green after revert |
| Trials passing all independent assertions | **8 / 8** | Exit code 0 from `scripts/next-verification/replay.py` |
| Real upstream checks vs focused new behavioral tests | **7 / 1** | Explicitly separated below alongside unsupported & unexecuted lanes |
| Blanket `--strict` or mutation-marker grep shortcuts | **0** | Enforced programmatically by `audit_overlays_no_shortcuts()` |
| Peak disposable scratch under `target/next/verification/` | **645.37 MiB** | Serial per-repo cleanup; well below 1600 MiB (<= 1.6 GiB) cap |
| Total opt-in replay wall time | **472.23 s** | Includes pre-overlay false-green confirmation + overlay baseline/fail/repair |

## Per-trial verification matrix

Every trial ran four phases in a fresh disposable checkout prepared from its
SHA-256-verified corpus archive: (0) pre-overlay false-green confirmation,
(1) clean overlaid baseline (`anneal verify --full --json`), (2) injected
mutation (`anneal verify --json`), and (3) repair verification after reverting
the mutation (`anneal verify --full --json`).

| # | Trial & repo (`ref`, archive SHA-256) | Mutated file | Class | Coverage (`before -> after`) | Executable failure caught (no `--strict`) | Repair |
| ---: | --- | --- | --- | --- | --- | --- |
| 1 | `aho-nested-debug-crate`<br>`aho-corasick` (`1.1.2 -> 1.1.3`, `b63614acd239...`) | `aho-corasick-debug/main.rs` | Real upstream check | `uncovered -> test` | `cargo_workspace build //:aho-corasick` (`rustc` unclosed delimiter at `aho-corasick-debug/main.rs:165`) | Pass (150 unit cases) |
| 2 | `serde-json-nostd-crate`<br>`serde-json` (`v1.0.149`, `16442441a147...`) | `tests/crate/test.rs` | Real upstream check | `uncovered -> test` | `cargo_workspace build //:serde-json` (`rustc` `E0308: mismatched types` at `tests/crate/test.rs:3`) | Pass (integration suite green) |
| 3 | `semver-serde-feature-and-fuzz`<br>`semver` (`1.0.28`, `071246867adb...`) | `src/serde.rs` | Real upstream check | `test -> test` | `cargo_workspace build //:semver-serde` & `//:semver-no-default-serde` (`rustc` `E0407` + `E0308` at `src/serde.rs:6`; default `//:semver` unaffected) | Pass |
| 4 | `fastapi-auth-bypass`<br>`fastapi` (`0.8.0`, `a4db2e35a6e6...`) | `backend/app/core/security.py` | Focused new behavioral test | `test -> test` | `python_workspace test //backend:security_auth_tests` (3/4 pytest failures with `AssertionError` on `verify_password`, `crud.authenticate`, `/api/v1/login/access-token`; bonus: `//backend:lint_ruff` also flags `ARG001`) | Pass (4/4 auth + 11/11 openapi cases) |
| 5 | `fastapi-backend-lint-type`<br>`fastapi` (`0.8.0`, `a4db2e35a6e6...`) | `backend/app/utils.py` | Real upstream check | `test -> test` | `python_workspace test //backend:lint_mypy` (`[return-value]` + 3 `[arg-type]` errors in `backend/app/utils.py:31..101`) AND `//backend:lint_ruff` (`F401` unused `sys`) | Pass (40 files checked) |
| 6 | `lz4-unmodeled-frametest`<br>`lz4` (`v1.10.0`, `eb1a93e934d4...`) | `tests/frametest.c` | Real upstream check | `uncovered -> test` | `command_test //:upstream_frametest` (TAP `compile_frametest` fail: `cc` error at `tests/frametest.c:1344`) | Pass (2/2 TAP: compile + `-v -i1`) |
| 7 | `xxhash-unmodeled-cli-sanity`<br>`xxhash` (`v0.8.4`, `ed9fa05b338a...`) | `tests/collisions/main.c` | Real upstream check | `uncovered -> test` | `command_test //:upstream_collisions_test` (TAP `compile_collisions_test` fail: `cc` error at `tests/collisions/main.c:1014`) | Pass (4/4 TAP: compile + single/filter/2-thread) |
| 8 | `ipywidgets-ts-widget-break`<br>`ipywidgets` (`8.1.7`, `3b129e21f69e...`) | `packages/base/src/widget.ts` | Real upstream check | `test -> test` | `npm_workspace build //tools/ts_base_check:base_typecheck typecheck` (`tsc` `TS1109`/`TS1005` at `pkg/src/widget.ts:666..669`) | Pass (`strict: true` across 12 `.ts` + generated `version.ts`) |

## Taxonomy separation: real upstream vs focused behavioral vs unsupported vs unexecuted

### 1. Real upstream checks (7 / 8 trials)

Each overlay models an actual upstream CI compiler, linter, typechecker, or
upstream C test harness via additive Anneal targets:

- **`aho-corasick` (Trial 1):** Adds `aho-corasick-debug` to the root Cargo
  workspace (`members = [".", "aho-corasick-debug"]`) with a checksum-pinned
  14-package `Cargo.lock`, exercising real `rustc` compilation of the nested
  crate via `cargo_workspace`.
- **`serde-json` (Trial 2):** Adds `tests/crate` (`serde_json_test`) to the root
  Cargo workspace (`members = [".", "tests/crate"]`) using zero new external
  crates (only adding the local `serde_json_test` entry to `Cargo.lock`).
- **`semver` (Trial 3):** Appends `//:semver-serde` (`features = ["serde"]`) and
  `//:semver-no-default-serde` (`no_default_features = True, features = ["serde"]`)
  to `BUILD.anneal`, matching `.github/workflows/ci.yml`.
- **`fastapi` lint/type (Trial 5):** Adds `//tools/backend_lint:env` (SHA-256
  pinned `uv.lock` with `mypy`, `ruff`, `types-passlib`) and runs `mypy app`
  (`strict = true`, 40 files) plus `ruff check app` via `//backend:lint_mypy`
  and `//backend:lint_ruff`, matching `.github/workflows/lint-backend.yml` ->
  `backend/scripts/lint.sh`.
- **`lz4` (Trial 6):** Appends `command_test //:upstream_frametest` compiling
  upstream `tests/frametest.c` with Nix `cc` against `lib/lz4{frame,,hc}.c` +
  `lib/xxhash.c` and running `frametest -v -i1`.
- **`xxhash` (Trial 7):** Appends `command_test //:upstream_collisions_test`
  compiling upstream `tests/collisions/{main.c,pool.c,threading.c,sort.cc,allcodecs/dummy.c}`
  (C11 + C++11 + pthreads via Nix `cc`) and executing `collisionsTest` across
  single-thread, `--filter`, and 2-thread (`--threadlog=1`) modes at 200,000 hashes.
- **`ipywidgets` (Trial 8):** Exports `//packages/base:ts_srcs` and adds
  `npm_workspace //tools/ts_base_check:base_typecheck` (SHA-512 pinned
  `package-lock.json` with TypeScript `~4.9.4` and `@jupyter-widgets/base`
  type dependencies) routing `packages/base/src/*.ts` and generated
  `//packages/base:generated_version` into `tsc -p tsconfig.json --noEmit`.

### 2. Focused new behavioral tests (1 / 8 trials)

- **`fastapi` auth bypass (Trial 4):** Upstream `.github/workflows/test-backend.yml`
  runs `pytest` against live `docker compose up -d db mailcatcher` containers
  (Postgres + Mailcatcher SMTP). Because a sealed offline sandbox has no Docker
  daemon or external database server, the `fastapi` overlay adds a focused new
  behavioral pytest module
  [`test_security_auth.py`](../../scripts/next-verification/fixtures/overlays/fastapi/backend/app/tests/test_security_auth.py)
  mounted as `//backend:security_auth_tests` (reusing `//backend:openapi[env]`,
  zero new packages). It directly tests `verify_password`, `get_password_hash`,
  `crud.authenticate`, and the real FastAPI `/api/v1/login/access-token` route
  over an in-memory SQLite session, verifying both accepted valid credentials
  and rejected wrong passwords (`400`).

### 3. Unsupported upstream CI lanes (18 documented across the 7 repos)

These upstream checks cannot execute in an offline sealed macOS arm64 sandbox
without nightly toolchains, bare-metal targets, Docker, or browser drivers:

- **Rust nightly / fuzz / miri / cross:** `cargo miri` (`serde-json`, `semver`),
  `cargo fuzz` / `libfuzzer-sys` (`semver/fuzz/parse_version.rs`, `serde-json/fuzz/`),
  `cargo docs-rs` / `-Z minimal-versions` / `-Z randomize-layout`, bare-metal
  `thumbv6m-none-eabi` stdlib (`serde-json`), Docker `cross` multi-arch matrix
  (`aho-corasick`).
- **Docker / browser / host memory:** `docker compose up -d db mailcatcher` and
  Playwright full-stack E2E (`fastapi`), Karma FirefoxHeadless/Chrome unit tests
  and full `jlpm --immutable` monorepo install (`ipywidgets`), Valgrind / 32-bit
  `-m32` / QEMU cross-arch (`lz4`, `xxhash`), and the 24-billion-hash full
  brute-force collision run requiring 32–192 GiB RAM (`xxhash`).

### 4. Unexecuted upstream CI lanes (16 documented across the 7 repos)

These checks were intentionally kept out of scope for this minimal additive
overlay study (and documented per trial in `manifest.toml` and
`next-verification.json`):

- Bounded C soak parameters instead of long upstream CI durations (`lz4`
  `-v -i1` vs `-T90s`; `xxhash` `--nbh=200000` vs `3200000`), plus CMake/Meson/
  amalgamation/C90/bench targets in `lz4` and `xxhash`.
- Additional Rust feature/MSRV/clippy/benchmark matrix legs (`aho-corasick`
  benchmarks & MSRV 1.60, `serde-json` extra feature flags & `clippy --pedantic`,
  `semver` Node.js differential test & `clippy --pedantic`).
- `fastapi` Postgres-coupled upstream `app/tests/{api,crud,scripts}/*.py`
  modules, `ruff format --check`, and 4 narrow `mypy` error-code overrides in
  `backend/mypy_config.toml` for pre-existing FastAPI 0.8.0 typing drift under
  Python 3.13 / Pydantic 2.12 / SQLModel 0.0.22 (`app.core.config`,
  `app.api.routes.{users,items}`, `app.tests.crud.test_user`).
- `ipywidgets` workspace-wide `eslint`/`prettier`, Sphinx docs, and sibling TS
  packages beyond `@jupyter-widgets/base`.

## Hash-pinned lockfile audit

All three lockfiles introduced by overlays are 100% cryptographically pinned
with zero unpinned external dependencies (verified automatically by
`test_verification.py` and `replay.py --dry-run`):

| Lockfile fixture | Format | Total / External pkgs | Missing hashes | SHA-256 |
| --- | --- | ---: | ---: | --- |
| [`aho-corasick/Cargo.lock`](../../scripts/next-verification/fixtures/overlays/aho-corasick/Cargo.lock) | Cargo (`checksum`) | 14 / 12 | **0** | `cdf1a7ed6852...` |
| [`fastapi/tools/backend_lint/uv.lock`](../../scripts/next-verification/fixtures/overlays/fastapi/tools/backend_lint/uv.lock) | uv (`sha256:`) | 93 / 92 | **0** | `2d098c0e6c0e...` |
| [`ipywidgets/tools/ts_base_check/package-lock.json`](../../scripts/next-verification/fixtures/overlays/ipywidgets/tools/ts_base_check/package-lock.json) | npm v3 (`sha512-`) | 60 / 60 | **0** | `7ff14fcdc4f4...` |

*(Overlay `BUILD` templates use `.in` / `.append` suffixes inside
`scripts/next-verification/fixtures/` so the root Anneal workspace walker never
treats fixture templates as live workspace packages.)*

## Deliverables and repeatability

The [scheduled workflow](../../.github/workflows/corpus.yml) runs the eight
regression checks on shard 4 of each platform and saves `regressions.json`.
It skips reproducing the historical miss so improvements to the original
selection can pass. Each overlay must pass clean, catch its assigned fault
and pass again after repair.

- Overlay manifest & reusable fixtures:
  [`scripts/next-verification/fixtures/manifest.toml`](../../scripts/next-verification/fixtures/manifest.toml)
  and `scripts/next-verification/fixtures/overlays/`
- Reusable overlay library & independent assertion engine:
  [`scripts/next-verification/overlays.py`](../../scripts/next-verification/overlays.py)
- Opt-in regression replay CLI:
  [`scripts/next-verification/replay.py`](../../scripts/next-verification/replay.py)
- Offline unit & integrity test suite:
  [`scripts/next-verification/test_verification.py`](../../scripts/next-verification/test_verification.py)
- Sanitized machine-readable evidence:
  [`docs/benchmarks/next-verification.json`](verification.zip)

```sh
# 1. Offline unit & integrity tests (no Anneal execution, no network, <0.1s)
nix develop --command python3 -B -m unittest scripts/next-verification/test_verification.py -v

# 2. Offline dry-run validation of manifest, lockfile hashes, and shortcut audit
nix develop --command python3 -B scripts/next-verification/replay.py --dry-run

# 3. Opt-in full 8-trial replay with actual Anneal
nix develop --command python3 -B scripts/next-verification/replay.py \
  --anneal target/debug/anneal \
  --scratch-dir target/next/verification \
  --json-out docs/benchmarks/next-verification.json
```

## Limits

- `mypy` on FastAPI 0.8.0 under Python 3.13 / Pydantic 2.12 / SQLModel 0.0.22
  requires 4 narrow per-module error-code overrides in `backend/mypy_config.toml`
  to avoid pre-existing version-drift errors unrelated to `app/utils.py`; all
  other 36 backend files (including `app/utils.py` and `app/core/security.py`)
  are checked with full `strict = true`, and `ruff check app` runs with zero
  overrides.
- The table reports macOS timings and scratch use with a warm object cache.
  Linux peaked at 479.2 MiB. The xxHash replay exercised `-lstdc++` on Linux
  and `-lc++` on macOS.
- Original corpus files under `scripts/fixtures/corpus/`,
  `scripts/field-coverage/`, and `docs/benchmarks/field-coverage.*` remain
  untouched; overlays are applied only inside disposable checkouts under
  `target/next/verification/`.
