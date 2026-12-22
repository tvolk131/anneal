#!/usr/bin/env bash
# Compare Linux sandbox staging strategies in a disposable Docker container.
#
# Writable host state: only $ANNEAL_ARCH_LINUX_OUT (default
# target/architecture/linux). Everything else lives in an anonymous volume
# (/vol, real ext4, removed with the container) or a tmpfs. The repo is
# mounted read-only and the Nix volume, when present, read-only.
#
# Knobs: SIZES="2000 20000" REPS=5 GUARD_FILES=600
set -euo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
image="${ANNEAL_LINUX_SANDBOX_IMAGE:-anneal-linux-sandbox-test}"
out="${ANNEAL_ARCH_LINUX_OUT:-$repo/target/architecture/linux}"
nix_volume="${ANNEAL_LINUX_NIX_VOLUME:-anneal-linux-sandbox-nix}"

if ! docker image inspect "$image" >/dev/null 2>&1; then
  echo "missing image $image; build it with scripts/test-linux-sandbox-docker.sh" >&2
  exit 1
fi
mkdir -p "$out"

args=(
  --rm
  --privileged # same as test-linux-sandbox-docker.sh; trials drop to uid 1000
  -v /vol
  --tmpfs /mem:size=256m,mode=1777
  -v "$repo/scripts/architecture-linux:/bench:ro"
  -v "$out:/results"
  -e "SIZES=${SIZES:-2000 20000}"
  -e "REPS=${REPS:-5}"
  -e "GUARD_FILES=${GUARD_FILES:-600}"
)
# bubblewrap >= 0.9 is needed for overlays; Debian bookworm ships 0.8.0.
if docker volume inspect "$nix_volume" >/dev/null 2>&1; then
  args+=(-v "$nix_volume:/nix:ro")
fi

docker run "${args[@]}" "$image" bash /bench/entry.sh
echo "results: $out/results.jsonl $out/summary.md"
