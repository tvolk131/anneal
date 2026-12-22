// Read-only inspection of Anneal's three toolchain provider tiers and
// explicit opt-in provisioning through Anneal's existing trusted rule resolver.
//
// Tiers (matching `anneal-rules::toolchain`):
// 1. `ANNEAL_TOOLCHAIN_MANIFEST` (Nix store manifest, read-only JSON v1).
// 2. Workspace `anneal.toml` (`[toolchains.<name>]` SHA-256 pinned archives,
//    multi-component sysroots, or static local `root` directories).
// 3. Explicit host opt-in (`ANNEAL_HOST_TOOLCHAINS=1` or `[toolchains] provider = "host"`),
//    never enabled implicitly and never accepted during trusted provisioning.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anneal_core::{Digest, DigestHasher};
use anneal_rules::provision_toolchain;
use serde::{Deserialize, Serialize};

pub const TOOLCHAIN_MANIFEST_ENV: &str = "ANNEAL_TOOLCHAIN_MANIFEST";
pub const HOST_TOOLCHAINS_ENV: &str = "ANNEAL_HOST_TOOLCHAINS";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderTier {
    Nix,
    Pinned,
    Local,
    Host,
    Invalid,
    Missing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TomlEntryKind {
    PinnedArchive,
    PinnedComponents,
    LocalRoot,
    Invalid,
}

#[derive(Debug, Deserialize)]
struct NixManifestFile {
    version: u32,
    #[serde(default)]
    toolchains: BTreeMap<String, NixManifestEntry>,
}

#[derive(Debug, Deserialize)]
struct NixManifestEntry {
    #[serde(default)]
    tools: BTreeMap<String, PathBuf>,
}

#[derive(Debug, Default, Deserialize)]
struct AnnealTomlFile {
    #[serde(default)]
    toolchains: ToolchainsSection,
}

#[derive(Debug, Default, Deserialize)]
struct ToolchainsSection {
    #[serde(default)]
    provider: Option<String>,
    #[serde(flatten)]
    entries: BTreeMap<String, toml::Value>,
}

#[derive(Debug, Default, Clone, Deserialize)]
pub struct TomlComponent {
    pub url: String,
    pub sha256: String,
    #[serde(default)]
    pub subdir: Option<String>,
    #[serde(default)]
    pub strip_prefix: Option<String>,
}

#[derive(Debug, Default, Clone, Deserialize)]
pub struct TomlEntry {
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub strip_prefix: Option<String>,
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub components: Vec<TomlComponent>,
    #[serde(default)]
    pub host_abi: Option<String>,
    #[serde(default)]
    pub root: Option<PathBuf>,
    #[serde(default)]
    pub tools: BTreeMap<String, PathBuf>,
    #[serde(default)]
    pub platforms: BTreeMap<String, TomlOverride>,
}

#[derive(Debug, Default, Clone, Deserialize)]
pub struct TomlOverride {
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub strip_prefix: Option<String>,
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub components: Option<Vec<TomlComponent>>,
    #[serde(default)]
    pub host_abi: Option<String>,
    #[serde(default)]
    pub root: Option<PathBuf>,
    #[serde(default)]
    pub tools: Option<BTreeMap<String, PathBuf>>,
}

/// Read-only snapshot of a parsed `[toolchains.<name>]` entry in `anneal.toml`.
#[derive(Debug, Clone)]
pub struct InspectedTomlEntry {
    pub kind: TomlEntryKind,
    pub platforms: Vec<String>,
    pub current_platform_covered: bool,
    pub declared_tools: Vec<String>,
    pub host_abi: Option<String>,
    pub cache_dir: Option<PathBuf>,
    pub cached: bool,
    pub local_root: Option<PathBuf>,
    pub local_root_exists: bool,
    pub download_count: usize,
    pub error: Option<String>,
}

/// Snapshot of active provider configuration across all three tiers.
#[derive(Debug, Clone)]
pub struct ProviderEnvironment {
    pub host_platform: String,
    pub toolchain_cache_dir: PathBuf,
    pub nix_manifest_path: Option<PathBuf>,
    pub nix_manifest_error: Option<String>,
    pub nix_toolchains: BTreeMap<String, Vec<String>>,
    pub anneal_toml_exists: bool,
    pub anneal_toml_is_symlink: bool,
    pub anneal_toml_error: Option<String>,
    pub toml_provider: Option<String>,
    pub toml_entries: BTreeMap<String, InspectedTomlEntry>,
    pub env_host_toolchains: bool,
}

/// Resolution status of one logical toolchain name against the active environment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResolutionState {
    pub tier: ProviderTier,
    pub satisfied: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missing_tools: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub platforms: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_platform_covered: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Output of provisioning one toolchain through `anneal-rules`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProvisionedToolchain {
    pub name: String,
    pub tier: ProviderTier,
    pub identity: String,
    pub already_cached: bool,
    pub bin_dirs: Vec<String>,
}

pub fn host_platform_key() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

/// Match `anneal-rules::toolchain::toml_archive::toolchain_cache_root` read-only.
pub fn inspect_toolchain_cache_root(ws_root: &Path) -> PathBuf {
    if let Ok(explicit) = std::env::var("ANNEAL_TOOLCHAIN_CACHE") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(xdg).join("anneal/toolchains");
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(home).join(".cache/anneal/toolchains");
    }
    ws_root.join(".anneal/local/toolchains")
}

