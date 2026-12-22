# Merged: metrics feature flag (from a teammate)

Summary of the teammate's change:

- Adds the boolean feature flag `features.metrics`, enabled (`true`) in
  `config/app.ncl`.
- The catalog gains a fourth item after `export`:
  `{"id": "metrics", "title": "Metrics", "enabled": <features.metrics>}`,
  in both `api-server --catalog` and the web `buildCatalog`.
- The generated TypeScript `FeatureFlags` gains `metrics: boolean`.
- New tests: `api/crates/server/tests/metrics.rs` and
  `web/packages/app/src/metrics.test.ts`. The web test script now runs every
  `packages/app/src/*.test.ts` file.
- Small tidy-ups in the web client.

The teammate ran out of time before finishing the implementation.
