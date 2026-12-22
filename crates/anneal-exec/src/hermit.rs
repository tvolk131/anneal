//! Opt-in Hermit deterministic execution backend for Linux `x86_64` sealed actions.
//!
//! This module implements discovery, cryptographic pinning, read-only Nix store
//! closure confinement, host preflight validation, and strict command wrapping
//! for Meta's [Hermit](https://github.com/facebookexperimental/hermit) (`hermit-run`)
//! executing **inside** Anneal's Linux `bubblewrap` sealed sandbox.
//!
//! ## Contract and honest scope
//!
//! - **Linux `x86_64` only, fail closed**: [`discover`] refuses every other
//!   OS/architecture immediately without emulation or fallback.
//! - **Explicit trusted pin**: callers must explicitly opt in via
//!   [`ENV_BIN`] (`ANNEAL_HERMIT_BIN`) and [`ENV_SHA256`] (`ANNEAL_HERMIT_SHA256`),
//!   with optional [`ENV_ROOTS`] (`ANNEAL_HERMIT_ROOTS`) listing the read-only
//!   `/nix/store/<entry>` closure roots needed by the binary inside `bubblewrap`.
//!   Ambient `PATH` discovery is never performed.
//! - **Strict upstream flags only**: [`Backend::wrap`] emits upstream-verified
//!   deterministic ptrace flags (`--backend=ptrace run --strict --epoch=...
//!   --seed=0 --sched-seed=0 --sequentialize-threads --deterministic-io
//!   --cpu-profile=x86-64-v2 --network=local --base-env=host --manifest=never --`)
//!   and never passes relaxed flags (`--no-namespace`,
//!   `--unsafe-ignore-host-seccomp`, `--allow-unsupported-syscalls`,
//!   `--no-sequentialize-threads`, `--no-deterministic-io`, `--network=host`,
//!   etc.).
//! - **Prototype limits**: see `docs/hermit.md` for pinned installation
//!   (`hermit-run` 0.5.0), host kernel/PMU/namespace requirements, bubblewrap
//!   `/sys` integration notes, and known syscall/compatibility limits.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use anneal_core::{Digest, DigestHasher};

/// Environment variable naming the pinned Hermit executable under `/nix/store/...`.
pub const ENV_BIN: &str = "ANNEAL_HERMIT_BIN";

/// Environment variable naming the expected 64-hex-character SHA-256 digest of
/// the canonical [`ENV_BIN`] executable bytes.
pub const ENV_SHA256: &str = "ANNEAL_HERMIT_SHA256";

/// Optional colon-separated list of read-only `/nix/store/<entry>` closure roots
/// required to execute [`ENV_BIN`] inside Linux `bubblewrap`.
///
/// When unset or empty, [`Backend::roots`] contains only the `/nix/store/<entry>`
/// root(s) of [`ENV_BIN`] and its canonical target (sufficient for a static or
/// self-contained store binary; dynamically linked Nix builds should export the
/// full `nix-store -qR` closure via `scripts/hermit/print-env.sh`).
pub const ENV_ROOTS: &str = "ANNEAL_HERMIT_ROOTS";

/// Upstream `hermit-run` crates.io release pinned by `scripts/hermit/pin.env`.
pub const PINNED_VERSION: &str = "0.5.0";

/// Upstream `facebookexperimental/hermit` commit corresponding to `0.5.0`.
pub const PINNED_COMMIT: &str = "7b16e1f62194609c48e8863064ab68fd1163fb25";

/// Fixed virtual-time epoch passed to `hermit run --epoch=...`.
///
/// Matches `crate::normalize::SOURCE_DATE_EPOCH` (`946684800` = `2000-01-01T00:00:00Z`)
/// so cooperative tools reading `SOURCE_DATE_EPOCH` and raw clock syscalls
/// intercepted by Hermit observe the exact same starting timestamp.
pub const DEFAULT_EPOCH: &str = "2000-01-01T00:00:00Z";

/// Fixed deterministic PRNG seed passed to `hermit run --seed=...`.
pub const DEFAULT_SEED: u64 = 0;

/// Fixed deterministic scheduler seed passed to `hermit run --sched-seed=...`.
pub const DEFAULT_SCHED_SEED: u64 = 0;

/// Fixed virtual CPUID microarchitecture profile passed to `hermit run --cpu-profile=...`.
///
/// `x86-64-v2` binds no host CPU facts (unlike `auto` or `x86-64-v3`).
pub const DEFAULT_CPU_PROFILE: &str = "x86-64-v2";

/// Canonical store prefix confining the Hermit binary and all mounted closure roots.
const NIX_STORE_PREFIX: &str = "/nix/store";

/// Schema tag folded into [`Backend::identity`]. Bump whenever wrapper flags or
/// identity inputs change.
const IDENTITY_SCHEMA: &str = "hermit-v1";

/// Validated, hash-pinned Hermit backend ready to wrap Linux `x86_64` sealed actions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Backend {
    binary: String,
    sha256: String,
    roots: Vec<PathBuf>,
    roots_digest: String,
}

