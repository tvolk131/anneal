# Build and verification with native tools, Anneal, Bazel, Buck2 and Nx

> **Status:** Reproducible comparative study measured December 16, 2026 on Apple Silicon macOS (Apple M4 Pro, 14 logical CPUs, Darwin 27.2.0 / APFS).
> Raw per-sample records live in [comparison.jsonl](comparison.jsonl) (270 records) and aggregated metrics in [comparison-summary.json](history.zip).
> Reproducer harness: [scripts/comparison/bench_comparison.py](../../scripts/comparison/bench_comparison.py).

## How to interpret this run

The five-way run used the **development-profile Anneal baseline** from before
the incremental loader changes. Bazel, Buck2 and Nx used distributed releases.
All tools used the same language toolchains. The host was busy, and tools ran
in separate time windows. The numbers describe these fixtures and configurations.
They cannot establish a general speed ranking or predict release-build latency.

The most useful findings concern behavior. On the generated client, every
configured graph tool avoided downstream work when the schema bytes stayed
the same. The native pipeline ran all three stages. On the Rust fixture, one
Anneal declaration retained Cargo's workspace graph. The smaller per-crate
Bazel and Buck2 actions completed the single-leaf edit faster in this run.
The chosen configurations and custom rules affect both setup cost and timing.

## Purpose and methodology

This study compares **five actually-executed build/verification approaches** on two representative, self-contained workflows using the **exact same underlying compilers and runtimes** from `nix develop`:

1. **Native**: direct shell pipeline (`./run.sh`) for Workflow 1; direct `cargo test --offline --locked --workspace --lib` (`CARGO_INCREMENTAL=0`) for Workflow 2.
2. **Anneal**: frozen development binary `target/current-integration/anneal` (`anneal 0.0.0`, SHA-256 `9fd73ce8e955df4359ded16a18f284236004eac300e48cfc2d1e2c658a38e0b8`).
3. **Bazel**: official pinned release `9.3.3` (`bazel-9.3.3-darwin-arm64`, SHA-256 `5bcb76f9e94651f1eeec72243a69b03b4cd589c104611c583a59d4abbf9ea15a`, `--strategy=darwin-sandbox`, `--noenable_workspace`).
4. **Buck2**: official date-pinned release `2026-12-15` (`buck2 2026-12-14-5dfdf1e344924cf034eeb3ef0352ad3ae6659022`, `.zst` SHA-256 `84378678f0745db798e765652390fe7b6bcf32867d03bd05cafdb520c448c564`, local execution).
5. **Nx**: pinned `nx@24.1.1` installed locally via lockfile [scripts/comparison/nx-package-lock.json](../../scripts/comparison/nx-package-lock.json) (tarball integrity `sha512-OITPcvD/ac/JY7TvCnp41sRRG5wRVHfPExgD3MoIRYBgpb4W16FRsacEhka1j0E/Pjft1RiWTWBdn0Vdajvbzg==`, `NX_DAEMON=false`).

**Why Nx instead of Pants?** Node v22.22.3 is already present in the repository's Nix development shell, `nx@24.1.1` installs locally in ~59 MiB with SHA-512 lockfile verification, and Nx represents the widely adopted task-graph orchestrator class (content-hashed caching over native commands without a filesystem sandbox) across both polyglot JS/Python and Cargo workspaces. Pants requires a separate scie/PEX bootstrap and heavier cache footprint and was omitted to keep the benchmark disk budget modest and reproducible on macOS arm64.

### Shared environment and pinned runtimes

| Component | Observed value |
| --- | --- |
| Host | Apple M4 Pro, 14 logical CPUs, Darwin 27.2.0 (`arm64`), APFS |
| Host load average | `37.88 / 51.94 / 50.11` at start → `69.96 / 80.11 / 66.33` at end (shared busy host) |
| Python | `Python 3.13.13` (Nix) |
| Node.js | `v22.22.3` (Nix) |
| Rust / Cargo | `rustc 1.95.0 (59807616e 2026-04-14)`, `cargo 1.95.0 (f2d3ce0bd 2026-03-21)` (Nix), `CARGO_INCREMENTAL=0` |
| Measured rounds | 3 rounds each for `cold_fresh` and `clean_warm_daemon`; 1 warmup + 5 rounds for `warm_noop` and each edit/cutoff scenario |

