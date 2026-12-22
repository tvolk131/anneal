# Remote cache end-to-end gate (wave-remote)

`scripts/bench-remote/bench_remote.py` runs the real `anneal cache serve` and
real `anneal build` clients against each other. It checks correctness and
records transfer telemetry. Everything runs offline over **loopback**
(`127.0.0.1`, ephemeral port). The two clients and the server share one host. WAN latency, TLS, proxies and
bandwidth constraints are outside this experiment.

## What it does

Every role gets its own workspace and its own `--store-dir local` store. All
roles share an isolated `HOME`/XDG directory under scratch. `ANNEAL_*` and
`CI` are removed from the environment, except `ANNEAL_TOOLCHAIN_MANIFEST` and
`ANNEAL_RUSTC_WRAPPER`. One server starts with a random per-run bearer token
and `--max-bytes 128M`.

The workspace has N `genrule`s. Each one produces a named file artifact,
`art_i.bin`, and a named tree artifact, `tree_i/{a,sub/b,sub/c}.txt`. A
`bundle` target embeds the bytes of every tree file. The shared `common.txt`
payload appears 3 times per target, so the content repeats heavily.

| Scenario | Steps and exact assertions |
| --- | --- |
| oracle | A clean local build of source state v0 and of v1 (target 0 edited). Each must execute N+1 actions. |
| ci_to_dev | The CI producer publishes (rw). A fresh developer consumes it read-only and must get N+1 remote hits with 0 executed. A local rerun must give N+1 local hits. |
| dev_to_dev | dev1 edits target 0 and publishes: exactly 2 executed (gen_0 + bundle) and 2 uploads. A fresh dev2 at v1 must get N+1 remote hits with 0 executed. |
| auth | A wrong bearer token gives N+1 lookup errors, 0 downloaded bytes, all actions executed locally, and correct bytes. |
| validation | A signing producer runs `reproducibility check` and then a hermetic `validated` publish. Consumers then try to import the validation (`ANNEAL_REMOTE_TRUST_VALIDATION`). **Positive control:** trusted key + import → 1 import, and a local validated hit on rerun. **Negative controls:** wrong key, import disabled, and an unsigned producer → 0 imports and 0 remote hits. |

Each main scenario checks output bytes before and after export.
- The exported `bundle.txt` (via `--out`) and each `art_i.bin` SHA-256 digest must match bytes the script computes itself from the sources.
- They must also match the clean oracle.
- All file and tree digests reported by `anneal outputs --json` must equal the oracle's.

Each step records the following telemetry.
- wall time
- executed, local-hit and remote-hit counts
- client `remote` stats: bytes down/up, blob down/up, misses, errors, evidence counts and validation imports
- `derived_requests`: client-side action lookups + errors + blob GET/PUT + action/evidence PUT

## Expectations by platform

Remote publication requires `Promotable` results, which need the enforced
Linux sandbox. macOS Seatbelt is `loud-best-effort`, so a macOS client never
uploads. `--expect-promotion auto` therefore applies:

- **Linux: full expectations.** Validation is `require`.
- **Elsewhere: no-promotion expectations.** Every remote lookup must miss. Consumers still execute locally with byte-identical results, and every validation control must import 0. If the platform cannot run the hermetic replay, the validation steps are recorded but not gated.

Force either mode with `--expect-promotion yes|no`.

## Exit codes and safety

| Exit code | Meaning |
| --- | --- |
| 0 | Gate passed |
| 1 | A correctness or expectation regression. Each mismatch is printed as `FAIL …` and stored in `failures`. |
| 2 | Usage or environment error: missing binary, the server not reporting a URL, or the scratch budget exceeded |

Runs use isolated storage and temporary keys.
- Scratch use is measured after every step. The run aborts above 512 MiB.
- Scratch is deleted unless `--keep` is given.
- Tokens and HMAC keys are generated per run, written only to scratch (keys with mode 0600) and never written to the evidence.
- The evidence JSON is sanitized: no secrets, scratch paths or loopback ports.
- No external network is used, and nothing is shared off-host.

## Commands

```sh
# offline unit + gate tests (fake anneal stub; no build, no network)
python3 -I scripts/bench-remote/test_bench_remote.py

# bounded smoke (4 targets, 64 KiB shared payload)
nix develop --command python3 scripts/bench-remote/bench_remote.py \
  --anneal target/wave/after/anneal --smoke \
  --json-out docs/benchmarks/wave-remote-darwin-smoke.json

# full (16 targets, 512 KiB shared payload)
nix develop --command python3 scripts/bench-remote/bench_remote.py \
  --anneal target/wave/after/anneal --profile full \
  --json-out docs/benchmarks/wave-remote-darwin-full.json
```

On Linux under the enforced sandbox, pass the Linux binary to `--anneal`. Use
a different `--json-out` name, such as `wave-remote-linux-*.json`. The default
`auto` mode applies the full promotion and validation gate.

## Linux arm64 results

The nonblocking server previously slept for 20 ms on an empty accept queue.
It now uses a readiness wait that wakes on arrival, with a bounded idle timeout
for cancellation. The [listener experiment](history.zip "ZIP member wave-remote-linux-listener.json")
made 40 authenticated GETs and 40 HEADs per binary over fresh connections,
verifying every response. Median GET fell from 21.32 to 0.20 ms. Median HEAD
fell from 22.08 to 0.27 ms.

```sh
python3 -B scripts/bench-remote/compare_listener.py \
  --before /target/wave/before/anneal --after /target/wave/after/anneal \
  --json-out /target/wave/listener.json
```

The [before](history.zip "ZIP member wave-remote-linux-before.json") and [after](history.zip "ZIP member wave-remote-linux-after.json")
release builds each transferred 51,938,599 bytes down and 46,246,150 bytes up.
Both fresh consumers got 17 remote hits and executed zero actions. The edited
publisher executed two actions. Each full scenario ran once per binary on a
busy machine, so treat the end-to-end times as directional.

| Step | Before (ms) | After (ms) |
| --- | ---: | ---: |
| CI publish | 909 | 545 |
| Fresh developer | 206 | 107 |
| Local repeat | 33 | 30 |
| Edit and publish | 525 | 271 |
| Second developer | 173 | 105 |

The gate hashes every stored regular output before invoking the local export.
A separate validated action imported one trusted signature and hit locally on
the next build. A wrong key, disabled import and unsigned evidence each
imported zero validations. The unsigned case requires successful publication
and a nonempty download so an empty namespace cannot satisfy the test.

## macOS arm64

Seatbelt keeps this workload in the best-effort category. The smoke and full
runs therefore check local fallback, byte equality and zero remote promotions.
Only the Linux run demonstrates remote reuse. The macOS listener test can
still verify authenticated HTTP serving directly.
