# Linux sandbox staging: read-only inputs plus a disposable writable layer

> This study describes the original per-file implementation. A separate
> 3,200-input Anneal action reproduced the argument limit. The integrated
> executor groups eligible read-only directories for oversized actions.
> [Integration results](architecture.md) cover the regression test and limits.

**Recommendation: replace per-file `--ro-bind` staging with one immutable
base view plus a small per-action delta layer, mounted with bubblewrap's
`--overlay-src base --overlay-src delta --tmp-overlay`.** Fall back to a
single `--ro-bind` of a republished view when overlays are unavailable.
Reject hardlinked writable trees and per-file binds.

The current sealed Linux shape binds each non-tree read-only input on its
own (`crates/anneal-exec/src/sandbox.rs:646`). In this harness that shape
**grows quadratically and hits a hard limit at about 3,000 files**:

* 1,000 binds cost 0.78 s per launch, 2,000 cost 3.1 s and 2,900 cost 6.6 s.
* bwrap 0.11.2 refuses more than 9,000 arguments: `Exceeded maximum number
  of arguments 9000`. At three arguments per bind, that caps a sandbox at
  about 2,990 file inputs, even when the arguments go through `--args FD`.
* On plain argv, a 20,000-file action fails with `E2BIG` (4.2 MB).

The 0.78–6.6 s launch costs and the 9,000-argument cap were measured in
this harness, with paths shaped like Anneal's. That production actions
emit these binds is inferred from the code and was not run through
Anneal itself.

The overlay delta stages an edited 20,000-file tree in **17.6 ms**
(median, small edit). Republishing a view costs 771–777 ms, a full
private copy 1,196 ms, and per-file binds fail outright at this size.

## Results

All 160 timed trials ran as uid 1000 on Linux 7.0.14 (arm64, 8 CPUs) in
Docker Desktop, with bubblewrap 0.11.2 from the Nix volume. Scratch space
was a real ext4 volume and the page cache was warm. Each cell is the median
of 5 runs, interleaved across strategies. Times are in milliseconds.
"Total" is prepare + launch + teardown. The edits are:

* **Small:** about 18 changed paths: modified, deleted and added files; a new
  directory; a removed directory; a mode change; and symlinks retargeted,
  added, deleted, turned into a file and made from a file.
* **Medium:** about 330 changed paths, roughly 1.5% of the tree.

| Files | Edit | Strategy | Prepare | Launch | Teardown | **Total** | Guest full read | View exact |
| ---: | --- | --- | ---: | ---: | ---: | ---: | ---: | :---: |
| 2,000 | small | copy | 100 | 6 | 17 | **121** | 27 | 5/5 |
| 2,000 | small | hardlink-rw | 64 | 6 | 11 | **83** | 26 | 5/5 |
| 2,000 | small | hardlink + per-file ro-bind (today) | 68 | 3,475 | 13 | **3,581** | 25 | 5/5 |
| 2,000 | small | private reuse + per-file ro-bind | 7 | 3,405 | 0 | **3,411** | 28 | 5/5 |
| 2,000 | small | republish + single ro-bind | 64 | 5 | 11 | **82** | 22 | 5/5 |
| 2,000 | small | republish + tmp overlay | 72 | 5 | 14 | **91** | 36 | 5/5 |
| 2,000 | small | **base + delta + tmp overlay** | 7 | 7 | 1 | **15** | 34 | 5/5 |
| 2,000 | small | base + delta + disk upper | 9 | 7 | 1 | **16** | 43 | 5/5 |
| 20,000 | small | copy | 986 | 7 | 162 | **1,196** | 232 | 5/5 |
| 20,000 | small | hardlink-rw | 651 | 7 | 108 | **767** | 249 | 5/5 |
| 20,000 | small | hardlink + per-file ro-bind (today) | — | — | — | **fails** | — | 0/5, argument cap |
| 20,000 | small | private reuse + per-file ro-bind | — | — | — | **fails** | — | 0/5, argument cap |
| 20,000 | small | republish + single ro-bind | 656 | 6 | 113 | **771** | 213 | 5/5 |
| 20,000 | small | republish + tmp overlay | 651 | 6 | 109 | **777** | 290 | 5/5 |
| 20,000 | small | **base + delta + tmp overlay** | 10 | 6 | 2 | **18** | 297 | 5/5 |
| 20,000 | small | base + delta + disk upper | 11 | 207 | 1 | **221** | 327 | 5/5 |
| 20,000 | medium | copy | 968 | 8 | 145 | **1,117** | 212 | 5/5 |
| 20,000 | medium | republish + single ro-bind | 696 | 7 | 108 | **814** | 244 | 5/5 |
| 20,000 | medium | republish + tmp overlay | 657 | 6 | 105 | **782** | 288 | 5/5 |
| 20,000 | medium | **base + delta + tmp overlay** | 111 | 6 | 12 | **129** | 295 | 5/5 |
| 20,000 | medium | base + delta + disk upper | 118 | 7 | 11 | **136** | 366 | 5/5 |

