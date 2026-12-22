# Repository audit with `anneal audit`

`anneal audit` inspects a repository read-only — with or without existing `BUILD`
or `BUILD.anneal` files — to surface coverage gaps, unmodeled generators,
committed generated files, and missing consumers. It never executes project
scripts, never modifies files, and never opens or writes `.anneal/`.

```sh
anneal audit
anneal audit --json
```

`anneal init --dry-run` also prints concise, actionable proposals from the same
audit scanner so you can see migration and workflow gaps before scaffolding
targets.

## Facts vs. heuristics

Every finding and proposal in `anneal audit` is labeled with its epistemic basis
(`fact` or `heuristic`) and grouped separately in both human and JSON output:

- **Facts** are observed directly from `BUILD` / `BUILD.anneal` declarations,
  `anneal.toml` (`[[materialize]]`, `[[verify.native]]`, `[[setup.install]]`),
  native project manifests (`Cargo.toml`, `package.json`, `pyproject.toml`,
  `uv.lock`, `CMakeLists.txt`), and Git index/ignore state (`git ls-files`,
  `git check-ignore`).
- **Heuristics** are inferred statically from file header banners, script and
  task-runner names, OpenAPI/SDK generator configurations, CI workflow files,
  and directory conventions. Confirm heuristic findings before acting on them.

## What `anneal audit` checks

### Native workflow gaps vs. the target graph

- **Cargo (`cargo_workspace`)** — detects root `Cargo.toml` workspaces/packages
  not modeled by a `cargo_workspace` target (skipping member crates that inherit
  from an enclosing workspace).
- **Python (`python_workspace` and `pytest`)** — detects `pyproject.toml`
  projects configuring `pytest` (via `[tool.pytest]`, `pytest.ini`,
  `conftest.py`, `setup.cfg`, or dependencies) or `unittest` that are absent
  from `python_workspace(test = [...])`, `command_test`, and
  `[[verify.native]]`. Checks for local sources and SHA-256 pinned registry wheels
  in `uv.lock`. [Python workspace analysis](python.md) checks interpreter compatibility.
- **JavaScript / TypeScript (`npm_workspace`, `pnpm_workspace`, Yarn, Bun)** —
  compares runnable `package.json` scripts (`test`, `build`, `typecheck`,
  `check`, `lint`, and generator scripts) against `pnpm_workspace` and
  `npm_workspace` targets (and `[[verify.native]]`). Recommends `npm_workspace`
  for [single packages with an npm lockfile](npm-workspace.md) and
  `pnpm_workspace` when `pnpm-lock.yaml` is present.
- **CMake, Make/Just, generator scripts, and CI workflows** — flags `BUILD`
  alongside `CMakeLists.txt` (case-insensitive collision with `build/`), static
  generator targets in `Makefile`/`justfile`, unreferenced scripts under
  `scripts/` or `tools/`, and CI steps in `.github/workflows/*.yml` that do not
  appear in the graph or `[[verify.native]]`.

### Cross-language integration hints

The informational `contract_integration` heuristic identifies manifests
worth reviewing. It looks for generator dependencies such as Tauri Specta,
UniFFI, Prost, Tonic, wasm-bindgen with a cdylib, a Vite Wasm plugin, the
GraphQL Code Generator CLI or Relay. It also recognizes a maturin backend,
Prisma, sqlc, Buf plugin configuration and Helm chart metadata. Each hint
gives a file, the evidence and a check to consider. Manifest reads are
bounded to 256 KiB per file and skip symlinks.

A hint can appear in a configured project. It cannot establish which
consumers use the output and never adds dependencies, runs a generator
or blocks strict verification. Other audit findings still apply. Use
[`anneal impact`](impact.md) to inspect the declared relationships.

### Unmodeled OpenAPI and SDK generators

Detects common OpenAPI / SDK codegen setups (such as `@hey-api/openapi-ts` /
`openapi-ts.config.*`, `orval.config.*`, `openapitools.json`, `openapi-typescript`,
`oapi-codegen`, `kiota`, `buf.gen.yaml`, `openapi.json`/`openapi.yaml` specs,
`generate-client` scripts, and FastAPI `.openapi()` export scripts) when no
Anneal target or `[[verify.native]]` entry references them.

