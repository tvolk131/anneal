//! Locked `uv.lock` parsing and PEP 425 wheel selection for `python_workspace`.
//!
//! `python_workspace` fetches only hash-pinned binary wheels selected for the
//! active Python interpreter and target platform, using Anneal's native
//! fixed-output downloader (`CachePolicy::FixedOutput`). Source builds
//! (`--no-build`) and VCS (`git`) sources are not supported offline.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use anneal_core::Digest;
use serde::Deserialize;

use crate::RuleError;

/// Parsed representation of `uv.lock` (version 1).
#[derive(Debug, Clone)]
pub(crate) struct UvLock {
    pub packages: Vec<UvPackage>,
}

/// One `[[package]]` entry in `uv.lock`.
#[derive(Debug, Clone)]
pub(crate) struct UvPackage {
    pub name: String,
    pub version: Option<String>,
    pub source: UvSource,
    pub wheels: Vec<UvWheel>,
    pub has_sdist: bool,
}

/// The `source = { ... }` table of a `uv.lock` package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UvSource {
    Registry(String),
    Editable(PathBuf),
    Virtual(PathBuf),
    Path(PathBuf),
    Directory(PathBuf),
    Url(String),
    Git(String),
    Other(String),
}

/// One wheel entry in `package.wheels`.
#[derive(Debug, Clone)]
pub(crate) struct UvWheel {
    pub url: Option<String>,
    pub filename: Option<String>,
    pub hash: Option<String>,
}

/// One external wheel selected for fixed-output fetching.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SelectedWheel {
    pub pkg_name: String,
    pub pkg_version: String,
    pub url: String,
    pub filename: String,
    pub sha256: Digest,
}

/// Target operating system for PEP 425 platform tag matching.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TargetOs {
    MacOs,
    Linux,
    Windows,
}

/// Target CPU architecture for PEP 425 platform tag matching.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TargetArch {
    X86_64,
    Aarch64,
    X86,
    Armv7l,
    Ppc64le,
    S390x,
    Riscv64,
}

/// Linux C library flavor and version for `manylinux` / `musllinux` matching.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LinuxLibc {
    Glibc(u32, u32),
    Musl(u32, u32),
}

/// Interpreter and platform profile used to select compatible PEP 425 wheels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PythonTarget {
    pub major: u32,
    pub minor: Option<u32>,
    /// PEP 425 implementation prefix: `"cp"` for CPython, `"pp"` for PyPy.
    pub impl_tag: String,
    /// PEP 703 free-threaded build (e.g. `cp313t`), where `abi3` wheels are incompatible.
    pub gil_disabled: bool,
    pub os: TargetOs,
    pub arch: TargetArch,
    /// Maximum supported macOS `(major, minor)` version (e.g. `(15, 0)`).
    pub macos_version: Option<(u32, u32)>,
    pub linux_libc: Option<LinuxLibc>,
}

impl PythonTarget {
    pub(crate) fn describe(&self) -> String {
        let py = match self.minor {
            Some(minor) => format!(
                "{}{}.{}{}",
                self.impl_tag,
                self.major,
                minor,
                if self.gil_disabled { "t" } else { "" }
            ),
            None => format!("{}{}", self.impl_tag, self.major),
        };
        let os = match self.os {
            TargetOs::MacOs => "macos",
            TargetOs::Linux => "linux",
            TargetOs::Windows => "windows",
        };
        let arch = match self.arch {
            TargetArch::X86_64 => "x86_64",
            TargetArch::Aarch64 => "aarch64",
            TargetArch::X86 => "i686",
            TargetArch::Armv7l => "armv7l",
            TargetArch::Ppc64le => "ppc64le",
            TargetArch::S390x => "s390x",
            TargetArch::Riscv64 => "riscv64",
        };
        format!("{py} on {os}/{arch}")
    }

    /// Infer a target profile without executing Python (query-free fallback).
    pub(crate) fn from_platform_and_bin(target_triple: &str, python_bin: &str) -> Self {
        let lower = target_triple.to_ascii_lowercase();
        let is_host = lower == "host" || lower.is_empty();

        let os = if !is_host {
            if lower.contains("apple") || lower.contains("darwin") || lower.contains("macos") {
                TargetOs::MacOs
            } else if lower.contains("windows") || lower.contains("win32") || lower.contains("msvc")
            {
                TargetOs::Windows
            } else {
                TargetOs::Linux
            }
        } else if cfg!(target_os = "macos") {
            TargetOs::MacOs
        } else if cfg!(target_os = "windows") {
            TargetOs::Windows
        } else {
            TargetOs::Linux
        };

        let arch = if !is_host {
            if lower.contains("aarch64") || lower.contains("arm64") {
                TargetArch::Aarch64
            } else if lower.contains("x86_64") || lower.contains("amd64") {
                TargetArch::X86_64
            } else if lower.contains("i686") || lower.contains("i386") || lower.contains("x86") {
                TargetArch::X86
            } else if lower.contains("armv7") {
                TargetArch::Armv7l
            } else if lower.contains("powerpc64le") || lower.contains("ppc64le") {
                TargetArch::Ppc64le
            } else if lower.contains("s390x") {
                TargetArch::S390x
            } else if lower.contains("riscv64") {
                TargetArch::Riscv64
            } else {
                host_arch()
            }
        } else {
            host_arch()
        };

        let (major, minor) = infer_python_version_from_path(python_bin).unwrap_or((3, None));
        let linux_libc = if os == TargetOs::Linux {
            if lower.contains("musl") {
                Some(LinuxLibc::Musl(1, 2))
            } else {
                Some(LinuxLibc::Glibc(2, 35))
            }
        } else {
            None
        };

        PythonTarget {
            major,
            minor,
            impl_tag: "cp".to_owned(),
            gil_disabled: false,
            os,
            arch,
            macos_version: (os == TargetOs::MacOs).then_some((15, 0)),
            linux_libc,
        }
    }

