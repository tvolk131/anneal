# Large Rust workspace baseline on macOS

This study measures commit `934726a`. The [follow-up](workspace-cache.md)
adds workspace compiler reuse and corrects the native Cargo probe settings.

On a 96-crate workspace, enabling registry reuse eliminated 45 compiler
lookups per edit. The median leaf edit still took 9.75 seconds. Cargo
scheduled every workspace crate because Anneal cleared all workspace
fingerprints, and the baseline wrapper skipped incremental compilations.
Preparing, cloning and saving the private checkpoint took 4.56 seconds.
These costs explain why the optimization that helped the
[small workspace](warm-edits.md) did little for this workload.

## Results

### One worker with 96 local crates and 2,571 Rust files

Median of 3 paired, cyclically rotated rounds (`--agents 1 --crates 96
--modules-per-crate 26 --machine-jobs 8`). Every edit runs the selected unit
test `ws-app::tests::changed` (`--exact`). [Per-batch evidence](history.zip "ZIP member large-edits.jsonl")
records all rounds, per-job timings, disk footprints, and fail/recovery checks.

| Scenario | Mode | Med wall (range) | Med CPU | Work / cache (`hits/misses`) |
| --- | --- | ---: | ---: | --- |
| Leaf (1 dirty crate) | Native Cargo | 1.103 s (0.94–1.18) | 0.80 s | 1 compiled unit |
| Leaf | Anneal standard | 8.060 s (7.88–11.35) | 19.68 s | `44/1` (`5` vendor macro hits) |
| Leaf | Anneal dependencies | 9.746 s (8.79–11.82) | 19.12 s | `0/0` (`state=dependencies`) |
| Fanout (42 dirty crates) | Native Cargo | 4.050 s (2.75–7.56) | 7.66 s | 42 compiled units |
| Fanout | Anneal standard | 11.174 s (8.80–19.57) | 21.10 s | `44/1` (`5` vendor macro hits) |
| Fanout | Anneal dependencies | 15.149 s (12.44–19.89) | 20.56 s | `0/0` (`state=dependencies`) |

Per-job phase medians from `anneal test -v --json` (`actions[].cargo_test`,
3 observations per row). All tests used direct launch. Phase medians
need not sum to the median total.

| Scenario | Mode | State | Stage | Cargo compile | Checkpoint | Run test | Teardown |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: |
| Leaf | Standard | `incremental` | 113 ms | 4,678 ms | 3,062 ms | 231 ms | 309 ms |
| Leaf | Dependencies | `dependencies` | 107 ms | 4,497 ms | 4,563 ms | 212 ms | 388 ms |
| Fanout | Standard | `incremental` | 157 ms | 6,330 ms | 3,853 ms | 234 ms | 407 ms |
| Fanout | Dependencies | `dependencies` | 162 ms | 7,767 ms | 5,572 ms | 234 ms | 493 ms |

### Three workers with 64 local crates and 1,014 Rust files

Median of 2 paired rounds across 3 synchronized Git worktrees (`--agents 3
--crates 64 --modules-per-crate 15 --machine-jobs 8`). The dependency edit
affected 26 crates. Each Anneal phase row has six worker observations.

| Scenario | Mode | Med wall (range) | Med CPU (batch) | Work / cache (`hits/misses`) |
| --- | --- | ---: | ---: | --- |
| Leaf (1 dirty/worker) | Native Cargo | 1.157 s (1.13–1.19) | 2.31 s | 3 compiled units (1/worker) |
| Leaf | Anneal standard | 9.941 s (8.65–11.23) | 35.93 s | `132/3` (`15` vendor macro hits) |
| Leaf | Anneal dependencies | 10.956 s (10.07–11.85) | 34.23 s | `0/0` (`state=dependencies`) |
| Fanout (26 dirty/worker) | Native Cargo | 2.634 s (2.62–2.65) | 11.67 s | 78 compiled units (26/worker) |
| Fanout | Anneal standard | 9.730 s (9.09–10.37) | 36.70 s | `132/3` (`15` vendor macro hits) |
| Fanout | Anneal dependencies | 9.582 s (8.41–10.76) | 34.63 s | `0/0` (`state=dependencies`) |

