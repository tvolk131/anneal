# Current benchmark findings

> **Status:** Engineering measurements, refreshed December 11, 2026 on macOS arm64 (release build of `anneal-bench`, Nix toolchain manifest, `CARGO_INCREMENTAL=0`).
> Results are indicative rather than release guarantees and should be refreshed when the
> executor, snapshot protocol, or benchmark environment changes materially.

## What the benchmark asks

`anneal-bench` provides two harnesses:

1. **Cargo vs. native `cargo`** (`cargo run -p anneal-bench --release [-- N | heavy | --repo ...]`):
   compares Anneal with the exact Cargo invocation wrapped by `cargo_workspace` (`cargo build --offline --locked --workspace`, `CARGO_INCREMENTAL=0`), isolating Anneal's orchestration, sandbox, cache, and managed-state costs.
2. **Polyglot end-to-end showcase** (`cargo run -p anneal-bench --release -- --polyglot`):
   benchmarks [`examples/polyglot/`](../../examples/polyglot/) (Nickel → Cargo → `rust_ts_types` → multi-package `pnpm_workspace` → `tar_pkg` + daemonless `oci_image`) across cold build, daemonless OCI assembly, exact no-op cache hit, cross-language early cutoff, and clean hermetic rebuild.

## Latest measurements (macOS arm64, release build)

### Synthetic 8-crate Cargo workspace (`./target/release/anneal-bench 8`)

| Scenario | Anneal | Native `cargo` | Result |
|---|---:|---:|---|
| Cold build | 685 ms | 145 ms | +372% vs native (first cold run + snapshot save; steady cold phase total 217 ms, wrapping overhead 23.8 ms / 11%) |
| Single-package change (CAS snapshot restore) | 123.9 ms | 65.5 ms | +89% vs native |
| Single-package change (warm-dir reuse) | 94.6 ms | 65.5 ms | +44% vs native |
| No-op rebuild | 1.3 ms | 25.1 ms | **19.1× faster** |
| Fresh checkout, warm local CAS | 1.3 ms | 145 ms | **110.6× faster** |

### Polyglot showcase (`./target/release/anneal-bench --polyglot`)

| Scenario | Wall-clock | Actions (cached/total) | Notes |
|---|---:|---:|---|
| Cold polyglot build (`//release:bundle`) | 1451.8 ms | 0/6 | Full Nickel → Cargo → TS → pnpm → tar_pkg cold build |
| Daemonless OCI image (`//release:image`, warm deps) | 18.3 ms | — | Pure-Rust in-process CAS → `.oci.tar` assembly |
| Exact no-op rebuild (`//release:bundle`) | 2.9 ms | 6/6 | **~500× faster** than cold |
| Rust comment edit (warm + early cutoff) | 319.2 ms | 5/6 | `pnpm_workspace` skipped completely (**3.4× faster** than clean hermetic) |
| Clean hermetic cold rebuild (`ExecMode::Hermetic`) | 1089.1 ms | 0/6 | Fresh store, no warm reuse |

Earlier heavy-workspace observations (`syn` + `serde`) remain relevant: removing synchronous private-snapshot saves brought the heavier `syn` warm-edit overhead down to ~+27% over native, while large working trees expose filesystem/snapshot costs that trivial workspaces hide.

## Interpretation

The data supports a scenario-based performance promise:

> Anneal should win decisively when it can avoid invoking the native tool, and should impose
> bounded overhead when it must invoke that same tool.

It does not support “every incremental Anneal build must beat native Cargo.” Native Cargo is
already the lower bound for a wrapped cache miss except where Anneal can avoid work outside or
inside that invocation.

Cross-machine reuse of a changed Cargo workspace is also not solved by shipping `target/`.
Snapshots are local working state. Portable changed-workspace acceleration likely requires a
compiler/object cache or another ecosystem-aware content-addressed layer.

## Required reporting

Future benchmark updates should record:

- hardware, operating system, filesystem, and build profile;
- the exact native command and environment;
- whether rustc incremental codegen is enabled;
- cold, no-op, and changed-input distributions rather than one sample;
- analysis, materialization, restore, native run, capture, save, and teardown timings;
- working-state size and file count;
- whether the result came from exact action reuse, native incremental reuse, or full execution.
