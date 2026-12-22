# Native tool integration review

Anneal owns the sandbox, declared inputs, verification policy and cached
results. Cargo owns compilation and test target selection. npm and pnpm
own installation and script execution. An optimization needs a way to
tell when its assumptions have stopped holding.

## What changed

| Decision | Reason and boundary |
| --- | --- |
| Parse Cargo's artifact records | A text search for `"test":true` also matched ordinary library targets. The executor requires a successful finish and a unique executable for each requested package, target kind, name and source. It rejects ambiguous or incomplete streams and follows no symlinks when copying binaries. |
| Keep compiler reuse conservative | Both the compiler cache and checkpoint filter read rustc dependency files with one parser. A stale `PWD` only counts as an alias if it resolves to the crate's actual directory. Nested wrappers and custom linker arguments bypass the compiler cache. The ordinary machine budget still applies. |
| Track workspace build scripts | A build script can omit a file from its rerun directives. The wrapper adds a dependency on the staged compiler context for workspace build scripts in an ordinary warm target. Cargo then reconsiders the script even on unrelated source edits. Selected tests have separate checkpoint rules. |
| Partition macOS artifacts | Darwin debug libraries and unit binaries can embed a warm or transient path. Sharing a result key across those modes caused a real output conflict after committing a working-tree edit. Portable builds with debug info disabled also need a distinct private Cargo target because Cargo cannot see path remapping added by a wrapper. Matching portable builds can still share results across worktrees. |
| Keep test selection explicit | Cargo member hints can miss a cross-member `include!`. The regression suite checks that ordinary and full verification catch the failure even if a quick check passes. |
| Reuse only staged inputs for npm | The executor removes undeclared files before the next warm build and discards interrupted state. This removes the guest-written cleanup ledger. The runner handles newly created top-level module caches to avoid unnecessary cold installs. Changed module layouts still require a fresh sandbox. |
| Share portable pnpm installations | Portability depends on the installation. A script's determinism flag controls caching of that script's result. Each script restores a private copy, including scripts that must always run. [Portability rules](../pnpm-workspace.md#persistent-state-model) and [installation study](architecture-pnpm.md). |
| Bound Linux mount arguments | A real 3,200-input action exceeded Bubblewrap's 9,000-argument limit. Anneal can now group complete read-only subdirectories, excluding ancestors of declared writes, state and independent mounts. The [follow-up](virtualization-linux.md) also handles flat inputs with writes in subdirectories. A write directly beside thousands of files can still exceed this limit. |
| Report checkpoint fallback | `anneal test -v` and the optional `actions[].cargo_test.fallback` JSON field explain missing or changed state, unsupported configuration, restore failure and publication failure. See [selected test states](../cargo-check.md). |

### How much simpler is it?

The [audit counter](../../scripts/architecture-audit/measure.py) found 54
references to Cargo target layout after integration, down from 57. References
to JavaScript package-manager internals fell from thirteen to eight. The
Cargo JSON marker counts the new structured parser too, so it rose from
eight to nine even though shell scraping of unit artifacts is gone.

| Audited area | Change in nonblank production lines |
| --- | ---: |
| npm and pnpm | −193 |
| Cargo compiler cache and target state | +210 |
| Cargo rule, artifact collector and safe file handling | +519 |
| Toolchain identity | +16 |
| **Total in the audited files** | **+552** |

The audit includes the new collector and safe file helpers. It excludes
unit tests after the first `#[cfg(test)]` and does not cover the entire
repository. This iteration removed some fragile dependencies and grew the
implementation. The largest remaining dependency on Cargo internals is
the opt-in test checkpoint.

### Cache transition

The Cargo rule epoch advances to 5 and the rustc cache key protocol to v4.
npm build sandboxes use epoch 2. A v4 warm manifest records Unix status
change time alongside size and modification time so restoring an input's
mtime after a same-length rewrite cannot ordinarily hide the edit. Older
warm records cause a cold population. The metadata check assumes a local
filesystem with reliable, sufficiently fine-grained timestamps. It is not a
cryptographic proof of unchanged content. The action cache still quarantines
conflicting bytes.

## Evidence and interpretation

The [audit](architecture-audit.md) describes the frozen source before these
changes. Its compiler-wrapper finding identified a missing identity input.
The original nested-wrapper probe failed at argument forwarding on macOS.
A stale cache hit through that specific route was never demonstrated.
The regression changes the wrapper at the same path and requires the new
compiler error, with no hits or stores for the wrapped compilation.

The [release harness](../../scripts/architecture-perf/run.py) alternates order
and uses an independent clean verification at the end of each arm. Its
[initial same-binary run](architecture-perf.md) found the macOS cache conflict.
The baseline includes work that had yet to be committed. A checkout of the
branch tip alone cannot reconstruct it. Compare binary hashes in the records.

### Paired releases

The [release comparison](architecture-release.md) ran six alternating pairs
on macOS arm64. In all six, the frozen binary failed the final full check
after edit, failure and repair. The candidate passed every outcome check,
including comparison against a clean store. The combined report retains the
baseline failures. The host load average exceeded 380 on 14 CPUs. Of eleven
wall-time budgets, two passed (dependency edit and repair) and nine were
inconclusive. This run cannot establish an overall speed improvement or
rule out a regression.

| Wall time, median in ms | Frozen | Candidate |
| --- | ---: | ---: |
| Cold full | 4,287 | 4,270 |
| Warm full | 278 | 239 |
| No change | 102 | 85 |
| Leaf edit | 4,104 | 3,821 |

The reported CPU budget failures deserve a separate check. On a cold
single-job unit suite, the frozen build's median Darwin `wait4` CPU was
3.69 s, **below** the 6.73 s observed by sampling per-process CPU. The
candidate measured 6.67 s and 6.41 s respectively. Both ran 21 cases with
19 compiler misses each. Sampling misses short processes and the end of
each process. The [four pairs](history.zip "ZIP member architecture-cpu.json") show that the original
CPU comparison undercounts the frozen arm. They cannot establish CPU parity.
See the [Darwin sampler](../../scripts/architecture-perf/darwin_cpu.py).

### Correctness and cost of reuse

- A [build script](../../scripts/architecture-perf/build_script.py) reads a
  schema it omits from its Cargo rerun directives. Both schema edits failed
  on the frozen release in all four pairs. The guarded release passed all
  eight checks, matching the clean Cargo reference. The median unrelated
  edit rose from **1,112 to 1,500 ms**. The extra work is deliberate until
  there is a reliable way to identify everything a build script reads.
  [Per-edit results](history.zip "ZIP member architecture-build-script.json"). A [second check on the
  integrated release](history.zip) reproduced all
  four stale baseline results across two pairs and none on the candidate.
  The unrelated edit took 538 ms frozen and 1,067 ms guarded in that check.
  The magnitude is noisy, but the guard has a real cost.
- The [checkpoint study](architecture-checkpoints.md) also found a distinct
  stale result in all three baseline runs when a build script replaced a
  retained sibling source. Anneal snapshots staged inputs before compilation
  and checks them afterwards. A rewrite invalidates retained units and can
  cost another compile. The optional checkpoint stays opt-in. The frozen
  audit understated this correctness risk.
- In the [npm study](architecture-npm.md), Vite and TypeScript both reused
  their private trees through five edits after removal of the cleanup ledger.
  The debug-build median was 1,415 ms versus 1,846 ms before. Noise was high.
- In [two alternating 30-worktree trials](history.zip "ZIP member architecture-scale.jsonl"), both
  releases used **one pnpm installation and one tarball request** per cold
  pnpm group. Across cold pnpm, divergent source edits and polyglot onboarding,
  all 360 checks passed, with zero reported leaks or lease budget violations.
  The candidate's divergent edit batches took 41 and 51 seconds against 55
  and 22 seconds frozen. The work-sharing result is repeatable. Throughput
  needs more samples on a quieter machine. [Scale summary](history.zip "ZIP member architecture-scale.json").

These records refer to successive builds. The release comparison predates
the separate build-script fix and uses a fixture without build scripts.
The build-script probe isolates the wrapper change. Scale and CPU use the
combined binary pair described by the CPU record. Subsequent toolchain
identity and diagnostic changes are covered by functional checks. The
recorded times describe those measured builds.

To repeat the scale comparison, use a fresh output directory for each run
because the scale runner appends rows. Each CLI must have its matching
`anneal-rustc-wrapper` beside it.

```sh
python3 -B scripts/architecture-perf/run.py --baseline "$BEFORE" --candidate "$AFTER" \
  --trials 6 --native first --scratch "$OUT/scratch" --out "$OUT/release"
python3 -B scripts/architecture-perf/build_script.py --baseline "$BEFORE" --candidate "$AFTER" \
  --trials 4 --out "$OUT/build-script.json"
python3 -B scripts/outcome-scale/run.py --before "$BEFORE" --after "$AFTER" \
  --workers 30 --suites pnpm_scale,polyglot_scale --machine-jobs 4 --per-worker-jobs 2 \
  --trials 2 --scratch-dir "$OUT/scale" --json-out "$OUT/result.json" --jsonl-out "$OUT/result.jsonl"
```

### Which native work to reuse

Keep the wrapper for cross-worktree reuse. On the frozen release, the
[compiler comparison](architecture-compiler.md) counted 36 hits in 41
wrapper lookups on a new worktree. sccache hit 26 of 35 attempted
compilations and declined another 14 requests. Those denominators differ.
In a single worktree, native Cargo was substantially cheaper for the edit
loop. The fixture changed non-Rust files on every step, preventing the
optional checkpoint from staying warm. Adding an unread Markdown file
also forced a cold checkpoint in an isolated probe.

The undeclared proc-macro read in that study and the missing build-script
directive above both argue against narrowing invalidation to just Cargo's
reported dependencies. Avoid deleting the wrapper or turning on checkpoint
reuse by default based on these measurements. The recorded CPU figures have
the Darwin accounting caveat above.

### Persistent Cargo targets

In the [12-crate experiment](architecture-persistent.md), running tests
against an APFS clone protected Cargo's private target from a test that
wrote into `OUT_DIR`. Running read-only binaries in place and cloning only writable
directories took 27.2 seconds across the warm steps, close to native
Cargo's 27.3 seconds. It agreed with clean Cargo on only 10 of 13 steps.
The guarded version agreed on 13 of 13 and took 44.9 seconds. Those
totals sum per-step medians from the same three rounds on macOS.

Keep the private target prototype experimental. The guard deletes private
Cargo fingerprints and assumes undeclared build-script inputs are non-Rust
files inside the workspace. The frozen Anneal release also missed the
undeclared edit and deletion in all three rounds of the first series.

The [integrated release follow-up](history.zip "ZIP member architecture-persistent-followup.jsonl")
matched clean Cargo on all ten steps with 103 cases each. That includes the
edit, deletion, same-mtime rewrite and a test writing generated output.
This is one correctness replay. To repeat it from the project shell, set
`AFTER` to the absolute path of the integrated binary in this repository
and supply a matching sibling wrapper.

```sh
python3 -B scripts/architecture-persistent/run.py --variants oracle,anneal-release \
  --anneal-release "$AFTER" --rounds 1 --output "$OUT/persistent.jsonl" \
  --steps leaf_edit,same_mtime,same_mtime_revert,undeclared_edit,undeclared_delete,resync,poison_arm,poison_trigger,poison_disarm
```

### Toolchain qualification

The [compatibility matrix](architecture-compat.md) compares verification
with clean Cargo on two platforms. On the integrated snapshots, [66
step comparisons](history.zip) passed across
Nix Rust 1.95.0 on both platforms and pinned 1.100.1 on macOS. Returning to
the original toolchain in a shared store passed too. The [separate probes](history.zip "ZIP member architecture-compat-followup.jsonl") cover local compiler replacement and
the generated Rust 1.99.1 preset. Non-Nix compilers still needed a portable
wrapper. The tested nightly stopped publishing library files where the
ordinary build rule expects them. Keep that warning visible until the
build rule consumes Cargo's reported library artifacts.

### Filesystem experiments

The [Linux experiment](architecture-linux.md) measured 18 ms for a small
edit over a prebuilt 20,000-file base using a temporary overlay. A directory
rename can fail with `EXDEV`, and scanning all files cost 20–35% more.
The [macOS experiment](architecture-macos.md) measured 180 ms for a whole
APFS directory clone and 980 ms with validation. Deleting that clone took
seconds. The per-file control was a model. Neither figure estimates the
end-to-end time of an Anneal build.

Keep both filesystem strategies experimental until an end-to-end test
includes view publication, validation, execution, reclamation, interruption
and fallback. Writable hardlinks into shared content failed isolation checks
on both platforms.

### Self-verification

Full root verification passed on macOS arm64 and under enforced Linux
arm64 isolation. Each reported 699 actions. A second unchanged macOS
verification had 699 local hits and zero executions. Linux reported
1,357 cases with 22 skipped, macOS 1,354 with 30 skipped. Neither had
a failed case. These counts include the repository's existing exclusions
and platform-specific tests.

Eight unit tests open TCP listeners. The first sealed macOS run failed
on those binds. The root now disables the workspace's only default
features, the two `loopback-tests` flags. On macOS this reports eight
explicit ignores. All eight passed under native Cargo and in sealed Linux.
The [self-hosting guide](../self-hosting.md) describes the boundary.
Review the root configuration if a production default feature is added.

### Remaining limits

- The [Cargo matrix](../cargo-compatibility.md) checks selected released
  toolchains and treats prerelease channels as early warnings. It cannot
  establish guarantees for every configuration or every future Cargo layout.
- The optional dependency checkpoint still recognizes private Cargo files.
  Unknown shapes lose reuse. A compile after a script rewrites staged
  sources can drop back to incremental state. Linux binds those sources
  read-only and the same script can instead fail at the write.
- pnpm metadata normalization remains specific to tested layouts. The
  lockfile reader handles a subset of YAML. Changes to uv's virtual
  environment layout and new compiler flags also require ongoing testing.
- The artifact collector buffers Cargo's JSON output. Very large workspaces
  can pay additional memory cost. The shared parser and typed checks add
  Rust code even where they remove embedded script logic.
