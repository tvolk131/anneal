# Sandboxing, snapshots, and warm state

> **Status:** Current implementation mechanics, updated December 17, 2026.
> The normative rule-author guarantee is the
> [`Sealed Sandbox Contract`](sandbox-contract.md). This document explains how the executor
> realizes that boundary and where current limitations remain.

## 1. Materialization and isolation are separate

Every action starts from two layers:

1. **Materialization** places declared source blobs and producer outputs at their action-relative
   paths and captures declared outputs afterward.
2. **Isolation** determines what other filesystem, network, process, and environment surfaces
   the command can observe.

The materialization model is shared across platforms. The isolation backend is platform-specific.

## 2. Store-safe input materialization

| Platform | Ordinary declared input | Writable declared input | CAS safety |
|---|---|---|---|
| Linux | Private file or verified tree view, bound read-only by bubblewrap | Private copy by default | No writable bind of a shared view |
| macOS/APFS | `clonefile` copy-on-write clone plus read-only permissions | Private copy | Clone has a distinct inode; writes cannot modify the CAS blob |
| Fallback/cross-volume | Copy plus read-only permissions | Private copy | Distinct file |

Writable inputs exist for native tools that perform harmless atomic replacement or bookkeeping
on files whose original digest still defines the action. They are private sandbox copies, never
permission to modify repository or CAS content.

Declared outputs are captured only from their declared paths. Missing or unexpected outputs are
handled according to the action's output contract; output path identity still has a known digest
gap tracked in [`TODO.md`](../TODO.md).

### Directory staging

On APFS, eligible large tree inputs use a private copy-on-write clone of
a store template. The first use materializes verified blobs. Each later use
clones the directory and checks the original through a pinned descriptor
before exposing the clone. The metadata check includes file identity,
mode, size, modification and status change times, flags and link count.
This assumes a trusted local store and reliable filesystem timestamps.
The action can write to its copy without altering the template or the CAS.
Setting `ANNEAL_TREE_CLONE=0` selects individual file staging for these
inputs. Unsupported volumes and unsafe link layouts use that path too.

Sealed Linux actions normally bind individual read-only files. When their
number would exceed bubblewrap's argument limit, Anneal groups inputs
by directory and keeps declared writes on writable mounts. A directory
made read-only this way cannot accept an undeclared scratch file.
Keep temporary writes in `TMPDIR` or a declared writable subtree. If
the remaining mounts cannot fit, Anneal reports the affected directory.
An action can request grouping at smaller sizes by declaring
`ANNEAL_LINUX_GROUP_READ_ONLY_INPUTS=1` in its environment.

A separate experiment allows a writable dependency tree to use a temporary
Linux overlay. Only uncached, stateless actions declaring
`ANNEAL_LINUX_WRITABLE_TREE_OVERLAY=1` qualify. The tree must be disjoint
from all other inputs and outputs. Anneal probes the sandbox filesystem,
then shares a read-only lower layer and creates a disposable upper directory
on that filesystem. An unsupported host uses a private copy. Overlay
directory renames can fail with `EXDEV`. Even chmod can copy an entire
lower file into the upper directory. The [memory experiment](benchmarks/virtualization-ram.md)
found that bubblewrap 0.11.2 could not cap the temporary RAM overlay.
Putting these writes beside the sandbox avoids that unbounded RAM allocation.
No rule enables this by default. Both Linux settings belong to the action environment.

### Cargo package trees

With a committed `Cargo.lock` and no checked-in `vendor/`, each registry
archive feeds a separate extraction action. On a local and remote Anneal
cache miss for a canonical crates.io URL, Anneal looks for the exact
`.crate` file in Cargo's default registry caches under
`$CARGO_HOME/registry/cache` (normally `~/.cargo/registry/cache`). It
streams a private copy into the store, verifying the lockfile SHA-256
before publishing it. A verified import counts as a local hit. Missing,
unreadable, or mismatched archives fall back to the usual pinned download.
Anneal never modifies Cargo's archive or uses its unpacked sources.

