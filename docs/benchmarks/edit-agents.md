# Edited Rust tests across worktrees

## One edit in a large Rust workspace

We used three independent copies of the same 728-package workspace on
macOS. Each revision changed a function's return value and the matching
assertion in an exact unit test. The selected crate used `opt-level = 0`
and `debug = 0` in all three copies. This was a benchmark override.
Anneal leaves project profiles intact.

We primed all three copies before timing, rotated execution order each
round and measured command wall time. Native Cargo used
`cargo test --offline --locked -j3 -p PACKAGE --lib -- edit_probe --exact`.
Both Anneal versions used four action jobs, three machine jobs, the same
audited `vendor_proc_macro_inputs = []`, vendor reuse and incremental tests
with `--case edit_probe`. Each Anneal command reused 1,456 dependency
actions and executed the selected test.

| Edit | Native warm Cargo | Anneal at `a8d71d6` | With vendor library reuse |
| --- | ---: | ---: | ---: |
| 1 | 4.845 s | 9.618 s | 8.870 s |
| 2 | 6.486 s | 10.111 s | 8.571 s |
| 3 | 6.747 s | 8.939 s | 8.572 s |
| Median | 6.486 s | 9.618 s | 8.572 s |

That is 11% less time than the previous Anneal revision. Warm Cargo
finished about two seconds sooner. Three runs on a busy developer machine
give a directional result. Use `anneal test -v` to break down your workload.

| Phase | Median with reuse |
| --- | ---: |
| Load and analyze | 0.16 s |
| Sandbox materialization | 0.60 s |
| Compile-only Cargo invocation including linking | 6.84 s |
| Checkpoint work | 0.19 s |
| Cargo test invocation including startup and freshness checks | 0.59 s |
| Teardown | 0.05 s |

Phase medians omit some CLI and scheduler overhead. In separate diagnostic
runs we sampled child processes about every 90 ms. Before reuse, rustc
spent roughly 1.8 s compiling dependencies including `ron`, `serde` and
`heapless`. We saw none of those compiler processes on a warm edit with
reuse. The edited crate occupied about five seconds in each sample,
including roughly 0.3–0.4 s with the linker present. Short processes can
fall between samples. The diagnostic runs informed the choice to focus
on dependency compilation and are excluded from the table.

## Reproduce the worktree benchmark

Run in the pinned development environment. Priming fetches public crates and
populates isolated temporary stores. No existing workspace target is used.

```sh
cargo build --locked -p anneal-cli -p anneal-rustc-wrapper
for n in 3 10; do
  python3 scripts/bench-edit-agents.py target/debug/anneal \
    --agents "$n" --rounds 3 --sample-rss --declared --require-vendor-hits \
    --machine-jobs 3 --machine-jobs 6 --machine-jobs 13 > "edits-$n.jsonl"
done
```

The fixture builds a report with Serde derives, TOML, regex, SHA-256 and a
build script. Each agent changes a function and a matching assertion and
runs one exact unit test in its own worktree. Cargo uses a private warm
target. Anneal uses isolated tests, incremental compilation, vendor reuse
where supported and one shared store. The fixture's audited macros read no
extra workspace files. Omit both declaration flags for conservative tracking.
`--require-vendor-hits` checks every timed Anneal edit. A cached test verdict
or failing test invalidates a run.

A barrier starts each batch. The harness reverses batch order on alternate
rounds. Cargo and the first machine limit use the same edit. Other limits
use unique values of the same shape to prevent reuse of test verdicts.
All settings share a primed state within a tool. The output has one JSON
record per batch, including per-agent latencies and compiler counters.
The [recorded batch metrics](edit-agents.csv) include the Linux probes.
The CSV leaves compiler counters blank for Cargo and records total hits per
batch for Anneal.

## macOS results

Apple silicon, 14 CPUs, 48 GiB memory, APFS, Rust 1.95.0 and debug Anneal
binaries. Each number is the median of three warm batches. Typical is the
median agent in the batch. Wall ends when the last command finishes.
CPU includes child processes and the macOS memory sampler. The sampler
sums RSS approximately every 100 ms. It can count shared pages more than
once and miss short peaks.

| Agents | Tool / shared slots | Typical (s) | Wall (s) | CPU (s) | Sampled peak RSS (MiB) |
| ---: | --- | ---: | ---: | ---: | ---: |
| 3 | Cargo | 0.64 | 0.64 | 2.00 | 565 |
| 3 | Anneal / 3 | 2.20 | 2.24 | 8.94 | 846 |
| 3 | Anneal / 6 | 2.01 | 2.04 | 8.84 | 815 |
| 3 | Anneal / 13 | 2.01 | 2.06 | 8.85 | 867 |
| 10 | Cargo | 0.99 | 1.17 | 6.67 | 2,097 |
| 10 | Anneal / 3 | 4.79 | 9.01 | 31.93 | 929 |
| 10 | Anneal / 6 | 3.08 | 5.50 | 31.37 | 1,581 |
| 10 | Anneal / 13 | 3.98 | 4.09 | 34.78 | 2,546 |

