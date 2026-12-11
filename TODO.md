# Anneal open work

> **Status:** Active engineering backlog. This file contains open work only.
> The [README](README.md) owns current availability, the
> [roadmap](docs/roadmap.md) owns product sequencing, and the archived
> [engineering log](docs/archive/engineering-log.md) preserves completed investigations and
> historical measurements.

## Priority 0 — correctness and trust

- [ ] Expand cold-versus-warm correctness-neutrality verification across representative
      Cargo and pnpm pipelines, including content reverts and interrupted warm-state commits.

## Priority 1 — production operation

- [ ] Add an explicit staged re-analysis workflow for generated manifests needed by native
      tools outside Anneal.

## Priority 2 — diagnostics and adoption

- [ ] Add stable diagnostic codes and actionable undeclared-input messages based on behavior
      the current sandbox can actually report.
- [ ] Add an onboarding workflow (`anneal init` / toolchain hash-pinning helper) that emits
      working configuration without overwriting existing repository files.
- [ ] Add build-level cache hit/miss/transfer telemetry and summary diagnostics.

## Performance and CI

- [ ] Replace "incremental must beat native" with measured gates matching the architecture:
      decisive wins when Anneal avoids native work, bounded overhead when it invokes the same
      tool, and correctness-neutral warm reuse.
- [ ] Add a representative benchmark matrix covering no-op, one-file edits, dependency edits,
      generated-output early cutoffs, clean checkout with a warm local CAS, and large warm
      tool-state directories.
- [ ] Investigate remaining heavy-workspace warm overhead without relying on trivial
      workspaces as the sole percentage gate.
- [ ] Design portable ecosystem stores for cross-machine Cargo and pnpm reuse; do not transport
      `target/` or `node_modules` working snapshots.
- [ ] Add a turnkey remote-cache server or S3/R2/GitHub Actions cache backend on top of the
      existing HTTP remote cache contract.

Current benchmark methodology and indicative measurements live in
[`docs/benchmarks/current.md`](docs/benchmarks/current.md).

## Rule completeness

### `cargo_workspace`

- [ ] Support separately addressable tests and richer structured test results.
- [ ] Support generated lockfiles through an explicit staged workflow.
- [ ] Support pinned non-crates.io dependency acquisition.
- [ ] Define the relationship between warm Cargo fingerprint reuse,
      `CARGO_INCREMENTAL=0`, and a future portable compiler cache.

### `pnpm_workspace`

- [ ] Separate a cross-machine portable pnpm store from local `node_modules` working state.
- [ ] Model lifecycle and native-build actions explicitly.
- [ ] Add structured JavaScript test results and test-result policy.
- [ ] Add generated-package name-resolution routing after its dependency and tree-artifact
      requirements are explicit.
- [ ] Add a meaningful snapshot-restore neutrality test using nontrivial dependencies.

### Generic rules

- [ ] Define a safe cacheability path for arbitrary commands beyond explicit `deterministic = True`.
- [ ] Add dynamic output sets (paths discovered only after execution).

## Analysis and scale

- [ ] Allow queries to consume phase-separated state without admitting arbitrary generated
      action artifacts into analysis.
- [ ] Add incremental analysis persistence only after measuring whole-process analysis as a
      real bottleneck.
- [ ] Add package-owner validation for sweeping workspace rules.
- [ ] Validate Starlark loading and analysis performance at monorepo scale.

## Proposals, not current commitments

The following have design value but are not required to establish Anneal's current thesis:

- [Input sensing](docs/proposals/input-sensing.md)
- [Linux VM execution](docs/proposals/linux-vm.md)
- [Simplex rules](docs/simplex-rules.md)
- Staged graph analysis
- Remote execution
- Persistent workers
- General third-party rule API stability

Promote an item out of this section only when its prerequisite, product use case, and
correctness gate are explicit.
