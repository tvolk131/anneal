# Generated copies for editors: `anneal gen`

Managed builds, tests and verification read generated files from the
store. They never write them into the checkout. Editors, language servers
and native commands such as `node --test` or `cargo run` read the
checkout, so they need copies. `anneal gen` writes those copies only when
you run it.

```sh
anneal gen            # write or refresh every configured copy
anneal gen --check    # report fresh and STALE copies, write nothing, exit 1 if stale
anneal gen --watch    # regenerate after source edits settle
anneal gen //web:web  # only one configured consumer
```

`gen` uses the same `[[materialize]]` entries as `anneal setup`. It adds
no configuration and does not relax any existing rule.

| Entry | `gen` uses | Rules |
|---|---|---|
| no `tracked` list | the setup writer | Every destination must be gitignored. Files are read-only, written by temporary file and rename, and recorded in `.anneal/materialized`. |
| `tracked = [...]` | the refresh writer | The generated set must match the list exactly. A file is replaced only while it matches HEAD and the index. |

Unlike `anneal setup`, `gen` also refreshes tracked groups and does not
run `[[setup.install]]` commands. Unlike `anneal materialize TARGET`, it
requires a configured entry. The producers run as they do in a build,
under the workspace lock, and only the producer subgraph runs. The
consumer itself never runs.

## What a run changes

- **Identical bytes are not rewritten.** The file and its modification
  time stay as they are, so editors, `tsc --watch`, Vite and Cargo do not
  rebuild. When a Rust edit leaves the exported OpenAPI byte-identical,
  the client generator and frontend hit the cache and every copy keeps its
  mtime.
- **Removed outputs are pruned.** If a generator stops producing a file,
  for example a schema module, `gen` removes the copy it wrote earlier.
  It only removes a file whose bytes still match the manifest.
- **Edits are refused, not overwritten.** If you edit a copy, `gen`
  reports `refused <path> — edited since materialized`, keeps your file
  and exits 1. It still updates the other files. Save the edit in the
  generator's source, then restore the copy with
  `anneal materialize TARGET --force`.
- **Tracked copies need a clean commit.** If a tracked copy has
  uncommitted changes, `gen` stops with an error before it replaces any
  file in that group. Commit or reconcile the first refresh before you
  refresh again.
- Groups are independent. A stale or refused group does not stop later
  groups. An error, such as a destination that is not ignored or a dirty
  tracked copy, stops the run.

Exit status: 0 when every copy is current or updated; 1 when `--check`
finds stale copies, a copy was refused or a producer failed; 2 for errors.

## Watch

`anneal gen --watch` runs once, then scans the files Git can see
(tracked and untracked, not ignored) every `--interval-ms` (default
500). When content changes it waits until no further change for
`--debounce-ms` (default 300). An editor's save, a formatter pass or a
branch switch then results in one run. If files keep changing, it runs
after 20 debounce periods anyway.

- The scan excludes every path `gen` may write: tracked copies and every
  path in `.anneal/materialized`. Ignored copies are invisible to Git
  anyway. So the watch's own writes never start another run.
- The snapshot is taken before each run. An edit made during a run starts
  the next run.
- No lock is held between runs. `anneal build`, `anneal verify` and other
  commands can run while a watch waits.
- Settings and `anneal.toml` are reloaded for every run.
- A failed run prints its error and the watch continues. `--max-runs N`
  stops after N runs and returns the last status. Ctrl-C returns 130.
- `--watch --check` reports freshness after every change without writing.

Editing a copy does not start a run, because copies are not inputs. The
next run reports the edit.

The watch requires a Git checkout within the snapshot limits used by
`anneal watch` (25,000 files, 256 MiB). Run `anneal gen` directly in
other workspaces.

## Builds never write copies

