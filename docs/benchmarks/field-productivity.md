# Multi-Agent Productivity Under Realistic Parallel Development

Across a 7-phase simultaneous polyglot development workflow (`examples/polyglot`: Nickel config, Rust workspace with unit/doc/integration tests, Rust→TypeScript codegen with early-cutoff, multi-package `pnpm` workspace, and tar release bundle with runtime smoke checks), **Anneal with a shared store** cut end-to-end batch wall time by **53%** at 4 workspaces (**16.38 s vs 35.17 s native / 25.51 s private**) and **46%** at 6 workspaces (**23.54 s vs 43.20 s native / 24.54 s private**), while reducing aggregate child CPU by **30–31% vs native** (**26% vs private**) and peak logical scratch footprint by **79–80% vs native** (**46–47% vs private**).

Adding a machine-wide admission cap (`--machine-jobs 4`) cut peak sampled RSS by **82–88% vs private** (**938–960 MiB** vs **5,082–8,123 MiB private** and **3,928–5,324 MiB unbudgeted shared**, and below native's **1,178–1,732 MiB**), at the cost of longer wall time on a small fixture. The harness recorded zero cross-workspace contaminations and zero resource leaks. See the baseline cache expectations below.

The scheduler and budget changes are described below. See [the integrated release comparison](field-integrated.md) for matched builds and the time cost of limiting concurrency.

---

## Workload & End-to-End Correctness Oracles

The offline replay harness ([`scripts/field-productivity/run.py`](../../scripts/field-productivity/run.py)) copies [`examples/polyglot`](../../examples/polyglot) into $N$ independent workspaces and launches all $N$ agents simultaneously at a barrier across 7 phases:

1. **`cold_onboard`**: All $N$ agents start from clean baseline `v1` with empty stores/targets.
2. **`noop_reverify`**: All $N$ agents re-run full verification with unchanged files (pre-PR check).
3. **`mixed_edits`**: Simultaneous heterogeneous edits cycling across four monorepo layers:
   - `rust_server_early_cutoff`: edits `api/crates/server/src/main.rs` startup banner only (`api-types.ts` unchanged → `//web:web` build and test must hit cache via early-cutoff).
   - `web_only`: edits `web/packages/app/src/build.ts` and `app.test.ts` (Nickel and Rust untouched).
   - `config_and_tests`: edits `config/app.ncl` (`api_version` + `audit_log = false`) and updates Rust + Web tests.
   - `contract_schema`: bumps `API_SCHEMA_VERSION` in `polyglot-core` and updates Rust tests (ripples through `ts-export` → `@polyglot/client` → `@polyglot/app` → release bundle).
4. **`peer_reuse_handoff`**: Each agent $i$ adopts peer $(i+1) \bmod N$'s exact Phase 3 edits (PR review / rebase / handoff).
5. **`failure_injection`**: Odd agents inject distinct defects (`fail_config_drift` updating `config/app.ncl` without updating tests; `fail_rust_compile` injecting a unique unresolved symbol) while even agents simultaneously apply fresh valid edits.
6. **`fix_and_recover`**: Odd agents recover (half fix forward to a new valid version; half rebase onto a passing sibling's Phase 5 state) while even agents make a follow-up web edit.
7. **`restore_baseline`**: All $N$ agents revert to baseline `v1`.

**Arms compared** (arm order alternates on even trials to mitigate host-load drift):
- **`native`**: Independent workspaces running `nickel export`, `cargo test --offline --locked -j2`, `cargo build --bins`, `ts-export` (content-preserving writes so native also gets early-cutoff on unchanged generated files), one-time `pnpm install --offline --frozen-lockfile`, `pnpm run test`, `pnpm run build`, tar packaging, and runtime `--health` smoke check.
- **`private`**: `ANNEAL_STORE_DIR=local` running `anneal --debug-info none test //... --json`.
- **`shared`**: Shared `ANNEAL_STORE_DIR` across all $N$ workspaces, unbudgeted.
- **`shared-budget`**: Shared `ANNEAL_STORE_DIR` with `--machine-jobs 4`.

**Independent correctness oracles** ([`scripts/field-productivity/oracles.py`](../../scripts/field-productivity/oracles.py)):
- For every passing agent in every phase: unpack the produced `polyglot-release.tar.gz`, assert archive hygiene (no `.rlib` or `ts-export`), execute `bin/api-server --health` and `bin/api-server`, and verify exact agreement across runtime JSON, startup banner, `etc/app.json`, `share/web/manifest.json`, `share/web/index.html`, and `types/api-types.ts`.
- Verify Anneal determinism invariants: byte-identical archives across identical workspaces on `cold_onboard`, exact SHA-256 recovery with 0 executed actions on `noop_reverify` and `restore_baseline`, exact peer archive SHA-256 match on `peer_reuse_handoff`, and early-cutoff local hits on `//web:web` for `rust_server_early_cutoff`.
- For every failing agent on `failure_injection`: assert non-zero exit, presence of that agent's unique failure marker, and **zero** sibling failure markers (cross-workspace contamination check).
- After every Anneal phase: run `anneal resources --json` and require `0` active jobs, `0` waiters, `0` stale records, and `0` stale temp files.

---

## Baseline Results on Frozen CLI (`target/field/before/anneal`)

Measured on macOS arm64 (`macOS-27.2.1-arm64`, 14 logical CPUs, 48 GiB RAM, APFS) under active background host load. Frozen CLI SHA-256 `ebbbd545bff9deca...`, wrapper `ca6aa4b38c5cb2e5...`. Full data in [field-productivity-before.json](field.zip) and [field-productivity-before.jsonl](field-productivity-before.jsonl).

### End-to-End 7-Phase Session Totals (Medians of 2 Trials)

| Workspaces | Arm | Total wall (s) | Child CPU (s) | Sampled peak RSS (MiB) | Peak logical disk (MiB) | Actions executed / local hits | Failed expectations / contam / leaks |
| ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 4 | `native` | 35.17 | 72.70 | 1,178.0 | 154.1 | — | 0 / 0 / 0 |
| 4 | `private` | 25.51 | 67.68 | 5,082.5 | 61.1 | 203.0 / 236.0 | 0 / 0 / 0 |
| 4 | `shared` | **16.38** | **50.06** | 3,928.2 | **33.0** | **140.0 / 299.0** | 8 / 0 / 0 |
| 4 | `shared-budget` (`-j 4`) | 26.93 | 58.20 | **938.2** | **33.0** | **139.5 / 299.5** | 8 / 0 / 0 |
| 6 | `native` | 43.20 | 98.15 | 1,732.3 | 230.6 | — | 0 / 0 / 0 |
| 6 | `private` | 24.54 | 92.97 | 8,122.7 | 88.3 | 295.0 / 368.0 | 0 / 0 / 0 |
| 6 | `shared` | **23.54** | **69.14** | 5,324.2 | **46.9** | **205.5 / 457.5** | 10 / 0 / 0 |
| 6 | `shared-budget` (`-j 4`) | 39.59 | 95.17 | **959.7** | **46.9** | **205.5 / 457.5** | 10 / 0 / 0 |

The raw baseline contains **36 failed cache expectations**. The initial
checker expected zero executions at handoff and during peer-based repairs.
In 28 handoffs and eight repairs it saw two executions. These checks were
too strict for pnpm's workspace-specific state. We kept those observations
in the baseline. The revised checker permits only the two pnpm actions to
rerun, still requires the other actions to hit, and compares the resulting
archive with its peer. The integrated candidate passed this revised check.
The change in failed expectations cannot be attributed to the scheduler.

### Per-Phase Wall Time (s) and Executed Actions (Medians of 2 Trials)

| Phase (4 workers) | `native` wall | `private` wall (exec) | `shared` wall (exec) | `shared-budget` wall (exec) |
| --- | ---: | ---: | ---: | ---: |
| `cold_onboard` | 6.04 | 6.47 (64) | **3.83 (40)** | 5.89 (40) |
| `noop_reverify` | 1.97 | 0.15 (0) | **0.08 (0)** | 0.12 (0) |
| `mixed_edits` | **3.46** | 4.36 (35) | 3.60 (35) | 6.89 (35) |
| `peer_reuse_handoff` | 4.27 | 5.49 (35) | **1.52 (6)** | 2.89 (6) |
| `failure_injection` | 7.79 | 5.17 (40) | **4.30 (40)** | 6.94 (40) |
| `fix_and_recover` | 5.06 | 3.75 (29) | **2.91 (19)** | 4.05 (19) |
| `restore_baseline` | 6.56 | **0.13 (0)** | **0.13 (0)** | 0.14 (0) |

| Phase (6 workers) | `native` wall | `private` wall (exec) | `shared` wall (exec) | `shared-budget` wall (exec) |
| --- | ---: | ---: | ---: | ---: |
| `cold_onboard` | 8.36 | 5.99 (96) | **5.53 (56)** | 9.15 (56) |
| `noop_reverify` | 5.59 | 0.16 (0) | 0.20 (0) | **0.15 (0)** |
| `mixed_edits` | 6.43 | **4.06 (47)** | 4.89 (47) | 8.57 (47) |
| `peer_reuse_handoff` | 6.24 | 4.22 (47) | **2.33 (8)** | 3.08 (8) |
| `failure_injection` | 5.63 | **5.49 (64)** | 6.35 (64) | 10.93 (64) |
| `fix_and_recover` | 5.57 | 4.40 (41) | **4.12 (31)** | 7.55 (31) |
| `restore_baseline` | 5.38 | 0.22 (0) | **0.14 (0)** | 0.16 (0) |

Key behavioral takeaways from the baseline polyglot traces:
- **Where shared stores win decisively**: `noop_reverify` (10–35× faster than native), `restore_baseline` (38–50× faster than native), `peer_reuse_handoff` (2.7–3.6× faster than private and 2.7–2.8× faster than native; 83–88% fewer executions), `fix_and_recover` when rebasing onto a passing peer, and **46–80% smaller disk footprint**.
- **Where native stays competitive**: unique heterogeneous edits (`mixed_edits`) on a warm small workspace, where native `cargo` incremental compilation avoids sandbox staging overhead.
- **Peak memory governance**: Unbudgeted Anneal (`private` and `shared`) peaked at **5.1–8.1 GiB RSS** across 4–6 workspaces because each CLI defaulted to 14 internal threads. `--machine-jobs 4` capped peak RSS at **< 1.0 GiB** across both 4 and 6 workspaces.

---

## Measured bottlenecks and fixes

### 1. Equal-Priority Cross-Worktree Lockstep Convoy (`crates/anneal-exec/src/scheduler.rs`)

- **Measured symptom (`wide_dag`: 4 workspaces × 8 independent cold 0.18 s modules + bundle, `exec = 9/9`)**:
  On the frozen baseline CLI, `shared` and `shared-budget` with `--jobs 1` took **2.09 s** and **2.11 s** — nearly identical to `private`'s **2.32 s** (which executed 36 actions) — despite 4 free machine slots and only 9 total executions. With `--jobs 2`, `shared` took **1.14 s** (2× slower than 4-slot parallelism).
- **Root cause**: `ReadyEntry` in `crates/anneal-exec/src/scheduler.rs` broke equal `(critical_depth, fan_out)` ties identically (`Reverse(index)`) in every process. All 4 worktrees dispatched `mod_00` simultaneously; 1 acquired `ProducerClaim` while 3 blocked in `claim_producer_cancellable`, leaving `mod_01..mod_07` and remaining `--machine-jobs` slots idle in a serial convoy.
- **Fix**: Keep strict `(critical_depth, fan_out)` priority first, and break equal-priority ties using a per-invocation `splitmix64` permutation seeded from `(pid, run_counter)` (preserving `seed == 0` FIFO ordering for deterministic unit tests).

### 2. Kernel `sys` CPU Explosion Under `--machine-jobs` (`crates/anneal-exec/src/budget.rs`)

- **Measured symptom (`polyglot`, 6 workspaces, `--machine-jobs 4`, trial 1)**:
  For the **exact same 205 executed actions**, `shared-budget` spent **+26.79 s extra CPU** vs unbudgeted `shared` (`97.18 s` vs `70.39 s`) and **+16.50 s extra wall time** (`43.44 s` vs `26.94 s`), even with `memory_pressure = normal`. User CPU was nearly unchanged (`48.65 s` vs `46.54 s`), while **kernel `sys` CPU more than doubled from `23.85 s` to `48.53 s` (`+24.68 s`)**.
- **Root cause**:
  1. Each workspace spawned up to 14 internal scheduler threads that all simultaneously created `LeaseFile`s in `budget/` and spin-polled `scan_pool_queue()`, even though a single workspace can never hold more than `limit` (`4`) slots.
  2. `scan_pool_queue()` opened, `fstat`'d, `flock`'d, read, and parsed **every** `.json` file in `budget/` on every poll — including active holders and waiting records strictly behind `self_key`.
  3. Head and front-wave polling cadences (`500 µs` / `2 ms` / `4 ms` / `10 ms` / `20 ms`) amplified VFS/APFS lock contention across cores.
- **Fix**:
  1. Add a lightweight per-`(store_root, workspace, pool, limit)` in-process gate (`LocalGate` + `Condvar`) capping concurrent `budget/` entrants from a single workspace to `limit` while excess same-workspace threads park at 0% CPU (preserving full cross-workspace FIFO and multi-workspace observability).
  2. Tag active lease filenames (`<pool>-a<slot>-<ns>-<pid>-<seq>.json`) on `mark_active(slot)` (still valid `.json` with unchanged `RawRecord` contents for `resources.rs` and older binaries), verify active holders via lock-only `try_lock_shared()` without `read()`/JSON parsing, and skip trailing waiters (`filename_order_key > self_key`) with zero syscalls on the hot path (sweeping dead trailing entries on the 1 s auxiliary pass).
  3. Calm polling caps to `4 / 8 / 20 / 40 ms` (and `1 ms` re-probe on visible free slots), resetting to `1 ms` on rank advance or visible free slots.

### Candidate Debug Verification (Before-Release vs Candidate-Debug)

> These exploratory rows compare a frozen release with a debug candidate. Use the [release measurements](field-integrated.md) for timing comparisons.

#### `wide_dag` (4 workspaces, 8 cold 0.18 s modules, 0 failures, 0 leaks)

| `--jobs` | Arm | Frozen release wall (s) | Candidate debug wall (s) | Speedup | Executions |
| ---: | --- | ---: | ---: | ---: | ---: |
| 1 | `private` (control) | 2.317 | 2.266 | 1.02× | 36 / 36 |
| 1 | `shared` | 2.091 | **0.968** | **2.16× (-54%)** | 9 / 9 |
| 1 | `shared-budget` (`-j 4`) | 2.113 | **0.979** | **2.16× (-54%)** | 9 / 9 |
| 2 | `private` (control) | 1.357 | 1.257 | 1.08× | 36 / 36 |
| 2 | `shared` | 1.136 | **0.716** | **1.59× (-37%)** | 9 / 9 |
| 2 | `shared-budget` (`-j 4`) | 1.146 | **0.762** | **1.50× (-34%)** | 9 / 9 |

#### `polyglot` 6-worker `shared` vs `shared-budget` (`--machine-jobs 4`, trial 1)

| Build | Arm | Wall (s) | User CPU (s) | Kernel `sys` CPU (s) | Budget `sys` delta vs `shared` | Peak RSS (MiB) | Failures / leaks |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Frozen release | `shared` | 26.94 | 46.54 | 23.85 | — | 4,874.3 | 0 / 0 |
| Frozen release | `shared-budget` | 43.44 | 48.65 | 48.53 | `+24.68 s` | 1,009.2 | 0 / 0 |
| Candidate debug | `shared` | 18.41 | 50.23 | 22.94 | — | 5,685.2 | 0 / 0 |
| Candidate debug | `shared-budget` | **30.27** | 52.65 | **32.34** | **`+9.40 s` (-62%)** | 1,075.2 | 0 / 0 |

Even as an unoptimized debug binary, `shared-budget` reduced budget-induced kernel `sys` CPU overhead by **62%** (`+24.68 s` → `+9.40 s`) and cut 6-worker budgeted wall time from `43.44 s` to `30.27 s`, while keeping peak RSS near `1.0 GiB`.

---

## Remaining sharing limits

1. **Cold coalescing exclusions (`crates/anneal-exec/src/executor.rs`)**:
   On `cold_onboard`, 4 simultaneous identical workspaces executed **40 / 64** actions (and 6 executed **56 / 96**) instead of the ideal **16**. Inspection of `executor.rs` shows `claim_key` excludes actions with states (`pnpm_workspace` install/build/test) and non-Cargo or split `test-run` / `command_test` actions (`!action.is_test() && !action.outputs().contains_key(TEST_RESULT_OUTPUT)`). Consequently, all $N$ cold workspaces run `pnpm install`, `pnpm build`, `pnpm test`, `command_test`, and Cargo `test-run` redundantly. Under `--machine-jobs 4`, those redundant cold runs also contend for budget slots.
2. **Per-workspace `pnpm_workspace` state sharding (`crates/anneal-rules/src/pnpm_workspace.rs`)**:
   On `peer_reuse_handoff` and sibling-rebase `fix_and_recover`, **14 of 16** actions hit the shared store across workspaces (Nickel, Cargo build/unit/doc/integration tests, `ts-export`, `tar_pkg`, `oci_image`, `smoke`), while `pnpm_workspace build //web:web build` and `pnpm_workspace test //web:web test` re-executed once per checkout because `modules_state_shard` hashes `ctx.workspace_root()` into the `node_modules` state key.

---

## Offline Verification & Replay

All commands run offline without Docker or network access, using <= 250 MiB peak scratch in `target/field/productivity` (cleaned automatically on completion):

```sh
# 1. Harness & oracle unit tests
python3 -m unittest discover -s scripts/field-productivity -v

# 2. Rust unit & integration tests (offline, locked, -j2)
nix develop --command cargo test -p anneal-store --lib claims --offline --locked -j2
nix develop --command cargo test -p anneal-exec --lib --offline --locked -j2 -- budget::tests scheduler::tests resources::tests
nix develop --command cargo test -p anneal-exec --test field_productivity --test scheduling_contention --test resources_contention --test parallel_scheduler --offline --locked -j2

# 3. Full multi-agent replay against a CLI binary
nix develop --command python3 scripts/field-productivity/run.py \
  --binary target/field/before/anneal \
  --label replay \
  --suite all \
  --workers 4,6 \
  --trials 2 \
  --machine-jobs 4 \
  --scratch-dir target/field/productivity \
  --json-out docs/benchmarks/field-productivity-replay.json
```

---

## Measurement Limits

- **Single loaded macOS host**: All measurements ran on one 14-core Apple Silicon host with concurrent background workloads (load averages observed between 10 and 39 during measurement). Wall-time ratios across small trial counts (2 trials baseline, 1 trial candidate debug) reflect real contention on a loaded developer machine rather than an isolated lab baseline.

- **Fixture scale**: `examples/polyglot` is a small, zero-external-dependency monorepo (~2.6–3.7 s cold). Larger Cargo/pnpm dependency graphs shift the balance further toward shared compiler/artifact reuse on cold starts and peer handoffs, while increasing the relative penalty of uncoalesced cold actions or warm sandbox staging (see [`concurrent-edits.md`](concurrent-edits.md) for a 34-crate Cargo workspace).
- **Scripted agents**: Workspaces apply deterministic scripted edits synchronized at phase barriers, excluding LLM think time and asynchronous arrival jitter.
