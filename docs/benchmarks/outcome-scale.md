# 10 / 20 / 30 Simultaneous Anneal Workspaces — Scale Contention & Sharing

## Summary

Stressing real offline **10, 20, and 30 simultaneous Anneal workspaces** under bounded machine-wide admission (`--machine-jobs 4`, per-workspace `--jobs 2`) exposed three primary scaling bottlenecks and motivated four targeted production fixes across `budget.rs`, `pnpm_workspace.rs`, `rustc_cache.rs`, `claims.rs`, and `scheduler.rs`:

1. **O(N²) machine-budget queue syscall storm (`crates/anneal-exec/src/budget.rs`)**: At 30 simultaneous workspaces (`48–56` live queued waiters behind 4 slots), kernel syscall CPU (`cpu_sys_s`) dominated execution (`69%` of total CPU on `scalable_dag`, `54%–59%` on `pnpm_scale`). Encoding `limit` in waiting lease filenames, capping ahead-waiter probes per local slot in FIFO order, restricting 1 ms backoff resets to front-wave waiters, and limiting auxiliary stale-record sweeping to the head waiter cut kernel syscall CPU by **-51.0%** on `scalable_dag` (`w=30`, `10.50 s -> 5.15 s`) and **-47.3% to -49.5%** on `pnpm_scale:divergent_src_edit` (`w=20–30`).
2. **Checkout-sharded `pnpm_workspace` installs (`crates/anneal-rules/src/pnpm_workspace.rs`)**: On targets declaring deterministic scripts, hashing `ctx.workspace_root()` into `modules_state_shard` forced `pnpm_workspace install`, `build`, and `test` to execute $N\times$ (10×, 20×, 30×). Sanitizing absolute sandbox paths and wall-clock timestamps out of `node_modules/.modules.yaml`, `.pnpm-workspace-state-v1.json`, and `.bin/*` (`NODE_PATH` relocated via `$basedir`) enables safe cross-checkout sharing of immutable `node_modules` snapshots while preserving private per-script sandbox restoration and keeping non-deterministic targets checkout-scoped (without editing `script_actions` or affecting `npm_workspace`).
   - **`pnpm_scale:cold_shared`**: At `w=30`, executions dropped **93 -> 6** (`pnpm_workspace install` **30 -> 1**), median wall time dropped **38.22 s -> 7.55 s (-80.2%, 5.1×)**, total child CPU dropped **116.24 s -> 7.77 s (-93.3%, 15.0×)**, sys CPU dropped **68.18 s -> 3.84 s (-94.4%)**, and scratch disk dropped **55.2 -> 2.2 MiB (-96.0%)**.
   - **`polyglot_scale:cold_onboard`** (`examples/polyglot`): At `w=30`, executions dropped **103 -> 16** (exact **1× per action** across Nickel, Cargo, `rust_ts_types`, multi-package `pnpm_workspace`, `tar_pkg`, `oci_image`, and `command_test`), median wall time dropped **38.52 s -> 6.72 s (-82.5%, 5.7×)**, total CPU dropped **106.59 s -> 10.30 s (-90.3%)**, sys CPU dropped **56.29 s -> 4.37 s (-92.2%)**, and scratch disk dropped **61.2 -> 8.8 MiB (-85.6%)**.
3. **Compiler-cache claim wait, cancellation & provenance hardening (`crates/anneal-exec/src/rustc_cache.rs`, `crates/anneal-store/src/claims.rs`, `crates/anneal-exec/src/scheduler.rs`)**:
   - Raised `rustc_cache` claim wait from `10 s` to `60 s` (matching `executor::CLAIM_WAIT_TIMEOUT`) and switched to `claim_producer_for_action` with cancellation/shutdown checks and `provenance_ok` readiness so 10–30 concurrent workspaces queued behind `--machine-jobs <= 4` coalesce cleanly without premature timeout stampedes, thread leaks on shutdown, or premature wakeups under `--require-enforced`.
   - Raised `claims::MAX_CLAIM_POLL_DELAY` from `4 ms` to `16 ms` (1 -> 2 -> 4 -> 8 -> 16 ms ramp) and `scheduler::MAX_CLAIM_DEFER_PROBES` from `16` to `32` for wider concurrent DAGs.
   - Across `cargo_scale:cold_divergent_rustc` (where every workspace edits its leaf binary and misses action cache simultaneously on a fresh store), **100% of shareable vendored crate compilations** hit `rustc_cache` (`18/18` at `w=10`, `38/38` at `w=20`, `58/58` at `w=30`), improving wall time by **-10.8% to -11.4%** across `w=10, 20, 30` and reducing `w=30` sys CPU by **-12.1%**.
