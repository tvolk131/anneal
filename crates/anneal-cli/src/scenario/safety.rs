//! Security boundaries, path/symlink validation, patch pre-checking, hardened
//! Git execution, and safe archive/tree extraction for `anneal scenario`.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use anneal_core::{Digest, DigestHasher};
use anneal_snapshot::tree::{decode_manifest, TreeEntryKind};
use flate2::read::MultiGzDecoder;
use tar::{Archive, EntryType};

const MAX_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_EXTRACTED_ENTRIES: usize = 100_000;
const MAX_EXTRACTED_FILE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_EXTRACTED_TOTAL_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Deterministic timestamps so commits inside the isolated workspace have
/// reproducible commit SHAs across replays.
const DETERMINISTIC_GIT_DATE: &str = "1700000000 +0000";

#[derive(Debug, Clone, Default)]
pub struct ExtractStats {
    pub files: usize,
    pub dirs: usize,
    pub symlinks: usize,
    pub bytes: u64,
    pub sha256: Option<String>,
}

/// Validate a clean workspace-relative path.
///
/// Rejects empty paths, absolute paths, `..`, `.`, backslashes, NUL/control
/// characters, and any path component matching `.git` or `.anneal`
/// (case-insensitively, protecting case-insensitive filesystems such as APFS).
pub fn validate_workspace_rel_path(raw: &str) -> Result<PathBuf, String> {
    if raw.is_empty() {
        return Err("path must not be empty".into());
    }
    if raw.len() > 4096 {
        return Err("path exceeds 4096 bytes".into());
    }
    if raw.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f) {
        return Err(format!("path {raw:?} contains control characters or NUL"));
    }
    if raw.contains('\\') {
        return Err(format!("path {raw:?} must use '/' separators"));
    }
    let path = Path::new(raw);
    let mut clean = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg
                    .to_str()
                    .ok_or_else(|| format!("non-UTF-8 path segment in {raw:?}"))?;
                if s.eq_ignore_ascii_case(".git") {
                    return Err(format!("path {raw:?} targets forbidden `.git` directory"));
                }
                if s.eq_ignore_ascii_case(".anneal") {
                    return Err(format!(
                        "path {raw:?} targets forbidden `.anneal` directory"
                    ));
                }
                clean.push(s);
            }
            _ => {
                return Err(format!(
                    "path {raw:?} must be a clean relative path without `.`, `..`, or root prefix"
                ));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(format!("path {raw:?} resolves to empty relative path"));
    }
    Ok(clean)
}

/// Validate a clean relative strip_prefix (e.g. `aho-corasick-1.1.3`).
pub fn validate_strip_prefix(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim_matches('/');
    validate_workspace_rel_path(trimmed).map_err(|e| format!("invalid strip_prefix {raw:?}: {e}"))
}

/// Resolve a fixture path (`archive`, `patch`, `workspace`) relative to the
/// host workspace `root`, ensuring it stays strictly within `root` even after
/// resolving symlinks.
pub fn resolve_host_path(root: &Path, raw: &str, expect_dir: bool) -> Result<PathBuf, String> {
    if raw.is_empty() {
        return Err("host fixture path must not be empty".into());
    }
    if raw.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f) {
        return Err(format!(
            "host fixture path {raw:?} contains invalid characters"
        ));
    }
    if raw.contains('\\') {
        return Err(format!("host fixture path {raw:?} must use '/' separators"));
    }
    let p = Path::new(raw);
    if p.is_absolute() {
        return Err(format!(
            "host fixture path {raw:?} must be relative to the workspace root"
        ));
    }
    for comp in p.components() {
        match comp {
            Component::Normal(_) | Component::CurDir => {}
            _ => {
                return Err(format!(
                    "host fixture path {raw:?} must not escape workspace root"
                ));
            }
        }
    }
    let canon_root = fs::canonicalize(root)
        .map_err(|e| format!("canonicalizing workspace root {}: {e}", root.display()))?;
    let candidate = root.join(p);
    let canon = fs::canonicalize(&candidate).map_err(|e| {
        format!(
            "resolving fixture path {raw:?} under {}: {e}",
            root.display()
        )
    })?;
    if !canon.starts_with(&canon_root) {
        return Err(format!(
            "fixture path {raw:?} escapes workspace root {}",
            canon_root.display()
        ));
    }
    if expect_dir && !canon.is_dir() {
        return Err(format!("expected directory at fixture path {raw:?}"));
    }
    if !expect_dir && !canon.is_file() {
        return Err(format!("expected regular file at fixture path {raw:?}"));
    }
    Ok(canon)
}