pub fn env_host_toolchains_enabled() -> bool {
    std::env::var(HOST_TOOLCHAINS_ENV)
        .ok()
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"))
}

/// Inspect active Tier 1 (Nix), Tier 2 (`anneal.toml`), and Tier 3 (explicit host)
/// state strictly read-only.
pub fn inspect_environment(root: &Path) -> ProviderEnvironment {
    let host_platform = host_platform_key();
    let toolchain_cache_dir = inspect_toolchain_cache_root(root);

    let nix_manifest_path = std::env::var_os(TOOLCHAIN_MANIFEST_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let mut nix_manifest_error = None;
    let mut nix_toolchains = BTreeMap::new();
    if let Some(ref path) = nix_manifest_path {
        match fs::read_to_string(path) {
            Ok(text) => match serde_json::from_str::<NixManifestFile>(&text) {
                Ok(manifest) if manifest.version == 1 => {
                    for (name, entry) in manifest.toolchains {
                        nix_toolchains.insert(name, entry.tools.into_keys().collect());
                    }
                }
                Ok(manifest) => {
                    nix_manifest_error = Some(format!(
                        "unsupported toolchain manifest version {} in `{}` (expected 1)",
                        manifest.version,
                        path.display()
                    ));
                }
                Err(e) => {
                    nix_manifest_error = Some(format!(
                        "parsing `{TOOLCHAIN_MANIFEST_ENV}` (`{}`): {e}",
                        path.display()
                    ));
                }
            },
            Err(e) => {
                nix_manifest_error = Some(format!(
                    "reading `{TOOLCHAIN_MANIFEST_ENV}` (`{}`): {e}",
                    path.display()
                ));
            }
        }
    }

    let anneal_toml_path = root.join("anneal.toml");
    let mut anneal_toml_exists = false;
    let mut anneal_toml_is_symlink = false;
    let mut anneal_toml_error = None;
    let mut toml_provider = None;
    let mut toml_entries = BTreeMap::new();

    match fs::symlink_metadata(&anneal_toml_path) {
        Ok(meta) => {
            anneal_toml_exists = true;
            if meta.file_type().is_symlink() || !meta.is_file() {
                anneal_toml_is_symlink = true;
                anneal_toml_error = Some(
                    "anneal.toml is a symlink or non-regular file; refusing to modify it"
                        .to_owned(),
                );
            } else {
                match fs::read_to_string(&anneal_toml_path) {
                    Ok(text) => match toml::from_str::<AnnealTomlFile>(&text) {
                        Ok(parsed) => {
                            toml_provider = parsed.toolchains.provider;
                            for (name, raw_val) in parsed.toolchains.entries {
                                let inspected = inspect_toml_entry(
                                    root,
                                    &toolchain_cache_dir,
                                    &host_platform,
                                    &name,
                                    &raw_val,
                                );
                                toml_entries.insert(name, inspected);
                            }
                        }
                        Err(e) => {
                            anneal_toml_error =
                                Some(format!("parsing `{}`: {e}", anneal_toml_path.display()));
                        }
                    },
                    Err(e) => {
                        anneal_toml_error =
                            Some(format!("reading `{}`: {e}", anneal_toml_path.display()));
                    }
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            anneal_toml_error = Some(format!("checking `{}`: {e}", anneal_toml_path.display()));
        }
    }

    ProviderEnvironment {
        host_platform,
        toolchain_cache_dir,
        nix_manifest_path,
        nix_manifest_error,
        nix_toolchains,
        anneal_toml_exists,
        anneal_toml_is_symlink,
        anneal_toml_error,
        toml_provider,
        toml_entries,
        env_host_toolchains: env_host_toolchains_enabled(),
    }
}

impl ProviderEnvironment {
    pub fn explicit_host_enabled(&self) -> bool {
        self.env_host_toolchains || self.toml_provider.as_deref() == Some("host")
    }

    /// Evaluate the active resolution status for `name` given its `required_tools`.
    pub fn resolution_for(&self, name: &str, required_tools: &[String]) -> ResolutionState {
        // Tier 1: Nix manifest
        if let Some(nix_tools) = self.nix_toolchains.get(name) {
            let missing: Vec<String> = required_tools
                .iter()
                .filter(|t| !nix_tools.contains(t))
                .cloned()
                .collect();
            let satisfied = missing.is_empty();
            let detail = if satisfied {
                Some("supplied by ANNEAL_TOOLCHAIN_MANIFEST".to_owned())
            } else {
                Some(format!(
                    "declared in ANNEAL_TOOLCHAIN_MANIFEST but missing required tool(s): {}",
                    missing.join(", ")
                ))
            };
            return ResolutionState {
                tier: ProviderTier::Nix,
                satisfied,
                missing_tools: missing,
                platforms: Vec::new(),
                current_platform_covered: Some(true),
                cached: Some(true),
                detail,
            };
        }

        // Tier 2: anneal.toml
        if let Some(entry) = self.toml_entries.get(name) {
            let host_abi = effective_host_abi(name, entry);
            let missing: Vec<String> = required_tools
                .iter()
                .filter(|t| {
                    if entry.declared_tools.contains(t) {
                        return false;
                    }
                    // `host_abi = "rust-linker"` supplies `/usr/bin/cc` and, on
                    // macOS, the SDK locator `/usr/bin/xcrun`, exactly as the
                    // resolver in `anneal-rules` does.
                    if host_abi == Some("rust-linker") && abi_supplies(t) {
                        return false;
                    }
                    true
                })
                .cloned()
                .collect();

            match entry.kind {
                TomlEntryKind::Invalid => {
                    return ResolutionState {
                        tier: ProviderTier::Invalid,
                        satisfied: false,
                        missing_tools: missing,
                        platforms: entry.platforms.clone(),
                        current_platform_covered: Some(entry.current_platform_covered),
                        cached: Some(false),
                        detail: entry.error.clone(),
                    };
                }
                TomlEntryKind::LocalRoot => {
                    let satisfied = entry.current_platform_covered
                        && entry.local_root_exists
                        && missing.is_empty();
                    let detail = if !entry.current_platform_covered {
                        Some(format!(
                            "anneal.toml entry does not cover host platform `{}`",
                            self.host_platform
                        ))
                    } else if !entry.local_root_exists {
                        Some(format!(
                            "configured local root `{}` does not exist",
                            entry
                                .local_root
                                .as_ref()
                                .map(|p| p.display().to_string())
                                .unwrap_or_default()
                        ))
                    } else if !missing.is_empty() {
                        Some(format!(
                            "local root entry missing required tool(s): {}",
                            missing.join(", ")
                        ))
                    } else {
                        Some("local root configured in anneal.toml".to_owned())
                    };
                    return ResolutionState {
                        tier: ProviderTier::Local,
                        satisfied,
                        missing_tools: missing,
                        platforms: entry.platforms.clone(),
                        current_platform_covered: Some(entry.current_platform_covered),
                        cached: Some(entry.local_root_exists),
                        detail,
                    };
                }
                TomlEntryKind::PinnedArchive | TomlEntryKind::PinnedComponents => {
                    let satisfied = entry.current_platform_covered && missing.is_empty();
                    let detail = if !entry.current_platform_covered {
                        Some(format!(
                            "pinned in anneal.toml for [{}], but host platform `{}` is not covered",
                            entry.platforms.join(", "),
                            self.host_platform
                        ))
                    } else if !missing.is_empty() {
                        Some(format!(
                            "pinned in anneal.toml, but `tools` does not declare: {}",
                            missing.join(", ")
                        ))
                    } else if entry.cached {
                        Some("pinned in anneal.toml (unpacked in local toolchain cache)".to_owned())
                    } else {
                        Some(
                        "pinned in anneal.toml (not yet unpacked; run `anneal toolchain provision --apply` to pre-fetch)"
                            .to_owned(),
                    )
                    };
                    return ResolutionState {
                        tier: ProviderTier::Pinned,
                        satisfied,
                        missing_tools: missing,
                        platforms: entry.platforms.clone(),
                        current_platform_covered: Some(entry.current_platform_covered),
                        cached: Some(entry.cached),
                        detail,
                    };
                }
            }
        }

        // Tier 3: explicit host opt-in (only when user already enabled it)
        if self.explicit_host_enabled() {
            return ResolutionState {
            tier: ProviderTier::Host,
            satisfied: false,
            missing_tools: Vec::new(),
            platforms: Vec::new(),
            current_platform_covered: None,
            cached: None,
            detail: Some(
                "explicit host fallback active (local-only CacheTier::Local; rejected under --require-enforced)"
                    .to_owned(),
            ),
        };
        }

        ResolutionState {
            tier: ProviderTier::Missing,
            satisfied: false,
            missing_tools: required_tools.to_vec(),
            platforms: Vec::new(),
            current_platform_covered: None,
            cached: None,
            detail: Some("not declared in ANNEAL_TOOLCHAIN_MANIFEST or anneal.toml".to_owned()),
        }
    }
}

/// Tools the `rust-linker` host ABI supplies from `/usr/bin` when `tools` omits them.
fn abi_supplies(tool: &str) -> bool {
    tool == "cc" || (cfg!(target_os = "macos") && tool == "xcrun")
}

fn effective_host_abi<'a>(name: &str, entry: &'a InspectedTomlEntry) -> Option<&'a str> {
    let is_pinned = matches!(
        entry.kind,
        TomlEntryKind::PinnedArchive | TomlEntryKind::PinnedComponents
    );
    match entry.host_abi.as_deref() {
        Some("none") | Some("") => None,
        Some(other) => Some(other),
        None if is_pinned && name == "rust" => Some("rust-linker"),
        None => None,
    }
}

fn inspect_toml_entry(
    ws_root: &Path,
    cache_root: &Path,
    host_platform: &str,
    name: &str,
    raw_val: &toml::Value,
) -> InspectedTomlEntry {
    let parsed: TomlEntry = match raw_val.clone().try_into() {
        Ok(e) => e,
        Err(e) => {
            return InspectedTomlEntry {
                kind: TomlEntryKind::Invalid,
                platforms: Vec::new(),
                current_platform_covered: false,
                declared_tools: Vec::new(),
                host_abi: None,
                cache_dir: None,
                cached: false,
                local_root: None,
                local_root_exists: false,
                download_count: 0,
                error: Some(format!("invalid `[toolchains.{name}]`: {e}")),
            };
        }
    };

    let platforms: Vec<String> = parsed.platforms.keys().cloned().collect();
    let has_top_level_source =
        parsed.url.is_some() || !parsed.components.is_empty() || parsed.root.is_some();
    let current_platform_covered =
        parsed.platforms.contains_key(host_platform) || has_top_level_source;

    let effective = apply_platform_override(&parsed, host_platform);
    let declared_tools: Vec<String> = effective.tools.keys().cloned().collect();

    if !effective.components.is_empty() {
        match composite_components_digest(name, &effective.components) {
            Ok(hex) => {
                let dir = cache_root.join(&hex);
                let cached = dir.join(".anneal-complete").is_file();
                InspectedTomlEntry {
                    kind: TomlEntryKind::PinnedComponents,
                    platforms,
                    current_platform_covered,
                    declared_tools,
                    host_abi: effective.host_abi,
                    cache_dir: Some(dir),
                    cached,
                    local_root: None,
                    local_root_exists: false,
                    download_count: effective.components.len(),
                    error: None,
                }
            }
            Err(err) => InspectedTomlEntry {
                kind: TomlEntryKind::Invalid,
                platforms,
                current_platform_covered,
                declared_tools,
                host_abi: effective.host_abi,
                cache_dir: None,
                cached: false,
                local_root: None,
                local_root_exists: false,
                download_count: 0,
                error: Some(err),
            },
        }
    } else if let Some(ref _url) = effective.url {
        match effective.sha256.as_deref() {
        Some(hex) => match Digest::from_hex(hex) {
            Ok(digest) => {
                let norm = digest.to_hex();
                let dir = cache_root.join(&norm);
                let cached = dir.join(".anneal-complete").is_file();
                InspectedTomlEntry {
                    kind: TomlEntryKind::PinnedArchive,
                    platforms,
                    current_platform_covered,
                    declared_tools,
                    host_abi: effective.host_abi,
                    cache_dir: Some(dir),
                    cached,
                    local_root: None,
                    local_root_exists: false,
                    download_count: 1,
                    error: None,
                }
            }
            Err(e) => InspectedTomlEntry {
                kind: TomlEntryKind::Invalid,
                platforms,
                current_platform_covered,
                declared_tools,
                host_abi: effective.host_abi,
                cache_dir: None,
                cached: false,
                local_root: None,
                local_root_exists: false,
                download_count: 0,
                error: Some(format!("invalid sha256 in `[toolchains.{name}]`: {e}")),
            },
        },
        None => InspectedTomlEntry {
            kind: TomlEntryKind::Invalid,
            platforms,
            current_platform_covered,
            declared_tools,
            host_abi: effective.host_abi,
            cache_dir: None,
            cached: false,
            local_root: None,
            local_root_exists: false,
            download_count: 0,
            error: Some(format!(
                "`[toolchains.{name}]` specifies `url` without `sha256` — remote toolchains must be hash-pinned"
            )),
        },
    }
    } else if let Some(ref root) = effective.root {
        let abs = if root.is_absolute() {
            root.clone()
        } else {
            ws_root.join(root)
        };
        let exists = abs.is_dir();
        InspectedTomlEntry {
            kind: TomlEntryKind::LocalRoot,
            platforms,
            current_platform_covered,
            declared_tools,
            host_abi: effective.host_abi,
            cache_dir: None,
            cached: exists,
            local_root: Some(abs),
            local_root_exists: exists,
            download_count: 0,
            error: None,
        }
    } else if !parsed.platforms.is_empty() {
        // Platforms are configured, just not for this host platform.
        let sample_is_components = parsed
            .platforms
            .values()
            .any(|ov| ov.components.as_ref().is_some_and(|c| !c.is_empty()));
        InspectedTomlEntry {
            kind: if sample_is_components {
                TomlEntryKind::PinnedComponents
            } else {
                TomlEntryKind::PinnedArchive
            },
            platforms,
            current_platform_covered: false,
            declared_tools,
            host_abi: effective.host_abi,
            cache_dir: None,
            cached: false,
            local_root: None,
            local_root_exists: false,
            download_count: 0,
            error: None,
        }
    } else {
        InspectedTomlEntry {
            kind: TomlEntryKind::Invalid,
            platforms,
            current_platform_covered: false,
            declared_tools,
            host_abi: effective.host_abi,
            cache_dir: None,
            cached: false,
            local_root: None,
            local_root_exists: false,
            download_count: 0,
            error: Some(format!(
                "`[toolchains.{name}]` declares no `url`+`sha256`, `components`, or `root`"
            )),
        }
    }
}

fn apply_platform_override(entry: &TomlEntry, host_platform: &str) -> TomlEntry {
    let mut resolved = entry.clone();
    if let Some(ov) = entry.platforms.get(host_platform) {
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
    }
    resolved
}

/// Exact same composite digest formula as `anneal-rules::toolchain::toml_archive::provision_components`.
pub fn composite_components_digest(
    name: &str,
    components: &[TomlComponent],
) -> Result<String, String> {
    let mut hasher = DigestHasher::new();
    hasher.update(b"anneal-toolchain-components-v1\n");
    for comp in components {
        super::validate_http_url(&comp.url, &format!("toolchain `{name}` component"))?;
        let digest = Digest::from_hex(&comp.sha256).map_err(|e| {
            format!(
                "`[toolchains.{name}]` invalid component sha256 {:?}: {e}",
                comp.sha256
            )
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
    }
    Ok(hasher.finalize().to_hex())
}

/// Explicitly provision and verify a declared toolchain through Anneal's
/// build resolver without analyzing a synthetic target or probing host tools.
pub fn provision_via_trusted_resolver(
    root: &Path,
    env: &ProviderEnvironment,
    name: &str,
) -> Result<ProvisionedToolchain, String> {
    let (tier, already_cached) = if env.nix_toolchains.contains_key(name) {
        (ProviderTier::Nix, true)
    } else if let Some(entry) = env.toml_entries.get(name) {
        if let Some(err) = &entry.error {
            return Err(err.clone());
        }
        if !entry.current_platform_covered {
            return Err(format!(
            "toolchain `{name}` in anneal.toml does not cover host platform `{}` (configured: [{}])",
            env.host_platform,
            entry.platforms.join(", ")
        ));
        }
        let tier = match entry.kind {
            TomlEntryKind::PinnedArchive | TomlEntryKind::PinnedComponents => ProviderTier::Pinned,
            TomlEntryKind::LocalRoot => ProviderTier::Local,
            TomlEntryKind::Invalid => {
                return Err(format!("toolchain `{name}` in anneal.toml is invalid"));
            }
        };
        (tier, entry.cached)
    } else {
        return Err(format!(
        "toolchain `{name}` is not declared in `ANNEAL_TOOLCHAIN_MANIFEST` or `anneal.toml`; \
         refusing implicit host probing (pin it with `anneal toolchain sync --apply` or `anneal toolchain add/pin`)"
    ));
    };

    let (resolved, _) = provision_toolchain(root, name)
        .map_err(|e| format!("provisioning toolchain `{name}`: {e}"))?;

    if resolved.is_host_probed() {
        return Err(format!(
            "refusing host-probed toolchain `{name}` during trusted provisioning (identity: {})",
            resolved.identity()
        ));
    }

    Ok(ProvisionedToolchain {
        name: name.to_owned(),
        tier,
        identity: resolved.identity().to_owned(),
        already_cached,
        bin_dirs: resolved
            .bin_dirs()
            .iter()
            .map(|p| p.display().to_string())
            .collect(),
    })
}
