# Self-hosting Anneal

Anneal's own repository uses root [`BUILD`](../BUILD), [`scripts/outcome-selfhost/BUILD`](../scripts/outcome-selfhost/BUILD), [`stdlib/compatibility/BUILD`](../stdlib/compatibility/BUILD), and [`anneal.toml`](../anneal.toml) to build, check, lint, validate, and test Anneal inside sealed Anneal sandboxes.

## Quick start

Run inside the Nix development shell so `ANNEAL_TOOLCHAIN_MANIFEST` supplies pinned `rust`, `clippy`, `rustfmt`, `node`, `git`, `python`, and `posix-runtime` toolchains:

```sh
# Build the local Anneal binaries (or use an already-installed `anneal` + `anneal-rustc-wrapper`).
nix develop --command cargo build --locked -p anneal-cli -p anneal-rustc-wrapper

# Inspect affected targets and required suites for your working tree.
nix develop --command ./target/debug/anneal plan

# Verify affected work in the working tree.
nix develop --command ./target/debug/anneal verify

# Verify the entire root graph (also works on a clean tree or without Git).
nix develop --command ./target/debug/anneal verify --full
```

CI runs full verification with `--debug-info none` to reduce scratch usage.
On Linux it also passes `--require-enforced`. The separate
[graph check](../scripts/outcomes/graph.py) requires every target in this
repository to be reachable and the audit to be complete. The root declares
no extra entrypoints. Tests, required checks and workspaces already provide
the roots. Other audit findings, including unmodeled test fixtures, remain
visible in `anneal audit` and are outside this reachability check.

The CI lint job also reports first-party production lines per crate. Reproduce
the count locally with `nix develop .#size --command python3 scripts/production-size.py`.
The pinned counter includes all supported platforms, the compiler wrapper and
embedded scripts. It strips test-only items before counting code with Tokei.
When adding external test modules under `src/`, list them in the counter.
The report is informational and has no line budget.

Useful targeted commands:

```sh
nix develop --command ./target/debug/anneal check //:anneal          # cargo check + clippy -D warnings + cargo fmt --check
nix develop --command ./target/debug/anneal build '//:anneal[clippy]'
nix develop --command ./target/debug/anneal build '//:anneal[fmt]'
nix develop --command ./target/debug/anneal test //:corpus_validation
nix develop --command ./target/debug/anneal test //:corpus_tests
nix develop --command ./target/debug/anneal test //:dist_tests
nix develop --command ./target/debug/anneal test //:dist_preflight
nix develop --command ./target/debug/anneal test //:rule_assurance_tests
nix develop --command ./target/debug/anneal test //:differential_tests
nix develop --command ./target/debug/anneal test //:determinism_tests
nix develop --command ./target/debug/anneal test //:wasm_research_tests
nix develop --command ./target/debug/anneal test //:hermit_scripts_check
nix develop --command ./target/debug/anneal test //:stdlib_contracts_tests
nix develop --command ./target/debug/anneal test //:scripts_tests
nix develop --command ./target/debug/anneal test //scripts/outcome-selfhost:unit_tests
nix develop --command ./target/debug/anneal test //:selfhost_graph_contract
```

Outside Nix, pass `--host-toolchains` for local development (capped at the local cache tier and rejected under `--require-enforced`).

## What runs inside Anneal's sealed sandbox

A nonempty root change selects the required checks and suites. Use `anneal verify --full` to run the whole graph even on a clean tree. Test and build commands run in sealed, network-denied sandboxes with `deterministic = True` and explicit input declarations. Anneal can fetch pinned crate inputs separately. There are **no** `[[verify.native]]` host CI wrappers in the root configuration (enforced by `//:selfhost_graph_contract`).

Shared offline runners and checkers live in the dedicated consumer-owned package [`//scripts/outcome-selfhost`](../scripts/outcome-selfhost/BUILD) (`:runner`, `:dist_preflight_lib`, `:hermit_check_lib`, `:graph_contract_lib`) and are routed into root test targets via explicit `deps = {"//scripts/outcome-selfhost:...": "..."}` declarations, following the same consumer-owned routing principle as `//stdlib/compatibility:engine`.