For generators that depend on a live application runtime (for example exporting
FastAPI's OpenAPI schema from the project's virtual environment), `anneal audit`
recommends preparing generated constants with `anneal setup` and verifying the
actual native generator via `[[verify.native]]` rather than re-implementing
schema extraction separately.

### Declared generated paths committed in Git (fact)

Inspects every generated destination routed via `deps` or `data` (and direct
producer outputs such as `genrule.outs` or `nickel_eval.out`) against Git:

- **Committed without `[[materialize]] tracked = [...]`** (`high`) — `anneal
  setup` and `anneal materialize` refuse to overwrite tracked destinations.
  Suggests migrating the file out of Git (`git rm`, `.gitignore`, untracked
  `[[materialize]]`, `anneal setup`) or explicitly declaring `tracked = [...]`
  on a dedicated consumer if checked-in copies are required upstream.
- **Committed under `[[materialize]] tracked = [...]`** (`info`) — reminds that
  `anneal setup --check` skips tracked groups (run `anneal materialize --check`
  in CI) and outlines the migration steps if checked-in copies are no longer
  needed.
- **Configuration hygiene** — flags generated destinations also listed in `srcs`,
  invalid or alias `[[materialize]]` targets, and untracked `[[materialize]]`
  destinations missing from `.gitignore`.

### Tracked generated file headers (heuristic)

Scans bounded prefixes (first 2 KiB / 20 lines) of Git-tracked text files (or
bounded workspace files outside Git) that are not already declared as Anneal
generated routes. Matches comment-line banners such as `@generated`,
`DO NOT EDIT`, `Auto-generated`, `Code generated by`, and `Generated from`,
grouped by directory so generated SDK folders produce one concise finding.

### Missing consumers and native setup gaps

- **Unconsumed producers (fact)** — `unconsumed_producer` identifies a generator
  with zero reverse dependencies and no `[[materialize]]` entry naming it.
  This covers `genrule`, `nickel_eval`, `http_file`, `http_archive`, Python
  workspaces with `generate`, and npm or pnpm scripts with declared outputs.
  The finding applies to the whole target. A dependency on one output can
  leave another unused without triggering it.
- **Drift-check-only producers (heuristic)** — generators consumed exclusively
  by `command_test` targets, with no build or workspace consumer depending on
  their output.
- **Missing `[[materialize]]` for native consumers (heuristic)** — targets
  routing generated outputs into directories containing native manifests
  (`pyproject.toml`, `package.json`, `Cargo.toml`, `CMakeLists.txt`) without a
  `[[materialize]]` entry in `anneal.toml`.

### Graph hygiene: unused intermediate targets

Consumers own dependency edges ([DESIGN.md](../DESIGN.md), [rules](rules.md)).
A producer never lists its consumers, so the audit derives use from the other
direction. It starts at the repository's roots and follows declared `deps`,
`data`, `src` and other label attributes. Targets left over are unused
intermediates. This finds whole chains, not only targets with zero reverse
dependencies: a patched source tree consumed only by an orphaned subtree is
reported along with the subtree.

These targets are roots and are never reported:

| Root | Source |
| --- | --- |
| `test` | `command_test`, `browser_test` |
| `service` | `service` |
| `workspace` | `cargo_workspace`, `python_workspace`, `npm_workspace`, `pnpm_workspace` |
| `export` | `tar_pkg`, `oci_image` |
| `alias` | `alias`, so a named entrypoint keeps its target |
| `tool` | `http_file(executable = True)` |
| `staged` | a `genrule` or `nickel_eval` whose outputs are a native manifest or lockfile, or a file another target lists as a source ([`anneal stage`](stage.md)) |
| `materialize` | `[[materialize]] target` |
| `required` | `[[verify.required]]` `target` and `when` labels |
| `entrypoint` | `[audit] entrypoints` |
| `mentioned` | an absolute label in CI workflows, task runners, scripts, package scripts, docs, `[[verify.native]]` or `[[setup.install]]` argv |
| `unclassified` | any rule kind this check does not know |

Label mentions are read from Git-tracked files, or from the bounded workspace
scan outside Git. `BUILD` files are excluded because they declare edges.
Patterns such as `//...` do not count as requests. The search reads at most
2,048 files of 256 KiB each.

The remaining kinds are intermediates. `filegroup`, `patch_tree`,
`overlay_tree` and `subtree` only supply inputs to a consumer. `genrule`,
`nickel_eval`, `http_file`, `http_archive`, `github_repository` and
`git_repository` produce something a person might request directly.

