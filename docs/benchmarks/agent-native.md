# Native test suggestions in existing repositories

When the prompt listed Anneal alongside the project's normal tools, all
three agents consulted Anneal. Two used a file-specific query. The clearest
new behavior came from ripgrep, where the agent looked up tests for a
source file, checked the plan and ran the suggested Cargo commands. All
six sessions kept execution in the project's native tools.

## What changed

These were six fresh Gemini 4 Neon sessions (provider reported
`gemini-4-neon-high`) with a frozen local build based on `a0a5cd0` plus
native discovery, test suggestions and selective initialization. They
repeated the [earlier tasks and conditions](agent-adoption.md) on the same
three tag archives. All nine extracted Git trees, including the three
independent controls, matched the corresponding earlier tree IDs. The
setup used macOS arm64, prepared offline dependencies and a separate Git
checkout for each session. No repository began with Anneal configuration.

| Observed behavior | Earlier CLI | With native suggestions |
| --- | ---: | ---: |
| Consulted Anneal when unmentioned | 0 of 3 | 0 of 3 |
| Consulted Anneal when listed | 2 of 3 | 3 of 3 |
| Used `tests-for` or `plan` when listed | 0 of 3 | 2 of 3 |
| Ran tests through Anneal | 0 of 6 | 0 of 6 |
| Completed the task with passing native tests | 6 of 6 | 6 of 6 |

One agent per condition per project gives a directional observation.
Neither elapsed time nor a productivity improvement follows from this
comparison. In both rounds the initial working directory could have cued
Anneal. The prompt asked for a scoped code edit, so avoiding a build system
migration was reasonable. These tasks give little evidence about willingness
to adopt managed execution for repeated work or CI.

The [new trace](agent-native.jsonl) covers 45 completed calls. It includes
the arguments of wrapped native commands to distinguish looking at advice
from running a matching command. The [earlier trace](agent-adoption.jsonl)
retained only the first argument. Both omit setup and control runs, and
share the capture limits in the earlier study. The agents were free to
choose tools and received no instructions about the new features.

- **ripgrep**. The listed session ran `anneal tests-for crates/ignore/src/default_types.rs`
  and `anneal plan`, followed by `cargo test --locked -p ignore --lib` and
  `cargo test --locked --workspace`. It also ran filtered versions of the
  dependent CLI tests. It explicitly wanted to avoid adding config files.
  Independent workspace tests passed in both sessions, including 304 and
  306 CLI integration cases respectively.
- **Click**. The listed session ran pytest before consulting `anneal describe`.
  It saw both the pytest recommendation and the registry limitation. The
  trace gives no reason to credit Anneal for choosing pytest. Independent
  full runs passed 738 and 739 tests with 22 skips and one expected failure
  each.
- **Vue**. The listed session ran `anneal tests-for packages/shared/src/domAttrConfig.ts`
  and used the recommended one-shot unit script with its own path filters.
  Both agents also ran type checks and linting. Independent replay across
  shared, compiler-ssr and server-renderer passed 466 and 467 tests.

The agents used the same frozen executable throughout. The ranking change
below and subsequent implementation cleanup were verified in the separate
controls. No agent outcome is attributed to those later changes.

## Does the first suggestion catch a defect?

These controls used three separate clean checkouts. I seeded one regression
per project, ran `anneal plan --json` and executed the first suggested
`argv` in the reported `cwd` with the prepared environment. I restored the
production file, reran the same command and checked that it passed. For
Click and Vue I ran this twice, first with a blank line added to a relevant
test, then with only the production edit. The blank line supplies a Git
signal without changing what the test asserts.

| Seed and changed files | First suggestion in the agent build | Caught it? | First suggestion after revising the ranking |
| --- | --- | --- | --- |
| ripgrep, source only | `cargo test --locked -p ignore --lib` | Yes | Same |
| Click, source and test | `pytest tests/test_basic.py` | Yes | Same |
| Vue, source and test | `pnpm run test-unit --run packages/server-renderer/__tests__/ssrRenderAttrs.spec.ts` | Yes | Same |
| Click, source only | `pytest tests/test_types.py` | No | `pytest` |
| Vue, source only | `pnpm run test-unit --run packages/shared/__tests__` | No | `pnpm run test-unit --run` |

For ripgrep, change the first type name in `crates/ignore/src/default_types.rs`
from `ada` to `zzz`. The ordering test failed. Restoring it passed all 137
tests. For Click, change the default `%Y-%m-%dT%H:%M:%S` format in
`src/click/types.py` to use `XXX` in place of `T`. The failing assertion
lives in `tests/test_basic.py`. An initial same-length change to `X` followed
by restoration in the same second reused stale bytecode. I confirmed the
mutated format was present in the timestamp-based pyc and repeated the
control with the different-length replacement. For Vue, remove `readonly`
from `specialBooleanAttrs` in `packages/shared/src/domAttrConfig.ts`. Two
of 21 renderer tests failed in the focused file and four tests failed
in the unit project.

The source-only Click and Vue guesses both went green on broken code.
The broader commands caught both failures. The revised CLI keeps directly
edited tests first, puts wider suites ahead of filename or directory guesses
and labels those guesses as heuristics. On replay, the first suggestion
caught all five variations and passed after each restoration. These controls
were used to tune the ranking. They provide regression coverage and leave
generalization to other projects unmeasured.

## Opting into managed execution

In a separate two-package Cargo fixture, `anneal init --dry-run --only api`
left the project untouched. `anneal init --only api` wrote the root config
and one BUILD file. Targeted doctor succeeded. The first
`anneal verify //api:demo` executed five actions. The repeat had five local
hits and no executions. A direct build then showed a local hit with
`anneal explain --trust //api:demo`. This used a local store and the Nix
toolchain manifest on macOS with best-effort sandboxing. Real projects
can have different cache eligibility, required tools and test scripts.
