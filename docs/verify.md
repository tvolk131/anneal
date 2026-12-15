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
Only verify, baseline creation and retry update this journal. A status query
reads a snapshot without checking for subsequent edits. A successful query
can describe a failing run. Inspect `run.ok` in its JSON response.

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
even when a file has never been materialized. `tests-for` lists conservative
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
  supported steps that produced no actions.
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

See [the agent trials](benchmarks/agent-workflows.md) for the tasks behind
these commands and the limits of the evidence.
