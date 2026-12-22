# Worktree churn, interruption and recovery

A bounded, reproducible soak of the real `anneal` CLI. Many disposable workspaces share one store
in an isolated temporary root with an explicit scratch cap. Measured 2026-12-16 on Darwin arm64
(macOS Seatbelt `loud-best-effort`) with `target/wave/before/anneal` (sha256 prefix
`82a30933de2436a5`, 23,450,048 bytes) inside `nix develop`. The failure records below preserve the original baseline.

## Cargo recovery after a hard kill

The original build sometimes removed a warm directory while Cargo was still
using it. The CLI placed Cargo in a separate process group. Killing the CLI
could release its workspace lock before Cargo exited. The next build then
failed with `Current directory is invalid` or `Directory not empty`. A second
attempt could succeed. The baseline reproduced six first-attempt failures in
26 landed SIGKILLs across four batches. See the [kill trace](history.zip "ZIP member wave-soak-cargo-kill-repro.jsonl")
and [failed smoke run](history.zip "ZIP member wave-soak-smoke.json").

On macOS, sealed Cargo writers now keep a shared lock through their empty
standard input. Recovery checks for outstanding writers before clearing the
workspace. The [debug replay](history.zip "ZIP member wave-soak-macos-debug-kill.jsonl") saw an active
writer after 17 of 20 kills. All 20 first rebuilds succeeded. A missed signal
is recorded separately. A replay with zero landed signals exits 2.

The release build recovered on the first attempt after all 20
[landed SIGKILLs](history.zip "ZIP member wave-soak-macos-release-kill.jsonl") and all 12
[landed SIGTERMs](history.zip "ZIP member wave-soak-macos-release-term.jsonl"). Four requests for
each signal came too late and were excluded from those counts. The lock
was still held after 19 hard kills and no graceful terminations. The
[macOS smoke run](history.zip "ZIP member wave-soak-macos-candidate.json") includes Cargo cycles.

The [Linux smoke run](history.zip "ZIP member wave-soak-linux-smoke.json") also passed. Both peer Cargo
builds there reused the library. The macOS baseline reused zero of ten peer
libraries in its long run. The macOS library bytes differed between workspace
paths and triggered quarantine. `--strict-cargo-peer` gates this separately.
See [retention](../retention.md) for the recovery protocol and its limits.

## Original macOS baseline evidence

| Run | Seed | Wall | Cycles | Interrupts (TERM/KILL) | Auto / explicit GC | Store peak → after cleanup | Root disk peak | Result |
|---|---|---|---|---|---|---|---|---|
| long (`wave-soak-long.json`) | 2 | 54.6 s | 40 + 10 Cargo | 24 / 25 | 4 / 5 + final | 3.45 MB → 0 B | 3.7 MB | pass |
| smoke seeds 2–5, 7–9 | 2–9 | 6.9–8.3 s | 6 + 2 Cargo | 3–7 / 0–5 | 1 / 1 + final | ~0.25 MB → 0 B | ≤0.47 MB | pass |
| smoke seed 6 (`wave-soak-failure-seed6.json`) | 6 | 6.7 s | 6 | 4 / 2 | 1 / 1 | 0.33 MB → 0 B | 0.58 MB | **fail**: Cargo after SIGTERM |
| smoke seed 1 (`wave-soak-smoke.json`) | 1 | 5.7 s | 6 | — | — | — | — | **fail**: Cargo after SIGKILL |

Long-run details (`wave-soak-long.json`):

- **Latency:** median fresh genrule build 0.14 s, warm peer hit 0.057 s and recovery 0.21 s. Tiny
  Cargo builds took 0.35–0.73 s fresh, with same-workspace hits of 0.04–0.21 s.
- **Disk growth:** the store oscillated between 1.3 MB and 4.0 MB logical, with no upward trend
  between GC passes. Explicit `cache gc --max-bytes 1M` always brought it to 812,794 B, under the
  budget, removing 15–22 actions and 41–46 blobs each time. The final `--max-bytes 0 --prune-warm`
  pass took it to 0 logical bytes (544 KB on disk is directory structure).
- **Automatic GC:** with `ANNEAL_AUTO_GC_MAX_BYTES=1M` and simulated aging (below), every pass wrote
  `.last-auto-gc` and reduced the store from 2.6–3.5 MB to 0.81 MB, within budget. A rebuild of the
  previous cycle's inputs re-executed after one pass and hit after the other three; both outcomes
  had correct bytes. LRU eviction legitimately keeps recent entries.
- **Claims:** claim files peaked at 18 and stayed bounded, since idle claims are removed by GC.
  Locked claims after every recovery: 0.
- **Debris:** a SIGKILL left one sandbox directory per kill in 21 of 25 cases, and the next build in
  that workspace removed every one. No `*.tmp`, `*.partial` or `tmp*` entries ever appeared in the
  store.
- **Final cleanup:** the store still accepted work after cleanup: the rebuild executed and produced
  correct bytes. `root_removed: true`.

## What one cycle does

Each cycle's inputs, signal choice and Cargo kill delay are derived only from `(seed, cycle)`.

1. **Fresh:** a new workspace A builds `//pkg:gen`. The harness checks there was exactly one
   execution and that the output digest and size equal `sha256(upper(token + payload))`, computed
   independently in Python.
2. **Warm:** a new workspace B with identical inputs must get one local hit, zero executions and
   the same digest.
