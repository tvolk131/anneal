# Verify an edit

Start in the Anneal workspace root. The default scope is the staged, unstaged
and untracked work in Git, including new packages. Files outside every BUILD
package and changes to the root `anneal.toml` trigger workspace-wide verification.

```sh
anneal plan                         # inspect the selection without executing
anneal verify --quick               # early feedback, with deferred steps listed
anneal verify                       # all declared checks, tests and builds in scope
anneal verify --base origin/main    # changes since the merge base
anneal verify --since HEAD~1        # literal Git comparison
anneal verify --audit-scope         # also check selection against a local baseline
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
path consumers. A manifest can miss a dependency such as one crate using
`include_str!` on a sibling's file. Ordinary verification keeps the affected
Cargo workspace's declared suites even when a focused test passes. For other
targets quick mode runs the first supported operation in
check, test, build order. Some generated prerequisites can still be expensive.
A quick pass covers only the selected steps. Run ordinary verification before
handing off. With no selected checks, a clean working tree returns success and leaves
the previous run available. Explicit ignored inputs and symlinks can still
select work even when Git reports no edits.

## Audit the selected scope

For a long-lived checkout, record a known good full run before editing.

```sh
anneal baseline create
# Edit the project or switch branches
anneal verify --base origin/main --audit-scope --json
```

The audit analyzes all declared verification steps. It checks which targets
observed changed paths through rule reads, directory scans and missing-file
probes. It also compares each step’s action digests, including upstream
producers, with the local baseline. A committed edit outside the requested
diff can therefore invalidate a step. The journal stores digests and step
labels for this comparison. Portable receipts cannot substitute for them.

If a reader or changed step was omitted, a step disappeared, the baseline is
missing, failed, incomplete or incompatible, or analysis found a coverage
gap, Anneal widens the run to full verification. Analysis errors stop the
command. Inspect `scope.audit.reason`, `missing_readers`,
`changed_outside_scope` and `removed` in JSON. A null reason means the
original selection stood. Refresh the baseline explicitly when appropriate.

This costs full analysis even on a clean tree. It checks declared behavior
and observations made through the rule context. An undeclared runtime read
or nondeterministic test can still escape detection. Use `--full` for a
release gate and keep independent native checks where coverage is incomplete.

## Review what ran

Use `anneal verify --explain` to see the edited files, affected dependency
paths and matching requirements. With `--json`, inspect `scope.explanations`
and each action’s `requested_by`. Use `anneal why-not //web:suite` to inspect
one base label without running anything. Pass the same `--base`, `--since`
or `--quick` selection to explain that comparison.

