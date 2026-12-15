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
anneal cache gc --dry-run --max-age-days 30 --warm-max-age-days 7
```

Manual GC waits for exclusive access and bypasses automatic timers and the
24-hour grace period. Its byte budget includes this workspace's warm trees.
A manual dry run previews the manual policy. Omit `--dry-run` to apply it.
