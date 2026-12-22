#!/usr/bin/env bash
# Focused Linux sandbox checks for the writable-tree overlay and bind
# planning, in the existing sandbox container (bubblewrap from the locked Nix
# shell). Usage: scripts/confidence-linux/run.sh LABEL [STEP...]
# Steps: unit (sandbox lib tests), overlay (executor overlay test),
# sandbox (linux_sandbox), clippy. Default: unit overlay sandbox.
# Logs land in target/confidence/linux/LABEL/. Cargo runs offline, -j2.
set -euo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
label="${1:?usage: run.sh LABEL [STEP...]}"
shift
steps="${*:-unit overlay sandbox}"

commands=""
for step in $steps; do
  case "$step" in
    unit) cmd="cargo test -j2 -p anneal-exec --lib sandbox:: -- --nocapture" ;;
    overlay) cmd="cargo test -j2 -p anneal-exec --test virtualization_overlay -- --nocapture" ;;
    sandbox) cmd="cargo test -j2 -p anneal-exec --test linux_sandbox" ;;
    clippy) cmd="cargo clippy -j2 -p anneal-exec --all-targets" ;;
    *) echo "unknown step: $step" >&2; exit 2 ;;
  esac
  commands+="echo \"== $step: $cmd\"; { $cmd; } >/results/$step.log 2>&1; echo \"$step exit \$?\" | tee -a /results/summary.txt; tail -5 /results/$step.log
"
done

export ANNEAL_LINUX_RESULTS_DIR="$repo/target/confidence/linux/$label"
export ANNEAL_LINUX_NIX=1
# Make the overlay tests fail rather than skip if the probe cannot mount.
export ANNEAL_LINUX_SANDBOX_COMMAND="set -uo pipefail
export CARGO_NET_OFFLINE=true CARGO_BUILD_JOBS=2 RUST_TEST_THREADS=2
export ANNEAL_REQUIRE_TEST_OVERLAY=1
: > /results/summary.txt
$commands"
exec "$repo/scripts/test-linux-sandbox-docker.sh"
