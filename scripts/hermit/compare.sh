#!/usr/bin/env bash
set -euo pipefail

# Reproducible controlled-execution comparison entrypoint:
# - Verifies checked-in restricted Wasm binaries match their offline builders.
# - Runs offline unit, adversarial boundary, and Wasm-vs-C99 differential tests.
# - Runs multi-scale correctness & latency benchmarks (restricted Wasm vs C99 native)
#   and cold Anneal perturbation replay across `standard`, `normalized`, and optional
#   strict `hermit` (Linux x86_64 with pinned ANNEAL_HERMIT_BIN + ANNEAL_HERMIT_SHA256;
#   honest fail-closed `unsupported` status everywhere else).
# - Optionally compares the resulting JSON report against a baseline report from
#   another platform/architecture (`--compare-against <baseline.json>`).

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo_root="$(cd "$script_dir/../.." && pwd)"

anneal_bin="${ANNEAL_BIN:-$repo_root/target/assurance/anneal}"
replicates=3
bench_iters=15
json_out=""
compare_against=""
require_enforced=0
require_hermit=0
skip_hermit=0
skip_tests=0

usage() {
  cat <<'EOF'
Usage: scripts/hermit/compare.sh [OPTIONS]

Options:
  --anneal <path>              Path to Anneal binary (default: target/assurance/anneal)
  --replicates <N>             Cold Anneal perturbation replicates (default: 3)
  --bench-iters <N>            Microbenchmark iterations per scale (default: 15)
  --json-out <path>            Write JSON comparison report to path
  --compare-against <path>     Compare generated report against another host's baseline JSON
  --require-enforced           Pass --require-enforced to Anneal (Linux bubblewrap CI posture)
  --require-hermit             Fail closed if strict Hermit is unsupported or unconfigured
  --skip-hermit                Skip Hermit probe/execution entirely
  --skip-tests                 Skip node:test suite and run only the comparison harness
  -h, --help                   Show this help
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --anneal)
      anneal_bin="$2"
      shift 2
      ;;
    --replicates)
      replicates="$2"
      shift 2
      ;;
    --bench-iters)
      bench_iters="$2"
      shift 2
      ;;
    --json-out)
      json_out="$2"
      shift 2
      ;;
    --compare-against)
      compare_against="$2"
      shift 2
      ;;
    --require-enforced)
      require_enforced=1
      shift
      ;;
    --require-hermit)
      require_hermit=1
      shift
      ;;
    --skip-hermit)
      skip_hermit=1
      shift
      ;;
    --skip-tests)
      skip_tests=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown option: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

run_all() {
  cd "$repo_root"
  local tmp_dir=""
  tmp_dir="$(mktemp -d "${TMPDIR:-/tmp}/anneal-hermit-compare.XXXXXX")"
  trap 'if [[ -n "${tmp_dir:-}" ]]; then rm -rf "$tmp_dir"; fi' EXIT

  local report_file="$json_out"
  if [[ -z "$report_file" ]]; then
    report_file="$tmp_dir/report.json"
  fi

  node scripts/wasm-research/build_schema_generator.mjs --check >&2
  node scripts/wasm-research/build_api_generator.mjs --check >&2

  if [[ "$skip_tests" -eq 0 ]]; then
    node --test scripts/wasm-research/test_wasm_research.mjs >&2
  fi

  local harness_args=(
    scripts/wasm-research/compare_controlled_execution.mjs
    --anneal "$anneal_bin"
    --replicates "$replicates"
    --bench-iters "$bench_iters"
    --json-out "$report_file"
  )
  if [[ "$require_enforced" -eq 1 ]]; then
    harness_args+=(--require-enforced)
  fi
  if [[ "$require_hermit" -eq 1 ]]; then
    harness_args+=(--require-hermit)
  fi
  if [[ "$skip_hermit" -eq 1 ]]; then
    harness_args+=(--skip-hermit)
  fi

  if [[ -n "$compare_against" ]]; then
    node "${harness_args[@]}" >/dev/null
    echo "=== Cross-platform diff (${compare_against} vs current host) ===" >&2
    node scripts/wasm-research/compare_controlled_execution.mjs \
      --compare "$compare_against" "$report_file"
  else
    node "${harness_args[@]}"
  fi
}

if [[ -n "${ANNEAL_TOOLCHAIN_MANIFEST:-}" ]]; then
  run_all
else
  exec nix develop --command bash "$0" \
    --anneal "$anneal_bin" \
    --replicates "$replicates" \
    --bench-iters "$bench_iters" \
    ${json_out:+--json-out "$json_out"} \
    ${compare_against:+--compare-against "$compare_against"} \
    $( [[ "$require_enforced" -eq 1 ]] && echo "--require-enforced" ) \
    $( [[ "$require_hermit" -eq 1 ]] && echo "--require-hermit" ) \
    $( [[ "$skip_hermit" -eq 1 ]] && echo "--skip-hermit" ) \
    $( [[ "$skip_tests" -eq 1 ]] && echo "--skip-tests" )
fi
