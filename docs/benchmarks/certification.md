# Continuous Stock-Rule Reproducibility Certification

> **Historical baseline.** The [Cargo follow-up](cargo-path-replay.md) explains how a path remapping fix resolved the no-debug archive conflicts in Aho-Corasick and serde_json. The [Remark follow-up](pnpm-seed-replay.md) traces the store mismatch to the pnpm index. The tables below preserve the original results for the recorded binary.

> **Status:** `pass_with_audited_divergences` on `macOS-27.2.1-arm64-arm-64bit-Mach-O` (`arm64`, sandbox posture `macos-seatbelt-loud-best-effort`) using `target/assurance/anneal` (`anneal 0.0.0`).

Harness: [`scripts/rule-assurance/certify.py`](../../scripts/rule-assurance/certify.py) | Manifest: [`scripts/rule-assurance/certification.toml`](../../scripts/rule-assurance/certification.toml) | Offline tests: [`scripts/rule-assurance/test_certification.py`](../../scripts/rule-assurance/test_certification.py)

## Governance & empirical scope

- **No blanket trust:** Passing cold replicates provides empirical evidence scoped strictly to the measured Anneal binary, Nix toolchain manifest, host OS/architecture, execution policy, and perturbations (`independent_roots`, `independent_stores`, `cold_no_reuse`, `source_creation_order`, `source_mtimes`, `ambient_host_env`). It does not prove universal determinism across all inputs, hosts, or thread schedules.
- **No automatic promotion:** Audited stock rules (`certification_mode = "audit"`) that diverge are explicitly reported as `uncertified_divergent` with `attested = 0`. If an audited rule later matches, the harness flags `candidate_match_requires_review` and refuses to auto-promote it without human review across Linux and macOS.
- **No silent skipping:** Every one of Anneal's 20 built-in rules is enumerated below with its exact observed status; any network-gated or uncovered rule is called out explicitly.

## Environment & measured binary

| Component | Observed value |
| --- | --- |
| Host | `macOS-27.2.1-arm64-arm-64bit-Mach-O` (`arm64`, 14 CPUs) |
| Sandbox posture | `macos-seatbelt-loud-best-effort` |
| Anneal binary | `target/assurance/anneal` (`anneal 0.0.0`) |
| Anneal SHA-256 | `cd4b399d49bfa785f5aac19da0d22d4efacad9ecf2b22bb4844f412ce446d44c` |
| `anneal-rustc-wrapper` SHA-256 | `344d2ca2e079509b0837fae0a4c7dee81dfcc0b0f039ac9350630abfe5dc2024` |
| Nix toolchain manifest | `5rbkp94lkcnj0z6iwhzzpzy3l3l372wp-anneal-toolchains.json` (`87bf77241a272156…`) |
| Python | `3.13.13` |
| Scratch budget / peak | `1536 MiB` cap / `25.63 MiB` observed peak (cleaned on exit) |
| Total wall time | `483.49 s` |

## Certification summary

| Metric | Count |
| --- | ---: |
| Trials executed (`check × policy`) | 54 |
| Empirical matches (`gate`) | 39 |
| Negative controls caught (`gate`) | 7 |
| Uncertified stock-rule divergences (`audit`) | 8 |
| Candidate matches blocked for manual review (`audit`) | 0 |
| Gate regressions (`fail`) | 0 |
| Infrastructure errors (`exit 2`) | 0 |
| Checks skipped (`requires_network` without `--include-network`) | 0 |
| Total actions observed across all trials | 1746 (1725 matched, 13 conflicts, 8 key_drift, 0 failed) |
| Action eligibility | 254 eligible (131 attested), 1492 ineligible, 13 recorded conflicts |

## Explicit built-in rule coverage scope (20/20 rules accounted for)

