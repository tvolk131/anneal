#!/usr/bin/env bash
# Runs inside the container as root only to create an unprivileged user.
# Every probe and trial runs as uid 1000, like Anneal on a developer host.
set -euo pipefail
id -u bench >/dev/null 2>&1 || useradd -u 1000 -M -d /vol bench
mkdir -p /vol/bench
chown 1000:1000 /vol/bench
setpriv --reuid=1000 --regid=1000 --clear-groups \
  python3 -I /bench/bench.py /vol/bench
# The host mount may not accept uid 1000 ownership; copy as root at the end.
cp /vol/bench/out/results.jsonl /vol/bench/out/summary.md /results/
du -sh /vol/bench 2>/dev/null | sed 's/\t.*//; s/^/scratch peak (volume, discarded): /'