/// Ensure no existing path component along `rel` inside `repo` is a symlink.
pub fn ensure_no_symlink_components(repo: &Path, rel: &Path) -> Result<(), String> {
    let mut cur = repo.to_path_buf();
    for comp in rel.components() {
        let Component::Normal(seg) = comp else {
            return Err(format!("non-normal path component in {}", rel.display()));
        };
        cur.push(seg);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(format!(
                        "refusing to write through symlink {}",
                        rel.display()
                    ));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => break,
            Err(e) => {
                return Err(format!("inspecting {}: {e}", cur.display()));
            }
        }
    }
    Ok(())
}

/// Validate a symlink's target does not escape `dest_root` or point into `.git`/`.anneal`.
pub fn validate_symlink_target(link_rel: &Path, target: &str) -> Result<(), String> {
    if target.is_empty() {
        return Err(format!("symlink {} has empty target", link_rel.display()));
    }
    if target.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f) {
        return Err(format!(
            "symlink {} target {target:?} contains control characters",
            link_rel.display()
        ));
    }
    if target.starts_with('/') || target.contains('\\') {
        return Err(format!(
            "symlink {} target {target:?} must be a relative POSIX path",
            link_rel.display()
        ));
    }
    let mut stack: Vec<String> = Vec::new();
    if let Some(parent) = link_rel.parent() {
        for comp in parent.components() {
            if let Component::Normal(seg) = comp {
                stack.push(seg.to_string_lossy().into_owned());
            }
        }
    }
    for comp in Path::new(target).components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if stack.pop().is_none() {
                    return Err(format!(
                        "symlink {} target {target:?} escapes workspace root",
                        link_rel.display()
                    ));
                }
            }
            Component::Normal(seg) => {
                let s = seg
                    .to_str()
                    .ok_or_else(|| format!("non-UTF-8 symlink target in {}", link_rel.display()))?;
                if s.eq_ignore_ascii_case(".git") || s.eq_ignore_ascii_case(".anneal") {
                    return Err(format!(
                        "symlink {} target {target:?} points into forbidden directory {s:?}",
                        link_rel.display()
                    ));
                }
                stack.push(s.to_owned());
            }
            _ => {
                return Err(format!(
                    "symlink {} target {target:?} is not a clean relative path",
                    link_rel.display()
                ));
            }
        }
    }
    if let Some(first) = stack.first() {
        if first.eq_ignore_ascii_case(".git") || first.eq_ignore_ascii_case(".anneal") {
            return Err(format!(
                "symlink {} resolves inside forbidden directory {first:?}",
                link_rel.display()
            ));
        }
    }
    Ok(())
}

/// Validate a Git ref string before passing it to `git` / `anneal verify`.
pub fn validate_git_ref(git_ref: &str) -> Result<(), String> {
    if git_ref.is_empty() || git_ref.len() > 256 {
        return Err(format!("invalid git ref {git_ref:?}"));
    }
    if git_ref.starts_with('-')
        || git_ref.contains("..")
        || git_ref.contains("@{")
        || git_ref.contains(':')
        || git_ref.contains('\\')
        || git_ref.bytes().any(|b| b <= 0x20 || b == 0x7f)
    {
        return Err(format!("unsafe git ref {git_ref:?}"));
    }
    Ok(())
}

