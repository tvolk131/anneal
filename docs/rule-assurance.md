# Rule Reproducibility Assurance

The [nine-upstream baseline](benchmarks/certification.md) caught macOS archive conflicts in Aho-Corasick and serde_json. The [Cargo follow-up](benchmarks/cargo-path-replay.md) describes the fix and the matching no-debug results under both policies. The default debug builds remain checkout-scoped. The [Remark replay](benchmarks/pnpm-seed-replay.md) covers the pnpm store fix.

Stock Anneal rules (`tar_pkg`, `oci_image`, `cargo_workspace`, `python_workspace`, …) and third-party `.bzl` / `genrule` rules are validated through the **exact same public framework**:

1. **One public CLI check** for every target, regardless of rule origin:
   ```sh
   anneal reproducibility check //:target --replicates 2 --json
   ```
2. **One versioned manifest format** (`manifest_version = 1`, TOML) declaring expected outcomes for stock rules, third-party `.bzl` rules, negative controls, and optional digest-pinned upstream integrations.
3. **One reusable validation harness** ([`scripts/rule-assurance/validate.py`](../scripts/rule-assurance/validate.py)) that executes `anneal reproducibility check` identically on every entry and emits both human-readable tables and machine-readable JSON summaries (`report_version = 1`).

There is no privileged internal validator for first-party rules and no separate second-class path for third-party rules. A team writing custom `.bzl` macros gets the same assurance contract Anneal uses on its own packaging rules.

---

## Return codes

Both `anneal reproducibility check` and `scripts/rule-assurance/validate.py` share the same three-state exit contract:

| Exit code | `anneal reproducibility check` | `scripts/rule-assurance/validate.py` | CI action |
|---|---|---|---|
| `0` | **Match** — all replicates produced identical output digests | **Pass** — every executed check matched its expected outcome (`match` or expected `divergent`) | Green |
| `1` | **Divergent** — replicates produced different output bytes | **Fail** — unexpected divergence on a deterministic target, or an expected-flawed negative control went undetected | Fail build (reproducibility regression) |
| `2` | **Infrastructure error** — build failure, invalid arguments, missing sandbox/toolchain, or unsupported policy | **Infrastructure error** — manifest/config error, missing binary, CLI exit `2`, timeout, or malformed `--json` output | Fail/alert infra |

> [!NOTE]
> Remember that passing two replicates is strong empirical evidence against accidental nondeterminism, not a mathematical proof (see [`deterministic-execution.md`](deterministic-execution.md)). Always keep at least one deliberately flawed negative control (`expected = "divergent"`) in your manifest so you verify the assurance check itself stays sharp.

---

## 2-minute offline onboarding walkthrough

[`examples/rule-assurance/`](../examples/rule-assurance/README.md) is a self-contained, offline Anneal workspace modeling a release bundle pipeline. It pairs **stock packaging rules** (`tar_pkg`, `oci_image`) with **third-party `.bzl` custom generators** ([`rules/release_manifest.bzl`](../examples/rule-assurance/rules/release_manifest.bzl)).

Enter the dev shell (`nix develop`) and `cd examples/rule-assurance`:

### 1. Validate stock packaging rules

```sh
anneal reproducibility check //:stock_tar --replicates 2 --json
anneal reproducibility check //:stock_oci --replicates 2 --json
```

Both exit `0` (`match`). Anneal's `tar_pkg` and daemonless `oci_image` normalize entry order, permissions, ownership, and timestamps unconditionally ([`normalization.md`](normalization.md)).

### 2. Validate a deterministic third-party `.bzl` generator and composition

```sh
anneal reproducibility check //:custom_manifest --replicates 2 --json
anneal reproducibility check //:custom_release_tar --replicates 2 --json
anneal reproducibility check //:custom_release_oci --replicates 2 --json
```

