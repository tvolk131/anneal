# Concurrent Rust test edits

On a busy 14-core Mac, native Cargo finished the small warm edit workload
faster at all three concurrency levels. At ten worktrees, the median time
to finish a batch was **1.80 s for Cargo and 5.18 s for Anneal** at its
fastest tested setting. Anneal still hit 44 of 45 compiler requests per
worker. The [warm edit follow-up](warm-edits.md) measures the cost of
those hits and compares two ways to reduce repeated work.

The [90 records](concurrent-edits.jsonl) include six initial builds, 60 warm
batches and 24 mixed-verdict batches. The workload used isolated Git worktrees
of `crates/anneal-analysis/tests/fixtures/cargo-external` with 34 external
crates and a private target directory per worktree. Cargo used
`CARGO_INCREMENTAL=1`. Anneal used a shared store. Each tool had a separate
Cargo home seeded offline from the same local cache. These are scripted
processes on a single host.

The release CLI was frozen before the subsequent macOS Cargo debug build
and cancellation fixes. Its SHA-256 was
`36e78af8276aa5e48b86d7fe5e1fe54f61d7aa415e96de24997bc7f8b7bf2f34`
and the wrapper's was
`282354f0705a549f42c1e5292d76202f501a87c4937484e23df305bb01a318bc`.
The host used an Apple M4 Pro, 48 GiB RAM, APFS, Rust 1.95.0 and Python 3.13.13.

## Warm incremental edit results (medians of 5 rounds)

Each timed edit modifies `fn edited()` and `#[test] fn changed()` in `src/lib.rs` with a unique per-round, per-agent token and runs only that exact test (`cargo test --offline --locked --package report --lib -- changed --exact` vs `anneal test //:ws[test:unit:report] --case changed --json --exec-mode incremental --incremental-tests true --reuse-vendor true`). Execution order reverses on odd rounds.

| Workspaces | Tool / slots | First (s) | Median (s) | p95 (s) | Wall (s) [min–max] | Spread (s) | Max/Min | Jain | CPU child (s) [u / s] | Sampled peak RSS est. (MiB) [min–max] |
| ---: | --- | ---: | ---: | ---: | --- | ---: | ---: | ---: | --- | --- |
| 3 | Cargo | 0.85 | 0.86 | 0.91 | 0.92 [0.82–1.02] | 0.03 | 1.03x | 0.9998 | 2.31 [1.19 / 1.09] | 737.2 [721–813] |
| 3 | Anneal / 3 | 2.23 | 2.28 | 2.31 | 2.31 [2.28–2.34] | 0.09 | 1.04x | 0.9997 | 7.06 [2.76 / 4.30] | 666.5 [653–832] |
| 3 | Anneal / 6 | 2.13 | 2.14 | 2.17 | 2.17 [2.08–2.40] | 0.07 | 1.03x | 0.9998 | 7.03 [2.73 / 4.31] | 777.2 [693–914] |
| 3 | Anneal / 13 | 2.12 | 2.28 | 2.29 | 2.29 [2.10–2.34] | 0.08 | 1.04x | 0.9998 | 7.01 [2.73 / 4.30] | 800.9 [670–950] |
| 6 | Cargo | 0.88 | 1.00 | 1.10 | 1.13 [0.97–1.28] | 0.19 | 1.20x | 0.9971 | 3.97 [2.10 / 1.87] | 1,395.8 [1,091–1,534] |
| 6 | Anneal / 3 | 2.12 | 3.19 | 4.38 | 4.40 [4.26–5.62] | 2.28 | 2.14x | 0.9013 | 12.75 [5.00 / 7.76] | 830.3 [811–943] |
| 6 | Anneal / 6 | 2.84 | 2.97 | 3.04 | 3.05 [3.00–3.29] | 0.31 | 1.11x | 0.9985 | 12.76 [4.95 / 7.81] | 1,449.1 [1,376–1,527] |
| 6 | Anneal / 13 | 2.81 | 3.17 | 3.20 | 3.21 [2.99–3.38] | 0.40 | 1.14x | 0.9980 | 12.84 [4.97 / 7.90] | 1,581.0 [1,278–1,708] |
| 10 | Cargo | 1.25 | 1.57 | 1.74 | 1.80 [1.48–2.00] | 0.39 | 1.34x | 0.9941 | 7.11 [3.67 / 3.46] | 2,035.8 [1,972–2,448] |
| 10 | Anneal / 3 | 2.50 | 4.99 | 8.54 | 9.51 [9.28–13.87] | 6.99 | 3.80x | 0.8475 | 24.12 [9.14 / 14.98] | 880.0 [809–914] |
| 10 | Anneal / 6 | 3.56 | 3.82 | 6.43 | 6.51 [5.13–10.08] | 2.95 | 1.84x | 0.9236 | 23.63 [8.81 / 14.82] | 1,540.4 [1,441–1,752] |
| 10 | Anneal / 13 | 4.70 | 5.00 | 5.17 | 5.18 [4.33–6.98] | 0.41 | 1.06x | 0.9997 | 24.10 [8.73 / 15.37] | 2,245.5 [2,207–2,454] |

