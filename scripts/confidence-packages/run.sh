#!/bin/sh
# Compare Anneal's pnpm, npm and uv rules with the native package managers.
#
#   scripts/confidence-packages/run.sh [--self-test] [--only NAME]... [--record]
#
# Runs inside the dev profile (entered automatically unless
# ANNEAL_TOOLCHAIN_MANIFEST is already set). Every package manager cache,
# project and Anneal store lives under $CONFIDENCE_PACKAGES_WORK (default
# target/confidence/packages/harness), in a fresh temporary subdirectory. Needs network
# access to registry.npmjs.org and pypi.org, and an anneal binary built from
# this checkout (default target/debug/anneal; override with $ANNEAL).
# --record writes docs/benchmarks/confidence-packages.{jsonl,md}.
set -eu
repo=$(cd "$(dirname "$0")/../.." && pwd)
if [ -z "${ANNEAL_TOOLCHAIN_MANIFEST:-}" ]; then
    exec nix develop "$repo" --command sh "$0" "$@"
fi
work=${CONFIDENCE_PACKAGES_WORK:-$repo/target/confidence/packages/harness}
anneal=${ANNEAL:-$repo/target/debug/anneal}
exec python3 -B "$repo/scripts/confidence-packages/harness.py" --work "$work" --anneal "$anneal" "$@"