4. **Correctness, leases, and resource hygiene across all 72 matched runs (36 before + 36 after; 1,440 workspace invocations)**:
   - **0 oracle failures**, **0 cross-workspace contaminations**, **0 budget limit violations** (live `anneal resources --json` sampling confirmed `active <= 4` on both `action` and `rustc` pools on every sample), and **0 post-run resource leaks** (`active_jobs = 0`, `waiters = 0`, `stale_records = 0`, `stale_tmp_files = 0`).
   - Peak scratch footprint stayed **61.16 MiB** (`before` max) / **15.22 MiB** (`after` max) vs the **650 MiB** cap, and `target/outcomes/scale` is purged automatically on exit.

---

## Production Fixes

| File | Change | Invariants Preserved |
| --- | --- | --- |
| [budget.rs](../../crates/anneal-exec/src/budget.rs) | Encode `limit` in waiting filenames (`<pool>-l<limit>-<ns>-<pid>-<seq>.json`, backward-compatible with legacy names); sort ahead candidates in memory and stop lock-only probing once every local slot is saturated past `max(9, 2 * effective_count)`; only front-wave waiters (`min_ahead < effective_count`) reset backoff to 1 ms; cap deep-queue polling at 60 ms; restrict trailing/aux stale sweeping to the head waiter; bump local condvar timeout to 25 ms. | Strict FIFO ordering, stall fallback recovery, legacy + new stale record sweeping, `resources::inspect` compatibility, `active <= machine_jobs`, privacy (no paths/args). |
| [pnpm_workspace.rs](../../crates/anneal-rules/src/pnpm_workspace.rs) | For `pnpm_workspace` targets declaring at least one `deterministic = True` script, use checkout-independent `"shared-install-v1"` shard and sanitize `node_modules` before snapshotting (remove `.pnpm-workspace-state-v1.json`, canonicalize `.modules.yaml`, relocate `.bin/*` `NODE_PATH` via `$basedir` and strip `# cmd-shim-target=` sandbox paths). Keep non-deterministic targets on `"private-install-v1"`. Zero edits to `script_actions`. | Private per-script sandbox restoration via `snapshots.restore` (script mutations never contaminate siblings or CAS), zero path/timestamp leaks, `npm_workspace` untouched, all existing `pnpm_scripts` and `pnpm_external_neutrality` contracts intact. |
| [rustc_cache.rs](../../crates/anneal-exec/src/rustc_cache.rs) | Raise `RUSTC_CLAIM_WAIT_TIMEOUT` to `60 s`; switch `lookup_or_claim` to `claim_producer_for_action` with `is_cancelled() \|\| shutdown` and `provenance_ok` readiness; poll held miss-claim sockets in 250 ms slices so shutdown/cancellation releases claims promptly. | Hermetic/enforced provenance trust, immediate EOF/crash claim release, zero leaked waiting threads on drop. |
| [claims.rs](../../crates/anneal-store/src/claims.rs) | Raise `MAX_CLAIM_POLL_DELAY` from `4 ms` to `16 ms` (`1 -> 2 -> 4 -> 8 -> 16 ms` ramp). | Fast-action wake in `1–4 ms`, parallel publication/crash/cancel wake in `<= 16 ms`. |
| [scheduler.rs](../../crates/anneal-exec/src/scheduler.rs) | Raise `MAX_CLAIM_DEFER_PROBES` from `16` to `32`. | Bounded O(1) scheduler lock hold, critical-path priority preserved when all ready actions are peer-claimed. |

---

## Measured Results (`docs/benchmarks/outcome-scale.json`, `docs/benchmarks/outcome-scale.jsonl`)

