# Benchmark evidence

The Markdown reports explain the results and how to repeat each study.
The [index](evidence.sha256) lists the SHA-256 of each archived file under
`archive.zip/filename`. Search it for the original JSON or JSONL name.
Live inputs such as the Cargo compatibility record and architecture audit
specification remain directly readable.

| Download | Contents |
| --- | --- |
| [Verification](verification.zip) | macOS and Linux verification overlays |
| [Field](field.zip) | Adoption, coverage, productivity, performance and readiness |
| [Preflight](preflight.zip) | Cache assurance, determinism, integrity and recovery |
| [Workflows](workflows.zip) | Developer workflow comparisons and materialization |
| [History](history.zip) | Historical timings, study results and raw trial logs |

## Choose a study to extend

| Purpose | Start here | What to maintain |
| --- | --- | --- |
| Regression checks | [Agent gates](gates.md), [upstream corpus](corpus.md), [Cargo compatibility](architecture-compat.md) | Keep the CI entry points, pinned inputs and machine-readable verdicts together. |
| Repeatable experiments | [Cache assurance](assurance.md), [integrity](integrity.md), [determinism](determinism.md) | Reuse the shared harness and keep each study’s workload, controls and pass criteria explicit. |
| Historical investigations | [Native tool audit](architecture-audit.md), [Cargo checkpoints](architecture-checkpoints.md) | Preserve the original runner and baseline. For current behavior, follow the [selected-test study](virtualization-cargo.md). |

The [shared harness](../../scripts/bench_common/) provides capability probes,
process measurements, concurrency, records and report output. Assurance and
integrity use different probe profiles. Determinism keeps separate policy
probes. To check a change to these helpers, run both sealed targets.

```sh
anneal test //:bench_preflight_tests
anneal test //:dist_preflight
```

## Inspect and reproduce

Run these commands from the repository root. The first checks the archives
offline. The second exports the original reports into a fresh directory.

```sh
python3 scripts/check-evidence.py
python3 scripts/check-evidence.py --export target/benchmark-evidence
```

For one report, use `unzip -p docs/benchmarks/verification.zip next-verification.json`.
The CI lint job also publishes all archived reports as the `benchmark-evidence`
artifact. No download is required for local verification.

## Update a study

Point the study's output flags at a scratch directory. Compare the new raw
results with the exported version and review them for private data. For a
reviewed replacement, update the corresponding member and the digest in
[evidence.sha256](evidence.sha256). For example, from the repository root:

```sh
zip -jX docs/benchmarks/verification.zip target/replay/next-verification.json
shasum -a 256 target/replay/next-verification.json
```

Keep each filename unique across archives. The replay tests read the archived
bytes directly. A loose file with the same name cannot override them.
Run `anneal test //:benchmark_evidence` and the affected replay suites before
committing. Keep new large raw captures in CI artifacts unless an offline
test or a published study needs them.
