# External rule libraries

A workspace can load Starlark macros from versioned libraries that live
outside it. Each library is pinned by version and by the SHA-256 digest of
its contents, recorded in a committed lockfile, and stored in a
content-addressed directory inside the workspace. Loading never touches the
network. Only `anneal libraries sync` and `anneal libraries update` read
library sources.

```python
load("@web//:defs.bzl", "static_page")

static_page(name = "index", title = "Hello")
```

There is no central registry. A library *source* is a directory you control
(a vendored folder, a shared checkout, a network mount) or a single archive
URL pinned by its SHA-256. [`examples/outcome-libraries/`](../examples/outcome-libraries/)
is a complete, runnable example.

## Files

| file | owner | committed | purpose |
| --- | --- | --- | --- |
| `anneal.libraries.toml` | you | yes | sources and the libraries this workspace loads |
| `anneal.libraries.lock` | `anneal libraries sync` | yes | exact versions, origins and digests of the whole graph |
| `.anneal/libraries/<digest>/` | `anneal libraries sync` | no (`.anneal/` is ignored) | read-only materialized library trees |
| `anneal-library.toml` | library author | in the library | name, version and dependencies of one library |

### `anneal.libraries.toml`

```toml
[sources]
# A directory index: <path>/<library>/<version>/ or <path>/<library>/<version>.tar.gz.
# Relative paths are resolved from the workspace root.
shared = { path = "../rule-index" }

[libraries]
# alias = "requirement": the alias is also the library name; any source.
shell_kit = "^1.0"
# alias = { library, version, source? }
web = { library = "web_rules", version = "^2.0", source = "shared" }
# alias = { url, sha256, library?, version? }: one pinned archive.
proto = { url = "https://example.com/proto_rules-0.3.0.tar.gz", sha256 = "sha256:<64 hex>" }
```

Each alias becomes `@alias` in this workspace's `BUILD` and `.bzl` files.
Unknown keys are errors. URLs must use `https` (plain `http` is allowed only
for loopback hosts, which is useful for tests). A URL entry without
`sha256` is rejected. `anneal libraries pack` prints the value to use.

Requirements use Cargo syntax. `1.2` and `^1.2` both mean `>=1.2.0, <2.0.0`.
Tilde (`~1.2`), exact (`=1.2.3`), comparisons (`>=1.2, <1.5`), `*` and
wildcards (`1.*`) are also supported. A prerelease version is selected only
when a requirement names a prerelease of the same `major.minor.patch`.

### `anneal-library.toml`

```toml
[library]
name = "web_rules"
version = "2.1.0"
description = "Static page macros."   # optional

[dependencies]
shell = { library = "shell_kit", version = "^1.1" }
base = "^1"                          # alias = library name
```

A library names *what* it needs and never *where* it comes from. `source`
and `url` keys in `[dependencies]` are errors. The consumer's sources supply
every library in the graph, so a library cannot redirect a fetch.

A library may contain only `.bzl` files, its `anneal-library.toml`, and
documentation (`*.md`, `*.txt`, `README`, `LICENSE`, `LICENCE`, `COPYING`,
`NOTICE`, `CHANGELOG`). Any other file is refused, so a library carries no
scripts, binaries or build files. Hidden entries (`.git`, `.DS_Store`) and
`__pycache__` directories in a source directory are skipped.

Path rules:

- Components use only `[A-Za-z0-9._+-]` and are not hidden.
- No two paths may differ only in case.
- At most 512 files, 1 MiB per file and 8 MiB per library.

### `anneal.libraries.lock`

`sync` generates the lock. Do not edit it by hand: an edited lock that fails
validation is refused, never silently rewritten. For example:

```toml
version = 1

[[root]]
alias = "web"
library = "web_rules"

[[library]]
name = "web_rules"
version = "2.0.0"
source = "example"
path = "web_rules/2.0.0"
tree = "sha256:0ed69757…"
deps = ["shell=shell_kit"]
```

Every library records:

- its origin: an index `source` and `path`, or a `url` plus the `archive` digest;
- its `tree` digest;
- its own dependency edges (`alias=library`).

The tree digest covers every file's path, length and SHA-256 in sorted
order. It does not cover timestamps, permissions or archive layout, so a
directory release and an archive release of the same files produce the
same digest.

## Loading

```python
load("@web//:defs.bzl", "static_page")       # library root
load("@web//html:page.bzl", "page")          # package `html` inside the library
```

