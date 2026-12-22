# Rust archive reproducibility across sandbox paths

The [stock suite](../rule-assurance.md) exposed a same-key conflict in macOS
Rust library builds. The original Aho-Corasick and serde_json audits were
run before the change below. The [follow-up records](history.zip "ZIP member cargo-path-replay.jsonl")
identify the exact binary, inputs, attestations and policies tested afterward.

## From a failing check to a fix

Two independent checkouts of the pinned Aho-Corasick 1.1.3 fixture built
`//:aho-corasick[lib:aho-corasick]` with `--exec-mode hermetic --debug-info none`.
The two archives contained different absolute sandbox paths, including
per-run directory names and a path to `src/packed/pattern.rs`. Inspecting
the archives with `strings` exposed the difference. Removing DWARF alone
left these source locations intact.

| macOS arm64 run | SHA-256 of the exported archive |
| --- | --- |
| Original, checkout A | `eb397abcaae7789750fe45635ed85f2923a4ac00ef182cca9aa727bbb4040c5b` |
| Original, checkout B | `dc02aafeda2a3f42c70ec35fd8db32f3db5cedc84403cf6027998e4ea130b451` |
| Remapped, both checkouts | `874465b3907a491f7137a4763a00cdd727714d8754a5f2b56639f43b4eb2b004` |

For macOS no-debug Cargo builds the stock rule now keys a path-remapping
request on the build action. The wrapper gives rustc a stable `/anneal-work`
prefix for emitted paths. The existing compiler-cache eligibility rules
stay in effect, including the live paths needed by tests. If the wrapper is
unavailable, these actions can execute but cannot publish reusable results
or earn validation. Install the matching wrapper alongside the CLI.

Three cold builds per policy agreed for all seven Aho-Corasick actions
and all 91 serde_json actions under both standard and normalized policies.
Four and 46 actions respectively were eligible for attestations. The
remaining actions include pinned fetches. This is empirical evidence for
these invocations. The certification suite keeps these cases under review.
Default debug builds still use a checkout-specific key on macOS because
Mach-O linker debug maps can contain absolute paths. The default Aho-Corasick
check reported key drift under both policies.

```sh
nix develop --command cargo build --locked -p anneal-cli -p anneal-rustc-wrapper
nix develop --command python3 -B scripts/rule-assurance/certify.py \
  --anneal target/debug/anneal --include-network --suite upstream-rust \
  --replicates 3 --jsonl target/cargo-replay.jsonl
```

## Cargo metadata and shared stores

A second path dependency surfaced when two macOS checkouts ran Cargo tests
against a shared store. Anneal quarantined conflicting `__query_stdout`
values because `cargo metadata` included absolute paths in its JSON.
The v2 query key includes the working root visible to the tool. Existing
query entries miss once after upgrading. macOS checkouts get distinct keys,
while Linux sandboxes still share the fixed `/work` identity.

The new [shared-store regression](../../crates/anneal-exec/tests/query_spike.rs)
passed on both platforms. The original concurrent test passed in the full
test-selection group and three more times in isolation on macOS. A separate
macOS run without the wrapper executed the no-debug library build twice
against the same store, as required when remapping is unavailable.

## Linux checks

The [enforced Linux arm64 offline suite](history.zip "ZIP member stock-linux-offline.jsonl") passed
all 24 policy and target combinations, including the negative controls. A
[standard-policy upstream run](history.zip "ZIP member stock-linux-upstream.jsonl") also exercised
LZ4 compilation, OCI packaging and a deliberately unstable generator, the
Click environment, Unified's npm workflow and hermetic no-debug Aho-Corasick.
All expected outcomes held. The Linux Aho-Corasick archive already matched
across cold builds, with a fixed guest workspace path. These checks compare
replicates within each platform. They do not require Linux and macOS to
produce identical native archives.