Matched debug-vs-debug runs (`target/outcomes/before/anneal` vs `target/debug/anneal`, each with sibling `anneal-rustc-wrapper`, inside `nix develop`), **2 alternating trials** (`t=1` before-first, `t=2` after-first), `--machine-jobs 4`, `--jobs 2` per workspace, macOS arm64 (14 logical CPUs). Full raw JSONL in [outcome-scale.jsonl](history.zip) and aggregated medians in [outcome-scale.json](history.zip).

### 1. Aggregated 2-Trial Medians (`before` -> `after`)

| Suite : Phase | Workers | Wall (s) | Child CPU (s) | Sys CPU (s) | Peak RSS (MiB) | Disk (MiB) | Executed | Leases (`act <= 4`, `wait`) | Fails / Leaks / Budget Viol. |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- | --- |
| `scalable_dag:mixed_shared_and_unique` | 10 | 1.28 -> 2.60* | 3.08 -> 3.25 (+5.3%) | 1.71 -> 1.78 (+4.1%) | 342.4 -> 357.3 | 0.2 -> 0.2 | 38 -> 38 | act 4/4, wait 12/16 | 0 / 0 / 0 |
| `scalable_dag:mixed_shared_and_unique` | 20 | 3.03 -> 3.38* | 7.41 -> **6.15 (-17.0%)** | 4.55 -> **3.56 (-21.8%)** | 633.9 -> 671.3 | 0.3 -> 0.3 | 68 -> 68 | act 4/4, wait 36/36 | 0 / 0 / 0 |
| `scalable_dag:mixed_shared_and_unique` | 30 | 3.49 -> **3.33 (-4.4%)** | 14.69 -> **8.71 (-40.7%)** | 10.50 -> **5.15 (-51.0%)** | 975.5 -> 992.3 | 0.5 -> 0.5 | 98 -> 98 | act 4/4, wait 50/51 | 0 / 0 / 0 |
| `cargo_scale:cold_shared` | 10 | 1.61 -> **1.29 (-20.0%)** | 3.13 -> **3.07 (-2.0%)** | 1.50 -> **1.43 (-4.5%)** | 886.9 -> 834.0 | 1.8 -> 1.8 | 16 -> 16 | act 4/4, rustc 4/4, wait 8/8 | 0 / 0 / 0 |
| `cargo_scale:cold_shared` | 20 | 1.81 -> 2.58* | 4.78 -> 5.06 (+6.0%) | 2.32 -> 2.46 (+6.0%) | 1,160.7 -> 1,233.2 | 1.9 -> 1.9 | 26 -> 26 | act 4/4, rustc 4/4, wait 18/17 | 0 / 0 / 0 |
| `cargo_scale:cold_shared` | 30 | 1.81 -> 2.27* | 6.84 -> **6.01 (-12.2%)** | 3.60 -> **2.86 (-20.8%)** | 784.9 -> 1,244.8 | 2.0 -> 2.0 | 36 -> 36 | act 4/4, rustc 4/4, wait 25/22 | 0 / 0 / 0 |
| `cargo_scale:cold_divergent_rustc` | 10 | 2.70 -> **2.39 (-11.4%)** | 5.57 -> **5.46 (-1.9%)** | 2.54 -> **2.50 (-1.8%)** | 847.2 -> 944.0 | 5.1 -> 5.1 | 10 -> 10 | act 4/4, rustc 4/4, wait 6/6 | 0 / 0 / 0 |
| `cargo_scale:cold_divergent_rustc` | 20 | 5.15 -> **4.59 (-10.8%)** | 11.18 -> **11.16 (-0.1%)** | 5.29 -> **5.22 (-1.4%)** | 1,181.0 -> 1,279.4 | 10.2 -> 10.2 | 20 -> 20 | act 4/4, rustc 4/4, wait 16/16 | 0 / 0 / 0 |
| `cargo_scale:cold_divergent_rustc` | 30 | 6.50 -> **5.77 (-11.2%)** | 17.24 -> **16.02 (-7.1%)** | 8.68 -> **7.62 (-12.1%)** | 1,547.8 -> **1,447.5** | 15.2 -> 15.2 | 30 -> 30 | act 4/4, rustc 4/4, wait 26/26 | 0 / 0 / 0 |
| `pnpm_scale:cold_shared` | 10 | 8.02 -> **5.10 (-36.4%)** | 20.14 -> **4.54 (-77.5%)** | 6.41 -> **1.89 (-70.5%)** | 1,014.4 -> **639.0** | 18.4 -> **2.0 (-89.1%)** | 33 -> **6** | act 4/2, wait 15/0 | 0 / 0 / 0 |
| `pnpm_scale:cold_shared` | 20 | 30.00 -> **4.87 (-83.8%)** | 55.63 -> **5.68 (-89.8%)** | 25.66 -> **2.54 (-90.1%)** | 1,318.2 -> **961.8** | 36.8 -> **2.1 (-94.3%)** | 63 -> **6** | act 4/2, wait 36/0 | 0 / 0 / 0 |
| `pnpm_scale:cold_shared` | 30 | 38.22 -> **7.55 (-80.2%)** | 116.24 -> **7.77 (-93.3%)** | 68.18 -> **3.84 (-94.4%)** | 1,647.5 -> **1,191.6** | 55.2 -> **2.2 (-96.0%)** | 93 -> **6** | act 4/2, wait 56/0 | 0 / 0 / 0 |
| `pnpm_scale:divergent_src_edit` | 10 | 4.59 -> 6.39* | 12.24 -> 13.06 (+6.7%) | 4.21 -> 4.53 (+7.6%) | 833.7 -> 853.9 | 18.4 -> **2.0 (-89.1%)** | 30 -> 30 | act 4/4, wait 16/16 | 0 / 0 / 0 |
| `pnpm_scale:divergent_src_edit` | 20 | 16.73 -> **8.19 (-51.0%)** | 35.04 -> **24.60 (-29.8%)** | 16.64 -> **8.40 (-49.5%)** | 1,094.3 -> 1,105.2 | 36.8 -> **2.1 (-94.3%)** | 60 -> 60 | act 4/4, wait 36/36 | 0 / 0 / 0 |
| `pnpm_scale:divergent_src_edit` | 30 | 21.39 -> 31.15* | 78.88 -> **54.82 (-30.5%)** | 49.68 -> **26.20 (-47.3%)** | 1,295.8 -> 1,303.7 | 55.2 -> **2.2 (-96.0%)** | 90 -> 90 | act 4/4, wait 56/56 | 0 / 0 / 0 |
| `polyglot_scale:cold_onboard` | 10 | 14.87 -> **5.66 (-61.9%)** | 25.67 -> **7.15 (-72.1%)** | 9.38 -> **2.95 (-68.5%)** | 1,150.8 -> 1,176.0 | 24.1 -> **7.9 (-67.2%)** | 43 -> **16** | act 4/4, rustc 4/4, wait 16/2 | 0 / 0 / 0 |
| `polyglot_scale:cold_onboard` | 20 | 35.15 -> **3.51 (-90.0%)** | 58.18 -> **7.77 (-86.6%)** | 25.07 -> **2.97 (-88.1%)** | 1,468.0 -> **1,434.0** | 42.6 -> **8.3 (-80.5%)** | 73 -> **16** | act 4/4, rustc 4/4, wait 36/6 | 0 / 0 / 0 |
| `polyglot_scale:cold_onboard` | 30 | 38.52 -> **6.72 (-82.5%)** | 106.59 -> **10.30 (-90.3%)** | 56.29 -> **4.37 (-92.2%)** | 1,888.9 -> **1,807.8** | 61.2 -> **8.8 (-85.6%)** | 103 -> **16** | act 4/4, rustc 4/4, wait 56/5 | 0 / 0 / 0 |

