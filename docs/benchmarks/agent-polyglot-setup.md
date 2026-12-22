# How much generated code stayed out of Git?

We repeated the [15-session polyglot study](agent-polyglot.md) after adding
[native setup](../materialize.md), guarded refresh of tracked files,
`BUILD.anneal` and suggestions for native checks.

**All eight new native copies stayed out of Git. All 15 existing copies
remained tracked across the six adoptions.** Two adoptions used both approaches. Every
managed graph worked with the ignored files absent. Native users had
to run setup before compiling or importing code in four of the six
adoptions.

## What the agents chose

Each project had an open request to adopt Anneal and a guided request
that also asked for cross-language generation and drift checks. The
counts below cover only destinations declared in `[[materialize]]`.
For instance, the FastAPI client remained in Git and used its upstream
generator outside the graph.

| Adoption | Ignored | Tracked | Cold actions | Test actions | Repeat cache hits |
| --- | ---: | ---: | ---: | ---: | ---: |
| c1 · cmark open | 0 | 2 | 46 | 12 | 46 |
| c2 · cmark guided | 2 | 3 | 34 | 15 | 34 |
| f1 · FastAPI open | 2 | 0 | 12 | 5 | 12 |
| f2 · FastAPI guided | 2 | 0 | 7 | 3 | 7 |
| w1 · ipywidgets open | 0 | 5 | 53 | 34 | 53 |
| w2 · ipywidgets guided | 2 | 5 | 22 | 12 | 22 |

All 174 actions passed from empty local stores, then hit cache on repeat.
Only f1 reported `complete: true`. Source groups in the other graphs had
no independent verification step. In both FastAPI projects, verification
suggested pytest and the npm build. In both widget projects it suggested
pytest, the Yarn build and JavaScript tests. Those commands remained
separate from the cached checks.

- **cmark** used `BUILD.anneal` in both adoptions. Both allowed CMake to
  use the normal `build/` directory on case-insensitive macOS. Both kept
  the two lookup tables in Git. The guided build also retained a generated
  man page. Native compilation in c2 failed until setup supplied the C
  options header. Setup also wrote constants for the Python tests.
- **FastAPI** generated Python and TypeScript constants from Nickel in
  both adoptions. A fresh backend import failed in each until setup
  supplied the ignored constants. Both agents configured optional uv
  and npm installs. In separate copies with no local virtual environment
  or Node modules, bare setup left dependencies absent. Explicit
  `anneal setup --install` used offline caches, and the public OpenAPI
  export, client regeneration, formatting and TypeScript checks passed
  without a client diff.
- **ipywidgets** used Nickel in both adoptions. Both kept five existing
  version modules tracked. The guided adoption also moved constants from
  two TypeScript source files into new ignored modules. A Python import
  succeeded before setup, but the TypeScript build failed on a missing
  version module. Setup supplied both files.

We edited an ignored file by hand in each of c2, f1, f2 and w2.
All four managed builds still passed. All four `anneal setup --check`
runs detected the edit. In each case setup refused to overwrite the
edited copy. A source edit and a hand edit have different outcomes.
Setup refreshes an intact copy when its producer changes.

## Could the existing files leave Git too?

We tested this directly in three separate replays. These were directed
changes by the experimenter, outside the 15 agent sessions.

**cmark.** We removed both generated tables from c1, ignored their
destinations and changed the existing materialization group to native
setup. We then added the Unicode mapping to the data file alone.
All 46 managed actions passed with both tables absent. Setup wrote the
two native copies. The resulting case-folding table matched the upstream
control byte for byte. CMake built successfully, all nine CTest suites
passed and the native binary resolved the link in both directions.
Only the Unicode data file changed after migration.

**ipywidgets.** We took the previous study's guided widget adoption,
removed five committed modules and replaced checks comparing those copies
with direct use of generated outputs. Changing the widget protocol to
2.2.0 took one edit to the Nickel specification. With no generated modules
in the checkout, affected verification executed 18 actions and reused one.
A repeat full run reused all 19. After setup, Python and TypeScript
advertised 2.2.0, accepted 2.1 and rejected 3.0. All 309 upstream Python
tests passed. A second bump to 2.3.0 passed managed verification while
the native copies stayed at 2.2.0. Setup check identified exactly two
stale files. Setup rewrote only those two. Git still showed just the
specification change.

**FastAPI.** We added setup configuration to the previous study's guided
adoption. The same two ignored files that required separate manual
materialization commands could now be prepared together. Explicit
installation from local caches then reproduced the public client with
a clean Git status. This did not move OpenAPI generation into Anneal.

## What verification caught