Jain's index here uses per-worker latency. A value of 1 means equal
durations. This measures the spread within a batch. It cannot establish
the absence of starvation over a longer period.

At ten workers, six slots lowered median worker latency and estimated peak
RSS compared with 13 slots, while increasing batch time to 6.51 s. Three
slots reduced the memory estimate further but extended batch time to 9.51 s.
System CPU accounted for roughly 61–64% of Anneal child CPU on warm edits.
These counters alone cannot attribute that cost to particular operations.

## Cold workspace priming (initial build of isolated workspaces)

Before timing warm edits, Cargo primes all $N$ private `target/` directories concurrently after `cargo fetch --locked --offline`. Anneal primes workspace 0 first to populate the shared store (`seed_batch`), then warms the remaining $N-1$ workspaces concurrently (`warm_remaining_batch`) at `--machine-jobs 13`.

| Workspaces | Tool | Total prime wall (s) | Child CPU (s) | Sampled peak RSS est. (MiB) | Post-prime logical footprint (MiB) | Anneal remaining-workspace rustc hits / misses |
| ---: | --- | ---: | ---: | ---: | ---: | --- |
| 3 | Cargo | 15.07 | 84.00 | 4,734.4 | 594.2 | — |
| 3 | Anneal | 18.02 (10.87 + 7.14) | 52.34 | 1,433.8 | 739.8 | 72 / 18 (80.0%) |
| 6 | Cargo | 40.80 | 162.78 | 8,389.9 | 1,160.0 | — |
| 6 | Anneal | 59.81 (36.70 + 23.11) | 82.22 | 1,877.0 | 1,298.5 | 180 / 45 (80.0%) |
| 10 | Cargo | 50.33 | 265.52 | 14,190.4 | 1,914.5 | — |
| 10 | Anneal | 50.22 (15.11 + 35.12) | 140.30 | 2,884.6 | 2,043.6 | 324 / 81 (80.0%) |

With ten worktrees the seeded Anneal run used 47% less measured child
CPU and 80% less estimated peak RSS. The different startup orders are
important. Limiting the initial phase to one producer can itself reduce
the memory peak. Each initial build has one observation, and a host load
spike coincided with the six-worker seed. See the [polyglot study](polyglot-agents.md)
for simultaneous cold starts with private and shared stores.

## Disk footprint, per-edit growth, and I/O counters

Snapshots below are medians across the 5 warm edit rounds (taken immediately before and after each batch, outside the timed window).

