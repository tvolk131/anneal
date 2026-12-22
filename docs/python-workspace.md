# `python_workspace` compatibility with uv

> **Status:** Current first-party rule reference for uv compatibility.
> For usage, see [Python workspaces with uv](python.md).

`python_workspace` runs uv with `UV_NO_CONFIG` and a scrubbed environment, so
a user or system `uv.toml` cannot change an environment build. This page lists
the project files uv reads that Anneal still honors, and the checks that stop
an environment from silently differing from native `uv sync`. Each behavior was
compared with uv 0.11.16 run natively (see
[package manager compatibility](benchmarks/confidence-packages.md)).

## Project settings

| File or setting | Behavior |
|---|---|
| `uv.lock` | Only lock `version = 1` is accepted |
| `required-version` in `uv.toml` or `[tool.uv]` | Enforced. `UV_NO_CONFIG` alone makes uv skip it, so Anneal passes it through `--config-file` to the plan query, the environment build and `uv build`. A uv toolchain outside the range fails the action |
| `.python-version` | Checked against the toolchain interpreter before the environment build. `3`, `3.13`, `3.13.13`, `cpython-3.13`, `python3.13` and a free-threaded `t` suffix are understood. A mismatch, or a form Anneal cannot read, fails the build instead of using another interpreter |
| `uv.toml` and `.python-version` | Staged into the environment build only. Editing them rebuilds the environment, but does not rerun tests by itself |

Other `uv.toml` and `[tool.uv]` settings, such as indexes and resolution
options, do not reach the build. The locked wheels are fetched from the URLs
and SHA-256 hashes in `uv.lock`, so index settings cannot change the result.

## Relocating the environment

The environment is built at `.anneal-python/venv` and consumers see it as
`.venv`. Anneal rewrites uv's console-script launchers, `RECORD` and
`direct_url.json` so the tree does not name the build directory. Because this
depends on the exact launcher uv writes, two checks run after every build:

- A launcher that starts like uv's trampoline but not in the form Anneal
  rewrites fails the build with "unrecognized launcher". A future uv release
  that changes the launcher therefore fails instead of producing a tree that
  only works where it was built.
- `pyvenv.cfg`, `bin/*`, `*.pth`, and `*.dist-info` JSON and `RECORD` files are
  scanned for the build directory, the boundary copy and the sandbox root,
  including their resolved real paths. Any remaining reference fails the
  build. On Linux the sandbox root is always `/work`, and launchers name
  `/work/.venv` on purpose, so the root itself is not checked there.

Measured on macOS with uv 0.11.16 and Python 3.13.13: two checkouts with
separate stores produced byte-identical environment trees, a test found no
build path anywhere in `.venv`, and a console script ran from the restored
environment. The Linux `/work` path has not been measured with these checks
yet.