    /// Construct an authoritative profile from the sandboxed Python probe JSON.
    pub(crate) fn from_probe_json(bytes: &[u8]) -> Result<Self, RuleError> {
        #[derive(Deserialize)]
        struct Probe {
            major: u32,
            minor: u32,
            #[serde(rename = "impl")]
            impl_name: String,
            sys_platform: String,
            machine: String,
            #[serde(default)]
            mac_ver: String,
            #[serde(default)]
            libc_ver: Vec<String>,
            #[serde(default)]
            host_gnu_type: String,
            #[serde(default)]
            gil_disabled: bool,
        }

        let probe: Probe = serde_json::from_slice(bytes).map_err(|e| {
            RuleError::Message(format!("python_workspace: invalid python probe JSON: {e}"))
        })?;

        let impl_tag = match probe.impl_name.as_str() {
            "cpython" => "cp".to_owned(),
            "pypy" => "pp".to_owned(),
            other => other.to_owned(),
        };

        let os = match probe.sys_platform.as_str() {
            "darwin" => TargetOs::MacOs,
            "win32" | "cygwin" => TargetOs::Windows,
            _ => TargetOs::Linux,
        };

        let arch = match probe.machine.to_ascii_lowercase().as_str() {
            "arm64" | "aarch64" => TargetArch::Aarch64,
            "x86_64" | "amd64" => TargetArch::X86_64,
            "i386" | "i686" | "x86" => TargetArch::X86,
            "armv7l" => TargetArch::Armv7l,
            "ppc64le" => TargetArch::Ppc64le,
            "s390x" => TargetArch::S390x,
            "riscv64" => TargetArch::Riscv64,
            _ => host_arch(),
        };

        let macos_version = if os == TargetOs::MacOs {
            Some(parse_major_minor(&probe.mac_ver).unwrap_or((15, 0)))
        } else {
            None
        };

        let linux_libc = if os == TargetOs::Linux {
            let libc_name = probe.libc_ver.first().map(String::as_str).unwrap_or("");
            let libc_ver = probe.libc_ver.get(1).map(String::as_str).unwrap_or("");
            if libc_name.eq_ignore_ascii_case("musl")
                || probe.host_gnu_type.to_ascii_lowercase().contains("musl")
            {
                let (maj, min) = parse_major_minor(libc_ver).unwrap_or((1, 2));
                Some(LinuxLibc::Musl(maj, min))
            } else {
                let (maj, min) = parse_major_minor(libc_ver).unwrap_or((2, 35));
                Some(LinuxLibc::Glibc(maj, min))
            }
        } else {
            None
        };

        Ok(PythonTarget {
            major: probe.major,
            minor: Some(probe.minor),
            impl_tag,
            gil_disabled: probe.gil_disabled,
            os,
            arch,
            macos_version,
            linux_libc,
        })
    }
}

fn host_arch() -> TargetArch {
    match std::env::consts::ARCH {
        "aarch64" => TargetArch::Aarch64,
        "x86_64" => TargetArch::X86_64,
        "x86" => TargetArch::X86,
        "arm" => TargetArch::Armv7l,
        "powerpc64" => TargetArch::Ppc64le,
        "s390x" => TargetArch::S390x,
        "riscv64" => TargetArch::Riscv64,
        _ => TargetArch::X86_64,
    }
}

fn infer_python_version_from_path(python_bin: &str) -> Option<(u32, Option<u32>)> {
    let name = Path::new(python_bin).file_name()?.to_str()?;
    let rest = name
        .strip_prefix("python")
        .or_else(|| name.strip_prefix("cpython-"))?;
    let trimmed = rest.trim_end_matches('t');
    let mut parts = trimmed.split('.');
    let major: u32 = parts.next()?.parse().ok()?;
    let minor = parts.next().and_then(|s| s.parse().ok());
    Some((major, minor))
}

fn parse_major_minor(s: &str) -> Option<(u32, u32)> {
    let mut parts = s.trim().split('.');
    let major: u32 = parts.next()?.parse().ok()?;
    let minor: u32 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    Some((major, minor))
}

