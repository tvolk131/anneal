//! Tier 2: Workspace `anneal.toml` toolchain registry — supports SHA-256
//! hash-pinned archive/binary downloads (unpacked atomically into
//! `.anneal/local/toolchains/<sha256>/`) and static local tool roots.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use anneal_action::Toolchain;
use anneal_core::{Digest, DigestHasher};
use serde::Deserialize;

use crate::rule::RuleError;

use super::fingerprint;
use super::host::{host_developer_dir, linux_system_lib_roots};
use super::{push_unique, ResolvedToolchain};

/// Serialize archive provisioning within a process.
static PROVISION_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static TMP_NONCE: AtomicU64 = AtomicU64::new(0);

/// Cache parsed `anneal.toml` files by `(path, mtime, size)` so repeated
/// toolchain lookups during one analysis avoid re-reading and re-parsing TOML.
type ConfigCacheKey = (PathBuf, Option<SystemTime>, u64);
static CONFIG_CACHE: OnceLock<Mutex<HashMap<ConfigCacheKey, Arc<AnnealConfig>>>> = OnceLock::new();

fn shared_http_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(300)))
            .build()
            .into()
    })
}

/// Workspace-root `anneal.toml` configuration.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct AnnealConfig {
    #[serde(default)]
    pub(crate) toolchains: ToolchainsSection,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ToolchainsSection {
    /// `"pinned"` (default) or `"host"` (explicit opt-in host fallback).
    #[serde(default)]
    pub(crate) provider: Option<String>,
    /// Named toolchain declarations: `[toolchains.<name>]`.
    #[serde(flatten)]
    pub(crate) entries: BTreeMap<String, toml::Value>,
}

/// One component archive merged into a multi-component toolchain sysroot
/// (e.g. official Rust `rustc` + `cargo` + `rust-std` dist tarballs).
#[derive(Debug, Default, Clone, Deserialize)]
pub(crate) struct TomlToolchainComponent {
    pub(crate) url: String,
    pub(crate) sha256: String,
    /// Optional subdirectory inside the tarball's single top-level directory
    /// (e.g. `rustc`, `cargo`, `rust-std-aarch64-apple-darwin`) whose contents
    /// are merged into the toolchain sysroot.
    #[serde(default)]
    pub(crate) subdir: Option<String>,
    /// Optional explicit directory prefix to strip from the tarball before merging.
    #[serde(default)]
    pub(crate) strip_prefix: Option<String>,
}

/// One `[toolchains.<name>]` entry in `anneal.toml`.
#[derive(Debug, Default, Clone, Deserialize)]
pub(crate) struct TomlToolchainEntry {
    /// Archive download URL (requires `sha256`).
    #[serde(default)]
    pub(crate) url: Option<String>,
    /// Expected SHA-256 hex digest of the downloaded archive/binary.
    #[serde(default)]
    pub(crate) sha256: Option<String>,
    /// Optional top-level directory to strip when unpacking an archive.
    #[serde(default)]
    pub(crate) strip_prefix: Option<String>,
    /// Archive format: `"tar"` (default) or `"binary"` (single executable).
    #[serde(default)]
    pub(crate) format: Option<String>,
    /// Multi-component archives merged into one sysroot (alternative to `url` + `sha256`).
    #[serde(default)]
    pub(crate) components: Vec<TomlToolchainComponent>,
    /// Optional system ABI integration (`"rust-linker"` or `"none"`). Defaults to
    /// `"rust-linker"` for pinned `[toolchains.rust]` so `rustc` can invoke the
    /// platform C linker and OS SDK inside the sandbox.
    #[serde(default)]
    pub(crate) host_abi: Option<String>,
    /// Static local root directory (alternative to `url` + `sha256`).
    #[serde(default)]
    pub(crate) root: Option<PathBuf>,
    /// Logical tool name → path (relative to archive/local root, or absolute).
    #[serde(default)]
    pub(crate) tools: BTreeMap<String, PathBuf>,
    /// Additional host paths to mount read-only (e.g. system runtime libs).
    #[serde(default)]
    pub(crate) read_only_roots: Vec<PathBuf>,
    /// Environment variables contributed by this toolchain.
    #[serde(default)]
    pub(crate) env: BTreeMap<String, String>,
    /// Per-platform overrides keyed by `<os>-<arch>` (e.g. `macos-aarch64`, `linux-x86_64`).
    #[serde(default)]
    pub(crate) platforms: BTreeMap<String, TomlToolchainOverride>,
}

