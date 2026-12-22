# Compiler reuse: Anneal rustc wrapper, native Cargo reuse and sccache

This study compares four ways to reuse Rust compiler work across isolated
worktrees, using the same fixture, toolchain and job limit:

- plain Cargo
- sccache 0.15.0
- Anneal's `RUSTC_WRAPPER` cache in the default sandboxed `anneal test`
- the wrapper plus Anneal's opt-in native Cargo checkpoint
  (`reuse_test_dependencies`)

Every step builds and runs an oracle test, so a stale output fails the run.

- **Machine:** Apple M4 Pro, 14 CPUs, macOS (darwin arm64), APFS.
- **Toolchain:** rustc and cargo 1.95.0 from the project Nix dev profile.
- **sccache:** 0.15.0 from nixpkgs `4100e830e085863741bc69b156ec4ccd53ab5be0`
  (`/nix/store/gr71pf1ih6xh71j4gqfnjsr617lxn9hs-sccache-0.15.0`).
- **Anneal:** the frozen release build `target/architecture/before`.
  - `anneal` sha256 `4082ea18…70f0`
  - wrapper sha256 `ca6aa4b3…88b5`
- **Commands:**
  - [`scripts/architecture-compiler/compare.py`](../../scripts/architecture-compiler/compare.py) (main matrix, plus a `summarize` mode)
  - [`scripts/architecture-compiler/macro_probe.py`](../../scripts/architecture-compiler/macro_probe.py) (undeclared macro input)
- **Data:** [architecture-compiler.jsonl](history.zip). Rows without
  `kind` form the main matrix. The other rows are tagged by `kind`:
  - `exported-target-dir`
  - `macro-probe`
  - `checkpoint-probe`

