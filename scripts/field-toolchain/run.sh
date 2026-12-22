#!/usr/bin/env bash
# Field smoke: first-use toolchain failure scenarios, frozen baseline vs candidate.
#
#   scripts/field-toolchain/run.sh [BEFORE_BIN] [AFTER_BIN]
#
# Defaults: target/field/before/anneal vs target/debug/anneal. Run inside
# `nix develop` so the "provisioned" scenario can use the real manifest.
# Writes only under target/field/toolchain (isolated HOME, caches, workspaces);
# never enables host toolchains, never touches the network.
set -euo pipefail
repo=$(cd "$(dirname "$0")/../.." && pwd)
before=${1:-$repo/target/field/before/anneal}
after=${2:-$repo/target/debug/anneal}
case $before in /*) ;; *) before=$PWD/$before ;; esac
case $after in /*) ;; *) after=$PWD/$after ;; esac
out=$repo/target/field/toolchain
real_manifest=${ANNEAL_TOOLCHAIN_MANIFEST:-}
rm -rf "$out/runs"; mkdir -p "$out/runs"
evidence=$out/evidence.jsonl; : > "$evidence"

mkws() { # dir rust_pin
  mkdir -p "$1/src"
  printf '[package]\nname = "p"\nversion = "0.1.0"\nedition = "2021"\n' > "$1/Cargo.toml"
  printf 'version = 4\n\n[[package]]\nname = "p"\nversion = "0.1.0"\n' > "$1/Cargo.lock"
  printf 'pub fn two() -> u8 { 2 }\n#[cfg(test)]\nmod t { #[test] fn ok() { assert_eq!(super::two(), 2); } }\n' > "$1/src/lib.rs"
  printf 'cargo_workspace(name = "p")\n' > "$1/BUILD"
  [ -n "${2:-}" ] && printf '[toolchain]\nchannel = "%s"\n' "$2" > "$1/rust-toolchain.toml"
  return 0
}

scenario() { # name manifest_body(or @real/@none/@missing) rust_pin anneal_toml
  local name=$1 body=$2 pin=$3 toml=$4
  for side in before after; do
    local bin=$before; [ $side = after ] && bin=$after
    local d=$out/runs/$name/$side; mkdir -p "$d/home"; mkws "$d/ws" "$pin"
    [ -n "$toml" ] && printf '%b' "$toml" > "$d/ws/anneal.toml"
    local m=""
    case $body in
      @none) ;;
      @missing) m=$d/absent.json ;;
      @real) m=$real_manifest ;;
      *) m=$d/manifest.json; printf '%s' "$body" > "$m" ;;
    esac
    local envs=(env -u ANNEAL_HOST_TOOLCHAINS -u ANNEAL_TOOLCHAIN_MANIFEST HOME="$d/home" XDG_CACHE_HOME="$d/home/cache" ANNEAL_TOOLCHAIN_CACHE="$d/home/tc")
    [ -n "$m" ] && envs+=(ANNEAL_TOOLCHAIN_MANIFEST="$m")
    (cd "$d/ws" && "${envs[@]}" "$bin" doctor --json > "$d/doctor.json" 2> "$d/doctor.err"; echo $? > "$d/doctor.code") || true
    (cd "$d/ws" && "${envs[@]}" "$bin" toolchain doctor --json > "$d/tdoctor.json" 2> "$d/tdoctor.err"; echo $? > "$d/tdoctor.code") || true
    local t0=$(date +%s)
    (cd "$d/ws" && "${envs[@]}" "$bin" verify --full > "$d/verify.out" 2> "$d/verify.err"; echo $? > "$d/verify.code") || true
    local secs=$(( $(date +%s) - t0 ))
    python3 -I - "$name" "$side" "$d" "$secs" >> "$evidence" <<'PY'
import json, sys, pathlib
name, side, d, secs = sys.argv[1], sys.argv[2], pathlib.Path(sys.argv[3]), int(sys.argv[4])
def load(p):
    try: return json.loads((d/p).read_text())
    except Exception: return None
doc, td = load("doctor.json"), load("tdoctor.json")
err = (d/"verify.err").read_text().strip().splitlines()
print(json.dumps({
  "scenario": name, "side": side,
  "doctor_exit": int((d/"doctor.code").read_text()),
  "doctor_issues": (doc or {}).get("issues"),
  "doctor_actionable_steps": len((doc or {}).get("next_steps") or []),
  "toolchain_doctor_supported": td is not None,
  "codes": [x["code"] for x in (td or {}).get("diagnostics", [])],
  "plan": [x["run"] for x in (td or {}).get("plan", [])],
  "verify_exit": int((d/"verify.code").read_text()),
  "verify_error": err[-1][:240] if err else "",
  "verify_secs": secs,
}).replace(str(d), "<trial>"))
PY
  done
}

STALE='{"version":1,"toolchains":{"rust":{"read_only_roots":["/nix/store/0000000000000000000000000000000-gone-rustc-1.0.0"],"tools":{"cargo":"/nix/store/0000000000000000000000000000000-gone-rustc-1.0.0/bin/cargo","rustc":"/nix/store/0000000000000000000000000000000-gone-rustc-1.0.0/bin/rustc","cc":"/nix/store/0000000000000000000000000000000-gone-rustc-1.0.0/bin/cc"}}}}'
scenario no-provider        @none     1.85.0 ""
scenario manifest-missing   @missing  ""     ""
scenario manifest-invalid   '{bad'    ""     ""
scenario manifest-no-roots  '{"version":1,"toolchains":{"rust":{"tools":{"cargo":"/nix/store/aaaa-rust-1.85.0/bin/cargo"}}}}' "" ""
scenario manifest-stale     "$STALE"  ""     ""
scenario toml-invalid       @none     ""     '[toolchains\n'
scenario platform-uncovered @none     1.85.0 '[toolchains.rust]\ntools = { cargo = "bin/cargo", rustc = "bin/rustc", cc = "bin/cc" }\n[toolchains.rust.platforms.plan9-mips]\nurl = "https://example.invalid/rust-1.85.0.tar.xz"\nsha256 = "0000000000000000000000000000000000000000000000000000000000000000"\n'
if [ -n "$real_manifest" ]; then
  scenario provisioned        @real ""     ""
  scenario version-mismatch   @real 1.0.0  ""
fi
du -sh "$out" | awk '{print "scratch size: "$1}'
echo "evidence: $evidence"
