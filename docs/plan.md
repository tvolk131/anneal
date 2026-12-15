# Plan affected work

Inspect what changed, which targets are affected, and which `check`, `test`, and
`build` commands apply before running any build or native tool.

```sh
anneal plan
anneal plan --base origin/main
anneal plan --since HEAD~1
anneal plan --base origin/main --json
```

`anneal plan` is strictly read-only. It queries git for changed paths, loads the
workspace `BUILD` target graph, and computes the reverse-dependency closure. It
does not run rule analysis, invoke native tools, open or create `.anneal/`,
acquire workspace locks, or write any files. It can read Cargo manifests to
suggest a focused test. It does not estimate cache hits or execution time.

## Repositories without targets

When no targets are declared, [native test discovery](onboarding.md#before-you-add-build-files)
adds an optional `native` array to the JSON reports from `describe`, `plan`
and `tests-for`. Each entry contains a workspace-relative `manifest` and
`cwd`, ordered `tests`, setup `notes`, and a `managed` proposal when a
starter is available. The proposal is separate from the declared `targets`.
Each test includes a human-readable `reason`, a shell `command` to run
from the workspace root and an `argv` array for use in that entry's `cwd`.
A test marked `heuristic: true` comes from a filename or directory guess.
For Python and JavaScript the project suite comes first when only guesses
are available. Directly edited tests can take priority. These commands can
execute project code if run.

Cargo uses explicit member manifests and reverse local path dependencies
for focused library, binary and integration test commands. When that graph
is uncertain, use the workspace command. Python and JavaScript detection
uses project metadata and test layout. Files outside a project, dynamic
configuration, generated inputs and cross-project imports can require
additional tests. Explicit BUILD declarations take precedence once present.

## Selecting changes

- **Default (no flag):** inspects the dirty working tree (staged, unstaged, and
  untracked non-ignored files, excluding `.anneal/`).
- **`--base REF`:** diffs from the git merge-base of `REF` and `HEAD`, plus
  untracked non-ignored files. Use this in CI and on feature branches so
  unrelated commits on the base branch do not inflate the plan.
- **`--since REF`:** diffs literally against `REF`, plus untracked non-ignored
  files.

`--base` and `--since` are mutually exclusive. If there are no changed files,
`anneal plan` exits 0 with an empty plan without loading `BUILD` files.

## Ownership, chains, and workspace-wide fallback

Anneal maps each changed path to its nearest enclosing directory containing a
`BUILD` file (package granularity) and walks reverse dependencies across the
loaded `TargetGraph`.

- **`direct`:** the target belongs to a package with changed files.
- **`dependency`:** the target depends transitively on a directly changed
  target. Anneal prints the shortest deterministic dependency chain
  (`target → … → seed`) using sorted-label tie breaking.
- **`workspace_wide`:** one or more changed files sit outside every package (for
  example, a root-level `flake.nix` when the workspace has no root `BUILD`).
  Anneal conservatively treats every target in the workspace as affected and
  lists the triggering `unowned` paths.

## Prioritized runnable suggestions

For Rust source edits in explicitly listed Cargo members, the plan suggests
focused library, binary and integration tests, including downstream consumers
via local path dependencies. Direct edits come first. For example, changing
`crates/sim/src/lib.rs` in package `world-sim` can yield
`anneal test '//:app[test:unit:world-sim]'` and an integration test from
a dependent package. Multiple changed members can contribute suggestions.
The helper reads manifests without running Cargo. Wildcard members, manifest
edits, nonstandard layouts and ambiguous paths can disable suggestions.
It skips disabled and feature-gated tests. Use [`anneal verify --quick`](verify.md)
for early feedback and `anneal verify` for the wider affected scope.

The plan retains the broader verification commands in this order.

1. **`check`** — static/type/compile checks (`anneal check <target>`).
2. **`test`** — test targets (`anneal test <target>`, plus `anneal test --base <REF>`
   when `--base` selects two or more test-capable targets).
3. **`build`** — declared build outputs (`anneal build <target>`), placing
   build-only targets ahead of targets already covered by `check` or `test`.

Within each tier, directly changed targets come before downstream dependents,
tie-broken by canonical label. When `workspace_wide` is true and two or more
targets support a tier, Anneal also suggests the matching `//...` command
(`anneal check //...`, `anneal test //...`, `anneal build //...`).

Capabilities are derived solely from each target's rule kind and declared
attributes:

| Rule kind | `check` | `test` | `build` |
| --- | --- | --- | --- |
| `cargo_workspace` | always | always | always |
| `python_workspace` | always | when `test` is non-empty | when `wheel` is set |
| `pnpm_workspace` | `check` or `typecheck` script (`kind = "build"`) | any script with `kind = "test"` | any `kind = "build"` script with `outputs` or `output_dirs` |
| `command_test` | — | always | — |
| `genrule` | — | — | when `outs` or `out_dirs` is non-empty |
| `nickel_eval`, `tar_pkg`, `oci_image`, `http_file`, `http_archive` | — | — | always |
| `filegroup` | — | — | — |
| `alias` | follows `actual` | follows `actual` | follows `actual` |

When an `alias` resolves to a concrete target that is already in the affected
set, `affected` still lists the alias, while `suggestions` avoids duplicating
commands already emitted for the concrete target.

## JSON output (`--json`)

`--json` prints a single deterministic version 1 JSON object on stdout:

```json
{
  "version": 1,
  "ok": true,
  "mode": "base",
  "base": "origin/main (merge-base <sha>)",
  "changed_files": ["proto/api.proto"],
  "unowned": [],
  "workspace_wide": false,
  "targets": ["//api:api", "//proto:gen", "//smoke:smoke"],
  "affected": [
    {
      "target": "//api:api",
      "kind": "cargo_workspace",
      "reason": "dependency",
      "path": ["//api:api", "//proto:gen"],
      "files": ["proto/api.proto"],
      "supports": ["check", "test", "build"]
    }
  ],
  "suggestions": [
    {
      "priority": 1,
      "kind": "check",
      "targets": ["//api:api"],
      "target": "//api:api",
      "command": "anneal check //api:api",
      "argv": ["anneal", "check", "//api:api"],
      "reason": "transitively affected; check group on cargo_workspace"
    }
  ]
}
```

- `targets` is a sorted, deduplicated list of affected canonical base labels
  suitable for direct CI consumption (for example, `jq -r '.targets[]'`).
- `suggestions[].argv` gives the exact argument vector alongside the shell-ready
  `command` string. Aggregate commands omit `target` and list every covered base
  label in `targets`.
- On command errors, `--json` emits the standard version 1 error envelope
  (`{"version": 1, "ok": false, "error": {"code": "...", "message": "..."}}`)
  with a non-zero exit code.
