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

mod host;
mod nix;
mod toml_archive;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anneal_action::Toolchain;

use crate::context::RuleContext;
use crate::rule::RuleError;

use self::host::{
    env_host_toolchains_enabled, host_toolchain_env, probe_host_toolchain, HOST_TOOLCHAINS_ENV,
};
use self::nix::{
    load_nix_manifest_cached, manifest_toolchain_from_manifest, nix_manifest_env_path,
    TOOLCHAIN_MANIFEST_ENV,
};
use self::toml_archive::{
    apply_platform_override, load_anneal_config, materialize_toml_toolchain,
    parse_toml_toolchain_entry,
};

const POSIX_RUNTIME_TOOLS: &[&str] = &[
    // `gzip` is not invoked directly by any rule script, but GNU tar's
    // `z` flag execs it from PATH (the §FOD vendor assembly).
    "sh", "cat", "chmod", "cp", "curl", "grep", "gzip", "head", "mkdir", "sed", "tar",
];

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
    resolve_toolchain_inner(&ws_root, ctx.host_toolchains(), name, tools)
}

/// Resolve a named toolchain (e.g. `genrule(toolchains = [...])` or
/// `cargo_workspace(native_libs = [...])`) where the toolchain entry itself
/// declares its tools (possibly zero for a pure native library).
pub(crate) fn resolve_named_toolchain(
    ctx: &RuleContext,
    name: &str,
) -> Result<(Toolchain, BTreeMap<String, String>), RuleError> {
    let ws_root = ctx.workspace_root();
    resolve_named_toolchain_inner(&ws_root, ctx.host_toolchains(), name)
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
) -> Result<Toolchain, RuleError> {
    let mut nix_missing_err = None;
    if let Some(manifest_path) = nix_manifest_env_path() {
        let manifest = load_nix_manifest_cached(&manifest_path)?;
        if manifest.toolchains.contains_key(name) {
            return manifest_toolchain_from_manifest(&manifest, name, tools);
        }
        nix_missing_err = Some(
            manifest_toolchain_from_manifest(&manifest, name, tools)
                .expect_err("missing toolchain yields error"),
        );
    }

    let config_path = ws_root.join("anneal.toml");
    let mut toml_host_fallback = false;
    if config_path.is_file() {
        let cfg = load_anneal_config(&config_path)?;
        toml_host_fallback = cfg.toolchains.provider.as_deref() == Some("host");
        if let Some(entry) = parse_toml_toolchain_entry(&cfg, name)? {
            let (tc, _) = materialize_toml_toolchain(ws_root, name, &entry, Some(tools))?;
            return Ok(tc);
        }
        if let Some(err) = nix_missing_err {
            return Err(err);
        }
        if !toml_host_fallback && !host_flag && !env_host_toolchains_enabled() {
            return Err(RuleError::Message(format!(
                "`anneal.toml` does not declare toolchain `{name}`; add `[toolchains.{name}]` \
                 or set `provider = \"host\"` / pass `--host-toolchains`"
            )));
        }
    }

    if let Some(err) = nix_missing_err {
        return Err(err);
    }

    if host_flag || toml_host_fallback || env_host_toolchains_enabled() {
        return probe_host_toolchain(name, tools).map(|(tc, _)| tc);
    }

    Err(RuleError::Message(missing_toolchain_manifest_message()))
}

fn resolve_named_toolchain_inner(
    ws_root: &Path,
    host_flag: bool,
    name: &str,
) -> Result<(Toolchain, BTreeMap<String, String>), RuleError> {
    let mut nix_missing_err = None;
    if let Some(manifest_path) = nix_manifest_env_path() {
        let manifest = load_nix_manifest_cached(&manifest_path)?;
        if let Some(declared) = manifest.toolchains.get(name) {
            let tools: Vec<&str> = declared.tools.keys().map(String::as_str).collect();
            let tc = manifest_toolchain_from_manifest(&manifest, name, &tools)?;
            return Ok((tc, declared.env.clone()));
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
            return materialize_toml_toolchain(ws_root, name, &entry, None);
        }
        if let Some(err) = nix_missing_err {
            return Err(err);
        }
        if !toml_host_fallback && !host_flag && !env_host_toolchains_enabled() {
            return Err(RuleError::Message(format!(
                "`anneal.toml` does not declare toolchain `{name}`; add `[toolchains.{name}]` \
                 or set `provider = \"host\"` / pass `--host-toolchains`"
            )));
        }
    }

    if let Some(err) = nix_missing_err {
        return Err(err);
    }

    if host_flag || toml_host_fallback || env_host_toolchains_enabled() {
        return probe_host_toolchain(name, &[name]);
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
            let resolved = apply_platform_override(&entry);
            return Ok(resolved.env);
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
         or opt in explicitly with `--host-toolchains` / `{HOST_TOOLCHAINS_ENV}=1`"
    )
}

