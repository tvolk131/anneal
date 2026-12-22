# RAM-backed sandboxes: Linux tmpfs and overlays, macOS feasibility

**Recommendation: do not make whole-tree RAM sandboxes a default. On Linux,
keep the immutable base + RAM overlay (`--overlay-src base --tmp-overlay`)
as the fast path, but bound it.** bwrap's `--tmp-overlay` upper has no size
limit, so a runaway action is stopped only by a cgroup OOM kill, or by host
memory if no cgroup limit applies. Treat RAM as a budgeted resource. Admit a
sandbox only if its expected writes, including whole-file copy-ups, fit the
budget. Otherwise use a disk upper. When a RAM sandbox fails with ENOSPC,
retry it on disk. Do not pursue a macOS RAM disk. On macOS, APFS
`clonefile` plus deferred deletion is the right path.

What the data supports, in this harness:

* **The gain comes from staging and teardown, not from execution.** The
  single-worker task reads 66 MiB, edits files, builds C and Rust, and
  drops the sandbox. It took 903 ms on the RAM overlay and 1,043 ms on a
  private disk copy (−13 %). Prepare fell from 147 to 34 ms and drop from
  62 to 5 ms. Compile time did not change measurably (482–518 ms C,
  266–300 ms Rust in every strategy), and neither did reads (warm page
  cache).
* **Only the overlay scales with writes rather than with tree size.** After
  the build, a whole-tree tmpfs held 79.9 MiB of RAM. The overlay held
  41.1 MiB, 32.6 MiB of which was **one copy-up of a 32 MiB file after a
  1-byte write**.
* **At 30 concurrent workers in a 768 MiB budget, the whole-tree tmpfs
  failed 6 of 90 workers.** All six were kernel OOM kills, with 297 ms of
  memory stall (PSI). The overlay finished 90 of 90 with no limit hits,
  141 MiB peak RAM and the lowest wall time (2,298 ms against 2,465 ms on
  disk).
* **A size cap fails fast and cleanly. A cgroup limit kills, and
  `memory.high` stalls.** A 96 MiB tmpfs cap returned ENOSPC in about
  60 ms. A 192 MiB cgroup limit killed the writer with SIGKILL (exit 137)
  at 184 MiB. `memory.high` = 128 MiB with no swap reached only
  143/160 MiB in 60 s, with 852 throttle events and no error.
* **Temp-only RAM (`/tmp` on tmpfs) showed no benefit** for this workload:
  1,094 ms against 1,043 ms single, and it was slower at 30 workers.
* **On macOS, staging is already cheap and deletion is the cost.** At 30
  workers, an APFS clone prepared in 187 ms (median) but took 1,409 ms to
  delete. No unprivileged, per-sandbox RAM filesystem was found. The
  candidates (`mount_tmpfs`, `hdiutil attach ram://`) are host-global
  mounts or devices and were not attempted.

Records: [157 records](history.zip "ZIP member virtualization-ram.jsonl"), [summary](history.zip "ZIP member virtualization-ram.json").
Harness: [`scripts/virtualization-ram/`](../../scripts/virtualization-ram/)
(`run.sh` → `bench.py` + `guest.py` in Docker, `macos.py` on the host,
`summarize.py` for the tables below).

## Setup and honesty notes

* **Linux:** a disposable Docker Desktop container on the same Apple M4 Pro
  host. Kernel 7.0.14-linuxkit, aarch64, 8 vCPUs. bubblewrap 0.11.2 (from
  the read-only Nix volume), gcc 12.2, rustc 1.100.1. The container ran with
  `--memory=1g --memory-swap=1g`, so it had no swap and pressure stayed
  inside it. Every worker ran in a cgroup under a 768 MiB `workers`
  parent with `memory.swap.max=0`. Every sandbox ran as uid 1000 through
  unprivileged bwrap. Scratch was an anonymous ext4 volume, removed with
  the container. It peaked at 84 MiB at exit and was capped by the harness
  at 1,800 MiB. tmpfs mounts and cgroups lived only in the container's
  namespaces. The end record shows no leftover mounts or cgroups, and the
  base trees' content digests were unchanged after every trial.
