# Verify an edit

Start in the Anneal workspace root. The default scope is the staged, unstaged
and untracked work in Git, including new packages. Files outside every BUILD
package trigger workspace-wide verification.

```sh
anneal plan                         # inspect the selection without executing
anneal verify --quick               # early feedback, with deferred steps listed
anneal verify                       # all declared checks, tests and builds in scope
anneal verify --base origin/main    # changes since the merge base
anneal verify --since HEAD~1        # literal Git comparison
anneal verify //web:web             # one target and its prerequisites
anneal verify --full                # all workspace targets, also works without Git
```

Anneal uses [the same package and dependency rules as plan](plan.md).
A target or pattern verifies the selected roots and the actions they require.
To include downstream consumers, use change-based selection or `--full`.
Tests, checks and default output builds share one execution graph. A shared
generator runs once. Its failure blocks dependent work while independent
branches can still finish. A lint or formatting check only runs if it belongs
to that graph.

Quick mode uses focused Cargo selectors for understood edits, including local
path consumers. For other targets it runs the first supported operation in
check, test, build order. Some generated prerequisites can still be expensive.
A quick pass covers only the selected steps. Run ordinary verification before
handing off. A clean working tree returns success with no actions and leaves
the previous run available.

## Native follow-up

A pass covers the selected graph actions. For example, a custom Python
check might compare generated version files without exercising the
protocol that uses them. In partially configured projects, look below
the result for suggestions such as `(cd python/ipywidgets && pytest)`.
Review these commands and run them in the project's own dependency
environment. [Refresh generated inputs](materialize.md) first if the
project declares them.

