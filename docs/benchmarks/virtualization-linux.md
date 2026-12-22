# Linux sealed staging: inputs past bubblewrap's argument cap

**Result: sealed Linux actions with flat read-only inputs now run past
bubblewrap's 9,000-argument cap whenever no declared write sits directly
next to those inputs. The one shape that still cannot be sealed fails before
launch with a specific error instead of an opaque bwrap failure. Ordinary
actions keep one read-only bind per input, so undeclared scratch next to
inputs still works.** A writable-tree temporary overlay is implemented and
tested through the executor. It remains experimental and opt-in.

## Results

Each cell is the median of 3 fresh, uncached actions through the real
executor: staging, bwrap setup, a guest that reads one input and checks that
writing it fails, and output capture. Docker Desktop on an arm64 Mac (Linux
VM), bubblewrap 0.11.2, debug build, warm page cache. Other agents were using
the same Docker host. "Before" is the frozen baseline source; the
[102 records](history.zip "ZIP member virtualization-linux.jsonl") (45 before, 57 after) include every run.

| Inputs | Layout | Before | After | After, keyed opt-in |
| ---: | --- | ---: | ---: | ---: |
| 0 | any | 10–14 ms | 9–10 ms | — |
| 250 | nested | 193 ms | 233 ms | **37 ms** |
| 1,000 | nested | 2,549 ms | 2,836 ms | **108 ms** |
| 2,000 | nested | 10,996 ms | 12,958 ms | **200 ms** |
| 3,200 | nested | 227 ms (grouped) | 347 ms (grouped) | 290 ms |
| 2,000 | flat-root | 10,561 ms | 11,206 ms | — |
| 3,200 | flat-root | **fails**: bwrap argument cap | **331 ms** (immutable view) | — |
| 3,200 | flat-output | **fails**: bwrap argument cap | fails before launch: `TooManyReadOnlyMounts` | — |

Layouts: *nested* puts inputs in `src/data/` with the output in `out/`;
*flat-root* puts inputs directly in the working directory with the output in
`out/`; *flat-output* puts inputs and the file output directly in `src/`.

* **Below the cap nothing changed by default.** The binds are the same
  arguments as before, in path order. The 5–18% gap between the before and
  after columns is run-to-run noise on a shared host. Per-file binds stay
  quadratic: 0.8 ms per input at 250, 2.5 ms at 1,000 and 5.5 ms at 2,000.
* **Flat inputs past the cap now run.** 3,200 inputs in the working
  directory take 331 ms instead of failing.
* **The keyed opt-in removes the quadratic term.** With
  `ANNEAL_LINUX_GROUP_READ_ONLY_INPUTS=1`, the cost becomes linear staging and
  capture, about 0.1 ms per input: 55 times faster at 2,000 inputs.
* **One shape is still out of reach.** More than about 2,950 read-only inputs
  directly beside a declared write cannot be sealed. They now fail before
  launch with a message that names the directory and suggests a tree input or
  a separate output directory.

## The contract

`crates/anneal-exec/src/sandbox/overlay.rs` plans the read-only binds of a
sealed Linux action. Its rules, in order:

1. **Per-file binds (default).** Each read-only input gets its own
   `--ro-bind`. Every directory of the work tree stays writable. Writing an
   input fails with `EROFS`; unlinking or renaming it fails with `EBUSY`.
   This is unchanged from before.
2. **Groups, only past the cap.** A maximal subdirectory with no declared
   output, state path, writable input or separate tree mount inside it
   becomes one read-only bind. This existed before; it is unchanged.
3. **Immutable views, only past the cap (new).** If groups are not enough,
   the directories with the most remaining inputs become one read-only bind
   each, fullest first and only until the plan fits. Each subdirectory on the
   way to a declared write is bound writable again on top. A directory is
   eligible only if no declared write sits *directly* in it, it is not itself
   (inside) a declared write or tree mount, and the directory and every
   rebound child are real directories. Rebound children and tree mount points
   under a view are created first, one component at a time, never through a
   symlink, so a guest-planted symlink in a reused sandbox can never become a
   writable host bind.
4. **Irreducible (new error).** If no eligible directory remains, the action
   fails before launch with `SandboxError::TooManyReadOnlyMounts`:
   `cannot seal 3200 read-only inputs under `src` within the bubblewrap limit
   of 9000`. Before, bwrap failed at launch with `Exceeded maximum number of
   arguments 9000`.

At one path, a read-only input's bind is always applied after a writable
rebind, so a rebind never opens an input. A view replaces an earlier rebind of
the same directory and is never itself rebound writable.

### What changes for an action, and for which actions

| Action | Before | After |
| --- | --- | --- |
| At most ~2,950 read-only binds | per-file | per-file (identical arguments, same order up to path sorting) |
| More, in input-only subdirectories | grouped | grouped (unchanged) |
| More, flat, writes only nested (`out/x`) | **bwrap refused to start** | immutable view + writable rebinds |
| More, flat, a write directly beside them | **bwrap refused to start** | `TooManyReadOnlyMounts` before launch |
| Any size, `ANNEAL_LINUX_GROUP_READ_ONLY_INPUTS=1` in the action's `env` | per-file | grouped input-only subdirectories (never views; the working directory is never grouped) |