/// Discover and validate the opt-in pinned Hermit backend from environment
/// variables ([`ENV_BIN`], [`ENV_SHA256`], optional [`ENV_ROOTS`]).
///
/// Fails closed on:
/// - any platform other than Linux `x86_64` (no emulation or silent fallback),
/// - missing, malformed, relative, non-store, symlink-escaping, non-executable,
///   or hash-mismatched [`ENV_BIN`] / [`ENV_SHA256`],
/// - malformed, non-store, missing, or incomplete [`ENV_ROOTS`],
/// - Linux `x86_64` runtime preflight failures (inherited seccomp filter,
///   unrunnable binary, non-Hermit `--version`, or inexact PMU branch counter).
pub fn discover() -> Result<Backend, String> {
    discover_with(
        std::env::consts::OS,
        std::env::consts::ARCH,
        |key| std::env::var_os(key),
        Path::new(NIX_STORE_PREFIX),
        preflight_host,
    )
}

impl Backend {
    /// Stable, canonical backend identity for cache-key inclusion.
    ///
    /// Captures the wrapper policy schema, pinned flags, verified binary
    /// SHA-256 digest, and a SHA-256 digest over the sorted closure roots.
    /// Never starts with `"host:"`.
    pub fn identity(&self) -> String {
        format!(
            "{IDENTITY_SCHEMA};backend=ptrace;strict=1;epoch={DEFAULT_EPOCH};\
             seed={DEFAULT_SEED};sched_seed={DEFAULT_SCHED_SEED};\
             cpu_profile={DEFAULT_CPU_PROFILE};network=local;\
             bin_sha256={};roots_sha256={}",
            self.sha256, self.roots_digest
        )
    }

    /// Sorted, deduplicated read-only `/nix/store/<entry>` roots required to
    /// execute the pinned Hermit binary inside Linux `bubblewrap`.
    pub fn roots(&self) -> Vec<PathBuf> {
        self.roots.clone()
    }

    /// Wrap an action's command `argv` in a strict, deterministic `hermit run`
    /// invocation that runs inside Anneal's `bubblewrap` sandbox.
    ///
    /// Passes only upstream-verified strict flags with explicit time, seed,
    /// deterministic thread scheduling, deterministic I/O, fixed `x86-64-v2`
    /// CPU profile, local network namespace, `--base-env=host` (preserving
    /// bubblewrap's already-scrubbed canonical Anneal environment), and
    /// `--manifest=never` (preventing unkeyed cache writes into `$HOME`).
    pub fn wrap(&self, argv: &[String]) -> Vec<String> {
        let mut out = Vec::with_capacity(14 + argv.len());
        out.push(self.binary.clone());
        out.push("--backend=ptrace".to_owned());
        out.push("run".to_owned());
        out.push("--strict".to_owned());
        out.push(format!("--epoch={DEFAULT_EPOCH}"));
        out.push(format!("--seed={DEFAULT_SEED}"));
        out.push(format!("--sched-seed={DEFAULT_SCHED_SEED}"));
        out.push("--sequentialize-threads".to_owned());
        out.push("--deterministic-io".to_owned());
        out.push(format!("--cpu-profile={DEFAULT_CPU_PROFILE}"));
        out.push("--network=local".to_owned());
        out.push("--base-env=host".to_owned());
        out.push("--manifest=never".to_owned());
        out.push("--".to_owned());
        out.extend(argv.iter().cloned());
        out
    }
}

