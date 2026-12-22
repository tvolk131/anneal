#!/usr/bin/env bash
# Supplemental x86-64 measurement. Normal feature detection skips RDRAND
# under Hermit's x86-64-v2 profile. Test what the CPU actually executes.
set -euo pipefail
if [[ $(uname -sm) != "Linux x86_64" ]]; then
  echo "requires Linux x86-64" >&2
  exit 1
fi
anneal=$(command -v "${ANNEAL_BIN:-anneal}")
anneal=$(readlink -f "$anneal")
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cd "$work"
echo >anneal.toml
cat >probe.c <<'C'
#include <stdint.h>
#include <stdio.h>
#include <signal.h>
#include <unistd.h>

static void unsupported(int sig) {
    (void)sig;
    _exit(77);
}

int main(void) {
    signal(SIGILL, unsupported);
    uint64_t samples[4];
    for (int i = 0; i < 4; ++i) {
        int ready = 0;
        for (int retry = 0; retry < 16 && !ready; ++retry) {
            uint64_t value;
            __asm__ volatile ("rdrand %0" : "=r"(value), "=@ccc"(ready));
            if (ready) samples[i] = value;
        }
        if (!ready) return 78;
    }
    return fwrite(samples, sizeof(samples), 1, stdout) == 1 ? 0 : 1;
}
C
cat >BUILD <<'BUILD'
genrule(
    name = "direct",
    srcs = ["probe.c"],
    outs = ["direct.sha"],
    toolchains = ["rust"],
    deterministic = True,
    cmd = "set -eu -o pipefail; cc -O2 probe.c -o probe; ./probe | sha256sum > direct.sha; rm probe",
)
BUILD
unset ANNEAL_REMOTE_CACHE
for policy in normalized hermit; do
  for i in 1 2 3; do
    result="$work/$policy-$i"
    "$anneal" --execution-policy "$policy" --require-enforced \
      --store-dir "$result-store" build //:direct --out "$result" >&2
    read -r digest _ <"$result"
    printf '%s %s %s\n' "$policy" "$i" "$digest"
  done
done
