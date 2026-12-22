# Python workspaces with uv

See the [Python workspace reference](python-workspace.md) for Python
version checks, uv configuration and virtual environment relocation.

`python_workspace` builds a relocatable virtual environment from a locked `uv`
project (`pyproject.toml` + `uv.lock`), checks Python sources, runs tests such
as `pytest` or `unittest`, runs sandboxed Python generators (`generate` +
`outs` / `out_dirs`), and optionally builds a wheel for the root project.

Each action starts in a clean sandbox with only its declared inputs and
toolchains. No ambient virtual environment, user `uv` cache, or network access
is allowed inside `env`, `check`, `generate`, `build`, or `test` actions.
Locked registry wheels are fetched ahead of time through Anneal's native
SHA-256 fixed-output downloader (`CachePolicy::FixedOutput`), verified before
entering the CAS, and installed offline inside the sandbox.

## Toolchains

On Linux the repository's Nix Python toolchain includes the C++ runtime for
binary wheels such as pyzmq. Python actions use the library search path from
the toolchain manifest. They never inherit the invoking shell's `LD_LIBRARY_PATH`.
For manylinux wheels containing executable programs, the manifest also
identifies the ELF interpreter with `ANNEAL_PYTHON_ELF_INTERPRETER`. On
arm64 and x86-64 Linux the sandbox links its standard loader path to the
matching interpreter inside the Python Nix closure.

The repository's Nix development shell supplies both tools. For another
workspace (or to pin a specific Python minor version whose wheels are locked in
`uv.lock`), declare **python** with tool key `python3` and **uv** with tool key
`uv` in the Anneal toolchain manifest or in `anneal.toml`. Anneal invokes the
configured paths directly, so executable filenames can include versions. Use
immutable toolchain roots that include the interpreter's standard library and
runtime dependencies:

```toml
[toolchains.python]
root = "/opt/cpython-3.12.13"
tools = { python3 = "bin/python3.12" }

[toolchains.uv]
root = "/opt/uv-0.11.16"
tools = { uv = "bin/uv" }
```

A toolchain already present in `ANNEAL_TOOLCHAIN_MANIFEST` takes precedence over the same name in `anneal.toml`. If a lock requires Python 3.12, select that interpreter in the manifest or omit its Python entry to use the workspace declaration.

Provision the tools before going offline. The normal toolchain resolver applies,
including explicit host opt-in for local development. Missing tools or an
incompatible interpreter stop the build. Anneal passes the selected interpreter
path to `uv`.

## Locked registry dependencies and reusable environments

Anneal forwards the project's `[tool.uv]` settings `exclude-newer` and
`exclude-newer-package` during planning and installation. This preserves lock
freshness checks with relative cutoffs and per-package exceptions. Both
phases use UTC and `--locked`. Ambient uv configuration stays disabled.


When `uv.lock` lists registry packages (`source = { registry = "..." }`),
`python_workspace`:

1. Probes the configured Python interpreter (cached per toolchain) and plans the
   locked dependency closure with `uv sync --locked --dry-run --output-format json --no-build`
   inside an isolated boundary (depending only on `pyproject.toml`, member
   manifests, and `uv.lock`).
2. Selects the single best compatible binary wheel per required package using
   PEP 425 tags (`cpXY`/`abi3`/`none`, macOS `arm64`/`universal2`/`x86_64`,
   Linux `manylinux`/`musllinux`, Windows, or `py3-none-any`) and requires a
   `sha256:` pin in `uv.lock`.
3. Emits one platform-independent fixed-output fetch action per selected wheel.
   Anneal downloads and SHA-256-verifies each wheel into the CAS.
4. Builds a relocatable `.venv` (`uv venv --relocatable` + `uv sync --locked --no-build --all-packages --no-install-workspace`)
   offline against the staged local wheels, verifying both lock consistency and
   wheel hashes. The `.venv` tree is cached locally (`local_extraction`) and
   exposed under the `[env]` output group.

Because the `env` action depends only on manifests, `uv.lock`, local wheel
dependencies, and fetched wheels — never on application `.py` files, generated
data files, or runtime `env` dicts — editing application code or generated data
reuses the cached `.venv` without re-syncing.

### Sharing one environment across generators and pytest

Define one environment target and reference it via `venv = "//pkg:env[env]"`
(or `venv = "//pkg:env"`) from generator and test targets. Both targets reuse
the exact same cached `.venv` tree with zero duplicate wheel fetches or `uv`
syncs:

```python
COMMON_ENV = {
    "ENVIRONMENT": "production",
    "PROJECT_NAME": "Full Stack FastAPI Project",
    "POSTGRES_SERVER": "localhost",
    "POSTGRES_USER": "postgres",
    "POSTGRES_PASSWORD": "synthetic-check-password",
    "POSTGRES_DB": "app",
    "SECRET_KEY": "synthetic-check-secret",
    "FIRST_SUPERUSER": "admin@example.com",
    "FIRST_SUPERUSER_PASSWORD": "synthetic-check-password",
}

python_workspace(
    name = "env",
    srcs = [],
)

python_workspace(
    name = "openapi",
    srcs = BACKEND_SOURCES,
    venv = "//backend:env[env]",
    deps = {
        "//spec:py_constants": "app/core/generated_constants.py",
    },
    generate = [
        "-c",
        "import json, pathlib, app.main; pathlib.Path('openapi.json').write_text(json.dumps(app.main.app.openapi(), sort_keys=True) + '\\n', encoding='utf-8')",
    ],
    outs = ["openapi.json"],
    env = COMMON_ENV,
    deterministic = True,
)

python_workspace(
    name = "pytest",
    srcs = BACKEND_SOURCES,
    venv = "//backend:env[env]",
    deps = {
        "//spec:py_constants": "app/core/generated_constants.py",
    },
    test = ["-m", "pytest", "-q"],
    env = COMMON_ENV,
)
```

- **`generate`**, **`outs`**, and **`out_dirs`** run `.venv/bin/python <generate...>`
  inside the sealed sandbox with `VIRTUAL_ENV`, `.venv/bin` on `PATH`,
  `PYTHONPATH` (`src/` if present plus the package root), routed `deps`
  (including generated data dependencies), and any declared `env` variables.
  Declared `outs` (files) and `out_dirs` (trees) are exposed under `[generate]`
  **and** as the target's default outputs (just like `genrule`), so downstream
  targets can consume `//backend:openapi` directly in `deps` or `data`.
- **`test`** passes an argument list directly to `.venv/bin/python` (e.g.
  `["-m", "pytest", "-q"]` or `["-m", "unittest", "discover", "-s", "tests"]`).
  A nonzero exit is recorded as a test failure. Tests are always non-cacheable.
- **`env`** supplies deterministic runtime environment variables to `generate`
  and `test` actions (not to `env` or `check`). Reserved isolation variables
  (`UV_*`, `PATH`, `VIRTUAL_ENV`, `PYTHONPATH`, `PYTHONNOUSERSITE`,
  `PYTHONDONTWRITEBYTECODE`, `PYTHONHOME`, `PYTHONSTARTUP`, `PYTHONUSERBASE`)
  cannot be overridden.
- **`venv`** reuses an upstream `python_workspace` target's `[env]` tree. When
  `venv` is set (and `wheel` is omitted), `pyproject.toml` and `uv.lock` are
  not required in the consuming package.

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
parent directories. Anneal refuses to overwrite files or symlinks and requires a
single generated file or executable. The exported copy is independent of the
cache.

In `lib/pyproject.toml`, choose a build backend compatible with the pinned `uv`.
The example uses `uv`'s bundled backend, which can build without downloading
build requirements:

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
Add this target to `lib/BUILD`:

```python
python_workspace(
    name = "lib",
    srcs = ["src/demo/__init__.py", "test_demo.py"],
    test = ["-m", "unittest", "test_demo"],
    wheel = "demo-1.0.0-py3-none-any.whl",
    deterministic = True,
)
```

Run these commands from the Anneal workspace root:

```sh
anneal build '//lib:lib[env]'
anneal build '//lib:lib[check]'
anneal build //lib:lib
anneal test //lib:lib
```

- **Env** (`[env]`) builds the relocatable `.venv` tree from manifests,
  `uv.lock`, local wheels, and SHA-256-verified registry wheels.
- **Check** (`[check]`) compiles staged Python sources (including routed
  generated `.py` files) in memory to catch syntax errors and produces a
  success marker. A failed check blocks `generate`, `wheel`, and `test`.
- **Generate** (`[generate]` and default output) runs `generate` argv when set
  and captures `outs` and `out_dirs`. Cannot be combined with `wheel` on the
  same target; use separate targets sharing `venv` if you need both.
- **Build** (`[wheel]` and default output) runs
  `uv build --wheel --no-build-isolation` when `wheel` is set. Specify the exact
  wheel filename (`dist/<filename>`).
- **Test** runs `test` argv inside the virtual environment.