/// Strictly pre-validate a unified diff patch BEFORE passing it to `git apply`.
///
/// Tracks hunk line counts so lines inside hunk bodies cannot smuggle headers
/// or trigger false positives, rejects `.git`/`.anneal` targets, rejects
/// absolute/traversal paths, rejects symlink (`120000`) and gitlink (`160000`)
/// file modes, and ensures no target path traverses an existing symlink.
pub fn validate_patch_text(patch: &str, repo: &Path) -> Result<Vec<PathBuf>, String> {
    if patch.trim().is_empty() {
        return Err("patch is empty".into());
    }
    let mut touched = BTreeSet::new();
    let mut old_rem: usize = 0;
    let mut new_rem: usize = 0;
    let mut in_binary_patch = false;

    for (line_idx, raw_line) in patch.lines().enumerate() {
        let line_no = line_idx + 1;
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);

        if in_binary_patch {
            if line.is_empty() {
                in_binary_patch = false;
            }
            continue;
        }

        if old_rem > 0 || new_rem > 0 {
            if let Some(first) = line.as_bytes().first().copied() {
                match first {
                    b' ' => {
                        old_rem = old_rem.saturating_sub(1);
                        new_rem = new_rem.saturating_sub(1);
                    }
                    b'-' => {
                        old_rem = old_rem.saturating_sub(1);
                    }
                    b'+' => {
                        new_rem = new_rem.saturating_sub(1);
                    }
                    b'\\' => {}
                    _ => {
                        return Err(format!(
                            "malformed patch hunk at line {line_no}: unexpected line prefix"
                        ));
                    }
                }
            } else {
                // Empty line in unified diff represents an empty context line.
                old_rem = old_rem.saturating_sub(1);
                new_rem = new_rem.saturating_sub(1);
            }
            continue;
        }

        if line == "GIT binary patch" {
            in_binary_patch = true;
            continue;
        }

        if line.starts_with("@@ ") {
            let (o, n) = parse_hunk_header(line)
                .ok_or_else(|| format!("malformed hunk header at line {line_no}: {line:?}"))?;
            old_rem = o;
            new_rem = n;
            continue;
        }

        for mode_prefix in [
            "new file mode ",
            "old file mode ",
            "deleted file mode ",
            "new mode ",
            "old mode ",
        ] {
            if let Some(mode) = line.strip_prefix(mode_prefix) {
                let mode = mode.trim();
                if mode == "120000" {
                    return Err(format!(
                        "patch line {line_no}: symlink mode 120000 is forbidden in scenario patches"
                    ));
                }
                if mode == "160000" {
                    return Err(format!(
                        "patch line {line_no}: gitlink/submodule mode 160000 is forbidden in scenario patches"
                    ));
                }
                if !matches!(mode, "100644" | "100755") {
                    return Err(format!(
                        "patch line {line_no}: unsupported file mode {mode:?} in scenario patch"
                    ));
                }
            }
        }

        if let Some(rest) = line.strip_prefix("diff --git ") {
            let (a, b) = parse_two_diff_paths(rest)
                .ok_or_else(|| format!("patch line {line_no}: invalid `diff --git` header"))?;
            let pa = validate_patch_path(&a, Some("a/"), line_no)?;
            let pb = validate_patch_path(&b, Some("b/"), line_no)?;
            if let Some(p) = pa {
                touched.insert(p);
            }
            if let Some(p) = pb {
                touched.insert(p);
            }
            continue;
        }

        if let Some(rest) = line.strip_prefix("--- ") {
            let raw_path = strip_patch_timestamp(rest);
            if let Some(p) = validate_patch_path(raw_path, Some("a/"), line_no)? {
                touched.insert(p);
            }
            continue;
        }

        if let Some(rest) = line.strip_prefix("+++ ") {
            let raw_path = strip_patch_timestamp(rest);
            if let Some(p) = validate_patch_path(raw_path, Some("b/"), line_no)? {
                touched.insert(p);
            }
            continue;
        }

        for header in ["rename from ", "rename to ", "copy from ", "copy to "] {
            if let Some(rest) = line.strip_prefix(header) {
                if let Some(p) = validate_patch_path(rest.trim(), None, line_no)? {
                    touched.insert(p);
                }
            }
        }

        if let Some(rest) = line.strip_prefix("Binary files ") {
            if let Some(inner) = rest.strip_suffix(" differ") {
                if let Some((a, b)) = inner.split_once(" and ") {
                    if let Some(p) = validate_patch_path(a.trim(), Some("a/"), line_no)? {
                        touched.insert(p);
                    }
                    if let Some(p) = validate_patch_path(b.trim(), Some("b/"), line_no)? {
                        touched.insert(p);
                    }
                }
            }
        }
    }

    if old_rem > 0 || new_rem > 0 {
        return Err("patch ended with an incomplete hunk".into());
    }
    if touched.is_empty() {
        return Err("patch contains no file headers".into());
    }
    for rel in &touched {
        ensure_no_symlink_components(repo, rel)?;
    }
    Ok(touched.into_iter().collect())
}

fn parse_hunk_header(line: &str) -> Option<(usize, usize)> {
    let rest = line.strip_prefix("@@ -")?;
    let end = rest.find(" @@")?;
    let counts = &rest[..end];
    let (old_part, new_part) = counts.split_once(" +")?;
    let old_count = match old_part.split_once(',') {
        Some((_, c)) => c.parse::<usize>().ok()?,
        None => {
            old_part.parse::<usize>().ok()?;
            1
        }
    };
    let new_count = match new_part.split_once(',') {
        Some((_, c)) => c.parse::<usize>().ok()?,
        None => {
            new_part.parse::<usize>().ok()?;
            1
        }
    };
    Some((old_count, new_count))
}

fn strip_patch_timestamp(s: &str) -> &str {
    s.split('\t').next().unwrap_or(s).trim()
}

