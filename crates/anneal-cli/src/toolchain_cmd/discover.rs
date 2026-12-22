// Read-only repository auto-discovery of required toolchains and version pins.
//
// Inspects declared `BUILD` / `BUILD.anneal` targets (when present), native
// project manifests, and standard repository version-pin files without
// executing project scripts, following symlinks, or making network requests.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anneal_rules::builtin_rules;
use serde::Serialize;

const MAX_SCAN_DEPTH: usize = 2;
const MAX_SCAN_DIRS: usize = 256;
const MAX_READ_BYTES: u64 = 1024 * 1024;

const SKIP_DIRS: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    ".anneal",
    ".anneal-python",
    ".anneal-pnpm-seed",
    ".pnpm-store",
    "target",
    "node_modules",
    "vendor",
    ".venv",
    "venv",
    "__pycache__",
    "dist",
    "build",
    "out",
];

/// Source category for a required toolchain requirement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RequirementSource {
    BuildTarget,
    NativeManifest,
    VersionPin,
}

/// One piece of evidence showing why a toolchain is required or relevant.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct RequirementEvidence {
    pub source: RequirementSource,
    pub origin: String,
    pub detail: String,
}

/// A version hint parsed statically from a repository configuration file.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct VersionHint {
    pub toolchain: String,
    pub raw: String,
    /// Normalized `X.Y.Z` semver when the pin is exact and unambiguous.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exact_version: Option<String>,
    pub exact: bool,
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Aggregated discovery record for one logical toolchain name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiscoveredToolchain {
    pub name: String,
    /// Supported built-in preset name (`rust`, `node`, `pnpm`, `go`, `uv`, `nickel`), if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    pub required_tools: Vec<String>,
    pub evidence: Vec<RequirementEvidence>,
    pub version_hints: Vec<VersionHint>,
    /// True when the toolchain is required by a BUILD target or native manifest
    /// (as opposed to only appearing in a standalone version-pin file).
    pub required: bool,
    /// True when a `pnpm_workspace` target or `pnpm-lock.yaml` was detected for `node`/`pnpm`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub needs_pnpm_in_node: bool,
}

/// Full read-only discovery report for a workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiscoveryReport {
    pub configured: bool,
    pub targets: usize,
    pub scanned_dirs: usize,
    pub scan_truncated: bool,
    pub toolchains: Vec<DiscoveredToolchain>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

#[derive(Default)]
struct ToolchainAcc {
    required_tools: BTreeSet<String>,
    evidence: BTreeSet<RequirementEvidence>,
    hints: BTreeSet<VersionHint>,
    required: bool,
    needs_pnpm_in_node: bool,
}

