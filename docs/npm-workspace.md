# npm packages

Use `npm_workspace` in a package with a committed `package.json` and
`package-lock.json` (version 2 or 3). Run `anneal init --dry-run` for a
starting point and `anneal audit` to spot scripts missing from the graph.
Declare the scripts that should run, including the output paths of generators.

```python
npm_workspace(
    name = "client",
    data = {"//backend:openapi": "openapi.json"},
    scripts = {
        "generate-client": {"kind": "build", "output_dirs": ["src/client"]},
    },
)

npm_workspace(
    name = "web",
    data = {"//frontend:client": "src/client"},
    scripts = {
        "typecheck": {"kind": "build"},
        "test": {"kind": "test"},
        "build": {"kind": "build", "output_dirs": ["dist"]},
    },
)
```

Here the package is `frontend`. The generator reads `openapi.json` and
writes a directory. Each web script receives that directory in its own
sandbox. The generator and its consumers need separate targets because
scripts of one target run independently. Because `web` already depends on
`client` in the same package, both targets share `client`'s single
immutable `[env]` installation automatically without duplicate tarball
fetches or a second `npm ci`.

For independent sibling targets (or a cross-package target sharing the
same locked `node_modules`), expose a shared target and pass
`node_modules = "//pkg:target[env]"` (or `"//pkg:target"`):

```python
npm_workspace(name = "env")

npm_workspace(
    name = "lint",
    node_modules = "//frontend:env[env]",
    scripts = {"lint": {"kind": "build", "outputs": ["lint.ok"]}},
)

npm_workspace(
    name = "web",
    node_modules = "//frontend:env[env]",
    scripts = {"typecheck": {"kind": "build"}, "test": {"kind": "test"}},
)
```

When `node_modules` is set, the consuming target reuses the referenced
`npm_workspace` `[env]` tree and does not need its own `package-lock.json`.
Every `npm_workspace` target also exposes its installation tree under the
`[env]` output group.

- `anneal check //frontend:web` selects the `check` script or falls back to
  `typecheck`. Verification runs both when declared. Those two scripts
  may omit output declarations.
- `anneal test //frontend:web` runs test scripts. Use `node --test` for
  structured TAP results. Include a behavioral assertion against the SDK.
- `anneal build '//frontend:web[build]'` requests the build script's output.
  Use `outputs` for files and `output_dirs` for trees. Each build script
  exposes a named output group.
- `anneal verify` selects affected operations together. Scripts run on
  every request by default. Only mark a script `"deterministic": True`
  after checking reproducibility across clean builds.

Ignore `src/client/`, `node_modules/` and `dist/` in Git. For editor access
to the generated client, declare `[[materialize]]` with
`target = "//frontend:web"` in `anneal.toml` and run `anneal setup`.
See the [runnable example](../examples/api-client/README.md).

## Scoping script inputs

By default, `npm_workspace` sweeps the entire package tree (excluding ignored
directories such as `node_modules/`, `.git/`, and `.anneal/`) into every
script's sandbox and cache key. When a generator target shares a package with
its UI consumer (for example, `//frontend:client` and `//frontend:web` sharing
one `[env]` installation), unrelated edits to UI files would otherwise
invalidate the generator.

Opt in to precise inputs at either the target level (`srcs`) or the script level
(`scripts[name].inputs`):

```python
npm_workspace(
    name = "client",
    srcs = ["openapi-ts.config.ts"],
    data = {"//backend:openapi": "openapi.json"},
    scripts = {
        "generate-client": {
            "kind": "build",
            "output_dirs": ["src/client"],
            "deterministic": True,
        },
    },
)
```

For a multi-script target where only some scripts should be scoped, attach
`"inputs"` to individual script entries instead:

```python
npm_workspace(
    name = "web",
    data = {"//backend:openapi": "openapi.json"},
    scripts = {
        "generate-client": {
            "kind": "build",
            "inputs": ["openapi-ts.config.ts"],
            "output_dirs": ["src/client"],
            "deterministic": True,
        },
        "typecheck": {"kind": "build", "deterministic": True},
    },
)
```

- **Exact key/sandbox correspondence**: a scoped script stages — and hashes into
  its action key — **only** `package.json`, `package-lock.json` (when present in
  the package), the explicitly declared regular files in `srcs` or
  `scripts[name].inputs`, the locked `node_modules` tree, and any routed `data`
  inputs. Unlisted package files are absent from the sandbox, so an undeclared
  read fails inside the sealed sandbox instead of producing an unsound cache
  hit.
- **No implicit narrowing or caching**: omitting both `srcs` and
  `scripts[name].inputs` keeps the full package sweep. In a multi-script target,
  sibling scripts without `"inputs"` still sweep the full package. Use `srcs = []`
  (or `"inputs": []`) when a script needs only `package.json`, `package-lock.json`,
  `node_modules`, and `data`. Caching remains explicitly opt-in via
  `"deterministic": True`.
- **Invalidation**: edits to `package.json`, `package-lock.json` (including
  deleting it when reusing shared `node_modules`), declared `srcs`/`inputs`,
  executable bits, target or script `env`, or routed `data` invalidate the
  script's action key. Deleting a declared `srcs`/`inputs` file fails analysis.
