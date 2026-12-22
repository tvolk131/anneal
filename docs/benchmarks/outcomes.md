# What a successful verification covers

Anneal checks three different things in the [developer workflow](../outcomes.md).
A test must execute, it must agree with a fresh native run and it must catch
the intended fault. A separate [scheduled check](../corpus.md) reconciles
the four shards on each platform with the reviewed repository inventory.

## Archive fidelity

The Linux arm64 runs used the same 79 GitHub revisions and archive hashes.
The [baseline](outcomes-fidelity-before.jsonl) matched all 79 unpacked
byte counts. Comparing paths, contents, executable bits and symbolic link
targets revealed 636 differences in 59 repositories. Only 20 trees were
exact. The [candidate](outcomes-fidelity-after.jsonl) matched all 79 trees,
including 49,099 regular files, 550 executable files within that count and
86 symlinks. Discovery left every copy unchanged. Peak measured scratch
was 88.8 MiB.

To classify the baseline differences, the independent reader also indexed
each archive with its links omitted and executable bits cleared. All 79
baseline checkout digests matched that control. The
[offline replay](../../scripts/outcomes/test_evidence.py) checks this
against the original checkout digests and the candidate archive digests.

These runs used Linux containers on one machine, with a separate debug CLI
hash per run. The records omit the Nix store prefix from the manifest name.
This comparison excludes empty directories, timestamps, ownership and
permission bits other than executability. A survey pass covers materialization
and read-only discovery. It says nothing about the upstream test suite.

## Seven executable projects

The [Linux replay](outcomes-graduates-linux.jsonl) exercised dialoguer,
anyhow, bytes, Pluggy, attrs, Flask and Commander at the revisions in
the survey. Their selected suites passed 4,994 non-skipped cases in
the clean baseline. All seven injected faults produced failed cases
(193 in total) and all seven repairs agreed with fresh runs. The managed
Linux replay preceded the Cargo feature analysis fix described below.

In the [macOS comparison](outcome-adoption.md), Anneal and the native
tools each ran 4,994 non-skipped cases and matched counts per repository.
Both detected all seven faults and passed every repair. Native Cargo
stopped at the first failing test binary in anyhow and bytes, accounting
for 189 native failures versus 193 in Anneal. The macOS run used the
earlier CLI. The common Commander selection excludes tests that depend
on executable bits lost by that CLI and two tests that still need local
source symlinks. Neither run covers every upstream CI job.

The [separate anyhow check](history.zip "ZIP member outcomes-anyhow-linux.jsonl") and the full
Linux replay exclude the nightly-only compiletest target. Each reports
100 cases with one skipped. Both executed 99 cases and caught two failing
cases under the fault. Each file retains its own fixture hashes and CLI
identity.

## Missed regressions

The [mutation study](outcome-mutations.md) planned 305 edits across 17
pinned repositories in six languages. It applied 302 and all 302 repairs
passed. The [original checks](outcome-mutations.jsonl) caught **128 of 163
native-confirmed breaks (78.53%)**. All 35 misses reproduced in fresh
checkouts. Of those, 21 were in files marked `test` and 14 were in
`uncovered` files. A test can depend on a file while leaving a feature,
preprocessor branch or data-driven case untested.

The [integrated macOS replay](outcomes-mutations-replay.jsonl) added checks
to eight disposable project configurations. All 35 edits failed the
reviewed Anneal action and native check. All 35 repairs passed. The
[run summary](outcomes-mutations-replay-summary.json) records both binary
hashes and a sampled peak of 457.32 MiB. Those checks leave the original
corpus and upstream sources unchanged. The result covers these specific
edits. In the baseline study, ordinary and full verification agreed on 122 comparisons, and warm
and fresh stores agreed on 120. Two semver comparisons omitted the fresh
store to bound disk use.

Another 85 edits passed both checks and may still change behavior. The
49 edits without a separate native check produced 47 failures and two
passes. One LZ4 failure depended on which input the two tools used. Two
nightly-only cases, two timeouts and three invalid probes are excluded
from the detection rate.

Running the extra checks with the integrated CLI exposed an analysis
error. Two Cargo targets in the same package can use identical private
build paths for different features. Anneal now validates their dependency
closures separately. The semver replay uses hermetic execution because an
exploratory incremental run added 588 MiB of warm state. The LZ4 frame
test now uses a fixed seed and three iterations on both paths.

## Release compatibility

The [Linux arm64 run](outcomes-compatibility-linux.jsonl) and
[macOS arm64 study](outcome-compatibility.md) each exercised nine
release comparisons and four illustrative targets in eight scenarios.
It checked Umami migrations on PostgreSQL, zlib upgrades and rollbacks,
Google API packages with different Protobuf runtimes and PostgreSQL
configuration changes. All 26 engine tests ran without skips.

On each system all 102 executed or cached verdicts agreed with a direct invocation of
the same engine. Two further checks rejected a changed zlib digest before
execution. The repeat used ten cached results and reran the three database
targets. The trial also caught five undeclared or incorrectly explained
breaks and four stale expectations. Five unsupported inputs produced
distinct diagnostics. The direct invocation tests integration and input
routing. Both paths share the compatibility logic, so the expected
diagnostics are checked separately.

Replay the evidence without downloading the releases.

