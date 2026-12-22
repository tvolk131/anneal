# Anti-Patterns

Avoid these common mistakes when configuring, developing in, or verifying Anneal repositories.

## 1. Committing reproducible generated outputs to Git

- **Anti-pattern**: Checking generated bindings, version modules, OpenAPI clients, or compiled assets into Git alongside their inputs, then writing drift-check scripts to keep them in sync.
- **Do instead**: Commit only authoritative inputs, generators, and `BUILD` / `anneal.toml` declarations. Route generated files into consumers through `deps` or `data`, omit them from `srcs`, add native copies to `.gitignore`, and configure `[[materialize]]` so editors and native tools get them via `anneal setup`. Run `anneal audit` to catch tracked generated outputs.

## 2. Writing shallow generator-diff tests instead of real behavioral tests

- **Anti-pattern**: Testing only that a generator produces expected strings or matches a committed copy, or mocking away the actual integration boundary.
- **Do instead**: Write real behavioral tests that import/link the routed generated output and exercise actual runtime behavior, serialization, validation, error paths, and end-to-end contracts. Check `cases` and `zero_case_actions` in JSON output to confirm tests ran.

## 3. Running host commands on untrusted checkouts or pull requests

- **Anti-pattern**: Passing `anneal verify --with-native`, `anneal setup --install`, or running discovered native commands automatically on untrusted PRs or unreviewed repositories.
- **Do instead**: Treat `[[verify.native]]`, `[[setup.install]]`, and discovered native suggestions as host code execution outside the sandbox. Review commands first and run them only in trusted checkouts. In untrusted CI, enforce Linux Bubblewrap (`--require-enforced`), `--remote-cache-read-only`, and isolated stores.

## 4. Ignoring pending native checks or incomplete verification

- **Anti-pattern**: Treating `anneal verify --quick`, `anneal retry`, a partial target verify, or a plain `anneal verify` with pending `[[verify.native]]` checks as a final passing verdict—or reading only exit code `0` from `anneal status`.
- **Do instead**: Plain `anneal verify` fails when configured `[[verify.native]]` checks remain pending. Run full verification (`anneal verify --full`, or `anneal verify --with-native` in trusted checkouts with configured native checks) and verify `run.ok == true`, `run.complete == true`, and `freshness.state == "current"` in `anneal status --json`.

## 5. Listing generated paths in `srcs` or routing staged manifests via `data`

- **Anti-pattern**: Putting a generated file in a consumer's `srcs` (causing source/output shadowing or missing-file failures in clean checkouts), or routing a manifest generator into `cargo_workspace`/`pnpm_workspace` via `data`.
- **Do instead**: Route ordinary generated files through `deps` or `data`. For generated manifests needed at analysis time (`Cargo.toml`, `Cargo.lock`, `package.json`, `package-lock.json`, `pnpm-workspace.yaml`, `pnpm-lock.yaml`), keep the producer independent and run `anneal stage <producer>` before building.

## 6. Marking nondeterministic actions `deterministic = True`

- **Anti-pattern**: Adding `deterministic = True` to `genrule`, `command_test`, `pnpm_workspace` scripts, or `python_workspace` wheels without checking whether timestamps, random IDs, or host paths leak into outputs.
- **Do instead**: Run `anneal reproducibility check //:generator` across fresh builds. Use `anneal reproducibility diagnose //:generator` to inspect differing text. Leave `deterministic = False` when outputs vary.

## 7. Unverified `vendor_proc_macro_inputs` or `proc_macro_inputs`

- **Anti-pattern**: Guessing macro input paths to speed up Cargo rebuilds without testing them.
- **Do instead**: Validate with `anneal build <target> --verify-macro-inputs` before and after editing suspected inputs so stale cache hits cannot silently slip in.

## 8. Using `materialize --force` on tracked files

- **Anti-pattern**: Running `anneal materialize --force` to overwrite tracked compatibility copies, bypassing clean-Git index/HEAD verification and corrupting ownership tracking.
- **Do instead**: Use `anneal materialize --check` first, reconcile any local edits, then run `anneal materialize <target> --refresh`—or better yet, migrate those generated files out of Git altogether.

## 9. Hardcoding personal performance tuning in `BUILD` or shared config

- **Anti-pattern**: Committing developer-specific job counts, `incremental_tests`, or cache sizes into `BUILD` files, or running many parallel worktrees with no `machine_jobs` limit.
- **Do instead**: Keep `BUILD` graphs portable. Put personal scheduling and retention in `~/.config/anneal/config.toml` or `.anneal/config.toml`, and set a consistent `ANNEAL_PERFORMANCE_PROFILE=agents` or `machine_jobs` across concurrent worktrees sharing a store.

## 10. Running mismatched `anneal` and `anneal-rustc-wrapper` binaries

- **Anti-pattern**: Upgrading `anneal` while leaving an older `anneal-rustc-wrapper` beside it (or missing it entirely), causing degraded Cargo reuse or protocol errors.
- **Do instead**: Always build and deploy `anneal` and `anneal-rustc-wrapper` together at the same revision across all worktrees sharing a store.
