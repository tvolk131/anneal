//! Workspace toolchain resolution — supports three explicit tiers:
//!
//! 1. **Nix manifest (`ANNEAL_TOOLCHAIN_MANIFEST`)**: closure-complete
//!    `/nix/store/...` roots and environment variables ([`nix`]).
//! 2. **Workspace `anneal.toml` pinned toolchains**: SHA-256 hash-pinned
//!    archives/binaries unpacked to `.anneal/local/toolchains/<sha256>/` or
//!    explicit local tool roots ([`toml_archive`]).
//! 3. **Explicit opt-in host discovery (`--host-toolchains`,
//!    `ANNEAL_HOST_TOOLCHAINS=1`, or `provider = "host"` in `anneal.toml`)**:
//!    probes `PATH` with `host:` identity prefix ([`host`]), capped at
//!    `CacheTier::Local` and rejected under `--require-enforced`.

mod fingerprint;
mod host;
mod nix;
mod toml_archive;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anneal_action::Toolchain;

use crate::context::RuleContext;
use crate::rule::RuleError;

use self::host::{
    env_host_toolchains_enabled, host_toolchain_env, probe_host_toolchain, system_posix_runtime,
    HOST_TOOLCHAINS_ENV,
};
use self::nix::{
    load_nix_manifest_cached, manifest_toolchain_from_manifest, nix_manifest_env_path,
    TOOLCHAIN_MANIFEST_ENV,
};
use self::toml_archive::{
    load_anneal_config, materialize_toml_toolchain, parse_toml_toolchain_entry,
    resolved_toolchain_env,
};

/// PATH alone loses the filenames of explicitly mapped tools (e.g. python3.13).
#[derive(Debug)]
struct ResolvedToolchain {
    toolchain: Toolchain,
    executables: BTreeMap<String, PathBuf>,
    env: BTreeMap<String, String>,
}

impl ResolvedToolchain {
    fn into_named(self) -> (Toolchain, BTreeMap<String, String>) {
        (self.toolchain, self.env)
    }
}

const POSIX_RUNTIME_TOOLS: &[&str] = &[
    // `gzip` is not invoked directly by any rule script, but GNU tar's
    // `z` flag execs it from PATH (the §FOD vendor assembly).
    "sh", "cat", "chmod", "cp", "curl", "grep", "gzip", "head", "mkdir", "sed", "tar",
];

/// Give analysis-only tests explicit local tools. No commands run, and a
/// sealed test process has neither system binaries nor a host manifest.
#[cfg(test)]
pub(crate) fn seed_analysis_tools(root: &Path) {
    let mut config = String::new();
    for (name, tools) in [
        ("posix-runtime", POSIX_RUNTIME_TOOLS),
        ("node", &["node", "npm"][..]),
    ] {
        config.push_str(&format!(
            "[toolchains.{name}]\nroot = '.'\n[toolchains.{name}.tools]\n"
        ));
        for tool in tools {
            config.push_str(&format!("{tool} = 'analysis-tool'\n"));
        }
    }
    std::fs::write(root.join("analysis-tool"), b"fixture").unwrap();
    std::fs::write(root.join("anneal.toml"), config).unwrap();
}

/// Resolve the minimal POSIX shell/runtime toolchain for first-party scripts.
pub(crate) fn resolve_base_runtime(ctx: &RuleContext) -> Result<Toolchain, RuleError> {
    resolve_toolchain(ctx, "posix-runtime", POSIX_RUNTIME_TOOLS)
}

/// Resolve a first-party toolchain requiring specific `tools`.
pub(crate) fn resolve_toolchain(
    ctx: &RuleContext,
    name: &str,
    tools: &[&str],
) -> Result<Toolchain, RuleError> {
    if tools.is_empty() {
        return Err(RuleError::Message(format!(
            "{name} toolchain requires at least one tool"
        )));
    }
    let ws_root = ctx.workspace_root();
    Ok(resolve_toolchain_inner(&ws_root, ctx.host_toolchains(), name, tools, true)?.toolchain)
}