```sh
python3 -B scripts/outcome-compatibility/replay.py docs/benchmarks/outcomes-compatibility-linux.jsonl
```

## Editor setup

The [macOS comparison](workflows.zip "ZIP member outcomes-materialize.json") generated the same 256
files from a single producer. The original CLI ran Git's ignore checker
512 times for setup and 256 times for the freshness check. Batching reduced
these to two and one respectively. Both CLIs refused a destination when
the last file lost its ignore rule. Setup took 20.2 seconds and 1.7 seconds
respectively in one paired run. CI checks the process counts and refusal
behavior, since elapsed time depends heavily on host load.

## Small application

The [candidate on macOS](workflows.zip "ZIP member outcomes-after.json") agreed with native execution
on all 21 phases across three rounds. The [Linux run](workflows.zip "ZIP member outcomes-linux.json")
agreed on all seven phases. Each round caught the contract break at the web
test, reused generation on a comment-only edit, repaired the consumer and
matched the fresh native client's bytes.

The initial [baseline](workflows.zip "ZIP member outcomes-before.json") ran under a different load.
For a closer comparison the [four paired runs](workflows.zip "ZIP member outcomes-paired.json")
alternated which macOS CLI went first. Each CLI agreed with all 28 native
verdicts. The median sum of the four verification calls from break to final
check went from 3.75 to 4.00 seconds. Median verification CPU time for the
whole seven-step workflow went from 4.32 to 4.09 seconds. Cold verification
and the first broken edit were both slower in the candidate sample. These
are small samples from a shared host with concurrent builds. They provide
no evidence of an overall wall-time speedup on this application.

The [method](../outcomes.md) measures the tools. Diagnosis and editing time
are outside these measurements.

## Developer time

In the [four-session trial](outcome-productivity.md), two models each
completed four stages with native commands and with Anneal. All 16 first
submissions passed independent checks, including recovery from two defects
in a simulated merge. Claude took 572 seconds with native commands and
543 with Anneal. Gemini took 420 and 495 seconds respectively. One session
per combination on a shared host gives no clear productivity advantage.

The grader retried dependency installation for seven snapshots. A Git
wrapper blocked setup in one Anneal session. The protocol now allows the
required read-only commands. A missing bundle reported by `inspect` during
preparation did not recur in a fresh macOS checkout after an initial build
or a cached build with `--out`. Its cause remains unknown.

## Warm edits

In the [FastAPI study](outcome-latency.md), the median warm UI edit
fell from 17.43 to 12.56 seconds. Staging fell from 9.64 seconds to
103 milliseconds. Initial population cost more, with the first UI edit
taking 29.62 seconds compared with 20.42 seconds. The generator
configuration edit also regressed from 30.70 to 61.13 seconds. These
single-machine results support a benefit for repeated UI edits only.

## Incremental tree inputs

A warm action records the staged inputs before the tool can edit them and
commits that record only on success. An unexpected file in a staged tree,
a different link target, directory structure or executable bit causes
cold staging in the same slot. A content-only change still uses per-file
sync. The FastAPI measurements above predate these extra checks.
The local warm manifest uses version 3 when it needs
a layout digest. Older readers treat the unknown header as a cold start.
The [checkout study](outcome-fidelity.md) covers the separate path from
a fetched archive to files a native editor or test runner reads.

## Self-hosting and retention

The [self-hosting study](outcome-selfhost.md) measured 627 non-skipped
cases across 22 required non-Cargo targets on macOS. An independent
enforced Linux run verified the same 22 labels individually with 628
non-skipped cases. The current graph adds a 23rd target for workflow evidence
and 17 offline compatibility cases. The current minimum is 659 non-skipped
cases outside Cargo.

The [full Linux run](history.zip "ZIP member outcomes-selfhost-linux.json") passed with enforced
sandboxing and debug information disabled. All 30 targets were reachable,
including six supporting file groups. Anneal executed 409 actions and
reused 289 local results. The 24 suites reported 644 non-skipped Rust cases,
660 other non-skipped cases and 22 skips. Three exit-status checks report
no counts. The doc-test and benchmark-binary actions reported zero cases.
Sampled peak disk use for the store and local state was 4.48 GiB.
The evidence file keeps the run summary, per-suite counts, zero-case
actions, graph audit and binary hashes. It omits individual action logs.

The [disk-pressure study](outcome-disk.md) uses disposable storage to
exercise warning, dry-run and opt-in reclamation behavior. On a private
160 MiB APFS volume, one cleanup among four concurrent builds reclaimed
10.1 MiB. Recent entries and a largely clone-shared warm tree survived.
No automatic disk-pressure cleanup runs until the user sets a floor.

## Parallel workspaces and libraries

The [scale study](outcome-scale.md) compared two alternating trials at
10, 20 and 30 workspaces on one Mac. With 30 workspaces and a four-job
machine limit, cold pnpm installs fell from 30 to one and the mixed-language
example ran 16 actions instead of 103. All 1,440 workspace invocations
agreed with their checks. These are local results under substantial host
load. Script determinism remains an explicit declaration.

The [macOS](outcome-libraries.md) and [Linux](history.zip "ZIP member outcomes-libraries-linux.jsonl")
library runs cover locked offline loads, an upgrade, a revert and refusal
of changed releases. [External rule libraries](../libraries.md)
contain Starlark. Helper programs remain explicit workspace inputs.
