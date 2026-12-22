# Incremental BUILD evaluation and multi-target analysis

This experiment measures the time to load and plan real and synthetic workspaces.
It pairs two **development-profile** builds on the same machine. Each command
is a new process. A warm run can reuse local files and cached action results.

## What changed

The loader builds the Starlark globals once per process. Within a load, packages
share frozen modules and record their transitive `.bzl` dependencies. The
workspace walk passes the resolved BUILD filename straight to the loader.
Discovery still walks the current directories to catch added and removed
packages, ambiguous BUILD names, nested workspaces and CMake boundaries.

Under the workspace lock, build, test and verification can save evaluated
declarations in `.anneal/local/load-cache/v1.bin`. The cache holds up to 4,096
packages and 16 MiB. A lookup checks the workspace path, package, BUILD filename,
BUILD content digest and every recorded module digest. Rule schemas are
validated against the current registry. Missing, relocated or corrupt cache
state falls back to evaluation. Read-only queries can reuse entries and never
create or repair them. The checksum detects corruption. Treat this local state
as trusted and keep it out of version control.

Pattern builds and tests batch distinct base labels into one dependency-ordered
analysis and one traversal of demanded actions. Verification can share configured
dependencies across selectors during one planning pass. Reusing the same analyzer
after editing a source must observe the edit, so the public default starts fresh
on every call. Only callers that opt into `with_shared_snapshot` and keep inputs
fixed can reuse evaluations across calls. Source paths remain available for
generated-file conflict checks. No configured actions persist across commands.
Rules can inspect directory contents, file absence, toolchains and settings that
a list of positively observed source files would miss.

## Method

Both frozen executables came from `cargo build --offline --locked` with Rust
1.95.0 in the repository Nix shell. The [raw results](history.zip "ZIP member incremental-analysis.jsonl")
include their SHA-256 digests. The baseline predates this round of changes.
The candidate includes the other concurrent CLI changes, so the comparison
cannot isolate the contribution of any one optimization.

The [runner](../../scripts/bench-incremental-analysis.py) creates separate
copies of the polyglot example, 200 independent packages and a chain of 50
packages. It performs one warmup per executable and alternates the order of
nine measured pairs. It compares stdout or JSON with timing fields and run IDs
removed on every measured pair. Five read-only scenarios also check the
candidate's `.anneal` directory for changes. Cold description means no workspace
state exists. It does not imply a cold filesystem cache. Frontend measurements
come from three additional verbose invocations per executable.

Host was `macOS-27.2.1-arm64-arm-64bit-Mach-O` with 14 logical CPUs. One-minute load
averages were 71.42 at the start and 25.82 at the end. Other jobs were active.
Treat these local medians as directional evidence.

## Results

All 15 scenarios matched on output, and the five read-only checks found no
workspace state changes. Durations below are medians in milliseconds. The
last column shows separate frontend measurements where available.

| Workspace | Scenario | Before | After | Change | Frontend before → after |
| --- | --- | ---: | ---: | ---: | ---: |
| `polyglot` | `describe --json (cold, no .anneal)` | 28.4 | 26.4 | -7.3% | — |
| `polyglot` | `build //release:bundle --json (warm)` | 41.2 | 24.6 | -40.3% | 31.3 → 14.4 |
| `polyglot` | `build //... --json (warm)` | 56.3 | 24.6 | -56.4% | 47.7 → 15.3 |
| `polyglot` | `test //... --json (warm)` | 61.6 | 26.3 | -57.3% | 51.2 → 17.1 |
| `polyglot` | `describe --json (warm, read-only)` | 25.1 | 8.7 | -65.3% | — |
| `flat200` | `describe --json (cold, no .anneal)` | 173.1 | 64.8 | -62.5% | — |
| `flat200` | `build //... --json (warm no-op)` | 472.0 | 259.8 | -45.0% | 443.5 → 229.9 |
| `flat200` | `test //... --json (warm no-op)` | 472.9 | 289.4 | -38.8% | 460.0 → 269.1 |
| `flat200` | `describe --json (warm, read-only)` | 177.6 | 28.3 | -84.1% | — |
| `flat200` | `build //... --json (1 leaf src edit)` | 521.7 | 293.1 | -43.8% | 453.9 → 235.9 |
| `flat200` | `build //... --json (1 BUILD edit)` | 481.4 | 283.3 | -41.1% | 447.5 → 243.4 |
| `chain50` | `build //... --json (warm no-op)` | 841.2 | 70.1 | -91.7% | 836.9 → 52.3 |
| `chain50` | `test //... --json (warm no-op)` | 853.5 | 72.0 | -91.6% | 826.8 → 56.0 |
| `chain50` | `build leaf 50-pkg closure --json (warm)` | 103.7 | 56.8 | -45.2% | 77.6 → 34.2 |
| `chain50` | `why leaf -> root (warm, read-only)` | 57.2 | 11.7 | -79.5% | — |

## Reproduce

Save a baseline binary and its matching compiler wrapper before changing the
source. Build the candidate with the same profile. Replace the baseline path
in the example with your saved executable.

```sh
nix develop --command cargo build --offline --locked -p anneal-cli -p anneal-rustc-wrapper
nix develop --command python3 scripts/bench-incremental-analysis.py \
  --before target/current-integration/anneal --after target/debug/anneal \
  --rounds 9 --output target/incremental-analysis.jsonl
```

The [loader regressions](../../crates/anneal-loader/tests/incremental_cache.rs)
cover same-length changes with restored timestamps, transitive macros, package
boundaries, redirected state and corrupt entries. The [CLI tests](../../crates/anneal-cli/tests/incremental_analysis.rs)
exercise actual read-only queries and selective invalidation across commands.