- **Workspace files see only workspace aliases.** A workspace `BUILD` or
  `.bzl` file can load only the aliases listed under `[[root]]`. These
  come from its own `[libraries]`. A transitive dependency such as
  `shell_kit` above is not visible until the workspace declares it.
- **Library files see only their own aliases.** Inside a library, `@alias`
  resolves through that library's `[dependencies]`, never through the
  workspace's aliases. `//pkg:file.bzl` and `:file.bzl` resolve inside the
  library itself. A library therefore cannot read workspace files, and the
  same alias may name different libraries in different places.
- **Labels stay in the workspace.** A macro creates targets in the package
  that calls it. Labels the macro passes to rules (for example
  `"//tools:helper"`) are ordinary workspace labels. Libraries carry no
  helper scripts, so a macro that routes a tool expects the *consumer* to
  provide that package at the documented label. The stdlib contract macros,
  for example, route helpers from `//third_party/anneal_contracts:<name>`.
  Distributing those macros as a library leaves the helper `filegroup`s in
  the workspace, as `scripts/outcome-libraries/run.py` demonstrates. That
  split is deliberate: the Starlark is shared and pinned, while every
  executable input stays visible, owned and reviewed in the workspace that
  runs it.
- **Loads never fetch.** A load reads `anneal.libraries.lock` and
  `.anneal/libraries/` only. It never reads `anneal.libraries.toml` or a
  source. Without a lock, `@alias` loads fail with a message that says to
  run `anneal libraries sync`. A missing tree fails the same way.
- **Trees are verified before use.** The first time a library is used in an
  evaluation session, its whole store directory is re-hashed and compared
  with the lock. Any extra, missing or changed file, symlink, or
  non-regular file fails the load: `… does not match anneal.libraries.lock`.
- **Load errors name the library.** Errors inside a library use
  `@name@version//path` instead of store paths.
- **Existing loads are unchanged.** Workspace `//pkg:file.bzl` and
  `:file.bzl` loads behave exactly as before. A workspace without
  `anneal.libraries.toml` has no new behaviour.

### Cache invalidation

The package load cache records `anneal.libraries.lock` and every library
file it evaluated. Changing the lock, by an upgrade, downgrade, revert or
branch switch, re-evaluates the packages that loaded libraries. Packages
that loaded none keep their cached results. Store trees are immutable and
addressed by digest, so reverting a lock reuses both the old tree and any
cached action results: see `revert` in
[`benchmarks/outcome-libraries.md`](benchmarks/outcome-libraries.md).

## Commands

| command | reads sources | writes | purpose |
| --- | --- | --- | --- |
| `anneal libraries sync` | only for trees missing from the store | lock (only if needed), store | make the lock implement the manifest and materialize it |
| `anneal libraries sync --locked` | as above | store only | CI: fail if the lock is missing or would change |
| `anneal libraries check` | no | nothing | offline audit of manifest, lock and store; exit 1 on problems |
| `anneal libraries update [LIB...]` | yes | lock, store | move all, or the named, libraries to the newest allowed versions |
| `anneal libraries list` | no | nothing | the locked graph, as aliases, with store status |
| `anneal libraries pack DIR (--out FILE \| --index DIR)` | `DIR` | archive | build a deterministic release archive and print its pins |
| `anneal libraries gc` | no | store | delete store trees the lock no longer references |

Every command accepts `--json`.

**`sync` is stable.** If the existing lock still satisfies the manifest,
`sync` keeps it byte for byte. It reads only trees missing from
`.anneal/libraries/`, from the origin recorded in the lock. Otherwise it
re-resolves the graph. Libraries already locked keep their versions when
those versions still satisfy every requirement, so adding one library does
not upgrade the others. Only `update` moves versions.

**Released content is immutable.** A library version that is already locked
must keep its tree digest. If the source now provides different bytes for
it, `sync` refuses with
`content of `web_rules` 2.0.0 changed since it was locked …` and does not
fall back to another version. `anneal libraries update web_rules` accepts
the change explicitly. `pack --index` never overwrites an existing release.

**`check` problem codes:**

- `manifest_missing`, `manifest_invalid`
- `lock_missing`, `lock_invalid`
- `lock_stale`: the manifest changed, or a library's dependencies no longer
  match the lock
- `not_materialized`
- `tampered`

