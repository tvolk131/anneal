//! Tier 1: Nix toolchain manifest (`ANNEAL_TOOLCHAIN_MANIFEST`) with strict
//! `/nix/store/...` closure validation.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use anneal_action::Toolchain;
use serde::Deserialize;

use crate::rule::RuleError;

use super::{push_unique, ResolvedToolchain};

pub(crate) const TOOLCHAIN_MANIFEST_ENV: &str = "ANNEAL_TOOLCHAIN_MANIFEST";

/// Cache parsed Nix manifests by path (so tests switching paths don't collide).
static NIX_MANIFEST_CACHE: OnceLock<Mutex<HashMap<PathBuf, Arc<ToolchainManifest>>>> =
    OnceLock::new();

#[derive(Debug, Deserialize)]
pub(crate) struct ToolchainManifest {
    pub(crate) version: u32,
    pub(crate) toolchains: BTreeMap<String, ManifestToolchain>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ManifestToolchain {
    pub(crate) tools: BTreeMap<String, PathBuf>,
    pub(crate) read_only_roots: Vec<PathBuf>,
    /// Environment variables a rule sets on actions that use this toolchain —
    /// e.g. the `rust` toolchain's `DEVELOPER_DIR` (the pinned macOS SDK store
    /// path) so `xcrun`/rustc/cc resolve the SDK in the scrubbed sandbox.
    #[serde(default)]
    pub(crate) env: BTreeMap<String, String>,
}

pub(crate) fn nix_manifest_env_path() -> Option<PathBuf> {
    std::env::var_os(TOOLCHAIN_MANIFEST_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

#[cfg(test)]
pub(crate) fn load_nix_manifest_from_env() -> Result<Arc<ToolchainManifest>, RuleError> {
    let Some(path) = nix_manifest_env_path() else {
        return Err(RuleError::Message(
            super::missing_toolchain_manifest_message(),
        ));
    };
    load_nix_manifest_cached(&path)
}

pub(crate) fn load_nix_manifest_cached(path: &Path) -> Result<Arc<ToolchainManifest>, RuleError> {
    let cache = NIX_MANIFEST_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(existing) = cache.lock().unwrap().get(path).cloned() {
        return Ok(existing);
    }
    let manifest = Arc::new(
        load_toolchain_manifest_from_path(path.to_path_buf()).map_err(RuleError::Message)?,
    );
    cache
        .lock()
        .unwrap()
        .insert(path.to_path_buf(), Arc::clone(&manifest));
    Ok(manifest)
}

pub(super) fn manifest_toolchain_from_manifest(
    manifest: &ToolchainManifest,
    name: &str,
    tools: &[&str],
    require_on_path: bool,
) -> Result<ResolvedToolchain, RuleError> {
    let declared = manifest.toolchains.get(name).ok_or_else(|| {
        RuleError::Message(format!(
            "toolchain manifest does not declare `{name}`; update the Nix-generated `{TOOLCHAIN_MANIFEST_ENV}` manifest"
        ))
    })?;

    let mut executables = BTreeMap::new();
    let mut bin_dirs: Vec<PathBuf> = Vec::new();
    let mut roots: Vec<PathBuf> = Vec::new();
    for root in &declared.read_only_roots {
        let store_root = nix_store_root(root).ok_or_else(|| {
            RuleError::Message(format!(
                "{name} toolchain manifest root `{}` is not under `/nix/store/...`",
                root.display()
            ))
        })?;
        if store_root != *root {
            return Err(RuleError::Message(format!(
                "{name} toolchain manifest root `{}` is not a store root",
                root.display()
            )));
        }
        push_unique(&mut roots, root.clone());
    }
    roots.sort();

    let mut identity_parts: Vec<String> = Vec::new();
    for tool in tools {
        let executable = declared.tools.get(*tool).ok_or_else(|| {
            RuleError::Message(format!(
                "{name} toolchain manifest does not declare required tool `{tool}`"
            ))
        })?;
        if !executable.is_absolute() {
            return Err(RuleError::Message(format!(
                "{name} toolchain manifest declares `{tool}` as `{}`, but tool paths must be absolute",
                executable.display()
            )));
        }
        let executable_root = nix_store_root(executable).ok_or_else(|| {
            RuleError::Message(format!(
                "{name} toolchain manifest declares `{tool}` as `{}`, but first-party rules require `/nix/store/...` tools",
                executable.display()
            ))
        })?;
        if !roots.contains(&executable_root) {
            return Err(RuleError::Message(format!(
                "{name} toolchain manifest declares `{tool}` at `{}`, but does not mount `{}`",
                executable.display(),
                executable_root.display()
            )));
        }
        let resolved = fs::canonicalize(executable).map_err(|e| {
            RuleError::Message(format!(
                "resolving manifest-declared `{}` for {name} toolchain: {e}",
                executable.display()
            ))
        })?;
        let resolved_root = nix_store_root(&resolved).ok_or_else(|| {
            RuleError::Message(format!(
                "{name} toolchain manifest declares `{tool}` as `{}`, which resolves to `{}` outside `/nix/store/...`",
                executable.display(),
                resolved.display()
            ))
        })?;
        if !roots.contains(&resolved_root) {
            return Err(RuleError::Message(format!(
                "{name} toolchain manifest declares `{tool}` as `{}`, which resolves into `{}`, but that root is not mounted",
                executable.display(),
                resolved_root.display()
            )));
        }

        let bin_dir = executable
            .parent()
            .ok_or_else(|| {
                RuleError::Message(format!(
                    "{name} toolchain manifest declares `{tool}` as `{}`, which has no parent directory",
                    executable.display()
                ))
            })?
            .to_path_buf();
        if !executable.is_file() {
            return Err(RuleError::Message(format!(
                "{name} toolchain manifest tool `{tool}` at `{}` is not a file",
                executable.display()
            )));
        }
        if require_on_path && !bin_dir.join(tool).is_file() {
            return Err(RuleError::Message(format!(
                "{name} toolchain manifest declares `{tool}` as `{}`, but no executable named `{tool}` was found in `{}`",
                executable.display(),
                bin_dir.display()
            )));
        }

        executables.insert((*tool).to_owned(), executable.clone());
        push_unique(&mut bin_dirs, bin_dir);
        identity_parts.push(format!("{tool}={}", resolved.display()));
    }
    for root in &roots {
        identity_parts.push(format!("closure={}", root.display()));
    }

    let toolchain = Toolchain::new(name, identity_parts.join(";"), bin_dirs, roots)
        .map_err(|e| RuleError::Message(format!("invalid {name} toolchain manifest: {e}")))?;
    Ok(ResolvedToolchain {
        toolchain,
        executables,
        env: declared.env.clone(),
    })
}

fn load_toolchain_manifest_from_path(path: PathBuf) -> Result<ToolchainManifest, String> {
    let contents = fs::read_to_string(&path).map_err(|e| {
        format!(
            "reading toolchain manifest from `{}` (`{TOOLCHAIN_MANIFEST_ENV}`): {e}",
            path.display()
        )
    })?;
    let manifest: ToolchainManifest = serde_json::from_str(&contents).map_err(|e| {
        format!(
            "parsing toolchain manifest from `{}` (`{TOOLCHAIN_MANIFEST_ENV}`): {e}",
            path.display()
        )
    })?;
    if manifest.version != 1 {
        return Err(format!(
            "unsupported toolchain manifest version {} from `{}`; expected version 1",
            manifest.version,
            path.display()
        ));
    }
    Ok(manifest)
}

pub(crate) fn nix_store_root(path: &Path) -> Option<PathBuf> {
    let mut components = path.components();
    if !matches!(components.next()?, std::path::Component::RootDir) {
        return None;
    }
    if components.next()?.as_os_str() != OsStr::new("nix") {
        return None;
    }
    if components.next()?.as_os_str() != OsStr::new("store") {
        return None;
    }
    let store_entry = components.next()?;
    Some(PathBuf::from("/nix/store").join(store_entry.as_os_str()))
}
