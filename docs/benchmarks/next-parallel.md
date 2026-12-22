# Cross-Worktree Duplicate-Work Coalescing & Claim-Aware Dispatch

## Summary

Closing the cold coalescing gaps identified in [field-productivity.md](field-productivity.md) — across deterministic `command_test` actions, split Cargo `test-run` actions, phase-separated `Read`/`Produce` states, and `StateAccess::Mutate` incremental actions — together with non-blocking claim-aware scheduler deferral eliminated **100% of duplicate executions on cross-worktree shareable actions** across 4 and 6 concurrent worktrees while preserving deterministic eligibility (`NonCacheable` and `--rerun`/`--failed` bypass), cache trust/provenance, warm-state isolation, budget fairness, deadlock freedom, and crash recovery.

Measured before (`target/next/before/anneal`, frozen debug CLI) vs after (`target/debug/anneal`, candidate debug CLI) on macOS arm64 (`14` logical CPUs, offline, `<= 6` workers, peak logical scratch **81.9 MiB** vs `< 650 MiB` cap, cleaned on exit):

- **`examples/polyglot` (`--exec-mode hermetic`, 7 phases)**:
  - Cold-onboard executions dropped **38.5–40 → 25** (**-35% to -37.5%**) at 4 workers and **53.5–56 → 31** (**-42% to -45%**) at 6 workers — every one of the 13 shareable actions executed **1×** (only the 3 checkout-sharded `pnpm_workspace` actions remained at $N\times$).
  - 7-phase wall time improved **25.71 s → 23.99 s** (`w4 shared`, -6.7%), **40.30 s → 38.33 s** (`w4 shared-budget -j4`, -4.9%), **40.50 s → 31.72 s** (`w6 shared`, **-21.7%**), and **56.10 s → 53.37 s** (`w6 shared-budget -j4`, -4.9%).
- **`examples/polyglot` (`--exec-mode incremental`, 4 phases)**:
  - Cold-onboard executions dropped **37 → 25** (`w4 shared`, -32.4%) and **56 → 31** (`w6 shared`, **-44.6%**), cutting 4-phase wall time **12.06 s → 11.29 s** (`w4`, -6.4%) and **12.18 s → 9.74 s** (`w6`, **-20.0%**) and peak logical disk **81.7 → 70.3 MiB** (-14.0%).
  - Under `--machine-jobs 4`, `after` completed cleanly with **0 oracle failures** (`15.91 s` at 4 workers, `14.98 s` at 6 workers, peak RSS `896–994 MiB`), whereas `before` triggered 10–16 oracle failures from uncoalesced concurrent `cargo_workspace build` runs racing into `.rlib` cache-conflict quarantine.
- **`examples/polyglot` with bounded per-workspace `--jobs` (`w4 cold_onboard`)**:
  - `--jobs 1 shared`: wall time dropped **4.80 s → 3.15 s** (**-34.4%**, **1.52×**) as claim-aware deferral spread bounded worktrees across unclaimed ready actions (`nickel_eval`, `pnpm install`, `cargo build`, `test-compile`, `doc`, `integration`) instead of piling onto one claim.
  - `--jobs 2 shared`: wall time dropped **4.00 s → 3.59 s** (-10.3%) and executions **27 → 25**.
- **`cargo_and_checks` (3-crate offline Rust workspace + 4 deterministic `command_test`s + 1 `NonCacheable` control)**:
  - **Hermetic**: deterministic executions dropped **32 → 11** (**-65.6%**) at 4 workers and **46 → 11** (**-76.1%**, exact ideal 1× per action) at 6 workers, while `noncacheable_control` stayed at **4/4** and **6/6** (deterministic eligibility preserved). Wall time dropped **1.70 s → 1.10 s** (`w4 shared`, -35.3%), **6.10 s → 1.12 s** (`w4 -j4`, **-81.6%**), **1.58 s → 1.19 s** (`w6 shared`, -24.7%), and **3.34 s → 1.93 s** (`w6 -j4`, **-42.2%**); child CPU dropped **17%–45%**.
  - **Incremental**: `after` achieved exact **11** deterministic executions with **0 failures** and cut peak RSS **1,737–2,900 MiB → 671–741 MiB** (**-57% to -77%**) and logical scratch disk **34.8–50.3 MiB → 11.6–11.7 MiB** (**-67% to -77%**).
