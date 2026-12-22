# Competing architecture: persistent Cargo state with disposable test execution

This experiment tests an alternative to Anneal's checkpointed warm Cargo path. Each
workspace keeps one stable, private, writable Cargo target directory. Cargo alone
decides freshness. Tests never run against that state directly: they run in a
disposable execution layer that absorbs or denies their writes. The experiment
compares this design with a clean oracle, native incremental Cargo and the frozen
Anneal control on a coherent multi-crate workspace. It also checks the design against
edits where Cargo's own freshness checks are known to be weak.

No production code was changed. The experiment lives in
[`scripts/architecture-persistent/`](../../scripts/architecture-persistent/).
[Per-step records](architecture-persistent.jsonl) and a
[summary](history.zip "ZIP member architecture-persistent.json") accompany this report.

## Variants

| Variant | State | Freshness | Test execution |
| --- | --- | --- | --- |
| `oracle` | Fresh target dir every step, `CARGO_INCREMENTAL=0` | Clean build | `cargo test` |
| `native` | One target dir, incremental | Cargo (mtime + dep-info) | `cargo test` in place: tests can write into the target |
| `persistent` | Private stable target reached through a symlink | Cargo only | `cargo test --no-run`, then each test binary runs under `sandbox-exec` with writes to the state and the sources denied. The target symlink points at an APFS clone of the executables, `build/` (every `OUT_DIR`) and `tmp/`, which is discarded afterwards |
| `persistent-inplace` | Same | Cargo only | Executables run from the state, which is read-only under the sandbox. Only `build/` and `tmp/` are cloned |
| `persistent-guarded`, `persistent-guarded-inplace` | Same | Cargo plus a content-digest guard (below) | As above |
| `anneal-release` | Anneal store | Anneal, `--exec-mode incremental` | Anneal sandbox |
| `anneal-debug` | Anneal store | Same | Same |

Anneal ran `anneal test //:ws --exec-mode incremental --incremental-tests true
--reuse-vendor true --machine-jobs 2` with
`cargo_workspace(vendor_proc_macro_inputs=[], reuse_test_dependencies=True)`. The two
binaries are the release build at `target/architecture/before/anneal`
(`4082ea18…`) and the frozen debug build at `target/architecture/anneal` (`af6268fd…`).

**The guard.** Before each build it hashes every workspace file and compares the result
with the manifest from the previous build. It changes only the private Cargo state,
never user files:

- **Mtime-blind changes.** A file whose content changed but whose mtime is not newer
  than the previous build's start gets its owning package's
  `.fingerprint/<pkg>-*` directories deleted.
- **Possible undeclared build-script inputs.** If any changed, added or deleted file is
  not `.rs`, `Cargo.toml` or `Cargo.lock`, every fingerprint of every package that has
  a build script is deleted.

## Workload and challenges

The workload is a generated workspace of 12 path crates in a DAG, from `ws-core` down
to `ws-app`. Each crate has 8 modules with generic code and unit tests, and `ws-app`
has an integration test: 103 tests and 26 Cargo units in total. `ws-gen` has a
`build.rs` that declares only `rerun-if-changed=build.rs`, a common real-world
pattern. Its real inputs are `shared/schema.txt` and a glob over `data/`, and it
generates `OUT_DIR/gen.rs`.

Probe tests compare the generated constants with values that rustc does track (an
`include_str!` and a constant). There are probes both in `ws-gen` itself and
downstream in `ws-app`, so a stale test unit and a stale rlib are told apart. Every
step's edit is applied to every variant's copy before any variant runs. A variant is
correct for a step when its failing-test set equals the oracle's.

| Step | Challenge | Edit |
| --- | --- | --- |
| `noop`, `leaf_edit` | Warm | None; `ws-app` integration test |
| `dep_edit` | Dependency | `ws-core` root edit; all 11 dependents rebuild |
| `fail`, `repair` | Failure and repair | `ws-model` invariant broken, then restored |
| `same_mtime`, `same_mtime_revert` | Same mtime | `ws-model` constant changed and reverted, with the old mtime restored both times |
| `undeclared_edit` | Build script | `shared/schema.txt` edited |
| `undeclared_delete` | Deletion | `data/b.txt` deleted, with the expected count updated in `ws-gen` |
| `resync` | Build script | `build.rs` edited, which forces a rerun everywhere |
| `poison_arm`, `poison_trigger`, `poison_disarm` | Test writes | A `ws-gen` test overwrites `OUT_DIR/gen.rs` when armed; then `ws-gen` recompiles while `build.rs` stays fresh |

