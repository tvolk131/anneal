#!/usr/bin/env bash
# Measure sealed Linux launch cost against the number of read-only inputs,
# through the real executor, inside the Linux sandbox Docker image.
#
#   scripts/virtualization-linux/bind-bench.sh LABEL [SIZES] [REPS] [LAYOUTS]
#
# LAYOUTS defaults to "nested flat-root flat-output"; "nested-opt-in" adds
# the keyed ANNEAL_LINUX_GROUP_READ_ONLY_INPUTS=1 grouping.
#
# Appends JSON lines to target/virtualization/linux-views/bind-bench.jsonl
# (mapped to /results in the container). Uses the shared harness wrapper
# target/virtualization/linux.sh and changes no Docker globals.
set -euo pipefail
label="${1:?label}"
sizes="${2:-0 250 1000 2000 3200}"
reps="${3:-3}"
layouts="${4:-nested flat-root flat-output}"
cd "$(dirname "${BASH_SOURCE[0]}")/../.."
bash target/virtualization/linux.sh views "
export ANNEAL_BIND_BENCH_LABEL='$label' ANNEAL_BIND_BENCH_SIZES='$sizes' ANNEAL_BIND_BENCH_REPS='$reps' ANNEAL_BIND_BENCH_LAYOUTS='$layouts'
export ANNEAL_BIND_BENCH_OUT=/results/bind-bench.jsonl
bwrap --version
uname -r
cargo test --locked --offline -j2 -p anneal-exec --test linux_sandbox bench_read_only_input_binds -- --ignored --nocapture"
