# Anneal Self-Hosting Expansion — Evidence & Coverage Report

Measured live with prebuilt `target/outcomes/before/anneal` inside `nix develop` using an isolated scratch store under `target/outcomes/selfhost`.

## Summary

| Metric | Before | After | Delta |
| --- | ---: | ---: | ---: |
| Graph targets | 7 | 29 | +22 |
| Graph packages | 2 | 3 | +1 |
| `command_test` targets | 5 | 22 | +17 |
| `[[verify.required]]` rules | 7 | 24 | +17 |
| Non-Rust `min_cases` floor (non-skipped) | 129 | 627 | +498 |
| Non-Rust executed non-skipped cases (live) | 129 | 627 (640 total, 13 skipped) | +498 |
| Static source coverage (`anneal coverage`, all scanned) | 332/511 (65.0%) | 511/574 (89.0%) | +179 sources (179 -> 63 uncovered) |
| Static source coverage (same 511-file baseline cohort) | 332/511 (65.0%) | 488/511 (95.5%) | +156 sources (179 -> 23 uncovered) |
| `[[verify.native]]` host CI wrappers | 0 | 0 | 0 |
| Scratch disk peak (`target/outcomes/selfhost`) | — | 14.6 MiB | <= 400 MiB budget |

## Live Sealed Execution Results (Cold -> Warm Local Cache Hit)

| Target | Group | Cold (s) | Warm (s) | Warm Cache | Cases (total / failed / skipped) |
| --- | --- | ---: | ---: | --- | --- |
| `//:compatibility_tests` | existing | 5.24 | 0.12 | `local` | 59 / 0 / 11 |
| `//:history_contract` | existing | 0.22 | 0.11 | `local` | 4 / 0 / 0 |
| `//:cow_core_check` | existing | 0.23 | 0.12 | `local` | exit-status |
| `//:agents_gate_check` | existing | 0.30 | 0.10 | `local` | exit-status |
| `//:scripts_tests` | existing | 1.87 | 0.09 | `local` | 77 / 0 / 0 |
| `//:corpus_validation` | new | 0.47 | 0.23 | `local` | exit-status |
| `//:corpus_tests` | new | 6.86 | 0.11 | `local` | 49 / 0 / 0 |
| `//:dist_tests` | new | 8.27 | 0.15 | `local` | 9 / 0 / 0 |
| `//:dist_preflight` | new | 0.49 | 0.22 | `local` | 6 / 0 / 0 |
| `//:rule_assurance_tests` | new | 6.25 | 0.19 | `local` | 21 / 0 / 0 |
| `//:differential_tests` | new | 0.41 | 0.14 | `local` | 11 / 0 / 0 |
| `//:determinism_tests` | new | 4.01 | 0.29 | `local` | 23 / 0 / 0 |
| `//:wasm_research_tests` | new | 2.29 | 0.25 | `local` | 39 / 0 / 0 |
| `//:hermit_scripts_check` | new | 0.85 | 0.32 | `local` | 3 / 0 / 0 |
| `//:bench_preflight_tests` | new | 4.89 | 0.17 | `local` | 38 / 0 / 1 |
| `//:bench_harness_tests` | new | 14.07 | 0.12 | `local` | 31 / 0 / 0 |
| `//:stdlib_contracts_tests` | new | 1.41 | 0.10 | `local` | 34 / 0 / 1 |
| `//:contracts_scripts_tests` | new | 2.30 | 0.15 | `local` | 112 / 0 / 0 |
| `//:field_scripts_tests` | new | 6.08 | 0.13 | `local` | 72 / 0 / 0 |
| `//:next_scripts_tests` | new | 1.17 | 0.09 | `local` | 39 / 0 / 0 |
| `//scripts/outcome-selfhost:unit_tests` | new | 1.07 | 0.09 | `local` | 11 / 0 / 0 |
| `//:selfhost_graph_contract` | new | 0.18 | 0.08 | `local` | 2 / 0 / 0 |

## Break-and-Repair Fault Injection

