# `pnpm_workspace`

> **Status:** Current first-party rule reference.
> The rule is `Partial`; the [README status matrix](../README.md#current-implementation-status)
> is authoritative.

`pnpm_workspace` wraps a pnpm workspace in two layers:

1. a frozen offline installation that owns managed state; and
2. explicitly declared build or test scripts that consume that state.

For package reuse across checkouts and the `[check]` output group, see
[Sharing pnpm packages](pnpm-sharing.md).

pnpm remains authoritative for lockfile, workspace, installation, and script semantics. Anneal
declares the sandbox and graph boundaries around those operations.

## Current capability

| Area | Current behavior |
|---|---|
| Workspace discovery | Reads `pnpm-workspace.yaml` and package manifests |
| Installation | Runs frozen offline installation with lifecycle scripts disabled |
| State | Phase-separated pnpm installation state, committed for local script consumers |
| Scripts | Runs only scripts explicitly named in the BUILD rule |
| Script kinds | Build or test, declared explicitly rather than inferred from the name |
| Generated inputs | Routes declared data to explicit relative paths |
| Toolchain | Node, pnpm, and POSIX runtime resolved from `ANNEAL_TOOLCHAIN_MANIFEST` |
| Environment | Scrubbed action environment plus declared values |
| Network | Denied during install and scripts in the current supported path |
| Cache tier | Snapshot owners conservatively local; scripts do not receive remote promotion |

Lifecycle/native-build actions, structured JavaScript test results, generated-package
name resolution and remote transfers of the expanded pnpm store remain unsupported.

## Installation action

The install action consumes the committed lockfile, workspace/package manifests, platform,
toolchain identity, and rule configuration. It runs pnpm in frozen offline mode and owns the
phase-separated installation state.

The lockfile is provided as a private writable input because pnpm may perform atomic temporary
file/rename behavior even when it is not allowed to change dependency resolution. The original
declared digest still defines the action input, and the private copy prevents repository or CAS
mutation.

Lifecycle scripts are not silently admitted into the install boundary. They may execute
arbitrary code, perform network access, or compile native extensions, so supporting them requires
explicit action modeling.

For supported SHA-512 integrity records, Anneal fetches pinned tarballs and runs an offline
`pnpm fetch` action. The install declares that package store tree as a writable input, so the
executor stages a private, owner-writable copy for pnpm (a whole-directory clone on APFS when the
tree is large enough, otherwise a per-file verified copy). The shared tree is never modified.

The install also reads each workspace member's `bin` files, so pnpm can link their
`node_modules/.bin` shims, and every `directory:` (local `file:` folder) dependency inside the
package. Editing any of them reinstalls. A `directory:` dependency outside the package fails
analysis: the install cannot read it, so move it into the package or use `link:`.

## Compatibility gates

Anneal supports the pnpm 11 toolchain from the dev profile. It refuses an
input it cannot reproduce instead of installing something different from
native pnpm. Each check below was compared with pnpm 11.1.2 run natively
(see [package manager compatibility](benchmarks/confidence-packages.md)).

| Input | Behavior |
|---|---|
| `pnpm-lock.yaml` `lockfileVersion` | Only `'9.0'`, the format pnpm 9 to 11 write. Anything else fails analysis and asks for `pnpm install --lockfile-only` |
| pnpm toolchain version | The store seed and the install fail unless the toolchain pnpm is major version 11 |
| `packageManager` in `package.json` | Another manager (`npm@`, `yarn@`) fails. An exact `pnpm@x.y.z` must equal the toolchain version, because pnpm 11 would otherwise download that version, which the offline sandbox cannot do. A range or a bare `pnpm` passes |
| `patchedDependencies` (`pnpm-workspace.yaml`) | Each patch file is staged into the store seed and the install. A missing patch or one outside the package fails analysis. pnpm 11 ignores `pnpm.patchedDependencies` in `package.json`, and so does Anneal |
| `.pnpmfile.cjs`, `pnpmfile` | Staged into the install (the lockfile records its checksum). `ignorePnpmfile: true` skips it. A configured `pnpmfile` that is missing or outside the package fails analysis |
| `file:` tarball dependencies | Every `tarball: file:` path in the lockfile is staged into the store seed and the install |
| `allowBuilds`, `dangerouslyAllowAllBuilds` | See below |
| `nodeLinker: pnp`, `sharedWorkspaceLockfile: false`, non-empty `configDependencies` | Fail analysis |
| `nodeLinker: hoisted`, `isolated`, `injectWorkspacePackages` | Supported |
| `.npmrc` | Not staged. pnpm 11 reads only registry and authentication settings from it; layout settings such as `node-linker` belong in `pnpm-workspace.yaml` |
| `devEngines` | Left to pnpm |

pnpm 11 runs dependency lifecycle scripts only for packages approved with
`allowBuilds: {name: true}` or `dangerouslyAllowAllBuilds: true`; it ignores
`onlyBuiltDependencies`. Anneal installs with `--ignore-scripts`, so an
approved build would silently not run. Analysis fails until the target
acknowledges each skipped build:

```python
pnpm_workspace(
    name = "web",
    skip_dependency_builds = ["esbuild"],  # or ["*"] for dangerouslyAllowAllBuilds
)
```

Use this only when the package works without its build, for example when it
ships prebuilt binaries as optional dependencies. A dependency whose install
script has no `allowBuilds` entry makes native pnpm 11 fail with
`ERR_PNPM_IGNORED_BUILDS`. Anneal cannot detect it, because the lockfile does
not record install scripts. It installs without the build, as if the build
were denied. The root package's own
`preinstall`, `install`, `postinstall` and `prepare` scripts also do not run,
whereas native `pnpm install` runs them. Declare the step as a build script
instead.

## Script actions

Script inputs preserve the executable bit of local source files. A repository
CLI can run directly inside the sandbox when its interpreter is available
there. Changing the executable bit changes the script action's cache key.
Ordinary files stay non-executable.

Each configured script is a dependent action that restores the committed installation state
read-only into its own sandbox. Script selection is explicit because names such as `build`,
`test`, `check`, and `dev` have no universal pnpm semantics.

The declared script kind determines intent:

- a build script may declare outputs exposed through the target's file provider;
- a test script is reported as test execution and consumes test-relevant configuration.

Anneal does not automatically run `dev`, `start`, `prepare`, `postinstall`, or any other script
discovered in `package.json`.

Generic script cacheability is conservative product territory. Arbitrary scripts may read time,
randomness, process information, or other visible surfaces even when sealed. The known generic
action cache-policy deviation is documented in [`rules.md`](rules.md#known-generic-action-deviation)
and must be resolved before script promotion is advertised.

Each declared build script exposes a named output group. If there is no `check` build,
`[check]` selects the first declared build named `typecheck`, `type-check` or
`check-types`, in that order. All four names support checks that emit no files.

## Generated-file routing

The current rule supports plain-path data routing. A generated artifact from another target is
placed at an explicit relative destination for the declared script action.

This is a clean execution edge:

- installation does not depend on the generated file;
- editing the generated source rebuilds its producer and consuming script;
- the generated artifact's digest enters the script action identity; and
- `anneal materialize` can mirror the routed file for an IDE or unwrapped pnpm command.

Name-based generated-package routing through `file:` or `workspace:` dependencies is not
implemented. It requires clearer generated package metadata, possible multi-file/tree routing,
and—in cases where a generated manifest changes workspace structure—an explicit staged-analysis
boundary.

## Persistent-state model

pnpm installation state is phase-separated:

- the install action produces it;
- script actions consume a committed local snapshot read-only; and
- consumers never mutate the owner's warm directory directly.

The current state includes working-tree-shaped content such as `node_modules`. That state is
shared between checkouts on one machine but is not suitable for cross-machine transport.

Matching checkouts that share an Anneal store reuse one installation. Script
declarations play no part in this: `deterministic = True` only lets that
script's own result be cached. With pnpm 11, an install records its
directory in only three places, and Anneal rewrites each before saving the
snapshot:

| pnpm file | Rewrite |
|---|---|
| `.bin` shell shims (`NODE_PATH`, `cmd-shim-target`) | Paths relative to `$basedir`, run by the declared shell |
| `node_modules/.modules.yaml` | Relative `storeDir`; `prunedAt` timestamp removed |
| `node_modules/.pnpm-workspace-state-v1.json` | Deleted. Only the pre-run check reads it, and Anneal disables that check |

Package links are already relative, and package files come from verified
archives. Every install starts from an empty `node_modules` and a freshly
staged copy of the seed, so a warm working tree cannot change the result.

Scripts only receive the package's `node_modules` directories, so layouts
that keep packages elsewhere are rejected before anything installs. Analysis
fails when `pnpm-workspace.yaml` sets `enableGlobalVirtualStore: true`, a
`virtualStoreDir` outside `node_modules/`, or a `modulesDir` other than
`node_modules`. The same layouts set some other way still fail the install:
it reads `node_modules/.modules.yaml` after pnpm runs and rejects a virtual
store outside `node_modules`, whether or not the install is shared.

Before a shared snapshot is saved, Anneal checks pnpm's own files: shims,
metadata and links, not package contents. The install fails if any file
still names the install directory, or any link is absolute, leaves the
package, or points into the private package store.

A lockfile `link:` or `file:` reference that is absolute or leaves the
package reads a different tree in each checkout. Such installs keep the
canonical checkout in their state key and are never shared.
Scripts always restore a private copy of the snapshot. See
[Sharing pnpm packages](pnpm-sharing.md) and the
[architecture measurement](benchmarks/architecture-pnpm.md).

The shared package store seed is an immutable tree artifact. The writable store copy stays
inside the install sandbox and never enters the script snapshot: scripts see neither
`.pnpm-store` nor the fetched archives. The name `.anneal-pnpm-seed`, used by earlier versions
for an in-sandbox copy, stays excluded from package sources.

## Configuration

The current rule consumes only axes relevant to the action it emits. Platform affects
installation and any platform-sensitive scripts. Build-oriented axes apply only where the rule
maps them to a declared build script; test-oriented axes apply to test actions.

Unrelated configuration should not invalidate an action. Adding an axis mapping requires an
identity test demonstrating both sides: changing a consumed axis changes the action key, while
changing an ignored axis does not.

## Known limitations

- Package store sharing requires a common Anneal store and compatible locked inputs.
- A shim's `NODE_PATH` is relative to how the shim was invoked. A bin
  started through a relative path that later changes directory loses
  `NODE_PATH` lookups. Normal module resolution is unaffected.
- No lifecycle or native-addon build actions. Approved dependency builds
  must be acknowledged with `skip_dependency_builds`.
- Only pnpm 11 and lockfile version 9.0.
- No structured JavaScript test-result protocol.
- No reproducibility graduation for arbitrary scripts.
- No generated-package name resolution.
- No toolchain provisioning outside the Nix manifest path.

The archived [long-form pnpm design](archive/pnpm-workspace-design.md) preserves the original
Milestone 1 tradeoff analysis and deferred alternatives; it is not the current rule reference.