Every tool ran in isolated workspaces under `target/track-f/run-*/` with isolated caches (`ANNEAL_STORE_DIR`, Bazel `--output_user_root`, Buck2 isolated `HOME` + `--isolation-dir`, `NX_CACHE_DIRECTORY`, `CARGO_TARGET_DIR`). Persistent Bazel and Buck2 daemons were explicitly shut down (`bazel shutdown` / `buck2 kill`) between cold rounds and after steady-state runs.

---

## Representative workflows

### Workflow 1: Cross-language generated client (`api-client`)

Derived directly from [examples/api-client](../../examples/api-client):

- `api/schema.py` (Python): defines `@dataclass class Item(title: str, has_description: bool)` and emits `item.json`.
- `codegen/generate.mjs` (Node): reads `item.json` and generates `client/item.mjs` with a `decode(item)` validator.
- `web/item.test.mjs` (Node `node --test`): imports `./client/item.mjs` and verifies valid items pass and numeric `title` throws `/Invalid title/`.

**Commands compared:**

| Tool | Command |
| --- | --- |
| Native | `./run.sh` |
| Anneal | `anneal test //web:app` (with `"deterministic": True` on `web:app` test for cache parity; see caveat below for default `examples/api-client`) |
| Bazel | `bazel test //web:app` |
| Buck2 | `buck2 build //web:app` |
| Nx | `nx run web:test` (`NX_DAEMON=false`) |

### Workflow 2: Multi-crate Rust workspace fan-out (`rust-fanout`)

A 12-crate zero-dependency Rust workspace (`fanout_core` → 10 parallel service crates `svc_01`..`svc_10` → `fanout_app` aggregator, 23 unit tests total):

- Exposes the core architectural split between **coarse native-tool wrapping** (Native Cargo, Anneal `cargo_workspace`, Nx `cargo test -p`) and **fine-grained per-crate `rustc` graphs** (Bazel and Buck2 `rust_library` + `rust_test` rules invoking the exact same Nix `rustc` + `cc`).
- `CARGO_INCREMENTAL=0` is set for Native and Nx to match Anneal's default and non-incremental `rustc` flags in Bazel/Buck2; `doctests = False` / `--lib` avoids empty `rustdoc` invocations across all tools.

**Commands compared:**

| Tool | Command |
| --- | --- |
| Native | `CARGO_INCREMENTAL=0 cargo test --offline --locked --workspace --lib` |
| Anneal | `anneal test //:ws` (`warm_tests = True`, `reuse_test_dependencies = True`, `vendor_proc_macro_inputs = []`, `doctests = False`) |
| Bazel | `bazel test //crates/...` |
| Buck2 | `buck2 build //crates/...` |
| Nx | `CARGO_INCREMENTAL=0 nx run-many -t test --parallel=4` (`NX_DAEMON=false`) |

---

## Execution performance results

All values are **median wall-clock milliseconds** (`min–max` in parentheses) across measured rounds.

### Workflow 1: `api-client` (Python → JSON → Node codegen → Node test)

| Scenario | Native | Anneal | Bazel 9.3.3 | Buck2 2026-12-15 | Nx 24.1.1 |
| --- | ---: | ---: | ---: | ---: | ---: |
| `cold_fresh` *(incl. cold daemon)* | **222.8 ms** *(188.6–273.6)* | 877.3 ms *(876.3–881.1)* | 8471.1 ms *(7994.6–9427.3)* | 5387.5 ms *(3100.0–24091.5)* | 1257.6 ms *(1148.0–1287.2)* |
| `clean_warm_daemon` *(empty cache)* | **158.2 ms** *(157.1–159.2)* | 876.5 ms *(870.0–936.2)* | 1558.9 ms *(1346.9–1674.5)* | 2699.8 ms *(453.4–7054.5)* | 1058.8 ms *(1034.2–1654.9)* |
| `warm_noop` *(no edits)* | 158.4 ms *(155.2–209.9)* | **37.2 ms** *(36.5–37.8)* | 128.4 ms *(117.7–245.2)* | 59.4 ms *(34.9–147.7)* | 554.4 ms *(519.1–783.2)* |
| `comment_edit_cutoff` *(schema comment)* | **162.4 ms** *(155.7–166.1)* | 173.8 ms *(170.9–191.6)* | 243.3 ms *(206.7–272.1)* | 1453.5 ms *(314.3–2652.9)* | 422.9 ms *(400.2–452.3)* |
| `codegen_edit` *(`generate.mjs`)* | **161.2 ms** *(159.2–166.2)* | 443.1 ms *(430.1–456.7)* | 563.5 ms *(394.3–647.4)* | 861.1 ms *(344.2–3855.7)* | 641.8 ms *(607.4–697.7)* |
| `leaf_test_edit` *(`item.test.mjs`)* | **155.5 ms** *(154.2–165.9)* | 250.6 ms *(245.3–302.9)* | 466.9 ms *(378.1–540.0)* | 1339.8 ms *(840.5–2589.3)* | 587.1 ms *(461.3–729.1)* |

