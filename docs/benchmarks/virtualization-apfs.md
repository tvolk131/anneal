# macOS APFS whole-directory clone staging for large tree inputs

**On macOS, a sealed action's large read-only tree input (for example a
`node_modules` or venv tree) is now staged with one `fclonefileat(2)` of a
sealed, store-owned template, not one verified clone per file.** With
20,000 files, staging took a median of **0.31 s with a template clone and
9.2 s with per-file staging (≈30× faster)**. The in-process action timer
recorded 0.77 s against 15.6 s. This timer can exclude queued cleanup.
The [CLI measurement](virtualization-perf.md) includes it. With 300
files the clone took 0.020 s and per-file staging took 0.180 s. The first
use of a digest builds the template, which costs about as much as one
per-file staging run (10.1 s versus 9.2 s for 20k files). Every later
action reuses it.

The template is never trusted as-is. Each use pins the template's root
with a directory descriptor and clones from that descriptor. It then walks
the pinned template once and compares it against its seal. If any of the
11 host-side mutations tested had happened (content, mode, flags, links,
adds, deletes, swaps or seal damage), that walk discards the clone. The
template is then moved aside and rebuilt from the CAS. The CAS and the
template stayed byte- and stat-identical across every clone the tests
made. Linux behavior is unchanged.

These measurements were taken during development with a serialized inventory.
The integrated version stores a single digest and reuses the removal helper.
See the [release comparison](virtualization.md) for the complete CLI path.

The design follows recommendations 1–2 of
[architecture-macos.md](architecture-macos.md).

## What runs in production

| Piece | Where |
| --- | --- |
| Eligibility, kill switch, per-file fallback | `crates/anneal-exec/src/staging.rs` (`clone_tree`, `TREE_CLONE_MIN_ENTRIES = 256`, `ANNEAL_TREE_CLONE=0`) |
| Template build, seal, validation, clone, fix-up, quarantine, GC | `crates/anneal-store/src/trees/template.rs` (`WorkspaceGuard::clone_tree_template`, `sweep_tree_templates`) |
| GC hook | `crates/anneal-store/src/trees.rs` (`sweep_tree_mounts` also sweeps templates) |

Path: `Executor::prepare_sandbox` → `staging::prepare_at` →
`materialize_inputs`. For each tree input that is not overlapped by any
other input, the code calls `clone_tree` before the existing per-file
`materialize_one`. If `clone_tree` returns `false`, staging continues
exactly as before. `anneal-snapshot` is unchanged.

### Eligibility (all must hold, otherwise per-file staging)

* macOS, `ArtifactKind::Tree`, and no other input nested in or above the
  tree path. Overlapping inputs keep the ordered, symlink-refusing
  per-file path.
* The tree manifest has at least 256 entries. Below that, the cost of
  building the template is not worth paying.
* Every symlink in the tree is relative and resolves inside the tree, as
  `tree::link_risk` judges it. Absolute, escaping, looping or malformed
  links keep the per-file path. The `.bin` links and pnpm `.pnpm` directory
  links of a `node_modules` tree are eligible.
* The depth is below 128 levels. The walk keeps one descriptor per level,
  and macOS's default limit is 256 descriptors.
* The destination does not exist yet. The sandbox is on a volume that can
  clone from the store. `EXDEV`, `ENOTSUP` and `EOPNOTSUPP` fall back to
  per-file staging.
* `ANNEAL_TREE_CLONE` is not `0`, `off` or `false`.

Writable tree inputs and `fresh_inputs` actions are eligible. The fix-up
pass described below reproduces their modes and mtimes.

### Template layout and seal

`store/templates/<tree-digest>/` contains two entries:

* `root/` holds the tree, materialized once with
  `anneal_snapshot::tree::materialize(.., writable=false)`. Every file is a
  verified private CAS clone made by `link_into` (0444) or
  `clone_private_into` (0555 for executables). Hardlinks to CAS objects are
  never used. Every directory, including `root`, is then locked to `0555`
  through its own descriptor.
* `seal` contains a single 32-byte SHA-256 digest. It covers the
  format version, tree digest, and a sorted depth-first metadata walk.
  Each entry contributes its path, device, inode, size, timestamps
  (mtime and ctime), mode, link count, flags and directory entry count.

