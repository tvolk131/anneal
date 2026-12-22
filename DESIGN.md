# Anneal architecture

> **Status:** Current architecture overview. Native tool boundaries updated December 17, 2026.
> The [README](README.md) owns feature availability. The contract documents under
> [`docs/`](docs/README.md) own user- and rule-author-facing guarantees. Proposals describe
> possible future work and are not part of this architecture.

Anneal is a pre-1.0 build system for polyglot repositories. It coordinates native tools
through an explicit target and action graph instead of replacing their package managers,
compilers, or lockfiles.

The current system has four defining properties:

1. Native tools remain responsible for ecosystem semantics.
2. Producers declare outputs. Consumers declare dependencies. Anneal derives reverse
   dependencies from those declarations.
3. Actions execute behind declared, platform-graded sandbox boundaries.
4. Reuse is an optimization over the same action contract, never a different correctness
   path.

## 1. Product boundary

Anneal wraps Cargo, npm, pnpm, Python tools, Nickel, and generic commands. A rule translates a coarse native
package or operation into targets, providers, artifacts, actions, and persistent-state
declarations. The native tool still interprets its manifest and performs its build.

This boundary deliberately favors low-conversion adoption over Bazel-style decomposition.
Anneal may initially model an entire Cargo or pnpm workspace as a coarse unit. Coarseness can
cause extra work, but the declared sandbox boundary is intended to prevent it from causing
stale reuse.

Anneal decides which declared actions are required, supplies their inputs and
checks whether a completed result can be reused. Native tools decide how to
execute a cache miss. For example, Cargo resolves features and schedules rustc.
The member graph used by `verify --quick` only suggests early feedback. An
ordinary verification keeps the workspace suite because a manifest can miss
dependencies such as an `include_str!` that crosses package boundaries.

HTTP and GitHub Actions caches can supply eligible results. Execution remains
local. See [toolchain provisioning](docs/toolchains.md) and the
[roadmap](docs/roadmap.md) for supported configurations and future work.

## 2. Loading, analysis, and execution

Anneal evaluates a restricted Starlark BUILD surface in three conceptual stages:

1. **Loading** discovers packages and rule declarations.
2. **Analysis** resolves configured targets, providers, artifacts, actions, and state.
3. **Execution** schedules the resulting action graph, materializes inputs, runs commands,
   captures outputs, and records reusable results.

The phases are structurally separate today. Analysis-time `QuerySpec` infrastructure runs
sealed, cached native-tool queries (`cargo_workspace` queries `cargo metadata --no-deps`
when an executor is wired, with a query-free manifest fallback). Generated content can be
consumed by execution actions. [Staging](docs/stage.md) makes generated manifests
available to a subsequent analysis.

