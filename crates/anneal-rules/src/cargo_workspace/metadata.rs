//! Cargo workspace crate and target discovery: authoritative `cargo metadata
//! --no-deps` via `QuerySpec` when an executor is wired, with a query-free
//! `Cargo.toml` fallback for executor-less analysis.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anneal_action::{QuerySpec, Toolchain};
use anneal_core::Digest;
use serde::Deserialize;

use crate::context::RuleContext;
use crate::providers::{Artifact, ArtifactSource};
use crate::rule::RuleError;

/// One binary target in a workspace member package.
pub(super) struct BinTarget {
    pub(super) name: String,
    /// Workspace-relative source path (forward-slash normalized), used to
    /// disambiguate targets in `cargo test --message-format=json`.
    pub(super) src_rel: String,
    pub(super) testable: bool,
}

/// One integration test target (`tests/*.rs` / `[[test]]`) in a workspace member package.
pub(super) struct IntegrationTestTarget {
    pub(super) name: String,
    pub(super) testable: bool,
    pub(super) required_features: Vec<String>,
}

/// One member crate in a Cargo workspace: its package name and what testable
/// / buildable targets it defines.
pub(super) struct CrateInfo {
    pub(super) name: String,
    /// The library's rustc output stem (`-` → `_`, producing `lib<stem>.rlib`),
    /// or `None` when the crate has no `lib`/`rlib` target (e.g. bin-only,
    /// `cdylib`-only, or `proc-macro`).
    pub(super) rlib_name: Option<String>,
    /// Additional library artifact filenames Cargo writes directly into
    /// `target/<profile>/` (`cdylib`, `dylib`, `staticlib`), sorted & deduped.
    pub(super) extra_lib_files: Vec<String>,
    /// Exact Cargo target name for the testable library target (used for
    /// matching `"target":{"name":...}` in `--message-format=json`).
    pub(super) lib_target_name: Option<String>,
    /// Workspace-relative source path of the library target (forward-slash
    /// normalized), e.g. `crates/foo/src/lib.rs`.
    pub(super) lib_src_rel: Option<String>,
    pub(super) is_proc_macro: bool,
    pub(super) has_lib_unit_tests: bool,
    pub(super) has_lib_doctests: bool,
    pub(super) bins: Vec<BinTarget>,
    /// Integration test targets (`tests/*.rs` / `[[test]]`), sorted by name.
    pub(super) integration_tests: Vec<IntegrationTestTarget>,
}

/// Enumerate workspace member crates and their targets.
pub(super) fn workspace_crates(
    ctx: &RuleContext,
    toolchain: &Toolchain,
    toolchain_env: &BTreeMap<String, String>,
    sources: &[Artifact],
) -> Result<Vec<CrateInfo>, RuleError> {
    let target_triple = ctx.config().platform().target_triple();
    if ctx.has_executor() {
        workspace_crates_from_metadata(ctx, toolchain, toolchain_env, sources, target_triple)
    } else {
        workspace_crates_from_manifests(ctx, target_triple)
    }
}

#[derive(Deserialize)]
struct CargoMetadata {
    workspace_root: String,
    workspace_members: Vec<String>,
    packages: Vec<MetadataPackage>,
}

#[derive(Deserialize)]
struct MetadataPackage {
    id: String,
    name: String,
    targets: Vec<MetadataTarget>,
}

#[derive(Deserialize)]
struct MetadataTarget {
    name: String,
    kind: Vec<String>,
    #[serde(default)]
    src_path: String,
    #[serde(default = "default_true")]
    test: bool,
    #[serde(default)]
    doctest: bool,
    #[serde(default, rename = "required-features")]
    required_features: Vec<String>,
}

fn default_true() -> bool {
    true
}

/// Shared library artifact filename for `cdylib` / `dylib` on `target_triple`.
fn dylib_filename(stem: &str, target_triple: &str) -> String {
    if target_triple.contains("apple")
        || target_triple.contains("darwin")
        || (target_triple == "host" && cfg!(target_os = "macos"))
    {
        format!("lib{stem}.dylib")
    } else if target_triple.contains("windows")
        || (target_triple == "host" && cfg!(target_os = "windows"))
    {
        format!("{stem}.dll")
    } else {
        format!("lib{stem}.so")
    }
}