## Results

There were two series, each with three rounds. Each round regenerated the workspace,
started every variant from empty state and rotated the variant order every step. Cells
show median wall time / CPU time, both in seconds; ✗k/3 marks rounds that disagreed
with the oracle. Absolute times differ between the series because host load
differed, so compare within a series only.

### Series 1: clone the executables (rounds 0–2, load average median 370, range 312–595)

| Step | oracle | native | persistent | persistent-guarded | anneal-release | anneal-debug |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `cold` | 9.89 / 10.2 | 14.08 / 15.0 | 13.03 / 14.9 | 16.10 / 14.8 | 11.47 / 7.9 | 9.62 / 5.2 |
| `noop` | 8.36 / 10.8 | 0.31 / 0.1 | 1.20 / 0.3 | 1.39 / 0.3 | 0.10 / 0.0 | 0.11 / 0.1 |
| `leaf_edit` | 9.11 / 10.5 | 0.64 / 0.3 | 1.52 / 0.5 | 1.69 / 0.5 | 4.38 / 4.2 | 4.47 / 4.1 |
| `dep_edit` | 8.46 / 10.5 | 6.00 / 6.0 | 6.88 / 6.0 | 6.28 / 6.0 | 9.15 / 5.2 | 9.84 / 7.7 |
| `fail` | 7.33 / 10.9 | 3.55 / 4.0 | 4.17 / 4.3 | 4.56 / 4.2 | 7.14 / 4.8 | 6.22 / 4.7 |
| `repair` | 8.90 / 10.6 | 3.96 / 4.1 | 4.37 / 4.1 | 4.53 / 4.2 | 0.23 / 0.1 | 0.20 / 0.1 |
| `same_mtime` | 11.34 / 10.7 | 0.52 / 0.1 ✗3/3 | 1.23 / 0.3 ✗3/3 | 4.82 / 4.3 | 10.45 / 6.4 | 11.15 / 5.0 |
| `same_mtime_revert` | 10.13 / 10.9 | 0.17 / 0.1 | 1.33 / 0.3 | 6.06 / 4.2 | 0.11 / 0.1 | 0.18 / 0.1 |
| `undeclared_edit` | 8.75 / 10.7 | 0.77 / 0.7 ✗3/3 | 1.62 / 0.9 ✗3/3 | 5.92 / 5.1 | 6.37 / 4.2 ✗3/3 | 6.17 / 4.4 ✗3/3 |
| `undeclared_delete` | 11.89 / 10.7 | 5.98 / 4.6 ✗3/3 | 5.88 / 4.8 ✗3/3 | 5.62 / 5.0 | 11.81 / 4.7 ✗3/3 | 9.74 / 4.8 ✗3/3 |
| `resync` | 12.94 / 10.8 | 6.23 / 4.7 | 6.36 / 5.1 | 6.20 / 5.1 | 9.57 / 5.0 | 14.91 / 4.9 |
| `poison_arm` | 12.81 / 10.8 | 1.00 / 0.5 | 1.83 / 0.7 | 7.32 / 5.1 | 6.05 / 4.2 | 6.12 / 4.4 |
| `poison_trigger` | 12.48 / 10.4 | 6.38 / 4.5 ✗3/3 | 6.97 / 4.7 | 6.99 / 4.7 | 11.68 / 4.7 | 12.80 / 6.5 |
| `poison_disarm` | 7.85 / 10.2 | 5.07 / 4.4 ✗3/3 | 1.78 / 0.6 | 5.97 / 5.2 | 3.35 / 4.0 | 3.66 / 4.0 |
| **Warm total** | 130.4 / 138.5 | 40.6 / 34.2 | 45.1 / 32.5 | 67.3 / 53.9 | 80.4 / 47.5 | 85.6 / 50.7 |
| **Warm steps matching the oracle** | 13/13 | 8/13 | 10/13 | **13/13** | 11/13 | 11/13 |
| **Final disk (MiB)** | 67.6 | 233.0 | 233.7 | 233.1 | 362.3 | 362.2 |

### Series 2: execute in place (rounds 3–5, load average median 132, range 28–474)

