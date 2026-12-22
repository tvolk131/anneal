# Cargo and rustc compatibility

Anneal drives the project's own Cargo and rustc. This page says which project
toolchains are qualified, how qualification works, and what is advisory or
unsupported. The [integration results](benchmarks/confidence.md) include the latest
[local qualification](benchmarks/history.zip "ZIP member confidence-compat.jsonl"). Historical
channel identities and the original verdicts remain in
[benchmarks/architecture-compat.json](benchmarks/architecture-compat.json).

Anneal itself is always built with our usual toolchain (`nix develop`). The
toolchain under test is the *project's* toolchain: the one `cargo_workspace`
actions run with.

## Tiers

| Tier | Meaning | Effect in CI |
| --- | --- | --- |
| Qualified | Every step agrees with clean native Cargo and every reuse expectation holds | A failure fails the workflow |
| Qualified with workarounds | As above, but only after a recorded workaround (see [Known gaps](#known-gaps)) | Passes, with a notice naming the workaround |
| Advisory | Early warning. Results are recorded and annotated | Never fails the workflow |
| Unsupported | Known not to work, or not tested. No claim is made | Not run, or run only as a recorded probe |

## Matrix

The matrix lives in
[`scripts/architecture-compat/matrix.json`](../scripts/architecture-compat/matrix.json).
`channel:<c>` entries resolve to the dated identity in the record, so a
qualification is reproducible after the channel moves.

| Id | Spec | Tier | Sets | Why |
| --- | --- | --- | --- | --- |
| `usual` | `nix` (rustc 1.95.0 from `flake.lock`) | qualified | pr, weekly, release | The toolchain Anneal is built and tested with |
| `stable` | `channel:stable` (now `pinned:1.100.1`) | qualified | weekly, release | Latest stable, from its official channel manifest |
| `recent` | `pinned:1.99.1` | qualified | weekly, release | The previous stable minor, a common team pin |
| `floor` | `pinned:1.88.0` | qualified | weekly | Oldest stable we claim. Raise it deliberately |
| `beta` | `channel:beta` (now `pinned:beta@2026-12-13`) | advisory | daily, weekly, release | Warning about the next stable |
| `nightly` | `channel:nightly` (now `pinned:nightly@2026-12-17`) | advisory | daily | Earliest warning. Triaged, never gating |

Platforms: Linux (x86_64 on GitHub-hosted runners, inside the same privileged
sandbox container as `ci.yml`) and macOS (aarch64). Other platforms are
unsupported for this qualification. The local evidence of 2026-12-17 covers
macOS aarch64 and Linux aarch64 (the same sandbox container under Docker);
Linux x86_64 is first exercised by the scheduled workflow.

### Results on 2026-12-17

| Id | macOS aarch64 | Linux aarch64 |
| --- | --- | --- |
| `usual` (1.95.0) | qualified | qualified |
| `stable` (1.100.1) | qualified | qualified |
| `recent` (1.99.1) | qualified | qualified |
| `floor` (1.88.0) | qualified | qualified |
| `beta` (1.101.0-beta.6) | advisory pass | advisory pass |
| `nightly` (December 17 distribution) | advisory pass | advisory pass |
| Cross chain (usual → stable → recent → floor → usual) | pass | pass |

All 324 comparisons agreed with fresh Cargo. All 12 mixed-mode checks,
12 standalone library consumers and both five-visit cross-toolchain
sequences passed. The [records](benchmarks/history.zip "ZIP member confidence-compat.jsonl") give
the CLI and compiler identities and omit diagnostic text and host paths.
Each run used the Nix wrapper built alongside Anneal, with a release CLI
on macOS and a debug CLI on Linux. A [follow-up](benchmarks/history.zip "ZIP member confidence-compat-quick.jsonl")
checked the final command-line form of the metadata setting on all six
macOS toolchains and Linux nightly. Beta and nightly remain advisory.

The source edit used a private dependency checkpoint on APFS with all six
toolchains. The Linux container filesystem lacked reflinks, so all six
used the rustc incremental fallback. The [earlier qualification](benchmarks/history.zip "ZIP member virtualization-compat.jsonl")
used a portable wrapper and predates the removal of fingerprint editing.

### Toolchain specs

| Spec | How Anneal gets the toolchain | Identity |
| --- | --- | --- |
| `nix` | `ANNEAL_TOOLCHAIN_MANIFEST` from `nix develop` | Nix store paths |
| `pinned:X.Y.Z`, `pinned:beta@DATE`, `pinned:nightly@DATE` | `anneal toolchain add rust` then `toolchain provision --apply`, from the official `channel-rust-*.toml` (dated directory for beta and nightly) | `archive:<sha256>`, portable |
| `local:ROOT` | `[toolchains.rust] root = ROOT` | Canonical paths and Unix executable metadata. Only immutable roots qualify |
| `host:BIN_DIR` | `--host-toolchains` with `BIN_DIR` first on `PATH` | `host:` plus `rustc --version`. Always advisory (local cache tier) |

## What one qualification run checks

For each toolchain the runner creates a three-member Cargo workspace with no
registry dependencies: a dependency-free procedural macro, a library with a
build script and a feature, and an application with a `probe` binary and
integration tests. The build script runs `$RUSTC -vV`, so the probe binary
reports which compiler built it.

Each step edits the tree and then runs:

- `anneal test --json //:ws` and `anneal build '//:ws[bin:probe]' --out …`,
  executing the exported probe;
- **clean native Cargo** on a private copy: the same `cargo`/`rustc`, an empty
  `CARGO_HOME`, a fresh target directory, `--offline --locked`,
  `cargo test --workspace --no-fail-fast` and `cargo build --bin probe`.

A step passes when Anneal and native Cargo agree on success, on case totals,
failures and ignored cases, on the failing case names and on the probe output,
and when the probe was built by the expected rustc release and commit.
It must also meet its reuse expectation.

| Step | Category | Reuse expectation |
| --- | --- | --- |
| `cold` | baseline | executes |
| `noop` | warm reuse | every action is a hit |
| `touch` (mtime only) | warm reuse | every action is a hit |
| `build-input` | build script (declared `rerun-if-changed` input) | executes |
| `proc-macro` | macro output changes | executes |
| `feature-on` / `feature-off` | forwarded default feature in `Cargo.toml` | executes |
| `rename-module` | file renamed, `mod` updated | executes |
| `rename-build-input` | build-script input moved | executes |
| `delete-test` | integration test file deleted | executes, one fewer case |
| `test-fails` / `test-fixed` | stale results: a failing assertion, then its revert | executes, then all hits |
| `compile-error` / `compile-repair` | failed repair with new content | executes both |
| `build-script-panic` / `build-script-repair` | build script rejects its input | executes, then all hits |
| `macro-error` / `macro-repair` | `compile_error!` from the macro | executes both |

`cold`, `rename-build-input`, `compile-repair` and `feature-off` are also run
with `--exec-mode hermetic` in a private copy with its own store.

A full run adds five selected-test checks, for 27 comparisons per toolchain.
A separate fixture has one tiny vendored dependency and enables audited
dependency reuse. It primes the private target, breaks and repairs a
transitive source with the original size and timestamp, then breaks and
repairs a build-script input omitted from its rerun directives. Each step
compares one selected assertion against a fresh `cargo test -p compat-app
--lib --locked --offline`. The record includes the checkpoint path and any
fallback. A conservative rebuild is allowed. The test result must agree
with clean Cargo even when the checkpoint cannot be restored.

The scheduled jobs also check toolchain changes, cache reuse across modes and the generated configuration.

- **Cross-toolchain reuse.** One workspace and store see every qualified
  toolchain in turn, then the first again. A first visit must execute, must
  produce a probe built by that toolchain, and must take no more
  compiler-cache hits than that toolchain's own cold run in a fresh store
  (Linux shares compiled outputs between actions of one invocation, so the
  baseline is not zero there). The return visit must be all hits.
- **Mixed modes.** During preflight, every qualifying compiler must complete
  incremental, hermetic and incremental verification in one store with the
  same exported probe each time. The last test run must execute zero actions.
  Historical records predate this gate and retain their original verdicts.
- **Preflight.** The harness checks the wrapper built next to `anneal`
  and the unmodified configuration from `anneal toolchain add rust`. The
  toolchain row records when the run required a portable wrapper.

## Identities and new releases

`compat.py identities` reduces each official channel manifest to an identity
record: the dist date, the rustc version string, the manifest SHA-256 and the
`rustc`, `cargo` and `rust-std` archive URLs and SHA-256 digests per platform.
The record in `docs/benchmarks/architecture-compat.json` is the reviewed
state.

`compat.py detect` compares the current channels with that record:

- a different stable **release** is `new-release`; the daily run then runs
  the weekly qualification set on both platforms and posts a notice;
- a different beta or nightly manifest is `new-build`, the normal daily case;
- a rebuilt stable manifest with the same release is `new-build` only.

CI never commits. Each run uploads `architecture-compat.json`, the proposed
record with the new identities and verdicts; a maintainer reviews it and
commits it. Until then the new stable keeps triggering qualification.

## Workflow

[`.github/workflows/cargo-compatibility.yml`](../.github/workflows/cargo-compatibility.yml):

| Trigger | Work | Runners |
| --- | --- | --- |
| Pull request touching the harness, workflow or record | Offline unit tests and plan validation | Linux, ~1 min |
| Daily 05:23 UTC | Identities, detection, `daily` set (beta, nightly) | Linux |
| Daily, new stable detected | `weekly` set | Linux and macOS |
| Weekly, Monday 06:41 UTC | `weekly` set (usual, stable, recent, floor, beta) | Linux and macOS |
| Manual | Any set, either or both platforms, optional `--quick` | As chosen |

Each qualification job builds Anneal and its sibling wrapper together with
the usual Nix toolchain, runs the set
with `--preflight --cross`, writes the summary to the job page and uploads the
JSONL evidence and the proposed record.

## Run it locally

Everything is written under `--scratch`; nothing touches global rustup or
Cargo state. Local roots can point at existing rustup toolchain directories
for exact versions (not at `stable-*` or other channel directories).

```sh
nix develop --command bash -ec '
  cargo build --locked -p anneal-cli -p anneal-rustc-wrapper
  python3 -B scripts/architecture-compat/compat.py run \
    --anneal target/debug/anneal \
    --preflight --cross \
    --toolchain usual=nix \
    --toolchain stable=pinned:1.100.1 \
    --toolchain floor=local:$HOME/.rustup/toolchains/1.88.0-aarch64-apple-darwin \
    --toolchain beta=pinned:beta@2026-12-13 --advisory beta \
    --scratch target/architecture/compat/run --out target/architecture/compat/results.jsonl
  python3 -B scripts/architecture-compat/compat.py report target/architecture/compat/results.jsonl
'
```

Offline checks, as in the pull-request job:

```sh
python3 -B -m unittest discover -s scripts/architecture-compat -p "test_*.py"
python3 -B scripts/architecture-compat/compat.py validate
```

`--quick` runs eight representative steps. `--keep` keeps the workspaces for
debugging. `--mutable-root FIRST SECOND` runs the in-place root probe below.
`--checks-only` skips the per-toolchain plan and runs only `--preflight`,
`--cross` and `--mutable-root`.

## Known gaps

These were found by the qualification itself. Each is either worked around
(and named on the toolchain row) or recorded as a finding.

1. **Wrapper libraries, fixed for the tested Nix builds.** The Nix-built
   wrapper depends on store files that may be absent from a project’s own
   toolchain. Anneal reads the wrapper’s Mach-O or ELF loader records and
   exposes the additional library files read-only in the sandbox. This
   covers libiconv on macOS and the Nix glibc loader and its libraries on
   Linux. An explicit `--wrapper` remains available for comparisons.
2. **macOS SDK lookup, fixed in the follow-up.** The initial preset lacked
   `xcrun`. The `rust-linker` ABI now supplies `/usr/bin/xcrun` alongside
   `cc`, including for existing presets. The unchanged generated configuration
   passed the macOS preflight on all five pinned toolchains.
3. **Mixed-mode macOS cache conflict, fixed in the follow-up.** The initial
   incremental then hermetic run quarantined a debug result. Those results
   now have separate identities. The same-store probes with Nix 1.95.0
   and pinned 1.99.1 passed. Returning to incremental executed zero actions.
4. **Local root replacement, partially guarded.** Replacing 1.88.0 with
   1.99.1 at one path originally returned the stale 1.88.0 probe. The new
   executable metadata check triggered seven actions and exported a 1.99.1
   probe. Anneal now also fingerprints library directory entries and the
   host linker. Changes during execution remain unsupported. Use immutable, exact-version directories, pinned archives or Nix.
   The [macOS follow-up](benchmarks/history.zip "ZIP member architecture-compat-followup.jsonl")
   covers these three checks and the original Nix wrapper failure.
5. **Nightly output layout, fixed for the qualification fixture.** The
   December 17 nightly leaves rlibs and test executables in per-unit
   directories. Anneal now uses Cargo's JSON to deliver the declared
   outputs, and validates Cargo's selected test executable inside the
   private target at capture and replay. If two library builds match
   and Cargo identifies neither as the workspace output, Anneal reports
   both candidates and stops. The December nightly also omitted the
   workspace copy under simulated stable defaults, so this ambiguity may
   reach stable 1.102. Where possible, align the features in the normal
   and build dependencies so Cargo produces only one unit.
   A second issue surfaced when using the
   exported rlib outside Cargo. Nightly emits a metadata stub by default.
   For library builds Anneal requests embedded metadata and checks the
   archive before export. The cold qualification step exports the library,
   links an independent consumer with `rustc --extern` and runs it.
   See the [artifact study](benchmarks/confidence-artifacts.md).

## Unsupported and advisory

- Toolchains older than `floor` (1.88.0). Advisory evidence from 2026-12-17:
  1.85.1 passes every step. 1.74.0 fails: Anneal's unit-test `test-compile`
  action exits 1 after Cargo reports a finished build, so unit tests never
  run, and Anneal reports no reason. The same Cargo command succeeds outside
  Anneal, and doc and integration tests pass. No claim is made below the
  floor; lowering it to 1.85 would be a deliberate decision.
- Host toolchains (`--host-toolchains`). Advisory only, capped at the local
  cache tier by design. 1.99.1 passes; its identity differs from a `local:`
  root of the same rustc, so the two never share results.
- Nightly and beta. Advisory. A nightly failure is triaged, not gating.
  The December 17 nightly passed the expanded fixture on both platforms.
  See gap 5 for the remaining ambiguity.
- Cross-compilation targets, `rust-toolchain.toml` channel selection by
  Anneal (Anneal uses the configured provider; `anneal toolchain doctor`
  reports mismatches), registry and git dependencies (covered by other
  suites), Windows.