pub(crate) fn push_unique(paths: &mut Vec<PathBuf>, path: PathBuf) {
    if !paths.contains(&path) {
        paths.push(path);
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::process::Command;

    use anneal_core::Digest;

    use super::nix::{
        load_nix_manifest_from_env, nix_store_root, ManifestToolchain, ToolchainManifest,
    };
    use super::toml_archive::TomlToolchainEntry;
    use super::*;

    fn nix_store_toolchain(name: &str, tools: &[&str]) -> Result<Toolchain, RuleError> {
        if tools.is_empty() {
            return Err(RuleError::Message(format!(
                "{name} toolchain requires at least one tool"
            )));
        }
        let manifest = load_nix_manifest_from_env()?;
        manifest_toolchain_from_manifest(&manifest, name, tools)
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
        let err = manifest_toolchain_from_manifest(&manifest, "rust", &["cargo"]).unwrap_err();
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
        let tc = manifest_toolchain_from_manifest(&manifest, "zlib", &[]).unwrap();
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
        let err = manifest_toolchain_from_manifest(&manifest, "rust", &["cargo"]).unwrap_err();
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
    fn anneal_toml_resolves_pinned_archive_and_rejects_hash_mismatch() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        let src = tempfile::tempdir().unwrap();
        let tool_dir = src.path().join("mytool-1.0/bin");
        fs::create_dir_all(&tool_dir).unwrap();
        let tool_bin = tool_dir.join("mytool");
        fs::write(&tool_bin, b"#!/bin/sh\necho ok\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tool_bin, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let tarball = src.path().join("mytool.tar.gz");
        assert!(Command::new("tar")
            .args(["-czf"])
            .arg(&tarball)
            .args(["-C"])
            .arg(src.path())
            .arg("mytool-1.0")
            .status()
            .unwrap()
            .success());
        let bytes = fs::read(&tarball).unwrap();
        let good_digest = Digest::of(&bytes);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let serve_bytes = bytes.clone();
        let handle = std::thread::spawn(move || {
            for _ in 0..2 {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut line = String::new();
                    let _ = reader.read_line(&mut line);
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        serve_bytes.len()
                    );
                    let _ = stream.write_all(hdr.as_bytes());
                    let _ = stream.write_all(&serve_bytes);
                    let _ = stream.flush();
                }
            }
        });

        let ws = tempfile::tempdir().unwrap();
        let bad_entry = TomlToolchainEntry {
            url: Some(format!("http://{addr}/mytool.tar.gz")),
            sha256: Some(Digest::of(b"wrong").to_hex()),
            strip_prefix: Some("mytool-1.0".to_owned()),
            tools: BTreeMap::from([("mytool".to_owned(), PathBuf::from("bin/mytool"))]),
            ..TomlToolchainEntry::default()
        };
        let err = materialize_toml_toolchain(ws.path(), "mytool", &bad_entry, None).unwrap_err();
        assert!(err.to_string().contains("SHA-256 mismatch"), "{err}");

        let good_entry = TomlToolchainEntry {
            url: Some(format!("http://{addr}/mytool.tar.gz")),
            sha256: Some(good_digest.to_hex()),
            strip_prefix: Some("mytool-1.0".to_owned()),
            tools: BTreeMap::from([("mytool".to_owned(), PathBuf::from("bin/mytool"))]),
            env: BTreeMap::from([("MYTOOL_FLAG".to_owned(), "1".to_owned())]),
            ..TomlToolchainEntry::default()
        };
        let (tc, env) = materialize_toml_toolchain(ws.path(), "mytool", &good_entry, None).unwrap();
        assert!(!tc.is_host_probed());
        assert!(tc
            .identity()
            .starts_with(&format!("archive:{}", good_digest.to_hex())));
        assert_eq!(env.get("MYTOOL_FLAG").map(String::as_str), Some("1"));
        assert!(ws
            .path()
            .join(".anneal/local/toolchains")
            .join(good_digest.to_hex())
            .join("bin/mytool")
            .is_file());

        let _ = handle.join();
    }

    #[test]
    fn host_probed_toolchain_marks_is_host_probed() {
        let (tc, _) = probe_host_toolchain("posix-runtime", &["sh"]).unwrap();
        assert!(
            tc.is_host_probed(),
            "host toolchain must mark is_host_probed"
        );
        assert!(!tc.bin_dirs().is_empty());
    }
}