| Stock rule | Category | Declared scope | Observed status | Trials (match/div) | Ecosystems | Scope notes |
| --- | --- | --- | --- | ---: | --- | --- |
| `alias` | generic | `certified_in_suite` | **`empirically_matched`** | 8 (8/0) | nickel+python+ts, offline | Target provider forwarding; exercised offline and in fastapi. |
| `browser_test` | test_runtime | `out_of_scope_non_build` | **`out_of_scope_non_build`** | 0 | — | Uncached loopback browser test (NonCacheable, Linux-only). |
| `cargo_workspace` | language | `certified_in_suite` | **`divergent_not_certified`** | 6 (0/6) | rust | Offline Cargo workspace builds; audited on aho-corasick and serde-json (live macOS key_drift and .rlib conflict tracked). |
| `command_test` | test_runtime | `out_of_scope_non_build` | **`out_of_scope_non_build`** | 0 | — | Test action (is_test=true); excluded from validation evidence by design. |
| `filegroup` | generic | `certified_in_suite` | **`empirically_matched`** | 4 (4/0) | nickel+python+ts, offline | Static FileSet provider consumed by tar_pkg; exercised offline and in ipywidgets. |
| `genrule` | generic | `certified_in_suite` | **`empirically_matched`** | 28 (27/1) | c, nickel+python+ts, offline | Explicit deterministic=True shell/macro actions and negative controls; exercised offline and upstream. |
| `git_repository` | acquisition | `uncovered_in_suite` | **`uncovered_in_suite`** | 0 | — | Pinned Git repository fetcher; certification currently exercises github_repository only. |
| `github_repository` | acquisition | `certified_in_suite` | **`empirically_matched`** | 6 (6/0) | c | Digest-pinned GitHub archive fetch+extract; exercised in lz4 DAG and pins all 9 upstream repos. |
| `http_archive` | acquisition | `uncovered_in_suite` | **`uncovered_in_suite`** | 0 | — | FixedOutput archive extractor; not yet wired to a pinned non-GitHub certification fixture. |
| `http_file` | acquisition | `uncovered_in_suite` | **`uncovered_in_suite`** | 0 | — | FixedOutput single-file downloader; not yet wired to a pinned non-GitHub certification fixture. |
| `nickel_eval` | language | `certified_in_suite` | **`empirically_matched`** | 14 (14/0) | nickel+python+ts, offline | Nickel evaluation to JSON/TOML; exercised offline and across ipywidgets, fastapi. |
| `npm_workspace` | language | `certified_in_suite` | **`empirically_matched`** | 4 (4/0) | nickel+python+ts, typescript | Locked npm v3 install + scripts; exercised across unified and fastapi (openapi-ts codegen). |
| `oci_image` | packaging | `certified_in_suite` | **`empirically_matched`** | 8 (8/0) | c, offline | Daemonless in-process OCI image builder; exercised offline and across lz4. |
| `overlay_tree` | source_tree | `certified_in_suite` | **`empirically_matched`** | 6 (6/0) | offline | Overlays local files onto immutable tree; exercised offline in examples/rule-assurance/stock-rules. |
| `patch_tree` | source_tree | `certified_in_suite` | **`empirically_matched`** | 6 (6/0) | offline | Applies unified diffs to immutable tree; exercised offline in examples/rule-assurance/stock-rules. |
| `pnpm_workspace` | language | `certified_in_suite` | **`divergent_not_certified`** | 2 (0/2) | typescript | Locked pnpm monorepo workspace; audited on remarkjs/remark (live store-seed conflict tracked). |
| `python_workspace` | language | `certified_in_suite` | **`empirically_matched`** | 8 (8/0) | nickel+python+ts, python | Locked uv Python environment + codegen; exercised across click, jinja (C-ext wheel), fastapi. |
| `service` | test_runtime | `out_of_scope_non_build` | **`out_of_scope_non_build`** | 0 | — | Private service supervisor; runtime-only and never cacheable. |
| `subtree` | source_tree | `certified_in_suite` | **`empirically_matched`** | 6 (6/0) | offline | Extracts subdirectory tree; exercised offline in examples/rule-assurance/stock-rules. |
| `tar_pkg` | packaging | `certified_in_suite` | **`empirically_matched`** | 12 (12/0) | c, nickel+python+ts, offline | Daemonless normalized tar archive builder; exercised offline and across lz4, ipywidgets, fastapi. |

## Fine-grained trial results

