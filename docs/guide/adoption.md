# Adopting Anneal

Adopt Anneal incrementally without breaking existing native workflows. Start read-only, scaffold one package at a time, verify toolchains, and audit hygiene before expanding coverage.

## 1. Start read-only (before adding BUILD files)

In any repository—even with no `BUILD` or `anneal.toml` files—run Anneal's read-only discovery commands from the repository root:

```sh
anneal init --dry-run --json
anneal toolchain doctor
anneal toolchain status
anneal describe
anneal tests-for src/lib.rs
anneal plan
anneal plan --json
```

Without declared targets, Anneal inspects Cargo, Python, and JavaScript manifests in a bounded directory scan and suggests native commands to run yourself. Discovery never installs dependencies, runs project scripts, or writes `.anneal/`.

Review any suggested native command and the project's scripts before running them on your host.

Use `anneal init --interactive` to choose files after reviewing proposed
targets. The JSON preview also includes inferred imports and migration steps.
Use `anneal init --dry-run --report adoption.md` to preview a migration
report covering detected packages, CI gaps, service needs and toolchain hints.
After review, `anneal init --report adoption.md` writes the report alongside
the proposed scaffolding. Existing files are protected.
Confirm paths against actual generator output. Keep reviewed lockfiles in
version control, even if the upstream library ignores its Cargo.lock.

`anneal toolchain sync` previews how repository version hints map to pins.
After reviewing exact versions and providers, `anneal toolchain sync --apply
--provision` can write pins and download tools. Resolve ambiguous versions
explicitly. Never treat guessed commands as permission to execute project code.

## 2. Choose `BUILD` vs `BUILD.anneal`

Each package accepts one regular file named either `BUILD` or `BUILD.anneal` (labels stay identical).

- Prefer `BUILD.anneal` on case-insensitive filesystems (macOS) or in repos with a `build/` output directory (such as CMake) or a `.gitignore` rule for `build`.
- `anneal init --dry-run` checks for common `build/` collisions and proposes `BUILD.anneal` when needed.
- To migrate an existing tracked `BUILD` file: `git mv BUILD BUILD.anneal && anneal describe`.

## 3. Scaffold safely with `anneal init`

Preview before writing anything:

```sh
anneal init --dry-run
anneal init --dry-run --only api   # preview one directory plus root anneal.toml
```

Write starter files without overwriting existing `BUILD`, `BUILD.anneal`, `anneal.toml`, or symlinks:

```sh
anneal init --only api             # adopt one package first (use . for root)
# or:
anneal init                        # scaffold all eligible detected directories
```

What `anneal init` scaffolds:
- **`cargo_workspace`**: root or standalone `Cargo.toml` packages with locked offline dependencies. Never duplicates nested workspace members.
- **`npm_workspace`** for single packages with `package.json` and a v2 or v3 `package-lock.json`. Review the selected scripts and declare generator outputs explicitly.
- **`pnpm_workspace`**: directories with `package.json` and `pnpm-lock.yaml`, wiring only safe unambiguous scripts (`check`, `typecheck`, `test`). Declare `build` outputs/output_dirs explicitly.
- **`python_workspace`**: directories with `pyproject.toml` and offline-locked `uv.lock` with local projects, local wheels or compatible registry wheels pinned by SHA-256.
- **`nickel_eval`**: top-level `.ncl` files.

Ensure `.anneal/` is listed in `.gitignore`.

## 4. Configure toolchains

Anneal resolves toolchains in three tiers:

1. **Nix manifest (`ANNEAL_TOOLCHAIN_MANIFEST`)**: closure-complete `/nix/store/...` roots (default inside `nix develop`).
2. **Hash-pinned toolchains in `anneal.toml`**: portable SHA-256 pins unpacked into `~/.cache/anneal/toolchains/<sha256>/`:
   ```sh
   anneal init --pin-toolchains
   anneal toolchain add rust 1.85.0
   anneal toolchain add node 22.14.0
   anneal toolchain add pnpm 10.6.0
   anneal toolchain pin mytool https://example.invalid/tool.tar.gz --tool mytool=bin/mytool
   ```
3. **Host toolchains (local experimentation only)**: `--host-toolchains`, `ANNEAL_HOST_TOOLCHAINS=1`, or `provider = "host"` in `anneal.toml`. Structurally capped at `CacheTier::Local` and rejected by `--require-enforced`.

## 5. Validate, verify, and audit

Check sandbox, store, and target analysis before trusting results:

```sh
anneal doctor //api:service
anneal verify //api:service
anneal audit
```

- `anneal doctor <target>` validates sandbox support, toolchain resolution, and target analysis.
- `anneal audit` checks workspace hygiene—such as committed generated outputs, missing input routing, and verification coverage gaps—so issues are caught early.
- `anneal rules [<kind>] [--examples]` prints the live authoritative schema and loadable BUILD syntax offline.

## 6. Handle partially adopted repos honestly

When parts of a repository still rely on native suites outside the Anneal graph:

- `anneal plan` and `anneal verify` surface advisory native commands for uncovered ecosystems.
- For trusted checkouts where specific native suites are required for a complete verdict, declare them under `[[verify.native]]` in `anneal.toml` and run `anneal verify --with-native` explicitly after reviewing the commands.
- Keep host execution (`verify --with-native`, `setup --install`) disabled on untrusted checkouts and untrusted pull requests.

See `anneal guide generated-files` for routing generated outputs cleanly, and `anneal guide verification` for complete verification and handoff rules.
