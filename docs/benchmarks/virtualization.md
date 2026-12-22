# Cargo checkpoints and sandbox staging

For subsequent changes to Cargo checkpoint reuse, toolchain qualification
and Linux overlay storage, see the [integration results](confidence.md).
The measurements below describe the earlier implementation.


December 17, 2026 · macOS arm64 on APFS and Linux arm64 in Docker

Anneal delegates more of the rebuild decision to Cargo. It also has more
platform code to keep actions isolated. The two changes have different
tradeoffs, and the performance evidence varies by workload.

## What a project gets

| Area | Behavior | Boundary |
| --- | --- | --- |
| [Cargo outputs](virtualization-artifacts.md) | Deliver the artifacts Cargo identifies and validate the executable Cargo selects for a test. | If two library builds match and no workspace copy distinguishes them, the build reports both paths and stops. |
| [Selected tests](virtualization-cargo.md) | Clone a private target, set source times from the content comparison and let Cargo decide which units need work. Publish before running tests. | Experimental, opt-in. Build-script reruns still depend on a private Cargo layout. Newer layouts use rustc incremental state. |
| [Compiler cache](virtualization-compiler.md) | Avoid writing entries that embed a disposable sandbox path. | Crates embedding the path must still recompile. Rewriting that path returned a stale value in a control experiment. |
| [Node installs](virtualization-node.md) | Stage the pnpm seed as a private writable input. Include local directory dependencies and member bins in the install key. | Unsupported store layouts fail early. npm retains its private warm tree for tools that write under `node_modules`. |
| [macOS staging](virtualization-perf.md) | Clone eligible trees with at least 256 entries from a verified template. Clone the private Cargo vendor set for concurrent readers. | Small, overlapping or unsuitable trees use individual file staging. Whole-tree clones require a compatible volume. |
| [Linux staging](virtualization-linux.md) | Group read-only inputs when individual mounts exceed bubblewrap's argument limit. | An adjacent declared write can prevent grouping. Earlier grouping is opt-in because it restricts undeclared scratch writes. |
| [Memory-backed writes](virtualization-ram.md) | A stateless, uncached Linux action can opt into a temporary overlay for a writable dependency tree. | No automatic RAM staging. Six whole-tree tmpfs workers were killed under memory pressure. All 90 overlay workers completed, but chmod alone can copy up a whole file. |

### Why directory cloning helps

A single APFS directory clone gives the sandbox its own files and shares
their data blocks until writes. The first use still builds a template from
verified blobs. After cloning, Anneal rechecks the original through a pinned
descriptor. A 32-byte digest covers the tree identity and the sorted walk
of names and metadata. This removes a second on-disk inventory format. It
assumes a trusted local store and reliable change times. A damaged template
is disposable. It cannot become an action result.

A clone saves copying bytes. Deletion still removes every directory entry,
updates inode and block references and journals the changes. A busy executor
can rename a retired directory out of the way and overlap removal with the
next action. One worker can process one directory and queue one more. Low
space or saturation forces synchronous deletion. The executor drains the
queue before releasing the workspace lock. The final action can still pay
for deletion, so the useful latency metric is wall time through process
exit. The teardown phase alone can measure just the handoff.

The [paired APFS test](virtualization-perf.md) timed warm CLI commands
including cleanup. With 20,000 files, reading 16 took 11.67 s before
and 2.99 s after. Hashing all files took 13.68 s before and 5.37 s after.
All twelve pairs across both sizes favored cloning. The checkout, store,
file modes and links passed the integrity checks. No sandbox remained at
exit. The first use still paid for creating the template. Three trials per
case on a heavily loaded host give only a rough estimate.

### What the compatibility runs establish

The [matrix](../cargo-compatibility.md) compares against clean native
Cargo. All 324 comparisons, 12 mixed-mode checks and ten visits in the
two toolchain-switch sequences passed. Non-Nix projects used a portable
wrapper. On APFS the main fixture retained dependency builds on 1.88.0,
1.95.0 and 1.99.1. A [follow-up](history.zip "ZIP member virtualization-layout.jsonl") confirmed
that 1.100.1 and nightly skip the incompatible restore before cloning.
The Linux container did not support reflinks.

An independent [12-crate workspace](history.zip "ZIP member virtualization-persistent.jsonl") matched
clean Cargo on all 14 steps. It included a backdated edit and revert, a
build script with an omitted read, deletion, test writes into build state,
and failure recovery. The [build-script check](history.zip "ZIP member virtualization-build-script.json")
also passed with both release builds.

## Release comparison

The [paired release report](virtualization-release.md) covers six alternating
trials of each build. All hard checks passed. Median executed actions, local
hits and compiler hits and misses agreed for every step. Nine of eleven CPU
intervals met the budget. Leaf and dependency edits were inconclusive. All
wall-time intervals were inconclusive. Host load rose from 444 to 531 on
14 CPUs. Neither a blanket speedup nor a tight regression bound follows
from these measurements.