| Target | Rule | Toolchains | Floor (`min_cases`) | What it verifies |
| --- | --- | --- | ---: | --- |
| `//:anneal` (`build`) | `cargo_workspace` | `rust` | — | `cargo build --offline --locked --workspace` across all workspace crates using hash-pinned fixed-output crate fetches from `Cargo.lock`. |
| `//:anneal[check]` | `cargo_workspace` | `rust`, `clippy`, `rustfmt` | — | `cargo check --offline --locked --workspace --all-targets`, `cargo clippy --offline --locked --workspace --all-targets -- -D warnings` (`[clippy]`), and `cargo fmt --all --check` (`[fmt]`). |
| `//:anneal` (`test`) | `cargo_workspace` | `rust`, `git`, `clippy`, `rustfmt` | 350 | Workspace unit test binaries (`--lib`, `--bins`), doc tests (`--doc`), and in-sandbox integration suites (`anneal-loader`: `build_file_resolution`, `incremental_cache`, `workspace`; `anneal-store`: `crash`; `anneal-cli`: `guide`, `init_guided`, `reference`, `settings`). |
| `//:compatibility_tests` | `command_test` | `python` | 65 | Offline checks for the compatibility engines including recorded configuration and SDK probes. Additional cases require Protobuf, a C compiler with binary inspection tools or a PostgreSQL server. |
| `//:workflow_evidence` | `command_test` | `python` | 15 | Offline replay of [developer workflows](outcomes.md), archive digests, Git process counts, shard acceptance, graph policy, cross-platform release comparisons and a compatibility probe for the documented cache settings. |
| `//:history_contract` | `command_test` | `python` | 4 | Offline checks on the [historical compatibility evidence](benchmarks/next-history.md). CI also checks the current CLI against two pinned Git trees. |
| `//:cow_core_check` | `command_test` | `python` | exit | `scripts/sync-cow-core.py` against `third_party/cow-core` and `third_party/cow-core.sha256`. |
| `//:benchmark_evidence` | `command_test` | `python` | exit | Check [archived reports](benchmarks/README.md) against the SHA-256 index and parse every JSON document and JSONL row. |
| `//:agents_gate_check` | `command_test` | `python` | exit | `scripts/check-agents.py --agents 10` on `docs/benchmarks/agents-nvme.jsonl` and `docs/benchmarks/agents-hdd.jsonl`. |
| `//:scripts_tests` | `command_test` | `python` | 77 | Top-level `scripts/test_*.py` via `scripts/self-script-tests.py` against declared scripts, fixtures, and benchmark JSONL evidence (78 on Linux; 77 on macOS Seatbelt). |
| `//:corpus_validation` | `command_test` | `python` | exit | Offline pinned upstream corpus gates across all four tiers: `scripts/corpus/run.py --cohort all --validate-only` (32 reviewed executable integrations across `core` + `wave`, 33 pins, patches, scenarios) and `scripts/corpus/corpus.py validate` (exact regeneration of the 79-repo `survey` tier from `scripts/field-adoption/corpus.json`, 9 `examples` contract pins, cross-tier digest/overlap checks, `profiles.toml` counts, and `docs/benchmarks/next-corpus-inventory.json` freshness). |
| `//:corpus_tests` | `command_test` | `python`, `git` | 49 | Full offline unit suites for `scripts/corpus/test_corpus.py` (executable tiers & Linux scenario specializations) and `scripts/corpus/test_survey.py` (survey tier generation, determinism, allowlist, fake-CLI discovery, unified inventory). |
| `//:dist_tests` | `command_test` | `python` | 9 | Offline distribution packaging, portability parser, atomic install/upgrade, tamper/traversal rejection, composite action `setup.sh`, and workflow security policy tests (`scripts/dist/test_dist.py`). |
| `//:dist_preflight` | `command_test` | `python` | 6 | Offline release/dist & benchmark preflight (`scripts/outcome-selfhost/dist_preflight.py`): POSIX `sh -n` on `install.sh`, `verify-local.sh`, and `setup.sh`; `Cargo.toml` version inference; `skills/anneal/` payload completeness; deterministic double packaging byte-equality; portability rejection of `/nix/store` & Homebrew links; and preflight sanitization contracts across `bench-{assurance,determinism,integrity}/preflight.py`. |
| `//:rule_assurance_tests` | `command_test` | `python`, `git` | 21 | `scripts/rule-assurance/validate.py --validate-only`, `certify.py --validate-only`, and `scripts/rule-assurance/test_*.py` (13 assurance checks, 27 certification checks across 9 pinned upstreams, offline fake-CLI & patch checks). |
| `//:differential_tests` | `command_test` | `python` | 11 | `scripts/differential/runner.py --validate-only` (22 ops, 12 CI-required ops, deterministic PRNG) and `scripts/differential/test_differential.py`. |
| `//:determinism_tests` | `command_test` | `python`, `rust` | 23 | `scripts/determinism/runner.py --validate-only` (23 targets across 8 categories) and `scripts/determinism/test_*.py` (including C probe compilation via pinned `cc` and `python_workspace.py` venv tests). |
| `//:wasm_research_tests` | `command_test` | `node`, `rust` | 39 | `node --test scripts/wasm-research/test_wasm_research.mjs` (TAP output: restricted Wasm validator/runner, adversarial negative controls, and byte-for-byte Wasm-vs-C99 reference comparison compiled with pinned `cc`). |
| `//:hermit_scripts_check` | `command_test` | `python` | 3 | `scripts/outcome-selfhost/hermit_check.py`: `sh -n` syntax check across all 6 `scripts/hermit/*.sh` scripts, SHA-256/40-hex commit validation of `scripts/hermit/pin.env`, and `py_compile` of `scripts/hermit/prepare-source.py`. |
| `//:bench_preflight_tests` | `command_test` | `python`, `git` | 37 | Offline unit tests for `scripts/bench-assurance`, `scripts/bench-determinism`, and `scripts/bench-integrity` (38 total, 1 host-capability-skipped case). |
| `//:bench_harness_tests` | `command_test` | `python`, `node`, `rust`, `git` | 31 | Offline unit tests for `scripts/bench-remote`, `scripts/bench-scheduling`, `scripts/comparison`, and `scripts/soak`. |
| `//:stdlib_contracts_tests` | `command_test` | `python`, `node` | 33 | Offline unit tests for `stdlib/contracts` (`scripts/next-stdlib/test_stdlib.py`: 34 total, 1 live-PostgreSQL case skipped outside `.#services`). |
| `//:contracts_scripts_tests` | `command_test` | `python` | 112 | Offline unit tests across all nine `scripts/contracts-*` suites (`database`, `deploy`, `graphql`, `mobile`, `native`, `openapi`, `protobuf`, `tauri`, `wasm`). |
| `//:field_scripts_tests` | `command_test` | `python`, `git` | 72 | Offline unit tests across all ten `scripts/field-*` suites (`adoption`, `choice`, `coverage`, `distributed`, `generation`, `performance`, `productivity`, `readiness`, `toolchain`, `workflows`). |
| `//:next_scripts_tests` | `command_test` | `python` | 39 | Offline unit tests across `scripts/next-{compatibility,incremental,onboarding,parallel,reliability,verification}`. |
| `//scripts/outcome-selfhost:unit_tests` | `command_test` | `python` | 11 | Offline unit tests for `scripts/outcome-selfhost/` support modules (multi-suite isolation, empty-suite fail-closed, writable staging, Linux/macOS sandbox shims, dist/hermit negative controls, graph contract checks, evidence sanitizer). |
| `//:selfhost_graph_contract` | `command_test` | `python` | 2 | Structural invariants on root `BUILD`, `scripts/outcome-selfhost/BUILD`, `stdlib/compatibility/BUILD`, and `anneal.toml` (zero `[[verify.native]]` wrappers, valid `[[verify.required]]` labels & positive floors, `deterministic = True` on all `command_test`s, no duplicate `srcs`). |