#[derive(Debug, Default, Clone, Deserialize)]
pub(crate) struct TomlToolchainOverride {
    #[serde(default)]
    pub(crate) url: Option<String>,
    #[serde(default)]
    pub(crate) sha256: Option<String>,
    #[serde(default)]
    pub(crate) strip_prefix: Option<String>,
    #[serde(default)]
    pub(crate) format: Option<String>,
    #[serde(default)]
    pub(crate) components: Option<Vec<TomlToolchainComponent>>,
    #[serde(default)]
    pub(crate) host_abi: Option<String>,
    #[serde(default)]
    pub(crate) root: Option<PathBuf>,
    #[serde(default)]
    pub(crate) tools: Option<BTreeMap<String, PathBuf>>,
    #[serde(default)]
    pub(crate) read_only_roots: Option<Vec<PathBuf>>,
    #[serde(default)]
    pub(crate) env: Option<BTreeMap<String, String>>,
}

fn host_platform_key() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

pub(crate) fn load_anneal_config(path: &Path) -> Result<Arc<AnnealConfig>, RuleError> {
    let meta = fs::metadata(path)
        .map_err(|e| RuleError::Message(format!("reading `{}`: {e}", path.display())))?;
    let key = (path.to_path_buf(), meta.modified().ok(), meta.len());
    let cache = CONFIG_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(cached) = cache.lock().unwrap().get(&key).cloned() {
        return Ok(cached);
    }

    let text = fs::read_to_string(path)
        .map_err(|e| RuleError::Message(format!("reading `{}`: {e}", path.display())))?;
    let parsed: AnnealConfig = toml::from_str(&text)
        .map_err(|e| RuleError::Message(format!("parsing `{}`: {e}", path.display())))?;
    let arc = Arc::new(parsed);
    cache.lock().unwrap().insert(key, Arc::clone(&arc));
    Ok(arc)
}

pub(crate) fn parse_toml_toolchain_entry(
    cfg: &AnnealConfig,
    name: &str,
) -> Result<Option<TomlToolchainEntry>, RuleError> {
    let Some(val) = cfg.toolchains.entries.get(name) else {
        return Ok(None);
    };
    let entry: TomlToolchainEntry = val.clone().try_into().map_err(|e| {
        RuleError::Message(format!("invalid `[toolchains.{name}]` in anneal.toml: {e}"))
    })?;
    Ok(Some(entry))
}

pub(crate) fn apply_platform_override(entry: &TomlToolchainEntry) -> TomlToolchainEntry {
    let mut resolved = entry.clone();
    if let Some(ov) = entry.platforms.get(&host_platform_key()) {
        if ov.url.is_some() {
            resolved.url = ov.url.clone();
        }
        if ov.sha256.is_some() {
            resolved.sha256 = ov.sha256.clone();
        }
        if ov.strip_prefix.is_some() {
            resolved.strip_prefix = ov.strip_prefix.clone();
        }
        if ov.format.is_some() {
            resolved.format = ov.format.clone();
        }
        if let Some(components) = &ov.components {
            resolved.components = components.clone();
        }
        if ov.host_abi.is_some() {
            resolved.host_abi = ov.host_abi.clone();
        }
        if ov.root.is_some() {
            resolved.root = ov.root.clone();
        }
        if let Some(tools) = &ov.tools {
            resolved.tools = tools.clone();
        }
        if let Some(roots) = &ov.read_only_roots {
            resolved.read_only_roots = roots.clone();
        }
        if let Some(env) = &ov.env {
            resolved.env = env.clone();
        }
    }
    resolved
}

fn effective_host_abi<'a>(
    name: &str,
    entry: &'a TomlToolchainEntry,
    is_pinned_archive: bool,
) -> Option<&'a str> {
    match entry.host_abi.as_deref() {
        Some("none") | Some("") => None,
        Some(other) => Some(other),
        None if is_pinned_archive && name == "rust" => Some("rust-linker"),
        None => None,
    }
}

/// Resolve environment variables for a Tier 2 `anneal.toml` toolchain entry,
/// including platform-specific `host_abi` variables (e.g. `DEVELOPER_DIR` for
/// macOS Rust linking).
pub(crate) fn resolved_toolchain_env(
    name: &str,
    raw: &TomlToolchainEntry,
) -> BTreeMap<String, String> {
    let entry = apply_platform_override(raw);
    let is_pinned = entry.url.is_some() || !entry.components.is_empty();
    let mut env = entry.env.clone();
    if effective_host_abi(name, &entry, is_pinned) == Some("rust-linker")
        && !env.contains_key("DEVELOPER_DIR")
    {
        if let Some(dev_dir) = host_developer_dir() {
            env.insert(
                "DEVELOPER_DIR".to_owned(),
                dev_dir.to_string_lossy().into_owned(),
            );
        }
    }
    env
}