| Probe | Target | Mutated File | Break Exit | Expected Diagnostic Matched | Repair Cache |
| --- | --- | --- | ---: | --- | --- |
| `dist_preflight_version_regression` | `//:dist_preflight` | `scripts/outcome-selfhost/dist_preflight.py` | 1 | `999.999.999-injected-break` | `local` |
| `selfhost_forbids_native_ci_wrapper` | `//:selfhost_graph_contract` | `anneal.toml` | 1 | `[[verify.native]]` | `local` |
| `corpus_survey_pin_tamper` | `//:corpus_validation` | `scripts/fixtures/corpus/survey/sources/BUILD.anneal` | 1 | `stale survey fixtures` | `local` |

## Routing & Consumer-Owned Package Isolation

- `anneal impact scripts/outcome-selfhost/dist_preflight.py` affects `19` targets: `//:bench_harness_tests`, `//:bench_preflight_tests`, `//:contracts_scripts_tests`, `//:corpus_tests`, `//:determinism_tests`, `//:differential_tests`, `//:dist_preflight`, `//:dist_tests`, `//:field_scripts_tests`, `//:hermit_scripts_check`, `//:next_scripts_tests`, `//:rule_assurance_tests`, `//:selfhost_graph_contract`, `//:stdlib_contracts_tests`, `//scripts/outcome-selfhost:dist_preflight_lib`, `//scripts/outcome-selfhost:graph_contract_lib`, `//scripts/outcome-selfhost:hermit_check_lib`, `//scripts/outcome-selfhost:runner`, `//scripts/outcome-selfhost:unit_tests` (does **not** affect `//:anneal`, `//:corpus_validation`, or `//:wasm_research_tests`).
- `anneal audit` hygiene reports `1` definite unused intermediates and `28/29` reachable targets.

## Remaining Uncovered Sources & Disclosed Limitations

After expansion, `anneal coverage` reports **63** uncovered scanned sources (down from 179). Every remaining gap is intentional and documented:

- **concurrent_out_of_scope_outcome_and_compat_work** (40): `scripts/outcome-adoption/inventory.py`, `scripts/outcome-adoption/parsers.py`, `scripts/outcome-adoption/run.py`, `scripts/outcome-adoption/test_outcome_adoption.py`, `scripts/outcome-disk/run.py`, `scripts/outcome-fidelity/run.py`, `scripts/outcome-fidelity/test_run.py`, `scripts/outcome-latency/run.py`, `scripts/outcome-latency/test_run.py`, `scripts/outcome-mutations/__init__.py`, `scripts/outcome-mutations/classifier.py`, `scripts/outcome-mutations/cli.py`, `scripts/outcome-mutations/corpus.py`, `scripts/outcome-mutations/mutators.py`, `scripts/outcome-mutations/oracles.py`, `scripts/outcome-mutations/overlays.py`, `scripts/outcome-mutations/test_outcome_mutations.py`, `scripts/outcome-productivity/common.py`, `scripts/outcome-productivity/fixture/inject/stage3/metrics.rs`, `scripts/outcome-productivity/fixture/inject/stage3/metrics.test.ts`, `scripts/outcome-productivity/fixture/native/tools/check.sh`, `scripts/outcome-productivity/fixture/native/tools/gen.sh`, `scripts/outcome-productivity/fixture/native/tools/release.sh`, `scripts/outcome-productivity/fixture/native/tools/smoke.sh`, `scripts/outcome-productivity/grader.py`, `scripts/outcome-productivity/op.py`, `scripts/outcome-productivity/reference.py`, `scripts/outcome-productivity/stagectl.py`, `scripts/outcome-productivity/test_outcome_productivity.py`, `scripts/outcome-productivity/toolwrap.py`, `scripts/outcome-scale/run.py`, `scripts/outcome-scale/test_outcome_scale.py`, `scripts/outcomes/acceptance.py`, `scripts/outcomes/materialize.py`, `scripts/outcomes/measure.py`, `scripts/outcomes/paired.py`, `scripts/outcomes/test_acceptance.py`, `scripts/outcomes/test_evidence.py`, `scripts/outcomes/test_measure.py`, `stdlib/compatibility/surfaces.py`
- **docker_and_chromium_host_harnesses** (2): `scripts/check-browser.py`, `scripts/test-linux-sandbox-docker.sh`
- **embedded_via_include_str_in_rust** (4): `crates/anneal-cli/src/sense/node.cjs`, `crates/anneal-cli/src/sense/python.py`, `crates/anneal-rules/src/service/supervisor.py`, `crates/anneal-rules/src/source_tree/driver.py`
- **host_only_live_benchmark_and_apfs_harnesses** (9): `scripts/bench-adoption/run.py`, `scripts/bench-ci.py`, `scripts/bench-discovery.py`, `scripts/bench-incremental-analysis.py`, `scripts/bench-linux.py`, `scripts/bench-macros.py`, `scripts/bench-polyglot-agents.py`, `scripts/bench-test-seed.py`, `scripts/bench-test-staging.py`
- **live_binary_or_external_toolchain_ci_scripts** (2): `scripts/contracts/kotlin.py`, `scripts/next-stdlib/test_loader.py`
- **nested_cargo_and_pnpm_test_fixtures** (4): `crates/anneal-analysis/tests/fixtures/cargo-external/build.rs`, `crates/anneal-analysis/tests/fixtures/cargo-external/src/lib.rs`, `crates/anneal-analysis/tests/fixtures/cargo-external/src/main.rs`, `crates/anneal-analysis/tests/fixtures/pnpm-external/build.mjs`
- **separate_phase0_spikes_workspace** (2): `spikes/materializer-spike/src/main.rs`, `spikes/starlark-spike/src/main.rs`

