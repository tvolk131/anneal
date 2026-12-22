# Cache and warm tree retention

Automatic cleanup is **off by default**. Set any of these environment variables
or [personal preferences](settings.md#personal-retention) for builds that should
attempt cleanup. Choose limits that suit every project using the same store.

| Variable | Effect | Example |
| --- | --- | --- |
| `ANNEAL_AUTO_GC_MAX_BYTES` | Evict the oldest eligible actions and snapshots to reduce the cache to a target size. | `20GiB` |
| `ANNEAL_AUTO_GC_MAX_AGE_DAYS` | Expire old action entries and snapshot slots. | `30` |
| `ANNEAL_AUTO_GC_WARM_MAX_AGE_DAYS` | Remove old warm trees and commit records in the current worktree. | `7` |
| `ANNEAL_AUTO_GC_TEST_MAX_BYTES` | Trim the oldest saved Cargo test compiler checkpoints in this checkout. | `8GiB` |
| `ANNEAL_AUTO_GC_MIN_FREE` | Reclaim space when the cache filesystem has less free space than this [floor](#free-space-floor). | `10%` |

For example, this invocation opts into shared cache and local age limits.

```sh
ANNEAL_AUTO_GC_MAX_BYTES=20GiB \
ANNEAL_AUTO_GC_MAX_AGE_DAYS=30 \
ANNEAL_AUTO_GC_WARM_MAX_AGE_DAYS=7 \
anneal build //app:app
```

Ages are positive whole days. Byte limits take positive integer bytes or
binary units such as `500M` and `2GiB`, just like `anneal cache gc --max-bytes`.
An empty, zero, malformed, or overflowing setting skips the entire automatic
pass and prints a warning. The build continues.

## Free-space floor

Size and age limits run at most once a day and never react to the disk itself.
A free-space floor does. Set it in the personal file, with
`ANNEAL_AUTO_GC_MIN_FREE`, or with `--auto-gc-min-free`:

```toml
# ~/.config/anneal/config.toml
[cache]
min_free = "10%"
```

The value is a byte size such as `20GiB` or a whole percentage from `1%` to
`50%` of the filesystem holding the cache. A byte floor above half of that
filesystem is refused. A checkout cannot set the floor: `[cache]` keys other
than the assurance settings are rejected in `anneal.toml` and
`.anneal/config.toml`, so only the host's user decides when its caches shrink.

Before each build Anneal reads free space with one `statvfs` call per
filesystem. Below the floor, it reclaims enough to reach a target of the floor
plus 10% of the floor, capped at an extra 2 GiB, so that it does not run again
on the very next build. It works in three tiers and measures free space again
after each one:

1. **Garbage.** Unreferenced blobs and abandoned staging files. Nothing
   reusable is lost.
2. **This worktree's warm trees**, least recently committed first. Anneal
   compares each tree's logical size with the blocks it holds privately. A tree
   that is mostly APFS clones of CAS blobs, so that deleting it would return
   less than an eighth of its size, is kept. Removing it would force a full
   rebuild in this checkout without relieving the disk. The CAS then pays
   instead.
3. **Shared cache entries**, least recently used first, with only as much
   eviction as the remaining deficit needs. This affects every checkout using
   the store, so it comes last.

Automatic relief never removes a warm tree, action entry, snapshot slot or
blob touched in the last 24 hours. A heavily used cache may therefore stay
below the floor; the build continues, and the note recommends a manual run.
Each store has at most one pressure pass per hour, recorded in
`<store>/.last-pressure-gc`. Each worktree's warm tier has its own hourly
timer in `.anneal/local/.last-pressure-warm-gc`. Like the daily timers, these
are recorded before scanning, and a busy store or workspace skips the pass
without recording an attempt. When the store and the worktree sit on
different filesystems, only the side below the floor is relieved. If free
space cannot be read, or a percentage cannot be resolved, nothing is removed.
When a pass removes anything, the build prints one line on standard error:

```text
note: disk below 39.99 MiB free; automatic relief removed 0 warm tree(s) and 14 cache entr(ies), freeing 10.11 MiB
```

Without a floor, nothing is ever removed for lack of space. When the cache
filesystem has less than 2 GiB free and less than 5% of its size, each build
prints a warning suggesting a preview. Builds already refusing work under
`ANNEAL_MIN_FREE_BYTES` are unaffected. That variable stops budgeted
execution; it reclaims nothing.

### Choosing a floor

| Machine | Suggested floor | Why |
| --- | --- | --- |
| Laptop with one or two checkouts | `min_free = "10%"` | Leaves room for the OS, swap and APFS snapshots without evicting often. |
| Laptop running many agent worktrees | `min_free = "20GiB"` | Parallel Cargo builds can write several GiB per worktree in minutes. |
| Dedicated build host or large volume | `min_free = "5%"` or a fixed `50GiB` | A percentage of a large disk is generous; a byte floor is easier to reason about. |
| CI runner discarded after the job | unset | The workspace is thrown away anyway. |

Keep the floor above `ANNEAL_MIN_FREE_BYTES` when you use both, so reclaim
starts before builds are refused. Combine the floor with `max_size` when you
want a predictable cache size regardless of free space: the floor reacts to
other programs filling the disk, while `max_size` bounds the cache itself.

Trade-offs:

- Free space is the filesystem's view. On APFS, deleting files kept by a
  Time Machine local snapshot, or cloned into another file, returns little or
  nothing. Use the measured `freed_bytes`, not logical sizes, to judge a pass.
- Shared-cache eviction in tier 3 can make other checkouts rebuild or fetch
  again. Raise `max_size` rather than the floor if this is too aggressive.
- APFS reports a block as private only when no other file shares it, whether
  the clone partner is a CAS blob, another warm tree or a file outside Anneal.
  Hard-linked files count as shared. The estimate is therefore conservative: a
  tree can be kept as clone-shared even when its partner is about to go too.
  On filesystems without clone accounting, logical sizes are used and stale
  warm trees are removed before cache entries.
- The probe costs one `statvfs` per filesystem per build. Warm-tree block
  measurement runs only during a pass under pressure.

## Temporary sandbox cleanup

After output capture, Anneal renames a disposable action or query directory
to a unique sibling. This frees the original name for immediate reuse.
One worker per local executor deletes directories while other actions run.
It can have one additional directory waiting. The caller deletes its own
directory if that queue fills, a rename fails, a disk probe fails or the
local volume has less than 2 GiB free. This bounds the number of retired
directories in flight. A single action can still use substantial space.

Anneal drains the worker before releasing its workspace lock. A final
deletion can still affect CLI exit time. There is no background service.
Warm directories and explicitly retained sandboxes bypass this queue.

## Interrupted writes

When a build acquires the workspace lock, recovery clears abandoned files and
directories under the local sandbox, query and temporary roots. Recovery skips
a root replaced with a symlink. It also collects interrupted retirements.
Cleanup retries read-only directories and can clear the macOS user
immutable flag on private files and directories. It skips the flag on
symlinks and multiply linked files to avoid changing an external inode.

On macOS a Cargo process may still be writing after the CLI receives SIGKILL.
Sealed builds using the compiler wrapper inherit an empty read-only standard
input with a shared lock on `local/cargo-writers`. This supplies EOF without
passing the workspace lock or an additional descriptor to the build. Recovery
tries an exclusive lock before touching the workspace. If a writer remains
after 30 seconds, the command reports a timeout and leaves the files alone.
Automatic maintenance skips the workspace immediately when it is busy.
This covers processes that retain the inherited input descriptor. Linux
uses bubblewrap's parent-death handling.

Shared cache GC also collects regular CAS staging files at least 24 hours old.
It identifies candidates during the existing blob inventory and defers deletion
until after marking, under the exclusive store lock.
Only filenames generated by the blob writers in the object root or a lowercase
hex shard qualify. `anneal cache gc --dry-run` reports the count and includes
their logical bytes in the reclaimable total. A warm-only automatic pass leaves
the shared cache alone.

## Concurrent worktrees

Before taking its normal build lock, Anneal checks whether maintenance is due.
It tries the exclusive store and workspace locks without waiting. If either is
busy, the build skips maintenance and leaves it due for a later invocation.
An admitted pass runs synchronously. Builds arriving during the scan can wait
on the ordinary build lock. Maintenance errors produce a warning and release
the locks.

Each cache gets at most one automatic GC attempt per 24 hours, recorded in
`<store>/.last-auto-gc`. The first eligible invocation supplies the limits
for that pass. Each worktree has a separate 24-hour timer at
`.anneal/local/.last-auto-warm-gc`. Anneal records attempts before scanning
so even a failed pass is rate-limited. Changing a limit leaves the timer
intact.

A warm-only pass leaves the shared cache alone. It uses the last warm commit
time, falling back to the tree's modification time without a commit record.
Anneal never searches for other checkouts. A worktree that stops running
builds needs manual cleanup there or removal of that worktree.

## What survives

Cache maintenance expires old entries first, then applies the byte target.
It counts logical bytes of action entries and retained blobs, counting each
blob once. Local warm tree sizes are excluded. Surviving actions, tree
manifests, snapshots and this worktree's warm baselines keep their referenced
blobs. Cache maintenance also sweeps unreferenced blobs, dormant producer
claims and obsolete tree views.

The byte target is soft. Automatic GC protects action entries, snapshot slots
and blobs with modification times less than 24 hours old, or with unknown or
future times. Action cache hits refresh modification times at most once a day,
so recency is approximate. Reusing a SHA-256 dependency archive by its digest
also refreshes a retention entry, even when no download is needed. The
archive itself keeps its original modification time.
Snapshot slots use their last save time. The separate test checkpoint target uses the local warm
schedule and counts file lengths including the commit record and any
[private dependency files](cargo-check.md#incremental-compilation-for-selected-tests)
retained on Linux filesystems without clones. It evicts
oldest compilations first, even those saved today. Reusing a linked binary
does not change its compilation time. The test budget leaves ordinary build
state, vendor trees, other checkouts and the shared store alone. It skips
modified or incomplete checkpoints and older checkpoints without an
independent inventory. The next successful recompile records one. Builds
can exceed the target between passes. A separate warm age limit still
applies to all managed warm trees.

## Inspect or clean up manually

```sh
anneal cache stats
anneal cache stats --json --physical
anneal cache gc --dry-run --max-age-days 30 --warm-max-age-days 7
anneal cache gc --dry-run --min-free 10%
```

`cache stats --json` reports logical sizes, deduplication, free space on the
store and local filesystems, and the effective retention settings, including
`pressure` as `unconfigured`, `advisory`, `ok`, `below_floor` or `unknown`.
The `dedup` object counts references from action entries, snapshots, tree
manifests and warm baselines against unique blobs: `saved_bytes` is what
storing each blob once saves over storing every reference. `--physical`
additionally measures allocated blocks, counting hard links once and
reporting blocks shared by APFS clones between the store and warm trees. It
walks every file, so it is slower.

`cache gc --min-free` runs the [pressure tiers](#free-space-floor) once
without the 24-hour grace or the hourly timer. It cannot be combined with the
size or age options. With `--dry-run`, it prints each tier's plan and every
warm-tree decision, and changes nothing. `--json` gives the same report in a
machine-readable form, with measured `freed_bytes` per tier after a real run.

Manual GC waits for exclusive access and bypasses automatic timers and the
24-hour grace period. Its byte budget includes this workspace's warm trees.
A manual dry run previews the manual policy. Omit `--dry-run` to apply it.

When disk space is low, start with `anneal cache stats` to identify the
selected store and the size of this checkout's warm trees. Preview these
options separately to see where the savings come from.

```sh
# Unreferenced blobs and abandoned staging files
anneal cache gc --dry-run
# Also discard this checkout's rebuildable working trees
anneal cache gc --dry-run --prune-warm
# Discard all warm trees and keep up to 3 GiB of recent cache entries
anneal cache gc --dry-run --warm-max-age-days 0 --max-bytes 3GiB
```

The last command can evict results shared by other checkouts. Their next
build may need to fetch inputs or run actions again. To inspect a separate
checkout-local store created with `ANNEAL_STORE_DIR=local`, use that same
setting for both `cache stats` and `cache gc`. A manual limit applies once.
Reported savings are logical bytes. Shared filesystem blocks and concurrent
builds can change how much free space you see afterward.
