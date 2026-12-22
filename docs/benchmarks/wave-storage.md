# Storage verification and garbage collection

The change shares a directory lookup within one manifest verification. No
file hash is reused across calls. The [batch implementation](../../crates/anneal-cas/src/batch.rs)
checks the identity of the open objects directory before and after a batch of
four or more digests. Each address still gets a fresh symlink-refusing open,
regular-file check and SHA-256 read to EOF. Missing or corrupt bytes cause a
miss. Structural errors propagate. Strict preflight reports the first failure
in manifest order, including when two helper threads participate.

## Verified local hits

[macOS arm64](history.zip "ZIP member wave-storage-macos.json") and [Linux arm64](history.zip "ZIP member wave-storage-linux.json")
ran 12 alternating pairs per workload and worker count. Each release build
used its own fresh store. The [harness](../../scripts/bench-integrity/compare_hits.py)
required zero executions and all expected hits. It verified the actual
file and tree content against cold digests before and after timing.

The macOS baseline was the release just before batching. The Linux baseline
also predates the Rust checkpoint worker cap and audit descriptor change.
Neither path participates in these genrule cache hits. All measurements
include CLI startup on a shared machine. Values are medians in milliseconds.
CPU is the sum across all clients in one round.

| Platform | Workers | Workload | Wall before → after | CPU before → after |
|---|---:|---|---:|---:|
| macOS | 1 | Shared blob | 56.12 → 49.34 | 39.03 → 38.22 |
| macOS | 1 | Distinct blobs | 72.81 → 79.72 | 71.56 → 68.43 |
| macOS | 1 | Tree | 56.26 → 59.72 | 79.84 → 79.08 |
| macOS | 6 | Shared blob | 69.53 → 65.39 | 215.90 → 218.59 |
| macOS | 6 | Distinct blobs | 99.55 → 88.79 | 405.44 → 389.75 |
| macOS | 6 | Tree | 123.67 → 125.17 | 777.90 → 749.86 |
| Linux | 1 | Shared blob | 24.92 → 25.51 | 23.76 → 24.32 |
| Linux | 1 | Distinct blobs | 37.77 → 41.58 | 50.20 → 55.02 |
| Linux | 1 | Tree | 16.35 → 15.66 | 24.95 → 21.79 |
| Linux | 6 | Shared blob | 35.07 → 34.43 | 143.07 → 136.51 |
| Linux | 6 | Distinct blobs | 63.23 → 63.99 | 335.21 → 330.02 |
| Linux | 6 | Tree | 30.29 → 31.01 | 137.46 → 130.34 |

Tree CPU fell 13% and 5% in the one- and six-client Linux runs. The
corresponding macOS reductions were 1% and 4%. Tree wall time rose slightly
in three of the four cells. The ordinary large-blob and shared-blob controls
also varied considerably. There is no consistent end-to-end latency win.

A [20-round macOS repeat](history.zip "ZIP member wave-storage-macos-repeat.json") measured one-client tree
wall time of 69.10 → 65.85 ms and six-client time of 125.28 → 122.85 ms. CPU fell
from 93.34 to 89.70 ms and 861.12 to 856.06 ms. The direction of the wall-time
difference changed between runs.

## Integrity after faults

The [macOS recovery run](history.zip "ZIP member wave-storage-recovery.json") built eight clean controls
using the same candidate. All 17 byte-flip probes recovered in place on the
first attempt. None served damaged bytes as a hit. The suite covers regular
blobs, manifests, tree members, strict validation, sampling and three clients
racing to recover one result. The [earlier integrity report](verification-cost.md#corruption-checks)
describes how to reproduce these probes with the full harness.

## Garbage collection

The collector now identifies abandoned writes as part of the blob inventory.
It still waits until after marking to remove anything. Only regular files with
exact CAS staging names at least 24 hours old are eligible. An exclusive store
lock excludes active builds. See [retention rules](../retention.md).

The [GC comparison](../../scripts/bench-integrity/compare_gc.py) created
8,192 unreferenced blobs and three abandoned staging files. It required
identical dry-run reports, then executed real GC in that temporary store,
checking the fresh staging file, symlink and outside sentinel survived.
The two-pass and single-pass versions both support staging cleanup.
Across 12 alternating pairs, median dry-run time fell from 70.58 to 62.49 ms
on [macOS](history.zip "ZIP member wave-storage-gc-macos.json") and 32.78 to 30.59 ms on
[Linux](history.zip "ZIP member wave-storage-gc-linux.json"). These synthetic stores have no retained
action roots or snapshots.

## Replay

Set `BEFORE` and `AFTER` to the two release binaries. On Linux run inside
the enforced sandbox test container. Use a Nix development shell on macOS.

```sh
python3 -B scripts/bench-integrity/compare_hits.py \
  --baseline "$BEFORE" --candidate "$AFTER" --rounds 12 --workers 1 6 \
  --json-out target/warm-hits.json
python3 -B scripts/bench-integrity/compare_gc.py \
  --baseline "$BEFORE" --candidate "$AFTER" --rounds 12 --blobs 8192 \
  --json-out target/gc.json
```
