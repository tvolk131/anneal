# Wave analysis: repeated read-only `plan` / `audit` / `coverage` / `verify` performance

## Bottlenecks found

Profiling the frozen release baseline (`target/wave/before/anneal`) on macOS arm64 showed that repeated read-only discovery/planning commands spent most of their wall time in **redundant serialized Git subprocess spawns** (~20–33 ms per `git` invocation on macOS) and repeated filesystem walks/metadata checks rather than target evaluation:

1. **Redundant Git calls in `plan::collect_changes` (`plan`, `affected`, `verify`)**:
   - Dirty-tree change collection unconditionally ran `git status --porcelain --no-renames -z --untracked-files=normal` **and** `git ls-files -z --others --exclude-standard` (2 Git subprocesses even on a clean tree or when no untracked directories existed).
   - `is_standard_repo_root` in `anneal-query/src/changes.rs` checked `!config.to_ascii_lowercase().contains("worktree")`, which falsely matched `extensions.worktreeConfig = true` (present in the `anneal` repo itself without any `.git/config.worktree` file), forcing an extra `git rev-parse --show-prefix` subprocess (~25 ms).
   - `--base` and `--since` ran `changed_base`/`changed_since` and `untracked` sequentially, and `plan::build_plan` ran `collect_changes` sequentially before `load_workspace` + `verify::configured`.
2. **Duplicate/spurious `git check-ignore` and serialized Git/walk/load in `audit` and `coverage`**:
   - `audit/scan.rs` added `<dir>/Cargo.lock` for **every** `Cargo.toml` directory (including Cargo workspace member crates that do not have their own `Cargo.lock`) to `git check-ignore -z --stdin`. Even on clean Cargo workspaces (`polyglot`, `anneal`), both `audit` and `coverage` spawned a spurious `git check-ignore` subprocess (`coverage` never inspects `Cargo.lock` at all).
   - `audit` spawned a second `git check-ignore -z --stdin` inside `audit_graph` for untracked `[[materialize]]` destinations (3 Git subprocesses total on `polyglot audit`).
   - `audit` and `coverage` ran `git ls-files -z`, the bounded workspace walk, and `GraphContext::load` sequentially.
   - `audit/codegen.rs` called `safe_regular_file` per header candidate, repeating `lstat` on every ancestor directory component and heap-allocating a `Vec<u8>` per file.
3. **Unnecessary cloning on load-cache hits and unmemoized analysis**:
   - `PackageLoadCache::lookup` in `crates/anneal-loader/src/cache.rs` deep-cloned `entry.bzl_deps` and `entry.targets` on every cached package lookup even though `build_package_graph` only borrows `&[RawTarget]`.
   - `Analyzer::visit` in `crates/anneal-analysis/src/analyzer.rs` allocated `memo_key` even when `self.memo` was `None`.

## Changes implemented

- **`crates/anneal-query/src/changes.rs`**:
  - Added `dirty_files(root)` using a single `git status --porcelain --no-renames -z --untracked-files=all -- . :(exclude).anneal/` invocation (clearing `GIT_LITERAL_PATHSPECS` / `GIT_NOGLOB_PATHSPECS` in the child environment so magic pathspecs remain reliable), expanding untracked directories in one subprocess while structurally excluding root `.anneal/` and preserving nested workspaces, deletions, renames, and special characters.
  - Refined `is_standard_repo_root` to inspect `.git/config` directives conservatively (`worktree` key, `[include]`/`[includeIf]`, or existence of `.git/config.worktree`) instead of matching `extensions.worktreeConfig = true`.
- **`crates/anneal-cli/src/plan.rs`**:
  - Switched dirty `collect_changes` to `anneal_query::changes::dirty_files(root)` (cutting 1–2 Git calls from `plan`, `affected`, and `verify`).
  - Parallelized `changed_base`/`changed_since` with `untracked` via `std::thread::scope`, and overlapped `collect_changes` with `load_workspace` + `verify::configured` in `build_plan` while preserving exact error precedence.
- **`crates/anneal-cli/src/audit/{scan.rs,graph.rs,coverage.rs,codegen.rs}` and `crates/anneal-cli/src/audit.rs`**:
  - Split `scan` into `walk_workspace_tree` + `finalize_scan` and ran `GitState::detect`, `walk_workspace_tree`, and `GraphContext::load` concurrently via `std::thread::scope`.
  - Merged `scan` ignore checks and `audit_graph` `[[materialize]]` ignore checks into at most **one** `git check-ignore -z --stdin` batch; skipped member-crate `Cargo.lock` probes inside Cargo `[workspace]` roots (matching `workflows::audit_cargo`) and skipped `Cargo.lock` ignore probes entirely in `coverage`.
  - Added `DirSafetyCache` + reusable stack buffer in `audit_tracked_generated_headers` to avoid redundant ancestor `lstat` syscalls while preserving strict symlink rejection.