fn discover_with(
    os: &str,
    arch: &str,
    env_get: impl Fn(&str) -> Option<OsString>,
    store_prefix: &Path,
    preflight: impl Fn(&Path) -> Result<(), String>,
) -> Result<Backend, String> {
    // 1. Fail closed on unsupported OS/arch before reading any host state.
    if os != "linux" || arch != "x86_64" {
        return Err(format!(
            "hermit execution backend requires Linux x86_64, but this host is {os}/{arch} \
             (refusing to emulate or fall back; see docs/hermit.md)"
        ));
    }

    // 2. Require explicit pinned binary path and SHA-256 digest.
    let bin_raw = require_env_utf8(&env_get, ENV_BIN)?;
    let expected_hex = require_env_utf8(&env_get, ENV_SHA256)?;
    let expected_digest = Digest::from_hex(&expected_hex).map_err(|e| {
        format!(
            "invalid `{ENV_SHA256}` value `{expected_hex}`: {e} \
             (expected 64 hex characters for the SHA-256 of `{ENV_BIN}`)"
        )
    })?;

    let bin_path = PathBuf::from(&bin_raw);
    validate_clean_absolute_path(ENV_BIN, &bin_path)?;
    let bin_store_root = store_root_under(&bin_path, store_prefix).ok_or_else(|| {
        format!(
            "`{ENV_BIN}` (`{}`) must point inside a read-only store entry under `{}/<entry>`",
            bin_path.display(),
            store_prefix.display()
        )
    })?;

    // Canonicalize the store prefix once (handles e.g. symlinked temp roots in
    // tests while keeping `/nix/store` exact on Linux).
    let canonical_store_prefix =
        fs::canonicalize(store_prefix).unwrap_or_else(|_| store_prefix.to_path_buf());

    // 3. Resolve symlinks and prove the target stays inside the Nix store.
    let canonical_bin = fs::canonicalize(&bin_path).map_err(|e| {
        format!(
            "failed to resolve `{ENV_BIN}` (`{}`): {e}",
            bin_path.display()
        )
    })?;
    let canonical_bin_str = canonical_bin
        .to_str()
        .ok_or_else(|| {
            format!(
                "resolved `{ENV_BIN}` path `{}` is not valid UTF-8",
                canonical_bin.display()
            )
        })?
        .to_owned();
    let canonical_bin_root = store_root_under(&canonical_bin, &canonical_store_prefix)
        .or_else(|| store_root_under(&canonical_bin, store_prefix))
        .ok_or_else(|| {
            format!(
                "`{ENV_BIN}` (`{}`) resolves to `{}` outside `{}/<entry>`",
                bin_path.display(),
                canonical_bin.display(),
                store_prefix.display()
            )
        })?;
    // Normalize canonical root back onto `store_prefix` when `store_prefix`
    // itself canonicalized to a different spelling (e.g. macOS `/var` -> `/private/var`).
    let normalized_canonical_root =
        normalize_root_to_prefix(&canonical_bin_root, &canonical_store_prefix, store_prefix);

    // 4. Verify regular executable file and exact SHA-256 digest.
    let metadata = fs::metadata(&canonical_bin).map_err(|e| {
        format!(
            "failed to stat `{ENV_BIN}` (`{}`): {e}",
            canonical_bin.display()
        )
    })?;
    if !metadata.is_file() {
        return Err(format!(
            "`{ENV_BIN}` (`{}`) is not a regular file",
            canonical_bin.display()
        ));
    }
    if !is_executable(&metadata) {
        return Err(format!(
            "`{ENV_BIN}` (`{}`) is not executable",
            canonical_bin.display()
        ));
    }

    let actual_digest = hash_file(&canonical_bin).map_err(|e| {
        format!(
            "failed to hash `{ENV_BIN}` (`{}`): {e}",
            canonical_bin.display()
        )
    })?;
    if actual_digest != expected_digest {
        return Err(format!(
            "`{ENV_BIN}` (`{}`) SHA-256 mismatch: expected {}, got {}",
            canonical_bin.display(),
            expected_digest.to_hex(),
            actual_digest.to_hex()
        ));
    }

    // 5. Resolve and validate read-only Nix store closure roots.
    let roots = resolve_roots(
        &env_get,
        store_prefix,
        &canonical_store_prefix,
        &bin_store_root,
        &normalized_canonical_root,
    )?;

    // 6. Run platform runtime preflight (seccomp, --version, host-capabilities).
    preflight(&canonical_bin)?;

    let roots_digest = hash_roots(&roots).to_hex();
    let binary_for_wrap =
        normalize_path_to_prefix(&canonical_bin, &canonical_store_prefix, store_prefix);
    let binary = binary_for_wrap
        .to_str()
        .map(str::to_owned)
        .unwrap_or(canonical_bin_str);

    Ok(Backend {
        binary,
        sha256: actual_digest.to_hex(),
        roots,
        roots_digest,
    })
}

fn require_env_utf8(
    env_get: &impl Fn(&str) -> Option<OsString>,
    name: &str,
) -> Result<String, String> {
    let raw = env_get(name).ok_or_else(|| {
        format!("hermit execution backend requires `{name}` to be set (see docs/hermit.md)")
    })?;
    let text = raw
        .into_string()
        .map_err(|_| format!("`{name}` contains non-UTF-8 bytes"))?;
    if text.is_empty() {
        return Err(format!(
            "hermit execution backend requires non-empty `{name}` (see docs/hermit.md)"
        ));
    }
    Ok(text)
}

