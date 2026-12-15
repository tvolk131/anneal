# Anneal roadmap

> **Status:** Directional product sequencing, not a release commitment.
> The [README feature matrix](../README.md#current-implementation-status) is the authoritative
> account of what works today.

Anneal's roadmap is organized by confidence boundary rather than version number. A capability
moves forward when its prerequisites and correctness tests exist, not merely when its design is
written down.

## Now — the current product

Anneal currently provides a usable pre-1.0 polyglot build system:

- an explicit target and action graph across Cargo, pnpm, Nickel, and generic rules, composable
  through Starlark `.bzl` macros (`load()`);
- generated file and directory-tree (`out_dirs` / `output_dirs`) routing between native-tool
  boundaries;
- explicit worktree materialization (`anneal materialize`) for generated inputs needed by IDEs
  or unwrapped tools;
- sandboxed actions with Linux `Enforced` (`bwrap`) and macOS `LoudBestEffort` (Seatbelt)
  grades, plus process-group signal cancellation and actionable sandbox-denial hints;
- a crash-safe local store (`anneal-store`) with `anneal cache stats` and pointer-first
  mark-and-sweep `anneal cache gc`;
- a trust-enforced HTTP remote cache (`--remote-cache`, `Promotable`-only upload, SHA-256
  verify-before-admit, `--require-enforced` provenance floor, fail-open);
- immutable Cargo package trees, private warm `target/` directories and phase-separated pnpm `node_modules` state;
- focus-cone execution based on local Git status;
- `anneal run`, `anneal test --base`, `anneal affected --base --explain --format json`, and
  `anneal why [--all]`;
- three-tier toolchains: Nix manifest, workspace `anneal.toml` SHA-256 pinned archives/local
  roots, and explicit local-only `--host-toolchains`, plus native SHA-256/SHA-512 fixed-output
  downloads.

The current product is pre-1.0. Remaining hardening, benchmark, and ecosystem-completeness work
is tracked in [`TODO.md`](../TODO.md). Ordinary builds execute the demanded action subgraph.

## Next — production confidence

The next stage is about making the existing promise boring and dependable, not expanding the
surface area.

### Cache and state correctness

- Complete action identity, including declared output mappings.
- File-digest memoization robust to same-size/same-mtime replacement.
- Explicit generic-action cacheability policy.
- Collision-resistant persistent-state owner identity.
- Broader warm-versus-cold neutrality verification.

### Operational completeness

- Store inspection, retention, and garbage collection.
- Demand-driven action pruning.
- Process-level interruption and concurrency tests.
- Stable, actionable diagnostics.
- Complete subprocess coverage for generated-file materialization.

### Adoption

- A toolchain story that does not require adopters to understand the internal Nix manifest.
- Honest onboarding based on configuration Anneal can produce and execute today.
- Better current-rule reference documentation and examples.

### Performance contract

Anneal should:

- win decisively when an exact cache hit or unchanged generated output avoids native work;
- impose bounded, measured overhead when it must invoke the same native tool;
- preserve correctness when warm state is discarded;
- report performance by realistic scenario instead of requiring every incremental miss to beat
  an unwrapped native invocation.

## Later — scale and richer adoption

These capabilities are plausible extensions, but are not required to validate the current
“wrap, don't replace” thesis.

### Shared cache

The baseline content-addressed HTTP remote cache (`--remote-cache`, `Promotable`-only upload,
SHA-256 verification before local CAS admission, enforcement-floor gating, and fail-open
resilience) is implemented. Additional transports (S3-compatible / GitHub Actions cache) and
portable ecosystem stores remain future extensions.

See [`proposals/remote-cache.md`](proposals/remote-cache.md).

### Input sensing

Input sensing may make declarations and sandbox failures easier to author and diagnose.
Observation proposes dependency declarations; it never silently expands the execution-time
input boundary.

See [`proposals/input-sensing.md`](proposals/input-sensing.md).

### Stronger macOS isolation

A Linux VM could provide Linux-equivalent enforcement on macOS after the local Linux executor,
CAS transport, lifecycle, and performance model justify the operational cost.

See [`proposals/linux-vm.md`](proposals/linux-vm.md).

### Additional graph capabilities

- Staged analysis for generated manifests that shape the target graph.
- Dynamic tree artifacts.
- Portable Cargo and pnpm ecosystem stores.
- Additional first-party rules, including the
  [Simplex proposal](simplex-rules.md).
- A stable third-party rule API after first-party rule contracts stop changing rapidly.

## Deliberately outside the validation gate

Anneal does not need remote execution, a resident daemon, persistent workers, or full
Bazel-compatible rule extensibility to prove that native tools can be wrapped behind a useful
hermetic graph. Those may be revisited if measured workloads require them.
