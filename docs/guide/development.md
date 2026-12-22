# Daily Development Workflow

Use Anneal's graph queries and targeted execution commands for fast edit-check-test loops while keeping build results reproducible and inspectable.

## Inspect the graph without building

These commands read `BUILD` / `BUILD.anneal` declarations without running native tools or creating `.anneal/`:

```sh
anneal describe                                  # list targets, capabilities, generated inputs
anneal describe //web:web --json
anneal owners web/packages/app/src/index.ts      # package and owning targets (or generated producer)
anneal impact config/app.ncl                     # preview generated routes and policy checks
anneal deps //web:web                            # direct dependencies
anneal rdeps //api:ts_types                      # direct consumers
anneal tests-for api/crates/core/src/lib.rs      # relevant test targets / focused Cargo selectors
anneal tests-for src/lib.py --line 42            # use recorded per-test coverage if present
anneal affected --explain                        # targets affected by uncommitted edits
anneal affected --base origin/main --explain     # targets affected since merge base
anneal why //release:bundle //config:app_config  # dependency path between two targets
anneal why //web:web --since origin/main         # why a target is affected
```

## Plan before running

```sh
anneal plan                         # affected targets and suggested commands for working tree edits
anneal plan --base origin/main      # branch diff against merge base
anneal plan --json                  # machine-readable plan with argv arrays
```

Each suggestion includes an exact `argv` array you can execute directly (always quote bracketed labels such as `'//:app[test:unit:core]'` in a shell).

## Fast inner loop: check, targeted test, and run

```sh
anneal check //...                                        # run all available [check] groups
anneal check //api:api                                    # Cargo check, pnpm check/typecheck, or Python syntax check
anneal verify --quick                                     # focused feedback on current Git edits
anneal test '//:app[test:unit:core]'                      # one Cargo unit test binary
anneal test '//:app[test:unit:core]' --case tests::parse  # one exact Rust libtest case
anneal test '//:app[test:integration:server:health]'      # one Cargo integration test
anneal test --failed                                      # retry only failed/blocked test actions
anneal run //api:api --bin server -- --port 8080          # build and execute a binary output
```

Important test-selection details:
- `--case` requires one selected Cargo test binary and verifies that a matching case actually ran and passed (catching typos and ignored tests even on cache hits).
- `anneal test --failed` bypasses cached test results and preserves a previous `--case` selection.
- `anneal verify --quick` is for fast iteration only; always run full verification before handing off work.

## Inspect outputs, diffs, and build explanations

Never guess what a target produced or why an action reran:

```sh
anneal build //release:bundle --explain         # compare against previous successful single-target build
anneal explain //release:bundle --trust --json  # inspect saved decision, cache provenance, and trust grade
anneal outputs //release:bundle                 # list generated paths, kinds, sizes, and SHA-256 digests
anneal inspect //api:ts_types api-types.ts --text   # read a generated UTF-8 file (up to 1 MiB)
anneal inspect //release:bundle --files         # list all members of trees, wheels, ZIPs, or tarballs
anneal diff //release:bundle --against previous # compare outputs/members with preceding successful build
anneal build //release:bundle --out release.tar.gz  # export one file to a new path (never overwrites)
```

`outputs`, `inspect`, `diff`, and `explain` read local metadata without rebuilding, fetching, or unpacking archives into your working tree.

## Check a generator before trusting its outputs

Use the same commands for a stock rule and a custom Starlark macro. Start
with the tool uncached. Look for clock values, random identifiers, absolute
paths and unstable ordering in generated files.

```sh
anneal reproducibility check //release:bundle --replicates 3
anneal reproducibility diagnose //release:bundle --max-diff-lines 20
anneal cache quarantine --json
```

If the report shows a producer conflict and a downstream key change, fix the
producer first. A consumer can legitimately change when its input changes.
Diagnostic diffs can include output contents. Use `check --json` for automation.

A match covers only the tested executions. For a repeatable custom generator,
declare `deterministic = True` and run the check again to record evidence for
eligible actions. A check never overrides a rule that opted out of caching.

```sh
anneal reproducibility check //release:bundle
anneal build //release:bundle --local-assurance validated
anneal explain //release:bundle --trust
```

Keep the same store, configuration and execution policy. The first build can
still need to populate the cache. Edits that change the action key require
new evidence. To challenge selected hits as you work, add
`--cache-sample-percent 5` to your build.

## Write real behavioral tests

Design tests in `BUILD` targets (`cargo_workspace`, `npm_workspace`, `pnpm_workspace`, `python_workspace`, `command_test`) to verify real runtime behavior, serialization contracts, error handling, and integration edges:

- Exercise actual code paths and generated outputs at runtime (for example, importing a generated schema/client and validating request/response behavior).
- Do not rely on trivial tests whose only check is comparing a generator's output against a checked-in copy.
- Check `cases` counts and `zero_case_actions` in JSON output to confirm tests actually executed rather than silently matching zero cases.

## Look up live BUILD rule syntax offline

```sh
anneal rules
anneal rules cargo_workspace --examples
anneal rules genrule --json
```

`anneal rules` is derived directly from the loader's authoritative schema and works outside a workspace or with broken config files.

## Repeat a check while editing

`anneal watch //app:tests` runs immediately, then rechecks the same scope
when Git-visible file contents change. It catches a revert even when that
leaves no diff. Use `--full` for the whole workspace, `--interval-ms 2000`
to scan less frequently or `--json` for one JSON result per run. The watcher
requires a readable Git snapshot within 25,000 files and 256 MiB.

## Check a service or diagnose a missing input

`anneal dev //:db` starts the declared service graph, checks readiness and
shuts it down. Pass `--src check.py --toolchain python --cmd 'python3 -I check.py'`
to run a client in the same sandbox. Private TCP loopback and browser tests
require Linux. Use private Unix sockets for tests shared with macOS.

For a direct Python or Node script in a sealed `command_test`, run
`anneal sense //:check --json`. This uncached probe reports attempted reads,
writes, environment keys and tool names. Look for misspelled paths, missing
`srcs` and generated files that need a `deps` edge. Observations come from
language hooks in one process. They can miss subprocess or native reads.
Never remove a declaration based on an unobserved input alone.
