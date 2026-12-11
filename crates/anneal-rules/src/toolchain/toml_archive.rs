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
use anneal_core::Digest;
use serde::Deserialize;

use crate::rule::RuleError;

use super::push_unique;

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

pub(crate) fn materialize_toml_toolchain(
    ws_root: &Path,
    name: &str,
    raw: &TomlToolchainEntry,
    required_tools: Option<&[&str]>,
) -> Result<(Toolchain, BTreeMap<String, String>), RuleError> {
    let entry = apply_platform_override(raw);

    let (base_root, identity_prefix) = match (&entry.url, &entry.sha256) {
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

    let mut bin_dirs: Vec<PathBuf> = Vec::new();
    let mut identity_parts: Vec<String> = vec![identity_prefix];

    for tool in &tool_names {
        let declared = entry.tools.get(tool).ok_or_else(|| {
            RuleError::Message(format!(
                "`[toolchains.{name}]` in anneal.toml does not declare required tool `{tool}`"
            ))
        })?;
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
                "`[toolchains.{name}]` tool `{tool}` is relative (`{}`), but no `url` or `root` is configured",
                declared.display()
            )));
        };
        if !full.is_file() {
            return Err(RuleError::Message(format!(
                "`[toolchains.{name}]` tool `{tool}` not found at `{}`",
                full.display()
            )));
        }
        let bin_dir = full
            .parent()
            .ok_or_else(|| {
                RuleError::Message(format!(
                    "`[toolchains.{name}]` tool `{tool}` path `{}` has no parent directory",
                    full.display()
                ))
            })?
            .to_path_buf();
        let canon_bin = fs::canonicalize(&bin_dir).unwrap_or(bin_dir);
        let canon_tool = fs::canonicalize(&full).unwrap_or(full);
        push_unique(&mut bin_dirs, canon_bin.clone());
        if !roots.iter().any(|r| canon_bin.starts_with(r)) {
            push_unique(&mut roots, canon_bin);
        }
        identity_parts.push(format!("{tool}={}", canon_tool.display()));
    }

    roots.sort();
    for r in &roots {
        identity_parts.push(format!("root={}", r.display()));
    }

    let tc = Toolchain::new(name, identity_parts.join(";"), bin_dirs, roots)
        .map_err(|e| RuleError::Message(format!("invalid `[toolchains.{name}]`: {e}")))?;
    Ok((tc, entry.env))
}

/// Download a SHA-256 pinned archive/binary and unpack it atomically into
/// `<ws_root>/.anneal/local/toolchains/<sha256>/`.
fn provision_archive(
    ws_root: &Path,
    name: &str,
    url: &str,
    expected: Digest,
    entry: &TomlToolchainEntry,
) -> Result<PathBuf, RuleError> {
    let hex = expected.to_hex();
    let tc_base = ws_root.join(".anneal/local/toolchains");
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

    // Verify SHA-256 BEFORE touching the filesystem.
    let actual = Digest::of(&bytes);
    if actual != expected {
        return Err(RuleError::Message(format!(
            "toolchain `{name}` SHA-256 mismatch for `{url}`: expected {expected}, got {actual}"
        )));
    }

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
            let archive_tmp = tc_base.join(format!(".archive.{hex}.{}.{nonce}", std::process::id()));
            fs::write(&archive_tmp, &bytes).map_err(|e| RuleError::Message(e.to_string()))?;
            let unpack_dir = if entry.strip_prefix.is_some() {
                staging.join(".raw")
            } else {
                staging.clone()
            };
            fs::create_dir_all(&unpack_dir).map_err(|e| RuleError::Message(e.to_string()))?;
            let out = Command::new("tar")
                .args(["-xf"])
                .arg(&archive_tmp)
                .args(["-C"])
                .arg(&unpack_dir)
                .output()
                .map_err(|e| {
                    RuleError::Message(format!("running `tar` for toolchain `{name}`: {e}"))
                });
            let _ = fs::remove_file(&archive_tmp);
            let out = out?;
            if !out.status.success() {
                return Err(RuleError::Message(format!(
                    "unpacking toolchain `{name}` archive failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                )));
            }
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