3. **Interrupt:** `//pkg:slow` is started in A, in its own session, with `--machine-jobs 1`. Once
   its sandbox writes a ready marker, the harness sends SIGTERM to the anneal pid or SIGKILL to the
   harness-owned process group. It checks the exit code, the exit latency and that the group is
   empty, and records claims, locks and sandboxes.
4. **Recovery:** A rebuilds under `--machine-jobs 1 --jobs 1`. The bytes must be correct and no
   claim may stay locked. B's warm hit must still work afterwards.
5. **Cargo** (every N cycles): a tiny offline crate with a seeded constant, a committed
   `Cargo.lock` and no dependencies is built under the same budgets. The build is optionally
   SIGTERM- or SIGKILL-interrupted after a seeded 0.15–0.45 s delay, then recovered. The harness
   checks the same-workspace warm hit and digest and records peer-workspace reuse.
6. **GC** (every M cycles, alternating):
   - **Automatic:** the harness backdates its own store's actions, snapshots, objects and stamp by
     2 days, then runs a build with `ANNEAL_AUTO_GC_MAX_BYTES`. It checks the stamp, the budget
     (allowing slack for the just-built entry, which is protected for 24 h) and the rebuild of an
     evicted cycle.
   - **Explicit:** `cache gc --dry-run` then `cache gc --max-bytes B`. The logical store size
     (objects, actions and snapshots) must be at most B + 2 KiB.
7. **Teardown and measurement:** both workspaces are removed. The harness measures store logical
   and disk bytes, root disk bytes and claim files, and aborts if the root exceeds the scratch cap.

The final phase scans debris, runs `cache gc --max-bytes 0 --prune-warm`, rescans, rebuilds once to
show further progress, checks that no harness process group is alive and removes the root.

## Integration commands

```sh
# Offline stdlib unit tests (no binary, no network):
python3 -m unittest scripts/soak/test_soak.py

# CI smoke (~20 s including the nix shell; 256 MiB cap):
nix develop --command python3 scripts/soak/soak.py \
  --anneal target/wave/after/anneal --mode smoke --seed 1 --json-out soak-smoke.json

# Longer local soak (~1 min at defaults; cap ≤ 1 GiB is enforced):
nix develop --command python3 scripts/soak/soak.py \
  --anneal target/wave/after/anneal --mode long --seed 2

# Focused Cargo kill/recovery repro (exit 1 if any first recovery failed):
nix develop --command python3 scripts/soak/repro_cargo_kill.py \
  --anneal target/wave/after/anneal --iterations 12 --signal SIGKILL
```

The harness exits 0 only when there are no failures, and prints a compact summary on stdout.
`--json-out` writes the full sanitized report (schema `anneal-soak-v1`). In that report, the root
becomes `<root>`, the binary path becomes `<anneal>`, `$HOME` becomes `~` and the user name becomes
`<user>`. Only the binary's sha256 prefix and size, OS, arch and Python version are kept. Other
options are `--parent DIR` to place the temporary root and `--keep` to retain it for inspection.

The CI smoke test includes the Cargo cycles on macOS and Linux. The longer
run and the focused kill replay can be run independently.

## Safety bounds

- All writes and removals are under a fresh `mkdtemp` root. `Soak.remove` refuses the root itself
  and anything outside it, which a unit test covers. `TMPDIR` for anneal is `<root>/tmp`.
- The scratch cap is checked after every cycle, with a hard ceiling of 1 GiB that config validation
  rejects above. The observed peak was 3.7 MB.
- Signals target only processes the harness spawned with `start_new_session=True`. SIGKILL goes to
  that session's process group. Every group still alive is killed in `finally`.
- Inherited `ANNEAL_*` store, budget, retention and remote-cache variables are stripped, and the
  store is passed via `--store-dir`. There is no network: Cargo is offline with no dependencies.
- No load generation and no memory or disk pressure beyond the payload (32 KiB smoke, 256 KiB
  long).

## Limitations

- **Platform coverage.** The long soak and focused signal sweeps ran on macOS with
  best-effort Seatbelt. The [Linux arm64 smoke run](history.zip "ZIP member wave-soak-linux-smoke.json") used
  the sandbox container. Its shorter duration limits conclusions about Linux retention.
- **Simulated aging.** Automatic GC is gated by a daily stamp and a 24 h root and blob protection,
  so the harness backdates mtimes in its own store. This tests the eviction path, not real clock
  passage or concurrent auto-GC contention, which `scripts/stress-worktrees.py` covers.
- **Sequential workspaces.** The soak tests longevity, churn and recovery, not concurrency. A
  concurrent shared-budget saturation check belongs in `stress-worktrees.py`.
- **Machine budget.** `--machine-jobs 1` is applied, but the harness does not count concurrent
  slot holders.
- **Byte accounting.** Store bytes are logical sizes of `objects/`, `actions/` and `snapshots/`.
  Disk bytes (`st_blocks`) are reported separately and include directory overhead.
- **SIGTERM latency.** This is measured only for a `sleep`-based genrule and a tiny crate. Long
  compiler or test children were not covered.
- **Explicit GC slack.** The explicit budget check allows 2 KiB of slack. The automatic check allows
  2 × payload + 16 KiB, because the build that triggers GC creates a protected entry.
- **Cargo kill timing.** The Cargo interrupt delay is seeded but wall-clock based, so whether a kill
  lands mid-compile varies by machine. The repro script sweeps 0.15–0.43 s.
