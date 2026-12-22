//! Inspect native projects once, with optional in-memory BUILD proposals.
//! Only initialization may consult Git when choosing a destination filename.
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

mod build_file;
mod cargo;
mod node;
mod python;
mod toolchains;
use cargo::{compute_cargo_excludes, inspect_cargo_dir, render_cargo_stanza, CargoInspection};
use node::{inspect_node_dir, render_node_stanza};
use python::{inspect_python_dir, render_python_stanza};
pub(crate) use toolchains::{
    detect_toolchain_hints_detailed, DetectedToolchain, ToolchainConflict,
};

const MAX_INIT_SCAN_DEPTH: usize = 4;
const MAX_INIT_SCAN_DIRS: usize = 512;

/// Project discovery additionally prunes service state, caches and
/// multi-config build trees on top of the shared read-only walk policy.
const INIT_EXTRA_SKIP_DIRS: &[&str] = &[
    "cmake-build-debug",
    "cmake-build-release",
    "bazel-out",
    "bazel-bin",
];

/// Dot directories are always skipped by [`crate::audit::is_skipped_dir`].
fn is_init_skipped_dir(name: &str) -> bool {
    crate::audit::is_skipped_dir(name) || INIT_EXTRA_SKIP_DIRS.contains(&name)
}

const PYTHON_RESERVED_DIRS: &[&str] = &[".venv", ".anneal-python", ".anneal-services", "dist"];

/// Detection and initialization must agree on workspace boundaries, names and
/// unsupported lockfiles. A proposed label is never added to the target graph.
pub(crate) struct Project {
    pub dir: PathBuf,
    pub manifest: &'static str,
    /// A supported project can already have a package file blocking initialization.
    pub eligible: bool,
    pub starter: Option<String>,
    pub notes: Vec<String>,
}

pub(crate) struct UnmodeledManifest {
    pub dir: PathBuf,
    pub manifest: &'static str,
    pub ecosystem: &'static str,
    pub reason: String,
    pub next_step: String,
}

pub(crate) struct CrossPackageDep {
    pub ecosystem: &'static str,
    pub from_dir: PathBuf,
    pub to_path: String,
    pub detail: String,
}

struct EmittedCargo {
    dir: PathBuf,
    build_rel: PathBuf,
    target_name: String,
    is_workspace: bool,
    workspace_excludes: Vec<String>,
    package_excludes: Vec<String>,
    local_path_deps: Vec<String>,
}

struct CargoRoot {
    dir: PathBuf,
    excludes: Vec<String>,
}

struct NodeWorkspaceBoundary {
    dir: PathBuf,
    patterns: Vec<String>,
}

pub(crate) struct Target {
    pub label: String,
    pub rule: &'static str,
}

#[derive(Default)]
pub(crate) struct Proposal {
    pub content: String,
    pub targets: Vec<Target>,
}

impl From<String> for Proposal {
    fn from(content: String) -> Self {
        Self {
            content,
            targets: Vec::new(),
        }
    }
}

#[derive(Default)]
pub(crate) struct Scan {
    pub(crate) planned: BTreeMap<PathBuf, Proposal>,
    pub(crate) planned_rules: BTreeSet<String>,
    pub(crate) projects: Vec<Project>,
    pub(crate) unmodeled_manifests: Vec<UnmodeledManifest>,
    pub(crate) cross_package_deps: Vec<CrossPackageDep>,
    pub(crate) discovered_dirs: Vec<PathBuf>,
    pub(crate) max_depth: usize,
    pub(crate) scanned_dirs: usize,
    pub(crate) scan_truncated: bool,
    pub(crate) notes: Vec<String>,
    pub(crate) existing_build: bool,
}

enum Mode<'a> {
    Discover,
    Infer,
    Init(Option<&'a Path>),
}

pub(crate) fn projects(root: &Path) -> Vec<Project> {
    inspect(root, Mode::Discover).projects
}

pub(crate) fn scan(root: &Path, only: Option<&Path>) -> Scan {
    inspect(root, Mode::Init(only))
}

