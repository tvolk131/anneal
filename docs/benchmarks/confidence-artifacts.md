# Duplicate Cargo libraries and rlib metadata (2026-12-17)

This follows up the known limit in the [build output
contract](virtualization-artifacts.md#known-limit). When Cargo builds a
workspace library as two units and copies neither one to `target/<profile>/`,
the build fails. That limit is now bounded with evidence from five real Cargo
releases, and it will reach stable Cargo. While probing, a second defect
turned up. On nightly, the delivered `lib<crate>.rlib` was a metadata stub
that no consumer outside Cargo could use, and it was delivered without an
error. That defect is fixed.

Data: [confidence-artifacts.jsonl](history.zip), one record
per toolchain, fixture and mode. Reproduce with
`scripts/confidence-artifacts/provision-nightly.sh` and
`scripts/confidence-artifacts/probe.py`. See Commands below.

## Probe

`probe.py` builds two three-member workspaces outside Anneal, in a sealed
environment, with `--message-format=json`. A logging `RUSTC_WRAPPER` records
every rustc call, and a logging linker shim records the libraries each
binary links.

- `split`: `app` depends on `shared` with feature `extra` and has a
  build-dependency on `shared` without it. `other` also depends on
  `shared/extra`. The build therefore needs `shared` twice.
- `same`: both of `app`'s entries enable `extra`.

Modes:

- `default`: Cargo's own defaults.
- `embed`: adds `--config unstable.embed-metadata=true`, which
  `cargo_workspace build` now passes.
- `stable-channel`: Cargo's internal test hook
  `__CARGO_TEST_CHANNEL_OVERRIDE_DO_NOT_USE_THIS=stable`. It makes a nightly
  Cargo use its stable-channel defaults. The probe uses it only to predict the
  stable release, and Anneal never sets it.

| Cargo | `split`: units of `shared` | Copied to `target/debug/` | `-Z embed-metadata=no` | rlib embeds the reported `.rmeta` and links alone | `same`: units | `same`: copied |
| --- | --- | --- | --- | --- | --- | --- |
| 1.88.0 (floor) | 2 (`[extra]` debuginfo 2; `[]` 0) | the `[extra]` unit, every mode | no | yes | 1 | yes |
| 1.99.1 | 2 | the `[extra]` unit, every mode | no | yes | 1 | yes |
| 1.100.0 (stable) | 2 | the `[extra]` unit, every mode | no | yes | 1 | yes |
| 1.95.0-nightly 2026-01-30 | 2 | the `[extra]` unit, every mode | no | yes | 1 | yes |
| 1.102.0-nightly 2026-12-11, `default` | 2 | **none** | **yes** | **no** (stub) | 1 | **no** |
| same, `embed` | 2 | **none** | no | yes | 1 | **no** |
| same, `stable-channel` | 2 | **none** | no | yes | 1 | **no** |

In every run, the binary `app` links the `[extra]` unit and the build script
links the `[]` unit. That holds whether or not Cargo copied a library to
`target/debug/`.

## Findings

1. **Cargo no longer copies rlibs to `target/<profile>/`.** The 2026-12-11
   nightly stops on every channel, including `stable-channel`. Any rlib
   already declared in the build output has to come from the unit's own
   directory. This could reach stable in 1.102 if the nightly behavior
   ships unchanged.
2. **Nothing identifies the workspace's own unit.**
   - Rustc gets `CARGO_PRIMARY_PACKAGE=1` for both units of `shared`, on all
     five releases.
   - `compiler-artifact` records carry features and profile, but no unit
     kind (host or target) and no dependency edge.
   - `--unit-graph` and `-Zbuild-analysis` would identify the unit, but both
     are unstable.
   - The binary `cargo` contains `__CARGO_TEMPORARY_STOP_RLIB_UPLIFT_OPT_OUT`.
     It is private, it is documented as temporary, and on the default nightly
     it would restore copies of stub rlibs.

   Two more sources were rejected:
   - Linker-shim evidence covers only libraries that a binary links.
   - Rustc-wrapper evidence is optional, the build controls it, and it sees
     nothing for fresh units.

   Choosing by features or profile would mean reimplementing Cargo's
   resolver, which is guessing. **Result: bounded, not resolved.** When there
   is no copy in `target/<profile>/`, the build fails before anything is
   delivered. The diagnostic names each candidate with its features, opt
   level and debuginfo, then gives the fix: enable the same features on every
   dependency entry for the package, and do not change it with a build
   override. With matching features Cargo builds a single unit on every
   release probed (`same` rows). When Cargo still copies a library to the
   declared output, as stable 1.100 and older do, that copy names the unit
   and is used.
3. **Nightly rlibs were metadata stubs, and the collector delivered them
   without an error.**
   - The 2026-12-11 nightly passes rustc `-Z embed-metadata=no`, so the
     crate metadata exists only in the `.rmeta`.
   - The rlib copied to `target/debug/lib<crate>.rlib` failed with
     `only metadata stub found for rlib dependency` in any `rustc --extern`
     consumer.
   - No Anneal action reads these files. `anneal stage` and `[lib:…]`
     selections export them.
4. **Embedded metadata can be checked by containment.**
   - A complete rlib's `lib.rmeta` archive member holds the reported `.rmeta`
     bytes verbatim, wrapped in an object file, at offset 312 on macOS.
     Checked on 1.85.1, 1.88, 1.99.1, 1.100, the February nightly, and the
     December nightly with embedding.
   - A stub member (about 456 bytes) does not contain it.
   - The member is not byte-equal to the `.rmeta`, so the check looks for
     the bytes inside the member rather than comparing the two whole.

## Changes

- `crates/anneal-rules/src/cargo_workspace/mod.rs`: only the `build` action
  passes `--config unstable.embed-metadata=true`.
  - Nightly honours it.
  - Stable 1.74 through 1.100 ignore it with no output.
  - The 2026-02-10 nightly and the Nix stable 1.95.0 print one
    `unused config key` warning and continue.
  - It is passed as argv rather than as `CARGO_UNSTABLE_EMBED_METADATA`. The
    rustc wrapper hashes Cargo's environment into rustc keys, so an
    environment variable would split the keys. The flag changes rustc's argv
    only on Cargo releases that would otherwise have produced stubs.
- `crates/anneal-exec/src/cargo_artifacts.rs`, marker
  `anneal-cargo-artifacts-v3`:
  - Each `.rlib` from an ordinary library build is delivered only if its
    `lib.rmeta` member contains the `.rmeta` that Cargo reported for the
    same unit.
  - Both files are opened pinned and without following symlinks, and must
    sit inside the private `target`.
  - Supports BSD and GNU `ar` member names.
  - Fails closed on a missing, empty, truncated or non-archive input, on a
    stub, and on a forged record that pairs an rlib with another unit's
    `.rmeta`. The error names `-Zembed-metadata=no` as the cause.
  - A copy already at its declared output is checked in place.
  - The duplicate-unit error now lists each candidate unit and the fix.
  - The marker bump changes the identity of the unit `test-compile` action
    once.
- `crates/anneal-rustc-wrapper/src/main.rs`: test only. It confirms that the
  rustc key already separates stub from complete builds and tracks the
  `.rmeta` behind an `--extern`.

## Evidence (macOS aarch64, Nix toolchain 1.95.0, offline, `-j2`)

| Suite | Result |
| --- | --- |
| `anneal-exec` `cargo_artifacts` unit tests (24), new: the nightly-shaped duplicate is never picked and both units are named; a copy keeps only its own metadata; complete GNU and BSD rlibs; stub, partial member, not an archive, no member, truncated member, forged pairing, symlinked `.rmeta`; in-place copies verified | pass |
| `anneal-rules` `cargo_workspace` (19), new: only `build` requests embedded metadata, by argv, with no `CARGO_UNSTABLE_*` env | pass |
| `anneal-rustc-wrapper` (12), new `metadata_stub_builds_and_rmeta_externs_key_separately` | pass |
| `anneal-analysis` `confidence_artifacts` (2), new: the delivered rlib of a workspace with a build-dependency links alone in `rustc --extern` and runs; a `-Zembed-metadata=no` build (`RUSTC_BOOTSTRAP`, `.cargo/config.toml`) fails closed with no outputs | pass |
| `anneal-analysis` `cargo_workspace` (29) | pass |
| `cargo clippy -D warnings` on the three crates and the new test, `rustfmt --check` (edition 2021) on the touched files | clean |

The full matrix and Linux runs belong to the integrated qualification. This
run covers only the focused macOS tests.

## Remaining limits

- **Duplicate units.** These still fail on Cargo releases that no longer copy
  rlibs, possibly including stable 1.102. Resolving them soundly needs a
  stable unit graph or an identified root unit from Cargo. See the
  [export policy](#export-policy).
- **Workspace-test reuse on the new layout.** The wrapper's `workspace-test`
  reuse accepts a library only when its out-dir is `target/debug/deps`. It
  also rejects any `-Z` argument. Stable 1.100 and nightly write libraries to
  `target/debug/build/<pkg>/<hash>/out`, so reuse switches off and the
  library compiles normally. This is correct but slower, and is not changed
  here.
- **Metadata check scope.** The check runs only when Cargo reports a `.rmeta`
  for the unit. Every release probed reports one. If Cargo reported none,
  the check would be skipped.

## Export policy

Keep the user-facing library groups for existing consumers. When there is
no unique candidate, report the choices and refuse to guess. Where the
project can use the same features in both dependency roles, unifying the
units avoids the ambiguity. See the [integrated checks](confidence.md).

## Commands

```sh
# Dated nightly, provisioned by Anneal into the scratch directory (sealed env).
NB=$(scripts/confidence-artifacts/provision-nightly.sh target/confidence/artifacts 2026-12-17)
T=~/.rustup/toolchains
python3 -B scripts/confidence-artifacts/probe.py run \
  --toolchain floor=$T/1.88.0-aarch64-apple-darwin/bin \
  --toolchain recent=$T/1.99.1-aarch64-apple-darwin/bin \
  --toolchain stable=$T/1.100.0-aarch64-apple-darwin/bin \
  --toolchain nightly-feb=$T/nightly-2026-02-10-aarch64-apple-darwin/bin \
  --toolchain nightly=$NB \
  --scratch "$PWD/target/confidence/artifacts/probe" \
  --out "$PWD/target/confidence/artifacts/probe.jsonl"
python3 -B scripts/confidence-artifacts/probe.py report target/confidence/artifacts/probe.jsonl

D="nix develop $PWD/target/virtualization/dev-profile --command"
$D cargo test -p anneal-exec --lib cargo_artifacts --locked --offline -j2
$D cargo test -p anneal-rules --lib cargo_workspace --locked --offline -j2
$D cargo test -p anneal-rustc-wrapper --locked --offline -j2
$D cargo test -p anneal-analysis --test confidence_artifacts --test cargo_workspace --locked --offline -j2
```

Toolchains:

- 1.88.0, 1.99.1, 1.100.0 and nightly-2026-02-10: existing rustup
  installations, used read-only. Nothing was installed.
- Nightly 2026-12-17: provisioned by Anneal from
  `static.rust-lang.org/dist/2026-12-17` into the scratch toolchain cache. It
  reports cargo 1.102.0-nightly (7eba9fe95 2026-12-11) and rustc 2026-12-16.