`//:custom_manifest` is defined by `release_manifest(...)` in [`rules/release_manifest.bzl`](../examples/rule-assurance/rules/release_manifest.bzl) wrapping [`tools/gen_manifest.py`](../examples/rule-assurance/tools/gen_manifest.py). `//:custom_release_tar` and `//:custom_release_oci` compose that custom generator with stock `tar_pkg` and `oci_image`. All three exit `0`.

### 3. Catch a deliberately flawed third-party `.bzl` rule

```sh
anneal reproducibility check //:flawed_manifest --replicates 2 --json
anneal reproducibility check //:flawed_release_tar --replicates 2 --json
```

Both exit `1` (`divergent`). Even though `//:flawed_manifest` falsely claims `deterministic = True` and `//:flawed_release_tar` uses stock `tar_pkg`, nondeterminism from [`tools/gen_manifest_flawed.py`](../examples/rule-assurance/tools/gen_manifest_flawed.py) propagates into the archive and is caught immediately by the same check.

### 4. Inspect and apply the fix

[`fixes/gen_manifest_flawed.patch`](../examples/rule-assurance/fixes/gen_manifest_flawed.patch) shows the minimal unified diff that turns `tools/gen_manifest_flawed.py` into a deterministic generator (identical to `tools/gen_manifest.py`):

```sh
cat fixes/gen_manifest_flawed.patch
```

The four fixes it applies:

| Nondeterminism bug in `gen_manifest_flawed.py` | Fix in `gen_manifest_flawed.patch` |
|---|---|
| Live wall clock (`datetime.now()`, `time.time_ns()`) | Read `SOURCE_DATE_EPOCH` with fixed fallback epoch `946684800` (`2000-01-01T00:00:00Z`) |
| Random build ID (`uuid.uuid4()`) | Derive content-addressed `build_id` from SHA-256 of sorted `(path, sha256, size)` pairs |
| Ambient host/sandbox leaks (`os.getcwd()`, `os.getpid()`) | Remove workspace path and PID metadata from generated outputs |
| Unsorted `os.listdir()` traversal and `sort_keys=False` JSON | Iterate explicitly `sorted(...)` POSIX relative paths and serialize with `sort_keys=True` |

### 5. Distinguish rule fixes from `--execution-policy normalized`

[`tools/gen_manifest_cooperative.py`](../examples/rule-assurance/tools/gen_manifest_cooperative.py) (`//:cooperative_manifest`) models an upstream or third-party tool that honors `SOURCE_DATE_EPOCH` when present, but falls back to the live clock when unset:

```sh
# Under standard policy, SOURCE_DATE_EPOCH is unset -> exits 1 (divergent)
anneal --execution-policy standard reproducibility check //:cooperative_manifest --replicates 2 --json

# Under normalized policy, Anneal supplies SOURCE_DATE_EPOCH=946684800 -> exits 0 (match)
anneal --execution-policy normalized reproducibility check //:cooperative_manifest --replicates 2 --json
```