pub(super) fn materialize_toml_toolchain(
    ws_root: &Path,
    name: &str,
    raw: &TomlToolchainEntry,
    required_tools: Option<&[&str]>,
) -> Result<ResolvedToolchain, RuleError> {
    let entry = apply_platform_override(raw);
    let is_pinned_archive = entry.url.is_some() || !entry.components.is_empty();

    let (base_root, identity_prefix) = if !entry.components.is_empty() {
        let (unpacked, composite_hex) = provision_components(ws_root, name, &entry.components)?;
        (Some(unpacked), format!("archive:{composite_hex}"))
    } else {
        match (&entry.url, &entry.sha256) {
            (Some(url), Some(sha256_hex)) => {
                let expected = Digest::from_hex(sha256_hex).map_err(|_| {
                    RuleError::Message(format!(
                        "`[toolchains.{name}]` invalid sha256 {sha256_hex:?} in anneal.toml"
                    ))
                })?;
                let unpacked = provision_archive(ws_root, name, url, expected, &entry)?;
                (Some(unpacked), format!("archive:{sha256_hex}"))
            }
            (Some(_), None) => {
                return Err(RuleError::Message(format!(
                    "`[toolchains.{name}]` specifies `url` without `sha256` — remote toolchains must be hash-pinned"
                )));
            }
            (None, _) => (entry.root.clone(), format!("local:{name}")),
        }
    };

    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(root) = &base_root {
        let abs_root = if root.is_absolute() {
            root.clone()
        } else {
            ws_root.join(root)
        };
        let canon = fs::canonicalize(&abs_root).map_err(|e| {
            RuleError::Message(format!(
                "`[toolchains.{name}]` root `{}` cannot be resolved: {e}",
                abs_root.display()
            ))
        })?;
        push_unique(&mut roots, canon);
    }
    for extra in &entry.read_only_roots {
        let canon = fs::canonicalize(extra).unwrap_or_else(|_| extra.clone());
        push_unique(&mut roots, canon);
    }

    let tool_names: Vec<String> = match required_tools {
        Some(req) => req.iter().map(|s| (*s).to_owned()).collect(),
        None => entry.tools.keys().cloned().collect(),
    };

    let host_abi = effective_host_abi(name, &entry, is_pinned_archive);
    let mut executables = BTreeMap::new();
    let mut bin_dirs: Vec<PathBuf> = Vec::new();
    let mut identity_parts: Vec<String> = vec![identity_prefix];
    if is_pinned_archive {
        identity_parts.push(format!("platform={}", host_platform_key()));
    }

    // Local prefixes whose library directories enter the identity. The root,
    // when configured, was resolved first.
    let mut local_prefixes: Vec<PathBuf> = Vec::new();
    if base_root.is_some() {
        local_prefixes.extend(roots.first().cloned());
    }
    for tool in &tool_names {
        let declared_storage: PathBuf;
        let mut from_abi = false;
        let declared = match entry.tools.get(tool) {
            Some(p) => p,
            None if host_abi == Some("rust-linker")
                && (tool == "cc" || (cfg!(target_os = "macos") && tool == "xcrun")) =>
            {
                // A portable Rust preset supplies the platform linker and SDK
                // locator through its ABI, including for older generated presets.
                declared_storage = Path::new("/usr/bin").join(tool);
                from_abi = true;
                &declared_storage
            }
            None => {
                return Err(RuleError::Message(format!(
                    "`[toolchains.{name}]` in anneal.toml does not declare required tool `{tool}`"
                )));
            }
        };
        let full = if declared.is_absolute() {
            declared.clone()
        } else if let Some(root) = &base_root {
            let abs_root = if root.is_absolute() {
                root.clone()
            } else {
                ws_root.join(root)
            };
            abs_root.join(declared)
        } else {
            return Err(RuleError::Message(format!(
                "`[toolchains.{name}]` tool `{tool}` is relative (`{}`), but no `url`, `components`, or `root` is configured",
                declared.display()
            )));
        };
        if !full.is_file() {
            return Err(RuleError::Message(format!(
                "`[toolchains.{name}]` tool `{tool}` not found at `{}`",
                full.display()
            )));
        }
        let (bin_dir, filename) = full.parent().zip(full.file_name()).ok_or_else(|| {
            RuleError::Message(format!(
                "`[toolchains.{name}]` invalid tool `{tool}` path `{}`",
                full.display()
            ))
        })?;
        let canon_bin = fs::canonicalize(bin_dir).unwrap_or_else(|_| bin_dir.to_path_buf());
        // Preserve symlink names used by launchers while resolving a relative root.
        executables.insert(tool.clone(), canon_bin.join(filename));
        let canon_tool = fs::canonicalize(&full).unwrap_or(full);
        push_unique(&mut bin_dirs, canon_bin.clone());
        if !roots.iter().any(|r| canon_bin.starts_with(r)) {
            push_unique(&mut roots, canon_bin);
        }
        if is_pinned_archive {
            // Portable identity: hash the relative tool layout inside the archive,
            // never the machine-local unpack directory path, so remote cache keys
            // match across developer machines and CI runners.
            let rel_display = declared.to_string_lossy().replace('\\', "/");
            identity_parts.push(format!("{tool}={rel_display}"));
        } else {
            // A tool outside `root` (an absolute declaration) still loads its
            // libraries from its own prefix, e.g. `<prefix>/bin/rustc`.
            if let Some(prefix) = canon_tool
                .parent()
                .filter(|bin| !from_abi && bin.file_name().is_some_and(|n| n == "bin"))
                .and_then(Path::parent)
                .filter(|prefix| !matches!(prefix.to_str(), Some("/" | "/usr")))
            {
                push_unique(&mut local_prefixes, prefix.to_owned());
            }
            identity_parts.push(format!("{tool}={}", canon_tool.display()));
            // Local roots are required to be immutable. Detect common in-place
            // upgrades without running workspace-supplied programs at analysis
            // time or scanning a multi-gigabyte sysroot on every resolution.
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let meta = fs::metadata(&canon_tool).map_err(|e| {
                    RuleError::Message(format!(
                        "cannot stat tool `{tool}` at {}: {e}",
                        canon_tool.display()
                    ))
                })?;
                identity_parts.push(format!(
                    "stat={}:{}:{}:{}:{}",
                    meta.dev(),
                    meta.ino(),
                    meta.len(),
                    meta.ctime(),
                    meta.ctime_nsec()
                ));
            }
        }
    }

    // Wire optional system ABI integration (e.g. macOS CLT / Linux system linker
    // for pinned Rust toolchains) and Linux dynamic-loader roots for pinned archives.
    let mut env = entry.env.clone();
    if let Some(abi) = host_abi {
        identity_parts.push(format!("host_abi={abi}"));
        match abi {
            "rust-linker" => {
                if let Some(dev_dir) = host_developer_dir() {
                    push_unique(&mut roots, dev_dir.clone());
                    env.entry("DEVELOPER_DIR".to_owned())
                        .or_insert_with(|| dev_dir.to_string_lossy().into_owned());
                }
                // The linker and SDK come from the host, not the archive. An
                // Xcode or Command Line Tools update must not reuse outputs
                // linked against the previous SDK.
                identity_parts.extend(fingerprint::rust_linker(
                    env.get("DEVELOPER_DIR").map(Path::new),
                    env.get("SDKROOT").map(Path::new),
                ));
                // Ensure `cc` / `ld` are discoverable after the pinned Rust `bin/` dir.
                let usr_bin = PathBuf::from("/usr/bin");
                if usr_bin.is_dir() {
                    push_unique(&mut bin_dirs, usr_bin.clone());
                    push_unique(&mut roots, usr_bin);
                }
                for p in linux_system_lib_roots() {
                    push_unique(&mut roots, p);
                }
            }
            other => {
                return Err(RuleError::Message(format!(
                    "`[toolchains.{name}]` unsupported host_abi {other:?} (expected `rust-linker` or `none`)"
                )));
            }
        }
    } else if is_pinned_archive {
        // Official Linux upstream archives (Node, Rust, Go, uv) dynamically link
        // against system glibc / ld-linux. Mount standard read-only loader/lib
        // roots on Linux so `bubblewrap` can execute them.
        for p in linux_system_lib_roots() {
            push_unique(&mut roots, p);
        }
    }

    if !is_pinned_archive {
        // Local roots are mutable: a library-only replacement keeps every
        // tool's metadata but changes what the compiler loads.
        identity_parts.push(fingerprint::local_tree(&local_prefixes));
    }

    roots.sort();
    if is_pinned_archive {
        // Explicit user-declared `read_only_roots` still enter identity.
        for extra in &entry.read_only_roots {
            identity_parts.push(format!("extra_root={}", extra.display()));
        }
    } else {
        for r in &roots {
            identity_parts.push(format!("root={}", r.display()));
        }
    }

    let tc = Toolchain::new(name, identity_parts.join(";"), bin_dirs, roots)
        .map_err(|e| RuleError::Message(format!("invalid `[toolchains.{name}]`: {e}")))?;
    Ok(ResolvedToolchain {
        toolchain: tc,
        executables,
        env,
    })
}