The audit reports three kinds of evidence:

- **`unused_intermediate` (fact, medium)** is definite. No root reaches the
  target, the configuration parsed, and either every target in its chain only
  supplies inputs or `[audit] entrypoints` is declared. Evidence lists the
  unreachable consumers and chain heads.
- **`unreachable_intermediate` (heuristic, low)** is uncertain. No root reaches
  the target, but a generator or download in its chain might be built directly
  with `anneal build`, or some evidence is missing. A chain head with zero
  consumers keeps its existing `unconsumed_producer` finding instead.
- **`unused_output` (heuristic, info)** names a script output group of a
  consumed npm or pnpm workspace that no consumer selects with
  `//pkg:target[group]`. Scripts may still write it for direct use, so it is
  never a blocker. Outputs of a `genrule` with several `outs` are routed as one
  tree and cannot be told apart.

Nothing is reported as definite when `[audit]` or `[verify]` is invalid, or,
without declared entrypoints, when the Git file list or the label search was
truncated. `hygiene.complete` and `hygiene.incomplete` explain why.

#### Declare entrypoints

Direct requests and exports are invisible to the graph. Declare them in
`anneal.toml` to make every unreachable intermediate a definite finding:

```toml
[audit]
# Targets requested directly or exported: built in release jobs, run as
# tools or downloaded by people. Exact labels or package patterns.
entrypoints = ["//release:notes", "//tools/..."]
# "warn" (default) reports; "deny" makes `anneal audit --strict` and
# `anneal verify --strict` or `--no-new-gaps` fail on unused_intermediate.
unused_intermediates = "deny"
```

Entries are exact base labels (`//pkg:name` or `//pkg`), `//pkg/...` or `//...`.
A subtarget, a relative label or an unknown key is reported as
`invalid_audit_policy` (high). An entry that matches no target is reported as
`audit_entrypoint_unmatched` (high). Both fail strict audits. A declared
entrypoint no longer gets an `unconsumed_producer` finding. The list declares
roots only. It never names consumers, so adding a consumer still needs no
change to the producer or the policy. A label named in CI is still honored
when the list omits it.

#### Enforce in CI

`unused_intermediate` blocks a strict audit only when the policy asks for it.
Without changing `anneal.toml`, a CI job can opt in with a flag:

```sh
anneal audit --strict --deny-unused --json
```

With `unused_intermediates = "deny"`, `anneal audit --strict`,
`anneal verify --strict` and `anneal verify --no-new-gaps` all include
`unused_intermediate` blockers by target label. A repository with existing
leftovers can record them with `anneal baseline create` and then block only
new ones with `--no-new-gaps`. Uncertain findings and unused output groups
never block.

A definite finding means the declared graph does not use the target. It
cannot prove that no person or external system builds it. Removing a target
is still a review decision. List anything kept on purpose in `entrypoints`.

## JSON output (`--json`)

`anneal audit --json` emits a single version 1 JSON object on stdout:

```json
{
  "version": 1,
  "ok": true,
  "command": "audit",
  "summary": {
    "configured": true,
    "targets": 4,
    "packages": 2,
    "git_repo": true,
    "facts": 2,
    "heuristics": 1,
    "proposals": 3,
    "scan_truncated": false
  },
  "graph": { "...": "..." },
  "hygiene": {
    "entrypoints": "open",
    "unused_intermediates": "warn",
    "roots": { "test": 2, "workspace": 1, "mentioned": 1 },
    "reachable": 6,
    "intermediates": 3,
    "definite_unused": 1,
    "uncertain_unused": 1,
    "unused_outputs": 0,
    "mention_files": 5,
    "complete": true
  },
  "facts": [ { "code": "...", "basis": "fact", "severity": "high", "subject": "...", "summary": "...", "evidence": [], "suggestion": "..." } ],
  "heuristics": [ { "code": "...", "basis": "heuristic", "severity": "medium", "subject": "...", "summary": "...", "evidence": [], "suggestion": "..." } ],
  "proposals": [ { "basis": "fact", "kind": "...", "subject": "...", "summary": "...", "commands": [] } ],
  "scan": { "max_depth": 6, "max_dirs": 512, "max_files": 4096, "scanned_dirs": 8, "scanned_files": 24, "truncated": false }
}
```

## Safety and scanner bounds

