# Concurrent cancellation and recovery

Across nine macOS rounds with 3, 6 and 10 concurrent checkouts, **exactly one
surviving peer took over each interrupted shared action**. No job slots
leaked. Each cancelled worker later retrieved both results from the cache.
All six graceful interruptions cleaned up their transient sandbox on exit.
The three forced kills relied on recovery at the next workspace lock.

| Checkouts | Action slots | Peak active | Median round | Cold executions / coalesced hits | Queued drain time |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 3 | 2 | 2 | 13.176 s | 4 / 2 | 0.310–0.324 s |
| 6 | 2 | 2 | 14.617 s | 8 / 4 | 0.619–0.642 s |
| 10 | 3 | 3 | 16.201 s | 14 / 6 | 0.827–0.909 s |

Read the [nine round records](concurrent-recovery.jsonl). Round durations
include deliberate delays and synchronization. Queued drain time measures
how long the queued peers took to finish after the blockers were cancelled.

The three macOS sizes ran concurrently with independent stores. A
[Linux arm64 Docker run](history.zip "ZIP member concurrent-recovery-linux.jsonl") repeated all
three signals at three workers and two slots with the same outcomes.
The harness recorded sandbox descendants **before** sending each signal
(two per producer on macOS and four on Linux). It checked those PIDs
after SIGINT and SIGTERM to detect survivors even after reparenting.

## Checks

* Each independent store started with simultaneous equal and conflicting
  inputs. The harness checked every executable's output, then swapped
  some inputs and introduced fresh mutations of the same byte length.
  Swaps gave two hits, fresh inputs executed twice. Every cold wave did
  exactly two actions per distinct input.
* Before interrupting a producer, the harness checked a readiness marker,
  the locked claim and each waiter's open descriptor for that claim via
  `lsof`. No waiting peer had started a sandbox. Rounds used SIGTERM,
  SIGINT and SIGKILL in turn. A separate waiter cancellation left the
  producer running.
* While all action slots were occupied, a cache hit bypassed the queue and
  misses waited. Interrupting the blockers released the slots. Sampling
  active markers and locked slots every 15 ms can miss shorter spikes.
  The trials check bounded progress under this workload. They establish
  no FIFO guarantee.
* Automatic GC skipped a busy store, then evicted backdated entries when
  idle, preserved recent entries and respected the rate limit. Dry runs
  agreed with cache statistics. Manual GC waited for an active build,
  swept unused claims and cleared the store. Every checkout rebuilt.

## Regression found

The first runs left a transient sandbox after SIGTERM and SIGINT. An
early error return in `run_core` bypassed cleanup. The executor now uses
a drop guard to return borrowed test inputs and clean up transient
sandboxes on those exits. The harness checks cleanup before the next build
can sweep abandoned directories. SIGKILL prevents the parent from running
cleanup or signalling the isolated child. The child in this test finishes
its short sleep and the next build reclaims the directory.

## Repeat

From a Nix development shell, use the same CLI and wrapper throughout.

```sh
cargo build --locked --offline -p anneal-cli -p anneal-rustc-wrapper
python3 -m unittest scripts/test_stress_worktrees.py
python3 scripts/stress-worktrees.py target/debug/anneal --worktrees 3 --machine-jobs 2
python3 scripts/stress-worktrees.py target/debug/anneal --worktrees 6 --machine-jobs 2
python3 scripts/stress-worktrees.py target/debug/anneal --worktrees 10 --machine-jobs 3
```

The [script](../../scripts/stress-worktrees.py) defaults to three rounds.
`--jsonl PATH` appends records. Each run isolates the store and user config.
The measured debug CLI on macOS arm64 included the cleanup fix on top of
`fbbc28d`. Its SHA-256 was
`d1daeaece863df1154fe1d009c408d6e3fc111116e386ab18dec61cd01ab4f80`,
with wrapper `febe8e7bff4eaa93c486419db57bdb5cda0dcdb8f6188f526f9643ebb8d98f6d`.
This uses deterministic genrules on APFS. Compiler permits, Cargo warm
trees and OS resource quotas are outside this test.

To repeat the Linux control from the repository root, run

```sh
ANNEAL_LINUX_NIX=1 ANNEAL_LINUX_SANDBOX_COMMAND='set -e
cargo build --locked --offline -p anneal-cli -p anneal-rustc-wrapper
python3 -B scripts/stress-worktrees.py /target/debug/anneal --worktrees 3 --machine-jobs 2 --rounds 3' \
  ./scripts/test-linux-sandbox-docker.sh
```
