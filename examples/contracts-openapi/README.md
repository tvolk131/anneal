# FastAPI → OpenAPI → TypeScript Contract Verification

This directory packages a minimal, digest-pinned Anneal adoption of the real
upstream [`fastapi/full-stack-fastapi-template` `0.8.0`](sources/BUILD.anneal)
application focused purely on the **FastAPI → OpenAPI → TypeScript** contract
pipeline:

```text
//backend:openapi (python_workspace)
  └─ exports sorted openapi.json (deterministic = True) + offline SQLite pytest
        │
        ▼  data = {"//backend:openapi": "openapi.json"}
//frontend:client (npm_workspace)
  └─ runs upstream @hey-api/openapi-ts (`openapi-ts`, deterministic = True)
     producing frontend/src/client/ (kept out of Git)
        │
        ▼  data = {"//frontend:client": "src/client"}
        │  node_modules = "//frontend:client[env]" (single npm ci)
//frontend:app (npm_workspace)
  └─ runs upstream `tsc -p tsconfig.build.json` (`typecheck`, deterministic = True)
```

## Layout

- `sources/BUILD.anneal` — digest-pinned `github_repository` for
  `fastapi/full-stack-fastapi-template` commit
  `2eb8f5b624e60d4074318dec6f33400080eceef9` (`sha256` pinned) plus `tar_pkg`
  export target.
- `overlay/anneal.toml` — configures `[[materialize]]` for `//frontend:app`
  (so `anneal setup` materializes `frontend/src/client/` into a Git-ignored
  path for editors) and `[[verify.required]]` (`kind = "check"`,
  `when = ["//backend:openapi"]`).
- `overlay/backend/BUILD` — locked Python 3.13 `python_workspace` exporting
  `openapi.json` and running offline SQLite FastAPI `TestClient` tests.
- `overlay/frontend/BUILD` — locked `npm_workspace` targets for
  `@hey-api/openapi-ts` and `tsc -p tsconfig.build.json` sharing one
  `node_modules` tree via `node_modules = "//frontend:client[env]"`.
- Python 3.13 locked dependencies (`backend/pyproject.toml` and
  `backend/uv.lock`) are sourced read-only from the corpus adoption patch
  (`scripts/fixtures/corpus/patches/fastapi-adopt.patch`) and SHA-256 verified
  by the runner before use.

## Run

Use the opt-in runner inside `nix develop`:

```sh
nix develop --command python3 scripts/contracts-openapi/run.py \
  --anneal target/debug/anneal
```

Offline verification (no Anneal binary or network required):

```sh
nix develop --command python3 scripts/contracts-openapi/run.py \
  --replay docs/benchmarks/contracts-openapi.jsonl
nix develop --command python3 -m unittest discover \
  -s scripts/contracts-openapi -p 'test_*.py'
```
