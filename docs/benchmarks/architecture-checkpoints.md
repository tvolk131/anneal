# Audited Cargo checkpoints: adversarial results

These findings describe the earlier implementation. The [selected-test follow-up](virtualization-cargo.md) covers the replacement and the remaining Cargo layout assumption.

These results cover the opt-in `reuse_test_dependencies` mode, which keeps
unchanged workspace library units in a restored Cargo `target/`. The check
compares the frozen pre-change debug build (`target/architecture/anneal`)
with the current debug build. Each ran the scenarios in
[`architecture_checkpoints.rs`](../../crates/anneal-cli/tests/architecture_checkpoints.rs)
three times, serially.

- **Machine:** Apple M4 Pro, macOS 27.2, APFS with cloning.
- **Toolchain:** cargo and rustc 1.95.0.
- **Command:** [`scripts/architecture-checkpoints/measure.py`](../../scripts/architecture-checkpoints/measure.py).
- **Data:** [architecture-checkpoints.jsonl](architecture-checkpoints.jsonl), one row per step.

## Verdict

The baseline served a stale retained library in every run. Here is how:

1. A workspace build script (`ws-codegen`) rewrites a declared source of a
   sibling crate (`ws-core/src/generated.rs`) while Cargo runs.
2. Cargo had already judged the retained `ws-core` Fresh before the script
   ran, so it never rebuilt it.
3. The baseline then saved a checkpoint whose declared-input stat facts
   described the rewritten file.

The test therefore failed with a stale `codegen-value` in state
`dependencies`, on 3 of 3 repetitions. The audit's statement that layout drift
makes this mode "slower, not wrong" does not hold for this case.

The current build passes every step on 3 of 3 repetitions. The backdated-edit,
A→B→A revert, touch and `OUT_DIR` scenarios pass on both builds.

## Medians

| Scenario | Step | Build | State | Exit | Workspace hits | Compile ms | Checkpoint ms | Total ms |
| --- | --- | --- | --- | ---: | ---: | ---: | ---: | ---: |
| codegen | leaf | before | dependencies | 0 | 0 | 694 | 77 | 904 |
| codegen | leaf | after | dependencies | 0 | 0 | 645 | 66 | 858 |
| codegen | codegen edit | before | dependencies | **1 (stale)** | 0 | 592 | 65 | 818 |
| codegen | codegen edit | after | dependencies | 0 | 2 | 1355 | 107 | 1610 |
| codegen | after codegen edit | after | incremental | 0 | 6 | 694 | 38 | 949 |
| codegen | codegen revert | after | incremental | 0 | 6 | 749 | 60 | 917 |
| codegen | codegen settled | after | dependencies | 0 | 0 | 553 | 90 | 810 |
| dependents | leaf | before | dependencies | 0 | 0 | 524 | 70 | 756 |
| dependents | leaf | after | dependencies | 0 | 0 | 492 | 68 | 700 |
| dependents | backdated edit | before | dependencies | 0 | 0 | 862 | 141 | 1181 |
| dependents | backdated edit | after | dependencies | 0 | 0 | 496 | 67 | 730 |
| dependents | revert | before | dependencies | 0 | 2 | 821 | 94 | 1079 |
| dependents | revert | after | dependencies | 0 | 2 | 522 | 72 | 748 |
| dependents | touch | before | dependencies | 0 | 0 | 689 | 84 | 981 |
| dependents | touch | after | dependencies | 0 | 0 | 565 | 72 | 788 |
| dependents | build script edit | before | dependencies | 0 | 1 | 1155 | 855 | 2281 |
| dependents | build script edit | after | dependencies | 0 | 1 | 1417 | 103 | 1675 |

The rows that take the safe path cost what they should, and every other warm
step stays in state `dependencies`:

- **`codegen edit`** reruns Cargo once, because a staged input changed.
- **The next two steps** use `incremental` state, because a checkpoint whose
  inputs changed is published without source facts.

The fixture has 22 declared inputs. A pure-Python `lstat` pass over this
repository's 384 tracked files took 0.73 ms, about 2 µs per file. The new
snapshot adds one parallel stat pass before Cargo and one after, so its cost
is small next to `compile_ms`. These are small, noisy runs on a shared
machine, so differences under about 30% in other rows are not significant.

## What changed

- **Inputs are snapshotted before Cargo** (`test_compile.rs` › `run`). The
  staged declared inputs are stat'd (mtime, ctime, size) before Cargo runs and
  again afterwards.
  - If anything moved, every retained library is stripped and Cargo reruns.
  - The checkpoint is then published without source facts, so the next run
    cannot trust them.

  This replaces post-compile recording, which let one rewriting compile poison
  later restores.
- **Retention is limited to understood unit shapes** (`test_dependencies.rs`).
  Only libraries with exactly Cargo's four fingerprint files are retained.
  - A package whose build script state cannot be hashed is demoted alone, for
    example when `OUT_DIR` holds a symlink. It no longer disables the whole
    restore.
  - Any command that moves the layout falls back to registry-only reuse. That
    covers `--manifest-path`, `--target`, `--target-dir`, `--artifact-dir`,
    `--profile`, `--release`/`-r`, `--config` and `-Z…`.
- **Legacy checkpoints are deleted.** A checkpoint without a retention
  inventory is never trusted, so the legacy-checkpoint branch was removed.
- **`invoked.timestamp` mtimes are no longer used.** Freshness is left to
  Cargo plus the declared-input diff.

## Limits

- **A symlinked `OUT_DIR` never saves a checkpoint**, on either build.
- **Nondeterministic build scripts** cost one extra Cargo run whenever their
  `OUT_DIR` hash changes.
- **Staged sources are read-only, but their directories are writable**, so a
  build script can still replace a file by rename. The snapshot catches this
  within the run. Whether staging should also make the directories read-only
  is a separate question.
- **On Linux**, read-only bind mounts make the codegen script fail visibly
  instead; the test expects that.
- **Not covered:** these runs did not measure in-place slot sync against a
  full copy, or the large-edit wall times in [large-edits.md](large-edits.md).
