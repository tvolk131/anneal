#!/usr/bin/env bash
# Build the release archive dist/polyglot-release.tar.gz:
#   bin/api-server, share/web/{manifest.json,index.html}, etc/app.json, types/api-types.ts
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"
tools/gen.sh > /dev/null
cargo build --offline --locked --quiet --manifest-path api/Cargo.toml -p polyglot-server --bin api-server
(cd web && pnpm install --offline --frozen-lockfile --silent && pnpm run --silent build)

stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT
pkg="$stage/polyglot-release"
mkdir -p "$pkg/bin" "$pkg/etc" "$pkg/share/web" "$pkg/types"
install -m 0755 api/target/debug/api-server "$pkg/bin/api-server"
install -m 0644 web/dist/manifest.json web/dist/index.html "$pkg/share/web/"
install -m 0644 api/crates/core/generated/app.json "$pkg/etc/app.json"
install -m 0644 web/packages/client/generated/api-types.ts "$pkg/types/api-types.ts"

mkdir -p dist
tar --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner \
  -C "$stage" -czf dist/polyglot-release.tar.gz polyglot-release
echo "wrote dist/polyglot-release.tar.gz"