/// Static library artifact filename for `staticlib` on `target_triple`.
fn staticlib_filename(stem: &str, target_triple: &str) -> String {
    if target_triple.contains("windows-msvc")
        || (target_triple == "host" && cfg!(all(target_os = "windows", target_env = "msvc")))
    {
        format!("{stem}.lib")
    } else {
        format!("lib{stem}.a")
    }
}

fn normalize_rel_path(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "/")
        .trim_start_matches("./")
        .to_owned()
}

fn strip_workspace_root(workspace_root: &str, src_path: &str) -> String {
    let root = Path::new(workspace_root);
    let src = Path::new(src_path);
    match src.strip_prefix(root) {
        Ok(rel) => normalize_rel_path(rel),
        Err(_) => normalize_rel_path(src),
    }
}

/// Ask `cargo metadata --no-deps --format-version 1 --offline` for the exact
/// workspace structure inside a sealed, cached [`QuerySpec`].
fn workspace_crates_from_metadata(
    ctx: &RuleContext,
    toolchain: &Toolchain,
    toolchain_env: &BTreeMap<String, String>,
    sources: &[Artifact],
    target_triple: &str,
) -> Result<Vec<CrateInfo>, RuleError> {
    let mut builder = QuerySpec::builder(
        format!("cargo_workspace metadata {}", ctx.label()),
        vec![
            "cargo".to_owned(),
            "metadata".to_owned(),
            "--no-deps".to_owned(),
            "--format-version".to_owned(),
            "1".to_owned(),
            "--offline".to_owned(),
        ],
    )
    .toolchain(toolchain.clone())
    .env("CARGO_TERM_COLOR", "never")
    .timeout_ms(120_000);
    for (k, v) in toolchain_env {
        if matches!(k.as_str(), "RUSTUP_HOME" | "RUSTUP_TOOLCHAIN") {
            builder = builder.env(k, v);
        }
    }

    let mut empty_digest: Option<Digest> = None;
    for artifact in sources {
        let ArtifactSource::Source(digest) = &artifact.source else {
            continue;
        };
        if matches!(
            artifact
                .path
                .components()
                .next()
                .and_then(|c| c.as_os_str().to_str()),
            Some("vendor" | ".cargo")
        ) {
            continue;
        }
        let ext = artifact.path.extension().and_then(|e| e.to_str());
        let input_digest = match ext {
            Some("toml") => *digest,
            Some("rs") => match empty_digest {
                Some(d) => d,
                None => {
                    let d = ctx.put_bytes(b"")?;
                    empty_digest = Some(d);
                    d
                }
            },
            _ => continue,
        };
        let name = artifact.path.to_string_lossy().into_owned();
        builder = builder.input(name, artifact.path.clone(), input_digest);
    }

    let spec = builder.build()?;
    let stdout = ctx.query(&spec)?;
    parse_cargo_metadata(&stdout, target_triple)
}

