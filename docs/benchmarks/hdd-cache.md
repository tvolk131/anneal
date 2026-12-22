# How much does caching help a spinning disk?

**Keep the guest's file cache and verify that frequently reused data fits
in memory.** On this machine, ordinary ext4 on a virtual disk and direct
ZFS both served the sampled post-build reads without going to disk. The
3% difference in native fresh builds is too small to pick a winner from
a single run.

The strongest evidence comes from comparing two new ZFS datasets with different
file data cache policies for the same workload. Allowing ZFS to cache file data
brought a fresh build down from 163 to 92 seconds. During the metadata-only
build, the disk read about 6 GiB and the workers spent 93 seconds with
at least one process stalled on I/O. Normal caching cut those figures
to less than 1 MiB and 0.7 seconds. This is a comparison with a deliberately
restricted control. It cannot establish that replacing ext4 with ZFS
would deliver the same improvement.

## Ten simultaneous Rust worktrees

Times in seconds for the last worker to finish each batch. Totals add
one of each phase. The first four configurations use Cargo directly.
The two Anneal configurations use a shared compiler cache and private
targets. [All phase and per-agent measurements](history.zip "ZIP member hdd-cache.jsonl")

| Storage and builder | Fresh | Unchanged | Edit | Test | Total |
| --- | ---: | ---: | ---: | ---: | ---: |
| ext4 | 88.994 | 0.239 | 1.846 | 1.672 | 92.751 |
| ext4 + ARC | 89.277 | 0.263 | 1.787 | 1.748 | 93.075 |
| ZFS | 91.907 | 0.511 | 1.867 | 1.806 | 96.091 |
| ZFS metadata only | 163.194 | 1.255 | 2.233 | 13.003 | 179.685 |
| ext4 + Anneal | 26.912 | 0.160 | 23.110 | 18.591 | 68.773 |
| ZFS + Anneal | 34.416 | 0.107 | 24.926 | 19.625 | 79.074 |

Both fresh Anneal runs recorded 38 stored compiler results and 342 hits.
This cut CPU time by about three quarters. On both storage paths the
tradeoff was slower edit and library test batches. Native Cargo reused the
existing target for the selected tests. Anneal populated an isolated sandbox
for each test so that test writes could not contaminate the next build.
A project with many iterations per worktree will see a different balance
than one that discards each worktree after a single build.

Fresh build resource use

| Storage and builder | CPU (s) | I/O stalls (s) | Busy (s) | Read (MiB) | Written (MiB) |
| --- | ---: | ---: | ---: | ---: | ---: |
| ext4 | 336.43 | 0.01 | 8.46 | 0.11 | 624.47 |
| ext4 + ARC | 337.20 | 0.94 | 12.36 | 12.49 | 719.11 |
| ZFS | 343.81 | 0.70 | 10.75 | 0.26 | 885.27 |
| ZFS metadata only | 364.96 | 93.41 | 95.08 | 6094.93 | 997.01 |
| ext4 + Anneal | 86.63 | 0.69 | 7.70 | 5.88 | 556.09 |
| ZFS + Anneal | 90.05 | 6.12 | 15.30 | 0.00 | 819.91 |

The drive counters cover only the timed intervals. They include other
users' traffic and can miss asynchronous writeback. The near-zero
physical reads for some builds are consistent with reads served from
RAM. Absolute writes are not an estimate of disk space saved.

## Replaying random reads

The first pass starts after the builds, so it can hit data already in
memory. The second pass repeats exactly the same addresses in each tree.
The latency figures are the 95th percentile of individual requests.

| Storage | First (s) | Repeat (s) | First reads (MiB) | Repeat reads (MiB) | First p95 (ms) | Repeat p95 (ms) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| ext4 | 0.097 | 0.054 | 0.000 | 0.000 | 1.623 | 0.666 |
| ext4 + ARC | 0.051 | 0.050 | 0.000 | 0.000 | 0.812 | 0.668 |
| ZFS | 0.105 | 0.052 | 0.000 | 0.000 | 1.629 | 0.856 |
| ZFS metadata only | 0.835 | 0.420 | 13.996 | 11.844 | 39.702 | 7.316 |

### When the Linux page cache loses the compiled files

I asked Linux to drop the generated target files from its page cache on
both ext4 runs, then replayed each workload twice. Both passes used the
same offsets as their corresponding post-build run. The host-wide cache
was left intact.

| ZFS volume policy under ext4 | First (s) | Repeat (s) | Device reads on first pass | First p95 (ms) | Device busy on first pass |
| --- | ---: | ---: | ---: | ---: | ---: |
| Metadata only | 5.850 | 0.090 | 1387 | 125.00 | 93.3% |
| Data and metadata | 1.125 | 0.083 | 400 | 43.02 | 84.9% |

The host data cache helped on the first read after Linux lost the pages.
With ZFS data caching enabled, the device read 4.8 MiB. With it disabled,
the device read 14.4 MiB. The immediate replays both required zero physical
reads. The first-pass difference of about 5.2× applies to this specific
random-read sequence. Fresh native builds took about 89 seconds either way.

For a VM, the useful question is whether the guest is evicting files that
the host could retain. Check guest memory pressure, swap, and physical
read/write rates during a slow build. If writes dominate, adding a read
cache alone may have little effect. A VM on a different host, a larger
working set and competition from other VMs can all change the result.

