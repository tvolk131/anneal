# Field Adoption Study Harness

Reproducible, non-executing first-use evaluation of Anneal across a commit- and SHA-256-pinned sample of 79 real public GitHub repositories.

## Files

- `candidates.json`: curated candidate list across Rust, Node (pnpm/npm/yarn/bun/unlocked), Python (uv/non-uv), polyglot, and unmodeled (Go/CMake) repositories.
- `corpus.json`: pinned manifest recording exact 40-character HEAD commit SHAs, `codeload.github.com` URLs, archive SHA-256 digests, and archive bounds.
- `pin_corpus.py`: resolves HEAD commits via read-only `git ls-remote`, downloads bounded public source archives (<= 20 MiB compressed, <= 120 MiB unpacked, <= 25,000 members), verifies tar safety, and writes `corpus.json`.
- `run_field_study.py`: serially verifies archive SHA-256 digests, extracts each repo into bounded scratch under `target/field/adoption/work/<id>` using Python's `data` filter, runs read-only/non-executing Anneal commands (`describe --json`, `init --dry-run --json`, `doctor --json`, `init`, post-init `describe --json`, post-init `doctor --json`), samples live scratch size before cleanup, and deletes each extracted tree immediately.
- `analyze_results.py`: prints funnel metrics, ecosystem breakdowns, blocker distributions, and before-vs-after deltas.
- `generate_evidence.py`: produces sanitized combined JSON (`docs/benchmarks/field-adoption.json`) with path-leak guards.
- `test_harness.py`: offline unit tests verifying manifest integrity, tar traversal rejection, blocker classification, and path sanitization.

## Safety Contract

- Public source downloads only (`codeload.github.com` pinned by commit SHA + archive SHA-256).
- Safe archive extraction (`tarfile.extractall(..., filter="data")` plus member/byte/path-traversal checks).
- Zero execution of untrusted repository code: never runs `anneal verify`, `cargo`, `npm`, `pnpm`, `uv`, `pytest`, or repository scripts.
- Bounded serial scratch (`<= 800 MiB` enforced live under `target/field/adoption`).
- Isolated environment (`ANNEAL_STORE_DIR` outside extracted repos, `GIT_CEILING_DIRECTORIES` at scratch root, never sets `ANNEAL_HOST_TOOLCHAINS=1`).

## Commands (inside `nix develop`)

```sh
# Offline harness unit tests
nix develop --command python3 -B -m unittest discover -s scripts/field-adoption -p 'test_*.py' -v

# Replay against any Anneal binary (add --fetch if archives are not yet cached)
nix develop --command python3 -B scripts/field-adoption/run_field_study.py \
  --binary target/field/before/anneal \
  --label before \
  --json-out target/field/adoption/before.json
```
