# Wave Scheduling & Multi-Worktree Contention Benchmark

Evidence, root causes, implementation summary, and offline replay instructions for shared scheduling under 10 and 20 concurrent worktrees.

## Summary of Evidenced Bottlenecks & Fixes

### 1. Permit Queueing Fairness Collapse & Multi-Slot Handoff Convoy (`crates/anneal-exec/src/budget.rs`)

- **Stall-fallback FIFO collapse (>120 ms actions)**: `Pool::acquire_with_probe` previously armed `allow_stall_fallback` whenever `active_sig` did not change for `STALL_FALLBACK_WINDOW` (120 ms), even when **all slots were actively occupied** (`live_active >= effective_count`). Any realistic action longer than 120 ms caused all queued waiters to break FIFO simultaneously, probe every slot lock, and allow latecomers to jump ahead of older waiters.
  - **Fix**: Only arm and advance the stall timer when a slot actually appears unoccupied (`live_active < effective_count`) and waiters are ahead; reset it whenever all slots are busy or `(active_sig, head_waiter_key)` changes; stagger fallback by queue rank (`120 ms + 25 ms * (ahead - 1).min(8)`) so the immediate successor recovers a `SIGSTOP`ped head waiter cleanly without a queue-wide stampede.
- **Serialized multi-slot handoff convoy**: After a waiter experienced contention once (`contended = true`), the `!contended` guard permanently disabled `live_active + ahead < effective_count`. When multiple slots freed together, waiters #1..#k slept up to 25 ms each in a daisy chain waiting for waiter #0 to wake (up to 8 ms), acquire, and rewrite its file before the next waiter would even try. Furthermore, `delay` was never reset when a waiter advanced toward the head.
  - **Fix**: Remove the `!contended` guard on `live_active + ahead < effective_count` (preserving strict FIFO because `ahead` waiters still leave a free slot for rank `ahead`), conservatively account for live records caught mid-write using filename order keys, reset `delay` on rank advancement or visible free slots, and tighten front-wave polling (`2 ms` head, `4 ms` front wave `< effective_count`, `500 µs` immediate re-probe when a free slot is visible).
- **Per-poll O(N²) metadata, JSON DOM, and pressure-probe overhead**: Every poll iteration of every waiter re-ran `host_memory_pressure()` + `statvfs`, swept other-pool and `.tmp.*` files, opened and closed `claims/<slot>` files with `create_dir_all`, heap-allocated `Vec` buffers with 2 `read()` calls, and parsed full `serde_json::Value` trees.
  - **Fix**: Reuse open slot claim descriptors (`SlotClaim`) across retries (1 `flock` syscall per probe) and probe slots absent from `active_slots_mask` first; throttle `pressure_probe()` refreshes to 250 ms and auxiliary other-pool/`.tmp.*` sweeps to 1 s (while still sweeping own-pool dead records immediately); read records into a 512 B stack buffer with `O_NOFOLLOW | O_NONBLOCK` on Unix and parse queue fields without allocating a `serde_json::Value` DOM; format padded JSON records directly without intermediate `serde_json::Value` allocation.

### 2. Post-Publication Waiter Serialization Cascade (`crates/anneal-store/src/claims.rs`)

- **O(N) peer wakeup cascade on cold duplicate contention**: When 10–20 worktrees raced on the same cold deterministic action, waiters polled `try_lock()` up to every 10 ms. Once the producer published and unlocked `claims/<key>`, each remaining waiter acquired the **exclusive** `flock` one by one and held it across its own cache lookup and SHA-256 output verification, creating a linear wakeup spread (53.5 ms at 10 workers, 125.2 ms at 20 workers). Also, `timeout == Duration::ZERO` could perform a redundant sleep/retry if `start.elapsed()` was still zero, and `create_dir_all` ran on every call.
  - **Fix**: Capture the initial metadata stamp of the atomic action-cache target (`store/actions/<shard>/<key>`) when entering a contended wait (`timeout > 0`). If a fresh atomic action record appears (stamp changes from initial) while waiting, wake immediately without re-locking `claims/<key>` so all peers verify and hit the cache in parallel; preserve exact single-successor takeover on producer crash/failure (when no action record is published) and preserve blocking when an older entry already existed prior to waiting. Cap poll backoff at 4 ms, short-circuit `timeout.is_zero()`, and avoid `create_dir_all` unless `open` returns `NotFound`.

### 3. Host Pressure Telemetry & DAG Scheduler Overhead (`crates/anneal-exec/src/{resources,scheduler}.rs`)

- `resources.rs`: Avoid the unused `hw.memsize` sysctl inside `host_memory_pressure()` on macOS.
- `scheduler.rs`: Resolve downstream outputs directly from `st.results` via `edges.by_name` (removing the duplicate `produced` map and per-lookup `String` allocations under `SchedState` mutex) and avoid waking idle workers with `notify_all()` when 0 or 1 ready tasks are available.

## Release comparison on macOS arm64

