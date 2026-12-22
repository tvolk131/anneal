# macOS confidence: compiler paths, template validation, reclamation

**Two small changes landed, each backed by paired measurements. Sandbox
reclamation now splits each retired tree over two threads, using only
descriptor-relative operations. This cut the median removal time of a
20k-entry clone by 29% for a Cargo-shaped tree and by 15–21% for an
npm-shaped tree. The template seal walk now reads each directory through
its own descriptor. Seal-walk CPU fell 22%, and the digest is unchanged.**
Two larger wins need executor and store changes outside these files. They
are described in `target/confidence/macos-request.md`:

* Stable, leased macOS sandbox paths would let unchanged workspace crates hit
  the compiler cache. Today they miss on every run.
* Durable deferred reclamation would remove an exit wait of about 2 s per
  20k-file action.

Raw rows: [confidence-macos.jsonl](history.zip). Scripts:
[`scripts/confidence-macos/`](../../scripts/confidence-macos/).

## Setup and honesty notes

* Host: Apple M4 Pro, 14 CPUs, APFS Data volume (94% full, 54 GiB free),
  2026-12-17. **The host was heavily shared. The one-minute load average
  ranged from 145 to 390** while other workers benchmarked. Absolute times
  are inflated and noisy, so every comparison here is paired and alternated
  within one process. CPU time is reported where it is steadier than wall
  time.
* Rust comparisons are debug test builds (`sha2` is optimized in dev). They
  ran as temporary `#[ignore]` tests that were removed afterward. Their
  output rows are in the JSONL. CLI pilots used the baseline release
  binary `target/virtualization/guarded/anneal`. No candidate binary was
  built. The final release benchmarks belong to the integrator.
* Scratch stayed under `target/confidence/macos` (peak 314 MiB) and has been
  removed. No mounts, services or background processes were left behind.

## 1. Compiler hits need a stable path, not a normalized key

`compiler_paths.py` builds a three-crate workspace with no registry
dependencies (`base` ← `mid` ← `app`). It then runs one unit-test selector
over a short sequence of edits in a single checkout. An oracle token in the
test catches stale outputs.

| Step | What changed | Test cache | rustc hits / misses / stores |
| --- | --- | --- | --- |
| cold | – | executed | 0 / 2 / 0 |
| test-edit | `app` test body only | executed | **0 / 2 / 0** |
| repeat | nothing | action-cache hit | 0 / 0 / 0 |
| mid-edit | `mid` | executed | 0 / 2 / 0 |

Both `base` and `mid` are unchanged at `test-edit` and still miss. They
also store nothing. On Darwin, a workspace unit's key hashes the live
sandbox path (`bound`). That path is `<key16>-<pid>-<nonce>`, which never
recurs, so the parent declines the lookup. Normalizing the path in the key
would be unsound, because outputs and macro inputs can embed it. The sound
fix is to make the path recur: lease a per-family sandbox name (one lane per
concurrent member) under the workspace lock, and treat that root as
non-transient. A hit still requires the identical literal path. The request
file has the design and the check to run after integration.

## 2. Template validation: one cheaper walk, no weaker check

Stage costs of one template use on a 24k-entry tree (debug build, medians of
7 runs, load about 145):

| Clone (`fclonefileat`) | Seal walk | Fix-up | Removal |
| ---: | ---: | ---: | ---: |
| 624 ms | 459 ms | 241 ms | **2,193 ms** |

The seal walk spends most of its time per directory, not per entry. On a
flat 20k directory it took about 5 µs per entry. A 2k-directory tree cost
60–75 µs per directory. Three ways to read the same metadata, checked to
produce identical checksums (C, 12 alternating runs on 24,202 entries):

| Method | Wall ms | CPU ms |
| --- | ---: | ---: |
| `readdir` through a second descriptor + `fstatat` (as before) | 419 | 285 |
| `readdir` through the directory's own descriptor + `fstatat` | 356 | **230** |
| `getattrlistbulk` | 321 | 239 |

Rust's `Dir::read_from` calls `fcntl` and opens and closes a second
descriptor for every directory. The walk now uses `Dir::new` and runs its
`*at` calls on `dir.fd()`. The fields, order and digest are the same, so
existing templates stay valid. In the paired Rust comparison the digests
were identical and median CPU went from 250.8 to 196.4 ms (**−22%, 11/11
pairs**). Median wall time went from 667 to 573 ms (−14%), but only 6 of 11
pairs were faster at load 370.

`getattrlistbulk` was declined. It saves about as much, but needs unsafe
buffer parsing. It would also need a seal format change: APFS reports a
directory's `st_nlink` as 2 + its entry count, while `ATTR_DIR_LINKCOUNT`
returns 1. That change would rebuild every template once. Skipping or
sampling the walk is not sound. An unprivileged write is visible only as a
per-inode ctime or inode change, and nothing cheaper reports it without a
host service.

## 3. Reclamation: split each tree over two threads

APFS deletion is bound by per-inode metadata work. Removing four 5.5k-entry
clones with whole clones spread over threads (C, 5 runs, load about 170)
gave these results:

