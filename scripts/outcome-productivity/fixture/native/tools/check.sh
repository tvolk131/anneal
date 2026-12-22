#!/usr/bin/env bash
# Full project check: generate inputs, config check, Rust tests, web tests
# and build, release archive and release smoke check.
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"
echo "== generate"; tools/gen.sh
echo "== config check"
for key in '"service_name"' '"api_version"' '"port"'; do
  grep -F "$key" api/crates/core/generated/app.json > /dev/null || { echo "config is missing $key" >&2; exit 1; }
done
echo "== rust tests"; cargo test --offline --locked --manifest-path api/Cargo.toml
echo "== web tests"; (cd web && pnpm install --offline --frozen-lockfile --silent && pnpm run test)
echo "== release"; tools/release.sh
echo "== release smoke"; tools/smoke.sh dist/polyglot-release.tar.gz
echo "all checks passed"
