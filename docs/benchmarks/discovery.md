# CLI discovery, audit, plan, coverage and cached-verify overhead (Track D)

This benchmark measures read-only CLI discovery and cached-verification front-end
overhead before and after cutting redundant Git subprocesses, repeated manifest
reads, and unindexed scans across the owned modules:

* **Git query batching and prefix avoidance** (`crates/anneal-query/src/changes.rs`):
  * `changed_since` uses `git diff --relative --name-only --no-renames -z --end-of-options <ref> --`
    instead of spawning `git rev-parse --show-prefix` before `git diff` (2 → 1 Git
    subprocesses; `changed_base` 3 → 2).
  * `dirty` runs `git status --porcelain --no-renames -z --untracked-files=normal`
    first, returning immediately on a clean working tree without calling
    `git rev-parse --show-prefix`, and skipping `rev-parse` on standard repo roots
    (non-symlink `.git/` with `HEAD`, `objects/`, `refs/`, no `worktree` entry in
    `.git/config`, and no `GIT_DIR`/`GIT_WORK_TREE`/`GIT_COMMON_DIR`/`GIT_CONFIG*`
    overrides). Nested workspaces, linked worktrees, custom `GIT_DIR` layouts, and
    malformed `.git` markers fall back to `workspace_prefix` or propagate Git errors.
  * Added `ignored_batch` (`git check-ignore -z --stdin` with `GIT_OPTIONAL_LOCKS=0`
    and direct pipe writes for payloads ≤ 8 KiB) and set `GIT_OPTIONAL_LOCKS=0` on
    `tracked` and `ignored`.
* **Audit scan & graph batching** (`crates/anneal-cli/src/audit/scan.rs`, `audit/graph.rs`):
  * `audit_graph` batches all untracked `[[materialize]]` route ignore checks into a
    single `git check-ignore -z --stdin` call (reusing `scan.ignored` when a non-directory
    route was already classified) instead of spawning one `git check-ignore -q` per route.
  * Batches `tracked_matches` lookups for routes and direct outputs when the Git index
    exceeds `MAX_TRACKED_INDEX_ENTRIES`.
  * Eliminates per-directory `safe_real_dir` ancestor re-walks and repeated
    `DirEntry::file_name()` / `file_type()` calls during the bounded BFS workspace scan.
  * Pre-indexes `GraphContext` by package (`targets_by_pkg`), exact mentions, commands,
    JS scripts, and normalized native-check `cwd`s, and replaces O(M) string allocations
    in `is_declared_generated_path` with zero-allocation `/` boundary checks.
* **Bounded parallel freshness hashing** (`crates/anneal-cli/src/freshness.rs`):
  * Skips spawning `git ls-files` outside a Git worktree (preserving malformed-worktree
    error behavior), passes `GIT_OPTIONAL_LOCKS=0`, deduplicates parent `canonicalize()`
    checks with `HashSet`, and hashes repositories with ≥ 128 files across up to 8
    scoped worker threads while enforcing the exact 256 MiB / 25,000-file safety bounds.
* **Native discovery & coverage streaming** (`crates/anneal-cli/src/native/*`):
  * Reads each `package.json` and `pyproject.toml` once per candidate in `discover_partial`
    and caches ancestor JS workspace metadata across members in `discover_at`.
  * Defers the bounded pytest directory walk until `coverage.json` and edited-test checks
    do not already select a focused command; skips redundant pytest-marker probes in
    `detect_unittest`; skips `find_related` probes for non-focusable JS scripts and
    validates ancestor directories once per path level.
  * Streams `coverage.json` (`serde::de::DeserializeSeed` + `IgnoredAny`) without building
    intermediate `BTreeMap`s for untouched files/lines, caches `SF:` membership per record
    in `lcov.info`, and avoids re-validating already-recorded `(source, test)` pairs.
  * No persistent discovery or stat caches were introduced; every command still reads live
    workspace and Git state.

## Benchmark setup

