# Cargo build output contract (2026-12-17)

Fix for [gap 5](../cargo-compatibility.md#known-gaps): nightly Cargo
(1.102.0-nightly, 2026-12-16) no longer copies workspace library rlibs into
`target/<profile>/`, so every `cargo_workspace build` that declares
`target/debug/lib<crate>.rlib` failed with `action did not produce declared
output`.

The [follow-up](confidence-artifacts.md) introduced
`anneal-cargo-artifacts-v3`, requests embedded metadata for library builds
and verifies the reported metadata against the exported archive. The v2
description below records the earlier implementation.

## Contract audit

The build action's declared outputs are user facing, and their paths are
unchanged:

| Output | Declared path | Exposed as |
| --- | --- | --- |
| Member `lib`/`rlib` | `target/<profile>/lib<stem>.rlib` | `[lib:<package>]`, `[libs]`, default files |
| Member `cdylib`/`dylib` | `target/<profile>/lib<stem>.{so,dylib}` | same |
| Member `staticlib` | `target/<profile>/lib<stem>.a` | same |
| Member binary | `target/<profile>/<bin>` (executable) | `[bin:<name>]`, `[bins]`, default files |
| Proc-macro-only workspace | `target/.anneal-build.ok` stamp | default files |

No Anneal action consumes these files internally. `anneal stage` and
`[lib:…]`/`[bin:…]` selections consume them directly, so the paths, groups and
output names remain the contract. Cargo's intermediate files (`.rmeta`,
`deps/`, per-unit build directories) are not part of it.

## Change

The executor's structured Cargo collector (`anneal-exec` `cargo_artifacts`,
previously limited to unit-test executables) now also serves the build:

- Both the unit `test-compile` and the `build` action run as
  `sh -c <script> anneal-cargo-artifacts-v2 <request> cargo <args>…`. The
  script drops the request and adds `--message-format=json`. Cargo's
  arguments remain literal argv entries rather than shell text. The marker
  moved from `-unit-artifacts-v1` to `-artifacts-v2`, which changes the
  identity of the unit `test-compile` action once.
- Each request entry names a package, target, kind, source path, the
  declared output name and `test` (the test harness, or the ordinary build
  unit). Cargo's `compiler-artifact` records are matched on all of these.
  A binary or test entry takes the record's `executable`. A library build
  entry takes the reported file whose extension matches the declared output.
  Cargo decides whether that file is in `deps/`, a per-unit build directory
  or an uplifted copy.
- When Cargo builds a library more than once, such as a member that is also
  a build dependency with other features, the copy Cargo reports at the
  declared output identifies the workspace's unit (stable uplift). If Cargo
  reports no such copy, the result is ambiguous and the action fails.
- An artifact already at its declared output is checked (pinned, no-follow,
  regular file) and left in place. Any other artifact is copied with pinned
  opens. Executables get mode 0755, and libraries keep Cargo's mode.
- On a Cargo failure, the build reports rendered compiler errors and the end
  of stderr instead of raw stderr.
- The rule builds the library outputs for the rlib and the extra crate types
  in a single loop. It no longer keeps two near-identical blocks.

Unchanged: cached and fresh-unit runs (Cargo emits records for fresh units),
undeclared or unsafe outputs, paths outside the sandbox `target`, symlinks on
either side, forged records (at most ambiguous), duplicate `build-finished`
records, and Native mode (fails closed).

## Evidence (macOS aarch64, Nix toolchain, offline)

| Suite | Result |
| --- | --- |
| `anneal-exec` `cargo_artifacts` unit tests (18), including the nightly `build/<pkg>/<hash>/out` layout, `deps/` without uplift, uplift preference, extension selection, forged and outside paths, symlinked uplifted output | pass |
| `anneal-rules` `cargo_workspace` (18) | pass |
| `anneal-analysis` `cargo_workspace` (29), including new `build_outputs_resolve_from_structured_cargo_messages` (a lib also built as a feature-decoupled build dependency, two bins, cached, warm all-fresh rerun, bins executed) and `build_failure_reports_rendered_compiler_errors` | pass |
| `anneal-analysis` `cargo_git`, `cargo_fetch` (1 network test ignored), `axes`, `external_workspace`, `materialize_exclusion`, `native_libs`, `snapshot_neutrality`, `rustc_cache`, `protobuf`, `nickel_to_cargo` | pass |
| `anneal-cli` `stage` | pass |

The [integrated qualification](../cargo-compatibility.md) found a second
layout assumption in the selected-test runner. It expected executables
under `target/debug/deps`. Capture and replay now check that Cargo selected
a regular executable inside the private target. All 27 steps passed on
the December 17 nightly on macOS and Linux arm64 with a portable wrapper.
The build and test failure reports also retain sealed sandbox hints.

## Known limit

On a Cargo that does not uplift rlibs, a workspace library that Cargo builds
twice (for example, as a normal dependency and as a build dependency with
different features or profile) is ambiguous. The build fails closed and
names both files. Stable versions through 1.100 retained the copy in our tests.
The 1.102 nightly also omits it under simulated stable defaults.
The compatibility fixture has no such member. Cargo's JSON messages do not identify the root unit, and
`--unit-graph` is unstable.
