#!/bin/sh
# Clean non-Nix installer and atomic upgrader for Anneal distribution archives.
#
# Installs matching `anneal` + `anneal-rustc-wrapper` binaries and the portable
# agent skill (`skills/anneal/`) from a verified local archive (or explicit HTTPS
# mirror) without requiring Nix or Python.
#
# Security & correctness properties:
#   - Fails closed if no SHA-256 checksum is supplied or discovered.
#   - Verifies archive SHA-256 before opening or extracting the archive.
#   - Rejects absolute paths, `..` traversal, symlinks, hardlinks, and special
#     files inside the archive before extraction.
#   - Verifies every payload file against internal `MANIFEST.sha256` and requires
#     matching `bin/anneal`, `bin/anneal-rustc-wrapper`, and portable skill files.
#   - Switches `<prefix>/lib/anneal/current` atomically so `anneal`,
#     `anneal-rustc-wrapper`, and `<prefix>/share/anneal/skills/anneal` never go
#     out of sync during an upgrade or failed install.

set -eu

PROG_NAME="install.sh"

ARCHIVE=""
FROM_DIR=""
BASE_URL=""
VERSION=""
PLATFORM=""
EXPECTED_SHA256=""
CHECKSUMS_FILE=""
CHECKSUMS_URL=""
PREFIX="${ANNEAL_INSTALL_PREFIX:-${HOME:-/tmp}/.local}"
BIN_DIR=""
SKILL_DIR=""
FORCE_SKILL=0
KEEP_OLD=0
NO_VERIFY=0
JSON_OUT=0

TMP_ROOT=""

die() {
    printf '%s: error: %s\n' "$PROG_NAME" "$*" >&2
    exit 1
}

warn() {
    printf '%s: warning: %s\n' "$PROG_NAME" "$*" >&2
}

usage() {
    cat <<'EOF'
Usage: install.sh [OPTIONS]

Install or atomically upgrade Anneal (`anneal`, matching `anneal-rustc-wrapper`,
and portable skill) from a SHA-256-verified distribution archive.

Source options (choose one):
  --archive FILE          Local `anneal-<ver>-<platform>.tar.gz` archive
  --from-dir DIR          Local directory with archive and SHA256SUMS/.sha256
  --base-url HTTPS_URL    Explicit HTTPS base URL (requires checksum verification)

Selection options:
  --version VER           Release version (required with --from-dir/--base-url)
  --platform PLAT         Target platform (macos-aarch64, macos-x86_64,
                          linux-x86_64, linux-aarch64; default: auto-detect)

Integrity options (mandatory; fails closed if none can be resolved):
  --sha256 HEX            Expected 64-hex SHA-256 checksum of the archive
  --checksums FILE        Local SHA256SUMS or <archive>.sha256 file
  --checksums-url URL     HTTPS URL to SHA256SUMS (only with --base-url)

Destination options:
  --prefix DIR            Install prefix (default: $ANNEAL_INSTALL_PREFIX or ~/.local)
  --bin-dir DIR           Directory for `anneal` and `anneal-rustc-wrapper` links
                          (default: <prefix>/bin)
  --skill-dir DIR         Also install portable agent skill into DIR/anneal
                          (refuses overwriting differing files without --force-skill)
  --force-skill           Allow overwriting existing files in --skill-dir
  --keep-old              Retain superseded releases under <prefix>/lib/anneal/releases
  --no-verify             Skip post-install `anneal --version` check
  --json                  Emit machine-readable JSON summary on stdout
  -h, --help              Show this help
EOF
}

cleanup() {
    if [ -n "${TMP_ROOT:-}" ] && [ -d "$TMP_ROOT" ]; then
        rm -rf "$TMP_ROOT"
    fi
}
trap cleanup EXIT INT TERM