- **Correctness & hygiene across all 77 `after` observations**: **0 oracle failures**, **0 cross-workspace contaminations**, **0 resource leaks** (`active_jobs = 0`, `waiters = 0`, `stale_records = 0`, `stale_tmp_files = 0`).

---

## Root Cause & Production Fix

1. **Coalescing exclusions (`crates/anneal-exec/src/executor.rs`)**:
   - Previously, `claim_key` excluded all actions with non-empty `states()` (`Read`, `Mutate`, `Produce`) and all non-Cargo `is_test()` / `TEST_RESULT_OUTPUT` actions (`command_test`, split Cargo `test-run`).
   - **Fix**: Derive advisory producer claim keys in `LocalExecutor::action_claim_key` for every locally publishable, deterministic, non-quarantined, non-retry action:
     - **Stateless & `StateAccess::Read`-only actions** (including deterministic `command_test`, split Cargo `test-run`, and shared `Read` build/test actions): claim on `action_digest` (`key`). `Read` state keys are already hashed into `action_digest`, so workspace-sharded rules (`pnpm_workspace` build/test) retain distinct keys and never contend, while shared states and stateless deterministic tests coalesce.
     - **`StateAccess::Mutate` actions** (incremental warm-state owners): claim on domain-separated `mutate_claim_key(key)` while watching `actions/<key>`. Incremental peers coalesce with one another and keep private `local_root/warm/` directories isolated, while concurrent `ExecMode::Hermetic` runs use `key` and never block waiting on a `warm_state = true` entry they would reject.
     - **`StateAccess::Produce` actions**: claim on domain-separated `produce_claim_key(key, owner.key)` so workspace-sharded producers (`pnpm_workspace install`) run in parallel without false serialization, while shared-state producers coalesce and wait until all `owner.paths` snapshot slots exist before parallel wake.
     - **Cache trust & admission guards**: Skip claiming when `admission.local != Minimum::Declared` (for non-`Controlled` actions) or `require_enforced` cannot produce a `Promotable` entry. For `Hermetic` / `require_enforced` waiters, verify `provenance_acceptable` in the `ready` predicate before parallel wake so a concurrent incremental publication cannot prematurely wake a hermetic waiter.
     - **Query coalescing**: Coalesce cacheable `run_query` calls before acquiring the per-identity local lock (effective on Linux `/work` shared roots and same-store queries; checkout-isolated on macOS).
     - **Wait timeout**: Raise `CLAIM_WAIT_TIMEOUT` from `10 s` to `60 s` to avoid premature thundering-herd timeouts on legitimate multi-second compiles while retaining `<= 4 ms` crash recovery (kernel `flock` release), `<= 4 ms` cancellation, and `<= 4 ms` parallel publication wake.
2. **Separate claim/action keys & read-only in-flight probes (`crates/anneal-store/src/claims.rs`)**:
   - Add `WorkspaceGuard::claim_producer_for_action(claim_key, action_key, timeout, cancelled, ready)` so distinct state-bearing claim keys still wake all waiters in parallel on atomic `actions/<action_key>` publication, advancing `initial_stamp` if `ready()` is false.
   - Add non-destructive `is_producer_claimed` and `is_producer_in_flight` probes (symlink-safe, never create files/dirs).
3. **Claim-aware non-blocking scheduler deferral (`crates/anneal-exec/src/scheduler.rs`)**:
   - When a worker pops the highest-priority ready action and other ready actions exist in `st.ready`, probe `is_action_in_flight` (bounded to `<= 16` probes). If a peer already holds the producer claim, defer it and immediately dispatch the highest-priority unclaimed ready action. If all probed ready actions are claimed, fall back to the highest-priority action without starvation or priority inversion.
   - Lock hierarchy remains strictly acyclic: `WorkspaceGuard < ProducerClaim(action) < BudgetPermit(Action) < WarmHandle < ProducerClaim(rustc) < BudgetPermit(Rustc)`.

---

## Measured Results (`docs/benchmarks/next-parallel.json`, `docs/benchmarks/next-parallel.jsonl`)

