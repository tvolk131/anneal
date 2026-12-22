# Anneal roadmap

> **Status:** Directional product sequencing, not a release commitment.
> The [README feature matrix](../README.md#current-implementation-status) is the authoritative
> account of what works today.

## Now — the current product

Anneal provides a pre-1.0 polyglot build system with these capabilities.

- Native Cargo, npm, pnpm, Python and Nickel tools run inside a shared target and
  action graph. Starlark macros compose rules, including the
  [Protobuf and gRPC example](protobuf.md).
- Generated files and directories flow between rules. `anneal materialize`
  exports inputs for IDEs and native tools. [Staging](stage.md) makes
  generated manifests and lockfiles available to the next analysis.
- Worktrees share verified Cargo packages, [pinned Git archives](cargo-git.md),
  [pnpm packages](pnpm-sharing.md) and eligible compiler outputs. Each keeps
  its own writable state. [Shared budgets](agents-and-ci.md) and
  [automatic retention](retention.md) are opt-in.
- [Self-hosting](self-hosting.md), [coverage and strict auditing](audit.md) and
  [toolchain provisioning](toolchains.md) support onboarding.
- [First-run setup](onboarding.md), [verification plans](plan.md),
  [affected verification, history and retry](verify.md),
  [opt-in native verification](verify.md#run-declared-native-checks),
  [targeted Cargo tests](cargo-check.md), [sharding](sharding.md), `check`, `doctor`
  and [build explanations](explain.md) support local and CI workflows.
- Linux uses Bubblewrap and macOS uses Seatbelt with different enforcement
  grades. The local store supports crash recovery, inspection and garbage
  collection. HTTP and GitHub Actions caches verify digests before admission.
- [Cold replay](reproducibility.md) compares stock and custom generators.
  Projects can require [evidence for cache reuse](cache-assurance.md) and
  [challenge a sample of hits](cache-challenges.md).
- Toolchains come from the Nix manifest, pinned workspace toolchains, or
  explicit local-only host discovery.

The [backlog](../TODO.md) tracks remaining hardening and ecosystem work.

## Next — production confidence

### Cache and state correctness

- Keep native tools responsible for dependency resolution, compilation and
  freshness. Use [release comparisons](benchmarks/architecture.md) and the
  [Cargo compatibility matrix](cargo-compatibility.md) to decide which
  private state can be reused safely.
- Track the [cost of sandbox staging and cleanup](benchmarks/virtualization.md)
  on macOS and Linux. Distinguish first publication from repeated use and
  count deletion time through process exit.

- Add more language and toolchain combinations to the [rule suite](rule-assurance.md).
  Compare the [restricted Wasm prototype](wasm-research.md) across architectures
  before considering an executor-owned rule.
- Broaden comparisons of cold builds and warm builds after dependency edits.
- Extend the [interrupted producer trials](benchmarks/concurrent-recovery.md)
  to compiler permits and long-running workloads on Linux.
- Verify additional compiler and linker configurations against native builds.

### Operational completeness

- Measure peak memory, disk pressure and scheduling fairness across agents.
- Exercise retention over long-running workloads and many short-lived worktrees.
- Expand structured diagnostics for native tool and sandbox failures.

### Adoption

- A toolchain story that does not require adopters to understand the internal Nix manifest.
- Extend project detection to deeper layouts and more dependency sources.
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
resilience) is implemented. GitHub Actions Cache v2 is available. S3-compatible transports and portable ecosystem stores remain future extensions.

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

- Automatic re-analysis of generated manifests within one command.
- Dynamic tree artifacts.
- Portable Cargo and pnpm ecosystem stores.
- Additional first-party rules, including the
  [Simplex proposal](simplex-rules.md).
- A stable third-party rule API after first-party rule contracts stop changing rapidly.

## Deliberately outside the validation gate

Anneal does not need remote execution, a resident daemon, persistent workers, or full
Bazel-compatible rule extensibility to prove that native tools can be wrapped behind a useful
hermetic graph. Those may be revisited if measured workloads require them.