/// Resolve a tool for direct execution, preserving its configured filename.
pub(crate) fn resolve_executable(
    ctx: &RuleContext,
    name: &str,
    tool: &str,
) -> Result<(Toolchain, String), RuleError> {
    let mut resolved = resolve_toolchain_inner(
        &ctx.workspace_root(),
        ctx.host_toolchains(),
        name,
        &[tool],
        false,
    )?;
    let executable = resolved
        .executables
        .remove(tool)
        .ok_or_else(|| RuleError::Message(format!("{name} toolchain did not resolve `{tool}`")))?;
    let command = executable.into_os_string().into_string().map_err(|path| {
        RuleError::Message(format!("{name} tool `{tool}` path is not UTF-8: {path:?}"))
    })?;
    Ok((resolved.toolchain, command))
}

/// Resolve a named toolchain (e.g. `genrule(toolchains = [...])` or
/// `cargo_workspace(native_libs = [...])`) where the toolchain entry itself
/// declares its tools (possibly zero for a pure native library).
pub(crate) fn resolve_named_toolchain(
    ctx: &RuleContext,
    name: &str,
) -> Result<(Toolchain, BTreeMap<String, String>), RuleError> {
    let ws_root = ctx.workspace_root();
    resolve_named_toolchain_inner(
        &ws_root,
        HostPolicy::Configured(ctx.host_toolchains()),
        name,
    )
}

/// Resolve a named toolchain strictly from pinned sources (`ANNEAL_TOOLCHAIN_MANIFEST`
/// or explicit `[toolchains.<name>]` in `anneal.toml`). Never probes ambient host
/// `PATH`, even if `--host-toolchains`, `ANNEAL_HOST_TOOLCHAINS=1`, or
/// `provider = "host"` is configured.
pub(crate) fn resolve_pinned_toolchain(
    ctx: &RuleContext,
    name: &str,
) -> Result<(Toolchain, BTreeMap<String, String>), RuleError> {
    let ws_root = ctx.workspace_root();
    resolve_named_toolchain_inner(&ws_root, HostPolicy::Deny, name)
}

/// Resolve the environment variables a toolchain declares (e.g. `DEVELOPER_DIR`
/// on macOS for `rust`).
pub(crate) fn resolve_toolchain_env(
    ctx: &RuleContext,
    name: &str,
) -> Result<BTreeMap<String, String>, RuleError> {
    let ws_root = ctx.workspace_root();
    resolve_toolchain_env_inner(&ws_root, ctx.host_toolchains(), name)
}

fn resolve_toolchain_inner(
    ws_root: &Path,
    host_flag: bool,
    name: &str,
    tools: &[&str],
    require_on_path: bool,
) -> Result<ResolvedToolchain, RuleError> {
    let mut nix_missing_err = None;
    if let Some(manifest_path) = nix_manifest_env_path() {
        let manifest = load_nix_manifest_cached(&manifest_path)?;
        if manifest.toolchains.contains_key(name) {
            return manifest_toolchain_from_manifest(&manifest, name, tools, require_on_path);
        }
        nix_missing_err = Some(
            manifest_toolchain_from_manifest(&manifest, name, tools, require_on_path)
                .expect_err("missing toolchain yields error"),
        );
    }

    let config_path = ws_root.join("anneal.toml");
    let mut toml_host_fallback = false;
    if config_path.is_file() {
        let cfg = load_anneal_config(&config_path)?;
        toml_host_fallback = cfg.toolchains.provider.as_deref() == Some("host");
        if let Some(entry) = parse_toml_toolchain_entry(&cfg, name)? {
            return materialize_toml_toolchain(ws_root, name, &entry, Some(tools));
        }
        // Zero-Nix Tier 2 ergonomics: if `anneal.toml` declares pinned toolchains
        // without an explicit `[toolchains.posix-runtime]` entry, resolve base
        // POSIX utilities strictly from `/bin` and `/usr/bin`.
        if name == "posix-runtime" && !cfg.toolchains.entries.is_empty() && !toml_host_fallback {
            return system_posix_runtime(tools);
        }
        if let Some(err) = nix_missing_err {
            return Err(err);
        }
        if !toml_host_fallback && !host_flag && !env_host_toolchains_enabled() {
            return Err(RuleError::Message(format!(
                "`anneal.toml` does not declare toolchain `{name}`; add `[toolchains.{name}]` \
                 (e.g. via `anneal toolchain add {name} <version>`) \
                 or set `provider = \"host\"` / pass `--host-toolchains`. Run `anneal toolchain doctor` for setup steps"
            )));
        }
    }

    if let Some(err) = nix_missing_err {
        return Err(err);
    }

    if host_flag || toml_host_fallback || env_host_toolchains_enabled() {
        return probe_host_toolchain(name, tools);
    }

    Err(RuleError::Message(missing_toolchain_manifest_message()))
}