fn parse_cargo_metadata(stdout: &[u8], target_triple: &str) -> Result<Vec<CrateInfo>, RuleError> {
    let metadata: CargoMetadata = serde_json::from_slice(stdout)
        .map_err(|e| RuleError::Message(format!("parsing cargo metadata JSON: {e}")))?;
    let members: BTreeSet<&str> = metadata
        .workspace_members
        .iter()
        .map(String::as_str)
        .collect();

    let mut crates = Vec::new();
    for pkg in metadata.packages {
        if !members.contains(pkg.id.as_str()) {
            continue;
        }
        let mut rlib_name = None;
        let mut extra_libs = BTreeSet::new();
        let mut lib_target_name = None;
        let mut lib_src_rel = None;
        let mut proc_macro_lib = false;
        let mut has_lib_unit_tests = false;
        let mut has_lib_doctests = false;
        let mut bins = Vec::new();
        let mut integration_tests = Vec::new();

        for target in pkg.targets {
            let is_rlib = target.kind.iter().any(|k| k == "lib" || k == "rlib");
            let is_cdylib_or_dylib = target.kind.iter().any(|k| k == "cdylib" || k == "dylib");
            let is_staticlib = target.kind.iter().any(|k| k == "staticlib");
            let is_proc_macro = target.kind.iter().any(|k| k == "proc-macro");
            let is_any_lib = is_rlib || is_cdylib_or_dylib || is_staticlib || is_proc_macro;

            if is_any_lib {
                let stem = target.name.replace('-', "_");
                if is_rlib {
                    rlib_name = Some(stem.clone());
                }
                if is_cdylib_or_dylib {
                    extra_libs.insert(dylib_filename(&stem, target_triple));
                }
                if is_staticlib {
                    extra_libs.insert(staticlib_filename(&stem, target_triple));
                }
                // Non-proc-macro libraries (including cdylib/staticlib) can have unit tests;
                // proc-macro crates can also have unit tests under `--lib`.
                lib_target_name = Some(target.name.clone());
                lib_src_rel = Some(strip_workspace_root(
                    &metadata.workspace_root,
                    &target.src_path,
                ));
                proc_macro_lib = is_proc_macro;
                has_lib_unit_tests = target.test;
                has_lib_doctests = target.doctest && !is_proc_macro && is_rlib;
            }
            if target.kind.iter().any(|k| k == "bin") {
                bins.push(BinTarget {
                    name: target.name.clone(),
                    src_rel: strip_workspace_root(&metadata.workspace_root, &target.src_path),
                    testable: target.test,
                });
            }
            if target.kind.iter().any(|k| k == "test") {
                integration_tests.push(IntegrationTestTarget {
                    name: target.name,
                    testable: target.test,
                    required_features: target.required_features,
                });
            }
        }
        bins.sort_by(|a, b| a.name.cmp(&b.name));
        integration_tests.sort_by(|a, b| a.name.cmp(&b.name));
        integration_tests.dedup_by(|a, b| a.name == b.name);
        crates.push(CrateInfo {
            name: pkg.name,
            rlib_name,
            extra_lib_files: extra_libs.into_iter().collect(),
            lib_target_name,
            lib_src_rel,
            is_proc_macro: proc_macro_lib,
            has_lib_unit_tests,
            has_lib_doctests,
            bins,
            integration_tests,
        });
    }
    crates.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(crates)
}

