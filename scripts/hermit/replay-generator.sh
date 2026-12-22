#!/usr/bin/env bash
# Exercise the generators directly on native x86-64 Linux, independent of
# the Anneal CLI. Run from the repository root with the pinned Hermit in PATH.
set -eu
test "$(uname -sm)" = "Linux x86_64" || { echo "requires Linux x86_64" >&2; exit 2; }
hermit_bin=${ANNEAL_HERMIT_BIN:-hermit}
"$hermit_bin" --version
"$hermit_bin" host-capabilities --json
node scripts/wasm-research/build_api_generator.mjs --check
node scripts/wasm-research/build_schema_generator.mjs --check
cd examples/wasm-generator
# Hermit has its own /tmp. Use a private directory in the shared working tree.
work=$(mktemp -d .replay.XXXXXXXX)
trap 'rm -rf -- "$work"' EXIT
native=${1:-"$work/api-gen"}
if [ "$#" -eq 0 ]; then
    cc -O2 -std=c99 -Wall -Wextra -Werror native/api_contract_codegen.c -o "$native"
fi
strict() {
    timeout -k 3 30 "$hermit_bin" --backend=ptrace run --strict \
        --epoch=2000-01-01T00:00:00Z --seed=0 --sched-seed=0 \
        --sequentialize-threads --deterministic-io --cpu-profile=x86-64-v2 \
        --network=local --base-env=host --manifest=never -- "$@"
}
wasm() {
    output=$1
    shift
    "$@" runtime/runner.mjs --wasm generators/api_contract_codegen.wasm \
        --input api/users.api --input api/orders.api --input api/catalog.api \
        --input api/billing.api --input api/auth.api --max-memory-pages 16 \
        --fuel-limit 5000000 --max-call-depth 64 --timeout-ms 2000 \
        --max-output-bytes 524288 --out "$output.mjs" --receipt "$output.json"
}
for i in 1 2 3; do
    node runtime/runner.mjs --wasm generators/schema_codegen.wasm \
        --input schemas/users.schema --input schemas/orders.schema \
        --max-memory-pages 16 --fuel-limit 500000 --max-call-depth 64 \
        --timeout-ms 2000 --max-output-bytes 65536 \
        --out "$work/schema-$i.mjs" --receipt "$work/schema-$i.json"
    wasm "$work/direct-$i" node
    strict "$native" --input api/auth.api --input api/billing.api --input api/catalog.api \
        --input api/orders.api --input api/users.api \
        --out "$work/native-$i.mjs" --receipt "$work/native-$i.json"
    wasm "$work/strict-$i" strict node --single-threaded --no-wasm-tier-up --no-concurrent-recompilation
    for suffix in mjs json; do
        cmp "$work/schema-1.$suffix" "$work/schema-$i.$suffix"
        cmp "$work/direct-1.$suffix" "$work/direct-$i.$suffix"
        cmp "$work/direct-1.$suffix" "$work/strict-$i.$suffix"
        cmp "$work/native-1.$suffix" "$work/native-$i.$suffix"
    done
    cmp "$work/direct-1.mjs" "$work/native-$i.mjs"
done
sha256sum "$work"/*.mjs "$work"/*.json