/// PEP 503 package name normalization (`Foo_Bar.Baz` -> `foo-bar-baz`).
pub(crate) fn normalize_pkg_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut prev_dash = false;
    for ch in name.chars() {
        if matches!(ch, '-' | '_' | '.') {
            if !prev_dash {
                out.push('-');
                prev_dash = true;
            }
        } else {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        }
    }
    out
}

/// Parse `uv.lock` text into [`UvLock`].
pub(crate) fn parse_uv_lock(text: &str) -> Result<UvLock, RuleError> {
    let doc: toml::Value = toml::from_str(text).map_err(|e| {
        RuleError::Message(format!("python_workspace: failed to parse uv.lock: {e}"))
    })?;
    let table = doc.as_table().ok_or_else(|| {
        RuleError::Message("python_workspace: uv.lock root must be a TOML table".into())
    })?;

    if let Some(version) = table.get("version").and_then(toml::Value::as_integer) {
        if version != 1 {
            return Err(RuleError::Message(format!(
                "python_workspace: unsupported uv.lock version {version} (expected 1)"
            )));
        }
    }

    let mut packages = Vec::new();
    if let Some(pkgs) = table.get("package").and_then(toml::Value::as_array) {
        for pkg in pkgs {
            let pkg_tbl = pkg.as_table().ok_or_else(|| {
                RuleError::Message("python_workspace: uv.lock [[package]] must be a table".into())
            })?;
            let name = pkg_tbl
                .get("name")
                .and_then(toml::Value::as_str)
                .ok_or_else(|| {
                    RuleError::Message(
                        "python_workspace: uv.lock [[package]] is missing `name`".into(),
                    )
                })?
                .to_owned();
            let version = pkg_tbl
                .get("version")
                .and_then(toml::Value::as_str)
                .map(ToOwned::to_owned);
            let source_tbl = pkg_tbl
                .get("source")
                .and_then(toml::Value::as_table)
                .ok_or_else(|| {
                    RuleError::Message(format!(
                        "python_workspace: uv.lock package `{name}` is missing `source`"
                    ))
                })?;
            let source = parse_source(source_tbl, &name)?;

            let mut wheels = Vec::new();
            if let Some(wheel_arr) = pkg_tbl.get("wheels").and_then(toml::Value::as_array) {
                for w in wheel_arr {
                    let wt = w.as_table().ok_or_else(|| {
                        RuleError::Message(format!(
                            "python_workspace: uv.lock package `{name}` has non-table wheel entry"
                        ))
                    })?;
                    wheels.push(UvWheel {
                        url: wt
                            .get("url")
                            .and_then(toml::Value::as_str)
                            .map(ToOwned::to_owned),
                        filename: wt
                            .get("filename")
                            .and_then(toml::Value::as_str)
                            .map(ToOwned::to_owned),
                        hash: wt
                            .get("hash")
                            .and_then(toml::Value::as_str)
                            .map(ToOwned::to_owned),
                    });
                }
            }
            let has_sdist = pkg_tbl.get("sdist").is_some();

            packages.push(UvPackage {
                name,
                version,
                source,
                wheels,
                has_sdist,
            });
        }
    }

    Ok(UvLock { packages })
}

fn parse_source(
    tbl: &toml::map::Map<String, toml::Value>,
    pkg_name: &str,
) -> Result<UvSource, RuleError> {
    if let Some(url) = tbl.get("registry").and_then(toml::Value::as_str) {
        return Ok(UvSource::Registry(url.to_owned()));
    }
    if let Some(path) = tbl.get("editable").and_then(toml::Value::as_str) {
        return Ok(UvSource::Editable(normalize_lock_path(path, pkg_name)?));
    }
    if let Some(path) = tbl.get("virtual").and_then(toml::Value::as_str) {
        return Ok(UvSource::Virtual(normalize_lock_path(path, pkg_name)?));
    }
    if let Some(path) = tbl.get("path").and_then(toml::Value::as_str) {
        return Ok(UvSource::Path(normalize_lock_path(path, pkg_name)?));
    }
    if let Some(path) = tbl.get("directory").and_then(toml::Value::as_str) {
        return Ok(UvSource::Directory(normalize_lock_path(path, pkg_name)?));
    }
    if let Some(url) = tbl.get("url").and_then(toml::Value::as_str) {
        return Ok(UvSource::Url(url.to_owned()));
    }
    if let Some(git) = tbl.get("git").and_then(toml::Value::as_str) {
        return Ok(UvSource::Git(git.to_owned()));
    }
    let key = tbl.keys().next().cloned().unwrap_or_else(|| "empty".into());
    Ok(UvSource::Other(key))
}

fn normalize_lock_path(raw: &str, pkg_name: &str) -> Result<PathBuf, RuleError> {
    if raw == "." || raw.is_empty() {
        return Ok(PathBuf::from("."));
    }
    let mut out = PathBuf::new();
    for comp in Path::new(raw).components() {
        match comp {
            Component::Normal(seg) => out.push(seg),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(RuleError::Message(format!(
                    "python_workspace: uv.lock package `{pkg_name}` references non-package-relative path `{raw}`"
                )));
            }
        }
    }
    if out.as_os_str().is_empty() {
        Ok(PathBuf::from("."))
    } else {
        Ok(out)
    }
}