| Check ID | Ecosystem | Mode | Policy / Flags | Target | Verdict | Actions (M/T) | Elig / Inelig | Attested | Conflicts / Drift | Wall |
| --- | --- | --- | --- | --- | --- | ---: | ---: | ---: | ---: | ---: |
| `offline-stock-tar` | offline | `gate` | `standard` | `//:stock_tar` | `empirical_match` | 1/1 | 1/0 | 1 | 0/0 | 0.67s |
| `offline-stock-tar` | offline | `gate` | `normalized` | `//:stock_tar` | `empirical_match` | 1/1 | 1/0 | 1 | 0/0 | 0.65s |
| `offline-stock-oci` | offline | `gate` | `standard` | `//:stock_oci` | `empirical_match` | 1/1 | 1/0 | 1 | 0/0 | 0.26s |
| `offline-stock-oci` | offline | `gate` | `normalized` | `//:stock_oci` | `empirical_match` | 1/1 | 1/0 | 1 | 0/0 | 0.26s |
| `offline-bzl-manifest` | offline | `gate` | `standard` | `//:custom_manifest` | `empirical_match` | 1/1 | 1/0 | 1 | 0/0 | 0.42s |
| `offline-bzl-manifest` | offline | `gate` | `normalized` | `//:custom_manifest` | `empirical_match` | 1/1 | 1/0 | 1 | 0/0 | 0.41s |
| `offline-mixed-tar` | offline | `gate` | `standard` | `//:custom_release_tar` | `empirical_match` | 2/2 | 2/0 | 2 | 0/0 | 0.86s |
| `offline-mixed-tar` | offline | `gate` | `normalized` | `//:custom_release_tar` | `empirical_match` | 2/2 | 2/0 | 2 | 0/0 | 0.88s |
| `offline-mixed-oci` | offline | `gate` | `standard` | `//:custom_release_oci` | `empirical_match` | 2/2 | 2/0 | 2 | 0/0 | 0.50s |
| `offline-mixed-oci` | offline | `gate` | `normalized` | `//:custom_release_oci` | `empirical_match` | 2/2 | 2/0 | 2 | 0/0 | 0.42s |
| `offline-flawed-manifest` | offline | `gate` | `standard` | `//:flawed_manifest` | `negative_control_caught` | 0/1 | 1/0 | 0 | 1/0 | 0.46s |
| `offline-flawed-manifest` | offline | `gate` | `normalized` | `//:flawed_manifest` | `negative_control_caught` | 0/1 | 1/0 | 0 | 1/0 | 0.39s |
| `offline-flawed-tar-propagation` | offline | `gate` | `standard` | `//:flawed_release_tar` | `negative_control_caught` | 0/2 | 2/0 | 0 | 1/1 | 0.90s |
| `offline-flawed-tar-propagation` | offline | `gate` | `normalized` | `//:flawed_release_tar` | `negative_control_caught` | 0/2 | 2/0 | 0 | 1/1 | 0.97s |
| `offline-cooperative-sde` | offline | `gate` | `standard` | `//:cooperative_manifest` | `negative_control_caught` | 0/1 | 1/0 | 0 | 1/0 | 0.58s |
| `offline-cooperative-sde` | offline | `gate` | `normalized` | `//:cooperative_manifest` | `empirical_match` | 1/1 | 1/0 | 1 | 0/0 | 0.44s |
| `offline-stock-nickel-alias` | offline | `gate` | `standard` | `//:service_config` | `empirical_match` | 1/1 | 1/0 | 1 | 0/0 | 0.39s |
| `offline-stock-nickel-alias` | offline | `gate` | `normalized` | `//:service_config` | `empirical_match` | 1/1 | 1/0 | 1 | 0/0 | 0.33s |
| `offline-stock-source-trees` | offline | `gate` | `standard` | `//:banner_subtree` | `empirical_match` | 4/4 | 4/0 | 4 | 0/0 | 1.06s |
| `offline-stock-source-trees` | offline | `gate` | `normalized` | `//:banner_subtree` | `empirical_match` | 4/4 | 4/0 | 4 | 0/0 | 0.95s |
| `offline-stock-composed-tar` | offline | `gate` | `standard` | `//:stock_composed_tar` | `empirical_match` | 7/7 | 7/0 | 7 | 0/0 | 1.65s |
| `offline-stock-composed-tar` | offline | `gate` | `normalized` | `//:stock_composed_tar` | `empirical_match` | 7/7 | 7/0 | 7 | 0/0 | 1.39s |
| `offline-stock-composed-oci` | offline | `gate` | `standard` | `//:stock_composed_oci` | `empirical_match` | 6/6 | 6/0 | 6 | 0/0 | 1.00s |
| `offline-stock-composed-oci` | offline | `gate` | `normalized` | `//:stock_composed_oci` | `empirical_match` | 6/6 | 6/0 | 6 | 0/0 | 0.89s |
| `upstream-lz4-cli` | c | `gate` | `standard` | `//:lz4_cli` | `empirical_match` | 3/3 | 2/1 | 2 | 0/0 | 13.85s |
| `upstream-lz4-cli` | c | `gate` | `normalized` | `//:lz4_cli` | `empirical_match` | 3/3 | 2/1 | 2 | 0/0 | 12.08s |
| `upstream-lz4-release-tar` | c | `gate` | `standard` | `//:lz4_release_tar` | `empirical_match` | 6/6 | 5/1 | 5 | 0/0 | 14.42s |
| `upstream-lz4-release-tar` | c | `gate` | `normalized` | `//:lz4_release_tar` | `empirical_match` | 6/6 | 5/1 | 5 | 0/0 | 15.60s |
| `upstream-lz4-release-oci` | c | `gate` | `standard` | `//:lz4_release_oci` | `empirical_match` | 6/6 | 5/1 | 5 | 0/0 | 15.84s |
| `upstream-lz4-release-oci` | c | `gate` | `normalized` | `//:lz4_release_oci` | `empirical_match` | 6/6 | 5/1 | 5 | 0/0 | 17.10s |
| `upstream-lz4-flawed-control` | c | `gate` | `standard` | `//:lz4_release_manifest_flawed` | `negative_control_caught` | 4/5 | 4/1 | 0 | 1/0 | 15.77s |
| `upstream-lz4-flawed-control` | c | `gate` | `normalized` | `//:lz4_release_manifest_flawed` | `negative_control_caught` | 4/5 | 4/1 | 0 | 1/0 | 14.89s |
| `upstream-ipywidgets-bundle` | nickel+python+ts | `gate` | `standard` | `//release:protocol_bundle` | `empirical_match` | 7/7 | 7/0 | 7 | 0/0 | 1.87s |
| `upstream-ipywidgets-bundle` | nickel+python+ts | `gate` | `normalized` | `//release:protocol_bundle` | `empirical_match` | 7/7 | 7/0 | 7 | 0/0 | 1.65s |
| `upstream-fastapi-contract` | nickel+python+ts | `gate` | `standard` | `//:contract_bundle` | `empirical_match` | 4/4 | 4/0 | 4 | 0/0 | 0.96s |
| `upstream-fastapi-contract` | nickel+python+ts | `gate` | `normalized` | `//:contract_bundle` | `empirical_match` | 4/4 | 4/0 | 4 | 0/0 | 0.98s |
| `upstream-fastapi-openapi` | nickel+python+ts | `gate` | `standard` | `//backend:openapi` | `empirical_match` | 89/89 | 5/84 | 5 | 0/0 | 34.60s |
| `upstream-fastapi-openapi` | nickel+python+ts | `gate` | `normalized` | `//backend:openapi` | `empirical_match` | 89/89 | 5/84 | 5 | 0/0 | 29.83s |
| `upstream-fastapi-client` | nickel+python+ts | `gate` | `standard` | `//frontend:client` | `empirical_match` | 402/402 | 7/395 | 7 | 0/0 | 62.93s |
| `upstream-fastapi-client` | nickel+python+ts | `gate` | `normalized` | `//frontend:client` | `empirical_match` | 402/402 | 7/395 | 7 | 0/0 | 59.40s |
| `upstream-click-venv` | python | `gate` | `standard` | `//tools/python:env` | `empirical_match` | 9/9 | 2/7 | 2 | 0/0 | 7.63s |
| `upstream-click-venv` | python | `gate` | `normalized` | `//tools/python:env` | `empirical_match` | 9/9 | 2/7 | 2 | 0/0 | 6.22s |
| `upstream-jinja-wheel-venv` | python | `gate` | `standard` | `//tools/python:env` | `empirical_match` | 16/16 | 2/14 | 2 | 0/0 | 7.16s |
| `upstream-jinja-wheel-venv` | python | `gate` | `normalized` | `//tools/python:env` | `empirical_match` | 16/16 | 2/14 | 2 | 0/0 | 7.25s |
| `upstream-unified-npm` | typescript | `gate` | `standard` | `//:unified[typecheck]` | `empirical_match` | 18/18 | 1/17 | 1 | 0/0 | 9.19s |
| `upstream-unified-npm` | typescript | `gate` | `normalized` | `//:unified[typecheck]` | `empirical_match` | 18/18 | 1/17 | 1 | 0/0 | 7.40s |
| `upstream-remark-pnpm` | typescript | `audit` | `standard` | `//:remark[typecheck]` | `uncertified_divergent` | 171/174 | 1/173 | 0 | 1/2 | 30.56s |
| `upstream-remark-pnpm` | typescript | `audit` | `normalized` | `//:remark[typecheck]` | `uncertified_divergent` | 171/174 | 1/173 | 0 | 1/2 | 31.84s |
| `upstream-aho-cargo-default` | rust | `audit` | `standard` | `//:aho-corasick` | `uncertified_divergent` | 6/7 | 3/4 | 0 | 0/1 | 6.00s |
| `upstream-aho-cargo-default` | rust | `audit` | `normalized` | `//:aho-corasick` | `uncertified_divergent` | 6/7 | 3/4 | 0 | 0/1 | 5.85s |
| `upstream-aho-cargo-hermetic-nodebug` | rust | `audit` | `standard, hermetic, dbg=none` | `//:aho-corasick` | `uncertified_divergent` | 6/7 | 4/3 | 0 | 1/0 | 4.54s |
| `upstream-aho-cargo-hermetic-nodebug` | rust | `audit` | `normalized, hermetic, dbg=none` | `//:aho-corasick` | `uncertified_divergent` | 6/7 | 4/3 | 0 | 1/0 | 3.36s |
| `upstream-serde-json-cargo-hermetic-nodebug` | rust | `audit` | `standard, hermetic, dbg=none` | `//:serde-json` | `uncertified_divergent` | 90/91 | 46/45 | 0 | 1/0 | 11.36s |
| `upstream-serde-json-cargo-hermetic-nodebug` | rust | `audit` | `normalized, hermetic, dbg=none` | `//:serde-json` | `uncertified_divergent` | 90/91 | 46/45 | 0 | 1/0 | 9.91s |