We repeated the [original drift probes](agent-polyglot.md#did-verification-catch-drift)
in disposable adoption-only copies. Each edit was isolated. Affected
and full verification agreed throughout.

| Single edit | Open | Guided |
| --- | --- | --- |
| cmark · corrupt the committed case-folding table | Passed | Failed |
| cmark · change the U+00B5 mapping in the data | Failed | Failed |
| FastAPI · change the client title type | Passed | Passed |
| FastAPI · add an optional response field | Passed | Passed |
| FastAPI · add the computed response field | Passed | Passed |
| ipywidgets · change only the committed TypeScript version | Failed | Passed |
| ipywidgets · change only the authoritative wire version | Failed | Passed |

A pass here needs interpretation. Both cmark builds compiled from generated
data. With only the new Unicode mapping added, the two release binaries
resolved the link while the checked-in table still lacked the mapping.
We exported the release archives to test both builds because c1 exported
a directory and `anneal run //:cmark` could not select its binary.
The c1 build ignored corruption in the tracked copy. The c2 build included
an explicit comparison.

The guided widget graph likewise accepted a valid spec edit without
requiring a change to the tracked sources. The open graph had explicit
drift tests. Running `anneal materialize --check` separately in both
widget and both cmark projects detected every stale tracked copy in these
probes. Use that check in CI when retaining compatibility copies.
`anneal setup --check` skips tracked groups.

In the previous study, the open FastAPI adoption detected an ordinary
added field. This time both adoptions focused on shared constants and
neither checked general client parity. Regenerating the actual client
and comparing it with Git remains necessary.
In both cases the native generator produced the missing
`readonly has_description: boolean` line when we added the computed
property.

## What fresh agents did

All six agents inheriting an adoption ran Anneal and native checks.
All four who needed ignored inputs ran setup. All four who changed
tracked generated files used `materialize --refresh`. None needed
`--force`. None of the three upstream controls ran Anneal.

| Task | Upstream | After open adoption | After guided adoption |
| --- | --- | --- | --- |
| cmark | c3 used the Python generator. | c4 refreshed the tracked tables. | c5 refreshed the tracked group and ran setup for native inputs. |
| FastAPI | f3 edited the client and the separate schema copy. | f4 ran setup, regenerated types and added a field-specific managed check. | f5 ran setup, regenerated types and tested rendering with Node. |
| ipywidgets | w3 changed two version literals. | w4 edited the specification, refreshed both copies and updated a hardcoded release assertion. | w5 edited the specification, refreshed both copies and prepared ignored modules with setup. |

All nine feature patches passed independent behavioral checks. All six
inherited graphs passed fresh verification, then reused all 174 actions.
Two fault probes after handoff distinguish that success from the scope
of the managed checks.

- **Stale FastAPI type.** Restoring just the old `types.gen.ts` failed
  the f4 managed test. Both affected and full verification passed in f5.
  The separate native drift script in f5 passed on the clean feature
  commit and failed when we committed the stale type in a disposable
  copy. In the original study, both follow-ups caught this fault in
  managed tests.
- **Broken widget compatibility.** All three patches passed 319 Python
  tests each. Inverting the Python major-version comparison broke seven
  tests in each. Both managed graphs still passed. In both projects,
  `plan` and affected `verify` suggested full pytest and a focused
  `test_widget.py` run. The full command caught all seven failures in
  both. The focused command caught all seven in w5 and none in w4, where
  the agent put the new tests in `test_protocol_version.py`. Treat
  filename-based suggestions as a shortcut during development.

## How to interpret the rerun

For projects that can require setup for native development, route outputs
to consumers, ignore native copies and test both paths in CI. A clean
managed build can succeed while the native compiler still lacks files.
When upstream distribution requires tracked copies, also check them
explicitly. Giving agents a safer refresh command made those workflows
easier to use, but no agent migrated an existing tracked group on its own.

We used the [same design, project trees and feature tasks](agent-polyglot.md#design)
as before. Each session had a fresh context. Follow-ups inherited only
Git-visible changes and prepared native dependencies. Feature prompts
allowed any workflow and omitted Anneal and generation. The environment
and paths could still cue the tool. Adoption agents had offline
documentation. The requested model was Gemini 4 Neon with high reasoning.
The provider reported `gemini-4-neon-high`. Each condition has one
observation. The new runs used different adoption patches as well as
a changed CLI and guidance. We cannot attribute differences to one
feature or estimate time saved.

The frozen debug CLI came from the working tree based on `30f15bd`,
before a final clarification of the setup refusal message. Its SHA-256
was `ca79373b443f3e22c01f50e31b3dfa569ea2fdf35374b11c889b5087394316a8`.
We used the Nix manifest and local stores on macOS arm64 with best-effort
sandboxing. CMake initially selected host SDK headers incompatible with
Nix Clang. We aligned the SDK for subsequent native checks and replays.
The experimental code ran offline. Preparation used the versions and
[dependency setup](agent-polyglot.md#setup-and-evidence) from the first
study. We supplied installed modules separately and kept the upstream
locks unchanged.

Independent managed and native trials used separate copies. The
[original behavioral probes](agent-polyglot.md#independently-checking-the-result)
ran again, with setup before native checks in configured repositories.
We also server-rendered the actual FastAPI items route in all three feature
patches using the previous control's test. No live PostgreSQL, browser,
Docker deployment or hosted CI was exercised.

The [560 recorded tool calls](history.zip "ZIP member agent-polyglot-setup.jsonl") include
relative directories, filtered arguments and exit status. PATH wrappers
miss direct executable paths and nested commands. The
[15 independent replays](history.zip "ZIP member agent-polyglot-setup-replay.jsonl") record patch
hashes, native checks, cold and warm actions, and injected faults.
Pre-setup probes cover CMake configuration, backend import or the Python
peer and base TypeScript file. Additional c2 and w2 compiler probes
demonstrate why configuration or import alone can pass prematurely.
The three directed replays are separate from those 15 records.

The [native verification replay](native-checks.md) revisits the FastAPI
client and widget compatibility failures with explicit host checks.