impl UvLock {
    /// Whether `uv.lock` declares any remote (registry or direct-URL) packages.
    pub(crate) fn has_remote_packages(&self) -> bool {
        self.packages.iter().any(|p| {
            matches!(
                p.source,
                UvSource::Registry(_) | UvSource::Url(_) | UvSource::Git(_)
            )
        })
    }

    /// Package-relative paths of local `source = { path = "..." }` dependencies.
    pub(crate) fn local_path_deps(&self) -> BTreeSet<PathBuf> {
        self.packages
            .iter()
            .filter_map(|p| match &p.source {
                UvSource::Path(path) if path != Path::new(".") => Some(path.clone()),
                _ => None,
            })
            .collect()
    }

    /// Package-relative `pyproject.toml` paths for non-root workspace members.
    pub(crate) fn member_manifests(&self) -> BTreeSet<PathBuf> {
        self.packages
            .iter()
            .filter_map(|p| match &p.source {
                UvSource::Editable(dir) | UvSource::Virtual(dir) if dir != Path::new(".") => {
                    Some(dir.join("pyproject.toml"))
                }
                _ => None,
            })
            .collect()
    }
}

/// Parse the JSON stdout of `uv sync --dry-run --output-format json` into the
/// exact set of `(normalized_name, version)` packages uv will install.
pub(crate) fn parse_uv_sync_plan(bytes: &[u8]) -> Result<BTreeSet<(String, String)>, RuleError> {
    #[derive(Deserialize)]
    struct SyncOutput {
        sync: SyncSection,
    }
    #[derive(Deserialize)]
    struct SyncSection {
        #[serde(default)]
        changes: Vec<SyncChange>,
    }
    #[derive(Deserialize)]
    struct SyncChange {
        name: String,
        version: String,
        action: String,
    }

    let parsed: SyncOutput = serde_json::from_slice(bytes).map_err(|e| {
        RuleError::Message(format!(
            "python_workspace: failed to parse uv sync --dry-run JSON: {e}"
        ))
    })?;

    let mut selected = BTreeSet::new();
    for change in parsed.sync.changes {
        if change.action == "installed" || change.action == "upgraded" {
            selected.insert((normalize_pkg_name(&change.name), change.version));
        }
    }
    Ok(selected)
}

/// Select the locked external wheels to fetch for `target`.
///
/// When `planned` is `Some`, only packages in `planned` (the authoritative
/// `uv sync --dry-run` selection) are required, and a missing compatible wheel
/// for any planned remote package is a hard error.
///
/// When `planned` is `None` (query-free fallback or lockfiles with unmaterialized
/// generated local wheels), every remote package with a compatible wheel for
/// `target` is selected; packages that only publish wheels for a different OS
/// (e.g. `win_amd64` only) are skipped as platform-specific marker deps.
pub(crate) fn select_registry_wheels(
    lock: &UvLock,
    target: &PythonTarget,
    planned: Option<&BTreeSet<(String, String)>>,
) -> Result<Vec<SelectedWheel>, RuleError> {
    let mut selected = Vec::new();
    let mut seen_urls = BTreeSet::new();

    for pkg in &lock.packages {
        let norm_name = normalize_pkg_name(&pkg.name);
        let version = pkg.version.clone().unwrap_or_default();
        let is_planned = planned.map(|set| set.contains(&(norm_name.clone(), version.clone())));
        if is_planned == Some(false) {
            continue;
        }

        match &pkg.source {
            UvSource::Editable(_) | UvSource::Virtual(_) | UvSource::Path(_) => continue,
            UvSource::Directory(dir) => {
                if is_planned == Some(true) {
                    return Err(RuleError::Message(format!(
                        "python_workspace: uv.lock package `{}=={}` uses local directory source `{}` which cannot be built with --no-build",
                        pkg.name,
                        version,
                        dir.display()
                    )));
                }
                continue;
            }
            UvSource::Git(url) => {
                return Err(RuleError::Message(format!(
                    "python_workspace: uv.lock package `{}` uses unsupported git source `{url}` \
                     (only workspace members, local wheels, and hash-pinned registry wheels are supported)",
                    pkg.name
                )));
            }
            UvSource::Other(kind) => {
                return Err(RuleError::Message(format!(
                    "python_workspace: uv.lock package `{}` uses unsupported source `{kind}`",
                    pkg.name
                )));
            }
            UvSource::Registry(_) | UvSource::Url(_) => {}
        }

        if let Some(best) = select_best_wheel(&pkg.wheels, target, &pkg.name)? {
            if seen_urls.insert(best.url.clone()) {
                selected.push(SelectedWheel {
                    pkg_name: pkg.name.clone(),
                    pkg_version: version,
                    url: best.url,
                    filename: best.filename,
                    sha256: best.sha256,
                });
            }
        } else if is_planned == Some(true)
            || (is_planned.is_none() && pkg.wheels.is_empty() && pkg.has_sdist)
        {
            return Err(RuleError::Message(format!(
                "python_workspace: locked package `{}=={}` has no compatible wheel for {} \
                 (source distribution builds are disabled with --no-build; lock wheels for this Python/platform or configure a matching Python toolchain)",
                pkg.name,
                version,
                target.describe()
            )));
        }
    }

    selected.sort_by(|a, b| {
        (&a.pkg_name, &a.pkg_version, &a.filename, &a.url).cmp(&(
            &b.pkg_name,
            &b.pkg_version,
            &b.filename,
            &b.url,
        ))
    });
    Ok(selected)
}