Before it publishes the template, the build checks the result against the
manifest. The check covers explicit and implicit directories, entry kinds,
the executable bit and exact symlink targets, and requires nlink 1 and
flags 0. Publication is a single `rename` of a private
`.tmp-XXXXXX/view` stage. A producer claim on
`H("anneal-tree-template-v2" ‖ digest)` makes concurrent first uses build
the template once. The rename alone still guarantees that publication is
atomic.

### Why one post-clone walk is enough

1. `probe` opens the envelope, `root` and `seal`, all with `O_NOFOLLOW`. A
   missing or malformed component forces a rebuild. The content of the
   digest is checked after cloning.
2. `fclonefileat(root_fd, AT_FDCWD, dest, CLONE_NOFOLLOW |
   CLONE_NOOWNERCOPY)` clones from the **pinned descriptor**. If the path is
   renamed while this happens, the result does not change. A probe
   confirmed that `fclonefileat` accepts a directory fd and still works
   after the source path has been renamed.
3. The pinned template is then walked with `openat`/`fstatat`,
   `O_NOFOLLOW`, one component at a time. Each opened directory is checked
   for inode identity. The walk recomputes the digest and builds the list
   of entries needed to restore sandbox modes and timestamps. Only a
   matching digest allows Anneal to use the list.

On APFS, any write, `chmod`, `chflags`, xattr change, link or unlink of an
inode changes that inode's ctime. (A probe confirmed the xattr case: an
xattr write on a 0444 file is refused until it is `chmod`ed, and the write
moves ctime forward.) Any add, remove or rename in a directory
changes the directory's mtime and ctime. Replacing an entry changes its
inode number. An unprivileged process cannot set ctime back. So if the
template matches its seal *after* the clone completed, it was unchanged
from sealing through the clone, and the clone is a copy of verified
content. If the walk finds any difference, the clone is deleted and the
template is quarantined by `rename`, but only if the published name still
refers to the inode that was validated. The template is then rebuilt once.
A second failure falls back to per-file staging. A partial clone that
cannot be removed stops the action before another staging attempt.

### Clone fix-up (parity with per-file staging)

Fix-up uses the validated entry list. Each operation is relative to
the parent directory descriptor and uses a single name, so no operation
resolves a multi-component path or follows a link:

| | Per-file staging | Template clone after fix-up |
| --- | --- | --- |
| Read-only file | `link_into`: 0444, CAS mtime | 0444, template mtime (= CAS clone mtime) |
| Read-only executable | `clone_private_into`: 0555, fresh mtime | 0555, `utimensat(UTIME_NOW)` |
| Writable file or executable | 0644 / 0755, fresh mtime | `fchmodat` 0644 / 0755, fresh mtime |
| `fresh_inputs` | every file fresh | every file and symlink fresh |
| Directories | `create_dir_all` (0777 & ~umask) | `fchmod` to 0777 & ~umask, read from a probe `mkdir` beside the clone (the code never calls `umask(2)`, which would race other threads) |
| Symlinks | recreated verbatim | cloned verbatim |
| Inodes | private, nlink 1 | private, nlink 1 (`clonefile` splits inodes) |

`clone_staging_matches_per_file_control` checks this table on the
production path. It runs a sealed action whose shell script lists every
path's type, permissions, link target and `cksum` and probes the
read-only/write semantics. The test then runs the same action in a child
copy of the test binary with `ANNEAL_TREE_CLONE=0` and requires identical
output.

### Failure, concurrency and garbage collection

* **Partial failure:** a missing or corrupt blob fails the template build.
  The stage is removed and the error goes to staging, which reruns the
  per-file path, so the real CAS error is reported. Staging checks that the destination
  is absent before retrying. An existing destination is never
  replaced or merged into.
* **Concurrency:** eight threads cloned the same digest at first use. One
  built the template and every clone was correct. Clones never write to the
  template. A quarantine rename does not disturb another process that is
  cloning through its own descriptor.
* **GC:** exclusive GC (`sweep_tree_mounts`) now also removes `.tmp-` stages,
  `.stale-` quarantines, and templates whose tree is dead or whose envelope
  is damaged. The shared removal helper retries after relaxing directory
  permissions and clearing user immutability on private files and directories.
  It skips symlinks and leaves shared file flags alone.

## Tests