pub(crate) fn scan_for_inference(root: &Path) -> Scan {
    inspect(root, Mode::Infer)
}

fn inspect(root: &Path, mode: Mode<'_>) -> Scan {
    let scaffold = !matches!(mode, Mode::Discover);
    let only = match mode {
        Mode::Init(dir) => dir,
        _ => None,
    };
    let mut projects = Vec::new();
    let mut unmodeled_manifests = Vec::new();
    let mut cross_package_deps = Vec::new();
    let mut planned = BTreeMap::new();
    let mut planned_rules: BTreeSet<String> = BTreeSet::new();
    let mut notes: Vec<String> = Vec::new();

    // Scan root + subdirectories (bounded up to depth 4, max 512 dirs) for
    // Cargo / pnpm / npm / Python / Nickel and unmodeled ecosystems.
    let mut candidate_dirs = vec![PathBuf::new()];
    let mut visited_dirs = 1usize;
    let mut scan_truncated = false;
    collect_candidate_dirs(
        root,
        Path::new(""),
        0,
        MAX_INIT_SCAN_DEPTH,
        &mut candidate_dirs,
        &mut notes,
        &mut visited_dirs,
        &mut scan_truncated,
    );
    if scan_truncated && scaffold {
        notes.push(format!(
            "directory scan hit safety cap ({MAX_INIT_SCAN_DIRS} directories, max depth {MAX_INIT_SCAN_DEPTH}); use `anneal init --only <dir>` for deeper packages"
        ));
    }

    // Track workspace roots top-down so member crates/packages never receive
    // duplicate nested workspace targets while respecting Cargo `[workspace].exclude`.
    let mut cargo_roots: Vec<CargoRoot> = Vec::new();
    let mut emitted_cargos: Vec<EmittedCargo> = Vec::new();
    let mut node_roots: Vec<PathBuf> = Vec::new();
    let mut skipped_node_workspaces: Vec<NodeWorkspaceBoundary> = Vec::new();
    let mut python_roots: Vec<PathBuf> = Vec::new();
    let mut emitted_python = false;
    let mut existing_build = false;
    let in_git_repo = matches!(mode, Mode::Init(_))
        && root
            .ancestors()
            .any(|dir| dir.join(".git").symlink_metadata().is_ok());

    for rel in &candidate_dirs {
        // Inspect ancestors to avoid scaffolding a workspace member by itself.
        if only.is_some_and(|selected| !selected.starts_with(rel)) {
            continue;
        }
        let dir = if rel.as_os_str().is_empty() {
            root.to_path_buf()
        } else {
            root.join(rel)
        };
        // Native command discovery has no reason to read ignore files or
        // launch Git for each manifest when it won't create any files.
        if !scaffold && !has_any_manifest(&dir) {
            continue;
        }
        let state = build_file::inspect(root, rel, &dir, scaffold, in_git_repo);
        existing_build |= state.existing();
        let (build_rel, blocked) = state.destination(rel);
        let mut stanzas = Vec::new();
        let mut dir_targets = Vec::new();
        let mut target = |name: &str, rule| {
            dir_targets.push(Target {
                label: format!("//{}:{name}", rel.display()),
                rule,
            });
        };
        let mut record = |manifest, name: Option<String>, notes: &[String]| {
            let mut notes = notes.to_vec();
            let eligible = name.is_some();
            let starter = if blocked {
                notes.push(format!(
                    "{} already exists. Review it manually.",
                    build_rel.display()
                ));
                None
            } else {
                name.map(|name| format!("//{}:{name}", rel.display()))
            };
            projects.push(Project {
                dir: rel.clone(),
                manifest,
                eligible,
                starter,
                notes,
            });
        };
        let mut used_names = BTreeSet::new();

        // 1. Cargo workspace / package (only when not inside an ancestor Cargo workspace,
        //    unless explicitly listed in that ancestor's `[workspace].exclude`).
        if is_regular_file(&dir.join("Cargo.toml")) && !is_under_cargo_root(rel, &cargo_roots) {
            let before = notes.len();
            let mut proposed = None;
            match inspect_cargo_dir(
                root,
                &dir,
                rel,
                &build_rel,
                &mut notes,
                &mut cross_package_deps,
            ) {
                CargoInspection::Emit(cargo) => {
                    cargo_roots.push(CargoRoot {
                        dir: rel.clone(),
                        excludes: cargo.workspace_excludes.clone(),
                    });
                    let name = claim_unique_name(&mut used_names, cargo.target_name, None);
                    proposed = Some(name.clone());
                    target(&name, "cargo_workspace");
                    if scaffold && only.is_none_or(|selected| selected == rel) {
                        emitted_cargos.push(EmittedCargo {
                            dir: rel.clone(),
                            build_rel: build_rel.clone(),
                            target_name: name.clone(),
                            is_workspace: cargo.is_workspace,
                            workspace_excludes: cargo.workspace_excludes,
                            package_excludes: cargo.package_excludes,
                            local_path_deps: cargo.local_path_deps,
                        });
                        stanzas.push(render_cargo_stanza(&name, &[]));
                    }
                }
                CargoInspection::SkipOwningSubtree(excludes) => {
                    cargo_roots.push(CargoRoot {
                        dir: rel.clone(),
                        excludes,
                    });
                }
                CargoInspection::Skip => {}
            }
            record("Cargo.toml", proposed, &notes[before..]);
        }

        // 2. Node package with a supported lockfile, outside an ancestor workspace.
        if is_regular_file(&dir.join("package.json")) && !is_under_any_root(rel, &node_roots) {
            let before = notes.len();
            let mut proposed = None;
            let member_of_skipped_ws = is_member_of_skipped_node_ws(rel, &skipped_node_workspaces);
            if let Some(node) = inspect_node_dir(
                root,
                &dir,
                rel,
                &build_rel,
                !used_names.is_empty(),
                member_of_skipped_ws,
                &mut notes,
                &mut skipped_node_workspaces,
                &mut cross_package_deps,
            ) {
                node_roots.push(rel.clone());
                let name = claim_unique_name(&mut used_names, node.target_name, Some("web"));
                proposed = Some(name.clone());
                target(&name, node.rule);
                if scaffold {
                    stanzas.push(render_node_stanza(node.rule, &name, &node.scripts));
                }
            }
            record("package.json", proposed, &notes[before..]);
        }

        // 3. Python workspace (`pyproject.toml` + offline-compatible `uv.lock`,
        //    not inside an ancestor Python workspace).
        if is_regular_file(&dir.join("pyproject.toml")) && !is_under_any_root(rel, &python_roots) {
            let before = notes.len();
            let mut proposed = None;
            if let Some(py) =
                inspect_python_dir(root, &dir, rel, &mut notes, &mut cross_package_deps)
            {
                python_roots.push(rel.clone());
                emitted_python = true;
                let name = claim_unique_name(&mut used_names, py.target_name, Some("python"));
                proposed = Some(name.clone());
                target(&name, "python_workspace");
                if scaffold {
                    stanzas.push(render_python_stanza(&name, &py.srcs, py.test.as_deref()));
                }
            }
            record("pyproject.toml", proposed, &notes[before..]);
        }

        if only.is_some_and(|selected| selected != rel) {
            continue;
        }

        if !scaffold {
            continue;
        }

        // Record non-managed manifests for the incremental adoption report
        // (never auto-scaffolded with unsafe guesses).
        collect_unmodeled_manifests(&dir, rel, &mut unmodeled_manifests);

        // 4. Top-level `.ncl` files in this directory, skipping test/benchmark/example
        //    fixtures and subdirectories belonging to Cargo workspace member crates
        //    (creating nested BUILD files inside a Cargo member would force the root
        //    `cargo_workspace` to exclude that member's files).
        let mut ncl_files = Vec::new();
        if !should_skip_nickel_auto_scaffold(root, rel, &cargo_roots) {
            if let Ok(rd) = fs::read_dir(&dir) {
                for entry in rd.flatten() {
                    if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                        continue;
                    }
                    let p = entry.path();
                    if p.extension().and_then(|e| e.to_str()) == Some("ncl") {
                        if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                            ncl_files.push(name.to_owned());
                        }
                    }
                }
            }
        }
        ncl_files.sort();
        for file in ncl_files {
            let stem = Path::new(&file)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("config");
            let name = claim_unique_name(&mut used_names, sanitize_target_name(stem), Some("ncl"));
            target(&name, "nickel_eval");
            stanzas.push(format!(
                "nickel_eval(\n    name = {},\n    src = {},\n)\n",
                starlark_str(&name),
                starlark_str(&file),
            ));
        }

        state.advise(rel, !stanzas.is_empty(), &mut notes);
        if !stanzas.is_empty() {
            planned_rules.extend(dir_targets.iter().map(|t| t.rule.to_owned()));
            planned.insert(
                build_rel,
                Proposal {
                    content: stanzas.join("\n"),
                    targets: dir_targets,
                },
            );
        }
    }

    // Refine outer `cargo_workspace` stanzas with automatic `exclude = [...]`
    // when nested packages, `[workspace].exclude` directories, or independent
    // sub-crates listed in `[package].exclude` sit inside them.
    if scaffold && !emitted_cargos.is_empty() {
        let planned_pkg_dirs: Vec<PathBuf> = planned
            .keys()
            .map(|build_rel| build_rel.parent().unwrap_or(Path::new("")).to_path_buf())
            .collect();
        for cargo in &emitted_cargos {
            let excludes = compute_cargo_excludes(root, cargo, &planned_pkg_dirs);
            if !excludes.is_empty() {
                if let Some(file) = planned.get_mut(&cargo.build_rel) {
                    let old_stanza = format!(
                        "cargo_workspace(name = {})\n",
                        starlark_str(&cargo.target_name)
                    );
                    let new_stanza = render_cargo_stanza(&cargo.target_name, &excludes);
                    file.content = file.content.replacen(&old_stanza, &new_stanza, 1);
                }
            }
        }
    }

    if emitted_python {
        notes.push(r#"To package a Python library, set wheel = "example-0.1.0-py3-none-any.whl" in python_workspace using the exact filename your backend produces. After building, run anneal inspect TARGET --files or anneal build TARGET --out FILE to export a copy."#.into());
        notes.push(
            "python_workspace targets require both `python` (`python3`) and `uv` (`uv`) toolchains (from Nix ANNEAL_TOOLCHAIN_MANIFEST, anneal.toml, or explicit --host-toolchains for local dev; see anneal rules python_workspace --examples)".to_owned(),
        );
    }

    Scan {
        planned,
        planned_rules,
        projects,
        unmodeled_manifests,
        cross_package_deps,
        discovered_dirs: candidate_dirs,
        max_depth: MAX_INIT_SCAN_DEPTH,
        scanned_dirs: visited_dirs,
        scan_truncated,
        notes,
        existing_build,
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_candidate_dirs(
    root: &Path,
    rel: &Path,
    depth: usize,
    max_depth: usize,
    out: &mut Vec<PathBuf>,
    notes: &mut Vec<String>,
    visited: &mut usize,
    truncated: &mut bool,
) {
    if depth >= max_depth {
        return;
    }
    let dir = if rel.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    let Ok(rd) = fs::read_dir(&dir) else {
        return;
    };
    let mut children: Vec<PathBuf> = Vec::new();
    for entry in rd.take(512).flatten() {
        // `file_type()` does not follow symlinks, avoiding cycles and workspace escape.
        if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let name = entry.file_name();
        let Some(s) = name.to_str() else {
            continue;
        };
        if is_init_skipped_dir(s) {
            continue;
        }
        let child_rel = if rel.as_os_str().is_empty() {
            PathBuf::from(s)
        } else {
            rel.join(s)
        };
        let child_abs = root.join(&child_rel);
        // Match `anneal_loader::load_workspace`: stop at nested standalone Anneal workspaces
        // and CMake build output directories.
        if is_regular_file(&child_abs.join("anneal.toml")) {
            notes.push(format!(
                "skipped nested Anneal workspace `{}` (contains anneal.toml)",
                display_rel(&child_rel)
            ));
            continue;
        }
        if is_regular_file(&child_abs.join("CMakeCache.txt")) {
            continue;
        }
        // Match `anneal_core::Label` package segment grammar so generated BUILD files
        // are always loadable by `anneal doctor` / `anneal check //...`.
        if !is_valid_package_segment(s) {
            if has_any_manifest(&child_abs) {
                notes.push(format!(
                    "skipped `{}`: directory name `{s}` is not a valid Anneal package segment (must match [a-zA-Z0-9_][a-zA-Z0-9_-]*)",
                    display_rel(&child_rel)
                ));
            }
            continue;
        }
        children.push(child_rel);
    }
    children.sort();
    for child in children {
        if *visited >= MAX_INIT_SCAN_DIRS {
            *truncated = true;
            return;
        }
        *visited += 1;
        out.push(child.clone());
        collect_candidate_dirs(
            root,
            &child,
            depth + 1,
            max_depth,
            out,
            notes,
            visited,
            truncated,
        );
    }
}

fn collect_unmodeled_manifests(dir: &Path, rel: &Path, out: &mut Vec<UnmodeledManifest>) {
    let loc = display_rel(rel);
    if is_regular_file(&dir.join("go.mod")) {
        out.push(UnmodeledManifest {
            dir: rel.to_path_buf(),
            manifest: "go.mod",
            ecosystem: "go",
            reason: format!(
                "`{loc}/go.mod` detected; Go has no built-in workspace rule yet."
            ),
            next_step: "Pin Go via `anneal toolchain add go <ver>` and model Go tests with `command_test` or keep running `go test ./...`.".to_owned(),
        });
    }
    if is_regular_file(&dir.join("CMakeLists.txt")) && rel.as_os_str().is_empty()
        || (is_regular_file(&dir.join("CMakeLists.txt"))
            && fs::read_to_string(dir.join("CMakeLists.txt"))
                .ok()
                .is_some_and(|t| {
                    let l = t.to_ascii_lowercase();
                    l.contains("cmake_minimum_required") || l.contains("project(")
                }))
    {
        out.push(UnmodeledManifest {
            dir: rel.to_path_buf(),
            manifest: "CMakeLists.txt",
            ecosystem: "cmake",
            reason: format!(
                "CMake project in `{loc}` uses `BUILD.anneal` to avoid colliding with `build/`, and needs explicit build/test targets."
            ),
            next_step: "Model C/C++ compilation and tests explicitly with `genrule` and `command_test` in `BUILD.anneal`.".to_owned(),
        });
    }
    if !is_regular_file(&dir.join("pyproject.toml")) {
        for (manifest, detail) in [
            (
                "requirements.txt",
                "uses `requirements.txt` without `pyproject.toml`/`uv.lock`",
            ),
            (
                "setup.py",
                "uses legacy `setup.py` without `pyproject.toml`/`uv.lock`",
            ),
            ("Pipfile", "uses Pipenv (`Pipfile`) without `uv.lock`"),
        ] {
            if is_regular_file(&dir.join(manifest)) {
                out.push(UnmodeledManifest {
                    dir: rel.to_path_buf(),
                    manifest,
                    ecosystem: "python",
                    reason: format!("`{loc}` {detail}."),
                    next_step: format!(
                        "Keep native Python tooling or migrate `{loc}` to `pyproject.toml` + offline-locked `uv.lock`."
                    ),
                });
                break;
            }
        }
    }
}

fn is_under_cargo_root(rel: &Path, roots: &[CargoRoot]) -> bool {
    roots.iter().any(|anc| {
        let sub = if anc.dir.as_os_str().is_empty() {
            rel
        } else if let Ok(s) = rel.strip_prefix(&anc.dir) {
            s
        } else {
            return false;
        };
        !path_matches_any_glob(sub, &anc.excludes)
    })
}

/// Skip auto-scaffolding `.ncl` files in test/benchmark/fixture/example directories
/// or inside Cargo workspace member crates (where emitting a nested BUILD file would
/// exclude member crate files from the enclosing `cargo_workspace`).
fn should_skip_nickel_auto_scaffold(root: &Path, rel: &Path, cargo_roots: &[CargoRoot]) -> bool {
    if rel.as_os_str().is_empty() {
        return false;
    }
    const NON_CONFIG_NICKEL_DIRS: &[&str] = &[
        "tests",
        "test",
        "benches",
        "bench",
        "benchmarks",
        "fixtures",
        "fixture",
        "snapshot",
        "snapshots",
        "testdata",
        "examples",
        "example-configs",
        "samples",
    ];
    for comp in rel.components() {
        if let Component::Normal(seg) = comp {
            if let Some(s) = seg.to_str() {
                if NON_CONFIG_NICKEL_DIRS
                    .iter()
                    .any(|d| s.eq_ignore_ascii_case(d))
                {
                    return true;
                }
            }
        }
    }
    // Check if `rel` is inside a Cargo workspace member crate (i.e., owned by an
    // ancestor Cargo root AND some non-root directory from that root down to `rel`
    // contains its own `Cargo.toml`).
    for anc in cargo_roots {
        let sub = if anc.dir.as_os_str().is_empty() {
            rel
        } else if let Ok(s) = rel.strip_prefix(&anc.dir) {
            s
        } else {
            continue;
        };
        if sub.as_os_str().is_empty() || path_matches_any_glob(sub, &anc.excludes) {
            continue;
        }
        let mut probe = if anc.dir.as_os_str().is_empty() {
            root.to_path_buf()
        } else {
            root.join(&anc.dir)
        };
        for comp in sub.components() {
            probe.push(comp);
            if is_regular_file(&probe.join("Cargo.toml")) {
                return true;
            }
        }
    }
    false
}

fn is_member_of_skipped_node_ws(rel: &Path, workspaces: &[NodeWorkspaceBoundary]) -> bool {
    workspaces.iter().any(|ws| {
        let Ok(sub) = rel.strip_prefix(&ws.dir) else {
            return false;
        };
        !sub.as_os_str().is_empty() && path_matches_any_glob(sub, &ws.patterns)
    })
}

fn path_matches_any_glob(rel: &Path, patterns: &[String]) -> bool {
    let rel_str = rel.to_string_lossy().replace('\\', "/");
    let rel_str = rel_str.trim_matches('/');
    if rel_str.is_empty() || patterns.is_empty() {
        return false;
    }
    let mut matched = false;
    for raw in patterns {
        let (neg, pat) = match raw.strip_prefix('!') {
            Some(p) => (true, p),
            None => (false, raw.as_str()),
        };
        let pat = pat.trim_start_matches("./").trim_matches('/');
        if pat.is_empty() {
            continue;
        }
        let hit = if let Some(prefix) = pat.strip_suffix("/**") {
            rel_str == prefix || rel_str.starts_with(&format!("{prefix}/"))
        } else if let Some(prefix) = pat.strip_suffix("/*") {
            rel_str
                .strip_prefix(prefix)
                .and_then(|r| r.strip_prefix('/'))
                .is_some_and(|r| !r.is_empty() && !r.contains('/'))
        } else if pat == "*" {
            !rel_str.contains('/')
        } else {
            rel_str == pat || rel_str.starts_with(&format!("{pat}/"))
        };
        if hit {
            matched = !neg;
        }
    }
    matched
}

fn has_any_manifest(dir: &Path) -> bool {
    is_regular_file(&dir.join("Cargo.toml"))
        || is_regular_file(&dir.join("package.json"))
        || is_regular_file(&dir.join("pyproject.toml"))
}

pub(crate) fn is_regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.is_file())
        .unwrap_or(false)
}

