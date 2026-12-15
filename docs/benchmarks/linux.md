# Linux CLI benchmarks

These measurements exercise the release CLI and its matching compiler wrapper.
Unlike the in-process microbenchmarks, the timers include starting the CLI,
opening stores, analyzing the package, executing the graph and exiting. Each
sample records the command output so cache hits and timings can be inspected.

## Results on December 14, 2026

Docker Desktop on an Apple M4 Pro, ARM64 Linux guest, 8 virtual CPUs,
11.7 GiB RAM and an overlay filesystem. The release CLI and wrapper were
built from `0011275` plus the Linux validation and timing changes, using
Nix Rust/Cargo 1.95.0, Node 22.22.3, pnpm 11.1.2, Nickel 1.16.0 and
Bubblewrap 0.11.2. The polyglot workload is a small repository example.
These results do not predict throughput on a physical hard drive.

## Concurrent builds with an empty store

Three independent processes built different edits of `fd-find` 10.2.0 with
one empty shared store and separate empty targets. Both versions coordinated
compiler misses and used one vendor mount. Only the second version coordinated
downloads and extraction across processes. The order alternated across three
paired trials. Each time includes downloads through completion of the last build.

| Across three checkouts | Before | With package coordination |
|---|---:|---:|
| Wall time, seconds | 9.182, 9.260, 9.058 | 8.321, 8.155, 8.339 |
| Download actions executed | 333, 327, 326 | 113, 113, 113 |
| Extraction actions executed | 273, 274, 265 | 113, 113, 113 |
| Compiler results stored | 65, 65, 65 | 65, 65, 65 |

Median elapsed time fell 9.4%. Each coordinated trial executed one download
and one extraction per distinct package. This counts successful actions, so
it excludes HTTP retries and does not measure network bytes or disk writes.
Every binary printed the correct edit marker. A separate verification run
compared all three binaries by SHA-256 with independent builds using fresh
stores and the compiler cache disabled. All three matched.

## Concurrent compiler misses

**Three builds finished in 5.95 s instead of 11.03 s** with local compiler
miss coordination. Both versions used one read-only vendor mount. For each
trial an untimed build populated the 113 packages with the compiler cache
disabled. Three new checkouts then built distinct edits concurrently using
empty private targets and one empty compiler cache. The timer stops when the
last build finishes. Each executable printed its own expected marker.

| Three simultaneous fd builds | Independent misses | Coordinated misses |
|---|---:|---:|
| Wall time, seconds | 10.46, 11.13, 11.03 | 5.65, 5.95, 6.21 |
| Compiler results stored across all builds | 171, 161, 174 | 65, 65, 65 |
| Crate hits across all builds | 24, 34, 21 | 130, 130, 130 |

The three paired trials alternated which version ran first. The median
elapsed time fell 46%. Store counts measure successful publications,
including duplicates. They do not measure physical disk usage. The counts
exclude compiles that the wrapper cannot cache. A separate four-checkout
[test](../../crates/anneal-cli/tests/shared_store.rs) varies an included file
while keeping the library's primary source identical.

A final release build repeated the comparison after shortening the time
waiters hold a lock when restoring outputs. That pair took 14.088 s and
7.095 s, with 173 and 65 results stored respectively. It is separate from
the three original trials.

## One read-only vendor mount

This comparison isolates the mount change with compiler coordination disabled
in both versions. The earlier version mounted all 113 directories separately.
The new version publishes a single directory for each exact package set.
Three paired batches alternated the order. Times below are medians.

| fd scenario | Samples per version | 113 mounts | One mount |
|---|---:|---:|---:|
| Cold including downloads | 3 | 10.037 s | 9.062 s |
| Unchanged | 9 | 15.6 ms | 16.0 ms |
| One-line edit | 9 | 1.729 s | 1.655 s |
| Fresh copy of original revision | 3 | 16.9 ms | 18.2 ms |
| Three concurrent edits with warm compiler cache | 3 | 2.466 s | 2.285 s |
| One pin upgraded | 3 | 2.869 s | 2.872 s |

Edit times overlapped (1.612–1.805 s and 1.569–1.888 s). The five-checkout
total including the store remained about 1.60 GiB before the upgrade.
To isolate launch overhead, we also timed Bubblewrap running `/usr/bin/true`
with 65 read-only file mounts. With 113 read-only directory mounts the
median was 82 ms, compared with 17 ms for one. Each configuration had one
warmup and ten timed launches in alternating order.

