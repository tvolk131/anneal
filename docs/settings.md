# Developer settings

Keep the build definition the same for everyone. To try local scheduling and
Rust test reuse for one invocation, run

```sh
anneal --performance-profile auto config show --explain
anneal --performance-profile auto --exec-mode incremental test '//:ws[test:unit:app]'
```

For a persistent choice, put this in `.anneal/config.toml` at the workspace
root for one checkout, or in `~/.config/anneal/config.toml` for all projects.

```toml
[performance]
profile = "auto"
```

Run `anneal config paths` to see the workspace, personal and checkout files
in increasing precedence order, including absent files. It works even when a
file is malformed. Add `--json` for the versioned list of paths and presence flags.

Use `anneal config show --explain` to see each choice and its source.
Add `--json` for a versioned `settings` map with `value` and `source` per key.
This command reads settings without opening a store, loading targets, probing
the network or resolving remote credentials. Unset `incremental_tests`,
`reuse_vendor` and `seed_test_target` settings show the default of false and a
BUILD fallback, because a particular target may still opt in through its
existing attributes. `cargo.shared_test_artifacts` defaults to false with no
BUILD attribute. An unset job count or retention limit is shown as null.

## Precedence

Each key is resolved independently, from lowest to highest priority.

1. Existing `warm_tests` and `incremental_tests` BUILD attributes on a Cargo
   target, otherwise off. The automatic profile can replace these fallbacks.
2. Workspace defaults in the checked-in `anneal.toml`.
3. Personal settings in `$XDG_CONFIG_HOME/anneal/config.toml`, falling back to
   `$HOME/.config/anneal/config.toml` when XDG_CONFIG_HOME is absent or relative.
4. Checkout settings in `.anneal/config.toml`. Keep `.anneal/` ignored by Git.
5. Environment variables.
6. Global CLI flags.

For example, a developer can pin a shared compiler budget and override only
the Rust settings they care about.

```toml
[execution]
machine_jobs = 4

[cargo]
incremental_tests = true
reuse_vendor = true
seed_test_target = false
```

| TOML key | Environment | CLI |
| --- | --- | --- |
| `performance.profile` | `ANNEAL_PERFORMANCE_PROFILE` | `--performance-profile manual\|auto\|agents` |
| `execution.jobs` | `ANNEAL_JOBS` | `--jobs N` |
| `execution.machine_jobs` | `ANNEAL_MACHINE_JOBS` | `--machine-jobs N` |
| `cargo.incremental_tests` | `ANNEAL_INCREMENTAL_TESTS` | `--incremental-tests true` |
| `cargo.shared_test_artifacts` | `ANNEAL_SHARED_TEST_ARTIFACTS` | `--shared-test-artifacts true` |
| `cargo.reuse_vendor` | `ANNEAL_REUSE_VENDOR` | `--reuse-vendor true` |
| `cargo.seed_test_target` | `ANNEAL_SEED_TEST_TARGET` | `--seed-test-target true` |
| `cargo.warm_tests` | `ANNEAL_WARM_TESTS` | `--warm-tests true` |

Boolean flags accept true or false. The environment also accepts 1 or 0.
`warm_tests` sets both platform-specific options (`reuse_vendor` and
`seed_test_target`). The individual keys take priority within the same layer.
`cargo.shared_test_artifacts` opts into [Linux dependency sharing](cargo-check.md#sharing-compiled-dependencies-on-linux)
for selected debug incremental Cargo tests and gives those tests separate
action keys. Settings files
reject unknown preference keys. The workspace file can also contain unrelated
tables such as toolchains.

Only the workspace `anneal.toml` can prohibit an optimization. Each veto wins
over all developer overrides, including CLI flags. Setting
`allow_incremental_tests = false` also disallows `cargo.shared_test_artifacts`.

```toml
[policy]
allow_seed_test_target = false
# allow_reuse_vendor = false
# allow_incremental_tests = false
```

Hermetic actions always skip all Cargo test optimizations. Selected test
checkpoints and shared test artifacts require debug mode. The normal automatic
choice of hermetic or incremental execution per target still applies. Use
`--exec-mode incremental` to force the development path. Scheduling changes
leave action keys alone. Test behavior that affects declared inputs or the
visible environment partitions verdicts.

## Automatic profiles

The default is `manual`. Opting into `auto` or `agents` supplies values only for settings
left unset in the files, environment and CLI. These are conservative heuristics.

- Reserve one available CPU and 2 GiB of memory, then allow one job per
  remaining 2 GiB, capped by remaining CPUs, with a minimum of one. Unknown
  memory limits the estimate to two jobs. Linux accounts for visible cgroup
  v2 memory limits. A matching wrapper enables the shared machine budget.
  Automatic local parallelism is capped by an explicit machine budget.
  Use the same explicit `machine_jobs` across agents with different quotas.
- `agents` halves the remaining CPU count, rounding down with a minimum of
  one, before applying the same memory cap. This leaves more room for Cargo,
  cache lookups and other processes while multiple worktrees are active.
  On a 14-CPU machine with 48 GiB RAM that gives six slots. In our
  [ten-worktree measurement](benchmarks/edit-agents.md) six improved median
  response time and reduced peak memory, while thirteen finished the entire
  batch sooner. Use the same profile across agents sharing a store.
- At 8 GiB RAM and 10 GiB free checkout space or more, enable selected
  incremental tests with a wrapper and vendor reuse on macOS. Unknown
  capacity and `CI=true` or `CI=1` disable these automatic choices.
- Linux target seeding and shared test artifacts remain explicit choices.
  Neither profile enables eviction or changes the Rust profile, linker, sandbox
  or trust rules.

## Personal retention

Only the personal file can set the following optional limits. A checkout
cannot initiate eviction through either of its settings files.

```toml
[cache]
max_size = "100GiB"
max_age = "30d"
warm_max_age = "7d"
test_max_size = "8GiB"
min_free = "10%"
```

Each limit also accepts its [environment variable](retention.md) or CLI flag
`--auto-gc-max-bytes`, `--auto-gc-max-age-days`, `--auto-gc-warm-max-age-days`
`--auto-gc-test-max-bytes` or `--auto-gc-min-free`. Use positive whole days or
binary byte units. The optional free-space floor also accepts 1–50% of the
filesystem. Preview the example floor with `anneal cache gc --dry-run --min-free 10%`
before enabling it. See [disk pressure and cooldown](retention.md#free-space-floor).