| Threads | Wall ms (median) | CPU ms |
| ---: | ---: | ---: |
| 1 | 2,437 | 1,664 |
| 2 | 1,424 | 1,669 |
| 4 | 1,330 | 1,772 |

Two threads are about 1.7× faster for the same CPU. Four add little.
`reclaim.rs` now splits one retired tree breadth-first, at most 4 levels
deep, until it has at least 8 subtrees. It removes them with two threads,
then runs the existing resilient remover on whatever is left. Each split
step opens or unlinks one name relative to an `O_NOFOLLOW` descriptor, so a
directory swapped for a link is never traversed. Directories with mode 0555
or 000 and `uchg` files fall through to the resilient pass. The remover
holds at most about 60 descriptors.

Paired clones of 24k-entry trees, alternating within each run (debug, load
250–390):

| Shape | Serial ms | Split ms | Change | Pairs faster |
| --- | ---: | ---: | ---: | ---: |
| npm (`node_modules/pkgN/lib/*`) | 1,552 | 1,327 | −15% | 5/6 |
| npm, earlier run | 2,211 | 1,743 | −21% | 4/5 |
| Cargo (`target/debug/{deps,build,incremental}`) | 1,089 | 774 | **−29%** | 6/6 |

These pairs ran with a threshold of 16 subtrees and a recursion depth of 64.
The threshold was then lowered to 8 and the depth to 16, to cap descriptor
use under macOS's default limit of 256. Both fixture shapes split to the
same frontier either way: hundreds of `pkgN`, or the children of
`deps/build/incremental`. They also stay under 16 levels deep. The first
draft split only one level deep. Cargo-shaped trees did not
improve (+6%) because `target/debug` stayed whole. That run led to the
breadth-first split.

## 4. CLI pilots: exit wait, interruption, concurrency (baseline binary)

`reclaim_pilot.py` reuses the [virtualization-perf](virtualization-perf.md)
fixture. A cached genrule produces N files, and an uncacheable consumer reads
16 of them.

| N | CLI wall (median of 3) | Action total | Materialize | Teardown |
| ---: | ---: | ---: | ---: | ---: |
| 20,000 | 2,697 ms | 464 ms | 420 ms | 0.3 ms |

About 2 s of every such command is the exit join on the reclaimer.

| Interruption at the first `.retired-*` | Result |
| --- | --- |
| SIGKILL | Left 20,223 entries in `sandboxes/.retired-*`. The next run was correct, left nothing, and took 4,147 ms (about +1.5 s for synchronous boot recovery). |
| SIGTERM | The CLI finished cleanly with exit 0 and left nothing. The next run took 2,651 ms. |

A SIGKILL during a template build (test
`interrupted_template_build_recovers_on_next_use`) left only a `.tmp-*`
stage. The next use rebuilt the template in 5.2 s, without waiting on the
dead producer's 30 s claim, and matched the control. Exclusive GC then
removed the stage.

Concurrency: in one race, two workspaces sharing one store hit the same new
tree at once. In the other, two consumers ran in the same workspace and
serialized on the lock. Both outputs were correct in both races. The first
race published exactly one template with no `.tmp-` or `.stale-` debris and
left no transient entries. All 20,003 store objects hashed to their names.

Endurance (test `repeated_clones_leave_no_descriptors_debris_or_template_drift`):
64 clones cycled through all four writable/fresh modes, with writes into
the writable clones. The process ended with the same descriptor count.
There were no `.anneal-umask-*` probes or other debris. The template was
stat-identical, including ctime, before and after. Every clone reused the
template. The median clone time was 47 ms in the first quarter and 35 ms in
the last.

Pressure: low free space takes the existing inline path, which also uses
the split remover. The unit test covers it. Disk exhaustion itself was not
simulated, because that would require filling the shared volume or
mounting an image. Every result above was obtained at load averages of
145–390, and correctness held throughout.

## Not done here

* Durable deferral of the exit wait. Deferring the join alone only moves
  the cost to the next lock, as the SIGKILL row shows. The saving requires
  `recover()` to keep `.retired-*` and the executor to adopt them in the
  background. See the request file.
* Stable sandbox paths. These live in `executor.rs`. See the request file.
* Release-build and quiet-host numbers. These will come from the
  integrator's final benchmarks.

## Reproduce

```sh
nix develop "$PWD/target/virtualization/dev-profile" --command \
  python3 -I scripts/confidence-macos/compiler_paths.py \
  --anneal target/virtualization/guarded/anneal \
  --scratch target/confidence/macos/compiler --out OUT.jsonl
nix develop "$PWD/target/virtualization/dev-profile" --command \
  python3 -I scripts/confidence-macos/reclaim_pilot.py \
  --anneal target/virtualization/guarded/anneal \
  --scratch target/confidence/macos/reclaim --out OUT.jsonl --files 20000
clang -O2 -o walkbench scripts/confidence-macos/walkbench.c && ./walkbench TREE 12
clang -O2 -o rmbench scripts/confidence-macos/rmbench.c && ./rmbench SCRATCH 5000 4 5
cargo test -p anneal-store --test confidence_macos -- --nocapture
```
