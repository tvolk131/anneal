# Source tree transforms

Use `subtree`, `patch_tree`, and `overlay_tree` to derive a new immutable
directory tree from an upstream single-tree provider such as `http_archive` or
another source-tree transform. Each rule runs as a sealed, network-denied,
configuration-invariant, deterministic action and outputs one canonical
`Tree` artifact.

## Example

Chain an extracted archive through subdirectory extraction, ordered patches,
and overlaid package files:

```python
http_archive(
    name = "upstream",
    url = "https://example.com/repo-1.0.tar.gz",
    sha256 = "0000000000000000000000000000000000000000000000000000000000000000",
    strip_prefix = "repo-1.0",
)

subtree(
    name = "backend_src",
    src = "//third_party:upstream",
    subdir = "services/backend",
)

patch_tree(
    name = "backend_patched",
    src = "//third_party:backend_src",
    patches = [
        "patches/01-fix-build.patch",
        "patches/02-disable-telemetry.patch",
    ],
)

overlay_tree(
    name = "backend",
    src = "//third_party:backend_patched",
    files = {
        "BUILD": "overlays/backend.BUILD",
        "config/defaults.toml": "overlays/defaults.toml",
    },
    out_dir = "backend_tree",
)
```

Every transform accepts an optional `out_dir` attribute, defaulting to the
target name. The upstream `src` label must provide exactly one `Tree`
artifact.

## Rules

### `subtree(name, src, subdir, out_dir?)`

Extracts the clean relative subdirectory `subdir` from `src` as the root of a
new immutable `Tree`.

- `src` (required label): target providing one `Tree`.
- `subdir` (required string): clean relative directory path inside `src`
  (for example `"services/backend"`). Rejects empty paths, `.`, `..`, absolute
  paths, `.git`, missing directories, non-directories, and any symlink
  component along `subdir`.
- `out_dir` (optional string): output directory name; defaults to `name`.

Symlinks inside `subdir` are re-validated against the new extracted root. Any
symlink that points outside `subdir` (including links that pointed to a
sibling directory in the parent tree) fails the action.

### `patch_tree(name, src, patches, out_dir?)`

Applies one or more package-relative unified or Git patch files in order to
`src` and emits the patched directory as a new immutable `Tree`.

- `src` (required label): target providing one `Tree`.
- `patches` (required list of strings): non-empty list of package-relative
  patch file paths, applied sequentially in declaration order (including
  reverts).
- `out_dir` (optional string): output directory name; defaults to `name`.

Patches are applied with the declared `git` toolchain using
`git apply --no-index --no-cached --no-unsafe-paths --no-3way --no-reject --no-allow-empty --whitespace=nowarn`
in an isolated scratch directory. Empty, malformed, already-applied, or
context-mismatched patches fail the action without writing partial outputs or
`.rej` files.

### `overlay_tree(name, src, files, out_dir?)`

Copies package-relative source files onto clean relative destination paths in
`src` (creating missing parent directories and replacing existing regular
files) and emits the result as a new immutable `Tree`.

- `src` (required label): target providing one `Tree`.
- `files` (required dict): non-empty mapping `{dest: pkg_relative_source}`.
  Every destination must be a clean relative file path without file/directory
  prefix conflicts.
- `out_dir` (optional string): output directory name; defaults to `name`.

## Hermeticity and security guarantees

- **Declared toolchains only**: `subtree` and `overlay_tree` use only the
  declared `python` toolchain (`python3 -I -S -B`); `patch_tree` adds the
  declared `git` toolchain. No shell (`sh -c`), no network access, and no
  host project code run during transforms.
- **Immutable inputs**: upstream trees are copied into a private scratch tree
  before modification, never mutating read-only CAS hardlinks or source files.
- **No `.git` metadata leakage or ambient config execution**: upstream `.git`
  entries (directories, files, or symlinks, matched case-insensitively) are
  stripped at every depth before transformation, and explicit `.git` targets
  in `subdir`, `files`, `out_dir`, or patches are rejected. `git apply` runs
  with `GIT_CEILING_DIRECTORIES`, `GIT_CONFIG_NOSYSTEM=1`,
  `GIT_CONFIG_GLOBAL=/dev/null`, `GIT_CONFIG_SYSTEM=/dev/null`,
  `GIT_ATTR_NOSYSTEM=1`, and explicit `-c` overrides (`core.fsmonitor=false`,
  `core.hooksPath=/dev/null`, `core.attributesFile=/dev/null`,
  `core.autocrlf=false`).
- **Path traversal and symlink safety**: absolute paths, `..` traversal,
  absolute symlinks, relative symlinks escaping the output root (including
  multi-hop symlink chains and loops), and writing or traversing through
  source symlinks are rejected.
- **Deterministic caching**: transforms are platform-independent and consume
  no configuration axes, so identical inputs reuse cached outputs across
  configurations and targets.
