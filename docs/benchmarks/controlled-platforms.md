# Generator replay on three platforms

The API generator produced the same 13,224-byte ES module on macOS arm64,
Linux arm64 and Linux x86-64. Its SHA-256 was
`9f320b19d766d5faf1acc44c1062d607d327278d539f25067aeab34b7888d58b`.
The independent C implementation agreed. These tests cover specific inputs
and runtime versions. The example actions remain uncached and unclassified.

## Anneal on arm64

The [macOS run](../controlled-execution-darwin-arm64.json) and the
[Linux run](history.zip "ZIP member controlled-linux-arm64.json") used Node 22.22.3. Linux required
sandbox enforcement. The comparison found zero mismatches across the three
workload sizes, including output digests, fuel and peak call depth. Both
hosts rejected the unsupported Hermit backend. Reproduce on Linux arm64 with
a built CLI and the Nix toolchain.

```sh
nix develop --command bash scripts/hermit/compare.sh \
  --anneal target/debug/anneal --require-enforced --replicates 3 \
  --json-out /tmp/linux.json --compare-against docs/controlled-execution-darwin-arm64.json
```

## Strict Hermit on Linux x86-64

A disposable KVM guest with no network ran the [direct replay](../../scripts/hermit/replay-generator.sh)
with the pinned Hermit 0.5.0 ptrace backend. CPUID faulting and hardware
branch-counter validation passed. The C reference was statically linked with
GCC and supplied as an absolute path. The guest ran these programs directly,
outside the Anneal scheduler. This isolates generator behavior from the
build system. The [raw hashes](history.zip "ZIP member controlled-linux-x86_64.json") include all
three repetitions for each case.

- The schema generator and API generator ran under Node without Hermit.
- Strict Hermit ran the C reference and Node separately. The Node run used
  single-threaded execution with Wasm tier-up and concurrent recompilation disabled.
  Hermit warned that it returned zero for the unlisted hypervisor CPUID leaf.
- The direct and traced Wasm receipts agreed byte for byte. The C receipt has
  its own format and was stable across all three runs. The API module used
  59,975 fuel and reached a call depth of five.

On a supported host with Hermit configured, run `bash scripts/hermit/replay-generator.sh`
from the repository root. The script accepts an optional absolute path to a
precompiled reference. It exits on any observed mismatch. See the
[research report](../controlled-execution.md) for the workload and the
[hardware RNG experiment](history.zip "ZIP member hermit-x86_64.json") for a native channel Hermit
does not control.