`anneal verify --strict` applies [strict audit](audit.md#strict-policy-and-ci-reconciliation)
across the repository, even when execution is focused on one package.
It also blocks changed files with no direct input where detected, matching
test actions that report fewer executed cases or stop reporting counts, and
previously passing named test cases that disappear, become skipped, or stop
exposing names in runner output. Even without history, strict verification
rejects a selected suite with `empty_test_suite` when all its test actions
succeed and each reports zero non-skipped cases. A Cargo suite with a
zero-case doctest and a passing unit test still qualifies. An unrecognized
runner summary leaves the count unknown. Use a required `min_cases` to
enforce a positive count even for such runners.

`--quick` and `retry` provide partial
feedback. To enable the policy for ordinary verification, place this table
before the verification arrays.

```toml
[verify]
strict = true
```

Ordinary verification reports `lost_test_cases`, `lost_test_identities` and
`new_skipped_tests` as warnings by default.
The reference is a previous complete passing run in this checkout with
matching execution settings, the recorded baseline with `--compare baseline`,
or a portable baseline receipt with `--baseline-receipt PATH`.
A new checkout lacks local historical evidence; use `--baseline-receipt`,
or explicit required targets and minimum counts for guarantees that travel
with the repository.
A full run also warns about suites that disappeared. A renamed action looks
like a removal and a new suite. When stdout exposes individual test names
(Rust `libtest`, TAP v13/v14, Node `--test` spec, `pytest -v`, and
`unittest -v`) consistently with the summary counts, Anneal tracks up to
4,096 sanitized case identities per action so replacing or newly skipping a
named test is caught even when the executed count stays equal. Terse
summary-only runners (such as `pytest -q` or `cargo test -- --quiet`) still
use count checks, which cannot detect one test replacing another.

### Baseline-relative no-new-gaps policy

Repositories with pre-existing audit gaps can adopt `anneal verify --no-new-gaps`
(or `[verify] no_new_gaps = true` in `anneal.toml`) instead of immediate
repository-wide `--strict`:

```sh
anneal baseline create
anneal verify --no-new-gaps
# Or portably across checkouts / CI using a full verification receipt:
anneal verify --full --receipt /tmp/base-receipt.json
anneal verify --full --no-new-gaps --baseline-receipt /tmp/base-receipt.json
```

`--no-new-gaps` tolerates pre-existing static audit gaps recorded in the
baseline (disclosing their count in `baseline_gaps`) while blocking any new
strict audit blocker, any newly uncovered source file (tracked per file path,
even inside a directory that already had uncovered files), and any runtime
regression (`no_direct_input`, `lost_test_cases`, `lost_test_identities`,
`new_skipped_tests`). It fails closed if the baseline or receipt is missing,
malformed, from a partial run, from different execution settings, lacks gap
evidence, or had a truncated audit scan. CLI `--no-new-gaps` cannot weaken
`[verify] strict = true` in `anneal.toml`, and `strict` and `no_new_gaps`
cannot both be true in configuration. Static gap snapshots reflect declared
BUILD paths rather than runtime line coverage, and `ci_workflow_gap` is
tracked per workflow file rather than per step line.

## Require a graph action

Declare test runners and their inputs in BUILD files. Normal dependency
edges already select downstream consumers. To require an additional suite
even when it has no artifact dependency on an affected target, add a
verification requirement to the workspace's `anneal.toml`.

```toml
[[verify.required]]
target = "//tests:compatibility"
kind = "test"
min_cases = 3
when = ["//api:schema", "//web:client"]
```

Optional `min_cases` accepts a positive integer on a test requirement.
Anneal sums recognized cases across its selected test actions, subtracting
skipped cases. Unknown counts contribute zero. A retry retains the minimum.
Choose a floor that holds on every supported platform.

The suite joins the same action graph when either label is affected. The
runner still needs to declare every file it reads. The requirement adds
selection only and cannot give a sandbox access to a file. Omit `when` to
require the action for every nonempty change set. Use canonical base labels
and a supported `kind` of `check`, `test` or `build`. Anneal rejects invalid
labels and unsupported operations before execution.

`plan --json` lists matching requirements under `required`. The same list
appears under `scope.required` in verification. Multiple matching requirements
run each shared action once. Triggers use the original affected set. A
requirement never recursively triggers another requirement. Full verification
includes every requirement. Quick mode lists omitted work in `scope.deferred`.
An explicit target or pattern stays scoped to the requested closure.

For a nonempty normal verification, missing or unsupported steps, blocked
actions and pending host checks now cause a nonzero exit. A required test
suite also fails when every test action reports zero executed cases, including
all-skipped runs. Runners with unrecognized output still use their exit status.
A successful quick run or retry is partial. Use `verify --full` to check a
clean tree.

For selected consumers, normal verification checks for
[generated-file drift](materialize.md#verification) without writing anything.

See the [generated client example](../examples/api-client/README.md) for a
Python model driving a JavaScript decoder and its tests. The
[FastAPI and ipywidgets replays](benchmarks/managed-checks.md) exercise
these patterns against the upstream projects.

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
Either state makes `complete` false. On a nonempty normal run, including
a baseline, pending checks also set `ok` false and exit 1. Quick mode and
retry report only the outcome of their partial work. An executed check is `passed` or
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
anneal baseline create --receipt /tmp/base.json  # also export portable evidence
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

### Failure explanations

Each failed action in human output lists the evidence that connects it to
your change, a short diagnostic and the next command to run. A `Next:`
block at the end collects the suggested commands.

```text
  FAIL  command_test //web:test   (0 blocked)
    why    api/schema.txt -> //api:api -> types -> //gen:client -> client.txt -> //web:test (failed)
    error  client.txt:1: error: title must be a string
    next   anneal inspect //gen:client
```

The arrow chain shows data flow, not proof that the edit caused the
failure. Anneal reports it only when the executed graph contains it. The
current bytes of a changed file must be a direct input of the first action,
at a matching path. Each later action must read an output of the previous
one through a declared input. The intermediate names are the input paths
each consumer reads. The chain is the shortest such path. A
failure outside that data flow prints
`no changed file reaches this action's inputs`, followed by the reason
the step was selected. Possible reasons include a dependency path, a
`[[verify.required]]` suite or a workspace-wide fallback. Selection is
conservative. A dependency path between targets does not imply that a
changed byte reached the failing action.

`--json --explain` adds `failure_explanations` and `next` to the version 1
report. The default `--json` output does not change. For agents and CI,
`anneal verify --json --compact` and `anneal retry --json --compact` print a small result instead of the full
report. It contains `ok`, `complete`, `mode`, `selection`, `counts`,
`failures`, `next` and, when present, warning codes, blockers,
generated-file issues, native check states, deferred and unsupported work
and the receipt path. `--compact` requires `--json`. Each `failures` entry
contains these fields.

- `evidence` is `direct_input` when the failed action reads a changed file.
  It is `generated_input` when a changed file reaches the action through
  produced artifacts. `selection_only` means a change set exists but no
  input path to this action was found. `no_change_set` applies to full,
  explicit-target and retry runs. Entries with an input path come first.
- `chain` lists each hop's `action`, `target`, `status` (`executed`,
  `cached`, `failed` or `blocked`) and the input path it `reads`. Every
  hop after the first names the producer `artifact.output` and the
  content `digest` that was read. `changed_files` lists the changed
  files the first hop reads.
- `input_scan` is `partial` when the search could not be completed.
  `unchecked` names what was skipped. `no_snapshot` means Git or the
  inventory limits were unavailable. `deleted_or_linked_files` covers
  changed paths without content to match. `tree_inputs` covers directory
  inputs, which are not searched. A partial scan with no chain does not
  show that the action is unrelated.
- `selected_by.reason` is `changed_package`, `downstream`, `required`,
  `prerequisite`, `unowned_change`, `history_unavailable`,
  `full_workspace`, `explicit_target` or `retry`. A `path` lists target
  labels from the selected target to the changed package.
- `diagnostic` is the first parsed diagnostic, the first failed case or
  the last line of the output, clipped to 240 bytes. `history` repeats the
  explicit `comparison`, if one is available. `blocked` counts dependent
  actions that did not run.
- `next` holds argument arrays. `anneal inspect TARGET` shows the
  nearest producer's recorded outputs when a build step created them.
  The failed step's own command reruns it. `anneal why-not TARGET`
  repeats the comparison flags when the evidence is `selection_only`.
  The run-level `next` ends with `anneal retry`.

Identical bytes at the same relative path count as the same file. A chain
does not show whether a generated artifact differs from the one before the
edit. A producer whose output stayed the same still forms a chain.
Treat clipped diagnostics as potentially sensitive output.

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

### Portable verification receipts (`--receipt PATH`)

Pass `anneal verify --receipt PATH` to write a self-contained version 1 JSON
receipt (`kind: "verification_receipt"`) for CI artifacts, cross-checkout
baselines, or handoffs.

```sh
anneal verify --full --receipt /tmp/verify-receipt.json
```

Anneal writes the receipt atomically to a new file and refuses to overwrite
an existing path or follow a symlink destination. Write receipts outside the
checkout or to a Git-ignored path so the receipt file itself does not make a
later `anneal status` check report an untracked file.

Each receipt records:

- `verdict`: `ok`, `complete`, `managed_ok`, active `policy` (`default`,
  `strict`, or `no_new_gaps`), `mode`, `selection`, and `compared_to`
  reference (without local filesystem paths).
- `execution`: current configuration and input digests, platform, axes,
  runtime flags (`host_toolchains`, `require_enforced`, `auto_cone`,
  `verify_macro_inputs`, `remote_cache_configured`), and `trust_summary`
  observing actual `enforcement_grades`, `cache_tiers`, `isolation_modes`,
  host toolchains, network access, warm state, and `native_checks_executed`.
- `freshness`: post-run `state` (`current`, `stale`, or `unknown`),
  `snapshot_digest`, `file_count`, `changed_count`/`changed_files`,
  `git_head`, and `git_dirty`. A clean working tree without `--full` produces
  `verdict.complete: false` and `summary.actions: 0` so an empty run cannot
  be mistaken for a full verification.
- `actions`, `gaps`, `blockers`, and `warnings`: sanitized action outcomes,
  failure evidence digests (`signature`), recognized test counts, bounded
  redacted case identities with `identities_digest`, static declared-path
  coverage and gap snapshots (`gaps.kind: "declared_static_paths"`), native
  check outcomes, and generated-file issues.

Receipts omit raw tool stdout/stderr, command lines, environment values,
remote cache URLs/tokens, and local absolute checkout paths. Sensitive or
oversized test case names are deterministically redacted to
`<redacted-...>` so identity comparisons remain intact without logging
secrets. A full receipt can be passed to `--baseline-receipt PATH` in another
checkout with matching execution settings.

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
- `test_suites` groups test evidence by selected test label when present.
  Each entry counts `actions`, `reused_actions`, `unsuccessful_actions`,
  actions with `unknown_counts`, and recognized `non_skipped_cases` and
  `skipped_cases`. The case counts include reused results. A test action
  shared by two selected suites contributes to each. The per-action
  `cache` field identifies whether its result came from this invocation.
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

## Build output evidence

`anneal verify --explain --json` includes `output_digests` on actions with
recorded outputs. These are content addresses keyed by output name, including
the canonical tree digest for a directory. Compare stable outputs by action
name using `compare_outputs` in a [clean and warm scenario](scenarios.md).
An action cache key alone cannot establish that two executions produced the
same bytes.

For graph changes, `scope.fallback_reason` explains when missing or invalid
Git history required a workspace-wide run. Source-only changes use the current
graph. See [local development](local-development.md) for continuous verification.
