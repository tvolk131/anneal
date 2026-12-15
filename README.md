# Anneal

Anneal is a pre-1.0 build system for polyglot repositories. It coordinates native tools
such as Cargo, pnpm, uv, and Nickel through an explicit target and action graph, routes
generated files between them, and runs declared actions inside sandboxed boundaries.
It reuses exact local results and preserves selected native-tool state between builds.

In an existing project, start with `anneal describe` or `anneal plan`.
With no declared targets, they [suggest native test commands](docs/onboarding.md#before-you-add-build-files)
without installing dependencies or writing build files. With
[per-test coverage](docs/plan.md#find-tests-that-exercised-a-line), use
`anneal tests-for <path> --line <number>` to find tests that exercised a line.

After partial adoption, `plan` and `verify` also show
[native commands that may still be needed](docs/verify.md#native-follow-up).
For trusted checkouts, [declare required native suites](docs/verify.md#run-declared-native-checks)
and use `anneal verify --with-native` to include them in the full verdict.
These commands run on the host, uncached, with the caller's permissions.
Commit the sources and generators. Route generated files directly into
consumers through `deps` or `data`. Leave the outputs out of Git.
Managed builds need no checkout preparation. Use [`anneal setup`](docs/materialize.md)
for ignored copies needed by your editor or native tools.
The [polyglot setup study](docs/benchmarks/agent-polyglot-setup.md)
shows how this worked in cmark, FastAPI and ipywidgets.

Anneal is under active development. The repository contains both working software and
designs for later product stages; this README is the authoritative summary of what the
current tree implements. Update the matrix when a feature's availability changes.

Status labels:

- **Available** — implemented, exposed through the current API or CLI, and covered by tests.
- **Partial** — useful today, with an important limitation called out below.
- **Experimental** — infrastructure or a vertical slice exists, but it is not yet a
  complete production path.
- **Planned** — designed or tracked, but not implemented.

## Current implementation status

| Area | Status | Current behavior and remaining work |
|---|---|---|
| Loading and analysis | **Available** | Accepts one [`BUILD` or `BUILD.anneal`](docs/onboarding.md#choose-a-package-file) per package. Loads the requested target's transitive package closure with Starlark `load("//pkg:file.bzl", ...)` macro support (cycle-checked and workspace-scoped), Buck2-style subtarget selectors (`//pkg:target[group]`), and nested `anneal.toml` workspace boundaries; whole-workspace loading supports reverse-dependency queries and wildcard target patterns (`//...`, `//pkg/...`, `//pkg:all`). Generated-path collisions and generated-output/source shadowing fail during analysis. Enforcing one sweeping workspace owner per package remains planned. |
| Local execution and caching | **Partial** | Executes independent actions concurrently, caches content-addressed results with provenance-filtered lookups (`Incremental` reuses both `Local` and `Promotable` remote hits; `Hermetic` rejects `warm_state` entries), reuses warm tool state, captures first-class test actions (`test_exit_code` + combined output), streams completion, preserves independent work after failures, skips failed dependents, and reports bounded failure output. `build` and `test` execute the demanded action subgraph (including `//...` wildcards), so a build never runs a dependency's test actions; `test --base` executes every affected target's demanded actions. The store lives behind `anneal-store` with a crash-safe layout, capability-guarded writes, and interruption tests. |
| Linux sandbox | **Available** | Bubblewrap provides namespace-based filesystem and network isolation. Linux sandbox tests run through the Docker CI path. |
| macOS sandbox | **Partial** | Seatbelt denies undeclared file access and network access according to action policy, with scrubbed environments and declared toolchain roots. It is graded `LoudBestEffort`, not Linux-equivalent `Enforced`; a Linux VM is a proposal, not a committed execution path. |
| Incremental cone execution | **Available** | `build` and `test` derive dirty owned packages from `git status` (ignoring unowned root docs) plus any explicit `--incremental <TARGET>` pins, color that upward cone `Incremental`, and color the rest `Hermetic` (enforcing monotonicity). Because `Mutate` state is excluded from semantic action identity and gated by provenance (`warm_state` / `CacheTier`), `Incremental` builds reuse `Promotable` CI remote cache hits while `Hermetic` runs verify cold. |
| Trust, tiers, and provenance | **Available** | Enforcement grades, local/promotable cache tiers, cache-entry provenance, and `--require-enforced` are implemented and enforced at the remote-cache boundary: only `Promotable` entries upload, downloaded blobs are SHA-256 verified before local CAS admission, and `--require-enforced` rejects weakly-enforced remote provenance. [`anneal explain --trust`](docs/explain.md) shows the recorded execution and cache provenance. |
| Persistent state model | **Partial** | Typed phase-separated (`Produce`/`Read`) and attested interleaved (`Mutate`) state lower to decoupled `StateAttachment`s on `Action`, independent of `CachePolicy`; actions can attach multiple `Read` states alongside one owned state (`Produce` or `Mutate`), with per-path snapshot slots and Hermetic enforcement forbidding `Mutate`. `Read` state keys enter action identity; `Produce`/`Mutate` owners currently cap at the local tier. Single-producer structural enforcement remains planned. |
| Analysis-time tool queries | **Partial** | `QuerySpec` provides sealed, network-denied queries with stable roots, captured stdout, and CAS-backed caching. `cargo_workspace` uses it for authoritative `cargo metadata --no-deps` discovery when an executor is wired (with a query-free manifest fallback). Queries cannot yet read phase-separated state or consume generated artifacts. |
| [Agent workflows](docs/agents-and-ci.md) | **Available** | [First-run setup](docs/onboarding.md), [offline rule help and artifact inspection](docs/outputs.md), [verification plans](docs/plan.md), [affected verification and failure history](docs/verify.md), shared action and compiler budgets, `doctor`, `check`, JSON diagnostics, `test --case`, `test --failed` and [CI sharding](docs/sharding.md). |
| [Python](docs/python.md) | **Partial** | `python_workspace` uses uv and Python with offline locked dependencies, syntax checks, test commands and root wheel builds. Dependencies must be available locally. |
| [Protobuf and gRPC](docs/protobuf.md) | **Experimental** | A reusable `rust_proto` Starlark macro compiles schemas with Protox and generates Prost messages and Tonic client/server code. Includes an in-process gRPC test. |
| `cargo_workspace` | **Partial** | Builds coarse Cargo workspaces (including Anneal itself via root `BUILD`), maintains warm `target/` state, discovers workspace targets via `cargo metadata --no-deps`, splits coarse workspace unit/binary test compilation (`--lib`/`--bins`) from parallel per-binary first-class test execution, runs workspace doc and integration tests without repeating unit cases (preserving `CARGO_BIN_EXE_*` and `CARGO_MANIFEST_DIR` on both Linux and macOS), supports `features` / `all_features` / `no_default_features`, list-or-dict `data` routing, fixed-output crates.io downloads with parallel [per-package extraction](docs/sandboxing.md#cargo-package-trees) and shared read-only Linux mounts (preserving existing `.cargo/config.toml` settings), declared native libraries, and Rust flag axes. Exposes `ArtifactKind::Executable` binaries and libraries as both default outputs and profile-free named subtargets (`[bin:<name>]`, `[bins]`, `[lib:<crate>]`, `[libs]`). Preserves Cargo fingerprint/`target/` reuse while setting `CARGO_INCREMENTAL=0` for reproducibility, and layers an automatic `anneal-rustc-wrapper` (`RUSTC_WRAPPER` over a per-action Unix socket) per-crate compiler cache backed by the local CAS and remote cache (HTTP / GHA v2) so independent workspaces and cold CI runners share compiled vendored crates without `.cargo-lock` contention. Supports [checking and selecting individual test binaries](docs/cargo-check.md), [staged manifests and lockfiles](docs/stage.md) and [pinned Git archives](docs/cargo-git.md) for single-package sources. |
| `pnpm_workspace` | **Partial** | Supports single- and multi-package (`pnpm-workspace.yaml`) workspaces with manifest-only `install` inputs and per-member `node_modules` state slots (including explicit absent slots for zero-dep members), fetches external npm tarballs pinned to `pnpm-lock.yaml` SHA-512 SRI integrity hashes via fixed-output downloads, [shares an immutable package store across local worktrees](docs/pnpm-sharing.md), performs frozen offline installs into private `node_modules` snapshots, runs declared `test`/`build` scripts (requiring declared `outputs`/`output_dirs` on `build` scripts except `check` and `typecheck`, exposing each build script as a `[<script>]` subtarget, with optional `deterministic = True` caching and `output_dirs` tree outputs), parses TAP v13/v14 and `node --test` structured test failures, and supports list-or-dict `data` routing. Lifecycle/native-build actions and a cross-machine portable pnpm store remain planned. |
| `nickel_eval` | **Available** | Exports a Nickel source (plus optional multi-file imported `srcs`) to a selected supported format and exposes it to downstream rules with configuration-invariant caching. |
| Generic, fetch, packaging, and routing rules | **Available** | `filegroup`, `alias`, `genrule` (`outs`, directory `out_dirs`, list-or-dict `deps`, `toolchains`, opt-in `deterministic = True`), `command_test` (first-class test action pruned on `build`, demanded on `test` / `test --base`), `http_file` / `http_archive` (native SHA-256/SHA-512 fixed-output downloads exporting `File` or extracted `Tree` providers with optional `strip_prefix`), `tar_pkg` (reproducible `.tar` / `.tar.gz` release archives with list-or-dict `deps` path remapping and executable permission preservation), and daemonless `oci_image` (pure-Rust CAS-to-CAS deterministic OCI Image Layout + Docker `manifest.json` `.oci.tar` assembly supporting `base` layering, `entrypoint`/`cmd`/`env`/`workdir`/`user`/`labels`/`exposed_ports`/`tag`, structurally `Enforced` and `Promotable`) compose cleanly through `.bzl` macros. |
| Worktree materialization | **Available** | `anneal materialize` mirrors generated inputs consumed by a target into tree-shaped paths, tracks ownership/digests, avoids mtime churn, refuses destructive overwrites by default, and supports `--check`, `--list`, `--clean`, and `--force`. [Native setup](docs/materialize.md) prepares ignored copies and optionally runs explicit host dependency commands with `--install`. Configured tracked refresh remains available for compatibility. [`anneal stage`](docs/stage.md) exports generated Cargo and pnpm manifests for subsequent analysis. |
| Dependency queries | **Partial** | `affected --base` (merge-base scoped), `--since`, `--explain`, and `--format json` (with untracked files included); `why <from> <to>`, `why --all <from> <to>`, and `why <target> --since` are available. Git paths automatically rebase to the workspace root when nested inside a larger repository. General `query`/`aquery` commands remain planned. |
| Toolchains | **Available** | Three-tier resolution: (1) Nix manifest (`ANNEAL_TOOLCHAIN_MANIFEST`) for closure-complete `/nix/store/...` roots (falling through to `anneal.toml` for custom tools not in the manifest); (2) Zero-Nix workspace `anneal.toml` with SHA-256 hash-pinned single-archive, binary, or multi-component (`rustc` + `cargo` + `rust-std`) toolchains unpacked into a shared user cache (`~/.cache/anneal/toolchains/<sha256>/`, portable cache identity across checkouts, automatic standard `/bin`+`/usr/bin` `posix-runtime` and platform Rust linker ABI), authored via `anneal toolchain add <rust|node|pnpm|go|uv|nickel> <ver>`, `anneal toolchain pin`, or `anneal init --pin-toolchains`; (3) explicit opt-in `--host-toolchains` / `ANNEAL_HOST_TOOLCHAINS=1` / `provider = "host"` (structurally capped at `CacheTier::Local` and rejected under `--require-enforced`). |
| Fixed-output downloads | **Available** | The executor downloads hash-pinned blobs over a Rust TLS stack, retries transient failures, verifies the expected digest before CAS admission, and skips the network when the pinned blob is already present. Exposed directly to `BUILD` files and `.bzl` macros via `http_file` and `http_archive`. |
| Remote cache and execution | **Available** | Content-addressed HTTP (`https://...`) and GitHub Actions Cache v2 (`--remote-cache gha` / `gha+<url>`, reading `ACTIONS_RESULTS_URL` + `ACTIONS_RUNTIME_TOKEN`) remote cache backends with streaming blob I/O, parallel tree transfers, per-run remote-vs-local hit and byte-transfer telemetry, verify-before-admit SHA-256 checks, `--require-enforced` provenance gating, and fail-open fallback. Includes a built-in self-hostable HTTP cache server (`anneal cache serve`) with bearer auth, SHA-256 upload verification, `--read-only`, and `--max-bytes` LRU eviction. Native S3/R2 SigV4 and remote execution remain planned. |
| Store lifecycle | **Available** | `anneal cache stats` reports CAS blob, action entry, snapshot, and warm-tree counts/sizes. `anneal cache gc` performs crash-safe pointer-first mark-and-sweep GC (preserving `anneal-tree-v1` and snapshot child blobs) with `--dry-run`, `--max-bytes`, `--max-age-days`, and `--prune-warm`. [Automatic retention](docs/retention.md) is opt-in for shared cache entries and idle worktree state. `anneal cache serve` serves a disk-backed HTTP remote cache. |
| Diagnostics and input sensing | **Partial** | Structured load/analysis/execution errors and actionable sandbox-denial hints on failed `Sealed` actions exist; stable error codes, `anneal explain`, and `anneal sense`/audit tracing remain planned. |
| Platforms | **Partial** | Linux and macOS are supported at different enforcement grades. Windows is not supported. Cross/exec-platform transitions remain planned. |

### Pre-1.0 trust hardening

Anneal's architecture requires cache hits to be interchangeable with executing the same
action. The identity layer now enforces this locally: the complete declared output mapping
and the network capability enter the action key (via an `ActionIdentity` struct whose field
set is pinned by per-field variation tests); file-digest memoization keys on mtime, size,
ctime, and inode, so a same-size, same-mtime replacement cannot reuse a stale digest;
arbitrary commands cache only through the explicit `deterministic` opt-in; and persistent
state keys include the declaring target, so distinct owners never share a warm tree. Action
cache hits verify their output blobs exist and fail open to a re-run. Remaining before a
strong shared-cache promise: broader cold-vs-warm neutrality verification and remote-cache
admission rules (see [`TODO.md`](TODO.md) and the
[anneal-store proposal](docs/proposals/anneal-store.md)).

## Current CLI

The current binary exposes:

```text
anneal rules [<kind>] [--examples] [--json]
anneal config paths [--json]
anneal doctor [<target>] [--json]
anneal plan [--since <git-ref> | --base <git-ref>] [--json]
anneal verify --with-native [--json]
anneal verify [<target|pattern> | --full | --base REF | --since REF] [--quick] [--compare baseline] [--json]
anneal baseline create [--json]
anneal retry [--json]
anneal status [--json]
anneal history [--json]
anneal failures [--new] [--json]
anneal describe [<target|pattern>] [--json]
anneal owners <path> [--json]
anneal tests-for <path> [--line <number>] [--json]
anneal deps <target> [--json]
anneal rdeps <target> [--json]
anneal build <target|pattern> [--json|--explain] [--out FILE]
anneal outputs <target> [--json]
anneal inspect <target> [<output>] [--files|--text] [--json]
anneal diff <target> [--against previous] [--json]
anneal check <target|pattern> [--json]
anneal explain [<target>] [--trust] [--json]
anneal stage <target> [--check]
anneal run <target> [--bin <name>] [-- <args>...]
anneal test <target|pattern> [--shard I/N [--timings FILE]] [--write-timings FILE] [--json]
anneal test '<cargo-target>[test:unit:<package>]' --case <exact-name> [--json]
anneal test --base <git-ref> [--shard I/N [--timings FILE]] [--write-timings FILE] [--json]
anneal test --failed [--json]
anneal affected [--since <git-ref> | --base <git-ref>] [--format <labels|json>] [--explain]
anneal why [--all] <from> <to>
anneal why <target> --since <git-ref>
anneal setup [--check | --install]
anneal materialize [<target>] [--check|--list|--clean] [--force]
anneal materialize [<target>] --refresh
anneal cache stats [--physical]
anneal cache gc [--dry-run] [--max-bytes <SIZE>] [--max-age-days <DAYS>] [--prune-warm] [--warm-max-age-days <DAYS>]
anneal cache serve [--bind <ADDR>] [--dir <DIR>] [--bearer-token <TOKEN>] [--read-only] [--max-bytes <SIZE>]
anneal init [--dry-run] [--pin-toolchains]
anneal toolchain add <rust|node|pnpm|go|uv|nickel> <VERSION> [--platforms <OS-ARCH,...>]
anneal toolchain pin <NAME> <URL> [--sha256 <HEX>] [--platform <OS-ARCH>] [--format tar|binary] [--strip-prefix <DIR>] [--tool <NAME=PATH>]...
```

Configuration flags include platform, optimization, LTO, debug-info, sanitizer,
coverage, execution mode (`--exec-mode`, `--incremental <TARGET>`), local parallelism (`--jobs`), shared limits (`--machine-jobs`), minimum enforcement floor, explicit host-toolchain
opt-in (`--host-toolchains`), verbose progress/test output (`-v` / `--verbose`), and HTTP
remote cache options (`--remote-cache`, `--remote-cache-namespace`,
`--remote-cache-read-only`). Run `anneal --help` for the exact grammar.

See [multiple worktrees and CI](docs/agents-and-ci.md) for a shared-budget
setup, affected-test selection, and the JSON response format. The
[macro reuse benchmark](docs/benchmarks/macros.md) checks output equality
against cold builds across independent worktrees.

## Building and testing

The supported contributor and current adopter environment is Nix:

```console
nix develop
cargo build --locked -p anneal-rustc-wrapper
cargo test --locked --workspace
cargo run -p anneal-cli -- --help
```

The flake packages the CLI and its matching Rust wrapper together. It also exports
the toolchain manifest.

```console
nix build .#anneal
nix build .#toolchain-manifest
```

Keep `anneal-rustc-wrapper` beside `anneal` and rebuild both when upgrading. The
wrapper tracks potential procedural macro consumers even with `ANNEAL_RUSTC_CACHE=0`.
Without it, Cargo builds start with an empty `target/` on action misses.
Builds and tests share dependencies through the default per-user store.
When several checkouts need the same crate at once, Anneal coordinates
[downloads and extraction](docs/sandboxing.md#concurrent-package-downloads-and-extraction)
and [compiler misses](docs/sandboxing.md#concurrent-compiler-misses).
Each checkout keeps its own writable Cargo target. Use `anneal test -v` to
see where time goes after an edit. Try `anneal --performance-profile auto config show --explain`
to inspect [developer settings](docs/settings.md) for this machine. Save
preferences in `.anneal/config.toml` for this checkout or in
`~/.config/anneal/config.toml` across projects.
With [test reuse](docs/cargo-check.md#opting-into-reuse-for-tests),
macOS tests can reuse a private read-only package tree and Linux tests can
start from private copies of a matching Cargo target.
For repeated edits to a selected Rust test binary, try
[`--incremental-tests true`](docs/cargo-check.md#incremental-compilation-for-selected-tests).
It keeps rustc work between edits and can skip relinking when switching cases.
Native tests can [launch directly after compilation](docs/benchmarks/edit-agents.md#selected-test-launch-and-staging)
and reuse an intact private source directory.
On Linux without reflinks, this also [reduces repeated writes](docs/benchmarks/edit-agents.md#private-compiler-artifacts)
by keeping verified dependency files in the checkout's test checkpoint.
For many worktrees on the same Linux filesystem, experimental
[`--shared-test-artifacts true`](docs/cargo-check.md#sharing-compiled-dependencies-on-linux)
can reduce the space these files occupy.
See [edit benchmarks](docs/benchmarks/edit-agents.md) for warm Cargo comparisons,
vendored dependency reuse and the optional `--performance-profile agents` budget.
The optional
[`vendor_proc_macro_inputs` declaration](docs/sandboxing.md#procedural-macro-inputs)
can reduce recompilation after edits if you know which workspace files macros
read while compiling vendored dependencies. The broader `proc_macro_inputs`
option covers workspace consumers too. To check a declaration, run
`anneal build //app:ws --verify-macro-inputs` before and after editing a suspected
input. Anneal [checks incremental builds automatically in CI](docs/sandboxing.md#checking-vendor-macro-inputs).

### Sharing compiler artifacts on disk

Anneal and Cargo Cow use the same `cow-core` library for filesystem clones,
capability checks, verified replacement and disk accounting. Anneal keeps its
own wrapper, sandbox, cache keys, store and garbage collector. No Cargo Cow
installation or daemon is required.

Set `ANNEAL_DEDUP_MACRO_OUTPUTS=1` to try sharing identical library outputs
from procedural macro consumers during incremental builds. This requires the
compiler cache socket and a filesystem that supports clones between the store
and the warm tree. The macro consumer still compiles. After Cargo succeeds,
Anneal checks private `.rlib` and `.rmeta` files in standard debug and release
layouts. The first occurrence seeds a local blob. A later match is cloned,
compared byte for byte and installed with the original mode and modification
time. The build summary counts replacements separately from cache hits.
Unreferenced blobs are eligible for normal GC. This feature defaults off
because hashing and verification add reads, especially on slow disks.

Run `anneal cache stats --physical` to scan the entire store together with
this workspace's warm trees. The scan counts hard links once and excludes
directory metadata. On APFS it estimates combined usage and overlap using
clone IDs. Partially diverged clones can make the estimate too high. Linux
reports allocated blocks and leaves physical usage unknown. These figures
cover a single workspace's warm trees even when many workspaces use the store.

The source of `third_party/cow-core` lives under `crates/cow-core` in Cargo Cow.
Run `python3 scripts/sync-cow-core.py` to verify the checked-in SHA-256 pin.
Use `--check-source /path/to/cargo-cow` to compare both checkouts, or
`--update /path/to/cargo-cow` to import a reviewed change and refresh the pin.
Run both workspaces' tests after updating.

The macOS CI lane also sets `ANNEAL_NETWORK_TESTS=1`. To run the pinned external
dependency checks after building the wrapper:

```console
ANNEAL_NETWORK_TESTS=1 cargo test --locked -p anneal-analysis --test rustc_cache --test pnpm_external_neutrality -- --nocapture
```

The Rust test builds a 34-package crates.io graph, runs the executable, and compares
the executable, library and unit test binaries with clean builds. It covers switching
between builds and tests, edits, a revert and snapshot restoration. The pnpm test
runs a Markdown formatter with 52 locked npm packages and
compares its output with independent fresh installs after edits, a revert, and a
dependency downgrade. Tests marked `#[ignore]` still require `--ignored`.

### Linux validation from Docker Desktop

Run `./scripts/test-linux-sandbox-docker.sh` for the focused Bubblewrap checks.
For the full suite, including network fixtures and the ignored transitive fetch,
resolve the locked Linux dev shell in a Docker volume. This also works on a Mac.

```sh
ANNEAL_LINUX_NIX=1 ANNEAL_LINUX_SANDBOX_COMMAND='
  set -e
  cargo build --locked -p anneal-rustc-wrapper
  ANNEAL_NETWORK_TESTS=1 cargo test --locked --workspace --no-fail-fast -- --include-ignored
' ./scripts/test-linux-sandbox-docker.sh
```

Use a trusted checkout. The test container runs privileged to create nested Linux
namespaces. It mounts the repository and the Linux Nix store read-only. Docker
keeps the Nix, Cargo and compilation caches in named volumes between runs.
See the [Linux benchmark procedure](docs/benchmarks/linux.md) for native comparisons.

## Documentation map

- [`examples/polyglot/README.md`](examples/polyglot/README.md) is a self-contained
  Nickel → Rust → TypeScript (`rust_ts_types` `.bzl` macro) → multi-package `pnpm_workspace` →
  `tar_pkg` walkthrough demonstrating early cutoff, `anneal run`, `affected --explain`, `why --all`,
  and `anneal materialize`.
- [`docs/README.md`](docs/README.md) defines documentation authority and status conventions.
- [`docs/why-anneal.md`](docs/why-anneal.md) explains the product thesis using current
  capabilities and commands.
- [`docs/roadmap.md`](docs/roadmap.md) separates current product, production-confidence work,
  and later directions.
- [`DESIGN.md`](DESIGN.md) is the concise as-built architecture overview.
- [`TODO.md`](TODO.md) is the active open engineering backlog.
- [`docs/rules.md`](docs/rules.md) and
  [`docs/sandbox-contract.md`](docs/sandbox-contract.md) are normative contracts.
- [`docs/proposals/`](docs/proposals/README.md) contains unimplemented designs;
  [`docs/archive/`](docs/archive/README.md) preserves superseded plans and investigation
  history.