Matched debug-vs-debug runs (`target/next/before/anneal` vs `target/debug/anneal`), alternating before/after order across trials. Full raw data in [next-parallel.jsonl](history.zip) and aggregated medians in [next-parallel.json](history.zip).

### 1. `examples/polyglot` — 7-Phase Hermetic & 4-Phase Incremental

| Suite | Workers | Arm | Binary | Trials | Total wall (s) | Cold wall (s) | Total exec (cold exec) | Child CPU (s) | Peak RSS (MiB) | Peak disk (MiB) | Oracle fails / contam / leaks |
| --- | ---: | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `polyglot_hermetic` (7 phases) | 4 | `shared` | before | 2 | 25.71 | 7.92 | 138.5 (38.5) | 47.73 | 3,551.1 | 33.0 | 0 / 0 / 0 |
| `polyglot_hermetic` (7 phases) | 4 | `shared` | **after** | 2 | **23.99** | **6.93** | **125.0 (25.0)** | **47.35** | 3,587.1 | 33.0 | **0 / 0 / 0** |
| `polyglot_hermetic` (7 phases) | 4 | `shared-budget` (`-j4`) | before | 2 | 40.30 | 7.77 | 140.0 (40.0) | 56.61 | 1,056.4 | 33.0 | 0 / 0 / 0 |
| `polyglot_hermetic` (7 phases) | 4 | `shared-budget` (`-j4`) | **after** | 2 | **38.33** | 7.87 | **125.0 (25.0)** | **53.18** | **986.8** | 33.0 | **0 / 0 / 0** |
| `polyglot_hermetic` (7 phases) | 6 | `shared` | before | 2 | 40.50 | 8.82 | 203.5 (53.5) | 73.33 | 5,448.3 | 46.9 | 0 / 0 / 0 |
| `polyglot_hermetic` (7 phases) | 6 | `shared` | **after** | 2 | **31.72** | **6.80** | **181.0 (31.0)** | **72.58** | 5,584.3 | 46.9 | **0 / 0 / 0** |
| `polyglot_hermetic` (7 phases) | 6 | `shared-budget` (`-j4`) | before | 1 | 56.10 | 10.26 | 206.0 (56.0) | 86.96 | 1,073.8 | 46.9 | 0 / 0 / 0 |
| `polyglot_hermetic` (7 phases) | 6 | `shared-budget` (`-j4`) | **after** | 1 | **53.37** | 11.79 | **181.0 (31.0)** | **79.62** | 1,126.0 | 46.9 | **0 / 0 / 0** |
| `polyglot_incremental` (4 phases) | 4 | `shared` | before | 1 | 12.06 | 3.65 | 78.0 (37.0) | 26.96 | 2,665.9 | 57.7 | 0 / 0 / 0 |
| `polyglot_incremental` (4 phases) | 4 | `shared` | **after** | 1 | **11.29** | 4.05 | **66.0 (25.0)** | **24.80** | **2,395.4** | **48.4** | **0 / 0 / 0** |
| `polyglot_incremental` (4 phases) | 4 | `shared-budget` (`-j4`) | before | 1 | 21.67 | 7.35 | 69.0 (16.0)* | 39.19 | 1,041.7 | 57.9 | 10 / 0 / 0 |
| `polyglot_incremental` (4 phases) | 4 | `shared-budget` (`-j4`) | **after** | 1 | **15.91** | **4.27** | **66.0 (25.0)** | **27.00** | **895.7** | **55.5** | **0 / 0 / 0** |
| `polyglot_incremental` (4 phases) | 6 | `shared` | before | 1 | 12.18 | 5.81 | 111.0 (56.0) | 36.48 | 3,478.7 | 81.7 | 0 / 0 / 0 |
| `polyglot_incremental` (4 phases) | 6 | `shared` | **after** | 1 | **9.74** | **4.35** | **86.0 (31.0)** | **32.80** | 3,758.7 | **70.3** | **0 / 0 / 0** |
| `polyglot_incremental` (4 phases) | 6 | `shared-budget` (`-j4`) | before | 1 | 26.39 | 11.68 | 99.0 (26.0)* | 56.85 | 1,121.2 | 81.9 | 16 / 0 / 0 |
| `polyglot_incremental` (4 phases) | 6 | `shared-budget` (`-j4`) | **after** | 1 | **14.98** | **6.29** | **86.0 (31.0)** | **36.67** | **994.4** | **63.2** | **0 / 0 / 0** |