fn is_under_any_root(rel: &Path, roots: &[PathBuf]) -> bool {
    roots
        .iter()
        .any(|anc| anc.as_os_str().is_empty() || rel.starts_with(anc))
}

pub(crate) fn display_rel(rel: &Path) -> String {
    if rel.as_os_str().is_empty() {
        ".".to_owned()
    } else {
        rel.to_string_lossy().replace('\\', "/")
    }
}

fn is_valid_package_segment(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}
fn normalize_package_rel_path(raw: &str) -> Option<String> {
    let p = Path::new(raw);
    if p.is_absolute() {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    for comp in p.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(s) => parts.push(s.to_str()?.to_owned()),
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(parts.join("/"))
}

/// Returns `true` if `candidate`, resolved relative to `base_rel` inside a package root,
/// is absolute or traverses above the package root via `..`.
fn path_escapes_base(base_rel: &Path, candidate: &Path) -> bool {
    if candidate.is_absolute() {
        return true;
    }
    let mut depth: isize = 0;
    for comp in base_rel.components().chain(candidate.components()) {
        match comp {
            Component::CurDir => {}
            Component::Normal(_) => depth += 1,
            Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    return true;
                }
            }
            Component::RootDir | Component::Prefix(_) => return true,
        }
    }
    false
}
// ---------------------------------------------------------------------------
// Naming & Starlark formatting helpers
// ---------------------------------------------------------------------------

