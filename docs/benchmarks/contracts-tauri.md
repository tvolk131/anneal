# Tauri-Style Rust → Generated TypeScript Contract Integration

This study ships and verifies a real Rust → generated TypeScript contract
pipeline for a Tauri-style application in [`examples/contracts-tauri`](../../examples/contracts-tauri):

```text
//upstream:tauri_api_cmd   (http_file: digest-pinned tauri-apps/tauri@tauri-v2.13.1 cmd.rs)
         │
         ▼  (data -> src-tauri/upstream/cmd.rs)
//src-tauri:backend        (cargo_workspace: serde + serde_json + ts-rs 12.0.1)
         │  [bin:export-ts]
         ▼
//src-tauri:ts_bindings    (genrule via macros.bzl -> tauri-contract.ts)  ← early-cutoff boundary
         │
         ▼  (data -> web/src/generated/tauri-contract.ts)
//web:web                  (pnpm_workspace: TypeScript 5.9.3 `tsc --noEmit` + `node --test`)
```

No generated files are committed to Git. Both `src-tauri/upstream/cmd.rs` and
`web/src/generated/tauri-contract.ts` are Git-ignored, routed directly into
managed sandboxes via `data`, and materialized on demand for editors and native
tools through `[[materialize]]` (`anneal setup`).

## What Is Real vs Simulated

| Layer | Status | Details |
| --- | --- | --- |
| Upstream Tauri command/model slice | **Real (digest-pinned)** | `http_file` fetches `examples/api/src-tauri/src/cmd.rs` from `tauri-apps/tauri` tag `tauri-v2.13.1` (commit `e8a798648533627cda58889c09ec970a47e56dc8`, SHA-256 `f07a3f74c18507f25ea565b5566bd9a47582b6459da767e6dabbf20dc5ce8b6e`). `src-tauri/src/lib.rs` embeds it with `include_str!("../upstream/cmd.rs")` and asserts the anchored structs and `#[command]` symbols in unit tests. |
| Rust backend & TS generator | **Real** | Standalone `cargo_workspace` (`//src-tauri:backend`) with locked crates.io dependencies (`serde 1.0.230`, `serde_json 1.0.157`, `ts-rs 12.0.1`). The compiled `export-ts` binary calls `ts_rs::TS::decl(&Config::default())` to emit TypeScript declarations, `TauriCommandMap`/`TauriInvoke` types, and runtime field guards derived from the Rust structs. |
| TypeScript typecheck & consumer | **Real** | `pnpm_workspace` (`//web:web`) with locked `typescript@5.9.3` and `@types/node@22.9.4` (SHA-512 SRI hashes in `pnpm-lock.yaml`). Runs real strict `tsc --noEmit` (`typecheck`) and real `node --test src/client.test.ts` (5 semantic consumer tests modeled after upstream `Communication.svelte` and `Asset.svelte`). |
| Desktop runtime / WebView GUI | **Simulated / headless** | Does **not** link `tauri`, `wry`, `tao`, or WebKit, and does **not** launch a desktop window or OS webview. `src-tauri/src/commands.rs` mirrors `log_operation` (`CommandScope` allow/deny), `perform_request`, and `asset_media` over a headless `serde_json` dispatcher, and `web/src/client.test.ts` exercises an in-memory `TauriInvoke` bridge. |

## Method

[`scripts/contracts-tauri/run.py`](../../scripts/contracts-tauri/run.py) copies
`examples/contracts-tauri` into a disposable Git checkout under
`target/contracts/tauri` with a cold `ANNEAL_STORE_DIR` and isolated scratch
`HOME`, `CARGO_HOME`, `CARGO_TARGET_DIR`, and pnpm store (no host writes, no
Docker, no global installs, no main-repo Git mutations). It runs
`target/field/after/anneal` (with sibling `anneal-rustc-wrapper`) inside the
pinned `nix develop` shell (Darwin arm64, `rustc 1.95.0`, `node v22.22.3`,
`pnpm 11.1.2`) across five phases:

1. **clean**: `anneal verify --full --json --explain`, `anneal setup --check`
   (missing → exit 1), `anneal setup`, `anneal setup --check` (fresh → exit 0),
   `anneal owners`, read-only permission verification, and native parity
   (`cargo test --locked`, `pnpm run typecheck`, `pnpm test`).
2. **cutoff**: Internal Rust body edit in `src-tauri/src/commands.rs`
   (`format_audit_entry` log prefix `[audit]` → `[audit-v2]`) leaving
   `contract.rs` and the emitted TypeScript bytes unchanged. Verifies that
   `//src-tauri:backend` and `//src-tauri:ts_bindings` re-execute while both
   `//web:web typecheck` and `//web:web test` hit local cache, and that
   `anneal setup --check` remains fresh (`0`) with the exact clean SHA-256.
3. **compatible**: Additive optional field `trace_id: Option<String>` with
   `#[serde(default, skip_serializing_if = "Option::is_none")]` and
   `#[ts(optional)]` on `ApiResponse`. Verifies codegen + typecheck + consumer
   tests re-run and pass, `setup --check` detects `STALE` drift, `setup`
   materializes `trace_id?: string`, and native `tsc`/`node --test` pass.
4. **breaking**: Incompatible rename + retype on `RequestBody` (`id: i32` →
   `request_id: String`, with Rust callers updated so the backend stays green).
   Verifies that `//src-tauri:backend` (6/6 tests) and `//src-tauri:ts_bindings`
   succeed while **only** `//web:web` fails (`typecheck` exits `2`, semantic
   `test` fails 1/5 cases), `setup --check` flags `STALE`, and native
   `cargo run --bin export-ts` + `tsc --noEmit` + `node --test` fail with
   matching exit code `2` and TypeScript diagnostics `TS2339` / `TS2353`.
5. **repair**: Keeps the breaking Rust edit and migrates `web/src/client.ts`
   and `web/src/client.test.ts` to `request_id: string`. Verifies that all
   Rust backend and `ts_bindings` actions hit local cache while only
   `//web:web` `typecheck` and `test` re-execute and pass, `setup` materializes
   the new bindings (matching native `export-ts` byte-for-byte), and native
   `cargo test`, `tsc --noEmit`, and `node --test` all pass.

## Results (Darwin arm64, rustc 1.95.0, Node 22.22.3, pnpm 11.1.2, TypeScript 5.9.3)

Sanitized raw evidence is recorded in
[`contracts-tauri.jsonl`](contracts-tauri.jsonl) (no host paths, usernames, or
raw unsanitized logs).

| Phase | Mode | Verify exit | Wall ms | Executed / Local hits | Rust unit | Web `typecheck` | Web `test` | `setup --check` before | `setup` / check after | Materialized TS SHA-256 | Scratch MB |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `clean` | full | 0 | 16089 | 55 / 0 | 6/6 (`none`) | `ok` (`none`) | 5/5 (`none`) | 1 (`STALE`/missing) | 0 / 0 | `8cf2ad0032` | 351.91 |
| `cutoff` | affected | 0 | 12531 | 7 / 48 | 6/6 (`none`) | `ok` (**`local`**) | 5/5 (**`local`**) | 0 (`fresh`) | - / - | `8cf2ad0032` | 468.74 |
| `compatible` | affected | 0 | 8032 | 8 / 47 | 6/6 (`none`) | `ok` (`none`) | 5/5 (`none`) | 1 (`STALE`) | 0 / 0 | `b264f69136` | 473.28 |
| `breaking` | affected | 1 | 6536 | 8 / 47 | 6/6 (`none`) | `action_failed` (exit `2`) | `test_failed` (4/5) | 1 (`STALE`) | - / - † | `b264f69136` † | 488.84 |
| `repair` | affected | 0 | 2508 | 2 / 53 | 6/6 (**`local`**) | `ok` (`none`) | 5/5 (`none`) | 1 (`STALE`) | 0 / 0 | `b72b6904b7` | 498.80 |

† During `breaking`, `anneal setup` is intentionally not run in the working
checkout so the ignored file remains at the prior (`compatible`) bytes and
`setup --check` continues to flag `STALE` until `repair` succeeds.

### Native Parity & Ignored Materialization

