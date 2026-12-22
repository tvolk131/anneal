# Repository corpus consolidation: live runs

All **79 discovery repositories** have a passing record across two platforms.
The initial macOS run covered 69. The [Linux follow-up](next-corpus-linux.jsonl)
completed the other ten. Discovery checks the pinned archive, the regular-file
byte count and the read-only discovery commands. No upstream tests run in
this tier. See [corpus.md](../corpus.md) for the separate executable tier.

The initial Anneal binary was the pre-change `target/next/before/anneal` (`sha256:ca470983af23`). The initial runs
used macOS arm64 inside the Nix toolchain environment, with scratch under
`target/next/corpus` and a 450 MiB cap.

| File | Contents |
| --- | --- |
| [next-corpus-inventory.json](next-corpus-inventory.json) | Unified inventory of all 120 entries in four tiers, with 115 pins and cross-tier overlaps. Checked by `corpus.py validate`. |
| [next-corpus-ci-summary.json](next-corpus-ci-summary.json) | Step results of one `ci` profile run |
| [next-corpus-ci.jsonl](next-corpus-ci.jsonl) | Survey records of that run (smoke selection, 9 repositories) |
| [next-corpus.jsonl](next-corpus.jsonl) | Survey records of the attempt at all 79 repositories |

## `ci` profile: everything passed

```sh
python3 -B scripts/corpus/corpus.py run --profile ci \
  --anneal target/next/before/anneal --scratch-dir target/next/corpus
```

| Step | Result | Wall |
| --- | --- | ---: |
| validate | 4 tiers (10 + 22 + 79 + 9), 4 overlaps, snapshot current | 0.1 s |
| unit | 42 tests passed | 4.7 s |
| analyze | Anneal analyzed all 79 generated declarations without fetching | 0.2 s |
| examples | 9 of 9 contract examples routed their edit to every expected consumer | 5.3 s |
| survey (smoke) | 9 of 9 materialized and discovered, copies unchanged | 61.0 s |

The whole profile took 71 s. Peak scratch was 7.1 MiB (ripgrep).
Each repository's directory was removed after use. Neither materialize
nor any discovery command left the copy changed.

## Initial macOS survey

```sh
python3 -B scripts/corpus/survey.py discover --selection all \
  --anneal target/next/before/anneal --scratch-dir target/next/corpus --max-scratch-mib 450
```

| Category | Repos | Passed | Bytes match | Symlinks lost | Median materialize | Max scratch |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| node-npm-other | 15 | 14 | 14 | 3 | 10.6 s | 83.5 MiB |
| node-pnpm | 14 | 8 | 8 | 2 | 8.0 s | 29.4 MiB |
| polyglot | 6 | 6 | 6 | 4 | 14.8 s | 45.8 MiB |
| python-other | 12 | 11 | 11 | 2 | 6.1 s | 15.9 MiB |
| python-uv | 8 | 7 | 7 | 1 | 28.6 s | 96.0 MiB |
| rust | 18 | 17 | 17 | 57 | 9.1 s | 27.5 MiB |
| unmodeled | 6 | 6 | 6 | 0 | 14.3 s | 107.1 MiB |
| **all** | 79 | 69 | 69 | 69 | 8.4 s | 107.1 MiB |

- **Pins:** Anneal accepted all 69 attempted survey digests (GitHub
  codeload SHA-256) unchanged as `github_repository` pins.
- **Fidelity:** In 69 of 69 copies, the regular-file bytes equal the
  survey's recorded unpacked size.
- **Discovery:** `describe`, `init --dry-run` and `audit` returned 0 with
  valid JSON on all 69. No copy changed. The slowest commands took 1.8 s,
  11.4 s and 1.7 s.
- **Scratch:** The peak was 107 MiB (gh-cli, 27 MiB unpacked). That is under
  a quarter of the cap.
- **Wall time:** 30 minutes serially, including one 300 s timeout.

The audit reported these gaps:

| Audit fact | Repos |
| --- | ---: |
| `unmodeled_js_workspace` | 27 |
| `unmodeled_cargo_workspace` | 23 |
| `unmodeled_pytest_workflow` | 20 |

### Interruptions during the macOS run

| Repositories | Cause |
| --- | --- |
| `uvicorn`, `vite`, `vue-router`, `vueuse`, `zod`, `zoxide`, `zustand` | Not attempted. A concurrent process in the shared checkout removed the whole `target/` directory at 23:40. That took the binary and the scratch root with it. |
| `trpc`, `typer` | Interrupted by the same removal. Materialize had already exited 0 when the scratch root vanished, so the checkout then read as empty. The harness now reports a missing checkout explicitly. |
| `prettier` | `anneal materialize` exceeded the 300 s per-command timeout. Prettier has 13,416 files (24 MiB). |

## Linux follow-up

The integrated Linux arm64 CLI (`8f3cd11de8ba`) materialized the exact
ten missing revisions and ran all three discovery commands on each copy.
All ten passed with unchanged checkouts and matching regular-file byte
counts. Peak scratch was 79.6 MiB. Prettier materialized in 29.9 seconds.
The retries account for another 17 symlinks omitted during materialization.
Both runs record the same manifest and generated BUILD hashes.

```sh
python3 -B scripts/corpus/survey.py discover \
  --only prettier,trpc,typer,uvicorn,vite,vue-router,vueuse,zod,zoxide,zustand \
  --anneal target/debug/anneal --timeout 1200 --max-scratch-mib 450
```

## Anneal findings

1. **Materialize throughput is per-file bound.** Materialize ran at 12 to
   70 files per second, for example:
   - picocolors: 19 files in 1.1 s
   - bat: 932 files in 13.9 s
   - eslint: 2,380 files in 52 s
   - openai-agents-python: 1,762 files in 125 s
   - gh-cli: 1,728 files in 117 s

   The fetch is a single archive, so the time goes to extraction, capture
   and writing read-only copies. At that rate, prettier needs between 200 s
   and over 900 s.
2. **Symlinks are not materialized.** 69 symlinks in 16 repositories are
   absent from the copies. The largest losses are serde 14, toml-rs 14,
   clap 12 and jiff 5. The regular-file byte counts match, so the
   tree is either captured without links or the links are dropped on
   materialize. Discovery that depends on a linked manifest could differ
   from a Git checkout.
3. **Materialize needs a Git index.** Outside a repository, `anneal
   materialize` fails with `checking git index: git ls-files failed`. The
   harness therefore initializes a private repository in each scratch
   wrapper.
