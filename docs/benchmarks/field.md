# Where Anneal helps and where verification falls short

We ran eight investigations on one macOS arm64 host and in a Linux arm64
VM. The most consequential finding was a gap between the checks a repository
expects and the checks a generated or hand-written graph actually requests.
A fast passing run can leave important code untested.

## Getting to a meaningful first pass

1. The [first-use survey](field-adoption.md) started with 79 pinned public
   repositories. Anneal generated targets for 50. Of these, 47 included
   tests and 29 had tests without a known setup blocker. Init now warns on
   mismatched pnpm pins, notices Python's `testing/` layout and avoids
   indirect watch scripts and 122 spurious Nickel fixture targets.
2. [Linux target analysis](field-readiness.md) found six blockers hidden by
   the original workspace-level check. Fixes for spaced paths, Cargo package
   boundaries and uv cutoffs brought the original group from 22/28 to 28/28
   passing. All 30 test targets across the expanded 29 projects analyzed.
   We selected just two projects for execution. Jinja passed 911 cases twice.
   Commander failed two of 1,430 cases by default. With three reviewed
   fixture links recreated in the sandbox, it passed twice.
3. The [toolchain study](field-toolchain.md) ran nine configurations.
   All four broken-manifest cases now fail `doctor` with a diagnosis.
   `anneal toolchain doctor --json` lists ordered steps and their side
   effects. It never adds host trust to the recovery plan. A separate live trial on
   both platforms provisioned Node 22.14.0 from the official checksum list
   and verified its exact version twice.

## Deciding whether to trust a pass

The [coverage study](field-coverage.md) used a separate set of 14 projects
with curated adoption patches. Eight deliberately selected faults escaped
baseline verification. Audit and coverage now identify all eight missing
checks or uncovered paths. The number of workflows with a detected gap
rose from 14 to 24 of 27. A gap points to work that needs review. It does
not prove the underlying code is broken.

The [candidate policy replay](field-policy.json) confirmed that ordinary
affected verification still accepted all eight changes. Strict policy
blocked all eight checkouts on graph gaps. These findings can predate the
change. Strict mode cannot identify the exact defect in a missing suite.

Use `anneal audit --strict` and `anneal coverage` when adopting a repository.
Review uncovered paths and wire the missing commands into the graph.
[Strict verification](../verify.md) also rejects a selected test suite that
conclusively reports zero non-skipped cases on the first run. Unknown counts
are reported separately. Declare minimum counts for critical test suites.

## How people and tools use the graph

- In [six independent agent trials](field-choice.md), all four agents
  given configured copies chose Anneal, including the two without README
  guidance. Both agents given unconfigured copies used native commands.
  All six changes passed independent behavior checks and all six test
  suites caught the reverted schema. These were fresh sessions of one
  model on one task family. They say little about human adoption or
  whether the choice of tool changes correctness.
- The [workflow harness](field-workflows.md) also passed 15 calibration
  checks across Rust, Python, generated contracts and release triage.
  Those controls are distinct from the six independent sessions.
- [Generated clients](field-generation.md) exercised Python, Node and Rust
  across three examples. In all 15 phases the expected result held,
  including cache reuse for identical schema bytes, materialization drift,
  consumer breakage and repair. CI now runs these examples on macOS and Linux.
- The [cache deployment](field-distributed.md) used 11 isolated Linux
  containers. In three runs, each fresh developer and concurrent consumer
  reused all 17 actions. A corrupted object forced one rebuild. Invalid
  credentials, namespace isolation and signature controls behaved as expected.
  This measured a private Docker bridge inside one VM. Physical hosts,
  production CI and WAN conditions remain untested.

## Speed and concurrent work

[Release comparisons and replay commands](field-integrated.md) cover four
generated workloads, four and six worktrees in the larger trials
and a separate fully cached Rust experiment.

- Focused edit medians dropped from 1,213 to 801 ms for Node, 1,100 to
  653 ms for Python, and 1,141 to 594 ms for generic actions. [Input staging](field-performance.md)
  improved in all four workloads. Rust warm edit medians moved in opposite
  directions in two samples. The second measured 1,968 ms with Anneal and
  531 ms for the narrower native command.
- Four worktrees with one job each finished a shared nine-action workload
  in a median of 0.88 s, down from 2.09 s. The larger [polyglot trials](field-productivity.md) passed
  artifact and isolation checks. The original checker incorrectly expected
  two workspace-specific pnpm actions to be reusable at every handoff.
  The candidate checker permits those reruns and compares the outputs. A four-slot cap increased elapsed time
  compared with uncapped sharing. The host was heavily loaded throughout.
- Real projects supplied the adoption, coverage and two execution studies.
  Generated or curated workloads supplied the timing comparisons. None of
  these experiments measures hours saved by a team.

## Priorities suggested by the evidence

1. Track time to the first verified, nonempty suite and compare its scope
   with upstream CI. Expand the two Linux execution trials before making a
   broader success claim. Twelve pnpm version mismatches and nine missing
   Cargo locks are concrete starting points.
2. Turn the missing CI steps into declared checks and replay the eight
   faults. Require a relevant failing action, followed by a passing repair.
3. Keep measuring Rust compilation and sandbox launch cost alongside
   first-run JavaScript cost. Repeat on an idle machine and a physical
   multi-host network before promising a latency or throughput ratio.
