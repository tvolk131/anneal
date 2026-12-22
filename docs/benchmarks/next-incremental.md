# Incremental Optimization: Scoped Inputs for `npm_workspace`

This study measures the incremental speedup and soundness of optional scoped
script inputs (`srcs` / `scripts[name].inputs`) on `npm_workspace`, solving
integration item #1 from [`contracts-openapi.md`](contracts-openapi.md).

## Problem and optimization

In the real upstream [`fastapi/full-stack-fastapi-template` `0.8.0`](../../examples/contracts-openapi/sources/BUILD.anneal)
monorepo, `//frontend:client` (`@hey-api/openapi-ts`) and `//frontend:app`
(`tsc -p tsconfig.build.json`) live in the same `frontend/` package so they
share a single immutable `node_modules` installation (`node_modules = "//frontend:client[env]"`).

Previously, `npm_workspace` swept the entire `frontend/` package tree into
every script action. Editing any React/TypeScript UI file invalidated
`//frontend:client`'s `generate-client` action, forcing Anneal to stage a
private `node_modules` sandbox and re-execute `@hey-api/openapi-ts` on every UI
edit even though `generate-client` only reads `package.json`,
`package-lock.json`, `openapi-ts.config.ts`, `node_modules`, and routed
`openapi.json`.

With optional scoped inputs (`srcs = ["openapi-ts.config.ts"]` on
`//frontend:client`, or per-script `scripts["generate-client"]["inputs"]`),
Anneal stages **and** hashes only:

- `package.json`
- `package-lock.json` (when present in the package)
- the explicitly declared package-relative regular files (`openapi-ts.config.ts`)
- the immutable locked `node_modules` tree (`[env]`)
- routed `data` inputs (`openapi.json`)

Unlisted UI files are absent from both the action key and the sealed sandbox
(an undeclared read fails cleanly inside the sandbox instead of poisoning the
cache). Omitting `srcs` and `inputs` preserves the default full-package sweep
with no implicit narrowing.

## Method

[`scripts/next-incremental/run.py`](../../scripts/next-incremental/run.py)
runs inside `nix develop` against the digest-pinned upstream
`fastapi/full-stack-fastapi-template` `0.8.0` checkout
(`2eb8f5b624e60d4074318dec6f33400080eceef9`, SHA-256 `a4db2e35...`) using
isolated per-stage local stores (`ANNEAL_STORE_DIR=local`) inside
`target/next/incremental` (strictly `< 850 MiB` peak scratch, purged on exit):

1. **`export_openapi`**: exports canonical `openapi.json` directly from the
   upstream FastAPI app (`clean` and additive `contract_edit` states) via `uv`,
   matching the exact SHA-256 digests in [`contracts-openapi.md`](contracts-openapi.md)
   (`b8b0b5eee9...` and `b795d4c4e4...`), then deletes `.venv` before running
   frontend benchmarks so peak scratch stays well under `850 MiB`.
2. **`before` (unscoped baseline)**: `//frontend:client` without `srcs`
   (identical to `examples/contracts-openapi/overlay/frontend/BUILD`, executing
   the unchanged unscoped `script_actions` path) across `clean`, three valid UI
   edits (`AddItem.tsx`, `EditItem.tsx`, `_layout/items.tsx`), and a breaking
   UI edit (`AddItem.tsx` `TS2353`).
3. **`after` (scoped `srcs = ["openapi-ts.config.ts"]`)**: same `clean` + 4 UI
   phases, plus `config_edit` (editing `frontend/openapi-ts.config.ts`) and
   `contract_edit` (additive `summary: str | None = None` OpenAPI schema change)
   to verify sound invalidation.
4. **`after_cold`**: fresh empty local store on the `ui_edit_1` state to verify
   cold vs warm byte-for-byte parity.
5. **`native_parity`**: fresh checkout outside Anneal running native `npm ci`,
   `npm run generate-client`, and `npm run typecheck` across `clean`,
   `ui_edit_1`, `ui_breaking`, and `contract_edit`.

## Results (`darwin-arm64`, debug `target/debug/anneal`, Node `v22.22.3`, Python `3.13.13`)

Sanitized machine-readable evidence is recorded in
[`next-incremental.jsonl`](next-incremental.jsonl) (zero host paths, zero Nix
store paths). Overall peak scratch footprint was **582.6 MiB** (`export_openapi`
196.9 MiB, `before` 582.5 MiB, `after` 582.6 MiB, `after_cold` 582.4 MiB,
`native_parity` 330.6 MiB — well under the 850 MiB budget).

### Tool work avoided & wall-clock comparison on UI edits

