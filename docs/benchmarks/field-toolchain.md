# Field: first-use toolchain provisioning and failure diagnostics

Question: when a new user hits a missing, broken or mismatched toolchain, can
they get from that failure to a passing provisioned `anneal verify` without
knowing Nix, and without Anneal trusting the host or running anything
automatically?

Evidence: [`field-toolchain.jsonl`](field-toolchain.jsonl), produced by
[`scripts/field-toolchain/run.sh`](../../scripts/field-toolchain/run.sh)
inside `nix develop` on macos-aarch64. Baseline is the frozen
`target/field/before/anneal`; candidate is the integrated release
`target/field/after/anneal` (SHA-256 prefix `775f632ec18b5a39`). Each scenario is a fresh one-crate Cargo workspace with
isolated `HOME`, caches and toolchain cache under `target/field/toolchain`
(6 MiB total). No network, no host toolchains.

## What changed

- `anneal toolchain doctor [--json]`: read-only. Exits 1 while an error-level
  diagnostic would make `anneal verify` fail. Every diagnostic has a stable
  `code`, a `severity`, the affected `toolchain`, and ordered `steps`. Each step
  carries an `effect` (`read_only`, `nix_shell`, `shell_env`,
  `writes_anneal_toml`, `downloads_verified`, `manual_edit`, `verify`,
  `local_only_host_trust`) so an agent can choose only the effects it is
  allowed to take. `plan` is the de-duplicated path to `anneal verify --full`;
  host trust never appears in it and is only printed as a labelled last resort.
- `anneal doctor --json` folds the same diagnostics in as
  `toolchain_diagnostics` and `toolchain_ready`. A set-but-unusable
  `ANNEAL_TOOLCHAIN_MANIFEST` now becomes an **issue** (exit 1), since every
  verify would fail; per-toolchain gaps stay warnings. The first three plan
  steps are prepended to `next_steps`.
- Manifest validation now mirrors the trusted resolver's structural rules
  without executing or canonicalising tools: unreadable file, bad JSON,
  unsupported version, entry without `read_only_roots`, tool path not absolute
  or outside `/nix/store`, store path that no longer exists (garbage-collected
  or built elsewhere), tool root not listed in `read_only_roots`.
- Version mismatch between exact repository pins (`rust-toolchain.toml`,
  `.nvmrc`, `packageManager`, ...) and the supplied toolchain is read from Nix
  store names and pinned archive URLs. It is a warning; verify still passes.

## Codes

| code | severity | first step |
| --- | --- | --- |
| `manifest_unreadable` / `manifest_invalid` / `manifest_version_unsupported` | error | re-enter `nix develop` (when `flake.nix` exists), else `unset ANNEAL_TOOLCHAIN_MANIFEST` |
| `manifest_entry_invalid` / `manifest_tool_missing` / `manifest_tool_not_store` / `manifest_root_unmounted` | error | same |
| `manifest_tools_missing` | error | `nix develop`, or `anneal toolchain sync --apply --ignore-nix --only NAME` |
| `anneal_toml_invalid` / `anneal_toml_not_regular` | error | fix the file, `anneal toolchain status` |
| `toolchain_missing` | error | `nix develop`; else `anneal toolchain sync --apply --provision --only NAME` with an exact repo pin, or `anneal toolchain add PRESET <VERSION>` + `provision --apply` |
| `toolchain_entry_invalid` / `pinned_tools_missing` / `local_root_unusable` | error | `anneal toolchain add PRESET VERSION` (or `pin` for custom tools) |
| `platform_uncovered` | error | `anneal toolchain add PRESET VERSION --platforms <known + host>` |
| `version_mismatch` / `version_hints_conflict` | warning | align repo file and provider |
| `host_toolchain_trusted` | warning | replace explicit host opt-in with Nix or pins |
| `toolchain_not_provisioned` | info | `anneal toolchain provision --apply NAME` |

## Results

`doctor` = `anneal doctor --json` exit / issues / next steps;
`codes` = `anneal toolchain doctor --json` codes (baseline has no such command);
`verify` = `anneal verify --full` exit.