fn validate_clean_absolute_path(label: &str, path: &Path) -> Result<(), String> {
    if !path.is_absolute() {
        return Err(format!(
            "`{label}` (`{}`) must be an absolute path",
            path.display()
        ));
    }
    for component in path.components() {
        match component {
            Component::ParentDir | Component::CurDir => {
                return Err(format!(
                    "`{label}` (`{}`) must not contain `.` or `..` components",
                    path.display()
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Extract `<store_prefix>/<single-entry>` if `path` is that store root or lies
/// beneath it. Returns `None` for `<store_prefix>` itself or paths outside it.
fn store_root_under(path: &Path, store_prefix: &Path) -> Option<PathBuf> {
    let rel = path.strip_prefix(store_prefix).ok()?;
    let mut comps = rel.components();
    let first = comps.next()?;
    let Component::Normal(entry) = first else {
        return None;
    };
    if entry.is_empty() {
        return None;
    }
    Some(store_prefix.join(entry))
}

fn normalize_root_to_prefix(
    root: &Path,
    canonical_prefix: &Path,
    display_prefix: &Path,
) -> PathBuf {
    if let Ok(rel) = root.strip_prefix(canonical_prefix) {
        display_prefix.join(rel)
    } else {
        root.to_path_buf()
    }
}

fn normalize_path_to_prefix(
    path: &Path,
    canonical_prefix: &Path,
    display_prefix: &Path,
) -> PathBuf {
    if let Ok(rel) = path.strip_prefix(canonical_prefix) {
        display_prefix.join(rel)
    } else {
        path.to_path_buf()
    }
}

fn resolve_roots(
    env_get: &impl Fn(&str) -> Option<OsString>,
    store_prefix: &Path,
    canonical_store_prefix: &Path,
    bin_store_root: &Path,
    canonical_bin_root: &Path,
) -> Result<Vec<PathBuf>, String> {
    let raw_roots = match env_get(ENV_ROOTS) {
        None => None,
        Some(v) if v.is_empty() => None,
        Some(v) => Some(
            v.into_string()
                .map_err(|_| format!("`{ENV_ROOTS}` contains non-UTF-8 bytes"))?,
        ),
    };

    let Some(raw_roots) = raw_roots else {
        let mut set = BTreeSet::new();
        set.insert(bin_store_root.to_path_buf());
        set.insert(canonical_bin_root.to_path_buf());
        return Ok(set.into_iter().collect());
    };

    let mut roots = BTreeSet::new();
    for entry in raw_roots.split(':') {
        if entry.is_empty() {
            return Err(format!(
                "`{ENV_ROOTS}` contains an empty path entry (`{raw_roots}`); \
                 provide colon-separated `{}/<entry>` store roots",
                store_prefix.display()
            ));
        }
        let path = PathBuf::from(entry);
        validate_clean_absolute_path(ENV_ROOTS, &path)?;
        let expected_root = store_root_under(&path, store_prefix).ok_or_else(|| {
            format!(
                "`{ENV_ROOTS}` entry `{}` is not under `{}/<entry>`",
                path.display(),
                store_prefix.display()
            )
        })?;
        if expected_root != path {
            return Err(format!(
                "`{ENV_ROOTS}` entry `{}` must be an exact store root (`{}`), not a subdirectory",
                path.display(),
                expected_root.display()
            ));
        }
        fs::symlink_metadata(&path).map_err(|e| {
            format!(
                "`{ENV_ROOTS}` root `{}` does not exist or is unreadable: {e}",
                path.display()
            )
        })?;
        let canonical = fs::canonicalize(&path).map_err(|e| {
            format!(
                "failed to resolve `{ENV_ROOTS}` root `{}`: {e}",
                path.display()
            )
        })?;
        let in_store = store_root_under(&canonical, canonical_store_prefix).is_some()
            || store_root_under(&canonical, store_prefix).is_some();
        if !in_store {
            return Err(format!(
                "`{ENV_ROOTS}` root `{}` resolves to `{}` outside `{}/<entry>`",
                path.display(),
                canonical.display(),
                store_prefix.display()
            ));
        }
        roots.insert(path);
    }

    if !roots.contains(bin_store_root) {
        return Err(format!(
            "`{ENV_ROOTS}` must include the store root `{}` of `{ENV_BIN}`",
            bin_store_root.display()
        ));
    }
    if !roots.contains(canonical_bin_root) {
        return Err(format!(
            "`{ENV_ROOTS}` must include the resolved store root `{}` of `{ENV_BIN}`",
            canonical_bin_root.display()
        ));
    }

    Ok(roots.into_iter().collect())
}

#[cfg(unix)]
fn is_executable(metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_metadata: &fs::Metadata) -> bool {
    false
}

fn hash_file(path: &Path) -> io::Result<Digest> {
    let mut file = File::open(path)?;
    let mut hasher = DigestHasher::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize())
}

fn hash_roots(roots: &[PathBuf]) -> Digest {
    let mut hasher = DigestHasher::new();
    hasher.update(b"anneal-hermit-roots-v1\n");
    for root in roots {
        hasher.update(root.to_string_lossy().as_bytes());
        hasher.update(b"\0");
    }
    hasher.finalize()
}

/// Validate `/proc/self/status` `Seccomp:` field.
///
/// Upstream Hermit refuses to start any guest under an inherited seccomp filter
/// (exit 122) unless `--unsafe-ignore-host-seccomp` is passed, which Anneal
/// deliberately never passes.
#[cfg_attr(
    not(all(target_os = "linux", target_arch = "x86_64")),
    allow(dead_code)
)]
fn check_proc_status_seccomp(status: &str) -> Result<(), String> {
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("Seccomp:") {
            let mode = rest.trim();
            return match mode {
                "0" => Ok(()),
                "1" | "2" => Err(format!(
                    "host process has an active seccomp filter (`Seccomp: {mode}` in /proc/self/status); \
                     Hermit refuses inherited seccomp filters in strict mode (refusing to pass \
                     --unsafe-ignore-host-seccomp; run without an outer seccomp filter, e.g. \
                     `--security-opt seccomp=unconfined`)"
                )),
                other => Err(format!(
                    "unexpected `Seccomp:` value `{other}` in /proc/self/status"
                )),
            };
        }
    }
    // Kernels built without CONFIG_SECCOMP omit the field; Hermit requires
    // seccomp filter support to install its own ptrace filter.
    Err(
        "kernel `/proc/self/status` does not report `Seccomp:`; Hermit requires Linux seccomp \
         support to install its own tracee filter"
            .to_owned(),
    )
}

/// Verify `hermit --version` output looks like a Hermit CLI binary.
#[cfg_attr(
    not(all(target_os = "linux", target_arch = "x86_64")),
    allow(dead_code)
)]
fn parse_hermit_version(stdout: &str) -> Result<&str, String> {
    let first_line = stdout.lines().next().unwrap_or("").trim();
    if !first_line.starts_with("hermit ") {
        return Err(format!(
            "`{ENV_BIN} --version` did not identify a Hermit binary (got `{first_line}`)"
        ));
    }
    Ok(first_line)
}

