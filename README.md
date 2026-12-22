# Anneal

Anneal is a pre-1.0 build system for polyglot repositories. It coordinates native tools
such as Cargo, npm, pnpm, uv, and Nickel through an explicit target and action graph, routes
generated files between them, and runs declared actions inside sandboxed boundaries.
It reuses exact local results and preserves selected native-tool state between builds.

## Start here

Use `anneal -h` for a one-screen command list grouped by task, `anneal --help`
for all global options, or `anneal help verify` for a specific command.

```sh
anneal guide adoption       # read the offline guide for this binary
anneal describe             # inspect the project without installing dependencies
anneal audit                # find possible gaps in adoption
anneal impact api/schema.py # trace a possible edit before changing a file
anneal plan                 # preview affected work
anneal verify               # run declared checks, tests and builds for your edits
```

To try the graph without writing BUILD files, use [`anneal --infer plan`](docs/manifest-inference.md)
and then `anneal --infer verify`. Explicit packages take precedence.
For a first adoption, preview `anneal init --json` or use `anneal init --interactive`.
Preview a [migration report](docs/onboarding.md) with
`anneal init --dry-run --report adoption.md`. Run `anneal toolchain doctor` for setup steps before applying any pins. Review
[declared verification paths](docs/audit.md#declared-verification-paths)
with `anneal coverage --gaps`. Use `anneal verify --explain` to see what
selected each target and `anneal why-not //pkg:suite` to investigate omissions.
The [self-hosting guide](docs/self-hosting.md) lists the checks Anneal runs on itself.

With no declared targets, start with [discovery](docs/onboarding.md#before-you-add-build-files).
In an adopted repository, express required suites as graph targets. Use
[`[[verify.required]]`](docs/verify.md#require-a-graph-action) for extra checks
that should follow particular changes. Use `anneal verify --full` for a clean
checkout. Discovered commands are suggestions. Required host checks left
pending make a normal run fail. Only opt in to [host execution](docs/verify.md#run-declared-native-checks)
in a trusted checkout.

**Commit authoritative sources, generators and lockfiles. Keep reproducible
generated outputs out of Git.** Route them to consumers with `deps` or
`data`. Managed actions use these outputs directly. Run
[`anneal setup`](docs/materialize.md) when editors or native tools need ignored
copies on disk. Use [`anneal gen --watch`](docs/generation.md) to keep configured
copies current during native development.

Read the [workflow guide](docs/guide/adoption.md), search with
`anneal guide --search "cache miss"`, or use the [portable agent skill](skills/anneal/SKILL.md).
With [per-test coverage](docs/plan.md#find-tests-that-exercised-a-line),
`anneal tests-for <path> --line <number>` identifies tests that exercised a line.

The [polyglot setup study](docs/benchmarks/agent-polyglot-setup.md)
shows how this worked in cmark, FastAPI and ipywidgets.
[Trace a schema edit](docs/impact.md) from its source through generated
files to affected consumers, then try the [cross-language examples](docs/benchmarks/contracts.md).

Use the [contract macros](docs/standard-contracts.md) to declare a generator
once and route its output from each consumer. Add a [compatibility test](docs/compatibility.md)
when a released client must keep working. For CI, see [graph hygiene](docs/audit.md)
and the [repository corpus](docs/corpus.md) with 32 core and wave scenarios plus
seven projects selected for executable checks from the survey.

The [field study](docs/benchmarks/field.md) follows 79 pinned repositories
from discovery to test-target analysis and reports separate trials of
verification coverage, tool choice, generated clients and shared caches.
The [developer workflow checks](docs/outcomes.md) compare each cross-language
edit with a fresh native run and record the cost of getting a verified result.
The [archive fidelity comparison](docs/benchmarks/outcomes.md) checks the
contents, executable bits and symlink targets of all 79 upstream archives.
The [native tool integration review](docs/benchmarks/architecture.md) documents
where Anneal reuses private state, when it rebuilds and how the team measured
correctness and cost across platforms. The [follow-up measurements](docs/benchmarks/virtualization.md)
cover large dependency trees, sandbox cleanup and Cargo compatibility.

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
| External Starlark libraries | **Experimental** | Use [versioned libraries](docs/libraries.md) with `load("@alias//pkg:defs.bzl", ...)`. Commit the manifest and lock. Run `anneal libraries sync --locked` to install pinned sources and `anneal libraries check` for an offline integrity check. |
| Local execution and caching | **Partial** | Executes independent actions concurrently, caches content-addressed results with provenance-filtered lookups (`Incremental` reuses both `Local` and `Promotable` remote hits; `Hermetic` rejects `warm_state` entries), reuses warm tool state, captures first-class test actions (`test_exit_code` + combined output), streams completion, preserves independent work after failures, skips failed dependents, and reports bounded failure output. `build` and `test` execute the demanded action subgraph (including `//...` wildcards), so a build never runs a dependency's test actions; `test --base` executes every affected target's demanded actions. The store lives behind `anneal-store` with a crash-safe layout, capability-guarded writes, and interruption tests. |
| Cache integrity | **Available** | Anneal [checks cached bytes](docs/cache-assurance.md#integrity-and-recovery) by default. Damaged results trigger verified refetch or recomputation. [Remote authentication](docs/cache-assurance.md#authenticated-remote-evidence) and importing signed validation are separate opt-ins. |
| Reproducibility and admission | **Available** | [Independent cold builds](docs/reproducibility.md) compare stock and custom rules. [Cache admission](docs/cache-assurance.md) can require local validation before reuse or publication. [Sampling and quarantine](docs/cache-challenges.md) detect and contain observed conflicts. |
| Linux sandbox | **Available** | Bubblewrap provides namespace-based filesystem and network isolation. Linux sandbox tests run through the Docker CI path. |
| macOS sandbox | **Partial** | Seatbelt denies undeclared file access and network access according to action policy, with scrubbed environments and declared toolchain roots. It is graded `LoudBestEffort`, not Linux-equivalent `Enforced`; a Linux VM is a proposal, not a committed execution path. |
| Incremental cone execution | **Available** | `build` and `test` derive dirty owned packages from `git status` (ignoring unowned root docs) plus any explicit `--incremental <TARGET>` pins, color that upward cone `Incremental`, and color the rest `Hermetic` (enforcing monotonicity). Because `Mutate` state is excluded from semantic action identity and gated by provenance (`warm_state` / `CacheTier`), `Incremental` builds reuse `Promotable` CI remote cache hits while `Hermetic` runs verify cold. |
| Trust, tiers, and provenance | **Available** | Enforcement grades, local/promotable cache tiers, cache-entry provenance, and `--require-enforced` are implemented and enforced at the remote-cache boundary: only `Promotable` entries upload, downloaded blobs are SHA-256 verified before local CAS admission, and `--require-enforced` rejects weakly-enforced remote provenance. [`anneal explain --trust`](docs/explain.md) shows the recorded execution and cache provenance. |
| Persistent state model | **Partial** | Typed phase-separated (`Produce`/`Read`) and attested interleaved (`Mutate`) state lower to decoupled `StateAttachment`s on `Action`, independent of `CachePolicy`; actions can attach multiple `Read` states alongside one owned state (`Produce` or `Mutate`), with per-path snapshot slots and Hermetic enforcement forbidding `Mutate`. `Read` state keys enter action identity; `Produce`/`Mutate` owners currently cap at the local tier. Single-producer structural enforcement remains planned. |
| Analysis-time tool queries | **Partial** | `QuerySpec` provides sealed, network-denied queries with stable roots, captured stdout, and CAS-backed caching. `cargo_workspace` uses it for authoritative `cargo metadata --no-deps` discovery when an executor is wired (with a query-free manifest fallback). Queries cannot yet read phase-separated state or consume generated artifacts. |
| [Agent workflows](docs/agents-and-ci.md) | **Available** | [First-run setup](docs/onboarding.md), [offline rule help and artifact inspection](docs/outputs.md), [verification plans](docs/plan.md), [affected verification and failure history](docs/verify.md), shared action and compiler budgets, `doctor`, `check`, JSON diagnostics, `test --case`, `test --failed` and [CI sharding](docs/sharding.md). |
| [Python](docs/python.md) | **Partial** | `python_workspace` uses uv and Python with locked local or SHA-256 pinned registry wheels, syntax checks, tests, generators and root wheel builds. Source distributions are unsupported. |
| [Protobuf and gRPC](docs/protobuf.md) | **Experimental** | A reusable `rust_proto` Starlark macro compiles schemas with Protox and generates Prost messages and Tonic client/server code. Includes an in-process gRPC test. |
| `cargo_workspace` | **Partial** | Builds coarse Cargo workspaces (including Anneal itself via root `BUILD`), maintains warm `target/` state, discovers workspace targets via `cargo metadata --no-deps`, splits coarse workspace unit/binary test compilation (`--lib`/`--bins`) from parallel per-binary first-class test execution, runs workspace doc and integration tests without repeating unit cases (preserving `CARGO_BIN_EXE_*` and `CARGO_MANIFEST_DIR` on both Linux and macOS), supports `features` / `all_features` / `no_default_features`, list-or-dict `data` routing, fixed-output crates.io downloads with parallel [per-package extraction](docs/sandboxing.md#cargo-package-trees) and shared read-only Linux mounts (preserving existing `.cargo/config.toml` settings), declared native libraries, and Rust flag axes. Exposes `ArtifactKind::Executable` binaries and libraries as both default outputs and profile-free named subtargets (`[bin:<name>]`, `[bins]`, `[lib:<crate>]`, `[libs]`). Preserves Cargo fingerprint/`target/` reuse while setting `CARGO_INCREMENTAL=0` for reproducibility, and layers an automatic `anneal-rustc-wrapper` (`RUSTC_WRAPPER` over a per-action Unix socket) per-crate compiler cache backed by the local CAS and remote cache (HTTP / GHA v2) so independent workspaces and cold CI runners share compiled vendored crates without `.cargo-lock` contention. Supports [checking and selecting individual test binaries](docs/cargo-check.md), [staged manifests and lockfiles](docs/stage.md) and [pinned Git archives](docs/cargo-git.md) for single-package sources. |
| `npm_workspace` | **Partial** | [Single packages](docs/npm-workspace.md) with v2 or v3 lockfiles, explicit build/test scripts and routed inputs. See the [generated client example](examples/api-client/README.md). |
| `pnpm_workspace` | **Partial** | Supports single- and multi-package (`pnpm-workspace.yaml`) workspaces with manifest-only `install` inputs and per-member `node_modules` state slots (including explicit absent slots for zero-dep members), fetches external npm tarballs pinned to `pnpm-lock.yaml` SHA-512 SRI integrity hashes via fixed-output downloads, [shares an immutable package store across local worktrees](docs/pnpm-sharing.md), performs frozen offline installs into private `node_modules` snapshots, runs declared `test`/`build` scripts (requiring declared `outputs`/`output_dirs` on `build` scripts except `check` and `typecheck`, exposing each build script as a `[<script>]` subtarget, with optional `deterministic = True` caching and `output_dirs` tree outputs), parses TAP v13/v14 and `node --test` structured test failures, and supports list-or-dict `data` routing. Lifecycle/native-build actions and a cross-machine portable pnpm store remain planned. |
| `nickel_eval` | **Available** | Exports a Nickel source (plus optional multi-file imported `srcs`) to a selected supported format and exposes it to downstream rules with configuration-invariant caching. |
| Generic, fetch, packaging, and routing rules | **Available** | `filegroup`, `alias`, `genrule` (`outs`, directory `out_dirs`, list-or-dict `deps`, `toolchains`, opt-in `deterministic = True`), `command_test` (first-class test action pruned on `build`, demanded on `test` / `test --base`), `http_file` / `http_archive` (native SHA-256/SHA-512 fixed-output downloads exporting `File` or extracted `Tree` providers with optional `strip_prefix`), `tar_pkg` (reproducible `.tar` / `.tar.gz` release archives with list-or-dict `deps` path remapping and executable permission preservation), and daemonless `oci_image` (pure-Rust CAS-to-CAS deterministic OCI Image Layout + Docker `manifest.json` `.oci.tar` assembly supporting `base` layering, `entrypoint`/`cmd`/`env`/`workdir`/`user`/`labels`/`exposed_ports`/`tag`, structurally `Enforced` and `Promotable`) compose cleanly through `.bzl` macros. |
| Worktree materialization | **Available** | `anneal materialize` mirrors generated inputs consumed by a target into tree-shaped paths, tracks ownership/digests, avoids mtime churn, refuses destructive overwrites by default, and supports `--check`, `--list`, `--clean`, and `--force`. [Native setup](docs/materialize.md) prepares ignored copies and optionally runs explicit host dependency commands with `--install`. Configured tracked refresh remains available for compatibility. [`anneal stage`](docs/stage.md) exports generated Cargo, npm and pnpm manifests for subsequent analysis. |
| Dependency queries | **Partial** | `affected --base` (merge-base scoped), `--since`, `--explain`, and `--format json` (with untracked files included); `why <from> <to>`, `why --all <from> <to>`, and `why <target> --since` are available. Graph edits use both revisions to follow removed edges. Incomplete history triggers workspace-wide selection with an explanation. Git paths rebase to nested workspace roots. General `query`/`aquery` commands remain planned. |
| Toolchains | **Available** | Three-tier resolution: (1) Nix manifest (`ANNEAL_TOOLCHAIN_MANIFEST`) for closure-complete `/nix/store/...` roots (falling through to `anneal.toml` for custom tools not in the manifest); (2) Zero-Nix workspace `anneal.toml` with SHA-256 hash-pinned single-archive, binary, or multi-component (`rustc` + `cargo` + `rust-std`) toolchains unpacked into a shared user cache (`~/.cache/anneal/toolchains/<sha256>/`, portable cache identity across checkouts, automatic standard `/bin`+`/usr/bin` `posix-runtime` and platform Rust linker ABI), authored via `anneal toolchain add <rust|node|pnpm|go|uv|nickel> <ver>`, `anneal toolchain pin`, or `anneal init --pin-toolchains`; (3) explicit opt-in `--host-toolchains` / `ANNEAL_HOST_TOOLCHAINS=1` / `provider = "host"` (structurally capped at `CacheTier::Local` and rejected under `--require-enforced`). |
| [External workspaces](docs/external-workspaces.md) | **Available** | Pin a repository archive, patch or overlay the tree, and build it with Cargo, npm, pnpm, or Python. See the [search example](examples/pinned-search/BUILD.anneal). |
| [Service tests](docs/services.md) | **Available** | Run supervised dependencies inside a test sandbox with private Unix sockets. Private TCP loopback and the [Chromium example](examples/browser/README.md) require Linux isolation. |
| [Acceptance scenarios](docs/scenarios.md) | **Available** | Replay changes in a private workspace, assert specific failures and compare clean and warm verification. |
| [Local distribution](docs/distribution.md) | **Available** | Package and verify matched CLI and compiler wrapper binaries. Includes a checksum-verified installer and a reusable GitHub Action. |
| Fixed-output downloads | **Available** | The executor downloads hash-pinned blobs over a Rust TLS stack, retries transient failures, verifies the expected digest before CAS admission, and skips the network when the pinned blob is already present. Exposed directly to `BUILD` files and `.bzl` macros via `http_file` and `http_archive`. |
| Remote cache and execution | **Available** | Content-addressed HTTP (`https://...`) and GitHub Actions Cache v2 (`--remote-cache gha` / `gha+<url>`, reading `ACTIONS_RESULTS_URL` + `ACTIONS_RUNTIME_TOKEN`) remote cache backends with streaming blob I/O, parallel tree transfers, per-run remote-vs-local hit and byte-transfer telemetry, verify-before-admit SHA-256 checks, `--require-enforced` provenance gating, and fail-open fallback. Includes a built-in self-hostable HTTP cache server (`anneal cache serve`) with bearer auth, SHA-256 upload verification, `--read-only`, and `--max-bytes` LRU eviction. Native S3/R2 SigV4 and remote execution remain planned. |
| Store lifecycle | **Available** | `anneal cache stats` reports CAS blob, action entry, snapshot, and warm-tree counts/sizes. `anneal cache gc` performs crash-safe pointer-first mark-and-sweep GC (preserving `anneal-tree-v1` and snapshot child blobs) with `--dry-run`, `--min-free`, `--max-bytes`, `--max-age-days`, and `--prune-warm`. [Automatic retention](docs/retention.md) is opt-in for shared cache entries and idle worktree state. `anneal cache serve` serves a disk-backed HTTP remote cache. |
| Diagnostics and input sensing | **Partial** | Use [`anneal sense`](docs/local-development.md) for advisory input observations on direct Python and Node script tests. System tracing remains planned. |
| Platforms | **Partial** | Linux and macOS are supported at different enforcement grades. Windows is not supported. Cross/exec-platform transitions remain planned. |

### Pre-1.0 trust hardening

A cache hit should be interchangeable with running the same action. Anneal keys
declared inputs, outputs, toolchains and capabilities, and re-executes when
required blobs are missing. Arbitrary commands start uncached. Setting
`deterministic = True` opts into reuse on the author's declaration by default.
Time, randomness and scheduling can still affect the output. Use the
[stock and custom rule walkthrough](docs/rule-assurance.md) to test a claim
and the [admission controls](docs/cache-assurance.md) to require evidence.

## Current CLI

The current binary exposes:

```text
anneal guide [<topic>] [--search QUERY] [--json]
anneal guide --install-skill DIR
anneal audit [--strict [--deny-unused]] [--json]
anneal coverage [--gaps] [--json]
anneal why-not <target> [--base REF | --since REF] [--quick] [--json]
anneal rules [<kind>] [--examples] [--json]
anneal config paths [--json]
anneal doctor [<target>] [--json]
anneal plan [--since <git-ref> | --base <git-ref>] [--json]
anneal verify --with-native [--json]
anneal verify --audit-scope [--base REF | --since REF] [--json]
anneal gen [TARGET] [--check] [--watch]
anneal verify [<target|pattern> | --full | --base REF | --since REF] [--quick | --strict] [--explain] [--compare baseline] [--json [--compact]]
anneal baseline create [--json]
anneal retry [--json [--compact]]
anneal status [--json]
anneal watch <target|pattern|--full> [--interval-ms MS] [--max-runs N] [--json]
anneal dev <service> [--cmd COMMAND] [--src FILE] [--toolchain NAME]
anneal sense <target> [--json]
anneal history [--json]
anneal failures [--new] [--json]
anneal describe [<target|pattern>] [--json]
anneal owners <path> [--json]
anneal impact <path> [--json]
anneal tests-for <path> [--line <number>] [--json]
anneal deps <target> [--json]
anneal rdeps <target> [--json]
anneal build <target|pattern> [--json|--explain] [--out FILE]
anneal outputs <target> [--json]
anneal inspect <target> [<output>] [--files|--text] [--json]
anneal diff <target> [--against previous] [--json]
anneal check <target|pattern> [--json]
anneal reproducibility check <target> [--replicates <N>] [--json]
anneal reproducibility diagnose <target> [--replicates <N>] [--max-diff-lines <N>] [--json]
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
anneal cache quarantine [--json]
anneal libraries sync [--locked]
anneal libraries check
anneal libraries update [<library>...]
anneal cache gc [--dry-run] [--min-free <SIZE|PERCENT>] [--max-bytes <SIZE>] [--max-age-days <DAYS>] [--prune-warm] [--warm-max-age-days <DAYS>]
anneal cache serve [--bind <ADDR>] [--dir <DIR>] [--bearer-token <TOKEN>] [--read-only] [--max-bytes <SIZE>]
anneal init [--only DIR] [--dry-run | --interactive] [--json] [--pin-toolchains] [--report PATH]
anneal toolchain doctor [--json]
anneal toolchain status [--json]
anneal toolchain sync [--apply [--provision]] [--json]
anneal toolchain provision [--json]
anneal toolchain add <rust|node|pnpm|go|uv|nickel> <VERSION> [--platforms <OS-ARCH,...>]
anneal toolchain pin <NAME> <URL> [--sha256 <HEX>] [--platform <OS-ARCH>] [--format tar|binary] [--strip-prefix <DIR>] [--tool <NAME=PATH>]...
```

Configuration flags include platform, optimization, LTO, debug-info, sanitizer,
coverage, execution mode (`--exec-mode`, `--incremental <TARGET>`), local parallelism (`--jobs`), shared limits (`--machine-jobs`), minimum enforcement floor, explicit host-toolchain
opt-in (`--host-toolchains`), verbose progress/test output (`-v` / `--verbose`), and HTTP
remote cache options (`--remote-cache`, `--remote-cache-namespace`,
`--remote-cache-read-only`). Run `anneal --help` for the exact grammar.

Use [execution policies](docs/deterministic-execution.md) to control the environment
of sealed tools. The default is `standard`. Try `anneal build //:bundle --execution-policy normalized`
for cooperative timestamp and archive defaults. Repeat with `--recheck-cache` to
challenge a cached product. Conflicting results [quarantine the key](docs/cache-quarantine.md). The experimental
`hermit` policy requires compatible Linux x86-64 hardware and a pinned runtime.

To require repeatable outputs for a particular build, run the check and the
build with the same configuration, execution policy and store.

```sh
anneal reproducibility check //:bundle --replicates 3
anneal build //:bundle --local-assurance validated --remote-assurance validated
anneal explain //:bundle --trust
```

The check records evidence for matching eligible actions. It imports no build
outputs. A later build can reuse a matching result or populate the cache.
`anneal reproducibility diagnose //:bundle` shows small text differences.
`--cache-sample-percent 5` independently challenges about one in twenty
eligible hits. Sampling defaults to zero. `--quarantine-family` extends a
confirmed conflict across changes to input contents. Both assurance floors
default to `declared`. All floors verify stored bytes on use.

Run `anneal cache evidence --json` to see how many distinct input keys,
machines and cold runs have contributed to each [action family's history](docs/cache-assurance.md#tracking-a-rule-across-edits).
The history helps you assess a rule across edits. An unseen action key still
needs its own successful replays for the `validated` grade.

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
