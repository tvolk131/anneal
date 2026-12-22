# npm warm build hygiene: ledger runner vs executor pruning

Measured 2026-12-17 with `scripts/architecture-npm`. The package has vite
5.4, React 18 and TypeScript 5.6. It has two `npm_workspace` build scripts:
`vite build` with `output_dirs = ["dist"]`, and `tsc --noEmit`, which writes
an undeclared `tsconfig.tsbuildinfo`. Each binary runs one hermetic
`verify --full`, one incremental warm-up (the cold populate), then five
one-line source edits under `verify`.

- **old**: frozen debug build with the epoch-1 runner. It recorded created
  files in `.anneal-npm-warm/created.json` and cleaned them up in JS on the
  next run.
- **new**: debug build with the epoch-2 runner. It has no ledger: warm state
  declares no paths, so the executor's `retain_inputs` keeps only the staged
  inputs and the private `node_modules`. The runner only drops new top-level
  `node_modules` entries.

The `reused` column counts warm trees whose `package.json` kept its inode
across the run, which means they were synced in place rather than rebuilt.

| binary | step | ms | warm trees | reused | warm KiB |
|---|---|---:|---:|---:|---:|
| old | hermetic | 19815 | 0 | 0 | 0 |
| old | warm-up | 5820 | 2 | 0 | 130340 |
| old | edit 1 | 1846 | 2 | 2 | 130340 |
| old | edit 2 | 1721 | 2 | 2 | 130340 |
| old | edit 3 | 1941 | 2 | 2 | 130340 |
| old | edit 4 | 2044 | 2 | 2 | 130340 |
| old | edit 5 | 1494 | 2 | 2 | 130340 |
| new | hermetic | 11178 | 0 | 0 | 0 |
| new | warm-up | 3872 | 2 | 0 | 130316 |
| new | edit 1 | 1480 | 2 | 2 | 130316 |
| new | edit 2 | 1415 | 2 | 2 | 130316 |
| new | edit 3 | 2146 | 2 | 2 | 130316 |
| new | edit 4 | 1368 | 2 | 2 | 130316 |
| new | edit 5 | 1149 | 2 | 2 | 130316 |

The median warm edit was 1846 ms for old and 1415 ms for new. Every edit
reused both warm trees in both binaries, so dropping the ledger kept the warm
win: an edit costs about 1.5 s against 4–6 s to repopulate cold. The
host was an Apple M4 Pro (14 cores) on macOS 27.2 with Node 22.22 and
npm 10.9.

Limits:

- Other agents were building on the same host at the time, so wall times
  vary by about ±40% between repeats. Treat the old/new difference as "no
  regression", not as a speedup.
- The hermetic and warm-up rows include `node_modules` materialisation and
  first-use store work, which differ between the binaries for reasons
  unrelated to this change.
- Both binaries are debug builds. The run did not cover Linux, where
  `node_modules` is a read-only bind mount.

Reproduce with:

```sh
nix develop --command scripts/architecture-npm OUT_DIR 5 /path/to/old/anneal /path/to/new/anneal
```

The first run resolves the lockfile from the npm registry. The workspaces
are deleted after each binary finishes; `OUT_DIR/template` is kept.