## Ineligible action accounting

Ineligible actions are still compared across replicates for DAG membership, keys, and output digests, but are excluded from validation evidence (`attested = false`) by design (`docs/cache-assurance.md`).

| Ineligible category | Action observations | Explanation |
| --- | ---: | --- |
| `fixed_output_fetch` | 1484 | Digest-pinned `FixedOutput` downloads (GitHub archives, crates.io, PyPI wheels, npm/pnpm tarballs); verified by cryptographic pin rather than cold-replicate attestation. |
| `non_cacheable_or_test_script` | 4 | Scripts without `deterministic = True` (e.g., `npm_workspace` / `pnpm_workspace` `typecheck` stamps) or test actions. |
| `state_owner_or_incremental` | 4 | Actions owning mutable/interleaved state (e.g., incremental `cargo_workspace build`) or phase-separated install state (`pnpm_workspace install`). |

## Mismatches, conflicts & uncertified stock-rule findings

### 1. `upstream-remark-pnpm` (`pnpm_workspace`, policy=`standard`, exec_mode=`default`, debug_info=`default`) — `uncertified_divergent`

- **Scope:** workspace `corpus:remark@1146b3a274fc`, target `//:remark[typecheck]`, exit code `1`, actions `171/174` matched, `1` eligible / `173` ineligible, `0` attested, `1` conflict(s), `2` key drift(s), `1` recorded conflict(s).
- **Tracking note:** Observed same-key output conflict in pnpm_workspace store-seed //:remark (output 'store' diverges across cold replicates), cascading to key_drift on install and typecheck. Not certified; manual review required before promotion.
  - Action `pnpm_workspace store-seed //:remark`: status=`conflict`, eligible=`True`, conflict_recorded=`True`, changed_paths=`store`. Reason: output `store` diverged (existing=293fce0351cb41f71f2dcb4e43688d7dcbeb23c3c0253d466ce730dc731a64c0, incoming=3731cfa507c11d31b8ff0143ba9e4e2f07d2f5e4f995444fb75dffe70612c144)
  - Action `pnpm_workspace install //:remark`: status=`key_drift`, eligible=`False`, conflict_recorded=`False`, changed_paths=*(none)*. Reason: effective action key drifted (replicate 0: 07883547b990, replicate 1: 6063544c596e)
  - Action `pnpm_workspace build //:remark typecheck`: status=`key_drift`, eligible=`False`, conflict_recorded=`False`, changed_paths=*(none)*. Reason: effective action key drifted (replicate 0: 0e66be4760d5, replicate 1: 96e4c4d58ebf); action family digest drifted (replicate 0: ea6dce5d158b, replicate 1: 7ad0e60aecb7)