Anneal uses manifest and test layout clues to suggest commands. It
cannot determine what arbitrary custom checks cover, so suggestions can
overlap existing checks or miss required suites. Discovery never runs
these commands. Suggestions are separate from the action counts, pass
status and exit code. See [plan](plan.md#partially-configured-projects)
for the structured output.

## Run declared native checks

For a trusted project with suites outside the graph, declare each required
command in the workspace's `anneal.toml`. For example, the
[FastAPI and ipywidgets replays](benchmarks/native-checks.md) use a client
regeneration diff and a full Python test suite. A project with a Python
environment under `backend` could use the following declaration.

```toml
[[verify.native]]
name = "backend-tests"
cwd = "backend"
argv = [".venv/bin/python", "-m", "pytest", "-q"]
timeout_seconds = 900
```

**Review the configuration and the code it invokes first.** Host checks
inherit the caller's permissions, environment, network access and credentials.
They can modify the checkout. Never enable this mode for untrusted pull
requests. Anneal never promotes a discovered command into this list.

```sh
anneal plan                         # includes configured names
anneal verify --full                # managed graph only, host checks pending
anneal verify --with-native --json  # full graph followed by configured commands
anneal status --json                # check verdict, scope and file freshness
```

Prepare dependencies, services and any required generated copies first.
There is no implicit install or setup. `--with-native` requires at least one
declaration and runnable graph work. It implies `--full` and excludes a
target, diff selection, `--quick`, `--compare` and `--require-enforced`.
Checks run sequentially in declaration order after the graph succeeds.
A failed check leaves later checks eligible to run. Each invocation runs
them afresh, even on a fully cached graph. A script can invoke `anneal setup`.
Only one combined verification may run per checkout.

Use a unique name of 1–128 ASCII letters, digits, dots, underscores or hyphens.
The working directory must exist inside the workspace with no symlink or
`..` components. Use `.` for the root. Anneal launches the argument array
directly with closed stdin and routes both output streams to stderr.
The optional timeout is 1–86400 seconds per command and defaults to 1800.
A timeout or launch error fails the check. Interrupting verification
cancels the running process group.

When checks are configured, the JSON report separates `managed_ok` from
the overall `ok`. Each `native_checks` entry has a name, status and exit
code (null if unavailable). A graph failure leaves requested checks
`blocked`. Plain verification, baselines and retries leave them `pending`.
Either state makes `complete` false. An executed check is `passed` or
`failed`. A failure sets `ok` false and exits 1, even when `complete` is
true. Require **both** fields for a successful complete run. Action counts,
cache hits and the input digest cover only managed work.

`status` and `history` retain native outcomes and a `native_failed` count,
without recording command arguments or output. `failures` includes failed
native checks. Repeat `verify --with-native` after repairs. Baseline
comparison and `retry` operate only on managed actions. Native environment
changes, such as installed dependencies, are outside Git freshness checks.

## Investigate a failure

```sh
anneal baseline create             # full run before editing, saved even on test failure
# Edit the project.
anneal verify --compare baseline --json
anneal failures                    # root failures of the last run
anneal failures --new              # requires a comparison
# Fix the problem.
anneal retry                       # failed or blocked steps against current sources
anneal verify --full --compare baseline
anneal status --json
anneal history
```

A baseline describes the current files when created. It can include uncommitted
edits. Creating another baseline replaces it. Comparison and retry reject
different execution settings. A baseline never turns a failure into a pass.

Comparison matches action names. `same_failure` means the exit codes and
failure evidence match. For parsed cases with details, Anneal compares sorted
case names and messages, ignoring Rust panic thread IDs. Other failures use the
captured output, where timing or path differences can produce `changed_failure`.
Matching symptoms can have different causes. `failures --new`
includes new, changed and unseen failures and failures that were previously
blocked. An unselected or blocked baseline failure stays unverified. A focused
Cargo selector can have a different action name from a full suite.

Retry reloads the affected targets and prerequisites with the current sources.
It bypasses test result hits and can rerun passing siblings in the same test
step. Use `anneal test --failed` for individual failed or blocked test actions.
Re-run verification after a retry to cover the other steps.

History holds the latest 20 nonempty verification runs and an independent
baseline in `.anneal/local/verification-v1.json`. It stores labels, outcome codes,
digests and scope summaries. It omits logs, commands and environment values.
Only verify, baseline creation and retry update this journal.

## Hand off verified work

`anneal status --json` separates the recorded verdict (`run.ok`), scope
(`run.mode`, `run.complete`) and subsequent edits (`freshness.state`). A successful
status query can describe a failing or partial run. Check all three fields.

- `current` means the Git-visible working files match the snapshot taken
  before planning the latest recorded run. The comparison covers file names,
  contents, executable bits and symlink text. It includes untracked,
  non-ignored files and excludes the root `.anneal/` directory.
- `stale` means files changed, even if those edits have since been committed.
  `count` gives the total and `changed_files` lists up to 32 paths. Use
  `verify --full` to include already committed changes.
- `unknown` means no reliable comparison is available, for example without
  Git, on an older record, with submodules or after exceeding the inventory
  limits of 25,000 files, 2 MB of names or 256 MiB of file contents.

Only the latest file inventory is kept. The comparison does not cover external
settings, toolchains, ignored artifacts or the contents of symlink destinations.
An edit outside the selected targets can still mark a run stale.

Verification returns a `warnings` array and prints advisories in human output.
Status retains the first 64 advisories from the last recorded run.
Look for missing Python sources or test modules, changed source files whose
bytes are absent from direct action inputs, previously nonempty test actions
reporting zero cases, and disappearing top-level outputs. The direct-input
check is conservative and can miss copies of identical files. Review
`srcs`, test discovery and [recorded outputs](outputs.md) before handing off.
Advisories leave input declarations, execution scope and exit status alone.

## Locate the right target

These commands read BUILD declarations without executing native tools or
creating a store. Replace the paths and labels with workspace-relative ones.

```sh
anneal describe                    # targets, capabilities and generated inputs
anneal describe //web:web --json
anneal owners web/packages/client/generated/api-types.ts
anneal deps //web:web              # immediate dependencies
anneal rdeps //api:ts_types        # immediate consumers
anneal tests-for api/crates/core/src/lib.rs
```

Owners are package-level. A declared generated route can identify the producer
even when a file has never been materialized. For explicit mappings see
`generated_inputs` in JSON for declared source paths and the commands to
[check or refresh generated files](materialize.md). `tests-for` lists conservative
downstream test targets and, when available, focused Cargo commands. These are
static suggestions. They do not measure test coverage. Use the `argv` arrays
directly or quote bracketed labels in a shell.

## Read the JSON report

Use `--json` on each command above. Verification returns exit 0 for success,
1 for failed execution or tests, and 2 for usage or setup errors. Argument
errors can go directly to stderr. Version 1 extends the
[ordinary action report](agents-and-ci.md#use-affected-tests-in-ci).

- `ok` reports the verdict. `complete` means the selected scope had actions
  and no deferred, unsupported, empty or blocked work. Retry always has
  partial scope. Check both fields and `mode` before reporting a result.
- `scope` contains the selection, targets, steps, deferred work, unsupported
  targets, unowned paths and workspace-wide fallback. `empty_steps` records
  supported steps that produced no actions. `scope.input_groups` lists
  nonempty source-only file groups staged by selected `genrule` or
  `command_test` steps, directly by source path or through a group
  dependency. They require no separate action. Other groups remain
  unsupported and keep the run partial. Staging a file does not prove
  that a test exercised it.
- `actions[].cases` gives total, failed and skipped counts when recognized.
  A null count means unknown. `zero_case_actions` distinguishes a runner
  reporting no tests, which can be legitimate for a library or doctest.
  Check this separately from graph completion.
- `diagnostics` can include native codes, messages and source locations.
  `location.workspace_file` is available for safe package-relative paths.
  Diagnostic parsing is best effort. A failed row includes retry argument
  arrays and the number of actions blocked by that root failure.
- JSON limits each verification action's message to the last 4096 bytes and
  each list of diagnostics or failed cases to 32 entries. `truncated` flags
  report clipping. Use `-v` without JSON for more context. Treat output as
  potentially sensitive even when clipped.
- `run` identifies recorded results. `inputs` hashes the analyzed action
  definitions, including declared inputs. It is neither a Git revision nor
  a guarantee that the working tree is unchanged.
- Explicit comparisons add `comparison` per action and
  `unverified_baseline_failures` for the whole run.

The [original trials](benchmarks/agent-workflows.md) cover edit verification.
The [follow-up trials](benchmarks/agent-artifacts.md) include handoffs and
release investigations.

Python missing-input warnings also appear on `anneal test`. These checks
look near declared Python sources and conventional
unittest discovery roots. Custom discovery, very large directories and ignored
or generated inputs may require manual review.