fn claim_unique_name(used: &mut BTreeSet<String>, base: String, suffix: Option<&str>) -> String {
    if used.insert(base.clone()) {
        return base;
    }
    if let Some(sfx) = suffix {
        let with_suffix = format!("{base}_{sfx}");
        if used.insert(with_suffix.clone()) {
            return with_suffix;
        }
        for n in 2.. {
            let candidate = format!("{with_suffix}_{n}");
            if used.insert(candidate.clone()) {
                return candidate;
            }
        }
    }
    for n in 2.. {
        let candidate = format!("{base}_{n}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
    }
    unreachable!("unbounded counter always finds an unused target name")
}

fn dir_fallback_name(dir: &Path, rel: &Path, default: &str) -> String {
    let candidate = if rel.as_os_str().is_empty() {
        dir.file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.starts_with('.'))
    } else {
        rel.file_name().and_then(|n| n.to_str())
    };
    candidate
        .map(sanitize_target_name)
        .filter(|s| !s.is_empty() && s != "target")
        .unwrap_or_else(|| default.to_owned())
}

fn sanitize_target_name(raw: &str) -> String {
    let mapped: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    // `anneal_core::Label` requires target names to start with `[a-zA-Z0-9_]`.
    let trimmed = mapped.trim_start_matches(['-', '.']);
    if trimmed.is_empty() {
        "target".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn starlark_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projects_is_unblocked_by_build_dir_and_blocked_by_build_anneal() {
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path();
        fs::create_dir_all(root.join("build")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();

        let detected = projects(root);
        assert_eq!(detected.len(), 1);
        assert_eq!(detected[0].dir, PathBuf::new());
        assert_eq!(detected[0].manifest, "Cargo.toml");
        assert_eq!(detected[0].starter.as_deref(), Some("//:demo"));

        // Once BUILD.anneal exists, projects() marks it blocked with a note citing BUILD.anneal.
        fs::write(
            root.join("BUILD.anneal"),
            "cargo_workspace(name = \"demo\")\n",
        )
        .unwrap();
        let blocked = projects(root);
        assert_eq!(blocked.len(), 1);
        assert_eq!(blocked[0].starter, None);
        assert!(
            blocked[0]
                .notes
                .iter()
                .any(|n| n.contains("BUILD.anneal already exists")),
            "{:?}",
            blocked[0].notes
        );
    }
}
