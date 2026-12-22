# Cost of verified warm cache hits

The optimized build cut median wall time for the 1,280-file tree by
**30% on macOS release** and **33% on Linux debug** with one worker.
Six workers sharing a store finished 18% and 31% sooner, respectively.
Both versions [verify SHA-256 on use](../cas-integrity.md).

Three output names sharing one content address took 32% less wall time on
macOS release and 41% less on Linux debug with one worker. Repeated hashes
were removed within a single lookup. CPU time also fell by over 40% for
that workload.

Two limits matter for capacity planning.

- **Tree verification spends more CPU on macOS.** In the release run,
  aggregate CPU time rose 31% with one worker and 26% with six. The Linux
  repeat used 4% and 19% less CPU, respectively. The implementation limits
  verification to two additional helpers per process, including nested
  directory and package checks. Independent CLI processes each get that
  budget. A focused macOS test with one helper instead of two increased
  elapsed time and saved little aggregate CPU with six callers, so the
  two-helper cap remains.
- **Distinct large files still require a full scan.** In the longer Linux
  run, wall time rose 1% with one worker and 3% with six. The first run
  showed a 5% increase with one worker. The macOS release medians improved,
  but CPU time barely changed on the busy host. These runs do not establish
  a general speedup for unique large blobs.

The [17 fault probes](#corruption-checks) all recovered in place.

## What was measured

[compare_hits.py](../../scripts/bench-integrity/compare_hits.py) runs the full
CLI, including startup, analysis and the local cache lookup. It alternates
baseline-first and candidate-first rounds. Each binary has a separate fresh
store shared by its worker workspaces. All timed builds require zero executed
actions and the expected number of local hits. The harness checks the actual
SHA-256 of all declared outputs, upstream products, manifests and member blobs
against cold controls before and after timing.

- **Tree** has a 1,024-file input tree and a 256-file output tree.
- **Shared blob** has three output names for one 24 MiB blob in one action.
  Each lookup can hash it once. Six workers still perform six independent
  verifications.
- **Distinct blobs** has two upstream 24 MiB files and one distinct 24 MiB
  result, plus a small manifest. Every build must hash all three files.

Values are medians. Wall time covers the complete batch. CPU time sums user
and system time reported by `wait4` for all workers in that batch. A faster
round means the candidate finished sooner than the baseline in that pair.
The percentages use unrounded medians. Each JSON file includes the raw
measurements and both executable hashes.

The macOS host was busy with other compute jobs. The Linux tests ran in an
arm64 Docker VM on the same machine. Compare binaries within a run. These
figures describe warm local hits and do not predict cold builds, edits or
network latency. The [earlier study](integrity.md) used a baseline without
default verification, so subtracting its numbers from these would mix
different comparisons.

### macOS arm64 release

[12 rounds and cold control digests](preflight.zip "ZIP member verification-macos-release.json") · 14 logical CPUs · one-minute load average 46.97 at start

| Workers | Workload | Wall ms, before → after | Wall change | Faster rounds | CPU ms, before → after |
| ---: | --- | ---: | ---: | ---: | ---: |
| 1 | Shared blob | 71.2 → 48.1 | -32.4% | 12/12 | 58.3 → 33.2 |
| 1 | Distinct blobs | 71.0 → 57.5 | -19.0% | 9/12 | 62.0 → 59.3 |
| 1 | Tree | 68.3 → 47.5 | -30.4% | 12/12 | 59.6 → 77.9 |
| 6 | Shared blob | 108.0 → 77.8 | -28.0% | 12/12 | 347.3 → 198.6 |
| 6 | Distinct blobs | 108.1 → 97.3 | -10.0% | 10/12 | 368.3 → 363.3 |
| 6 | Tree | 159.2 → 131.2 | -17.6% | 11/12 | 530.5 → 670.6 |

### macOS arm64 debug

[12 rounds and cold control digests](preflight.zip "ZIP member verification-macos-debug.json") · 14 logical CPUs · one-minute load average 45.16 at start

| Workers | Workload | Wall ms, before → after | Wall change | Faster rounds | CPU ms, before → after |
| ---: | --- | ---: | ---: | ---: | ---: |
| 1 | Shared blob | 77.2 → 53.7 | -30.4% | 11/12 | 61.8 → 36.4 |
| 1 | Distinct blobs | 75.0 → 69.3 | -7.6% | 5/12 | 65.8 → 66.5 |
| 1 | Tree | 98.2 → 76.3 | -22.3% | 11/12 | 72.9 → 79.5 |
| 6 | Shared blob | 114.9 → 84.0 | -26.9% | 12/12 | 379.8 → 218.4 |
| 6 | Distinct blobs | 115.0 → 111.4 | -3.1% | 8/12 | 386.1 → 387.0 |
| 6 | Tree | 240.1 → 158.0 | -34.2% | 11/12 | 576.3 → 704.5 |

### Linux arm64 debug, repeat

[20 rounds and cold control digests](preflight.zip "ZIP member verification-linux-repeat.json") · 8 logical CPUs · one-minute load average 0.94 at start

| Workers | Workload | Wall ms, before → after | Wall change | Faster rounds | CPU ms, before → after |
| ---: | --- | ---: | ---: | ---: | ---: |
| 1 | Shared blob | 54.4 → 32.4 | -40.5% | 20/20 | 53.1 → 31.2 |
| 1 | Distinct blobs | 41.9 → 42.4 | +1.1% | 8/20 | 52.1 → 53.5 |
| 1 | Tree | 43.1 → 29.1 | -32.5% | 19/20 | 41.9 → 40.2 |
| 6 | Shared blob | 61.6 → 37.5 | -39.2% | 20/20 | 303.7 → 154.5 |
| 6 | Distinct blobs | 66.5 → 68.3 | +2.7% | 10/20 | 336.0 → 344.4 |
| 6 | Tree | 51.5 → 35.8 | -30.5% | 20/20 | 215.4 → 173.6 |

### Linux arm64 debug, initial

[10 rounds and cold control digests](preflight.zip "ZIP member verification-linux-debug.json") · 8 logical CPUs · one-minute load average 3.11 at start

| Workers | Workload | Wall ms, before → after | Wall change | Faster rounds | CPU ms, before → after |
| ---: | --- | ---: | ---: | ---: | ---: |
| 1 | Shared blob | 54.2 → 34.9 | -35.6% | 10/10 | 52.6 → 33.7 |
| 1 | Distinct blobs | 49.3 → 51.7 | +4.8% | 1/10 | 62.2 → 64.2 |
| 1 | Tree | 45.8 → 31.5 | -31.2% | 10/10 | 44.3 → 44.3 |
| 6 | Shared blob | 69.7 → 38.0 | -45.6% | 10/10 | 319.1 → 156.9 |
| 6 | Distinct blobs | 72.7 → 72.4 | -0.4% | 4/10 | 341.8 → 359.7 |
| 6 | Tree | 56.6 → 41.0 | -27.6% | 9/10 | 235.6 → 192.5 |

## Corruption checks

The [release recovery records](preflight.zip "ZIP member verification-recovery.json") identify the same
macOS candidate by SHA-256. Using the existing integrity harness, the run
built eight fresh controls, injected size-preserving byte flips, and verified
**17 of 17** repairs in place. Five faults each ran under default,
`--local-assurance validated` and `--cache-sample-percent 100`. These covered
large inputs and outputs, tree input and output members, and a tree manifest.
The last two probes raced three consumers against one corrupted blob in
default and validated modes. No worker received a corrupted hit.

## Reproduction

Build both versions with the same toolchain and profile. Keep each
`anneal-rustc-wrapper` next to its matching `anneal`. Set `BEFORE` and `AFTER`
to the respective CLI paths. Use the previous hash-verifying version as
the baseline.

```sh
nix develop --command cargo build --locked --release -p anneal-cli -p anneal-rustc-wrapper
nix develop --command python3 -B scripts/bench-integrity/compare_hits.py \
  --baseline "$BEFORE" --candidate "$AFTER" --workers 1 6 --rounds 12 \
  --json-out target/verification.json
```

For debug measurements omit `--release`. The Linux runs used 10 and 20
rounds. To repeat the recovery probes as part of the broader integrity suite,
use the original workload sizes and a maximum of three workers.

```sh
nix develop --command python3 -B scripts/bench-integrity/run.py \
  --baseline "$BEFORE" --candidate "$AFTER" --require-candidate-flags \
  --workers 1,3 --single-rounds 1 --concurrency-rounds 1 \
  --sample-rounds 1 --sample-percents 100 \
  --jsonl target/recovery.jsonl --summary-json target/recovery-summary.json \
  --report-md target/recovery.md
```
