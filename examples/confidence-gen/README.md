# Rust → OpenAPI → TypeScript → frontend with `anneal gen`

A standalone workspace for [generated copies](../../docs/generation.md).

- `api/` is a Rust crate. Its `openapi` binary prints the OpenAPI 3.1
  document described in `server/src/contract.rs`.
- `codegen/generate.mjs` turns that document into a dependency-free
  TypeScript client package.
- `web/` is a TypeScript frontend. It imports the package from
  `web/generated/client`, which is gitignored.
- `docs/openapi.json` is a committed copy of the document for reviewers,
  declared as a `tracked` group.

Use the Anneal development shell with Rust, Node and npm. Copy this
directory into its own Git repository first.

```sh
anneal verify --full     # builds and tests without any generated file in the checkout
anneal gen --check       # the client copy is missing (exit 1)
anneal gen               # write web/generated/client
(cd web && node --test src/app.test.ts)   # native tools now work
anneal gen --watch       # keep the copy current while you edit
```

Change `DEFAULT_QUANTITY` in `api/server/src/lib.rs` and run `anneal gen`.
The exporter is rebuilt, but the document is byte-identical, so the
generator and frontend are cached and every copy keeps its mtime. Add a
field in `contract.rs` instead: `anneal test //web:web` passes with the
new field, the checkout copy is unchanged, `anneal gen --check` reports
`models/Order.ts` and `docs/openapi.json` as stale, and `anneal gen`
rewrites only those two files.