struct MatchedWheel {
    url: String,
    filename: String,
    sha256: Digest,
}

/// Priority tuple: lower is MORE preferred (matches `packaging.tags` / `uv`).
/// `(tier, py_rank, arch_rank, neg_os_major, neg_os_minor)`
type WheelRank = (u8, u16, u8, i32, i32);

fn select_best_wheel(
    wheels: &[UvWheel],
    target: &PythonTarget,
    pkg_name: &str,
) -> Result<Option<MatchedWheel>, RuleError> {
    let mut best: Option<(WheelRank, &UvWheel, String, String)> = None;

    for wheel in wheels {
        let Some(url) = wheel.url.as_deref() else {
            continue;
        };
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            return Err(RuleError::Message(format!(
                "python_workspace: uv.lock wheel URL `{url}` for `{pkg_name}` must use http:// or https://"
            )));
        }
        let filename = extract_wheel_filename(wheel.filename.as_deref(), url).ok_or_else(|| {
            RuleError::Message(format!(
                "python_workspace: cannot determine .whl filename from `{url}` for `{pkg_name}`"
            ))
        })?;
        let Some(rank) = wheel_compatibility_rank(&filename, target) else {
            continue;
        };
        match &best {
            Some((best_rank, _, _, _)) if rank >= *best_rank => {}
            _ => {
                best = Some((rank, wheel, url.to_owned(), filename));
            }
        }
    }

    let Some((_, wheel, url, filename)) = best else {
        return Ok(None);
    };
    let hash_str = wheel.hash.as_deref().ok_or_else(|| {
        RuleError::Message(format!(
            "python_workspace: uv.lock wheel `{filename}` for `{pkg_name}` is missing a sha256 hash pin"
        ))
    })?;
    let hex = hash_str.strip_prefix("sha256:").ok_or_else(|| {
        RuleError::Message(format!(
            "python_workspace: uv.lock wheel `{filename}` for `{pkg_name}` has unsupported hash `{hash_str}` (expected `sha256:<hex>`)"
        ))
    })?;
    let sha256 = Digest::from_hex(hex).map_err(|e| {
        RuleError::Message(format!(
            "python_workspace: uv.lock wheel `{filename}` for `{pkg_name}` has invalid sha256 `{hash_str}`: {e}"
        ))
    })?;

    Ok(Some(MatchedWheel {
        url,
        filename,
        sha256,
    }))
}

fn extract_wheel_filename(explicit: Option<&str>, url: &str) -> Option<String> {
    let raw = match explicit {
        Some(f) if !f.is_empty() => f,
        _ => {
            let no_query = url.split(['?', '#']).next()?;
            no_query.rsplit('/').next()?
        }
    };
    let decoded = percent_decode(raw);
    if !decoded.ends_with(".whl")
        || decoded.contains('/')
        || decoded.contains('\\')
        || decoded.contains("..")
    {
        return None;
    }
    Some(decoded)
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_owned())
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Compute the best PEP 425 compatibility rank for `filename` on `target`, or
/// `None` if no tag triple in the wheel is compatible.
pub(crate) fn wheel_compatibility_rank(filename: &str, target: &PythonTarget) -> Option<WheelRank> {
    let stem = filename.strip_suffix(".whl")?;
    let mut parts = stem.rsplitn(4, '-');
    let plat_part = parts.next()?;
    let abi_part = parts.next()?;
    let py_part = parts.next()?;
    let _dist_ver = parts.next()?;

    let mut best: Option<WheelRank> = None;
    for py in py_part.split('.') {
        for abi in abi_part.split('.') {
            for plat in plat_part.split('.') {
                if let Some(rank) = tag_triple_rank(py, abi, plat, target) {
                    if best.is_none_or(|b| rank < b) {
                        best = Some(rank);
                    }
                }
            }
        }
    }
    best
}