Changing one pin reused 112 downloads and 112 extractions. Preparing the
Cargo inputs on that upgrade rose from 6.6 ms to 382 ms because Anneal
linked the full directory again. Subsequent uses of the same package set
share that work. The harness checked that each view included only its own
`anyhow` version. Absolute timings vary between sessions. Compare the columns
within each experiment.

## Per-package extraction

This earlier experiment predates the single mount and compiler coordination.

**Anneal used 51% less space across five checkouts and their caches.** Upgrading
one package took 53% less time. Three concurrent builds finished 34% sooner,
with 65 compiler hits per checkout in both versions. An unchanged build cost
7 ms more and a one-line edit cost 98 ms more.

We rebuilt the previous version with the same CLI timing changes and measured
it alongside the per-package version and native Cargo in the same Linux VM.
Three batches rotated the order so each tool went first once. The table shows
median wall time in milliseconds, with the minimum and maximum in parentheses.
Use these paired runs to assess the change. Absolute times differed substantially
from the earlier session below, including native Cargo's times.

| fd scenario | Samples per tool | Previous (ms) | Per-package (ms) | Cargo (ms) |
|---|---:|---:|---:|---:|
| Cold including downloads | 3 | 8,222.9 (8,168.5–8,242.5) | 7,228.6 (7,176.0–7,604.2) | 6,228.6 (5,733.2–6,263.9) |
| Unchanged | 9 | 6.1 (5.5–6.7) | 13.0 (12.2–13.6) | 59.9 (58.4–62.2) |
| One-line edit | 9 | 1,242.5 (1,211.7–1,343.0) | 1,340.7 (1,322.0–1,450.5) | 1,169.5 (1,159.2–1,173.9) |
| Fresh copy of original revision | 3 | 7.5 (7.3–7.7) | 15.0 (14.6–15.4) | 4,033.2 (4,011.4–4,133.3) |
| Three concurrent edits | 3 | 2,926.2 (2,727.2–3,629.3) | 1,942.2 (1,903.2–1,965.9) | 9,959.8 (9,846.1–10,049.3) |
| One pin upgraded | 3 | 4,698.4 (4,135.4–5,879.4) | 2,214.0 (2,012.2–2,750.7) | 1,597.7 (1,592.7–1,609.8) |

- **Disk.** The five-checkout total fell from 3.23 GiB to 1.60 GiB. Native
  Cargo used 1.38 GiB, about 221 MiB less. Each of the four compiling
  checkouts now held 456 KiB of empty mount points under `vendor/`. The
  previous version kept five complete vendor copies including its producer.
  The first checkout went from 16,859 files to 593. The shared store grew
  from 762 MiB to 803 MiB. All figures include the store only once.
- **One pin.** Upgrading `anyhow` reused 112 downloads and 112 package trees
  in each batch. Only one download, one extraction and the Cargo build ran.
  The previous assembly took 1.22 s and the vendor restore took 526 ms.
  The new extraction took 24 ms, with 7.7 ms of input staging for the Cargo
  action. Both versions recorded 63 compiler hits. These are separate medians.
- **Exact hits.** The graph grew from 115 to 227 demanded actions. The
  executor checks the child blobs of cached tree outputs and recovers
  missing ones by rerunning the affected extraction. All 227 actions hit on
  unchanged builds. For one-line edits, most of the extra time fell inside
  the wrapped command, including sandbox launch. Median staging stayed
  below 1 ms.
- **Mount cost.** An isolated Bubblewrap probe timed `/usr/bin/true` with
  65 read-only file binds. Adding 113 read-only package directory binds
  increased median launch and teardown from 13.7 ms to 71.4 ms. Each
  configuration had one warmup and ten timed launches in alternating
  order. This suggests mount overhead accounts for part of the edit
  regression. The probe did not run Cargo.
- **Correctness.** The harness checks the version and exact edit marker
  outside each timed build. An independent offline fixture compares outputs
  after config and lockfile changes with clean builds. The 34-package
  integration fixture exercises procedural macros, edits, reverts and
  snapshot restoration. See [cargo_fetch.rs](../../crates/anneal-analysis/tests/cargo_fetch.rs)
  and [rustc_cache.rs](../../crates/anneal-analysis/tests/rustc_cache.rs).

## Earlier baseline and polyglot results

The measurements in this section predate per-package extraction.

**Three fresh workspaces building distinct edits finished 3.09× faster with
Anneal.** Cargo was faster for an initial build and a lockfile change. For the
polyglot bundle, the Rust comment edit took roughly half the native time.
A schema edit that forced the web build to run took 26% longer.

