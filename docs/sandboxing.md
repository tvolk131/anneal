# Sandboxing, snapshots, and warm state

> **Status:** Current implementation mechanics, last reconciled July 14, 2026.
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
| Linux | Hardlink, overmounted read-only inside sealed Bubblewrap execution | Private copy | Sealed command cannot mutate the shared inode |
| macOS/APFS | `clonefile` copy-on-write clone plus read-only permissions | Private copy | Clone has a distinct inode; writes cannot modify the CAS blob |
| Fallback/cross-volume | Copy plus read-only permissions | Private copy | Distinct file |

Writable inputs exist for native tools that perform harmless atomic replacement or bookkeeping
on files whose original digest still defines the action. They are private sandbox copies, never
permission to modify repository or CAS content.

Declared outputs are captured only from their declared paths. Missing or unexpected outputs are
handled according to the action's output contract; output path identity still has a known digest
gap tracked in [`TODO.md`](../TODO.md).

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
every declared source a private inode and a fresh modification time. An old CAS timestamp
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

Potential consumers bypass per-crate lookup and storage. Before reporting successful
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

An empty list explicitly asserts that no extra workspace files are read. **An
incomplete list can give stale results.** Omit the attribute if reads are dynamic,
unknown or hard to enumerate. Review it again when dependencies change.

Declare all files and environment values the macro needs. This policy assumes
deterministic macros and does not track arbitrary host state, clocks, or randomness.
Leave `ANNEAL_MACRO_CONTEXT`, `ANNEAL_VENDOR_MACRO_*` and the wrapper settings to Anneal. Use a matching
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

Only Cargo targets with an explicit `vendor_proc_macro_inputs` list participate.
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
3. Diff the recorded declared-input manifest against the new action inputs.
4. Delete removed inputs and replace changed inputs with distinct-inode copies carrying fresh
   mtimes. Leave unchanged files untouched so native fingerprinting can reuse them.
5. Clear the commit record before running the command.
6. Capture declared outputs and atomically write the new manifest/commit record only after
   successful completion.

Owners sharing one state key serialize on the same warm directory. Different keys remain
parallel.

Consumers do not access the mutable warm directory. They restore a committed local snapshot
into a fresh sandbox.

## 8. State-key and lifecycle limitations

The current state key is rule-scoped and includes rule-provided shard values such as toolchain,
lockfile, platform, configuration axes, state kind, and attestation epoch. It does not
independently include complete workspace/package/target identity. Byte-identical workspace
copies can therefore collide if the shard does not otherwise distinguish them. This is
Priority 0 hardening work.

The action model currently carries one state tree per action. Phase-separated single-producer
uniqueness is not structurally complete, and every snapshot owner is conservatively capped at
the local trust tier.

No store garbage collection or `anneal clean` command exists. Warm directories, snapshots,
action results, and CAS blobs can grow without bound.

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
