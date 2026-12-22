# Polyglot Service

A small polyglot monorepo: a Nickel configuration feeds a Rust service and
a TypeScript web workspace, and a release archive bundles them.

```text
config/app.ncl (+ schema.ncl)  --nickel export-->  app.json
    |-> api/crates/core/generated/app.json          (embedded by Rust)
    |-> web/packages/app/generated/app-config.json  (read by the web app)

api/ (Cargo workspace)
    crates/core    shared domain types, TypeScript export
    crates/server  bin api-server, bin ts-export
        ts-export -> web/packages/client/generated/api-types.ts

web/ (pnpm workspace)
    packages/client (@polyglot/client)  validation, health, catalog
    packages/app    (@polyglot/app)     tests and static build -> web/dist

dist/polyglot-release.tar.gz
    bin/api-server, share/web/, etc/app.json, types/api-types.ts
```

See `DEVELOPING.md` for the commands.
