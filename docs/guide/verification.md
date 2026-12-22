# Verification and Handoff

Use `anneal verify`, `anneal status`, and `anneal audit` to produce an honest, reproducible verification verdict before handing off or merging work.

## Standard verification commands

Run from the workspace root:

```sh
anneal plan                           # preview scope and configured native checks
anneal verify --quick                 # fast feedback while iterating (incomplete scope)
anneal verify                         # verify affected checks, tests, and builds
anneal verify --base origin/main      # verify changes since merge base
anneal verify --since HEAD~1          # verify literal Git comparison
anneal verify //web:web               # verify one target and its prerequisites
anneal verify --full                  # verify every workspace target (works without Git)
anneal audit                          # check workspace config, generated files, and coverage hygiene
```

`verify` plans checks, tests, and default builds in one shared action graph so shared generators run once and independent branches complete even if one branch fails.

On a clean Git checkout, plain verification has no changes to select. Use
`anneal verify --full` for a fresh verdict. An explicit target selects only
that target and its prerequisites. Use change-based selection to include
affected consumers.

For a short failure report, run `anneal verify --json --compact`. It lists
failed actions and suggested commands. A chain through generated artifacts
shows how a changed input reached a failing check. Selection alone cannot
establish that link. After a fix, `anneal retry --json --compact` returns
the same format for the retried steps.

## Require a behavioral suite

Use BUILD targets for actual test runners. Normal dependency edges select
downstream consumers automatically. If an API change also requires a
separate compatibility suite, record that expectation in `anneal.toml`.

```toml
[[verify.required]]
target = "//tests:compatibility"
kind = "test"
when = ["//api:schema"]
```

The target must exist and support the requested operation (`check`, `test`
or `build`). Use canonical labels without subtargets. An affected label in
`when` selects the suite. Omit `when` to require it for every nonempty change
set. The suite still needs to declare all files it reads. Use `anneal plan`
to preview required steps. A required suite reporting only zero or skipped
cases fails verification. A runner with unrecognized output uses its exit code.

## Check what a pass covers

Use `anneal verify --explain --json` for affected paths and the steps that
requested each action. If a suite is missing, run `anneal why-not //pkg:suite`
with the same change comparison. `anneal coverage --gaps` shows recognized
sources with no declared path to a check or test. A declared path alone
cannot establish that a behavioral test exercised the source.

Review `anneal audit --strict` before enabling `[verify] strict = true`
in the workspace. A partial scan, uncovered sources or recognized missing
CI workflows can block strict verification. `anneal verify --strict` also
rejects discovery regressions. Investigate `lost_test_cases`, including
new skips and changes in runner output. Add a positive `min_cases` to a
`[[verify.required]]` test to enforce a minimum on a fresh checkout.
Only reported, non-skipped cases count toward the minimum.

## Enforce unused intermediate rules in CI

Run `anneal audit --strict --deny-unused` to block definite findings. Tests
and other entrypoints keep their dependencies live. A generator with no
declared consumer may still be requested directly. When you know the complete
set of direct builds and exports, list them under `[audit] entrypoints` so
Anneal can distinguish those uses from an abandoned generator chain.

## Configured native checks (`[[verify.native]]`)

When a trusted repository has required suites outside Anneal's managed graph (such as browser tests, database suites, or host-only client generators), declare them in `anneal.toml`:

```toml
[[verify.native]]
name = "backend-tests"
cwd = "backend"
argv = [".venv/bin/python", "-m", "pytest", "-q"]
timeout_seconds = 900
```

Understand the exact failure and opt-in semantics:

- **Plain `anneal verify` fails when configured `[[verify.native]]` checks remain pending.** Anneal refuses to report a green verdict when required configured native checks did not run.
- **`--with-native` remains explicit opt-in.** Anneal never silently executes host commands during `verify`, `verify --full`, `baseline create`, `retry`, `plan`, or `describe`.
- **In a trusted checkout**, after reviewing `[[verify.native]]` commands and preparing native dependencies/services/generated copies (`anneal setup`), run:
  ```sh
  anneal verify --with-native --json
  ```
- `--with-native` implies `--full` and runs configured native checks sequentially in declaration order after the managed graph passes. It is mutually exclusive with `--base`, `--since`, target arguments, `--quick`, `--compare`, and `--require-enforced`.
- Native checks always run uncached on the host with closed stdin and bounded `timeout_seconds` (default 1800, range 1–86400).

### Untrusted host safety

**Never run `anneal verify --with-native` on an untrusted checkout or untrusted pull request.**

Configured native checks execute directly on the host outside the sandbox and outside `--machine-jobs`, inheriting the caller's permissions, environment variables, credentials, and network access, and can mutate the working tree. Review `anneal.toml` and every invoked script or tool before opting in.

## Baselines, failure triage, and retries

When working in a repo with pre-existing failures or diagnosing regressions:

```sh
anneal baseline create                # capture full managed baseline before editing
# make edits
anneal verify --compare baseline --json
anneal failures                       # root failures from last verification
anneal failures --new                 # new/changed regressions relative to baseline
# fix root cause
anneal retry                          # re-run failed or blocked managed steps on current sources
anneal verify --full                  # or `anneal verify --with-native` in trusted repos with native checks
```

Rules to remember:
- A baseline never converts a failure into a pass.
- `anneal retry` has partial scope (`complete: false`) and covers managed steps only; run full verification again afterward.
- `anneal failures` includes failed native checks when `--with-native` ran; fix and re-run `verify --with-native`.

## Reading verdicts and handing off work

Check `anneal status --json` and `anneal history` before claiming work is verified:

```sh
anneal status --json
anneal history
```

Always check **all** of these fields—a command exit code of `0` on `anneal status` only means the status query itself succeeded:

1. **`run.ok`**: overall pass/fail verdict (false if managed work failed, native checks failed, or required configured native checks remained pending).
2. **`run.complete`**: true only when the selected scope executed with no deferred, unsupported, empty, blocked, or pending steps.
3. **`freshness.state`**:
   - `current`: Git-visible working files match the snapshot from the last recorded run.
   - `stale`: files changed after the last recorded run (even if committed); re-verify before handoff.
   - `unknown`: freshness could not be proved (non-Git workspace, submodules, or inventory limits).
4. **`warnings` / advisories**: inspect warnings about missing Python sources/tests, changed files absent from direct action inputs, previously nonempty tests reporting zero cases, or disappearing top-level outputs.
5. **Real behavioral coverage**: confirm tests genuinely exercised the changed behavior (`cases`, `zero_case_actions`, and any advisory native commands for partially adopted repositories).

Exit codes for `verify` / `retry` / `baseline create`: `0` = passed, `1` = action/test/verification failure, `2` = usage, config, or setup error.

## Verify changes to the build graph

For edits to package boundaries, BUILD files or loaded macros, Anneal compares
the current graph with the Git revision used by the change selection. This
allows it to follow removed edges to surviving consumers. If the earlier graph
cannot be reconstructed, the plan covers the workspace and reports a
`fallback_reason`. Use `anneal affected --explain --base origin/main` to
inspect which targets and paths led to the selection.
