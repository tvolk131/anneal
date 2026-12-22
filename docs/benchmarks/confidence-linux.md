# Linux sealed sandbox: bounded writable-tree overlays and fewer toolchain mounts

**Result: the experimental writable-tree overlay no longer uses unbounded
RAM. Its upper now lives on disk, beside the sandbox root, and is removed
after every launch. Toolchain closure roots are now bound once each, which
removes up to 44 % of toolchain mounts and 76 % of their bubblewrap arguments
without changing what the guest sees. Read-only inputs past the cap that sit
directly beside a declared write still cannot be sealed. No
semantics-preserving mount reduction exists for that shape with bubblewrap
alone (see "Hard limits").** No default changed and no restriction was
added. Structured record: [confidence-linux.json](history.zip).

## 1. Writable-tree overlay: bounded memory

### Before

`ANNEAL_LINUX_WRITABLE_TREE_OVERLAY=1` (keyed, uncached, stateless actions
only) mounted `--overlay-src <lower> --tmp-overlay <dest>`. bubblewrap puts
that upper on its own root tmpfs. The tmpfs has no size limit, so every write
and every whole-file copy-up stayed in RAM until the namespace died
([virtualization-ram.md](virtualization-ram.md): a 1-byte write to a 32 MiB
file held 32.6 MiB).

### Why a capped RAM upper is not possible with bubblewrap 0.11.2

Each of these was checked against the pinned bwrap 0.11.2, unprivileged
(uid 1000), in the Linux sandbox container on kernel 7.0.14:

| Attempt | Result |
| --- | --- |
| `--size N` before `--tmp-overlay` | refused: `--overlay-src must be followed by another --overlay-src or one of --overlay, --tmp-overlay, or --ro-overlay` |
| `--size N --tmpfs /dev/.ov`, then `--overlay /../newroot/dev/.ov/u /../newroot/dev/.ov/w DEST` | refused: `Can't find source path /../newroot/dev/.ov/u`. The upper and work paths are resolved on the host before the namespace exists, then prefixed with `/oldroot`. |
| `--overlay` with the upper on the container's overlayfs root | `EINVAL`: overlayfs cannot be an upper |
| `--overlay` with the upper on a real filesystem (tmpfs, ext4) | works. The mount shows `upperdir=/oldroot/<host path>,…,redirect_dir=nofollow,userxattr` |

An unprivileged process therefore cannot give the overlay a size-limited
upper. Doing so needs a privileged host mount, a delegated memory cgroup, or
a nested bubblewrap (below). The only bounded option is a host directory.

### Now

* `sandbox::wrap` mounts `--overlay-src <lower> --overlay <upper> <work> <dest>`.
  Upper and work live in `<sandboxes_root>/.anneal-overlay-*/<n>/`. That is a
  sibling of the sandbox root, outside `/work`, so the guest cannot see it.
  Store recovery sweeps it after a crash, like any other sandbox debris.
* **Memory is bounded by the page cache**, as for the private copy that the
  overlay replaces. Written bytes are dirty page cache, throttled by the
  kernel's writeback limits and reclaimable. Disk use is at most the
  private-copy footprint: only written files and whole-file copy-ups.
* The upper root inherits the lower root's mode and times. The merged root
  takes the upper root's attributes, so the guest sees the same root
  directory as with a private copy.
* **Cleanup** runs when `PreparedCommand::_accounts` (now `LaunchFiles`:
  synthetic `/etc` plus uppers) is dropped after `wait`. It uses
  `anneal_store::remove_dir_all_resilient`, so it also removes directories
  the guest set to `0000` and the `0000` `work/work` directory that overlayfs
  creates.
* **Capability is probed once per directory** (`overlay::host::overlay_supported`)
  with a real disk-backed overlay mount. Staging probes the sandboxes root,
  where the upper will live. A filesystem that cannot be an upper (overlayfs,
  NFS, 9p, or tmpfs before Linux 6.6) selects the private copy before
  staging. `wrap` checks the same directory again. If the check fails, the
  launch **fails before starting** (`BubblewrapProbeFailed`, naming
  `ANNEAL_LINUX_WRITABLE_TREE_OVERLAY`). It never falls back to a RAM upper,
  a read-only bind or a writable store bind.
