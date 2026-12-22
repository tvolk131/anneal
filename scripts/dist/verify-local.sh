#!/bin/sh
# End-to-end local verification against frozen local release binaries.
#
# Copies existing local release binaries (`target/next-final` by default, or
# `target/release`) into `target/dist-test/bins`, runs:
#   1. Dynamic linkage / portability audit (reporting any `/nix/store` links)
#   2. Strict portability check failure verification if non-portable links exist
#   3. Double deterministic packaging + byte-equality check
#   4. Clean non-Nix temp installation (`env -i HOME=... PATH=<bin>:/usr/bin:/bin`)
#   5. `anneal --version`, `anneal doctor --json` (verifying matching sibling
#      `anneal-rustc-wrapper`), `anneal guide --json`, and portable skill check
#   6. Atomic local upgrade from v1 archive to v2 archive
#   7. Tamper rejection (corrupted archive byte fails closed, existing install intact)
#   8. Composite action `setup.sh` dry-run with temp `GITHUB_OUTPUT` / `GITHUB_PATH`

set -eu

SCRIPT_DIR="$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)"
REPO_ROOT="$(CDPATH='' cd -- "$SCRIPT_DIR/../.." && pwd -P)"

SRC_BIN_DIR="${1:-}"
if [ -z "$SRC_BIN_DIR" ]; then
    if [ -x "$REPO_ROOT/target/next-final/anneal" ] && [ -x "$REPO_ROOT/target/next-final/anneal-rustc-wrapper" ]; then
        SRC_BIN_DIR="$REPO_ROOT/target/next-final"
    elif [ -x "$REPO_ROOT/target/release/anneal" ] && [ -x "$REPO_ROOT/target/release/anneal-rustc-wrapper" ]; then
        SRC_BIN_DIR="$REPO_ROOT/target/release"
    else
        printf 'verify-local.sh: error: no local release binaries found in target/next-final or target/release\n' >&2
        exit 1
    fi
fi

WORK_BASE="$REPO_ROOT/target/dist-test"
FROZEN_BINS="$WORK_BASE/bins"
DIST_A="$WORK_BASE/dist-a"
DIST_B="$WORK_BASE/dist-b"
DIST_V2="$WORK_BASE/dist-v2"

rm -rf "$WORK_BASE"
mkdir -p "$FROZEN_BINS"
cp "$SRC_BIN_DIR/anneal" "$FROZEN_BINS/anneal"
cp "$SRC_BIN_DIR/anneal-rustc-wrapper" "$FROZEN_BINS/anneal-rustc-wrapper"
chmod 0755 "$FROZEN_BINS/anneal" "$FROZEN_BINS/anneal-rustc-wrapper"

PLATFORM="$(python3 -c 'import sys; sys.path.insert(0, sys.argv[1]); import portability; print(portability.detect_host_platform())' "$SCRIPT_DIR")"
printf '=== 1. Portability audit on frozen binaries from %s (%s) ===\n' "$SRC_BIN_DIR" "$PLATFORM"
PORT_MODE="strict"
if ! python3 "$SCRIPT_DIR/portability.py" --platform "$PLATFORM" --strict \
    "$FROZEN_BINS/anneal" "$FROZEN_BINS/anneal-rustc-wrapper"; then
    printf 'Note: local binaries have non-portable host links (expected for nix develop builds); continuing local install tests with --portability-check warn.\n'
    PORT_MODE="warn"
fi

printf '\n=== 2. Deterministic double packaging ===\n'
python3 "$SCRIPT_DIR/package.py" \
    --bin-dir "$FROZEN_BINS" \
    --version "0.0.0-local1" \
    --platform "$PLATFORM" \
    --source-date-epoch 0 \
    --portability-check "$PORT_MODE" \
    --out-dir "$DIST_A"

python3 "$SCRIPT_DIR/package.py" \
    --bin-dir "$FROZEN_BINS" \
    --version "0.0.0-local1" \
    --platform "$PLATFORM" \
    --source-date-epoch 0 \
    --portability-check "$PORT_MODE" \
    --out-dir "$DIST_B"

