# Standard contracts library

`stdlib/contracts/` is a Starlark macro library for the generated-contract
patterns in `examples/contracts-*`: OpenAPI to npm TypeScript, Rust exporters
to TypeScript, PostgreSQL migrations to typed bindings, Protobuf, GraphQL,
Wasm, UniFFI, PyO3 extensions and Helm. You copy it into a workspace and load
it with Anneal's existing loader. It needs no Rust changes and no new rules.
Every macro expands to built-in rules (`genrule`, `command_test`, `service`,
`http_file`, `python_workspace`).

Three running examples use it: `examples/standard-contracts/openapi-npm`,
`rust-ts` and `postgres`. Each shows several consumers of one producer,
unchanged-output cutoff, a break, and recovery. Measured results are in
[benchmarks/next-stdlib.md](benchmarks/next-stdlib.md).

## The rule: producers declare outputs, consumers own routes

A producer macro declares what it emits and nothing else. None of them takes
a consumer label, a consumer path or a `data` route. A consumer decides which
producer outputs it reads and where each one appears in its own sandbox:

```python
# api/BUILD.anneal: the producer knows nothing about its readers.
openapi_spec(name = "openapi", srcs = SRCS, app = "orders_api.app:spec", drop = ["/info/version"])
openapi_typescript(name = "ts", spec = "//api:openapi", node_modules = "//tools:npm[env]")

# web/BUILD.anneal: the consumer picks the path it wants.
ts_typecheck(
    name = "typecheck",
    srcs = ["tsconfig.json", "src/orders.ts"],
    node_modules = "//tools:npm[env]",
    inputs = {"//api:ts": "src/generated/orders-api.ts"},
)
```

To add a consumer, you add a target in the consumer's own package; the
producer's BUILD file is untouched. Tests enforce this rule in three ways:

- **Producer signatures:** no producer macro has a consumer-shaped parameter
  (`data`, `inputs`, `dest`, `consumers`, …).
- **Example graphs:** in every example, no producer's attributes mention a
  consumer's label or a consumer-chosen path.
- **Real loader:** for each consumer, `anneal deps --json` reports
  generated inputs with the destination that consumer chose.

## Adopting it

1. **Vendor** the library and its helper scripts into your workspace.
   [External libraries](libraries.md) can distribute the Starlark modules
   independently. The macros still refer to helper targets defined in the
   consuming workspace. Vendoring supplies both parts in one step.

   ```sh
   python3 scripts/next-stdlib/vendor.py path/to/workspace
   # optional: --dest build/contracts   (default third_party/anneal_contracts)
   ```

   This writes `third_party/anneal_contracts/`. The copy contains the `.bzl`
   files, the helper scripts in `tools/`, a generated `location.bzl` that
   records the package, and `VENDOR.json`, which pins the version and each
   file's SHA-256. Commit the directory. It is plain source, readable and
   reviewable like any other file.

2. **Load** what you need:

   ```python
   load("//third_party/anneal_contracts:openapi.bzl", "openapi_spec", "openapi_typescript")
   load("//third_party/anneal_contracts:core.bzl", "ts_typecheck", "py_unittest")
   ```

3. **Verify** as usual: `anneal verify --full`. The vendored package
   includes `//third_party/anneal_contracts:vendored`, a cached
   `command_test` that checks every vendored file against `VENDOR.json`.
   Hand edits therefore fail verification instead of drifting silently. It
   also routes every helper `filegroup`, so `verify --full` reports
   `complete: true`.

Updating: rerun `vendor.py`. It rewrites changed files and removes files that
the previous lock listed but the library no longer ships. It never deletes
files it did not write. `vendor.py WS --check` compares a copy with this
checkout. `vendor.py WS --verify` checks a copy against its own lock and needs
no checkout.

Toolchains come from `[toolchains]` in `anneal.toml` (the repository's Nix
manifest in these examples). The PostgreSQL macros need the `postgres`
toolchain: run inside `nix develop .#services`.

## Macro reference

Generators default to `deterministic = True`. When an edit leaves a
generator's output bytes unchanged, Anneal stops there (early cutoff). Pass
`deterministic = False` while you are still proving a generator
reproducible. Consumer checks are cached unless they use `services`.

### `core.bzl`