The baseline was a copy of the working tree before this wave, including
existing unpublished changes. The paired builds used the same Nix toolchain.
The baseline CLI hash starts with `dc3b1c471b0b8ab5`. The release,
build-script and worktree trials used `f23831281e80ea21`. The tree and
96-crate trials used `f1de68c565a97051`, including the final APFS validation
changes. Both candidates occupied the same `after/anneal` path at different
times. The matrix, filesystem probes and full verification ran at
different integration points. The timed CLIs predate the final protection
against build scripts redirecting timestamp updates through links. The
focused test reproduced an outside timestamp change on the prior version
and passed after the fix on both platforms. The [15 selected-test
checks](history.zip) on 1.95, stable and nightly used
the rebuilt macOS release `a56869fc3ba5ea65`. That build also passed
[14 checkpoint steps](history.zip "ZIP member virtualization-checkpoints.jsonl"), including a
deliberately stale expectation, backdated edits and generated sources.

## Selected tests on 96 local crates

[Large edits](../../scripts/bench-large-edits.py) used one worktree per mode,
34 registry crates, 2,571 Rust files and two matched rounds per scenario.
The fan-out change rebuilt 42 units in native Cargo. Each cell gives
median **wall / child CPU seconds**. Child CPU on macOS can undercount
descendants. Standard uses the incremental checkpoint. Dependencies uses
the opt-in private target. Native Cargo uses its own working directory
without Anneal's sandbox or result cache.

| Mode | Leaf edit | Fan-out edit |
| --- | ---: | ---: |
| Standard before | 8.65 / 22.49 | 9.95 / 23.30 |
| Standard after | 8.36 / 21.40 | 7.74 / 23.16 |
| Dependencies before | 5.10 / 3.44 | 9.32 / 13.22 |
| Dependencies after | 3.72 / 4.04 | 5.50 / 13.36 |
| Native Cargo | 1.44 / 0.89 | 2.53 / 7.20 |

The simpler checkpoint retained a substantial CPU advantage over standard
mode on this fixture. Relative to the old dependency checkpoint, measured
CPU rose about 18% on the leaf edit and 1% on fan-out. Native Cargo was
faster throughout. Keep dependency reuse opt-in. Modes rotated within each
run, but the baseline ran first and host load varied substantially. Two
rounds cannot establish whether the lower wall times will hold.

All [35 outcomes](history.zip "ZIP member virtualization-large.jsonl") matched expectations,
including a deliberately failing leaf edit, failing fan-out edit and
recovery in each mode. For reproduction use `--agents 1 --rounds 2` with
`--modes standard,dependencies` on the baseline and
`--modes dependencies,standard,cargo` on the candidate. Both invocations
used the default eight machine jobs and native Cargo parallelism.

## How much code changed?

The [existing counter](../../scripts/architecture-audit/measure.py) found
20 references to Cargo target layout in the audited files, down from 54.
Its eight target-state files fell from 3,263 to 2,648 nonblank production
lines. The checkpoint module alone fell from 1,152 to 583. This counter
includes comments and stops at the first test section. It measures a
specific set of files, so it misses much of the new filesystem code.

Across Rust files in `crates/anneal-*/src`, the implementation grew by
roughly 1,100 lines. That estimate excludes blank lines, line comments and
trailing test modules. The biggest new pieces were the APFS template and
Linux mount planner. The [APFS trials](virtualization-apfs.md) explain the
first-use cost, template invalidation and what happens to write attempts.

## One store across worktrees

Two alternating trials with 1, 5, 15 and 30 workers covered cold pnpm,
divergent source edits and a polyglot checkout. All 612 comparisons
passed, with no reported resource leaks or lease budget violations.
The cold pnpm groups used one install and one tarball request each.
The edited groups executed no installs. The 30-worker edited groups took
19.46 and 9.49 seconds with the candidate, against 19.21 and 8.29 seconds
before. The sharing result held across both trials. These timings do not
establish a throughput gain. See the [per-group records](history.zip "ZIP member virtualization-scale.jsonl")
and [aggregate report](history.zip "ZIP member virtualization-scale.json").

A [separate debug fixture](virtualization-node.md) with 300 packages and
30 worktrees reused one pnpm installation and one npm installation.
Changing a member manifest reinstalled from the seed without a network
request. Fresh staging and warm npm were close in that experiment.
Keeping warm npm preserves writes to private caches under `node_modules`.

## Anneal verifying itself

Two [full verification runs per platform](history.zip "ZIP member virtualization-self.json") passed
with 699 actions. The macOS checkout reused a store from earlier integration
checks. Its repeat had 699 local hits. The Linux repeat had 696 hits and
executed Cargo build, check and unit-test compilation without a compiler
miss. The Linux container required enforced isolation. These are correctness
checks, not comparable cold-start measurements.