- **Strict declaration rules**:
  - `srcs` and `scripts[name].inputs` are mutually exclusive on the same target.
  - `srcs` requires at least one script in `scripts` (install-only targets read
    only `package.json` and `package-lock.json`).
  - Entries must be clean, non-duplicate package-relative regular file paths: no
    globs (`*`, `?`), no directories or trailing `/`, no `.` / `..` / absolute
    paths, no symlinks (files or parent directories), no nested standalone
    Anneal workspaces (`anneal.toml`), and no reserved paths (`node_modules`,
    `.git`, `.anneal`, `.anneal-npm`, `.anneal-services`, `.npmrc`,
    `npm-shrinkwrap.json`).
  - Declared inputs cannot collide with routed `data` destinations or overlap
    declared `outputs` / `output_dirs`. Unknown fields in `scripts[name]` are
    rejected.

## Repeated builds

In incremental mode an unscoped build script with a package-local lockfile
can reuse its own working directory. Anneal separates these directories by
script, installation, lockfile, toolchain and platform. Between runs it keeps
only the private `node_modules` copy and the staged package files, refreshing any
that changed; outputs, build info files, caches and other files the script
wrote are removed before the next run. New top-level `node_modules` entries,
such as `node_modules/.cache` or `node_modules/.vite`, are removed as soon as
the script exits. Any other change to `node_modules` or to the directory
layout, and any failed or interrupted build, makes the next execution start
from a fresh directory. A reinstall that keeps the lockfile, such as a
`.npmrc` or `package.json` change, resyncs the private `node_modules` to the
new installation.

Tests, explicitly scoped generators and hermetic builds use fresh sandboxes
when they execute. Warm directory reuse does not enable result caching for
scripts that omit `deterministic = True`. See the [FastAPI measurements](benchmarks/outcome-latency.md)
for the cost of the first build and subsequent edits.

Fresh sandboxes receive `node_modules` read-only. On macOS a tree of 256 or
more entries is staged as one APFS clone; on Linux it is a bind mount. In
the [worktree measurement](benchmarks/virtualization-node.md), staging fresh
took about as long as reusing a warm directory. Warm reuse stays for now
because it lets tools write caches under `node_modules` in incremental builds.

## Dependency and toolchain requirements

Script inputs preserve the executable bit of local source files. A repository
CLI can run directly inside the sandbox when its interpreter is available
there. Changing the executable bit changes the script action's cache key.
Ordinary files stay non-executable.

The `node` toolchain must supply `node` and `npm`. Anneal fetches HTTPS
tarballs from `registry.npmjs.org` and verifies the SHA-512 integrity pin
of each before installation. The first fetch requires registry access or
a populated cache. Only the installation sandbox sees a private lockfile
with local tarball URLs. Version 2 locks use their `packages` map and omit
the redundant legacy dependency list in that copy.

Anneal runs `npm ci --offline --ignore-scripts --no-audit --no-fund` and
publishes the resulting `node_modules` directory as an immutable CAS tree
(`local_extraction`, exposed under `[env]`). Scripts see the original
lockfile and receive a private read-only view of `node_modules` (a
read-only bind mount on Linux or private CoW clones on macOS), with no
shared writable state across targets or checkouts. Identical locked
tarballs and installations are reused across targets and worktrees sharing
an `ANNEAL_STORE_DIR` regardless of target name. Editing application
sources or routed `data` inputs reruns scripts without invalidating the
installation. A changed manifest, lockfile, toolchain or platform selects
a new installation. Anneal leaves checkout dependencies untouched.

The rule supports single packages. npm workspaces, linked or bundled
dependencies, Git sources, alternate registries and `npm-shrinkwrap.json`
are unsupported, each with its own analysis error. Installation lifecycle scripts
and automatic pre/post hooks are disabled. Packages requiring a native
postinstall build need a different declared build step.

### Project `.npmrc`

Analysis reads a package-level `.npmrc` and sorts every setting:

| Setting | Behavior |
|---|---|
| `bin-links`, `cpu`, `engine-strict`, `include`, `install-links`, `install-strategy`, `legacy-peer-deps`, `libc`, `omit`, `os`, `strict-peer-deps` | Copied into a private `.npmrc` that only the installation sandbox sees. Editing them reinstalls |
| `registry`, `//host/:` transport settings, `@scope:registry`, `save-*`, `fund`, `audit`, `init-*` and similar | Ignored. Tarballs come from the lockfile's pinned URLs, so they cannot change the installed tree |
| `_authToken`, `_auth`, `_password`, `password` | Must be an environment reference such as `${NPM_TOKEN}` and are then ignored. A literal credential fails analysis without echoing it |
| `${VAR}` in a kept setting | Fails analysis, because the install would depend on the caller's environment |
| Any other key, or a `[section]` | Fails analysis rather than being silently dropped |

Scripts never see the private `.npmrc`. A user or global `.npmrc` is never
read, because the sandbox environment is scrubbed.