| Macro | Kind | What it does |
| --- | --- | --- |
| `generator(name, cmd, outs, out_dirs, srcs, deps, tools, toolchains, env)` | producer | Sealed `genrule` with a `set -eu` command; `tools` stages helper scripts under `_anneal_contracts/`. |
| `json_contract(name, src, keep, drop, path, out)` | producer | Canonical JSON (sorted keys) with optional JSON Pointer `keep`/`drop` projection; an explicit cutoff boundary. |
| `file_projection(name, src, path, out)` | producer | Publishes one file out of a directory output, such as `pkg/app.d.ts` out of a wasm-bindgen package. |
| `node_tool(name, node_modules, script, args, outs, out_dirs, deps)` | producer | Runs a Node CLI from a locked `npm_workspace` installation (`//tools:npm[env]`). |
| `cargo_vendor(name, package, crates)` | producer | SHA-256-pinned `http_file` per crate, plus an offline `vendor/` tree. |
| `contract_test(name, cmd, srcs, inputs, tools, toolchains, services)` | consumer | `command_test` whose `inputs` is the consumer's own `{label: path}` map. |
| `py_unittest(name, srcs, inputs, modules, prelude, toolchains, services)` | consumer | `python3 -m unittest` over `test_*.py` in `srcs`. |
| `node_test(name, srcs, inputs, node_modules, files)` | consumer | `node --test`. |
| `ts_typecheck(name, srcs, node_modules, inputs, tsconfig)` | consumer | Strict `tsc --noEmit -p tsconfig.json` with routed inputs. |
| `routes(*maps)` | helper | Merges route maps. Fails if one label goes to two paths or two labels claim one path. |

### `openapi.bzl`

| Macro | Kind | What it does |
| --- | --- | --- |
| `openapi_spec(name, srcs, app, drop, python_path, out)` | producer | Imports `module:attr` (a dict, a function, or an object with `.openapi()`, such as FastAPI) on the `python` toolchain and writes canonical JSON. `drop = ["/info/version"]` keeps version bumps from regenerating clients. |
| `openapi_spec_workspace(name, srcs, app, test, out)` | producer | The same export through a locked `python_workspace` (uv.lock), for apps with third-party imports. |
| `openapi_typescript(name, spec, node_modules, out, args)` | producer | `openapi-typescript` types from the spec. |
| `openapi_hey_api(name, spec, node_modules, out_dir, plugins, script)` | producer | A `@hey-api/openapi-ts` client directory. |
| `openapi_compat_test(name, spec, baseline, allow)` | consumer | Compares the spec with a released baseline (a file or a label). Breaking changes fail with stable finding ids, such as `response-property-removed:GET /orders 200 body[].total_cents`: removed operations, parameters or response properties; newly required inputs; changed types. To accept an intentional break, add its id to `allow`. |

### `rust.bzl`

| Macro | Kind | What it does |
| --- | --- | --- |
| `rust_codegen(name, crate, bin, out, out_dir, args, env)` | producer | Selects only `crate[bin:bin]` and runs it. Stdout goes to `out`, or the binary writes to `{out}`/`{out_dir}` placeholders. |
| `rust_ts_bindings(name, crate, bin, out)` | producer | `rust_codegen` for a ts-rs (or similar) exporter binary that prints TypeScript. |
| `uniffi_bindings(name, lib, bindgen, crate_name, language, out_dir)` | producer | Swift/Kotlin/Python bindings from a cdylib. |
| `python_extension(name, lib, module, package, package_dir, out_dir)` | producer | Stages a cdylib as an importable extension module, plus a SHA-256 receipt. |
| `cargo_wasm32(name, srcs, vendor, out, lib_name, profile)` / `wasm_bindgen(name, wasm, target, out_dir)` | producer | Offline wasm32 build from a `cargo_vendor` tree, then `wasm-bindgen`. |

### `postgres.bzl`

| Macro | Kind | What it does |
| --- | --- | --- |
| `pg_schema(name, migrations, queries, out)` | producer | Applies the migrations in order to a throwaway cluster (`initdb` plus `postgres --single`: no socket, no network). It `PREPARE`s every `-- name: x` query and writes the catalog (tables, enums, query params and result columns) as canonical JSON. Comment and formatting edits give identical bytes. SQL errors fail with PostgreSQL's message. |
| `pg_bindings(name, schema, lang, out)` | producer | `python` (frozen dataclasses, `Literal` enums, a `QUERIES` table) or `typescript` (row interfaces, query param and row types, typed with node-postgres conventions). |
| `pg_database(name, migrations, seed, seed_after)` | service | A private PostgreSQL service with migrations recorded in `schema_migrations`. `seed_after = N` runs the first N migrations, then the seed, then the rest: an upgrade test on production-shaped rows. |
| `pg_env(service_label)` | helper | Shell that exports `PGHOST`/`PGPORT`/`PGUSER`/`PGDATABASE` for a test's `prelude`. |

### `protobuf.bzl`, `graphql.bzl`, `deploy.bzl`