* The argument budget now counts tree mounts exactly: 3 arguments per
  read-only bind and 6 per overlay. Before, it counted 4 for each, so a
  `--tmp-overlay` mount (5 arguments) was undercounted.

Cost, from the earlier same-host study ([virtualization-ram.md](virtualization-ram.md),
single worker, medians): a disk upper keeps the overlay's cheap prepare step
(35 ms against 147 ms for a private copy). Copy-up is slower than in RAM:
134 ms against 2 ms for about 40 small files. The end-to-end total was 1,118 ms,
against 1,043 ms for a private copy and 903 ms for the unbounded RAM upper.
Bounded memory costs the speed gain of the RAM upper. What remains is cheap
staging of large, mostly-read writable trees. The host was too heavily loaded
(1-minute load 130–370) for new timed runs, so none were taken.

## 2. Mount count: toolchain roots bound once

Every declared toolchain bound its whole Nix closure, and every root also
re-emitted `--dir /nix --dir /nix/store`. Toolchains share closure paths such
as glibc and zlib, so one action bound the same store path several times.
Now `distinct_roots` binds each distinct root once and skips any root inside
another declared root. Parent `--dir` arguments are emitted once.

Why the guest sees exactly the same thing:

* Every toolchain bind is an identity, read-only, recursive bind of a host
  path.
* A duplicate rebinds the same source onto the same destination.
* A nested root is covered by its ancestor's bind of the same host files, in
  either order, because the later bind hides the earlier one.
* No other mount happens between these binds.

The only visible difference is fewer lines in `/proc/self/mountinfo`. A
rename or `rmdir` of a former mount point still fails with `EROFS`, because
the write check comes first on a read-only mount.

Counts from the pinned toolchain manifest (`anneal-toolchains.json`, the
`default` shell). The input cap counts toolchain arguments only.

| Toolchains in one action | Roots bound before | after | Arguments before | after | Per-file input binds that fit, before → after |
| --- | ---: | ---: | ---: | ---: | --- |
| rust | 51 | 51 | 357 | 157 | 2,881 → 2,947 |
| rust + posix-runtime | 84 | 55 | 588 | 169 | 2,804 → 2,943 |
| node + posix-runtime | 95 | 72 | 665 | 220 | 2,778 → 2,926 |
| python + uv + posix-runtime | 64 | 46 | 448 | 142 | 2,850 → 2,952 |
| all seven | 196 | 110 | 1,372 | 334 | 2,542 → 2,888 |

bubblewrap rescans `/proc/self/mountinfo` after every bind, so each removed
toolchain mount also makes every later per-input bind slightly cheaper. The
launch-time effect was not measured because the host was too loaded.

## 3. Investigation: fewer per-input mounts while keeping scratch writable

The default contract for an input in a writable directory needs one mount
per input:

* writing an input fails with `EROFS`;
* unlinking or renaming it fails with `EBUSY`;
* new undeclared files beside it are allowed.

The writability of one mount applies to its whole subtree. Every way to cover
many inputs with fewer mounts changes one of these properties:

| Option | Mounts | What changes | Verdict |
| --- | --- | --- | --- |
| Group or view a directory (existing, past the cap or keyed) | 1 per directory | undeclared scratch in that directory fails with `EROFS` | unchanged, documented |
| Overlay over read-only inputs | 1 per directory | writes, `chmod`, unlink and rename of an input succeed in a private copy-up instead of failing | rejected: weakens "inputs are read-only" |
| Symlinks into one read-only input directory | 1 | `lstat` shows symlinks; unlink and rename of an input succeed | rejected: observable to `find -type f`, `tar`, `cp` |
| Hard links into the writable directory | 0 | writes reach the shared inode | rejected: unsafe |
| **Nested bubblewrap**: split per-file binds across an outer and an inner bwrap, each under the 9,000-argument cap | same count | none for the files: an experiment confirmed that inherited read-only binds stay `EROFS`/`EBUSY` (locked in the child user namespace) and scratch works. The process tree and environment differ: the guest is PID 4, not 2; there is one more user-namespace level; the inner bwrap and its library closure must be visible in the guest, which breaks "only declared roots are visible" | not landed: the visible changes are not provably harmless, and per-file cost stays quadratic (about 5.5 ms per input at 2,000, so about 30 s at 3,200) |
| Own in-namespace mount helper (linear binds) | same count, no rescans | none, if correct | out of scope: a new component that holds `CAP_SYS_ADMIN` inside the namespace |