The scheduler can unpack independent archives
concurrently within the normal job limit. Each extraction uses a separate
sandbox and produces one tree containing the package and its Cargo checksum
file. A failed extraction skips dependent builds. Successful siblings remain
reusable. The compressed archive is eligible for remote transfer. Anneal
keeps expanded package results local to avoid a transfer per source file.

The package key includes its path, archive digest, extraction command and
runtime. Workspace labels and unrelated pins do not affect it. The merged
`.cargo/config.toml` belongs to the consuming Cargo action. The lockfile and
merged config also partition private Cargo state. In fetch mode, routed
`data` cannot occupy `vendor/` or `.cargo/`.

In fetch mode, sealed Linux builds mount one read-only `vendor/` directory.
Its key covers the sorted package directory names and their tree digests.
Only the selected packages are visible. Checkouts with the same set share
`store/trees/set-<digest>/root`, published by atomic rename. Changing a pin
requires staging a new directory from the cached files. Unchanged packages
keep their extraction results. The membership index sits outside the mount
so exclusive GC can drop a view when any member is no longer live.

Package digests and paths enter the warm key because these files bypass
per-file synchronization. On macOS,
[eligible incremental tests](cargo-check.md#private-package-trees-on-macos)
can clone the same package set into separate sandboxes. Both platforms keep writable Cargo `target/` directories private.

### Concurrent package downloads and extraction

Processes sharing the local store coordinate fixed-output fetches and Cargo
package extractions. A local hit needs no producer lock. On a miss, the executor
claims one key and repeats the same cache lookup before doing work.

- A SHA-256 download uses the pinned digest, so even two mirrors can share
  the file. Each caller retains its own logical output name.
- A SHA-512 download uses the fetch action key. The producer verifies the
  integrity pin and publishes the mapping to the SHA-256 blob. Matching npm
  fetches can reuse that mapping across target labels.
- A Cargo extraction uses the resolved action key. The executor checks the
  declared tree outputs, their child blobs and the requesting build's
  provenance requirements again after waiting.

The producer releases its claim after local publication, before uploading to
a remote cache. Failure or process exit also releases the claim. Another
worker can retry. A cancelled waiter stops waiting. After 10 seconds or a
locking error, a worker can repeat work under the usual verification rules.
These locks coordinate processes on the same filesystem, not remote clients.

### Concurrent compiler misses

Independent builds using the same local store and `anneal-rustc-wrapper`
coordinate cache misses automatically. Local hits take no producer lock.
On a miss, one process claims the lookup key and checks the cache again.
The first key identifies a dependency list. Each wrapper hashes its own
inputs to derive the second key before reusing any compiler output. Both
lookups retain the usual provenance checks.

The wrapper holds its miss connection open through compilation and publication.
A failed or killed wrapper releases the claim when its socket closes. The
server waits at most 120 seconds for that close. A competing lookup waits
up to 10 seconds per key, then checks for a result and can compile independently.
Lock errors also allow duplicate work. Exclusive GC removes idle lock files.
The CLI's peer count includes dependency-list lookups, so it can differ from
the number of crate hits.

## 3. Linux sealed execution

Linux sealed actions run through Bubblewrap. The prepared `/work` tree, private home/temp paths,
synthetic account files, declared toolchain roots, a private proc/device view, and explicitly
allowed runtime surfaces form the visible filesystem.

The wrapper:

- uses user, mount, PID, IPC, UTS, and network namespaces;
- denies network by default;
- enables network only for fixed-output actions carrying that capability;
- supplies normalized UID/GID, hostname, environment, home, temp, and working paths;
- disconnects parent standard input and closes inherited file descriptors above stderr;
- fails before command execution if the required sandbox backend cannot be used.

For Linux Node actions backed entirely by Nix closures, Anneal can link
`/usr/bin/env` and `/bin/sh` to executables in the declared `posix-runtime`.
This supports Node shebangs and `child_process.exec` without mounting host directories.

Undeclared host paths are structurally absent. Linux sealed execution is graded `Enforced`.

Kernel version, CPU topology, time, randomness, and selected `/proc`/device surfaces remain
observable. Sealing is therefore an input boundary, not a proof of output byte determinism.

## 4. macOS sealed execution

macOS sealed actions run through a generated deny-by-default Seatbelt profile. The profile
allows the prepared action tree, private home/temp paths, declared toolchain roots, and a narrow
Darwin runtime allowlist. Network is denied unless the action carries the fixed-output network
capability.

Seatbelt denies undeclared reads and writes, but it is policy interception rather than Linux
mount-namespace absence. Metadata visibility, the runtime allowlist, and the deprecated
`sandbox-exec` interface prevent Anneal from claiming Linux-equivalent enforcement. macOS sealed
execution is graded `LoudBestEffort`.

Hard filesystem hermeticity currently requires running on Linux. A Linux VM is only a
[proposal](proposals/linux-vm.md).

## 5. Undeclared-input diagnostics

The current sandbox enforces the boundary but does not have a general read-event tracer.

- Linux tools usually observe an ordinary missing-path failure for an undeclared input.
- macOS observes a Seatbelt denial.
- Anneal does not yet reliably translate either event into a stable diagnostic naming the
  BUILD attribute to edit.

The [input-sensing proposal](proposals/input-sensing.md) may improve authoring and diagnostics.
Observation will not silently remove declared inputs or widen an execution boundary.

## 6. Snapshots

A snapshot is a locally stored native-tool working tree such as Cargo `target/` or pnpm
`node_modules`. It is managed state, not a declared build output.

Two policy shapes use snapshots:

- A `SnapshotBased` action owns the state, restores it before execution when needed, and may
  save it afterward.
- A `SnapshotConsuming` action restores another action's state read-only and always executes.

Snapshot correctness is neutral: deleting the snapshot may make the next build slower but may
not change its declared result. Anneal samples that invariant with cold-versus-warm verification.

The cold reference rebuilds at the same sandbox path without action hits, a previous owner
tree, or compiler-cache access. Required read-only inputs such as the Cargo vendor tree are
still restored. When installed, the Rust wrapper applies the same source-path remapping on
both runs, but the cold run has no compiler-cache socket. Failed commands, missing comparison
state, and empty output sets are errors, not successful comparisons. For pnpm, `node_modules`
is a required input to a script, so the external graph test also repeats the entire install
and script in an empty store.

When restoring a Cargo `target/` snapshot without a committed input manifest, Anneal gives
each mutable workspace source a private inode and a fresh modification time. An old CAS timestamp
could otherwise make Cargo skip an edited file or `build.rs` input. This can recompile
unchanged local crates on recovery. Ordinary warm builds still refresh only changed inputs.

Snapshots are local-only and are never intended for cross-machine transport.

### Procedural macro inputs

A procedural macro can read a file with `std::fs` or inspect an environment variable
without telling rustc. Cargo can then skip the entire compilation after that input
changes, even when Anneal's compiler cache is disabled.

For normal Cargo compilations the wrapper checks `--extern` dependencies before
consulting the compiler cache. A dynamic library may supply a macro. An ordinary
library can re-export one, so the wrapper checks its sibling `.d` file for an
explicit marker that its dependencies were clear. Missing or incomplete evidence
keeps the dependent crate on the conservative path.

By default, potential consumers bypass per-crate lookup and storage. Before reporting successful
artifacts to Cargo, the wrapper records an environment dependency in their dep-info.
For a warm Cargo target, `ANNEAL_MACRO_CONTEXT` covers the declared inputs, environment,
toolchains, configuration, state keys and sandbox working path. Switching between
build and test commands with those same inputs preserves the fingerprint. Cargo
still decides which compilation units it needs. The outer action cache continues
to distinguish commands, test actions and declared outputs.

By default any declared input change can recompile the affected dependency chain,
including crates that never invoke a macro. If you have audited the macros that
run **while compiling vendored dependencies**, you can narrow that set.

```python
cargo_workspace(
    name = "app",
    vendor_proc_macro_inputs = ["schema.txt"],
)
```

List every extra workspace file those expansions read, using exact package-relative
paths. Analysis rejects entries that do not match a staged file or routed data path.
Anneal always includes the vendor tree, Cargo manifests and lockfiles, root `.cargo/`,
`build.rs`, `BUILD`, and routed `data`. Environment, toolchain, configuration, state
and path checks remain in force. Workspace crates retain full tracking even when
they invoke a vendored macro through a re-export.

If you have also audited all workspace consumers, including re-exports,
use `proc_macro_inputs` in place of `vendor_proc_macro_inputs`. This one
list covers **all** consumers, including vendored crates. Include every
additional file that any macro expansion reads outside its ordinary compiler
inputs. Both forms retain the automatically included inputs listed above.
The whole action still sees all declared sources and a changed source still
changes the action key.

For selected debug tests with incremental compilation, the vendor-only
declaration also permits reuse of compiled vendored `lib` and `rlib` macro
consumers in the local compiler cache. Anneal checks the compiler invocation,
dependency digests, exact sandbox paths, declared inputs, non-Rust files,
toolchains and environment. It verifies stored content hashes before reuse.
These entries and their lookup manifests stay off remote caches. Workspace
consumers, test executables and build scripts are outside this optimization.
By default build scripts still run with fresh Cargo fingerprints on source
edits. The separate [`reuse_test_dependencies` option](cargo-check.md#reusing-registry-builds-between-edits)
extends the audit to registry build scripts and allows Cargo to reuse
their outputs. Workspace fingerprints still start fresh on edits. With that
option the local compiler cache can also supply ordinary workspace libraries
without macro dependencies and standalone build script executables. Cargo
still runs the workspace scripts. Both the manifest and the compiler outputs
are hash-verified and excluded from remote transfers.
Omitting the declaration or using the broader `proc_macro_inputs` keeps
full macro tracking for selected tests. An explicit verification run bypasses
both the saved verdict and compiler state and runs the test once from clean
state.

An empty list explicitly asserts that no extra workspace files are read. **An
incomplete list can give stale results.** Omit the attribute if reads are dynamic,
unknown or hard to enumerate. Review it again when dependencies change.

Declare all files and environment values the macro needs. This policy assumes
deterministic macros and does not track arbitrary host state, clocks, or randomness.
Leave `ANNEAL_MACRO_CONTEXT`, `ANNEAL_PROC_MACRO_INPUTS`, `ANNEAL_VENDOR_MACRO_*` and the wrapper settings to Anneal. Use a matching
CLI and wrapper. With no wrapper, Anneal skips Cargo target reuse and refuses
verification that requires a warm target or snapshot.

### Checking vendor macro inputs

Run the same target twice in the same checkout, with an edit in between. For
example, run this command before and after changing `schema.txt`.

```console
anneal build //app:ws --verify-macro-inputs
```

The flag also works with `run` and `test`. It selects incremental execution
unless you restrict the incremental targets with `--incremental`. Explicit
`--exec-mode hermetic` is incompatible with the flag. The CLI enables checking
automatically for incremental actions when `CI=true` or `CI=1`. This automatic
setting preserves the usual execution mode selection. In a clean CI checkout,
use `--exec-mode incremental` for both revisions and keep the local warm directory.
To enable checking across a local shell session, set `ANNEAL_VERIFY_MACRO_INPUTS=1`.
Set it to `0` to disable automatic CI checks. An explicit flag takes precedence.

Only Cargo targets with an explicit `vendor_proc_macro_inputs` or
`proc_macro_inputs` list participate.
The first build without a warm tree establishes a clean baseline. With a baseline,
Anneal bypasses local and remote action hits, builds warm, then rebuilds at the
same path with an empty `target/` and no compiler cache. Required vendor inputs
are restored. Anneal compares every declared artifact digest before publishing
the result or launching the executable. A successful comparison leaves the clean
build as the new baseline. Budget for one extra clean compilation per comparison.
Actions that execute Cargo tests directly run once from clean state, since test
output can vary between runs.

If outputs differ or the clean command fails, Anneal rejects the result, drops
the current action cache entry and leaves the warm tree uncommitted. It reports
up to eight changed, added or removed paths outside the declaration. These are
leads. A difference can also come from nondeterministic code or another cache
problem. Add any confirmed missing input or remove the attribute, then repeat
the edit to verify the fix.

The check detects observable differences for the revisions exercised. A single
cold build, an unchanged input or a read that never affects an output cannot
establish that the declaration is complete.

## 7. Warm owner directories

Snapshot owners use stable warm directories by default. Instead of reconstructing and deleting
the native working tree for each invocation, Anneal keeps it in place and synchronizes only
changed declared inputs.

The warm path is:

1. Lock the state key across threads and processes.
2. Check the commit record. An absent record means a prior mutation was interrupted, so the
   directory is discarded or restored from the last local snapshot.
3. Compare the manifest with the new inputs. Start fresh if a staged tree
   contains extra entries or its directory or link layout has changed.
4. Clear the commit record before mutating the directory. Delete removed
   inputs and replace changed inputs with private copies carrying fresh
   mtimes. Leave unchanged files untouched so native fingerprinting can reuse them.
5. Record input sizes and modification times before running the command.
   This lets the next invocation detect changes made by the command itself.
6. Capture declared outputs and atomically write the new manifest/commit record only after
   successful completion.

Owners sharing one state key serialize on the same warm directory. Different keys remain
parallel.

Consumers do not access the mutable warm directory. They restore a committed local snapshot
into a fresh sandbox.

## 8. State keys and cleanup

The executor [retires disposable directories](retention.md#temporary-sandbox-cleanup)
after returning any borrowed inputs and capturing outputs. Cleanup can
overlap later actions in the same invocation.

State keys include the declaring target and rule-provided shard values such as
toolchain, lockfile, platform, configuration axes, state kind and attestation
epoch. A single action may read several phase-separated states and own one
mutable state. The store serializes updates to a shared warm directory.

`anneal cache gc` removes unreferenced tree views and abandoned staging
directories before sweeping CAS blobs. Shared-store builds hold a read lock
for the lifetime of their mounts. GC needs the exclusive lock, so it waits for
those builds. A tree view does not keep its manifest or child blobs alive.
Use `anneal cache gc --dry-run --prune-warm` to preview cleanup of all
warm directories, including vendor copies created by previous versions.

## 9. Private and shared local snapshots

“Private” and “shared” describe local sibling consumption, not cross-machine portability.

- Cargo `target/` is private native-tool state. The warm directory is the live copy, so the
  owner can skip a synchronous per-build snapshot save when no local consumer needs it.
- pnpm `node_modules` is shared with local script actions. The install owner must commit a local
  snapshot that consumers can restore even when the install action later exact-cache-hits.

Neither state tree is a remote cache artifact.

## 10. Portability boundary

Cross-machine reuse belongs in the content-addressed layer:

| Ecosystem | Local working state | Portable direction |
|---|---|---|
| Cargo | `target/` | Vendored/registry inputs, ordinary outputs, and eligible compiler results |
| pnpm | `node_modules` | Lockfile-pinned package store plus ordinary script outputs |

Shipping `target/` or `node_modules` would entangle path layout, platform behavior, mutable tool
state, and reproducibility. Anneal instead intends to ship immutable content and re-materialize
native working state locally.

## 11. Verification and remaining work

The current suite covers store-corruption resistance, platform sandbox boundaries, warm-state
reverts, cold/warm neutrality for representative Cargo behavior, commit-record recovery, and
same-key serialization.

Remaining work includes:

- broader neutrality coverage across rule/action shapes;
- stronger state-owner identity;
- store retention and garbage collection;
- subprocess-level CLI coverage;
- portable pnpm store separation; and
- a production rule using the analysis-query substrate.

Current performance methodology is recorded in
[`benchmarks/current.md`](benchmarks/current.md). The archived
[long-form sandbox design](archive/sandboxing-design-and-measurements.md) preserves the earlier
mechanical derivation and benchmark investigation.