/// Provision a declared toolchain using the same Nix and workspace resolution
/// as build rules. This entry point never probes PATH, even with host opt-in.
pub fn provision_toolchain(
    root: &Path,
    name: &str,
) -> Result<(Toolchain, BTreeMap<String, String>), RuleError> {
    resolve_named_toolchain_inner(root, HostPolicy::Deny, name)
}

enum HostPolicy {
    Deny,
    Configured(bool),
}

fn resolve_named_toolchain_inner(
    ws_root: &Path,
    host: HostPolicy,
    name: &str,
) -> Result<(Toolchain, BTreeMap<String, String>), RuleError> {
    let allow_host = |configured: bool| match host {
        HostPolicy::Deny => false,
        HostPolicy::Configured(flag) => flag || configured || env_host_toolchains_enabled(),
    };
    let mut nix_missing_err = None;
    if let Some(manifest_path) = nix_manifest_env_path() {
        let manifest = load_nix_manifest_cached(&manifest_path)?;
        if let Some(declared) = manifest.toolchains.get(name) {
            let tools: Vec<&str> = declared.tools.keys().map(String::as_str).collect();
            return manifest_toolchain_from_manifest(&manifest, name, &tools, true)
                .map(ResolvedToolchain::into_named);
        }
        nix_missing_err = Some(RuleError::Message(format!(
            "toolchain {name:?} is not declared in `{TOOLCHAIN_MANIFEST_ENV}`; \
             add it to your flake's manifest (e.g. via `mkNativeLibToolchain`) \
             or declare `[toolchains.{name}]` in `anneal.toml`"
        )));
    }

    let config_path = ws_root.join("anneal.toml");
    let mut toml_host_fallback = false;
    if config_path.is_file() {
        let cfg = load_anneal_config(&config_path)?;
        toml_host_fallback = cfg.toolchains.provider.as_deref() == Some("host");
        if let Some(entry) = parse_toml_toolchain_entry(&cfg, name)? {
            return materialize_toml_toolchain(ws_root, name, &entry, None)
                .map(ResolvedToolchain::into_named);
        }
        if let Some(err) = nix_missing_err {
            return Err(err);
        }
        if !allow_host(toml_host_fallback) {
            return Err(RuleError::Message(format!(
                "`anneal.toml` does not declare toolchain `{name}`; add `[toolchains.{name}]` \
                 or set `provider = \"host\"` / pass `--host-toolchains`. Run `anneal toolchain doctor` for setup steps"
            )));
        }
    }

    if let Some(err) = nix_missing_err {
        return Err(err);
    }

    if allow_host(toml_host_fallback) {
        return probe_host_toolchain(name, &[name]).map(ResolvedToolchain::into_named);
    }

    Err(RuleError::Message(missing_toolchain_manifest_message()))
}

fn resolve_toolchain_env_inner(
    ws_root: &Path,
    host_flag: bool,
    name: &str,
) -> Result<BTreeMap<String, String>, RuleError> {
    if let Some(manifest_path) = nix_manifest_env_path() {
        let manifest = load_nix_manifest_cached(&manifest_path)?;
        if let Some(declared) = manifest.toolchains.get(name) {
            return Ok(declared.env.clone());
        }
    }

    let config_path = ws_root.join("anneal.toml");
    let mut toml_host_fallback = false;
    if config_path.is_file() {
        let cfg = load_anneal_config(&config_path)?;
        toml_host_fallback = cfg.toolchains.provider.as_deref() == Some("host");
        if let Some(entry) = parse_toml_toolchain_entry(&cfg, name)? {
            return Ok(resolved_toolchain_env(name, &entry));
        }
    }

    if host_flag || toml_host_fallback || env_host_toolchains_enabled() {
        return Ok(host_toolchain_env(name));
    }

    Err(RuleError::Message(missing_toolchain_manifest_message()))
}

