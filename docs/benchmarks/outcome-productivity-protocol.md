# Outcome productivity protocol: native tools vs Anneal

This protocol lets people and agents repeat the
[outcome productivity study](outcome-productivity.md) on the same pinned
project with the same independent grader. It is written for multi-hour
sessions. Report only durations you observe, never extrapolations.

## What is compared

Each participant takes the same polyglot project through four cumulative
stages in one session. One arm works natively with Nickel, Cargo, Node and
pnpm, plus project scripts. The other arm works on the same sources
configured for Anneal, with the native tools still on `PATH`.

| | Native arm | Anneal arm |
| --- | --- | --- |
| Sources | Git tree `bb34bbc9` (`examples/polyglot` at `934726a7`) | Same tree |
| Build description | `tools/gen.sh`, `tools/check.sh`, `tools/release.sh`, `tools/smoke.sh` | The tree's `BUILD` files, `anneal.toml`, `macros.bzl` |
| Project check (definition of green) | `tools/check.sh` | `anneal test //...` |
| Release archive | `tools/release.sh` → `dist/polyglot-release.tar.gz` | `anneal build //release:bundle` |
| `DEVELOPING.md` | Native commands | Anneal commands and `anneal setup` |
| Tools on `PATH` | nickel, cargo, node, pnpm, npm, npx, python3, tar, read-only git | The same, plus the frozen `anneal` |

Both arms receive identical stage briefs and an identical session prompt.
Neither mentions Anneal or the other arm. The project's service name,
`anneal-polyglot-demo`, appears in both.

## Stages

Briefs are in [`scripts/outcome-productivity/fixture/stages`](../../scripts/outcome-productivity/fixture/stages).
Each is shown only after the previous one is submitted.

1. **Cross-language feature.** Add a pagination record and an export
   flag in Nickel. Carry them through Rust types, generated TypeScript,
   a new `api-server --catalog` command, the web client and the build
   manifest. Add tests.
2. **Validation and version bump.** Enforce the API schema version 2, a
   Nickel range contract and TypeScript validation. Add identical
   page-size clamping rules in Rust (`--page-size`) and TypeScript
   (`effectivePageSize`). Update invalidated tests.
3. **Recovery.** When this brief appears, the harness merges an
   unfinished teammate change into the workspace. It adds a `metrics`
   flag to the configuration without schema support. It also adds a Rust
   and a TypeScript test for the new catalog item, broadens the web test
   glob, and renames the export title in the web client (`Data Export` →
   `Data export`). The build turns red and the two catalogs disagree.
   Participants must keep the teammate's feature and tests.
4. **Release.** Add `api-server --version`, bump `api_version` to 2,
   add `etc/catalog.json` to the release archive and extend the release
   smoke check.

## Isolation

`scripts/outcome-productivity/op.py prepare` creates one directory per
participant below `target/outcomes/productivity/runs/<run>/<id>/`.

- `ws/`: the workspace, extracted with read-only `git archive` from the
  pinned tree and committed to a private scratch Git repository.
  `GIT_CEILING_DIRECTORIES` stops Git discovery from reaching the shared
  checkout.
- `home/`: private `CARGO_HOME`, pnpm store, npm cache, XDG directories
  and `TMPDIR`. `ANNEAL_STORE_DIR=local` keeps the Anneal store inside
  the workspace.
- `state/`: briefs, logs, snapshots and grades, outside the workspace.
- `ws/.harness/env.sh`: the captured `nix develop` environment with the
  wrapper directory first on `PATH`.

Participants are told to stay in the workspace, use no network, start no
subagents and use only read-only Git. The wrapper refuses mutating Git
subcommands and Git outside the workspace. It allows read-only porcelain
and the read-only plumbing that tools run themselves (`check-ignore`,
`ls-tree`, `cat-file`, `rev-list` and similar); run r1 used a narrower
list, which blocked Anneal's own `check-ignore` calls. It does not prevent file
reads elsewhere. Audit transcripts for accesses to `scripts/`, `docs/`
and other `target/outcomes/` directories, and report every one.

The dev shell is captured once with
`nix develop --offline --profile target/outcomes/productivity/devshell-profile`.
That profile is a GC root, so a concurrent `nix store gc` cannot remove
toolchains mid-session. Remove the profile links when the study is over.

## Measurements

| Metric | Source | Notes |
| --- | --- | --- |
| Elapsed time per stage | `state/stages.jsonl` reveal and submit timestamps | Wall clock, including thinking time. |
| Elapsed time to a correct change | First submitted snapshot at or after the stage that passes that stage's hidden checks, the participant's own tests and the project check | Null when no snapshot passes. |
| Correctness and regressions | `state/grades.json` from `op.py grade` | Graded independently on a copy of each snapshot. |
| Tool work | `state/tools.jsonl` from the PATH wrappers | Agent-issued calls exclude calls nested under a wrapped tool or a workspace script. Includes wall time, child CPU, max RSS and exit status. |
| Workload CPU | Top-level wrapped calls, agent-issued or run by a workspace script | Compare arms with this, not agent-level CPU: native `tools/*.sh` scripts are not wrapped themselves, only the tools they run. Nested calls are excluded because `wait4` already charges them to the parent. |
| Checkpoints | `stage submit` events and snapshots | Sources only. Build state and generated copies are excluded. |
| Disk | `disk` in each submit event, `disk-samples.jsonl` | Workspace, Cargo target, Anneal store, `node_modules`, private home. |
| Transcript activity | Thread activity items, counted after the session | Shell commands, file changes, reasoning and messages. Provider-dependent. |
| Tokens | Only if the provider reports them | Otherwise record "unavailable". Never estimate. |

