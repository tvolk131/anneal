# pnpm installation sharing: store-only vs portable snapshot

> **Scope:** pnpm-level costs behind the `pnpm_workspace` sharing design.
> These are not end-to-end Anneal timings. The 30-worktree Anneal scale run
> is recorded separately in [outcome-scale](outcome-scale.md).

## Question

Ten to thirty worktrees of one repository need the same pnpm installation.
Four designs were considered:

| Design | Installs per N worktrees | Problem |
|---|---|---|
| Share the package store only | N | Each worktree pays pnpm's link and metadata cost |
| Install at a stable absolute path | 1 | Shims would point outside each script sandbox, at a tree that other checkouts rewrite |
| Share only when a script declares `deterministic = True` | 1 or N | Ties install reuse to script cache policy, which is unrelated |
| **Portable snapshot** (chosen) | 1 | Requires rewriting pnpm's three records of its install directory |

In the default isolated layout (also checked with `nodeLinker: hoisted`),
pnpm 11 writes its install directory in exactly three places: `.bin` shell
shims (`NODE_PATH`, `cmd-shim-target`), `node_modules/.modules.yaml`
(`storeDir`, plus a `prunedAt` timestamp) and
`node_modules/.pnpm-workspace-state-v1.json`. A diff of two real installs
in different directories confirmed this. Every package link is relative,
and package files come from the store. With `enableGlobalVirtualStore` or a
`virtualStoreDir` outside the package, links point into the private store
or outside the package. Neither layout can be restored into a script
sandbox, so the install fails instead (see
[the persistent-state model](../pnpm-workspace.md#persistent-state-model)).

## Method

`scripts/architecture-pnpm/measure.py`, run inside `nix develop` with
pnpm 11.1.2 and Node 22 on an Apple M4 Pro (14 cores), APFS. The script
builds an offline synthetic registry. It has 400 packages, each depending
on up to two earlier ones. Twenty have bins that import an undeclared
hoisted package. The workspace has a root and 4 members. The store is
seeded with `pnpm fetch`, as the store-seed action does.

- **store-only**: per worktree, clone the seed store and run
  `pnpm install --offline --frozen-lockfile --ignore-scripts`.
- **portable**: one install followed by `PORTABLE_MODULES`, read verbatim
  from `crates/anneal-rules/src/pnpm_workspace.rs`. Each worktree then gets
  a copy-on-write clone of the root and member `node_modules`. The install
  directory is deleted, then every worktree runs a bin through `pnpm run`
  from the root and from each member.

Each run also installs in a second directory at a different depth. It
compares both portable trees byte for byte, including symlink targets, and
scans pnpm's own files for the install path. Raw rows are in
[architecture-pnpm.jsonl](history.zip).

## Results

| Worktrees | Store-only installs | Store-only total | Portable installs | Portable install | Rewrite pass | Clone total (all worktrees) |
|---:|---:|---:|---:|---:|---:|---:|
| 30 | 30 | 70.45 s (median 2.38 s) | 1 | 4.17 s | — | 26.95 s |
| 5 | 5 | 7.43 s (median 1.34 s) | 1 | 1.89 s | 0.27–0.35 s | 3.18 s |

- Both runs produced byte-identical portable trees from different install
  directories, and no pnpm file recorded the install path.
- Root and member bins resolved the hoisted package through the rewritten
  `NODE_PATH` in every worktree after the install directory was gone.
- The rewrite pass, including Node startup, adds about 0.3 s to the one
  install. The 30-worktree portable install time (4.17 s) was taken during
  concurrent machine load. The 5-worktree run is the cleaner figure.
- The clone column uses Node's `cpSync` file by file. It stands in for
  Anneal's snapshot restore, which has its own costs and is measured by
  the Anneal scale run.

## Limits

- One machine, one pnpm version, a synthetic dependency graph.
- Lifecycle scripts stay disabled, as in `pnpm_workspace`.
- Package contents are not scanned. They come from verified archives and
  are hardlinked or cloned from the store, never written by pnpm.