| scenario | before doctor | after doctor | after codes | first plan step | verify |
| --- | --- | --- | --- | --- | --- |
| no provider, `rust-toolchain.toml` 1.85.0 | 0 / 0 / 2 | 0 / 0 / 4 | `toolchain_missing` | `anneal toolchain sync --apply --provision --only rust` | 2 |
| manifest path missing | 0 / 0 / 2 | **1 / 1 / 6** | `manifest_unreadable`, `toolchain_missing` | `unset ANNEAL_TOOLCHAIN_MANIFEST` | 2 |
| manifest bad JSON | 0 / 0 / 2 | **1 / 1 / 6** | `manifest_invalid`, `toolchain_missing` | same | 2 |
| manifest without `read_only_roots` | 0 / 0 / 2 | **1 / 2 / 5** | `manifest_entry_invalid`, `manifest_tools_missing` | same | 2 |
| manifest with garbage-collected store paths | 0 / 0 / 2 | **1 / 4 / 5** | `manifest_tool_missing` ×3, `manifest_tools_missing` | same | 2 |
| invalid `anneal.toml` | 2 / – / – | 2 / – / – | `anneal_toml_invalid`, `toolchain_missing` | `anneal toolchain status` | 2 |
| pin without host platform | 0 / 0 / 2 | 0 / 0 / 4 | `platform_uncovered` | `anneal toolchain add rust 1.85.0 --platforms macos-aarch64` (unknown `plan9-mips` dropped) | 2 |
| real Nix manifest | 0 / 0 / 2 | 0 / 0 / 2 | – (ready) | `anneal verify --full` | **0** |
| real manifest, repo pins rust 1.0.0 | 0 / 0 / 2 | 0 / 0 / 4 | `version_mismatch` (Nix supplies 1.95.0) | `align rust: repository files request 1.0.0, flake.nix supplies 1.95.0; …` (`manual_edit`) | **0** |

Before this change every broken-manifest scenario reported `ok: true` with no
issue from `anneal doctor` while `anneal verify` failed; afterwards each gets a
stable code, an exit-1 doctor and a concrete first step. The provisioned
scenarios confirm diagnostics do not regress a working setup.

## Safety

- `anneal toolchain doctor` and `anneal doctor` made no workspace writes
  (asserted by byte snapshot in `tests/field_toolchain.rs`), no network calls,
  and executed no discovered tool; versions come from path names only.
- Host trust is never enabled and never in `plan`; it is shown only as
  `local_only_host_trust`, last, for `toolchain_missing`.
- Steps that write (`writes_anneal_toml`, `downloads_verified`) are existing
  opt-in `--apply` commands that pin official SHA-256 checksums.

## Integration and limits

- Invalid `anneal.toml` still stops `anneal doctor` at configuration loading
  with exit 2. The error now points to `anneal toolchain doctor`, which can
  explain the invalid file. Missing-provider errors during verification also
  suggest this command.

## Live provisioning

In a separate online trial, both [macOS arm64](field-toolchain-macos.json)
and [Linux arm64](field-toolchain-linux.json) started with a fresh workspace,
an empty toolchain cache and no Nix manifest or host provider. The first
diagnosis reported `toolchain_missing`. We added the Node 22.14.0 preset for
the current platform, fetched the official checksum list, provisioned the
SHA-256-verified archive and repeated the diagnosis. Both reported zero
diagnostics. Two full runs on each platform executed the assertion that
the running Node version equaled the requested version. This covers one
official preset, using a macOS release and a Linux debug build. The
temporary workspace, pins and cache were removed at the end.

```sh
python3 -B scripts/field-toolchain/provision.py --anneal target/debug/anneal --out /tmp/provision.json
```

## Offline replay

Repeat with `nix develop --command bash scripts/field-toolchain/run.sh target/field/before/anneal target/field/after/anneal`.
Tests: `nix develop --command cargo test --offline --locked -p anneal-cli --test field_toolchain`.