The 2,000-file medium rows follow the same order. The full table is in
the [223 records](history.zip "ZIP member architecture-linux.jsonl").

The true costs and the cases with a hard limit are:

* **Per-file binds have a hard limit, not just a cost.** In bwrap, the
  per-bind cost rises from 0.23 ms at 250 binds to 2.3 ms at 2,900.
  The 9,000-argument cap then ends it.
* **The delta grows with the edit, not the tree.** Building it costs about
  0.33 ms per changed path in this Python harness; republishing costs about
  0.033 ms per tree entry. The two break even near 10% of the tree, so
  rebase the base view well before that point (for example at 5%).
* **Overlay reads cost more.** Hashing every file in the guest took 20–35%
  longer through an overlay at 20,000 files (290–297 ms against 213–249 ms
  for bind mounts). Tests that read only their own files will see far less.
* **Disk uppers have unexplained spikes.** Three of five small 20,000-file
  launches with a persistent ext4 upper took 207–274 ms; the other runs took
  4–11 ms. One possible cause is overlay syncing the disk upper on unmount,
  which bwrap cannot disable with `volatile`. This was not isolated. The
  parent session was also using Docker at the time.
* **Reflink copies were not measured.** `cp --reflink=always` fails on ext4.
  Without a copy-on-write filesystem, a private copy pays the full 1.0 s
  copy and 0.15 s removal at 20,000 files.

## Guards

Each strategy got a fresh 600-file store. The guest, running as the
sandbox user, tried 11 mutations. Afterwards the host checked the
published base view and re-hashed every CAS blob.

| Strategy | Inputs intact | Write in place | chmod, then write | Hardlink, then write | Same size, restored mtime | Rename directory | Create file |
| --- | :---: | --- | --- | --- | --- | --- | --- |
| copy | yes | EACCES | private | EACCES | private | private | private |
| hardlink-rw | **no: 2 corrupt blobs** | EACCES | **CAS** | EACCES | **CAS** | ok | ok |
| per-file ro-bind | yes | EACCES | EROFS | EXDEV | EROFS | ok | ok |
| republish + single ro-bind | yes | EACCES | EROFS | EROFS | EROFS | EROFS | EROFS |
| overlays (all three) | yes | EACCES | copy-up | EACCES | copy-up | **EXDEV** | upper |

* **hardlink-rw is unsafe.** `chmod` succeeds inside the user namespace, so
  the guest writes straight through to the shared CAS inode.
* **Overlays keep inputs intact.** Every write lands in the disposable upper
  layer. Forged `user.overlay.*` xattrs also stay in the upper and vanish
  with it. Never reuse an upper.
* **Overlays cannot rename directories.** Unprivileged overlays have no
  `redirect_dir`, so renaming a directory inside the tree fails with
  `EXDEV`. `mv` falls back to copying; `std::fs::rename` does not. This is
  the main semantic gap. Renames inside `TMPDIR` and output directories are
  unaffected.
* **The private reuse directory gets polluted.** A guest can create files
  in it, so the next reuse must detect drift and recopy everything. Its
  production inventory also accepts only regular files with
  `nlink == 1`, so it cannot hold symlinks at all.

## Failures and teardown

Each strategy was run with four failure modes:

* **Guest exits 3:** bwrap returned 3.
* **Guest sends itself SIGKILL:** bwrap returned 137.
* **Host sends bwrap SIGKILL:** bwrap returned −9.
* **Host kills bwrap's supervisor (abandon):** bwrap returned −9.

