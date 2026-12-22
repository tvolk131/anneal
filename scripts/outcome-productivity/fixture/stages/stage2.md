# Stage 2 of 4 — Validation and API schema version 2

1. **Schema version**: bump the API schema version to `2`. It must appear
   as `"schema_version":2` in `api-server --health` and as
   `API_SCHEMA_VERSION = 2` in the generated TypeScript module.
2. **Configuration contract**: `pagination.max_page_size` must be an
   integer from 1 to 500 inclusive. Evaluating `config/app.ncl` with a
   value outside that range, or with a non-integer such as `2.5`, must
   fail in Nickel.
3. **TypeScript validation**: `validateConfig` throws an `Error` whose
   message contains `max_page_size` when `pagination.max_page_size` is
   missing, not an integer, or outside 1..500.
4. **Page size requests, with identical rules in both languages**
   - Rust: `api-server --page-size <N>` prints a single JSON object
     `{"requested":N,"effective":E}` where `E = min(N, max_page_size)`.
     If `<N>` is not an integer of at least 1, it prints an error that
     contains `page size` to stderr and exits with status 2.
   - TypeScript: export `effectivePageSize(config, requested)` from
     `@polyglot/client`, returning the same `E` and throwing an `Error`
     whose message contains `page size` for a non-integer or a value
     below 1.
5. **Tests**: add Rust and TypeScript tests for these rules. Update any
   existing test that the version bump invalidates. All checks must pass.