### 2. `upstream-remark-pnpm` (`pnpm_workspace`, policy=`normalized`, exec_mode=`default`, debug_info=`default`) — `uncertified_divergent`

- **Scope:** workspace `corpus:remark@1146b3a274fc`, target `//:remark[typecheck]`, exit code `1`, actions `171/174` matched, `1` eligible / `173` ineligible, `0` attested, `1` conflict(s), `2` key drift(s), `1` recorded conflict(s).
- **Tracking note:** Observed same-key output conflict in pnpm_workspace store-seed //:remark (output 'store' diverges across cold replicates), cascading to key_drift on install and typecheck. Not certified; manual review required before promotion.
  - Action `pnpm_workspace store-seed //:remark`: status=`conflict`, eligible=`True`, conflict_recorded=`True`, changed_paths=`store`. Reason: output `store` diverged (existing=7db1fe613f811aa22b928b6d0153fa8458bb51c276a2f6f7560569f221289dcc, incoming=72f1ed778bcd9adbfff2c0c26c32a3417b151766dc093011d3097db4ca6e454b)
  - Action `pnpm_workspace install //:remark`: status=`key_drift`, eligible=`False`, conflict_recorded=`False`, changed_paths=*(none)*. Reason: effective action key drifted (replicate 0: 1c1a20e41a14, replicate 1: 0f41d4e8f53d)
  - Action `pnpm_workspace build //:remark typecheck`: status=`key_drift`, eligible=`False`, conflict_recorded=`False`, changed_paths=*(none)*. Reason: effective action key drifted (replicate 0: a6f62c7eb424, replicate 1: caab72e85af4); action family digest drifted (replicate 0: 8bf4d353e6be, replicate 1: a1fc11fec886)