- **Zero script execution** — `anneal audit` only parses static files and, when
  inside a Git worktree, runs read-only `git ls-files` / `git check-ignore` with
  `GIT_OPTIONAL_LOCKS=0`.
- **Symlink safety** — directory walks and file reads never follow symlinks,
  preventing traversal loops and workspace escapes.
- **Bounded scanning** — hard caps on depth (`6`), visited directories (`512`),
  inspected files (`4096`), entries per directory (`1024`), manifest bytes
  (`256 KiB`), lockfile bytes (`2 MiB`), and header prefix reads (`2 KiB`). If
  any cap is reached, `scan.truncated` is set to `true` and noted in the output.
- **Graceful non-Git degradation** — outside a Git repository, manifest, graph,
  and bounded file-header checks still run while Git tracking/ignore checks are
  explicitly noted as skipped.

## Declared verification paths

`anneal coverage` lists recognized source files and the declared checks
and tests reachable through their inputs and downstream dependencies.
Use `--gaps` to list only uncovered paths. `--json` includes the input
targets, reachable test and check labels, scan bounds and totals. SQL files
inside `migrations/` are included. A new migration omitted from the inputs
of a tested graph appears as uncovered and can block strict verification.
SQL dumps elsewhere do not trigger this check. Files
that reach checks alone appear as `check_only` in the full listing.

The scan considers explicit `src` and `srcs` attributes plus language-specific
workspace inputs such as Rust files under `cargo_workspace`. It respects
Cargo `exclude` prefixes. Nested Cargo and JavaScript packages outside
the declared workspace membership can appear as uncovered even when
the parent has a test target. A requirement that adds a suite to the schedule
does not give it a source file. Use `deps` or `data` to route artifacts.
A declared path is an estimate. A test might never import a given module,
and a custom shell command can read data the scanner cannot classify.
For recorded line evidence use `anneal tests-for FILE --line N`.

## Require consumers in CI

`unconsumed_producer` alone does not fail `anneal audit --strict`. A repository
that requires every detected generator to have a declared consumer or
materialization entry can enforce that policy in CI with Bash and jq.
Review standalone exports first. A release job may request an artifact directly.

```bash
set -eo pipefail
anneal audit --json | jq -e '
  if (.summary.configured != true or .summary.scan_truncated != false)
  then error("Expected a configured workspace and a complete audit")
  else [.facts[] | select(.code == "unconsumed_producer") | .subject]
    | if length == 0 then true else error("Unconsumed producers: " + join(", ")) end
  end'
```

This checks declared dependencies. It cannot establish which files a command
opened or whether deleting a target is safe. To connect a missing consumer,
add the dependency to that consumer's `deps` or `data`.

`unconsumed_producer` is not reported for a target named in `[audit]
entrypoints` or `[[verify.required]]`, a staged manifest generator or an
executable download. A label named only in CI or docs keeps the finding. The
jq recipe sees zero-consumer targets only. To enforce whole unreachable
chains with built-in strict and baseline support, use
[graph hygiene](#graph-hygiene-unused-intermediate-targets) with
`unused_intermediates = "deny"`.

## Strict policy and CI reconciliation

Start with `anneal audit --strict --json`. It exits 1 for an unconfigured
workspace, a truncated scan, high-severity findings such as uncovered
sources, or recognized gaps in CI, Cargo, Python or JavaScript workflows.
The `blockers` array identifies each finding by code and subject. Other
heuristics stay advisory. Resolve the findings before making strict policy
a merge gate. Large repositories can exceed the scan bounds even when
every check is declared.

The scanner compares literal GitHub Actions `run` commands and tox.ini test environment commands against targets
and configured native checks in their package. It recognizes common Cargo
feature flags, Cargo test scope, npm-family script names, Python test and lint tools, and
some other runners. It follows literal local shell scripts up to two
levels deep, reading at most 64 KiB per script. A filtered pytest check
does not establish coverage of an unfiltered CI suite. A `cargo test --lib` job can match a target with doctests
disabled. An unqualified `cargo test` job needs a matching target that includes
doctests and has no integration suite exclusions. Review the reported line numbers. Matrix expansions,
reusable workflows, arbitrary shell syntax, test filters, version differences
and service setup need human review. A matching name alone cannot establish
equivalent behavior. No workflow command is executed by the audit.

[Strict verification](verify.md#review-what-ran) applies the same policy
and checks the evidence from the actual run.
