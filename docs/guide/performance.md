# Performance, Settings, and Cache Retention

Keep `BUILD` definitions uniform across developers and CI. Tune local scheduling, Rust test reuse, and cache retention through developer settings without modifying build graphs.

## Inspect effective settings and precedence

```sh
anneal config paths                                      # workspace, personal, and checkout config paths
anneal config show --explain                             # effective values and where each came from
anneal --performance-profile auto config show --explain  # preview the automatic profile
```

Each key resolves independently from lowest to highest precedence:

1. Target-level `BUILD` fallbacks (`warm_tests`, `incremental_tests`) or off
2. Workspace defaults in checked-in `anneal.toml`
3. Personal settings in `$XDG_CONFIG_HOME/anneal/config.toml` (or `~/.config/anneal/config.toml`)
4. Checkout settings in `.anneal/config.toml` (keep `.anneal/` gitignored)
5. Environment variables (`ANNEAL_PERFORMANCE_PROFILE`, `ANNEAL_JOBS`, `ANNEAL_MACHINE_JOBS`, etc.)
6. Global CLI flags (`--performance-profile`, `--jobs`, `--machine-jobs`, etc.)

Workspace `[policy]` vetoes in checked-in `anneal.toml` override every lower and higher developer layer (including CLI flags):

```toml
[policy]
allow_seed_test_target = false
# allow_reuse_vendor = false
# allow_incremental_tests = false
```

## Performance profiles (`manual`, `auto`, `agents`)

- **`manual` (default)**: uses explicit settings only.
- **`auto`**: conservative local heuristic reserving 1 CPU and 2 GiB RAM, then 1 job per remaining 2 GiB (capped by CPUs), enabling selected incremental Cargo tests (with wrapper) and macOS vendor reuse on machines with >= 8 GiB RAM and >= 10 GiB free space (skipped under `CI=true`/`CI=1`).
- **`agents`**: halves remaining CPUs before applying the memory cap, leaving headroom across concurrent worktrees.

Save a persistent personal preference in `~/.config/anneal/config.toml` or per-checkout in `.anneal/config.toml`:

```toml
[performance]
profile = "auto"

[execution]
machine_jobs = 4

[cargo]
incremental_tests = true
reuse_vendor = true
```

## Measure before tuning

Always measure an actual edit cycle rather than guessing:

```sh
anneal test -v '//:app[test:unit:core]' --case tests::parse
anneal test -v --json '//:app[test:unit:core]' --case tests::parse
anneal build //:app --explain
```

- Check that the action actually ran (a cache hit only reports front-end time).
- On executed tests, `-v` breaks down `materialize`, `run` (`Cargo compile`, `checkpoint`, `Cargo test`, `Cargo test launch: direct`), and `teardown`.
- Use `anneal build <target> --explain` to see which inputs invalidated an action key.

## Cargo edit-loop optimizations

Keep `anneal-rustc-wrapper` installed alongside the matching `anneal` binary: it provides per-crate compiler caching (local CAS and remote cache) and proc-macro tracking.

- **Incremental selected tests (`--incremental-tests true`)**: keeps `CARGO_INCREMENTAL=1` checkpoints for debug selected `[test:...]` binaries in incremental mode and launches native tests directly after compile, often skipping relinking when switching `--case`.
- **Vendor reuse & target seeding (`--reuse-vendor true`, `--seed-test-target true`, or `--warm-tests true`)**: reuses read-only macOS vendor trees or seeds Linux test targets from a matching Cargo checkpoint.
- **Linux shared test artifacts (`--shared-test-artifacts true`)**: experimental option reducing disk usage across many worktrees on the same Linux filesystem (requires debug incremental tests).
- **Proc-macro input declarations (`vendor_proc_macro_inputs` / `proc_macro_inputs`)**: narrows which staged files invalidate vendored or workspace proc-macro consumers. Always audit declarations with `anneal build <target> --verify-macro-inputs` before and after editing suspected inputs.
- **Test dependency reuse (`reuse_test_dependencies = True`)**: reuses eligible workspace compiler outputs locally and audited registry builds on clone-capable filesystems (requires audited `vendor_proc_macro_inputs` covering build script reads).
- **Macro output dedup (`ANNEAL_DEDUP_MACRO_OUTPUTS=1`)**: optional local deduplication of identical `.rlib`/`.rmeta` files from proc-macro consumers on clone-capable filesystems (defaults off because hashing adds reads).
- **Execution mode**: Anneal automatically colors the dirty upward cone `Incremental` and clean targets `Hermetic`. Pass `--exec-mode incremental` to force incremental mode during local iteration, or `--exec-mode hermetic` for cold verification.

## Cache inspection, garbage collection, and retention

Inspect store usage and shared disk blocks:

```sh
anneal cache stats
anneal cache stats --physical
```

Run crash-safe mark-and-sweep garbage collection manually:

```sh
anneal cache gc --dry-run
anneal cache gc --max-bytes 20G --max-age-days 30
anneal cache gc --prune-warm
anneal cache gc --warm-max-age-days 7
```

Configure opt-in automatic retention **only** in your personal `~/.config/anneal/config.toml` (checkouts cannot trigger eviction):

```toml
[cache]
max_size = "100GiB"
max_age = "30d"
warm_max_age = "7d"
test_max_size = "8GiB"
```
