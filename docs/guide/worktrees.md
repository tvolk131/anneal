# Multiple Worktrees, Agents, and CI

Anneal is designed for multiple parallel developers or coding agents sharing one host store, as well as reproducible CI pipelines with remote caching and sharding.

## Multi-worktree agent layout

Give each agent or task its own Git worktree. Run the same `anneal` binary and matching `anneal-rustc-wrapper` in every worktree.

- **Shared by default**: the per-user CAS store shares immutable blobs, fixed-output downloads, extracted crates, and wrapped compiler artifacts across worktrees.
- **Private per worktree**: each worktree owns its own writable Cargo `target/`, pnpm `node_modules` snapshots, build explanations, output records, and verification history under `.anneal/local/`.
- **Per-worktree serialization**: concurrent Anneal commands in the same worktree serialize cleanly.
- **Explicit store path**: set `ANNEAL_STORE_DIR` to the same absolute directory across worktrees, or `ANNEAL_STORE_DIR=local` to isolate a checkout completely.

## Set a shared machine budget

Unbounded parallel agents can exhaust RAM, CPU, or disk I/O. Use a shared budget across all worktrees sharing a store:

```sh
# Inspect recommended budget for multi-agent workloads
anneal --performance-profile agents config show --explain

# Apply via environment across agent sessions
export ANNEAL_PERFORMANCE_PROFILE=agents
# or pin an explicit shared slot count:
export ANNEAL_MACHINE_JOBS=4
```

To persist across all projects on your machine, add to `~/.config/anneal/config.toml`:

```toml
[performance]
profile = "agents"

[execution]
machine_jobs = 4
```

How cooperative budgets work:
- Use the same positive `machine_jobs` limit and the same store directory across all participating processes.
- Anneal budgets two independent pools: up to `N` action misses and up to `N` wrapped Cargo compilations. Cache hits need no slot.
- File locks release automatically on process exit or cancellation.
- On busy HDDs or memory-constrained hosts, choose a conservative explicit `machine_jobs` value.

## Cross-worktree coordination and deduplication

- **Fixed-output fetches and Cargo extractions**: peers coordinate on cache misses (waiting up to 10s for the producer to publish locally before falling back).
- **Wrapped Cargo compiler misses**: `anneal-rustc-wrapper` coordinates duplicate crate compilations across worktrees sharing the same store.
- **Stateless deterministic actions & isolated Cargo tests**: eligible actions share producer claims across checkouts (`test --failed` bypasses the claim and result cache).
- **macOS debug paths**: Mach-O debug maps can embed checkout paths, so Cargo builds with debug info scope outputs to the canonical checkout path (portable compiler artifacts still share). Pass `--debug-info none` when building distributable binaries to allow cross-checkout build hits.

## CI pipelines and untrusted pull requests

Fetch full history (or enough commits for a merge base; e.g., `fetch-depth: 0` in GitHub Actions) before using `--base`.

### Untrusted PR verification (Linux Bubblewrap)

```sh
set -eu
anneal doctor --require-enforced
anneal affected --base origin/main --explain --format json
anneal test --require-enforced --remote-cache-read-only --base origin/main --json
```

Untrusted CI safety rules:
- **Enforce Linux sandboxing**: require `--require-enforced` (Bubblewrap namespaces). macOS Seatbelt is `LoudBestEffort` and does not satisfy `--require-enforced`.
- **Read-only remote cache**: pass `--remote-cache-read-only`, omit cache write tokens from PR jobs, and enforce read-only permissions server-side.
- **Isolate stores**: do not share a mutable local store between untrusted PRs and trusted release jobs.
- **Never enable host execution on untrusted PRs**: keep `anneal verify --with-native` and `anneal setup --install` disabled on untrusted code.

### Trusted main-branch cache population

Run full builds and tests on trusted branches with write credentials to populate the remote cache (`ANNEAL_REMOTE_CACHE=https://...` or `ANNEAL_REMOTE_CACHE=gha` with `ACTIONS_RESULTS_URL` + `ACTIONS_RUNTIME_TOKEN`):

```sh
anneal test --require-enforced //... --json
```

Self-hosted remote cache server:

```sh
anneal cache serve --bind 127.0.0.1:8080 --dir /var/cache/anneal --max-bytes 20G --bearer-token "$TOKEN"
```

### Sharding tests across CI runners

Split test actions evenly across runners using historical timings:

```sh
# Record timings once on a full run:
anneal test //... --write-timings timings.json

# Run shards in parallel CI jobs with the same timings file:
anneal test --base origin/main --shard 1/4 --timings timings.json --json
anneal test --base origin/main --shard 2/4 --timings timings.json --json
```

Sharding distributes test actions (including their build dependencies) and keeps compile-only roots on shard 1. `--shard` cannot be combined with `--case` or `--failed`.

## Machine-readable JSON output

Pass `--json` on `plan`, `verify`, `build`, `check`, `test`, `status`, `failures`, `explain`, `outputs`, `inspect`, `diff`, `describe`, `rules`, and `guide` for a single version 1 JSON document on stdout:
- Check both process exit code and top-level `ok` (plus `complete` on `verify` and `status`).
- Treat raw diagnostic messages as potentially sensitive even when truncated.
- Argument parse errors and human warnings go to stderr.