The root `pyproject.toml` and `uv.lock` are automatic inputs unless `venv` is
set. List all other files in `srcs`, including member manifests, package data,
and any README used by the backend. Use `deps` for files or trees provided by
other targets (including generated data dependencies routed into package
paths). The paths `.venv/`, `.anneal-python/`, and `dist/` are reserved.

## Fixtures that tests modify

Some tests change an input timestamp or edit a template. Declare those
files under both `srcs` and `writable_test_srcs` so the test gets a fresh,
private copy. The source digest still enters the action key. The workspace,
shared store, check and generator inputs stay unchanged.

```python
python_workspace(
    name = "templates",
    srcs = ["tests/test_loader.py", "tests/res/page.html"],
    writable_test_srcs = ["tests/res/page.html"],
    test = ["-m", "unittest", "discover", "-s", "tests"],
)
```

Only regular files explicitly listed in `srcs` qualify. The rule requires a
test command. Review the proposed list in `anneal init --dry-run`. It
recognizes common data files under `test` or `tests` in `res` and `fixtures`
directories and skips hidden files and symlinks.

## Local wheel dependencies

You can also lock local wheel files at relative paths (for example, wheels
produced by another `python_workspace` target in the same repo):

```toml
[project]
name = "app"
version = "1.0.0"
requires-python = ">=3.10"
dependencies = ["demo==1.0.0"]

[tool.uv.sources]
demo = { path = "vendor/demo-1.0.0-py3-none-any.whl" }
```

Route the wheel to the same path in the consuming target:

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
Alternatively, list a checked-in wheel in `srcs` and omit the route. `uv`
verifies locked wheel hashes; a missing or mismatched wheel fails the `env`
action.

## Scope, caching, and constraints

- **Wheel-only (`--no-build`)**: Source distribution (`sdist`) compilation and
  native build toolchains are disabled inside the sandbox. Every package
  required on the target interpreter and platform must have a compatible binary
  wheel (`.whl`) with a `sha256:` hash in `uv.lock`. If a lockfile only has
  wheels up to Python 3.12 (for example, older `markupsafe` or `uvloop` pins),
  configure a Python 3.12 toolchain or refresh `uv.lock` with wheels for your
  configured Python version.
- **Supported `uv.lock` sources**: `uv.lock` version `1` workspace members
  (`editable`, `virtual`), local `.whl` `path` dependencies, and SHA-256-pinned
  `registry` (or direct `.whl` `url`) wheels. `git` sources, unpinned wheels,
  and non-workspace local `directory` source builds fail closed at analysis
  time.
- **No implicit host state or network**: Fixed-output wheel fetches are the
  only actions with network access, and every fetched blob is verified against
  its `uv.lock` SHA-256 hash before entering the CAS. All `uv` and Python
  actions run with `UV_OFFLINE=1`, `UV_NO_CACHE=1`, `UV_NO_CONFIG=1`,
  `UV_NO_MANAGED_PYTHON=1`, `UV_PYTHON_DOWNLOADS=never`, `PYTHONNOUSERSITE=1`,
  `PYTHONDONTWRITEBYTECODE=1`, `PYTHONHASHSEED=0`, and `SOURCE_DATE_EPOCH`.
- **Caching**: Fixed-output wheel fetches are shared globally by SHA-256 in the
  CAS. Analysis-time `probe-python` and `plan` queries and the relocatable
  `.venv` tree (`local_extraction`) are keyed independently of target name and
  checkout path, so identical locked environments are reused across `check`,
  `generate`, `build`, and `test`, sibling targets referencing `venv`, and
  separate packages or worktrees sharing `ANNEAL_STORE_DIR` without shared
  writable state. `check` is cacheable. `generate` and `wheel` caching require
  `deterministic = True`. `test` always runs when requested.
- **Relocatable console scripts**: Console script wrappers installed into
  `.venv/bin/` are normalized to a pure POSIX shell builtin header so scripts
  can be invoked inside minimal sandboxes without external `dirname` or
  `realpath` binaries.
- **Workspace discovery isolation**: Because `uv` walks parent directories
  looking for an enclosing `pyproject.toml`, `python_workspace` invokes `uv`
  inside a temporary boundary under `.anneal-python/` so an ancestor
  `pyproject.toml`, `.python-version`, or `uv.toml` is never read outside the
  sandbox (for example on macOS Seatbelt).
- **Source execution**: Workspace projects run from source (`PYTHONPATH`
  includes `src/` when present and the package root). Editable installs of
  workspace members and per-member custom import path configuration are not
  performed; only the root wheel is built when `wheel` is set.
