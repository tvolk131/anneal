# Anneal Polyglot Showcase

A self-contained, zero-network polyglot monorepo demonstrating Anneal across
**Nickel → Rust (`cargo_workspace`) → generated TypeScript (`rust_ts_types` macro) → multi-package `pnpm_workspace` → `tar_pkg` + `command_test`**.

## Dependency Graph

```text
//config:app_config  (nickel_eval: schema.ncl + app.ncl -> app.json)
    │
    ├────────────────────────────────────┐
    ▼                                    ▼
//api:api  (cargo_workspace)        //web:web  (multi-package pnpm_workspace)
  crates/core + crates/server            packages/client (@polyglot/client)
    │  [bin:ts-export]                   packages/app    (@polyglot/app)
    ▼                                    ▲
//api:ts_types  (rust_ts_types .bzl) ────┘  ← early-cutoff boundary
    │
    ▼
//release:bundle  (tar_pkg: bin/api-server + share/web/ + etc/app.json + types/api-types.ts)
    │
    ▼
//release:smoke   (command_test)
```

## Key Patterns Demonstrated

1. **Single source of truth in Nickel (`config/`):** `schema.ncl` + `app.ncl`
   evaluate to `app.json`, routed via `data` dicts into both Rust
   (`crates/core/generated/app.json`) and TypeScript
   (`packages/app/generated/app-config.json`).
2. **Buck2-style output subtargets (`//api:api[bin:ts-export]`):** Downstream
   targets select specific binaries or build scripts without leaking Cargo's
   `target/{debug,release}/` layout or `.rlib` intermediates.
3. **User-space `.bzl` macros (`macros.bzl`):** `rust_ts_types` executes
   `./ts-export > $(OUTS)` directly (staged executable by Anneal) and
   `json_check_test` wraps `command_test` — no custom Rust rule required.
4. **Automatic early cutoff:** Editing Rust code that does not change the
   emitted `api-types.ts` digest lets `//web:web` hit cache without rebuilding
   or re-testing.
5. **Native-tool preservation (`anneal materialize`):** Materialize generated
   files into `api/` or `web/` so `cargo`, `rust-analyzer`, `pnpm`, and Node
   work natively without knowing about Anneal.
6. **Reproducible release archive (`release/`):** `tar_pkg` remaps upstream
   files and trees into a clean FHS-style `.tar.gz` (`bin/`, `share/web/`,
   `etc/`, `types/`), preserving executable permissions on `bin/api-server`.

## Walkthrough

From the repository root (under `nix develop` or with `--host-toolchains`):

```bash
# 1. Build the entire workspace (or just //release:bundle)
anneal --workspace-root examples/polyglot build //...

# 2. Run every test across Nickel, Rust (unit/doc/integration), Node, and release smoke
anneal --workspace-root examples/polyglot test //...

# 3. Run the compiled Rust service binary directly via subtarget selection
anneal --workspace-root examples/polyglot run '//api:api[bin:api-server]' -- --health

# 4. Keep //api:api (and its dependents) warm/incremental even on a clean tree
anneal --workspace-root examples/polyglot build //release:bundle --incremental //api:api

# 5. Explain every dependency path from the release bundle to the Nickel config
anneal --workspace-root examples/polyglot why --all //release:bundle //config:app_config

# 6. Materialize generated files for IDE / native tooling (and clean up afterward)
anneal --workspace-root examples/polyglot materialize //web:web
anneal --workspace-root examples/polyglot materialize --check //web:web
anneal --workspace-root examples/polyglot materialize --clean //web:web
```
