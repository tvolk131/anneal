# Historical impact selection and differential cache correctness

Anneal's target-selection queries (`affected`, `plan`, `verify`, `test --base`) must never **under-select** affected targets. Over-selection is recovered by Anneal's content-addressed cache layers, whereas under-selection silently skips broken targets.

When a change modifies only source files, evaluating the reverse-dependency closure on the current `TargetGraph` is sound. When a change modifies the **graph itself**, evaluating only the current graph is unsound.

## Why current-graph selection alone is unsound

Evaluating `affected_explained(root, &graph, &changed)` against only the working tree misses affected targets in five graph-mutating cases:

1. **Removed targets**: removing `//lib:old` from `lib/BUILD` (especially when `lib/BUILD` becomes empty) leaves no surviving seed target in package `lib`, so a surviving consumer `//app:app` that depended on `//lib:old` is never reached.
2. **Deleted packages**: deleting `lib/BUILD` and its files when a root or parent `BUILD` file exists causes current-tree ownership to reassign those deleted paths to the enclosing parent package instead of seeding the deleted package's former targets.
3. **Removed or rerouted edges**: removing an edge in a `BUILD` file or Starlark `.bzl` macro changes the effective dependency closure between the before and after states.
4. **Package boundary shifts**: adding a nested `pkg/sub/BUILD` causes current-tree ownership of `pkg/sub/*` to resolve only to `pkg/sub`, missing `pkg` (which previously owned those paths and lost them). Similarly, adding or removing a nested `anneal.toml` or `CMakeCache.txt` hides or exposes entire subtrees of packages.
5. **`.bzl` macro edits**: Starlark `load()` edges are evaluated at load time and are not stored in `TargetDecl.deps`. Editing `macros/defs.bzl` only maps to package `macros` (or is unowned when no `macros/BUILD` or root `BUILD` exists), completely missing consumers in other packages that load that macro.

## API and revision contract

`anneal-query` exposes before-and-after graph selection while preserving the existing `affected` and `affected_explained` APIs:

```rust
pub fn affected_with_history(
    workspace_root: &Path,
    graph: &TargetGraph,
    changed: &[PathBuf],
    revision: &str,
) -> (Affected, Vec<AffectedExplanation>)
```

Callers pass the revision representing the "before" side of `changed`:

| Query mode | `revision` argument |
| --- | --- |
| `--since <ref>` | Resolved Git ref (branch, tag, or commit hash) |
| `--base <ref>` | Merge-base commit hash from `changes::changed_base` (`ChangedBase::base`) |
| Dirty working tree | `"HEAD"` |

### Output invariants

- `Affected.targets` is always sorted, deduplicated, and a **subset of targets present in the current `graph`** (`G_new`), so downstream callers (`verify`, `plan`, `test --base`) never receive deleted labels that cannot be analyzed.
- `Affected.unowned` is guaranteed **non-empty** whenever `Affected.workspace_wide` is `true` (listing either the unowned paths or the graph-defining files that triggered a historical fallback).
- `Affected.fallback_reason: Option<String>` is `Some(reason)` when `workspace_wide` was caused by a historical-reconstruction fallback rather than an ordinary unowned file.
- `AffectedExplanation` has one entry per target in `Affected.targets` in the same sorted order. Explanations prefer live shortest forward-dependency paths in `G_new` (deterministic sorted-label BFS) and fall back to shortest paths in `G_old ∪ G_new` when a target is reachable only through a removed target or removed edge.

## Selection algorithm

1. **Empty fast path**: if `changed` is empty, return empty results immediately.
2. **Source-only fast path (zero Git cost)**: check whether any path in `changed` is **graph-defining**:
   - `BUILD` or `BUILD.anneal`
   - `*.bzl`
   - `anneal.toml`
   - `CMakeCache.txt`

   - Root `anneal.libraries.toml` and `anneal.libraries.lock`

   For a source-only change `affected_with_history` delegates to `affected_explained` without running Git.
3. Changes to root workspace policy or library pins select the entire workspace, even with a root `BUILD`. This covers deletions too. A library can change rules in otherwise independent packages. A live file with no enclosing package also selects the entire workspace unless it is a `.bzl` module.
4. **Historical snapshot reconstruction**: reconstruct the package set `O_old` and target graph `G_old` at `revision` via read-only Git plumbing.
5. **Dual ownership resolution**: resolve each changed path against both `O_new` and `O_old`:
   - Added/removed nested `BUILD` files seed both the old enclosing package and the new package.
   - Deleted files belonging to a deleted package (`O_new == None`, `O_old == Some(old_pkg)`, absent on disk) seed `old_pkg` in `G_old` without falsely triggering `workspace_wide`, while any live unowned file remaining on disk still triggers `workspace_wide`.
   - Unowned `.bzl` files (e.g. `tools/macros.bzl` outside any package) can affect targets only through Starlark `load()`, so their impact is captured precisely by the before-and-after `TargetGraph` diff when `G_old` loads cleanly.