[`anneal.toml`](../anneal.toml) marks all 24 check/test steps above as `[[verify.required]]`, enforcing non-skipped `min_cases` floors totaling **350 Rust cases** plus **627 non-Rust cases** (**977 floored executed cases** across Rust, Python, Node/TAP, and C99 reference harnesses). Update floors deliberately when adding, retiring, or moving suites.

Measured live evidence, cold-vs-warm local cache hits, break-and-repair fault injection, and before/after coverage deltas are recorded in [`docs/benchmarks/outcome-selfhost.md`](benchmarks/outcome-selfhost.md) and [`docs/benchmarks/outcome-selfhost.json`](benchmarks/history.zip).

`anneal audit --strict` is intentionally separate. It reports the wider CI test scope, standalone experiments, and workflow scripts that do not have a managed verification path. Review these findings before enabling strict mode as a repository policy.

## Root source boundaries and routing

The root `//:anneal` target intentionally avoids ingesting build artifacts, caches, and unrelated nested workspaces:

- `target/`, `.git/`, and `.anneal/` are skipped structurally by `cargo_workspace` and `anneal-loader`.
- Nested standalone Anneal workspaces under `examples/` and `scripts/fixtures/corpus/{sources,wave/sources,survey/sources}` are skipped structurally by package discovery because each contains its own `anneal.toml`. Root `command_test` targets that read files inside those nested trees declare them explicitly in `srcs`, so Anneal's CAS hashes their exact contents and invalidates on any edit during `anneal test` and `anneal verify --full`; note that package-level `anneal owners` still maps paths inside nested `anneal.toml` directories to their nested workspace rather than root `//`.
- `exclude = [...]` on `//:anneal` explicitly excludes `scripts/`, `docker/`, `docs/archive/`, `docs/benchmarks/`, `docs/proposals/`, `.ruff_cache/`, `.claude/`, `.github/`, and top-level prose files so edits to scripts or docs do not invalidate Cargo actions.
- `docs/guide/` and `skills/anneal/` remain included in `//:anneal` because `crates/anneal-cli/src/guide.rs` embeds them via `include_str!` and `crates/anneal-cli/tests/guide.rs` validates them.
- `//scripts/outcome-selfhost` is its own package, so editing `scripts/outcome-selfhost/dist_preflight.py` affects only `//scripts/outcome-selfhost:*` and the root targets that explicitly depend on it via `deps` (never `//:anneal`, `//:corpus_validation`, or `//:wasm_research_tests`).