fn tag_triple_rank(py: &str, abi: &str, plat: &str, target: &PythonTarget) -> Option<WheelRank> {
    if plat == "any" {
        if abi != "none" {
            return None;
        }
        let py_rank = match_pure_py_tag(py, target)?;
        return Some((3, py_rank, 0, 0, 0));
    }

    let (arch_rank, neg_os_maj, neg_os_min) = match_platform_tag(plat, target)?;

    // Tier 0: exact interpreter + exact ABI (e.g. cp312-cp312, cp313-cp313t).
    if let Some(py_rank) = match_exact_abi_tag(py, abi, target) {
        return Some((0, py_rank, arch_rank, neg_os_maj, neg_os_min));
    }

    // Tier 1: stable ABI (abi3) for non-free-threaded CPython.
    if abi == "abi3" && target.impl_tag == "cp" && !target.gil_disabled {
        if let Some(py_rank) = match_abi3_py_tag(py, target) {
            return Some((1, py_rank, arch_rank, neg_os_maj, neg_os_min));
        }
    }

    // Tier 2: ABI-independent platform-specific wheel (e.g. py3-none-macosx_11_0_arm64).
    if abi == "none" {
        if let Some(py_rank) = match_pure_py_tag(py, target) {
            return Some((2, py_rank, arch_rank, neg_os_maj, neg_os_min));
        }
    }

    None
}

fn match_exact_abi_tag(py: &str, abi: &str, target: &PythonTarget) -> Option<u16> {
    let py_ver = parse_impl_version(py, &target.impl_tag)?;
    let abi_stripped = abi.strip_prefix(&target.impl_tag)?.trim_end_matches('m');
    let (abi_digits, abi_t) = match abi_stripped.strip_suffix('t') {
        Some(d) => (d, true),
        None => (abi_stripped, false),
    };
    if abi_t != target.gil_disabled {
        return None;
    }
    let abi_ver = parse_compact_version(abi_digits)?;
    if py_ver != abi_ver || py_ver.0 != target.major {
        return None;
    }
    let py_minor = py_ver.1?;
    match target.minor {
        Some(target_minor) if py_minor == target_minor => Some(0),
        Some(_) => None,
        // Query-free fallback when minor version is unknown: prefer higher cp3X.
        None => Some(100u16.saturating_sub(py_minor.min(99) as u16)),
    }
}

fn match_abi3_py_tag(py: &str, target: &PythonTarget) -> Option<u16> {
    let (maj, min_opt) = parse_impl_version(py, "cp")?;
    if maj != target.major {
        return None;
    }
    match (min_opt, target.minor) {
        (Some(m), Some(target_minor)) if m <= target_minor => {
            Some((target_minor - m).min(100) as u16)
        }
        (Some(_), Some(_)) => None,
        (None, _) => Some(200),
        (Some(m), None) => Some(100u16.saturating_sub(m.min(99) as u16)),
    }
}

fn match_pure_py_tag(py: &str, target: &PythonTarget) -> Option<u16> {
    if let Some((maj, min_opt)) = parse_impl_version(py, &target.impl_tag) {
        if maj != target.major {
            return None;
        }
        return match (min_opt, target.minor) {
            (Some(m), Some(tm)) if m == tm => Some(0),
            (Some(_), Some(_)) => None,
            (None, _) => Some(5),
            (Some(m), None) => Some(100u16.saturating_sub(m.min(99) as u16)),
        };
    }
    let (maj, min_opt) = parse_impl_version(py, "py")?;
    if maj != target.major {
        return None;
    }
    match (min_opt, target.minor) {
        (Some(m), Some(tm)) if m <= tm => Some(10 + (tm - m).min(100) as u16),
        (Some(_), Some(_)) => None,
        (None, _) => Some(200),
        (Some(m), None) => Some(110u16.saturating_sub(m.min(99) as u16)),
    }
}

fn parse_impl_version(tag: &str, prefix: &str) -> Option<(u32, Option<u32>)> {
    let rest = tag.strip_prefix(prefix)?;
    // Handle `pp310` or `cp312` or `py3` or `py312` (ignore trailing free-threaded/abi suffix if any).
    let digits = rest.split('_').next()?;
    parse_compact_version(digits)
}

fn parse_compact_version(digits: &str) -> Option<(u32, Option<u32>)> {
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let major = (digits.as_bytes()[0] - b'0') as u32;
    if digits.len() == 1 {
        Some((major, None))
    } else {
        let minor: u32 = digits[1..].parse().ok()?;
        Some((major, Some(minor)))
    }
}

/// Match a PEP 425 platform tag (other than `any`). Returns `(arch_rank, -os_major, -os_minor)`
/// so native architectures and newer compatible OS/glibc tags sort first.
fn match_platform_tag(plat: &str, target: &PythonTarget) -> Option<(u8, i32, i32)> {
    match target.os {
        TargetOs::MacOs => match_macos_platform(plat, target.arch, target.macos_version),
        TargetOs::Linux => match_linux_platform(plat, target.arch, target.linux_libc),
        TargetOs::Windows => match_windows_platform(plat, target.arch),
    }
}