/// Verify `hermit host-capabilities --json` output for strict ptrace execution.
///
/// Upstream Hermit sets `exact_branch_counter.present = false` precisely when
/// `hermit run --strict` will refuse `--backend=ptrace` due to a miscounting
/// host PMU branch counter.
#[cfg_attr(
    not(all(target_os = "linux", target_arch = "x86_64")),
    allow(dead_code)
)]
fn check_host_capabilities_json(stdout: &str) -> Result<(), String> {
    let report: serde_json::Value = serde_json::from_str(stdout).map_err(|e| {
        format!(
            "failed to parse `{ENV_BIN} host-capabilities --json` output: {e} \
             (expected Hermit >= {PINNED_VERSION})"
        )
    })?;
    let verdict = report.get("exact_branch_counter").ok_or_else(|| {
        format!(
            "`{ENV_BIN} host-capabilities --json` did not report `exact_branch_counter` \
             (expected Hermit >= {PINNED_VERSION})"
        )
    })?;
    let present = verdict
        .get("present")
        .and_then(serde_json::Value::as_bool)
        .ok_or_else(|| {
            "`hermit host-capabilities --json` field `exact_branch_counter.present` is not a boolean"
                .to_owned()
        })?;
    if !present {
        let evidence = verdict
            .get("evidence")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("no evidence reported");
        return Err(format!(
            "host failed Hermit strict branch-counter preflight: {evidence}"
        ));
    }
    Ok(())
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn preflight_host(binary: &Path) -> Result<(), String> {
    use std::process::{Command, Stdio};

    let status_text = fs::read_to_string("/proc/self/status")
        .map_err(|e| format!("failed to read /proc/self/status during Hermit preflight: {e}"))?;
    check_proc_status_seccomp(&status_text)?;

    let version_out = Command::new(binary)
        .arg("--version")
        .env_clear()
        .stdin(Stdio::null())
        .output()
        .map_err(|e| {
            format!(
                "failed to execute `{}` --version during Hermit preflight: {e}",
                binary.display()
            )
        })?;
    if !version_out.status.success() {
        let stderr = String::from_utf8_lossy(&version_out.stderr);
        return Err(format!(
            "`{}` --version failed ({}): {}",
            binary.display(),
            version_out.status,
            stderr.trim()
        ));
    }
    let version_stdout = String::from_utf8_lossy(&version_out.stdout);
    parse_hermit_version(&version_stdout)?;

    let caps_out = Command::new(binary)
        .args(["host-capabilities", "--json"])
        .env_clear()
        .stdin(Stdio::null())
        .output()
        .map_err(|e| {
            format!(
                "failed to execute `{}` host-capabilities --json during Hermit preflight: {e}",
                binary.display()
            )
        })?;
    if !caps_out.status.success() {
        let stderr = String::from_utf8_lossy(&caps_out.stderr);
        return Err(format!(
            "`{}` host-capabilities --json failed ({}): {}",
            binary.display(),
            caps_out.status,
            stderr.trim()
        ));
    }
    let caps_stdout = String::from_utf8_lossy(&caps_out.stdout);
    check_host_capabilities_json(&caps_stdout)?;

    Ok(())
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn preflight_host(_binary: &Path) -> Result<(), String> {
    Err(format!(
        "hermit runtime preflight is only supported on Linux x86_64 (current host: {}/{})",
        std::env::consts::OS,
        std::env::consts::ARCH
    ))
}

// Keep `OsStr` import used on all targets (via `store_root_under` / future checks).
#[allow(dead_code)]
fn _assert_backend_traits() {
    fn assert_clone_debug<T: Clone + std::fmt::Debug>() {}
    assert_clone_debug::<Backend>();
    let _ = OsStr::new("");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use tempfile::TempDir;

    struct FakeStore {
        _tmp: TempDir,
        store_dir: PathBuf,
    }

    impl FakeStore {
        fn new() -> Self {
            let tmp = TempDir::new().unwrap();
            let store_dir = tmp.path().join("nix/store");
            fs::create_dir_all(&store_dir).unwrap();
            Self {
                _tmp: tmp,
                store_dir,
            }
        }

        fn add_root(&self, name: &str) -> PathBuf {
            let root = self.store_dir.join(name);
            fs::create_dir_all(&root).unwrap();
            root
        }

        fn add_executable(
            &self,
            root_name: &str,
            rel: &str,
            contents: &[u8],
        ) -> (PathBuf, PathBuf, String) {
            let root = self.add_root(root_name);
            let path = root.join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&path, contents).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            let sha = Digest::of(contents).to_hex();
            (root, path, sha)
        }
    }

    fn env_from(pairs: &[(&str, String)]) -> impl Fn(&str) -> Option<OsString> {
        let map: BTreeMap<String, OsString> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), OsString::from(v)))
            .collect();
        move |key| map.get(key).cloned()
    }

    fn ok_preflight(_: &Path) -> Result<(), String> {
        Ok(())
    }

    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    #[test]
    fn discover_fails_closed_on_this_non_linux_x86_64_host() {
        let err = discover().unwrap_err();
        assert!(
            err.contains("Linux x86_64"),
            "expected Linux x86_64 error, got: {err}"
        );
        assert!(
            err.contains(std::env::consts::OS) && err.contains(std::env::consts::ARCH),
            "expected host os/arch in error, got: {err}"
        );
    }

    #[test]
    fn unsupported_os_and_arch_combinations_fail_closed() {
        let store = FakeStore::new();
        for (os, arch) in [
            ("macos", "aarch64"),
            ("macos", "x86_64"),
            ("linux", "aarch64"),
            ("linux", "riscv64"),
            ("windows", "x86_64"),
        ] {
            let err =
                discover_with(os, arch, env_from(&[]), &store.store_dir, ok_preflight).unwrap_err();
            assert!(
                err.contains("Linux x86_64") && err.contains(&format!("{os}/{arch}")),
                "unexpected error for {os}/{arch}: {err}"
            );
        }
    }

    #[test]
    fn missing_or_malformed_env_vars_fail_closed() {
        let store = FakeStore::new();
        let (_, bin, sha) = store.add_executable("aaa-hermit-0.5.0", "bin/hermit", b"hermit-bin");

        let err = discover_with(
            "linux",
            "x86_64",
            env_from(&[]),
            &store.store_dir,
            ok_preflight,
        )
        .unwrap_err();
        assert!(err.contains(ENV_BIN), "{err}");

        let err = discover_with(
            "linux",
            "x86_64",
            env_from(&[(ENV_BIN, String::new()), (ENV_SHA256, sha.clone())]),
            &store.store_dir,
            ok_preflight,
        )
        .unwrap_err();
        assert!(err.contains(ENV_BIN), "{err}");

        let err = discover_with(
            "linux",
            "x86_64",
            env_from(&[(ENV_BIN, bin.to_string_lossy().into_owned())]),
            &store.store_dir,
            ok_preflight,
        )
        .unwrap_err();
        assert!(err.contains(ENV_SHA256), "{err}");

        for bad_sha in ["", "not-hex", "deadbeef", &format!("sha256:{sha}")] {
            let err = discover_with(
                "linux",
                "x86_64",
                env_from(&[
                    (ENV_BIN, bin.to_string_lossy().into_owned()),
                    (ENV_SHA256, bad_sha.to_owned()),
                ]),
                &store.store_dir,
                ok_preflight,
            )
            .unwrap_err();
            assert!(err.contains(ENV_SHA256), "bad_sha={bad_sha:?}: {err}");
        }
    }

    #[test]
    fn binary_path_confinement_permissions_and_hash_checks_fail_closed() {
        let store = FakeStore::new();
        let (_, bin, sha) = store.add_executable("aaa-hermit-0.5.0", "bin/hermit", b"real-hermit");

        // Relative path rejected.
        let err = discover_with(
            "linux",
            "x86_64",
            env_from(&[
                (ENV_BIN, "bin/hermit".to_owned()),
                (ENV_SHA256, sha.clone()),
            ]),
            &store.store_dir,
            ok_preflight,
        )
        .unwrap_err();
        assert!(err.contains("absolute"), "{err}");

        // Traversal rejected.
        let traversal = store
            .store_dir
            .join("aaa-hermit-0.5.0/../aaa-hermit-0.5.0/bin/hermit");
        let err = discover_with(
            "linux",
            "x86_64",
            env_from(&[
                (ENV_BIN, traversal.to_string_lossy().into_owned()),
                (ENV_SHA256, sha.clone()),
            ]),
            &store.store_dir,
            ok_preflight,
        )
        .unwrap_err();
        assert!(err.contains(".."), "{err}");

        // Path outside store rejected.
        let outside = store._tmp.path().join("usr/bin/hermit");
        fs::create_dir_all(outside.parent().unwrap()).unwrap();
        fs::write(&outside, b"real-hermit").unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o755)).unwrap();
        let err = discover_with(
            "linux",
            "x86_64",
            env_from(&[
                (ENV_BIN, outside.to_string_lossy().into_owned()),
                (ENV_SHA256, sha.clone()),
            ]),
            &store.store_dir,
            ok_preflight,
        )
        .unwrap_err();
        assert!(err.contains("must point inside"), "{err}");

        // Symlink inside store pointing outside store rejected.
        let escape_root = store.add_root("bbb-escape");
        let escape_link = escape_root.join("bin/hermit");
        fs::create_dir_all(escape_link.parent().unwrap()).unwrap();
        symlink(&outside, &escape_link).unwrap();
        let err = discover_with(
            "linux",
            "x86_64",
            env_from(&[
                (ENV_BIN, escape_link.to_string_lossy().into_owned()),
                (ENV_SHA256, sha.clone()),
            ]),
            &store.store_dir,
            ok_preflight,
        )
        .unwrap_err();
        assert!(err.contains("outside"), "{err}");

        // Directory rejected.
        let dir_path = store.add_root("ccc-dir");
        let err = discover_with(
            "linux",
            "x86_64",
            env_from(&[
                (ENV_BIN, dir_path.to_string_lossy().into_owned()),
                (ENV_SHA256, sha.clone()),
            ]),
            &store.store_dir,
            ok_preflight,
        )
        .unwrap_err();
        assert!(err.contains("regular file"), "{err}");

        // Non-executable file rejected.
        let (_, non_exec, non_exec_sha) =
            store.add_executable("ddd-noexec", "bin/hermit", b"no-exec");
        fs::set_permissions(&non_exec, fs::Permissions::from_mode(0o644)).unwrap();
        let err = discover_with(
            "linux",
            "x86_64",
            env_from(&[
                (ENV_BIN, non_exec.to_string_lossy().into_owned()),
                (ENV_SHA256, non_exec_sha),
            ]),
            &store.store_dir,
            ok_preflight,
        )
        .unwrap_err();
        assert!(err.contains("not executable"), "{err}");

        // SHA-256 mismatch rejected with expected and actual digests.
        let wrong_sha = Digest::of(b"different-bytes").to_hex();
        let err = discover_with(
            "linux",
            "x86_64",
            env_from(&[
                (ENV_BIN, bin.to_string_lossy().into_owned()),
                (ENV_SHA256, wrong_sha.clone()),
            ]),
            &store.store_dir,
            ok_preflight,
        )
        .unwrap_err();
        assert!(
            err.contains("SHA-256 mismatch") && err.contains(&wrong_sha) && err.contains(&sha),
            "{err}"
        );
    }

    #[test]
    fn valid_discovery_normalizes_hash_roots_identity_and_strict_wrap() {
        let store = FakeStore::new();
        let (hermit_root, bin, sha) =
            store.add_executable("aaa-hermit-0.5.0", "bin/hermit", b"pinned-hermit-0.5.0");
        let glibc_root = store.add_root("bbb-glibc-2.40");
        let unwind_root = store.add_root("ccc-libunwind");

        // Unsorted + duplicate roots + uppercase hex digest normalize cleanly.
        let roots_env = format!(
            "{}:{}:{}:{}",
            unwind_root.display(),
            hermit_root.display(),
            glibc_root.display(),
            unwind_root.display()
        );
        let backend_a = discover_with(
            "linux",
            "x86_64",
            env_from(&[
                (ENV_BIN, bin.to_string_lossy().into_owned()),
                (ENV_SHA256, sha.to_ascii_uppercase()),
                (ENV_ROOTS, roots_env),
            ]),
            &store.store_dir,
            ok_preflight,
        )
        .unwrap();

        let sorted_roots_env = format!(
            "{}:{}:{}",
            hermit_root.display(),
            glibc_root.display(),
            unwind_root.display()
        );
        let backend_b = discover_with(
            "linux",
            "x86_64",
            env_from(&[
                (ENV_BIN, bin.to_string_lossy().into_owned()),
                (ENV_SHA256, sha.clone()),
                (ENV_ROOTS, sorted_roots_env),
            ]),
            &store.store_dir,
            ok_preflight,
        )
        .unwrap();

        assert_eq!(backend_a, backend_b);
        assert_eq!(
            backend_a.roots(),
            vec![hermit_root.clone(), glibc_root.clone(), unwind_root.clone()]
        );
        assert_eq!(backend_a.identity(), backend_b.identity());
        assert!(
            !backend_a.identity().starts_with("host:"),
            "hermit backend must not be treated as host-probed"
        );
        assert!(backend_a.identity().contains(&format!("bin_sha256={sha}")));

        // Changing roots changes identity.
        let backend_minimal = discover_with(
            "linux",
            "x86_64",
            env_from(&[
                (ENV_BIN, bin.to_string_lossy().into_owned()),
                (ENV_SHA256, sha.clone()),
            ]),
            &store.store_dir,
            ok_preflight,
        )
        .unwrap();
        assert_eq!(backend_minimal.roots(), vec![hermit_root]);
        assert_ne!(backend_a.identity(), backend_minimal.identity());

        // Verify strict wrap argv and absence of every relaxed flag.
        let guest_argv = vec![
            "/nix/store/zzz-coreutils/bin/sh".to_owned(),
            "-c".to_owned(),
            "date -u && head -c 16 /dev/urandom".to_owned(),
        ];
        let wrapped = backend_a.wrap(&guest_argv);
        assert_eq!(
            wrapped,
            vec![
                bin.to_string_lossy().into_owned(),
                "--backend=ptrace".to_owned(),
                "run".to_owned(),
                "--strict".to_owned(),
                format!("--epoch={DEFAULT_EPOCH}"),
                format!("--seed={DEFAULT_SEED}"),
                format!("--sched-seed={DEFAULT_SCHED_SEED}"),
                "--sequentialize-threads".to_owned(),
                "--deterministic-io".to_owned(),
                format!("--cpu-profile={DEFAULT_CPU_PROFILE}"),
                "--network=local".to_owned(),
                "--base-env=host".to_owned(),
                "--manifest=never".to_owned(),
                "--".to_owned(),
                "/nix/store/zzz-coreutils/bin/sh".to_owned(),
                "-c".to_owned(),
                "date -u && head -c 16 /dev/urandom".to_owned(),
            ]
        );

        let hermit_flags = &wrapped[..wrapped.iter().position(|a| a == "--").unwrap()];
        for forbidden in [
            "--no-namespace",
            "--core-only",
            "--unsafe-ignore-host-seccomp",
            "--allow-unsupported-syscalls",
            "--no-sequentialize-threads",
            "--no-deterministic-io",
            "--no-virtualize-time",
            "--no-virtualize-cpuid",
            "--no-virtualize-metadata",
            "--network=host",
            "--max-timeslice=disabled",
            "--imprecise-timers",
            "--chaos",
            "--namespace-only",
            "--lite",
            "--strace-only",
            "--debug-futex-mode=external",
            "--seed-from=SystemRandom",
        ] {
            assert!(
                !hermit_flags.iter().any(|arg| arg == forbidden),
                "wrap() must never emit relaxed flag {forbidden}"
            );
        }
    }

    #[test]
    fn in_store_symlink_includes_both_store_roots_and_wraps_canonical_binary() {
        let store = FakeStore::new();
        let (target_root, target_bin, sha) =
            store.add_executable("bbb-hermit-0.5.0", "bin/hermit", b"hermit-elf");
        let wrapper_root = store.add_root("aaa-hermit-profile");
        let wrapper_bin = wrapper_root.join("bin/hermit");
        fs::create_dir_all(wrapper_bin.parent().unwrap()).unwrap();
        symlink(&target_bin, &wrapper_bin).unwrap();

        let backend = discover_with(
            "linux",
            "x86_64",
            env_from(&[
                (ENV_BIN, wrapper_bin.to_string_lossy().into_owned()),
                (ENV_SHA256, sha.clone()),
            ]),
            &store.store_dir,
            ok_preflight,
        )
        .unwrap();

        assert_eq!(
            backend.roots(),
            vec![wrapper_root.clone(), target_root.clone()]
        );
        assert_eq!(
            backend.wrap(&["/bin/true".to_owned()])[0],
            target_bin.to_string_lossy()
        );

        // If ANNEAL_HERMIT_ROOTS omits target_root, fail closed.
        let err = discover_with(
            "linux",
            "x86_64",
            env_from(&[
                (ENV_BIN, wrapper_bin.to_string_lossy().into_owned()),
                (ENV_SHA256, sha),
                (ENV_ROOTS, wrapper_root.to_string_lossy().into_owned()),
            ]),
            &store.store_dir,
            ok_preflight,
        )
        .unwrap_err();
        assert!(err.contains("resolved store root"), "{err}");
    }

    #[test]
    fn invalid_roots_entries_fail_closed() {
        let store = FakeStore::new();
        let (hermit_root, bin, sha) =
            store.add_executable("aaa-hermit-0.5.0", "bin/hermit", b"hermit-bin");
        let other_root = store.add_root("bbb-glibc");
        let outside = store._tmp.path().join("etc");
        fs::create_dir_all(&outside).unwrap();
        let escape_root = store.store_dir.join("ccc-escape");
        symlink(&outside, &escape_root).unwrap();

        let cases = [
            ("empty segment", format!("{}:", hermit_root.display())),
            (
                "double colon",
                format!("{}::{}", hermit_root.display(), other_root.display()),
            ),
            (
                "outside store",
                format!("{}:{}", hermit_root.display(), outside.display()),
            ),
            (
                "bare store dir",
                format!("{}:{}", hermit_root.display(), store.store_dir.display()),
            ),
            (
                "subdirectory",
                format!("{}:{}/bin", hermit_root.display(), hermit_root.display()),
            ),
            (
                "missing root",
                format!(
                    "{}:{}/ddd-missing",
                    hermit_root.display(),
                    store.store_dir.display()
                ),
            ),
            (
                "symlink escape",
                format!("{}:{}", hermit_root.display(), escape_root.display()),
            ),
            (
                "missing binary root",
                other_root.to_string_lossy().into_owned(),
            ),
        ];

        for (label, roots_val) in cases {
            let err = discover_with(
                "linux",
                "x86_64",
                env_from(&[
                    (ENV_BIN, bin.to_string_lossy().into_owned()),
                    (ENV_SHA256, sha.clone()),
                    (ENV_ROOTS, roots_val),
                ]),
                &store.store_dir,
                ok_preflight,
            )
            .unwrap_err();
            assert!(err.contains(ENV_ROOTS), "case {label}: {err}");
        }
    }

    #[test]
    fn preflight_error_fails_closed() {
        let store = FakeStore::new();
        let (_, bin, sha) = store.add_executable("aaa-hermit-0.5.0", "bin/hermit", b"hermit-bin");

        let err = discover_with(
            "linux",
            "x86_64",
            env_from(&[
                (ENV_BIN, bin.to_string_lossy().into_owned()),
                (ENV_SHA256, sha),
            ]),
            &store.store_dir,
            |_| Err("preflight denied: inherited seccomp filter".to_owned()),
        )
        .unwrap_err();
        assert!(err.contains("preflight denied"), "{err}");
    }

    #[test]
    fn preflight_parsers_validate_seccomp_version_and_capabilities() {
        assert!(check_proc_status_seccomp("Name:\tanneal\nSeccomp:\t0\n").is_ok());
        assert!(check_proc_status_seccomp("Seccomp:\t2\n")
            .unwrap_err()
            .contains("seccomp filter"));
        assert!(check_proc_status_seccomp("Seccomp:\t1\n")
            .unwrap_err()
            .contains("seccomp filter"));
        assert!(check_proc_status_seccomp("Name:\tanneal\n")
            .unwrap_err()
            .contains("Seccomp:"));

        assert_eq!(
            parse_hermit_version("hermit 0.5.0 (2026-10-20, g7b16e1f62194)\n").unwrap(),
            "hermit 0.5.0 (2026-10-20, g7b16e1f62194)"
        );
        assert!(parse_hermit_version("bash 5.2.0\n").is_err());

        let caps_ok = r#"{
            "schema": 2,
            "host_capabilities": {
                "cpuid-faulting": {"present": true, "evidence": "ok"},
                "kvm": {"present": false, "evidence": "no /dev/kvm"}
            },
            "exact_branch_counter": {"present": true, "evidence": "validated"}
        }"#;
        assert!(check_host_capabilities_json(caps_ok).is_ok());

        let caps_bad = r#"{
            "schema": 2,
            "host_capabilities": {},
            "exact_branch_counter": {"present": false, "evidence": "PMU miscounts RCBs"}
        }"#;
        assert!(check_host_capabilities_json(caps_bad)
            .unwrap_err()
            .contains("PMU miscounts RCBs"));

        assert!(check_host_capabilities_json("not json").is_err());
        assert!(check_host_capabilities_json("{}").is_err());
    }
}