Each cell reports the median of three rounds, in milliseconds. Both runs reported memory pressure. The largest wall time gain was 9% in the 10-worker burst. Twenty workers finishing the same action saw little change in wall time. Some worker tail latencies rose, especially during the 20-worker burst. The fairness workload showed essentially flat wall time. These data do not establish a general throughput win.

| Workload | Workers | Slots | Wall before → after | Worker p99 before → after | Finish spread before → after | Executions per round |
|---|---:|---:|---:|---:|---:|---:|
| unique_burst | 10 | 4 | 652.9 → 594.7 | 581.2 → 567.2 | 220.2 → 204.0 | 20 |
| unique_burst | 20 | 4 | 1134.3 → 1112.0 | 958.1 → 1005.9 | 722.7 → 516.6 | 40 |
| unique_fairness | 10 | 2 | 1276.9 → 1292.9 | 1140.0 → 1194.0 | 974.3 → 1012.1 | 10 |
| unique_fairness | 20 | 2 | 2567.0 → 2566.7 | 2344.7 → 2350.0 | 2278.8 → 2266.7 | 20 |
| duplicate_shared | 10 | 4 | 315.4 → 299.2 | 294.4 → 269.4 | 53.9 → 35.3 | 1 |
| duplicate_shared | 20 | 4 | 343.7 → 345.1 | 316.9 → 301.8 | 71.4 → 69.1 | 1 |
| mixed_dag | 10 | 4 | 899.9 → 865.1 | 869.6 → 839.9 | 457.2 → 426.8 | 11 |
| mixed_dag | 20 | 4 | 1404.2 → 1370.4 | 1364.5 → 1282.2 | 979.5 → 894.5 | 21 |

All 48 rounds executed exactly the expected number of actions. There were zero failed workers, output mismatches or leaked resources. The shared action ran once in each duplicate round. Completion order includes process startup and teardown, so the dedicated queue tests check FIFO separately.

[Baseline](history.zip "ZIP member wave-scheduling-release-before.json") and [candidate](history.zip "ZIP member wave-scheduling-release-after.json") include executable digests. Earlier exploratory [baseline](history.zip "ZIP member wave-scheduling-before-release.json") and [debug](history.zip "ZIP member wave-scheduling-release-after.json") runs used different build profiles and are excluded from this comparison.

## Linux arm64 release comparison

Two rounds per cell in the Linux sandbox container produced 32 correct runs. All duplicate rounds executed the shared action exactly once. The [baseline](history.zip "ZIP member wave-scheduling-linux-before.json") and [candidate](history.zip "ZIP member wave-scheduling-release-after.json") ran in separate batches at different host loads. These results are directional and have higher uncertainty than the macOS comparison.

| Workload | Workers | Wall ms before → after | Worker p99 ms before → after |
|---|---:|---:|---:|
| unique_burst | 10 | 545.6 → 473.1 | 517.2 → 452.9 |
| unique_burst | 20 | 1061.8 → 934.9 | 1000.5 → 876.5 |
| unique_fairness | 10 | 1204.6 → 1094.5 | 1085.0 → 994.1 |
| unique_fairness | 20 | 2473.9 → 2131.6 | 2230.7 → 1943.3 |
| duplicate_shared | 10 | 286.5 → 198.6 | 256.2 → 194.0 |
| duplicate_shared | 20 | 352.7 → 242.3 | 313.3 → 233.6 |
| mixed_dag | 10 | 838.1 → 720.3 | 815.7 → 704.8 |
| mixed_dag | 20 | 1473.9 → 1089.5 | 1448.1 → 1073.2 |

## Verification & Replay Instructions

### Unit and Integration Tests

```sh
nix develop --command cargo test -p anneal-store --lib claims --offline --locked -j2
nix develop --command cargo test -p anneal-exec --lib --offline --locked -j2
nix develop --command cargo test -p anneal-exec --test resources_contention --test parallel_scheduler --test scheduling_contention --offline --locked -j2
python3 -m unittest scripts/bench-scheduling/test_bench_scheduling.py
```

### Offline Contention Benchmark Replay (macOS or Linux)

Each scenario creates a bounded temporary directory (<15 MiB peak) and cleans it up immediately after the round.

```sh
# Frozen baseline release binary
python3 scripts/bench-scheduling/run.py \
  --binary target/wave/before/anneal \
  --label before-release \
  --workers 10,20 \
  --machine-jobs 4 \
  --rounds 3 \
  --json-out docs/benchmarks/wave-scheduling-release-before.json

# Candidate release binary
python3 scripts/bench-scheduling/run.py \
  --binary target/wave/after/anneal \
  --label after-release \
  --workers 10,20 \
  --machine-jobs 4 \
  --rounds 3 \
  --json-out docs/benchmarks/wave-scheduling-release-after.json
```

## Remaining questions

A producer waiting longer than the ten-second claim timeout can still cause duplicate work. Independent worktrees also break equal-priority ties in the same order. A wider shared graph with few jobs per worktree would help measure whether this leaves available slots idle.