detect_platform() {
    _os="$(uname -s)"
    _arch="$(uname -m)"
    case "$_os" in
        Darwin) _os_key="macos" ;;
        Linux)  _os_key="linux" ;;
        *) die "unsupported OS: $_os (supported: macOS, Linux)" ;;
    esac
    case "$_arch" in
        arm64|aarch64) _arch_key="aarch64" ;;
        x86_64|amd64)  _arch_key="x86_64" ;;
        *) die "unsupported architecture: $_arch (supported: aarch64, x86_64)" ;;
    esac
    printf '%s-%s\n' "$_os_key" "$_arch_key"
}

validate_platform() {
    case "$1" in
        macos-aarch64|macos-x86_64|linux-x86_64|linux-aarch64) ;;
        *) die "unsupported platform '$1' (expected macos-aarch64, macos-x86_64, linux-x86_64, or linux-aarch64)" ;;
    esac
}

validate_sha256_hex() {
    _hex="$(printf '%s' "$1" | tr 'A-F' 'a-f')"
    case "$_hex" in
        *[!0-9a-f]*|"")
            die "invalid SHA-256 hex digest: '$1'"
            ;;
    esac
    if [ "${#_hex}" -ne 64 ]; then
        die "invalid SHA-256 digest length (${#_hex}, expected 64): '$1'"
    fi
    printf '%s\n' "$_hex"
}

compute_sha256() {
    _file="$1"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$_file" | awk '{print tolower($1)}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$_file" | awk '{print tolower($1)}'
    elif command -v openssl >/dev/null 2>&1; then
        openssl dgst -sha256 "$_file" | awk '{print tolower($NF)}'
    else
        die "no SHA-256 tool available (need sha256sum, shasum, or openssl)"
    fi
}

lookup_checksum_in_file() {
    _sumfile="$1"
    _target_name="$2"
    [ -f "$_sumfile" ] || die "checksums file not found: $_sumfile"
    [ ! -L "$_sumfile" ] || die "refusing symlinked checksums file: $_sumfile"

    _found=""
    while IFS= read -r _line || [ -n "$_line" ]; do
        # Strip trailing CR if any
        _line="$(printf '%s' "$_line" | tr -d '\r')"
        case "$_line" in
            ""|\#*) continue ;;
        esac
        _digest="$(printf '%s\n' "$_line" | awk '{print $1}')"
        # Extract filename field, stripping optional leading '*' binary marker or './'
        _fname="$(printf '%s\n' "$_line" | sed -E 's/^[0-9A-Fa-f]+[[:space:]]+\*?//')"
        _fname="${_fname#./}"
        if [ "$_fname" = "$_target_name" ]; then
            _found="$_digest"
            break
        fi
    done < "$_sumfile"

    if [ -z "$_found" ]; then
        return 1
    fi
    validate_sha256_hex "$_found"
}

require_https_url() {
    case "$1" in
        https://*) ;;
        *) die "remote URLs must use https:// (got: $1)" ;;
    esac
}

download_https() {
    _url="$1"
    _dest="$2"
    require_https_url "$_url"
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL --proto '=https' --tlsv1.2 --retry 3 --output "$_dest" "$_url" \
            || die "failed to download $_url"
    elif command -v wget >/dev/null 2>&1; then
        wget -q --https-only --output-document="$_dest" "$_url" \
            || die "failed to download $_url"
    else
        die "remote download requires curl or wget"
    fi
}

abs_path_dir() {
    mkdir -p "$1"
    (cd "$1" && pwd -P)
}

atomic_symlink() {
    _target="$1"
    _link="$2"
    _tmp="${_link}.tmp.$$"
    rm -f "$_tmp"
    ln -s "$_target" "$_tmp"
    case "$(uname -s)" in
        Darwin)
            mv -fh "$_tmp" "$_link"
            ;;
        Linux)
            if mv -fT "$_tmp" "$_link" 2>/dev/null; then
                :
            else
                rm -f "$_tmp"
                ln -sfn "$_target" "$_link"
            fi
            ;;
        *)
            rm -f "$_tmp"
            ln -sfn "$_target" "$_link"
            ;;
    esac
}