**Observed action caching & early cutoff on `api-client`:**

- **All four build/task tools achieved true content-based early cutoff** on `comment_edit_cutoff`:
  - **Anneal**: `7/7 action(s) demanded, 5 cached` (re-ran `python_workspace check` + `generate`; skipped `codegen` and `web:app test` because `item.json` bytes did not change).
  - **Bazel**: `2 total actions` (re-ran `PySchemaGen`; skipped `NodeCodegen` and `node_test`).
  - **Buck2**: `Commands: 1 (local: 1)` (re-ran `py_schema`; DICE skipped `node_codegen` and `node_test`).
  - **Nx**: `Cache: 2/3 hit (67%)` (re-ran `api:generate`; skipped `codegen:generate` and `web:test` via `dependentTasksOutputFiles` globs).
  - **Native**: re-ran all 3 stages every time.
- Anneal reused all seven actions on an unchanged build. All four graph tools skipped downstream work after the comment edit.
- The Buck2 clean build with a warm daemon ranged from 453.4 to 7054.5 ms. The shared host makes it hard to attribute the spread to the tool.
- **Default `examples/api-client` note**: In unmodified [examples/api-client/web/BUILD.anneal](../../examples/api-client/web/BUILD.anneal), `web:app`'s test script intentionally omits `"deterministic": True`. Measuring `anneal verify --full --json` on that unmodified fixture gave `1405.5 ms` cold and `422.5 ms` warm (`local_hits: 6`, `executed: 1` — Anneal cached all 6 setup/build actions and intentionally re-ran the test action).

### Workflow 2: `rust-fanout` (12 crates: `fanout_core` → `svc_01..svc_10` → `fanout_app`)

| Scenario | Native (`cargo`) | Anneal (`cargo_workspace`) | Bazel 9.3.3 (`rustc`) | Buck2 2026-12-15 (`rustc`) | Nx 24.1.1 (`cargo -p`) |
| --- | ---: | ---: | ---: | ---: | ---: |
| `cold_fresh` *(incl. cold daemon)* | 1992.2 ms *(1844.6–2039.0)* | **1768.4 ms** *(1593.7–2256.2)* | 16956.4 ms *(9881.8–24458.3)* | 1994.4 ms *(1424.2–2690.1)* | 2747.8 ms *(2613.8–2829.9)* |
| `clean_warm_daemon` *(empty cache)* | 1849.5 ms *(1324.8–2146.2)* | 1384.5 ms *(1304.8–1568.9)* | 1428.3 ms *(1394.3–1691.9)* | **966.4 ms** *(874.4–1930.6)* | 3781.5 ms *(2856.5–4595.4)* |
| `warm_noop` *(no edits)* | 109.6 ms *(100.3–113.5)* | 57.5 ms *(42.8–65.5)* | 152.6 ms *(124.9–255.2)* | **17.6 ms** *(16.9–27.4)* | 337.6 ms *(301.5–382.8)* |
| `leaf_edit_svc01` *(1 of 10 services)* | 612.4 ms *(580.6–759.7)* | 1039.0 ms *(705.3–1440.5)* | 417.1 ms *(359.8–799.5)* | **351.4 ms** *(326.9–379.0)* | 845.6 ms *(829.7–872.2)* |
| `root_edit_core` *(fan-out to all 12)* | 1156.3 ms *(1026.4–1644.6)* | 1201.7 ms *(945.8–1574.0)* | **857.5 ms** *(792.6–1032.2)* | 2176.3 ms *(1628.8–2611.3)* | 2483.2 ms *(2473.2–2656.2)* |