fn match_macos_platform(
    plat: &str,
    arch: TargetArch,
    max_ver: Option<(u32, u32)>,
) -> Option<(u8, i32, i32)> {
    let rest = plat.strip_prefix("macosx_")?;
    let mut parts = rest.splitn(3, '_');
    let maj: u32 = parts.next()?.parse().ok()?;
    let min: u32 = parts.next()?.parse().ok()?;
    let tag_arch = parts.next()?;
    let max = max_ver.unwrap_or((15, 0));
    if (maj, min) > max {
        return None;
    }
    let arch_rank = match arch {
        TargetArch::Aarch64 => match tag_arch {
            "arm64" => 0,
            "universal2" => 1,
            _ => return None,
        },
        TargetArch::X86_64 => match tag_arch {
            "x86_64" => 0,
            "intel" => 1,
            "universal2" => 2,
            "fat64" | "fat3" | "universal" => 3,
            _ => return None,
        },
        _ => return None,
    };
    Some((arch_rank, -(maj as i32), -(min as i32)))
}

fn match_linux_platform(
    plat: &str,
    arch: TargetArch,
    libc: Option<LinuxLibc>,
) -> Option<(u8, i32, i32)> {
    let expected_arch = match arch {
        TargetArch::X86_64 => "x86_64",
        TargetArch::Aarch64 => "aarch64",
        TargetArch::X86 => "i686",
        TargetArch::Armv7l => "armv7l",
        TargetArch::Ppc64le => "ppc64le",
        TargetArch::S390x => "s390x",
        TargetArch::Riscv64 => "riscv64",
    };

    if let Some(tag_arch) = plat.strip_prefix("linux_") {
        return (tag_arch == expected_arch).then_some((2, 0, 0));
    }

    let libc = libc.unwrap_or(LinuxLibc::Glibc(2, 35));
    match libc {
        LinuxLibc::Glibc(max_maj, max_min) => {
            let (maj, min, tag_arch) = if let Some(rest) = plat.strip_prefix("manylinux_") {
                let mut parts = rest.splitn(3, '_');
                let maj: u32 = parts.next()?.parse().ok()?;
                let min: u32 = parts.next()?.parse().ok()?;
                let tag_arch = parts.next()?;
                (maj, min, tag_arch)
            } else if let Some(tag_arch) = plat.strip_prefix("manylinux2014_") {
                (2, 17, tag_arch)
            } else if let Some(tag_arch) = plat.strip_prefix("manylinux2010_") {
                (2, 12, tag_arch)
            } else if let Some(tag_arch) = plat.strip_prefix("manylinux1_") {
                (2, 5, tag_arch)
            } else {
                return None;
            };
            if tag_arch != expected_arch || (maj, min) > (max_maj, max_min) {
                return None;
            }
            Some((0, -(maj as i32), -(min as i32)))
        }
        LinuxLibc::Musl(max_maj, max_min) => {
            let rest = plat.strip_prefix("musllinux_")?;
            let mut parts = rest.splitn(3, '_');
            let maj: u32 = parts.next()?.parse().ok()?;
            let min: u32 = parts.next()?.parse().ok()?;
            let tag_arch = parts.next()?;
            if tag_arch != expected_arch || (maj, min) > (max_maj, max_min) {
                return None;
            }
            Some((0, -(maj as i32), -(min as i32)))
        }
    }
}

