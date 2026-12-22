//! Tier 3: Explicit opt-in host toolchain discovery (`--host-toolchains`,
//! `ANNEAL_HOST_TOOLCHAINS=1`, or `provider = "host"` in `anneal.toml`).
//!
//! Host-probed toolchains always carry a `host:` identity prefix so
//! `anneal-exec` structurally caps affected actions at `CacheTier::Local` and
//! refuses them under `--require-enforced`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anneal_action::Toolchain;

use crate::rule::RuleError;

use super::{push_unique, ResolvedToolchain};

pub(crate) const HOST_TOOLCHAINS_ENV: &str = "ANNEAL_HOST_TOOLCHAINS";

pub(crate) fn env_host_toolchains_enabled() -> bool {
    std::env::var(HOST_TOOLCHAINS_ENV)
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

pub(super) fn probe_host_toolchain(
    name: &str,
    tools: &[&str],
) -> Result<ResolvedToolchain, RuleError> {
    let mut executables = BTreeMap::new();
    let mut bin_dirs: Vec<PathBuf> = Vec::new();
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut identity_parts: Vec<String> = Vec::new();

    for tool in tools {
        let found = find_on_host_path(tool, name == "posix-runtime").ok_or_else(|| {
            RuleError::Message(format!(
                "host toolchain `{name}` could not find `{tool}` on PATH"
            ))
        })?;
        let bin_dir = found
            .parent()
            .ok_or_else(|| {
                RuleError::Message(format!(
                    "host tool `{tool}` at `{}` has no parent dir",
                    found.display()
                ))
            })?
            .to_path_buf();
        push_unique(&mut bin_dirs, bin_dir.clone());
        push_unique(&mut roots, bin_dir);

        executables.insert((*tool).to_owned(), found.clone());
        if let Ok(canon) = fs::canonicalize(&found) {
            if let Some(canon_parent) = canon.parent() {
                let mount_root = canon_parent
                    .parent()
                    .filter(|p| *p != Path::new("/"))
                    .unwrap_or(canon_parent)
                    .to_path_buf();
                push_unique(&mut roots, mount_root);
            }
            let fp = tool_fingerprint(tool, &canon);
            identity_parts.push(format!("{tool}={}({fp})", canon.display()));
        } else {
            identity_parts.push(format!("{tool}={}", found.display()));
        }
    }

    // For rustup-managed host `rust`, mount RUSTUP_HOME and macOS SDK so Seatbelt/bwrap allow execution.
    if name == "rust" {
        if let Some(rustup) = host_rustup_home() {
            push_unique(&mut roots, rustup);
        }
        let dev_dir = host_developer_dir();
        // `cc` links with the host SDK and linker; record their builds.
        identity_parts.extend(super::fingerprint::rust_linker(dev_dir.as_deref(), None));
        if let Some(dev_dir) = dev_dir {
            push_unique(&mut roots, dev_dir);
        }
    }

    #[cfg(target_os = "linux")]
    for p in linux_system_lib_roots() {
        push_unique(&mut roots, p);
    }

    roots.sort();
    // Prefix with `host:` so `Toolchain::is_host_probed()` structurally caps at `CacheTier::Local`.
    let identity = format!("host:{}", identity_parts.join(";"));
    let tc = Toolchain::new(name, identity, bin_dirs, roots)
        .map_err(|e| RuleError::Message(format!("invalid host toolchain `{name}`: {e}")))?;
    Ok(ResolvedToolchain {
        toolchain: tc,
        executables,
        env: host_toolchain_env(name),
    })
}

/// Resolve standard OS POSIX base utilities (`/bin`, `/usr/bin`) for Tier 2
/// (`anneal.toml`) pinned workspaces where the user pinned language compilers
/// without Nix. Strictly restricted to standard system paths (`/bin`, `/usr/bin`)
/// — never searches arbitrary user `PATH` directories.
pub(super) fn system_posix_runtime(tools: &[&str]) -> Result<ResolvedToolchain, RuleError> {
    let std_bins = [Path::new("/bin"), Path::new("/usr/bin")];
    let mut executables = BTreeMap::new();
    let mut bin_dirs: Vec<PathBuf> = Vec::new();
    let mut roots: Vec<PathBuf> = Vec::new();

    for tool in tools {
        let found = std_bins
            .iter()
            .map(|d| d.join(tool))
            .find(|p| p.is_file())
            .ok_or_else(|| {
                RuleError::Message(format!(
                    "system posix-runtime could not find `{tool}` in /bin or /usr/bin; \
                     declare `[toolchains.posix-runtime]` in `anneal.toml` or pass `--host-toolchains`"
                ))
            })?;
        if let Some(parent) = found.parent() {
            push_unique(&mut bin_dirs, parent.to_path_buf());
            push_unique(&mut roots, parent.to_path_buf());
        }
        executables.insert((*tool).to_owned(), found.clone());
        if let Ok(canon) = fs::canonicalize(&found) {
            if let Some(canon_parent) = canon.parent() {
                let mount_root = canon_parent
                    .parent()
                    .filter(|p| *p != Path::new("/"))
                    .unwrap_or(canon_parent)
                    .to_path_buf();
                push_unique(&mut roots, mount_root);
            }
        }
    }

    #[cfg(target_os = "linux")]
    for p in linux_system_lib_roots() {
        push_unique(&mut roots, p);
    }

    roots.sort();
    let mut sorted_tools: Vec<&str> = tools.to_vec();
    sorted_tools.sort_unstable();
    sorted_tools.dedup();
    let identity = format!(
        "sys-posix:{}-{};tools={}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        sorted_tools.join(",")
    );
    let toolchain = Toolchain::new("posix-runtime", identity, bin_dirs, roots)
        .map_err(|e| RuleError::Message(format!("invalid system posix-runtime: {e}")))?;
    Ok(ResolvedToolchain {
        toolchain,
        executables,
        env: BTreeMap::new(),
    })
}

/// Standard Linux read-only system roots required for dynamically linked binaries
/// (including official upstream tarballs of Rust, Node, Go, uv) inside `bubblewrap`.
#[cfg(target_os = "linux")]
pub(crate) fn linux_system_lib_roots() -> Vec<PathBuf> {
    [
        "/bin",
        "/usr/bin",
        "/lib",
        "/lib64",
        "/usr/lib",
        "/usr/lib64",
        "/usr/libexec",
        "/etc/alternatives",
        "/etc/ld.so.cache",
    ]
    .into_iter()
    .map(PathBuf::from)
    .filter(|p| p.exists())
    .collect()
}

#[cfg(not(target_os = "linux"))]
#[allow(dead_code)]
pub(crate) fn linux_system_lib_roots() -> Vec<PathBuf> {
    Vec::new()
}

pub(crate) fn host_toolchain_env(name: &str) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    if name == "rust" {
        if let Some(rustup) = host_rustup_home() {
            env.insert(
                "RUSTUP_HOME".to_owned(),
                rustup.to_string_lossy().into_owned(),
            );
        }
        if let Ok(tc) = std::env::var("RUSTUP_TOOLCHAIN") {
            if !tc.is_empty() {
                env.insert("RUSTUP_TOOLCHAIN".to_owned(), tc);
            }
        }
        if let Some(dev_dir) = host_developer_dir() {
            env.insert(
                "DEVELOPER_DIR".to_owned(),
                dev_dir.to_string_lossy().into_owned(),
            );
        }
    }
    env
}

