# From discovery to first verification

Three small offline projects exercised `describe`, `init`, `doctor`, and `verify`. The [macOS arm64 release results](history.zip "ZIP member wave-adoption.json") include binary hashes and per-step timings. One baseline project and all three candidate projects passed cold verification without hand edits to the generated build definitions.

| Project | Baseline | Candidate | Candidate cold verify | Candidate sequence |
|---|---|---|---:|---:|
| Rust library | Passed, 3/8 discovery checks | Passed, 8/8 | 1.28 s | 1.93 s |
| TypeScript and pnpm | Unsafe test selected, verification skipped, 0/5 | Passed, 5/5 | 2.37 s | 3.65 s |
| Rust and Python | Failed, 1/5 | Passed, 5/5 | 1.18 s | 1.83 s |

The sequence includes both cold and warm verification. These single observations measure an automated path with an existing Nix toolchain. The harness supplies a missing Cargo lockfile and removes the fixture’s deliberately mismatched pnpm version after checking the warning. A real project should reconcile its package manager pin with its toolchain. Human review, toolchain installation and network downloads are outside these timings. The baseline Rust sequence took 1.78 s, slightly faster than the candidate.

## What changed

- Cargo discovery recognizes independent nested packages and literal exclusions in single-package roots. It keeps Rust source and test directories and local path dependencies. Missing lockfiles get a warning when the project’s ignore rules appear to hide them.
- JavaScript discovery rejects wrapped bare Vitest invocations and considers one-shot scripts such as `test:run`. The pnpm rule accepts `type-check` and `check-types` as stamp-only checks. The fixture ran its type check and one-shot test.
- Python inputs include declared license files and pytest configuration in `tox.ini`. Guidance distinguishes initial locking from offline locking with a warm cache.
- `doctor` reports missing prerequisites and suggested steps without changing a workspace. `init` orders the steps before first verification. Neither command enables host checks automatically.

Read-only probes on two locally cached, digest-verified source archives covered Aho-Corasick 1.1.3 (5/5 candidate checks) and Click 8.1.8 (3/3). Those probes only ran discovery and diagnostics.

## Replay

```sh
nix develop --command python3 -B scripts/bench-adoption/run.py \
  --before target/wave/before/anneal --after target/wave/latest/anneal \
  --json-out target/wave/adoption.json
```
