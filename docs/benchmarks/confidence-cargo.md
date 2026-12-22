# Selected-test dependency checkpoint without Cargo layout knowledge

**Result: the opt-in selected-test dependency checkpoint
(`reuse_test_dependencies = True`) no longer reads, deletes or hashes anything
inside Cargo's `target/`.** It used to delete each workspace build script's
run-unit fingerprint. Instead, it now gives each workspace build-script
source a fresh mtime before Cargo starts. This is the invalidation Cargo
documents. The checkpoint therefore works on the moved layout of Cargo 1.100,
where the previous design always fell back to `unsupported Cargo dependency
layout`. It matches a fresh oracle on every adversarial step with Cargo 1.95
and 1.100.

The price is wrapper cache hits. Every edit reruns each workspace build
script, as before, but now also rebuilds that package and its workspace
dependents. Those rebuilds come back from the compiler cache
(`workspace_test_hits`), not from rustc. On a 32-crate pilot this cost 30
hits per leaf edit and +0.8 s wall time. That figure compares a debug
candidate with a release baseline under host load 400–500, so it is an upper
bound. Release numbers are still needed before this becomes the default for
large script-rooted workspaces (commands below).

## Why the old trick needed the layout

A build script may read files that its `rerun-if-changed` list omits,
including `.rs` files that the checkpoint stamp lets through. So every
restore has to rerun every workspace build script.

The previous design deleted `.fingerprint/<pkg>-<16 hex>/` for the run unit
and hashed `build/<same>/{output,out}`:

- If the hash was unchanged after the compile, it restored the run state's
  mtimes.
- Otherwise it reran Cargo.

Deleting the fingerprint changes the stored fingerprint without making the
unit stale by mtime. Dependents therefore stayed Fresh, which is an early
cutoff. Every *supported* trigger instead marks the run unit stale, and
Cargo propagates staleness to every dependent unit:

- an mtime on `build.rs`;
- a `rerun-if-env-changed` variable;
- an `# env-dep` added to the script compile's dep-info.

That is the whole trade.

## Alternatives tested

The harness [`scripts/confidence-cargo/strategies.py`](../../scripts/confidence-cargo/strategies.py)
emulates the checkpoint with plain Cargo, without Anneal:

- CoW clone of a private `target/`;
- content-driven mtimes;
- save after a successful compile only;
- tests run after the save.

It runs this on an adversarial workspace:

- a build script with an omitted `.rs` read;
- a script with no directives that reads a file outside its package;
- a proc macro reading an undeclared `.rs`;
- a backdated same-length edit;
- a failed compile and its repair;
- target poisoning by a test;
- an added module and an E0761 conflict.

Every step is compared with a fresh `cargo test` oracle on a copy of the
tree. Rows are in [confidence-cargo.jsonl](history.zip) (`run` =
`strategies-cargo-1.95` / `strategies-cargo-1.100`).

| Strategy | Layout | 1.95: oracle mismatches / 15 | 1.95 warm rustc, s | 1.100 |
| --- | --- | ---: | --- | --- |
| `none` (control) | none | 9 | 42, 13.0 | 9 mismatches |
| `fingerprint` (previous default) | run-unit dir + `build/` | 0 | 77, 19.5 | falls back cold every step: 190 rustc |
| **`touch`** (chosen) | none | 0 | 175, 29.8 | 0 mismatches, warm: 175 rustc, 19.9 s |
| `envdep` (the wrapper adds `# env-dep` to script compiles) | none | 0 | 162, 29.3 | not run (needs a wrapper change) |
| `prepass` (scratch build of script packages, byte-diff, then cut off) | none | — | 231 | — |

The rustc counts are plain-Cargo invocations. In Anneal, most of the extra
`touch` units are wrapper cache hits, not compiles (see the pilot).

Rejected:

- **`prepass`.** It never sees an identical result, even for a no-op
  reorder: 12–15 changed files on every step. A forced rerun rewrites
  `dep-lib-*`, `run-build-script-*` and the package fingerprint JSON, which
  embeds the new mtime, and incremental object names. Without reading the
  layout there is nothing stable left to compare, so it costs a second
  build for no early cutoff.
- **Observed build-script reads (tracing).** On macOS this needs root
  (`fs_usage`/DTrace) or DYLD interposition. Interposition is defeated by
  SIP binaries, static or raw syscalls, and child processes, so it cannot
  be a soundness boundary.
- **Persistent private Cargo state** (one long-lived target per slot). It
  changes where state lives, not what invalidates a script. Omitted reads
  still need a forced rerun.
- **`envdep`.** It is equivalent in correctness to `touch` and drops
  manifest parsing. However, it needs the rustc-wrapper worker's code. The
  wrapper also never caches an incremental script compile carrying a context
  key, so every script would be recompiled by rustc on every edit. Recorded
  as optional in `target/confidence/cargo-request.md`.

`checksum-freshness` (unstable) could make Cargo ignore the touch. On
nightly 2026-02-10, a touched `build.rs` still reran the script through
`rerun-if-changed`. The restore nonetheless refuses any compile with a
`CARGO_UNSTABLE_*` variable, or a staged `.cargo/` file mentioning
`checksum-freshness`.

## The new design

These changes are in `crates/anneal-exec/src/test_dependencies.rs`.
Production code is 394 non-blank lines, down from 583.

1. **Scope.** Unchanged. Layout-moving commands never qualify, the command
   names exactly one `-p`, and only `.rs` edits keep the checkpoint.
2. **Restore.** The private `target/` is cloned verbatim. Nothing in it is
   opened, parsed, deleted or hashed. The layout check
   (`supports_layout`) and its fallback are gone.
