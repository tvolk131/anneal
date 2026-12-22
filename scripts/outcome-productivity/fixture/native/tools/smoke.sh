#!/usr/bin/env bash
# Release smoke check: inspect and run the archived service.
# Usage: tools/smoke.sh [dist/polyglot-release.tar.gz]
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
archive="$(cd "$root" && realpath "${1:-dist/polyglot-release.tar.gz}")"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
cd "$work"
tar tzf "$archive" > contents.txt
for member in bin/api-server etc/app.json types/api-types.ts share/web/manifest.json share/web/index.html; do
  grep -F "polyglot-release/$member" contents.txt > /dev/null || { echo "missing $member" >&2; exit 1; }
done
if grep -F '.rlib' contents.txt > /dev/null; then echo 'unexpected .rlib leaked into release bundle' >&2; exit 1; fi
if grep -F 'ts-export' contents.txt > /dev/null; then echo 'unexpected ts-export helper leaked into release bundle' >&2; exit 1; fi
mkdir -p unpacked
tar xzf "$archive" -C unpacked
test -x unpacked/polyglot-release/bin/api-server
unpacked/polyglot-release/bin/api-server --health | grep -F '"service_name":"anneal-polyglot-demo"' > /dev/null
echo 'release bundle verified'