| UI phase | Edited file | `before` `openapi-ts` | `after` `openapi-ts` | `before` wall ms | `after` wall ms | Saved ms | Speedup |
| --- | --- | --- | --- | ---: | ---: | ---: | ---: |
| `ui_edit_1` | `AddItem.tsx` | executed (`none`) | **skipped (`local`)** | 53,723 | 34,209 | -19,514 | 1.57x |
| `ui_edit_2` | `EditItem.tsx` | executed (`none`) | **skipped (`local`)** | 48,850 | 30,228 | -18,622 | 1.62x |
| `ui_edit_3` | `_layout/items.tsx` | executed (`none`) | **skipped (`local`)** | 46,008 | 20,772 | -25,236 | 2.21x |
| `ui_breaking` | `AddItem.tsx` (`TS2353`) | executed (`none`) | **skipped (`local`)** | 46,257 | 42,503 | -3,754 | 1.09x |
| **Median (all 4 UI phases)** | — | **4 / 4 executed** | **0 / 4 executed (4 avoided)** | **47,553.5** | **32,218.5** | **-15,335.0** | **1.48x** |

Across all 4 UI phases:
- **100% of `@hey-api/openapi-ts` executions avoided** (`4 -> 0` runs; executed
  actions per UI edit dropped from `2` to `1`, leaving only `tsc`).
- **Median verify wall time dropped 32.2%** (`47.6 s -> 32.2 s`, `1.48x` faster;
  across the 3 passing UI edits, median dropped `48.9 s -> 30.2 s`, `1.62x`).
  On macOS, avoiding the `generate-client` action saves both `@hey-api/openapi-ts`
  execution (`~0.8–1.3 s` native) and staging/cleanup of a second private CoW
  `node_modules` sandbox (`311` packages).
- `anneal setup --check` stayed fresh (`0`) across all passing UI edits.

### Sound invalidation (`after`)

| Phase | `openapi-ts` | `tsc` | Exit | `setup --check` before / after | `openapi.json` SHA | `src/client` SHA (9 files) |
| --- | --- | --- | ---: | --- | --- | --- |
| `clean` | executed (`none`) | executed (`none`) | 0 | 1 / 0 | `b8b0b5eee9` | `bf526e9260` |
| `config_edit` (`openapi-ts.config.ts`) | **executed (`none`)** | executed (`none`) | 0 | 0 / — | `b8b0b5eee9` | `bf526e9260` |
| `contract_edit` (additive OpenAPI) | **executed (`none`)** | **executed (`none`)** | 0 | 1 (`STALE`) / 0 | `b795d4c4e4` | `8ab5a7e8f5` |

### Cold vs warm & native parity

| Check | `openapi.json` SHA | `src/client` SHA (9 files) | `tsc` verdict & diagnostics |
| --- | --- | --- | --- |
| `before` (`clean`) | `b8b0b5eee9` | `bf526e9260` | pass (`0`) |
| `after` (warm `ui_edit_1`) | `b8b0b5eee9` | `bf526e9260` | pass (`0`) |
| `after_cold` (fresh store `ui_edit_1`) | `b8b0b5eee9` | `bf526e9260` | pass (`0`) |
| `native_parity` (`clean` & `ui_edit_1`) | `b8b0b5eee9` | `bf526e9260` | pass (`0`) |
| `after` vs `native_parity` (`contract_edit`) | `b795d4c4e4` == `b795d4c4e4` | `8ab5a7e8f5` == `8ab5a7e8f5` | pass (`0`) == pass (`0`) |
| `before` vs `after` vs `native_parity` (`ui_breaking`) | `b8b0b5eee9` | `bf526e9260` | fail: `1` error, `TS2353`, `src/components/Items/AddItem.tsx` (identical across all 3) |

## Scope and limitations

- **Baseline binary note**: a concurrent `target/` clean in the shared workspace
  removed `target/next/before/anneal` before the recorded run, so the `before`
  series ran the rebuilt `target/debug/anneal` binary against the unmodified
  unscoped `frontend/BUILD` (which delegates directly to the unchanged
  `pnpm_workspace::script_actions` codepath). Both `before` and `after` used the
  same debug binary profile for an apples-to-apples comparison.
- **Debug binary overhead**: wall-clock numbers were measured with debug
  `target/debug/anneal` on `darwin-arm64` (macOS Seatbelt `loud-best-effort`
  sandbox) under shared host load, which explains phase-to-phase wall variance
  (e.g. `ui_breaking` at `42.5 s` vs `ui_edit_3` at `20.8 s`); the deterministic
  tool-work metric (`4/4 -> 0/4` `openapi-ts` executions on UI edits) is exact.
- **Backend schema export**: to keep peak scratch well below the 850 MiB cap,
  `openapi.json` was exported live once from the real upstream FastAPI app and
  served via `genrule //backend:openapi` during the frontend incremental loops;
  full Python + npm end-to-end verification remains covered by
  [`contracts-openapi.md`](contracts-openapi.md).
- **Single-platform evidence**: recorded on `darwin-arm64`; Linux
  `--require-enforced` namespace execution was not run on this host.

## Reproduce

Run the full live benchmark inside `nix develop`:

```sh
nix develop --command python3 scripts/next-incremental/run.py \
  --after target/debug/anneal \
  --out docs/benchmarks/next-incremental.jsonl
```

Replay recorded evidence and run offline tests (no Anneal binary or network):

```sh
nix develop --command python3 scripts/next-incremental/run.py \
  --replay docs/benchmarks/next-incremental.jsonl
nix develop --command python3 -m unittest discover -v \
  -s scripts/next-incremental -p 'test_*.py'
```