So the flat-beside-output shape cannot be sealed within bubblewrap's cap. It
still fails before launch with `TooManyReadOnlyMounts` and an actionable
message. The flat-root shape (writes only nested) still runs as an immutable
view. The toolchain dedupe above slightly raises the threshold for every shape.

## Hard limits (documented, not new)

* **About 2,950 per-file read-only binds**, minus toolchain and other
  arguments, under bubblewrap's 9,000-argument cap, including `--args`.
  More inputs directly beside a declared write fail with
  `TooManyReadOnlyMounts`.
* **Per-file bind cost is quadratic**, because bubblewrap rescans the mount
  table after each bind. `ANNEAL_LINUX_GROUP_READ_ONLY_INPUTS=1` trades
  scratch in input-only directories for linear cost.
* **Writable-tree overlay** (experimental, keyed):
  * renaming a directory that exists in the lower fails with `EXDEV`
    (`redirect_dir=nofollow`; GNU `mv` silently copies instead);
  * the first write or `chmod` copies the whole file;
  * the sandboxes directory must be on a filesystem that overlayfs accepts
    as an upper, on Linux 5.11 or later (`userxattr`);
  * upper disk use is bounded only by free disk, as for a private copy.
* **Remaining RAM exposure outside this experiment**: the per-test artifact
  view (`Mount::Test`, `/.anneal-test-deps`) still uses `--tmp-overlay`.
  Only tests that write into their dependency artifacts consume RAM there.
  That path is a default and was left unchanged.

## Verification

The tests ran in the existing container through
[`scripts/confidence-linux/run.sh`](../../scripts/confidence-linux/run.sh),
which wraps `scripts/test-linux-sandbox-docker.sh`. Setup:
`ANNEAL_LINUX_NIX=1`, bubblewrap 0.11.2, kernel 7.0.14-linuxkit aarch64,
offline Cargo with `-j2`. `ANNEAL_REQUIRE_TEST_OVERLAY=1` makes the overlay
tests fail rather than skip.

| Step | Result |
| --- | --- |
| `cargo clippy -p anneal-exec --all-targets` (Linux) | 0 warnings |
| `cargo test -p anneal-exec --lib sandbox::` | 18 passed |
| `cargo test -p anneal-exec --test virtualization_overlay` | passed; deterministic action used a private copy, both non-cacheable runs used the disk overlay |
| `cargo test -p anneal-exec --test linux_sandbox` | 26 passed, 1 ignored (bench) |
| `cargo check -p anneal-exec --tests` (macOS) | ok |

New or changed tests:

* `writable_tree_overlay_is_private_disposable_and_pins_its_gaps` (changed):
  * the overlay's `upperdir` is a host path (`/oldroot/...`), not bubblewrap's
    tmpfs;
  * the merged root keeps the lower root's `0750`;
  * an 8 MiB write and guest-locked `0000` directories leave no
    `.anneal-overlay-*` debris after two launches;
  * the lower is unchanged;
  * the `EXDEV` and copy-up-mode gaps are still pinned.
* `writable_tree_overlay_without_a_disk_upper_fails_before_launch`: no RAM
  fallback.
* `overlay_uppers_are_removed_even_when_unreadable`.
* `toolchain_roots_are_bound_once_and_never_inside_another_root`.
* `shared_toolchain_roots_mount_once_with_the_same_view`: two toolchains
  sharing `/usr` and `/lib` get one mount each, nested `/usr/bin` gets none,
  and `/usr` stays read-only.
* `virtualization_overlay.rs`: the scratch root moved to
  `CARGO_TARGET_TMPDIR`, because a container's `/tmp` is overlayfs. The test
  also asserts the disk upper and that no upper debris remains. With
  `ANNEAL_REQUIRE_TEST_OVERLAY` set, it asserts that the overlay was used.