Measured with [scripts/bench-discovery.py](../../scripts/bench-discovery.py) inside
`nix develop --command` comparing:

* **Before**: frozen release binary `target/next-final/anneal`
* **After**: release binary built via `cargo build --release -p anneal-cli -p anneal-rustc-wrapper` (`target/release/anneal`)

All workspaces are isolated temporary copies of `examples/polyglot` and `examples/api-client`
(initialized as fresh Git repos without modifying `examples/`) plus three generated scale
workspaces (`scale-audit`, `scale-coverage`, `scale-freshness`). Each scenario ran 1 warmup
per binary followed by **11 interleaved paired rounds** with alternating `(before, after)` /
`(after, before)` order to mitigate host-contention drift. Git subprocess counts and JSON
output parity (scrubbing only volatile timestamps, durations, and monotonic `run.id`) were
checked in a separate untimed trace pass.

## Results (11 interleaved paired rounds)

Host: Apple Silicon macOS (14 logical CPUs, APFS, Rust 1.95.0, Nix dev shell).
Host load average during measurement: `41.94 / 30.61 / 20.21` at start, `33.00 / 29.28 / 19.97`
at end (other workspace builds/tests were concurrently active on the host).

### Isolated copies of `examples/polyglot` and `examples/api-client`

| Workspace | Scenario | Median Before | Median After | Median Δ | Min Before → After | Git Calls | JSON Parity |
| --- | --- | ---: | ---: | ---: | ---: | ---: | :---: |
| `polyglot` | `audit --json` | 40.0 ms | 27.7 ms | **-30.6%** | 36.5 → 25.4 ms | 5 → 3 | ok |
| `polyglot` | `coverage --json` | 20.9 ms | 21.8 ms | +4.3% | 18.7 → 18.8 ms | 2 → 2 | ok |
| `polyglot` | `plan --json` (clean) | 28.1 ms | 23.4 ms | **-16.6%** | 27.5 → 22.2 ms | 3 → 2 | ok |
| `polyglot` | `plan --json` (dirty) | 29.1 ms | 23.8 ms | **-18.1%** | 27.9 → 22.8 ms | 3 → 2 | ok |
| `polyglot` | `plan --base HEAD --json` | 36.0 ms | 30.4 ms | **-15.5%** | 33.9 → 28.4 ms | 4 → 3 | ok |
| `polyglot` | `verify --json` (cached) | 52.8 ms | 42.2 ms | **-20.0%** | 50.5 → 39.8 ms | 6 → 4 | ok |
| `polyglot` | `status --json` | 5.2 ms | 5.5 ms | +4.6% | 4.9 → 4.9 ms | 0 → 0 | ok |
| `api-client` | `audit --json` | 20.4 ms | 20.9 ms | +2.6% | 19.6 → 19.9 ms | 2 → 2 | ok |
| `api-client` | `coverage --json` | 14.7 ms | 14.8 ms | +0.7% | 13.4 → 13.7 ms | 1 → 1 | ok |
| `api-client` | `plan --json` (clean) | 29.1 ms | 23.1 ms | **-20.5%** | 27.6 → 22.1 ms | 3 → 2 | ok |
| `api-client` | `plan --json` (dirty) | 27.6 ms | 22.5 ms | **-18.3%** | 26.3 → 21.7 ms | 3 → 2 | ok |
| `api-client` | `plan --base HEAD --json` | 34.8 ms | 29.8 ms | **-14.6%** | 33.0 → 28.4 ms | 4 → 3 | ok |
| `api-client` | `verify --json` (cached) | 47.1 ms | 36.1 ms | **-23.4%** | 45.4 → 35.1 ms | 6 → 4 | ok |
| `api-client` | `status --json` | 12.6 ms | 12.6 ms | -0.3% | 11.4 → 12.1 ms | 1 → 1 | ok |

### Synthetic scale workloads