* **macOS:** macOS 27.2.1, APFS Data volume, system Python 3.9. Scratch
  lived under `target/virtualization/` and was removed at the end. Nothing
  was mounted or attached, and nothing ran under sudo.
* **The host was heavily shared and already under memory pressure.** The
  1-minute load average was 166 at the start and 380–400 during the macOS
  control. The macOS memory-pressure level was already 2 (warning) before
  the first run, with 4.87 GiB of swap in use. During the final Linux run,
  the level read 1 (normal) 25 times and 2 (warning) 9 times. **Swap use
  did not change** (4,867.81 MiB at the first and last sample). The Docker
  VM's `MemAvailable` never fell below 9.7 GiB of 11.7 GiB, and the VM's
  swap stayed untouched. The study cannot attribute changes in the
  pressure level. The bound it does show: the study could not use more
  than the container's 1 GiB. Absolute times are inflated and noisy, so
  rely on ratios within a platform, not across platforms.
* **The page cache was warm.** Dropping caches is VM-global, so the study
  did not do it. Reads therefore do not show any cold-disk benefit of RAM.
* Linux single-worker cells are medians of 5 reps, with strategy order
  rotated. Concurrency cells are medians over 3 reps. macOS single cells
  use 4 reps and concurrency cells 2. Times are in milliseconds.

### Fixtures and task

The same deterministic generator ([`fixture.py`](../../scripts/virtualization-ram/fixture.py))
feeds both platforms:

* **single:** 4,047 files, 66 MiB: 4,000 filler files across 80
  directories, one 32 MiB blob, a C project (16 units, `main.c` and a
  Makefile), a 6-module Rust crate with no dependencies, and 20 relative symlinks. Files
  are read-only (0444/0555), as Anneal's store materializes them.
* **conc:** 831 files, 10.6 MiB: 800 filler files, a 4 MiB blob, a C project with 8 units
  and 20 symlinks.

Each sandbox ([`guest.py`](../../scripts/virtualization-ram/guest.py))
runs these phases:

1. Read every byte.
2. `chmod u+w` and append 4 KiB to 1 % of the files, create 1 % new files
   and delete 0.5 %.
3. `chmod` the blob and write 1 byte into it.
4. Write a temp file in `$TMPDIR` and delete it: 16 MiB for single, 8 MiB
   for conc.
5. `make` the C project and run the binary. The output was checked and was
   identical in every trial.
6. For single only, `cargo build --offline` the crate.

### Strategies (Linux)

| Strategy | Mounts | Where writes go | How it is dropped |
| --- | --- | --- | --- |
| disk-private | `cp -a base` to ext4, then `--bind` | disk | `chmod -R u+w && rm -rf` |
| tmpfs-whole | `--size cap --tmpfs /work`, then `cp -a` inside the sandbox | RAM, whole tree | sandbox exit |
| overlay-ram | `--overlay-src base --tmp-overlay /work` | RAM, writes and copy-ups only, **no size cap** | sandbox exit |
| overlay-ram-bounded | `--overlay` upper on a size-capped tmpfs the scheduler mounted | RAM, capped | `umount` |
| temp-only-ram | disk-private + `--size cap --tmpfs /tmp` | disk; `$TMPDIR` in RAM | `rm -rf` |
| overlay-disk-upper (control) | `--overlay` with the upper on ext4 | disk, writes and copy-ups only | `rm -rf` |

## Results: one worker (Linux, and the macOS APFS control)

