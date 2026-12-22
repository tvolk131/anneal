# Verification and native tool integration

Local checks on December 17, 2026 used Apple Silicon on macOS and a Linux
arm64 Docker container. Individual studies used separate builds of the
working tree as changes landed. Binary identities are in the records.
GitHub-hosted Linux x86_64 and the scheduled workflow remain untested here.

## Self-verification

Two [complete runs per platform](history.zip "ZIP member confidence-self.json") passed, with 699
actions in each graph. The macOS repeat had 699 local hits. On Linux,
696 actions were local hits. Cargo build, check and unit-test compilation
executed again with zero compiler-cache misses. This matches the
[previous repeat](virtualization.md#anneal-verifying-itself). The macOS
checkout reused a local store from integration testing. Linux required
sandbox enforcement. These runs exercise the declared self-hosting graph.
[Host-only suites](../self-hosting.md#documented-gaps-and-limitations-that-remain-in-ci)
still run through native Cargo.

The first native workspace run overlapped development and had failures,
including outdated cache-hit expectations, a timing-sensitive parallelism
test and a doctest whose dependency was being replaced. The failed suites
passed on rerun. These were targeted reruns, including 650 regression tests
and 20 warm-state tests. The final Cargo diagnostic change was checked
separately. The repository was also checked with rustfmt and workspace
Clippy with warnings denied.

## Does scoped verification miss failures?

In a [paired selection study](confidence-selection.md), the pre-change
build missed required work in 14 of 50 named cases and 8 of 150 generated
cases. The updated build missed none on that sample. The safety checks
include changed action keys even when the edit leaves tests green.

The release run separately compared
scoped and full verification on 50 named edits and 55 generated edits
(seeds 6201 through 6255). It also compared failure owners and changes to
action keys. The [105 records](history.zip "ZIP member confidence-scope-oracle.jsonl") include each
edit, the selection and both process exit codes.

| Scoped and full outcomes | Cases |
| --- | ---: |
| Both passed | 47 |
| Both failed a check | 50 |
| Both reported errors | 3 |
| Scoped refused an empty selection while full passed | 5 |
| Scoped passed while full failed or errored | 0 |

The five refusals were seeds 6216, 6217, 6219, 6239 and 6253. A green run
of unrelated checks gives no evidence that the changed package was covered.
The CLI continues to report a missing verification target. This sample
cannot prove that all project-specific reads are modeled.

A nested BUILD file establishes package ownership. A rule in an enclosing
package can still consume files beneath that boundary. Selection now
includes those possible readers and their dependents. Declared symlinks
and ignored source files need special care because a Git diff can omit
changes to the bytes an action reads. The opt-in
[scope audit](../verify.md#audit-the-selected-scope) analyzes the full
graph and checks action identities against a successful local baseline.
It widens the run if a step outside the selection changed, if an observed
reader was missed or if the comparison lacks evidence. This costs more
analysis and cannot discover an undeclared runtime read.

### Cost of checking the scope

The [64-package fixture](../../scripts/confidence-scope/run.py) creates a
passing baseline, edits one package, then commits a failure in a different
package with an otherwise clean checkout. Each of the five candidate
runs widened to 64 targets and identified the failure outside the diff.
The ordinary edit selected just one target, even with auditing enabled.

| Operation | Previous CPU ms | Candidate CPU ms | Previous wall ms | Candidate wall ms |
| --- | ---: | ---: | ---: | ---: |
| Plan | 29 | 41 | 117 | 125 |
| Warm scoped verification | 47 | 57 | 91 | 164 |
| Warm verification with scope audit | — | 86 | — | 148 |
| Warm full verification | 78 | 81 | 278 | 204 |

These are [five-trial medians](history.zip "ZIP member confidence-scope.jsonl"). Host load ranged
from 464 to 470. Auditing used more CPU than full verification in this
small, almost entirely cached graph. It can still avoid executing expensive
unchanged steps. Ordinary scoped runs also pay for the ignore and symlink
checks. Git's ignore probe now overlaps diff collection. The wall-time
order is too noisy to draw conclusions about small differences.

## Can other tools consume the build?

The [toolchain checks](confidence-toolchains.md) exercised a library-only
replacement at the same path and a fresh setup without a Nix toolchain
manifest. Local identity now includes library directory entries, linker
identity and SDK information. In-place changes during a build remain
unsupported.

The [compatibility matrix](../cargo-compatibility.md) passed 27 comparisons
per toolchain for six Cargo versions on each platform. All 12 cold builds
exported a library that a separate rustc invocation linked and executed.
The [artifact study](confidence-artifacts.md) covers duplicate library builds.
Nightly had moved outputs and started emitting a metadata stub inside the
archive. Cargo's JSON identifies the file, and the consumer checks that
the exported file actually works without its private metadata sidecar.
If Cargo produces multiple indistinguishable candidates, Anneal stops.

The [matrix builds](history.zip "ZIP member confidence-compat.jsonl") requested embedded metadata
through Cargo's environment. The final build passes the same setting as a
Cargo configuration argument to avoid adding it to the compiler environment.
A [follow-up with the final setting](history.zip "ZIP member confidence-compat-quick.jsonl") passed
all ten smoke comparisons and the independent consumer on every macOS
toolchain and on Linux nightly. None of these runs tests an actual GitHub
Actions event.

## How much does the Cargo checkpoint save?

The [large edit benchmark](../../scripts/bench-large-edits.py) used one
worker, 96 local crates, 34 registry crates, 2,571 Rust files and two
rounds per edit on macOS. Values below are median seconds. The
[records](history.zip "ZIP member confidence-large.jsonl") include the expected failures and repairs.

| Mode | Leaf wall | Leaf CPU | 42-unit edit wall | 42-unit edit CPU |
| --- | ---: | ---: | ---: | ---: |
| Native Cargo | 1.41 | 0.73 | 4.49 | 6.88 |
| Anneal standard | 11.17 | 19.73 | 20.45 | 21.34 |
| Previous dependency checkpoint | 7.51 | 4.45 | 10.81 | 14.05 |
| Revised dependency checkpoint | 6.12 | 6.62 | 11.77 | 14.99 |

The [checkpoint alternatives](confidence-cargo.md) include a direct comparison of build-script rerun strategies.
The revised checkpoint used less CPU than standard Anneal on both edits.
It spent more CPU than the previous checkpoint. Refreshing workspace
build-script sources makes Cargo rerun the scripts and reconsider downstream
compilations. Even cache hits cost time. This removes the need to delete
private Cargo fingerprints. Keep dependency reuse opt-in. Native Cargo
remains the fastest warm loop in this fixture.

The [build-script perturbation check](history.zip "ZIP member confidence-build-script.json") also
passed on both releases. The shared host was heavily loaded, with load
averages in the hundreds. Two rounds and separate runs for the previous
checkpoint are insufficient to establish a small wall-time change.

## Trying the workflow

- [Manifest inference](../manifest-inference.md) lets a repository try
  `anneal --infer plan` and `anneal --infer verify` before writing BUILD files.
  Explicit declarations win. Strict inference stops at unsupported inputs.
- [Native code generation](../generation.md) uses existing materialization
  settings. `anneal gen --check` reports stale copies and `anneal gen --watch`
  follows Git-visible edits. Builds and tests still use generated inputs
  directly from the store.
- [Sandbox diagnostics](../sandbox-diagnostics.md) use the failing tool's
  output and declared paths to suggest specific checks. A missing path
  alone cannot prove that the sandbox denied access.
- [Linux staging](confidence-linux.md) deduplicates toolchain mounts and
  gives experimental writable dependency overlays a disk-backed upper.
  Large flat input sets beside declared outputs can still exceed bubblewrap's
  argument limit. Test artifact mounts have a separate implementation.

The [paired release trials](history.zip "ZIP member confidence-release.jsonl") ran a seven-crate
fixture with 21 unit cases in alternating order three times. Every hard
outcome check passed. The performance budgets were inconclusive. Host load
rose from 403 to 499 on a 14-core machine during that run.

## Sharing across worktrees

The [package manager checks](confidence-packages.md) cover install inputs
and compatibility with npm, pnpm and uv. A remaining difference matters
for CI. When an unreviewed dependency needs a lifecycle script, pnpm 11
can reject the install. Anneal disables lifecycle scripts and can still
install that dependency unbuilt. Keep a native install check when this
distinction matters.

The [scale run](history.zip "ZIP member confidence-scale.jsonl") covered 1, 5, 15 and 30 workers,
one trial per configuration. Each candidate cold pnpm run executed one
seed and one install, including at 30 workers. Divergent source edits
needed neither step again. The combined Rust, Python and JavaScript
fixture executed 16 actions per cold group at every size. All 153 candidate
worker results matched the expected output across the three scenarios.
One sample per group supports a sharing check only.

## Directory staging and cleanup

The [tree benchmark](history.zip "ZIP member confidence-trees.jsonl") exercised the actual CLI
with one warm-up and three alternating trials. All independent content,
mutation, link, mode and cleanup checks passed. None of the timed runs
left a sandbox behind at CLI exit. The [macOS study](confidence-macos.md)
isolates the changes to template validation and parallel deletion.

| Tree size and consumer | Previous median seconds | Candidate median seconds |
| --- | ---: | ---: |
| 2,000 files, read 16 | 0.98 | 1.05 |
| 2,000 files, read all | 1.16 | 1.37 |
| 20,000 files, read 16 | 7.56 | 4.15 |
| 20,000 files, read all | 8.95 | 8.46 |

Whole-command time includes the wait for background removal at process
exit. The action's teardown timer measures handing the directory off.
Treat the large-tree result as directional. The smaller tree had higher
candidate medians and load rose from 482 to 498.

## Why disposable macOS paths stay unique

Using a stable sandbox path would let the compiler cache reuse some
libraries that embed it. A [Seatbelt probe](../../scripts/confidence-macos/path_lifetime.py)
kept a shell alive with a write rule scoped to a temporary directory,
renamed the directory and created a new one at the original path. The
shell then wrote its marker to the replacement. The old directory had
no marker. This checks the operating system's path rule in isolation.
It does not establish that an Anneal action left such a process behind.

A workspace lock and a rename serialize launches, but neither proves
that every process which received that permission has exited. Keep
unique disposable roots until that lifetime is enforced. The separate
opt-in paths for retaining warm state still deserve review under this
condition.