> A [separate CPU check](architecture.md#paired-releases) showed that Darwin
> can undercount descendant CPU for the frozen binary. Treat this study's CPU
> values as estimates and compare the independent work counters as well.

## Verdict

1. **Anneal's wrapper is the best cross-worktree reuse measured.** A new
   worktree costs about 8 s CPU with the wrapper, 15–16 s with sccache and
   23 s with plain Cargo. The wrapper hit 36 of 41 lookups; sccache hit 26 of
   the 35 compilations it attempted and declined 14 other requests.
2. **The wrapper is load-bearing.** With `ANNEAL_RUSTC_CACHE=0`, every step
   rebuilds all dependencies (22–26 s CPU each, 189 s per trial against about
   100 s). It cannot be deleted in favour of sccache.
3. **Within one worktree, the default sandboxed `anneal test` is the slowest
   edit loop measured.** A one-line edit costs 7.8 s CPU, against 0.54 s for
   Cargo or sccache, because each fresh sandbox restores 36 dependency units
   from the CAS. The native checkpoint is meant to close this gap, but it stayed
   `cold` in every matrix step (see finding 4). Even so, the edit cost only fell
   to 5.7 s.
4. **The native checkpoint discards itself on any non-`.rs` workspace edit.**
   This was confirmed with a separate probe in one worktree:

   | Edit | Checkpoint state | Cargo compile time |
   | --- | --- | ---: |
   | `.rs` comment | `dependencies` | 1.0 s |
   | New `NOTES.md` (no crate reads it) | `cold` | 4.7 s |
   | `.rs` comment again | `dependencies` | 1.3 s |

   The matrix changes `revision.txt`, `oracle.txt` and `entry.toml` on every
   step, so it never sees a warm checkpoint. This is conservative, not unsound.
5. **On macOS, Anneal stores 4 workspace-crate outputs per run that can never
   hit.** Their keys include the random `.anneal-materialize.*` sandbox path.
   The clone and negative steps have byte-identical compiler inputs and still
   miss them.
6. **sccache is safe here mostly because it declines work.**
   - In the macro probe, Cargo and sccache both served a stale result when an
     undeclared proc-macro input changed in place. Anneal was correct at every
     step.
   - sccache was never wrong in a fresh tree, but only because it marked every
     probe compilation not cacheable (proc-macro crate type, incremental,
     missing input). The probe therefore says nothing about sccache's soundness
     on a cacheable unit.
7. **`SCCACHE_BASEDIRS` changed nothing for Rust.** It gave the same 26/9
   split as plain sccache.
8. **Exporting `CARGO_TARGET_DIR` per worktree drops sccache's cross-worktree
   hits to zero,** because sccache hashes `CARGO_*` variables. The default run
   leaves it unset.

## Controls

- **Fixture.**
  [`cargo-external`](../../crates/anneal-analysis/tests/fixtures/cargo-external):
  the `report` crate, with a build script and 34 locked registry crates,
  which compile to 35 Cargo units.
- **Oracle.** The `oracle` test reads `oracle.txt` at run time and compares it
  with compiled behaviour:
  - build-script output from `revision.txt`
  - `include_str!("entry.toml")`
  - a per-step source token
  - `cfg!(debug_assertions)`
  - whether `serde_json` prints `0.10` (with `arbitrary_precision`) or `0.1`

  On the negative step, the test must fail and show both the computed value and
  the wrong expectation. Every recorded row passed these checks; a mismatch
  aborts the run.
- **Steps.** Each trial uses fresh orphan worktrees inside scratch. Each worktree
  changes its own source, config or dependency:

  | Step | Worktree | Change |
  | --- | --- | --- |
  | `cold` | alpha | First build |
  | `peer` | bravo | New worktree with a new revision and token |
  | `edit` | bravo | Same worktree, new revision and token |
  | `config` | charlie | `debug-assertions = false` |
  | `config-peer` | delta | Same profile as `config`, new worktree |
  | `dep` | echo | `serde_json` `arbitrary_precision` |
  | `clone` | foxtrot | Byte-identical to echo, at a new path |
  | `negative` | foxtrot | Wrong oracle |

- **Isolation.**
  - Each arm gets its own Cargo home, seeded offline from the lockfile.
  - Each arm also gets its own `TMPDIR`, XDG directories and Anneal store.
  - Every arm uses 2 jobs (`-j 2`, or `--jobs 2 --machine-jobs 2`).
  - The arm order rotates between trials.
  - Worktrees are removed after their last step, and the run directory is
    deleted at the end.
- **sccache privacy.** Each arm starts its own server on a free port, with:
  - `SCCACHE_DIR`, an empty `SCCACHE_CONF`, `SCCACHE_CACHED_CONF` and the error
    log all under scratch
  - a short private `TMPDIR` for the socket
  - a 1 GiB cache limit

  The harness records the listener PID and stops only that server. No sccache
  processes or temp directories remained afterwards.
- **CPU accounting.** CPU is user plus system time of the measured command's
  children. For sccache, it also includes the daemon's own and child CPU,
  through `proc_pid_rusage` on macOS (`/proc` on Linux). Without the daemon,
  sccache would appear to cost about 6 s per build; see the
  `exported-target-dir` rows.
- **Load.** The host's 1-minute load average was 274–503 during the matrix. CPU
  time and work counters are the primary metrics. Wall time is reported but
  noisy.
- **Disk.** Peak scratch use was 720 MB, under the 2 GiB guard, which aborts the
  run if exceeded.

## Results

These are medians of 3 trials (1 trial for `anneal-off` and
`sccache-basedirs`). Work counters were identical in every trial.

**CPU seconds per step:**

| Arm | cold | peer | edit | config | config-peer | dep | clone | negative | trial total |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| cargo | 24.3 | 23.4 | 0.54 | 25.4 | 22.6 | 23.5 | 23.7 | 0.06 | 138–148 |
| sccache | 27.4 | 15.7 | 0.58 | 27.7 | 15.8 | 15.0 | 16.5 | 0.06 | 116–125 |
| sccache-basedirs | 27.8 | 15.6 | 0.55 | 25.8 | 14.8 | 15.4 | 15.3 | 0.06 | 115 |
| anneal | 28.0 | 8.3 | 7.8 | 23.3 | 8.1 | 8.5 | 7.8 | 7.9 | 97–101 |
| anneal-reuse | 26.3 | 8.3 | 5.7 | 24.1 | 8.4 | 8.9 | 8.9 | 5.7 | 94–101 |
| anneal-off | 26.1 | 23.3 | 24.0 | 24.1 | 22.3 | 23.2 | 23.6 | 22.4 | 189 |

**Work counters:**

- **Cargo:** rebuilds all 35 units in every new worktree and after every
  profile change. It rebuilds 1 unit on an in-place edit and runs the test
  directly on the negative step.
- **sccache:**
  - It sends 51 requests per full build: 26 hits and 9 misses on every warm
    new-worktree step, and 0 hits on `cold` and `config`.
  - It declines 14 requests per build:
    - crate types `bin`/`proc-macro` (10)
    - the incremental workspace crate (1)
    - `rustc -vV` probes, reported as "missing input" (2)
    - stdin probe (1)
  - The same-worktree edit is not cacheable (incremental).
  - The 9 warm misses were not attributed to specific units. One possible
    cause, untested: units downstream of the uncached proc-macro and
    build-script outputs.
- **anneal:**
  - Lookups per run: 0/41 on `cold` and `config`; 36 hits and 5 misses with
    4 stores on `peer`, `edit`, `clone` and `negative`; 35/6/5 on `dep`.
  - One test action runs per step.
  - The test action result was not reused on `clone`, even though its content
    is identical to `dep` at a new path. The mechanism was not traced. In the
    macro probe, a fresh tree at the *same* path did get an action-cache hit
    (0.018 s).
- **anneal-reuse:** 0/46 on cold steps; 36/10 on `peer`; 39/7 on `edit`;
  35/11 on `dep`. The checkpoint state was `cold` on every step, and
  `vendor_test_hits` and `workspace_test_hits` were 0.

**Peak disk:**

| Arm | Worktree `target/` | Cache or store | Scratch |
| --- | ---: | ---: | ---: |
| cargo | 195 MB | none | 417 MB |
| sccache | 191 MB | 107 MB | 475 MB |
| anneal | sandboxed, none in worktree | 247 MB | 280 MB |
| anneal-reuse | 216 MB | 288 MB | 720 MB |
| anneal-off | none | 29 MB | 62 MB |

Anneal's store holds more than sccache's cache because it also stores
proc-macro, build-script and binary outputs, which sccache declines. It also
includes the 4 dead macOS workspace entries per run.

**Macro probe** (`kind: "macro-probe"`): a workspace proc macro reads
`macro-input.txt` without declaring it.

| Arm | Edit in place | Fresh tree, same path | Fresh tree, new path |
| --- | --- | --- | --- |
| cargo | **stale** | correct | correct |
| sccache | **stale** | correct (all 5 not cacheable) | correct (all 5 not cacheable) |
| sccache, `CARGO_INCREMENTAL=0` | **stale** | correct (all 5 not cacheable) | correct (all 5 not cacheable) |
| anneal | correct (rebuilt) | correct (action-cache hit) | correct (rebuilt) |
| anneal-reuse | correct | correct | correct (no checkpoint warm-up) |

## Trust and eligibility limits

- **Darwin only.** On Linux, Anneal maps the sandbox to `/work` and normalises
  workspace-unit paths, so finding 5 is expected to differ there. This was not
  measured.
- **Single fixture.** One fixture with 35 units, run 3 times. There were no
  proc-macro-heavy or large workspaces, and no remote cache.
- **Cold checkpoint.** The `anneal-reuse` rows measure the wrapper plus
  checkpoint bookkeeping, not a warm checkpoint. The warm path appears only in
  the `checkpoint-probe` rows.
- **Binary version.** The frozen binaries predate the "Cargo test fallback"
  reporting in the current tree. The cause in finding 4 comes from the probe and
  from `stamp()` in the baseline `test_compile.rs`, which hashes every non-`.rs`
  workspace input. It was not read from a reported fallback reason.
- **sccache coverage.** Only the local disk backend was used. Distributed
  compilation, `SCCACHE_DIRECT` and other backends were not tested.
- **Uneven comparison.** The Cargo and sccache arms run `cargo test` in place.
  The Anneal arms also materialise a sandbox, analyse the build graph and verify
  the test action, so the gap between them is not purely compiler reuse.

## Opportunities

None of these was implemented; production code was not changed.

1. **Stop storing macOS workspace units whose key contains the random sandbox
   path,** or give the macOS sandbox a stable normalised prefix as on Linux.
   Skipping the store deletes 4 dead CAS writes per run and their disk, with no
   change to guarantees, because those entries can never be read. Normalising
   would also remove the Linux-only branch in `workspace_unit`. It must keep
   the macro context and per-checkout identity that make the macro probe
   correct.
2. **Narrow the checkpoint stamp using Cargo's own dep-info, rather than every
   non-`.rs` workspace input.** dep-info covers the `include_*` targets and
   build-script `rerun-if-changed` paths. An unrelated `NOTES.md` currently
   costs a full restore. Do this only with an oracle like this one, because
   `include_str!` and build-script inputs are exactly what the stamp protects
   today.
3. **Find out why a byte-identical tree at a new path re-executes the test
   action.** If an absolute checkout path enters the action identity, removing
   it would let peer worktrees share test results as well as compiler outputs.
4. **Do not adopt sccache as a backend, and do not add `SCCACHE_BASEDIRS`
   handling.** For this workload, sccache reuses less across worktrees than the
   wrapper (26 against 36 units). It declines proc-macro, `bin` and incremental
   units, and it adds a daemon that must be isolated per user.