- **`crates/anneal-loader/src/{cache.rs,lib.rs}` & `crates/anneal-analysis/src/analyzer.rs`**:
  - Returned borrowed `Option<&[RawTarget]>` from `PackageLoadCache::lookup` (zero cloning of `bzl_deps` or `RawTarget`s on cache hits) and skipped `memo_key` allocation when `Analyzer::memo` is disabled.

The planning and audit paths remain read-only. A subsequent safety review replaced the header scanner’s cached directory checks with an open descriptor for the last parent. A regression test replaces a previously checked directory with a symlink between reads. Timings below predate this change.

## Release measurements on macOS arm64

All 20 [discovery scenarios](history.zip "ZIP member wave-analysis-release.json") matched after volatile fields were removed. Timings are medians of six alternating rounds on a busy 14-core host. The four ordinary clean and dirty plans came in under 50 ms. Base comparisons, cached verification and larger audits still exceeded it.

| Workspace | Command | Baseline ms | Candidate ms | Git processes |
|---|---|---:|---:|---:|
| Polyglot | Clean plan | 43.0 | 27.0 | 2 → 1 |
| Polyglot | Dirty plan | 58.0 | 33.6 | 2 → 1 |
| API client | Clean plan | 64.6 | 32.8 | 2 → 1 |
| API client | Dirty plan | 68.9 | 38.8 | 2 → 1 |
| Polyglot | Plan from HEAD | 62.7 | 54.8 | 3 → 3 |
| Polyglot | Audit | 129.5 | 74.2 | 3 → 2 |
| API client | Coverage | 25.2 | 32.7 | 1 → 1 |
| API client | Cached verify | 123.5 | 72.2 | 4 → 3 |
| 1,000 files | Status | 48.0 | 57.4 | 1 → 1 |
| 1,000 files | Cached verify | 138.2 | 169.9 | 2 → 2 |

The larger freshness case regressed in this run. A [24-round follow-up](history.zip "ZIP member wave-analysis-freshness.json") also saw higher medians on the later release candidate. Status rose from 54.5 to 61.9 ms and cached verification from 135.0 to 162.6 ms. All normalized outputs matched. Load varied considerably and the freshness implementation itself was unchanged. These runs do not isolate the cause.

A [separate 24-round trace](history.zip "ZIP member wave-analysis-trace.json") used the same two builds and fixture with Git Trace2 events and child CPU accounting. Cached verification used two Git calls in both builds. Git reported 14.5 and 13.9 ms of internal time, and total child CPU was 115.8 and 115.1 ms. Median wall time was 133.9 and 131.5 ms. Status took 54.1 and 56.7 ms. The earlier wall-time regression did not reproduce consistently. The trace includes instrumentation overhead and does not capture time spent waiting to launch Git.

The [incremental comparison](history.zip "ZIP member wave-analysis-incremental-release.jsonl") matched all 15 scenarios across four rounds, including all five checks for unexpected writes.

An [earlier debug comparison](history.zip "ZIP member wave-analysis-debug.json") reported one difference in the 6,000-file Python coverage fixture. Comparing the returned JSON showed only the revised missing-lockfile instructions. Selection was unchanged. The release fixture now supplies a minimal lockfile so the test compares historical coverage independently of onboarding messages. The comparison still checks the full normalized result.

## Exact replay commands (for integrated release candidate & Linux)

```sh
# 1. Build integrated release candidate
nix develop --command cargo build --offline --locked --release -p anneal-cli -p anneal-rustc-wrapper

# 2. Matched release-vs-release discovery/plan/audit/coverage/verify benchmark against frozen baseline
nix develop --command python3 -B scripts/bench-discovery.py \
  --before target/wave/before/anneal \
  --after target/release/anneal \
  --rounds 6 \
  --json-out docs/benchmarks/wave-analysis-release.json

# 3. Matched release-vs-release incremental load/analysis benchmark
nix develop --command python3 -B scripts/bench-incremental-analysis.py \
  --before target/wave/before/anneal \
  --after target/release/anneal \
  --rounds 4 \
  --output docs/benchmarks/wave-analysis-incremental-release.jsonl

# 4. Unit and integration regression tests
nix develop --command cargo test --offline --locked -j2 \
  -p anneal-loader -p anneal-query -p anneal-analysis
nix develop --command cargo test --offline --locked -j2 -p anneal-cli \
  --bin anneal -- plan:: audit::
nix develop --command cargo test --offline --locked -j2 -p anneal-cli \
  --test plan --test audit --test discovery_perf --test historical_impact --test incremental_analysis
```