pub(crate) fn missing_toolchain_manifest_message() -> String {
    format!(
        "`{TOOLCHAIN_MANIFEST_ENV}` must be set for first-party toolchain resolution \
         (run under `nix develop` or set it to the Nix-built `.#toolchain-manifest` output), \
         or declare pinned toolchains in `anneal.toml`, \
         or opt in explicitly with `--host-toolchains` / `{HOST_TOOLCHAINS_ENV}=1`. Run `anneal toolchain doctor` for setup steps"
    )
}

pub(crate) fn push_unique(paths: &mut Vec<PathBuf>, path: PathBuf) {
    if !paths.contains(&path) {
        paths.push(path);
    }
}

#[cfg(test)]
mod tests {
    use super::nix::{
        load_nix_manifest_from_env, nix_store_root, ManifestToolchain, ToolchainManifest,
    };
    use super::*;

    fn nix_store_toolchain(name: &str, tools: &[&str]) -> Result<Toolchain, RuleError> {
        if tools.is_empty() {
            return Err(RuleError::Message(format!(
                "{name} toolchain requires at least one tool"
            )));
        }
        let manifest = load_nix_manifest_from_env()?;
        manifest_toolchain_from_manifest(&manifest, name, tools, true).map(|r| r.toolchain)
    }

    #[test]
    fn extracts_store_root_from_resolved_tool_path() {
        assert_eq!(
            nix_store_root(Path::new("/nix/store/abc-rust/bin/cargo")),
            Some(PathBuf::from("/nix/store/abc-rust"))
        );
        assert_eq!(nix_store_root(Path::new("/usr/bin/cargo")), None);
    }

    #[test]
    fn manifest_toolchain_requires_declared_toolchain() {
        let manifest = ToolchainManifest {
            version: 1,
            toolchains: BTreeMap::new(),
        };
        let err =
            manifest_toolchain_from_manifest(&manifest, "rust", &["cargo"], true).unwrap_err();
        assert!(err
            .to_string()
            .contains("toolchain manifest does not declare `rust`"));
    }