json_escape() {
    printf '%s' "$1" | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g'
}

inspect_archive_safety() {
    _arc="$1"
    _list_file="$TMP_ROOT/tar-list.txt"
    _verb_file="$TMP_ROOT/tar-verb.txt"

    tar -tzf "$_arc" > "$_list_file" 2>/dev/null || die "corrupt or unreadable tar.gz archive: $_arc"
    tar -tvzf "$_arc" > "$_verb_file" 2>/dev/null || die "failed to inspect archive entries: $_arc"

    [ -s "$_list_file" ] || die "archive is empty: $_arc"

    # Reject any non-regular/non-directory member (symlinks, hardlinks, devices, FIFOs)
    while IFS= read -r _vline; do
        [ -n "$_vline" ] || continue
        _typechar="$(printf '%s' "$_vline" | cut -c1)"
        case "$_typechar" in
            -|d) ;;
            *) die "refusing unsafe archive entry type ('$_typechar'): $_vline" ;;
        esac
    done < "$_verb_file"

    _root_dir=""
    while IFS= read -r _entry; do
        [ -n "$_entry" ] || continue
        # Reject absolute paths or leading ./
        case "$_entry" in
            /*) die "refusing absolute path inside archive: $_entry" ;;
            ..|../*|*/..|*/../*) die "refusing path traversal inside archive: $_entry" ;;
        esac
        _top="${_entry%%/*}"
        [ -n "$_top" ] || die "invalid archive entry path: $_entry"
        case "$_top" in
            "."|"..") die "refusing unsafe archive root directory: $_top" ;;
        esac
        if [ -z "$_root_dir" ]; then
            _root_dir="$_top"
        elif [ "$_top" != "$_root_dir" ]; then
            die "archive must contain a single top-level directory (found '$_root_dir' and '$_top')"
        fi
    done < "$_list_file"

    [ -n "$_root_dir" ] || die "could not determine archive root directory"
    printf '%s\n' "$_root_dir"
}

verify_extracted_manifest() {
    _root_path="$1"
    _manifest_sha="$_root_path/MANIFEST.sha256"

    [ -f "$_manifest_sha" ] && [ ! -L "$_manifest_sha" ] \
        || die "archive missing required MANIFEST.sha256"

    _saw_anneal=0
    _saw_wrapper=0
    _saw_skill_md=0
    _saw_openai_yaml=0
    _count=0

    while IFS= read -r _line || [ -n "$_line" ]; do
        _line="$(printf '%s' "$_line" | tr -d '\r')"
        case "$_line" in
            ""|\#*) continue ;;
        esac
        _expected="$(printf '%s\n' "$_line" | awk '{print $1}')"
        _expected="$(validate_sha256_hex "$_expected")"
        _rel="$(printf '%s\n' "$_line" | sed -E 's/^[0-9A-Fa-f]+[[:space:]]+\*?//')"

        case "$_rel" in
            ""|/*|..|../*|*/..|*/../*)
                die "unsafe path in MANIFEST.sha256: '$_rel'"
                ;;
        esac

        _full="$_root_path/$_rel"
        [ -f "$_full" ] && [ ! -L "$_full" ] \
            || die "manifest entry missing or non-regular file: $_rel"

        _actual="$(compute_sha256 "$_full")"
        if [ "$_actual" != "$_expected" ]; then
            die "internal file checksum mismatch for '$_rel' (expected $_expected, got $_actual)"
        fi

        case "$_rel" in
            bin/anneal) _saw_anneal=1 ;;
            bin/anneal-rustc-wrapper) _saw_wrapper=1 ;;
            share/anneal/skills/anneal/SKILL.md) _saw_skill_md=1 ;;
            share/anneal/skills/anneal/agents/openai.yaml) _saw_openai_yaml=1 ;;
        esac
        _count=$((_count + 1))
    done < "$_manifest_sha"

    [ "$_count" -gt 0 ] || die "MANIFEST.sha256 contains no entries"
    [ "$_saw_anneal" -eq 1 ] || die "archive missing required bin/anneal in MANIFEST.sha256"
    [ "$_saw_wrapper" -eq 1 ] || die "archive missing required bin/anneal-rustc-wrapper in MANIFEST.sha256"
    [ "$_saw_skill_md" -eq 1 ] || die "archive missing required share/anneal/skills/anneal/SKILL.md in MANIFEST.sha256"
    [ "$_saw_openai_yaml" -eq 1 ] || die "archive missing required share/anneal/skills/anneal/agents/openai.yaml in MANIFEST.sha256"

    chmod 0755 "$_root_path/bin/anneal" "$_root_path/bin/anneal-rustc-wrapper"
}

preflight_skill_copy() {
    _src_skill="$1"
    _dest_arg="$2"
    _force="$3"

    case "$(basename "$_dest_arg")" in
        anneal) _target="$_dest_arg" ;;
        *)      _target="$_dest_arg/anneal" ;;
    esac

    # Refuse symlinks on destination path components we manage
    [ ! -L "$_dest_arg" ] || die "refusing symlinked skill destination: $_dest_arg"
    [ ! -L "$_target" ] || die "refusing symlinked skill directory: $_target"
    [ ! -L "$_target/agents" ] || die "refusing symlinked skill subdirectory: $_target/agents"

    # Preflight all files before writing anything
    for _rel in "SKILL.md" "agents/openai.yaml"; do
        _dst="$_target/$_rel"
        _src="$_src_skill/$_rel"
        [ ! -L "$_dst" ] || die "refusing symlinked destination file: $_dst"
        if [ -e "$_dst" ]; then
            [ -f "$_dst" ] || die "destination path exists and is not a regular file: $_dst"
            if ! cmp -s "$_src" "$_dst"; then
                if [ "$_force" -ne 1 ]; then
                    die "refusing to overwrite existing skill file '$_dst' (pass --force-skill to update)"
                fi
            fi
        fi
    done
}

install_skill_copy() {
    _src_skill="$1"
    _dest_arg="$2"
    _force="$3"

    preflight_skill_copy "$_src_skill" "$_dest_arg" "$_force"

    case "$(basename "$_dest_arg")" in
        anneal) _target="$_dest_arg" ;;
        *)      _target="$_dest_arg/anneal" ;;
    esac

    mkdir -p "$_target/agents"
    for _rel in "SKILL.md" "agents/openai.yaml"; do
        _src="$_src_skill/$_rel"
        _dst="$_target/$_rel"
        _tmp_dst="${_dst}.tmp.$$"
        cp "$_src" "$_tmp_dst"
        chmod 0644 "$_tmp_dst"
        mv -f "$_tmp_dst" "$_dst"
    done

    printf '%s\n' "$_target"
}

# Parse CLI arguments
while [ "$#" -gt 0 ]; do
    case "$1" in
        --archive)
            [ "$#" -ge 2 ] || die "--archive requires a value"
            ARCHIVE="$2"; shift 2 ;;
        --from-dir)
            [ "$#" -ge 2 ] || die "--from-dir requires a value"
            FROM_DIR="$2"; shift 2 ;;
        --base-url)
            [ "$#" -ge 2 ] || die "--base-url requires a value"
            BASE_URL="$2"; shift 2 ;;
        --version)
            [ "$#" -ge 2 ] || die "--version requires a value"
            VERSION="$2"; shift 2 ;;
        --platform)
            [ "$#" -ge 2 ] || die "--platform requires a value"
            PLATFORM="$2"; shift 2 ;;
        --sha256)
            [ "$#" -ge 2 ] || die "--sha256 requires a value"
            EXPECTED_SHA256="$2"; shift 2 ;;
        --checksums)
            [ "$#" -ge 2 ] || die "--checksums requires a value"
            CHECKSUMS_FILE="$2"; shift 2 ;;
        --checksums-url)
            [ "$#" -ge 2 ] || die "--checksums-url requires a value"
            CHECKSUMS_URL="$2"; shift 2 ;;
        --prefix)
            [ "$#" -ge 2 ] || die "--prefix requires a value"
            PREFIX="$2"; shift 2 ;;
        --bin-dir)
            [ "$#" -ge 2 ] || die "--bin-dir requires a value"
            BIN_DIR="$2"; shift 2 ;;
        --skill-dir)
            [ "$#" -ge 2 ] || die "--skill-dir requires a value"
            SKILL_DIR="$2"; shift 2 ;;
        --force-skill)
            FORCE_SKILL=1; shift ;;
        --keep-old)
            KEEP_OLD=1; shift ;;
        --no-verify)
            NO_VERIFY=1; shift ;;
        --json)
            JSON_OUT=1; shift ;;
        -h|--help)
            usage; exit 0 ;;
        *)
            die "unknown option: $1 (run with --help)" ;;
    esac
done

# Validate source selection
_src_count=0
[ -n "$ARCHIVE" ] && _src_count=$((_src_count + 1))
[ -n "$FROM_DIR" ] && _src_count=$((_src_count + 1))
[ -n "$BASE_URL" ] && _src_count=$((_src_count + 1))
if [ "$_src_count" -ne 1 ]; then
    die "specify exactly one of --archive, --from-dir, or --base-url"
fi

if [ -z "$PLATFORM" ]; then
    PLATFORM="$(detect_platform)"
fi
validate_platform "$PLATFORM"

TMP_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/anneal-install.XXXXXX")"

# Resolve archive path
if [ -n "$FROM_DIR" ]; then
    [ -n "$VERSION" ] || die "--from-dir requires --version"
    [ -d "$FROM_DIR" ] || die "source directory not found: $FROM_DIR"
    ARCHIVE_NAME="anneal-${VERSION}-${PLATFORM}.tar.gz"
    ARCHIVE="${FROM_DIR%/}/${ARCHIVE_NAME}"
elif [ -n "$BASE_URL" ]; then
    [ -n "$VERSION" ] || die "--base-url requires --version"
    require_https_url "$BASE_URL"
    ARCHIVE_NAME="anneal-${VERSION}-${PLATFORM}.tar.gz"
    ARCHIVE="$TMP_ROOT/$ARCHIVE_NAME"
    download_https "${BASE_URL%/}/${ARCHIVE_NAME}" "$ARCHIVE"
else
    [ -f "$ARCHIVE" ] || die "archive not found: $ARCHIVE"
    ARCHIVE_NAME="$(basename "$ARCHIVE")"
fi

[ -f "$ARCHIVE" ] || die "archive not found: $ARCHIVE"
[ ! -L "$ARCHIVE" ] || die "refusing symlinked archive file: $ARCHIVE"

# Resolve expected SHA-256 (fail closed!)
if [ -n "$EXPECTED_SHA256" ]; then
    EXPECTED_SHA256="$(validate_sha256_hex "$EXPECTED_SHA256")"
elif [ -n "$CHECKSUMS_FILE" ]; then
    EXPECTED_SHA256="$(lookup_checksum_in_file "$CHECKSUMS_FILE" "$ARCHIVE_NAME")" \
        || die "archive '$ARCHIVE_NAME' not found in checksums file: $CHECKSUMS_FILE"
elif [ -n "$BASE_URL" ]; then
    [ -n "$CHECKSUMS_URL" ] \
        || die "refusing unverified remote download: pass --sha256, --checksums, or --checksums-url"
    _dl_sums="$TMP_ROOT/SHA256SUMS"
    download_https "$CHECKSUMS_URL" "$_dl_sums"
    EXPECTED_SHA256="$(lookup_checksum_in_file "$_dl_sums" "$ARCHIVE_NAME")" \
        || die "archive '$ARCHIVE_NAME' not found in downloaded checksums from $CHECKSUMS_URL"
else
    # Local archive auto-discovery: adjacent <archive>.sha256, then <dir>/SHA256SUMS
    _sidecar="${ARCHIVE}.sha256"
    _dir_sums="$(dirname "$ARCHIVE")/SHA256SUMS"
    if [ -f "$_sidecar" ] && [ ! -L "$_sidecar" ]; then
        EXPECTED_SHA256="$(lookup_checksum_in_file "$_sidecar" "$ARCHIVE_NAME")" \
            || die "archive '$ARCHIVE_NAME' not matched in sidecar: $_sidecar"
    elif [ -f "$_dir_sums" ] && [ ! -L "$_dir_sums" ]; then
        EXPECTED_SHA256="$(lookup_checksum_in_file "$_dir_sums" "$ARCHIVE_NAME")" \
            || die "archive '$ARCHIVE_NAME' not found in: $_dir_sums"
    else
        die "refusing unverified archive '$ARCHIVE': supply --sha256, --checksums, adjacent .sha256, or SHA256SUMS"
    fi
fi

# Verify archive SHA-256 BEFORE opening/extracting anything
ACTUAL_SHA256="$(compute_sha256 "$ARCHIVE")"
if [ "$ACTUAL_SHA256" != "$EXPECTED_SHA256" ]; then
    die "SHA-256 verification failed for '$ARCHIVE_NAME' (expected $EXPECTED_SHA256, actual $ACTUAL_SHA256)"
fi

# Inspect archive entries for traversal/symlinks before extraction
ROOT_DIR_NAME="$(inspect_archive_safety "$ARCHIVE")"

# Extract into private temp staging directory
STAGE_EXTRACT="$TMP_ROOT/extract"
mkdir -p "$STAGE_EXTRACT"
tar -xzf "$ARCHIVE" -C "$STAGE_EXTRACT"

EXTRACTED_ROOT="$STAGE_EXTRACT/$ROOT_DIR_NAME"
[ -d "$EXTRACTED_ROOT" ] || die "extracted root directory missing: $ROOT_DIR_NAME"

# Verify every payload file against MANIFEST.sha256
verify_extracted_manifest "$EXTRACTED_ROOT"

# Preflight optional external agent skill destination before mutating prefix
if [ -n "$SKILL_DIR" ]; then
    preflight_skill_copy "$EXTRACTED_ROOT/share/anneal/skills/anneal" "$SKILL_DIR" "$FORCE_SKILL"
fi

# Infer version from root directory name if not explicitly passed
if [ -z "$VERSION" ]; then
    _stripped="${ROOT_DIR_NAME#anneal-}"
    VERSION="${_stripped%-"$PLATFORM"}"
    [ -n "$VERSION" ] || VERSION="unknown"
fi

# Prepare installation prefix atomically
ABS_PREFIX="$(abs_path_dir "$PREFIX")"
if [ -z "$BIN_DIR" ]; then
    BIN_DIR="$ABS_PREFIX/bin"
fi
ABS_BIN_DIR="$(abs_path_dir "$BIN_DIR")"

LIB_ANNEAL="$ABS_PREFIX/lib/anneal"
RELEASES_DIR="$LIB_ANNEAL/releases"
SHARE_SKILLS_PARENT="$ABS_PREFIX/share/anneal/skills"
mkdir -p "$RELEASES_DIR" "$SHARE_SKILLS_PARENT"

SHORT_SHA="$(printf '%s' "$ACTUAL_SHA256" | cut -c1-12)"
RELEASE_SLOT="${ROOT_DIR_NAME}-${SHORT_SHA}"
RELEASE_DEST="$RELEASES_DIR/$RELEASE_SLOT"
STAGE_DEST="$RELEASES_DIR/.stage-${RELEASE_SLOT}.$$"

# Stage into same filesystem as RELEASES_DIR for atomic mv
rm -rf "$STAGE_DEST"
cp -R "$EXTRACTED_ROOT" "$STAGE_DEST"
chmod 0755 "$STAGE_DEST/bin/anneal" "$STAGE_DEST/bin/anneal-rustc-wrapper"

if [ -d "$RELEASE_DEST" ]; then
    # Same exact archive digest already installed; swap cleanly
    _prev_same="$RELEASES_DIR/.replace-${RELEASE_SLOT}.$$"
    rm -rf "$_prev_same"
    mv "$RELEASE_DEST" "$_prev_same"
    mv "$STAGE_DEST" "$RELEASE_DEST"
    rm -rf "$_prev_same"
else
    mv "$STAGE_DEST" "$RELEASE_DEST"
fi

# Atomically flip the `current` release pointer first, then ensure bin & skill links
atomic_symlink "releases/$RELEASE_SLOT" "$LIB_ANNEAL/current"
atomic_symlink "$LIB_ANNEAL/current/bin/anneal" "$ABS_BIN_DIR/anneal"
atomic_symlink "$LIB_ANNEAL/current/bin/anneal-rustc-wrapper" "$ABS_BIN_DIR/anneal-rustc-wrapper"
atomic_symlink "$LIB_ANNEAL/current/share/anneal/skills/anneal" "$SHARE_SKILLS_PARENT/anneal"

# Prune superseded releases unless --keep-old was requested
if [ "$KEEP_OLD" -eq 0 ]; then
    for _entry in "$RELEASES_DIR"/*; do
        [ -e "$_entry" ] || continue
        _base="$(basename "$_entry")"
        if [ "$_base" != "$RELEASE_SLOT" ]; then
            rm -rf "$_entry"
        fi
    done
fi

# Optional external agent skill copy
INSTALLED_SKILL_DIR="$SHARE_SKILLS_PARENT/anneal"
if [ -n "$SKILL_DIR" ]; then
    INSTALLED_SKILL_DIR="$(install_skill_copy "$RELEASE_DEST/share/anneal/skills/anneal" "$SKILL_DIR" "$FORCE_SKILL")"
fi

# Post-install execution verification
VERIFIED_VERSION=""
if [ "$NO_VERIFY" -eq 0 ]; then
    VERIFIED_VERSION="$("$ABS_BIN_DIR/anneal" --version 2>&1)" \
        || die "post-install verification failed: $ABS_BIN_DIR/anneal --version exited non-zero: $VERIFIED_VERSION"
fi

if [ "$JSON_OUT" -eq 1 ]; then
    printf '{"ok":true,"version":"%s","platform":"%s","sha256":"%s","prefix":"%s","bin_dir":"%s","anneal":"%s","wrapper":"%s","release_dir":"%s","skill_dir":"%s","cli_version":"%s"}\n' \
        "$(json_escape "$VERSION")" \
        "$(json_escape "$PLATFORM")" \
        "$(json_escape "$ACTUAL_SHA256")" \
        "$(json_escape "$ABS_PREFIX")" \
        "$(json_escape "$ABS_BIN_DIR")" \
        "$(json_escape "$ABS_BIN_DIR/anneal")" \
        "$(json_escape "$ABS_BIN_DIR/anneal-rustc-wrapper")" \
        "$(json_escape "$RELEASE_DEST")" \
        "$(json_escape "$INSTALLED_SKILL_DIR")" \
        "$(json_escape "$VERIFIED_VERSION")"
else
    printf 'Installed Anneal %s (%s)\n' "$VERSION" "$PLATFORM"
    printf '  archive sha256: %s\n' "$ACTUAL_SHA256"
    printf '  anneal:         %s\n' "$ABS_BIN_DIR/anneal"
    printf '  wrapper:        %s\n' "$ABS_BIN_DIR/anneal-rustc-wrapper"
    printf '  skill:          %s\n' "$INSTALLED_SKILL_DIR"
    if [ -n "$VERIFIED_VERSION" ]; then
        printf '  verified:       %s\n' "$VERIFIED_VERSION"
    fi
fi
