# Current benchmark findings

See the [five-tool comparison](comparison.md) for generated clients and Rust dependency changes, and [incremental loading](incremental-analysis.md) for a matched-profile comparison of two Anneal builds.

The [upstream acceptance corpus](corpus.md) checks ten pinned projects across
source edits, dependency changes and repairs. The [scenario guide](../scenarios.md)
shows how to replay a single regression. These projects use reviewed setup
patches. See [onboarding](../onboarding.md) for what Anneal can infer automatically.

The December 15 studies cover [independent Rust and Python adoptions](fresh-adoption.md), [native verification on FastAPI and ipywidgets](native-checks.md),
[Cargo and Anneal test edits](concurrent-edits.md),
[warm selected-test optimizations](warm-edits.md),
[workspace compiler reuse](workspace-cache.md),
[Cargo fingerprint reuse and checkpoint timings](warm-next.md),
[large Rust workspaces](large-edits.md),
[concurrent polyglot releases](polyglot-agents.md) and
[cancellation, retention and recovery](concurrent-recovery.md).

See [private Cargo test copies](test-seed.md) for post-build test latency
and the [loopback CI demo](ci.md) for remote reuse and affected selections.
For ten simultaneous Rust worktrees on Linux, see the
[HDD and NVMe benchmark](agents.md) and the [ext4 and ZFS cache comparison](hdd-cache.md).
For compiler reuse across worktrees and the concurrent build check, see
[procedural macro benchmarks](macros.md). For the December 14 Linux ARM64 runs, see [Linux CLI benchmarks](linux.md).
They cover `fd`, concurrent checkouts, dependency updates, disk usage and
the polyglot release pipeline. The measurements below use macOS and different
workloads. The APFS storage results depend on copy-on-write support.

## Verification latency on December 15

On an Apple M4 Pro with APFS, a release build verified Anneal’s own graph
with 677 local action hits in 397 ms. This was one wall-clock observation.
The [self-hosted graph](../self-hosting.md) reported 363 Rust cases and 77
Python cases. The affected run selected the same actions and explained the
requesting steps for all 677. The unfiltered host and container suites also
exercise infrastructure that cannot run inside a sealed action.

For a smaller sample, start with a separate Git checkout of
[the polyglot example](../../examples/polyglot), a Nix toolchain manifest
and `ANNEAL_STORE_DIR=local`. Run each command in order in a new process
for 12 rounds, discarding the first round. Median wall times across the
remaining 11 rounds included process startup and JSON capture.

| Command | Median | Observed range |
| --- | ---: | ---: |
| `anneal audit --json` | 102.8 ms | 91.9–125.5 ms |
| `anneal coverage --json` | 45.1 ms | 38.9–66.8 ms |
| `anneal plan --json` | 66.2 ms | 51.4–83.9 ms |
| `anneal verify --full --json` | 112.6 ms | 98.1–125.6 ms |

The first verification executed 17 actions in 2.17 s. The first and last
measured repeats each reused all 17 locally. The median exceeded the 100 ms
goal. Other builds were active on this machine. These measurements include
Git and filesystem access and do not isolate how much a persistent analysis
cache could save.

## Earlier build benchmarks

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

### Multi-repo heavy Rust benchmark (`shared store` + `anneal-rustc-wrapper` + APFS CoW)

Measured on Apple M4 Pro (macOS 27.2.1, APFS), Cargo/rustc 1.95.0 (`CARGO_INCREMENTAL=0`, release builds of `anneal` and `anneal-rustc-wrapper`). Three independent repositories (`repo_a`, `repo_b`, `repo_c`), each vendoring 51 real crates.io packages (`tokio`, `clap`, `serde`, `serde_json`, `toml`, `sha2`, `syn` v2 + v3, `serde_derive`, `clap_derive`, `tokio-macros`, `libc`, `mio`, `winnow`, etc.) plus a distinct leaf binary. Physical APFS disk usage is measured via Darwin `getattrlist(FSOPT_ATTR_CMN_EXTENDED)` (`ATTR_CMNEXT_PRIVATESIZE` + unique `(st_dev, ATTR_CMNEXT_CLONEID)` shared extents) because `du` double-counts APFS clones.

| Metric | Native `cargo` | Anneal (shared store + CoW) | Result |
|---|---:|---:|---|
| 1st repo cold (`repo_a`) | 4.31 s | 6.08 s | Populates shared CAS (`put_file_cow`) + warm dir |
| 2nd repo cold (`repo_b`) | 4.33 s | **1.79 s** | **2.4× faster** (57/57 dep crate hits, 102 CoW clones) |
| 3rd repo cold (`repo_c`) | 4.32 s | **1.79 s** | **2.4× faster** (57/57 dep crate hits, 102 CoW clones) |
| **Total 3-repo cold wall-clock** | 12.96 s | **9.66 s** | **1.34× faster** (scales toward 2.4× with more repos/worktrees) |
| 1-line leaf edit (`repo_a`, warm) | 0.28 s | 0.40 s | +120 ms warm-reuse wrapper overhead |
| **Physical APFS disk (all 3 warm)** | 559.9 MiB | **258.2 MiB** *(877.8 MiB logical)* | **53.9% saved (2.17× smaller)** — 11,801 CoW-shared files |
| **Physical APFS disk (after `--warm-max-age-days 0`)** | 559.9 MiB | **170.2 MiB** | **69.6% saved (3.29× smaller)** — shared CAS kept |
| Recovery after warm prune + 1-line edit (`repo_a`) | 4.31 s *(cold)* | **1.96 s** | **2.2× faster** (57/57 dep crate hits, 102 CoW clones) |

Earlier heavy-workspace observations (`syn` + `serde`) remain relevant: removing synchronous private-snapshot saves brought the heavier `syn` warm-edit overhead down to ~+27% over native, while large working trees expose filesystem/snapshot costs that trivial workspaces hide.

## Interpretation

The data supports a scenario-based performance promise:

> Anneal should win decisively when it can avoid invoking the native tool, and should impose
> bounded overhead when it must invoke that same tool.

It does not support “every incremental Anneal build must beat native Cargo.” Native Cargo is
already the lower bound for a wrapped cache miss except where Anneal can avoid work outside or
inside that invocation.

With `anneal-rustc-wrapper` and a shared store, separate workspaces can reuse
compiled dependencies while keeping mutable `target/` directories private.
Measure both the workspaces and the store before drawing conclusions about disk
usage. The Linux measurements include a [before-and-after comparison](linux.md#per-package-extraction)
of private vendor copies and shared read-only packages. A separate
[concurrent build experiment](linux.md#concurrent-compiler-misses) starts
three checkouts with an empty compiler cache. The
[empty store experiment](linux.md#concurrent-builds-with-an-empty-store)
also starts without any package downloads or extracted files.

## Required reporting

Future benchmark updates should record:

- hardware, operating system, filesystem, and build profile;
- the exact native command and environment;
- whether rustc incremental codegen is enabled;
- cold, no-op, and changed-input distributions rather than one sample;
- analysis, materialization, restore, native run, capture, save, and teardown timings;
- working-state size and file count;
- whether the result came from exact action reuse, native incremental reuse, or full execution.
