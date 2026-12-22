# Language and Ecosystem Recipes

Use `anneal rules <kind> --examples` for the live authoritative attribute schema of every built-in rule. The recipes below show idiomatic patterns for each supported ecosystem.

## Rust (`cargo_workspace`)

Cargo runs offline and locked (`--offline --locked`). Commit `Cargo.toml` and `Cargo.lock` (and optionally `vendor/`); crates.io archives are fetched by SHA-256 lockfile pin when `vendor/` is absent.

```python
cargo_workspace(
    name = "api",
    data = {"//config:app_config": "generated/app-config.json"},
    features = ["postgres"],
    native_libs = ["openssl"],
)
```

Common commands (quote bracketed selectors in shells):

```sh
anneal check //api:api
anneal build '//api:api[bin:server]'
anneal run //api:api --bin server -- --help
anneal test //api:api
anneal test '//api:api[test:unit:api-core]' --case parser::handles_empty
anneal test '//api:api[test:integration:api-server:health]'
```

- Use `rustfmt = True` and `clippy = True` to include lint checks with the corresponding toolchains. For a partial feature target where examples require other features, set `doctests = False` and retain another target that runs those examples.
- Exposes `[bins]`, `[libs]`, `[bin:<name>]`, `[lib:<crate>]`, `[check]`, and `[test:unit:<pkg>]` / `[test:bin:<pkg>:<bin>]` / `[test:integration:<pkg>:<test>]`.
- For pinned Git dependencies without `vendor/`, declare `git_sources` with `{url, sha256}` archive pins.
- Leave personal performance tuning (`incremental_tests`, `reuse_vendor`) in `.anneal/config.toml` or `~/.config/anneal/config.toml` rather than hardcoding it in `BUILD`.

## npm packages and generated clients

For a single package with a v2 or v3 `package-lock.json`, declare the npm scripts
that Anneal should run. For example, a generator can consume the schema
from the Python example below and write a client directory.

```python
npm_workspace(
    name = "client",
    data = {"//api:schema": "item.json"},
    scripts = {"generate": {"kind": "build", "output_dirs": ["client"]}},
)
```

In a separate application package, route the output with
`data = {"//codegen:client": "client"}` and declare
`scripts = {"test": {"kind": "test"}}`. Test the public decoder with a real
payload. Breaking an input type should fail this test on a clean checkout.

## JavaScript and TypeScript (`pnpm_workspace`)

`pnpm_workspace` separates frozen offline installation (with lifecycle scripts disabled) from explicitly declared build and test scripts. Commit `package.json`, `pnpm-lock.yaml`, and `pnpm-workspace.yaml` (if multi-package).

```python
pnpm_workspace(
    name = "web",
    data = {"//api:ts_types": "packages/client/generated/api-types.ts"},
    scripts = {
        "typecheck": {"kind": "build", "deterministic": True},
        "build": {"kind": "build", "output_dirs": ["dist"], "deterministic": True},
        "test": {"kind": "test"},
    },
)
```

- Every `build` script must declare `outputs` or `output_dirs`, except `check` and `typecheck` (which may be stamp-only; `typecheck` also powers `[check]` when `check` is absent).
- Test scripts parse TAP v13/v14 and `node --test` output into structured case counts.
- Only set `deterministic = True` after verifying the script produces byte-identical outputs on clean runs.
- Keep generated files out of Git; add `[[materialize]] target = "//web:web"` in `anneal.toml` and gitignore `packages/client/generated/api-types.ts` for IDE/native support.

For npm, point `node_modules = "//tools:js[env]"` at an existing
`npm_workspace` with the dependencies the consumer needs. Each script
receives its own private copy of the cached installation.

## Python (`python_workspace`)

`python_workspace` runs `uv sync --locked --no-build` offline, syntax-checks declared Python sources (`[check]`), runs declared `test` commands inside the locked virtual environment, and optionally builds a root wheel (`[wheel]`).

