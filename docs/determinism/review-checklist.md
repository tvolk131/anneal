# Execution policy review checklist

Use this checklist when changing the [execution contract](../deterministic-execution.md).

| Change | Required check | Regression coverage |
| --- | --- | --- |
| Action or policy inputs | Preserve the standard golden digest. Change the normalization version for changed defaults. Check identical explicit environments across profiles. | `anneal-action` identity tests and `anneal-exec` normalization tests |
| State and compiler reuse | Check both ends of producer/reader pairs, warm directories, query stdout, Rust compiler identity and macro context. | `anneal-exec --test provenance`, `anneal-action` identity tests |
| CLI dispatch | Check environment and flag precedence, scenario children, verification receipts and a warm hit under an unavailable policy. | `anneal-cli --test determinism --test scenario --test verification_receipts` |
| Cache publication | Race divergent writers, restart, run GC, and verify that quarantined results cannot return through a peer or remote cache. Distinguish test logs from verdicts. | [Cache quarantine](../cache-quarantine.md) |
| Hermit | Verify host and digest rejection, wrapper flags, read-only roots and disabled auxiliary state. Run the actual nested backend on compatible Linux x86-64 hardware. | [Hermit setup and smoke test](../hermit.md) |
| New toolchain or package format | Compare cold runs from independent stores under changed paths, metadata, locale and clock conditions. Keep stable and deliberately varying controls. | [Probe suite](../nondeterminism-probes.md) and [measurements](../benchmarks/determinism.md) |

Record unavailable platforms as untested. A refusal test establishes only the
failure path. Never infer a successful backend run from it.