/// Resolve the content-addressed unpacked toolchain cache directory.
///
/// Order: `ANNEAL_TOOLCHAIN_CACHE` → `$XDG_CACHE_HOME/anneal/toolchains` →
/// `$HOME/.cache/anneal/toolchains` → fallback `<ws_root>/.anneal/local/toolchains`.
/// Falls back cleanly to `<ws_root>/.anneal/local/toolchains` if the user cache
/// directory is not writable (e.g. inside a read-only sandbox).
pub(crate) fn toolchain_cache_root(ws_root: &Path) -> PathBuf {
    if let Ok(explicit) = std::env::var("ANNEAL_TOOLCHAIN_CACHE") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    let user_candidate = std::env::var_os("XDG_CACHE_HOME")
        .filter(|v| !v.is_empty())
        .map(|v| PathBuf::from(v).join("anneal/toolchains"))
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".cache/anneal/toolchains"))
        });
    if let Some(dir) = user_candidate {
        if fs::create_dir_all(&dir).is_ok() {
            return dir;
        }
    }
    ws_root.join(".anneal/local/toolchains")
}

fn download_and_verify(name: &str, url: &str, expected: Digest) -> Result<Vec<u8>, RuleError> {
    let mut resp = shared_http_agent().get(url).call().map_err(|e| {
        RuleError::Message(format!("downloading toolchain `{name}` from `{url}`: {e}"))
    })?;
    let bytes = resp
        .body_mut()
        .with_config()
        .limit(2 * 1024 * 1024 * 1024)
        .read_to_vec()
        .map_err(|e| {
            RuleError::Message(format!(
                "reading toolchain `{name}` archive from `{url}`: {e}"
            ))
        })?;
    let actual = Digest::of(&bytes);
    if actual != expected {
        return Err(RuleError::Message(format!(
            "toolchain `{name}` SHA-256 mismatch for `{url}`: expected {expected}, got {actual}"
        )));
    }
    Ok(bytes)
}

