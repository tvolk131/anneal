# Generated inputs and native setup

**Commit the inputs, generator and package declarations. Keep generated
files out of Git.** Give the consumer a dependency on the producer using
`deps` or `data`. Omit generated paths from `srcs`. Managed builds, tests
and verification then get the current bytes in their sandbox even when
the checkout contains no generated files. A specification change can be
a one-file diff.

For example, a root package could generate a Python module for a test.

```python
genrule(
    name = "version",
    srcs = ["version.txt"],
    outs = ["version.py"],
    cmd = "sed 's/^/VERSION = /' version.txt > version.py",
    deterministic = True,
)
command_test(
    name = "consumer",
    srcs = ["check.py"],
    deps = {"//:version": "generated/version.py"},
    toolchains = ["python"],
    cmd = "python3 check.py",
)
```

Only native tools that read the checkout need copies. For instance, add
`/generated/version.py` and `.anneal/` to `.gitignore`, configure the
consumer in `anneal.toml` and run `anneal setup`. It builds the required
producers and skips the consumer. Include that command in the native
onboarding instructions, CI jobs and image builds that need the copies.

```toml
[[materialize]]
target = "//:consumer"
```

Use [`anneal gen --check`](generation.md) to detect stale configured copies.
Run `anneal gen` to update them once or `anneal gen --watch` during development.

## Verification

An ordinary `anneal verify` checks selected consumers after their managed
actions succeed. It rejects Git-tracked files at generated input paths, even without a
`[[materialize]]` entry. This includes files below generated directory roots. It detects edits to
copies previously written by setup. Missing ignored copies and intact copies
from an earlier generation do not affect the sandbox. Run
`anneal setup --check` to check native freshness independently, including
when your only edit is to an ignored file that Git cannot select.

For legacy `tracked` groups, verification compares the entire declared set
and file bytes with the outputs of the selected graph. Mismatches fail
without rewriting the checkout. Inspect `generated_issues` in the JSON
report, or run `anneal failures`. Prefer migrating the group out of Git.

## Directory outputs, executable bits and symlinks

A producer can output a directory tree, such as a `github_repository` or
`http_archive` checkout. Setup copies it with the same file modes and links
that it has in the sandbox.

- Copies are read-only. Executable files get mode `0555` and other files
  get `0444`. A copy written by an older release with the wrong mode is
  fixed with `chmod`, so its contents and modification time do not change.
- A relative symlink is recreated with its exact target text when it
  resolves inside the tree. Resolution follows the links in the tree the
  way the kernel does, so `a/b/up -> ../..` is kept but `trick -> a/b/up/..`
  is rejected.
- Setup skips absolute links, links that escape the tree, loops and
  malformed targets. Each one is reported on stderr as
  `skipped <path> -> <target> — unsafe symlink (<reason>)`. The exit status
  does not change. These links still exist inside the sandbox.
- Setup never writes through a symlink. It refuses to write when the
  destination or a parent directory is a symlink it did not create, even
  with `--force`. Files are written to a temporary name in the same
  directory and then renamed into place. `--check` reports a retargeted
  link as `STALE`. Setup refuses to replace it without `--force`, and
  `anneal materialize --clean` leaves it in place.
- `tracked` groups and `anneal stage` accept regular files only. They
  report an error for a symlink in a directory output.

Setup records each copy in `.anneal/materialized`. A manifest that
contains an executable file or a link uses format v2. Releases before
this change cannot read v2 and report a corrupt manifest. Run
`anneal materialize --clean` with the newer release before you downgrade. A
manifest with only plain files stays in v1.

`http_archive` with `strip_prefix` copies links as links (`cp -R -P`). It
rejects a prefix that is itself a symlink. This changes the action key, so
existing archive outputs are fetched again once. Tree digests do not
change.

Symlinks in your own checkout are not yet inputs: source collection skips
them. Only links inside fetched or generated trees are kept. See
[outcome fidelity](benchmarks/outcome-fidelity.md) for measurements and
the remaining gaps.

## Find a file's inputs

Run these commands in the [polyglot example](../examples/polyglot).
Discovery works before you build anything.

```sh
anneal impact config/app.ncl
anneal owners web/packages/app/generated/app-config.json
anneal describe //web:web --json
anneal materialize //web:web --check
```

Look for the consumer, the producer and the producer's declared sources.
Here `//config:app_config` takes `config/app.ncl` and `config/schema.ncl`.
The source list follows explicit `src` and `srcs` declarations through
dependencies. It can include generator scripts and omit inputs discovered
later by a native tool. Only explicit destination mappings are visible to
these static queries. A check covers the entire consumer, including tree
outputs. It returns 1 for stale or missing files and leaves copies untouched.

## Prepare a fresh checkout