| Phase | Native `cargo test` | Native `tsc --noEmit` | Native `tsc` codes | Native `node --test` | Parity check |
| --- | --- | --- | --- | --- | --- |
| `clean` | exit 0 (9191 ms) | exit 0 (1412 ms) | none | exit 0 (613 ms) | Matches Anneal pass; materialized `src-tauri/upstream/cmd.rs` matches pinned SHA-256 `f07a3f74c185...`; `web/src/generated/tauri-contract.ts` is read-only (`0444`) and owned by `//src-tauri:ts_bindings`. |
| `compatible` | - | exit 0 (3830 ms) | none | exit 0 (1285 ms) | Matches Anneal pass against regenerated `trace_id?: string` contract. |
| `breaking` | - | exit 2 (1880 ms) | `TS2339`, `TS2353` | exit 1 (838 ms) | Matches Anneal `typecheck` exit `2` and `test` failure; native `cargo run --bin export-ts` produced SHA-256 `b72b6904b74f2edf...`, identical to Anneal's `//src-tauri:ts_bindings` output materialized in `repair`. |
| `repair` | exit 0 (1116 ms) | exit 0 (3048 ms) | none | exit 0 (936 ms) | Matches Anneal pass on migrated `request_id: string` contract. |

### Key Findings

1. **Downstream early cutoff across Rust → TypeScript (`cutoff`).** Editing
   internal Rust handler logic in `src-tauri/src/commands.rs` rebuilt and
   re-tested `//src-tauri:backend` and re-ran `genrule //src-tauri:ts_bindings`,
   which produced byte-identical TypeScript (`8cf2ad0032`). Both
   `pnpm_workspace build //web:web typecheck` (`tsc --noEmit`) and
   `pnpm_workspace test //web:web test` (`node --test`) were `local` cache hits,
   and `anneal setup --check` stayed `0` (`fresh`).
2. **Scoped failure isolation & fast frontend repair (`breaking` → `repair`).**
   Renaming/retyping `RequestBody.id` to `request_id: String` kept all 6 Rust
   tests and `ts_bindings` green while isolating failures strictly to
   `//web:web` (`typecheck` exit 2, plus `test_failed` on
   `submitItem invokes perform_request with typed RequestBody` with
   `ERR_TEST_FAILURE`). Migrating only `web/src/client.ts` and
   `web/src/client.test.ts` hit local cache on all 53 upstream/backend/codegen
   actions and verified in 2.5 s (2 actions executed).
3. **Byte-for-byte native codegen parity.** Native
   `cargo run --locked --quiet --bin export-ts` emitted the exact same SHA-256
   (`b72b6904b74f2edf6fa2e72d71bdd8134c9d57c3488d2c7c884a93c00b84a025`) as
   Anneal's sealed `genrule //src-tauri:ts_bindings`.
4. **Compiler diagnostics.** The original macOS run captured pnpm's
   stderr banner and lost the TypeScript errors on stdout. The integrated
   CLI retains both streams within the failure output limit and ignores
   package manager command echoes when parsing diagnostic locations.
   The [Linux arm64 rerun](contracts-tauri-linux.jsonl) passed all five
   managed phases and reported `TS2339` and `TS2353` in `web/src/client.ts`.
   The native parity comparison ran on macOS.
5. **Scratch budget.** Peak scratch footprint (including disposable Git repo,
   cold Anneal store, and native Cargo/pnpm parity caches) was **498.8 MB**,
   well under the 1.4 GiB cap, and is automatically removed on exit.

## Reproduce

```sh
# 1. Opt-in full live verification + native parity (uses target/contracts/tauri scratch, auto-cleaned)
nix develop --command python3 scripts/contracts-tauri/run.py \
  --anneal target/debug/anneal \
  --out target/contracts-tauri-replay.jsonl

# 2. Offline evidence replay (no Anneal binary, no network)
nix develop --command python3 scripts/contracts-tauri/run.py \
  --replay docs/benchmarks/contracts-tauri.jsonl

# 3. Offline unit tests (edit sites, digest pin, sanitization, tamper rejection)
nix develop --command python3 -m unittest discover \
  -s scripts/contracts-tauri -p 'test_*.py' -v
```