6. **Before-and-after graph diff**: compare every target across `V(G_old) ∪ V(G_new)` on `(label, kind, deps, attrs)`. Every added target, removed target, or modified declaration (including edge removals and `.bzl` macro expansions) becomes a seed.
7. **Union reverse-dependency closure**: compute the reverse-dependency closure of all seeds over the union edge set `E(G_old) ∪ E(G_new)`, then intersect with surviving targets `V(G_new)`.

## Conservative fallback

Whenever historical reconstruction cannot be proven complete, `affected_with_history` fails closed to `workspace_wide = true` (every target in `graph`) with `fallback_reason = Some(...)`:

- Invalid, empty, missing, or shallow-cloned `revision`
- Unborn `HEAD` (repository with no commits yet) or non-Git directory
- Non-UTF-8 paths or blobs in the historical tree
- Syntax, Starlark evaluation, or rule-schema errors in historical `BUILD`, `BUILD.anneal`, or `.bzl` files
- Ambiguous dual `BUILD` and `BUILD.anneal` in the same package at `revision`
- Symlinked nested `anneal.toml` at `revision`
- Total historical `BUILD` + `.bzl` blob size exceeding 64 MiB
- Any Git subprocess or I/O error

## Security and host-safety model

Historical loading never runs `git checkout`, `git worktree`, `git archive`, smudge/clean filters, textconv filters, or Git hooks, and never modifies the host working tree:

- Uses only three read-only Git object-database plumbing commands:
  1. `git rev-parse --verify --quiet --end-of-options <revision>^{tree}` (validating a 40- or 64-character hex OID)
  2. `git ls-tree -r -z <tree_oid>` (run in `workspace_root`, automatically scoping nested workspaces and filtering regular blobs `100644`/`100755` while skipping symlinks, submodules, ignored dirs, and nested `anneal.toml`/`CMakeCache.txt` subtrees)
  3. `git cat-file --batch` (one batch for BUILD files and a second for macros when needed, sharing a 64 MiB budget checked before each blob allocation)
- Every Git invocation sets `GIT_OPTIONAL_LOCKS=0`, `GIT_TERMINAL_PROMPT=0`, and passes `-c core.hooksPath=/dev/null -c core.fsmonitor=false -c core.untrackedCache=false -c diff.external= -c protocol.ext.allow=never`.
- When no historical `BUILD` file references `load`, packages are evaluated purely in memory via `anneal_loader::load_package_str` (zero temporary files). When Starlark `load(...)` is present, only the validated `BUILD`/`BUILD.anneal` and `.bzl` blobs are materialized into an isolated ephemeral `TempDir` that is deleted immediately on drop.

## Measured cost

Measured in `crates/anneal-cli/tests/historical_impact.rs` (`fast_path_and_multi_package_historical_measurement`, unoptimized debug build on macOS Apple Silicon, 60-package chain in a real Git repository):

| Case | Measurement | Git subprocesses |
| --- | --- | --- |
| Source-only edit (`pkg_59/src.txt`) | **0.22–0.28 ms** (`223–282 µs`) | 0 (fast path) |
| Graph-mutating edit (`pkg_58/BUILD`, 60 historical packages) | **98–131 ms** | 3 (`rev-parse`, `ls-tree`, batched `cat-file`) |

## Verification suites

- **Unit tests** (`crates/anneal-query/src/history.rs`): fast path without Git, removed target in emptied `BUILD`, deleted package without root `BUILD`, `.bzl` macro edits, and conservative fallbacks.
- **Historical impact integration tests** (`crates/anneal-cli/tests/historical_impact.rs`): removed edges/targets/packages (with and without root `BUILD`), nested `BUILD` boundary shifts, owned/unowned/transitive/no-op `.bzl` edits, `BUILD.anneal`, nested `anneal.toml`/`CMakeCache.txt` boundaries, `--since`/`--base` merge-base/dirty `HEAD`/nested workspaces, broken history & unborn `HEAD` fallbacks, trap tests proving hooks/filters/diff.external/fsmonitor never execute and the working tree is untouched, a real `anneal test` soundness oracle, and the 60-package timing benchmark.
- **Differential cache correctness tests** (`crates/anneal-cli/tests/differential_cache.rs`): compares **clean hermetic** (fresh workspace + fresh store every step) against **incremental warm**, **shared store** (two workspaces sharing `ANNEAL_STORE_DIR`), and **remote HTTP cache** (live `anneal cache serve` with bearer auth and namespaces, local `.anneal/` wiped every step) across both a multi-package `http_file` + `genrule` + `command_test` DAG and a multi-crate `cargo_workspace` (`corelib` + `app` + `build.rs` + `include_str!` + integration tests):
  - Same-length content edits
  - Backdated / frozen `mtime` timestamp tricks (rewound to `1999-01-01` across same-byte-length edits)
  - `mtime`-only touches with unchanged bytes (verifying cache hits without spurious rebuilds)
  - Breaking edits causing test failures (verifying identical `test_exit` failures and no stale pass caching)
  - Reversions back to earlier states (verifying byte-identical artifacts and real local/remote cache hits)
  - Input file and integration test deletions (verifying no ghost files or stale test binaries survive in warm incremental trees)
  - Upstream fixed-output swaps and reversions, remote namespace isolation, `--remote-cache-read-only`, and SHA-256 rejection + clean recovery when a remote blob is corrupted on disk.