Declare the consumers in the workspace's `anneal.toml`. Each entry uses
a canonical target label. Use the actual consumer behind an alias.

```toml
[[materialize]]
target = "//api:api"

[[materialize]]
target = "//web:web"
```

```sh
anneal setup
anneal setup --check
```

Setup processes the untracked groups in order. Inside a Git checkout,
every destination in the group must be ignored. Setup never writes a
tracked group. A check returns 1 for stale or missing copies. Earlier
groups can remain written if a later one fails. A targeted
`anneal materialize //web:web --refresh` selects one configured consumer.

### Optional native dependencies

For projects with native dependency managers, list the exact commands
in `anneal.toml`. Use workspace-relative working directories. For example,
a Python and npm project using frozen lockfiles might declare these steps.

```toml
[[setup.install]]
cwd = "backend"
argv = ["uv", "sync", "--frozen", "--no-install-project"]

[[setup.install]]
cwd = "frontend"
argv = ["npm", "ci", "--ignore-scripts"]
```

Review these commands first. **`anneal setup --install` executes project
code on the host** with your environment, filesystem and network access.
After preparing generated inputs, it runs each command directly in order
and stops at the first failure. These steps are uncached. Bare `setup`,
`setup --check`, discovery and managed verification never run them.
A setup check only checks generated copies. Use project commands or
[configured native verification](verify.md#run-declared-native-checks)
to check dependencies and behavior.

For example, a FastAPI backend and TypeScript frontend might both import
constants generated from a shared specification. Prepare the two consumers
before importing the app, exporting public OpenAPI or running the native
client generator. Use the project's own virtual environment, settings,
package manager and formatter. Verify the regenerated client against Git.
This exercises the actual schema, including computed response fields.
Anneal does not install native dependencies or run these commands as
part of materialization. See the [client generation example](agents-and-ci.md#prepare-native-checks-in-a-fresh-worktree).

By default, put generated copies in ignored paths. They are read-only.
Anneal records ownership, skips identical bytes and guards removal of
obsolete copies. `anneal materialize --list` shows these records and
`anneal materialize --clean` removes intact copies. The original
`anneal materialize //web:web` also works without a configuration entry.

## Move generated files out of Git

First verify that the generator reproduces the committed bytes. Save any
local edits. Route the outputs to every managed consumer and remove the
corresponding entries from `srcs`. Keep behavioral tests and remove checks
whose only purpose was comparing the generator to a committed copy.

For the Python example above, add `/generated/version.py` to `.gitignore`.
Remove the file with `git rm generated/version.py` and keep the consumer's
`[[materialize]]` entry without a `tracked` list. Separate consumers if
only some outputs are ready to migrate.

1. Run `anneal verify --full` with the native copy absent.
2. Run `anneal setup`, then run the project's native checks. Confirm that
   the regenerated file stays ignored and the deletion stays staged.
3. Commit the migration together with setup instructions for native users,
   CI and release jobs. Test a fresh checkout before relying on it.

After a source edit, `anneal setup --check` reports stale copies. Run
`anneal setup` again to refresh them. Managed verification uses the
producer's output even if someone edits a native copy by hand. Save such
edits before removing the copy and rerunning setup.

## Compatibility with files already committed to Git

For upstream distribution policies requiring tracked files, dedicate a
consumer to the copies. For example, a release target might route the
outputs of two generators to their checked-in names. List **every**
generated destination of that consumer relative to the workspace root.

```toml
[[materialize]]
target = "//:generated_versions"
tracked = ["python/widget/_version.py", "packages/base/src/version.ts"]
```

```sh
# After editing the version specification
anneal materialize //:generated_versions --refresh
git diff -- python/widget/_version.py packages/base/src/version.ts
anneal materialize --check
```

- The tracked set must match the generated files exactly. Use a separate
  consumer for ignored files. No glob expansion occurs.
- Before replacing any file in that group, Anneal checks that each file
  needing replacement exists, is a regular file, and matches the Git
  index and HEAD. It checks raw bytes, so line-ending conversions or
  Git filters can cause a refusal. Symlinks are refused.
- Refresh preserves permissions and replaces each file with a rename.
  A group is preflighted together. An I/O error during publication can
  still leave some files updated. Identical bytes keep their mtime.
- Review and commit changed copies with their inputs. If the specification
  changes again before commit, save your edits and reconcile the first
  diff before refreshing again. Anneal never stages changes for you.
- Tracked copies refreshed this way remain visible to source checks and
  outside the cleanup manifest. They are independent of `--clean`.
  Avoid `--force` for tracked copies. It bypasses overwrite protection
  and takes ownership through the ordinary materialization manifest.

For a generated manifest that changes the next analysis, see
[staged manifests](stage.md).
