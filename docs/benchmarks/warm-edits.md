# Warm selected-test edits on macOS

A [follow-up study](workspace-cache.md) measures workspace compiler reuse
and corrects the native Cargo probe cache settings used here.

At ten concurrent edits the median Anneal batch fell from **4.75 s to
3.18 s** with the existing settings. The optional registry checkpoint
brought it to **2.56 s** and cut CPU time from 21.83 to 12.09 seconds.
Native Cargo took 1.31 seconds in the paired run. This small warm Rust
fixture still favors Cargo.

## What changed

The [previous study](concurrent-edits.md) found 44 compiler hits per
worker even on a one-file change. Those hits still needed Cargo to
schedule dependencies, start wrappers, check content and populate a fresh
target. Anneal also saved the linked target for a future case switch
by copying every file individually.

* **Current** uses a directory clone on APFS, validates its contents and
  restores directory timestamps. It still starts with fresh Cargo
  fingerprints on edits. All 44 compiler hits per worker remain.
* **Registry** also enables [`reuse_test_dependencies`](../cargo-check.md#reusing-registry-builds-between-edits).
  On the audited fixture it eliminates all 45 compiler cache lookups
  per worker. The workspace compiler and the selected test still run.
  An ordinary workspace build script still gets fresh output and
  fingerprints. The feature is off by default.

## Results

Median of five warm batches. Wall time runs from releasing the workers to
the last completion. CPU is the sum of child user and system time across
the batch. [Per-batch evidence](warm-edits.jsonl) includes the individual
worker results and both conflict rounds. The variant on Cargo rows names
the corresponding Anneal run.

| Configuration | 3 workers wall | 3 CPU | 10 workers wall | 10 CPU |
| --- | ---: | ---: | ---: | ---: |
| Anneal `28d0341` | 2.17 s | 6.01 s | 4.75 s | 21.83 s |
| Anneal current | 2.02 s | 6.21 s | 3.18 s | 19.55 s |
| Anneal registry | 1.65 s | 3.81 s | 2.56 s | 12.09 s |
| Cargo paired with baseline | 0.74 s | 1.77 s | 1.44 s | 6.62 s |
| Cargo paired with registry | 0.97 s | 2.06 s | 1.31 s | 6.13 s |

At three workers the change with existing settings was smaller. Wall time
fell 7% and CPU rose 3%. The registry path reduced wall time by 24% and CPU
by 37% compared with the same baseline.

At ten workers, per-worker phase medians from `anneal test -v --json`
show the trade-off. Each column uses 50 observations. Medians need
not add up to the median total.

| Configuration | Stage | Cargo compile | Checkpoint | Run test | Teardown |
| --- | ---: | ---: | ---: | ---: | ---: |
| Current | 70 ms | 2,267 ms | 460 ms | 169 ms | 73 ms |
| Registry | 76 ms | 1,546 ms | 574 ms | 172 ms | 75 ms |

The registry path spends more time validating, cloning and filtering the
checkpoint. Its shorter Cargo phase more than covers that cost. Further
profiling should split Cargo startup, workspace build scripts and linking
from sandbox launch, and measure the cost of walking the private copy.
Compiler cache hit rate alone misses the work avoided here.

## Method and limits

December 15, 2026 on an Apple M4 Pro with 14 logical CPUs, APFS, Rust
1.95.0 and the Nix toolchain manifest. The harness makes isolated Git
worktrees from the 34-dependency `cargo-external` fixture. It changes
a function and its assertion in each worktree and executes the exact
`changed` case. Each run starts from an offline prime excluded from
the table. Anneal uses a shared store and 13 machine slots. All Anneal
runs declare an empty vendor macro input list. RSS sampling is disabled.

The baseline, registry and current runs were separate sweeps on a busy
host. The one-minute load average ranged from 111 to 163 across the
recorded batches. The paired sweeps alternate Cargo and Anneal within each round.
Ten-worker wall ranges were 3.91–5.07 s for baseline, 2.96–3.36 s for
current and 2.47–3.38 s for registry. Cargo itself sped up at ten workers
and slowed down at three. Treat the exact percentages as observations on this machine.
CPU and verified compiler request counts give additional evidence.
Linux performance and larger workspaces remain unmeasured here.

Across all configurations, two extra rounds switched each worker between
a passing and a failing assertion. All 130 outcomes matched expectations,
including 78 Anneal executions. The harness verified each failure's
unique tokens, rejected sibling tokens and required uncached test execution.
The separate CLI regression also changes a hidden build-script input,
reverts an equal-length edit and writes into a dependency from test code.

## Reproduction

Use a shell with the locked registry crates already in the local Cargo cache.
Build and save both release binaries from `28d0341` under `$BASE` and from
the candidate under `$NEW`. Run the updated harness from the candidate.

```sh
cargo build --locked --offline --release -p anneal-cli -p anneal-rustc-wrapper

for n in 10 3; do
  python3 scripts/bench-edit-agents.py "$BASE/anneal" --agents "$n" \
    --rounds 5 --machine-jobs 13 --declared --require-vendor-hits \
    --offline --verify-conflicts --output "baseline-$n.jsonl"
done
for n in 10 3; do
  python3 scripts/bench-edit-agents.py "$NEW/anneal" --agents "$n" \
    --rounds 5 --machine-jobs 13 --declared --reuse-test-dependencies \
    --offline --verify-conflicts --output "registry-$n.jsonl"
  python3 scripts/bench-edit-agents.py "$NEW/anneal" --agents "$n" \
    --rounds 5 --machine-jobs 13 --declared --require-vendor-hits \
    --tools anneal --offline --verify-conflicts --output "current-$n.jsonl"
done
```

The saved JSONL keeps wall, CPU, load, compiler requests, selected-test
timings and verdict evidence. It omits priming and unrelated counters.
The SHA-256 digests of the frozen binaries were

* Baseline CLI `13967c2f6ed8ac4ad7873e8116bdac24be96a61731b69dbed187a007f7fb2612`
* Candidate CLI `1e0fd27bd483f30378b9ca18dc4c1346ba1606b670a84b9f17eb777d7b15caf0`
* Both wrappers `282354f0705a549f42c1e5292d76202f501a87c4937484e23df305bb01a318bc`