*\*Wall-clock variance under extreme shared-host load (`load1 = 325–536` on 14 CPUs during the 2-trial run): e.g., on `pnpm_scale:divergent_src_edit` (`w=30`), Trial 1 was `13.25 s -> 8.62 s (-34.9%)` with sys CPU `41.27 s -> 13.40 s (-67.5%)`, while Trial 2 experienced an external host stall (`29.53 s -> 53.67 s`) even as candidate sys CPU still dropped `58.09 s -> 39.01 s (-32.9%)` and total CPU dropped `89.19 s -> 71.60 s (-19.7%)`. CPU times, execution counts, rustc hit counts, and disk footprints are load-invariant.*

### 2. Sharing & Eligibility Verification Highlights

- **`pnpm_scale`**:
  - External SHA-512 npm tarball (`tiny@1.0.0`) HTTP server received exactly **1 request** across all 10, 20, and 30 simultaneous workspaces (`pnpm_workspace fetch` and `store-seed` executed **1×**).
  - On `after`, `pnpm_workspace install`, `build`, and `test` executed **1×** each (`6` total actions vs `33/63/93` on `before`).
  - On `divergent_src_edit`, `pnpm_workspace install` executed **0×** across all 30 workspaces while every workspace built and verified its own unique `ws-XX` output with zero cross-workspace contamination.