| Workspace | Scenario | Median Before | Median After | Median Δ | Min Before → After | Git Calls | JSON Parity |
| --- | --- | ---: | ---: | ---: | ---: | ---: | :---: |
| `scale-audit` | `audit --json` (32 routes, 400 files) | 225.5 ms | 35.1 ms | **-84.4%** | 209.7 → 33.5 ms | 33 → 2 | ok |
| `scale-audit` | `coverage --json` (400 files) | 15.1 ms | 15.0 ms | -0.3% | 14.3 → 14.5 ms | 1 → 1 | ok |
| `scale-coverage-py` | `tests-for` (6,000-file / 5.0 MB `coverage.json`) | 9.9 ms | 9.2 ms | **-6.9%** | 9.2 → 8.9 ms | 0 → 0 | ok |
| `scale-coverage-js` | `tests-for` (8,000-file / 2.9 MB `lcov.info`, 20 pkgs) | 10.0 ms | 9.4 ms | **-5.7%** | 9.4 → 9.0 ms | 0 → 0 | ok |
| `scale-freshness` | `status --json` (1,000 files, ~8 MiB) | 32.6 ms | 24.0 ms | **-26.4%** | 30.7 → 21.1 ms | 1 → 1 | ok |
| `scale-freshness` | `verify //:ok --json` (cached, 1,000 files) | 117.8 ms | 87.8 ms | **-25.5%** | 95.7 → 77.1 ms | 3 → 2 | ok |

All 20 scenarios achieved full JSON output parity (`20/20 ok`).

## Correctness coverage

[crates/anneal-cli/tests/discovery_perf.rs](../../crates/anneal-cli/tests/discovery_perf.rs)
and unit tests in `crates/anneal-query/src/changes.rs` verify:

* `audit --json` batches `git check-ignore` across 12+ file and directory materialized routes
  while preserving exact `materialize_destination_unignored` and `declared_generated_committed`
  findings;
* `plan --json`, `--since`, and `--base` eliminate `git rev-parse --show-prefix` on standard
  repo roots while preserving deletions, renames (both sides), untracked files, nested
  workspaces (`apps/ws`), linked worktrees (`git worktree add`), and error reporting on
  malformed `.git` files;
* `.gitignore` rules for absent `Cargo.lock` files, ignored vs. unignored untracked sources,
  nested standalone `anneal.toml` workspaces, and symlink skipping remain intact;
* streaming `coverage.json` / `lcov.info` parsing and JS workspace manager inheritance work
  on multi-file reports; and
* parallel `freshness::capture` detects edits and deletions above the 128-file threshold and
  avoids spawning `git ls-files` outside a Git worktree.

## Limitations and remaining overhead

* **Host contention**: measurements were collected on a heavily loaded shared host (load
  average 33–42). Interleaved paired rounds and min latencies reduce bias, but small deltas
  within ±1 ms (e.g., `polyglot coverage`, `api-client audit`, `polyglot status`, where Git
  subprocess counts did not change) reflect scheduling noise rather than regression.
* **Subprocesses owned outside Track D**:
  * `plan::collect_changes` still invokes both `changes::dirty` and `changes::untracked`
    (2 Git calls after removing `rev-parse`), and `verify` still invokes `changes::dirty`
    twice across `Scope::plan` and `query::focus_cone` (4 Git calls total instead of 6).
    Merging those call sites would require edits in `plan.rs` / `verify.rs` / `query.rs`,
    which were out of scope for Track D.
  * `coverage --json` still invokes `scan_workspace`, which runs `git check-ignore` on
    untracked `Cargo.lock` candidates (such as Cargo workspace member directories in
    `examples/polyglot`) because `audit/coverage.rs` shares `scan_workspace` with `audit`.
* **Freshness hashing without a persistent cache**: `freshness::capture` still hashes live
  working-tree bytes on every `verify` and `status` call so it remains independent of Git
  index staging and mtime skew. Parallel hashing cuts ~26% on 1,000 files (~8 MiB), while
  very small repositories (< 128 files) stay single-threaded to avoid thread-spawn overhead.
