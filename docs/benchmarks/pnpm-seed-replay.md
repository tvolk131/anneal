# Replaying Remark with a reproducible pnpm store

The [stock certification baseline](certification.md) found different store
trees under the same action key for the pinned Remark typecheck. Two
independent macOS arm64 checkouts reproduced the problem. A path-by-path
comparison of the CAS tree manifests isolated a single difference in
`v11/index.db`. All package files agreed.

The pnpm 11.1.2 database contained 171 package records. Its MessagePack
values included `checkedAt` timestamps from `Date.now()` in extraction
workers. SQLite page layout can also depend on concurrent insertion order.
The [seed action](../../crates/anneal-rules/src/pnpm_workspace.rs) sets
`Date.now()` to zero only in the workers of the offline, scripts-disabled
fetch. This makes the recorded verification times stale so pnpm may
recheck restored files. The main process, install, and user scripts retain
their normal clocks. After fetch exits, Node's SQLite binding repacks
the v11 index with `VACUUM INTO`. The action key includes the new command.

| macOS arm64 extraction | SHA-256 of the entire store tree |
| --- | --- |
| Original A | `5ef53efbdeb0c4b3432efd7506c73d0e7b2dce562bd18e9914cdb11e323876ad` |
| Original B | `b37245ff8fd957f0b0297addaa13fc28ffba89aa293ff8942bfd6e5a9fd30bb9` |
| Updated A and B | `de5d91db220b1c82130e45e930287a4635d4a29e03c9009aa149e96a40ee7671` |

Both checkouts completed offline installation and typechecking from the
updated seed. A [regression test](../../crates/anneal-analysis/tests/pnpm_scripts.rs)
also evicts just the seed mapping, rebuilds from a pinned tarball with the
HTTP server stopped, and compares the entire tree digest. That test passed
on macOS and enforced Linux arm64. The seed remains local-only. Changes to
pnpm's index format or worker implementation require fresh checks.

## Enforced Linux and checkout identity

The first Linux replay exposed a second problem. The TypeScript launcher
in `node_modules/.bin` referenced `/bin/sh`. The Nix sandbox provides a
declared shell elsewhere. The typecheck exited 126 and its checkout-specific
action key drifted. The original check reported only drift, which the audit
accepted. Anneal now reports the command failure first and returns exit 2
even when the key drifts. Same-key conflicts still reach quarantine.

The install step points private shell launchers at the declared shell when
`/bin/sh` is absent. The standalone Linux build then completed all 174 actions
from a cold store. The offline regression runs the package's executable from
a pnpm script on both platforms.

## Final replay

Both [macOS arm64](history.zip "ZIP member pnpm-seed-macos.jsonl") and [enforced Linux arm64](history.zip "ZIP member pnpm-seed-linux.jsonl")
ran two cold replicates per policy with the final launcher fix. Standard and
normalized each matched 173 of 174 actions with zero conflicts and zero
command failures. The remaining action, `//:remark[typecheck]`, exited 0
but consumed checkout-specific installation state. Its effective key differed
by design. The suite reports `uncertified_divergent` and awards no attestations.
The command succeeds as a build and stays under review for reproducibility.

## Reproduce

Run from a Nix development shell with the built CLI. On Linux add
`--require-enforced` and use the Linux sandbox container.

```sh
python3 -B scripts/rule-assurance/certify.py --anneal target/debug/anneal \
  --include-network --only upstream-remark-pnpm --replicates 2 \
  --jsonl target/remark-replay.jsonl
```
