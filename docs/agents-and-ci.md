# Multiple worktrees and CI

## Set a shared budget

Give each agent its own Git worktree. Run the same Anneal version with its
matching `anneal-rustc-wrapper` in each. The default user store shares
immutable content. Each worktree owns its writable Cargo targets, pnpm installs,
build explanations and test history. Commands in the same worktree serialize.

For interactive work across several checkouts, try
`anneal --performance-profile agents config show --explain`. Set
`ANNEAL_PERFORMANCE_PROFILE=agents` across those worktrees to use that
budget. [Measure your edit workload](benchmarks/edit-agents.md) before
choosing a budget for a whole CI batch. The
[3, 6 and 10 worker comparison](benchmarks/concurrent-edits.md) shows how
a smaller budget can reduce peak memory while increasing batch time.

For a fixed budget, start with a modest limit in each
agent's environment and adjust it based on CPU, memory and disk pressure.

```sh
export ANNEAL_MACHINE_JOBS=2
anneal doctor //:anneal
anneal check //:anneal
anneal test '//:anneal[test:unit:anneal-core]'
```

To persist that budget across worktrees, put `machine_jobs = 2` in the
`[execution]` table of `~/.config/anneal/config.toml`. The [automatic profile](settings.md#automatic-profiles)
can estimate a starting point from CPU and memory limits. On a busy HDD,
start with an explicit low limit because the profile cannot measure contention
from other VMs.

Use the same positive limit and same store path for all participating processes.
`--machine-jobs N` overrides the environment for one command. The default
is unlimited across worktrees. `--jobs N` still controls local action
parallelism. To specify the shared store explicitly, set `ANNEAL_STORE_DIR`
to the same absolute directory. Setting it to `local` isolates each checkout.

Anneal admits up to N action misses and, independently, N wrapped Cargo
compilations. Separate pools let a Cargo action hold the sole action slot
while its compiler runs. A cache hit needs no slot in the corresponding
pool. Compiler slots also work with `ANNEAL_RUSTC_CACHE=0`. A budgeted
Cargo action requires the wrapper and a working local Unix socket.
File locks release on exit or crash (`SIGKILL`), and stale metadata files from
terminated processes are swept automatically on the next budgeted admission.
This is cooperative scheduling. Cargo probes,
analysis, arbitrary child processes inside a command and other applications
can still consume resources. There are no OS CPU, memory or disk quotas.
Budgeted waiters coordinate in cooperative FIFO order across worktrees sharing
a store (with a brief stall fallback so a paused process cannot deadlock the
pool). Under critical host memory pressure or very low free store disk space
(< 512 MiB), multi-slot budgets automatically throttle to 1 active slot so
builds keep making forward progress without thrashing. Set
`ANNEAL_MIN_FREE_BYTES` (for example `2G`) to opt in to a hard free-disk floor
that fails fast before admitting new budgeted misses. Unbudgeted runs skip
slot registration and incur no extra lock overhead.

Run `anneal resources` (or `anneal resources --json`, aliases `jobs` and
`agents`) to inspect machine-wide active jobs, FIFO waiters, slot use across
the `action` and `rustc` pools, host CPU/RAM/disk headroom, lock/recovery
status, and hints (such as mismatched budgets or low disk space). The command
is read-only and never creates a store or mutates workspace state. Cross-worktree
records store only hashed workspace identifiers, PIDs, pool/slot state, limits,
and timing — never command arguments, environment variables, or other worktrees'
paths.

The [ten-worktree measurements](benchmarks/agents.md)
show how the limit affects peak memory and the first and last agents to finish.
The [recovery tests](benchmarks/concurrent-recovery.md) cover waiter and
producer cancellation, slot release, input isolation and concurrent GC.

Run `anneal cache stats --physical` to inspect storage. See
[retention](retention.md) for opt-in automatic cleanup and
[pnpm sharing](pnpm-sharing.md) for the boundary between reused packages
and private installations.

Eligible deterministic stateless actions share a producer claim across
checkouts using the same store. A peer waits up to ten seconds and checks
the cache again before executing. It can run independently after a timeout
or failure. This includes isolated Cargo compile-and-test actions. Only a
successful Cargo test can satisfy a waiting peer. Explicit `test --failed`
retries bypass the claim and result cache. Other tests and mutable workspace
state stay separate.

On macOS the linker can embed checkout-specific object paths in a Mach-O
debug map. Anneal scopes Cargo build outputs with debug information to
the canonical checkout path. Portable compiler inputs still share. For
a distributable build that needs no debugger information, use
`--debug-info none` to allow cross-checkout build hits. The
[polyglot benchmark](benchmarks/polyglot-agents.md) checks byte stability
across concurrent builds, edits and reverts.

## Short feedback loops

- [`anneal verify`](verify.md) runs affected checks, tests and builds together.
  Use `anneal verify --quick` for focused feedback, `anneal retry` after a
  failure and `anneal status` to inspect the last recorded verification.
- `anneal describe`, `owners`, [`impact`](impact.md), `deps`, `rdeps` and `tests-for` inspect targets,
  generated routes and relevant tests without running builds.

- [`anneal plan --json`](plan.md) lists affected targets, dependency paths and
  suggested commands for uncommitted changes. Use `--base origin/master` on
  a branch. Each suggestion includes an argument array for direct execution.
- [`anneal test --case`](cargo-check.md#run-one-test-case) selects a single
  Rust libtest case. A subsequent `test --failed` preserves that selection.

- `anneal doctor` checks the sandbox, workspace, store and clone support.
  Supply one target to exercise analysis and toolchain resolution, which
  can run metadata queries. Doctor does not run automatic maintenance.
- `anneal check //...` asks for each available check group. It skips
  unsupported targets and fails if the selection has no checks. This runs
  [Cargo checks](cargo-check.md), declared pnpm checks and
  [Python syntax checks](python.md).
- `anneal test --failed` retries the last failed or blocked test actions
  and their dependencies. It reanalyzes their owners, so a formerly passing
  target can be removed without blocking the retry. It bypasses cached
  test results. The default unit of selection is the test action, often a whole binary. A retry updates the
  selection. A successful retry clears it. An empty affected selection
  leaves the previous run intact. Run the full suite before merging.
- `anneal build //:anneal --explain` compares with the last successful
  single-target build. [Inspect the saved decision](explain.md) later
  with `anneal explain //:anneal --trust`.

## Prepare native checks in a fresh worktree

If the project declares [generated copies](materialize.md), use
`anneal materialize --check` on consumers with tracked files **before**
refreshing them. This detects drift in the committed copies. Use
`anneal setup` on consumers with ignored files before
starting native services or exporting an API schema. A successful sandbox
build can leave those files absent from the worktree.

For example, the [FastAPI study](benchmarks/agent-polyglot.md) used
`//backend:bundle` and `//frontend:bundle` for generated constants.
With both configured as ignored copies, the following job can check
the public client in a clean checkout. Prepare the project's Python
environment, application settings and npm dependencies first.

```sh
set -e
anneal setup
(cd backend && python -c 'import app.main, json; print(json.dumps(app.main.app.openapi()))' > ../frontend/openapi.json)
(cd frontend && npm run generate-client && node_modules/.bin/biome format --write src/client)
git diff --exit-code -- frontend/src/client
(cd frontend && npm run build)
```

Use the public deployment settings for this example to exclude local-only
routes. Run the project's database and browser suites with their required
services. In trusted checkouts, add the required commands to
[`[[verify.native]]`](verify.md#run-declared-native-checks) and run
`anneal verify --with-native` for one recorded verdict. Review scripts
before opting in. The host phase runs outside the sandbox and machine
job budget. Keep it disabled on untrusted pull requests. CI should check
`ok` and `complete` and inspect any remaining advisory commands.

## Use affected tests in CI

Fetch the base branch and enough history for a merge base. For Actions, use
`actions/checkout` with `fetch-depth: 0`. In a Linux runner with a working
Bubblewrap sandbox, pinned tools and a trusted cache endpoint, run the
following inside the configured build environment. Replace `origin/master`
with the actual PR base.

```sh
set -eu
anneal doctor --require-enforced
anneal affected --base origin/master --explain --format json
anneal test --require-enforced --remote-cache-read-only --base origin/master --json
```

To distribute tests, give each runner a different [shard](sharding.md)
such as `--shard 1/4` and use the same timing file on all four runners.
The [CI demo](benchmarks/ci.md) exercises a populated cache, clean checkouts
and changed packages, including a deliberately failing test.

Set `ANNEAL_REMOTE_CACHE` to the configured HTTP cache URL or to `gha` in
an environment that provides both `ACTIONS_RESULTS_URL` and
`ACTIONS_RUNTIME_TOKEN`. Omit it for a local-only run. Use isolated stores
for untrusted jobs. Keep write credentials out of those jobs and enforce
read-only access on the server. Allow trusted main-branch jobs to populate
the cache and run `anneal test //...` there. A remote outage falls back to
local execution. macOS cannot meet the Linux enforcement floor.

With `--json`, build, check and test print a single JSON document on stdout.
Check the exit status and the top-level `ok` field. Version 1 action records
include `action`, `code`, `cache` (`local`, `remote` or `none`), process and
test exit codes, and available failure details. Codes include `ok`,
`dependency_failed`, `action_failed` and `test_failed`. The best-effort `diagnostics` array parses Rust compiler errors and panics,
Python exceptions, TypeScript diagnostics and Node failures. The `cases` field
reports recognized libtest, unittest and TAP or Node case counts. Parsed test failures may include case
names. The `summary` counts executed, skipped and local or remote hits.
When enabled, `remote` reports action downloads, uploads, misses, errors,
blob counts and byte totals. Several actions can use the same blob.
A command error can have an `error` object instead of actions. Argument
parsing errors and human warnings go to stderr. Treat raw diagnostic output
as potentially sensitive.

The [macro reuse benchmark](benchmarks/macros.md) checks fresh worktrees
against cold builds. CI gates output equality, compiler reuse, no-op hits
and APFS sharing. Wall time is recorded for investigation.


## Reproduce the concurrency checks

After building Anneal in the Nix shell, run
`python3 scripts/stress-worktrees.py target/debug/anneal --rounds 10`.
Each round builds matching and differing inputs concurrently, compares the
executed outputs, cancels a build, recovers in its checkout, collects the
disposable cache and rebuilds. CI runs three rounds on each platform and
[checks the recorded agent benchmarks](benchmarks/gates.md). Regression
thresholds for time and memory are optional and require comparable runners.
