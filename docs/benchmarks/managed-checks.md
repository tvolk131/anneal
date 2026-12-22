# Managed verification on FastAPI and ipywidgets

[The native-check study](native-checks.md) showed that `anneal verify --with-native`
caught four historic regressions that slipped past the earlier partial managed graphs.
Here we migrate the OpenAPI-to-TypeScript client pipeline, frontend type-checking/build,
and the Python widget protocol runtime suite **into the managed graph itself**, remove
generated client and version outputs from Git in disposable scratch checkouts, and
replay all four regressions using **plain `anneal verify`** (both affected and `--full`)
**without `--with-native` and with no `[[verify.native]]` entries configured.**

**Plain `anneal verify` caught or structurally eliminated all four regressions and
returned both `ok: true` and `complete: true` on every clean and repaired state.**

A [second FastAPI run](#locked-python-and-npm-replay) exercises the new
lockfile rules against the same model change.

## Managed graphs

Both workspaces start from read-only clones of the verified `f5` and `w4` commits
(before `[[verify.native]]` was added), apply the declarative fixtures under
[`scripts/fixtures/managed-checks`](../../scripts/fixtures/managed-checks), and
mount locally provisioned, read-only toolchain roots under `target/managed-study/toolchains`.

### FastAPI (`f2 + f5`, 13 actions)

* Removed `frontend/src/client/` from Git (`git rm -r`) and added `/frontend/src/client/`
  to `.gitignore`.
* Modeled the end-to-end generation and verification pipeline in the sealed graph:
  `//spec:contract` → `//spec:py_constants` → `//backend:openapi` (`genrule`, exports
  `openapi.json` with synthetic production credentials) → `//frontend:client` (`genrule`
  with `out_dirs = ["src/client"]`, running `openapi-ts` and `biome format --write`) →
  `//frontend:check`, `//frontend:typecheck` (`tsc -p tsconfig.build.json`),
  `//frontend:items_table_test` (`node --test`), and `//frontend:build` (`vite build`,
  `out_dirs = ["dist"]`), plus offline SQLite `//backend:item_tests` (`pytest`).
* Configured `[[materialize]]` on `//backend:check` and `//frontend:typecheck` so
  `anneal setup` writes ignored copies of `backend/app/core/generated_constants.py`,
  `frontend/src/generatedConstants.ts`, and the full `frontend/src/client/` tree for
  editors and native tools.

### ipywidgets (`w1 + w4`, 49 actions)

* Migrated all five generated version files (`packages/base/src/version.ts`,
  `packages/controls/src/version.ts`, `python/ipywidgets/ipywidgets/_version.py`,
  `python/jupyterlab_widgets/jupyterlab_widgets/_version.py`, and
  `python/widgetsnbextension/widgetsnbextension/_version.py`) out of Git and into
  `.gitignore`, routing each producer (`generated_version`) directly to its consumers
  and removing obsolete checked-in diff tests (`*_check`).
* Added `//python/ipywidgets:protocol_pytest` (`command_test`) executing the full
  319-test upstream Python widget protocol runtime suite inside the sealed sandbox
  against the routed generated `ipywidgets/_version.py`.
* Switched `[[materialize]]` for `//:generated_versions` from `tracked` refresh to
  untracked `anneal setup` for editors and native tools.

## Cold, warm, setup, and determinism

With all generated files absent from disk and empty `.anneal/` stores, plain
`anneal verify --full` passed without creating ignored files on disk, hit 100% local
cache on repeat, and reproduced identical output digests across two independent cold
builds in FastAPI. These timings come from a debug binary on a busy machine.
Use them as evidence of which actions ran and which were cached.

| Project | Actions | Cold (`--full`) | Warm (`--full`) | Local cache hits (warm) | `anneal setup` parity vs baseline |
| --- | ---: | ---: | ---: | ---: | --- |
| FastAPI | 13 | 14.80 s | 187 ms | 13 / 13 | All 9 generated client files byte-identical; obsolete `schemas.gen.ts` eliminated |
| ipywidgets | 49 | 2.71 s | 340 ms | 49 / 49 | All 5 generated version files byte-identical |

FastAPI cold-vs-cold reproducibility (fresh `.anneal/` store on Cold 1 at 14.80 s vs
Cold 2 at 14.93 s) produced identical SHA-256 digests for `//backend:openapi`
(`60e11673...`), `//frontend:client` (`1e9a1540...`), and `//frontend:build`
(`4e32fbba...`). Note also that removing `frontend/src/client/` from Git eliminated
the obsolete checked-in `schemas.gen.ts` file that `openapi-ts` no longer emits
(previously noted as a gap in the native diff check).

## Four historic regressions without `--with-native`

Every run below invoked plain `anneal verify` (affected and/or `--full`) with
`native_checks: null`.

| # | Project | Historic regression | Managed outcome | Plain `anneal verify` / `setup` evidence |
| --- | --- | --- | --- | --- |
| 1 | FastAPI | Restore pre-f5 TypeScript client (missing `has_description`) | **Structurally eliminated** + upstream drop **caught** | Client is out of Git; tampering the ignored editor copy fails `anneal setup --check` (exit 1) and is refused by `anneal setup`, and `verify --full` reports `edited_generated` even with 13/13 cached actions. Removing `@computed_field has_description` from `backend/app/models.py` fails affected `anneal verify` (11.05 s, 8 exec / 3 hits): `//frontend:typecheck` reports `TS2551: Property 'has_description' does not exist on type 'ItemPublic'`, plus `//backend:item_tests` and `//frontend:items_table_test` fail. |
| 2 | FastAPI | Add optional `probe_field` to `ItemPublic` | **Structurally eliminated** | Single-file edit in `backend/app/models.py` triggers affected `anneal verify` (19.88 s, 8 exec / 3 hits, `ok: true`, `complete: true`), regenerating `//frontend:client` with `probe_field?: string \| null`. `anneal setup --check` detects stale editor copy (exit 1); `anneal setup` updates it while `git status` shows only `M backend/app/models.py`. |
| 3 | FastAPI | Change client `ItemPublic.title` type to `number` | **Structurally eliminated** + upstream type break **caught** | Client is out of Git; tampering the ignored editor copy fails `anneal setup --check` (exit 1) and is refused by `anneal setup`. Full verification independently flags the edited copy. Changing `ItemBase.title` from `str` to `int` in `backend/app/models.py` fails affected `anneal verify` (17.95 s, 8 exec / 3 hits): `//frontend:typecheck` reports `TS2322` (`Types of property 'title' are incompatible` in `AddItem.tsx` and `EditItem.tsx`), plus `//backend:item_tests` fails. |
| 4 | ipywidgets | Invert major version check in `Widget.handle_comm_opened` | **Caught directly** | Affected `anneal verify` executes 3 actions (10 hits, 1.82 s) and fails `//python/ipywidgets:protocol_pytest` with **7 failed, 312 passed** in `test_protocol_version.py`; `--full` matches. Restoring `widget.py` recovers with 49/49 cache hits (463 ms). |

### Version-migration control (ipywidgets)

* Tampering the ignored editor copy `packages/base/src/version.ts` (`'2.2.0'` → `'2.9.0'`)
  fails `anneal verify --full` with `edited_generated` even though all 49 managed
  actions hit cache. `anneal setup --check` also exits 1 and
  `anneal setup` refuses to overwrite the hand-edited file until removed.
* Editing only `spec/versions.ncl` (`"2.2.0"` → `"2.3.0"`) propagates live through
  `//python/ipywidgets:generated_version` into `//python/ipywidgets:protocol_pytest`
  (2 failed, 317 passed) and `//release:bundle_smoke` (`AssertionError`). Updating
  those two test assertions passes affected `anneal verify` (2.61 s, 4 exec / 39 hits)
  with zero generated version files in `git status`; `anneal setup` then rewrites only
  the two affected editor copies (`packages/base/src/version.ts` and
  `python/ipywidgets/ipywidgets/_version.py`).

## Limitations and scope

Be exact about what this study proves and what remains outside its boundary:

1. **Locally provisioned toolchains.**
   These graphs use the `genrule` + `command_test` APIs with explicit
   `[toolchains.<name>]` static local roots provisioned offline under
   `target/managed-study/toolchains/` (`fastapi_py`, `fastapi_node_deps`,
   `ipywidgets_py`). Local toolchain entries derive a `local:` identity tied to their
   canonical directory paths on this machine (not a portable cross-machine archive
   digest) and must be re-provisioned if `uv.lock`, `package-lock.json`, or the
   ipywidgets Python dependency list changes.
2. **Sandbox mechanics and host Python base.**
   All managed actions run sealed on macOS arm64 (`sandbox-exec`, `LoudBestEffort`
   enforcement grade rather than Linux `bubblewrap` `Enforced`). FastAPI frontend
   actions symlink `node_modules` read-only into the declared `fastapi_node_deps`
   toolchain root inside the sandbox working directory. FastAPI's locked Python 3.12
   venv references uv's CPython 3.12 base directory, declared explicitly via
   `read_only_roots`; ipywidgets' Python 3.13 venv uses the Nix manifest's `python`
   toolchain closure. No action uses `--host-toolchains`, `--with-native`, or
   undeclared host paths.
3. **Test coverage boundaries.**
   * FastAPI `//backend:item_tests` runs the offline SQLite + `TestClient` suite
     (`test_item_has_description.py`); the full upstream PostgreSQL-backed backend
     test suite and Playwright browser e2e tests are not modeled.
   * ipywidgets `//python/ipywidgets:protocol_pytest` runs the full 319-test Python
     runtime suite, while TypeScript compilation (`yarn run build`), JavaScript unit
     tests (`yarn run test:unit`), and browser UI tests (`ui-tests`) remain outside
     the managed graph (JS packages still run manifest/metadata checks).
   * `anneal verify` still reports native discovery hints (e.g., `pytest`, `npm run build`,
     `yarn run build`) because discovery inspects manifests statically and does not
     infer semantic equivalence with `genrule`/`command_test` targets.
4. **Editor setup workflow.**
   Removing generated files from Git means IDEs and unadapted host commands require
   running `anneal setup` after cloning or after source edits that change generated
   outputs (`anneal setup --check` detects staleness or hand edits).

## Repeat

Review [`scripts/replay-managed-checks.py`](../../scripts/replay-managed-checks.py)
and [`scripts/fixtures/managed-checks`](../../scripts/fixtures/managed-checks) before
running. By default the runner clones `target/native-study/checkouts/{fastapi-f5,ipywidgets-w4}`
read-only (verifying their Git tree IDs and clean status before and after the run),
provisions local toolchain roots offline from existing uv/npm caches under
`target/managed-study/toolchains`, and runs against the frozen `target/release/anneal`
binary (falling back to `target/debug/anneal` if absent). Use an empty
`--study-dir` for the first run. Subsequent runs replace those scratch checkouts.

```sh
nix develop --command cargo build --locked -p anneal-cli
nix develop --command python3 scripts/replay-managed-checks.py --anneal target/debug/anneal
# Or rebuild scratch checkouts directly from target/native-study/tarballs + native-checks patches:
python3 scripts/replay-managed-checks.py --from-tarballs --jsonl target/managed-study/repeat.jsonl
```

[Eight JSONL records](managed-checks.jsonl) capture the environment, frozen CLI
SHA-256 (`cea02b953cba...`), Nix manifest SHA-256, all ten fixture hashes, Git tree
IDs, and all seven validated trials. Raw per-step logs are written under
`target/managed-study/logs`.

## Locked Python and npm replay

The [locked FastAPI runner](../../scripts/replay-locked-fastapi.py) reads
five pinned paths from the managed checkout above and builds a temporary
Git repository. It excludes the provisioned dependency roots. The
`python_workspace` action uses the project's `uv.lock` to prepare the
environment for pytest and the OpenAPI export. One `npm_workspace`
generates `src/client` with the project's `openapi-ts` script. A second
consumes the tree for TypeScript and Node tests. Both npm targets use the
original version 2 lockfile and share one immutable npm installation. This reduced the clean graph from 710 to 398 actions. No client is written to the checkout.

The macOS arm64 trial used CPython 3.12 because the original pins lack
compatible binary wheels for Python 3.13. Start from the managed checkout
created above, with a Nix toolchain manifest that supplies uv, npm, Node
and Nickel. The initial run needs network access for pinned downloads.
Pass the interpreter installation directory containing `bin/python3.12`.

```sh
nix develop --command cargo build --release --locked -p anneal-cli
nix develop --command python3 scripts/replay-locked-fastapi.py \
  --anneal target/release/anneal --python-root /path/to/cpython-3.12
```

The [three recorded runs](locked-fastapi.jsonl) cover a clean checkout,
a breaking edit and the repair. The clean run passed 11 Python and 3 Node
cases plus TypeScript checking.
Removing only `ItemPublic.has_description` in `backend/app/models.py`
made plain `anneal verify` select the backend, generator and frontend.
It ran six actions and reused 391. TypeScript reported `TS2551`, all 11
Python cases and one Node case failed, and the restored model passed
again. The restored run reused 395 of 398 actions and reran the three
uncached checks. This focused replay omits the production Vite build,
which the separate 13-action graph exercises above.