**What `rust-fanout` demonstrates:**

- **Fine-grained leaf edit win for Buck2 & Bazel**: Editing `crates/svc_01/src/lib.rs` affects only `svc_01` and `fanout_app` (2 of 12 crates). Buck2 (`351.4 ms`, 4 local commands) and Bazel (`417.1 ms`, 5 actions) recompiled and re-tested ONLY those two crates, beating Native `cargo test --workspace` (`612.4 ms`, which runs Cargo's workspace fingerprint check and invokes all 12 test binaries), Nx (`845.6 ms`, `10/12` cached, spawning two `cargo test -p` runs), and Anneal (`1039.0 ms`, `10/14` actions cached: coarse `cargo_workspace` snapshots/restores warm Cargo state and re-runs only the 2 changed test binaries).
- Buck2 had the lowest median for the unchanged Rust workspace. The Anneal command reused all 14 actions.
- **Cold fresh & clean builds**: Without a warm JVM server, Bazel paid `16.96 s` (`9.88–24.46 s`) to extract and boot its server; with the server already running (`clean_warm_daemon`), Bazel dropped to `1428.3 ms` — closely matching Anneal (`1384.5 ms`), behind Buck2 (`966.4 ms`). Nx paid `2.75–3.78 s` because 12 `cargo test -p` tasks contend on Cargo's shared target lock and spawn 12 separate Cargo processes.
- The root edit invalidated all 12 crates. Bazel recorded the lowest median for that edit.

---

## Real fault / repair and sandbox enforcement tests

Every tool was tested against **live breaking mutations followed by repair**, plus **undeclared ambient file reads** to empirically verify macOS isolation boundaries (no theoretical claims — every cell below was executed).

### Workflow 1 (`api-client`) fault & sandbox matrix

| Test | Native (`./run.sh`) | Anneal | Bazel 9.3.3 | Buck2 2026-12-15 | Nx 24.1.1 |
| --- | --- | --- | --- | --- | --- |
| **Fault 1: Schema break** (`title: str` → `int`) & repair | Caught (`rc=1`, 163 ms) → Repaired (`rc=0`, 158 ms) | Caught (`rc=1`, 556 ms) → Repaired (`rc=0`, **39.6 ms** CAS hit) | Caught (`rc=3`, 780 ms) → Repaired (`rc=0`, 703 ms) | Caught (`rc=3`, 2363 ms) → Repaired (`rc=0`, 1702 ms) | Caught (`rc=1`, 565 ms) → Repaired (`rc=0`, 329 ms) |
| **Fault 2: Stale `web/client/item.mjs`** while `schema.py` broken | Caught by `./run.sh` (`rc=1`, 166 ms) *(unwrapped `node --test` **silently passed**, `rc=0`, 77 ms!)* | Caught after `anneal setup` (`rc=1`, 41 ms) → Repaired (`rc=0`, **37.3 ms**) | Caught (`rc=3`, 769 ms) → Repaired (`rc=0`, 681 ms) | Caught (`rc=3`, 4907 ms) → Repaired (`rc=0`, 3450 ms) | Caught (`rc=1`, 416 ms) → Repaired (`rc=0`, 338 ms) |
| **Sandbox 1: Undeclared sibling file** (`api/undeclared_sibling.txt`) | **Allowed** (`rc=0`, 160 ms) | **Blocked** (`rc=1`, 174 ms) | **Blocked** (`rc=1`, 277 ms) | **Allowed** (`rc=0`, 322 ms) | **Allowed** (`rc=0`, 378 ms) |
| **Sandbox 2: Undeclared external host path** (`target/track-f/run/ambient-secret.txt`) | **Allowed** (`rc=0`, 162 ms) | **Blocked** (`rc=1`, 176 ms) | **Allowed** (`rc=0`, 352 ms) | **Allowed** (`rc=0`, 285 ms) | **Allowed** (`rc=0`, 642 ms) |

### Workflow 2 (`rust-fanout`) fault & sandbox matrix

| Test | Native (`cargo`) | Anneal | Bazel 9.3.3 | Buck2 2026-12-15 | Nx 24.1.1 |
| --- | --- | --- | --- | --- | --- |
| **Fault 1: `fanout_core::mix` break** & repair | Caught (`rc=101`, 612 ms) → Repaired (`rc=0`, 1148 ms) | Caught (`rc=1`, 1235 ms) → Repaired (`rc=0`, **44.7 ms** CAS hit) | Caught (`rc=3`, 1041 ms) → Repaired (`rc=0`, 1012 ms) | Caught (`rc=3`, 1574 ms) → Repaired (`rc=0`, 1254 ms) | Caught (`rc=1`, 537 ms) → Repaired (`rc=0`, 310 ms) |
| **Fault 2: `svc_05::compute` leaf break** & repair | Caught (`rc=101`, 397 ms) → Repaired (`rc=0`, 454 ms) | Caught (`rc=1`, 1284 ms) → Repaired (`rc=0`, **60.3 ms** CAS hit) | Caught (`rc=3`, 906 ms) → Repaired (`rc=0`, 753 ms) | Caught (`rc=3`, 396 ms) → Repaired (`rc=0`, 446 ms) | Caught (`rc=1`, 596 ms) → Repaired (`rc=0`, 291 ms) |
| **Sandbox: Undeclared external host path** in `svc_01` unit test | **Allowed** (`rc=0`, 471 ms) | **Blocked** (`rc=1`, 722 ms) | **Allowed** (`rc=0`, 669 ms) | **Allowed** (`rc=0`, 312 ms) | **Allowed** (`rc=0`, 843 ms) |

### Key correctness & security findings from fault testing

1. **All five tools caught 100% of functional regressions and recovered cleanly after repair.** Anneal's content-addressed local store stood out on **repair/revert latency** (`37–60 ms` across both workflows) because reverting a broken edit immediately hit the previously verified action cache entry without re-running Cargo or Node.
2. **Real-world Nx cache-correctness footgun caught during benchmark development**: On our first draft of Nx's `api-client` fixture, `codegen/project.json` used `{"dependentTasksOutputFiles": "item.json", "transitive": false}` without `implicitDependencies: ["api"]` and a `**/item.json` glob. Nx reported **no error** and silently returned stale cache hits (`rc=0`) even when `api/schema.py` was broken! Adding `implicitDependencies` + `^generate` + `**/item.json` / `**/client/**/*` fixed both fault detection and early cutoff, illustrating how manual input-glob configuration in unsandboxed task runners can fail open silently.
3. **Anneal untracked vs materialized worktree artifact behavior**: Planting a raw untracked `web/client/item.mjs` without `anneal setup` causes Anneal to abort with `File exists (os error 17)` (`rc=2`) rather than silently reading or overwriting the unmanaged copy; using `anneal setup` (as documented in [examples/api-client/README.md](../../examples/api-client/README.md)) tracks ownership so `anneal test //web:app` ignores the stale editor copy and fails on the fresh broken schema (`rc=1`).
4. **Empirical macOS sandbox boundaries**:
   - **Anneal** (deny-by-default Seatbelt policy, graded `LoudBestEffort` on macOS and `Enforced` via namespaces on Linux) blocked **both** undeclared workspace sibling reads and undeclared external host reads in both Python and Rust tests.
   - **Bazel** (`darwin-sandbox`) blocked **undeclared relative sibling files** (absent from its execroot symlink forest), but **allowed** absolute reads outside the workspace (`target/track-f/run/ambient-secret.txt`) because Bazel's default macOS sandbox profile permits host filesystem reads for macOS frameworks/dyld compatibility.
   - **Buck2** (local execution without remote execution or a custom sandbox wrapper), **Nx**, and **Native** allowed both undeclared sibling and external host reads.

---

## Adoption, maintenance, and footprint measurements

Measured directly on the generated benchmark workspaces:

### Workflow 1: `api-client`

| Tool | Config files added | Total LOC | Non-blank LOC | Native manifests authoritative? | Notes |
| --- | ---: | ---: | ---: | :---: | --- |
| Native | 2 | 12 | 11 | Yes | `run.sh`, `.gitignore` — no cache, no cutoff, no sandbox |
| Anneal | 5 | 28 | 27 | Yes | `anneal.toml`, 3 `BUILD.anneal`, `.gitignore`; consumes `uv.lock` & `package-lock.json` directly |
| Nx | 6 | 92 | 92 | Yes | `package.json`, `nx.json`, 3 `project.json`, `.gitignore`; manual `implicitDependencies` + output globs |
| Bazel | 7 | 99 | 90 | No | `MODULE.bazel`, `.bazelrc`, `tools/rules.bzl`, 3 `BUILD.bazel`; third-party PyPI/npm packages would add `rules_python` + `aspect_rules_js` |
| Buck2 | 7 | 123 | 109 | No | `.buckroot`, `.buckconfig`, `defs.bzl`, 4 `BUCK`; third-party deps & `buck2 test` require Buck2 `prelude` + `tpx` |

### Workflow 2: `rust-fanout` (12 crates)

| Tool | Config files added | Total LOC | Non-blank LOC | Native manifests authoritative? | Notes |
| --- | ---: | ---: | ---: | :---: | --- |
| Native | 1 | 1 | 1 | Yes | `.gitignore` only |
| Anneal | 3 | 9 | 9 | Yes | `anneal.toml`, 1 `BUILD` (`cargo_workspace`), `.gitignore`; scales O(1) as workspace crates grow |
| Buck2 | 16 | 155 | 132 | No | `.buckroot`, `.buckconfig`, `defs.bzl`, root `BUCK` + 12 crate `BUCK` files; scales O(crates) + requires `reindeer` for crates.io |
| Bazel | 16 | 158 | 140 | No | `MODULE.bazel`, `.bazelrc`, `tools/rust.bzl` + 12 crate `BUILD.bazel` files; scales O(crates) + requires `rules_rust` + `crate_universe` |
| Nx | 15 | 326 | 326 | Yes *(Cargo.toml)* | `package.json`, `nx.json`, `.gitignore` + 12 `project.json` files duplicating cross-crate task edges & input globs |

### Tool installation footprint & runtime architecture

| Tool | Local install size | Persistent daemon? | Runtime requirements |
| --- | ---: | :---: | --- |
| Anneal (`0.0.0`) | 98.5 MiB debug CLI only | No (fresh CLI per invocation) | Pinned toolchains and a matching compiler wrapper for Rust reuse |
| Bazel (`9.3.3`) | 57.6 MiB binary *(+~200+ MiB extracted JVM installBase)* | Yes (JVM server) | Embedded OpenJDK JVM |
| Buck2 (`2026-12-15`) | 117.8 MiB binary *(24.2 MiB `.zst`)* | Yes (Rust daemon, DICE) | Single native Rust binary |
| Nx (`24.1.1`) | 59.0 MiB `node_modules` tree | Optional *(disabled via `NX_DAEMON=false`)* | Node.js + npm lockfile |

---

## Limitations

1. **Shared host contention**: Measurements were collected on a shared Apple M4 Pro with concurrent peer builds/tests (`loadavg` 37.9 → 70.0 on 14 logical CPUs). Median + min/max ranges are reported for every scenario; in particular, Buck2's `api-client` run coincided with a load spike (e.g., `clean_warm_daemon` min `453.4 ms` vs median `2699.8 ms`). Re-running on a quiet host will tighten upper bounds and lower Buck2's `api-client` medians.
2. **Self-contained Bazel/Buck2 Starlark rules vs full ecosystem rule sets**: To guarantee zero-network reproducibility, exact compiler parity (same Nix `python3`/`node`/`rustc`), and modest disk usage, the Bazel and Buck2 harnesses use minimal self-contained `.bzl` rules rather than pulling `rules_python`, `aspect_rules_js`, `rules_rust`, `crate_universe`, or Buck2's full `prelude` + `tpx`. This **understates** Bazel/Buck2's real-world adoption, lockfile-sync, and cold-fetch costs on repos with third-party dependencies, and **slightly favors** Bazel/Buck2 on `api-client` clean builds because Anneal's first-party `python_workspace`/`npm_workspace` rules also validate `uv.lock`/`package-lock.json` and run `python_workspace check` (`py_compile`).
3. **Buck2 test execution via `buck2 build`**: Buck2's `buck2 test` subcommand requires an external test executor (`tpx`). Our Buck2 harness models tests as cached build actions producing `.passed` stamp files via `buck2 build`, which faithfully measures compilation, execution, caching, and early cutoff, but does not measure `tpx` test-protocol overhead.
4. **Nx `NX_DAEMON=false`**: We ran Nx with `NX_DAEMON=false` (Nx's recommended deterministic CI/scripted setting) to prevent file-watcher races during rapid scripted edits and faults. Enabling `NX_DAEMON=true` reduces Nx's project-graph startup overhead on interactive warm no-ops, at the cost of a background daemon and potential watcher lag.
5. **Zero external Rust dependencies in `rust-fanout`**: `rust-fanout` has 12 workspace crates and 0 crates.io packages. With heavy third-party dependencies (`serde`, `tokio`, `syn`), Native Cargo and Anneal benefit from shared/warm dependency caches (see [current.md](current.md#multi-repo-heavy-rust-benchmark-shared-store--anneal-rustc-wrapper--apfs-cow)), while Bazel/Buck2 avoid Cargo's workspace-wide lock/fingerprint overhead at the cost of `crate_universe`/`reindeer` maintenance.
6. **macOS-only execution**: Sandbox grades differ on Linux (where Anneal uses `Enforced` Linux namespaces and Bazel uses `linux-sandbox` mount namespaces, which can block external host paths much more tightly than macOS `darwin-sandbox`).

---

## Follow-up with the optimized CLI

A separate run paired the integrated release build with native tools on the
same fixtures. It used three cold rounds and five warm or edit rounds on the
same machine. The one-minute load average went from 17.02 to 40.45. Compare
columns within this table only. The earlier five-tool run used a different
Anneal build and ran under different contention.

The [108 samples](comparison-release.jsonl) and [summary](history.zip "ZIP member comparison-release-summary.json")
record the compiler and executable identities, ranges and fault checks.
Values are median milliseconds.

| Fixture | Change | Native | Anneal release |
| --- | --- | ---: | ---: |
| `api-client` | `cold_fresh` | 181.8 | 784.7 |
| `api-client` | `clean_warm_daemon` | 155.2 | 782.4 |
| `api-client` | `warm_noop` | 158.6 | 16.0 |
| `api-client` | `comment_edit_cutoff` | 157.9 | 147.1 |
| `api-client` | `codegen_edit` | 159.5 | 383.8 |
| `api-client` | `leaf_test_edit` | 158.1 | 225.3 |
| `rust-fanout` | `cold_fresh` | 1207.0 | 1116.1 |
| `rust-fanout` | `clean_warm_daemon` | 859.6 | 1067.5 |
| `rust-fanout` | `warm_noop` | 56.4 | 17.7 |
| `rust-fanout` | `leaf_edit_svc01` | 366.1 | 577.6 |
| `rust-fanout` | `root_edit_core` | 806.2 | 1623.0 |

The optimized CLI was faster on unchanged inputs in both fixtures. Native
Cargo completed the Rust leaf edit faster, and running the three native
stages directly finished the cold client check faster. Both approaches caught
and recovered from all injected functional failures. Anneal blocked the
undeclared sibling and external reads in the tested configurations.

To repeat only this pair, add `--tools native anneal` to the comparison
command below. This skips the other tool downloads.

## Reproducing this benchmark

The fetcher installs verified Bazel, Buck2 and Nx binaries or packages under `target/track-f/tools/` (no `sudo`, no Homebrew/global installs). All scratch workspaces and caches stay inside `target/track-f/run-*/` and are removed automatically when the run completes.

```sh
# 1. Verify harness unit tests
nix develop --command python3 -m unittest discover -s scripts/comparison -p "test_*.py" -v

# 2. Fetch and cryptographically verify pinned Bazel 9.3.3, Buck2 2026-12-15, and Nx 24.1.1
nix develop --command python3 scripts/comparison/fetch_tools.py --json

# 3. Use an optimized candidate for a new run, or pass the saved development
# baseline to --anneal-bin to repeat the original configuration.
nix develop --command cargo build --release --locked -p anneal-cli -p anneal-rustc-wrapper
nix develop --command python3 scripts/comparison/bench_comparison.py \
  --cold-rounds 3 \
  --warm-rounds 5 \
  --jsonl target/comparison.jsonl \
  --summary-json target/comparison-summary.json

# 4. For an Anneal-only run, pass --tools anneal to skip external downloads.
```