| Platform | Strategy | OK | Prepare | Read | Small writes | Blob copy-up | Temp churn | C build | Rust build | Drop | **Total** |
| --- | --- | :-: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| linux | disk-private | 5/5 | 147 | 39 | 2 | 0 | 34 | 518 | 276 | 62 | **1,043** |
| linux | tmpfs-whole | 5/5 | 128 | 37 | 1 | 0 | 31 | 508 | 271 | 5 | **971** |
| linux | **overlay-ram** | 5/5 | 34 | 46 | 2 | 9 | 31 | 485 | 294 | 5 | **903** |
| linux | temp-only-ram | 5/5 | 146 | 35 | 1 | 0 | 30 | 495 | 300 | 59 | **1,094** |
| linux | overlay-ram-bounded | 5/5 | 31 | 46 | 2 | 10 | 29 | 482 | 271 | 15 | **893** |
| linux | overlay-disk-upper | 5/5 | 35 | 58 | 134 | 18 | 29 | 510 | 266 | 28 | **1,118** |
| macos | apfs-clone | 4/4 | 94 | 1,604 | 24 | 1 | 51 | 1,070 | 606 | 892 | **4,688** |
| macos | apfs-copy | 4/4 | 2,722 | 1,026 | 18 | 0 | 44 | 862 | 517 | 638 | **5,931** |

"Prepare" covers the host-side copy or mount, bwrap launch, and any copy
inside the sandbox. "Drop" runs from the guest's last instruction to the
end of cleanup, so it includes bwrap's exit. The macOS rows ran on a host
with load 380–400, so compare them only with each other.

Memory charged to the sandbox's cgroup is the tmpfs `shmem` counter in
MiB. The disk footprint is `du` of the private directory or upper.

| Strategy | RAM after prepare | after writes | after build | still charged when `wait()` returned | Disk footprint | cgroup peak (incl. page cache) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| disk-private | 0 | 0 | 0 | 0 | 80.3 | 206 |
| tmpfs-whole | 71.3 | 71.4 | 79.9 | 79.9 | — | 202 |
| overlay-ram | 0 | 32.6 | 41.1 | 41.1 | — | 163 |
| overlay-ram-bounded | 0 | 32.6 | 41.1 | 41.1 (until `umount`) | — | 163 |
| temp-only-ram | 0 | 0 | 0 | 0 | 80.3 | 205 |
| overlay-disk-upper | 0 | 0 | 0 | 0 | 41.4 | 164 |

What the two tables show:

* **Write amplification is set by copy-up, not by bytes written.** The task
  wrote 16.3 MiB logically: 0.3 MiB of edits and new files, 1 byte into
  the blob, and 16 MiB of temp data that it deleted again. The overlay
  then held 32.6 MiB after the writes, because overlayfs copies the
  **whole** 32 MiB blob on the first `chmod` or write. A whole-tree tmpfs
  pays for the full tree (71.3 MiB) before the task writes anything.
* **Copy-up to a disk upper is slow:** 134 ms for about 40 small-file
  copy-ups and 18 ms for the blob, against 2 ms and 9 ms in RAM. The likely
  cause is overlayfs syncing copied-up files. That matches the
  [earlier Linux study](architecture-linux.md), which preferred the RAM
  upper.
* **RAM is not always returned when the sandbox exits.** When `wait()` on
  bwrap returned, 37–80 MiB was usually still charged for tmpfs-whole and
  overlay-ram. One development run read 0 for tmpfs-whole. Every later read
  of the run's cgroup, taken after cleanup, found 0. A scheduler should
  re-read usage rather than credit the budget back at exit. The bounded
  variant holds its memory until the scheduler unmounts it.
* **`memory.current` and `memory.peak` overstate the RAM in use.** They
  include reclaimable page cache. disk-private peaked at the same ~205 MiB
  as tmpfs-whole while holding 0 MiB in tmpfs.

## Results: 1, 5, 15 and 30 simultaneous workers

Each worker runs the full conc task. Linux workers share a 768 MiB cgroup
budget with no swap. "Limit hits" is the `memory.events max` delta per
rep. These events reclaim page cache and are not failures.

