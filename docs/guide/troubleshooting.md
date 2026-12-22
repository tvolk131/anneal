# Troubleshooting

Use Anneal's offline inspection and diagnostic commands to isolate whether an issue is environment setup, graph analysis, sandbox isolation, cache/toolchain mismatch, or native-tool configuration.

## A file exists locally but the command cannot open it

Look for a missing input hint in the failed action. A relative path from a
tool's error message is a clue. Check its working directory and spelling,
then add the source to `srcs` or route the generator through `deps` or
`data`. A missing-file message alone cannot establish a sandbox denial.

## First diagnostic steps

```sh
anneal doctor                       # check sandbox, store, clone support, workspace basics
anneal doctor //pkg:target --json   # also exercise target analysis and toolchain resolution
anneal config paths                 # find active settings files (works even if malformed)
anneal config show --explain        # inspect effective execution/performance overrides
anneal failures                     # root failures from last verification run
anneal explain //pkg:target --trust # see why an action ran, what changed, and its trust grade
anneal audit                        # detect config, generated-file, and coverage issues
```

## Common issues and fixes

### Plain `anneal verify` fails with pending native checks

- **Cause**: `anneal.toml` defines `[[verify.native]]` checks, and plain `anneal verify` (or `verify --full`) refuses to report a green verdict while required configured native checks remain `pending`.
- **Fix (trusted checkout only)**: Review every `[[verify.native]]` command in `anneal.toml`, prepare native dependencies and generated copies (`anneal setup`), then run `anneal verify --with-native`.
- **Untrusted checkout / PR**: Do **not** run `--with-native`. Inspect `managed_ok` and the managed graph actions separately, or run targeted managed commands (`anneal check //...`, `anneal test //...`).

### Sandbox denial or missing input inside a sealed action

- **Cause**: A command tried to read an undeclared source, generated file, host path, or network endpoint.
- **Fix**:
  1. Check `srcs`, `deps`, or `data` in the target's `BUILD` / `BUILD.anneal` file.
  2. For Python targets, check `anneal verify` / `anneal test` warnings for undeclared `.py` files or test modules, and remember `.venv/`, `.anneal-python/`, and `dist/` are reserved paths.
  3. Never rely on files sitting in the working tree that are not declared as inputs (especially materialized copies). Route generated files via `deps` or `data`.
  4. Never expect network access inside build/test actions; fetch external inputs through hash-pinned `http_file` / `http_archive` or locked Cargo/npm/pnpm/uv rules.

### Native tool or editor says a generated file is missing or stale

- **Cause**: Managed Anneal builds inject generated files inside the sandbox without writing them to the checkout.
- **Fix**:
  1. Ensure the consumer target is declared under `[[materialize]]` in `anneal.toml` and its generated destination is in `.gitignore`.
  2. Run `anneal setup --check` to verify status and `anneal setup` to refresh ignored copies.
  3. If the file is a generated manifest (`Cargo.toml`, `Cargo.lock`, `package.json`, `package-lock.json`, `pnpm-workspace.yaml`, `pnpm-lock.yaml`), run `anneal stage <producer>` first.
  4. Use `anneal owners <path>` to find the producer and its authoritative inputs.

### `BUILD` collides with `build/` directory (CMake or macOS)

- **Cause**: On case-insensitive filesystems, `BUILD` and `build/` collide, or `.gitignore` ignores `build`.
- **Fix**: Rename the package file to `BUILD.anneal` (`git mv BUILD BUILD.anneal`). Labels (`//pkg:target`) do not change. Remove any broad `!BUILD` unignore rule that could unignore `build/`.

### Root `.cargo/config.toml` causes metadata failures on macOS

- **Cause**: Cargo walks ancestor directories looking for `.cargo/config.toml`, which can escape the local sandbox boundary on macOS Seatbelt when a Cargo workspace lives at the repo root above `.anneal/`.
- **Fix**: Keep the Cargo workspace and its `.cargo/config.toml` inside a package subdirectory where practical, or inspect `anneal doctor <target>` diagnostics.

### Mismatched or missing `anneal-rustc-wrapper`

- **Cause**: `anneal` was rebuilt or upgraded without rebuilding `anneal-rustc-wrapper`, or the wrapper is not next to the `anneal` binary.
- **Fix**: Rebuild both together (`cargo build --locked -p anneal-cli -p anneal-rustc-wrapper` or `nix build .#anneal`) and ensure all worktrees sharing a store run the exact same version.

### `--require-enforced` fails on macOS or with host toolchains

- **Cause**: macOS Seatbelt is graded `LoudBestEffort` (not Linux Bubblewrap `Enforced`), and `--host-toolchains` / `provider = "host"` caps cache provenance at `Local`.
- **Fix**: Use pinned toolchains (Nix manifest or `anneal.toml` SHA-256 pins) and run `--require-enforced` on Linux with Bubblewrap (locally via `./scripts/test-linux-sandbox-docker.sh` or in Linux CI).

### `anneal test --case` fails even though tests pass

- **Cause**: `--case` passes `--exact` to libtest and requires positive evidence that the named test actually ran and passed. Typos, missing module prefixes, `#[ignore]`d tests, or passing a multi-binary target instead of a single `[test:...]` selector all fail intentionally.
- **Fix**: Quote a single Cargo test binary selector (e.g., `anneal test '//:app[test:unit:core]' --case module::test_name`).

### Unexpected cache miss or stale `status`

- Run `anneal build //pkg:target --explain` to see exactly which input file, command, env, toolchain, or axis changed.
- Check `anneal status --json` -> `freshness.state` and `freshness.changed_files` to see which files changed since the last verification run.
- Check `anneal diff //pkg:target --against previous` to compare actual produced outputs and archive members between builds.
