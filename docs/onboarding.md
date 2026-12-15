# First-run onboarding with `anneal init`

`anneal init` scans an existing repository (the workspace root and subdirectories up to depth 2) and scaffolds starter `BUILD` files and `anneal.toml` without overwriting existing files.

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
still have useful native tests, including pytest in a project with a
registry-backed uv lockfile.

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
```

If the preview reports no new BUILD targets, check the detection notes.
`anneal.toml` alone defines no targets. Run `anneal describe` to see
existing targets or `anneal rules` for help writing a BUILD file.
[First-use trials](benchmarks/agent-adoption.md) cover ripgrep, Click and Vue.

Write the starter files and validate the workspace:

```sh
anneal init
anneal doctor
anneal check //...
anneal test //...
```

`anneal init` never overwrites an existing `BUILD`, `BUILD.anneal`, `anneal.toml`, or symlink, and never edits `.gitignore` (it prints a reminder if `.anneal/` is not listed). Re-running `anneal init` skips any file that already exists. The optional `--pin-toolchains` step updates toolchain entries in a regular `anneal.toml` and refuses a symlink at that path.

## What `anneal init` scaffolds

### Cargo workspaces (`cargo_workspace`)

A directory with a valid `Cargo.toml` receives `cargo_workspace(name = "<name>")` when:

- no ancestor directory is already a Cargo workspace root (so workspace member crates under a root or subdirectory Cargo workspace are never scaffolded as duplicate targets);
- the manifest declares `[workspace]` (with at least one member for virtual workspaces) or `[package]` with a `name`;
- a standalone `[package]` does not declare `[package].workspace` or `*.workspace = true` inheritance; and
- neither `[workspace].members` nor path dependencies escape the package directory via `..` or absolute paths.

`cargo_workspace` runs Cargo with `--offline --locked`. If `Cargo.lock` (and `vendor/`) is missing, `anneal init` still scaffolds the target and prints a note to run `cargo generate-lockfile` before `anneal check` or `anneal build`. If `Cargo.lock` contains Git dependencies without `vendor/`, `anneal init` points to [pinned Git archives](cargo-git.md). See [Cargo check and test selection](cargo-check.md) for daily commands.

### pnpm workspaces (`pnpm_workspace`)

For a project with an exact `packageManager` pin, run `anneal doctor TARGET`
with the proposed label after initialization. It warns about a version mismatch
when the selected pnpm installation exposes standard package metadata. A
launcher such as Corepack can hide the installed version. Use a Node toolchain
that supplies the requested pnpm version because the install runs offline.

A directory with both `package.json` and `pnpm-lock.yaml` (and not inside an ancestor pnpm workspace) receives a `pnpm_workspace` target.

`anneal init` maps only scripts with safe, unambiguous semantics in `pnpm_workspace`:

- `"check"` → `{"kind": "build"}` (stamp-only; powers `anneal check`)
- `"typecheck"` → `{"kind": "build"}` (stamp-only; powers `anneal check` when `"check"` is absent)
- `"test"` → `{"kind": "test"}` (first-class test action for `anneal test`)

`anneal init` does not guess `output_dirs` for a `"build"` script and does not wire `"dev"`, `"start"`, or lifecycle scripts. If `package.json` defines `"build"`, `anneal init` prints a note showing how to declare its actual `outputs` or `output_dirs`. See [`pnpm_workspace`](pnpm-workspace.md) and [pnpm package sharing](pnpm-sharing.md).

### Python workspaces (`python_workspace`)

A directory with both `pyproject.toml` and `uv.lock` (and not inside an ancestor Python workspace) receives a `python_workspace` target **only when the lockfile satisfies Anneal's local/offline constraints**:

- every `[[package]]` entry in `uv.lock` uses `{ editable = "..." }`, `{ virtual = "..." }`, or a local `{ path = "...whl" }` inside the package directory;
- registry (`registry`), Git (`git`), URL (`url`), directory (`directory`), and non-wheel (sdist) dependencies are skipped with a note because `python_workspace` runs `uv sync --locked --no-build` with `UV_OFFLINE=1` and `UV_NO_INDEX=1`;
- local wheel files referenced by `{ path = "...whl" }` must exist on disk (missing wheels are skipped with a note explaining how to commit them or route them via `deps`).

For eligible projects, `anneal init`:

- populates `srcs` with `.py` and `.pyi` files, `py.typed` markers, workspace member `pyproject.toml` files, locked local `.whl` files, and any existing `[project].readme`, while excluding automatic inputs (`pyproject.toml`, `uv.lock`) and reserved paths (`.venv/`, `.anneal-python/`, `dist/`);
- omits `wheel` so the default target is a safe check target (add `wheel = "..."` and `deterministic = True` explicitly after verifying the backend produces identical bytes);
- wires `test = ["-m", "unittest", "discover"]` (or `["-m", "unittest", "discover", "-s", "tests"]` when tests live only under `tests/`) when `test_*.py` files import `unittest` and do not require an unlocked `pytest` runner.

See [Python workspaces with uv](python.md) for full details on toolchains, wheel builds, and routed wheel dependencies.

### Nickel configurations (`nickel_eval`)

Top-level `.ncl` files in a scanned directory receive `nickel_eval(name = "...", src = "...")` targets.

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

Onboarding scaffolding guarantees and end-to-end checks are covered by [`crates/anneal-cli/tests/init_onboarding.rs`](../crates/anneal-cli/tests/init_onboarding.rs).
