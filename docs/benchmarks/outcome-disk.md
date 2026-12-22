# Disk pressure: measured relief on a real APFS volume

Run: `nix develop -c python3 scripts/outcome-disk/run.py` on macOS (APFS),
2026-12-17. Raw rows: [outcome-disk.jsonl](outcome-disk.jsonl).

Each run creates a private 160 MiB sparse APFS image under
`target/outcomes/disk`, mounts it with `-nobrowse`, and keeps the workspace,
`.anneal` store (`ANNEAL_STORE_DIR=local`), `CARGO_HOME`, user config and
ballast files inside it. Pressure is induced by filling that volume only; the
host disk is never filled. The image is detached and deleted at the end (it
reached 160 MiB on disk at its peak; `target/outcomes/disk` holds 52 KiB of
logs afterwards). No real cache, setting or user file was touched.

Binaries: `before` = `target/outcomes/before/anneal` (prior build, no pressure
handling); `candidate` = `target/debug/anneal`.

## Fixture

- 12 genrule targets with 2 MiB pseudo-random sources; four of them have
  identical content, so their outputs are one CAS blob behind four actions.
- A vendored Cargo workspace built with `--exec-mode incremental`, producing a
  real warm tree whose rustc outputs are APFS clones of CAS blobs.
- Everything was then aged three days, and four targets (`t00`–`t03`) were
  rebuilt from cache so they count as recent.

## Accounting

| | before `cache stats` | candidate `cache stats --json --physical` |
| --- | --- | --- |
| Logical | 28 blobs 18.50 MiB, 18 actions, 1 warm tree 1.07 MiB | same, as JSON |
| Deduplication | not reported | 19 roots, 31 references: 25.0 MiB referenced, 18.5 MiB unique, **6.49 MiB saved (1.35x)** |
| Free space | not reported | store and local filesystem free/total, `same_filesystem: true` |
| Physical | not reported | 19.8 MiB allocated; warm tree 1.16 MiB allocated, **124 KiB private**; 1.04 MiB clone-shared, 552 KiB shared with the store |
| Retention | not reported | `pressure: "unconfigured"` |

The 6 MiB of the dedup saving is the three duplicate 2 MiB outputs; the rest
is Cargo outputs referenced from both actions and the warm baseline.

## Pressure scenarios

Floor `25%` of the volume = 40.0 MiB; target = floor + 10% = 44.0 MiB. Ballast
left 34.0 MiB free.

| Scenario | before | candidate |
| --- | --- | --- |
| `cache gc --dry-run` (no limits) | 1 unreferenced blob, 0 B | policy mode is unchanged (not re-run) |
| `cache gc --dry-run --min-free 25%` | `error: unexpected argument '--min-free'` | plan: garbage 1 item; warm tree **kept, clone-shared** (1.07 MiB logical, 125 KiB private); cache 14 actions + 16 blobs, 10.5 MiB. Store listing byte-identical afterwards. |
| Build, no floor configured | runs, frees 0 B, prints nothing | runs, frees 0 B, store unchanged (34 MiB is 21% of the volume, above the 5% advisory line) |
| 4 concurrent builds, `ANNEAL_AUTO_GC_MIN_FREE=25%` | n/a | all 4 succeed; **exactly one** relief note: "removed 0 warm tree(s) and 14 cache entr(ies), freeing 10.11 MiB". Measured `df` gain 10.1 MiB; free 44.1 MiB ≥ target. Both hourly stamps written. The 4 recent actions survive. |
| Rebuild of a recent target after relief | n/a | cache hit |
| Pressure again within the hour (ballast to 37 MiB free) | n/a | build frees 0 B, prints no note (cooldown) |
| `cache gc --min-free 25%` dry run, then real | n/a | plan 4 actions + 4 blobs, 8.00 MiB logical, listing unchanged; the real run removed exactly those, **measured 8.06 MiB freed**, free 45.0 MiB ≥ target. The warm tree was kept again. |
| Evicted genrule rebuilt; Cargo rebuilt with the kept warm tree | n/a | 0.12 s and 0.16 s |
| Nearly full (4.4–6.4 MiB free, < 5%), no floor | cache hit ok, silent | cache hit ok, warning "only 6.42 MiB free … nothing is removed automatically; preview `anneal cache gc --dry-run --min-free 10%`…"; 0 of 78 cached entries removed |
| Nearly full, a rebuild needs space | fails with ENOSPC, no hint | fails with ENOSPC, prints the same warning |

## Warm tree vs CAS decision

On APFS the Cargo warm tree held 1.07 MiB logically but only 125–137 KiB of
private blocks; the rest are clones of CAS blobs. Deleting it would have freed
about 12% of its size while forcing a cold Cargo build in this checkout, so
both passes kept it and evicted stale CAS entries instead. That eviction
returned close to its logical size (10.1 MiB measured for 10.5 MiB planned;
8.06 MiB measured for 8.00 MiB planned, including metadata blocks).

## Overhead

Fully cached build of one genrule, 15 interleaved runs each, with free space
far above the floor:

| | median | min |
| --- | --- | --- |
| no floor | 40.9 ms | 28.9 ms |
| `ANNEAL_AUTO_GC_MIN_FREE=1%` | 39.7 ms | 26.2 ms |

The difference is within noise (other builds were running on the host). The
probe is a single `statvfs`; warm-tree measurement only runs under pressure.

## Limits of this evidence

- One small volume; the CAS-side ratios depend on the fixture. Real Cargo
  trees are much larger, but the clone-sharing pattern is the same.
- The 24-hour grace was exercised by back-dating files, not by waiting.
- Separate-filesystem, probe-failure, symlink and lock-contention boundaries
  are covered by `crates/anneal-store/tests/outcome_disk.rs` with a simulated
  disk, not here.
