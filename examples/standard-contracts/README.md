# Standard contracts examples

Three workspaces built from the vendored contract library
(`third_party/anneal_contracts`, from `stdlib/contracts/`; guide:
[docs/standard-contracts.md](../../docs/standard-contracts.md)). In every
example the producers declare outputs only, and each consumer routes them
to its own path.

| Example | Producer | Consumers (and where each puts the output) |
| --- | --- | --- |
| `openapi-npm` | `//api:openapi` (Python app → canonical OpenAPI), `//api:ts` (openapi-typescript) | `//web:typecheck` → `src/generated/orders-api.ts`; `//admin:typecheck` → `lib/api.ts`; `//pyclient:contract_test` → `spec/openapi.json`; `//api:compat` gate vs `released/openapi.json` |
| `rust-ts` | `//core:ts` (ts-rs exporter binary from `cargo_workspace`) | `//web:typecheck` → `src/generated/tasks.ts`; `//desktop:typecheck` → `bindings/tasks.ts` |
| `postgres` | `//db:schema` (migrations + named queries → catalog JSON), `//db:py`, `//db:ts` | `//billing:unit` → `db_types.py`; `//dashboard:typecheck` → `src/db.ts`; `//billing:live_fresh` / `live_upgrade` against `//db:fresh` / `//db:upgrade` services |

Run one example (the Nix shell supplies the toolchains; `postgres` needs the
services shell for the `postgres` toolchain):

```sh
nix develop .#services
cd examples/standard-contracts/postgres
anneal verify --full
```

To run all three through the cold, warm, cutoff, break and recovery steps:

```sh
nix develop .#services --command python3 -B scripts/next-stdlib/run.py
```

Results: [docs/benchmarks/next-stdlib.md](../../docs/benchmarks/next-stdlib.md).

Each example's `third_party/anneal_contracts/` is a vendored copy. Refresh it
with `python3 scripts/next-stdlib/vendor.py examples/standard-contracts/<name>`.
The `//third_party/anneal_contracts:vendored` test fails if a vendored file
is edited by hand.
