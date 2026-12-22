# Tauri-style Rust → Generated TypeScript Contract Example

A self-contained polyglot workspace demonstrating a **Tauri-style Rust command backend → `ts-rs`-generated TypeScript bindings → real `tsc --noEmit` typecheck and Node semantic consumer**, built and verified by Anneal.

## Dependency Graph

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
`web/src/generated/tauri-contract.ts` are Git-ignored and routed into managed
sandboxes by Anneal `data` mappings.

## What Is Real vs Simulated

- **Real:**
  - Digest-pinned upstream slice from `tauri-apps/tauri` tag `tauri-v2.13.1`
    (`examples/api/src-tauri/src/cmd.rs`, commit `e8a798648533627cda58889c09ec970a47e56dc8`,
    SHA-256 `f07a3f74c18507f25ea565b5566bd9a47582b6459da767e6dabbf20dc5ce8b6e`),
    fetched via Anneal's fixed-output `http_file` rule and verified at compile/test time
    by `src-tauri/src/lib.rs`.
  - Real Rust crate (`//src-tauri:backend`) compiled via `cargo_workspace` with locked
    crates.io dependencies (`serde`, `serde_json`, `ts-rs 12.0.1`).
  - Real `ts-rs` code generation (`export-ts` calling `ts_rs::TS::decl`) producing
    TypeScript types, a typed `TauriCommandMap` / `TauriInvoke` interface, and runtime
    payload validators derived from the Rust structs.
  - Real TypeScript compiler (`typescript@5.9.3` `tsc --noEmit` in strict mode) and
    real `node --test` semantic consumer tests (`//web:web`).
  - Ignored worktree materialization (`anneal setup`, `anneal setup --check`,
    `anneal owners`) for native Cargo, rust-analyzer, and TypeScript editor tooling.
- **Simulated / Headless (no GUI claimed):**
  - This workspace does **not** link `tauri` / `wry` / `tao` / WebKit, open a desktop
    window, or exercise OS webview IPC.
  - `src-tauri/src/commands.rs` mirrors the upstream `log_operation` (`CommandScope`),
    `perform_request`, and `asset_media` semantics as headless Rust functions and a
    `serde_json` IPC dispatcher, and `web/src/client.test.ts` runs against an in-memory
    `TauriInvoke` bridge.

## Commands

Run from the repository root inside `nix develop`:

```sh
anneal --workspace-root examples/contracts-tauri verify --full
anneal --workspace-root examples/contracts-tauri setup
anneal --workspace-root examples/contracts-tauri setup --check
anneal --workspace-root examples/contracts-tauri owners web/src/generated/tauri-contract.ts
```

For the full 5-phase contract lifecycle benchmark (clean, internal edit with
downstream cutoff, compatible addition, breaking contract change, consumer
repair, plus ignored materialization and native tool parity), see
[`scripts/contracts-tauri/run.py`](../../scripts/contracts-tauri/run.py) and
[`docs/benchmarks/contracts-tauri.md`](../../docs/benchmarks/contracts-tauri.md).
