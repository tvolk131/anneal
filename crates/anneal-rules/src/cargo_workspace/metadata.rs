//! Cargo workspace crate and target discovery: authoritative `cargo metadata
//! --no-deps` via `QuerySpec` when an executor is wired, with a query-free
//! `Cargo.toml` fallback for executor-less analysis.

use std::collections::BTreeSet;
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
    pub(super) testable: bool,
}

/// One member crate in a Cargo workspace: its package name and what testable
/// / buildable targets it defines.
pub(super) struct CrateInfo {
    pub(super) name: String,
    /// The library's rustc output stem (`-` → `_`, producing `lib<stem>.rlib`),
    /// or `None` for bin-only and proc-macro crates.
    pub(super) rlib_name: Option<String>,
    pub(super) has_lib_unit_tests: bool,
    pub(super) has_lib_doctests: bool,
    pub(super) bins: Vec<BinTarget>,
    /// Integration test target names (`tests/*.rs` / `[[test]]`), sorted.
    pub(super) integration_tests: Vec<String>,
}

/// Enumerate workspace member crates and their targets.
pub(super) fn workspace_crates(
    ctx: &RuleContext,
    toolchain: &Toolchain,
    sources: &[Artifact],
) -> Result<Vec<CrateInfo>, RuleError> {
    if ctx.has_executor() {
        workspace_crates_from_metadata(ctx, toolchain, sources)
    } else {
        workspace_crates_from_manifests(ctx)
    }
}

#[derive(Deserialize)]
struct CargoMetadata {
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
    #[serde(default = "default_true")]
    test: bool,
    #[serde(default)]
    doctest: bool,
}

fn default_true() -> bool {
    true
}

/// Ask `cargo metadata --no-deps --format-version 1 --offline` for the exact
/// workspace structure inside a sealed, cached [`QuerySpec`].
fn workspace_crates_from_metadata(
    ctx: &RuleContext,
    toolchain: &Toolchain,
    sources: &[Artifact],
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
    parse_cargo_metadata(&stdout)
}

fn parse_cargo_metadata(stdout: &[u8]) -> Result<Vec<CrateInfo>, RuleError> {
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
        let mut has_lib_unit_tests = false;
        let mut has_lib_doctests = false;
        let mut bins = Vec::new();
        let mut integration_tests = Vec::new();

        for target in pkg.targets {
            if target.kind.iter().any(|k| k == "lib" || k == "rlib") {
                rlib_name = Some(target.name.replace('-', "_"));
                has_lib_unit_tests = target.test;
                has_lib_doctests = target.doctest;
            }
            if target.kind.iter().any(|k| k == "bin") {
                bins.push(BinTarget {
                    name: target.name.clone(),
                    testable: target.test,
                });
            }
            if target.kind.iter().any(|k| k == "test") && target.test {
                integration_tests.push(target.name);
            }
        }
        bins.sort_by(|a, b| a.name.cmp(&b.name));
        integration_tests.sort();
        integration_tests.dedup();
        crates.push(CrateInfo {
            name: pkg.name,
            rlib_name,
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
fn workspace_crates_from_manifests(ctx: &RuleContext) -> Result<Vec<CrateInfo>, RuleError> {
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
            let has_normal_lib = !is_proc_macro && ctx.package_file_exists(&dir.join(&lib_path));
            let rlib_name = has_normal_lib.then(|| {
                lib_table
                    .and_then(|l| l.get("name"))
                    .and_then(toml::Value::as_str)
                    .unwrap_or(name)
                    .replace('-', "_")
            });
            let has_lib_unit_tests = has_normal_lib
                && lib_table
                    .and_then(|l| l.get("test"))
                    .and_then(toml::Value::as_bool)
                    .unwrap_or(true);
            let has_lib_doctests = has_normal_lib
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
                        if let Some(p) = b.get("path").and_then(toml::Value::as_str) {
                            claimed_paths.insert(PathBuf::from(p));
                        }
                        if seen_bins.insert(bin_name.to_owned()) {
                            bins.push(BinTarget {
                                name: bin_name.to_owned(),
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
            if let Some(explicit_tests) = parsed.get("test").and_then(|t| t.as_array()) {
                for t in explicit_tests {
                    if let Some(test_name) = t.get("name").and_then(toml::Value::as_str) {
                        if seen_tests.insert(test_name.to_owned()) {
                            integration_tests.push(test_name.to_owned());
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
                    if entry.extension().and_then(|e| e.to_str()) == Some("rs") {
                        if let Some(stem) = entry.file_stem().and_then(|s| s.to_str()) {
                            if seen_tests.insert(stem.to_owned()) {
                                integration_tests.push(stem.to_owned());
                            }
                        }
                    } else if ctx.package_file_exists(&entry.join("main.rs")) {
                        if let Some(name) = entry.file_name().and_then(|s| s.to_str()) {
                            if seen_tests.insert(name.to_owned()) {
                                integration_tests.push(name.to_owned());
                            }
                        }
                    }
                }
            }
            integration_tests.sort();

            crates.push(CrateInfo {
                name: name.to_owned(),
                rlib_name,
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