`anneal build`, `test`, `check`, `verify` and `watch` do not call `gen`.
After a source edit, managed tests see the new generated files in their
sandbox immediately. The checkout copy stays as it was until you run
`anneal gen`. `anneal gen --check`, `anneal setup --check` and
`anneal verify` report the difference. Verification reports edited
copies and generated files tracked in Git, but it never rewrites them.
To keep editor copies current automatically, run `anneal gen --watch`
in a terminal next to your editor.

## Example: Rust → OpenAPI → TypeScript → frontend

[`examples/confidence-gen`](../examples/confidence-gen) is a standalone
workspace:

1. `//api:api` builds a Rust crate. Its `openapi` binary prints the
   OpenAPI 3.1 document for the orders API.
2. `//api:openapi` runs that binary as a deterministic genrule.
3. `//codegen:client` turns the document into a dependency-free
   TypeScript package (`package.json`, `index.ts`, `models/*.ts`).
4. `//web:web` routes the package to `web/generated/client`. Its tests
   and build import it with Node type stripping.
5. `//docs:openapi` routes the document to the committed
   `docs/openapi.json` as a tracked group.

[`tests/confidence_gen.rs`](../crates/anneal-cli/tests/confidence_gen.rs)
runs this chain end to end. It also runs the frontend tests natively
from the checkout after `gen`. The genrule tests in the same file cover
pruning, edit refusal, a dirty tracked copy, debounce and self-triggered
runs without toolchains.

`scripts/confidence-gen/measure.py` records timings and mtimes.
Measured on darwin-arm64 with the development shell and a warm local
store (December 2026):

| Step | Wall time | Checkout effect |
|---|---|---|
| `gen --check` in a fresh copy, which builds the producers | 2.2 s | 4 STALE, committed document fresh |
| first `gen` | 0.29 s | 4 written |
| repeated `gen` | 0.25 s | 4 unchanged, mtimes kept |
| Rust implementation edit, `build //web:web` | 0.98 s | exporter reruns, generator and frontend build cached |
| then `gen` | 0.37 s | 4 unchanged, mtimes kept |
| API field added, `test //web:web` | 2.2 s | copies untouched |
| then `gen --check` | 0.18 s | `models/Order.ts` and `docs/openapi.json` STALE |
| then `gen` | 0.47 s | only `models/Order.ts` written, document updated |
| `gen --watch`, API edit until idle | 1.9–5.0 s | one run, no self-triggered runs |
| `gen --watch`, implementation edit until idle | 1.6–2.5 s | one run, copies unchanged |

Cargo state was warm from earlier runs in the same scratch directory, so
the cold row understates a first Rust build. Watch rows give the range of
two runs on a machine shared with other builds.

### Generated packages

The client is a directory output with its own `package.json`. We
compared three ways to consume it:

- **Relative import of a routed directory (used here).** The frontend
  imports `../generated/client/index.ts`. Managed builds receive the
  directory in the sandbox, and `gen` gives editors the same bytes. No
  package manager runs, so no lockfile changes and no install step is
  needed after regeneration. Pruning keeps removed modules from
  lingering.
- **Workspace package (`workspace:*` or `file:`).** This gives an import
  by name such as `@orders/api-client`. The lockfile then records a
  generated path, and the package manager must link it before
  generation. A fresh checkout needs `gen` before install, and changing
  the package's dependencies changes the lockfile. Use it only if the
  generated package must be published or shared by several frontends.
- **Committed package.** This is supported as a tracked group, but every
  API change then needs a commit before the next refresh, and reviews
  include generated churn. Keep it for distribution policies that
  require it.

The generated package keeps no timestamps and sorts unordered input.
This matters for the byte-unchanged cutoff: a generator that embeds a
build time or a random order defeats both the action cache and mtime
stability.

## Remaining limits

- Only a Git checkout can be watched. There is no OS notification
  backend, so latency is about the scan interval plus the debounce.
- `gen` has no JSON output yet. Editor integrations parse the per-file
  lines (`wrote`, `unchanged`, `pruned`, `updated`, `fresh`, `STALE`,
  `refused`).
- A watch does not reinstall native dependencies. Run
  `anneal setup --install` after a lockfile change.
