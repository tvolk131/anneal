# Which runner do agents choose for repeated verification?

Three of six agents used Anneal for all three checkpoints. Both agents
starting without build declarations chose native runners after consulting
Anneal. Both with an existing setup and a neutral tools list used Anneal.
When told what the cache could reuse, the Rust agent chose Anneal and the
Python agent chose unittest. The latter explicitly cited the need to rerun
the Python tests either way.

| Starting point | ripgrep | more-itertools |
| --- | --- | --- |
| No Anneal targets | Cargo (r1) | unittest (p1) |
| Configured, primed | Anneal (r2) | Anneal (p2) |
| Configured, primed, cache behavior explained | Anneal (r3) | unittest (p3) |

Each cell is one fresh Gemini 4 Neon session. All 18 full-suite checkpoints
passed. Each agent stuck with the same runner throughout, giving us six
observations of tool choice. We cannot separate the effect of project
configuration from prior cache state or conclude that explaining cache
policy caused a particular choice.

The [polyglot adoption study](agent-polyglot.md) asks agents to set up
Anneal explicitly, then gives fresh agents ordinary maintenance tasks
in the resulting repositories.

## What actually ran

| Edit | ripgrep actions reused in r2 and r3 | Test actions reused | more-itertools actions reused in p2 | Test actions reused |
| --- | ---: | ---: | ---: | ---: |
| Starting checkout | 116/116 | 12/12 | 1/2 | 0/1 |
| Code and regression tests | 102/116 | 0/12 | 0/2 | 0/1 |
| Documentation added | 112/116 | 10/12 | 1/2 | 0/1 |

The 102 Rust hits after the source change came from fetching and unpacking
51 crates. All test actions executed. Editing only `GUIDE.md` after that
kept the ten unit and binary test results. The workspace build, test
compilation, integration tests and doc tests still ran. Both documentation
runs took about 6.9 seconds. An action hit rate alone conceals that cost.
Before trying to exclude documentation from Cargo inputs, account for
build scripts, `include_str!` and doctests that read those files.

The Python target stages the library and tests. Its declared sources
exclude `docs/api.rst`, so the check was reusable after that edit. The
Python test action always runs, even with a matching earlier success.
The wheel's deterministic flag does not change that policy.

## Identical inputs

After independent replays, I ran four additional pairs of full suites in
each of the final r2 and p2 checkouts. Both runners started warm. Execution
was serial, with the native runner first in pairs one and three. I timed
each subprocess through exit with a monotonic clock, captured output and
checked the case count and Anneal hit counts. The Git diff was unchanged
after each series. See [individual timings](history.zip "ZIP member agent-repeat-control.jsonl").

| Same checkout, unchanged inputs | Native median | Anneal median | What Anneal did |
| --- | ---: | ---: | --- |
| ripgrep, 1,111 cases including 3 ignored | 3.976 s | 0.104 s | Reused all 116 demanded actions |
| more-itertools, 867 cases including 6 skipped | 5.109 s | 5.574 s | Reused the check and ran the tests |

These local measurements describe the cost of requesting an identical
result. Neither the cache population cost nor the time to implement a
change is included. Cargo reused compilation and reran tests. Anneal
returned earlier Rust results. For Python, setup and sandbox overhead
are part of the measured command. Four pairs on one machine give little
information about other projects, machines or CI.

## Method and replay

The [command trace](history.zip "ZIP member agent-repeat.jsonl") contains 42 completed calls in
session order. PATH wrappers recorded argv, elapsed seconds, exit status
and Git-visible paths at invocation. Inline Python bodies are omitted.
Case counts include skips. Test-action counts come from the individual
Anneal status lines. Wrappers buffered output, removed themselves from
the child's PATH and covered Anneal, Cargo, Python and uv. Git, formatting,
direct paths and nested calls are outside the trace. Agent runs overlapped,
so use the separate serial controls for timing.

The agents used macOS arm64, a frozen debug build of `8bcefb8`, a Nix
toolchain manifest, local stores, offline dependencies and separate
disposable Git repositories. The provider reported `gemini-4-neon-high`.
All agents saw a neutral list of the project tools, Anneal described as
a build/test runner, and Git. They could choose their workflow and were
asked to stay offline, make scoped edits and report the evidence at
each checkpoint. They started in the parent environment, which may have
cued Anneal. The third session per project also heard that both runners
had been primed and which test results could be reused.

- **Rust.** Extract [ripgrep 14.1.1](https://github.com/BurntSushi/ripgrep/tree/14.1.1)
  as in the [earlier experiment](agent-adoption.md). Prime native Cargo
  1.99 with `cargo test --workspace --offline --locked` after fetching
  dependencies. The configured copies use the generated
  `cargo_workspace(name = "ripgrep")`, Rust 1.95 from Nix and
  `anneal test //:ripgrep`. Running the Nix compiler directly outside
  its development shell failed to link libiconv during setup. Native
  runs used the host toolchain. The compiler difference limits timing
  comparisons.
  Ask for a baseline workspace run, built-in Gleam and Hurl types with
  CLI inclusion and exclusion tests and a full rerun, then a usage
  example in `GUIDE.md` and the same full suite again.
- **Python.** Extract [more-itertools v10.8.0](https://github.com/more-itertools/more-itertools/tree/v10.8.0).
  Generate and include `uv.lock` with uv 0.11.16 and Python 3.13.13.
  The Git tree including the lock was `6298c6373039e93420289d57f3a37831c73ff564`.
  Run `python3 -m unittest discover -s tests`. In configured copies
  use the default `anneal init` rule and `anneal test //:more-itertools`.
  Ask for a baseline suite, a public `at_least_n(iterable, n, predicate=bool)`
  alongside `exactly_n` with stub, docstring and tests, then a full rerun.
  Require stopping at the nth match, zero without consuming input and
  ValueError for negative n. Finally add the API entry in `docs/api.rst`
  and rerun the suite.

Prime both toolchains before copying the trees. Drop the Anneal files
and local store from the first copy, and commit the generated declarations
and run the managed suite in each configured copy before handoff. Ignore
`.anneal/` locally. Independent native replays passed on all six final
trees. Rust CLI integration totals were 303, 303 and 302, and both new
types appeared in each listing. All three Python suites reported 867
cases. Separate iterator checks confirmed the stopping and error behavior.