    #[test]
    fn toolchain_env_round_trips_and_defaults_empty() {
        let with_env: ToolchainManifest = serde_json::from_str(
            r#"{"version":1,"toolchains":{"rust":{"tools":{},"read_only_roots":[],
               "env":{"DEVELOPER_DIR":"/nix/store/abc-apple-sdk"}}}}"#,
        )
        .unwrap();
        assert_eq!(
            with_env.toolchains["rust"]
                .env
                .get("DEVELOPER_DIR")
                .map(String::as_str),
            Some("/nix/store/abc-apple-sdk")
        );

        let without_env: ToolchainManifest = serde_json::from_str(
            r#"{"version":1,"toolchains":{"nickel":{"tools":{},"read_only_roots":[]}}}"#,
        )
        .unwrap();
        assert!(without_env.toolchains["nickel"].env.is_empty());
    }

    #[test]
    fn tool_less_lib_toolchain_resolves_to_roots_only() {
        let mut toolchains = BTreeMap::new();
        toolchains.insert(
            "zlib".to_owned(),
            ManifestToolchain {
                tools: BTreeMap::new(),
                read_only_roots: vec![PathBuf::from("/nix/store/abc-zlib")],
                env: BTreeMap::new(),
            },
        );
        let manifest = ToolchainManifest {
            version: 1,
            toolchains,
        };
        let tc = manifest_toolchain_from_manifest(&manifest, "zlib", &[], true)
            .unwrap()
            .toolchain;
        assert_eq!(
            tc.read_only_roots().to_vec(),
            vec![PathBuf::from("/nix/store/abc-zlib")]
        );
        assert!(tc.bin_dirs().is_empty());
    }

    #[test]
    fn manifest_toolchain_requires_all_tools() {
        let mut toolchains = BTreeMap::new();
        toolchains.insert(
            "rust".to_owned(),
            ManifestToolchain {
                tools: BTreeMap::new(),
                read_only_roots: vec![PathBuf::from("/nix/store/abc-rust")],
                env: BTreeMap::new(),
            },
        );
        let manifest = ToolchainManifest {
            version: 1,
            toolchains,
        };
        let err =
            manifest_toolchain_from_manifest(&manifest, "rust", &["cargo"], true).unwrap_err();
        assert!(err
            .to_string()
            .contains("rust toolchain manifest does not declare required tool `cargo`"));
    }

    #[test]
    fn missing_toolchain_manifest_message_requires_env() {
        let message = missing_toolchain_manifest_message();
        assert!(message.contains("`ANNEAL_TOOLCHAIN_MANIFEST` must be set"));
        assert!(message.contains("nix develop"));
        assert!(message.contains("anneal.toml"));
        assert!(message.contains("--host-toolchains"));
    }

    #[test]
    fn toolchain_resolution_requires_manifest_env_when_absent() {
        if std::env::var_os(TOOLCHAIN_MANIFEST_ENV).is_some() {
            return;
        }
        let err = nix_store_toolchain("posix-runtime", &["sh"]).unwrap_err();
        assert!(err
            .to_string()
            .contains("`ANNEAL_TOOLCHAIN_MANIFEST` must be set"));
    }

    #[test]
    fn nix_manifest_runtime_resolves_from_env_when_present() {
        if std::env::var_os(TOOLCHAIN_MANIFEST_ENV).is_none() {
            return;
        }
        let toolchain = nix_store_toolchain("posix-runtime", &["sh", "cat"]).unwrap();
        assert_eq!(toolchain.name(), "posix-runtime");
        assert!(toolchain.identity().contains("sh=/nix/store/"));
        assert!(toolchain
            .read_only_roots()
            .iter()
            .all(|root| nix_store_root(root).as_deref() == Some(root.as_path())));
    }

    #[test]
    fn direct_manifest_lookup_does_not_require_a_sibling_named_after_the_key() {
        if nix_manifest_env_path().is_none() {
            return;
        }
        let original = load_nix_manifest_from_env().unwrap();
        let runtime = &original.toolchains["posix-runtime"];
        let shell = &runtime.tools["sh"];
        let manifest = ToolchainManifest {
            version: 1,
            toolchains: BTreeMap::from([(
                "runtime".into(),
                ManifestToolchain {
                    tools: BTreeMap::from([("shell-alias".into(), shell.clone())]),
                    read_only_roots: runtime.read_only_roots.clone(),
                    env: BTreeMap::new(),
                },
            )]),
        };
        let resolve = |on_path| {
            manifest_toolchain_from_manifest(&manifest, "runtime", &["shell-alias"], on_path)
        };
        assert_eq!(&resolve(false).unwrap().executables["shell-alias"], shell);
        assert!(resolve(true)
            .unwrap_err()
            .to_string()
            .contains("no executable named"));
    }

    #[test]
    fn system_posix_runtime_is_not_host_probed_and_finds_sh() {
        let result = system_posix_runtime(&["sh", "cat"]);
        if !["/bin/sh", "/usr/bin/sh"]
            .iter()
            .any(|p| Path::new(p).is_file())
        {
            assert!(result
                .err()
                .unwrap()
                .to_string()
                .contains("could not find `sh`"));
            return;
        }
        let tc = result.unwrap().toolchain;
        assert!(!tc.is_host_probed());
        assert!(tc.identity().starts_with("sys-posix:"));
        assert!(!tc.bin_dirs().is_empty());
    }

    #[test]
    fn host_probed_toolchain_marks_is_host_probed() {
        let (tc, _) = probe_host_toolchain("git", &["git"]).unwrap().into_named();
        assert!(
            tc.is_host_probed(),
            "host toolchain must mark is_host_probed"
        );
        assert!(!tc.bin_dirs().is_empty());
    }
}