## Documented gaps and limitations that remain in CI

Some Anneal test suites cannot execute inside a sealed Anneal action without weakening the sandbox or making hidden network/host assumptions. They are **explicitly excluded** from `//:anneal`'s whole-workspace `test` action via `exclude_integration_tests` (validated against live Cargo metadata so stale entries fail analysis) or kept outside root `BUILD`, and remain enforced in [`.github/workflows/ci.yml`](../.github/workflows/ci.yml), [`.github/workflows/corpus.yml`](../.github/workflows/corpus.yml), [`.github/workflows/dist.yml`](../.github/workflows/dist.yml), and [`.github/workflows/rule-certification.yml`](../.github/workflows/rule-certification.yml):

1. **Nested-sandbox and localhost-socket Rust integration suites** (`anneal-exec:*`, `anneal-analysis:*`, `anneal-rules:*`, `anneal-loader:load_build`, and execution/socket-oriented `anneal-cli` suites):
   - The CLI suites for Cargo checkpoints, sandbox diagnostics, generated files, inferred packages and scoped selection launch nested builds. They run in the native Cargo jobs.
   - macOS Seatbelt (`sandbox-exec`) cannot nest a sandbox inside an already-sandboxed process, and `(deny network*)` blocks loopback HTTP fixture listeners (`TcpListener::bind("127.0.0.1:0")`).
   - The root `BUILD` uses `no_default_features = True`. The only workspace
     defaults are the `loopback-tests` flags of `anneal-cli` and `anneal-exec`.
     On macOS, disabling them marks eight HTTP loopback unit tests ignored
     with an explicit reason. The native Cargo CI job runs all eight. Linux
     runs them in both jobs. Review this setting if adding production defaults.
   - Linux `bubblewrap` (`bwrap`) cannot nest privileged/network-unshared namespaces inside a sealed action sandbox.
   - All of these run in CI via `cargo test --locked --workspace` on the macOS host and inside the privileged Linux sandbox container (`scripts/test-linux-sandbox-docker.sh`).