fn unpack_tar_bytes(
    tc_base: &Path,
    name: &str,
    hex: &str,
    nonce: u64,
    bytes: &[u8],
    dest: &Path,
) -> Result<(), RuleError> {
    let archive_tmp = tc_base.join(format!(".archive.{hex}.{}.{nonce}", std::process::id()));
    fs::write(&archive_tmp, bytes).map_err(|e| RuleError::Message(e.to_string()))?;
    fs::create_dir_all(dest).map_err(|e| RuleError::Message(e.to_string()))?;
    let out = Command::new("tar")
        .args(["-xf"])
        .arg(&archive_tmp)
        .args(["-C"])
        .arg(dest)
        .output()
        .map_err(|e| RuleError::Message(format!("running `tar` for toolchain `{name}`: {e}")));
    let _ = fs::remove_file(&archive_tmp);
    let out = out?;
    if !out.status.success() {
        return Err(RuleError::Message(format!(
            "unpacking toolchain `{name}` archive failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(())
}

/// Recursively merge `src` directory contents into `dst`, preserving symlinks and
/// executable bits. Used to combine multi-component sysroots (`rustc` + `cargo` +
/// `rust-std`) without running `install.sh`.
fn merge_dir_into(src: &Path, dst: &Path) -> Result<(), RuleError> {
    fs::create_dir_all(dst)
        .map_err(|e| RuleError::Message(format!("mkdir `{}`: {e}", dst.display())))?;
    for entry in fs::read_dir(src)
        .map_err(|e| RuleError::Message(format!("reading `{}`: {e}", src.display())))?
    {
        let entry = entry.map_err(|e| RuleError::Message(e.to_string()))?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&from).map_err(|e| RuleError::Message(e.to_string()))?;
        if meta.file_type().is_dir() {
            merge_dir_into(&from, &to)?;
        } else if to.exists() || fs::symlink_metadata(&to).is_ok() {
            // Skip duplicate metadata files (e.g. `manifest.in` across components)
            // when a component already installed the same path.
            continue;
        } else {
            fs::rename(&from, &to).map_err(|e| {
                RuleError::Message(format!(
                    "moving `{}` to `{}`: {e}",
                    from.display(),
                    to.display()
                ))
            })?;
        }
    }
    Ok(())
}

/// Download and merge multi-component SHA-256 pinned archives into one
/// content-addressed sysroot directory.
fn provision_components(
    ws_root: &Path,
    name: &str,
    components: &[TomlToolchainComponent],
) -> Result<(PathBuf, String), RuleError> {
    let mut parsed: Vec<(&TomlToolchainComponent, Digest)> = Vec::with_capacity(components.len());
    let mut hasher = DigestHasher::new();
    hasher.update(b"anneal-toolchain-components-v1\n");
    for comp in components {
        let digest = Digest::from_hex(&comp.sha256).map_err(|_| {
            RuleError::Message(format!(
                "`[toolchains.{name}]` invalid component sha256 {:?} in anneal.toml",
                comp.sha256
            ))
        })?;
        hasher.update(digest.to_hex().as_bytes());
        hasher.update(b"|");
        if let Some(s) = &comp.strip_prefix {
            hasher.update(s.as_bytes());
        }
        hasher.update(b"|");
        if let Some(s) = &comp.subdir {
            hasher.update(s.as_bytes());
        }
        hasher.update(b"\n");
        parsed.push((comp, digest));
    }
    let composite_hex = hasher.finalize().to_hex();

    let tc_base = toolchain_cache_root(ws_root);
    let dest = tc_base.join(&composite_hex);
    let marker = dest.join(".anneal-complete");
    if marker.is_file() {
        return Ok((dest, composite_hex));
    }

    let lock = PROVISION_LOCK.get_or_init(|| Mutex::new(()));
    let _guard = lock.lock().unwrap();
    if marker.is_file() {
        return Ok((dest, composite_hex));
    }

    fs::create_dir_all(&tc_base).map_err(|e| {
        RuleError::Message(format!(
            "creating toolchain directory `{}`: {e}",
            tc_base.display()
        ))
    })?;

    let nonce = TMP_NONCE.fetch_add(1, Ordering::Relaxed);
    let staging = tc_base.join(format!(
        ".tmp.{composite_hex}.{}.{nonce}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&staging).map_err(|e| {
        RuleError::Message(format!("creating staging dir `{}`: {e}", staging.display()))
    })?;

    let work_result: Result<(), RuleError> = (|| {
        for (idx, (comp, expected)) in parsed.iter().enumerate() {
            let bytes = download_and_verify(name, &comp.url, *expected)?;
            let raw_dir = staging.join(format!(".comp-raw-{idx}"));
            unpack_tar_bytes(
                &tc_base,
                name,
                &expected.to_hex(),
                nonce.wrapping_add(idx as u64),
                &bytes,
                &raw_dir,
            )?;

            let base_in_tar = if let Some(prefix) = &comp.strip_prefix {
                let p = raw_dir.join(prefix);
                if !p.is_dir() {
                    return Err(RuleError::Message(format!(
                        "toolchain `{name}` component strip_prefix `{prefix}` not found in unpacked archive"
                    )));
                }
                p
            } else {
                // If the archive contains a single top-level directory (standard for
                // Rust dist tarballs like `rustc-1.85.0-aarch64-apple-darwin/`), step into it.
                let mut entries: Vec<PathBuf> = fs::read_dir(&raw_dir)
                    .map_err(|e| RuleError::Message(e.to_string()))?
                    .filter_map(|e| e.ok().map(|e| e.path()))
                    .collect();
                if entries.len() == 1 && entries[0].is_dir() {
                    entries.remove(0)
                } else {
                    raw_dir.clone()
                }
            };

            let src = match &comp.subdir {
                Some(sub) => {
                    let p = base_in_tar.join(sub);
                    if !p.is_dir() {
                        return Err(RuleError::Message(format!(
                            "toolchain `{name}` component subdir `{sub}` not found inside `{}`",
                            base_in_tar.display()
                        )));
                    }
                    p
                }
                None => base_in_tar,
            };

            merge_dir_into(&src, &staging)?;
            let _ = fs::remove_dir_all(&raw_dir);
        }
        Ok(())
    })();

    if let Err(e) = work_result {
        let _ = fs::remove_dir_all(&staging);
        return Err(e);
    }

    fs::write(
        staging.join(".anneal-complete"),
        format!("{composite_hex}\n"),
    )
    .map_err(|e| RuleError::Message(format!("writing toolchain marker: {e}")))?;

    match fs::rename(&staging, &dest) {
        Ok(()) => Ok((dest, composite_hex)),
        Err(e) => {
            let _ = fs::remove_dir_all(&staging);
            if marker.is_file() {
                Ok((dest, composite_hex))
            } else {
                Err(RuleError::Message(format!(
                    "publishing unpacked toolchain `{name}`: {e}"
                )))
            }
        }
    }
}

/// Download a SHA-256 pinned archive/binary and unpack it atomically into the
/// content-addressed toolchain cache (`<cache>/<sha256>/`).
fn provision_archive(
    ws_root: &Path,
    name: &str,
    url: &str,
    expected: Digest,
    entry: &TomlToolchainEntry,
) -> Result<PathBuf, RuleError> {
    let hex = expected.to_hex();
    let tc_base = toolchain_cache_root(ws_root);
    let dest = tc_base.join(&hex);
    let marker = dest.join(".anneal-complete");
    if marker.is_file() {
        return Ok(dest);
    }

    let lock = PROVISION_LOCK.get_or_init(|| Mutex::new(()));
    let _guard = lock.lock().unwrap();
    if marker.is_file() {
        return Ok(dest);
    }

    fs::create_dir_all(&tc_base).map_err(|e| {
        RuleError::Message(format!(
            "creating toolchain directory `{}`: {e}",
            tc_base.display()
        ))
    })?;

    let bytes = download_and_verify(name, url, expected)?;

    let nonce = TMP_NONCE.fetch_add(1, Ordering::Relaxed);
    let staging = tc_base.join(format!(".tmp.{hex}.{}.{nonce}", std::process::id()));
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&staging).map_err(|e| {
        RuleError::Message(format!("creating staging dir `{}`: {e}", staging.display()))
    })?;

    let format = entry.format.as_deref().unwrap_or("tar");
    let unpack_result: Result<(), RuleError> = match format {
        "binary" => {
            let rel = entry
                .tools
                .values()
                .next()
                .cloned()
                .unwrap_or_else(|| PathBuf::from(format!("bin/{name}")));
            let target = staging.join(&rel);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).map_err(|e| RuleError::Message(e.to_string()))?;
            }
            fs::write(&target, &bytes).map_err(|e| RuleError::Message(e.to_string()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&target, fs::Permissions::from_mode(0o555))
                    .map_err(|e| RuleError::Message(e.to_string()))?;
            }
            Ok(())
        }
        "tar" => {
            let unpack_dir = if entry.strip_prefix.is_some() {
                staging.join(".raw")
            } else {
                staging.clone()
            };
            unpack_tar_bytes(&tc_base, name, &hex, nonce, &bytes, &unpack_dir)?;
            if let Some(prefix) = &entry.strip_prefix {
                let src = unpack_dir.join(prefix);
                if !src.is_dir() {
                    return Err(RuleError::Message(format!(
                        "toolchain `{name}` strip_prefix `{prefix}` not found in unpacked archive"
                    )));
                }
                for child in fs::read_dir(&src).map_err(|e| RuleError::Message(e.to_string()))? {
                    let child = child.map_err(|e| RuleError::Message(e.to_string()))?;
                    let to = staging.join(child.file_name());
                    fs::rename(child.path(), &to)
                        .map_err(|e| RuleError::Message(format!("moving unpacked entry: {e}")))?;
                }
                let _ = fs::remove_dir_all(&unpack_dir);
            }
            Ok(())
        }
        other => Err(RuleError::Message(format!(
            "unsupported toolchain archive format {other:?} for `{name}` (expected `tar` or `binary`)"
        ))),
    };

    if let Err(e) = unpack_result {
        let _ = fs::remove_dir_all(&staging);
        return Err(e);
    }

    fs::write(staging.join(".anneal-complete"), format!("{hex}\n"))
        .map_err(|e| RuleError::Message(format!("writing toolchain marker: {e}")))?;

    match fs::rename(&staging, &dest) {
        Ok(()) => Ok(dest),
        Err(e) => {
            let _ = fs::remove_dir_all(&staging);
            if marker.is_file() {
                Ok(dest)
            } else {
                Err(RuleError::Message(format!(
                    "publishing unpacked toolchain `{name}`: {e}"
                )))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(unix)]
    fn replacing_a_local_compiler_invalidates_its_identity() {
        let dir = tempfile::tempdir().unwrap();
        let entry = TomlToolchainEntry {
            root: Some(dir.path().into()),
            tools: BTreeMap::from([("rustc".into(), "rustc".into())]),
            ..Default::default()
        };
        let identity = || {
            materialize_toml_toolchain(dir.path(), "rust", &entry, Some(&["rustc"]))
                .unwrap()
                .toolchain
                .identity()
                .to_owned()
        };
        let tool = dir.path().join("rustc");
        fs::write(&tool, b"first").unwrap();
        let before = identity();
        assert_eq!(before, identity());
        let replacement = dir.path().join("replacement");
        fs::write(&replacement, b"other").unwrap();
        fs::rename(replacement, tool).unwrap();
        assert_ne!(before, identity());
    }

    #[test]
    #[cfg(unix)]
    fn library_only_replacement_in_a_local_root_invalidates_its_identity() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sysroot");
        let std_dir = root.join("lib/rustlib/host/lib");
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::create_dir_all(&std_dir).unwrap();
        fs::write(root.join("bin/rustc"), b"launcher").unwrap();
        fs::write(root.join("lib/librustc_driver-0123.so"), b"driver one").unwrap();
        fs::write(std_dir.join("libstd-0123.rlib"), b"std one").unwrap();
        let identity = |entry: &TomlToolchainEntry| {
            materialize_toml_toolchain(dir.path(), "rust", entry, Some(&["rustc"]))
                .unwrap()
                .toolchain
                .identity()
                .to_owned()
        };
        let rooted = TomlToolchainEntry {
            root: Some(root.clone()),
            tools: BTreeMap::from([("rustc".into(), "bin/rustc".into())]),
            ..Default::default()
        };
        // The same sysroot declared through an absolute tool path.
        let absolute = TomlToolchainEntry {
            tools: BTreeMap::from([("rustc".into(), root.join("bin/rustc"))]),
            ..Default::default()
        };
        let before = (identity(&rooted), identity(&absolute));
        assert_eq!(before, (identity(&rooted), identity(&absolute)));

        let staged = root.join("staged");
        fs::write(&staged, b"std two").unwrap();
        fs::rename(&staged, std_dir.join("libstd-0123.rlib")).unwrap();
        let after = (identity(&rooted), identity(&absolute));
        assert_ne!(before.0, after.0, "std rlib replaced under `root`");
        assert_ne!(
            before.1, after.1,
            "std rlib replaced beside an absolute tool"
        );
        assert!(fs::metadata(root.join("bin/rustc")).is_ok());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn rust_linker_identity_records_sdk_and_linker() {
        // A sandbox can expose this directory's metadata but not its contents,
        // which leaves no SDK to identify. Builds resolve it outside one.
        let Some(dev) = host_developer_dir().filter(|dev| fs::read_dir(dev).is_ok()) else {
            return;
        };
        let entry = TomlToolchainEntry {
            host_abi: Some("rust-linker".into()),
            ..Default::default()
        };
        let tc = materialize_toml_toolchain(Path::new("."), "rust", &entry, Some(&["cc"])).unwrap();
        let identity = tc.toolchain.identity();
        assert!(identity.contains(";abi_sdk="), "{identity}");
        assert!(identity.contains(";abi_ld="), "{identity}");
        // Another developer directory is another linker identity.
        let other = TomlToolchainEntry {
            env: BTreeMap::from([("DEVELOPER_DIR".into(), "/nonexistent".into())]),
            ..entry
        };
        let moved =
            materialize_toml_toolchain(Path::new("."), "rust", &other, Some(&["cc"])).unwrap();
        assert_ne!(moved.toolchain.identity(), identity, "{}", dev.display());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn rust_linker_provides_macos_sdk_locator() {
        let entry = TomlToolchainEntry {
            host_abi: Some("rust-linker".into()),
            ..Default::default()
        };
        let tc =
            materialize_toml_toolchain(Path::new("."), "rust", &entry, Some(&["xcrun"])).unwrap();
        assert_eq!(tc.executables["xcrun"], Path::new("/usr/bin/xcrun"));
    }
}
