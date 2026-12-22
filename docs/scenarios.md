# Declarative Repository Acceptance Scenarios (`anneal scenario`)

`anneal scenario <file.toml> [--json]` replays deterministic, multi-step Anneal
acceptance scenarios against pinned upstream repositories in a clean private
workspace.

Because macOS Seatbelt and Linux bubblewrap cannot nest sealed sandboxes inside
an existing sealed Anneal action, `anneal scenario` runs as a dedicated top-level
CLI command outside the nested sandbox while still enforcing strict source
pinning, isolated state, and sealed `anneal verify` execution for every step.

## Replay an upstream upgrade from a fresh checkout

The [revision swap](../scripts/fixtures/scenarios/aho-revisions.toml) fetches
two [commit and checksum pins](../scripts/fixtures/scenarios/aho-revisions/BUILD.anneal).
It starts on aho-corasick 1.1.2, upgrades to 1.1.3, verifies the affected
targets, compares a clean build with the warm result, and reverts. Both
feature configurations must account for 514 cases in total on each revision.

```sh
nix develop --command cargo build --locked -p anneal-cli -p anneal-rustc-wrapper
nix develop --command target/debug/anneal scenario scripts/fixtures/scenarios/aho-revisions.toml --json
```

## Usage

```bash
nix develop --command target/debug/anneal scenario scripts/fixtures/scenarios/aho-corasick.toml
nix develop --command target/debug/anneal scenario scripts/fixtures/scenarios/aho-corasick.toml --json
```

Exit codes:

- `0`: every step succeeded and matched all declared assertions.
- `1`: the scenario executed to its first failing assertion (a structured report
  is still emitted on stdout, with `"ok": false` under `--json`).
- `2`: manifest validation error, missing fixture, digest mismatch, or security
  policy violation.

## Isolation and Retained State

For each run, `anneal scenario` creates a fresh private temporary workspace:

- `repo/`: initialized from the pinned initial source with a clean, isolated
  Git repository (`main` branch, deterministic timestamps, `.anneal/` excluded
  in `.git/info/exclude`).
- `store/`: dedicated Anneal CAS/action store (`ANNEAL_STORE_DIR`) retained
  across all steps so warm runs and `compare_clean_vs_warm` measure real
  in-scenario cache reuse without leaking host store state.
- `.anneal/local/`: retained inside `repo/` across `apply_patch`, `edit`,
  `revert`, `commit`, and `swap_source` steps.

The private temporary directory is removed automatically when the command exits.

## Pinned Sources

A scenario must declare `[source]` (single source) or `[sources.<name>]`
(multiple pinned sources for version swaps) with `initial_source = "<name>"`.

Only two source kinds are accepted — arbitrary `git clone` URLs and unpinned
archives are rejected:

### 1. Approved Anneal Source Targets (`target`)

References a `BUILD` target in the host workspace (or a validated relative
`workspace` subdirectory) whose resolved rule kind is one of:

- `http_archive`
- `github_repository`
- `git_repository`
- `patch_tree`, `overlay_tree`, `subtree`
- `http_file`
- `tar_pkg` (whose transitive closure only uses approved source/file rules)

`anneal scenario` builds the target using the current `anneal` executable:

- Single-file archive targets (`http_file`, `tar_pkg`) are exported via
  `anneal build //pkg:label --out <staging>` and safely extracted.
- Tree targets (archives, repositories, and tree transforms) are built via
  `anneal build //pkg:label --json` and materialized safely as private writable
  files from their recorded canonical tree artifact in the store.

Example using `http_archive` (or `github_repository` once declared in `BUILD`):

```toml
version = 1
name = "upstream-version-diff"
initial_source = "v1"

[sources.v1]
target = "//fixtures:upstream_v1"

[sources.v2]
target = "//fixtures:upstream_v2"
```

### 2. Digest-Pinned Local Archive Fixture (`archive` + `sha256`)

References a `.tar` or `.tar.gz` archive inside the host workspace and verifies
its exact SHA-256 digest before extracting:

```toml
[sources.v1_1_3]
archive = "target/fresh-adoption/aho/aho-corasick-1.1.3.tar.gz"
sha256 = "2399a9c361761c59d00cc6e361ec708546d77cbd7a9a5cc723a22cccecc2704b"
strip_prefix = "aho-corasick-1.1.3"
```

## Baseline Setup (`[setup]`)

Optional mutations applied on top of `initial_source` before the initial Git
commit:

```toml
[setup]
patches = ["scripts/fixtures/fresh-adoption/aho.patch"]
# edits = [{ path = "anneal.toml", content = "[toolchains]\n" }]
```