fn parse_two_diff_paths(rest: &str) -> Option<(String, String)> {
    let rest = rest.trim();
    if rest.starts_with('"') {
        let (first, tail) = parse_quoted_token(rest)?;
        let tail = tail.trim_start();
        let (second, rem) = if tail.starts_with('"') {
            parse_quoted_token(tail)?
        } else {
            (tail.to_owned(), "")
        };
        if !rem.trim().is_empty() {
            return None;
        }
        return Some((first, second));
    }
    if let Some((a, b)) = rest.split_once(" b/") {
        return Some((a.to_owned(), format!("b/{b}")));
    }
    let mut parts = rest.split_whitespace();
    let a = parts.next()?.to_owned();
    let b = parts.next()?.to_owned();
    if parts.next().is_some() {
        return None;
    }
    Some((a, b))
}

fn parse_quoted_token(s: &str) -> Option<(String, &str)> {
    let bytes = s.as_bytes();
    if bytes.first() != Some(&b'"') {
        return None;
    }
    let mut i = 1;
    let mut out = String::new();
    while i < bytes.len() {
        match bytes[i] {
            b'"' => return Some((out, &s[i + 1..])),
            b'\\' => {
                // Reject backslash-escaped patch paths (octal/control escapes can obscure .git).
                return None;
            }
            c => {
                out.push(c as char);
                i += 1;
            }
        }
    }
    None
}

fn validate_patch_path(
    raw: &str,
    strip_ab: Option<&str>,
    line_no: usize,
) -> Result<Option<PathBuf>, String> {
    if raw == "/dev/null" {
        return Ok(None);
    }
    let unquoted = if raw.starts_with('"') {
        let (inner, rem) = parse_quoted_token(raw).ok_or_else(|| {
            format!("patch line {line_no}: unsupported quoted or escaped path {raw:?}")
        })?;
        if !rem.is_empty() {
            return Err(format!(
                "patch line {line_no}: trailing tokens after {raw:?}"
            ));
        }
        inner
    } else {
        raw.to_owned()
    };
    let stripped = match strip_ab {
        Some(prefix) => unquoted.strip_prefix(prefix).unwrap_or(&unquoted),
        None => &unquoted,
    };
    let clean =
        validate_workspace_rel_path(stripped).map_err(|e| format!("patch line {line_no}: {e}"))?;
    Ok(Some(clean))
}

/// Reject forbidden host-toolchain opt-ins and native host checks in `<repo>/anneal.toml`.
pub fn validate_anneal_toml_policy(repo: &Path) -> Result<(), String> {
    let path = repo.join("anneal.toml");
    let meta = match fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("inspecting anneal.toml: {e}")),
    };
    if meta.file_type().is_symlink() {
        return Err("anneal.toml must not be a symlink".into());
    }
    let raw = fs::read_to_string(&path).map_err(|e| format!("reading anneal.toml: {e}"))?;
    let doc: toml::Value =
        toml::from_str(&raw).map_err(|e| format!("parsing workspace anneal.toml: {e}"))?;
    if let Some(provider) = doc
        .get("toolchains")
        .and_then(|t| t.get("provider"))
        .and_then(toml::Value::as_str)
    {
        if provider.eq_ignore_ascii_case("host") {
            return Err(
                "workspace anneal.toml sets `[toolchains] provider = \"host\"`, which is forbidden in scenarios"
                    .into(),
            );
        }
    }
    if let Some(native) = doc.get("verify").and_then(|v| v.get("native")) {
        let non_empty = match native {
            toml::Value::Array(items) => !items.is_empty(),
            _ => true,
        };
        if non_empty {
            return Err(
                "workspace anneal.toml declares `[[verify.native]]` host checks, which are forbidden in scenarios"
                    .into(),
            );
        }
    }
    Ok(())
}

/// Base sanitized environment: strips all `ANNEAL_*` and `GIT_*` variables so
/// neither ambient host opt-ins nor ambient Git config/hooks leak into runs.
fn sanitized_env_base() -> Vec<(OsString, OsString)> {
    std::env::vars_os()
        .filter(|(k, _)| {
            let s = k.to_string_lossy();
            !s.starts_with("ANNEAL_") && !s.starts_with("GIT_")
        })
        .collect()
}

/// Build a sanitized environment for `anneal` subprocesses inside the isolated scenario workspace.
pub fn scenario_anneal_env(store_dir: &Path) -> Vec<(OsString, OsString)> {
    let mut env = sanitized_env_base();
    if let Some(manifest) = std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST") {
        if !manifest.is_empty() {
            env.push((OsString::from("ANNEAL_TOOLCHAIN_MANIFEST"), manifest));
        }
    }
    env.push((
        OsString::from("ANNEAL_STORE_DIR"),
        store_dir.as_os_str().to_os_string(),
    ));
    env.push((
        OsString::from("GIT_CONFIG_GLOBAL"),
        OsString::from("/dev/null"),
    ));
    env.push((OsString::from("GIT_CONFIG_NOSYSTEM"), OsString::from("1")));
    env.push((OsString::from("GIT_TERMINAL_PROMPT"), OsString::from("0")));
    env
}

