# Node installs across worktrees: shared seed, staging and warm npm

Measured 2026-12-17 with `scripts/virtualization-node/run.py` and a **debug**
build, on an Apple M4 Pro (14 cores, APFS, macOS 27.2) with Node 22.22,
npm 10.9 and pnpm 11.1. Other agents were building on the same host, so
wall times vary by up to ±50% between repeats. Read the timings as
comparisons, not absolute figures. The final release numbers belong to the
release benchmark run. Raw rows are in
[virtualization-node.jsonl](history.zip), tagged by `suite`.

## 30 worktrees, one install

`suite = worktrees-30`. One repository holds a pnpm workspace with 300
synthetic registry packages (20 with bins) from a loopback server, and a
workspace member whose own `bin` the build runs. It also has a small npm
package. The script adds 29 Git worktrees and runs incremental
`verify --full` in each with one shared `ANNEAL_STORE_DIR`.

| step | runs | median ms | pnpm installs | npm installs | seeds | fetches |
|---|---:|---:|---:|---:|---:|---:|
| first worktree | 1 | 3877 | 1 | 1 | 1 | 300 |
| worktrees 2–30 | 29 | 1385 | 0 | 0 | 0 | 0 |
| source edit (both builds) | 5 | 1473 | 0 | 0 | 0 | 0 |
| member manifest edit | 3 | 5598 | 3 | 0 | 0 | 0 |

- The loopback registry served 300 requests in total, one per package.
- Every later worktree reused the one seed and both installs. It ran only
  its two build scripts. Those are opt-in cacheable, so they execute once
  per worktree.
- A member manifest edit reinstalls from the stored seed, which the
  executor stages as a private writable copy. It never re-fetches.
- The shared store used 5.6 MiB. The 30 worktrees' `.anneal` directories
  took 36 MiB in total.

## Writable pnpm seed

The install now declares the store seed with `writable_dependency_tree_input`.
Before, it got a read-only tree, and a `cpSync` plus `chmod` in the sandbox
made a writable copy.

- **Isolation.** `crates/anneal-cli/tests/virtualization_node.rs` checks
  that the stored seed's `objects` are byte-identical after every install
  and reinstall. It also checks that scripts see neither `.pnpm-store` nor
  the seed, and that a script's writes and outside links never reach the
  store, the package or other worktrees.
- **Mode bits.** In an install sandbox, seed files were `0644` and
  directories `0755`. pnpm 11 updated `v11/index.db` in place without any
  `chmod`. The resulting `node_modules` files are `0644` with `0755` bins,
  as with the old in-sandbox copy. Nothing is group- or
  world-writable.
- **Timing.** A 300-package seed has more than 256 entries, so on APFS it
  is staged as one clone of a sealed template. A reinstall (member manifest
  edit) took 3.0–6.1 s end to end across runs. Most of that is
  `pnpm install` and the portability pass.
- **Linux.** A cold writable tree is copied file by file there, with every
  blob verified, instead of being bind-mounted. That cost scales with the
  seed's file count and is paid once per seed key per machine, not per
  worktree or per edit. That is because the install is shared, and source
  edits never reinstall. This run did not measure Linux.

## Warm npm vs fresh staging

The same one-line edit under `fe/`, timed first as an incremental
`verify //fe:app`, which reuses the warm private `node_modules` through
`npm-script-warm`. It is then timed hermetic, which stages `node_modules`
fresh on every run. `clone` uses the default staging: one APFS clone for
trees of at least 256 entries. `perfile` sets `ANNEAL_TREE_CLONE=0`.

| suite | tree | binary | warm median ms | fresh median ms |
|---|---|---|---:|---:|
| `npm-staging-vite` (no-op build) | 109 packages, 2442 entries | clone | 1093 | 979 |
| `npm-staging-vite` (no-op build) | 109 packages, 2442 entries | perfile | 1356 | 1267 |
| `npm-staging-large` (no-op build) | 271 packages | clone | 4318 | 4297 |
| `npm-staging-large` (no-op build) | 271 packages | perfile | 4159 | 4177 |
| `npm-vite-build` (`vite build`) | 109 packages | clone | 1795 | 1983 |
| `npm-vite-build` (`vite build`) | 109 packages | perfile | 3085 | 2396 |

On macOS, fresh staging is within noise of warm reuse at both tree sizes,
with or without whole-directory cloning. The warm tree's drift sync and
layout check walk the tree too, so warm reuse saves little over staging it
again. On Linux, a read-only dependency tree is a bind mount, while a cold
warm tree is a per-file writable copy. That favours fresh staging further.

Warm npm stays enabled for compatibility.
Dropping it would show incremental builds a read-only `node_modules`, as
hermetic builds already see. Tools that write caches there, such as
`node_modules/.cache` or `.vite`, would then have to tolerate `EACCES`.
A writable fresh copy would cost a per-file copy on Linux every time.
The large-tree per-file series stopped after one round when scratch usage
reached 1.4 GiB, above the intended 1 GiB limit.

## Reproduce

```sh
nix develop --command python3 -B scripts/virtualization-node/run.py \
  --anneal debug=target/debug/anneal --scratch target/virtualization/node/bench \
  --out /tmp/node.jsonl
# npm staging, vite-sized tree without the vite build; repeat with ANNEAL_TREE_CLONE=0
nix develop --command python3 -B scripts/virtualization-node/run.py \
  --anneal clone=target/debug/anneal --scratch target/virtualization/node/bench \
  --worktrees 2 --packages 20 --bins 2 --edits 8 --reinstalls 0 \
  --npm-deps vite --no-vite --out /tmp/npm.jsonl
```

`--npm-deps` resolves its lockfile from registry.npmjs.org once. npm's
metadata cache and the lockfile stay in `--scratch`. The `large` variant
needs about 1.3 GiB of scratch for two worktrees, because each staged copy
counts in full there.