`sync` repairs `not_materialized` and `tampered` from the recorded origins.

### Resolution

Resolution picks one version per library name, the newest one that
satisfies every requirement on it, preferring previously locked versions.
A small backtracking search lowers versions when the newest choice would
conflict, for example when the workspace pins `shell_kit = "=1.0.0"` while
`web_rules 2.1.0` needs `^1.1`. Errors name every requirer:

```text
no version of library `shell_kit` satisfies every requirement:
  workspace (`@shell`) requires =1.0.0
  web_rules@2.1.0 (`@shell`) requires ^1.1
  available: 1.0.0, 1.1.0
```

Cycles (`a -> b -> a`) are rejected, and so is a library declared twice
with different sources. Unreadable sources and changed released content
abort resolution instead of being skipped.

## Publishing

A library is a directory with `anneal-library.toml`. To publish it:

- **Directory index.** Copy it to `<index>/<name>/<version>/`. Consumers
  list `<index>` under `[sources]`.
- **Archive in an index.** Run `anneal libraries pack path/to/lib --index <index>`.
  This writes `<index>/<name>/<version>.tar.gz` and refuses to overwrite an
  existing release.
- **URL.** Run `anneal libraries pack path/to/lib --out lib.tar.gz`, upload
  the archive anywhere, and give consumers the printed pin:

  ```text
  written web_rules 2.1.0 lib.tar.gz (3 files, 512 bytes)
  tree   sha256:…
  sha256 sha256:…
  pin it with: web_rules = { url = "https://…/web_rules-2.1.0.tar.gz", sha256 = "sha256:…" }
  ```

Packing is deterministic. Paths are sorted, entries have mode 0644 and zero
timestamps and owners, and the gzip header is fixed, so the same files
always give the same archive digest. Archives with one top-level directory
(`web_rules-2.1.0/…`, as GitHub release tarballs have) are accepted.

## Security model

- **Nothing runs on the host.** Library code is Starlark, evaluated by the
  same sandboxed evaluator as workspace `.bzl` files. Neither syncing nor
  loading executes project or library code: no hooks, scripts or build
  steps. Actions that macros declare run under Anneal's normal sandbox and
  toolchain rules, like actions written directly in `BUILD`.
- **Explicit fetching.** Only `sync` and `update` read sources or the
  network. Network fetches use HTTPS only, have a 120 s timeout and a
  16 MiB limit, and must match the pinned archive SHA-256 before any
  content is read.
- **Archive hardening.** Archives are read in memory and never extracted
  directly. Refused entries:
  - symlinks, hard links and devices;
  - absolute paths, `..`, backslashes and drive letters;
  - names that are not UTF-8 or that collide with another entry;
  - more than 4096 entries;
  - archives that expand to more than about 17 MiB (decompression bombs).
- **Store integrity.** Store directories are written under a temporary
  name, made read-only (files 0444) and renamed into place. A store path
  whose ancestors include a symlink is refused. Loads re-verify each tree
  against the lock before using it.
- **Hostile locks.** Lock fields are validated on read: aliases, names,
  source names, relative paths without `..`, URL schemes, digests and
  dependency targets. Cycles in a lock are also rejected.

## Library authoring tips

- Keep macros pure Starlark. Accept labels for tools as attributes, with
  defaults that document the package the consumer must provide.
- Use `//:file.bzl` for library-internal helpers. They stay private to the
  library even if a consumer has a file with the same name.
- Breaking changes need a new major version. Consumers who write `^2.0`
  then stay on 2.x until they change their manifest.

## Evidence

- `crates/anneal-loader/tests/external_libraries.rs` covers the following:
  - loading, including preserved workspace loads;
  - upgrade, revert and tamper cache invalidation;
  - edge ownership;
  - hostile load paths and locks;
  - read-only stores.
- `crates/anneal-cli/tests/outcome_libraries.rs` covers the following:
  - sync, upgrade, revert and gc;
  - conflicts and cycles;
  - tampered stores and changed releases;
  - hostile archives and sources;
  - URL pinning over a local HTTP server;
  - the stdlib macros distributed as libraries.
- `scripts/outcome-libraries/run.py` runs the example end to end. Results:
  [`benchmarks/outcome-libraries.md`](benchmarks/outcome-libraries.md). The
  example is a one-package workspace, so cold and warm `describe` times are
  dominated by process start-up.