### 3. `upstream-aho-cargo-default` (`cargo_workspace`, policy=`standard`, exec_mode=`default`, debug_info=`default`) — `uncertified_divergent`

- **Scope:** workspace `corpus:aho-corasick@56256dca1bcd`, target `//:aho-corasick`, exit code `1`, actions `6/7` matched, `3` eligible / `4` ineligible, `0` attested, `0` conflict(s), `1` key drift(s), `0` recorded conflict(s).
- **Tracking note:** Default incremental debug build on macOS attaches checkout result_scope (Mach-O debug maps -> key_drift) and owns Mutate state (eligible=false); target/debug/libaho_corasick.rlib also diverges across replicates. Not certified.
  - Action `cargo_workspace build //:aho-corasick`: status=`key_drift`, eligible=`False`, conflict_recorded=`False`, changed_paths=`target/debug/libaho_corasick.rlib`. Reason: effective action key drifted (replicate 0: 6bd6bc5fb35b, replicate 1: 46b83c0938f5); action family digest drifted (replicate 0: 0d19bd6efb10, replicate 1: f1f3227a4a10)

### 4. `upstream-aho-cargo-default` (`cargo_workspace`, policy=`normalized`, exec_mode=`default`, debug_info=`default`) — `uncertified_divergent`

- **Scope:** workspace `corpus:aho-corasick@56256dca1bcd`, target `//:aho-corasick`, exit code `1`, actions `6/7` matched, `3` eligible / `4` ineligible, `0` attested, `0` conflict(s), `1` key drift(s), `0` recorded conflict(s).
- **Tracking note:** Default incremental debug build on macOS attaches checkout result_scope (Mach-O debug maps -> key_drift) and owns Mutate state (eligible=false); target/debug/libaho_corasick.rlib also diverges across replicates. Not certified.
  - Action `cargo_workspace build //:aho-corasick`: status=`key_drift`, eligible=`False`, conflict_recorded=`False`, changed_paths=`target/debug/libaho_corasick.rlib`. Reason: effective action key drifted (replicate 0: cd8f15a2497e, replicate 1: c39f02eecfe3); action family digest drifted (replicate 0: 2161be908717, replicate 1: 33f5f33dd408)