| Platform | Workers | Strategy | OK | Wall | Prepare | Build | Drop | cgroup peak MiB | RAM (shmem) peak MiB | Limit hits per rep | OOM kills | PSI some, ms |
| --- | ---: | --- | :-: | ---: | ---: | ---: | ---: | ---: | ---: | --- | ---: | ---: |
| linux | 1 | disk-private | 3/3 | 482 | 68 | 361 | 25 | 32 | 0 | 0, 0, 0 | 0 | 0 |
| linux | 1 | overlay-ram | 3/3 | 453 | 29 | 380 | 7 | 23 | 4 | 0, 0, 0 | 0 | 0 |
| linux | 1 | temp-only-ram | 3/3 | 582 | 78 | 442 | 25 | 32 | 0 | 0, 0, 0 | 0 | 0 |
| linux | 1 | tmpfs-whole | 3/3 | 492 | 53 | 403 | 6 | 31 | 12 | 0, 0, 0 | 0 | 0 |
| linux | 5 | disk-private | 15/15 | 614 | 73 | 475 | 27 | 153 | 0 | 0, 0, 0 | 0 | 0 |
| linux | 5 | overlay-ram | 15/15 | 504 | 47 | 392 | 5 | 111 | 21 | 0, 0, 0 | 0 | 0 |
| linux | 5 | temp-only-ram | 15/15 | 596 | 74 | 435 | 31 | 155 | 9 | 0, 0, 0 | 0 | 0 |
| linux | 5 | tmpfs-whole | 15/15 | 529 | 68 | 408 | 5 | 150 | 64 | 0, 0, 0 | 0 | 0 |
| linux | 15 | disk-private | 45/45 | 1,235 | 124 | 878 | 34 | 436 | 0 | 0, 0, 0 | 0 | 0.3 |
| linux | 15 | overlay-ram | 45/45 | 1,148 | 56 | 851 | 8 | 315 | 73 | 0, 0, 0 | 0 | 0 |
| linux | 15 | temp-only-ram | 45/45 | 1,200 | 167 | 890 | 33 | 445 | 9 | 0, 0, 0 | 0 | 0.1 |
| linux | 15 | tmpfs-whole | 45/45 | 1,135 | 118 | 830 | 9 | 432 | 179 | 0, 0, 0 | 0 | 0 |
| linux | 30 | disk-private | 90/90 | 2,465 | 301 | 1,715 | 67 | 769 | 0 | 455, 408, 481 | 0 | 19.5 |
| linux | 30 | **overlay-ram** | **90/90** | **2,298** | 157 | 1,640 | 15 | 602 | 141 | 0, 0, 0 | 0 | 0 |
| linux | 30 | temp-only-ram | 90/90 | 2,564 | 211 | 1,911 | 71 | 769 | 18 | 481, 500, 531 | 0 | 50.1 |
| linux | 30 | tmpfs-whole | **84/90** | 2,553 | 217 | 1,991 | 12 | 769 | 374 | 3,826, 354, 2,211 | **6** | **296.7** |
| macos | 1 | apfs-clone | 2/2 | 1,475 | 16 | 860 | 152 | — | — | — | — | — |
| macos | 1 | apfs-copy | 2/2 | 1,938 | 569 | 745 | 272 | — | — | — | — | — |
| macos | 5 | apfs-clone | 10/10 | 1,632 | 45 | 861 | 250 | — | — | — | — | — |
| macos | 5 | apfs-copy | 10/10 | 2,606 | 813 | 939 | 367 | — | — | — | — | — |
| macos | 15 | apfs-clone | 30/30 | 3,082 | 127 | 1,313 | 682 | — | — | — | — | — |
| macos | 15 | apfs-copy | 30/30 | 4,431 | 1,824 | 1,135 | 704 | — | — | — | — | — |
| macos | 30 | apfs-clone | 60/60 | 5,634 | 187 | 2,047 | 1,409 | — | — | — | — | — |
| macos | 30 | apfs-copy | 60/60 | 9,441 | 3,961 | 1,843 | 1,993 | — | — | — | — | — |

* **The CPU-bound build dominates wall time at every level.** RAM staging
  (overlay) saves 6–18 % of wall time against disk-private here, not
  multiples.
* **The whole-tree tmpfs holds 11.9 MiB of RAM per worker after its
  writes, against 4.1 MiB for the overlay.** Most of that 11.9 MiB is the
  copied tree. At 30 workers it reached 374 MiB of unreclaimable `shmem`.
  The rest of the budget was compiler memory and cache, and 6 workers were
  OOM-killed. The same task on the overlay peaked at 141 MiB of RAM and
  never hit the limit.
