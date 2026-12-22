#!/usr/bin/env bash
# Linux RAM-sandbox study in a disposable, memory-limited Docker container.
#
# Writable host state: only $ANNEAL_RAM_OUT (default
# target/virtualization/linux-ram). The container gets --memory=1g with no
# swap, so tmpfs pressure and OOM kills stay inside it. Scratch lives in an
# anonymous volume (/vol, removed with the container) and is capped by the
# harness at SCRATCH_CAP_MIB (default 1800). tmpfs mounts and cgroups are
# created inside the container's own namespaces. The Nix volume, when present,
# is mounted read-only only for bubblewrap >= 0.9 (needed for overlays).
#
# While it runs, the host's memory-pressure level, swap and load are sampled
# read-only into host-pressure.jsonl.
#
# Knobs: REPS=5 CONC_REPS=2 WORKERS="1 5 15 30" ONLY="single conc exhaust fallback"
set -euo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
image="${ANNEAL_LINUX_SANDBOX_IMAGE:-anneal-linux-sandbox-test}"
out="${ANNEAL_RAM_OUT:-$repo/target/virtualization/linux-ram}"
nix_volume="${ANNEAL_LINUX_NIX_VOLUME:-anneal-linux-sandbox-nix}"

if ! docker image inspect "$image" >/dev/null 2>&1; then
  echo "missing image $image; build it with scripts/test-linux-sandbox-docker.sh" >&2
  exit 1
fi
mkdir -p "$out"
: > "$out/host-pressure.jsonl"

sample_host() {
  while :; do
    if [[ "$(uname)" == Darwin ]]; then
      printf '{"t":%s,"pressure_level":%s,"swap":"%s","load1":"%s"}\n' \
        "$(date +%s)" "$(sysctl -n kern.memorystatus_vm_pressure_level)" \
        "$(sysctl -n vm.swapusage | tr -s ' ')" \
        "$(sysctl -n vm.loadavg | awk '{print $2}')" >> "$out/host-pressure.jsonl"
    else
      printf '{"t":%s,"psi":"%s"}\n' "$(date +%s)" \
        "$(head -1 /proc/pressure/memory)" >> "$out/host-pressure.jsonl"
    fi
    sleep 5
  done
}
sample_host &
sampler=$!
trap 'kill $sampler 2>/dev/null || true' EXIT

args=(
  --rm
  --privileged # bwrap userns, tmpfs mounts and cgroup delegation inside the container
  --memory=1g --memory-swap=1g
  -v /vol
  -v "$repo/scripts/virtualization-ram:/opt/ram-src:ro"
  -v "$out:/results"
  -e "REPS=${REPS:-5}" -e "CONC_REPS=${CONC_REPS:-2}"
  -e "WORKERS=${WORKERS:-1 5 15 30}"
  -e "ONLY=${ONLY:-single conc exhaust fallback}"
  -e "SCRATCH_CAP_MIB=${SCRATCH_CAP_MIB:-1800}"
)
if docker volume inspect "$nix_volume" >/dev/null 2>&1; then
  args+=(-v "$nix_volume:/nix:ro")
fi

docker run "${args[@]}" "$image" \
  bash -c 'mkdir -p /vol/bench && python3 -I /opt/ram-src/bench.py; rc=$?;
           du -sh /vol/bench 2>/dev/null | sed "s/\t.*//; s/^/scratch at exit (volume, discarded): /"; exit $rc'
echo "results: $out/results.jsonl $out/host-pressure.jsonl"
