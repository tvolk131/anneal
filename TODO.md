# Anneal open work

> **Status:** Active engineering backlog. This file contains open work only.
> The [README](README.md) owns current availability, the
> [roadmap](docs/roadmap.md) owns product sequencing, and the archived
> [engineering log](docs/archive/engineering-log.md) preserves completed investigations and
> historical measurements.

## Priority 0 — correctness and trust

- [ ] Expand cold-versus-warm correctness-neutrality verification to large external npm and
      multi-crate crates.io dependency graphs (single-workspace Cargo edits, reverts, feature
      toggles, interrupted/corrupt warm manifests, and pnpm edit/revert neutrality are verified in
      `crates/anneal-analysis/tests/snapshot_neutrality.rs`).

## Priority 1 — production operation

- [ ] Add an explicit staged re-analysis workflow for generated manifests needed by native
      tools outside Anneal.

## Priority 2 — diagnostics and adoption

- [ ] Add stable diagnostic codes and actionable undeclared-input messages based on behavior
      the current sandbox can actually report.

## Performance and CI

- [ ] Replace "incremental must beat native" with measured gates matching the architecture:
      decisive wins when Anneal avoids native work, bounded overhead when it invokes the same
      tool, and correctness-neutral warm reuse.
- [ ] Add a representative benchmark matrix covering no-op, one-file edits, dependency edits,
      generated-output early cutoffs, clean checkout with a warm local CAS, and large warm
      tool-state directories.
- [ ] Investigate remaining heavy-workspace warm overhead without relying on trivial
      workspaces as the sole percentage gate.
- [ ] Harden and benchmark the `anneal-rustc-wrapper` per-crate CAS/remote compiler cache across
      heavy real-world Cargo graphs (`build.rs` `-L native` crates, proc-macro heavy workspaces)
      and design a portable ecosystem store for pnpm; never transport `target/` or `node_modules`
      working snapshots.
- [ ] Add native S3/R2 (SigV4) cache backend alongside the built-in `anneal cache serve` HTTP
      server and GitHub Actions Cache v2 (`--remote-cache gha`) backend.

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
- [ ] Add structured JSON test-result parsers (Vitest/Jest/Mocha) and configurable test-result
      policy alongside the built-in TAP v13/v14 and `node --test` parsers.
- [ ] Add generated-package name-resolution routing after its dependency and tree-artifact
      requirements are explicit.
- [ ] Expand snapshot-restore neutrality verification to large external npm dependency graphs.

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