Compare that with `//:flawed_manifest`, which **still exits `1` under `--execution-policy normalized`** because normalization deliberately does not virtualize `uuid.uuid4()`, `os.getcwd()`, `os.getpid()`, or unsorted `os.listdir()` ([`normalization.md`](normalization.md#what-normalization-deliberately-does-not-do)).

### 6. Run the full workspace manifest via the harness

```sh
# From examples/rule-assurance/:
python3 ../../scripts/rule-assurance/validate.py --manifest assurance.toml

# Or with normalized policy (notice cooperative_manifest flips expected=match):
python3 ../../scripts/rule-assurance/validate.py --manifest assurance.toml --policy normalized
```

---

## Running the repository assurance suite

From the repository root inside `nix develop`:

```sh
# Validate manifest schema, BUILD targets, and upstream pins offline (no builds)
python3 scripts/rule-assurance/validate.py --validate-only

# List all checks across offline and pinned upstream suites
python3 scripts/rule-assurance/validate.py --list

# Print the exact public CLI commands without executing them
python3 scripts/rule-assurance/validate.py --print-commands

# Run the offline suite (8 checks: stock, third_party, mixed, negative controls)
python3 scripts/rule-assurance/validate.py

# Run only stock rules or only third-party rules (same public CLI command)
python3 scripts/rule-assurance/validate.py --origin stock
python3 scripts/rule-assurance/validate.py --origin third_party

# Emit JSON summary to stdout or write a CI artifact file
python3 scripts/rule-assurance/validate.py --json
python3 scripts/rule-assurance/validate.py --json-out target/rule-assurance-summary.json

# Run with normalized policy
python3 scripts/rule-assurance/validate.py --policy normalized

# Include the digest-pinned upstream lz4/lz4 integration (optional network on first fetch)
python3 scripts/rule-assurance/validate.py --include-network
python3 scripts/rule-assurance/validate.py --suite upstream --include-network
```

### Selecting the `anneal` binary

`validate.py` resolves the `anneal` executable in strict order:

1. `--anneal /path/to/anneal`
2. `ANNEAL_BIN` environment variable
3. `anneal` on `PATH`

Forward optional global Anneal flags for CI or isolated stores:

```sh
python3 scripts/rule-assurance/validate.py \
  --anneal ./target/release/anneal \
  --require-enforced \
  --replicates 2 \
  --json-out target/rule-assurance.json
```

---

## Real upstream digest-pinned integration (`lz4/lz4` v1.10.0)

[`examples/rule-assurance/upstream-lz4/`](../examples/rule-assurance/upstream-lz4/README.md) validates a real upstream C build and packaging pipeline through the exact same manifest and harness, reusing the pinned `lz4/lz4 v1.10.0` `github_repository` commit SHA and archive SHA-256 from [`scripts/fixtures/corpus/sources/BUILD.anneal`](../scripts/fixtures/corpus/sources/BUILD.anneal):

- `//:lz4_upstream` — digest-pinned `github_repository` (`lz4/lz4`, `rev = ebb370ca83af193212df4dcbadcc5d87bc0de2f0`, `sha256 = eb1a93e934d4fd29df6e2061ba0bf447568561764d758f4a5662c0e29370ffa9`)
- `//:lz4_cli` — real upstream C compilation via a reusable `.bzl` macro ([`rules/lz4_release.bzl`](../examples/rule-assurance/upstream-lz4/rules/lz4_release.bzl))
- `//:lz4_readme_compressed` — runs the freshly compiled `lz4` CLI to compress upstream `README.md`
- `//:lz4_release_tar` and `//:lz4_release_oci` — stock `tar_pkg` and `oci_image` packaging the real compiled `lz4` CLI, compressed asset, and custom `.bzl` manifest
- `//:lz4_release_manifest_flawed` — negative assurance control over the real upstream outputs (`expected = "divergent"`)

The first fetch downloads the pinned GitHub tarball and verifies its SHA-256 before CAS admission; once cached in Anneal's store, subsequent runs work offline. Because the first fetch requires network access, these checks set `requires_network = true` in [`scripts/rule-assurance/manifest.toml`](../scripts/rule-assurance/manifest.toml) and are skipped cleanly unless `--include-network` is passed.

---

## Continuous stock-rule certification across ecosystems

Beyond the onboarding suite (`validate.py` + `manifest.toml`), Anneal runs a continuous stock-rule certification suite ([`scripts/rule-assurance/certify.py`](../scripts/rule-assurance/certify.py) + [`scripts/rule-assurance/certification.toml`](../scripts/rule-assurance/certification.toml)) that exercises the exact same `anneal reproducibility check` command across **2 offline workspaces** and **9 digest-pinned real upstream repositories** reusing existing fixtures from [`scripts/fixtures/corpus/`](../scripts/fixtures/corpus/catalog.toml):

| Suite | Projects / Workspaces | Stock rule types exercised | Mode |
| --- | --- | --- | --- |
| `offline-core` | [`examples/rule-assurance`](../examples/rule-assurance/README.md) | `tar_pkg`, `oci_image`, `genrule` (fixed, flawed negative controls, cooperative `SOURCE_DATE_EPOCH`) | `gate` |
| `offline-stock` | [`examples/rule-assurance/stock-rules`](../examples/rule-assurance/stock-rules/README.md) | `filegroup`, `nickel_eval`, `alias`, `genrule`, `patch_tree`, `overlay_tree`, `subtree`, `tar_pkg`, `oci_image` | `gate` |
| `upstream-c` | `lz4/lz4` v1.10.0 ([`examples/rule-assurance/upstream-lz4`](../examples/rule-assurance/upstream-lz4/README.md)) | `github_repository`, `genrule`, `tar_pkg`, `oci_image`, flawed negative control | `gate` |
| `upstream-polyglot` | `jupyter-widgets/ipywidgets` 8.1.7, `fastapi/full-stack-fastapi-template` 0.8.0 | `nickel_eval`, `alias`, `filegroup`, `genrule`, `tar_pkg`, `python_workspace`, `npm_workspace` | `gate` |
| `upstream-python` | `pallets/click` 8.1.8, `pallets/jinja` 3.1.6 (PEP 425 `MarkupSafe` C-ext wheel) | `python_workspace` | `gate` |
| `upstream-js` | `unifiedjs/unified` 11.0.5 (`npm_workspace`), `remarkjs/remark` (`pnpm_workspace`) | `npm_workspace` (`gate`), `pnpm_workspace` (`audit`) | `gate` / `audit` |
| `upstream-rust` | `BurntSushi/aho-corasick` 1.1.3, `serde-rs/json` v1.0.149 (`serde_derive` proc-macros) | `cargo_workspace` (default incremental + `--exec-mode hermetic --debug-info none`) | `audit` |

### Governance: no blanket trust, no automatic promotion, no silent skipping

1. **Explicit 20-rule coverage scope:** Every one of Anneal's 20 built-in rules is enumerated in `[rule_inventory]` and reported in `coverage_scope.rule_matrix` with its observed status (`empirically_matched`, `divergent_not_certified`, `uncovered_in_suite`, `out_of_scope_non_build`, or `skipped_network_gated`). Uncovered acquisition rules (`http_file`, `http_archive`, `git_repository`) and non-build/runtime rules (`command_test`, `service`, `browser_test`) are declared explicitly rather than omitted.
2. **Fine-grained eligible vs. ineligible evidence:** Each trial records exact action counts (`matched`, `conflicts`, `key_drift`, `missing_or_added`, `failed`), validation eligibility (`eligible`, `ineligible`, `attested`, `recorded_conflicts`), an ineligible-category breakdown (`fixed_output_fetch`, `state_owner_or_incremental`, `non_cacheable_or_test_script`, `other_ineligible`), and sanitized mismatch/failure records.
3. **Review before promotion.** The original Remark and Cargo mismatches remain in `certification_mode = "audit"`. Divergence is recorded as `uncertified_divergent` with zero attestations. Passing `--fail-on-any-divergence` fails exit `1` on audited divergences as well. If an audited stock rule starts matching, `certify.py` records `candidate_match_requires_review` in `candidate_promotions_blocked` and **never automatically promotes** it to `gate` or certified trust without human cross-platform review.
4. **Bounded temporary disk & strict sanitization:** Corpus checkouts stage serially inside a bounded scratch directory (default `1536 MiB`, hard cap `<= 2048 MiB`), verify SHA-256 before safe extraction, and purge each staged checkout immediately. All persisted JSONL, summary JSON, and Markdown outputs strip repository, home, and temporary host paths.

### Running continuous certification & CI

```sh
# Validate certification manifest, static targets, corpus pins, and 20-rule inventory offline
nix develop --command python3 -B scripts/rule-assurance/certify.py --validate-only

# Run offline stock + third-party certification (zero network)
nix develop --command python3 -B scripts/rule-assurance/certify.py --anneal target/assurance/anneal --isolate-static

# Run full continuous certification including all 9 digest-pinned upstreams
nix develop --command python3 -B scripts/rule-assurance/certify.py \
  --anneal target/assurance/anneal \
  --include-network \
  --isolate-static \
  --jsonl docs/benchmarks/certification.jsonl \
  --summary-json docs/benchmarks/certification-summary.json \
  --report-md docs/benchmarks/certification.md
```

Latest measured macOS baseline evidence: [`docs/benchmarks/certification.md`](benchmarks/certification.md) ([JSON summary](benchmarks/history.zip "ZIP member certification-summary.json"), [JSONL stream](benchmarks/certification.jsonl)).

Cross-platform CI runs in [`.github/workflows/rule-certification.yml`](../.github/workflows/rule-certification.yml) across both **Linux (`ubuntu-24.04`, enforced sandbox container with `--require-enforced`)** and **macOS (`macos-15`)**, running offline certification on PRs and the full 9-upstream matrix on nightly schedule and `workflow_dispatch`, always uploading sanitized evidence artifacts (`certification-{linux,macos}.{jsonl,md}` and `certification-{linux,macos}-summary.json`).

---

## Adopting this framework in your own repository

Third-party rule authors and application teams can adopt the exact same manifest and harness in three steps.

### Step 1: Add an `assurance.toml` manifest (`manifest_version = 1`)

Start from [`examples/rule-assurance/assurance.toml`](../examples/rule-assurance/assurance.toml) or this minimal template at your repository root:

```toml
manifest_version = 1
name = "acme-rule-assurance"
description = "Reproducibility checks for Acme stock packaging and custom .bzl generators."

[defaults]
replicates = 2
execution_policy = "standard"
timeout_seconds = 300

[[checks]]
id = "acme-release-tar"
title = "Stock tar_pkg over Acme service"
suite = "offline"
rule_origin = "stock"
rule_kind = "tar_pkg"
workspace = "."
target = "//:release_tar"
expected = "match"
requires_network = false
tags = ["stock", "release"]

[[checks]]
id = "acme-codegen"
title = "Custom .bzl OpenAPI/schema codegen"
suite = "offline"
rule_origin = "third_party"
rule_kind = "bzl_macro/genrule"
workspace = "."
target = "//api:generated_schema"
expected = "match"
expected_by_policy = { standard = "match", normalized = "match" }
requires_network = false
tags = ["third-party", "bzl"]

[[checks]]
id = "acme-negative-control"
title = "Deliberately divergent canary target"
suite = "offline"
rule_origin = "third_party"
rule_kind = "bzl_macro/genrule"
workspace = "."
target = "//tools/assurance:flawed_canary"
expected = "divergent"
requires_network = false
tags = ["negative-control"]
```

### Step 2: Validate the manifest statically

```sh
python3 path/to/scripts/rule-assurance/validate.py \
  --manifest assurance.toml \
  --validate-only
```

Static validation checks:

- `manifest_version == 1` and required fields (`id`, `title`, `suite`, `rule_origin`, `rule_kind`, `workspace`, `target`, `expected`);
- unique check IDs and `replicates >= 2`;
- workspace directory and package `BUILD` / `BUILD.anneal` existence;
- target presence in the package `BUILD` file (supporting direct targets and `.bzl` macro targets via `declared_by`);
- strict 40-hex commit `rev` and 64-hex `sha256` cross-check against `github_repository(...)` whenever `[checks.upstream_pin]` is declared.

### Step 3: Run locally and in CI

```sh
# Human table + CI JSON artifact (Linux CI adds --require-enforced)
python3 path/to/scripts/rule-assurance/validate.py \
  --manifest assurance.toml \
  --json-out target/rule-assurance-report.json
```

### Manifest schema reference (`manifest_version = 1`)

- `manifest_version` (int, required): Must be `1`.
- `name` (string, required): Suite identifier printed in human and JSON reports.
- `description` (string, optional): Human summary of the manifest.
- `[defaults]` (table, optional):
  - `replicates` (int >= 2, default `2`)
  - `execution_policy` (`"standard" | "normalized" | "hermit"`, default `"standard"`)
  - `timeout_seconds` (int >= 1, default `300`)
- `[[checks]]` (non-empty array of tables):
  - `id` (string, unique, required)
  - `title` (string, required)
  - `suite` (string, required; e.g. `"offline"`, `"upstream"`)
  - `rule_origin` (`"stock" | "third_party" | "mixed"`, required)
  - `rule_kind` (string, required; e.g. `"tar_pkg"`, `"oci_image"`, `"bzl_macro/genrule"`)
  - `workspace` (string, required; path relative to the manifest file's directory)
  - `target` (string, required; Anneal label `//pkg:target` or `//:target`)
  - `expected` (`"match" | "divergent"`, required)
  - `expected_by_policy` (table, optional; overrides `expected` per policy key)
  - `replicates` (int >= 2, optional; overrides `defaults.replicates`)
  - `timeout_seconds` (int >= 1, optional; overrides `defaults.timeout_seconds`)
  - `requires_network` (bool, default `false`; skipped unless `--include-network`)
  - `tags` (list of strings, optional)
  - `declared_by` (string, optional; macro call `name` when a `.bzl` macro emits suffixed targets)
  - `[checks.upstream_pin]` (table, optional): `repo`, `rev` (40-hex), `sha256` (64-hex), `target_name`, `build_file` (default `"BUILD.anneal"`).

### JSON report schema (`report_version = 1`)

`--json` and `--json-out` emit a stable JSON envelope:

- `report_version`: `1`
- `manifest_version`, `manifest_name`, `manifest_path`
- `anneal_bin`, `execution_policy`
- `overall_status`: `"pass" | "fail" | "infrastructure_error"`
- `exit_code`: `0 | 1 | 2`
- `counts`: `{ total_selected, executed, passed, failed, infrastructure_errors, skipped }`
- `by_origin`: per-origin counts (`stock`, `third_party`, `mixed`)
- `results`: array of per-check outcomes (`id`, `rule_origin`, `rule_kind`, `workspace`, `target`, `replicates`, `execution_policy`, `expected`, `observed`, `outcome`, `exit_code`, `duration_ms`, `display_command`, `cli_json_valid`, `cli_report`, `diagnostic`, optional `upstream_pin`)
- `skipped`: array of skipped checks (e.g., `requires_network = true` without `--include-network`).

---

## Offline verification & tests

Run the offline unit and fake-CLI end-to-end test suite (verifies manifest validation, identical CLI invocation for stock and third-party rules, exit codes `0`/`1`/`2`, malformed JSON handling, policy-dependent expectations, network gating, and live patching of `fixes/gen_manifest_flawed.patch`):

```sh
nix develop --command python3 -m unittest discover -s scripts/rule-assurance -p 'test_*.py' -v
```

Validate the onboarding and offline stock-rules example workspaces directly with `anneal`:

```sh
nix develop --command anneal test --workspace-root examples/rule-assurance //:verify_bundle_contents
nix develop --command anneal test --workspace-root examples/rule-assurance/stock-rules //:verify_stock_rules
nix develop --command python3 -B scripts/rule-assurance/certify.py --validate-only
```

---

## Related documentation

- [`deterministic-execution.md`](deterministic-execution.md) — normative deterministic execution contract, policies, and threat model
- [`normalization.md`](normalization.md) — `anneal-normalize-v1` defaults and unconditional `tar_pkg` / `oci_image` determinism
- [`rules.md`](rules.md) — rule-author obligations and `deterministic = True` cacheability contract
- [`cache-quarantine.md`](cache-quarantine.md) — local `--recheck-cache` conflict detection and quarantine behavior
- [`nondeterminism-probes.md`](nondeterminism-probes.md) — host/runtime nondeterminism regression probe corpus
