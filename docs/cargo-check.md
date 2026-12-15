# Checking Cargo workspaces and selecting test binaries

Given `cargo_workspace(name = "rust")` in the root BUILD file, check all workspace members with either command.

```sh
anneal check //:rust
anneal build '//:rust[check]'
```

The `[check]` group runs `cargo check --offline --locked --workspace --all-targets`.
Cargo checks libraries, binaries, examples, tests and benches under the configured
features and profile. It can compile and run build scripts and procedural macros.
It skips running tests and linking final application binaries. A successful
check produces a single success stamp, so an identical request can hit Anneal's
action cache. Compiler errors fail the action and retain Cargo's diagnostics.

The check uses the build's toolchains, native libraries, generated data, vendored
dependencies, environment and Rust flags. In incremental mode it shares the
workspace's managed Cargo target directory. In hermetic mode it has no writable
state carried over from an earlier run. Ordinary builds and tests skip the check.

## Run one test binary

For a workspace member whose Cargo package name is `api-server`, use the
package name exactly as written in the manifest. Quote the label so the shell
leaves the brackets intact.

| Command | Cargo target within the package |
| --- | --- |
| `anneal test '//:rust[test:unit:api-server]'` | Library unit tests (`--lib`) |
| `anneal test '//:rust[test:bin:api-server:serve]'` | Unit tests in the `serve` binary (`--bin serve`) |
| `anneal test '//:rust[test:integration:api-server:health]'` | The `health` integration test, usually `tests/health.rs` (`--test health`) |

Each selector runs one `cargo test --package api-server` invocation with the
corresponding flag. Cargo builds the dependencies and any binaries the selected
test needs. Compilation and execution happen in the same sandbox, so tests can
use `CARGO_BIN_EXE_*`, `CARGO_MANIFEST_DIR` and workspace fixtures. A typo in the
selector reports the available groups.

Selectors address whole test binaries. Use `--case` for individual libtest
functions. Doctests have no separate labels. Cargo resolves enabled features for the selected
package, and a feature-gated target still needs its required features. The
selected action includes the workspace source tree in its cache key, so even
an edit to a sibling file can cause a rerun.

Use `anneal test //:rust` for the full suite. It keeps the shared unit test
compilation, per-binary runs, and workspace-wide integration and documentation
test commands. The per-selection Cargo commands are created only when requested.

## Run one test case

```sh
anneal test '//:rust[test:unit:api-server]' --case tests::rejects_empty_request
anneal test --failed
```

Use the full libtest name, including module prefixes, with a unit, binary or
integration selector. Anneal passes the name as one literal argument with
`--exact`. The case affects the action key and is saved for failure retries.
A successful exit without a matching passing case is an error. This catches
typos, ignored tests and unsupported harness output. Sharding operates on
test actions, so it cannot be combined with `--case`.

## What stays warm

In incremental mode, builds, checks and the full suite's `cargo test --no-run`
step share the managed `target/` directory. Each action that runs tests gets a
fresh sandbox on a cache miss. Selected tests, integration tests and doctests
compile there too, so they may rebuild dependencies. Files a test creates in
its package or in `target/` cannot affect later builds or checks.

Anneal reuses successful Cargo test actions. It skips caching failures from
commands that both compile and run tests. A wrapper connection failure can
otherwise look like a failed test and persist after the machine recovers.


## Private target copies on Linux

```python
cargo_workspace(name = "rust", warm_tests = True)
```

This opt-in lets incremental selected tests, integration tests and doctests
start with a **private copy** of an existing Cargo target after a matching
build or check. Anneal stages declared sources separately and preserves
fingerprint timestamps. It releases the warm lock before running Cargo.
Test writes never flow back to the committed target or into owner snapshots.

Use this only if tests work independently of what was previously built
under `target/`. Old artifacts can be visible to the test. A large target can
cost substantial temporary space and I/O on filesystems without cheap copies.
The default stays off. Missing or drifted inputs, symlinks in the target,
unsupported input layouts or a failed copy cause a fresh run. Hermetic
execution and macOS use fresh sandboxes. Linux has a stable in-sandbox path
for paths embedded by Cargo and rustc. See the [measurement](benchmarks/test-seed.md).
