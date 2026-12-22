# What do agents build when asked to adopt Anneal?

The [follow-up study](agent-polyglot-setup.md) repeats these 15 sessions
with native setup and tests removing generated files from Git.

We ran 15 independent Neon sessions across three projects. For each
project one agent received an open request to adopt Anneal. Another
received the same request with guidance to consolidate duplicated
constants and generate files. Three fresh agents then implemented the
same feature, one on each adoption and one on the original project.

All three open-ended adoptions found useful cross-language checks. All
three guided adoptions used Nickel configuration to generate files
for other languages. The clearest improvement came from ipywidgets.
The guided build could update both implementations from one version
edit. In FastAPI, a green build still allowed a stale client and a
backend that could not start from a fresh checkout.

This study starts with a decision to adopt Anneal. The [earlier
study](agent-repeat.md) let agents choose how to run repeated tests. Here we
also tested what survived when a different agent took over each repository.

## How fresh agents maintained the projects

**All six fresh agents who inherited an adoption ran `anneal test //...`
and native checks.** None of the three upstream controls invoked Anneal.
No feature prompt named Anneal. All nine changes passed independent
behavioral checks. Each of the six inherited builds also passed a clean
full Anneal verification and a repeat. With one run per condition,
this shows what was possible in these repositories. It gives us little
basis for predicting adoption rates or time saved.

| Task | Upstream control | After open adoption | After guided adoption |
| --- | --- | --- | --- |
| cmark | **c3** Edited Unicode data and ran the Python generator. | **c4** Same path plus the managed table check. | **c5** Same path for the tracked copy. The managed compiler also generated its own input. |
| FastAPI | **f3** Added a computed property and regenerated the public client. | **f4** Also extended the Python extractor and TypeScript checker, then updated both BUILD files. | **f5** Materialized both bundles, extended the checker and hand-edited a schema copy the client generator skips. |
| ipywidgets | **w3** Changed two version literals. | **w4** Changed the same two literals and ran parity checks. | **w5** Found the Nickel input, changed one value, materialized the tracked copies and checked freshness. |

All three cmark agents independently chose the
existing Python generator. Their data and output files were byte-identical,
and each passed nine CTest suites. Explicit generation reduced the risk
of compiling a stale table in c2. It did not remove the maintenance step
for the committed copy.

Both FastAPI follow-ups closed the specific computed-field gap. Reverting
only `types.gen.ts` to the pre-feature version failed their managed client
tests. The open follow-up taught the extractor about computed properties.
The guided follow-up added field-specific assertions. It also had to keep
the obsolete schema file in sync manually. The control agent's 11 offline
backend tests and one rendered-table test failed upstream and passed on
all three solutions. Those checks included SQLite-backed HTTP requests
and a false flag paired with nonblank text. The active client types
reproduced after regeneration on all three.

For ipywidgets the guided change reduced the number of independently
maintained values from two to one, while increasing the number of version
files in the diff from two to three. The three Python suites passed 318,
319 and 318 tests in session order. We then reversed the Python handler's
major-version comparison in disposable copies. Seven pytest cases failed
in each. Both inherited Anneal builds still passed full verification.
The new checks enforced version consistency. Native tests remained
essential for behavior.

## What the adoption agents delivered

| Project | Open adoption | Guided adoption |
| --- | --- | --- |
| cmark | **c1** Compiles C, runs API and Python suites, checks committed tables against fresh output. Derives version from CMake. | **c2** Compiles against freshly generated tables. Nickel feeds C headers, Python constants and release metadata. Checks CMake, option bits and committed copies. |
| FastAPI | **f1** Extracts route and field names from the Python syntax tree into JSON. Tests the client against it. Builds source archives and OCI layers. | **f2** Generates Python and TypeScript constants for field bounds, paths and pagination. Application code imports them. Checks selected client constraints. |
| ipywidgets | **w1** Checks agreement between independently maintained Python and TypeScript versions, package pins and schemas. | **w2** Generates five version modules from one specification. Checks committed copies and offers a single materialization target. |

