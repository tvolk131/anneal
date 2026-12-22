# Stage 1 of 4 — Pagination settings and an export feature flag

Product wants paginated listings and a new "Data Export" feature that is
switched off by default. Implement it end to end.

1. **Configuration** (`config/schema.ncl`, `config/app.ncl`)
   - Add a top-level record `pagination` with a numeric field
     `max_page_size`, set to `50`.
   - Add a boolean feature flag `features.export`, set to `false`.
2. **Rust** (`api/`)
   - The Rust configuration types must carry the new fields, and the
     generated TypeScript module (produced by the `ts-export` binary) must
     contain an interface `PaginationConfig` with `max_page_size: number`,
     a field `pagination: PaginationConfig` on `AppConfig`, a field
     `export: boolean` on `FeatureFlags`, and `"pagination"` in
     `REQUIRED_CONFIG_KEYS`.
   - New command: `api-server --catalog` prints the catalog as a single
     JSON array of `{"id", "title", "enabled"}` objects, in this order:
     `search` ("Full-Text Search"), `audit` ("Audit Log"),
     `export` ("Data Export"). `enabled` comes from the matching feature
     flag in the configuration (`search`, `audit_log`, `export`).
     Values must be read from the configuration, not hard-coded.
3. **Web** (`web/`)
   - `buildCatalog` in `@polyglot/client` returns the same three items as
     `api-server --catalog`, in the same order.
   - `validateConfig` rejects a configuration without `pagination`.
   - The web build's `dist/manifest.json` gains a top-level `"pageSize"`
     equal to `pagination.max_page_size`.
4. **Tests**: add Rust and TypeScript tests for the new behaviour. Every
   existing check must still pass.
