# FastAPI → OpenAPI → TypeScript Frontend Verification

This integration exercises a real, digest-pinned upstream FastAPI + React/TypeScript
application ([`fastapi/full-stack-fastapi-template` `0.8.0`](../../examples/contracts-openapi/sources/BUILD.anneal))
end-to-end through Anneal without committing generated client code to Git:

| Stage | Anneal Target | Rule / Tooling | Output / Check |
| --- | --- | --- | --- |
| Backend schema + tests | `//backend:openapi` | `python_workspace` (locked Python 3.13 `uv.lock`, 84 wheels) | Deterministic sorted `openapi.json` + 4 offline SQLite FastAPI `TestClient` `pytest` cases |
| Client codegen | `//frontend:client` | `npm_workspace` (upstream `package-lock.json`, `@hey-api/openapi-ts` `^0.57.0`) | Deterministic 9-file `frontend/src/client/` SDK (`types.gen.ts`, `sdk.gen.ts`, `core/*`) |
| Frontend consumer | `//frontend:app` | `npm_workspace` (`node_modules = "//frontend:client[env]"`, `typescript` `^5.2.2`) | Deterministic `tsc -p tsconfig.build.json` typecheck over the full upstream React/TanStack/Chakra frontend |

`frontend/src/client/` is removed from Git and listed in `.gitignore`.
`anneal.toml` binds `[[verify.required]]` (`target = "//frontend:app"`,
`kind = "check"`, `when = ["//backend:openapi"]`) and `[[materialize]]`
(`target = "//frontend:app"`) so `anneal setup` writes `frontend/src/client/`
on demand for editors and native tools.

## Method

[`scripts/contracts-openapi/run.py`](../../scripts/contracts-openapi/run.py)
runs inside `nix develop` against the release CLI (`target/field/after/anneal`)
using an isolated per-run local store (`ANNEAL_STORE_DIR=local`) inside
`target/contracts/openapi/` (enforcing a `<= 1600 MiB` scratch cap and purging
all temporary checkouts and caches on exit):

1. **Digest-pinned fetch**: Anneal fetches and SHA-256 verifies
   `fastapi/full-stack-fastapi-template` commit
   `2eb8f5b624e60d4074318dec6f33400080eceef9`
   (`a4db2e35a6e6fb9b4d084be155b63a6878a2ef3f0786d6b704bcbe0569eacca4`), then
   applies the SHA-256 verified Python 3.13 `pyproject.toml` + `uv.lock` patch
   (`aa32f682...`, sourced read-only from
   `scripts/fixtures/corpus/patches/fastapi-adopt.patch`) and the clean OpenAPI
   adoption overlay from [`examples/contracts-openapi/overlay/`](../../examples/contracts-openapi/overlay/).
2. **`clean`**: `anneal verify --full --json --explain`, `anneal setup --check`,
   `anneal setup`, `anneal setup --check`. Records `openapi.json` SHA-256 and
   the 9-file `frontend/src/client/` tree SHA-256.
3. **`cutoff`** (internal-only backend edit): adds an internal comment inside
   `read_items()` in `backend/app/api/routes/items.py`. Asserts `openapi.json`
   is byte-identical, backend `check`/`generate`/`test` re-run, **both**
   `@hey-api/openapi-ts` and `tsc` hit the local cache, and `setup --check`
   stays fresh (`0`).
4. **`compatible`** (additive OpenAPI edit): adds optional
   `summary: str | None = None` to `ItemPublic` in `backend/app/models.py`.
   Asserts `openapi.json` changes, both `openapi-ts` and `tsc` re-execute and
   pass, `setup --check` reports `STALE` (`1`), and `anneal setup` materializes
   `summary?:` into `frontend/src/client/types.gen.ts`.
5. **`breaking`** (consumer-rejected contract break): renames
   `ItemBase.description` → `details` in `backend/app/models.py`. Asserts
   backend `check`, `generate`, `pytest` (`4/4` passing), and `openapi-ts` ALL
   succeed while **only** `//frontend:app typecheck` fails (`action_failed`)
   with real TypeScript errors across upstream React components. `setup` is
   deliberately skipped so broken generated code is not materialized over the
   working copy.
6. **`recovery`**: restores clean `backend/app/models.py` (with trailing
   newline so affected mode re-verifies from `//backend:openapi`). Asserts both
   `openapi-ts` and `tsc` hit the clean local cache and `anneal setup` restores
   the exact clean client tree SHA-256.