2. **Network-gated Rust tests and live upstream corpus/certification replays**:
   - `ANNEAL_NETWORK_TESTS=1` Rust tests (`pinned_search`, fetch mode, `native_libs`), `scripts/corpus/corpus.py run --profile ci|scheduled`, `scripts/corpus/run.py --cohort wave`, `scripts/rule-assurance/validate.py --suite upstream --include-network`, and `scripts/rule-assurance/certify.py` require network downloads and/or live nested `anneal` execution and remain in CI / scheduled workflows.
3. **Live-binary loader, host release packaging, and external toolchain harnesses**:
   - `scripts/next-stdlib/test_loader.py` (invokes a built `ANNEAL_BIN`), `scripts/contracts/kotlin.py` (requires `kotlinc`/`kotlin`/JNA), non-Nix native-SDK release builds in `.github/workflows/dist.yml`, `examples/service-databases` (`.#services`), and the manual Linux Chromium smoke test (`scripts/check-browser.py`, `.#browser`) remain in CI.
4. **Live benchmark, APFS sharing, worktree stress, and Docker harnesses**:
   - `scripts/bench-ci.py`, `scripts/bench-macros.py --require-sharing`, `scripts/stress-worktrees.py`, `scripts/bench-remote/bench_remote.py --profile smoke`, `scripts/soak/soak.py`, `scripts/differential/runner.py --mode ci`, `scripts/determinism/runner.py`, and `scripts/test-linux-sandbox-docker.sh` exercise host filesystems, nested Anneal binaries, or Docker directly in CI.
5. **macOS Seatbelt `/bin/ps` smoke test (`test_bench_edit_agents.DescendantRssTests.test_process_rows_live_smoke`)**:
   - On macOS, Seatbelt forbids executing setuid `/bin/ps` and non-setuid `ps` lacks the entitlement to query process RSS. `scripts/self-script-tests.py` explicitly excludes this single test on Darwin (failing loudly if the test name ever drifts) while running all 78 tests on Linux (`/proc`) and keeping the unfiltered `unittest discover` run in CI's `lint` job.
6. **Sealed-sandbox runtime adapters & static coverage scanner bounds**:
   - `scripts/outcome-selfhost/run_unittest_suites.py` isolates multi-suite runs in child processes with `--stage-workdir` (disjoint sibling `HOME` outside `REPO_ROOT`, non-colliding `USER=sandboxuser`, writable copies of 0444 CAS inputs), provides minimal pure-Python `awk`/`cmp`/`mv` shims + `posix-runtime` `sha256sum` for `//:dist_tests` (avoiding Seatbelt-blocked `/usr/bin/shasum` on macOS and absent `/usr/bin` in Linux bubblewrap), and provides a `git apply` shim for `patch -p1 -i` in `//:rule_assurance_tests`.
   - `anneal coverage` enforces safety bounds (`max_depth=6`, `max_dirs=512`, `max_files=4096`), skips directories named `dist` (so `scripts/dist/` is tested by `//:dist_tests` and `//:dist_preflight` even though the directory scanner skips `dist/`), and counts `.rs` paths for `cargo_workspace` (leaving 4 `include_str!`-embedded helper scripts in `crates/` statically reported as uncovered despite Rust test coverage).

CI runs both the full host/container test suites **and** `anneal verify --full` on macOS (Seatbelt) and Linux (bubblewrap), so neither the self-hosting graph nor the full nested-sandbox/network test matrix can regress silently.