Groups and views make undeclared *new* entries in the covered directory fail
with `EROFS`. They apply only to actions that could not run at all before, or
that opt in through their own keyed `env`. Declared outputs, state paths,
writable inputs, `HOME` and `TMPDIR` stay writable, including create, replace,
rename of files and rename of directories (for example `mv out/tree.tmp
out/tree`). Removing or renaming a rebound directory itself fails with
`EBUSY`, as for any mount point.

### Why the cost below the cap is not removed by default

Per-file binds cost one mount each and bubblewrap rereads the mount table
after every bind, so launch cost grows with the square of the input count
(see the table). Every way to cut the mount count without per-file binds
changes something an ordinary action can observe:

* **Grouping** makes undeclared scratch in input-only directories fail. Tools
  do this: `__pycache__`, `*.egg-info`, coverage files. To preserve those writes, grouping below the cap requires an
  explicit, keyed opt-in.
* **A temporary overlay over read-only inputs** keeps scratch writable, but
  copy-up lets the guest `chmod`, delete or replace an input in its private
  view. That weakens "inputs are read-only", so it is not used for read-only
  inputs at all.
* **Our own mount helper** inside the namespace could bind linearly, but needs
  a static helper binary that holds `CAP_SYS_ADMIN` until it drops every
  capability itself. That is a new privileged component, out of scope here.

## Original writable-tree overlay experiment

The [follow-up](confidence-linux.md) moved the writable layer to the sandbox
filesystem. The following results describe the earlier memory-backed prototype.

A writable tree input arriving in `SandboxSpec::tree_mounts` is mounted as
`--overlay-src <lower> --tmp-overlay <dest>`. Writes land in a tmpfs that
vanishes with the namespace; the lower is never written, so a single
immutable lower can serve repeated actions. Eligibility requires all
of the following conditions.

* a non-cacheable action without persistent state on sealed Linux and a writable `Tree` input that is not mirrored to the tree and
  not a Cargo `vendor/*` package (those share one read-only set mount);
* no declared output, state path or other input equal to, inside or
  containing the tree (writes are disposable by construction);
* `ANNEAL_LINUX_WRITABLE_TREE_OVERLAY=1` in the action's own `env`, so the
  choice is keyed;
* a successful `--overlay-src`/`--tmp-overlay` probe on the store's
  filesystem (bwrap ≥ 0.9, a filesystem overlayfs accepts as a lower).

Fail-safe: once a writable tree is routed to an overlay, the sandbox never
falls back to a read-only bind (that would break required writes) or a
writable bind of a store path (that would expose the store). A failed capability probe selects private copies before staging.
If the actual overlay mount fails after that probe, bubblewrap fails the launch.

`writable_tree_overlay_is_private_disposable_and_pins_its_gaps` (in
`sandbox.rs`, run in Docker with real bwrap 0.11.2) checks two consecutive
launches over one lower: overwrite, create, delete, file rename and rename of
a directory created during the run all work; the lower's bytes and modes are
unchanged afterwards. It also pins the gaps that keep this experimental:

* **Renaming a directory that exists in the lower fails with `EXDEV`**
  (`rename(2)`; GNU `mv` silently falls back to copying). Unprivileged
  overlayfs has no `redirect_dir`. Package managers that rename existing
  directories would behave differently than with a private copy.
* **Copy-up keeps the lower's modes.** A `0444` lower file stays unwritable,
  so the lower must be a private tree with ordinary writable modes. The
  existing read-only `tree_mount` view does not qualify.
* **Written bytes move to RAM.** The upper is a tmpfs.

The integrated executor test [virtualization_overlay.rs](../../crates/anneal-exec/tests/virtualization_overlay.rs)
ran twice over a single writable-mode lower. Each launch saw the original
bytes and the lower remained intact. A deterministic action with the same
environment used a private copy. No package rule enables the experiment.

## Tests

All run in Docker (Linux arm64, bubblewrap 0.11.2 from the Nix volume):

* `sandbox::overlay::tests` (11, portable, also run on macOS): per-file below
  the cap, grouping, keyed opt-in, views with rebinds and mount points,
  inputs inside rebinds, direct-write refusal, fullest-first and fallback to
  another directory when one is unusable, precedence of read-only inputs over
  rebinds, nested views, argument accounting.
* `linux_sandbox` (4 new): a 3,200-input flat action with nested writes runs,
  inputs stay read-only (write, `rm`, `mv` refused), undeclared scratch in
  the view fails, and declared writes (rename into a file output, rename of a
  directory into a tree output, a writable input, `TMPDIR`, `HOME`) work; the
  direct-write shape fails before launch with the new error; below the cap,
  undeclared scratch next to inputs (`__pycache__`) still works; the keyed
  opt-in groups and refuses scratch inside the group only.
* The existing 3,200-input grouping test and all other sandbox tests pass.

## Reproduce

```sh
# Launch cost through the real executor (appends JSON lines to
# target/virtualization/linux-views/bind-bench.jsonl):
scripts/virtualization-linux/bind-bench.sh after "0 250 1000 2000 3200" 3
scripts/virtualization-linux/bind-bench.sh after "250 1000 2000 3200" 3 nested-opt-in
# Summarize:
python3 scripts/virtualization-linux/summarize.py \
  target/virtualization/linux-views/bind-bench.jsonl
```
