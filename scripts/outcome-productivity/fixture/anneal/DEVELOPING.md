# Developing

This polyglot workspace has a Nickel configuration (`config/`), a Rust
Cargo workspace (`api/`) and a pnpm workspace (`web/`). Rust and the web
packages read generated copies of the configuration, and the web client
imports TypeScript types exported from Rust.

The workspace is built and tested with Anneal. `BUILD` files declare the
targets (see `README.md` for the dependency graph and `macros.bzl`).

| Command | What it does |
| --- | --- |
| `anneal test //...` | Everything CI runs: config check, Rust unit/doc/integration tests, web tests, release bundle and release smoke test |
| `anneal verify` | Check, test and build targets affected by your edits |
| `anneal build //release:bundle` | Build the release archive (`--out FILE` exports it) |
| `anneal setup` | Prepare the ignored generated inputs if you want to run `cargo` or `pnpm` directly |

`anneal --help` and `anneal guide` document the rest. Native tools
(`cargo`, `node`, `pnpm`, `nickel`) are also on `PATH`. Work offline: every
dependency is local.
