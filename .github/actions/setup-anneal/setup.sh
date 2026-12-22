#!/bin/sh
# Entrypoint for `.github/actions/setup-anneal/action.yml`.
# Reads all inputs from INPUT_* environment variables (never shell-interpolated)
# and delegates installation + SHA-256 verification to `scripts/dist/install.sh`.

set -eu

SCRIPT_DIR="$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)"
INSTALLER="${ANNEAL_DIST_INSTALLER:-$SCRIPT_DIR/../../../scripts/dist/install.sh}"

die() {
    printf 'setup-anneal: error: %s\n' "$*" >&2
    exit 1
}

[ -f "$INSTALLER" ] || die "installer script not found: $INSTALLER"

resolve_runner_platform() {
    if [ -n "${INPUT_PLATFORM:-}" ]; then
        printf '%s\n' "$INPUT_PLATFORM"
        return 0
    fi
    _os="${RUNNER_OS_NAME:-$(uname -s)}"
    _arch="${RUNNER_ARCH_NAME:-$(uname -m)}"
    case "$_os" in
        macOS|Darwin) _os_key="macos" ;;
        Linux)        _os_key="linux" ;;
        *) die "unsupported runner OS: $_os" ;;
    esac
    case "$_arch" in
        ARM64|arm64|aarch64) _arch_key="aarch64" ;;
        X64|x86_64|amd64)    _arch_key="x86_64" ;;
        *) die "unsupported runner architecture: $_arch" ;;
    esac
    printf '%s-%s\n' "$_os_key" "$_arch_key"
}

PLATFORM="$(resolve_runner_platform)"
PREFIX="${INPUT_INSTALL_PREFIX:-${RUNNER_TEMP_DIR:-${TMPDIR:-/tmp}}/anneal-dist}"

set -- --platform "$PLATFORM" --prefix "$PREFIX" --json

if [ -n "${INPUT_ARCHIVE:-}" ]; then
    set -- "$@" --archive "$INPUT_ARCHIVE"
fi
if [ -n "${INPUT_FROM_DIR:-}" ]; then
    set -- "$@" --from-dir "$INPUT_FROM_DIR"
fi
if [ -n "${INPUT_BASE_URL:-}" ]; then
    set -- "$@" --base-url "$INPUT_BASE_URL"
fi
if [ -n "${INPUT_VERSION:-}" ]; then
    set -- "$@" --version "$INPUT_VERSION"
fi
if [ -n "${INPUT_SHA256:-}" ]; then
    set -- "$@" --sha256 "$INPUT_SHA256"
fi
if [ -n "${INPUT_CHECKSUMS_FILE:-}" ]; then
    set -- "$@" --checksums "$INPUT_CHECKSUMS_FILE"
fi
if [ -n "${INPUT_CHECKSUMS_URL:-}" ]; then
    set -- "$@" --checksums-url "$INPUT_CHECKSUMS_URL"
fi
if [ -n "${INPUT_SKILL_DIR:-}" ]; then
    set -- "$@" --skill-dir "$INPUT_SKILL_DIR"
fi
if [ "${INPUT_FORCE_SKILL:-false}" = "true" ]; then
    set -- "$@" --force-skill
fi
if [ "${INPUT_VERIFY:-true}" != "true" ]; then
    set -- "$@" --no-verify
fi

JSON_RESULT="$(sh "$INSTALLER" "$@")"

extract_json_field() {
    _key="$1"
    printf '%s\n' "$JSON_RESULT" | sed -n "s/.*\"${_key}\":\"\([^\"]*\)\".*/\1/p"
}

OUT_ANNEAL="$(extract_json_field anneal)"
OUT_WRAPPER="$(extract_json_field wrapper)"
OUT_BIN_DIR="$(extract_json_field bin_dir)"
OUT_SKILL_DIR="$(extract_json_field skill_dir)"
OUT_VERSION="$(extract_json_field version)"
OUT_PLATFORM="$(extract_json_field platform)"
OUT_SHA256="$(extract_json_field sha256)"

[ -n "$OUT_ANNEAL" ] || die "failed to parse anneal path from installer output: $JSON_RESULT"
[ -x "$OUT_ANNEAL" ] || die "installed anneal binary is not executable: $OUT_ANNEAL"
[ -x "$OUT_WRAPPER" ] || die "installed anneal-rustc-wrapper binary is not executable: $OUT_WRAPPER"

if [ "${INPUT_ADD_TO_PATH:-true}" = "true" ] && [ -n "${GITHUB_PATH:-}" ]; then
    printf '%s\n' "$OUT_BIN_DIR" >> "$GITHUB_PATH"
fi

if [ -n "${GITHUB_OUTPUT:-}" ]; then
    {
        printf 'anneal-path=%s\n' "$OUT_ANNEAL"
        printf 'wrapper-path=%s\n' "$OUT_WRAPPER"
        printf 'bin-dir=%s\n' "$OUT_BIN_DIR"
        printf 'skill-dir=%s\n' "$OUT_SKILL_DIR"
        printf 'version=%s\n' "$OUT_VERSION"
        printf 'platform=%s\n' "$OUT_PLATFORM"
        printf 'sha256=%s\n' "$OUT_SHA256"
    } >> "$GITHUB_OUTPUT"
fi

printf 'setup-anneal: installed Anneal %s (%s) into %s\n' "$OUT_VERSION" "$OUT_PLATFORM" "$OUT_BIN_DIR"
printf 'setup-anneal: archive sha256=%s\n' "$OUT_SHA256"
printf 'setup-anneal: skill=%s\n' "$OUT_SKILL_DIR"
