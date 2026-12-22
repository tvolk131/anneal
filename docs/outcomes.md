# Developer workflow checks

The [pull request workflow](../.github/workflows/ci.yml) exercises a small
Python and JavaScript application on macOS and Linux. It saves a
`developer-workflow-<platform>` artifact. The [weekly corpus run](corpus.md)
covers third-party repositories and aggregates the results independently
on each platform.

## Reproduce a run

Build the CLI in the repository's development shell. A run uses a temporary
home, project and local store. The application has no third-party dependencies.
The native and Anneal runs use the same Python and Node installations.

```sh
nix develop --command cargo build --locked -p anneal-cli -p anneal-rustc-wrapper
nix develop --command python3 -B scripts/outcomes/measure.py --rounds 3 --out target/workflow.json
python3 -B scripts/outcomes/measure.py --replay target/workflow.json
```

Each round starts with a copy of [the API client example](../examples/api-client).
A separate native build exports the current Python schema, generates a fresh
decoder and runs the JavaScript test at each step. Anneal sees an older
editor copy of the client throughout the edit sequence. A passing result
requires the current producer output to reach the consumer.

| Checkpoint | Required result |
| --- | --- |
| Cold full verification | The web test passes and the installed client matches the native client byte for byte. |
| Warm full verification | The generator is reused and the test passes again. |
| Producer comment | The exported schema remains identical, so generation is reused. |
| Required field added | Both runners reject the existing web client test. A failure in another action fails the experiment. |
| Consumer repaired | The valid payload includes the new field. The cached decoder is reused. |
| Consumer tests expanded | Both missing and wrongly typed values are rejected. At least two web cases execute. |
| Final full verification | The complete suite passes. Setup restores the same bytes as fresh native generation. |

## Read the measurements

| Question | Field | Interpretation |
| --- | --- | --- |
| Was the result correct? | `native_agreements`, `caught_regressions` | All seven verdicts and the failing action are checked per round. |
| Can a fresh checkout start testing? | `first_suite_ms` | Time for `init`, `doctor` and full verification on a standalone npm copy with a pre-generated client and an empty store. This requires a ready report and a non-skipped test. |
| When does feedback arrive? | `phase_ms` | Median wall time per verification, excluding edits and native grading. |
| What resources did verification use? | `verify_cpu_ms`, `store_bytes`, `max_child_rss_bytes` | Sum of verification child CPU times per round, logical bytes retained in the application store and largest child RSS across the process including native tools. RSS excludes concurrent sums. |
| How much time went into verifying the change? | `change_verify_ms` | Median sum of the four verification calls from the first broken edit through final full verification. This excludes authoring and diagnosis. |

The [baseline](benchmarks/workflows.zip "ZIP member outcomes-before.json") records three rounds on a
shared macOS arm64 machine with a debug CLI. Correctness, executed cases,
selection mode and reuse are hard checks. Compare timings only across
similar machines, toolchains and loads. The report pins the source fixture
and CLI by SHA-256. Replaying a report checks the fixture and recalculates
its summary without executing project code.

## Generated trees

The same CI artifact includes `materialize.json`. Each run generates 32
files, installs them, checks freshness and then removes the last path from
Git's ignore list. Anneal must reject that path before writing. Git Trace2
counts `check-ignore` processes, with a limit of two per invocation.
The Rust tests also cover an index too large for one command line.

To compare two built CLIs on a larger tree, run the following in the
development shell.

```sh
python3 -B scripts/outcomes/materialize.py --before /path/to/previous/anneal \
  --anneal target/debug/anneal --files 256 --out target/materialize.json
```

In the [256-file macOS run](benchmarks/workflows.zip "ZIP member outcomes-materialize.json"), setup
went from 512 Git ignore checks to two, and the freshness check from 256
to one. Both versions rejected the final unignored path. These counts are
reproducible. The recorded wall times come from one run on a shared machine.

## Comparing two CLIs

The [paired run](benchmarks/outcomes.md#small-application) alternates
which CLI goes first. Each observation starts in a separate process with
fresh temporary directories. Supply an even number of pairs.

```sh
python3 -B scripts/outcomes/paired.py --before /path/to/previous/anneal \
  --anneal target/debug/anneal --pairs 4 --out target/paired.json
```