* **Disk-private and temp-only-ram also filled the budget at 30 workers**
  (769 MiB peak, 400–530 limit hits per rep). That memory was page cache,
  which the kernel reclaimed without failures. temp-only-ram stalled the
  most among the strategies that never failed (50 ms PSI).
* **On macOS**, cloning keeps prepare near-constant per worker (187 ms at
  30), while a full copy grows to 3,961 ms. Deletion grows with the
  number of workers for both (1.4–2.0 s at 30). This matches the
  [APFS study](architecture-macos.md): a `clonefile` of a 20,000-file tree
  took 0.18 s, and `rm -rf` took 1.6–2.7 s.

## Memory exhaustion and fallback (Linux)

Each case writes 1 MiB chunks into one sandbox inside its own cgroup, with
`memory.swap.max=0` in every case. Times are from launch to exit.

| Case | Requested | Reached | Outcome | Time | RAM still charged after exit |
| --- | ---: | ---: | --- | ---: | ---: |
| `--size 96M --tmpfs` (bwrap, unprivileged), cgroup 192 MiB | 160 MiB | 96 MiB | **ENOSPC**, process survives | 0.07 s | 96 MiB |
| overlay upper on a 96 MiB tmpfs, cgroup 192 MiB | 160 MiB | 96 MiB | **ENOSPC** | 0.07 s | 96 MiB until `umount` |
| overlay upper on a 24 MiB tmpfs; `chmod` of the 32 MiB lower blob | 1 MiB | 0 | **ENOSPC on `chmod`** (copy-up) | 0.05 s | 0 |
| `--tmp-overlay` (no cap possible), cgroup 192 MiB | 320 MiB | 184 MiB | **SIGKILL (exit 137), 1 OOM kill** | 0.09 s | 185 MiB |
| `--tmpfs` without `--size`, cgroup 192 MiB | 320 MiB | 184 MiB | **SIGKILL (exit 137), 1 OOM kill** | 0.09 s | 178 MiB |
| `--tmpfs` without `--size`, `memory.high` 128 MiB, `memory.max` 192 MiB | 160 MiB | 143 MiB | **stalled**: 852 throttle events, killed by the harness at 60 s | 60 s | 144 MiB |
| disk control, cgroup 192 MiB | 320 MiB | 320 MiB | completes | 0.24 s | 0 |
| disk control + `fsync` every 16 MiB | 320 MiB | 320 MiB | completes | 1.18 s | 0 |

In every case the container and the orchestrator survived. The kills
stayed inside each case's own cgroup. In one development run, which is not
in the records, the disk control was also OOM-killed at 180 MiB. Under a
tight no-swap limit, even a disk-backed writer can die if dirty pages
outrun writeback. Do not read the disk row as a guarantee.

**ENOSPC first, disk second** (3 reps, `tmpfs-whole`, 96 MiB cap): the task
copies the 66 MiB tree and then writes a 128 MiB artifact. It hit ENOSPC
after 24 MiB, and the failed RAM attempt took 0.28–0.38 s. The same job on
disk then took 0.34–0.43 s and succeeded every time. A failed RAM attempt
therefore costs about one extra run, so admission should reject sandboxes
that are likely to overflow rather than rely on retries.

## macOS RAM disk feasibility (read-only probes)

| Probe | Result |
| --- | --- |
| `/sbin/mount_tmpfs` | present; `usage: mount_tmpfs [-o options] [-i \| -e] [-n max_nodes] [-s max_mem_size] [special] <directory>` |
| Existing tmpfs mounts | none |
| `/dev/shm` | absent |
| `hdiutil` | present |
| Process runs as root | no |

**Not attempted:** `mount_tmpfs`, which needs mount privileges, and a mount
is a host change. Also not attempted: `hdiutil attach -nomount ram://…` +
`newfs_apfs`/`diskutil`, which attaches a host-global block device. Either
would give a RAM filesystem, but not one Anneal can use safely per sandbox:

* It is **host-global**. It shows up in `mount`/`diskutil` and Finder, and
  every process can see it.