Wrappers miss direct executable paths, for example `api/target/debug/api-server`,
and shell builtins. Editor-tool reads and writes never pass through
them. Do not compare scripted command timings with agent elapsed time.

## Independent grader

`grader.py` never relies on a participant's build scripts to judge
behaviour. For each snapshot it does the following:

1. Copy the sources to a fresh directory and delete generated copies.
2. Regenerate them with its own pipeline: `nickel export`,
   `cargo build --bins` into a private target directory, `ts-export` and
   `pnpm install --offline`. The install is retried up to three times
   because Node intermittently aborts on macOS (a libuv `kqueue`
   assertion) regardless of the sources; retries are recorded as an
   informational `b.pnpm_install_retried` check.
3. Probe the binaries (`--health`, `--catalog`, `--page-size`,
   `--version`). Import `@polyglot/client` from a temporary Node script
   to call `validateConfig`, `buildCatalog`, `createHealthResponse` and
   `effectivePageSize`. Build the web manifest.
4. Edit `config/app.ncl` to `max_page_size = 25`, `export = true`,
   `audit_log = false` and, from stage 3, `metrics = false`.
   Regenerate and repeat the probes so hard-coded values fail.
5. From stage 2, run `nickel export` with values 0, 501, 2.5, 500 and 1.
6. Run the participant's `cargo test` and `pnpm run test`.
7. On a pristine copy, run the arm's project check. At stage 4, also
   build the arm's release archive and inspect `etc/catalog.json`,
   `bin/api-server --version`, `etc/app.json` and the manifest catalog.
8. At stage 3, check that the teammate's two tests are byte-identical
   and still run.

A snapshot at stage *L* is correct when every check for stages 0 to *L*,
the participant's tests and the project check pass. A static check that
the smoke test mentions `catalog.json` is recorded for information only.

`op.py validate-grader` checks the grader against
[`reference.py`](../../scripts/outcome-productivity/reference.py). The
untouched baseline must fail every stage, the stage-2 reference plus the
injection must fail stage 3, and each reference stage must pass in both
arms.

## Running a trial

From the repository root:

```bash
PY=python3   # 3.12 or newer; the harness captures the Nix environment itself
$PY scripts/outcome-productivity/op.py validate-grader --run calib
$PY scripts/outcome-productivity/op.py prepare --run r2 --participants p1:native,p2:anneal
$PY scripts/outcome-productivity/op.py brief --run r2 --participant p1   # the exact prompt
# ... run each session; participants call `stage` and `stage submit` ...
$PY scripts/outcome-productivity/op.py grade --run r2
$PY scripts/outcome-productivity/op.py scripted --run r2 --repeats 2   # optional tool-cost replay
$PY scripts/outcome-productivity/op.py report --run r2 --quiet
$PY scripts/outcome-productivity/op.py export --run r2 --out-dir docs/benchmarks --prefix outcome-productivity-r2
$PY scripts/outcome-productivity/op.py cleanup --run r2                # after evidence is exported
```

For human participants, give the printed prompt verbatim. Use a fresh
terminal where only `ws/.harness/env.sh` is sourced. Start timing at
the first `stage` call. Record breaks separately. Assign arms
alternately or at random. Do not let a person work in both arms on the
same project, because the second session would reuse the first one's
design decisions.

For agents, start each session with no history and the same model
settings in both arms. Spawn no helpers. Record provider, model and
effort, and keep the thread ID so its transcript can be audited.

## Offline tests

```bash
python3 -m unittest scripts/outcome-productivity/test_outcome_productivity.py
OUTCOME_PRODUCTIVITY_INTEGRATION=1 python3 -m unittest scripts/outcome-productivity/test_outcome_productivity.py
```

The first command needs no Nix, Cargo or Anneal. It covers injection,
snapshot exclusions, the stage controller, wrapper logging and Git
blocking, script-ancestry classification, grader evaluation on synthetic
observations, time-to-correct and workload-CPU accounting, and evidence
sanitising. The second runs the full
grader validation and needs the dev shell.

## Interpreting results

One session per model and arm measures what happened, not a rate. Model
behaviour varies between runs. Time spent thinking dominates elapsed
time on this small fixture, so tool speed has little room to matter.
Treat differences in elapsed time as anecdotes until repeated sessions
show a consistent direction. Correctness differences can be attributed
to the arm only when transcripts show that a tool caught or missed the
defect.