The table shows median wall time in milliseconds, with the observed minimum
and maximum in parentheses. Each tool ran three batches. Rows with nine
observations have three successive samples per batch.

| Scenario | Samples per tool | Anneal (ms) | Native (ms) |
|---|---:|---:|---:|
| fd cold including downloads | 3 | 14,699.4 (14,667.2–15,033.6) | 9,504.5 (9,464.8–9,515.3) |
| fd unchanged | 9 | 7.8 (7.1–24.8) | 100.1 (83.5–138.6) |
| fd one-line edit | 9 | 2,342.2 (2,135.1–2,903.9) | 2,162.1 (2,100.2–2,291.7) |
| fd fresh copy of original revision | 3 | 12.0 (9.6–17.0) | 7,334.2 (6,892.1–7,375.6) |
| fd three concurrent fresh edits | 3 | 4,674.2 (4,398.2–5,074.2) | 14,430.1 (14,210.0–14,639.6) |
| fd dependency upgrade | 3 | 7,627.5 (6,812.4–7,901.8) | 2,876.1 (2,626.9–2,885.2) |
| Polyglot cold | 3 | 1,384.5 (1,210.5–1,404.1) | 1,320.6 (1,271.6–1,458.4) |
| Polyglot unchanged | 9 | 13.5 (8.0–20.4) | 541.9 (492.2–581.8) |
| Polyglot fresh copy | 3 | 13.1 (11.1–14.1) | 1,378.3 (1,344.6–1,411.7) |
| Rust comment edit | 9 | 438.3 (361.1–534.4) | 861.7 (748.9–877.5) |
| Rust schema change | 9 | 1,114.9 (998.9–1,161.2) | 886.0 (816.1–938.1) |
| Polyglot unchanged with `--require-enforced` | 3 | 482.8 (457.5–549.0) | — |

### Earlier timing breakdown

- **Exact matches.** All 115 demanded actions hit on both unchanged `fd` builds
  and fresh copies of the original revision. That timing measures `build`
  returning a cached result. Staging and running the binary happen separately.
- **Three changed copies.** Each of the nine builds had 65 compiler hits and two
  cache misses. Median restore time was 905 ms per build. These happen in
  parallel. The result depends on prior builds having populated the shared store.
- **One-line edits.** The median warm action spent 2.29 s running the wrapped
  Cargo command, 34 ms capturing outputs and less than 1 ms staging inputs.
  Loading and analyzing the graph took 6.8 ms. Native and wrapped times overlap.
- **Dependency upgrade.** 112 downloads hit and one missed. Even with 63
  compiler hits, changing a single pin caused a complete vendor assembly.
  Preparing the vendor tree took 3.88 s, including 275 ms saving it. Restoring
  the vendor input for Cargo then cost 605 ms. The wrapped command took 2.94 s.
  Each phase is a separate median. On a fully cold build, vendor assembly took
  3.84 s and the wrapped command took 8.79 s.
- **Polyglot cutoff.** A Rust comment reran only Cargo. The schema changes
  reran Cargo, the exporter, the web build and packaging, reusing Nickel and
  installation. Requiring promotable cache entries on the unchanged incremental
  build reran Cargo and pnpm installation, leaving four action hits.

### Disk accounting

Anneal used **3.23 GiB** across five checkouts plus caches. Cargo used
**1.38 GiB**. The third batch also recorded a directory breakdown, outside the
timed regions. Anneal kept five unpacked vendor trees at about 337 MiB each,
one for the producer and one per compiled workspace. They occupied **1.65 GiB**
in total. Four private target trees used about 829 MiB, and the shared store
used 762 MiB. The checkout that hit the exact action used just 44 KiB locally.
The first Anneal working directory contained 16,859 files, including the
producer state. The first native target contained 525 files.

### Extraction experiment

A separate probe unpacked the same 113 checksum-verified archives with GNU
tar into an empty directory per trial, writing each package's checksum file.
The worker counts were 1, 4, 4, 1, 1, 4. The median fell from **2.90 s**
(range 2.08–3.90 s) to **1.69 s** (1.25–1.92 s). All six runs matched on
9,507 paths and modes, regular file contents and mtimes, symlink targets
and all 113 generated checksum files' contents.

This isolates extraction in a separate Linux container. It excludes downloads,
Bubblewrap startup, snapshots and compilation. The paired comparison above
measures the full graph including each extraction sandbox.