/// Build a sanitized environment for building approved source targets from the host workspace.
pub fn source_build_env(store_dir: Option<&Path>) -> Vec<(OsString, OsString)> {
    let mut env = sanitized_env_base();
    if let Some(manifest) = std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST") {
        if !manifest.is_empty() {
            env.push((OsString::from("ANNEAL_TOOLCHAIN_MANIFEST"), manifest));
        }
    }
    if let Some(dir) = store_dir {
        env.push((
            OsString::from("ANNEAL_STORE_DIR"),
            dir.as_os_str().to_os_string(),
        ));
    }
    env.push((
        OsString::from("GIT_CONFIG_GLOBAL"),
        OsString::from("/dev/null"),
    ));
    env.push((OsString::from("GIT_CONFIG_NOSYSTEM"), OsString::from("1")));
    env.push((OsString::from("GIT_TERMINAL_PROMPT"), OsString::from("0")));
    env
}

/// Run a hardened `git` command in `repo` with hooks, fsmonitor, filters,
/// external protocols, and GPG signing disabled.
pub fn run_git(repo: &Path, args: &[&str]) -> Result<String, String> {
    let mut env = sanitized_env_base();
    env.push((
        OsString::from("GIT_CONFIG_GLOBAL"),
        OsString::from("/dev/null"),
    ));
    env.push((OsString::from("GIT_CONFIG_NOSYSTEM"), OsString::from("1")));
    env.push((OsString::from("GIT_TERMINAL_PROMPT"), OsString::from("0")));
    env.push((
        OsString::from("GIT_AUTHOR_DATE"),
        OsString::from(DETERMINISTIC_GIT_DATE),
    ));
    env.push((
        OsString::from("GIT_COMMITTER_DATE"),
        OsString::from(DETERMINISTIC_GIT_DATE),
    ));

    let out = Command::new("git")
        .env_clear()
        .envs(env)
        .current_dir(repo)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.autocrlf=false",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "tag.gpgsign=false",
            "-c",
            "protocol.file.allow=never",
            "-c",
            "protocol.ext.allow=never",
            "-c",
            "filter.lfs.smudge=",
            "-c",
            "filter.lfs.clean=",
            "-c",
            "filter.lfs.process=",
            "-c",
            "user.name=Anneal Scenario",
            "-c",
            "user.email=scenario@anneal.invalid",
        ])
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("running git {args:?}: {e}"))?;

    if !out.status.success() {
        return Err(format!(
            "git {} failed (exit {:?}): {}",
            args.join(" "),
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Run `git apply` with patch bytes supplied via stdin after strict validation.
pub fn apply_validated_patch(
    repo: &Path,
    patch: &str,
    reverse: bool,
) -> Result<Vec<PathBuf>, String> {
    let touched = validate_patch_text(patch, repo)?;
    let mut env = sanitized_env_base();
    env.push((
        OsString::from("GIT_CONFIG_GLOBAL"),
        OsString::from("/dev/null"),
    ));
    env.push((OsString::from("GIT_CONFIG_NOSYSTEM"), OsString::from("1")));
    env.push((OsString::from("GIT_TERMINAL_PROMPT"), OsString::from("0")));

    let mut cmd = Command::new("git");
    cmd.env_clear().envs(env).current_dir(repo).args([
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.autocrlf=false",
        "apply",
        "--whitespace=nowarn",
    ]);
    if reverse {
        cmd.arg("-R");
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("spawning git apply: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(patch.as_bytes())
            .map_err(|e| format!("writing patch to git apply: {e}"))?;
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("waiting for git apply: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git apply{} failed (exit {:?}): {}",
            if reverse { " -R" } else { "" },
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(touched)
}

/// Verify optional SHA-256 digest of a `.tar` or `.tar.gz` archive and extract
/// it safely into `dest` with strict path, `.git`, symlink, and size bounds.
pub fn extract_tar_archive_safely(
    archive_path: &Path,
    expected_sha256: Option<&str>,
    strip_prefix: Option<&Path>,
    dest: &Path,
) -> Result<ExtractStats, String> {
    let (actual_digest, is_gzip) = hash_and_probe_archive(archive_path)?;
    if let Some(expected) = expected_sha256 {
        let expected_d = Digest::from_hex(expected)
            .map_err(|e| format!("invalid expected sha256 {expected:?}: {e}"))?;
        if actual_digest != expected_d {
            return Err(format!(
                "archive {} SHA-256 mismatch: expected {}, got {}",
                archive_path.display(),
                expected_d.to_hex(),
                actual_digest.to_hex()
            ));
        }
    }

    fs::create_dir_all(dest)
        .map_err(|e| format!("creating extraction directory {}: {e}", dest.display()))?;

    let file = File::open(archive_path)
        .map_err(|e| format!("opening archive {}: {e}", archive_path.display()))?;
    let mut stats = if is_gzip {
        let gz = MultiGzDecoder::new(file);
        extract_tar_reader(gz, strip_prefix, dest)?
    } else {
        extract_tar_reader(file, strip_prefix, dest)?
    };
    stats.sha256 = Some(actual_digest.to_hex());
    Ok(stats)
}

fn hash_and_probe_archive(path: &Path) -> Result<(Digest, bool), String> {
    let mut file =
        File::open(path).map_err(|e| format!("opening archive {}: {e}", path.display()))?;
    let mut hasher = DigestHasher::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total: u64 = 0;
    let mut magic = [0u8; 2];
    let mut magic_len = 0usize;
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("reading archive {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        if magic_len < 2 {
            let take = (2 - magic_len).min(n);
            magic[magic_len..magic_len + take].copy_from_slice(&buf[..take]);
            magic_len += take;
        }
        total = total.checked_add(n as u64).ok_or("archive size overflow")?;
        if total > MAX_ARCHIVE_BYTES {
            return Err(format!(
                "archive {} exceeds {} byte limit",
                path.display(),
                MAX_ARCHIVE_BYTES
            ));
        }
        hasher.update(&buf[..n]);
    }
    let is_gzip = magic_len == 2 && magic == [0x1f, 0x8b];
    Ok((hasher.finalize(), is_gzip))
}

fn extract_tar_reader<R: Read>(
    reader: R,
    strip_prefix: Option<&Path>,
    dest: &Path,
) -> Result<ExtractStats, String> {
    let mut archive = Archive::new(reader);
    let mut stats = ExtractStats::default();
    let mut matched_prefix = false;
    let mut entries_seen = 0usize;

    let entries = archive
        .entries()
        .map_err(|e| format!("reading tar entries: {e}"))?;
    for entry_res in entries {
        entries_seen += 1;
        if entries_seen > MAX_EXTRACTED_ENTRIES {
            return Err(format!(
                "archive exceeds maximum entry count ({MAX_EXTRACTED_ENTRIES})"
            ));
        }
        let mut entry = entry_res.map_err(|e| format!("reading tar entry: {e}"))?;
        let kind = entry.header().entry_type();
        if matches!(
            kind,
            EntryType::XGlobalHeader
                | EntryType::XHeader
                | EntryType::GNULongName
                | EntryType::GNULongLink
        ) {
            continue;
        }
        let raw_path = entry
            .path()
            .map_err(|e| format!("invalid tar entry path: {e}"))?
            .into_owned();
        let Some(rel) = normalize_archive_entry_path(&raw_path, strip_prefix, &mut matched_prefix)?
        else {
            continue;
        };

        ensure_no_symlink_components(dest, &rel)?;
        let out_path = dest.join(&rel);

        match kind {
            EntryType::Directory => {
                fs::create_dir_all(&out_path)
                    .map_err(|e| format!("creating dir {}: {e}", rel.display()))?;
                stats.dirs += 1;
            }
            EntryType::Regular | EntryType::Continuous => {
                let size = entry
                    .header()
                    .size()
                    .map_err(|e| format!("tar size: {e}"))?;
                if size > MAX_EXTRACTED_FILE_BYTES {
                    return Err(format!(
                        "archive member {} exceeds {} byte limit",
                        rel.display(),
                        MAX_EXTRACTED_FILE_BYTES
                    ));
                }
                stats.bytes = stats
                    .bytes
                    .checked_add(size)
                    .ok_or("extracted byte count overflow")?;
                if stats.bytes > MAX_EXTRACTED_TOTAL_BYTES {
                    return Err(format!(
                        "archive exceeds total extracted size limit ({MAX_EXTRACTED_TOTAL_BYTES} bytes)"
                    ));
                }
                if let Some(parent) = out_path.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|e| format!("creating parent for {}: {e}", rel.display()))?;
                }
                let mut out_file = File::create(&out_path)
                    .map_err(|e| format!("creating file {}: {e}", rel.display()))?;
                let mut limited = (&mut entry).take(MAX_EXTRACTED_FILE_BYTES + 1);
                let copied = io::copy(&mut limited, &mut out_file)
                    .map_err(|e| format!("extracting {}: {e}", rel.display()))?;
                if copied > MAX_EXTRACTED_FILE_BYTES {
                    return Err(format!(
                        "archive member {} exceeded size cap",
                        rel.display()
                    ));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let mode = entry.header().mode().unwrap_or(0o644);
                    let perm = if mode & 0o111 != 0 { 0o755 } else { 0o644 };
                    fs::set_permissions(&out_path, fs::Permissions::from_mode(perm))
                        .map_err(|e| format!("setting permissions on {}: {e}", rel.display()))?;
                }
                stats.files += 1;
            }
            EntryType::Symlink => {
                let link_target = entry
                    .link_name()
                    .map_err(|e| format!("reading symlink target for {}: {e}", rel.display()))?
                    .ok_or_else(|| format!("symlink {} missing target", rel.display()))?;
                let target_str = link_target
                    .to_str()
                    .ok_or_else(|| format!("non-UTF-8 symlink target for {}", rel.display()))?;
                validate_symlink_target(&rel, target_str)?;
                if let Some(parent) = out_path.parent() {
                    fs::create_dir_all(parent).map_err(|e| {
                        format!("creating parent for symlink {}: {e}", rel.display())
                    })?;
                }
                #[cfg(unix)]
                std::os::unix::fs::symlink(target_str, &out_path)
                    .map_err(|e| format!("creating symlink {}: {e}", rel.display()))?;
                stats.symlinks += 1;
            }
            other => {
                return Err(format!(
                    "archive member {} has unsupported tar entry type {:?}",
                    rel.display(),
                    other
                ));
            }
        }
    }

    if let Some(prefix) = strip_prefix.filter(|_| !matched_prefix) {
        return Err(format!(
            "strip_prefix {:?} matched no entries in archive",
            prefix.display()
        ));
    }
    if stats.files == 0 {
        return Err("extracted archive contained no files".into());
    }
    Ok(stats)
}

fn normalize_archive_entry_path(
    raw: &Path,
    strip_prefix: Option<&Path>,
    matched_prefix: &mut bool,
) -> Result<Option<PathBuf>, String> {
    let s = raw
        .to_str()
        .ok_or_else(|| format!("non-UTF-8 archive member path {:?}", raw))?;
    if s.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f) {
        return Err(format!("archive member {s:?} contains control characters"));
    }
    if s.contains('\\') {
        return Err(format!("archive member {s:?} contains backslash"));
    }
    let trimmed = s.trim_start_matches("./").trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "." {
        return Ok(None);
    }
    let mut clean = PathBuf::new();
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::Normal(seg) => {
                let seg_str = seg
                    .to_str()
                    .ok_or_else(|| format!("non-UTF-8 archive segment in {s:?}"))?;
                clean.push(seg_str);
            }
            _ => {
                return Err(format!("archive member {s:?} has unsafe path component"));
            }
        }
    }
    let after_strip = match strip_prefix {
        Some(prefix) => {
            if clean == prefix {
                *matched_prefix = true;
                return Ok(None);
            }
            let Ok(rest) = clean.strip_prefix(prefix) else {
                return Err(format!(
                    "archive member {:?} does not start with strip_prefix {:?}",
                    clean.display(),
                    prefix.display()
                ));
            };
            *matched_prefix = true;
            rest.to_path_buf()
        }
        None => clean,
    };
    if after_strip.as_os_str().is_empty() {
        return Ok(None);
    }
    for comp in after_strip.components() {
        if let Component::Normal(seg) = comp {
            let seg_str = seg.to_string_lossy();
            if seg_str.eq_ignore_ascii_case(".git") || seg_str.eq_ignore_ascii_case(".anneal") {
                return Err(format!(
                    "archive member {} targets forbidden directory {:?}",
                    after_strip.display(),
                    seg_str
                ));
            }
        }
    }
    Ok(Some(after_strip))
}