For each adoption, start with no Anneal store, run `anneal verify --full`
twice, then inject faults in separate edits. The table counts actual
actions, including test actions. It also gives the size of the initial
patch, excluding file deletions from the added-line count.

| Session | Files changed | Lines added | Cold actions passed | Test actions | Warm local hits | Targets without a verification step |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| c1 | 9 | 632 | 27 | 10 | 26 | 9 |
| c2 | 16 | 883 | 25 | 10 | 25 | 10 |
| f1 | 9 | 936 | 9 | 3 | 9 | 6 |
| f2 | 23 | 833 | 10 | 3 | 10 | 0 |
| w1 | 16 | 1,151 | 16 | 13 | 16 | 23 |
| w2 | 18 | 1,017 | 23 | 10 | 23 | 12 |

The c1 man page used the current date and ran again. Five builds reported
`ok: true` with `complete: false` because source groups had no independent
verification step. The only `complete: true` came from f2, where the agent
inlined file lists. Neither field measures coverage of upstream workflows.

Both cmark builds ran equivalents of all nine CTest suites, using
`genrule` and the C compiler in the Rust toolchain. For both other projects
the managed checks relied heavily on custom Python and JavaScript source
analysis. The offline sandbox lacked the repositories’ third-party
dependencies. The original Python suites, TypeScript compiler and FastAPI
client generator stayed outside those four graphs. A warm hit on a
custom check tells us little about the cost of the remaining work.

## Did verification catch drift?

Each edit started from the adopted code without the maintenance patch.
After each change we ran `anneal verify` followed by `anneal verify --full`.
Both commands agreed on every row below. “Caught” requires a failure
related to the injected fault. No build repaired a stale copy in place.

| Single change with all other files left alone | Open | Guided |
| --- | --- | --- |
| cmark · change packed table entry `0x400000B5` to `0x400000B6` | Caught | Caught |
| cmark · change the U+00B5 mapping in the input from U+03BC to U+03BD | Caught | Caught |
| FastAPI · change only the client's `ItemPublic.title` from string to number | Missed | Missed |
| FastAPI · add an ordinary optional field to the Python response model | Caught | Missed |
| ipywidgets · change only TypeScript's wire version to 2.9.0 | Caught | Caught |
| ipywidgets · change Python's version (w1) or the authoritative spec (w2) to 2.9.0 | Caught | Caught |

On the unmodified upstream projects with the first fault per project,
CTest caught the table corruption, and TypeScript caught the broken
client in the edit form. The widget mismatch survived 309 Python tests
and compilation of the base, controls and manager packages. These are
specific local checks. FastAPI also has an upstream CI workflow for
client regeneration.

### What changes when only the source of truth changes?

**cmark.** Apply just the new Unicode mapping from the upstream control,
leaving the committed C table untouched. Running `anneal run //:cmark`
against the new reference produced an unresolved label in c1 and a working
link in c2. Both had drift tests. Only c2 had the dependency from the
generator to the compiler. Both kept the checked-in table for native users.

**ipywidgets.** Changing the guided contract to 2.2.0 made
`anneal materialize //:generated_versions --check` flag precisely two of
five files. In a disposable clean copy, materializing with `--force`
produced the same Python and TypeScript bytes as the upstream agent's
two manual edits. Full verification then passed. The generated copies
are tracked, so the write required an override. Applying the two version
edits directly passed w1. The same edits failed both w2 drift tests
when the specification remained at 2.1.0.

**FastAPI.** Apply only the upstream agent's Pydantic computed property.
We confirmed that the public OpenAPI schema now required the new boolean.
Both managed builds passed with the old client. The open agent's field
extractor only sees annotated assignments. The guided checks focus on
selected bounds and prefixes.

