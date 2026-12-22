# Manifest inference (`--infer`)

`--infer` lets Anneal plan and verify a repository from its existing manifests
before anyone writes a `BUILD` file:

```sh
anneal --infer plan --json        # read-only preview of the inferred graph
anneal --infer verify             # build and test the inferred targets
anneal --infer=partial verify     # proceed past reported gaps
anneal --infer describe           # inspect inferred targets
```

It is opt-in. Without the flag, nothing below happens and loading is unchanged.

## What gets inferred

Inference runs the same directory scan as `anneal init` and lowers, per
directory, the exact starter source `anneal init` would write:

| Manifest | Requires | Rule |
| --- | --- | --- |
| `Cargo.toml` (package or workspace) | `Cargo.lock` | `cargo_workspace` |
| `package.json` | `pnpm-lock.yaml` and a safe script | `pnpm_workspace` |
| `package.json` | npm v2/v3 `package-lock.json` and a safe script | `npm_workspace` |
| `pyproject.toml` | offline-compatible `uv.lock` | `python_workspace` |
| top-level `*.ncl` | none | `nickel_eval` (as with `anneal init`) |

Workspace members, Cargo `exclude` lists, script safety checks and target
names are identical to `anneal init`. The inferred source is held in memory as
a virtual package and loaded by the normal Starlark loader, so `plan`,
`verify`, `describe`, `deps` and `build` all consume the same target graph a
checkout with those files would produce. The report (`inference` in
`plan --json` and `verify --json`, a summary on stderr) lists every inferred
target, the manifests it came from, and the proposed `BUILD` source. You can
copy that source into a file, or run `anneal init`, to adopt it.

Inference never writes to the checkout and never executes anything from a
manifest. It also does not invoke Git: the only Git probe in `anneal init`
chooses between `BUILD` and `BUILD.anneal` names for files that inference never
creates.

## Explicit files win

A directory with a regular `BUILD` or `BUILD.anneal` file is never inferred,
even if it contains manifests. The loader also resolves disk files first, so a
hand-written package always replaces the inferred one wholesale. Other
directories are still inferred. A symlinked build file is reported as a gap
instead of being shadowed.

When an inferred package's directory contains explicit packages (for example,
an inferred root `cargo_workspace` above a hand-written `tools/BUILD`), the
summary notes it. As with `anneal init`, those files are also inputs to the
inferred target.

## Safe failure

`--infer` (strict, the default) exits with status 2 and lists each gap when a
detected manifest cannot be modeled faithfully. An inferred `verify` would
otherwise pass while silently skipping that code:

| Gap | Meaning | Strict | Partial |
| --- | --- | --- | --- |
| `refused` | supported manifest without a usable lockfile or safe script, an npm workspace, and similar cases | refuse | report |
| `unmodeled` | `go.mod`, CMake, or `requirements.txt` / `setup.py` / `Pipfile` without uv | refuse | report |
| `command_not_modeled` | an unsafe `test`/`check` script was dropped, or Python tests use an unlocked pytest | refuse | report; the package is inferred without that command |
| `outside_package` | a Cargo path dependency, npm `file:` dependency, or uv path leaves the package directory | refuse | report; **the package is not inferred** |
| `invalid_starter` / `build_symlink` | the starter does not load, or a symlinked build file exists | refuse | report; the package is not inferred |
| `invalid_directory` | a manifest directory name is not a valid package segment | refuse | report |
| `scan_truncated` | the scan hit its cap of 512 directories or depth 4 | refuse | report |

A gap in a directory that has an explicit `BUILD` file is ignored, because that
file is responsible for it. If inference finds no projects and there are no
explicit `BUILD` files, `--infer` fails in both modes.

`--infer` is accepted only by `plan`, `verify`, `describe`, `owners`, `deps`,
`rdeps`, `affected`, `build`, `check` and `test`. Other commands, such as
`init`, reject it.

## Measured parity and limits

Measured on December 17, 2026 with the prototype:

- **Graph parity.** Tests compare a fixture with Cargo, npm, pnpm and uv
  Python packages against a copy where `anneal init` wrote the files. The
  labels, kinds, typed attributes, dependencies and recorded build-file paths
  are identical (`infer::tests`). `describe --json` is also identical through
  the CLI, and `verify --full` runs the same ten actions with the same outcomes
  and case counts (`crates/anneal-cli/tests/confidence_infer.rs`).
- **Example corpus.** The 23 `examples/` workspaces were each copied with
  every `BUILD` file removed:
  - 15 have hand-written manifest rules (42 targets). Inference recovered 29
    of them, 69%, at the same package and rule kind, with no spurious
    package or rule pair.
  - Only 9 of the 42 labels match, because authors rename targets.
  - Strict mode accepted 8 workspaces. It refused 6 with listed gaps, mostly
    `package.json` files without a lockfile or with only a `build` script, and
    9 that have no manifests.
  - The other 120 explicit targets (`genrule`, `command_test`, services,
    contracts and so on) are never inferred.
  - Each inferred `describe` took under 75 ms, median 35 ms, including
    process start.
- **Action keys differ from the adopted checkout.** Source trees of inferred
  packages lack the `BUILD` and `anneal.toml` files that an `anneal init`
  checkout contains. After an inferred `verify`, running `anneal init` and
  verifying again re-ran all 5 root `cargo_workspace` actions. The npm
  install and Python env/check actions were reused. The target graph is
  unaffected.
- **Process-scoped.** Virtual packages exist only while the command runs.
  Commands without `--infer`, and graph reconstruction at a `--base` or
  `--since` revision, see committed `BUILD` files only.
- **Change selection.** Without `--base` or `--since`, `--infer plan` and
  `--infer verify` select the whole workspace, even outside Git. `verify`
  still honors an explicit target. With a comparison ref, a change to a source
  file in an inferred package resolves to that package. A change to a manifest
  that inference reads, or to any `BUILD` or `.bzl` file, selects the whole
  workspace, because the inferred graph itself may have changed.
- **Policies naming hand-written labels.** If `anneal.toml`
  `[[verify.required]]` names a target that only a removed `BUILD` file
  defined, `plan` and `verify` fail. That is the same error you would get
  without inference.
- **Scope.** The manifest scan has the same 512-directory, depth-4 cap as
  `anneal init`. Inference does not pin toolchains: rules resolve them from
  `ANNEAL_TOOLCHAIN_MANIFEST`, `anneal.toml` or `--host-toolchains`, as for
  explicit files.

## Implementation

- `crates/anneal-cli/src/infer.rs` runs `init::scan_for_inference`, classifies
  explicit wins and gaps, validates each starter, and installs the virtual
  packages for the command's lifetime.
- `crates/anneal-loader/src/virtual_packages.rs` provides
  `install_virtual_packages(root, …)`, which returns a guard. Every
  `load_package*`, `load_closure*` and `load_workspace*` call resolves a
  regular file on disk first, then a virtual package for that canonical root.
  Virtual packages bypass the persistent load cache. They are reported by
  `TargetGraph::virtual_origin` and `LoadStats::virtual_packages`.
  `inspect_build_file` reports them as packages, so ownership and
  package-boundary checks agree with the graph. With nothing installed, the
  added cost is one atomic load.