7. **`native_parity`**: after deleting the Anneal checkout and local store to
   keep peak scratch low, prepares a fresh checkout outside Anneal and runs
   native `uv sync --frozen --no-install-project`, `npm ci`, `app.openapi()`,
   `pytest`, `npm run generate-client`, and `npm run typecheck` across `clean`,
   `compatible`, and `breaking`.

## Results (`darwin-arm64`, release `target/field/after/anneal`, Python 3.13.13, Node 22.22.3)

Sanitized machine-readable evidence is recorded in
[`contracts-openapi.jsonl`](contracts-openapi.jsonl) (zero host paths, zero
Nix store paths). Overall peak scratch footprint was **703.8 MiB**
(703.8 MiB Anneal, 537.8 MiB native parity — well under the 1,600 MiB budget).

### Anneal CLI phases

| Phase | Exit | Wall ms | Executed / hits | Backend `pytest` | `openapi-ts` | `tsc` | `setup --check` before | `setup` / check after | `openapi.json` SHA | `src/client` SHA |
| --- | ---: | ---: | ---: | --- | --- | --- | ---: | --- | --- | --- |
| `clean` | 0 | 62,379 | 402 / 0 | 4/4 (`none`) | `ok` (`none`) | `ok` (`none`) | 1 | 0 / 0 | `b8b0b5eee9` | `bf526e9260` |
| `cutoff` | 0 | 15,277 | 3 / 399 | 4/4 (`none`) | `ok` (**`local`**) | `ok` (**`local`**) | 0 | — | `b8b0b5eee9` | `bf526e9260` |
| `compatible` | 0 | 55,355 | 5 / 397 | 4/4 (`none`) | `ok` (`none`) | `ok` (`none`) | 1 (`STALE`) | 0 / 0 | `b795d4c4e4` | `8ab5a7e8f5` |
| `breaking` | 1 | 49,351 | 5 / 397 | 4/4 (`none`) | `ok` (`none`) | **`action_failed`** | 1 (`STALE`) | —† | `460752d4f0` | `8ab5a7e8f5`† |
| `recovery` | 0 | 16,875 | 3 / 399 | 4/4 (`none`) | `ok` (**`local`**) | `ok` (**`local`**) | 1 (`STALE`) | 0 / 0 | `b8b0b5eee9` | `bf526e9260` |

† `setup` is intentionally not run on `breaking`; the materialized copy on disk
remains the `compatible` client (`8ab5a7e8f5`), and `setup --check` reports
`STALE`.

In the `breaking` phase, backend `pytest` still passed `4/4` (modeling realistic
backend unit tests that only exercise `title`/`id`/`owner_id`), FastAPI still
exported valid OpenAPI (`460752d4f0`), and `@hey-api/openapi-ts` still
generated a valid client — **only `//frontend:app typecheck` failed**, catching
**7 TypeScript diagnostics** (`TS2339`, `TS2345`, `TS2353`) across 3 real
upstream consumer components:

- `src/components/Items/AddItem.tsx`
- `src/components/Items/EditItem.tsx`
- `src/routes/_layout/items.tsx`

### Native parity

Native setup took `8,186 ms` (`uv sync --frozen`) and `16,310 ms` (`npm ci`).

| State | `openapi.json` SHA (Anneal vs Native) | `src/client` SHA (Anneal vs Native) | `pytest` (Anneal vs Native) | `tsc` verdict & TS diagnostics (Anneal vs Native) |
| --- | --- | --- | --- | --- |
| `clean` | `b8b0b5eee9` == `b8b0b5eee9` | `bf526e9260` == `bf526e9260` | 4/0 == 4/0 | pass (0) == pass (0) |
| `compatible` | `b795d4c4e4` == `b795d4c4e4` | `8ab5a7e8f5` == `8ab5a7e8f5` | 4/0 == 4/0 | pass (0) == pass (0) |
| `breaking` | `460752d4f0` == `460752d4f0` | `n/a` (not materialized) / `b496608004` | 4/0 == 4/0 | fail: 7 errors, `TS2339`/`TS2345`/`TS2353`, same 3 files == fail (exit 2): 7 errors, `TS2339`/`TS2345`/`TS2353`, same 3 files |