## What the measurements cover

A single 1 TB WD10EZEX hard disk already belonged to a ZFS pool with
other users. It had no bare space for another filesystem. I used temporary
storage under one 12 GiB quota and left the host's cache limits and existing
datasets unchanged. The six configurations ran serially, once each, on December 14, 2026, at low CPU and I/O priority
on Ubuntu 26.04 x86-64 with four logical CPUs available to the processes,
45 GiB of system RAM, and a **2 GiB host ARC cap**. Rust 1.99.0, the Anneal
release binaries and the OS lived on NVMe. The worktrees, build outputs,
Cargo home and Anneal store lived on the HDD.

| Label | Storage path | What could cache file contents |
| --- | --- | --- |
| ext4 | ext4 on a disposable 7 GiB sparse ZFS volume, 16 KiB volume blocks, `primarycache=metadata` | Linux page cache |
| ZFS | Filesystem dataset with 128 KiB records and `primarycache=all` | ZFS adaptive replacement cache (ARC) |
| ZFS metadata only | Separate dataset with the same record size and `primarycache=metadata` | ARC retains metadata. File data can still be buffered during writes. |

All three used LZ4 compression and standard sync behavior underneath.
For a final control, **ext4 + ARC**, I enabled data caching on the temporary
volume only (the same ext4 filesystem with `primarycache=all`). This allows
ZFS to serve reads if Linux no longer has the data.
The ext4 case approximates a Linux guest's storage path without a hypervisor
or guest RAM limit. It gives Linux access to much more cache than ZFS has
in this setup. This is **not** a bare ext4 versus bare ZFS comparison.
Restricting ZFS to metadata is an extreme control. It cannot predict the
effect of tuning a smaller ARC or running under general memory pressure.

### Build workload

[The harness](../../scripts/bench-agents.py) ran the [ten-worktree Rust
workload](agents.md#workload) with a separate target for each agent.
First came native Cargo on ext4, then native Cargo and Anneal on ordinary
ZFS, Anneal on ext4, native Cargo on metadata-only ZFS, and finally native
Cargo on ext4 + ARC. The Anneal runs
used four shared action slots and four compiler slots with default procedural
macro tracking. All runs used debug builds with `CARGO_INCREMENTAL=0`.
Package downloads and the Anneal seed build were outside the timings.
Every agent had a distinct input and expected result. The harness checked
the executable after each build phase and required every library test to pass.
The unchanged Anneal build had to execute zero actions.

### Random-read workload

After the native Cargo test, the harness enumerated regular files in each
generated target, counted hard links once per tree, and allowed ten seconds
for writeback. Each of ten workers used a fixed seed to pick 128 aligned
16 KiB ranges uniformly over complete blocks. The 1,280 requests touch
20 MiB of data before accounting for duplicates and filesystem read
amplification. The entire corpus is larger than the ARC limit. The sampled
ranges readily fit in memory. The logical corpus size alone does not imply
ARC eviction. Compression can also reduce how much RAM ZFS needs.

Workers opened and closed each file per request, requested random-access
advice, and hashed the data. They reread their exact sequence immediately
and checked the hashes against the first pass. Request latency includes
open, advice, read and close. The different trees can have slightly different
files and offsets. Only **within** each tree is the replay identical.

For both ext4 runs there are two extra passes. Between the two pairs, the harness
called `fdatasync` and `POSIX_FADV_DONTNEED` on its generated files only.
Linux may ignore that request, so physical device counters matter. Advice
time is excluded. No host-wide cache flush was performed.

Whole-drive counters include unrelated activity and asynchronous writes.
Device busy time measures how long the disk had I/O outstanding. It does
not measure how long a particular process waited. The build rows also
record cgroup CPU, memory and I/O pressure, plus ZFS dataset counters.
The [counter notes](agents.md#interpreting-the-counters) explain attribution.

## Reproducing the test

Use the prerequisites and release build in [the agent benchmark](agents.md#reproduce).
Use empty scratch storage. Supply the actual physical drive name, the mounted
scratch path, and the matching ZFS objset statistics file. Check its
`dataset_name` first. On ext4 the objset must refer to the underlying ZFS
volume. Set `CARGO_HOME` inside scratch. Run the following for one storage
configuration at a time.

```bash
export CARGO_HOME="$scratch/home" RUSTC_WRAPPER='' CARGO_INCREMENTAL=0
unset CARGO_BUILD_JOBS CARGO_TARGET_DIR
common=(--scratch "$scratch" --device "$drive" --zfs-stats "$objset")
extra=()
# On ext4 only, use extra=(--evict-probe-files)
nice -n 15 ionice -c 3 python3 scripts/bench-agents.py cargo \
  "${common[@]}" --read-probe "${extra[@]}"
nice -n 15 ionice -c 3 python3 scripts/bench-agents.py 4 "${common[@]}"
```

The harness emits JSON Lines after each phase. The optional probe runs only
on native Cargo's targets. It measures file access, separate from the
compiler workload. It does not model editor behavior, a guest with a fixed
RAM allotment, swap, or simultaneous unrelated builds. The harness leaves
filesystem provisioning and cache policy to the operator.