/// Safely materialize a canonical CAS tree artifact into `dest` as private writable files.
pub fn materialize_tree_safely(
    store: &anneal_store::Store,
    digest: &Digest,
    strip_prefix: Option<&Path>,
    dest: &Path,
) -> Result<ExtractStats, String> {
    let cas = store.cas();
    let entries = decode_manifest(cas, digest)
        .map_err(|e| format!("decoding tree manifest {}: {e}", digest.to_hex()))?;
    if entries.len() > MAX_EXTRACTED_ENTRIES {
        return Err(format!(
            "tree artifact exceeds maximum entry count ({MAX_EXTRACTED_ENTRIES})"
        ));
    }
    fs::create_dir_all(dest)
        .map_err(|e| format!("creating tree destination {}: {e}", dest.display()))?;

    let mut stats = ExtractStats::default();
    let mut matched_prefix = false;

    for entry in entries {
        let Some(rel) =
            normalize_archive_entry_path(&entry.path, strip_prefix, &mut matched_prefix)?
        else {
            continue;
        };
        ensure_no_symlink_components(dest, &rel)?;
        let out_path = dest.join(&rel);
        match entry.kind {
            TreeEntryKind::Dir => {
                fs::create_dir_all(&out_path)
                    .map_err(|e| format!("creating dir {}: {e}", rel.display()))?;
                stats.dirs += 1;
            }
            TreeEntryKind::Symlink(target) => {
                validate_symlink_target(&rel, &target)?;
                if let Some(parent) = out_path.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|e| format!("creating parent for {}: {e}", rel.display()))?;
                }
                #[cfg(unix)]
                std::os::unix::fs::symlink(&target, &out_path)
                    .map_err(|e| format!("creating symlink {}: {e}", rel.display()))?;
                stats.symlinks += 1;
            }
            TreeEntryKind::File { digest, executable } => {
                if let Some(parent) = out_path.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|e| format!("creating parent for {}: {e}", rel.display()))?;
                }
                let mut blob = cas
                    .open_blob(&digest)
                    .map_err(|e| format!("opening blob {}: {e}", digest.to_hex()))?
                    .ok_or_else(|| format!("missing CAS blob {}", digest.to_hex()))?;
                let mut out_file = File::create(&out_path)
                    .map_err(|e| format!("creating file {}: {e}", rel.display()))?;
                let copied = io::copy(&mut blob, &mut out_file)
                    .map_err(|e| format!("copying {}: {e}", rel.display()))?;
                stats.bytes = stats
                    .bytes
                    .checked_add(copied)
                    .ok_or("tree byte count overflow")?;
                if stats.bytes > MAX_EXTRACTED_TOTAL_BYTES {
                    return Err("tree artifact exceeds extracted byte cap".into());
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let perm = if executable { 0o755 } else { 0o644 };
                    fs::set_permissions(&out_path, fs::Permissions::from_mode(perm))
                        .map_err(|e| format!("setting permissions on {}: {e}", rel.display()))?;
                }
                stats.files += 1;
            }
        }
    }

    if let Some(prefix) = strip_prefix.filter(|_| !matched_prefix) {
        return Err(format!(
            "strip_prefix {:?} matched no entries in tree artifact",
            prefix.display()
        ));
    }
    if stats.files == 0 {
        return Err("source tree artifact contained no files".into());
    }
    stats.sha256 = Some(digest.to_hex());
    Ok(stats)
}

