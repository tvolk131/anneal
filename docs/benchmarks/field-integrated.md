# Integrated release measurements

We compared macOS arm64 release binaries on a shared 14-CPU machine, using
the same pinned development environment. The frozen baseline SHA-256 starts
with `ebbbd545bff9deca` and the candidate with `775f632ec18b5a39`. The
Rust wrapper was byte-identical. Concurrent builds and other workloads
pushed one-minute load averages into the hundreds. Wall times below are
observations from this machine, unsuitable as performance thresholds.

## Focused changes in generated workspaces

The [profiler](../../scripts/field-performance/profile.py) alternated release
order over two rounds. Each round used a private store, a fresh run, a
repeat, a repeat with a receipt, two edits, an injected failure and recovery.
All 16 failure/recovery sequences behaved as expected. The working directory
was removed after each trial. [Summary](field.zip "ZIP member field-integrated-performance.json")
and [112 observations](field-integrated-performance.jsonl) include CPU and
action timing data.

| Workload | Native edit (ms) | Before (ms) | After (ms) | Input staging, before → after (ms) |
|---|---:|---:|---:|---:|
| Node, 360 modules | 347 | 1,213 | 801 | 257 → 48 |
| Python, 360 modules | 173 | 1,100 | 653 | 464 → 116 |
| Cargo, 12 crates | 429 | 2,288 | 2,224 | 135 → 31 |
| Generic, 480 inputs | 66 | 1,141 | 594 | 634 → 72 |

Values are medians. Native controls ran twice on separate copies, with
different work and isolation. Anneal ran four focused edits per release
except Cargo, where only the second edit per round used an existing quick
checkpoint. Cargo's native command was `cargo test --offline -p app --lib`.
Anneal used `verify --quick` for that comparison. Input staging is summed
across actions, so it cannot be subtracted directly from wall time.

Verified staging took less time in every workload. That translated into
substantial differences for the many-file Node, Python and generic edits.
Fresh Node verification increased from 3.42 s to 3.94 s. Cargo repeat
verification rose from 153 ms to 328 ms. These effects warrant different
follow-ups from the edit path.

A [second Cargo run](field.zip "ZIP member field-repeat-rust.json") with [three rounds](field-repeat-rust.jsonl)
and three edits per round measured the six warm edits at 1,929 ms before
and 1,968 ms after. The direction reversed. A Rust edit speedup is
unproven. Repeat verification again took longer, 154 ms versus 222 ms.

We then isolated steady-state reuse with [20 alternating pairs](field.zip "ZIP member field-cached-rust.json")
of `verify --full --json` in two already warm workspaces. After two excluded
warmup pairs, all 40 invocations reused all 16 actions. Median wall time
was 153.5 ms before and 141.5 ms after, with median CPU time of 95.7 and
88.4 ms respectively. The slowdown from the small repeat samples did not
persist. The isolated check uses JSON in place of verbose output and does
not time the first repeat after a fresh build.

## Four and six worktrees

The [candidate summary](field.zip "ZIP member field-integrated-productivity.json") and
[phase records](field-integrated-productivity.jsonl) cover two trials per
configuration. The shared-store runs used a generated polyglot workload
with simultaneous changes, passing and failing checks, artifact comparison,
handoff, recovery and reversion. All eight candidate trials passed the checks
for expected results, output isolation and resource cleanup. During handoff,
two workspace-specific pnpm actions may execute again. The checker requires
reuse of the other cacheable actions and equality with the peer archive.

| Workers | Shared store (s) | Shared store with four machine slots (s) |
|---|---:|---:|
| 4 | 19.65 | 28.18 |
| 6 | 20.33 | 34.69 |

A machine cap limited concurrency and cost elapsed time here. These runs
measure synchronized scripted tasks. They do not establish a change in
human productivity.

The independent-branch benchmark uses eight actions with a 180 ms delay
and one combining action. Four workers executed 36 actions with private
stores and nine with a shared store. With one job per worker, the shared
median moved from [2.09 s](field.zip "ZIP member field-productivity-before.json") to 0.88 s.
With two jobs it moved from 1.14 s to 0.66 s. Equal-priority ready actions
can now start in different orders across processes, while critical path
and fan-out still take precedence. This test isolates scheduling under
contention. The same ratio should not be applied to a whole repository.

## Replay

Build and save each release with its sibling wrapper. Run these commands
from a Nix development shell with a toolchain manifest.

```sh
before=target/field/before/anneal
after=target/field/after/anneal
python3 -B scripts/field-performance/profile.py --before "$before" --after "$after" \
  --rounds 2 --edit-iters 2 --summary-out /tmp/performance.json --jsonl-out /tmp/performance.jsonl
python3 -B scripts/field-performance/profile.py --before "$before" --after "$after" \
  --ecosystems rust --rounds 3 --edit-iters 3 --summary-out /tmp/rust.json --jsonl-out /tmp/rust.jsonl
python3 -B scripts/field-performance/repeat.py --before "$before" --after "$after" --out /tmp/repeat.json
python3 -B scripts/field-productivity/run.py --binary "$after" --label after-release \
  --trials 2 --workers 4,6 --arms shared,shared-budget \
  --json-out /tmp/productivity.json --jsonl-out /tmp/productivity.jsonl
```
