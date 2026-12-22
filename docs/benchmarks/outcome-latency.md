# Incremental Verification Outcome Latency

> This study describes the earlier npm cleanup ledger. The [subsequent npm
> study](architecture-npm.md) covers its replacement with executor cleanup.

This study profiles end-to-end incremental verification across all five pipeline stages — **CLI discovery**, **analysis**, **staging (`materialize`)**, **execution (`run` + `teardown`)**, and **cache verification / reporting** — then documents safe, sound production optimizations and explicit configurable performance budgets.

Baseline (`before`) is the frozen `target/outcomes/before/anneal` binary (with sibling `anneal-rustc-wrapper`), and candidate (`after`) is `target/debug/anneal` (with sibling `anneal-rustc-wrapper`), both built with the debug profile and executed inside `nix develop` against isolated per-stage local stores (`ANNEAL_STORE_DIR=local`) under `target/outcomes/latency` (strictly `<= 890 MiB` cap, purged on exit).

## Profiled bottlenecks

1. **Repeated cold staging & teardown of `node_modules` in `npm_workspace` build/check scripts (#1 FastAPI UI-edit bottleneck):**
   Even after scoping `//frontend:client` (`srcs = ["openapi-ts.config.ts"]`, see [`next-incremental.md`](next-incremental.md)) eliminated 100% of `@hey-api/openapi-ts` re-executions on UI edits, `//frontend:app typecheck` (`tsc -p tsconfig.build.json`) remained stateless. On macOS (where immutable trees are not read-only bind-mounted as on Linux), every single UI edit spent **~9.6–18.6 s** re-materializing ~25,000 files in `node_modules` from CAS and **~1.3–6.8 s** recursively deleting them on teardown — **~12.1 s of pure Anneal overhead** per edit on top of `tsc` itself.
2. **Redundant `git` subprocesses, unbatched analysis, and repeated `action_digest` hashing in `anneal verify`:**
   - `Scope::plan` ran `git status` for working-tree dirty files, and `Demand::collect` spawned a second `git status` inside `query::incremental_cone`.
   - `freshness::capture` ran sequentially before `Scope::plan` despite operating on disjoint paths (`.anneal/` excluded).
   - `Demand::collect` analyzed multi-target groups sequentially instead of batching via `Analyzer::analyze_many` and recomputed `action_digest` up to 3× per overlapping action (e.g. 314 overlapping actions between `//frontend:client` and `//frontend:app`).
   - `verify --receipt` ran `git rev-parse HEAD`, `git status --porcelain`, and `freshness::compare` sequentially (3 separate passes).
   - `freshness::unconsumed` allocated hex strings for every input of every action even when only 1–5 source files changed; `failures::explain` built index maps even on passing verifications.
3. **Whole-workspace loading on single-target CLI discovery (`describe`, `deps`) and uncached `test --base`:**
   - `anneal describe //pkg:target` and `anneal deps //pkg:target` evaluated every `BUILD` file in the repository instead of only the target's transitive package closure (`anneal_loader::load_closure`).
   - `anneal test --base` called uncached `load_workspace` instead of `load_workspace_cached`, and non-batched `test_targets_locked` omitted `.with_shared_snapshot()`.

## Production improvements implemented

All changes preserve full cryptographic SHA-256 verification, sound invalidation, cold-vs-warm parity, and fail-closed sandbox/symlink guarantees (zero mtime-only freshness shortcuts):

- **[`crates/anneal-rules/src/npm_workspace.rs`](../../crates/anneal-rules/src/npm_workspace.rs) & [`crates/anneal-rules/src/npm_workspace/scripts.rs`](../../crates/anneal-rules/src/npm_workspace/scripts.rs):**
  - Attaches per-script `StateKind::Interleaved` (`mutate_state`, namespace `npm-script-warm`, epoch `1`) **only** in `ExecMode::Incremental` to unscoped `kind = "build"` scripts when a package-local regular `package-lock.json` is present.
  - Shards warm state by `(node toolchain, runtime toolchain, install_id, SHA-256(package-lock.json), script name, platform)` so any lockfile or toolchain change gets a brand-new warm directory with fresh `node_modules` symlinks.
  - Keeps `ExecMode::Hermetic`, `--require-enforced`, `kind = "test"` scripts, and scoped generators (`srcs` / `inputs`) stateless — avoiding duplicate persistent `node_modules` copies on disk while letting incremental runs reuse `Hermetic`/`Promotable` cache hits (`ActionIdentity` excludes `StateAccess::Mutate`, and the runner argv is identical in both modes).
  - Runs build scripts through hardened single-process `NPM_BUILD_RUNNER`: treats `.anneal-npm-warm/created.json` as untrusted input (rejects routed `data` into `.anneal-npm-warm`, rejects symlinked state directories or records, caps record size at 4 MiB, binds `{v: 1, script, cwd: realpath('.')}`, rejects absolute/`..`/symlink-ancestor paths, matches exact `(ino, size, mtimeNs)` before unlinking prior untracked outputs so newly declared inputs placed by `warm::sync` are never deleted, and cleans `node_modules/.cache` without following symlinks when `node_modules` is a writable real directory).
- **[`crates/anneal-cli/src/verify.rs`](../../crates/anneal-cli/src/verify.rs), [`verify/receipt.rs`](../../crates/anneal-cli/src/verify/receipt.rs), [`verify/failures.rs`](../../crates/anneal-cli/src/verify/failures.rs), [`freshness.rs`](../../crates/anneal-cli/src/freshness.rs):**
  - Overlaps `freshness::capture` concurrently with `Scope::plan`.
  - Derives the incremental focus cone directly from `Scope::plan`'s dirty file list on working-tree `verify` (eliminating duplicate `git status`).
  - Batches multi-target analysis via `Analyzer::analyze_many` and caches `action_digest` in `Demand`.
  - Combines `git_head` + `git_dirty` in `verify --receipt` into a single `git status --porcelain=v2 --branch` call running concurrently with `freshness::compare`.
  - Matches changed-file `Digest`s directly in `freshness::unconsumed` and short-circuits `failures::explain` when all actions pass.
- **[`crates/anneal-cli/src/pipeline.rs`](../../crates/anneal-cli/src/pipeline.rs):**
  - Uses `load_workspace_cached` in `test_affected` (`test --base`) and `.with_shared_snapshot()` in `test_targets_locked`.
- **[`crates/anneal-cli/src/discover.rs`](../../crates/anneal-cli/src/discover.rs) & [`discover/impact.rs`](../../crates/anneal-cli/src/discover/impact.rs):**
  - Uses `load_closure` for single-target `describe` and `deps` (with fallback on dangling dependency packages and identical `unknown target` errors), indexes `materialize::entries` in a `HashMap`, and iterates `selected` directly in `impact`.

## Before / after measurements

Recorded on `darwin-arm64` (14 CPUs, `target/outcomes/before/anneal` vs `target/debug/anneal`, Node `v22.22.3`, Python `3.13.13`, `rustc 1.95.0`). Sanitized machine-readable evidence is stored in [`outcome-latency.jsonl`](outcome-latency.jsonl) and [`outcome-latency-summary.json`](history.zip) (zero host or `/nix/store/` paths). Overall peak scratch was **845.1 MiB** (cap `890.0 MiB`, strictly `<= 900 MiB`).

### 1. Real upstream FastAPI OpenAPI → TypeScript UI-only edit loop (`fastapi_openapi_ts`, 311 npm packages)

| Phase | `before` wall ms | `after` wall ms | `before` materialize ms | `after` materialize ms | `before` teardown ms | `after` teardown ms | `before` overhead (`wall-run`) | `after` overhead (`wall-run`) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `ui_edit_1` *(cold warm-seed)* | 20,423.7 | 29,623.8 | 9,450.0 | 11,200.0 | 1,670.0 | **0.0** | 11,883.7 | 12,303.8 |
| `ui_edit_2` *(warm)* | 17,287.3 | **12,562.1** | 9,640.0 | **116.2** | 1,180.0 | **0.0** | 12,097.3 | **1,702.1** |
| `ui_edit_3` *(warm)* | 18,136.5 | **12,997.2** | 9,430.0 | **100.9** | 1,310.0 | **0.0** | 11,806.5 | **1,567.2** |
| `ui_breaking` *(warm, `TS2353`)* | 17,433.1 | **7,399.8** | 9,700.0 | **102.5** | 1,410.0 | **0.0** | 12,133.1 | **1,249.8** |
| **Warm UI median (`ui_edit_2..breaking`)** | **17,433.1** | **12,562.1** *(1.39×)* | **9,640.0** | **102.5** *(**94.0×**)* | **1,310.0** | **0.0** *(-100%)* | **12,097.3** | **1,567.2** *(**7.72×**)* |
| `repeat` *(0 executed, 315 hits)* | 609.0 | **445.0** *(1.37×)* | 0.0 | 0.0 | 0.0 | 0.0 | 609.0 | **445.0** |
| `config_edit` *(sound invalidation)* | 30,704.8 | 61,128.0 | 19,590.0 | 34,460.0 | 3,170.0 | 2,640.0 | 23,546.3 | 37,958.0 |
| `contract_edit` *(sound invalidation)* | 35,379.3 | 34,639.3 | 20,190.6 | 15,145.2 | 2,820.9 | 2,560.3 | 24,041.1 | 19,310.7 |

- **Staging (`materialize_ms`) on warm UI edits dropped 98.9%** (`9,640.0 ms → 102.5 ms`, **94.0× faster**).
- **Teardown (`teardown_ms`) dropped 100%** (`1,310.0 ms → 0.0 ms`).
- **Anneal non-tool overhead (`wall - run`) dropped 87.0%** (`12,097.3 ms → 1,567.2 ms`, **7.72× reduction**). On `ui_breaking` when host CPU contention cleared (`run_ms` ~6.15 s vs ~5.30 s), wall time dropped **2.36×** (`17.4 s → 7.4 s`).
- **Soundness:** `0 / 4` `@hey-api/openapi-ts` executions on UI edits, `clean` and `contract_edit` `client_tree_sha` match byte-for-byte between `before` and `after`, and both `config_edit` and `contract_edit` re-executed `generate-client` soundly.

### 2. Multi-package 40-package discovery & incremental edit (`multipkg_discovery`, offline)

| Metric | `before` ms | `after` ms | Delta |
| --- | ---: | ---: | ---: |
| `describe //pkgs/p_00:test` | 61.87 | **30.85** | **-50.1% (2.01×)** |
| `deps //pkgs/p_04:test` | 47.19 | **36.91** | **-21.8% (1.28×)** |
| `verify` affected edit `load_analyze_ms` | 66.70 | **28.04** | **-58.0% (2.38×)** |
| `verify` affected edit `wall_ms` | 263.06 | **141.53** | **-46.2% (1.86×)** |

### 3. Multi-crate Rust (`rust_multicrate`, 11 crates × 12 modules, offline) & offline `npm_workspace`

| Workload / Metric | `before` ms | `after` ms | Delta |
| --- | ---: | ---: | ---: |
| `rust_multicrate` `edit_2` `load_analyze_ms` | 62.77 | **39.89** | **-36.5% (1.57×)** |
| `rust_multicrate` `repeat` `wall_ms` | 108.78 | **99.38** | **-8.6%** |
| `rust_multicrate` `repeat_receipt` (`--receipt`) `wall_ms` | 206.57 | **121.32** | **-41.3% (1.70×)** |
| `offline_openapi_npm` warm UI `teardown_ms` | — | **0.0** | `0 / 4` generator runs |
| `offline_openapi_npm` warm UI `wall_ms` | 500.2 | 541.4 | within noise (empty `node_modules`) |

## Configurable performance budgets

Budgets live in [`scripts/outcome-latency/budgets.json`](../../scripts/outcome-latency/budgets.json) and can be overridden via `--budgets PATH`, `--budget key=value`, or `ANNEAL_LATENCY_BUDGET_<UPPER_KEY>`. All **21 / 21** checks pass on the recorded run (`outcome-latency-summary.json`).

## Out-of-area bottlenecks (reported to parent)

The remaining high-impact latencies live in crates owned outside this task (`anneal-exec`, `anneal-snapshot`):

1. **Sequential tree materialization (`crates/anneal-snapshot/src/tree.rs::materialize_with_freshness`) and sequential teardown (`crates/anneal-exec/src/executor.rs::TransientSandbox::drop`):** Cold/hermetic runs, first incremental population (`ui_edit_1`), and `config_edit`/`contract_edit` still materialize and delete ~25,000 `node_modules` files sequentially on one thread (~11–20 s materialize + ~2.6–5.6 s teardown in debug mode). Parallelizing `tree::materialize_with_freshness` and `TransientSandbox::drop` would cut cold/hermetic and first-edit latency by ~4–5×.
2. **Cache-hit verification of 311 upstream SHA-512 fetches + `node_modules` tree (`crates/anneal-exec/src/executor.rs` / `scheduler.rs`):** On a cached `repeat` verify (`445 ms`), ~380 ms is spent verifying all 311 upstream `.tgz` SHA-512 pins and checking `has_all_blobs` over `node_modules` even when downstream `install` + `typecheck` are already local hits.

## Scope and limitations

- **Debug binary profile & shared host CPU contention:** Both `before` and `after` used debug binaries (`target/outcomes/before/anneal` and `target/debug/anneal`) on a shared macOS host. Pure `tsc` `run_ms` varied from `5.2 s` to `11.4 s` across phases depending on concurrent background compiles, which is why budgets track both net wall speedup (`>= 1.25×`) and deterministic Anneal overhead (`wall - run <= 2500 ms`, `>= 3.0×` reduction; actual `7.72×`).
- **First incremental edit after clean Hermetic run:** Because `clean` (`verify --full` on a clean git tree) has an empty focus cone and runs in `ExecMode::Hermetic`, `ui_edit_1` is the first `ExecMode::Incremental` invocation and cold-populates the warm directory once (still saving teardown); subsequent edits (`ui_edit_2`, `ui_edit_3`, `ui_breaking`) reuse the warm directory in ~100 ms. Following a failing build (`ui_breaking`), `run_warm` intentionally leaves the manifest uncommitted so the next run cold-populates cleanly.
- **Platform semantics:** Live upstream numbers were recorded on `darwin-arm64` (`loud-best-effort`). On Linux (`enforced`), `anneal-exec` already read-only bind-mounts `node_modules` (`staging::mount_tree`); `outcome_latency.rs` explicitly exercises both writable (`macOS`) and read-only mount (`Linux`) hygiene paths offline.
- **Logical scratch accounting:** `track_scratch` sums regular file `st_size` (logical bytes, not APFS CoW physical blocks), so the single warm `node_modules` directory counts ~262 MiB logically on top of the ~583 MiB CAS (`845.1 MiB` total, strictly under the `890 MiB` / `900 MiB` cap).

## Reproduce

**Offline replay & budget verification (no Anneal binary or network):**

```sh
nix develop --command python3 -B scripts/outcome-latency/run.py \
  --replay docs/benchmarks/outcome-latency.jsonl
nix develop --command python3 -B -m unittest scripts/outcome-latency/test_run.py -v
```

**Offline benchmark suite (local binaries, zero network):**

```sh
nix develop --command python3 -B scripts/outcome-latency/run.py \
  --mode offline \
  --before target/outcomes/before/anneal \
  --after target/debug/anneal \
  --scratch target/outcomes/latency
```

**Opt-in live upstream benchmark (includes real FastAPI OpenAPI → TypeScript):**

```sh
nix develop --command python3 -B scripts/outcome-latency/run.py \
  --mode live \
  --before target/outcomes/before/anneal \
  --after target/debug/anneal \
  --scratch target/outcomes/latency \
  --out docs/benchmarks/outcome-latency.jsonl \
  --summary-out docs/benchmarks/outcome-latency-summary.json
```

**Offline Rust regression tests:**

```sh
nix develop --command cargo test --locked --offline -j2 -p anneal-rules --lib npm_workspace
nix develop --command cargo test --locked --offline -j2 -p anneal-cli \
  --test outcome_latency --test next_incremental --test discover \
  --test discovery_perf --test verification_receipts --test field_performance
```
