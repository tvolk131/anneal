# Coding agent workflow trials

Six fresh Gemini 4 Neon sessions worked on three small, disposable projects on
macOS arm64 using pinned tools. The provider reported `gemini-4-neon-high`.
Each task had one run against `e9f43de` and one against a development build
with the new commands. The repeat builds were taken while changes were
landing. Final checks replayed the relevant edits against the integrated CLI.

Agents were asked to implement a change, add tests and verify with Anneal.
They chose the commands. A wrapper recorded arguments, working directory,
exit status and elapsed time. Agent reports supplied the context, including
shell errors that happened before the wrapper ran. No absolute timings are
compared. The projects, edits and documentation access varied between runs.

The [command trace](history.zip "ZIP member agent-workflows.jsonl") groups the recorded Anneal
invocations by task and build in completion order. It omits setup probes,
manual replays, local paths and timings. Exit codes include intentional
failures and experiments. In particular, the repeat Python agent spent
many calls exploring the packaging interface. A pass on the requested task
does not imply a shorter session.

## Group thousands in a Rust price formatter

The fixture contained a price library, a report library with a path dependency
on prices and an invoice integration test. An unrelated clock unit test already
failed because it expected 24 hours and got 23.

The first agent used the price unit selector from `plan`. It passed while the
invoice still expected the old format. The agent looked up the integration
selector in the docs, reproduced the failure and used `test --failed` after the
fix. The full suite reported the clock failure twice. Cargo's `--tests` ran
the unit binaries again and stopped before the invoice.

The repeat agent inspected `owners` and `tests-for`, then ran `verify --quick`
after editing both files. It reported three price cases, two invoice cases
and zero report unit cases. The full test command ran both invoice cases
and reported just one failure in the clock library.

A separate replay created a failing full baseline, edited **only** prices
and ran `verify --quick --compare baseline`. The invoice assertion pointed
to the correct test file and showed both dollar strings. After updating the
invoice expectation, `retry` ran just that selector. Full comparison still
exited 1 with `same_failure` for the clock and no new failures.
The repeat agent looked at baseline help but did not create a baseline.
The replay establishes comparison behavior, not demand for that command.

## Add an optional field across Rust and TypeScript

The [polyglot fixture](../../examples/polyglot) generates TypeScript from a
Rust API and consumes it in a pnpm application and release targets. Both
agents added an optional subtitle to the catalog model and tested the
generated declaration and application behavior.

The first agent identified the correct affected targets, then separately
checked the API, tested the API, web application and release smoke target,
built the image and ran whole-workspace commands. The repeat agent used
`describe`, `plan`, `affected` and one `verify` for the six affected targets.
It ran the exporter to inspect the generated interface and checked `status`.
Both agents encountered shell globbing with unquoted bracketed labels. The
example and help now quote them. The repeat build still had the duplicate
Cargo case counts. Final replay confirmed the integration action reported
only the two integration cases.

## Start an offline Python library

The first agent built a byte-size parser in an empty Git repository. At
the workspace root, uv tried to read an ancestor manifest outside the
sandbox. The agent added a workspace declaration to work around the denial.
It temporarily broke an assertion to prove seven unittest cases were running.

The repeat agent used `init` and verified five cases plus the wheel without
that workaround. It tried several invalid attributes to discover how to
declare a wheel. Inspecting cache blobs revealed that `init` had omitted
`py.typed`. The follow-up changes list valid attributes, show a wheel
example, include type markers and stubs, and support `build --out FILE`.
Re-scaffolding the repeat project and inspecting an exported wheel with
Python's zip reader confirmed that it contained the marker. A separate replay
removed the workaround from the first project and verified all seven cases.

## What remains open

These are task observations from one model family. They establish concrete
failure modes and show which commands these agents selected. They cannot
establish a general productivity gain. No session demonstrated a need for
time-budget predictions, automatic acceptance of baseline failures, or
coverage-based pruning. Focused Cargo suggestions remain advisory. Other
languages keep package-level dependency selection.

Regression fixtures live in the CLI tests for
[verification](../../crates/anneal-cli/tests/verify.rs),
[history](../../crates/anneal-cli/tests/verify_history.rs),
[discovery](../../crates/anneal-cli/tests/discover.rs) and
[onboarding](../../crates/anneal-cli/tests/init_onboarding.rs). The
[Cargo](../../crates/anneal-analysis/tests/cargo_workspace.rs) and
[Python](../../crates/anneal-analysis/tests/python_workspace.rs)
integration suites exercise native behavior.

The [follow-up trials](agent-artifacts.md) repeat these three tasks on
two frozen binaries and add an inherited Python project and a release regression.
