# Developing

This polyglot workspace has a Nickel configuration (`config/`), a Rust
Cargo workspace (`api/`) and a pnpm workspace (`web/`). Rust and the web
packages read generated copies of the configuration, and the web client
imports TypeScript types exported from Rust.

| Command | What it does |
| --- | --- |
| `tools/check.sh` | Everything CI runs: generate inputs, config check, `cargo test`, web tests, release archive, release smoke check |
| `tools/gen.sh` | Regenerate the ignored inputs (`app.json` copies, `api-types.ts`) |
| `tools/release.sh` | Build `dist/polyglot-release.tar.gz` |
| `tools/smoke.sh` | Release smoke check of the archive |

You can also run the native tools directly after `tools/gen.sh`, e.g.
`cargo test --offline --manifest-path api/Cargo.toml` or
`(cd web && pnpm run test)`. Work offline: every dependency is local.