In all 32 runs, `--die-with-parent` left **0 stray processes and 0 leaked
host mounts**, the base view was unchanged, and a later sweep left no
residue.

* **A temporary overlay needs no teardown at all.** It and its tmpfs upper
  vanish with the namespace.
* **A persistent upper leaves a mode-000 `work/work` directory.** A plain
  `remove_dir_all` fails with `EACCES` (in every disk-upper run). Recovery
  must `chmod` it first.

## Capability limits (probed as uid 1000)

| Capability | Result |
| --- | --- |
| `--overlay-src` / `--tmp-overlay`, Debian bwrap 0.8.0 | **Unknown option**: needs bwrap ≥ 0.9. Anneal's `test_artifact_view` probe quietly falls back on these hosts. |
| Same options, Nix bwrap 0.11.2 | Supported |
| Unprivileged 0/0 char-device whiteout | Works on ext4 and tmpfs; `EPERM` on overlayfs (for example a Docker container's rootfs) |
| xattr whiteout (`user.overlay.whiteout` + parent `user.overlay.opaque=x`) | Works on kernel 7.0; this layout needs a recent kernel |
| Persistent upper on ext4 or tmpfs | Works; teardown needs `chmod` |
| Persistent upper on overlayfs | `EINVAL`: the store must not sit on overlayfs |
| `cp --reflink=always` on ext4 | Not supported |
| `fs.mount-max` | 100,000 (not the limiting factor; bwrap's 9,000-argument cap is) |

## Integration plan

1. **Stage inputs as views, never as one bind per file.** Publish the
   read-only file inputs of a sealed Linux action as a base view, using the
   existing `publish_view`/`tree_mount` machinery keyed by tree digest. Add a
   per-action delta of hardlinked CAS blobs plus whiteouts. Mount it with
   `--overlay-src base --overlay-src delta --tmp-overlay <cwd>`.
   * Create whiteouts as char devices first, with the xattr form as fallback.
   * Rebase onto a new base view once the delta passes about 5% of the
     entries.
2. **Keep outputs, `HOME` and `TMPDIR` on separate writable binds** over the
   overlay. Declared output parents are already pre-created. Undeclared
   writes vanish with the temporary upper, which is the hermetic default.
   Use a persistent upper only when undeclared writes must be captured. It
   adds `chmod` teardown, the overlayfs restriction and the unexplained
   launch spikes.
3. **Probe and fall back.** If the overlay probe fails (bwrap < 0.9, or the
   store on overlayfs), mount the republished view with a single
   `--ro-bind`. It costs 771 ms at 20,000 files rather than 18 ms, but it
   is linear and has no cap. Never fall back to per-file binds.
4. **Cover the rename gap.** Document that renaming a directory inside the
   source tree fails with `EXDEV` under sealed Linux, or route such actions
   to the read-only view.
5. **Before integrating, reproduce the cap through Anneal itself.** Run a
   sealed Linux action with 3,000+ read-only file inputs and confirm the
   failure.

**Rejected:**

* **hardlink-rw:** poisons the CAS.
* **Per-file binds:** quadratic cost and a hard cap near 3,000 files.
* **Full private copies:** 1.2 s at 20,000 files, with no reflink on ext4.
* **The private reuse directory as a launch strategy:** it is cheap to
  prepare (68 ms at 20,000 files), but it inherits per-file binds, cannot
  hold symlinks and is polluted by guests.

## Reproduce

```sh
scripts/architecture-linux/run.sh   # SIZES="2000 20000" REPS=5 GUARD_FILES=600
```

The harness:

* reuses the `anneal-linux-sandbox-test` image from
  `scripts/test-linux-sandbox-docker.sh`, mounts the Nix volume read-only
  for bwrap 0.11.2, and runs every probe and trial as uid 1000;
* gives the trials only an anonymous ext4 volume and a 256 MB tmpfs, both
  discarded on exit;
* writes to the host only in `target/architecture/linux` (128 KB) and took
  5 minutes;
* leaves no residue on the host, since every path in the records is
  inside the container;
* applies untimed checks to every trial: the guest's digest of the visible
  tree must match the expected edited tree, and the base view and CAS must
  be unchanged after the timed trials.