Per-worker phase medians (`6` worker observations per row, all `direct: true`).

| Scenario | Mode | State | Stage | Cargo compile | Checkpoint | Run test | Teardown |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: |
| Leaf | Standard | `incremental` | 84 ms | 6,488 ms | 2,204 ms | 199 ms | 447 ms |
| Leaf | Dependencies | `dependencies` | 82 ms | 6,766 ms | 3,150 ms | 198 ms | 312 ms |
| Fanout | Standard | `incremental` | 91 ms | 6,676 ms | 2,376 ms | 188 ms | 254 ms |
| Fanout | Dependencies | `dependencies` | 88 ms | 5,778 ms | 2,971 ms | 187 ms | 407 ms |

At 3 workers, eliminating 135 registry lookups (`dependencies` vs `standard`)
saved **1.70 s** CPU on leaf and **2.07 s** CPU on fanout, and roughly broke
even on fanout wall time (`9.58 s` vs `9.73 s`), while `checkpoint_ms` still
rose by **+595–946 ms** per worker.

## How the fixture works

The generator creates a local build script reading `revision.txt`, a
procedural macro, three layers of dependent libraries, a codec and a test
application. The applications use real registry packages including
`serde_derive`, `regex`, `sha2` and `toml`. The offline lock must match all
34 registry names, versions and checksums in the
[small fixture](../../crates/anneal-analysis/tests/fixtures/cargo-external/Cargo.lock).
The harness scans the pinned registry macro and eight registry build
scripts for common file reads. No matching tokens were found. This
heuristic cannot establish that arbitrary packages have no hidden reads.
The empty declaration applies only to this fixture.

A leaf edit changes a single application source. A dependency edit changes
a public constant in `ws-fanout` and the expected test result. Dependent
crates propagate the constant through their public interfaces. Native
Cargo compiled exactly 42 units in the larger workspace and 26 per
checkout in the three-worker run.

Each mode ran a leaf failure, a dependency failure and a recovery. The
three-worker run mixed passing and failing assertions and checked for
other workers' tokens. All 36 outcomes matched, including 15 expected
failures. All 24 Anneal verification jobs executed without a cached verdict.

## Conditions and limits

Measured December 15, 2026 on a 14-core Apple M4 Pro, APFS, Rust 1.95.0,
Nix macOS SDK and the pinned toolchain manifest. The CLI and wrapper
hashes appear in the [raw results](history.zip "ZIP member large-edits.jsonl"). The host had
other active builds. One-minute load averages ranged from 72 to 110 for
one worker and 62 to 94 for three. The small samples and changing load
limit timing comparisons. The baseline set both Cargo wrapper variables
to empty strings, causing Cargo to repeat its compiler probes. The updated
harness leaves them unset.

Each mode has private Git worktrees, a Cargo home and its own target
directories or Anneal store. The peak logical scratch sizes were 2.73 GiB
and 4.41 GiB. APFS clones can share physical blocks. These generated
libraries exercise dependency scheduling and incremental compilation.
Heavily generic Rust and native linkage may have different costs.

## Reproduction

In the Nix development shell, set `$BASE` to a directory containing the
release CLI and sibling wrapper from `934726a`. Seed the local Cargo
cache with the pinned crates before running offline.

```sh
python3 -m unittest scripts/test_bench_large_edits.py
python3 scripts/bench-large-edits.py "$BASE/anneal" \
  --label baseline-934726a --output large-edits.jsonl
python3 scripts/bench-large-edits.py "$BASE/anneal" \
  --crates 64 --modules-per-crate 15 --agents 3 --rounds 2 --machine-jobs 8 \
  --label baseline-934726a --append --output large-edits.jsonl
```