/// Discover required toolchains and repository version hints under `root`.
///
/// Strictly read-only: never executes scripts, never follows symlinks, never
/// traverses nested Anneal workspaces (subdirectories with their own `anneal.toml`).
pub fn discover_repository(root: &Path) -> Result<DiscoveryReport, String> {
    if !root.is_dir() {
        return Err(format!("missing workspace directory {}", root.display()));
    }

    let mut acc: BTreeMap<String, ToolchainAcc> = BTreeMap::new();
    let mut notes: Vec<String> = Vec::new();
    let mut configured = false;
    let mut targets = 0usize;

    // 1. Authoritative BUILD / BUILD.anneal targets when loadable.
    match anneal_loader::load_workspace(root, &builtin_rules()) {
        Ok(graph) => {
            targets = graph.len();
            configured = !graph.is_empty();
            for decl in graph.targets() {
                let label = decl.label.to_string();
                match decl.kind.as_str() {
                    "cargo_workspace" => {
                        let entry = acc.entry("rust".to_owned()).or_default();
                        entry.required = true;
                        for tool in ["cargo", "rustc", "cc"] {
                            entry.required_tools.insert(tool.to_owned());
                        }
                        #[cfg(target_os = "macos")]
                        entry.required_tools.insert("xcrun".to_owned());
                        entry.evidence.insert(RequirementEvidence {
                            source: RequirementSource::BuildTarget,
                            origin: label.clone(),
                            detail: "cargo_workspace".to_owned(),
                        });
                        for attr in ["native_libs", "test_toolchains"] {
                            for name in decl.attrs.string_list_opt(attr).unwrap_or_default() {
                                let extra = acc.entry(name.to_owned()).or_default();
                                extra.required = true;
                                extra.evidence.insert(RequirementEvidence {
                                    source: RequirementSource::BuildTarget,
                                    origin: label.clone(),
                                    detail: format!("cargo_workspace({attr})"),
                                });
                            }
                        }
                        for (name, tools) in [
                            ("clippy", ["cargo-clippy", "clippy-driver"]),
                            ("rustfmt", ["cargo-fmt", "rustfmt"]),
                        ] {
                            if decl.attrs.bool_opt(name).ok().flatten() == Some(true) {
                                let extra = acc.entry(name.to_owned()).or_default();
                                extra.required = true;
                                extra.required_tools.extend(tools.map(str::to_owned));
                                extra.evidence.insert(RequirementEvidence {
                                    source: RequirementSource::BuildTarget,
                                    origin: label.clone(),
                                    detail: format!("cargo_workspace({name})"),
                                });
                            }
                        }
                    }
                    "npm_workspace" => {
                        let entry = acc.entry("node".to_owned()).or_default();
                        entry.required = true;
                        entry.required_tools.insert("node".to_owned());
                        entry.required_tools.insert("npm".to_owned());
                        entry.evidence.insert(RequirementEvidence {
                            source: RequirementSource::BuildTarget,
                            origin: label,
                            detail: "npm_workspace".to_owned(),
                        });
                    }
                    "pnpm_workspace" => {
                        let entry = acc.entry("node".to_owned()).or_default();
                        entry.required = true;
                        entry.needs_pnpm_in_node = true;
                        entry.required_tools.insert("node".to_owned());
                        entry.required_tools.insert("pnpm".to_owned());
                        entry.evidence.insert(RequirementEvidence {
                        source: RequirementSource::BuildTarget,
                        origin: label,
                        detail: "pnpm_workspace (requires both `node` and `pnpm` in the `node` toolchain)"
                            .to_owned(),
                    });
                    }
                    "python_workspace" => {
                        let py = acc.entry("python".to_owned()).or_default();
                        py.required = true;
                        py.required_tools.insert("python3".to_owned());
                        py.evidence.insert(RequirementEvidence {
                            source: RequirementSource::BuildTarget,
                            origin: label.clone(),
                            detail: "python_workspace".to_owned(),
                        });

                        let uv = acc.entry("uv".to_owned()).or_default();
                        uv.required = true;
                        uv.required_tools.insert("uv".to_owned());
                        uv.evidence.insert(RequirementEvidence {
                            source: RequirementSource::BuildTarget,
                            origin: label,
                            detail: "python_workspace".to_owned(),
                        });
                    }
                    "nickel_eval" => {
                        let entry = acc.entry("nickel".to_owned()).or_default();
                        entry.required = true;
                        entry.required_tools.insert("nickel".to_owned());
                        entry.evidence.insert(RequirementEvidence {
                            source: RequirementSource::BuildTarget,
                            origin: label,
                            detail: "nickel_eval".to_owned(),
                        });
                    }
                    "patch_tree" | "overlay_tree" | "subtree" => {
                        for (name, binary) in [("python", "python3"), ("git", "git")] {
                            if name == "git" && decl.kind != "patch_tree" {
                                continue;
                            }
                            let entry = acc.entry(name.to_owned()).or_default();
                            entry.required = true;
                            entry.required_tools.insert(binary.to_owned());
                            entry.evidence.insert(RequirementEvidence {
                                source: RequirementSource::BuildTarget,
                                origin: label.clone(),
                                detail: decl.kind.clone(),
                            });
                        }
                    }
                    "genrule" | "command_test" | "browser_test" | "service" => {
                        if decl.kind == "browser_test"
                            && !decl
                                .attrs
                                .string_list_opt("toolchains")
                                .unwrap_or_default()
                                .iter()
                                .any(|tool| anneal_rules::BrowserTest::is_browser_toolchain(tool))
                        {
                            let entry = acc.entry("playwright".into()).or_default();
                            entry.required = true;
                            entry.evidence.insert(RequirementEvidence {
                                source: RequirementSource::BuildTarget,
                                origin: label.clone(),
                                detail: "browser_test default".into(),
                            });
                        }
                        if decl.kind == "service" {
                            let supervisor = acc.entry("python".to_owned()).or_default();
                            supervisor.required = true;
                            supervisor.required_tools.insert("python3".to_owned());
                            supervisor.evidence.insert(RequirementEvidence {
                                source: RequirementSource::BuildTarget,
                                origin: label.clone(),
                                detail: "service supervisor".into(),
                            });
                            if decl
                                .attrs
                                .string_list_opt("toolchains")
                                .unwrap_or_default()
                                .is_empty()
                            {
                                if let Ok(Some(preset @ ("postgres" | "redis"))) =
                                    decl.attrs.string_opt("preset")
                                {
                                    let entry = acc.entry(preset.to_owned()).or_default();
                                    entry.required = true;
                                    entry.evidence.insert(RequirementEvidence {
                                        source: RequirementSource::BuildTarget,
                                        origin: label.clone(),
                                        detail: "service preset".into(),
                                    });
                                }
                            }
                        }
                        if let Ok(tcs) = decl.attrs.string_list_opt("toolchains") {
                            for tc_name in tcs {
                                let entry = acc.entry(tc_name.to_owned()).or_default();
                                entry.required = true;
                                entry.evidence.insert(RequirementEvidence {
                                    source: RequirementSource::BuildTarget,
                                    origin: label.clone(),
                                    detail: format!("{}(toolchains)", decl.kind),
                                });
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        Err(err) => {
            notes.push(format!(
            "could not load BUILD targets ({err}); falling back to repository manifest discovery"
        ));
        }
    }

    // 2. Scan repository directories (root + up to depth 2) for native project
    //    manifests and version pin files.
    let (dirs, scan_truncated) = collect_scan_dirs(root);
    let scanned_dirs = dirs.len();

    let mut pnpm_ws_roots: Vec<PathBuf> = Vec::new();
    let mut unlocked_py_dirs: Vec<String> = Vec::new();
    for rel_dir in &dirs {
        let abs_dir = if rel_dir.as_os_str().is_empty() {
            root.to_path_buf()
        } else {
            root.join(rel_dir)
        };
        scan_native_manifests(
            root,
            rel_dir,
            &abs_dir,
            &mut acc,
            &mut pnpm_ws_roots,
            &mut unlocked_py_dirs,
        );
        if !is_fixture_or_test_dir(rel_dir) {
            scan_version_hints(root, rel_dir, &abs_dir, &pnpm_ws_roots, &mut acc);
        }
    }

    for dir in unlocked_py_dirs.into_iter().take(3) {
        notes.push(format!(
            "`{dir}` has pyproject.toml without uv.lock; run `uv lock` to adopt python_workspace (or use `anneal plan` for native pytest suggestions)"
        ));
    }

    if scan_truncated {
        notes.push(format!(
        "repository scan reached the {MAX_SCAN_DIRS}-directory safety limit (depth <= {MAX_SCAN_DEPTH})"
    ));
    }

    let toolchains = acc
        .into_iter()
        .map(|(name, a)| {
            let preset = supported_preset_for(&name).map(str::to_owned);
            DiscoveredToolchain {
                name,
                preset,
                required_tools: a.required_tools.into_iter().collect(),
                evidence: a.evidence.into_iter().collect(),
                version_hints: a.hints.into_iter().collect(),
                required: a.required,
                needs_pnpm_in_node: a.needs_pnpm_in_node,
            }
        })
        .collect();

    Ok(DiscoveryReport {
        configured,
        targets,
        scanned_dirs,
        scan_truncated,
        toolchains,
        notes,
    })
}

pub fn supported_preset_for(name: &str) -> Option<&'static str> {
    match name {
        "rust" => Some("rust"),
        "node" | "nodejs" => Some("node"),
        "pnpm" => Some("pnpm"),
        "go" | "golang" => Some("go"),
        "uv" => Some("uv"),
        "nickel" => Some("nickel"),
        _ => None,
    }
}

fn collect_scan_dirs(root: &Path) -> (Vec<PathBuf>, bool) {
    let mut dirs = vec![PathBuf::new()];
    let mut truncated = false;
    collect_dirs_recursive(root, Path::new(""), 0, &mut dirs, &mut truncated);
    (dirs, truncated)
}

fn collect_dirs_recursive(
    root: &Path,
    rel: &Path,
    depth: usize,
    out: &mut Vec<PathBuf>,
    truncated: &mut bool,
) {
    if depth >= MAX_SCAN_DEPTH {
        return;
    }
    let abs = if rel.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    let Ok(rd) = fs::read_dir(&abs) else {
        return;
    };
    let mut children: Vec<(String, PathBuf)> = Vec::new();
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        // Never follow symlinks when traversing directories.
        if ft.is_symlink() || !ft.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.starts_with('.') || SKIP_DIRS.contains(&name_str) {
            continue;
        }
        let child_abs = entry.path();
        // Skip nested Anneal workspaces (matching anneal-loader & anneal init).
        if is_regular_file(&child_abs.join("anneal.toml")) {
            continue;
        }
        // Skip nested CMake build trees.
        if is_regular_file(&child_abs.join("CMakeCache.txt")) {
            continue;
        }
        let child_rel = if rel.as_os_str().is_empty() {
            PathBuf::from(name_str)
        } else {
            rel.join(name_str)
        };
        children.push((name_str.to_owned(), child_rel));
    }
    children.sort_by(|a, b| a.0.cmp(&b.0));

    for (_, child_rel) in children {
        if out.len() >= MAX_SCAN_DIRS {
            *truncated = true;
            return;
        }
        out.push(child_rel.clone());
        collect_dirs_recursive(root, &child_rel, depth + 1, out, truncated);
        if *truncated {
            return;
        }
    }
}

fn scan_native_manifests(
    root: &Path,
    rel_dir: &Path,
    abs_dir: &Path,
    acc: &mut BTreeMap<String, ToolchainAcc>,
    pnpm_ws_roots: &mut Vec<PathBuf>,
    unlocked_py_dirs: &mut Vec<String>,
) {
    // Cargo.toml
    if is_regular_file(&abs_dir.join("Cargo.toml")) {
        let entry = acc.entry("rust".to_owned()).or_default();
        entry.required = true;
        for tool in ["cargo", "rustc", "cc"] {
            entry.required_tools.insert(tool.to_owned());
        }
        #[cfg(target_os = "macos")]
        entry.required_tools.insert("xcrun".to_owned());
        entry.evidence.insert(RequirementEvidence {
            source: RequirementSource::NativeManifest,
            origin: rel_file(rel_dir, "Cargo.toml"),
            detail: "Cargo manifest".to_owned(),
        });
    }

    // package.json + lockfile
    let has_pkg_json = is_regular_file(&abs_dir.join("package.json"));
    let has_pnpm_lock = is_regular_file(&abs_dir.join("pnpm-lock.yaml"));
    let has_pnpm_ws = is_regular_file(&abs_dir.join("pnpm-workspace.yaml"));
    let has_npm_lock = is_regular_file(&abs_dir.join("package-lock.json"));
    if has_pkg_json && (has_pnpm_lock || has_pnpm_ws) {
        pnpm_ws_roots.push(rel_dir.to_path_buf());
    }
    if has_pkg_json && has_pnpm_lock {
        let entry = acc.entry("node".to_owned()).or_default();
        entry.required = true;
        entry.needs_pnpm_in_node = true;
        entry.required_tools.insert("node".to_owned());
        entry.required_tools.insert("pnpm".to_owned());
        entry.evidence.insert(RequirementEvidence {
        source: RequirementSource::NativeManifest,
        origin: rel_file(rel_dir, "pnpm-lock.yaml"),
        detail: "pnpm workspace manifest (pnpm_workspace resolves `node` + `pnpm` from `node` toolchain)"
            .to_owned(),
    });
    } else if has_pkg_json && has_npm_lock {
        let entry = acc.entry("node".to_owned()).or_default();
        entry.required = true;
        entry.required_tools.insert("node".to_owned());
        entry.required_tools.insert("npm".to_owned());
        entry.evidence.insert(RequirementEvidence {
            source: RequirementSource::NativeManifest,
            origin: rel_file(rel_dir, "package-lock.json"),
            detail: "npm workspace manifest".to_owned(),
        });
    } else if has_pkg_json && rel_dir.as_os_str().is_empty() {
        // Root package.json without a recognized lockfile still signals Node.
        let entry = acc.entry("node".to_owned()).or_default();
        entry.required = true;
        entry.required_tools.insert("node".to_owned());
        entry.evidence.insert(RequirementEvidence {
            source: RequirementSource::NativeManifest,
            origin: rel_file(rel_dir, "package.json"),
            detail: "Node package manifest".to_owned(),
        });
    }

    // pyproject.toml + uv.lock (or [tool.uv])
    if let Some(py_text) = read_regular_text(&abs_dir.join("pyproject.toml")) {
        let has_uv_lock = is_regular_file(&abs_dir.join("uv.lock"));
        let has_tool_uv = py_text
            .parse::<toml::Value>()
            .ok()
            .and_then(|v| v.get("tool")?.get("uv").cloned())
            .is_some();
        if has_uv_lock || has_tool_uv {
            let origin = if has_uv_lock {
                rel_file(rel_dir, "uv.lock")
            } else {
                rel_file(rel_dir, "pyproject.toml")
            };
            let py = acc.entry("python".to_owned()).or_default();
            py.required = true;
            py.required_tools.insert("python3".to_owned());
            py.evidence.insert(RequirementEvidence {
                source: RequirementSource::NativeManifest,
                origin: origin.clone(),
                detail: "Python uv project".to_owned(),
            });

            let uv = acc.entry("uv".to_owned()).or_default();
            uv.required = true;
            uv.required_tools.insert("uv".to_owned());
            uv.evidence.insert(RequirementEvidence {
                source: RequirementSource::NativeManifest,
                origin,
                detail: "Python uv project".to_owned(),
            });
        } else if !is_fixture_or_test_dir(rel_dir) {
            let dir_label = if rel_dir.as_os_str().is_empty() {
                ".".to_owned()
            } else {
                rel_dir.to_string_lossy().replace('\\', "/")
            };
            unlocked_py_dirs.push(dir_label);
        }
    }

    // go.mod
    if is_regular_file(&abs_dir.join("go.mod")) {
        let entry = acc.entry("go".to_owned()).or_default();
        entry.required = true;
        entry.required_tools.insert("go".to_owned());
        entry.required_tools.insert("gofmt".to_owned());
        entry.evidence.insert(RequirementEvidence {
            source: RequirementSource::NativeManifest,
            origin: rel_file(rel_dir, "go.mod"),
            detail: "Go module manifest".to_owned(),
        });
    }

    // Top-level .ncl files in scanned directory
    if let Ok(rd) = fs::read_dir(abs_dir) {
        let mut ncl_files: Vec<String> = rd
            .flatten()
            .filter_map(|e| {
                let ft = e.file_type().ok()?;
                if ft.is_symlink() || !ft.is_file() {
                    return None;
                }
                let name = e.file_name().into_string().ok()?;
                name.ends_with(".ncl").then_some(name)
            })
            .collect();
        ncl_files.sort();
        if let Some(first) = ncl_files.first() {
            let entry = acc.entry("nickel".to_owned()).or_default();
            entry.required = true;
            entry.required_tools.insert("nickel".to_owned());
            let detail = if ncl_files.len() == 1 {
                "Nickel file".to_owned()
            } else {
                format!("{} Nickel files", ncl_files.len())
            };
            entry.evidence.insert(RequirementEvidence {
                source: RequirementSource::NativeManifest,
                origin: rel_file(rel_dir, first),
                detail,
            });
        }
    }

    let _ = root;
}

fn scan_version_hints(
    _root: &Path,
    rel_dir: &Path,
    abs_dir: &Path,
    pnpm_ws_roots: &[PathBuf],
    acc: &mut BTreeMap<String, ToolchainAcc>,
) {
    // 1. Rust: rust-toolchain.toml or rust-toolchain
    if let Some(text) = read_regular_text(&abs_dir.join("rust-toolchain.toml")) {
        if let Ok(val) = text.parse::<toml::Value>() {
            if let Some(ch) = val
                .get("toolchain")
                .and_then(|t| t.get("channel"))
                .and_then(|c| c.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let source = rel_file(rel_dir, "rust-toolchain.toml");
                record_hint(acc, "rust", ch, &source, parse_exact_rust_version(ch));
            }
        }
    } else if let Some(text) = read_regular_text(&abs_dir.join("rust-toolchain")) {
        if let Some(ch) = first_meaningful_line(&text) {
            let source = rel_file(rel_dir, "rust-toolchain");
            record_hint(acc, "rust", ch, &source, parse_exact_rust_version(ch));
        }
    }

    // 2. Node: .node-version, .nvmrc
    for file in [".node-version", ".nvmrc"] {
        if let Some(text) = read_regular_text(&abs_dir.join(file)) {
            if let Some(raw) = first_meaningful_line(&text) {
                let source = rel_file(rel_dir, file);
                record_hint(acc, "node", raw, &source, parse_exact_v_semver(raw));
            }
        }
    }

    // 3. pnpm: package.json packageManager (skip nested subpackages such as
    //    `docs/` or `examples/` under an enclosing pnpm workspace root, matching
    //    `anneal init`'s top-down pnpm root boundary).
    let has_own_pnpm_lock = is_regular_file(&abs_dir.join("pnpm-lock.yaml"));
    let under_ancestor_pnpm_ws = pnpm_ws_roots
        .iter()
        .any(|anc| anc != rel_dir && (anc.as_os_str().is_empty() || rel_dir.starts_with(anc)));
    if !under_ancestor_pnpm_ws && is_regular_file(&abs_dir.join("package.json")) {
        if let Some(text) = read_regular_text(&abs_dir.join("package.json")) {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) {
                if let Some(pm) = val.get("packageManager").and_then(|v| v.as_str()) {
                    if let Some(raw) = pm.strip_prefix("pnpm@") {
                        let clean = raw.split('+').next().unwrap_or(raw).trim();
                        if !clean.is_empty() {
                            let source = rel_file(rel_dir, "package.json");
                            record_hint(acc, "pnpm", pm, &source, parse_exact_v_semver(clean));
                            if has_own_pnpm_lock {
                                acc.entry("pnpm".to_owned()).or_default().needs_pnpm_in_node = true;
                            }
                        }
                    }
                }
            }
        }
    }

    // 4. uv & python: pyproject.toml + .python-version
    if let Some(text) = read_regular_text(&abs_dir.join("pyproject.toml")) {
        if let Ok(val) = text.parse::<toml::Value>() {
            let source = rel_file(rel_dir, "pyproject.toml");
            if let Some(req) = val
                .get("tool")
                .and_then(|t| t.get("uv"))
                .and_then(|u| u.get("required-version"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                record_hint(acc, "uv", req, &source, parse_exact_uv_version(req));
            }
            if let Some(req_py) = val
                .get("project")
                .and_then(|p| p.get("requires-python"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                record_python_hint(acc, req_py, &source);
            }
        }
    }
    if let Some(text) = read_regular_text(&abs_dir.join(".python-version")) {
        if let Some(raw) = first_meaningful_line(&text) {
            let source = rel_file(rel_dir, ".python-version");
            record_python_hint(acc, raw, &source);
        }
    }

    // 5. Go: go.mod (`toolchain goX.Y.Z` preferred over `go X.Y.Z`)
    if let Some(text) = read_regular_text(&abs_dir.join("go.mod")) {
        let mut go_directive: Option<String> = None;
        let mut toolchain_directive: Option<String> = None;
        for line in text.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("toolchain ") {
                let tok = rest.split_whitespace().next().unwrap_or("").trim();
                if !tok.is_empty() {
                    toolchain_directive = Some(tok.to_owned());
                }
            } else if let Some(rest) = trimmed.strip_prefix("go ") {
                let tok = rest.split_whitespace().next().unwrap_or("").trim();
                if !tok.is_empty() {
                    go_directive = Some(tok.to_owned());
                }
            }
        }
        if let Some(raw) = toolchain_directive.or(go_directive) {
            let source = rel_file(rel_dir, "go.mod");
            record_hint(acc, "go", &raw, &source, parse_exact_go_version(&raw));
        }
    }

    // 6. .tool-versions (asdf)
    if let Some(text) = read_regular_text(&abs_dir.join(".tool-versions")) {
        let source = rel_file(rel_dir, ".tool-versions");
        for line in text.lines() {
            let trimmed = line.split('#').next().unwrap_or("").trim();
            let mut parts = trimmed.split_whitespace();
            let Some(tool) = parts.next() else { continue };
            let Some(raw_ver) = parts.next() else {
                continue;
            };
            record_generic_tool_manager_hint(acc, tool, raw_ver, &source);
        }
    }

    // 7. mise.toml / .mise.toml ([tools] table)
    for file in ["mise.toml", ".mise.toml"] {
        if let Some(text) = read_regular_text(&abs_dir.join(file)) {
            if let Ok(val) = text.parse::<toml::Value>() {
                if let Some(tools) = val.get("tools").and_then(|v| v.as_table()) {
                    let source = rel_file(rel_dir, file);
                    for (tool, spec) in tools {
                        let raw_ver = match spec {
                            toml::Value::String(s) => Some(s.as_str()),
                            toml::Value::Table(t) => t.get("version").and_then(|v| v.as_str()),
                            _ => None,
                        };
                        if let Some(raw) = raw_ver.map(str::trim).filter(|s| !s.is_empty()) {
                            record_generic_tool_manager_hint(acc, tool, raw, &source);
                        }
                    }
                }
            }
        }
    }
}

fn record_generic_tool_manager_hint(
    acc: &mut BTreeMap<String, ToolchainAcc>,
    tool: &str,
    raw: &str,
    source: &str,
) {
    match tool.to_ascii_lowercase().as_str() {
        "rust" => record_hint(acc, "rust", raw, source, parse_exact_rust_version(raw)),
        "node" | "nodejs" => record_hint(acc, "node", raw, source, parse_exact_v_semver(raw)),
        "pnpm" => record_hint(acc, "pnpm", raw, source, parse_exact_v_semver(raw)),
        "go" | "golang" => record_hint(acc, "go", raw, source, parse_exact_go_version(raw)),
        "uv" => record_hint(acc, "uv", raw, source, parse_exact_uv_version(raw)),
        "nickel" => record_hint(acc, "nickel", raw, source, parse_exact_v_semver(raw)),
        "python" => record_python_hint(acc, raw, source),
        _ => {}
    }
}

fn record_hint(
    acc: &mut BTreeMap<String, ToolchainAcc>,
    toolchain: &str,
    raw: &str,
    source: &str,
    exact_version: Option<String>,
) {
    let entry = acc.entry(toolchain.to_owned()).or_default();
    let exact = exact_version.is_some();
    let reason = if exact {
        None
    } else {
        Some(format!(
        "floating or non-exact version spec `{raw}`; exact X.Y.Z semver is required for automatic pinning"
    ))
    };
    entry.hints.insert(VersionHint {
        toolchain: toolchain.to_owned(),
        raw: raw.to_owned(),
        exact_version,
        exact,
        source: source.to_owned(),
        reason,
    });
    entry.evidence.insert(RequirementEvidence {
        source: RequirementSource::VersionPin,
        origin: source.to_owned(),
        detail: format!("version hint `{raw}`"),
    });
}

fn record_python_hint(acc: &mut BTreeMap<String, ToolchainAcc>, raw: &str, source: &str) {
    let entry = acc.entry("python".to_owned()).or_default();
    let exact_version = parse_exact_uv_version(raw);
    let exact = exact_version.is_some();
    entry.hints.insert(VersionHint {
    toolchain: "python".to_owned(),
    raw: raw.to_owned(),
    exact_version,
    exact,
    source: source.to_owned(),
    reason: Some(
        "no built-in archive preset for `python`; provide via `ANNEAL_TOOLCHAIN_MANIFEST` (Nix) or `[toolchains.python]` in `anneal.toml`"
            .to_owned(),
    ),
});
    entry.evidence.insert(RequirementEvidence {
        source: RequirementSource::VersionPin,
        origin: source.to_owned(),
        detail: format!("Python version constraint `{raw}`"),
    });
}

fn first_meaningful_line(text: &str) -> Option<&str> {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))
}

pub fn parse_exact_semver_3(raw: &str) -> Option<String> {
    let ver = raw.trim();
    let mut parts = ver.split('.');
    let major = parts.next()?;
    let minor = parts.next()?;
    let patch = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if [major, minor, patch]
        .iter()
        .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
    {
        Some(ver.to_owned())
    } else {
        None
    }
}

fn parse_exact_rust_version(raw: &str) -> Option<String> {
    parse_exact_semver_3(raw.trim())
}

fn parse_exact_v_semver(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let stripped = trimmed.strip_prefix('v').unwrap_or(trimmed);
    parse_exact_semver_3(stripped)
}

fn parse_exact_uv_version(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let stripped = trimmed.strip_prefix("==").unwrap_or(trimmed).trim();
    let stripped = stripped.strip_prefix('v').unwrap_or(stripped);
    parse_exact_semver_3(stripped)
}

fn parse_exact_go_version(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("go")
        .or_else(|| trimmed.strip_prefix('v'))
        .unwrap_or(trimmed);
    parse_exact_semver_3(stripped)
}

fn is_fixture_or_test_dir(rel_dir: &Path) -> bool {
    const NON_WORKSPACE_HINT_DIRS: &[&str] = &[
        "test",
        "tests",
        "fixtures",
        "fixture",
        "testdata",
        "benches",
        "bench",
        "benchmarks",
        "snapshots",
        "snapshot",
        "samples",
        "__fixtures__",
        "__tests__",
    ];
    rel_dir.components().any(|comp| {
        comp.as_os_str().to_str().is_some_and(|seg| {
            NON_WORKSPACE_HINT_DIRS
                .iter()
                .any(|d| seg.eq_ignore_ascii_case(d))
        })
    })
}

fn rel_file(rel_dir: &Path, filename: &str) -> String {
    if rel_dir.as_os_str().is_empty() {
        filename.to_owned()
    } else {
        rel_dir.join(filename).to_string_lossy().replace('\\', "/")
    }
}

fn is_regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| !m.file_type().is_symlink() && m.is_file())
        .unwrap_or(false)
}

fn read_regular_text(path: &Path) -> Option<String> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_READ_BYTES {
        return None;
    }
    fs::read_to_string(path).ok()
}
