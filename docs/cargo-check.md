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
workspace's managed Cargo target directory. On macOS, builds with
`--debug-info none` use a separate target directory. Their compiler paths are
remapped for reuse across checkouts. Cargo cannot see that wrapper change
when checking freshness, so checks and tests keep their own unremapped state. In hermetic mode it has no writable
state carried over from an earlier run. Ordinary builds and tests skip the check.

## Run the workspace suite

Ordinary suites run unit binaries separately and select integration binaries
by name with `--test`. A failing unit case no longer runs a second time under
the integration label. If an integration test requires features, or a disabled
sibling shares a selected name, Cargo resolves eligibility in one combined
`--workspace --tests --no-fail-fast` action. This keeps native feature and
target selection intact with coarser caching and retries for those suites.
Doctests keep their own action.

For separate unit binaries Anneal reads Cargo's JSON artifact stream. It
requires a successful finish and one test executable per requested package,
target kind, target name and source path. Missing or ambiguous records fail
the compile step. Anneal copies only regular files under the sandbox target
directory into declared outputs, without following symlinks.

## Run one test binary

For a workspace member whose Cargo package name is `api-server`, use the
package name exactly as written in the manifest. Quote the label so the shell
leaves the brackets intact.

| Command | Cargo target within the package |
| --- | --- |
| `anneal test '//:rust[test:unit:api-server]'` | Library unit tests (`--lib`) |
| `anneal test '//:rust[test:bin:api-server:serve]'` | Unit tests in the `serve` binary (`--bin serve`) |
| `anneal test '//:rust[test:integration:api-server:health]'` | The `health` integration test, usually `tests/health.rs` (`--test health`) |

By default each selector runs one `cargo test --package api-server` invocation with the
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


## Measuring a source edit

Run the same selection after an edit with `-v` to see the time spent on
analysis, preparing the sandbox, running Cargo and cleaning up.

```sh
anneal test -v '//:rust[test:unit:api-server]' --case tests::rejects_empty_request
```

Check that the test actually ran. A fully cached invocation only reports
front-end time. For an executed test, `materialize` includes preparing
dependencies, `run` includes compilation and the test itself, and `teardown`
includes removing the sandbox. Actions may overlap. Use `-v --json` to get
`actions[].cargo_test` on executed incremental selectors, including the state,
direct-launch flag and phase durations in milliseconds. The normal JSON
report and `--write-timings` sharding format stay unchanged.

## Incremental compilation for selected tests

For repeated edits to one test binary, try these [developer settings](settings.md)
in `.anneal/config.toml` or `~/.config/anneal/config.toml`.

```toml
[cargo]
incremental_tests = true
reuse_vendor = true
```

Only `incremental_tests` is required. It applies to selected unit, binary and
integration tests in debug, incremental mode. Use matching `anneal` and
`anneal-rustc-wrapper` binaries. Ordinary builds, checks, whole-suite runs,
release profiles and hermetic actions keep their existing settings.

On a miss Anneal creates a fresh sandbox at a stable path and sets
`CARGO_INCREMENTAL=1`. For native tests, Cargo builds the binary and calls
Anneal's runner with the executable, package directory and environment.
The runner records them in the sandbox's temporary directory. Anneal moves
rustc's incremental directory into private warm storage, separating any
hard-linked objects. The runner then removes the record and launches the
test in the same sandbox with the requested case filter. This avoids a
second Cargo dependency check. Paths embedded by Cargo stay valid. Test
writes never enter the compiler checkpoint.

A project runner, alternate build target, custom Cargo home, config include
or unrecognized Cargo configuration keeps the two-step
`cargo test --no-run` and `cargo test` path. This respects custom launch
behavior. When the linked binary is already available, Cargo runs once
with its normal freshness checks.

On macOS, a repository-root `.cargo/config.toml` above a local sandbox
can make Cargo's ancestor search fail during metadata discovery, before
Anneal plans the test launch. Keeping the Cargo workspace and its config
in a package subdirectory avoids that lookup.