```python
python_workspace(
    name = "pypkg",
    srcs = ["src/pypkg/__init__.py", "tests/test_pkg.py"],
    deps = {"//config:schema": "src/pypkg/generated/schema.json"},
    test = ["-m", "unittest", "discover", "-s", "tests"],
    wheel = "pypkg-0.1.0-py3-none-any.whl",
    deterministic = True,
)
```

- By default, `pyproject.toml` and `uv.lock` are automatic inputs. To use an environment defined elsewhere, set `venv = "//tools:python[env]"` on the consumer.
- For a local project, declare all `.py`, `.pyi`, `py.typed`, member manifests, package data, and READMEs in `srcs`.
- Anneal puts `src/` when present and the package root on Python's import path. `PYTHONPATH`, `PATH`, `VIRTUAL_ENV`, `UV_*` and Python isolation variables are reserved.
- Paths `.venv/`, `.anneal-python/`, and `dist/` are reserved.
- Route wheels produced by another `python_workspace` via `deps = {"//lib:lib[wheel]": "vendor/demo-1.0.0-py3-none-any.whl"}` matching `[tool.uv.sources]`.
- Configure both `python` (`python3`) and `uv` (`uv`) toolchains in the Nix manifest or `anneal.toml`.
- Set `deterministic = True` only when the wheel backend emits byte-identical archives across clean builds.

Use `test = ["-m", "pytest", "-q"]` when pytest is included in the
locked environment. Declare runtime data and all imported modules. Verify a
deliberately failing test to establish that discovery reaches the suite.

For a Python generator, use `generate` with `outs` or `out_dirs` instead of
`wheel`. A consumer can route `//api:schema` to its own `item.json` input.

```python
python_workspace(
    name = "schema",
    srcs = ["schema.py"],
    generate = ["schema.py"],
    outs = ["item.json"],
    deterministic = True,
)
```

## Nickel (`nickel_eval`)

Use `nickel_eval` as a single source of truth for shared schemas and configuration across Rust, TypeScript, and Python:

```python
nickel_eval(
    name = "app_config",
    src = "app.ncl",
    srcs = ["schema.ncl"],
    format = "json",
    out = "app-config.json",
)
```

- Supported formats: `json` (default), `toml`, `yaml`, `yaml-documents`, `text`.
- Outputs are configuration- and platform-independent, enabling early cutoff when source edits do not change exported bytes.

## Protobuf and gRPC (`rust_proto` Starlark macro)

Use a `.bzl` macro wrapping a Rust Protox/Prost/Tonic generator (`cargo_workspace` + `genrule`) so no host `protoc` binary or `build.rs` codegen is needed:

```python
load("//:protobuf.bzl", "rust_proto")

rust_proto(
    name = "bindings",
    generator = "//generator:generator",
    src = "greeting.proto",
    imports = ["common/person.proto"],
)
```

Route the generated tree into the consuming crate with `data = {"//schema:bindings": "generated"}` and include it from Rust without committing generated `.rs` files.

## How Anneal counts tests

`command_test` recognizes Rust libtest summaries, TAP, Node’s built-in
`node --test` output, Python `unittest` and pytest summaries. Inspect
`actions[].cases` in `anneal verify --json`. A null value means the case
count is unknown. Make sure your command returns a failing status when
a test fails. Avoid hiding it behind a successful final shell command.

## Generic, Fetch, and Packaging Rules

- **`genrule`**: runs a sealed shell command (`cmd`) producing declared `outs` and/or `out_dirs`. Set `deterministic = True` only when verified reproducible.
- **`command_test`**: first-class sealed test action skipped by `anneal build` and demanded by `anneal test` / `anneal verify`.
- **`http_file` / `http_archive`**: fixed-output downloads pinned by `sha256` or `sha512` SRI digest (the only network-enabled actions).
- **`tar_pkg`**: builds deterministic `.tar` / `.tar.gz` release archives with list-or-dict `deps` path remapping.
- **`oci_image`**: daemonless, pure-Rust deterministic OCI + Docker-loadable `.oci.tar` images with optional `base` layering, `entrypoint`, `cmd`, `env`, `user`, `exposed_ports`, and `tag`.
- **`filegroup` / `alias`**: group source files or forward another target's providers without emitting actions.