Every timed Anneal agent executed the edited test and reported 44 compiler
hits including five vendor macro consumers. Native Cargo remained faster on
this small, already compiled project. The benchmark excludes initial builds
and unchanged test verdicts.

With ten agents, six slots reduced typical latency by 23% and sampled peak
RSS by 38% relative to thirteen slots. The whole batch took 34% longer.
The [agents profile](../settings.md#automatic-profiles) uses six slots on
this machine. Try it for interactive work. Prefer `auto` for batch throughput
on similar hardware. The benchmark varied the shared limit directly and
left local action parallelism at its default. Both profiles also set local
parallelism if unspecified. Measure again on your own workload.

## Linux I/O before private reuse

macOS returned zero block counters. In a separate eight-CPU Docker Linux
run, two three-agent batches with three shared slots each reported 452 MiB
of output for Anneal and 92 MiB for Cargo. Both had zero input blocks and
Anneal reported the same 44 hits per agent. A follow-up with five agents
showed 754–759 MiB for Anneal at three and six slots and 153 MiB for Cargo.
Reducing the slot count alone did little to change total writes.

Linux counts waited descendants'
`ru_oublock` in 512-byte units. Page caching, delayed writes, sandbox process
accounting and filesystem clone support affect the counters. These numbers
cannot predict physical disk traffic or HDD latency. Other work was active
during this probe, so use it only as a signal to investigate materialization
and private target writes.

## Private compiler artifacts

On Linux filesystems without reflinks, [incremental tests](../cargo-check.md#incremental-compilation-for-selected-tests)
can move verified dependency files between a private checkpoint and a
fresh sandbox. In the three-agent fixture, compiler hits previously copied
450.75 MiB per batch. They now move 433.81 MiB and copy 16.94 MiB. Every
agent still executed its edited test and had 44 compiler hits.

These are medians from the eight-CPU Linux Docker environment with Rust
1.95.0, debug Anneal binaries and three shared slots. Output uses the Linux
process block counter described above. The experiment did not measure
physical writes or HDD latency.

| Anneal workload | Previous output | With reuse | Reduction |
| --- | ---: | ---: | ---: |
| 3 agents, alternating with Cargo | 452.17 MiB | 17.99 MiB | 96.0% |
| 3 agents, Anneal only, optimized SHA-256 on both builds | 452.17 MiB | 24.34 MiB | 94.6% |
| 5 agents, historical comparison | 756.51 MiB | 29.98 MiB | 96.0% |

The [per-batch results](edit-writes.csv) use three rounds per configuration
except for the two historical five-agent rounds from [the earlier probe](edit-agents.csv).
Blank cells indicate unavailable counters. The alternating runs compare
`dbcff86` with copy counters added (`baseline`) against the new code
(`private`). Median Anneal wall time went from 2.140 s to 1.527 s.

Hashing large files on every edit adds CPU work. Anneal now optimizes
`sha2` in its own debug build. To isolate the effect of reuse, we also
built unmodified `dbcff86` with `--config 'profile.dev.package.sha2.opt-level=3'`
and ran Anneal alone (`optimized-control` and `private-only`). Three-agent
median wall time went from 1.726 s to 2.219 s with other validation work
active. Write volume fell in both comparisons. Timing varied enough that
we cannot infer a consistent speedup.

This fixture kept about 145 MiB of extra dependency files per selected test
binary per checkout. Use [`cache.test_max_size`](../retention.md) to limit
checkpoint storage during scheduled maintenance.

To reproduce on Linux without reflinks, run in the pinned development shell.
The private reuse check requires each timed Anneal agent to move more bytes
than it copies on compiler hits. Omit it on filesystems with clone support
and when measuring an older version.

```sh
cargo build --locked -p anneal-cli -p anneal-rustc-wrapper
python3 scripts/bench-edit-agents.py target/debug/anneal \
  --agents 3 --rounds 3 --machine-jobs 3 --declared --sample-rss \
  --require-vendor-hits --require-private-reuse
for n in 3 5; do
  python3 scripts/bench-edit-agents.py target/debug/anneal --tools anneal \
    --agents "$n" --rounds 3 --machine-jobs 3 --declared --sample-rss \
    --require-vendor-hits --require-private-reuse
done
```

## Shared compiler artifacts

These measurements predate [direct launch](#selected-test-launch-and-staging).
The [optional shared view](../cargo-check.md#sharing-compiled-dependencies-on-linux)
removed the retained dependency copies in this fixture. The private default
finished sooner with two Cargo invocations.

| Worktrees | Mode | Retained dependency files | Output per batch | Wall per batch |
| ---: | --- | ---: | ---: | ---: |
| 3 | Private | 433.81 MiB | 24.34 MiB | 2.100 s |
| 3 | Shared | 0 MiB | 18.14 MiB | 3.780 s |
| 5 | Private | 723.02 MiB | 29.98 MiB | 2.795 s |
| 5 | Shared | 0 MiB | 30.23 MiB | 5.662 s |

Each cell is the median of [three warm batches](shared-artifacts.csv) on
eight-CPU Linux Docker with bubblewrap 0.11.2, no reflinks, Rust 1.95.0
and debug Anneal binaries. We primed each mode separately and reversed
the order at five worktrees. Some host validation overlapped the runs.
These timings describe this fixture and machine.

`checkpoint_artifact_bytes` sums file lengths in the worktrees' private
`warm/*/artifacts/` directories after each batch. Zero here still leaves
one common store and each checkout's rustc incremental state. Output uses
Linux process block accounting and excludes some temporary writes. It
cannot establish physical disk traffic.

Each job executed the changed test. Typical compiler hits increased from
44 to 59 per job. Shared files keep their original timestamps, so a second
Cargo invocation can request an artifact again in the test phase. The wrapper hashes the
contents visible to that test before accepting a repeat. This extra work
is one cost of sharing. The counters do not isolate its share of elapsed
time.

To reproduce on a Linux filesystem without reflinks, use matching debug
binaries and a bubblewrap installation supporting `--tmp-overlay`.
The shared gate enables the option and requires each timed job to share
more bytes than it privately moves and copies combined.

```sh
cargo build --locked -p anneal-cli -p anneal-rustc-wrapper
bench() {
  python3 scripts/bench-edit-agents.py target/debug/anneal --tools anneal \
    --machine-jobs 3 --declared --require-vendor-hits --sample-rss \
    --rounds 3 --agents "$1" "$2"
}
bench 3 --require-private-reuse
bench 3 --require-shared-artifacts
bench 5 --require-shared-artifacts
bench 5 --require-private-reuse
```

## Selected test launch and staging

We compared matching debug builds of Anneal and its wrapper at `3c1f918`
and with [direct test launch and source reuse](../cargo-check.md#incremental-compilation-for-selected-tests).
Both used Rust 1.95.0. These short local runs show where work went on two
fixtures. Host load varied, especially in Docker.

### One worktree on macOS

On Apple Silicon with APFS, each revision edited one exact unit test in
a dependency-free crate. Another 2,000 small Rust files were inputs to
Anneal but outside the Rust module graph. This isolates the cost of
staging many files. Each binary had a separate checkout and local store.
After one prime, the harness alternated order across six paired edits.

| Median per edit | Before | After |
| --- | ---: | ---: |
| Stage sources | 414 ms | 47 ms |
| Tear down sandbox | 91 ms | 18 ms |
| Launch and run the test | 129 ms | 117 ms |
| Whole command | 1,142 ms | 712 ms |

The median of setup plus teardown fell from 509 to 66 ms. This accounts
for most of the improvement here. Phase medians need not sum to the
median total. To repeat, place the previous CLI and its matching wrapper
together and run in the development shell.

```sh
cargo build --locked -p anneal-cli -p anneal-rustc-wrapper
python3 scripts/bench-test-staging.py target/debug/anneal \
  --before /path/to/previous/anneal --files 2000 --rounds 6
```

The same 2,000-file staging stress test on Linux Docker had a separate
bottleneck. With the new code, staging took a median 39 ms but the command
still took 24.1 s across three edits. Bubblewrap sets up a separate
read-only bind mount per input for each sandbox launch. We observed it
using a full CPU during startup. The staging timer excludes this work.
Mounting a whole directory read-only would also prevent tests from creating
scratch files beside inputs. We kept the existing isolation behavior.

### Three worktrees in Linux Docker

We repeated `bench 3 --require-shared-artifacts` from the preceding section
on Linux without reflinks. Each batch ran the changed test in all three
worktrees. We primed each version separately and ran the baseline first.

| Per batch | Before | After |
| --- | ---: | ---: |
| Wall time, three runs in seconds | 3.324, 2.716, 2.979 | 2.166, 1.586, 1.661 |
| Compiler hits | 177 | 132 |
| Compiler misses | 3 | 3 |
| Retained private dependency files | 0 MiB | 0 MiB |
| Linux block output | 18.14 MiB | 17.86 MiB |

The second Cargo invocation had requested 15 cached compiler results per
worktree again. Direct launch removed those requests. The median batch
took 1.661 s versus 2.979 s previously. The reduction in requests was
consistent, while elapsed time depends on machine load. These runs used
the shared dependency option throughout and do not compare it with the
current private default.
