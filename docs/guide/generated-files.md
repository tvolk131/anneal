# Generated Files, Setup, and Materialization

**Commit authoritative inputs, generators, and BUILD declarations. Never commit reproducible generated outputs to Git.**

Anneal routes generated files directly from producers into consumers inside each action's sandbox. A schema, spec, or template change stays a clean minimal diff without noisy generated churn or merge conflicts.

Use [`anneal gen --check`](../generation.md) to detect stale configured copies.
Run `anneal gen` to update them once or `anneal gen --watch` during development.

## Preview a change

Run `anneal impact path/to/schema.proto` before editing. Follow the arrows
from the producer to the consumers and check the separately listed policy
requirements. An explicit input is stronger evidence than a package match.
For a generated destination, the report names its producer, the declared
source paths and a command to check the checkout copy. No build or Git
history is needed. Use `anneal plan` after editing to account for all changes.

## Route generated files through `deps` or `data`

The producer declares what it emits. Each consumer chooses what to use and
where to place it. In the example below, `version.py` is the generator's output
and `generated/version.py` is the test's input path. A second test can map
`//:version` to `lib/version.py` without editing the generator.

Declare the producer (`nickel_eval`, `genrule`, `cargo_workspace`, etc.), then wire it into the consumer using `deps` (for `genrule`, `command_test`, `python_workspace`, `tar_pkg`, `oci_image`) or `data` (for `cargo_workspace`, `npm_workspace`, `pnpm_workspace`). Never list generated output paths in `srcs`.

The destination is relative to the **consumer’s BUILD package**. In a monorepo,
a target in `packages/BUILD.anneal` can map an input to `base/src/version.ts`.
A target inside `packages/manager` cannot reach that sibling with `../base`.
Choose a common package root or give each consumer its own local route.
For `[[materialize]]`, name the consumer whose route matches the editor path.

```python
genrule(
    name = "version",
    srcs = ["version.txt"],
    outs = ["version.py"],
    cmd = "sed 's/^/VERSION = /' version.txt > version.py",
    deterministic = True,
)

command_test(
    name = "version_behavior_test",
    srcs = ["test_version.py"],
    deps = {"//:version": "generated/version.py"},
    toolchains = ["python"],
    cmd = "python3 -m unittest test_version",
)
```

With this graph:
- Managed `anneal build`, `anneal check`, `anneal test`, and `anneal verify` receive exact producer bytes inside the sandbox even when no generated files exist in the working tree.
- Editing `version.txt` automatically rebuilds `//:version` and re-runs dependent actions.
- If a generator reruns and produces identical bytes, downstream consumers hit the cache (early cutoff).

For selected consumers, ordinary verification rejects tracked files at
routed generated destinations even without `[[materialize]]`. It also detects
edits to copies written by setup and stale declared compatibility copies.
Verification never writes a repair.
Ignored edits alone are invisible to Git. Run `anneal setup --check` to
check native copies independently.

## Prepare ignored copies for editors and native tools (`anneal setup`)

Only unwrapped native tools (IDEs, language servers, host dev servers, native test suites) need generated files on disk in the checkout.

1. Add each generated destination and `.anneal/` to `.gitignore`.
2. Register the consuming target in `anneal.toml`:
   ```toml
   [[materialize]]
   target = "//api:api"

   [[materialize]]
   target = "//web:web"
   ```
3. Run `anneal setup` in fresh checkouts and after editing generator inputs:
   ```sh
   anneal setup          # build required producers and write ignored read-only copies
   anneal setup --check  # exit 1 if any ignored copy is missing or stale (writes nothing)
   ```

`anneal setup` builds only the required producers—never the consumers—and refuses to write tracked groups. Use `anneal materialize --list` to inspect owned copies and `anneal materialize --clean` to remove intact copies.

## Optional native dependency installs (`anneal setup --install`)

If a trusted project also needs host dependency commands for native tools, declare them explicitly in `anneal.toml`:

```toml
[[setup.install]]
cwd = "backend"
argv = ["uv", "sync", "--frozen", "--no-install-project"]

[[setup.install]]
cwd = "frontend"
argv = ["npm", "ci", "--ignore-scripts"]
```

**Host safety warning:** `anneal setup --install` runs these commands directly on the host with your environment, filesystem, and network access—outside the sandbox. Bare `anneal setup`, `anneal setup --check`, discovery, and managed verification never run `[[setup.install]]`. Always review commands first and never run `setup --install` on untrusted checkouts.

## Trace a generated file back to its authoritative input

Discovery works without building:

```sh
anneal owners web/packages/app/generated/app-config.json
anneal describe //web:web --json
anneal materialize //web:web --check
```

Look for the consumer, producer, and the producer's declared `src` / `srcs`. Edit the authoritative source—never hand-edit a materialized copy (managed builds ignore manual edits to materialized copies anyway).

## Migrate committed generated files out of Git

Use `anneal audit` to detect generated outputs still tracked in Git or missing routing, then migrate cleanly:

1. Verify the generator reproduces the committed bytes and save any unmerged edits.
2. Route outputs into every managed consumer via `deps` or `data` and remove those paths from `srcs`.
3. Keep or add real behavioral tests exercising the generated code; remove tests whose only purpose was diffing generated files against committed copies.
4. Add the generated paths to `.gitignore`, remove them with `git rm <path>`, and register consumers under `[[materialize]]` (without `tracked`).
5. Verify both paths:
   - Run `anneal verify --full` with the generated copies absent from the working tree.
   - Run `anneal setup`, then run native checks and confirm the copies remain ignored.
6. Document `anneal setup` in native onboarding and CI jobs that run unwrapped tools.

## Compatibility mode for upstream-required tracked files

Only when an external distribution policy strictly requires committing generated files (for example, an sdist/package consumer outside Anneal), isolate those files in a dedicated consumer and list every destination explicitly:

```toml
[[materialize]]
target = "//:generated_versions"
tracked = ["python/widget/_version.py", "packages/base/src/version.ts"]
```

```sh
anneal materialize --check                         # detect drift before refreshing
anneal materialize //:generated_versions --refresh # preflights clean Git index/HEAD first
git diff -- python/widget/_version.py packages/base/src/version.ts
```

- `tracked` must match the consumer's generated destinations exactly (no globs, no mixing ignored and tracked files in one consumer).
- Never use `--force` on tracked files: it bypasses clean-Git overwrite protection.

## Staged manifests (`anneal stage`)

When a generated file changes what `BUILD` analysis must read (`Cargo.toml`, `Cargo.lock`, `package.json`, `package-lock.json`, `pnpm-workspace.yaml`, or `pnpm-lock.yaml`), keep the generator target independent of the consuming workspace (do not pass it through `data`), gitignore the outputs, and run two separate steps:

```sh
anneal stage //app:manifests         # export read-only manifests
anneal stage //app:manifests --check # verify staged manifests are current
anneal build //app:app               # analyze and build using staged manifests
```