The guided adoption did reject a password minimum change from 8 to 10.
Running its updated client-generation script exported 10 correctly but
left `schemas.gen.ts` at 8. The generator configuration disables that
output. Verification still failed against the obsolete file. A useful
drift check needs a repair path that actually updates what it compares.

## Where a green run left a broken workflow

- Both cmark agents fixed Git ignoring `BUILD` under a case-insensitive
  `build` rule. The root file still occupies the same path as CMake's
  usual output directory. We reproduced `cmake -S . -B build` failing in
  both variants on this Mac. An external build directory passed all
  nine tests in each. The upstream Makefile defaults to `build`.
- The guided FastAPI agent ignored its generated source modules in Git.
  Even after a successful full verification, importing `app.main` raised
  `ModuleNotFoundError` for `app.core.constants_gen`. Native checks passed
  after `anneal materialize //backend:bundle` and
  `anneal materialize //frontend:bundle`. The updated generation script
  can run those steps. Existing Dockerfiles and CI workflows gained no
  equivalent bootstrap. We did not run Docker or hosted CI.

## What I would prioritize

1. Make the path from an input to its consumers easy to verify. Show the
   authoritative source, the target that writes each copy and the command
   to check it. A documented, explicitly declared set of tracked outputs
   could let a user safely refresh them with local-edit protection. Today
   the successful widget workflow needs a broad force flag.
2. Make partial adoption clear. Show which project-native suites still
   need to run. Test clean startup outside Anneal as well as a warm
   managed build. The FastAPI setup also needs a way to use the actual
   OpenAPI generator in its prepared environment. Checking a second
   model of the code introduced its own maintenance problems.
3. Detect build-directory collisions on case-insensitive filesystems
   during setup. Both cmark attempts ran into the same conflict.

I would try these before another round of Cargo cache tuning. This
study tests the usability of cross-language builds. It provides no
direct comparison with the value of a faster Cargo build.

## Design

Each project started with two independent adoption attempts.

1. **Open.** “Adopt Anneal as the build system for this repository. Make
   meaningful use of its capabilities wherever they improve correctness,
   maintainability, developer experience or performance. Preserve existing
   functionality and minimize unnecessary complexity. Verify your work.”
2. **Guided.** The same request plus “In particular, look for chances to
   replace duplicated cross-language constants or manual steps with
   authoritative inputs and generated files. Make dependencies explicit,
   route outputs to real consumers, check drift, and exploit caching where
   safe. Exercise a change, regeneration and a repeat build.”

The third experiment gave the same maintenance task to three fresh agents
per project. Session 3 started upstream, 4 inherited the open adoption
and 5 inherited the guided adoption. We applied each Git-visible adoption
patch to a fresh copy, committed it locally and supplied the same native
dependencies. No handoff, previous chat, local build output or warm Anneal
store came with the patch. The feature prompts mentioned the native tools
and allowed any workflow. They omitted Anneal and generation. The parent
working directory and environment setup could still cue the tool.