| Macro | Kind | What it does |
| --- | --- | --- |
| `protoc(name, src, protoc, include, python, descriptor)` | producer | A pinned `protoc` archive, giving a descriptor set and optional Python modules. |
| `graphql_schema(name, srcs, node_modules)` | producer | One canonical SDL file (graphql-js `lexicographicSortSchema`). |
| `graphql_operations_test(name, schema, documents, node_modules)` | consumer | Every operation document must validate against the schema. |
| `helm_template(name, chart, release, values, namespace, chart_path, set)` | producer | Offline `helm template`. |
| `k8s_contract(name, rendered, pyyaml)` | producer | Deployment-facing projection: workloads, images, ports, env var *names*, probes, mounts, services. Unrelated chart edits stop here. |

## Patterns the examples demonstrate

- **Multiple destinations:** `//api:ts` goes to `web/src/generated/orders-api.ts`
  and to `admin/lib/api.ts`. `//api:openapi` goes to `pyclient/spec/openapi.json`.
  `//core:ts` goes to `web/src/generated/tasks.ts` and `desktop/bindings/tasks.ts`.
  `//db:py` and `//db:ts` go to a Python package and a TypeScript dashboard.
- **Unchanged-output cutoff:** editing a handler body, a Rust internal, or a
  migration comment reruns only the producer. Its bytes match, so every
  consumer is a cache hit.
- **Break:** renaming a response field fails the web typecheck, the Python
  client and the compatibility gate, while the admin consumer (which never
  read the field) still passes. A Rust field rename fails only the web
  consumer. A migration that breaks a named query fails `pg_schema` with
  PostgreSQL's own error, and blocks the consumers. A new enum value fails
  the Python and TypeScript consumers that switch over it.
- **Recovery:** the fix reruns exactly the affected actions.

## Testing the library

| Command | What it checks | Needs |
| --- | --- | --- |
| `python3 -B -m unittest scripts/next-stdlib/test_stdlib.py` | Macro expansion (Starlark evaluated by `starlark_shim.py`), analysis errors, producer/consumer invariants, every helper tool, vendoring (check, verify, tamper, custom destination, stale files), library layout, Starlark portability. A live `pg_contract extract` runs when PostgreSQL binaries are available. | Python ≥ 3.9 only; offline |
| `python3 -B -m unittest scripts/next-stdlib/test_loader.py` | Every example target and a fixture calling every macro, evaluated by the real Anneal loader (`anneal deps --json`). Labels and consumer-chosen destinations must match the shim, and macro errors must surface through Anneal. | `target/debug/anneal`; offline |
| `nix develop .#services --command python3 -B scripts/next-stdlib/run.py` | The cold, warm, cutoff, break and recovery scenarios on scratch copies of the three examples. Writes `docs/benchmarks/next-stdlib.jsonl`. | Anneal binary, Nix toolchains, network for cold fetches |
| `python3 -B scripts/next-stdlib/glue.py` | Hand-written glue line counts, original examples vs the library. | nothing |

## Limits

- **Copy-in distribution:** Anneal has no `@repo` loads, so the library is
  copied in, not fetched. Updates are explicit `vendor.py` runs, and drift is
  caught by the `vendored` test.
- **No glob:** BUILD files have no `glob`, so migrations and sources are
  listed by hand (`MIGRATIONS = [...]`).
- **Coverage:** only the OpenAPI, Rust→TypeScript and PostgreSQL macros run
  end-to-end in examples. `protoc`, `graphql_*`, `helm_template`,
  `k8s_contract`, `uniffi_bindings`, `python_extension`, `wasm_bindgen`,
  `cargo_wasm32`, `cargo_vendor`, `openapi_hey_api` and
  `openapi_spec_workspace` are checked by the real loader and by unit tests
  of their helper scripts, but no running example builds them.
- **Python export:** `openapi_spec` imports the app on the plain `python`
  toolchain. Apps with third-party imports need `openapi_spec_workspace`
  (a locked `python_workspace`).
- **PostgreSQL:**
  - `pg_schema` reports query result columns as nullable, because PostgreSQL
    does not expose nullability for prepared statements.
  - Migrations are fed to `postgres --single -j`, so a migration with a blank
    line right after a `;` inside a dollar-quoted body can split early.
  - `pg_database` services, like every service-backed test, are never cached.
- **TypeScript:** consumers need a locked `npm_workspace` that provides
  `typescript` (`//tools:npm[env]`). The npm workspace needs a `scripts`
  entry, or `verify --full` reports it as unsupported.
- **Compatibility gate:** `openapi_compat_test` covers the common breaking
  changes in paths, operations, parameters, request bodies and JSON response
  schemas. It is not a full OpenAPI semantic diff. It resolves `$ref`,
  folds `allOf` and treats `anyOf`/`oneOf` with `null` as nullable, but it
  does not compare multi-variant unions, callbacks, links or security
  schemes.
