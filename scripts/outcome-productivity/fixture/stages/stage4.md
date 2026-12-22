# Stage 4 of 4 — Release preparation

1. **Version command**: `api-server --version` prints exactly one line
   `<service_name> api <api_version> schema <schema_version>`, for example
   `anneal-polyglot-demo api 2 schema 2`, using values from the
   configuration and the Rust schema constant.
2. **API version**: bump `api_version` in `config/app.ncl` to `2` and
   update anything that depended on the old value.
3. **Release bundle**: the project's release archive
   `polyglot-release.tar.gz` must additionally contain
   `polyglot-release/etc/catalog.json`, holding the output of
   `api-server --catalog` built from the same sources.
4. **Release smoke check**: extend the project's existing release smoke
   check so that it fails if `etc/catalog.json` is missing from the
   archive or disagrees with the catalog produced by the archived
   `bin/api-server --catalog`.
5. Every check must pass. When you are done, submit, then write your final
   report.