| Step | oracle | native | persistent-inplace | persistent-guarded-inplace |
| --- | ---: | ---: | ---: | ---: |
| `cold` | 6.18 / 9.3 | 7.94 / 12.6 | 7.74 / 12.5 | 7.98 / 12.4 |
| `noop` | 5.95 / 9.9 | 0.14 / 0.1 | 0.35 / 0.2 | 0.30 / 0.2 |
| `leaf_edit` | 6.37 / 10.2 | 0.46 / 0.4 | 0.66 / 0.5 | 0.63 / 0.5 |
| `dep_edit` | 6.04 / 9.5 | 4.20 / 5.3 | 4.71 / 5.7 | 4.62 / 5.5 |
| `fail` | 5.71 / 9.5 | 3.22 / 4.0 | 3.44 / 4.0 | 3.41 / 4.1 |
| `repair` | 6.03 / 10.0 | 3.34 / 4.1 | 3.34 / 4.2 | 3.55 / 4.2 |
| `same_mtime` | 6.31 / 10.2 | 0.14 / 0.1 ✗3/3 | 0.35 / 0.3 ✗3/3 | 3.67 / 4.3 |
| `same_mtime_revert` | 6.14 / 10.1 | 0.11 / 0.1 | 0.30 / 0.2 | 3.61 / 4.1 |
| `undeclared_edit` | 5.78 / 9.4 | 0.68 / 0.7 ✗3/3 | 0.85 / 0.8 ✗3/3 | 4.58 / 5.0 |
| `undeclared_delete` | 5.46 / 9.2 | 3.80 / 4.4 ✗3/3 | 4.08 / 4.6 ✗3/3 | 4.31 / 4.9 |
| `resync` | 5.54 / 9.4 | 3.92 / 4.7 | 3.98 / 4.7 | 4.09 / 4.8 |
| `poison_arm` | 5.58 / 9.4 | 0.52 / 0.4 | 0.68 / 0.6 | 4.04 / 4.5 |
| `poison_trigger` | 5.47 / 9.3 | 3.44 / 4.2 ✗3/3 | 3.86 / 4.5 | 3.77 / 4.5 |
| `poison_disarm` | 5.42 / 9.3 | 3.37 / 4.0 ✗3/3 | 0.62 / 0.5 | 4.33 / 4.8 |
| **Warm total** | 75.8 / 125.5 | 27.3 / 32.4 | 27.2 / 31.0 | 44.9 / 51.6 |
| **Warm steps matching the oracle** | 13/13 | 8/13 | 10/13 | **13/13** |

Every disagreement with the oracle reproduced in all three rounds. No variant was
flaky.

## Where Cargo's own freshness checks are not enough

1. **Same-mtime content changes.** These include tools that preserve mtimes, restores
   and coarse clocks. Cargo reported the changed `ws-model` as Fresh and rebuilt 0
   units. The tests passed where the oracle fails. This is a false pass, and it hits
   any design that trusts Cargo alone. The revert step matched the oracle only by
   coincidence, because the content went back to what had been compiled.
2. **Undeclared build-script inputs, edited or deleted.** The `build.rs` did not rerun.
   After the edit, rustc recompiled the `ws-gen` test unit (its `include_str!` is
   tracked) against a stale `OUT_DIR`, so the workspace was internally inconsistent.
   The stale state lasted until an unrelated `build.rs` edit (`resync`).
3. **Test writes into build state.** This is a write-isolation problem, not a freshness
   problem. In native Cargo, the armed test overwrote `OUT_DIR/gen.rs`. The next
   `ws-gen` recompile picked up the poisoned file, and native stayed wrong through
   `poison_disarm` (4 probes failed). In every persistent variant the write landed in
   the disposable clone (`absorbed_writes` records `out/gen.rs`) and nothing was
   poisoned. Anneal was not poisoned either.

**Deleting fingerprints is subtle.** The first guard design deleted only the
`run-build-script` fingerprint. Cargo reran the script, but because the script's
`rerun-if-changed` list was unchanged it kept the `ws-gen` lib Fresh: 2 units rebuilt.
Downstream crates kept the stale rlib and `downstream_schema_is_current` still failed
([`guard_v1_undeclared_edit`](history.zip "ZIP member architecture-persistent.json"), from an aborted first
run). The working guard invalidates every unit of the affected packages: 17–20 units
rebuilt.