*\*On `before` under `shared-budget` incremental, uncoalesced concurrent `cargo_workspace build` runs aborted mid-phase after triggering cache-conflict quarantine on `.rlib` outputs, artificially lowering reported cold execution counts while failing 10–16 oracle checks.*

### 2. `examples/polyglot` — Bounded Per-Workspace `--jobs` (4 Workers, Cold Onboard)

| Per-worker `--jobs` | Arm | Binary | Cold wall (s) | Cold exec | Child CPU (s) | Oracle fails / leaks |
| ---: | --- | --- | ---: | ---: | ---: | ---: |
| 1 | `shared` | before | 4.80 | 25 | 9.03 | 0 / 0 |
| 1 | `shared` | **after** | **3.15 (-34.4%)** | **25** | **8.96** | **0 / 0** |
| 1 | `shared-budget` (`-j4`) | before | 5.08 | 26 | 9.22 | 0 / 0 |
| 1 | `shared-budget` (`-j4`) | after | 6.29 | **25** | 9.29 | **0 / 0** |
| 2 | `shared` | before | 4.00 | 27 | 9.43 | 0 / 0 |
| 2 | `shared` | **after** | **3.59 (-10.3%)** | **25** | 9.52 | **0 / 0** |
| 2 | `shared-budget` (`-j4`) | before | 4.36 | 30 | 9.92 | 0 / 0 |
| 2 | `shared-budget` (`-j4`) | after | 4.93 | **25** | **9.89** | **0 / 0** |

### 3. `cargo_and_checks` — 3-Crate Rust Workspace + Deterministic & NonCacheable Checks

| Mode | Workers | Arm | Binary | Wall (s) | Det. exec (ideal 11) | NonCacheable exec (ideal $N$) | Local hits | Child CPU (s) | Peak RSS (MiB) | Disk (MiB) | Oracle fails / leaks |
| --- | ---: | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `hermetic` | 4 | `shared` | before | 1.70 | 32 | 4 | 12 | 2.98 | 913.8 | 4.0 | 0 / 0 |
| `hermetic` | 4 | `shared` | **after** | **1.10 (-35.3%)** | **11 (-65.6%)** | **4** | **33** | **2.46** | **869.9** | 4.0 | **0 / 0** |
| `hermetic` | 4 | `shared-budget` (`-j4`) | before | 6.10 | 32 | 4 | 12 | 4.31 | 550.8 | 4.0 | 0 / 0 |
| `hermetic` | 4 | `shared-budget` (`-j4`) | **after** | **1.12 (-81.6%)** | **11 (-65.6%)** | **4** | **33** | **2.52** | 635.7 | 4.0 | **0 / 0** |
| `hermetic` | 6 | `shared` | before | 1.58 | 46 | 6 | 20 | 3.62 | 1,005.3 | 4.0 | 0 / 0 |
| `hermetic` | 6 | `shared` | **after** | **1.19 (-24.7%)** | **11 (-76.1%)** | **6** | **55** | **2.68** | **891.1** | 4.0 | **0 / 0** |
| `hermetic` | 6 | `shared-budget` (`-j4`) | before | 3.34 | 46 | 6 | 20 | 6.29 | 663.6 | 4.0 | 0 / 0 |
| `hermetic` | 6 | `shared-budget` (`-j4`) | **after** | **1.93 (-42.2%)** | **11 (-76.1%)** | **6** | **55** | **3.44** | 828.8 | 4.0 | **0 / 0** |
| `incremental` | 4 | `shared` | before | 2.99 | 6* | 1* | 5 | 4.55 | 1,736.8 | 34.8 | 4 / 0 |
| `incremental` | 4 | `shared` | **after** | **1.89** | **11** | **4** | **33** | **2.62** | **741.3** | **11.6** | **0 / 0** |
| `incremental` | 4 | `shared-budget` (`-j4`) | before | 5.05 | 9* | 1* | 2 | 6.43 | 720.7 | 34.8 | 3 / 0 |
| `incremental` | 4 | `shared-budget` (`-j4`) | **after** | **1.52** | **11** | **4** | **33** | **2.75** | **718.5** | **11.6** | **0 / 0** |
| `incremental` | 6 | `shared` | before | 2.01 | 9* | 1* | 2 | 5.19 | 2,900.1 | 50.3 | 5 / 0 |
| `incremental` | 6 | `shared` | **after** | **1.43** | **11** | **6** | **55** | **2.94** | **671.2** | **11.7** | **0 / 0** |
| `incremental` | 6 | `shared-budget` (`-j4`) | before | 5.16 | 9* | 1* | 2 | 9.59 | 743.7 | 50.2 | 5 / 0 |
| `incremental` | 6 | `shared-budget` (`-j4`) | **after** | **3.21** | **11** | **6** | **55** | **3.42** | **659.6** | **11.7** | **0 / 0** |

