# Ten concurrent Rust worktrees

On this four-CPU machine I would start with **four shared slots** for agents
creating fresh worktrees. Native Cargo was a better fit for repeated edits
and library tests in an existing checkout. The largest improvement came
from eliminating redundant compilation. The experiment did **not** show
that Anneal relieves a saturated disk.

The [HDD cache follow-up](hdd-cache.md) compares the same worktrees with
and without ZFS data caching, including ext4 on a ZFS volume and a replay
of random reads from compiled files.

## HDD with ZFS

Times in seconds to finish all ten commands. Total adds one of each phase
and excludes setup. [Per-agent measurements](agents-hdd.jsonl)

| Configuration | Fresh | Unchanged | Edit | Test | Total |
| --- | ---: | ---: | ---: | ---: | ---: |
| Cargo | 90.809 | 0.262 | 1.813 | 1.897 | 94.781 |
| Uncapped | 33.131 | 0.111 | 22.499 | 18.036 | 73.777 |
| 4 slots | 35.636 | 0.130 | 23.249 | 19.402 | 78.417 |
| 2 slots | 41.190 | 0.115 | 28.493 | 22.786 | 92.584 |
| 4 slots, declared | 33.690 | 0.108 | 14.561 | 19.758 | 68.117 |

Fresh builds across all ten worktrees

| Configuration | First / median / last (s) | CPU (s) | Peak anon (MiB) | I/O stalls (s) | Device busy (s) |
| --- | ---: | ---: | ---: | ---: | ---: |
| Cargo | 89.93 / 90.25 / 90.79 | 342.4 | 4265 | 0.020 | 10.82 |
| Uncapped | 29.07 / 32.02 / 33.12 | 97.1 | 1353 | 7.782 | 14.30 |
| 4 slots | 19.05 / 29.21 / 35.63 | 90.3 | 591 | 7.151 | 16.57 |
| 2 slots | 16.75 / 29.21 / 41.18 | 75.7 | 375 | 5.569 | 14.90 |
| 4 slots, declared | 16.34 / 26.40 / 33.67 | 88.5 | 543 | 5.865 | 17.09 |

- All Anneal configurations stored 38 compiler results and hit 342 times
  on the fresh batch. Four slots cut CPU use by 74% and elapsed time by 61%
  relative to Cargo. No configuration recorded memory pressure stalls.
- Uncapped finished the fresh batch soonest. Four slots let the first agent
  finish 10 seconds earlier at the cost of 2.5 seconds for the last. Two
  slots reduced peak anonymous memory further but increased the gap between
  first and last to 24 seconds. All ten agents finished every phase.
- The disk was busy for about 12% of Cargo's fresh build and 47% of the
  four-slot build. Whole-drive writes during those windows were similar
  (833 and 829 MiB). Both read less than 1 MiB from the physical disk.
  The host had ample cache and a different filesystem from an ext4 VM
  with sustained I/O contention. These results cannot predict that VM's
  speedup or justify a filesystem migration.
- With four slots, all ten edits finished in 23.25 seconds. Narrowing the
  vendored macro declaration reduced that to 14.56 seconds. Neither run
  approached native Cargo's 1.81 seconds. The selected tests got 380
  compiler hits yet still had to populate ten isolated sandboxes. One
  additional edit and test cycle at the measured four-slot settings
  would consume the savings from the initial build.

## NVMe with ext4

Times in seconds. [Per-agent measurements](agents-nvme.jsonl)

| Configuration | Fresh | Unchanged | Edit | Test | Total |
| --- | ---: | ---: | ---: | ---: | ---: |
| Cargo | 89.043 | 0.259 | 1.730 | 1.743 | 92.775 |
| Uncapped | 25.855 | 0.111 | 16.068 | 17.091 | 59.125 |
| 4 slots | 25.463 | 0.113 | 16.021 | 16.919 | 58.516 |
| 2 slots | 29.157 | 0.117 | 18.474 | 18.829 | 66.577 |
| 4 slots, declared | 25.536 | 0.114 | 4.774 | 16.999 | 47.423 |

Fresh builds across all ten worktrees

| Configuration | First / median / last (s) | CPU (s) | Peak anon (MiB) | I/O stalls (s) | Device busy (s) |
| --- | ---: | ---: | ---: | ---: | ---: |
| Cargo | 85.17 / 88.40 / 89.04 | 336.2 | 4433 | 0.022 | 1.56 |
| Uncapped | 24.94 / 25.60 / 25.85 | 93.3 | 1478 | 0.006 | 1.07 |
| 4 slots | 12.99 / 20.30 / 25.46 | 87.2 | 597 | 0.015 | 1.08 |
| 2 slots | 13.05 / 21.23 / 29.13 | 73.5 | 391 | 0.016 | 1.05 |
| 4 slots, declared | 14.10 / 21.20 / 25.51 | 87.1 | 590 | 0.026 | 0.86 |

On NVMe, the four-slot run took 25.46 seconds for fresh builds and
16.02 seconds for edits. The declared run brought edits down to 4.77 seconds.
In a separate untimed checkout on this host, `--verify-macro-inputs` confirmed
byte-identical warm and clean build outputs after a revision change.
That check covers this change in this fixture. Keep conservative tracking
for unknown macro reads.