## Steps (`[[steps]]`)

Steps execute sequentially and stop on the first failure (remaining steps are
reported as `skipped`). Every step accepts an optional `name = "..."`.

### `verify`

Runs `anneal verify --json --explain` in `repo/` with `mode = "full"`,
`"affected"` (default, optional `base` or `since`), or `"target"` (with
`target = "//..."`), plus optional `strict = true`.

Declarative `[steps.expect]` assertions:

| Field | Meaning |
| --- | --- |
| `ok` (required) | Exact expected `ok` verdict (and exit code `0` vs `1`). |
| `complete` | Exact expected `complete` boolean (default `true`). |
| `mode` | Exact expected `mode` string (defaults to requested step mode). |
| `disallow_unrelated_failures` | Reject unexpected failure codes, actions, or cases (default `true`). |
| `failure_codes` | Allowed failure codes when `ok = false` (default `["test_failed"]`). |
| `failed_actions` / `failed_actions_contain` | Exact set / subset of action names with `code != "ok"`. |
| `failed_cases` / `failed_cases_contain` | Exact set / subset of failing test case names across all actions. |
| `targets` / `targets_contain` | Exact set / subset of `scope.targets`. |
| `total_cases` / `min_total_cases` | Exact / minimum total reported test cases across actions. |
| `failed_cases_count` / `min_failed_cases` | Exact / minimum failing test cases across actions. |
| `skipped_cases` | Exact skipped test cases across actions. |
| `allow_zero_case_actions` | Allow test actions with `0` reported cases (default `false`). |
| `max_executed` / `min_local_hits` | Cache/execution count bounds. |
| `[[steps.expect.actions]]` | Per-action checks matching exact `action` or `action_suffix` (`code`, `cases_total`, `min_cases_total`, `cases_failed`, `min_cases_failed`, `cases_skipped`, `failed_cases`, `failed_cases_contain`, `cache`, `match_count`). |

**Unrelated failure protection:** when `ok = false` and
`disallow_unrelated_failures = true` (default), command errors (exit `2`),
unexpected action failure codes (e.g., compile/build errors when `test_failed`
was expected), `test_failed` actions with `0` failed cases, unexpected extra
failing actions, and unexpected extra failing test cases all fail the step.

### `apply_patch`

Applies a validated unified diff from `patch = "path/to/file.patch"` or
`inline = "..."`. Supports `reverse = true` (`git apply -R`), `commit = true`,
and `commit_message = "..."`.

### `edit`

Applies a deterministic file mutation without invoking a shell. Specify `path`
and exactly one of:

- `replace = "..."` + `with = "..."` (requires `expected_matches`, default `1`)
- `append = "..."`
- `content = "..."`
- `delete = true`

Supports optional `commit = true` and `commit_message = "..."`.

### `revert`

Reverts working tree changes while retaining `.anneal/` local state and the
scenario store:

- Default (no fields): `git reset --hard HEAD` and `git clean -fd -e .anneal`.
- `to_ref = "HEAD~1"`: reset/checkout from a validated Git ref.
- `paths = ["src/lib.rs"]`: revert only specific validated workspace paths.
- `patch = "path/to/fault.patch"`: reverse-apply a specific validated patch.

### `commit`

Stages and commits current working tree changes (`message = "..."`). Fails if
there are no changes to commit.

### `swap_source`

Replaces workspace files with another named pinned source (`source = "v2"`)
while preserving `.git/` and `.anneal/` state:

- `preserve_paths = ["BUILD.anneal", "anneal.toml"]`: carry over selected files
  from the previous state.
- `patches = [...]` / `edits = [...]`: apply overlays on top of the new source.
- `commit = false` (default): leaves the exact diff between pinned versions in
  the working tree so a subsequent `mode = "affected"` verify runs only targets
  affected by the version change.

### `compare_clean_vs_warm`

Runs `anneal verify` twice on the exact same repository state:

1. **Warm**: in the retained `repo/` and retained `store/`.
2. **Clean**: in a pristine copy of `repo/` (with `.git/`, without `.anneal/`)
   paired with a brand-new empty store.

Always asserts full semantic parity between clean and warm (`ok`, `exit_code`,
`complete`, `mode`, `targets`, action set, and per-action `code`, `cases`, and
`failed_cases`). Also supports `[steps.expect]` (applied to both runs),
`require_warm_hits = true`, `min_warm_local_hits`, `max_warm_executed`, and
`require_warm_no_more_executed = true` (default).

