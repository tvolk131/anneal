# First-run onboarding with `anneal init`

`anneal init` scans an existing repository (the workspace root and subdirectories up to bounded depth 4, capped at 512 directories) and scaffolds starter `BUILD` files and `anneal.toml` without overwriting existing files.

## Before you add BUILD files

From the project root, try these read-only commands with the project's
usual development environment active.

```sh
anneal describe
anneal tests-for src/lib.rs
anneal plan
anneal plan --json
```

If the workspace has no declared targets, Anneal looks for Cargo, Python
and JavaScript manifests using the same directory boundaries as `init`.
It suggests commands to run yourself. Review scripts and use the project's
normal dependency setup. Running a suggested command directly uses your
shell environment and the native tool's own caches. It creates no Anneal
verification record.

`describe` gives an overview. `tests-for` takes a workspace-relative file
even in a clean checkout. `plan` uses Git changes and also gives an overview
when the tree is clean. A focused command is a starting point. Run the
broader suite before relying on the result. Unsupported managed setups can
still have useful native tests, including pytest in a project with
source-only dependencies.

If you already collect [per-test coverage](plan.md#find-tests-that-exercised-a-line),
`tests-for` and `plan` can use it to find tests in other modules and packages.
For example, `anneal tests-for src/lib.py --line 42` looks up line 42 in
the recorded source. Discovery never runs a coverage collector.

## Adopt one directory

For an eligible project, review the proposed BUILD declarations before
opting into sandboxed execution. For example, for a Cargo project under
`api` with package name `service`, run the following from the repository root.

```sh
anneal init --dry-run --only api
anneal init --only api
anneal doctor //api:service
anneal verify //api:service
```

`--only DIR` selects one detected directory, including all starter rules
sharing its BUILD file. Use `.` for the root. This can create the root
`anneal.toml` and the selected BUILD file. It leaves sibling directories
alone and rejects nested workspace members without a starter of their own.
Toolchain pinning is a separate workspace-wide operation. After adoption,
the graph determines which actions Anneal runs. `plan` and `verify` can
still suggest [native commands](verify.md#native-follow-up) for projects
with custom or incomplete coverage. If native tools consume generated
files, [configure `anneal setup`](materialize.md) for fresh checkouts.

Proposed labels describe what initialization can write. Review lockfiles,
test scripts, and toolchain pins before verifying. Managed verification
runs the declared actions with sandboxing, stores run history and can reuse
eligible results. Compare the cache counts from two verification runs.
For details about a specific build, run `anneal build //api:service` and
then [`anneal explain --trust //api:service`](explain.md).

## Choose a package file

Each package can use either `BUILD` or `BUILD.anneal`. Use one regular
file with that exact spelling per directory. Both names can appear in
different packages in the same workspace. Labels stay the same.

On a case-insensitive filesystem, `BUILD` and `build/` occupy the same
path. A Git ignore rule for `build` can also hide the declaration.
`anneal init --dry-run` checks for common collisions, including CMake
projects, existing build directories and ignore rules. It can propose
`BUILD.anneal` for starter targets. It leaves existing files in place.
For a package that already uses a tracked `BUILD`, the following migration
keeps CMake's conventional output directory available.

```sh
git mv BUILD BUILD.anneal
anneal describe
cmake -S . -B build
```

Check any explicit references in scripts, ignore rules and CI paths.
For example, `/build/` can ignore the CMake output directory. Remove any
old `!BUILD` exception that also unignores that directory on your filesystem.
Workspace discovery skips nested directories containing a regular
`CMakeCache.txt`.
CMake projects still need their own build declarations and dependencies.

## Quick start

Preview what `anneal init` plans to create before writing anything:

```sh
anneal init --dry-run
anneal init --dry-run --json
anneal init --dry-run --report docs/anneal-adoption.md
```

`anneal init --dry-run --json` emits machine-readable version 1 JSON proposals (planned files and contents, detected projects, toolchain recommendations and version conflicts, audit suggestions, cross-language source imports into generated files, concrete producer/consumer + out-of-Git migration proposals, and a structured incremental `report` covering CI parity, native library / tool needs, runtime service needs, inferred edges, and remaining gaps) without writing any files or executing project scripts.

Pass `--report <PATH>` to emit a Markdown incremental adoption report to a new workspace-relative file (never overwrites existing files or follows symlinks, and previews under `--dry-run`).

For a guided walkthrough that lets you review audit findings, incremental adoption overview, and toolchain recommendations, choose which starter files to create, preview exact file contents, and confirm before writing:

```sh
anneal init --interactive
```

Guided interactive mode defaults to non-destructive choices:
- Existing files (`BUILD`, `BUILD.anneal`, `anneal.toml`) and symlinks are never overwritten.
- Toolchain pinning (`--pin-toolchains`) and final file writes require explicit confirmation (`y`/`yes`); pressing Enter at confirmation, answering `n`, or closing stdin cancels with zero files written.
- Out-of-Git migration proposals are strictly advisory — Anneal never untracks (`git rm`) or deletes tracked files automatically and never runs project scripts implicitly.

If the preview reports no new BUILD targets, check the detection notes.
`anneal.toml` alone defines no targets. Run `anneal describe` to see
existing targets or `anneal rules` for help writing a BUILD file.
[First-use trials](benchmarks/agent-adoption.md) cover ripgrep, Click and Vue.

Write the starter files noninteractively and validate the workspace:

```sh
anneal init
anneal doctor
anneal verify --full
```

`anneal init` prints an ordered `next steps:` checklist tailored to the repository (including concrete lockfile, `.gitignore`, pnpm alignment, or wheel remediation steps even when no starter `BUILD` file could be created yet, and placing prerequisites such as `cargo generate-lockfile` ahead of `anneal doctor` and `anneal verify`). `anneal doctor` also runs read-only workspace readiness checks—surfacing missing lockfiles, `.gitignore`-hidden lockfiles (`Cargo.lock`, `package-lock.json`, `pnpm-lock.yaml`, `uv.lock`), `pnpm` `packageManager` version mismatches (checked without executing `pnpm`), missing toolchain configuration, structured `blockers`, an honest `verify_ready` flag (distinguishing a loadable graph from a verification-ready workspace), and prerequisite-ordered `next:` commands (`next_steps` in `anneal doctor --json`). `anneal toolchain doctor` likewise detects `pnpm_version_mismatch` against the active `node` toolchain and `node_missing_pnpm` when `[toolchains.node]` lacks `pnpm`.

`anneal init` never overwrites an existing `BUILD`, `BUILD.anneal`, `anneal.toml`, or symlink, and never edits `.gitignore` (it prints a reminder if `.anneal/` is not listed). Re-running `anneal init` skips any file that already exists. The optional `--pin-toolchains` step updates toolchain entries in a regular `anneal.toml` and refuses a symlink at that path.

## Cross-language generated imports and out-of-Git migration proposals

Both `anneal audit` and `anneal init` (`--dry-run`, `--dry-run --json`, and `--interactive`) run a bounded, symlink-safe, zero-execution static scan for hand-written source files (TypeScript/JavaScript, Python, Rust, Go, C/C++, Protobuf, Nickel) importing or including generated files.

When unrouted imports into generated files are detected (for example, a TypeScript frontend importing an OpenAPI client generated from a Python backend, or Rust/Go/Python code importing Protobuf or Nickel outputs), Anneal surfaces concrete heuristic proposals showing:

- the importing source files and inferred consumer target (`data` for `cargo_workspace` / `pnpm_workspace` / `npm_workspace`, `deps` for `python_workspace` / `genrule` / `command_test`);
- a starter producer/consumer `BUILD` snippet and `[[materialize]]` entry for `anneal.toml`; and
- manual, step-by-step out-of-Git migration instructions (`.gitignore`, verifying parity, manual `git rm`, `anneal verify --full`, and `anneal setup`).

Anneal never untracks or deletes tracked files automatically; review each heuristic proposal and run `git rm` manually only after confirming your generator reproduces the outputs.

## What `anneal init` scaffolds

### Cargo workspaces (`cargo_workspace`)

A directory with a valid `Cargo.toml` receives `cargo_workspace(name = "<name>")` when:

- no ancestor directory is already a Cargo workspace root (so workspace member crates under a root or subdirectory Cargo workspace are never scaffolded as duplicate targets), unless the subdirectory is explicitly listed under `[workspace].exclude` in the ancestor `Cargo.toml`;
- the manifest declares `[workspace]` (with at least one member for virtual workspaces) or `[package]` with a `name`;
- a standalone `[package]` does not declare `[package].workspace` or `*.workspace = true` inheritance; and
- neither `[workspace].members` nor path dependencies escape the package directory via `..` or absolute paths.

When an outer `cargo_workspace` (workspace or single-package crate) encloses nested scaffolded packages (such as `apps/web` or an independent crate listed in `[workspace].exclude`), or when a single-package crate's `[package].exclude` lists existing directories holding independent nested `Cargo.toml` sub-crates (never excluding `src`, `tests`, `examples`, `benches`, or local `path =` dependencies), `anneal init` automatically emits `exclude = [...]` on the outer `cargo_workspace` so unrelated ecosystems and benchmark/debug sub-crates do not cause cache churn or package collisions.

`cargo_workspace` runs Cargo with `--offline --locked`. If `Cargo.lock` (and `vendor/`) is missing, `anneal init` still scaffolds the target, warns if `.gitignore` currently ignores `Cargo.lock`, and prints a `cargo generate-lockfile` prerequisite ahead of `anneal doctor` and `anneal verify`. If `Cargo.lock` contains Git dependencies without `vendor/`, `anneal init` points to [pinned Git archives](cargo-git.md). When `Cargo.toml` or `Cargo.lock` references common `-sys` crates (such as `openssl-sys`, `libpq-sys`, `libz-sys`, `curl-sys`), the adoption report highlights the corresponding `native_libs` declaration. See [Cargo check and test selection](cargo-check.md) for daily commands.

### npm packages (`npm_workspace`)

In a single package with a v2 or v3 `package-lock.json` whose dependency entries use HTTPS npm registry tarballs with SHA-512 integrity (no local `link`, bundled entries, or npm `workspaces`), inspect the proposed `check`, `typecheck` and `test` scripts. Incompatible lockfiles are skipped with an actionable note rather than emitting a broken target. Review build and generator scripts with `anneal audit`, declare their actual output paths, and route them directly to consuming targets. Previewing a package never installs dependencies or runs its scripts. A pnpm lockfile takes precedence when both are present. Yarn (`yarn.lock`) and Bun (`bun.lock`) projects are noted as unmodeled with native command guidance via `anneal plan`.

### pnpm workspaces (`pnpm_workspace`)

For a project with an exact `packageManager` pin, run `anneal doctor`,
`anneal doctor TARGET`, or `anneal toolchain doctor`. All three detect a
`pnpm_version_mismatch` without executing `pnpm` (reading Nix store metadata or
standard pnpm `package.json` metadata directly). A launcher such as Corepack
can hide the installed version. `pnpm_workspace` resolves both `node` and
`pnpm` from the `node` toolchain (`ANNEAL_TOOLCHAIN_MANIFEST` or
`[toolchains.node]`); standalone `[toolchains.pnpm]` from `anneal toolchain add pnpm`
serves `genrule`/`command_test` targets rather than `pnpm_workspace`. Use a
Node toolchain that supplies the requested pnpm version because the install
runs offline.

A directory with both `package.json` and `pnpm-lock.yaml` (and not inside an ancestor pnpm workspace) receives a `pnpm_workspace` target.

`anneal init` maps only scripts with safe, unambiguous, one-shot semantics in `pnpm_workspace` and `npm_workspace`:

- `"check"` → `{"kind": "build"}` (stamp-only; powers `anneal check`)
- `"typecheck"` → `{"kind": "build"}` (stamp-only; powers `anneal check` when `"check"` is absent)
- `"test"` → `{"kind": "test"}` (first-class test action for `anneal test`), falling back to `"test:unit"`, `"test-unit"`, `"test:run"`, `"test:ci"`, or `"test-ci"` when `"test"` is absent, watch-mode, or a placeholder

When a package has no safe `check` or `typecheck` script, `anneal init` also looks for a one-shot `type-check` or `check-types` script and exposes it through `[check]`. `anneal init` refuses to auto-wire `npm init` placeholder scripts (`no test specified`), watch-mode scripts (`--watch`, `-w`, bare `vitest`, including via `pnpm exec vitest` / `npx vitest`), or network/browser-E2E/container/destructive commands (`curl`, `wget`, `rm -rf`, `docker`, `playwright`, `cypress`, `publish`, `deploy`), and never guesses `output_dirs` for a `"build"` script or wires `"dev"`, `"start"`, or lifecycle scripts. If `package.json` defines `"build"`, `anneal init` prints a note showing how to declare its actual `outputs` or `output_dirs`. See [`pnpm_workspace`](pnpm-workspace.md) and [pnpm package sharing](pnpm-sharing.md).

### Python workspaces (`python_workspace`)

A directory with both `pyproject.toml` and `uv.lock` (and not inside an ancestor Python workspace) receives a `python_workspace` target **only when the lockfile satisfies Anneal's local/offline constraints**:

- Package sources may be local editable or virtual projects, local wheels, or registry packages with HTTPS wheels pinned by SHA-256.
- Git, direct URLs, directories and source-only dependencies are skipped, with `anneal init` listing all offending lockfile entries together (sdist-only packages, git/URL sources, and missing local wheels) instead of stopping at the first blocker. Discovery cannot guarantee a compatible wheel for your interpreter and platform. Review the lockfile before running a build.
- local wheel files referenced by `{ path = "...whl" }` must exist on disk (missing wheels are skipped with a note explaining how to commit them or route them via `deps`).

For eligible projects, `anneal init`:

- populates `srcs` with `.py` and `.pyi` files, `py.typed` markers, `pytest.ini` (and `setup.cfg` when it defines `[tool:pytest]`, or `tox.ini` when it defines `[pytest]`), workspace member `pyproject.toml` files, locked local `.whl` files, and any existing `[project].readme`, `[project].license.file`, or literal `[project].license-files` entries, while excluding automatic inputs (`pyproject.toml`, `uv.lock`) and reserved paths (`.venv/`, `.anneal-python/`, `.anneal-services/`, `dist/`);
- omits `wheel` so the default target is a safe check target (add `wheel = "..."` and `deterministic = True` explicitly after verifying the backend produces identical bytes);
- proposes `test = ["-m", "pytest", "-q"]` for discovered tests (`test_*.py` and `*_test.py` under root, `tests/`, `test/`, `*/tests/`, or configured `[tool.pytest.ini_options] testpaths`) when pytest is locked. Otherwise it wires `test = ["-m", "unittest", "discover"]` (or `-s tests` / `-s test` when tests live only under `tests/` or `test/`) when `test_*.py` files import `unittest` and do not require an unlocked `pytest` runner.

See [Python workspaces with uv](python.md) for full details on toolchains, wheel builds, and routed wheel dependencies.

### Nickel configurations (`nickel_eval`)

Top-level `.ncl` files in a scanned directory receive `nickel_eval(name = "...", src = "...")` targets.

## Incremental adoption report: CI, tools, services, and edges

To make incremental adoption of existing mixed repositories transparent without guessing unsafe commands, `anneal init` statically analyzes the repository (never executing scripts and never reading real `.env` secrets) and produces a structured report in `--json`, a concise summary on stdout, and an optional Markdown report via `--report <PATH>`:

- **Starter targets and verification commands** list proposed labels, rules, BUILD files and commands. Review the prerequisites first. For example, a Cargo project without a lockfile or vendored dependencies gets a `cargo generate-lockfile` step before verification. Existing BUILD files that differ from the starter are preserved and flagged for review.
- **Skipped and unmodeled manifests:** Cargo/Node/Python directories skipped for safety plus unmodeled ecosystems (`go.mod`, `CMakeLists.txt`, `yarn.lock`, `bun.lock`, `requirements.txt`, `setup.py`, `Pipfile`) with concrete next steps.
- **Dependency and generated edges:** cross-language imports into generated files, FastAPI/OpenAPI-to-frontend pipelines, Rust binding generators (`ts-rs`, `specta`, `typeshare`, `cbindgen`, `uniffi`, `pyo3`), Protobuf schemas, Nickel exports, and escaping local path dependencies. Tracked generated files are never auto-wired into colliding paths or untracked from Git.
- **CI and task-runner parity:** inspects `.github/workflows/*.yml` and `tox.ini` to distinguish steps already covered by starter targets from remaining CI gaps (`cargo clippy`, `cargo fmt`, feature matrices, `ruff`, `mypy`, `playwright`, CI-only matrices/secrets).
- **Toolchain and native library needs:** scans root and nested directories for `rust-toolchain.toml` / `rust-toolchain`, `.node-version` / `.nvmrc`, `packageManager`, `[tool.uv] required-version`, `go.mod`, and `.tool-versions`, flags cross-directory version conflicts, and detects Cargo `-sys` `native_libs` needs.
- **Runtime service needs:** inspects Compose files (`docker-compose*.yml`, `compose*.yml`), GitHub Actions `services:`, and key names (never values) from `.env.example` / `.env.sample` / `.env.template` to surface built-in `service(preset = "postgres")` and `service(preset = "redis")` snippets (see [services](services.md)) as well as custom daemon gaps.
- **Maintainable `anneal.toml`:** generated `anneal.toml` includes detected toolchain pin commands, real inferred `[[materialize]]` consumer targets, runtime service notes, and starter `[[verify.required]]` examples as clean comments without enabling `provider = "host"` implicitly.

## Safety boundaries

- **Nested Anneal workspaces:** subdirectories containing their own `anneal.toml` are skipped, matching workspace loading (`anneal doctor`, `anneal check //...`).
- **Package and target labels:** directories whose names are not valid Anneal package segments (`[a-zA-Z0-9_][a-zA-Z0-9_-]*`) are skipped with a note rather than emitting an unloadable `BUILD` file. Target names are sanitized to start with `[a-zA-Z0-9_]` and deduplicated when multiple ecosystems share a directory.
- **Symlinks and build directories:** symlinks, dot-directories, and build/cache directories (`target`, `node_modules`, `vendor`, `.venv`, `venv`, `__pycache__`, `dist`, `build`, `out`) are never traversed or overwritten.

## Toolchains after `anneal init`

Anneal resolves toolchains in three tiers:

1. **Nix manifest (`ANNEAL_TOOLCHAIN_MANIFEST`)** — the default when working inside `nix develop` (supplies Rust, Node, pnpm, Python, uv, and Nickel).
2. **Hash-pinned toolchains in `anneal.toml`** — `anneal init` inspects `rust-toolchain.toml` / `rust-toolchain`, `.node-version` / `.nvmrc`, `packageManager` (`pnpm@...`), exact `[tool.uv] required-version`, and `go.mod`, and prints matching `anneal toolchain add <preset> <version>` commands (or runs them with `anneal init --pin-toolchains`). Custom tools can be pinned with `anneal toolchain pin`. For `python_workspace`, configure both `python` (`python3`) and `uv` (`uv`) as shown in [Python workspaces with uv](python.md#toolchains).
3. **Explicit local-only host opt-in** — pass `--host-toolchains`, set `ANNEAL_HOST_TOOLCHAINS=1`, or uncomment `provider = "host"` in `anneal.toml` for local experimentation (capped at the local cache tier and rejected by `--require-enforced`).

## Verification

Onboarding scaffolding guarantees, honest readiness and blocker diagnostics, guided adoption flows, nested mixed-repo `init -> verify` adoption, incremental adoption reports, cross-language import/migration proposals, and fresh-repo adoption guidance are covered by [`crates/anneal-cli/tests/next_onboarding.rs`](../crates/anneal-cli/tests/next_onboarding.rs), [`crates/anneal-cli/tests/adoption.rs`](../crates/anneal-cli/tests/adoption.rs), [`crates/anneal-cli/tests/init_onboarding.rs`](../crates/anneal-cli/tests/init_onboarding.rs), [`crates/anneal-cli/tests/init_guided.rs`](../crates/anneal-cli/tests/init_guided.rs), [`crates/anneal-cli/tests/field_adoption.rs`](../crates/anneal-cli/tests/field_adoption.rs), [`crates/anneal-cli/tests/field_toolchain.rs`](../crates/anneal-cli/tests/field_toolchain.rs), and [`crates/anneal-cli/tests/wave_adoption.rs`](../crates/anneal-cli/tests/wave_adoption.rs). See [first-use onboarding measurements](benchmarks/next-onboarding.md) and [wave adoption measurements](benchmarks/wave-adoption.md) for before/after real-repository evidence.
