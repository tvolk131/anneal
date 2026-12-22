# First-Use Onboarding Before/After Measurement Harness

This directory contains the scripts and unit tests used to measure first-use adoption, honest readiness, toolchain diagnostics, and reviewed sandboxed verification before and after the onboarding improvements reported in [docs/benchmarks/next-onboarding.md](../../docs/benchmarks/next-onboarding.md).

## Safety Boundary

- Reads existing digest-pinned archives from `target/field/adoption/archives` strictly read-only (`scripts/field-adoption/corpus.json`).
- Verifies exact SHA-256 of every archive before extraction with Python `tarfile.extractall(..., filter="data")`, path-traversal checks, and entry/size caps.
- `measure_corpus.py` runs strictly read-only/scaffolding CLI commands (`init --dry-run --json`, `init`, `describe --json`, `doctor --json`, `toolchain doctor --json`) and never executes repository code or host tools.
- `measure_verified_subset.py` runs real sandboxed `anneal verify --full --json` only on the 4 reviewed pins (`dialoguer`, `jinja`, `commander`, `anyhow`) inside isolated temporary workspaces, private `ANNEAL_STORE_DIR`, and private `HOME`, with `ANNEAL_HOST_TOOLCHAINS` unset.
- Extracts repositories serially under `target/next/onboarding` and removes each checkout immediately to stay well under the `700 MiB` scratch budget.

## Replay Commands

```sh
# 1. Offline unit tests for the measurement harness
python3 -B -m unittest discover -s scripts/next-onboarding -p 'test_*.py' -v

# 2. 79-repo read-only/scaffolding corpus comparison (requires cached archives + Nix toolchain manifest)
python3 -B scripts/next-onboarding/measure_corpus.py \
  --binary target/next/before/anneal \
  --label before \
  --scratch target/next/onboarding/corpus-before \
  --out target/next/onboarding/before-corpus.json

python3 -B scripts/next-onboarding/measure_corpus.py \
  --binary target/debug/anneal \
  --label after \
  --scratch target/next/onboarding/corpus-after \
  --out target/next/onboarding/after-corpus.json

# 3. 4-repo reviewed sandboxed verification comparison
python3 -B scripts/next-onboarding/measure_verified_subset.py \
  --binary target/next/before/anneal \
  --label before \
  --scratch target/next/onboarding/subset-before \
  --out target/next/onboarding/before-subset.json

python3 -B scripts/next-onboarding/measure_verified_subset.py \
  --binary target/debug/anneal \
  --label after \
  --scratch target/next/onboarding/subset-after \
  --out target/next/onboarding/after-subset.json
```
