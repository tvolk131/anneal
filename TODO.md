# Anneal open work

> **Status:** Active engineering backlog. This file contains open work only.
> The [README](README.md) owns current availability, the
> [roadmap](docs/roadmap.md) owns product sequencing, and the archived
> [engineering log](docs/archive/engineering-log.md) preserves completed investigations and
> historical measurements.

## Priority 1 — production operation

- [ ] Repeat the [3–10 worker edit study](docs/benchmarks/concurrent-edits.md)
      on a dedicated host with disk queue telemetry and matched cold-start order.
- [ ] Repeat the [large workspace study](docs/benchmarks/workspace-cache.md)
      on Linux with and without filesystem clones. Measure the cost of restoring
      incremental files that cached workspace libraries never use, and the cost
      of starting one wrapper per fresh Cargo fingerprint.
- [ ] Extend the [multi-worktree recovery tests](docs/benchmarks/concurrent-recovery.md)
      to sustained Cargo builds, compiler slot cancellation and warm tree retention.
- [ ] Investigate cold-start contention at ten workers in the
      [polyglot study](docs/benchmarks/polyglot-agents.md) on an idle, dedicated host.

## Priority 2 — diagnostics and adoption

- [ ] Expand version 1 JSON action codes with actionable undeclared-input messages based on behavior
      the current sandbox can actually report.

## Performance and CI

- [ ] Expand the [agent gates](docs/benchmarks/gates.md) with live, hardware-matched runs covering
      decisive wins when Anneal avoids native work, bounded overhead when it invokes the same
      tool, and correctness-neutral warm reuse.
- [ ] Add a representative benchmark matrix covering no-op, one-file edits, dependency edits,
      generated-output early cutoffs, clean checkout with a warm local CAS, and large warm
      tool-state directories.
- [ ] Investigate remaining heavy-workspace warm overhead without relying on trivial
      workspaces as the sole percentage gate.
- [ ] Benchmark local and remote compiler reuse on large native-library and proc-macro
      workspaces. Measure the cost of passing untracked linker inputs through to rustc;
      never transport `target/` or `node_modules` working snapshots.
- [ ] Add native S3/R2 (SigV4) cache backend alongside the built-in `anneal cache serve` HTTP
      server and GitHub Actions Cache v2 (`--remote-cache gha`) backend.

Current benchmark methodology and indicative measurements live in
[`docs/benchmarks/current.md`](docs/benchmarks/current.md).

## Rule completeness

### `cargo_workspace`

- [ ] Add individual doctest selection and support for non-libtest harnesses.
- [ ] Support multi-package Git sources and alternate registries.
- [ ] Define the relationship between warm Cargo fingerprint reuse,
      `CARGO_INCREMENTAL=0`, and a future portable compiler cache.

### `pnpm_workspace`

- [ ] Separate a cross-machine portable pnpm store from local `node_modules` working state.
- [ ] Model lifecycle and native-build actions explicitly.
- [ ] Add structured JSON test-result parsers (Vitest/Jest/Mocha) and configurable test-result
      policy alongside the built-in TAP v13/v14 and `node --test` parsers.
- [ ] Add generated-package name-resolution routing after its dependency and tree-artifact
      requirements are explicit.

### Python and Protobuf

- [ ] Support Python source distributions and native dependency builds beyond pinned registry wheels.
- [ ] Validate generated Tonic clients and servers over HTTP/2 and TLS.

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