| Workspaces | Tool | Worktree state (MiB) | Shared store (MiB) | Isolated `CARGO_HOME` (MiB) | Total logical footprint (MiB) | Median delta per edit round (MiB) | `ru_inblock / ru_oublock` |
| ---: | --- | ---: | ---: | ---: | ---: | ---: | --- |
| 3 | Cargo | 593 | 0 | 28.4 | 622 | +4.33 | 0 / 0 |
| 3 | Anneal | 509 | 151 | 7.0 | 667 | +0.00 | 0 / 0 |
| 6 | Cargo | 1,187 | 0 | 28.4 | 1,215 | +8.66 | 0 / 0 |
| 6 | Anneal | 1,019 | 151 | 7.0 | 1,177 | +0.01 | 0 / 0 |
| 10 | Cargo | 1,978 | 0 | 28.4 | 2,007 | +14.43 | 0 / 0 |
| 10 | Anneal | 1,698 | 151 | 7.0 | 1,856 | +0.01 | 0 / 0 |

The measured logical footprint grew by about 1.44 MiB per worktree per
Cargo edit and at most 0.01 MiB per Anneal batch. APFS clones can share
extents while reporting separate sizes. Neither directory sums nor the zero
block counters establish physical storage usage or disk queue depth.

## Cache telemetry

| Workspaces | Tool | Batch cache metrics (exact across all 5 rounds per config) |
| ---: | --- | --- |
| 3 | Cargo | `compiled_units = 3` (1 `Compiling report` per workspace; no cross-workspace compiler cache) |
| 3 | Anneal (3 / 6 / 13) | `rustc_hits = 132`, `rustc_misses = 3` (**97.78%** hit rate), `vendor_test_hits = 15` (5/agent), `action_local_hits = 204`, `action_executed = 3`, `copied/reused/shared_bytes = 0` (APFS CoW) |
| 6 | Cargo | `compiled_units = 6` |
| 6 | Anneal (3 / 6 / 13) | `rustc_hits = 264`, `rustc_misses = 6` (**97.78%** hit rate), `vendor_test_hits = 30` (5/agent), `action_local_hits = 408`, `action_executed = 6`, `copied/reused/shared_bytes = 0` (APFS CoW) |
| 10 | Cargo | `compiled_units = 10` |
| 10 | Anneal (3 / 6 / 13) | `rustc_hits = 440`, `rustc_misses = 10` (**97.78%** hit rate), `vendor_test_hits = 50` (5/agent), `action_local_hits = 680`, `action_executed = 10`, `copied/reused/shared_bytes = 0` (APFS CoW) |

## Conflicting concurrent results verification

After five timed rounds, each configuration ran two mixed batches.
Even-indexed worktrees initially passed and odd-indexed ones deliberately
failed. The second batch flipped the roles with fresh edits. The harness
required both unique assertion tokens from each failure and rejected any
sibling's tokens. Every verdict matched the expected result.

| Workspaces | Batches verified | Concurrent agent runs | Passing runs verified | Failing runs verified (exact unique tokens) | Cross-contaminations |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 3 | 8 | 24 | 12 | 12 | 0 |
| 6 | 8 | 48 | 24 | 24 | 0 |
| 10 | 8 | 80 | 40 | 40 | 0 |
| **Total** | **24** | **152** | **76** | **76** | **0** |

## Measurement limits

Other local builds were active throughout. One-minute load averages
ranged from 42 to 120 on 14 logical CPUs. Alternating run order reduces
slow drift but cannot remove background contention. The 50 ms RSS sampler
sums descendant processes and can miss short peaks or count shared pages
more than once. The macOS child CPU figures include the `ps` sampling
process. The fixture exercises one edited leaf in a warm workspace.
It excludes unchanged-test cache hits and larger dependency edits.

## Repeat

Use `nix develop`, with all 34 locked packages and their sparse index
entries available in the local Cargo cache. Keep the binary pair fixed
throughout the runs.

```sh
cargo build --release --offline --locked -p anneal-cli -p anneal-rustc-wrapper
python3 -B -m unittest scripts/test_bench_edit_agents.py
for n in 3 6 10; do
  python3 scripts/bench-edit-agents.py target/release/anneal \
    --agents "$n" --rounds 5 \
    --machine-jobs 3 --machine-jobs 6 --machine-jobs 13 \
    --declared --require-vendor-hits --sample-rss --rss-interval-ms 50 \
    --offline --verify-conflicts --keep-prime-records \
    --output "target/concurrent-edits-$n.jsonl"
done
```