/// Copy a workspace directory (`src`) to a clean copy (`dest`), preserving `.git/`
/// and all working tree files while excluding `.anneal/` so clean runs start with
/// zero local Anneal state.
pub fn copy_workspace_excluding_anneal(src: &Path, dest: &Path) -> Result<(), String> {
    copy_dir_recursive(src, src, dest, true)
}

fn copy_dir_recursive(
    root: &Path,
    cur_src: &Path,
    cur_dest: &Path,
    at_root: bool,
) -> Result<(), String> {
    fs::create_dir_all(cur_dest).map_err(|e| format!("creating {}: {e}", cur_dest.display()))?;
    for entry in fs::read_dir(cur_src).map_err(|e| format!("reading {}: {e}", cur_src.display()))? {
        let entry = entry.map_err(|e| format!("reading dir entry: {e}"))?;
        let name = entry.file_name();
        if at_root && name.to_string_lossy().eq_ignore_ascii_case(".anneal") {
            continue;
        }
        let src_path = entry.path();
        let dest_path = cur_dest.join(&name);
        let meta = fs::symlink_metadata(&src_path)
            .map_err(|e| format!("stat {}: {e}", src_path.display()))?;
        if meta.file_type().is_dir() {
            copy_dir_recursive(root, &src_path, &dest_path, false)?;
        } else if meta.file_type().is_symlink() {
            let target = fs::read_link(&src_path)
                .map_err(|e| format!("read_link {}: {e}", src_path.display()))?;
            let rel = src_path.strip_prefix(root).unwrap_or(&src_path);
            let target_str = target
                .to_str()
                .ok_or_else(|| format!("non-UTF-8 symlink target in {}", rel.display()))?;
            validate_symlink_target(rel, target_str)?;
            #[cfg(unix)]
            std::os::unix::fs::symlink(target_str, &dest_path)
                .map_err(|e| format!("creating symlink {}: {e}", dest_path.display()))?;
        } else if meta.file_type().is_file() {
            fs::copy(&src_path, &dest_path)
                .map_err(|e| format!("copying {}: {e}", src_path.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let perm = if meta.permissions().mode() & 0o111 != 0 {
                    0o755
                } else {
                    0o644
                };
                fs::set_permissions(&dest_path, fs::Permissions::from_mode(perm))
                    .map_err(|e| format!("chmod {}: {e}", dest_path.display()))?;
            }
        }
    }
    Ok(())
}