### 5. `upstream-aho-cargo-hermetic-nodebug` (`cargo_workspace`, policy=`standard`, exec_mode=`hermetic`, debug_info=`none`) — `uncertified_divergent`

- **Scope:** workspace `corpus:aho-corasick@56256dca1bcd`, target `//:aho-corasick`, exit code `1`, actions `6/7` matched, `4` eligible / `3` ineligible, `0` attested, `1` conflict(s), `0` key drift(s), `1` recorded conflict(s).
- **Tracking note:** Hermetic build with --debug-info none eliminates checkout result_scope and makes cargo_workspace build eligible=true, exposing a same-key conflict on target/debug/libaho_corasick.rlib across cold replicates on macOS. Not certified.
  - Action `cargo_workspace build //:aho-corasick`: status=`conflict`, eligible=`True`, conflict_recorded=`True`, changed_paths=`target/debug/libaho_corasick.rlib`. Reason: output `target/debug/libaho_corasick.rlib` diverged (existing=1ae80aa1bc4a3a05739e43950d8f5599bc3b9467fa632bbf8a240fa9cb312196, incoming=99dc4ef40dddf6e1b33d6938d9da502e1b35870eec2649986f9309fac061043a)

### 6. `upstream-aho-cargo-hermetic-nodebug` (`cargo_workspace`, policy=`normalized`, exec_mode=`hermetic`, debug_info=`none`) — `uncertified_divergent`

- **Scope:** workspace `corpus:aho-corasick@56256dca1bcd`, target `//:aho-corasick`, exit code `1`, actions `6/7` matched, `4` eligible / `3` ineligible, `0` attested, `1` conflict(s), `0` key drift(s), `1` recorded conflict(s).
- **Tracking note:** Hermetic build with --debug-info none eliminates checkout result_scope and makes cargo_workspace build eligible=true, exposing a same-key conflict on target/debug/libaho_corasick.rlib across cold replicates on macOS. Not certified.
  - Action `cargo_workspace build //:aho-corasick`: status=`conflict`, eligible=`True`, conflict_recorded=`True`, changed_paths=`target/debug/libaho_corasick.rlib`. Reason: output `target/debug/libaho_corasick.rlib` diverged (existing=3942cc57a0d4c9ccaa9761907a4ca17298cba54ae4ac4938e49df44c554e9c50, incoming=5c49fbbebeadb0c4a8bf1b2c5c55d1367c3b2baadadbef0163f881161ad2871c)

### 7. `upstream-serde-json-cargo-hermetic-nodebug` (`cargo_workspace`, policy=`standard`, exec_mode=`hermetic`, debug_info=`none`) — `uncertified_divergent`

- **Scope:** workspace `corpus:serde-json@4f6dbfac7964`, target `//:serde-json`, exit code `1`, actions `90/91` matched, `46` eligible / `45` ineligible, `0` attested, `1` conflict(s), `0` key drift(s), `1` recorded conflict(s).
- **Tracking note:** Hermetic build with --debug-info none matches all 45 fetch + 45 unpack actions (incl. serde_derive proc-macros), but cargo_workspace build has a same-key conflict on target/debug/libserde_json.rlib across cold replicates on macOS. Not certified.
  - Action `cargo_workspace build //:serde-json`: status=`conflict`, eligible=`True`, conflict_recorded=`True`, changed_paths=`target/debug/libserde_json.rlib`. Reason: output `target/debug/libserde_json.rlib` diverged (existing=e35c43a36e157e284a0eedb401f16cf3afd43783f871f28255ec3c47942713bc, incoming=761553988ebf93ad0ad256e69b2930f3d0392225e932ec562151484a741fffc8)

### 8. `upstream-serde-json-cargo-hermetic-nodebug` (`cargo_workspace`, policy=`normalized`, exec_mode=`hermetic`, debug_info=`none`) — `uncertified_divergent`

