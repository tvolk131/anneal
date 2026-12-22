# anneal-contracts

Starlark macros for generated contracts: OpenAPI, Rust exporters and
TypeScript, PostgreSQL, Protobuf, GraphQL, Wasm, UniFFI, PyO3 and Helm.
Full guide: `docs/standard-contracts.md` in the Anneal repository.

This directory is a vendored copy. Update it with
`python3 scripts/next-stdlib/vendor.py <workspace>` from an Anneal checkout;
the `vendored` test fails if a file here is edited by hand.

| File | Producers (declare outputs only) | Consumer checks (own their routes) |
| --- | --- | --- |
| `core.bzl` | `json_contract`, `file_projection`, `node_tool`, `cargo_vendor`, `generator` | `py_unittest`, `node_test`, `ts_typecheck`, `contract_test`, `routes` |
| `openapi.bzl` | `openapi_spec`, `openapi_spec_workspace`, `openapi_typescript`, `openapi_hey_api` | `openapi_compat_test` |
| `rust.bzl` | `rust_codegen`, `rust_ts_bindings`, `wasm_bindgen`, `cargo_wasm32`, `uniffi_bindings`, `python_extension` | |
| `postgres.bzl` | `pg_schema`, `pg_bindings` | `pg_database` (service), `pg_env` |
| `protobuf.bzl` | `protoc` | |
| `graphql.bzl` | `graphql_schema` | `graphql_operations_test` |
| `deploy.bzl` | `helm_template`, `k8s_contract` | |

A producer never takes a consumer, a consumer path or a `data` route. A
consumer routes producer outputs into its own sandbox:

```python
load("//third_party/anneal_contracts:core.bzl", "ts_typecheck")

ts_typecheck(
    name = "typecheck",
    srcs = ["tsconfig.json", "src/orders.ts"],
    node_modules = "//tools:npm[env]",
    inputs = {"//api:ts": "src/generated/orders-api.ts"},
)
```
