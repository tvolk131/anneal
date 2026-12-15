# Sharing procedural macro outputs across Cargo worktrees

[bench-macros.py](../../scripts/bench-macros.py) measures how many library
artifacts Anneal shares **after rustc runs**. It counts compiler cache hits
separately. A compiler hit avoids a compilation. A shared artifact still
costs a compilation plus the work of checking and replacing the file.

## Reproduce

Run from the repository root with network access to static.crates.io. The
Nix shell supplies the Rust toolchain manifest, Python and Git with
`worktree add --orphan`. Linux also needs a working Anneal sandbox.

```sh
RUSTC_WRAPPER='' nix develop --command cargo build --locked -j 2 -p anneal-cli -p anneal-rustc-wrapper
nix develop --command python3 scripts/bench-macros.py
```

The second command is the CI check when the matching debug binaries already
exist. It honors `CARGO_TARGET_DIR` for locating the CLI only. Pass
`--anneal target/release/anneal` to select a different build. The matching
wrapper must be beside it. On an APFS runner, the following command requires
sharing explicitly and reverses the measurement order for a second sample.

```sh
nix develop --command python3 scripts/bench-macros.py --require-sharing --on-first
```

To exercise shared scheduling as well, add `--concurrent-jobs 2`. After the
sequential measurements, three independent worktrees start against an empty
shared store. They use a shared action limit of two and a separate compiler
limit of two. The script checks at least 40 compiler hits across the batch,
compares each output with its own reference and repeats all three builds
to verify no-op hits. Each row includes the common `batch_seconds` interval.
Do not sum these overlapping times. The macOS CI job includes the race
when started manually with `workflow_dispatch`. Regular runs check the
sequential worktrees and byte equality.

The script emits one JSON line per build. Redirect inside the Nix shell to
keep the shell greeting out of the data, for example with
`nix develop --command sh -c 'python3 scripts/bench-macros.py > macros.jsonl'`.
`seconds` measures the CLI invocation including startup and verbose logging.
`cargo_timing` carries the CLI's phase timings when Cargo executes. The
benchmark runs the binary and hashes the outputs outside the timed interval.

## Workload and checks

A temporary bare Git repository owns three linked worktrees. Each gets the
[pinned 34-package Cargo fixture](../../crates/anneal-analysis/tests/fixtures/cargo-external)
and a private target directory. A different revision for the build script
and a different TOML entry for each worktree force distinct Cargo actions.
The script runs `anneal --exec-mode incremental -v build //:ws` with the
default conservative macro inputs, `CARGO_INCREMENTAL=0`, local stores and
wrapper diagnostics enabled. Anneal invokes
`cargo build --offline --locked --workspace` after acquiring the packages.

Each mode starts with an empty store and empty targets. The three worktrees
share the store within that mode. Only the first build in each mode pays for
package acquisition. The script discards stores and targets between modes while
keeping the same source paths because macOS debug info embeds those paths.

- **Reference** builds each worktree with compiler caching and sharing
  disabled. Package downloads and extraction may hit on later worktrees.
- **Off** and **on** both enable the compiler cache. Only `on` sets
  `ANNEAL_DEDUP_MACRO_OUTPUTS=1`. The first worktree must populate at least
  20 compiler entries with zero hits. Each subsequent worktree must execute
  just the Cargo action and record at least 20 compiler hits, following the
  [integration test's threshold](../../crates/anneal-analysis/tests/rustc_cache.rs).
- All six cache-enabled Cargo executions must report fresh compilation of
  `serde`, `serde_spanned`, `toml_datetime`, `toml_edit` and `toml` through
  the wrapper's `op=skipped` records. Sharing must stay at zero when disabled.
  With sharing enabled, each warm build must share at least one artifact
  if the compiler cache reports CoW clones or `--require-sharing` is set.
  Filesystems without clone support can run the other checks.
- An immediate repeat of each seed and warm build must cache the Cargo
  action, run zero actions and show no compiler activity or sharing.
- After every build the script runs the binary and checks the exact revision,
  JSON and SHA-256 of the name. It compares the SHA-256 of the executable,
  `libreport.rlib` and both `.rlib` and `.rmeta` for all five consumers
  against the corresponding cold build.

Any failed check exits nonzero. Elapsed time never determines the exit code.

## macOS results, December 14, 2026

**Each additional worktree shared 10 artifacts with deduplication enabled.**
The five vendored consumers still compiled. Their ten library and metadata
files totaled 21,131,441 logical bytes (20.15 MiB) per worktree, reported as
`consumer_bytes`. This measures file lengths. Physical savings also depend
on filesystem allocation and the cost of retaining the store's donor files.

Three batches used the debug CLI and wrapper from `fd47f70`, the Nix
Rust 1.95.0 toolchain, an Apple M4 Pro, macOS 27.2.1 and APFS. The second
batch measured sharing enabled first. The table gives median CLI wall time
with the observed range. Other development work ran on the same machine.

| Scenario | Samples per mode | Sharing off | Sharing on |
|---|---:|---:|---:|
| Seed including downloads | 3 | 7.38 s (7.25–7.39) | 7.06 s (6.96–7.45) |
| Fresh target, warm store | 6 | 4.25 s (3.82–4.43) | 4.61 s (4.12–4.95) |
| Exact no-op | 9 | 38.4 ms (35.7–40.4) | 38.5 ms (33.5–41.8) |

Every seed stored 40 compiler entries and reported zero replacements.
All 12 warm builds had 36 compiler hits, five misses and four stores. Each
reported 68 compiler-cache clones (`clones`) independently of the zero or
ten post-compile replacements (`shared`). All 18 no-ops hit all 69 actions.
Every output matched its cold reference. Warm builds took longer at the
median with sharing enabled, and the ranges overlap. These runs establish
reuse and byte equality without establishing a speed advantage.

## Concurrent builds, December 14, 2026

With `--concurrent-jobs 2`, the three fresh worktrees demanded 207 actions
in total. On both macOS/APFS and Linux ARM64 in Docker, 71 ran. Those
were 34 fetches, 34 extractions and three workspace builds. All 207 actions
hit the cache on the repeat. Each binary and checked library matched the
cold reference for its own worktree.

The macOS race recorded 72 compiler hits. The Linux race recorded 80.
Docker used the copy fallback, so the Linux run does not establish physical
block sharing. The hosts also ran other builds during these tests. Use these
runs to check reuse and correctness. They do not measure an isolated CI
speedup or predict an optimal job count.
