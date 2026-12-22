# Selected-test dependency checkpoint without fingerprint surgery

The [subsequent checkpoint change](confidence-cargo.md) also removed
the remaining use of Cargo's private layout. The measurements and
implementation below describe the earlier design.

**Result: the opt-in selected-test dependency checkpoint
(`reuse_test_dependencies = True`) no longer classifies, filters or rewrites
Cargo fingerprints. It keeps a whole private Cargo `target/`, cloned into
each fresh sandbox, and makes Cargo's own freshness rules follow staged
content.**

- **What remains private.** Only one use of Cargo's private layout is left.
  Workspace build-script *run* units have their fingerprint directory deleted
  so that their scripts always rerun. This step fails closed, and
  `scripts/virtualization-cargo/probe.py` checks it against the pinned Cargo.
- **Size.** Production code in `test_dependencies.rs` falls from 1,152 to 583
  non-blank lines (the audit's measure).
- **Results unchanged.** On every adversarial step the states, exit codes and
  fallbacks match the previous implementation, with the same or fewer
  wrapper hits.
- **New behaviour.** A compile that fails *because* Cargo judged a retained
  unit Fresh before a build script rewrote its source is now rerun, not
  reported.
- **Still experimental.** The [release runs](virtualization.md) measure
  standard mode and the dependency checkpoint separately.

## Toolchain results

The [expanded matrix](history.zip "ZIP member virtualization-compat.jsonl") checks five selected
edits against fresh Cargo for each toolchain. Starting with 1.100.1 in
this matrix, build fingerprints live under per-unit directories. Anneal
checks for the layout it can audit before attempting a dependency restore.
It skips saving the full target where that layout is absent, except for
case selection, which can reuse an exact linked binary. The [macOS
follow-up](history.zip) confirms dependency reuse with
1.95.0, and the explicit `unsupported Cargo dependency layout` fallback
with 1.100.1 and the December 17 nightly. All 15 assertions matched clean
Cargo. The Linux container had no filesystem cloning and used the rustc
incremental checkpoint.

## What was replaced

The previous implementation (`docs/benchmarks/architecture-audit.md`, R1)
retained units selectively. It did this by:

- parsing `Cargo.lock` into a source graph and accepting only crates.io
  registry units;
- classifying each `.fingerprint/<unit>` directory by its exact four files
  (`classify_fp_dir`);
- validating dep-info prerequisites against declared inputs and the
  `NO_MACROS` tail;
- stripping everything else (`filter_target_registry_only` /
  `filter_target_audited`), selecting incremental sessions per crate
  (`fresh_incremental_crates`), and saving by unit ID (`sync_target_in_place`).

The audit counted 43 of the code base's 57 couplings to Cargo's `target/`
layout in that file.

## The new design

`crates/anneal-exec/src/test_dependencies.rs` (restore, verify, save). It is
called from `test_compile.rs` with the same signature, so the executor, warm
store, wrapper and CLI are unchanged.

1. **Checkpoint scope.** The existing stamp is unchanged. It binds every
   non-`.rs` input, `build.rs`, `vendor/`, the audited macro inputs, the cwd
   and the command. Only `.rs` edits keep the dependency checkpoint. Layout-
   moving commands still never qualify. These are `--manifest-path`,
   `--target`, `--target-dir`, `--artifact-dir`, `--profile`, `--release`/`-r`,
   `--config` and `-Z…`, and the command must name exactly one `-p`.
2. **Restore.** The slot's whole `target/` is cloned (CoW) into the sandbox.
   No unit is inspected or stripped.
3. **Content-driven mtimes.** Staged sources are compared with the checkpoint's
   `WarmManifest` by digest:
   - unchanged bytes get the mtime recorded with the checkpoint back;
   - changed bytes get a filesystem-clock time newer than the checkpoint
     manifest's own mtime, so newer than everything Cargo recorded;
   - any added non-vendor source path (a new module such as `inner/mod.rs`
     next to `inner.rs`) makes every non-vendor source newer. Cargo cannot
     see an addition that no dep-info lists.

   Cargo's documented rules then decide what rebuilds, including dependents:
   dep-info mtimes, dependency outputs and `# env-dep`. Backdated same-length
   edits and A→B→A reverts are therefore content-correct.
4. **Proc macros.** These are unchanged and need no layout knowledge. The
   wrapper records an `env-dep` on `ANNEAL_MACRO_CONTEXT`,
   `ANNEAL_VENDOR_MACRO_CONTEXT` or `ANNEAL_COMPILER_CONTEXT` in every
   successful compile's dep-info. Cargo itself rebuilds macro consumers when
   the context changes. The executor still requires the wrapper for this mode.
5. **Build scripts (the remaining private touchpoint).**
   - Workspace packages with a build script are taken from the staged
     `Cargo.toml` files (`[package] build`, or `build.rs`).
   - For each such package, the run unit's `.fingerprint/<pkg>-<16 hex>/`
     (the one holding `run-build-script-*`) is deleted, while
     `build/<same>/{output,out}` is kept and hashed. Cargo then reruns the
     script but keeps the compiled script and the library Fresh.
   - **After the compile:**
     - If a script's `output`/`out` hash changed, Cargo is rerun once, so
       anything that consumed the old output is rebuilt.
     - If it did not change, the recorded file mtimes are restored, so later
       runs keep dependents Fresh.
     - Any staged input rewritten during the compile (a script generating
       into `src/`) gets a fresh mtime and Cargo is rerun. These checks run
       after *failed* compiles too.
   - **Failing closed.**
     - An unparseable `.fingerprint` entry, or a missing selected-package
       unit, rejects the whole restore, which removes `target/` and compiles
       cold.
     - A script package without a run unit is demoted (all its units
       removed).
     - Script state that cannot be hashed (a symlink or special file in
       `out/`) loses its `build/` directory too.
     - A verification error removes `target/` and reruns Cargo (fallback
       `dependency verification failed`).
6. **Save.** A generic tree sync makes `slot/target` an exact private copy of
   `cwd/target` without any Cargo knowledge.
   - It skips `debug/incremental`, which is saved separately as before.
   - A file is reused only if both sides are regular files with the same
     size and mtime, and its ctime is older than the restore epoch.
   - Everything else is re-cloned.
   - Symlinks and special files reject the save.
   - The test never shares this target: the existing linked and `--case`
     paths and test poisoning are unchanged.

## Approaches compared

| Approach | Private layout | Verdict |
| --- | --- | --- |
| **`cargo clean -p <pkg>`** for each package with a build script | None | Rejected for now. It removes the library and the compiled script too, so every script package recompiles on every edit (the leaf-edit `workspace_test_hits = 0` expectation fails). It also needs a second Cargo invocation from the executor, which requires an executor interface change. |
| **Bump every staged mtime** (whole-workspace invalidation) | None | Rejected. It is sound, but equivalent to an incremental build of the whole workspace. |
| **Content-driven mtimes + forced script runs** | Run units only | **Chosen.** |
| **Whole-state rotation** (a new slot per run, no in-place sync) | None | Not needed. The generic sync is already layout-free, and in-place reuse avoids re-cloning unchanged hundreds of MiB. |
| **Previous fingerprint surgery** | 43 couplings | Removed. |

Forcing a script rerun through supported means also changes its fingerprint
for dependents. That applies to touching `build.rs` and to an env var read
through `rerun-if-env-changed`. The library and everything above it then
rebuild, which defeats the checkpoint. Deleting the run fingerprint is the
narrowest trigger found, so it stays, guarded by `probe.py`.

## Verification

All results are focused offline debug runs on macOS (APFS, cloning
available), Cargo 1.95.0.

| Suite | Result |
| --- | --- |
| `anneal-exec` unit tests `test_*` (18, 8 new in `test_dependencies.rs`) | pass |
| `architecture_checkpoints` (backdated edits, A→B→A revert, mtime-only touch, downstream script output, script generating into a retained sibling) | pass, unchanged |
| `wave_rust_warm` (deletions, E0761, `OUT_DIR`, workspace macros, sandbox isolation, symlink poison) | pass, unchanged |
| `warm_next` (audited fingerprint reuse and all invalidations) | pass, unchanged |
| `shared_store` (10, including both `selected_test_*`) | pass, with two hit counts updated (below) |
| `virtualization_cargo` (new, 3 scenarios) | pass |
| `scripts/virtualization-cargo/probe.py` (6 Cargo properties, 3 runs) | `ok: true` |

**`virtualization_cargo.rs` scenarios:**

- **Registry reuse.** Registry reuse holds across `--case` filter changes and a
  test that overwrites `libshared_core-*` inside the private target. The
  workspace script reruns with zero rustc invocations.
- **Module and script edits.** Module edits, a reverted module, an
  `include_str!` script input, an E0761 conflicting module addition and the
  later deletion of the original path all compile what cold Cargo would.
- **Stale symbol rerun.** A build script regenerates a retained sibling's
  source with a new symbol. Cargo judged the sibling Fresh, so the first
  compile fails with E0425, and the rerun passes. A mutation run with the
  rerun disabled fails at exactly this step with E0425.
- **Undeclared macro read.** A workspace proc macro reads an undeclared `.rs`
  file. The stale expectation fails and the new one passes. An edit to an
  unused `.rs` file keeps the checkpoint.

**State A/B on `architecture_checkpoints`.**
`scripts/architecture-checkpoints/measure.py`, 2 repetitions, compares
`before` (frozen release build of the previous design) with the new debug
build.

- **Matches.** On all 14 steps, states, exit codes and fallback strings are
  identical.
- **Wrapper hits.** `workspace_test_hits` drops on two steps (`codegen edit`
  2 → 0, `build script edit` 1 → 0) and is equal elsewhere. Cargo now keeps
  the compiled scripts Fresh instead of the old design deleting them and
  getting them back from the compiler cache.
- **Timings.** Wall times are not comparable (debug against release) and are
  left to the release measurement.

The two `shared_store.rs` assertions now reflect the changed hit counts.

| Test | Previous design | Restored target |
| --- | ---: | ---: |
| `selected_test_reuses_only_audited_registry_dependencies`, value edit | 1 | 0 |
| `selected_test_workspace_cache_checks_modules_and_build_script_includes`, leaf edit | 2 | 1 |

In the second test, the script has no `rerun-if-changed`. Its rerun changes
the package fingerprint, so Cargo rebuilds the library, just as cold Cargo
would after any package edit.

## Limits and remaining issues

- **Performance varies by edit.** The [96-crate release comparison](virtualization.md)
  covers a leaf edit and a change affecting 42 crates. Two rounds on a
  heavily loaded host are insufficient to change the default.
- **Timestamp changes after a compile.** Anneal opens each path from the
  sandbox working directory using pinned descriptors, rejects symlinks and
  requires a single-link regular file. If a script replaces a directory with
  a link or hardlinks a file to another location, checkpoint verification
  fails and the executor rebuilds from an empty target.
- **One private touchpoint remains.** It relies on:
  - `target/debug/.fingerprint/<pkg>-<16 hex>/run-build-script-*`;
  - `target/debug/build/<same>/{output,out}`;
  - Cargo keeping dependents Fresh when only the run fingerprint is missing.

  Layout drift fails closed (cold or demoted) and is caught by `probe.py`.
- **Additions are coarse.** Any new non-vendor source path makes every
  workspace source newer, which means a full workspace rebuild. Restricting
  this to the package containing the addition would be sound, but it is not
  implemented.
- **Some configurations lose reuse.** Layout-moving commands used to fall back
  to registry-only reuse. They now run with the plain incremental checkpoint
  (fallback `unsupported dependency configuration`). This is a performance
  change only.
- **Clock and staging.** A restore errors and compiles cold when the
  filesystem clock is not ahead of the checkpoint manifest's mtime (for
  example after the clock goes backwards). Setting mtimes after staging can
  invalidate `test_sources`' private source-dir inventory, which includes
  ctime. That interplay already existed, and its cost is performance only.
- **Wrapper required.** Macro correctness for retained units depends on the
  wrapper's dep-info `env-dep`, which the executor already enforces for this
  mode. Units are no longer individually checked for the marker.
- **Linux coverage.** The [compatibility runs](../cargo-compatibility.md)
  exercised the incremental fallback on Linux without reflink support.
  The dependency restore itself was measured on APFS.