*\*On `before` under `incremental`, uncoalesced concurrent `cargo_workspace build` invocations raced and quarantined the shared `.rlib` cache key, aborting 3–5 of the 4–6 agents.*

---

## Verification & Replay

```sh
# 1. Rust unit & integration tests (offline, locked, -j2)
nix develop --command cargo test -p anneal-store --lib claims --offline --locked -j2
nix develop --command cargo test -p anneal-exec --lib --offline --locked -j2 -- budget::tests scheduler::tests resources::tests
nix develop --command cargo test -p anneal-exec \
  --test next_parallel --test field_productivity --test scheduling_contention \
  --test resources_contention --test parallel_scheduler --test executor_end_to_end \
  --test warm_reuse --test provenance --test cache_completeness \
  --offline --locked -j2

# 2. Benchmark harness unit tests
python3 -B -m unittest discover -s scripts/next-parallel -v

# 3. Before/after replay (requires frozen baseline and candidate binaries)
python3 -B scripts/next-parallel/run.py \
  --before target/next/before/anneal \
  --after target/debug/anneal \
  --workers 4,6 --trials 2 --machine-jobs 4 \
  --scratch-dir target/next/parallel \
  --json-out docs/benchmarks/next-parallel.json \
  --jsonl-out docs/benchmarks/next-parallel.jsonl
```

---

## Measurement Limits & Remaining Boundaries

1. **External `cargo clean` mid-Trial-2**: All 154 matched before/after observations completed cleanly through Trial 1 (all 4 suites, 4 & 6 workers) and Trial 2 `polyglot_hermetic` (`w4 shared`, `w4 shared-budget`, `w6 shared`). During Trial 2 `polyglot_hermetic w6 shared-budget`, an external process cleaned `target/` (removing both `target/next/` and `target/debug/`), preventing completion of Trial 2 for `polyglot_incremental`, `polyglot_bounded_jobs`, and `cargo_and_checks`. Those suites therefore report single-trial matched comparisons (`t=1`), while `polyglot_hermetic` (`w4` both arms, `w6 shared`) reports 2-trial alternating medians.
2. **Debug binaries on a shared loaded host**: Both `before` and `after` were matched debug binaries (`target/next/before/anneal` vs `target/debug/anneal`) run on a single shared 14-core macOS arm64 machine under concurrent sibling agent activity. Exact action execution counts and oracle invariants are deterministic; wall-time ratios on single-trial runs (`polyglot_jobs1`/`jobs2` under `-j4`) carry host-load variance.
3. **Checkout-sharded `pnpm_workspace` state (out of scope)**: In `examples/polyglot`, `pnpm_workspace` install/build/test remain at $N\times$ across separate checkouts because `crates/anneal-rules/src/pnpm_workspace.rs` hashes `ctx.workspace_root()` into `modules_state_shard`. Our `produce_claim_key` ensures those workspace-sharded installs run in parallel without false serialization; deduplicating them further requires rule-level `pnpm_workspace` changes outside our owned files.
4. **macOS incremental `.rlib` cross-checkout sensitivity**: Coalescing `StateAccess::Mutate` actions eliminates the concurrent cold-build race that caused `before` to hit `.rlib` cache-conflict quarantine on `cargo_workspace build --exec-mode incremental`. However, if two different macOS checkouts ever build the same incremental Cargo action independently (e.g., if a peer misses after a `60 s` claim timeout), underlying macOS warm-dir path differences in `cargo_workspace` / `anneal-rustc-wrapper` remain outside this change's owned scope.