* It is **not tied to the sandbox's lifetime**. A crash leaves the device
  or mount and its memory behind until someone detaches it. On Linux, a
  bwrap tmpfs dies with its mount namespace.
* It **needs privileges** (`mount_tmpfs`) or device management (`hdiutil`)
  that Anneal's unprivileged model avoids.

The study did not measure whether an attached RAM disk would make
deletion cheaper, or how it would interact with Seatbelt or macOS memory
compression. With no RAM disk available, the APFS evidence points
elsewhere. Clones already make staging near-free. Teardown remains the
cost, so the macOS lever is **rename-aside plus a background reaper**, as
the APFS study found, not RAM.

## Recommendations for production integration

The [Linux executor](virtualization-linux.md) exposes a temporary overlay
for explicitly opted-in actions. The memory controls below remain proposals.

1. **Keep the overlay layout, and add a RAM budget to it.** The
   base + delta + `--tmp-overlay` layout from
   [architecture-linux.md](architecture-linux.md) is already the fastest
   option here and the only RAM form whose footprint follows writes.
   bwrap 0.11.2 `--size` applies only to `--tmpfs`, so **`--tmp-overlay`
   cannot be capped by bwrap itself.**
2. **Use a bounded upper so overflow ends in ENOSPC instead of a kill.**
   Two options, in order of preference:
   * (a) Put the overlay upper (`--overlay up wk`) on a size-capped tmpfs
     that the scheduler owns. Measured here with a root-mounted tmpfs. A
     user-owned tmpfs such as `$XDG_RUNTIME_DIR` (logind caps it at 10 %
     of RAM by default) is a candidate but **was not tested**.
   * (b) Run each sandbox in a cgroup with `memory.max` (for example
     `systemd-run --user --scope -p MemoryMax=…` where delegation exists),
     and treat exit 137 together with a `memory.events oom_kill` increment
     as "RAM exhausted, retry on disk".
   **Never use `memory.high` alone as backpressure for tmpfs without
   swap.** It stalls the sandbox instead of failing it.
3. **Admission estimate:** `expected_new_bytes + temp_bytes + Σ size(lower
   files the action may write or chmod)`. Copy-up is whole-file. Even a
   `chmod` of a large input copies it, and a `chmod` of a 32 MiB file
   failed a 24 MiB cap. Send actions that touch large inputs, or whose
   output size is unknown and large, to a **disk upper**.
4. **Budget and pressure probes before choosing RAM:**
   * `bwrap --overlay-src … --tmp-overlay` works unprivileged (probe
     `tmp_overlay_unprivileged`; needs bwrap ≥ 0.9, and Debian bookworm's
     0.8.0 lacks it).
   * `--size` works on `--tmpfs` (probe `tmpfs_size_unprivileged`).
   * The budget is the smallest of: the configured cap, a fraction of
     `MemAvailable`, and the enclosing cgroup's `memory.max − memory.current`.
   * Count RAM use with `memory.stat shmem`, not `memory.current`, which
     includes reclaimable cache.
   * Stop admitting RAM sandboxes while `memory.pressure` `some avg10` is
     elevated.
   * Do not credit memory back when `wait()` returns. Re-read `shmem`.
5. **Default to no whole-tree tmpfs and no temp-only RAM.** Neither helped
   this workload. The whole-tree tmpfs was the only strategy to fail under
   concurrency.
6. **macOS: no RAM disk.** Keep APFS `clonefile` staging and move deletion
   off the critical path.

## Limits

* One fixture shape, one host, one run per platform, on a heavily loaded
  machine inside Docker Desktop's VM. The results come from Linux 7.0
  linuxkit and bwrap 0.11.2. Other kernels, overlayfs options (`volatile`,
  `metacopy`) and distributions were not tested.
* The page cache was warm and the builds were small and CPU-bound. A cold
  cache or an I/O-heavy action could favor RAM more than this study shows.
* The study did not measure real host memory pressure. It ran a bounded
  workload and observed that the host's swap stayed flat. Pressure
  happened only inside the container's own limits.
