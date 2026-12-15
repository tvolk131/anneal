# Python workspaces with uv

`python_workspace` checks a locked uv project, runs Python tests, and optionally
builds one wheel for the root project. Each action starts in a clean sandbox
with the declared inputs. No package index, Python downloads, existing virtual
environment, or user uv cache is needed.

## Toolchains

The repository's Nix development shell supplies both tools. For another workspace,
declare **python** with the tool key `python3` and **uv** with the tool key
`uv` in the Anneal toolchain manifest or in `anneal.toml`. Anneal invokes
the configured paths directly, so the executable filenames can include versions.
Use immutable toolchain roots that include the interpreter's standard library
and runtime dependencies. For example, given two pre-provisioned toolchains
on disk, adjust the paths in this workspace configuration.

```toml
[toolchains.python]
root = "/opt/cpython-3.13.13"
tools = { python3 = "bin/python3.13" }

[toolchains.uv]
root = "/opt/uv-0.11.16"
tools = { uv = "bin/uv" }
```

Provision the tools before going offline. The integration tests use Python
3.13 and uv 0.11.16. The normal toolchain resolver applies, including explicit
host opt-in for local development. Missing tools or an incompatible interpreter
stop the build. Anneal passes the selected interpreter path to uv.

## Build and test a library

`anneal init` includes Python source, typing stubs and `py.typed` markers.
Set `wheel` to the exact filename the backend produces to enable packaging.
Use the [offline reference and inspector](outputs.md) to check the rule and
wheel contents. Export a separate file to try it with another tool.

```sh
anneal rules python_workspace --examples
anneal build //lib:demo --out demo.whl
anneal inspect //lib:demo --files
python3 -m zipfile -l demo.whl
```

The destination is relative to the current directory. Anneal creates missing
parent directories. Anneal refuses to overwrite files or symlinks and requires a single
generated file or executable. The exported copy is independent of the cache.

In `lib/pyproject.toml`, choose a build backend compatible with the pinned uv.
The example uses uv's bundled backend, which can build without downloading
build requirements.

```toml
[project]
name = "demo"
version = "1.0.0"
requires-python = ">=3.10"

[build-system]
requires = ["uv_build>=0.9,<0.12"]
build-backend = "uv_build"
```

Put the library in `lib/src/demo/__init__.py` and its unittest cases in
`lib/test_demo.py`. Run `uv lock --offline` inside `lib` and commit `uv.lock`.
Add this target to `lib/BUILD`.

```python
python_workspace(
    name = "lib",
    srcs = ["src/demo/__init__.py", "test_demo.py"],
    test = ["-m", "unittest", "test_demo"],
    wheel = "demo-1.0.0-py3-none-any.whl",
    deterministic = True,
)
```

Run these commands from the Anneal workspace root.

```sh
anneal build '//lib:lib[check]'
anneal build //lib:lib
anneal test //lib:lib
```

- **Check** runs `uv sync --locked --no-build --all-packages --no-install-workspace`
  and compiles staged Python sources in memory to catch syntax errors. It
  produces a success marker. A failed check blocks tests and wheel creation.
- **Build** runs `uv build --wheel --no-build-isolation` when `wheel` is set.
  Specify the exact wheel filename. The default provider and `[wheel]` expose
  `dist/<filename>`. Omit `wheel` for a check-only default target.
- **Test** passes `test` directly to the virtual environment's Python as an
  argument list. It adds `src/` and the package root to the Python import
  path. A nonzero exit is a test failure. Omit `test` to skip test creation.

The root `pyproject.toml` and `uv.lock` are automatic inputs. List all other
files in `srcs`, including member manifests, package data, and any README used
by the backend. Use `deps` for files or trees provided by other targets.
The paths `.venv/`, `.anneal-python/`, and `dist/` are reserved.

## Offline dependencies

Use wheel files at relative paths. For example, to consume the library above
from a second project, include the following in its `pyproject.toml`.

```toml
[project]
name = "app"
version = "1.0.0"
requires-python = ">=3.10"
dependencies = ["demo==1.0.0"]

[tool.uv.sources]
demo = { path = "vendor/demo-1.0.0-py3-none-any.whl" }
```

Route the wheel to the same path in the consuming target.

```python
python_workspace(
    name = "app",
    srcs = ["smoke.py"],
    deps = {"//lib:lib[wheel]": "vendor/demo-1.0.0-py3-none-any.whl"},
    test = ["smoke.py"],
)
```

For the initial lock, place the wheel at the declared path and run
`uv lock --offline`. Refresh the lock whenever the wheel bytes change.
Alternatively, list a checked-in wheel in `srcs` and omit the route.
uv verifies locked wheel hashes. A missing or mismatched wheel fails the
check. A registry lock alone cannot supply an offline environment.

## Scope and caching

Each phase recreates its virtual environment because scripts and interpreter
links can contain absolute paths. The check is cacheable. Tests always run
when requested. Wheel caching requires `deterministic = True`, an assertion
that the backend produces identical bytes across clean builds. The rule fixes
`SOURCE_DATE_EPOCH` and `PYTHONHASHSEED` and disables bytecode writes.

Workspace projects are tested from source. Their editable installs and
dependency source builds are disabled. Only the root wheel is built.
Other backends and test runners must already be available from the locked
environment. There is no automatic registry mirror, native build toolchain,
or per-member import path configuration.

Because `uv` walks parent directories looking for an enclosing workspace
`pyproject.toml`, `python_workspace` invokes `uv` inside a temporary boundary
under `.anneal-python/` with `UV_PROJECT_ENVIRONMENT` pointed at `.venv`. This
prevents a repository-root or ancestor `pyproject.toml` from being read outside
the sandbox (for example, when `.anneal` lives inside the repository root on
macOS Seatbelt) and is removed before running checks or tests.
