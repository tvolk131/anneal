load("//:macros.bzl", "rust_ts_types")

cargo_workspace(
    name = "api",
    data = {"//config:app_config": "crates/core/generated/app.json"},
)

rust_ts_types(
    name = "ts_types",
    workspace = "//api:api",
    bin = "ts-export",
    out = "api-types.ts",
)