Ordinary `build` and `test` execute only the demanded action subgraph (backward reachability
from the target's exposed providers, plus `results.txt` test terminals for `test`).
`materialize` is narrower: it selects the producer subgraph for the routed files needed by
the requested consumer.

## 3. Targets, actions, and artifacts

Targets are user-facing graph nodes identified by labels. Rules analyze targets into typed
providers and actions. Providers carry artifacts and metadata across dependency edges.

**The consumer owns the dependency.** A producer describes the artifacts it offers.
Each consumer selects its inputs and decides where to place them. Adding a second
consumer must require no change to the producer. Anneal uses the same edges to trace
impact in the opposite direction. Rule authors maintain no list of downstream users.

A compatibility test, for example, depends on both a released schema and the current
schema. Its verdict is useful on its own. Neither schema needs to name the test.
Verification policy can require the test to run, while its input declarations
determine which artifacts it receives. See the [rule contract](docs/rules.md#3-artifacts-providers-and-input-roles).

Artifacts have symbolic identity before execution and content identity after capture. A
generated artifact can therefore move from one native-tool boundary into another without
being checked into source control or discovered through an ambient worktree path.

The current routing model supports both regular files and directory tree artifacts
(`ArtifactKind::File` / `ArtifactKind::Tree`, captured as mtime-free canonical manifests
in the CAS) whose paths are declared during analysis. Output sets whose top-level paths are
discovered only after a tool runs remain future work.

## 4. Generated-file routing and materialization

Actions consume generated artifacts through declared sandbox paths. This is the normal
in-graph path: the producer runs, Anneal captures its output, and downstream actions receive
the content through an explicit edge.

`anneal materialize` is the bridge for IDEs and unwrapped tools that require generated files
in the source tree. It mirrors the generated inputs routed to a consuming target, tracks
ownership and digests, avoids needless mtime changes, and refuses destructive replacement by
default. Materialization is explicit and does not automatically trigger a second analysis
pass.

## 5. Execution and sandboxing

Actions select one of three execution modes:

- `Sealed` runs behind the strongest boundary the host platform provides.
- `Permeable` uses a scrubbed environment without OS-level isolation and is non-cacheable.
- `Native` runs directly on the host and is non-cacheable.

On Linux, sealed execution uses Bubblewrap namespaces and receives the enforcement grade
`Enforced`. On macOS, sealed execution uses a deny-by-default Seatbelt policy and is graded
`LoudBestEffort`; it is not represented as Linux-equivalent isolation.

The normative boundary is documented in
[`docs/sandbox-contract.md`](docs/sandbox-contract.md). Implementation mechanics, including
warm directories and snapshot handling, live in
[`docs/sandboxing.md`](docs/sandboxing.md).

## 6. Local reuse, trust, and provenance

The local `.anneal` store is owned by the `anneal-store` crate: a transportable,
content-addressed half (`store/`) and a machine-bound half (`local/`), with a single
capability-guarded workspace lock, lock-free readers over immutable files, crash-safe
pointer-first mark-and-sweep garbage collection (`anneal cache stats` / `anneal cache gc`),
and a crash-safety model pinned by crash-injection tests (see the
[anneal-store proposal](docs/proposals/anneal-store.md)). Cache entries record provenance
and a computed trust tier. `--require-enforced` imposes a minimum enforcement floor locally
and on downloaded remote entries. When an HTTP remote cache is configured (`--remote-cache` /
`ANNEAL_REMOTE_CACHE`), only `Promotable` entries are uploaded (blobs first, entry last),
every downloaded blob is SHA-256 verified before local CAS admission, and transport or
verification failures fall back to local execution. Local hits also verify
SHA-256, including manifests and their child blobs. Missing or damaged objects
can be refetched or recomputed and replaced atomically. A conflicting result
for the same action key is quarantined. [Cache assurance](docs/cache-assurance.md)
describes exact replay evidence, optional HMAC authentication for remote mappings
and the separate opt-in for importing a trusted producer's validation.

An action-cache hit must be observationally interchangeable with executing the same action.
Persistent native-tool state follows the same correctness-neutral invariant: warm and cold
execution may differ in cost, not in declared outputs or success.

The identity-layer hardening tracked at the top of [`TODO.md`](TODO.md) has landed: complete
action identity (including the declared output map), ctime/inode-hardened digest memoization,
the explicit generic-action cacheability opt-in, and owner identity in persistent-state keys.
The [differential suite](docs/differential-integrity.md) compares warm, shared and
remote reuse with independent cold builds.

## 7. Persistent native-tool state

Rules can declare typed persistent state for tools such as Cargo's `target/` and pnpm's
`node_modules`. State is either phase-separated or interleaved; analysis rejects reading
interleaved state as an ordinary dependency.

Snapshot owners use reusable warm directories by default. Anneal synchronizes changed
declared inputs into the directory, preserves tool state in place, and uses a commit record to
recover safely after interruption. Private working snapshots are local accelerators and are
not cross-machine artifacts.

Worktrees can share content-addressed artifacts and eligible immutable installs.
Each command gets its own writable state. A developer running Cargo or pnpm
directly keeps their usual build directories. [Materialization](docs/materialize.md)
exports the generated inputs that those tools need.

Selected Cargo tests can save a private compile checkpoint before running test
code. This optimization depends on Cargo's internal layout. Both the compiler
cache and the checkpoint reader use one rustc dependency parser. An unknown
record disqualifies that observation. The compiler cache rehashes recorded
files and environment variables on lookup. Checkpoint reuse additionally
checks input changes and procedural macro eligibility. Cargo's structured
artifact messages identify the executables for split unit tests, and the
executor restricts collection to declared destinations in the sandbox.

## 8. Configuration and the focus cone

A configured target combines a target with the current configuration axes. Actions include
only the axes they consume in their identity.

For local `build` and `test`, Anneal derives a dirty focus cone from `git status`. Dirty
targets and their reverse dependents run in `Incremental` mode; the remainder run in
`Hermetic` mode. The analyzer enforces the monotonicity rule that an incremental target may
not depend on a hermetic target.

This is experimental. There is no hysteresis or pinning, and committing a tree can move a
target between action contracts and cause a rebuild.

## 9. Current first-party rule boundary

- `cargo_workspace` wraps a Cargo workspace as a coarse unit, uses pinned Nix, `anneal.toml`,
  or explicit host toolchains, manages warm `target/` state, and splits library unit-test,
  binary unit-test, and per-integration-binary compilation from execution.
- `pnpm_workspace` fetches SHA-512 SRI-pinned npm tarballs, performs frozen offline
  installation into managed state, and runs declared scripts (with optional `output_dirs` and
  `deterministic = True`).
- `nickel_eval` evaluates a Nickel source (with optional multi-file `srcs` imports) and
  exposes a selected serialized output.
- `filegroup`, `alias`, and `genrule` (supporting `out_dirs`, `toolchains`, and
  `deterministic = True`, composable via Starlark `load("//pkg:file.bzl", ...)` macros)
  provide generic graph and routing primitives.

The [README status matrix](README.md#current-implementation-status) is the authoritative list
of limitations for each rule.

## 10. Design records and future work

Accepted decisions live in [`docs/decisions/`](docs/decisions/). Future mechanisms live in
[`docs/proposals/`](docs/proposals/README.md). Historical design conversations, milestone
plans, measurements, and reconciliation notes live in [`docs/archive/`](docs/archive/README.md)
and are not current product or implementation references.