## Frozen Anneal control

Anneal handled same-mtime edits, failure and repair, and test-write poisoning. It
answered `repair`, `same_mtime_revert` and the no-op step in 0.1–0.2 s from
content-addressed results, where every Cargo-freshness variant rebuilt or retested
(3.3–4.4 s for `repair`).

Both binaries were stale on both undeclared-input steps, all rounds.
[`repro_anneal.py`](../../scripts/architecture-persistent/repro_anneal.py) isolates the
cause: warm the store, apply one edit, compare with a clean Cargo run.

| Label | `--exec-mode incremental` | `--exec-mode hermetic` |
| --- | --- | --- |
| `//:ws` | Stale (`generated::schema_is_current` or `data_is_current` failed; 4 executed, 11 cached) | Correct (15 executed) |
| `//:ws[test:unit:ws-gen]` | Correct | Correct |

The result was the same for both binaries and both cases. The frozen workspace-wide test
action in incremental mode therefore inherited Cargo's undeclared-input gap. The
selected-package path with `reuse_test_dependencies` does not: according to
[warm-next.md](warm-next.md), it reruns workspace build scripts and verifies their
`output` and `OUT_DIR` on every edit.

On cost in series 1, Anneal's warm total was about 2× native (80.4 s vs 40.6 s). Leaf
edits took 4.4 s against 0.64 s. Its final disk use was 362 MiB against 233 MiB,
including about 115 MiB under `.anneal/` in the workspace.

## Cost of the disposable layer

- **Clone and discard.** Each took 0.01–0.10 s (APFS `clonefile`). The guard's hashing
  took at most 0.07 s.
- **Fresh copies of executables pay macOS's first-exec cost.** In series 1 the test
  phase took about 1.1 s per step for 13 binaries against about 0.1 s natively. A
  controlled check reproduced it: the first run of 13 newly cloned executables took
  0.91–0.97 s, a second run 0.09 s, and the originals 0.10 s. `sandbox-exec` itself
  adds about 10 ms per launch.
- **Running in place avoids it.** Executing from the read-only state removed the cost:
  no-op went from 1.20 to 0.35 s, and leaf edits from 1.52 to 0.66 s. Series 2 warm
  total equals native (27.2 s vs 27.3 s). The design is faster on the poison steps
  because native has to rebuild after its own poisoning.
- **Guard cost is conservative invalidation.** With the guard, warm totals rose by
  65% in series 2 (27.2 to 44.9 s) and 49% in series 1 (45.1 to 67.3 s). The cost appears when
  required (same-mtime, undeclared edits and the revert). It also appears when only a
  heuristic fires: `poison_arm` changes a non-Rust flag file, which triggers a 20-unit
  rebuild (4.04 s vs 0.68 s).
- **Cold builds.** Cold wall time and CPU were within noise of native (series 2: 7.7–8.0
  s vs 7.9 s). The oracle is cheaper cold (6.2 s, 9.3 s CPU, 68 MiB) because it
  disables incremental compilation.
- **Disk.** Same as native: about 233 MiB at the end, about 156–163 MiB cold.
  Transient clones share blocks with the state and are deleted after every step.

## Recommendation (constrained)

1. **For write isolation, adopt the persistent design with in-place execution.** It
   fixed test-write poisoning at near-native cost: the warm total matched native, with
   +0.1 to +0.2 s per test step for 13 binaries. Keep executables in the state, run
   them under a write-deny sandbox, and clone only the writable directories reachable
   through the target path (`build/*/out`, `tmp/`). Do not clone executables on macOS.
2. **Do not rely on Cargo's freshness checks.** Alone, they gave wrong results on 3 of
   13 warm steps, two of them silent false passes or false failures. A content-digest
   layer is required. It must invalidate whole packages, not just build-script
   fingerprints.
3. **The undeclared-input rule is a heuristic, not a guarantee.** The guard was correct
   on 13/13 steps here only because the undeclared inputs were non-Rust files inside
   the workspace. It does not cover:
   - build scripts or procedural macros that read `.rs` files or files outside the
     workspace;
   - environment variables not named in `rerun-if-env-changed`;
   - system libraries and toolchain changes.

   It also over-invalidates on every non-Rust edit. A sound and cheaper version needs
   build-script read tracing, which was not available here: no `fs_usage` without
   root, and no tracing mechanism under `sandbox-exec`. Alternatively, rerun workspace
   build scripts and compare their `output`/`OUT_DIR`, as Anneal's selected-package
   path does.