### Engine & Scope Disclosures

- **Root Rust `//:anneal` not rebuilt during this measurement**: Per disk/time budget constraints, live runs exercised all 22 non-Rust targets directly (`anneal test //:<target>`), reusing the prebuilt `target/outcomes/before/anneal` binary.
- **Scanner truncation & `dist/` omission in `anneal coverage`**: `anneal coverage` enforces safety bounds (`max_depth=6`, `max_dirs=512`, `max_files=4096`) and skips directories named `dist` (so `scripts/dist/*.py` and `scripts/dist/*.sh` are exercised by `//:dist_tests` and `//:dist_preflight` even though `anneal coverage`'s directory walker omits `dist/`).
- **Static coverage on embedded helper scripts**: `crates/anneal-cli/src/sense/{node.cjs,python.py}` and `crates/anneal-rules/src/{service/supervisor.py,source_tree/driver.py}` are embedded into Rust via `include_str!` and tested by Rust tests, but `cargo_workspace` static coverage counts `.rs` paths.
- **Nested workspace boundaries**: `scripts/fixtures/corpus/{sources,wave/sources,survey/sources}` and `examples/*` contain their own `anneal.toml`. Root targets hash-track their files via CAS inputs (so `anneal test` and `anneal verify --full` invalidate on every edit), while package-level `anneal owners` maps paths inside nested `anneal.toml` directories to those nested workspaces.
- **Platform & sandbox boundaries kept in CI**: Nested-sandbox Rust integration tests, localhost-socket tests, network-gated `ANNEAL_NETWORK_TESTS=1` and live corpus downloads (`corpus.py run --profile ci|scheduled`), live Docker Linux sandbox tests, live PostgreSQL/Redis/Chromium tests, live Kotlin/JVM host tests (`scripts/contracts/kotlin.py`), live binary `scripts/next-stdlib/test_loader.py`, and macOS Seatbelt-blocked `/bin/ps` RSS smoke test remain in CI.
- **Sealed-sandbox shims**: `//:dist_tests` uses pure-Python `awk`/`cmp`/`mv` shims + `posix-runtime`'s `sha256sum` to avoid Seatbelt-blocked `/usr/bin/shasum` on macOS and absent `/usr/bin` in Linux bubblewrap; `//:rule_assurance_tests` uses a `git apply` shim for `patch -p1 -i` when GNU/BSD `patch` is not in the sandbox.
