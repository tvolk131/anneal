#!/usr/bin/env bash
set -euo pipefail

# End-to-end runnable smoke test for Anneal's opt-in Hermit prototype on a
# supported Linux x86_64 host.
#
# Prerequisites:
#   - Linux x86_64 host with unprivileged user/PID/mount/UTS/net namespaces,
#     parent-child ptrace, seccomp without an inherited outer filter, and bwrap.
#   - Pinned ANNEAL_HERMIT_BIN and ANNEAL_HERMIT_SHA256 (plus ANNEAL_HERMIT_ROOTS
#     for dynamically linked Nix binaries; see scripts/hermit/install-nix.sh).
#
# Fails closed on unsupported platforms (never emulates or fakes success).

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo_root="$(cd "$script_dir/../.." && pwd)"
# shellcheck source=scripts/hermit/pin.env
source "$script_dir/pin.env"

os="$(uname -s)"
arch="$(uname -m)"
if [[ "$os" != "Linux" || "$arch" != "x86_64" ]]; then
  echo "error: Hermit smoke test requires Linux x86_64 (current host: ${os}/${arch}); refusing to emulate or skip as success" >&2
  exit 1
fi

if [[ -z "${ANNEAL_HERMIT_BIN:-}" || -z "${ANNEAL_HERMIT_SHA256:-}" ]]; then
  echo "error: set ANNEAL_HERMIT_BIN and ANNEAL_HERMIT_SHA256 (plus ANNEAL_HERMIT_ROOTS if dynamically linked); see docs/hermit.md" >&2
  exit 1
fi

cd "$repo_root"
# Exercise the actual executor so this probe cannot drift from its sandbox,
# command, policy, environment or cache behavior.
run_smoke() {
  cargo test --locked -p anneal-exec --lib hermit
  cargo test --locked -p anneal-exec --test hermit
  cargo test --locked -p anneal-cli --test determinism strict_hermit_smoke -- --ignored --exact
}

if [[ -n "${ANNEAL_TOOLCHAIN_MANIFEST:-}" ]]; then
  run_smoke
else
  nix develop --command bash -ec "$(declare -f run_smoke); run_smoke"
fi