fn match_windows_platform(plat: &str, arch: TargetArch) -> Option<(u8, i32, i32)> {
    let expected = match arch {
        TargetArch::X86_64 => "win_amd64",
        TargetArch::X86 => "win32",
        TargetArch::Aarch64 => "win_arm64",
        _ => return None,
    };
    (plat == expected).then_some((0, 0, 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mac_arm64(minor: u32) -> PythonTarget {
        PythonTarget {
            major: 3,
            minor: Some(minor),
            impl_tag: "cp".into(),
            gil_disabled: false,
            os: TargetOs::MacOs,
            arch: TargetArch::Aarch64,
            macos_version: Some((15, 0)),
            linux_libc: None,
        }
    }

    fn linux_x86_64_glibc(minor: u32) -> PythonTarget {
        PythonTarget {
            major: 3,
            minor: Some(minor),
            impl_tag: "cp".into(),
            gil_disabled: false,
            os: TargetOs::Linux,
            arch: TargetArch::X86_64,
            macos_version: None,
            linux_libc: Some(LinuxLibc::Glibc(2, 35)),
        }
    }

    #[test]
    fn prefers_native_arm64_over_universal2_over_pure_python_and_rejects_pypy() {
        let target = mac_arm64(12);
        let native = wheel_compatibility_rank(
            "charset_normalizer-3.3.2-cp312-cp312-macosx_11_0_arm64.whl",
            &target,
        )
        .unwrap();
        let univ = wheel_compatibility_rank(
            "charset_normalizer-3.3.2-cp312-cp312-macosx_10_9_universal2.whl",
            &target,
        )
        .unwrap();
        let pure =
            wheel_compatibility_rank("charset_normalizer-3.3.2-py3-none-any.whl", &target).unwrap();
        assert!(native < univ);
        assert!(univ < pure);

        // Wrong arch, wrong Python minor, or PyPy must not match.
        assert!(wheel_compatibility_rank(
            "charset_normalizer-3.3.2-cp312-cp312-macosx_10_9_x86_64.whl",
            &target
        )
        .is_none());
        assert!(wheel_compatibility_rank(
            "charset_normalizer-3.3.2-cp313-cp313-macosx_11_0_arm64.whl",
            &target
        )
        .is_none());
        assert!(
            wheel_compatibility_rank("coverage-7.6.1-pp38.pp39.pp310-none-any.whl", &target)
                .is_none()
        );
    }

    #[test]
    fn handles_abi3_free_threaded_and_linux_manylinux_musllinux() {
        let mac = mac_arm64(13);
        assert!(wheel_compatibility_rank(
            "bcrypt-4.0.1-cp36-abi3-macosx_10_10_universal2.whl",
            &mac
        )
        .is_some());

        let mut free_threaded = mac.clone();
        free_threaded.gil_disabled = true;
        assert!(wheel_compatibility_rank(
            "bcrypt-4.0.1-cp36-abi3-macosx_10_10_universal2.whl",
            &free_threaded
        )
        .is_none());
        assert!(wheel_compatibility_rank(
            "pkg-1.0.0-cp313-cp313t-macosx_11_0_arm64.whl",
            &free_threaded
        )
        .is_some());

        let linux = linux_x86_64_glibc(12);
        let ml228 =
            wheel_compatibility_rank("bcrypt-4.0.1-cp36-abi3-manylinux_2_28_x86_64.whl", &linux)
                .unwrap();
        let ml217 = wheel_compatibility_rank(
            "bcrypt-4.0.1-cp36-abi3-manylinux_2_17_x86_64.manylinux2014_x86_64.whl",
            &linux,
        )
        .unwrap();
        assert!(ml228 < ml217);
        assert!(wheel_compatibility_rank(
            "bcrypt-4.0.1-cp36-abi3-musllinux_1_1_x86_64.whl",
            &linux
        )
        .is_none());
        assert!(wheel_compatibility_rank(
            "bcrypt-4.0.1-cp36-abi3-manylinux_2_38_x86_64.whl",
            &linux
        )
        .is_none());
    }

    #[test]
    fn parses_lockfile_selects_planned_wheels_and_rejects_bad_pins_or_sources() {
        let sha_a = "a".repeat(64);
        let sha_b = "b".repeat(64);
        let lock_text = format!(
            r#"
version = 1
requires-python = ">=3.10"

[[package]]
name = "app"
version = "0.1.0"
source = {{ editable = "." }}

[[package]]
name = "bcrypt"
version = "4.0.1"
source = {{ registry = "https://pypi.org/simple" }}
wheels = [
    {{ url = "https://files.pythonhosted.org/packages/aa/bcrypt-4.0.1-cp36-abi3-win_amd64.whl", hash = "sha256:{sha_a}" }},
    {{ url = "https://files.pythonhosted.org/packages/bb/bcrypt-4.0.1-cp36-abi3-macosx_10_10_universal2.whl", hash = "sha256:{sha_b}" }},
]

[[package]]
name = "colorama"
version = "0.4.6"
source = {{ registry = "https://pypi.org/simple" }}
wheels = [
    {{ url = "https://files.pythonhosted.org/packages/cc/colorama-0.4.6-py2.py3-none-any.whl", hash = "sha256:{sha_a}" }},
]
"#
        );
        let lock = parse_uv_lock(&lock_text).unwrap();
        assert!(lock.has_remote_packages());
        let planned = BTreeSet::from([("bcrypt".to_owned(), "4.0.1".to_owned())]);
        let selected = select_registry_wheels(&lock, &mac_arm64(12), Some(&planned)).unwrap();
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].pkg_name, "bcrypt");
        assert_eq!(
            selected[0].filename,
            "bcrypt-4.0.1-cp36-abi3-macosx_10_10_universal2.whl"
        );
        assert_eq!(selected[0].sha256.to_hex(), sha_b);

        // Missing compatible wheel for a planned package must fail clearly.
        let win_only = format!(
            r#"
version = 1
[[package]]
name = "winonly"
version = "1.0.0"
source = {{ registry = "https://pypi.org/simple" }}
sdist = {{ url = "https://example.invalid/winonly-1.0.0.tar.gz", hash = "sha256:{sha_a}" }}
wheels = [
    {{ url = "https://example.invalid/winonly-1.0.0-cp312-cp312-win_amd64.whl", hash = "sha256:{sha_a}" }},
]
"#
        );
        let win_lock = parse_uv_lock(&win_only).unwrap();
        let win_plan = BTreeSet::from([("winonly".to_owned(), "1.0.0".to_owned())]);
        let err = select_registry_wheels(&win_lock, &mac_arm64(12), Some(&win_plan))
            .unwrap_err()
            .to_string();
        assert!(err.contains("no compatible wheel"), "{err}");

        // Git sources are rejected cleanly.
        let git_lock = parse_uv_lock(
            r#"
version = 1
[[package]]
name = "dep"
version = "0.1.0"
source = { git = "https://github.com/example/dep.git?rev=abc" }
"#,
        )
        .unwrap();
        let err = select_registry_wheels(&git_lock, &mac_arm64(12), None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("unsupported git source"), "{err}");
    }
}