For deterministic build products, add named actions to compare their actual
outputs. Use the exact action names shown by `anneal verify --explain --json`.

```toml
[[steps]]
kind = "compare_clean_vs_warm"
mode = "full"
compare_outputs = ["genrule //:bundle"]
```

Both runs must contain the named action, a successful result and a nonempty
map of output names to content digests. The maps must match exactly, including
the canonical tree digest of each directory output. Leave volatile products
such as logs or timestamped bundles out of this list.

## Security Model

Scenarios are treated as untrusted inputs with strict boundaries:

- **No host shell commands:** the TOML schema (`deny_unknown_fields`) has no
  shell execution step.
- **No host toolchain opt-in or native host checks:** `ANNEAL_HOST_TOOLCHAINS`
  is stripped from child environments, `--host-toolchains` and `--with-native`
  are never passed, workspace `anneal.toml` files setting
  `[toolchains] provider = "host"` or declaring `[[verify.native]]` are
  rejected, and any reported `native_checks` fail verification.
- **Approved pinned sources only:** arbitrary `git clone` is unsupported;
  archive fixtures require SHA-256 verification; target sources and their transitive
  dependencies must use the approved source rules listed above.
- **Hardened Git & checkout handling:** Git runs with `GIT_CONFIG_GLOBAL=/dev/null`,
  `GIT_CONFIG_NOSYSTEM=1`, `core.hooksPath=/dev/null`, `core.fsmonitor=false`,
  disabled LFS/clean/smudge filters, disabled `file`/`ext` protocols, and
  disabled GPG signing.
- **`.git`, `.anneal`, path, and symlink defenses:** archives, tree artifacts,
  edits, and unified diffs are pre-validated before extraction or `git apply` to
  block absolute paths, `..` traversal, `.git` / `.anneal` writes
  (case-insensitively), symlink/gitlink patch modes (`120000`, `160000`),
  escaping symlinks, and writing through existing symlinks.

## Checked-In Real Example (`BurntSushi/aho-corasick` 1.1.3)

[`scripts/fixtures/scenarios/aho-corasick.toml`](../scripts/fixtures/scenarios/aho-corasick.toml)
replays the pinned `BurntSushi/aho-corasick` `1.1.3` adoption using
[the same v113 pin as the upgrade scenario](../scripts/fixtures/scenarios/aho-revisions/BUILD.anneal),
[`scripts/fixtures/fresh-adoption/aho.patch`](../scripts/fixtures/fresh-adoption/aho.patch),
and [`scripts/fixtures/scenarios/aho-is-match-fault.patch`](../scripts/fixtures/scenarios/aho-is-match-fault.patch):

1. The full baseline (`verify --full`) checks 514 cases across
   `//:aho-corasick` and `//:aho-corasick-all-features` (300 unit tests and
   214 doctests, including 10 ignored upstream).
2. Injects a type-preserving semantic fault in `src/ahocorasick.rs` (`is_match`).
3. Affected verification (`verify`): asserts `ok = false`, `complete = true`,
   exact 4 `test_failed` actions, exact failing test cases
   (`tests::regression_rare_byte_prefilter` and
   `src/ahocorasick.rs - ahocorasick::AhoCorasick::is_match (line 302)`), and
   fails on any unrelated failure.
4. Reverts the fault while retaining `.anneal/` and store state.
5. Compares clean vs warm full verification (`compare_clean_vs_warm`), asserting
   identical semantic results and warm local cache hits.

## Try a different regression

Run a single pinned project from the repository root. The first run downloads
the upstream source and any required dependencies.

```sh
nix develop --command ./target/debug/anneal scenario scripts/fixtures/corpus/scenarios/click.toml
```

Each scenario applies its adoption patch to a disposable checkout. A passing
replay requires the injected fault to fail in the expected way and the repaired
checkout to agree with a clean run.

| Project | What to look for |
| --- | --- |
| [Click](../scripts/fixtures/corpus/scenarios/click.toml) | A short-help formatting bug breaks pytest while type checking passes. |
| [Jinja](../scripts/fixtures/corpus/scenarios/jinja.toml) | A MarkupSafe wheel upgrade changes the locked Python environment. |
| [Unified](../scripts/fixtures/corpus/scenarios/unified.toml) | An npm lockfile edit upgrades vfile, followed by a runtime regression. |
| [Remark](../scripts/fixtures/corpus/scenarios/remark.toml) | A change in the stringifier breaks a downstream pnpm workspace test. |
| [LZ4](../scripts/fixtures/corpus/scenarios/lz4.toml) | A decoder reports one byte too few, which the upstream C harness detects. |
