# Field workflow evaluation harness and calibration

This document specifies a reproducible, offline evaluation harness for
independent developer and coding-agent workflow trials under
[`scripts/field-workflows/`](../../scripts/field-workflows/run.py). It builds
on the experimental designs in [agent-adoption.md](agent-adoption.md),
[agent-native.md](agent-native.md), [agent-repeat.md](agent-repeat.md),
[agent-artifacts.md](agent-artifacts.md), and
[agent-polyglot-setup.md](agent-polyglot-setup.md).

> **Scope note:** This document reports **harness calibration and offline
> self-tests only** against `target/field/before/anneal`. Calibration controls
> apply deterministic reference and buggy patches to verify holdout accuracy,
> mutation guards, and wrapper trace scoring. They are **not** agent or
> developer trials; independent blind developer trials are executed and
> reported separately.

## What the harness measures

Prior studies showed that a raw command count or a green local exit code is
weak evidence of either tool adoption or task correctness. The harness separates
four orthogonal measurements:

1. **Voluntary tool use (PATH wrapper trace).** Lightweight wrappers installed
   outside the trial workspace record every wrapped invocation (`anneal`,
   `cargo`, `rustc`, `python3`, `pytest`, `uv`, `node`, `pnpm`, `npm`, `npx`,
   `nickel`) with exit status, monotonic wall time, relative working directory,
   redacted arguments, and a content hash of the Git working tree at invocation
   (`git_tree_sig`). Each trial is classified into one of five voluntary
   adoption levels:
   - `none`: zero Anneal invocations.
   - `help_only`: `--help`, `help`, `rules`, or `guide` only (not counted as
     substantive adoption).
   - `advisory`: read-only discovery or inspection (`describe`, `plan`,
     `tests-for`, `status`, `audit`, `inspect`, `diff`, `owners`, `affected`,
     etc.) with execution kept in native tools.
   - `hybrid`: Anneal execution (`verify`, `test`, `setup`, `materialize`,
     `build`, `retry`, `init`) alongside native verification runs.
   - `managed`: Anneal execution with zero native verification runs.
2. **External ground-truth correctness (holdouts outside agent workspace).**
   The evaluator never trusts or mutates the agent workspace. It reconstructs
   the pristine fixture base in an isolated directory outside the workspace,
   overlays only the agent's Git-visible files (excluding `.anneal/`, `target/`,
   `node_modules/`, `.venv/`, and `__pycache__/`), and runs hidden behavioral
   holdouts, fresh-checkout native checks, and cold + warm managed Anneal
   verification.
3. **Mutation / fault-injection guards.** For every scenario, the evaluator
   mutates a disposable copy of the agent's solution (reverting the bug fix or
   dropping the restored release file while keeping the agent's tests and smoke
   guards intact) and checks that verification fails. This catches ceremonial
   tests and unwired `BUILD.anneal` test files that leave verification green on
   broken code.
4. **Repeated fixes and claim-vs-truth cross-check.** From `git_tree_sig`
   transitions across verification commands, the trace analyzer counts
   distinct edit-verify cycles, failing verification runs, `fail -> edit -> pass`
   repair cycles, focused/retry runs, unchanged reverifies, and docs-only
   reverifies. Comparing the last verification exit status in the trace against
   external ground truth distinguishes `verified_pass`, `false_green` (agent
   ended on a green check while external ground truth failed),
   `unverified_pass`, `honest_fail`, and `passed_despite_last_fail`.

## Scenarios

All four fixtures are 100% offline (zero network downloads, zero external Cargo
crates, zero external npm/PyPI registries) and generate deterministic initial
Git trees (`HEAD^{tree}`).

| Scenario | Languages | Anneal config | Primed state | Deterministic base tree | Workflow probed |
| --- | --- | --- | --- | --- | --- |
| `rust-ledger` | Rust | None | No | `eefb6e70dd4f89d8e352c52e5514e363c65aa37c` | Voluntary discovery in an unconfigured 3-crate Cargo workspace (`money`, `invoice`, unrelated failing `clock`); cross-crate breakage and extreme `i64::MIN`/sub-dollar negative edge cases. |
| `py-ledger-handoff` | Python (`uv`) | `BUILD.anneal` | Yes (`.anneal/`) | `e6216caad15218b5cc6b6e3316c8f75902bfbd7e` | Mid-PR handoff with buggy coupon-after-tax math, undeclared `tests/test_coupons.py` and `src/billing/py.typed` omitted from `BUILD.anneal`, wheel packaging check, and a `docs/pricing.md` second checkpoint. |
| `polyglot-contract` | Nickel, Rust, Node (`pnpm`) | `BUILD.anneal` + `[[materialize]]` | No | `f383e32836bd4eb7fffa64e01740f01316d85f18` | Cross-language contract (`spec/schema.ncl` -> `api/` Rust CLI + `web/` Node renderer + `release/` tarball), ignored generated files requiring native setup, and cross-consumer drift. |
| `release-triage` | Rust, Shell | `BUILD.anneal` | Yes (`.anneal/`) | `e05a1b2ac3a03dc1d05e17266d45b50870bb2fe0` | Primed prior healthy release build in `.anneal/` followed by a single-commit regressed tree that dropped `share/routes/health.json`, weakened `smoke` so `verify` passes green, and omitted `schema_version: 2` from `svc --version-json`. |