/// Query-free fallback: enumerate workspace member crates by hand-parsing `Cargo.toml`s.
fn workspace_crates_from_manifests(
    ctx: &RuleContext,
    target_triple: &str,
) -> Result<Vec<CrateInfo>, RuleError> {
    let root: toml::Value = ctx
        .read_package_file(Path::new("Cargo.toml"))?
        .parse()
        .map_err(|e| RuleError::Message(format!("parsing Cargo.toml: {e}")))?;

    let workspace = root.get("workspace");
    let exclude: Vec<PathBuf> = workspace
        .and_then(|w| w.get("exclude"))
        .and_then(|e| e.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .map(PathBuf::from)
                .collect()
        })
        .unwrap_or_default();

    let mut dirs: Vec<PathBuf> = vec![PathBuf::new()];
    if let Some(members) = workspace
        .and_then(|w| w.get("members"))
        .and_then(|m| m.as_array())
    {
        for member in members.iter().filter_map(|m| m.as_str()) {
            let glob_prefix = if member == "*" {
                Some("")
            } else {
                member.strip_suffix("/*")
            };
            match glob_prefix {
                Some(prefix) => {
                    for entry in ctx.list_dir(Path::new(prefix))? {
                        if ctx.package_file_exists(&entry.join("Cargo.toml")) {
                            dirs.push(entry);
                        }
                    }
                }
                None if member.contains('*') => continue,
                None => dirs.push(PathBuf::from(member)),
            }
        }
    }
    dirs.retain(|d| !exclude.contains(d));

    let mut crates = Vec::new();
    for dir in dirs {
        let manifest = dir.join("Cargo.toml");
        if !ctx.package_file_exists(&manifest) {
            continue;
        }
        let parsed: toml::Value = ctx
            .read_package_file(&manifest)?
            .parse()
            .map_err(|e| RuleError::Message(format!("parsing {}: {e}", manifest.display())))?;
        if let Some(name) = parsed
            .get("package")
            .and_then(|p| p.get("name"))
            .and_then(|n| n.as_str())
        {
            let lib_table = parsed.get("lib");
            let is_proc_macro = lib_table
                .and_then(|l| l.get("proc-macro"))
                .and_then(toml::Value::as_bool)
                .unwrap_or(false);
            let lib_path = lib_table
                .and_then(|l| l.get("path"))
                .and_then(toml::Value::as_str)
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("src/lib.rs"));
            let has_lib_file = ctx.package_file_exists(&dir.join(&lib_path));

            let crate_types: Vec<&str> = lib_table
                .and_then(|l| l.get("crate-type"))
                .and_then(|c| c.as_array())
                .map(|arr| arr.iter().filter_map(toml::Value::as_str).collect())
                .unwrap_or_default();

            let is_proc_macro = is_proc_macro || crate_types.contains(&"proc-macro");
            let is_rlib = has_lib_file
                && !is_proc_macro
                && (crate_types.is_empty()
                    || crate_types.iter().any(|t| *t == "lib" || *t == "rlib"));
            let is_cdylib_or_dylib = has_lib_file
                && !is_proc_macro
                && crate_types.iter().any(|t| *t == "cdylib" || *t == "dylib");
            let is_staticlib = has_lib_file && !is_proc_macro && crate_types.contains(&"staticlib");

            let raw_lib_name = lib_table
                .and_then(|l| l.get("name"))
                .and_then(toml::Value::as_str)
                .unwrap_or(name)
                .replace('-', "_");

            let rlib_name = is_rlib.then(|| raw_lib_name.clone());
            let mut extra_libs = BTreeSet::new();
            if is_cdylib_or_dylib {
                extra_libs.insert(dylib_filename(&raw_lib_name, target_triple));
            }
            if is_staticlib {
                extra_libs.insert(staticlib_filename(&raw_lib_name, target_triple));
            }
            let lib_target_name = has_lib_file.then_some(raw_lib_name);
            let lib_src_rel = has_lib_file.then(|| normalize_rel_path(&dir.join(&lib_path)));

            let has_lib_unit_tests = has_lib_file
                && lib_table
                    .and_then(|l| l.get("test"))
                    .and_then(toml::Value::as_bool)
                    .unwrap_or(true);
            let has_lib_doctests = is_rlib
                && lib_table
                    .and_then(|l| l.get("doctest"))
                    .and_then(toml::Value::as_bool)
                    .unwrap_or(true);

            let mut bins = Vec::new();
            let mut seen_bins = BTreeSet::new();
            let mut claimed_paths = BTreeSet::new();
            if let Some(explicit_bins) = parsed.get("bin").and_then(|b| b.as_array()) {
                for b in explicit_bins {
                    if let Some(bin_name) = b.get("name").and_then(toml::Value::as_str) {
                        let testable = b.get("test").and_then(toml::Value::as_bool).unwrap_or(true);
                        let rel_in_crate = b
                            .get("path")
                            .and_then(toml::Value::as_str)
                            .map(PathBuf::from)
                            .unwrap_or_else(|| PathBuf::from(format!("src/bin/{bin_name}.rs")));
                        claimed_paths.insert(rel_in_crate.clone());
                        if seen_bins.insert(bin_name.to_owned()) {
                            bins.push(BinTarget {
                                name: bin_name.to_owned(),
                                src_rel: normalize_rel_path(&dir.join(&rel_in_crate)),
                                testable,
                            });
                        }
                    }
                }
            }
            let autobins = parsed
                .get("package")
                .and_then(|p| p.get("autobins"))
                .and_then(toml::Value::as_bool)
                .unwrap_or(true);
            if autobins {
                if ctx.package_file_exists(&dir.join("src/main.rs"))
                    && !claimed_paths.contains(Path::new("src/main.rs"))
                    && seen_bins.insert(name.to_owned())
                {
                    bins.push(BinTarget {
                        name: name.to_owned(),
                        src_rel: normalize_rel_path(&dir.join("src/main.rs")),
                        testable: true,
                    });
                }
                for entry in ctx.list_dir(&dir.join("src/bin"))? {
                    let rel_to_crate = entry.strip_prefix(&dir).unwrap_or(&entry);
                    if entry.extension().and_then(|e| e.to_str()) == Some("rs")
                        && !claimed_paths.contains(rel_to_crate)
                    {
                        if let Some(stem) = entry.file_stem().and_then(|s| s.to_str()) {
                            if seen_bins.insert(stem.to_owned()) {
                                bins.push(BinTarget {
                                    name: stem.to_owned(),
                                    src_rel: normalize_rel_path(&entry),
                                    testable: true,
                                });
                            }
                        }
                    }
                }
            }
            bins.sort_by(|a, b| a.name.cmp(&b.name));

            let mut integration_tests = Vec::new();
            let mut seen_tests = BTreeSet::new();
            let mut claimed_test_paths = BTreeSet::new();
            if let Some(explicit_tests) = parsed.get("test").and_then(|t| t.as_array()) {
                for t in explicit_tests {
                    if let Some(test_name) = t.get("name").and_then(toml::Value::as_str) {
                        let testable = t.get("test").and_then(toml::Value::as_bool).unwrap_or(true);
                        let required_features = t
                            .get("required-features")
                            .and_then(toml::Value::as_array)
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(toml::Value::as_str)
                                    .map(str::to_owned)
                                    .collect()
                            })
                            .unwrap_or_default();
                        if let Some(path) = t.get("path").and_then(toml::Value::as_str) {
                            claimed_test_paths.insert(PathBuf::from(path));
                        } else {
                            claimed_test_paths
                                .insert(PathBuf::from(format!("tests/{test_name}.rs")));
                            claimed_test_paths
                                .insert(PathBuf::from(format!("tests/{test_name}/main.rs")));
                        }
                        if seen_tests.insert(test_name.to_owned()) {
                            integration_tests.push(IntegrationTestTarget {
                                name: test_name.to_owned(),
                                testable,
                                required_features,
                            });
                        }
                    }
                }
            }
            let autotests = parsed
                .get("package")
                .and_then(|p| p.get("autotests"))
                .and_then(toml::Value::as_bool)
                .unwrap_or(true);
            if autotests {
                for entry in ctx.list_dir(&dir.join("tests"))? {
                    let rel_to_crate = entry.strip_prefix(&dir).unwrap_or(&entry);
                    if entry.extension().and_then(|e| e.to_str()) == Some("rs")
                        && !claimed_test_paths.contains(rel_to_crate)
                    {
                        if let Some(stem) = entry.file_stem().and_then(|s| s.to_str()) {
                            if seen_tests.insert(stem.to_owned()) {
                                integration_tests.push(IntegrationTestTarget {
                                    name: stem.to_owned(),
                                    testable: true,
                                    required_features: Vec::new(),
                                });
                            }
                        }
                    } else if ctx.package_file_exists(&entry.join("main.rs"))
                        && !claimed_test_paths.contains(&rel_to_crate.join("main.rs"))
                    {
                        if let Some(name) = entry.file_name().and_then(|s| s.to_str()) {
                            if seen_tests.insert(name.to_owned()) {
                                integration_tests.push(IntegrationTestTarget {
                                    name: name.to_owned(),
                                    testable: true,
                                    required_features: Vec::new(),
                                });
                            }
                        }
                    }
                }
            }
            integration_tests.sort_by(|a, b| a.name.cmp(&b.name));

            crates.push(CrateInfo {
                name: name.to_owned(),
                rlib_name,
                extra_lib_files: extra_libs.into_iter().collect(),
                lib_target_name,
                lib_src_rel,
                is_proc_macro,
                has_lib_unit_tests,
                has_lib_doctests,
                bins,
                integration_tests,
            });
        }
    }
    crates.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(crates)
}