ARC1="anneal-0.0.0-local1-${PLATFORM}.tar.gz"
cmp "$DIST_A/$ARC1" "$DIST_B/$ARC1"
cmp "$DIST_A/${ARC1}.sha256" "$DIST_B/${ARC1}.sha256"
cmp "$DIST_A/SHA256SUMS" "$DIST_B/SHA256SUMS"
printf 'Deterministic packaging verified: byte-for-byte identical archive (%s)\n' "$(awk '{print $1}' "$DIST_A/${ARC1}.sha256")"

TMP_INSTALL="$(mktemp -d "${TMPDIR:-/tmp}/anneal-dist-local-test.XXXXXX")"
trap 'rm -rf "$TMP_INSTALL"' EXIT
CLEAN_HOME="$TMP_INSTALL/home"
CLEAN_PREFIX="$TMP_INSTALL/prefix"
AGENT_SKILLS="$TMP_INSTALL/agent-skills"
FIXTURE_WS="$TMP_INSTALL/ws"
mkdir -p "$CLEAN_HOME" "$FIXTURE_WS"
printf 'hello anneal\n' > "$FIXTURE_WS/hello.txt"
printf 'filegroup(name = "hello", srcs = ["hello.txt"])\n' > "$FIXTURE_WS/BUILD"

printf '\n=== 3. Clean non-Nix temp install ===\n'
env -i HOME="$CLEAN_HOME" PATH="/usr/bin:/bin" TMPDIR="$TMP_INSTALL" \
    /bin/sh "$SCRIPT_DIR/install.sh" \
        --from-dir "$DIST_A" \
        --version "0.0.0-local1" \
        --platform "$PLATFORM" \
        --prefix "$CLEAN_PREFIX" \
        --skill-dir "$AGENT_SKILLS"

printf '\n=== 4. Verify installed binaries & skill in scrubbed PATH (no Nix env) ===\n'
env -i HOME="$CLEAN_HOME" PATH="$CLEAN_PREFIX/bin:/usr/bin:/bin" TMPDIR="$TMP_INSTALL" \
    anneal --version

DOCTOR_JSON="$(env -i HOME="$CLEAN_HOME" PATH="$CLEAN_PREFIX/bin:/usr/bin:/bin" TMPDIR="$TMP_INSTALL" \
    anneal --workspace-root "$FIXTURE_WS" doctor --json)"
printf 'doctor: %s\n' "$DOCTOR_JSON"

python3 -c '
import json, os, sys
doc = json.loads(sys.argv[1])
expected_wrapper = os.path.realpath(sys.argv[2])
assert doc["ok"] is True, f"doctor not ok: {doc}"
actual_wrapper = os.path.realpath(doc["rustc_wrapper"])
assert actual_wrapper == expected_wrapper, f"wrapper mismatch: {actual_wrapper} != {expected_wrapper}"
print(f"doctor verified: ok=True, rustc_wrapper={actual_wrapper}")
' "$DOCTOR_JSON" "$CLEAN_PREFIX/bin/anneal-rustc-wrapper"

test -f "$CLEAN_PREFIX/share/anneal/skills/anneal/SKILL.md"
test -f "$CLEAN_PREFIX/share/anneal/skills/anneal/agents/openai.yaml"
test -f "$AGENT_SKILLS/anneal/SKILL.md"
test -f "$AGENT_SKILLS/anneal/agents/openai.yaml"
env -i HOME="$CLEAN_HOME" PATH="$CLEAN_PREFIX/bin:/usr/bin:/bin" TMPDIR="$TMP_INSTALL" \
    anneal guide --json | head -c 160
printf '...\n'

printf '\n=== 5. Verify clean local upgrade (v1 -> v2) ===\n'
python3 "$SCRIPT_DIR/package.py" \
    --bin-dir "$FROZEN_BINS" \
    --version "0.0.0-local2" \
    --platform "$PLATFORM" \
    --source-date-epoch 0 \
    --portability-check "$PORT_MODE" \
    --out-dir "$DIST_V2"