## Reproduction

Run from a trusted checkout with Docker Desktop or Docker Engine. The outer
test container needs privilege for nested Bubblewrap. The Nix helper resolves
the Linux toolchain from the repository lockfile. Downloads require network
access. The test process uses temporary directories inside the Linux VM,
outside the read-only repository mount.

```sh
ANNEAL_LINUX_NIX=1 ANNEAL_LINUX_SANDBOX_COMMAND='
  set -e
  cargo build --release --locked -p anneal-cli -p anneal-rustc-wrapper
  for batch in 1 2 3; do
    python3 scripts/bench-linux.py
  done
' ./scripts/test-linux-sandbox-docker.sh > /tmp/anneal-linux.log
grep '^{' /tmp/anneal-linux.log > /tmp/anneal-linux.jsonl
```

For the three-way comparison, first build the previous CLI and wrapper
from the pre-extraction source in the same environment and save them side by
side in a separate directory on the persistent `/target` volume. Replace
the benchmark loop above with the following, adjusting the path as needed.

```sh
export ANNEAL_BASELINE=/target/vendor-before/release/anneal
for batch in 0 1 2; do
  ANNEAL_BENCH_ROTATE=$batch python3 scripts/bench-linux.py fd
done
```

For the concurrent miss experiment, use `cold-peers` in place of `fd` and
point `ANNEAL_BASELINE` to the single-mount CLI from before coordination,
with its matching wrapper alongside it. Omit the variable to run just the
current version. This workload checks that at least one lookup waited for
a peer or picked up a result between the initial miss and the second lookup.

Use `empty-store` for simultaneous package and compiler misses. To reproduce
the paired comparison, use a baseline built with compiler coordination alone.
To verify binaries independently, omit the baseline and run the following
inside the same Docker command after building the release binaries. Each
reference build downloads all packages again outside the timed interval.

```sh
ANNEAL_BENCH_VERIFY=1 python3 scripts/bench-linux.py empty-store
```

Pass `fd` or `polyglot` to [the script](../../scripts/bench-linux.py) for one
standard workload. Each batch starts with empty temporary stores and targets. By default Anneal
runs first, then the native toolchain. The kernel page cache, CDN and DNS caches
are uncontrolled. The native baseline and the actions use debug profiles and
`CARGO_INCREMENTAL=0`. The native runs have no compiler wrapper.

The CLI uses `--exec-mode incremental -v` with the default macro input policy.
Linux sealed commands run under Bubblewrap. The separate `strict-noop` probe
adds `--require-enforced`, which also requires promotable provenance on action
cache hits. This excludes local state owners even under Linux enforcement.
No remote service participates in the timed runs.

### Rust

The input is the SHA-256-pinned crates.io package `fd-find` 10.2.0 with 113
registry entries in its lockfile. Both tools disable default features to omit
jemalloc and completions. Native builds use
`cargo build --offline --locked --workspace --no-default-features`. The first
build and the upgrade include acquisition on both sides, via
`cargo fetch --locked` for native and pinned downloads plus vendor assembly for
Anneal. The other measurements use already downloaded dependencies.

Each batch times three unchanged builds and three distinct one-line edits.
A fresh directory then builds the original source. Three more directories
build distinct revisions concurrently with a common store or Cargo home and
private working state. The concurrent measurement spans launching all three
through completion of the last. The directories model separate worktrees
without Git metadata or checkout time. The last build updates only
`anyhow` from 1.0.86 to 1.0.87 in the edited original.

Outside the timers, the harness runs the binaries and checks the version and
exact edit marker. Disk usage is sampled before the dependency upgrade with
one `du -ck --max-depth=4` across all five build directories and associated caches per tool.
It counts hard links once. This is allocated space reported inside Linux,
not physical APFS usage or an estimate of reclaimable host space.

### Polyglot

The [showcase](../../examples/polyglot/README.md) combines Nickel, two Rust
crates, a TypeScript exporter, a two-package pnpm workspace and a release
archive. The native baseline is a sequential script that executes Nickel,
Cargo, the exporter, pnpm and GNU tar. It preserves unchanged Cargo inputs,
installs only on fresh trees and reuses the installation. It reruns the web
build and archive step every time. A custom native build graph could skip
some of that work. The archive implementations and compression costs differ.

The harness changes a Rust comment three times, then advances the exported
schema version three times. Untimed checks inspect the packaged web manifest
for the expected version. Anneal also executes the example's release smoke test.
