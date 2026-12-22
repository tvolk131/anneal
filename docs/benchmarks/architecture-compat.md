# Cargo and rustc compatibility qualification (2026-12-17)

Differential evidence for [cargo-compatibility.md](../cargo-compatibility.md):
Anneal, built with our usual Nix toolchain, driving *other* project Rust
toolchains, compared step by step against clean native Cargo with the same
`cargo` and `rustc`. Runner:
[`scripts/architecture-compat/compat.py`](../../scripts/architecture-compat/compat.py).
Evidence: [`architecture-compat.jsonl`](history.zip) (367 rows).
Record of identities and verdicts: [`architecture-compat.json`](architecture-compat.json).

> These measurements describe the binaries identified below. The
> [follow-up](../cargo-compatibility.md#known-gaps) records subsequent
> fixes for SDK lookup, macOS cache conflicts and local tool replacement.

## Summary

- **Qualified on macOS aarch64 and Linux aarch64:** `usual` (Nix 1.95.0),
  `stable` (1.100.1), `recent` (1.99.1) and `floor` (1.88.0). All 22
  differential steps pass on both platforms, as does the cross-toolchain chain.
  Every non-Nix toolchain needs a portable `anneal-rustc-wrapper` (gap 1), and
  pinned toolchains on macOS also need an `xcrun` entry (gap 2).
- **Beta 1.101.0-beta.6 passes** (advisory) on both platforms.
- **Nightly 1.102.0-nightly (2026-12-16) fails on both platforms** (advisory
  early warning, gap 5). Nightly Cargo no longer copies workspace library
  rlibs to `target/debug/`, and `cargo_workspace build` declares
  `target/debug/libcompat_core.rlib` as an output. Nightly 2026-02-10 passes.
- **Below the floor:** 1.85.1 passes every step. 1.74.0 fails: the unit-test
  `test-compile` action exits 1 after Cargo reports a finished build, so
  Anneal runs 4 cases where native Cargo runs 6. The same command succeeds
  outside Anneal, and Anneal reports no reason.
- **Stale result (gap 4):** a `local:` root whose contents were replaced in
  place (1.88.0 → 1.99.1) kept its identity. Anneal executed nothing and
  exported the probe built by 1.88.0.
- **macOS only (gap 3):** a hermetic run after an incremental run in one store
  fails with an action-cache conflict, and later incremental runs re-execute.
  Linux is not affected.

## Setup

| | macOS | Linux |
| --- | --- | --- |
| Host | aarch64, Darwin 27.2 | aarch64, `docker/linux-sandbox.Dockerfile` container (privileged), Docker 29.9 |
| Anneal | frozen debug `target/architecture/anneal`, sha256 `af6268fd…` | `target/debug/anneal` as found in the shared sandbox target volume at run time, sha256 `58dc8d9f…` |
| Wrapper used | portable, built by non-Nix Cargo (1.99.1) | portable, built by the image's Cargo 1.100.1 |
| Nix toolchain | `nix develop` manifest | `nix develop` manifest resolved in the Nix volume (as `test-linux-sandbox-docker.sh`) |
| Pinned toolchains | `anneal toolchain add/provision` from official manifests into private scratch | same |
| Local roots | `~/.rustup/toolchains/<exact version>` (read only) | the image's rustup 1.100.1 (read only) |

The local evidence used macOS `stable` as `pinned:1.100.1` and Linux `stable`
as the image's local rustup 1.100.1. Linux `recent` and `floor` were pinned
archives, and macOS `recent` and `floor` were local roots, so both providers
are covered for the same releases. Toolchain identities resolved on
2026-12-17 match the pinned specs exactly (see the record).

Each step runs `anneal test --json //:ws` and exports and runs the probe
binary. Clean native Cargo then runs on a private copy with an empty
`CARGO_HOME` and target directory. The fixture has a build script, a
procedural macro, features, integration tests, a doctest and an ignored test,
with no registry dependencies. The step plan is in
[cargo-compatibility.md](../cargo-compatibility.md#what-one-qualification-run-checks).

## Reuse observed (macOS, `stable` 1.100.1; other qualified toolchains alike)

| Step | Actions executed / hits | rustc cache hits / misses | Cases |
| --- | --- | --- | --- |
| cold | 7 / 0 | 0 / 10 | 6 |
| noop, touch (mtime only) | 0 / 7 | 0 / 0 | 6 |
| build-input | 5 / 2 | 0 / 7 | 6 |
| proc-macro | 4 / 3 | 0 / 8 | 6 |
| rename-module | 4 / 3 | 0 / 7 | 7 |
| test-fails → test-fixed | 4 / 3 → 0 / 7 | 0 / 6 → 0 / 0 | 6, 1 failed → 6 |
| compile-error → compile-repair | 4 / 0 → 4 / 3 | 2 / 8 → 3 / 7 | 0 → 6 |
| build-script-panic → build-script-repair | 4 / 0 → 0 / 7 | 2 / 4 → 0 / 0 | 0 → 6 |
| macro-error → macro-repair | 4 / 0 → 4 / 3 | 2 / 6 → 2 / 8 | 0 → 6 |

A revert to previously seen content is all hits. A repair with new content
re-executes and reuses unaffected compiler outputs. On Linux, a cold run in
a fresh store already reports 2 compiler-cache hits: these are outputs
shared between actions of one invocation by the same compiler. The cross
chain therefore compares each first visit with that toolchain's own cold
baseline. Every probe in the chain was built by its own compiler.

Native Cargo starts from an empty target directory at every step, because it
is the correctness oracle. Its timings are not a speed baseline. For scale on
macOS: a cold Anneal run took 1.9–2.6 s and a no-op 0.05–0.18 s.

## Diagnosis notes

- **Nightly layout (gap 5).** With nightly Cargo 2026-12-16, `cargo build`
  leaves `target/debug/build/compat-core/<hash>/out/libcompat_core-<hash>.rlib`
  and no `target/debug/libcompat_core.rlib`. `target/debug/` keeps the probe
  binary and the proc-macro dylib. Both platforms fail identically.
- **1.74.0.** The failing action is `cargo_workspace test-compile //:ws unit`
  (`cargo test --workspace --lib --bins --no-run --message-format=json`).
  Cargo 1.74's JSON (legacy `name version (path+file://…)` package IDs) looks
  well formed for Anneal's artifact collector, and the command exits 0 outside
  Anneal with the same wrapper. Anneal shows only Cargo's stderr, so the
  reason is not visible. Not pursued further below the floor.
- **Wrapper closure (gap 1).** macOS: `dyld: Library not loaded:
  /nix/store/…-libiconv-113/lib/libiconv.2.dylib`. Linux: `could not execute
  process …/.anneal-rustc-wrapper … No such file or directory`, because the
  wrapper's ELF interpreter is a `/nix/store` glibc.

## Generated tables

`compat.py report docs/benchmarks/architecture-compat.jsonl`. The `extended`
cross chain is an earlier macOS run that also included the advisory toolchains.
`host-1.99.1` executes fully after `recent` (same rustc): host and local
identities never share.

| Platform | Toolchain | Spec | rustc | Tier | Steps passed | Workarounds | Verdict |
| --- | --- | --- | --- | --- | ---: | --- | --- |
| macos-aarch64 | usual | `nix` | 1.95.0 | qualified | 22/22 | - | qualified |
| macos-aarch64 | stable | `pinned:1.100.1` | 1.100.1 | qualified | 22/22 | macos-xcrun-tool-entry, portable-rustc-wrapper | qualified-with-workarounds |
| macos-aarch64 | recent | `local:~/.rustup/toolchains/1.99.1-aarch64-apple-darwin` | 1.99.1 | qualified | 22/22 | portable-rustc-wrapper | qualified-with-workarounds |
| macos-aarch64 | floor | `local:~/.rustup/toolchains/1.88.0-aarch64-apple-darwin` | 1.88.0 | qualified | 22/22 | portable-rustc-wrapper | qualified-with-workarounds |
| macos-aarch64 | beta | `pinned:beta@2026-12-13` | 1.101.0-beta.6 | advisory | 22/22 | macos-xcrun-tool-entry, portable-rustc-wrapper | advisory-pass-with-workarounds |
| macos-aarch64 | nightly | `pinned:nightly@2026-12-17` | 1.102.0-nightly | advisory | 0/1 | macos-xcrun-tool-entry, portable-rustc-wrapper | advisory-fail |
| macos-aarch64 | below-floor-1.85.1 | `local:~/.rustup/toolchains/1.85.1-aarch64-apple-darwin` | 1.85.1 | advisory | 22/22 | - | advisory-pass |
| macos-aarch64 | below-floor-1.74.0 | `local:~/.rustup/toolchains/1.74.0-aarch64-apple-darwin` | 1.74.0 | advisory | 3/22 | - | advisory-fail |
| macos-aarch64 | old-nightly | `local:~/.rustup/toolchains/nightly-2026-02-10-aarch64-apple-darwin` | 1.95.0-nightly | advisory | 22/22 | - | advisory-pass |
| macos-aarch64 | host-1.99.1 | `host:~/.rustup/toolchains/1.99.1-aarch64-apple-darwin/bin` | 1.99.1 | advisory | 22/22 | - | advisory-pass |
| linux-aarch64 | usual | `nix` | 1.95.0 | qualified | 22/22 | - | qualified |
| linux-aarch64 | stable | `local:/usr/local/rustup/toolchains/1.100.1-aarch64-unknown-linux-gnu` | 1.100.1 | qualified | 22/22 | portable-rustc-wrapper | qualified-with-workarounds |
| linux-aarch64 | recent | `pinned:1.99.1` | 1.99.1 | qualified | 22/22 | portable-rustc-wrapper | qualified-with-workarounds |
| linux-aarch64 | floor | `pinned:1.88.0` | 1.88.0 | qualified | 22/22 | portable-rustc-wrapper | qualified-with-workarounds |
| linux-aarch64 | beta | `pinned:beta@2026-12-13` | 1.101.0-beta.6 | advisory | 22/22 | portable-rustc-wrapper | advisory-pass-with-workarounds |
| linux-aarch64 | nightly | `pinned:nightly@2026-12-17` | 1.102.0-nightly | advisory | 0/1 | portable-rustc-wrapper | advisory-fail |

| Platform | Toolchain | Kind | Step | Mode | Problems |
| --- | --- | --- | --- | --- | --- |
| macos-aarch64 | nightly | step | cold | incremental | anneal-setup:declared-output-missing |
| macos-aarch64 | below-floor-1.74.0 | step | cold | incremental | divergence:ok anneal=False native=True; divergence:total anneal=4 native=6; divergence:skipped anneal=0 native=1 |
| macos-aarch64 | below-floor-1.74.0 | step | cold | hermetic | divergence:ok anneal=False native=True; divergence:total anneal=4 native=6; divergence:skipped anneal=0 native=1 |
| macos-aarch64 | below-floor-1.74.0 | step | noop | incremental | divergence:ok anneal=False native=True; divergence:total anneal=4 native=6; divergence:skipped anneal=0 native=1; reuse:expected all hits, executed=1 |
| macos-aarch64 | below-floor-1.74.0 | step | touch | incremental | divergence:ok anneal=False native=True; divergence:total anneal=4 native=6; divergence:skipped anneal=0 native=1; reuse:expected all hits, executed=1 |
| macos-aarch64 | below-floor-1.74.0 | step | build-input | incremental | divergence:ok anneal=False native=True; divergence:total anneal=4 native=6; divergence:skipped anneal=0 native=1 |
| macos-aarch64 | below-floor-1.74.0 | step | proc-macro | incremental | divergence:ok anneal=False native=True; divergence:total anneal=4 native=6; divergence:skipped anneal=0 native=1 |
| macos-aarch64 | below-floor-1.74.0 | step | feature-on | incremental | divergence:ok anneal=False native=True; divergence:total anneal=5 native=7; divergence:skipped anneal=0 native=1 |
| macos-aarch64 | below-floor-1.74.0 | step | rename-module | incremental | divergence:ok anneal=False native=True; divergence:total anneal=5 native=7; divergence:skipped anneal=0 native=1 |
| macos-aarch64 | below-floor-1.74.0 | step | rename-build-input | incremental | divergence:ok anneal=False native=True; divergence:total anneal=5 native=7; divergence:skipped anneal=0 native=1 |
| macos-aarch64 | below-floor-1.74.0 | step | rename-build-input | hermetic | divergence:ok anneal=False native=True; divergence:total anneal=5 native=7; divergence:skipped anneal=0 native=1 |
| macos-aarch64 | below-floor-1.74.0 | step | delete-test | incremental | divergence:ok anneal=False native=True; divergence:total anneal=4 native=6; divergence:skipped anneal=0 native=1 |
| macos-aarch64 | below-floor-1.74.0 | step | test-fails | incremental | divergence:total anneal=4 native=6; divergence:skipped anneal=0 native=1 |
| macos-aarch64 | below-floor-1.74.0 | step | test-fixed | incremental | divergence:ok anneal=False native=True; divergence:total anneal=4 native=6; divergence:skipped anneal=0 native=1; reuse:expected all hits, executed=1 |
| macos-aarch64 | below-floor-1.74.0 | step | compile-repair | incremental | divergence:ok anneal=False native=True; divergence:total anneal=4 native=6; divergence:skipped anneal=0 native=1 |
| macos-aarch64 | below-floor-1.74.0 | step | compile-repair | hermetic | divergence:ok anneal=False native=True; divergence:total anneal=4 native=6; divergence:skipped anneal=0 native=1 |
| macos-aarch64 | below-floor-1.74.0 | step | build-script-repair | incremental | divergence:ok anneal=False native=True; divergence:total anneal=4 native=6; divergence:skipped anneal=0 native=1; reuse:expected all hits, executed=1 |
| macos-aarch64 | below-floor-1.74.0 | step | macro-repair | incremental | divergence:ok anneal=False native=True; divergence:total anneal=4 native=6; divergence:skipped anneal=0 native=1 |
| macos-aarch64 | below-floor-1.74.0 | step | feature-off | incremental | divergence:ok anneal=False native=True; divergence:total anneal=3 native=5; divergence:skipped anneal=0 native=1 |
| macos-aarch64 | below-floor-1.74.0 | step | feature-off | hermetic | divergence:ok anneal=False native=True; divergence:total anneal=3 native=5; divergence:skipped anneal=0 native=1 |
| linux-aarch64 | nightly | step | cold | incremental | anneal-setup:declared-output-missing |

| Platform | Chain | Order | Toolchain | Revisit | Executed | Compiler hits | Verdict |
| --- | --- | ---: | --- | --- | ---: | ---: | --- |
| macos-aarch64 | qualified | 0 | usual | False | 7 | 0 | pass |
| macos-aarch64 | qualified | 1 | stable | False | 7 | 0 | pass |
| macos-aarch64 | qualified | 2 | recent | False | 7 | 0 | pass |
| macos-aarch64 | qualified | 3 | floor | False | 7 | 0 | pass |
| macos-aarch64 | qualified | 4 | usual | True | 0 | 0 | pass |
| macos-aarch64 | extended | 0 | usual | False | 7 | 0 | pass |
| macos-aarch64 | extended | 1 | recent | False | 7 | 0 | pass |
| macos-aarch64 | extended | 2 | floor | False | 7 | 0 | pass |
| macos-aarch64 | extended | 3 | below-floor-1.85.1 | False | 7 | 0 | pass |
| macos-aarch64 | extended | 4 | old-nightly | False | 7 | 0 | pass |
| macos-aarch64 | extended | 5 | host-1.99.1 | False | 7 | 0 | pass |
| macos-aarch64 | extended | 6 | usual | True | 0 | 0 | pass |
| linux-aarch64 | qualified | 0 | usual | False | 7 | 2 | pass |
| linux-aarch64 | qualified | 1 | stable | False | 7 | 2 | pass |
| linux-aarch64 | qualified | 2 | recent | False | 7 | 2 | pass |
| linux-aarch64 | qualified | 3 | floor | False | 7 | 2 | pass |
| linux-aarch64 | qualified | 4 | usual | True | 0 | 0 | pass |

| Platform | Toolchain | Default configuration | Works | Failure |
| --- | --- | --- | --- | --- |
| macos-aarch64 | stable | sibling-wrapper | False | wrapper-closure-outside-sandbox |
| macos-aarch64 | stable | generated-config | False | pinned-config-missing-xcrun |
| macos-aarch64 | recent | sibling-wrapper | False | wrapper-closure-outside-sandbox |
| macos-aarch64 | floor | sibling-wrapper | False | wrapper-closure-outside-sandbox |
| macos-aarch64 | beta | sibling-wrapper | False | wrapper-closure-outside-sandbox |
| macos-aarch64 | beta | generated-config | False | pinned-config-missing-xcrun |
| macos-aarch64 | nightly | sibling-wrapper | False | wrapper-closure-outside-sandbox |
| macos-aarch64 | nightly | generated-config | False | pinned-config-missing-xcrun |
| macos-aarch64 | below-floor-1.85.1 | sibling-wrapper | False | wrapper-closure-outside-sandbox |
| macos-aarch64 | below-floor-1.74.0 | sibling-wrapper | False | wrapper-closure-outside-sandbox |
| macos-aarch64 | old-nightly | sibling-wrapper | False | wrapper-closure-outside-sandbox |
| macos-aarch64 | host-1.99.1 | sibling-wrapper | False | wrapper-closure-outside-sandbox |
| linux-aarch64 | stable | sibling-wrapper | False | wrapper-closure-outside-sandbox |
| linux-aarch64 | recent | sibling-wrapper | False | wrapper-closure-outside-sandbox |
| linux-aarch64 | floor | sibling-wrapper | False | wrapper-closure-outside-sandbox |
| linux-aarch64 | beta | sibling-wrapper | False | wrapper-closure-outside-sandbox |
| linux-aarch64 | nightly | sibling-wrapper | False | wrapper-closure-outside-sandbox |

| Platform | Finding | Expected behaviour held | Evidence |
| --- | --- | --- | --- |
| macos-aarch64 | incremental-then-hermetic-same-store | False | hermetic_ok=False, incremental_rerun_executed=5 |
| macos-aarch64 | local-root-replaced-in-place | False | first_release=1.88.0, replaced_with=1.99.1, probe_after=1.88.0, executed_after=0 |
| linux-aarch64 | incremental-then-hermetic-same-store | True | hermetic_ok=True, incremental_rerun_executed=0 |