## Workload

These are single runs per configuration, measured December 14, 2026 on
Ubuntu 26.04 x86-64 with Rust 1.99.0. The processes could use four logical
CPUs and the host had 45 GiB of RAM. Rust, the wrapper and the CLI lived on
NVMe. Worktrees, build outputs, Cargo home and the shared Anneal store were
on the device under test. The HDD was a 1 TB WD10EZEX with a temporary ZFS
dataset, LZ4 compression, 128 KiB records, standard sync and normal ARC caching.
The SSD was a 1 TB Samsung 990 PRO with ext4 over LVM. Filesystem, CPU priority
and storage media differ, so this comparison cannot isolate hardware speed.

[The harness](../../scripts/bench-agents.py) starts ten processes at a barrier
in separate Git worktrees. Each contains the [same pinned Rust dependency
graph](../../crates/anneal-analysis/tests/fixtures/cargo-external) with 34
external packages. Each worktree has its own TOML input, build script revision
and expected result. The harness verifies each binary's exact output after
each build phase and requires a passing library test in each worktree.
Anneal must also report zero executed actions on the unchanged build.

1. **Fresh** starts with no compiled dependencies in the ten targets or the
   shared compiler cache. Package downloads are ready. Cargo runs `fetch`
   before timing. Anneal prepares downloads and extractions with an untimed
   build in a separate checkout with distinct inputs and compiler caching
   disabled. This excludes first-install cost. The seed can warm OS caches.
2. **Unchanged** repeats the same build.
3. **Edit** changes the file read by `build.rs` and the expected test result
   in every checkout. All ten worktrees rebuild at the same time.
4. **Test** runs one library test per worktree. Native Cargo uses its current
   target. Anneal runs the [selected Cargo test](../cargo-check.md) in an
   isolated sandbox to keep files written by tests out of subsequent builds.

Both use debug builds with `CARGO_INCREMENTAL=0`. Anneal uses the release CLI
and wrapper, Bubblewrap, host toolchains and incremental execution with private
warm Cargo targets. A shared limit of four means four action misses and a
separate pool of four wrapped compilers. Uncapped still uses per-process
limits. The declared variant uses `vendor_proc_macro_inputs=[]` **only for
this fixture**. It asserts that macros expanded in vendored packages need
no extra workspace files. The default tracks those files conservatively.
An incorrect declaration can cause stale output. See
[how to check the declaration](../sandboxing.md#checking-vendor-macro-inputs).
Automatic double-build verification is disabled in timed runs.

## Interpreting the counters

Each phase has a new systemd user scope. Wall time covers the ten commands,
including thread setup and polling at 25 ms intervals. First, median and last
use individual command times. The order of admission is not guaranteed.
The spread shows responsiveness to a simultaneous burst. It cannot establish
long-term fairness under continuous arrivals.

- CPU seconds come from cgroup v2 `cpu.stat`. Peak anonymous memory is sampled
  from `memory.stat` every 25 ms. The separate `memory.peak` includes charged
  file cache. ZFS ARC can consume memory outside this scope. Memory and I/O
  stall times are changes in the cgroup pressure counters, counting time at
  least one task was stalled.
- Device busy time and sector deltas cover the **whole** block device during
  each phase, including other users. ZFS can delay writes until later phases
  and can coalesce or compress them. The HDD log also includes dataset
  `nread` and `nwritten` from ZFS objset statistics. These counters describe
  different layers. Neither tells you how much space a target occupies.
- `read_mib` and `write_mib` use Linux child resource accounting. Attribution
  can differ across filesystems and sandbox process trees. The first four NVMe
  configurations recorded device busy time without sector deltas. No host caches were
  flushed and no system-wide tuning was applied.

## Reproduce

Use a Linux host with cgroup v2, a systemd user session, Bubblewrap, Python 3,
Git with `worktree add --orphan`, and Cargo and rustc on PATH. Use a dedicated
Cargo home and scratch directory on the filesystem being measured. Network
access is needed for initial downloads. Run the modes serially.

```sh
export RUSTC_WRAPPER=''
unset CARGO_BUILD_JOBS CARGO_TARGET_DIR
cargo build --release --locked -p anneal-cli -p anneal-rustc-wrapper
scratch="$(mktemp -d "$PWD/.agents-scratch.XXXXXXXX")"
export CARGO_HOME="$scratch/cargo-home"
for mode in cargo 4 4-declared unlimited 2; do
  nice -n 15 ionice -c 3 python3 scripts/bench-agents.py "$mode" \
    --scratch "$scratch" > "agents-$mode.jsonl" || exit 1
done
```

For ZFS, add `--device sda` with the actual underlying disk name and
`--zfs-stats /proc/spl/kstat/zfs/POOL/objset-ID` for the scratch dataset.
Verify the file's `dataset_name` before use. The NVMe runs used
`nice -n 10` and default I/O priority. The HDD runs used the lower CPU and
I/O priorities shown above. Each mode cleans up its own build trees. The
download cache remains under the chosen scratch directory.