4. **Keep content-addressed results in front of Cargo.** Anneal's 0.1–0.2 s cached
   answers on repair, reverts and no-op steps are something the persistent design
   cannot match on its own.
5. **Keep the workspace build-script regression checks.** The integrated
   wrapper now makes Cargo reconsider workspace build scripts when staged
   inputs change. The [follow-up](architecture.md#persistent-cargo-targets)
   matched clean Cargo on both undeclared-input cases in a separate ten-step
   replay. These results apply to the tested inputs and compiler.

This evidence supports at most a prototype for single-workspace, serial, macOS APFS
dev loops. It does not cover:

- concurrent agents sharing one state;
- registry dependencies and procedural macros;
- Linux, where write isolation would need a different mechanism;
- interrupted builds;
- large workspaces.

## Method and limitations

- **Platform and load.** Measured on December 17, 2026: macOS 27.2.1 arm64 (14 logical
  CPUs, APFS), Rust and Cargo 1.95.0 from `nix develop`, `CARGO_BUILD_JOBS=2` and
  `--machine-jobs 2`. The host was heavily shared: 1-minute load average 312–595 in
  series 1 and 28–474 in series 2. Absolute times are inflated and noisy, and the two
  series ran at different loads, so compare variants within a series only. Variant
  order rotated every step and round.
- **CPU accounting.** CPU is `RUSAGE_CHILDREN` plus the harness's own CPU. For Anneal it
  may be undercounted. [`cpu_calibrate.py`](../../scripts/architecture-persistent/cpu_calibrate.py)
  compares it with a `ps`-sampled lower bound. In one cold run rusage reported 6.9 s
  against a sampled lower bound of at least 11.3 s. A second run agreed (9.9 vs 10.2
  s; dependency edit 8.9 vs 9.3 s). Treat Anneal CPU figures as uncertain and use wall
  time, executed actions and rebuilt units instead.
- **Disk.** `ru_oublock` is always 0 for children on macOS, so write volume was not
  measured. Disk figures are allocated blocks with hard links counted once. APFS
  clone sharing is not deducted.
- **Workload scope.** The workload is small and generated: 12 path crates, no registry
  dependencies, no procedural macros, one build script. The probes are compile-time
  only, because Anneal's test sandbox does not stage undeclared runtime files. A first
  version that read `data/` at test runtime failed under Anneal regardless of
  freshness.
- **The prototypes.** The guard and the disposable layer are Python prototypes. The
  guard depends on Cargo's internal `.fingerprint/<pkg>-<hash>` layout. `sandbox-exec`
  is a deprecated macOS interface. Tests that write outside the target path or the
  workspace (`$HOME`, `/tmp`) are not isolated. Tests that need to write next to their
  executable fail.
- **Missing metadata.** Series 2 was appended with `--append`, so its runs have no
  separate `meta` record: binaries and toolchain are unchanged, and the Anneal
  variants were not run.
- **Rerun round.** The background time limit killed series 1, round 2 mid-round. Its
  partial records were dropped and the round was rerun in full with the same rotation
  index (`--first-round 2`).

## Reproduction

```sh
nix develop --command python3 -B scripts/architecture-persistent/run.py --rounds 3
nix develop --command python3 -B scripts/architecture-persistent/run.py --rounds 3 --first-round 3 --append \
  --series exec-in-place --variants oracle,native,persistent-inplace,persistent-guarded-inplace
nix develop --command python3 -B scripts/architecture-persistent/repro_anneal.py target/architecture/persistent/repro.jsonl
nix develop --command python3 -B scripts/architecture-persistent/cpu_calibrate.py "$PWD/target/architecture/before/anneal"
python3 scripts/architecture-persistent/summarize.py docs/benchmarks/architecture-persistent.jsonl \
  docs/benchmarks/architecture-persistent.json --repro target/architecture/persistent/repro.jsonl \
  --guard-v1 target/architecture/persistent/guard-v1-partial.jsonl
```

All scratch data lives under `target/architecture/persistent/`. Each round's
directories are deleted when the round ends. The peak was 1.43 GiB, against a 2 GiB
cap enforced by `run.py`.