BEFORE_REL="$(readlink "$CLEAN_PREFIX/lib/anneal/current")"
env -i HOME="$CLEAN_HOME" PATH="/usr/bin:/bin" TMPDIR="$TMP_INSTALL" \
    /bin/sh "$SCRIPT_DIR/install.sh" \
        --from-dir "$DIST_V2" \
        --version "0.0.0-local2" \
        --platform "$PLATFORM" \
        --prefix "$CLEAN_PREFIX" \
        --skill-dir "$AGENT_SKILLS"
AFTER_REL="$(readlink "$CLEAN_PREFIX/lib/anneal/current")"
printf 'Upgraded current symlink: %s -> %s\n' "$BEFORE_REL" "$AFTER_REL"
[ "$BEFORE_REL" != "$AFTER_REL" ]

DOCTOR_V2="$(env -i HOME="$CLEAN_HOME" PATH="$CLEAN_PREFIX/bin:/usr/bin:/bin" TMPDIR="$TMP_INSTALL" \
    anneal --workspace-root "$FIXTURE_WS" doctor --json)"
python3 -c '
import json, os, sys
doc = json.loads(sys.argv[1])
assert doc["ok"] is True
assert "0.0.0-local2" in os.path.realpath(doc["rustc_wrapper"])
print("post-upgrade doctor verified:", doc["rustc_wrapper"])
' "$DOCTOR_V2"

printf '\n=== 6. Verify tamper rejection preserves existing installation ===\n'
TAMPER_DIR="$TMP_INSTALL/tamper"
mkdir -p "$TAMPER_DIR"
cp "$DIST_A/$ARC1" "$TAMPER_DIR/$ARC1"
cp "$DIST_A/${ARC1}.sha256" "$TAMPER_DIR/${ARC1}.sha256"
printf 'CORRUPT' >> "$TAMPER_DIR/$ARC1"
if env -i HOME="$CLEAN_HOME" PATH="/usr/bin:/bin" TMPDIR="$TMP_INSTALL" \
    /bin/sh "$SCRIPT_DIR/install.sh" \
        --archive "$TAMPER_DIR/$ARC1" \
        --prefix "$CLEAN_PREFIX" 2>"$TMP_INSTALL/tamper.err"; then
    printf 'ERROR: tampered archive was unexpectedly accepted\n' >&2
    exit 1
fi
cat "$TMP_INSTALL/tamper.err"
grep -q "SHA-256 verification failed" "$TMP_INSTALL/tamper.err"
STILL_REL="$(readlink "$CLEAN_PREFIX/lib/anneal/current")"
[ "$STILL_REL" = "$AFTER_REL" ]
env -i HOME="$CLEAN_HOME" PATH="$CLEAN_PREFIX/bin:/usr/bin:/bin" TMPDIR="$TMP_INSTALL" \
    anneal --version

printf '\n=== 7. Verify composite action setup.sh ===\n'
GH_OUT="$TMP_INSTALL/gh_out"
GH_PATH="$TMP_INSTALL/gh_path"
: > "$GH_OUT"
: > "$GH_PATH"
env -i HOME="$CLEAN_HOME" PATH="/usr/bin:/bin" TMPDIR="$TMP_INSTALL" \
    GITHUB_OUTPUT="$GH_OUT" \
    GITHUB_PATH="$GH_PATH" \
    RUNNER_TEMP_DIR="$TMP_INSTALL/action-runner" \
    INPUT_FROM_DIR="$DIST_V2" \
    INPUT_VERSION="0.0.0-local2" \
    INPUT_PLATFORM="$PLATFORM" \
    INPUT_ADD_TO_PATH="true" \
    INPUT_VERIFY="true" \
    /bin/sh "$REPO_ROOT/.github/actions/setup-anneal/setup.sh"
cat "$GH_OUT"
printf 'GITHUB_PATH entry: %s\n' "$(cat "$GH_PATH")"

printf '\nAll local distribution verification checks passed.\n'