Every OpenAPI schema digest, every generated 9-file TypeScript client tree
digest, every backend pytest result, and the exact TypeScript compiler failure
set (7 errors, 3 codes, 3 upstream files) matched byte-for-byte between
Anneal's sealed execution and native `uv` + `@hey-api/openapi-ts` + `tsc`.

## Scope and limitations

- **What is verified**: locked Python 3.13 FastAPI `app.openapi()` export
  (`sort_keys=True`), offline SQLite FastAPI `TestClient` CRUD/OpenAPI tests
  (4 cases), real upstream `@hey-api/openapi-ts` client generation, real
  upstream `tsc -p tsconfig.build.json` full-frontend typechecking, `anneal
  setup` / `setup --check` materialization drift and recovery, content-addressed
  early cutoff on internal-only FastAPI edits, and byte-for-byte native parity.
- **What is omitted**: live PostgreSQL/Alembic database integration tests,
  `vite build` bundling, and Playwright browser E2E tests (all require either a
  Postgres server or headless browser outside sealed offline verification).
- **Single-platform evidence**: recorded on `darwin-arm64` (macOS Seatbelt
  `loud-best-effort` sandbox); Linux `--require-enforced` namespace execution
  was not run on this host.
- **Deterministic JSON serialization**: `backend/BUILD` passes `sort_keys=True`
  to `json.dumps(app.main.app.openapi(), ...)` to guarantee canonical OpenAPI
  bytes across runs. Without canonical key sorting, dict insertion order changes
  in Python code could defeat early cutoff.

## Integration needs identified

Hands-on adoption of the real upstream FastAPI + TypeScript monorepo surfaced
six concrete Anneal integration improvements:

1. **Add optional `srcs` scoping to `npm_workspace`**: `//frontend:client`
   (`openapi-ts`) and `//frontend:app` (`tsc`) live in the same `frontend/`
   package so `//frontend:app` can share `node_modules = "//frontend:client[env]"`
   and avoid a second `npm ci`. However, `anneal coverage --json` shows that
   `npm_workspace` implicitly hashes the entire `frontend/` package tree as
   inputs to both targets — so editing a frontend `.tsx` UI file unnecessarily
   invalidates `//frontend:client` (`openapi-ts`). Supporting an optional `srcs`
   attribute (or per-script input globs) on `npm_workspace` would restrict
   `//frontend:client` to `openapi-ts.config.ts`, `package.json`, and `data`.
2. **Required checks.** A script named `typecheck` uses `"kind": "build"`
   in the package declaration. For a script with no outputs, the verification
   policy must specify `kind = "check"`. The integrated CLI now suggests
   this spelling when the policy incorrectly requests a build.
3. **Caching.** This fixture marks the typecheck deterministic so it can
   reuse results on an unchanged client. Only opt in when the declared
   inputs fully determine the outcome.
4. **Upstream `uv.lock` vs Python 3.13 binary wheels**: upstream
   `fastapi/full-stack-fastapi-template` `0.8.0` predates `cp313` wheels for
   native packages (`pydantic-core`, `psycopg-binary`, `bcrypt`). Because
   `python_workspace` strictly installs locked wheels for the Nix Python 3.13
   toolchain, adopting older upstream repos requires refreshing `uv.lock` for
   Python 3.13. A `anneal doctor` / `python_workspace` hint identifying missing
   platform wheel tags in `uv.lock` would speed up onboarding.
5. **Reduce per-fetch overhead and JSON verbosity on large lockfiles**: with
   395 fixed-output fetches (312 npm tarballs + 83 Python wheels), every
   `anneal verify --json` emits ~400 action entries and `anneal setup --check`
   takes `1.0–3.1 s` even when nothing changed. A compact summary flag or fast
   manifest-digest check for cached fetches would improve interactive latency.
6. **Test caching.** Package test scripts rerun by default. A deterministic
   test can opt into reuse, as demonstrated by the [GraphQL study](contracts-graphql.md).

## Reproduce

Run the full opt-in verification + native parity suite inside `nix develop`:

```sh
nix develop --command python3 scripts/contracts-openapi/run.py \
  --anneal target/debug/anneal \
  --out target/contracts/openapi/contracts-openapi.jsonl
```

Replay recorded evidence and run offline tests (no Anneal binary or network):

```sh
nix develop --command python3 scripts/contracts-openapi/run.py \
  --replay docs/benchmarks/contracts-openapi.jsonl
nix develop --command python3 -m unittest discover -v \
  -s scripts/contracts-openapi -p 'test_*.py'
```