3. **Build scripts.** These are read from staged non-vendor `Cargo.toml`
   files:
   - `build` absent or `true` gives `build.rs` when present;
   - a string gives that path;
   - an array gives each path;
   - `false` gives none.

   Absolute or `..` paths, other value types, or unreadable manifests reject
   the restore. Each script source gets an mtime newer than the restored
   checkpoint, never its recorded one, even if its bytes are unchanged.
   Cargo then reruns the script by its own documented rules, rebuilding
   everything that could have consumed its output.
4. **Other sources.** Content-driven mtimes are unchanged: recorded time for
   unchanged bytes, a fresh time for changed bytes, and fresh times for
   everything when a path was added.
5. **After the compile.** The only check left is for staged inputs rewritten
   during the compile (a script generating into `src/`). These get fresh
   mtimes and Cargo is rerun, after failed compiles too. Script outputs
   need no hashing, because Cargo already rebuilt their consumers.
6. **Save.** Unchanged: a generic tree sync.

## Verification

Focused offline debug runs on macOS (APFS cloning) with Cargo 1.95.0 unless
noted. The host load average was 300–500 throughout.

| Suite | Result |
| --- | --- |
| `anneal-exec` `test_dependencies`/`test_compile` unit tests (9) | pass |
| `confidence_cargo` (new: 18 oracle-compared steps through Anneal) | pass |
| `confidence_cargo` with `ANNEAL_CONFIDENCE_CARGO_BIN` = Cargo 1.100.0 | pass: all 18 steps match the oracle, every warm step `dependencies` (the previous design fell back on each). Run the built test binary outside the nix shell: inside it, the sandboxed rustup rustc picks up nix `cc` and fails to link. |
| `architecture_checkpoints` (2) | pass |
| `wave_rust_warm` | pass |
| `virtualization_cargo` (3) | pass |
| `shared_store` (10) | pass |
| `warm_next` | **fails on one hit-count assertion only** (`warm_next.rs:338`, leaf edit `workspace_test_hits` 4, expected 0). State, exit code and fallback match. Parent-owned. |
| `strategies.py` 1.95 / 1.100 | `ok: true` |

**`confidence_cargo` steps.** These cover a cold run, a leaf edit, an
omitted script read (stale expectation, fixed, reverted), an outside read
(stale, fixed), a macro read (stale, fixed), a backdated edit, a failed
compile and its repair, a poison armed and afterwards (the test writes to
`OUT` and `libreg_core-*`), an added module, conflicting module paths
(E0761), the conflict resolved, and an omitted read after additions.

- Every step matched the oracle's failing set.
- Every warm step had state `dependencies`, with no fallback.
- Warm steps averaged 3–4 wrapper hits. They had 0 after an addition, where
  every source is fresh anyway.
- On 1.100 the hit count is 0 throughout. An undeclared host toolchain has
  no compiler-cache key, so those dependents are recompiled by rustc.

## Pilot: wrapper-hit cost

`scripts/bench-large-edits.py --modes dependencies --scenarios leaf,fanout
--crates 32 --modules-per-crate 4 --rounds 1 --machine-jobs 2`. One script
crate sits at the root of the DAG. Rows are in
[confidence-cargo.jsonl](history.zip) (`run` = `pilot-large-32`).

| Scenario | Binary | Wall s | Child CPU s | Hits / misses | Compile ms |
| --- | --- | ---: | ---: | --- | ---: |
| leaf | baseline (release, previous design) | 6.02 | 2.06 | 0 / 0 | 3693 |
| leaf | candidate (debug, `touch`) | 6.86 | 2.67 | 30 / 0 | 4133 |
| fanout | baseline | 8.06 | 3.64 | 0 / 12 | 6186 |
| fanout | candidate | 8.60 | 4.24 | 18 / 12 | 6207 |

With one round, a debug candidate and load 400–500, this only bounds the
cost. The cost scales with the number of workspace crates downstream of a
build script: about 90 hits per edit on the default 96-crate fixture, where
`ws-build-info` roots the DAG.

## Behaviour changes for parent-owned tests and docs

- **`warm_next.rs:338` and `:350`.** These assert `workspace_test_hits == 0`
  on leaf edits under a scripted root. That now holds only for the previous
  design. The sound equivalent is "no misses, and state `dependencies`".
- **`docs/benchmarks/virtualization-cargo.md`.** The sections "What remains
  private", "Build scripts" and "Approaches compared" (the `touch`
  rejection) describe the previous design.
- **`scripts/virtualization-cargo/probe.py`.** Its `run_fingerprint`
  property no longer guards anything.

## Release commands for the parent

```sh
nix develop "$PWD/target/virtualization/dev-profile" --command \
  cargo build --locked --offline -j2 --release -p anneal-cli -p anneal-rustc-wrapper
mkdir -p target/confidence/release && cp target/release/anneal target/release/anneal-rustc-wrapper target/confidence/release/
for v in release:target/confidence/release/anneal baseline:target/virtualization/guarded/anneal; do
  nix develop "$PWD/target/virtualization/dev-profile" --command python3 scripts/bench-large-edits.py "${v#*:}" \
    --modes dependencies --scenarios leaf,fanout --rounds 3 --machine-jobs 8 \
    --skip-fail-recovery --label "${v%%:*}" --scratch-dir "target/large-edits-${v%%:*}" \
    --output "target/confidence/large-${v%%:*}.jsonl"
done
```

Compare `wall_s`, `cpu_children_s` and `rustc_hits` per scenario. If the
96-crate leaf edit regresses materially, rollback copies of the previous
`test_dependencies.rs` and `test_compile.rs` are in
`target/confidence/rollback/`. A hybrid that keeps the fingerprint path where
the 1.95 layout is recognized and uses `touch` elsewhere is a small merge of
the two. That keeps the layout coupling as an optimization rather than a
requirement.
