#!/usr/bin/env bash
# Regenerate the ignored inputs shared by Rust and TypeScript:
#   config/app.ncl  -> api/crates/core/generated/app.json
#                   -> web/packages/app/generated/app-config.json
#   ts-export (Rust) -> web/packages/client/generated/api-types.ts
# Files are only rewritten when their content changes.
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"

replace_if_changed() {
  if [ -f "$2" ] && cmp -s "$1" "$2"; then rm -f "$1"; else mkdir -p "$(dirname "$2")"; mv "$1" "$2"; fi
}

tmp="$(mktemp)"
nickel export --format json config/app.ncl > "$tmp"
cp "$tmp" "$tmp.web"
replace_if_changed "$tmp" api/crates/core/generated/app.json
replace_if_changed "$tmp.web" web/packages/app/generated/app-config.json

cargo build --offline --locked --quiet --manifest-path api/Cargo.toml -p polyglot-server --bin ts-export
tmp="$(mktemp)"
api/target/debug/ts-export > "$tmp"
replace_if_changed "$tmp" web/packages/client/generated/api-types.ts
echo "generated inputs are up to date"
