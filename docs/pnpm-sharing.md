# Sharing pnpm packages between checkouts

Two `pnpm_workspace` targets can reuse the same unpacked packages when they
use the same Anneal content-addressed store (CAS). By default the CLI uses
the current user's machine-wide store when available. To choose a directory
explicitly, run the following in each checkout with the same absolute path.

```sh
ANNEAL_STORE_DIR="$HOME/.cache/anneal/team-store" anneal build //web:app
```

Anneal manages this directory separately from pnpm's global store.
`ANNEAL_STORE_DIR=local` isolates the entire Anneal store per checkout.

## What an install reuses

1. Anneal fetches each supported external tarball once by its SHA-512
   integrity pin. Different lockfiles can reuse matching tarballs.
2. The `pnpm_workspace store-seed` action rewrites **its private copy** of
   the lockfile to use those verified files and runs `pnpm fetch --offline
   --ignore-scripts`. It publishes just the package store as an immutable
   CAS tree, discarding the virtual store and the rewritten lockfile.
3. The install action copies that tree into a private, writable
   `.pnpm-store` in its sandbox. It requests copy-on-write where available.
   pnpm can update its own index and link packages without writing to the
   shared files. `pnpm install --offline --frozen-lockfile --ignore-scripts`
   uses the original lockfile and receives no tarballs.
4. The install snapshots only root and member `node_modules`. Each script
   receives a separate restore. A script's changes never update the snapshot
   or the shared package store.

| Change | Package store seed | Installation |
| --- | --- | --- |
| Source or routed data edit | Reuse | Reuse |
| Root or member package manifest edit only | Reuse | Reinstall |
| Same inputs under another target or checkout | Reuse | Install privately |
| Lockfile or `pnpm-workspace.yaml` edit | Regenerate | Reinstall |
| Change of platform, Node/pnpm toolchain or POSIX runtime | Regenerate | Reinstall |

The seed key includes the command, environment, toolchains, platform, lockfile,
workspace configuration when present, and verified archive digests. Target
names and checkout paths stay out of the key. The install snapshot additionally
includes the target and canonical checkout path because pnpm records absolute
sandbox paths in its metadata. Two checkouts using `--workspace-root .` have
separate snapshots. This also scopes script cache keys to the checkout.
Warm directories remain under each checkout's `.anneal/local`.

## Scope

The seed covers a whole lockfile. Changing one pin rebuilds the seed, while
unchanged file blobs deduplicate in the CAS. The expanded tree is cached locally
through Anneal's extraction cache. It is excluded from remote transfers because
pnpm's index can contain version-specific data and timestamps. A cold extraction
need not produce byte-identical index metadata. The first build pays for fetch
and install, and each fresh checkout still pays for relinking.

The tested path uses pnpm 11 and v9 lockfiles with SHA-512-pinned registry
tarballs or explicit tarball URLs. Workspaces with no external pins skip the
seed entirely. The existing lockfile reader handles a subset of YAML.
This feature does not add Git dependencies, patched or local tarballs, private
registry authentication, lifecycle scripts or native addon builds.

## Declaring a check

```python
pnpm_workspace(
    name = "app",
    scripts = {
        "build": {"kind": "build", "output_dirs": ["dist"]},
        "typecheck": {"kind": "build"},
    },
)
```

Use `anneal check //web:app` or `anneal build '//web:app[check]'` to run only
the declared checker and its prerequisites. A build script named `check` takes precedence over `typecheck`.
Both may omit outputs. In that case Anneal writes an internal success stamp
only when the command succeeds and keeps it out of the default outputs.
Ordinary build scripts still require `outputs` or `output_dirs`.

## Verification

`cargo test -p anneal-analysis --test pnpm_scripts` runs real pnpm against a
one-shot loopback registry. It checks reuse after the server exits, changes
mutable files in one checkout, and verifies a second checkout still loads the
pinned bytes. With registry access, `ANNEAL_NETWORK_TESTS=1 cargo test -p
anneal-analysis --test pnpm_external_neutrality` compares output with cold
installs of a 52-package fixture across edits, reverts and a version change.