- **`cargo_scale:cold_divergent_rustc`**:
  - All 10/20/30 workspaces missed action cache on a fresh store with distinct `main.rs` binaries (`10/20/30` distinct SHA-256 digests verified by executing each binary).
  - Vendored `scale-math` and `scale-fmt` compiled **1× each** across all workspaces via `anneal-rustc-wrapper`: `18/18` (`w=10`), `38/38` (`w=20`), `58/58` (`w=30`) `rustc` cache hits (`5–6` live in-flight `peer_reuses` per round).
- **`scalable_dag` & `cargo_scale:cold_shared`**:
  - `command_test //:noncacheable_control` executed **10/10, 20/20, and 30/30** times (deterministic eligibility preserved).

---

## Verification & Replay

```sh
# 1. Targeted Rust unit & integration tests (offline, locked, -j2)
nix develop --command cargo test -p anneal-store --lib claims --offline --locked -j2
nix develop --command cargo test -p anneal-exec --lib --offline --locked -j2 -- \
  budget::tests scheduler::tests resources::tests rustc_cache::tests
nix develop --command cargo test -p anneal-exec \
  --test outcome_scale --test next_parallel --test scheduling_contention \
  --test resources_contention --test parallel_scheduler --test provenance \
  --test cache_completeness --offline --locked -j2
nix develop --command cargo test -p anneal-rules --lib pnpm_workspace --offline --locked -j2
nix develop --command cargo test -p anneal-analysis \
  --test pnpm_scripts --test pnpm_external_neutrality --offline --locked -j2

# 2. Harness unit tests
python3 -B -m unittest discover -s scripts/outcome-scale -v

# 3. Matched before/after 10/20/30 replay
nix develop --command python3 -B scripts/outcome-scale/run.py \
  --before target/outcomes/before/anneal \
  --after target/debug/anneal \
  --workers 10,20,30 --machine-jobs 4 --per-worker-jobs 2 --trials 2 \
  --scratch-dir target/outcomes/scale \
  --json-out docs/benchmarks/outcome-scale.json \
  --jsonl-out docs/benchmarks/outcome-scale.jsonl
```

---

## Caveats & Boundaries

1. **Shared loaded host**: Benchmarks ran on a 14-CPU macOS arm64 host under concurrent sibling workloads (`1-min load average 325–536`). Wall-clock medians on fast (`< 5 s`) or CPU-bound divergent suites reflect host scheduling jitter; alternating trial order plus load-invariant metrics (`cpu_total_s`, `cpu_sys_s`, execution counts, `rustc` hits, disk footprint, lease bounds) establish the real scaling improvements.
2. **Debug binaries**: Both `before` (`target/outcomes/before/anneal`) and `after` (`target/debug/anneal`) were matched unoptimized debug builds; absolute timings are slower than release builds while relative coalescing and syscall reductions carry over.
3. **macOS non-vendored Cargo crates**: On macOS (non-fixed sandbox root), `anneal-rustc-wrapper` intentionally normalizes paths for `vendor/` crates (and Linux `/work` crates) while keeping workspace-local crates live-sandbox scoped for `CARGO_MANIFEST_DIR` soundness; `cargo_scale:cold_divergent_rustc` therefore exercises cross-workspace compiler sharing through two vendored crates (`scale-math`, `scale-fmt`).
4. **Non-deterministic `pnpm_workspace` targets**: Targets declaring zero `deterministic = True` scripts deliberately remain checkout-scoped (`"private-install-v1"`) to preserve existing per-checkout mutable-install semantics tested in `pnpm_scripts` and `pnpm_external_neutrality`.