A failed compilation never publishes partial state. When every
rustc file can be privately cloned, the last good checkpoint survives a
compiler error. Other filesystems move the state into the sandbox, so fixing a
compiler error may require a cold compile. A failed test can still reuse a
successful compilation on retry.

Use `anneal test -v` to see which state was available on an executed test.
Within the run phase, `Cargo compile` includes dependency lookups, rustc and
linking. `checkpoint` covers validation, restoration and saving. `Cargo test`
measures launching and running the test. Look for `Cargo test launch: direct`
when the runner used the recorded launch. Otherwise the test duration also
includes Cargo startup and freshness checks. A linked case switch can show
zero compile time.

When Anneal falls back, `-v` explains why. The corresponding optional
`actions[].cargo_test.fallback` field in `--json` distinguishes a missing
checkpoint, changed inputs or checkpoint contents, unavailable filesystem
cloning, an unsupported configuration and restore or publication failures.
The separate `state` field describes the path taken. A missing checkpoint
on the first request is expected.

For a project that has [audited its vendor macros](sandboxing.md#checking-vendor-macro-inputs),
selected incremental tests can also reuse compiled vendored libraries that
consume procedural macros. See the [edit measurements](benchmarks/edit-agents.md).
The JSON field `rustc.vendor_test_hits` counts these hits within `rustc.hits`.
A test result cache hit skips the entire execution and contributes no compiler hits.

| Cargo test state | What Anneal supplied |
| --- | --- |
| `cold` | No previous compilation. An edit to a manifest, lockfile, build script, non-Rust fixture, toolchain or configuration starts here. |
| `incremental` | Rustc's query and code generation cache. Cargo starts with fresh fingerprints and relinks changed code. |
| `dependencies` | Private dependency state alongside rustc’s incremental state. With the opt-in audit, unchanged workspace libraries can also retain their fingerprints. |
| `linked` | A private copy of the compiled target after an exact match on all compiler inputs. Cargo still checks freshness and runs the requested case. |
| `checkpoint skipped` | Anneal could not store the compiler state. The test still runs. |

Case switching benefits most on clone-capable filesystems. When running
`--case` there, Anneal also saves a private copy of the linked target.
Changing even one source file rules out reuse of that test executable. With
`reuse_vendor`, macOS can reuse the vendor tree independently. On Linux the
selected compiler checkpoint takes precedence over importing a build target.

On Linux without filesystem clones, the checkout can also retain private
copies of compiler-cache artifacts from `target/debug/deps`. This applies
to `.rlib`, `.rmeta` and `.so` files of at least 16 KiB. Tests can still write
their own files. After the test exits, Anneal moves unchanged, single-link
files into the checkpoint. Each new sandbox starts without those libraries.
Only an ordinary compiler-cache hit can request one. Anneal checks the mode
and SHA-256 digest, refreshes the timestamp and moves the private file back.
An unavailable or invalid file falls back to the ordinary cache copy.
The private files never alias the shared store.

In `anneal test --json`, `rustc.reused_bytes` counts logical bytes moved
from private storage and `rustc.copied_bytes` counts fallback file copies
during compiler hits. These exclude reflinks, dep-info rewrites, compiler
output writes and other I/O. A test verdict hit skips this work altogether.
See [Linux write measurements](benchmarks/edit-agents.md#private-compiler-artifacts).

This is a local development option. Each selected binary can keep one
potentially large checkpoint per checkout. After a successful compile Anneal
drops superseded rustc sessions when it recognizes a single new completed
session for that crate. Ambiguous layouts remain intact. A personal
[`cache.test_max_size` budget](retention.md) limits retained checkpoints across
binaries in each checkout.
Validation relies on reliable local file identities and change timestamps.
Incremental outputs can differ byte-for-byte from clean compilations. The
checkpoint stays local and Anneal caps the test verdict at the local cache
tier. Use hermetic tests for clean verification. See the
[measurements](benchmarks/test-seed.md#incremental-compilation-and-case-switching).

### Reusing registry builds between edits

For repeated edits to a selected debug test, an audited project can opt in
to keeping Cargo's registry dependencies in the private checkpoint. This
requires a filesystem with copy-on-write clones and the native test runner.
The setting defaults to false.

```python
cargo_workspace(
    name = "rust",
    incremental_tests = True,
    vendor_proc_macro_inputs = [],
    reuse_test_dependencies = True,
)
```

**Audit the extra inputs first.** With this option, the list must cover
every additional workspace file read while building registry dependencies,
including reads by build scripts and procedural macros. An empty list
asserts that there are none. Missing inputs can produce stale results.
Leave the option off if those reads cannot be enumerated. For a clean run
use `--exec-mode hermetic`.

Anneal checks the private pre-test inventory, sandbox path, command,
toolchains, environment, vendor tree, manifests, lockfile, non-Rust files,
`build.rs` files and declared inputs. On an ordinary Rust edit it clones
the private target into the sandbox. Unchanged inputs recover their recorded
timestamps. Changed inputs get timestamps newer than the checkpoint, even
when the edit preserves file size and timestamp. New paths invalidate the
workspace sources because a new file can change Rust module resolution.
Cargo decides which units to rebuild.

Anneal marks each workspace build script’s staged source newer than the
checkpoint. Cargo then reruns the script and rebuilds its dependents.
This works even when a script omits a file from its rerun directives.
It can cost extra work on unrelated edits. A script that rewrites a staged
input can require a second Cargo pass. The checkpoint treats the private
target directory as a whole and leaves Cargo’s fingerprint files alone.
Tests run after checkpoint publication, so their writes stay disposable.

The same option lets Anneal's compiler cache reuse unchanged workspace
`lib` and `rlib` outputs and standalone build script executables. This part
also works on filesystems without clones. Cargo still **runs** workspace
build scripts on every edit. A script can read a changed file at runtime
even when its compiled executable is unchanged.

The cache checks paths, compiler arguments, environment, dependency contents,
generated files in `OUT_DIR`, and rustc's file and environment dependencies.
Adding or removing a source path also invalidates the key. Workspace units
that may consume procedural macros, build scripts with external crates, and
test binaries bypass this cache. Only compiler outputs enter the local store.
The incremental query graph stays private to the checkout. The JSON field
`rustc.workspace_test_hits` counts these hits within `rustc.hits`.
Use `--verify-macro-inputs` to run a clean check without compiler reuse.
See the [workspace edit measurements](benchmarks/workspace-cache.md).

The registry checkpoint supports crates.io packages supplied by Anneal or a
committed vendor directory. Git sources, ambiguous package names, registry
dependencies on path packages, unsupported layouts and failed clones fall
back to normal compilation. A saved target costs additional disk space per
selected binary, including runs without `--case`. Use
[`cache.test_max_size`](retention.md) to bound it.

### Source directories between edits

Selected incremental tests can keep one private source directory per checkout.
Anneal considers the largest top-level group by file count, excluding hidden
directories, `vendor` and `target`. It must contain at least 64 plain read-only
inputs, no outputs and at most 128 MiB of file contents. These thresholds
limit the cost of scanning small projects and retaining large fixtures.
The directory is ordinary warm storage, separate from the compiler checkpoint
budget. [Warm cleanup](retention.md) can remove it.

Anneal moves the directory into a fresh sandbox for exclusive use. It checks
the declared paths and a saved inventory of names, file identities, modes,
sizes and timestamps. Only changed inputs need new private copies. Unexpected
files, links, deleted paths or a damaged record cause fresh staging. Anneal
compares the inventory again after execution and discards the directory if
a test changed it. This optimization relies on reliable local change times.
See [the staging benchmark](benchmarks/edit-agents.md#selected-test-launch-and-staging).

### Sharing compiled dependencies on Linux

For multiple worktrees on a Linux filesystem without reflinks, try the
following in your personal settings or in `.anneal/config.toml`.

```toml
[cargo]
incremental_tests = true
shared_test_artifacts = true
```

For a single run, use `--incremental-tests true --shared-test-artifacts true`
with a selected debug test in incremental mode. Sharing is experimental and
off by default. It changes the visible filesystem and has a separate action
key. The automatic profiles leave it off.

Each compilation starts with an empty directory outside the sandbox.
After a compiler-cache hit, Anneal can hardlink the exact cached library
into that directory and create a symlink in `target/debug/deps`. The
compiler sees the directory as a read-only mount at `/.anneal-test-deps`.
Only the requested files are present. Once compilation finishes, Anneal
stops adding links and mounts the directory under a private writable
OverlayFS layer for the test. Writing through a symlink copies the file
into that test's temporary layer. The layer and links are discarded on
exit. Other worktrees can read the same underlying store file throughout.

Use the private default if build scripts write to compiled dependencies,
or if your project depends on library paths being regular files, link
counts or particular timestamps. A write to a large shared file during
testing can consume temporary memory. On the two-step path, Cargo can request the same
library again because the original timestamp is preserved. The wrapper
checks the guest-visible bytes against the requested digest on those
repeat hits. Extra checks and Cargo work can increase latency.

Sharing needs a common local store, hardlink-compatible storage for the
store and sandbox, and bubblewrap with working `--tmp-overlay` support.
Anneal probes the mount before use. Unsupported systems keep using private
files, and filesystems with reflinks keep using clones. Cold compilations
and ineligible files can still leave private files in the checkpoint.
The rustc incremental directory remains private in every mode.

`anneal test --json` reports the logical size of newly shared compiler hits
in `rustc.shared_bytes`. A second lookup of the same mounted file adds a
hit without counting those bytes twice. See the
[worktree storage measurements](benchmarks/edit-agents.md#shared-compiler-artifacts).

## Opting into reuse for tests

In your [developer settings](settings.md) choose the behavior you need.

```toml
[cargo]
reuse_vendor = true       # macOS
seed_test_target = true   # Linux
```

`warm_tests = true` sets both. Existing BUILD attributes remain supported.

The default is off. This option applies to incremental Cargo test commands.
Hermetic execution keeps its usual isolated inputs.

### Private package trees on macOS

For workspaces with a lockfile and no checked-in `vendor/`, the first
eligible test publishes a directory view keyed by package names and tree
digests. Each test gets a private copy-on-write clone of that set. Concurrent
tests and worktrees using the same store can use the view at the same time.
Seatbelt denies writes to the staged vendor directory.

Anneal verifies existing views against the tree manifests and file contents.
If it detects drift it builds a private replacement from verified objects.
It leaves the original view alone because another reader may be using it.
When the volume cannot clone the directory, Anneal stages individual inputs.
`anneal cache gc` can reclaim unreferenced views. Previously saved vendor
directories follow the [warm storage retention policy](retention.md).

### Private target copies on Linux

This opt-in lets incremental selected tests, integration tests and doctests
start with a **private copy** of an existing Cargo target after a matching
build or check. Anneal stages declared sources separately and preserves
fingerprint timestamps. It releases the warm lock before running Cargo.
Test writes never flow back to the committed target or into owner snapshots.

Use this only if tests work independently of what was previously built
under `target/`. Old artifacts can be visible to the test. A large target can
cost substantial temporary space and I/O on filesystems without cheap copies.
The default stays off. Missing or drifted inputs, symlinks in the target,
unsupported input layouts or a failed copy cause a fresh run.
Linux has a stable in-sandbox path
for paths embedded by Cargo and rustc. See the [measurement](benchmarks/test-seed.md).