fn host_rustup_home() -> Option<PathBuf> {
    let candidate = std::env::var_os("RUSTUP_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".rustup")))?;
    candidate.is_dir().then_some(candidate)
}

fn find_on_host_path(tool: &str, include_std_bins: bool) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    if include_std_bins {
        for std_dir in ["/bin", "/usr/bin"] {
            let p = PathBuf::from(std_dir);
            if !dirs.contains(&p) {
                dirs.push(p);
            }
        }
    }
    for dir in dirs {
        let candidate = dir.join(tool);
        if candidate.is_file() {
            // Host POSIX discovery only exposes system libraries. A Nix
            // shell (even via a profile symlink) can need an undeclared
            // interpreter on Linux or shared libraries on macOS.
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            if include_std_bins
                && fs::canonicalize(&candidate).is_ok_and(|p| p.starts_with("/nix/store"))
            {
                continue;
            }
            return Some(candidate);
        }
    }
    None
}

fn tool_fingerprint(tool: &str, path: &Path) -> String {
    if matches!(
        tool,
        "rustc" | "cargo" | "node" | "npm" | "pnpm" | "nickel" | "go" | "python3" | "uv"
    ) {
        if let Ok(out) = Command::new(path).arg("--version").output() {
            if out.status.success() {
                let first = String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_owned();
                if !first.is_empty() {
                    return first;
                }
            }
        }
    }
    match fs::metadata(path) {
        Ok(m) => format!("sz={}", m.len()),
        Err(_) => "unknown".to_owned(),
    }
}

pub(crate) fn host_developer_dir() -> Option<PathBuf> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    if let Some(val) = std::env::var_os("DEVELOPER_DIR").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(val);
        if p.is_dir() {
            return Some(p);
        }
    }
    let out = Command::new("/usr/bin/xcode-select")
        .arg("-p")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let p = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    p.is_dir().then_some(p)
}
