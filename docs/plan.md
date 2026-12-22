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
workspace target graph, and computes the reverse-dependency closure. It
does not run rule analysis, invoke native tools, open or create `.anneal/`,
acquire workspace locks, or write any files. It can read Cargo manifests to
suggest a focused test. It does not estimate cache hits or execution time.

Matching [verification requirements](verify.md#require-a-graph-action)
appear in the `required` field separately from affected targets. These
additional graph steps run automatically during ordinary verification.

## Preview an inferred graph

Run `anneal --infer plan --json` for a read-only preview of supported
manifests. Explicit packages win. The report includes the proposed BUILD
source and any gaps in `inference`. Without a comparison ref, this mode
plans all targets, including on a clean checkout or outside Git. Use
`anneal --infer verify` to run them. Review the [inference limits](manifest-inference.md)
before using partial mode.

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

## Partially configured projects

Once there are targets, `plan` and `verify` can still include an optional
`native` array alongside the declared work. Entries are scoped to the
selection. A clean plan or full verification gives a broader overview.
The `tests` list can include JavaScript build and type-check commands.
Use each command's `kind` and `scope` to distinguish a focused test from
a project suite, check or build. Discovery looks up to two directories below the workspace root. It
uses Cargo, `pyproject.toml` and `package.json` manifests and can detect
pytest requirements in a neighboring `setup.cfg`. A workspace build
script alone leaves member tests visible. These suggestions never count
as executed actions. Treat them as a checklist to review against local CI.

For example, a FastAPI backend can have a custom schema check while
pytest depends on an existing virtual environment. A frontend consuming
that schema can still need `npm run build`. An affected plan can report
both commands alongside the graph targets, without importing the app,
running npm or changing either project's dependencies.

For projects with [declared host checks](verify.md#run-declared-native-checks),
`plan --json` lists their names in `native_checks` even on a clean checkout.
Planning never runs them. Only `verify --with-native` requests host execution.
After execution, identical working directory and argument pairs disappear
from the advisory `native` list. A focused test leaves the broader suite
visible.

## Find tests that exercised a line

With no declared targets, `tests-for` and `plan` read existing per-test
coverage relative to each project's manifest. A source file can map to a
test anywhere in that project, including another JavaScript package.

```sh
anneal tests-for src/click/types.py
anneal tests-for src/click/types.py --line 425 --json
anneal plan
```

The optional `native[].coverage` object gives the report path, requested
`line` if any, and `matches`. Each match has a project-relative `source`,
a runnable `test` file and a count of distinct `lines` hit. Line numbers
start at one and refer to the recorded revision. Anneal cannot tell if
lines have moved. A hit may only reflect module initialization. Refresh
reports after substantial changes and confirm with the broader suite.

**Python.** With pytest-cov installed in your project's environment,
run the following from the directory containing `pyproject.toml`. Substitute
the package you want to measure for `click`.

```sh
pytest --cov=click --cov-context=test --cov-report=
coverage json --show-contexts -o coverage.json
```

Anneal reads the test file before `::` in pytest node IDs in
`files[source].contexts`. Empty contexts and aggregate line counts
cannot identify the test. Only existing pytest modules in the project's
test paths can be selected.

**JavaScript and TypeScript.** Anneal reads `coverage/lcov.info` for
scripts that take file filters. Each record needs a `TN:` with the
project-relative test filename, a project-relative `SF:` source and
positive `DA:` counts. A typical combined Vitest report leaves `TN:`
blank. If collecting separate reports, label each with the test that
produced it before combining them. For example, from the project root
with Vitest and a coverage provider installed, use the following for
two individual tests. Check that each filter runs exactly one file.

```sh
set -e
tmp=$(mktemp -d)
for spec in tests/client.spec.ts tests/render.spec.ts; do
  pnpm exec vitest run --coverage --coverage.reporter=lcovonly \
    --coverage.reportsDirectory="$tmp/report" "$spec"
  sed "s#^TN:.*#TN:$spec#" "$tmp/report/lcov.info" >> "$tmp/combined.info"
done
mkdir -p coverage
cp "$tmp/combined.info" coverage/lcov.info
```

These collection examples run project code and replace the named reports.
Anneal only reads them. It keeps the project suite available and adds a
focused command when the mapping covers the changed sources and fits
within four pytest modules or eight JavaScript test files, including
directly edited tests. A partial mapping can still be displayed. With no
usable hits, the usual suggestions remain. Reports over 64 MiB, symlinks,
missing test files and mappings over 64 source/test pairs are skipped.
The declared graph, verification scope and cache keys are unaffected.

## Selecting changes

- **Default (no flag):** inspects the dirty working tree (staged, unstaged, and
  untracked non-ignored files, excluding `.anneal/`).
- **`--base REF`:** diffs from the git merge-base of `REF` and `HEAD`, plus
  untracked non-ignored files. Use this in CI and on feature branches so
  unrelated commits on the base branch do not inflate the plan.
- **`--since REF`:** diffs literally against `REF`, plus untracked non-ignored
  files.

`--base` and `--since` are mutually exclusive. Git cannot establish whether
an ignored input changed or whether a symlink still points at the same
contents. Anneal keeps the consumers of explicitly declared ignored paths
and symlinks in scope even on a clean checkout. Such paths can appear in
the reasons for selection while `changed_files` still reports only Git
changes. For additional checks against full analysis, use
[`verify --audit-scope`](verify.md#audit-the-selected-scope).

## Ownership, chains, and workspace-wide fallback

Anneal maps each changed path to its nearest enclosing directory containing a
[`BUILD` or `BUILD.anneal` file](onboarding.md#choose-a-package-file).
It also selects enclosing rules that explicitly list the file or could
discover it during analysis. For example, adding a BUILD file for docs
inside a Cargo member leaves that member’s sources visible to the parent
workspace. Anneal follows reverse dependencies from all of these roots.

- **`direct`:** the target belongs to a changed package or can read an affected input.
- **`dependency`:** the target depends transitively on a directly changed
  target. Anneal prints the shortest deterministic dependency chain
  (`target → … → seed`) using sorted-label tie breaking.
- **`workspace_wide`:** an edit sits outside every package or affects workspace
  policy, such as the root `anneal.toml`, `flake.nix` or `flake.lock`.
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
