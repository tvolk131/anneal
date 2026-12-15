# Reproducible loopback CI demo

[`scripts/bench-ci.py`](../../scripts/bench-ci.py) exercises Anneal's CI workflow
end to end using the existing `anneal` CLI (`--json`, `doctor --json`,
`affected --base --explain --format json`, `test --base --json`, and loopback
`anneal cache serve`). It builds a disposable multi-package Git fixture inside a
temporary directory with isolated stores, zero external network access, and no
writes to global Git or Anneal configuration.

Pass/fail status depends only on deterministic verdicts, target narrowing,
action cache counts, remote transfer counters, and server-side read-only
invariants. Elapsed wall time is recorded and compared for observation only;
there are **no timing gates**.

## Fixture and dependency graph

Each run creates a fresh Git repository on branch `main` with four packages and
seven demanded actions under `anneal test //... --json`:

- `//core:artifact` (`genrule`, `deterministic = True`) and `//core:test` (`command_test`, `deterministic = True`, depends on `//core:artifact`)
- `//alpha:artifact` (`genrule`, depends on `//core:artifact`) and `//alpha:test` (`command_test`, depends on `//alpha:artifact`)
- `//beta:artifact` (`genrule`, depends on `//core:artifact`) and `//beta:test` (`command_test`, depends on `//beta:artifact`)
- `//dist:bundle` (`oci_image`, reads `dist/manifest.txt`; pure in-process CAS assembly, structurally `Enforced` and `Promotable` on both macOS and Linux)

## Cache server and trust-tier behavior

The script runs two sequential loopback `anneal cache serve --bind 127.0.0.1:0`
subprocesses backed by the same disposable directory, wrapped in a context
manager that always sends `SIGTERM` (with `SIGKILL` fallback) on exit or
`SIGINT`/`SIGTERM`:

1. **Trusted `main` seed (`read-write`)**: started with an ephemeral
   `--bearer-token`. The harness checks `/healthz -> 200` and verifies that an
   unauthenticated `GET` returns `401`. Only `seed_main` receives
   `ANNEAL_REMOTE_CACHE_TOKEN`.
2. **Consumer and PR runs (`--read-only`)**: the read-write server is stopped
   cleanly and restarted over the same storage directory with `--read-only` and
   no write token. The harness verifies `/healthz -> 200` and confirms a `PUT`
   probe returns `403`. Every consumer and PR invocation also passes
   `--remote-cache-read-only` and has no write token in its environment.

Anneal's upload admission gate only promotes `CacheTier::Promotable` results to
a remote cache (`crates/anneal-exec/src/trust.rs`):

- **Enforced Linux** (`sandbox = "enforced"` via Bubblewrap and a pinned Nix
  toolchain manifest): the script adds `--require-enforced`. All seven actions
  (`genrule`, `command_test`, `oci_image`) promote during `seed_main`, hit
  `cache = "remote"` (7/7) in `fresh_ro_remote` with a brand-new empty local
  store, and reuse `//core:artifact` from the remote cache (`cache = "remote"`)
  in empty-store PR runs (`pr_alpha_pass`, `pr_alpha_fail`).
- **macOS (`sandbox = "loud-best-effort"`) or `--host-toolchains`**: Seatbelt
  and host-probed toolchains intentionally cap `genrule` and `command_test` at
  `CacheTier::Local`. Only `oci_image //dist:bundle` uploads to
  `anneal cache serve` (`uploads = 1`, `downloads = 1`, `8,322` bytes), which
  simultaneously verifies live read-only HTTP cache reuse and proves the upload
  gate keeps `Local`-tier shell actions off the shared remote cache. The
  `fresh_seeded_store` phase and macOS PR phases then point a fresh Git clone at
  the disposable seeded store (`--store-dir <store-seed>`) to exercise 7/7
  cross-checkout local reuse and narrowed dependency reuse (`//core:artifact`
  hitting `cache = "local"`).

## Phases and checked invariants

Every phase validates `version == 1`, exact exit code and top-level `ok`
verdict, per-action `code` / `cache` / `test_exit` fields, and (for every
stage-2 run) `remote.uploads == 0` with unchanged remote server action/blob file
counts:

| Phase | Checkout & store | Selector | What it verifies |
| --- | --- | --- | --- |
| `seed_main` | Fresh clone, empty `store-seed` | `//...` | Cold hermetic run (`7` executed, `3` tests passed); uploads `7` actions on enforced Linux or `1` (`oci_image`) on macOS/host. |
| `fresh_ro_remote` | Fresh clone, empty `store-consumer-remote` | `//...` | Read-only consumer hits loopback `anneal cache serve` (`7` remote hits on enforced Linux; `1` remote hit + `6` local-tier executions on macOS/host). |
| `noop_main` | Warm `consumer-remote` | `//...` | Exact repeat hits `7/7` local cache (`0` executed). |
| `fresh_seeded_store` | Fresh clone, reused `store-seed` | `//...` | Brand-new checkout with fresh `.anneal/local/` reuses `7/7` actions from the seeded disposable store (`0` executed). |
| `pr_unchanged` | Clean `main` clone | `--base origin/main` | `affected` reports `[]`; `test --base` demands `0` actions and exits `0`. |
| `pr_alpha_pass` | Fresh clone on `pr-alpha` (`alpha/alpha.txt` edited) | `--base origin/main` | `affected` narrows to `//alpha:artifact` and `//alpha:test` (`2/7` targets); `test --base` demands `3` actions (`//core:artifact` cached, only `//alpha:*` executed, `1` test passed). |
| `pr_core_pass` | Fresh clone on `pr-core` (`core/core.txt` edited) | `--base origin/main` | `affected` expands transitively to `core`, `alpha`, and `beta` (`6/7` targets), excluding `//dist:bundle`; `6` actions execute, `3` tests pass. |
| `pr_alpha_fail` | Fresh clone on `pr-alpha-fail` (`alpha/alpha.txt` broken) | `--base origin/main` | Narrowed run exits `1` with `ok = false`; `//core:artifact` stays cached (`ok`), `//alpha:artifact` succeeds (`ok`), and `//alpha:test` reports `code = "test_failed"`, `test_exit = 1`. |
| `pr_dist_ro` | Fresh clone on `pr-dist` (`dist/manifest.txt` edited), empty store | `--base origin/main` | `affected` narrows to `//dist:bundle` (`1/7` target); executes a new `Promotable` `oci_image` yet uploads `0` objects under `--remote-cache-read-only` + `--read-only` server. |

## macOS results, December 14, 2026

Three consecutive runs of `python3 scripts/bench-ci.py --json` were recorded on
an Apple M4 Pro, macOS 27.2.1 (APFS, `copy-on-write`), Python 3.9.6, Git 2.50.1,
using the debug binary `target/debug/anneal` (working tree at `fd47f70`) and the
repository Nix toolchain manifest (`./result`). All three runs passed every
verdict, narrowing, cache-count, and server read-only check (`sandbox =
"loud-best-effort"`, `promotes_shell_actions = false`, `server_checks =
{rw_healthz: 200, rw_unauth_get: 401, ro_healthz: 200, ro_put_rejected: 403}`).

Wall times below show median (min–max) across the three runs:

| Phase | Selector | Verdict | Demanded | None / Local / Remote | Remote Up / Dn | `test` wall (s) | `affected` wall (s) |
| --- | --- | --- | ---: | :---: | :---: | ---: | ---: |
| `seed_main` | `//...` | `ok` (`0`) | 7 | 7 / 0 / 0 | 1 / 0 (`8,322` B) | 0.2227 (0.1824–0.3039) | — |
| `fresh_ro_remote` | `//...` | `ok` (`0`) | 7 | 6 / 0 / 1 | 0 / 1 (`8,322` B) | 0.2087 (0.1803–0.2887) | — |
| `noop_main` | `//...` | `ok` (`0`) | 7 | 0 / 7 / 0 | 0 / 0 | 0.0372 (0.0360–0.0675) | — |
| `fresh_seeded_store` | `//...` | `ok` (`0`) | 7 | 0 / 7 / 0 | 0 / 0 | 0.0312 (0.0309–0.0417) | — |
| `pr_unchanged` | `--base origin/main` | `ok` (`0`) | 0 | 0 / 0 / 0 | 0 / 0 | 0.0545 (0.0462–0.0832) | 0.0495 (0.0437–0.1705) |
| `pr_alpha_pass` | `--base origin/main` | `ok` (`0`) | 3 | 2 / 1 / 0 | 0 / 0 | 0.1864 (0.1576–0.2226) | 0.0685 (0.0638–0.1149) |
| `pr_core_pass` | `--base origin/main` | `ok` (`0`) | 6 | 6 / 0 / 0 | 0 / 0 | 0.2234 (0.2234–0.2486) | 0.1010 (0.0747–0.1085) |
| `pr_alpha_fail` | `--base origin/main` | `fail` (`1`) | 3 | 2 / 1 / 0 | 0 / 0 | 0.1672 (0.1642–0.2287) | 0.0658 (0.0604–0.0728) |
| `pr_dist_ro` | `--base origin/main` | `ok` (`0`) | 1 | 1 / 0 / 0 | 0 / 0 | 0.0919 (0.0703–0.1431) | 0.0635 (0.0608–0.0801) |

Key observations from these macOS runs:

- **Cross-checkout reuse**: `fresh_seeded_store` cut median wall time from
  `0.2227 s` (`seed_main`, 7 executed) to `0.0312 s` (**7.1× faster**, 7/7 local
  hits, 0 executed), matching the warm `noop_main` repeat (`0.0372 s`).
- **Loopback remote cache & trust boundary**: `seed_main` uploaded 1 action and
  1 blob (`8,322` bytes) for `oci_image //dist:bundle`, and `fresh_ro_remote`
  downloaded that exact entry (`cache = "remote"`, `8,322` bytes) into an empty
  store. The 6 `genrule`/`command_test` actions stayed `Local`-tier and did not
  upload on macOS Seatbelt. On `pr_dist_ro`, mutating `dist/manifest.txt`
  executed a new `Promotable` `oci_image` without increasing server object
  counts (`1` action, `1` blob before and after).
- **Affected narrowing**: Editing `alpha/alpha.txt` reduced demanded actions
  from `7` to `3` (`4` skipped) and executed actions from `7` to `2` (`//core:artifact`
  reused from cache), on both passing (`pr_alpha_pass`) and failing
  (`pr_alpha_fail`) branches. Editing `core/core.txt` expanded transitively to
  `6` actions while still excluding `//dist:bundle`.
- **Why there are no timing gates**: For tiny shell commands on a shared laptop,
  process startup and Git diffing take tens of milliseconds (`0.16–0.30 s`), so
  individual sample ranges overlap even when action counts drop from `7` to `2`.
  On an enforced Linux CI host with heavier actions, re-run the same script to
  observe `7/7` remote hits in `fresh_ro_remote` and remote `//core:artifact`
  reuse in empty-store PR checkouts.

## Local Linux check

In Docker with the pinned Nix manifest and enforced Bubblewrap, all seven
actions uploaded during the initial run. A new checkout with an empty local
store reused all seven through the read-only server. The run took 113 ms
after the 267 ms seed. Editing the alpha package required three actions,
one remote hit and two executions. The broken edit returned exit code 1.
These are single runs on loopback. Hosted network latency and larger
artifacts can change the timings.

## Reproduce

Run from the repository root with an existing `target/debug/anneal` binary
(no external network needed):

```sh
python3 scripts/bench-ci.py
```

Emit structured JSON (including per-phase cache counts, remote transfer stats,
server object counts, and observational wall-time comparisons):

```sh
python3 scripts/bench-ci.py --json
```

Useful options:

- `--anneal <path>`: select another `anneal` binary (defaults to
  `$CARGO_TARGET_DIR/debug/anneal` or `target/debug/anneal`).
- `--toolchain-manifest <path>`: point to an explicit Nix toolchain manifest
  JSON (otherwise auto-detects `ANNEAL_TOOLCHAIN_MANIFEST`, then repository
  `./result`, and falls back to `--host-toolchains`).
- `--host-toolchains`: force host `PATH` toolchain probing (useful to test the
  zero-Nix fallback path without a manifest).