| Test | What it proves |
| --- | --- |
| `anneal-store/tests/trees_mount.rs::apfs_templates::clone_matches_per_file_staging_and_shares_no_inode` | The clone's listing (type, mode, target, bytes, nlink, flags) equals the per-file control's. The clone shares no inode with the template. The template is locked to 0555 and its full stat snapshot does not change after the clones are mutated. The full stat snapshot of the CAS `objects/` is unchanged. The executable gets a fresh mtime and other files keep the template mtime. |
| `…::writable_and_fresh_clones_follow_per_file_modes_and_mtimes` | Writable, fresh, and writable+fresh clones equal the per-file control, and all their files have fresh mtimes. Writes to a writable clone do not reach the template. |
| `…::host_mutations_of_the_template_are_detected_and_rebuilt` | The template is mutated on the host in 11 ways: chmod; a same-size rewrite with mode and mtime restored; a stray file; a delete; a file swapped for an identical symlink; a hardlink from outside; `chflags uchg`; a `.bin` link retargeted to `/bin/sh`; a directory swapped for a symlink to a copy; a corrupted seal; and `root` swapped for a symlink to a valid copy. After each one, the next clone is correct, the damaged template is in `.stale-*`, and the rebuilt template validates. GC then removes every quarantined template (including the `uchg` and 0555 ones) and keeps the live one. Once the tree is dead, GC removes the template too. |
| `…::ineligible_trees_and_failures_leave_nothing_behind` | Small trees and trees with absolute, escaping or looping links are skipped without leaving a template. A missing blob leaves no stage, template or clone, and the next attempt succeeds once the blob is back. An occupied destination is left untouched. |
| `…::concurrent_first_use_publishes_one_template` | Eight threads clone at the same time: one build, one envelope, every clone correct. |
| `anneal-exec/src/staging.rs::large_disjoint_trees_clone_and_overlapping_trees_stay_per_file` | Through `prepare_at`, a disjoint large tree clones, and a tree with a nested file input keeps per-file staging. |
| `anneal-exec/tests/virtualization_apfs.rs::clone_staging_matches_per_file_control` | A real sealed `LocalExecutor` action uses the template. Its listing and probe output equal the `ANNEAL_TREE_CLONE=0` child control: `.bin` links run, inputs stay read-only, and directories accept new files. |
| `…::template_survives_action_writes_and_host_mutation_is_invalidated` | A **native** action chmods, rewrites, deletes and adds inside its tree input, and the template is untouched. A host rewrite of the template with mode and mtime restored is not visible to the next action. The template is rebuilt and exactly one `.stale-*` remains. |
| `…::small_and_unsafe_trees_keep_per_file_staging` | Through the executor, small trees and an absolute-link tree do not create templates, and their contents are preserved. |

Run them:

```sh
nix develop --command cargo test --locked --offline -p anneal-store --test trees_mount apfs
nix develop --command cargo test --locked --offline -p anneal-exec --test virtualization_apfs
nix develop --command cargo test --locked --offline -p anneal-exec --lib staging
```

All of them passed on the host described below, along with the full
`anneal-store` suite and the `macos_sandbox`, `executor_end_to_end`,
`warm_reuse`, `cache_completeness` and `provenance` exec suites.

## Timing

* **Host:** Apple M4 Pro, macOS 27.2.1, APFS Data volume (92 % full),
  2026-12-17.
* **Load:** the host was **heavily oversubscribed**, with a 1-minute load
  average of 345–537 during these runs. Rely on ratios, not absolute times.
* **Build:** release builds of the test binaries (`cargo test --release
  --no-run`). Each run used one sample of 5–6 rounds.
* **Fixture:** the deterministic `node_modules` tree described in the
  tests: 24 pnpm packages, `.bin` links, executables and an empty package.

### Staging only (`bench_template_clone_vs_per_file`)

The per-file strategy is `tree::materialize_with_freshness`, the
production fallback, which does a verified `fclonefileat` per file. Times
are medians over 5 rounds, with the minimum and maximum in parentheses.
The build column is the first use: build and seal the template, then
clone it.

| Files | First use (build + clone) | Per-file | Template clone | Template clone, `fresh` | Teardown (`rm -r`) of a clone |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 300 | 0.206 | 0.180 (0.156–0.216) | **0.020** (0.013–0.041) | 0.043 | 0.049 |
| 2,000 | 0.806 | 0.976 (0.902–1.303) | **0.045** (0.040–0.205) | 0.137 | 0.132 |
| 20,000 | 10.096 | 9.223 (8.124–15.327) | **0.312** (0.292–0.732) | 1.034 | 1.014 |