- **Scope:** workspace `corpus:serde-json@4f6dbfac7964`, target `//:serde-json`, exit code `1`, actions `90/91` matched, `46` eligible / `45` ineligible, `0` attested, `1` conflict(s), `0` key drift(s), `1` recorded conflict(s).
- **Tracking note:** Hermetic build with --debug-info none matches all 45 fetch + 45 unpack actions (incl. serde_derive proc-macros), but cargo_workspace build has a same-key conflict on target/debug/libserde_json.rlib across cold replicates on macOS. Not certified.
  - Action `cargo_workspace build //:serde-json`: status=`conflict`, eligible=`True`, conflict_recorded=`True`, changed_paths=`target/debug/libserde_json.rlib`. Reason: output `target/debug/libserde_json.rlib` diverged (existing=0fc0bf269a13dc2c876edaa81186e271ee1efc88b6da182f4c28f024e31caaf6, incoming=e6cf250c890f25423820918e9c0a1fbaa8a645558514adba70e4a455417b4fc6)

## Pinned upstream provenance

| Upstream repo | Commit SHA (`rev`) | Archive SHA-256 | Used by check IDs |
| --- | --- | --- | --- |
| `BurntSushi/aho-corasick` | `56256dca1bcd2365fd1dc987c1c06195429a2e2c` | `b63614acd239e11a4524b3ac5520ef0a3778c382540470b74a5e8364a969f9fe` | `upstream-aho-cargo-default`, `upstream-aho-cargo-hermetic-nodebug` |
| `fastapi/full-stack-fastapi-template` | `2eb8f5b624e60d4074318dec6f33400080eceef9` | `a4db2e35a6e6fb9b4d084be155b63a6878a2ef3f0786d6b704bcbe0569eacca4` | `upstream-fastapi-contract`, `upstream-fastapi-openapi`, `upstream-fastapi-client` |
| `jupyter-widgets/ipywidgets` | `57ff79dce80b38b6666f66d1c7436153fe7c85b5` | `3b129e21f69ef8f02d0cb2fd2f101a53725fef718a639d0a82bfad7844e87951` | `upstream-ipywidgets-bundle` |
| `lz4/lz4` | `ebb370ca83af193212df4dcbadcc5d87bc0de2f0` | `eb1a93e934d4fd29df6e2061ba0bf447568561764d758f4a5662c0e29370ffa9` | `upstream-lz4-cli`, `upstream-lz4-release-tar`, `upstream-lz4-release-oci`, `upstream-lz4-flawed-control` |
| `pallets/click` | `934813e4d421071a1b3db3973c02fe2721359a6e` | `edfa6cf117bbbe46f6690266a40389b08b12cbf87fad8664d349ebd6eea811a1` | `upstream-click-venv` |
| `pallets/jinja` | `15206881c006c79667fe5154fe80c01c65410679` | `b88a20dcc2e34072fcf4159325bc6c34cd4b29a81a8b83d15d2f28ba561da296` | `upstream-jinja-wheel-venv` |
| `remarkjs/remark` | `1146b3a274fc1f4607111e5d6607a3a769a0e89a` | `e24472533c78036e7a1f48b78caf31533e4c469eb0c8c5ee3beb0f73dd90e17f` | `upstream-remark-pnpm` |
| `serde-rs/json` | `4f6dbfac79647d032b0997b5ab73022340c6dab7` | `16442441a147fd2b5f29082d44b389db51ef4c3e014fe4d41bae554e6fd0dfc6` | `upstream-serde-json-cargo-hermetic-nodebug` |
| `unifiedjs/unified` | `dfaf172e8be10a021e375ab05acf595f65f5acf0` | `d1f50c551c6fe6b76a558b0e6796a3d607db728892b3d752ec6ae2417f85ae6b` | `upstream-unified-npm` |

## Reproduce

```sh
# 1. Offline unit tests and static manifest/corpus-pin validation
nix develop --command python3 -B -m unittest discover -s scripts/rule-assurance -p 'test_*.py' -v
nix develop --command python3 -B scripts/rule-assurance/certify.py --validate-only

# 2. Offline stock-rule + third-party certification (zero network)
nix develop --command python3 -B scripts/rule-assurance/certify.py --anneal target/assurance/anneal

# 3. Full continuous certification including all 9 digest-pinned upstreams
nix develop --command python3 -B scripts/rule-assurance/certify.py \
  --anneal target/assurance/anneal \
  --include-network \
  --jsonl docs/benchmarks/certification.jsonl \
  --summary-json docs/benchmarks/certification-summary.json \
  --report-md docs/benchmarks/certification.md
```