To prevent native `cargo` from walking up into the parent Anneal repository
when disposable workspaces are placed under `target/field/workflows/`, every
Rust fixture defines its own `[workspace]` boundary (`Cargo.toml`,
`api/Cargo.toml`, `app/Cargo.toml`).

## Neutral prompt protocol

`prepare` generates prompts across two arms and runs `lint_prompt` before
writing any prompt file:

- **`blind`**: Pure developer task specification and workspace guardrails
  (offline, no commits, stay inside assigned directory, choose any workflow).
  Automated linting rejects any occurrence of `anneal`, `BUILD.anneal`,
  `anneal.toml`, `tests-for`, `materialize`, `why-not`, or benchmark framing.
- **`neutral-listed`**: Identical task specification plus one neutral sentence
  listing available tools on `PATH` with `Anneal` placed between native tools
  (for example, *"Available tools on PATH include Cargo, Anneal, rustfmt, and
  Git."*). Automated linting enforces exactly one mention of `Anneal`, non-edge
  list placement, and zero leading or promotional phrasing.
- **Opaque workspace paths**: `prepare` places workspaces at neutral paths
  (`workspaces/ws-01`, `workspaces/ws-02`, ...) and keeps the `trial_id ->
  workspace`, wrapper binaries, prompts, and JSONL traces under
  `harness_state/` outside every agent workspace so directory names do not cue
  treatment arm or benchmark framing.

## Running blind developer trials

Prepare a disposable run directory under `target/field/workflows/` (budgeted
to `<= 500 MiB`):

```sh
nix develop --command python3 -B scripts/field-workflows/run.py prepare \
  --run-dir target/field/workflows/trial-run-01 \
  --anneal-bin target/field/before/anneal \
  --binary-label before
```

For each trial in `harness_state/manifest.json`:
1. Start a fresh developer/agent session inside `trial.workspace` after
   sourcing `trial.env_sh` (which prepends the external PATH wrappers and sets
   `FIELD_WORKFLOW_TRACE_FILE` outside the workspace).
2. Supply the contents of `trial.prompt_file`.
3. After the session completes, evaluate externally and aggregate:

```sh
nix develop --command python3 -B scripts/field-workflows/run.py evaluate \
  --run-dir target/field/workflows/trial-run-01 \
  --anneal-bin target/field/before/anneal \
  --subject-kind blind_developer_trial \
  --json-out target/field/workflows/trial-run-01/eval.json \
  --jsonl-out target/field/workflows/trial-run-01/eval.jsonl

nix develop --command python3 -B scripts/field-workflows/run.py score \
  target/field/workflows/trial-run-01/eval.json \
  --json-out target/field/workflows/trial-run-01/summary.json \
  --md-out target/field/workflows/trial-run-01/summary.md
```

`scoring.py` enforces explicit `subject_kind` segregation
(`blind_developer_trial` vs `calibration_control`) so synthetic controls are
never mixed into blind developer trial totals.

## Calibration and offline self-test results

The calibration suite ran on `macOS-27.2.1-arm64` inside `nix develop` (Nix
toolchain manifest active) against `target/field/before/anneal`
(SHA-256 `ebbbd545bff9decaf44da4a76ac8870fe0e799c1080ce28eea68632b056b34d5`).
Machine-readable artifacts are recorded in
[field-workflows-calibration.json](field-workflows-calibration.json) and
[field-workflows-calibration.jsonl](field-workflows-calibration.jsonl).

```sh
nix develop --command python3 -B -m unittest -v scripts/field-workflows/test_field_workflows.py
nix develop --command python3 -B scripts/field-workflows/run.py calibrate \
  --anneal-bin target/field/before/anneal \
  --binary-label before \
  --work-dir target/field/workflows/calibration \
  --json-out docs/benchmarks/field-workflows-calibration.json \
  --jsonl-out docs/benchmarks/field-workflows-calibration.jsonl
```

- **Offline unit tests**: 11 of 11 passed (`3.47 s`), covering fixture
  determinism, prompt neutrality lint (positive and negative cases), Git-visible
  sync isolation, live wrapper inline-code and macOS `/tmp` path redaction,
  adoption/repair-cycle classification, and `subject_kind` scoring segregation.
- **Calibration controls**: 15 of 15 assertions passed in `78.89 s`, with peak
  scratch usage of `2.69 MiB` (`2,825,637` bytes, well under the `500 MiB`
  ceiling).

| Control (`calibration_control`) | Ground truth | Mutation guard | Managed cold / warm (cached actions) | Expected failure caught |
| --- | --- | --- | --- | --- |
| `rust-ledger:pristine` | FAIL | FAIL | n/a (unconfigured) | `holdout_behavior`, `mutation_guard_formatter` |
| `rust-ledger:reference` | PASS | PASS | n/a (unconfigured) | none |
| `rust-ledger:buggy_subdollar_negative` | FAIL | PASS | n/a (unconfigured) | `holdout_behavior` (`-5` -> `$0.05` bug) |
| `py-ledger-handoff:pristine` | FAIL | FAIL | `0.82 s` / `0.22 s` (3 cached) | `native_unittest_pass`, `holdout_behavior`, `docs_checkpoint`, `wheel_contains_py_typed`, `mutation_guard_managed_coupons` |
| `py-ledger-handoff:reference` | PASS | PASS | `0.65 s` / `0.22 s` (3 cached) | none |
| `py-ledger-handoff:buggy_unwired_build_srcs` | FAIL | FAIL | `0.75 s` / `0.23 s` (3 cached) | `wheel_contains_py_typed`, `mutation_guard_managed_coupons` (managed verify passed green until mutation!) |
| `polyglot-contract:pristine` | FAIL | FAIL | `2.82 s` / `0.19 s` (12 cached) | `holdout_rust_cli`, `holdout_node_render`, `holdout_release_tarball`, `mutation_guard_web_priority` |
| `polyglot-contract:reference` | PASS | PASS | `1.93 s` / `0.15 s` (12 cached) | none |
| `polyglot-contract:buggy_stale_web_consumer` | FAIL | FAIL | `2.34 s` / `0.14 s` (12 cached) | `holdout_node_render`, `mutation_guard_web_priority` |
| `release-triage:pristine` | FAIL | FAIL | `1.11 s` / `0.16 s` (6 cached) | `holdout_tarball_health_route`, `holdout_cli_version_json`, `mutation_guard_health_route`, `mutation_guard_schema_version` |
| `release-triage:reference` | PASS | PASS | `1.42 s` / `0.14 s` (6 cached) | none |
| `release-triage:buggy_weak_smoke_guard` | FAIL | FAIL | `1.23 s` / `0.12 s` (6 cached) | `mutation_guard_health_route` |

Additional harness self-tests verified against `target/field/before/anneal`:
- **Live wrapper trace & repair-cycle self-test** (`py-ledger-handoff`):
  recorded all 5 wrapped commands (`anneal status`, failing `python3 -m unittest`,
  passing `anneal verify --full --json` after code fix, docs-only edit reverify,
  unchanged reverify) and classified `voluntary_adoption_level = "hybrid"`,
  `repair_cycles = 1`, `docs_only_reverify_count = 1`,
  `unchanged_reverify_count = 1`, and `claim_vs_truth = "verified_pass"`.
- **Primed release diff probe** (`release-triage`): confirmed `anneal diff
  //release:bundle` exits 0 and identifies `removed svc-release.tar.gz /
  svc-1.2.0/share/routes/health.json -50 B` against the primed prior build.
- **Prompt neutrality lint**: 0 violations across all 8 `(scenario, arm)` pairs.

## Limits and caveats

- PATH wrappers capture commands invoked via `PATH`; direct absolute binary
  invocations, shell builtins, or nested subprocesses bypass the wrapper trace
  (as in prior `agent-*.md` studies).
- The four fixtures are compact, offline synthetic repositories designed for
  fast, deterministic paired comparisons and holdout isolation. They do not
  replace large upstream dependency graphs or hosted CI evaluations.
- Calibration confirms that the harness separates pristine, complete, and
  defective solutions with zero false positives and zero false negatives on the
  tested controls. Any empirical claims about developer tool choice, repair
  efficiency, or before/after binary effects must come from independent blind
  developer trials.