* A clone costs one `fclonefileat`, one `fstatat` per entry for the
  validation walk, and one `fchmod` per directory plus one `utimensat` per
  executable for the fix-up. With `fresh`, every file pays a `utimensat`,
  which still leaves it about 9× faster than per-file staging.
* The first use is roughly break-even with per-file staging, because both
  verify every blob once. The saving starts from the second action that
  uses the same tree digest.

### End to end (`bench_end_to_end_staging`)

This times one sealed `LocalExecutor::execute` per round. The action runs
`cat` on one file from the tree and writes a one-line output. Round 0 is
the cold run. Warm runs are rounds 1 and later. The clone and control
pairs ran twice, interleaved, and the clone ran once more with a counter of
quarantined templates (it stayed at 0).

| Files | Strategy | Cold | Warm median (min–max) | Warm runs |
| ---: | --- | ---: | ---: | ---: |
| 2,000 | per-file (`ANNEAL_TREE_CLONE=0`) | 1.68, 0.99 | 1.174 (1.050–1.534) | 8 |
| 2,000 | template clone | 1.57, 1.87 | **0.149** (0.098–0.545) | 8 |
| 20,000 | per-file (`ANNEAL_TREE_CLONE=0`) | 17.7, 15.0 | 15.65 (13.10–28.60) | 8 |
| 20,000 | template clone | 13.2, 31.4, 9.8 | **0.77** (0.46–7.45) | 14 |

* Warm clone runs alternate between about 0.5 s and 1.8–2.5 s, with no
  rebuilds (`stale_templates: 0` in every round). The slow rounds overlap
  the executor's background sandbox reclaimer as it deletes the previous
  round's 20k-entry sandbox. Deletion is metadata-bound and costs about
  1 s for 20k entries, the same as a per-file sandbox (see the teardown
  column above).
* The 31.4 s cold sample ran at a load average of 430. It is the
  per-file-equivalent template build under contention, and it is the only
  outlier in the data.

## Limits

* **Not a write boundary in `native` mode.** A native action can still
  write anywhere the user can, including the template. Protection comes
  from detection on the next use, not prevention. This matches the rest of
  native mode. Sealed actions only ever see their own clone.
* **Trust in the seal.** The seal sits next to the template in the store. A
  process that can rewrite both consistently could also rewrite CAS
  objects, so the seal adds no new trust root. The ctime argument does not
  hold against root, which can reset the clock or write the raw device.
* **The first use is not faster.** A tree used once pays a build about the
  size of one per-file staging run, and keeps a metadata-only template until
  GC.
* **Rebuild churn** would follow if a host agent kept touching template
  inodes, for example by adding xattrs. No such churn was seen here.
* **Cross-volume sandboxes** (`EXDEV`) fall back to per-file staging. That
  path was not exercised: the tests did not create another volume.
* **Not measured:** physical space. As in architecture-macos.md,
  free-space drift on this shared host is larger than the expected signal.
* **Not yet covered:** warm sandboxes (`warm::sync_with_executables`), the
  [vendor set](../cargo-check.md) and Linux mounts use separate paths.
* **Results** come from one host and one run, under load averages of
  roughly 350–540.

## Reproduce

```sh
nix develop --command cargo test --release --locked --offline -p anneal-store -p anneal-exec \
  --test trees_mount --test virtualization_apfs --no-run --target-dir target/virtualization/apfs/target
ANNEAL_BENCH_FILES=20000 ANNEAL_BENCH_ROUNDS=5 \
  target/virtualization/apfs/target/release/deps/trees_mount-* \
  --ignored --exact --nocapture apfs_templates::bench_template_clone_vs_per_file
ANNEAL_BENCH_FILES=20000 ANNEAL_BENCH_ROUNDS=4 \
  target/virtualization/apfs/target/release/deps/virtualization_apfs-* \
  --ignored --exact --nocapture bench_end_to_end_staging       # template clone
ANNEAL_TREE_CLONE=0 ANNEAL_BENCH_FILES=20000 ANNEAL_BENCH_ROUNDS=4 \
  target/virtualization/apfs/target/release/deps/virtualization_apfs-* \
  --ignored --exact --nocapture bench_end_to_end_staging       # per-file control
```