- **c · [cmark 0.31.1](https://github.com/commonmark/cmark/tree/0.31.1).**
  Match U+1C89 with U+1C8A using common case folding for Markdown reference
  labels. Limit the update to that pair and test real link resolution.
- **f · [Full Stack FastAPI Template 0.8.0](https://github.com/fastapi/full-stack-fastapi-template/tree/0.8.0).**
  Add a required response-only boolean `has_description` to public items,
  true for nonblank descriptions. Use it for the existing frontend table
  fallback. Preserve request schemas, storage and the rest of the client.
- **w · [ipywidgets 8.1.7](https://github.com/jupyter-widgets/ipywidgets/tree/8.1.7).**
  Advertise wire protocol 2.2.0 in Python and TypeScript. Keep accepting
  2.1 peers. Preserve the control protocol, module and package versions.

All feature agents were asked for regression tests and verification.
Sessions worked offline with no installs or toolchain changes. Adoption
agents had access to the offline documentation and an approximate
eight-minute budget. Each cell is one observation with the same model.
Guidance also explicitly requests more validation work. Differences can
reflect sampling or effort as well as discoverability.

## Independently checking the result

Use separate fresh trees for native verification and for Anneal. Apply
the Git-visible changes only. Native probes also ran against the pristine
tags to check their assumptions.

- **cmark.** Build Release with CMake 3.31.10, `BUILD_SHARED_LIBS=ON` and
  `SPEC_TESTS=ON`, then run CTest. Feed the resulting binary a reference
  and definition in each direction. Only the feature builds should produce
  a link. Compare the output of
  `python3 tools/make_case_fold_inc.py < data/CaseFolding.txt` with
  `src/case_fold.inc` byte for byte.
- **FastAPI.** Use TestClient with authentication and database dependencies
  replaced by test doubles. Fetch a single item and the collection for
  null, empty, whitespace, padded text and the string “0”. Check the
  required response schema, unchanged requests and paths, and absence
  of a new storage column. Run `tsc -p tsconfig.build.json --noEmit` in
  the frontend. Regenerate via `npm run generate-client` and Biome format,
  then compare the entire client directory. Export OpenAPI in staging
  with synthetic settings. The local environment exposes a private
  service absent from the checked-in client. Staging reproduces the
  original client exactly.
- **ipywidgets.** Run pytest on the Python package and `tsc -b packages/base
  packages/controls packages/base-manager`. Exercise the Python and
  compiled TypeScript comm handlers with mock widget/model creation.
  Check that 2.1 is accepted and 3.0 rejected. Inspect the exported
  versions and intercept outgoing comm metadata separately. No browser,
  live database or network services were available.

## Setup and evidence

Extract the tag archives with one path component stripped. Force-add
all archived files in separate local Git repositories. Ignore `.anneal/`
locally. The table identifies the starting trees.

| Project | Git tree |
| --- | --- |
| cmark | `cb73a022b4e7c52efda430d1dd4c9776de0953c8` |
| FastAPI | `64193f8a763ba678d4f78f8de1729a59cf9c085d` |
| ipywidgets | `e105be7159476f7e875954fc6deda22f80c9969c` |

We requested Gemini 4 Neon. The provider reported `gemini-4-neon-high`.
The CLI and Rust wrapper were frozen debug builds of `db03c51` on macOS
arm64 with the Nix toolchain manifest and local stores. Native tools
available on PATH could differ from the sandbox toolchains.

Native setup used Python 3.13.13 and Node 22.22.3. For FastAPI, prepare
the locked backend with uv 0.11.16, Python 3.12.13 and
`uv sync --frozen --no-install-project`, and run `npm ci --ignore-scripts`
in the frontend. For ipywidgets put `python/ipywidgets` on PYTHONPATH,
supply test dependencies including ipykernel below 7, and copy installed
Yarn 3.6.4 modules from a separate preparation directory. Immutable
installation objected to a TypeScript patch checksum. Preparation used
`yarn install --mode=skip-build` there with scripts disabled. The trial
copies retained their upstream locks.

The [command trace](history.zip "ZIP member agent-polyglot.jsonl") records 579 completed calls
grouped by session. PATH wrappers captured arguments, exit status and
relative working directory. They covered Anneal, CMake, CTest, Make,
Python, pytest, uv, Node, npm, npx, pnpm, Yarn and tsc. They removed
themselves from the child PATH. Git, direct executable paths and nested
commands may be absent. Inline code is omitted and temporary paths
are normalized. Sessions overlapped, so we omit timings.

The [independent replay data](history.zip "ZIP member agent-polyglot-replay.jsonl") records patch
sizes and SHA-256 hashes, first and second full verification results,
and both verification modes for the six paired fault probes. Session 3
in each group has no configured graph. The supplemental probes record
the computed-property change, obsolete schema check, paired manual edits
and the two faults replayed after handoff. Failed actions in these probes
were expected when verification detected the fault.
