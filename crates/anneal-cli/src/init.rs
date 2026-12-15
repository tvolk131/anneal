//! `anneal init`: non-destructive workspace scaffolding.
//!
//! Scans an existing repository for Cargo workspaces, pnpm workspaces,
//! offline-locked uv Python workspaces, and Nickel files and emits starter
//! `BUILD` file(s) and `anneal.toml` **without ever overwriting existing
//! files**.

use std::collections::{BTreeMap, BTreeSet};
mod build_file;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};

use anneal_loader::is_build_file_name;

use crate::toolchain_cmd::{self, AddOptions};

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

const PYTHON_RESERVED_DIRS: &[&str] = &[".venv", ".anneal-python", "dist"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedToolchain {
    pub preset: String,
    pub version: String,
    pub source: String,
}

pub fn detect_toolchain_hints(root: &Path) -> Vec<DetectedToolchain> {
    let mut hints = Vec::new();

    // Rust: `rust-toolchain.toml` or `rust-toolchain`
    if let Ok(text) = fs::read_to_string(root.join("rust-toolchain.toml")) {
        if let Ok(val) = text.parse::<toml::Value>() {
            if let Some(ch) = val
                .get("toolchain")
                .and_then(|t| t.get("channel"))
                .and_then(|c| c.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                hints.push(DetectedToolchain {
                    preset: "rust".to_owned(),
                    version: ch.to_owned(),
                    source: "rust-toolchain.toml".to_owned(),
                });
            }
        }
    } else if let Ok(text) = fs::read_to_string(root.join("rust-toolchain")) {
        if let Some(ch) = text.lines().next().map(str::trim).filter(|s| !s.is_empty()) {
            hints.push(DetectedToolchain {
                preset: "rust".to_owned(),
                version: ch.to_owned(),
                source: "rust-toolchain".to_owned(),
            });
        }
    }

    // Node: `.node-version` or `.nvmrc`
    for file in [".node-version", ".nvmrc"] {
        if let Ok(text) = fs::read_to_string(root.join(file)) {
            if let Some(raw) = text.lines().next().map(str::trim).filter(|s| !s.is_empty()) {
                let ver = raw.strip_prefix('v').unwrap_or(raw);
                if ver.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                    hints.push(DetectedToolchain {
                        preset: "node".to_owned(),
                        version: ver.to_owned(),
                        source: file.to_owned(),
                    });
                    break;
                }
            }
        }
    }

    let immediate_dirs = immediate_child_dirs(root);

    // pnpm: root or immediate subdir `package.json` `"packageManager": "pnpm@10.6.0"`
    let mut pkg_candidates = vec![root.join("package.json")];
    for dir in &immediate_dirs {
        pkg_candidates.push(dir.join("package.json"));
    }
    for pkg_path in pkg_candidates {
        if let Ok(text) = fs::read_to_string(&pkg_path) {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) {
                if let Some(pm) = val.get("packageManager").and_then(|v| v.as_str()) {
                    if let Some(ver) = pm.strip_prefix("pnpm@") {
                        let clean = ver.split('+').next().unwrap_or(ver).trim();
                        if !clean.is_empty() {
                            let rel = pkg_path
                                .strip_prefix(root)
                                .unwrap_or(&pkg_path)
                                .display()
                                .to_string();
                            hints.push(DetectedToolchain {
                                preset: "pnpm".to_owned(),
                                version: clean.to_owned(),
                                source: rel,
                            });
                            break;
                        }
                    }
                }
            }
        }
    }

    // uv: exact version pin in root or immediate subdir `pyproject.toml`
    // (`[tool.uv] required-version = "==0.11.16"` or `"0.11.16"`).
    let mut py_candidates = vec![root.join("pyproject.toml")];
    for dir in &immediate_dirs {
        py_candidates.push(dir.join("pyproject.toml"));
    }
    for py_path in py_candidates {
        if let Ok(text) = fs::read_to_string(&py_path) {
            if let Ok(val) = text.parse::<toml::Value>() {
                if let Some(req) = val
                    .get("tool")
                    .and_then(|t| t.get("uv"))
                    .and_then(|u| u.get("required-version"))
                    .and_then(|v| v.as_str())
                {
                    if let Some(ver) = parse_exact_semver(req) {
                        let rel = py_path
                            .strip_prefix(root)
                            .unwrap_or(&py_path)
                            .display()
                            .to_string();
                        hints.push(DetectedToolchain {
                            preset: "uv".to_owned(),
                            version: ver,
                            source: rel,
                        });
                        break;
                    }
                }
            }
        }
    }

    // Go: `go.mod` `go 1.24.1`
    if let Ok(text) = fs::read_to_string(root.join("go.mod")) {
        for line in text.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("go ") {
                let ver = rest.trim();
                if ver.split('.').count() >= 3 {
                    hints.push(DetectedToolchain {
                        preset: "go".to_owned(),
                        version: ver.to_owned(),
                        source: "go.mod".to_owned(),
                    });
                }
                break;
            }
        }
    }

    hints
}

fn immediate_child_dirs(root: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(rd) = fs::read_dir(root) {
        for entry in rd.flatten() {
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                let name = entry.file_name();
                if let Some(s) = name.to_str() {
                    if !s.starts_with('.') && !SKIP_DIRS.contains(&s) {
                        let path = entry.path();
                        if !path.join("anneal.toml").is_file() {
                            dirs.push(path);
                        }
                    }
                }
            }
        }
    }
    dirs.sort();
    dirs
}

pub(crate) fn parse_exact_semver(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let ver = trimmed.strip_prefix("==").unwrap_or(trimmed).trim();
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

#[derive(Default)]
struct Scan {
    planned: BTreeMap<PathBuf, String>,
    projects: Vec<Project>,
    notes: Vec<String>,
    existing_build: bool,
}

pub(crate) fn projects(root: &Path) -> Vec<Project> {
    scan(root, None, false).projects
}

fn scan(root: &Path, only: Option<&Path>, scaffold: bool) -> Scan {
    let mut projects = Vec::new();
    let mut planned: BTreeMap<PathBuf, String> = BTreeMap::new();
    let mut notes: Vec<String> = Vec::new();

    // Scan root + subdirectories (up to depth 2) for Cargo / pnpm / Python / Nickel.
    let mut candidate_dirs = vec![PathBuf::new()];
    collect_candidate_dirs(root, Path::new(""), 0, 2, &mut candidate_dirs, &mut notes);

    // Track workspace roots top-down so member crates/packages never receive
    // duplicate nested workspace targets.
    let mut cargo_roots: Vec<PathBuf> = Vec::new();
    let mut pnpm_roots: Vec<PathBuf> = Vec::new();
    let mut python_roots: Vec<PathBuf> = Vec::new();
    let mut emitted_python = false;
    let mut existing_build = false;
    let in_git_repo = scaffold
        && root
            .ancestors()
            .any(|dir| dir.join(".git").symlink_metadata().is_ok());

    for rel in candidate_dirs {
        // Inspect ancestors to avoid scaffolding a workspace member by itself.
        if only.is_some_and(|selected| !selected.starts_with(&rel)) {
            continue;
        }
        let dir = if rel.as_os_str().is_empty() {
            root.to_path_buf()
        } else {
            root.join(&rel)
        };
        // Native command discovery has no reason to read ignore files or
        // launch Git for each manifest when it won't create any files.
        if !scaffold && !has_any_manifest(&dir) {
            continue;
        }
        let state = build_file::inspect(root, &rel, &dir, scaffold, in_git_repo);
        existing_build |= state.existing();
        let (build_rel, blocked) = state.destination(&rel);
        let mut stanzas = Vec::new();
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

        // 1. Cargo workspace / package (only when not inside an ancestor Cargo workspace).
        if is_regular_file(&dir.join("Cargo.toml")) && !is_under_any_root(&rel, &cargo_roots) {
            let before = notes.len();
            let mut proposed = None;
            match inspect_cargo_dir(&dir, &rel, &build_rel, &mut notes) {
                CargoInspection::Emit(cargo) => {
                    cargo_roots.push(rel.clone());
                    let name = claim_unique_name(&mut used_names, cargo.target_name, None);
                    proposed = Some(name.clone());
                    stanzas.push(format!("cargo_workspace(name = {})\n", starlark_str(&name)));
                }
                CargoInspection::SkipOwningSubtree => {
                    cargo_roots.push(rel.clone());
                }
                CargoInspection::Skip => {}
            }
            record("Cargo.toml", proposed, &notes[before..]);
        }

        // 2. pnpm workspace (`package.json` + `pnpm-lock.yaml`, not inside an ancestor pnpm workspace).
        if is_regular_file(&dir.join("package.json")) && !is_under_any_root(&rel, &pnpm_roots) {
            let before = notes.len();
            let mut proposed = None;
            if let Some(pnpm) =
                inspect_pnpm_dir(&dir, &rel, &build_rel, !stanzas.is_empty(), &mut notes)
            {
                pnpm_roots.push(rel.clone());
                let name = claim_unique_name(&mut used_names, pnpm.target_name, Some("web"));
                proposed = Some(name.clone());
                stanzas.push(render_pnpm_stanza(&name, &pnpm.scripts));
            }
            record("package.json", proposed, &notes[before..]);
        }

        // 3. Python workspace (`pyproject.toml` + offline-compatible `uv.lock`,
        //    not inside an ancestor Python workspace).
        if is_regular_file(&dir.join("pyproject.toml")) && !is_under_any_root(&rel, &python_roots) {
            let before = notes.len();
            let mut proposed = None;
            if let Some(py) = inspect_python_dir(&dir, &rel, &mut notes) {
                python_roots.push(rel.clone());
                emitted_python = true;
                let name = claim_unique_name(&mut used_names, py.target_name, Some("python"));
                proposed = Some(name.clone());
                stanzas.push(render_python_stanza(&name, &py.srcs, py.test.as_deref()));
            }
            record("pyproject.toml", proposed, &notes[before..]);
        }

        if only.is_some_and(|selected| selected != rel) {
            continue;
        }

        if !scaffold {
            continue;
        }

        // 4. Top-level `.ncl` files in this directory.
        let mut ncl_files = Vec::new();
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
        ncl_files.sort();
        for file in ncl_files {
            let stem = Path::new(&file)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("config");
            let name = claim_unique_name(&mut used_names, sanitize_target_name(stem), Some("ncl"));
            stanzas.push(format!(
                "nickel_eval(\n    name = {},\n    src = {},\n)\n",
                starlark_str(&name),
                starlark_str(&file),
            ));
        }

        state.advise(&rel, !stanzas.is_empty(), &mut notes);
        if !stanzas.is_empty() {
            planned.insert(build_rel, stanzas.join("\n"));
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
        projects,
        notes,
        existing_build,
    }
}

pub fn run(
    root: &Path,
    dry_run: bool,
    pin_toolchains: bool,
    only: Option<&Path>,
) -> Result<i32, String> {
    // The optional toolchain writer updates a config in place. Refuse a
    // redirected destination before creating even the first BUILD file.
    if pin_toolchains && !dry_run {
        match fs::symlink_metadata(root.join("anneal.toml")) {
            Ok(meta) if !meta.is_file() => {
                return Err(
                    "cannot pin toolchains through a symlink or non-file anneal.toml".into(),
                );
            }
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(format!("checking anneal.toml: {error}"));
            }
            _ => {}
        }
    }
    let only = only.map(|p| p.strip_prefix(".").unwrap_or(p));
    let Scan {
        mut planned,
        notes,
        existing_build,
        ..
    } = scan(root, only, true);
    if let Some(dir) = only {
        if planned.is_empty() {
            return Err(format!("no starter BUILD for `{}`. Run `anneal init --dry-run` to see available directories and skips.", display_rel(dir)));
        }
    }

    // Always offer a starter `anneal.toml` at workspace root.
    planned.insert(PathBuf::from("anneal.toml"), starter_anneal_toml());

    let mut creates_build = false;
    let mut created = 0usize;
    let mut skipped = 0usize;
    for (rel, content) in &planned {
        let abs = root.join(rel);
        // Use symlink_metadata so existing files, directories, AND dangling symlinks
        // are never overwritten or followed.
        if fs::symlink_metadata(&abs).is_ok() {
            println!("  skipped  {} (already exists)", rel.display());
            skipped += 1;
            continue;
        }
        creates_build |= rel
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(is_build_file_name);
        if dry_run {
            println!("  would create  {}", rel.display());
            for line in content.lines() {
                println!("    | {line}");
            }
            created += 1;
        } else {
            if let Some(parent) = abs.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("creating `{}`: {e}", parent.display()))?;
            }
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&abs)
                .map_err(|e| format!("writing `{}`: {e}", abs.display()))?;
            file.write_all(content.as_bytes())
                .map_err(|e| format!("writing `{}`: {e}", abs.display()))?;
            println!("  created  {}", rel.display());
            created += 1;
        }
    }

    for note in &notes {
        println!("note: {note}");
    }

    // Friendly .gitignore check (never modifies .gitignore).
    let gitignore = root.join(".gitignore");
    let has_anneal_ignore = fs::read_to_string(&gitignore)
        .map(|s| {
            s.lines()
                .any(|l| l.trim() == ".anneal" || l.trim() == ".anneal/")
        })
        .unwrap_or(false);
    if !has_anneal_ignore {
        println!("note: add `.anneal/` to `.gitignore` so local build state stays untracked");
    }

    let hints = if only.is_none() {
        detect_toolchain_hints(root)
    } else {
        Vec::new()
    };
    if !hints.is_empty() {
        if pin_toolchains && !dry_run {
            for hint in &hints {
                println!(
                    "pinning detected toolchain `{} {}` (from {})...",
                    hint.preset, hint.version, hint.source
                );
                toolchain_cmd::add(
                    root,
                    AddOptions {
                        preset: hint.preset.clone(),
                        version: hint.version.clone(),
                        platforms: Vec::new(),
                    },
                )?;
            }
        } else {
            println!("detected toolchain version hints:");
            for hint in &hints {
                println!(
                    "  anneal toolchain add {} {}   # from {}",
                    hint.preset, hint.version, hint.source
                );
            }
            if !pin_toolchains {
                println!("tip: re-run with `anneal init --pin-toolchains` or run the commands above to pin them in anneal.toml");
            }
        }
    }

    println!("Use anneal rules RULE --examples for BUILD syntax and anneal config paths for local settings.");
    if !creates_build {
        let mode = if dry_run { "init (dry-run)" } else { "init" };
        println!("{mode} — no new BUILD targets. anneal.toml alone defines no targets.");
        if existing_build {
            println!("Run `anneal describe` to see targets in existing BUILD files.");
        } else {
            println!(
                "Review the notes above or use `anneal rules` to define a BUILD target manually."
            );
        }
    } else if dry_run {
        println!(
            "init (dry-run): would create {created} file(s), skipped {skipped} existing file(s)"
        );
    } else {
        println!("init ok — created {created} file(s), skipped {skipped} existing file(s)");
    }
    Ok(0)
}

fn collect_candidate_dirs(
    root: &Path,
    rel: &Path,
    depth: usize,
    max_depth: usize,
    out: &mut Vec<PathBuf>,
    notes: &mut Vec<String>,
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
    for entry in rd.flatten() {
        // `file_type()` does not follow symlinks, avoiding cycles and workspace escape.
        if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let name = entry.file_name();
        let Some(s) = name.to_str() else {
            continue;
        };
        if s.starts_with('.') || SKIP_DIRS.contains(&s) {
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
        out.push(child.clone());
        collect_candidate_dirs(root, &child, depth + 1, max_depth, out, notes);
    }
}

fn has_any_manifest(dir: &Path) -> bool {
    is_regular_file(&dir.join("Cargo.toml"))
        || is_regular_file(&dir.join("package.json"))
        || is_regular_file(&dir.join("pyproject.toml"))
}

fn is_regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.is_file())
        .unwrap_or(false)
}

fn is_under_any_root(rel: &Path, roots: &[PathBuf]) -> bool {
    roots
        .iter()
        .any(|anc| anc.as_os_str().is_empty() || rel.starts_with(anc))
}

fn display_rel(rel: &Path) -> String {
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

// ---------------------------------------------------------------------------
// Cargo workspace inspection
// ---------------------------------------------------------------------------

struct CargoCandidate {
    target_name: String,
}

enum CargoInspection {
    Emit(CargoCandidate),
    /// Manifest defines a `[workspace]` that could not be safely scaffolded;
    /// still suppress scaffolding nested member crates underneath it.
    SkipOwningSubtree,
    Skip,
}

fn inspect_cargo_dir(
    dir: &Path,
    rel: &Path,
    build_rel: &Path,
    notes: &mut Vec<String>,
) -> CargoInspection {
    let loc = display_rel(rel);
    let manifest_path = dir.join("Cargo.toml");
    let text = match fs::read_to_string(&manifest_path) {
        Ok(t) => t,
        Err(e) => {
            notes.push(format!("skipped Cargo.toml in `{loc}`: {e}"));
            return CargoInspection::Skip;
        }
    };
    let val = match text.parse::<toml::Value>() {
        Ok(toml::Value::Table(t)) => toml::Value::Table(t),
        Ok(_) => {
            notes.push(format!(
                "skipped Cargo.toml in `{loc}`: manifest root must be a TOML table"
            ));
            return CargoInspection::Skip;
        }
        Err(e) => {
            notes.push(format!("skipped Cargo.toml in `{loc}`: invalid TOML ({e})"));
            return CargoInspection::Skip;
        }
    };

    let workspace_tbl = val.get("workspace").and_then(toml::Value::as_table);
    let package_tbl = val.get("package").and_then(toml::Value::as_table);
    let package_name = package_tbl
        .and_then(|p| p.get("name"))
        .and_then(toml::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let skip_result = if workspace_tbl.is_some() {
        CargoInspection::SkipOwningSubtree
    } else {
        CargoInspection::Skip
    };

    if workspace_tbl.is_none() && package_name.is_none() {
        notes.push(format!(
            "skipped Cargo.toml in `{loc}`: missing `[package]` name or `[workspace]`"
        ));
        return skip_result;
    }

    // A `[package]` that explicitly points to an outer workspace or inherits
    // workspace fields (`*.workspace = true`) is a member, not a standalone root.
    if workspace_tbl.is_none() {
        if let Some(ws_ref) = package_tbl
            .and_then(|p| p.get("workspace"))
            .and_then(toml::Value::as_str)
        {
            notes.push(format!(
                "skipped Cargo.toml in `{loc}`: package belongs to external workspace `{ws_ref}`"
            ));
            return CargoInspection::Skip;
        }
        if cargo_manifest_uses_workspace_inheritance(&val) {
            notes.push(format!(
                "skipped Cargo.toml in `{loc}`: manifest inherits from an enclosing Cargo workspace (`workspace = true`)"
            ));
            return CargoInspection::Skip;
        }
    }

    // Virtual workspace must declare at least one member.
    if let Some(ws) = workspace_tbl {
        if package_name.is_none() {
            let member_count = ws
                .get("members")
                .and_then(toml::Value::as_array)
                .map(|arr| arr.iter().filter_map(toml::Value::as_str).count())
                .unwrap_or(0);
            if member_count == 0 {
                notes.push(format!(
                    "skipped Cargo.toml in `{loc}`: virtual `[workspace]` has no members"
                ));
                return skip_result;
            }
        }
    }

    // Ensure `[workspace].members` do not escape the package directory.
    let mut member_dirs: Vec<PathBuf> = Vec::new();
    if let Some(ws) = workspace_tbl {
        if let Some(members) = ws.get("members").and_then(toml::Value::as_array) {
            for member in members.iter().filter_map(toml::Value::as_str) {
                if path_escapes_base(Path::new(""), Path::new(member)) {
                    notes.push(format!(
                        "skipped Cargo.toml in `{loc}`: workspace member `{member}` escapes the package directory"
                    ));
                    return skip_result;
                }
                let mut prefix = dir.to_path_buf();
                for part in Path::new(member).components() {
                    prefix.push(part);
                    if prefix.symlink_metadata().is_ok_and(|m| m.is_symlink()) {
                        notes.push(format!("skipped Cargo.toml in `{loc}`: workspace member `{member}` crosses a symlink"));
                        return skip_result;
                    }
                }
                collect_cargo_member_dirs(dir, member, &mut member_dirs);
            }
        }
    }

    // Ensure root manifest path dependencies do not escape the package directory.
    if let Some(escaping) = find_escaping_cargo_path_dep(&val, Path::new("")) {
        notes.push(format!(
            "skipped Cargo.toml in `{loc}`: path dependency `{escaping}` escapes the package directory"
        ));
        return skip_result;
    }

    // Ensure workspace member path dependencies stay inside this Cargo workspace root.
    for member_rel in &member_dirs {
        let member_manifest = dir.join(member_rel).join("Cargo.toml");
        if let Ok(m_text) = fs::read_to_string(&member_manifest) {
            if let Ok(m_val) = m_text.parse::<toml::Value>() {
                if let Some(escaping) = find_escaping_cargo_path_dep(&m_val, member_rel) {
                    notes.push(format!(
                        "skipped Cargo.toml in `{loc}`: member `{}` path dependency `{escaping}` escapes the workspace directory",
                        display_rel(member_rel)
                    ));
                    return skip_result;
                }
            }
        }
    }

    // Friendly readiness notes for Cargo's `--offline --locked` requirements.
    let has_lock = is_regular_file(&dir.join("Cargo.lock"));
    let has_vendor = dir.join("vendor").is_dir();
    if !has_lock && !has_vendor {
        notes.push(format!(
            "`{loc}` has no Cargo.lock; run `cargo generate-lockfile` before `anneal check` or `anneal build` (cargo_workspace runs with --offline --locked)"
        ));
    } else if has_lock && !has_vendor {
        if let Ok(lock_text) = fs::read_to_string(dir.join("Cargo.lock")) {
            if lock_text.contains("source = \"git+") {
                notes.push(format!(
                    "`{loc}` Cargo.lock includes Git dependencies; add `git_sources` pins in {} (see docs/cargo-git.md) or commit `vendor/`",
                    build_rel.display()
                ));
            }
        }
    }

    let target_name = match package_name {
        Some(name) => sanitize_target_name(name),
        None => dir_fallback_name(dir, rel, "workspace"),
    };
    CargoInspection::Emit(CargoCandidate { target_name })
}

fn cargo_manifest_uses_workspace_inheritance(manifest: &toml::Value) -> bool {
    let has_ws_true = |tbl: &toml::map::Map<String, toml::Value>| {
        tbl.values().any(|v| {
            v.as_table()
                .and_then(|t| t.get("workspace"))
                .and_then(toml::Value::as_bool)
                == Some(true)
        })
    };
    if let Some(pkg) = manifest.get("package").and_then(toml::Value::as_table) {
        if has_ws_true(pkg) {
            return true;
        }
    }
    if manifest
        .get("lints")
        .and_then(toml::Value::as_table)
        .and_then(|t| t.get("workspace"))
        .and_then(toml::Value::as_bool)
        == Some(true)
    {
        return true;
    }
    for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
        if let Some(tbl) = manifest.get(section).and_then(toml::Value::as_table) {
            if has_ws_true(tbl) {
                return true;
            }
        }
    }
    false
}

fn collect_cargo_member_dirs(root: &Path, member: &str, out: &mut Vec<PathBuf>) {
    let glob_prefix = if member == "*" {
        Some("")
    } else {
        member.strip_suffix("/*")
    };
    match glob_prefix {
        Some(prefix) => {
            let base = if prefix.is_empty() {
                root.to_path_buf()
            } else {
                root.join(prefix)
            };
            if let Ok(rd) = fs::read_dir(&base) {
                let mut entries: Vec<PathBuf> = rd
                    .flatten()
                    .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
                    .map(|e| {
                        let name = e.file_name();
                        if prefix.is_empty() {
                            PathBuf::from(name)
                        } else {
                            Path::new(prefix).join(name)
                        }
                    })
                    .filter(|rel| is_regular_file(&root.join(rel).join("Cargo.toml")))
                    .collect();
                entries.sort();
                out.extend(entries);
            }
        }
        None if member.contains('*') => {}
        None => {
            let rel = PathBuf::from(member);
            if is_regular_file(&root.join(&rel).join("Cargo.toml")) {
                out.push(rel);
            }
        }
    }
}

fn find_escaping_cargo_path_dep(manifest: &toml::Value, base_rel: &Path) -> Option<String> {
    let check_dep_table = |tbl: &toml::map::Map<String, toml::Value>| -> Option<String> {
        for dep_val in tbl.values() {
            if let Some(p) = dep_val.get("path").and_then(toml::Value::as_str) {
                if path_escapes_base(base_rel, Path::new(p)) {
                    return Some(p.to_owned());
                }
            }
        }
        None
    };

    for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
        if let Some(tbl) = manifest.get(section).and_then(toml::Value::as_table) {
            if let Some(p) = check_dep_table(tbl) {
                return Some(p);
            }
        }
    }
    if let Some(tbl) = manifest
        .get("workspace")
        .and_then(|w| w.get("dependencies"))
        .and_then(toml::Value::as_table)
    {
        if let Some(p) = check_dep_table(tbl) {
            return Some(p);
        }
    }
    if let Some(targets) = manifest.get("target").and_then(toml::Value::as_table) {
        for cfg_tbl in targets.values().filter_map(toml::Value::as_table) {
            for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
                if let Some(tbl) = cfg_tbl.get(section).and_then(toml::Value::as_table) {
                    if let Some(p) = check_dep_table(tbl) {
                        return Some(p);
                    }
                }
            }
        }
    }
    None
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
// pnpm workspace inspection
// ---------------------------------------------------------------------------

struct PnpmCandidate {
    target_name: String,
    scripts: BTreeMap<&'static str, &'static str>,
}

fn inspect_pnpm_dir(
    dir: &Path,
    rel: &Path,
    build_rel: &Path,
    cargo_present: bool,
    notes: &mut Vec<String>,
) -> Option<PnpmCandidate> {
    let loc = display_rel(rel);
    if !is_regular_file(&dir.join("pnpm-lock.yaml")) {
        if is_regular_file(&dir.join("pnpm-workspace.yaml")) {
            notes.push(format!(
                "`{loc}` has pnpm-workspace.yaml without pnpm-lock.yaml; run `pnpm install` to generate a lockfile before scaffolding pnpm_workspace"
            ));
        }
        return None;
    }

    let pkg_path = dir.join("package.json");
    let text = match fs::read_to_string(&pkg_path) {
        Ok(t) => t,
        Err(e) => {
            notes.push(format!("skipped package.json in `{loc}`: {e}"));
            return None;
        }
    };
    let val = match serde_json::from_str::<serde_json::Value>(&text) {
        Ok(v) if v.is_object() => v,
        Ok(_) => {
            notes.push(format!(
                "skipped package.json in `{loc}`: expected a JSON object"
            ));
            return None;
        }
        Err(e) => {
            notes.push(format!(
                "skipped package.json in `{loc}`: invalid JSON ({e})"
            ));
            return None;
        }
    };

    let target_name = pnpm_target_name(&val, dir, rel, cargo_present);
    let mut scripts = BTreeMap::new();

    if let Some(obj) = val.get("scripts").and_then(|s| s.as_object()) {
        let has_script = |k: &str| {
            obj.get(k)
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.trim().is_empty())
        };
        // `check` and `typecheck` are valid stamp-only build scripts in `pnpm_workspace`
        // (and populate `[check]` for `anneal check`). `test` maps directly to a test action.
        if has_script("check") {
            scripts.insert("check", "build");
        }
        if has_script("test") {
            scripts.insert("test", "test");
        }
        if has_script("typecheck") {
            scripts.insert("typecheck", "build");
        }
        if has_script("build") {
            notes.push(format!(
                "`{loc}` package.json defines a `build` script; add `\"build\": {{\"kind\": \"build\", \"output_dirs\": [\"<dir>\"]}}` in `{}` once its output directory is confirmed",
                build_rel.display()
            ));
        }
    }

    Some(PnpmCandidate {
        target_name,
        scripts,
    })
}

fn pnpm_target_name(
    val: &serde_json::Value,
    dir: &Path,
    rel: &Path,
    cargo_present: bool,
) -> String {
    if let Some(name) = val.get("name").and_then(|n| n.as_str()) {
        let base = sanitize_target_name(name.rsplit('/').next().unwrap_or(name));
        return if cargo_present {
            format!("{base}_web")
        } else {
            base
        };
    }
    if cargo_present {
        "web".to_owned()
    } else {
        dir_fallback_name(dir, rel, "web")
    }
}

fn render_pnpm_stanza(name: &str, scripts: &BTreeMap<&'static str, &'static str>) -> String {
    if scripts.is_empty() {
        return format!("pnpm_workspace(name = {})\n", starlark_str(name));
    }
    let mut out = format!(
        "pnpm_workspace(\n    name = {},\n    scripts = {{\n",
        starlark_str(name)
    );
    for (script_name, kind) in scripts {
        out.push_str(&format!(
            "        {}: {{\"kind\": {}}},\n",
            starlark_str(script_name),
            starlark_str(kind),
        ));
    }
    out.push_str("    },\n)\n");
    out
}

// ---------------------------------------------------------------------------
// Python workspace inspection (local/offline locked uv projects)
// ---------------------------------------------------------------------------

struct PythonCandidate {
    target_name: String,
    srcs: Vec<String>,
    test: Option<Vec<String>>,
}

fn inspect_python_dir(dir: &Path, rel: &Path, notes: &mut Vec<String>) -> Option<PythonCandidate> {
    let loc = display_rel(rel);
    if !is_regular_file(&dir.join("uv.lock")) {
        notes.push(format!(
            "`{loc}` has pyproject.toml without uv.lock; python_workspace requires a locked offline uv project (`uv lock --offline`, see anneal rules python_workspace --examples)"
        ));
        return None;
    }

    let pyproject_text = match fs::read_to_string(dir.join("pyproject.toml")) {
        Ok(t) => t,
        Err(e) => {
            notes.push(format!("skipped pyproject.toml in `{loc}`: {e}"));
            return None;
        }
    };
    let pyproject = match pyproject_text.parse::<toml::Value>() {
        Ok(toml::Value::Table(t)) => toml::Value::Table(t),
        Ok(_) => {
            notes.push(format!(
                "skipped pyproject.toml in `{loc}`: manifest root must be a TOML table"
            ));
            return None;
        }
        Err(e) => {
            notes.push(format!(
                "skipped pyproject.toml in `{loc}`: invalid TOML ({e})"
            ));
            return None;
        }
    };

    let lock_text = match fs::read_to_string(dir.join("uv.lock")) {
        Ok(t) => t,
        Err(e) => {
            notes.push(format!("skipped uv.lock in `{loc}`: {e}"));
            return None;
        }
    };
    let lock = match lock_text.parse::<toml::Value>() {
        Ok(toml::Value::Table(t)) => toml::Value::Table(t),
        Ok(_) => {
            notes.push(format!(
                "skipped uv.lock in `{loc}`: lockfile root must be a TOML table"
            ));
            return None;
        }
        Err(e) => {
            notes.push(format!("skipped uv.lock in `{loc}`: invalid TOML ({e})"));
            return None;
        }
    };

    let packages = match lock.get("package").and_then(toml::Value::as_array) {
        Some(pkgs) if !pkgs.is_empty() => pkgs,
        _ => {
            notes.push(format!(
                "skipped python_workspace in `{loc}`: uv.lock has no `[[package]]` entries"
            ));
            return None;
        }
    };

    let mut srcs = BTreeSet::new();
    let mut locked_names = BTreeSet::new();

    for pkg in packages {
        let pkg_name = pkg
            .get("name")
            .and_then(toml::Value::as_str)
            .unwrap_or("<unnamed>");
        locked_names.insert(pkg_name.to_ascii_lowercase());
        let Some(source) = pkg.get("source").and_then(toml::Value::as_table) else {
            notes.push(format!(
                "skipped python_workspace in `{loc}`: uv.lock package `{pkg_name}` has no `source` table"
            ));
            return None;
        };

        if let Some(editable_or_virtual) = source
            .get("editable")
            .or_else(|| source.get("virtual"))
            .and_then(toml::Value::as_str)
        {
            let Some(norm) = normalize_package_rel_path(editable_or_virtual) else {
                notes.push(format!(
                    "skipped python_workspace in `{loc}`: uv.lock workspace member `{pkg_name}` path `{editable_or_virtual}` escapes the package directory"
                ));
                return None;
            };
            if is_python_reserved(&norm) {
                notes.push(format!(
                    "skipped python_workspace in `{loc}`: uv.lock workspace member `{pkg_name}` uses reserved path `{norm}`"
                ));
                return None;
            }
            if !norm.is_empty() {
                let member_manifest = format!("{norm}/pyproject.toml");
                if !is_regular_file(&dir.join(&member_manifest)) {
                    notes.push(format!(
                        "skipped python_workspace in `{loc}`: uv.lock member manifest `{member_manifest}` is missing"
                    ));
                    return None;
                }
                srcs.insert(member_manifest);
            }
        } else if let Some(path_str) = source.get("path").and_then(toml::Value::as_str) {
            let Some(norm) = normalize_package_rel_path(path_str) else {
                notes.push(format!(
                    "skipped python_workspace in `{loc}`: uv.lock path dependency `{path_str}` escapes the package directory"
                ));
                return None;
            };
            if norm.is_empty() || is_python_reserved(&norm) {
                notes.push(format!(
                    "skipped python_workspace in `{loc}`: uv.lock path dependency `{path_str}` uses a reserved path"
                ));
                return None;
            }
            if !norm.ends_with(".whl") {
                notes.push(format!(
                    "skipped python_workspace in `{loc}`: uv.lock path dependency `{norm}` is not a `.whl` file (python_workspace runs uv sync with --no-build; see anneal rules python_workspace --examples)"
                ));
                return None;
            }
            if !is_regular_file(&dir.join(&norm)) {
                notes.push(format!(
                    "skipped python_workspace in `{loc}`: uv.lock references missing local wheel `{norm}` (commit it or wire it via `deps` routing manually; see anneal rules python_workspace --examples)"
                ));
                return None;
            }
            srcs.insert(norm);
        } else {
            let unsupported_kind = source
                .keys()
                .next()
                .map(String::as_str)
                .unwrap_or("unknown");
            notes.push(format!(
                "skipped python_workspace in `{loc}`: uv.lock package `{pkg_name}` uses unsupported `{unsupported_kind}` source. Keep using the project’s own test runner or lock dependencies as local wheels for offline builds (see anneal rules python_workspace --examples)"
            ));
            return None;
        }
    }

    // Include README referenced by `[project].readme` if it exists inside the package.
    if let Some(readme) = extract_pyproject_readme(&pyproject) {
        if let Some(norm) = normalize_package_rel_path(&readme) {
            if !norm.is_empty()
                && norm != "pyproject.toml"
                && norm != "uv.lock"
                && !is_python_reserved(&norm)
                && is_regular_file(&dir.join(&norm))
            {
                srcs.insert(norm);
            }
        }
    }

    // Collect Python source files (excluding automatic inputs and reserved directories).
    let mut py_files = Vec::new();
    collect_python_sources(dir, Path::new(""), &mut py_files);
    for py_file in &py_files {
        if py_file != "pyproject.toml" && py_file != "uv.lock" && !is_python_reserved(py_file) {
            srcs.insert(py_file.clone());
        }
    }

    let test = infer_python_test_args(dir, &loc, &py_files, &pyproject, &locked_names, notes);

    let target_name = pyproject
        .get("project")
        .and_then(|p| p.get("name"))
        .and_then(toml::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(sanitize_target_name)
        .unwrap_or_else(|| dir_fallback_name(dir, rel, "python"));

    Some(PythonCandidate {
        target_name,
        srcs: srcs.into_iter().collect(),
        test,
    })
}

fn extract_pyproject_readme(pyproject: &toml::Value) -> Option<String> {
    let readme = pyproject.get("project")?.get("readme")?;
    if let Some(s) = readme.as_str() {
        return Some(s.to_owned());
    }
    readme
        .as_table()
        .and_then(|t| t.get("file"))
        .and_then(toml::Value::as_str)
        .map(str::to_owned)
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

fn is_python_reserved(rel_posix: &str) -> bool {
    let first = rel_posix.split('/').next().unwrap_or("");
    PYTHON_RESERVED_DIRS.contains(&first)
}

fn collect_python_sources(root: &Path, rel: &Path, out: &mut Vec<String>) {
    let dir = if rel.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    let Ok(rd) = fs::read_dir(&dir) else {
        return;
    };
    let mut subdirs = Vec::new();
    let mut files = Vec::new();
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name();
        let Some(s) = name.to_str() else {
            continue;
        };
        if ft.is_dir() {
            if s.starts_with('.') || SKIP_DIRS.contains(&s) || PYTHON_RESERVED_DIRS.contains(&s) {
                continue;
            }
            let child_rel = if rel.as_os_str().is_empty() {
                PathBuf::from(s)
            } else {
                rel.join(s)
            };
            if is_regular_file(&root.join(&child_rel).join("anneal.toml")) {
                continue;
            }
            subdirs.push(child_rel);
        } else if ft.is_file() && (s.ends_with(".py") || s.ends_with(".pyi") || s == "py.typed") {
            let file_rel = if rel.as_os_str().is_empty() {
                s.to_owned()
            } else {
                format!("{}/{s}", display_rel(rel))
            };
            files.push(file_rel);
        }
    }
    files.sort();
    out.extend(files);
    subdirs.sort();
    for sub in subdirs {
        collect_python_sources(root, &sub, out);
    }
}

fn infer_python_test_args(
    dir: &Path,
    loc: &str,
    py_files: &[String],
    pyproject: &toml::Value,
    locked_names: &BTreeSet<String>,
    notes: &mut Vec<String>,
) -> Option<Vec<String>> {
    let mut root_tests = Vec::new();
    let mut dir_tests = Vec::new();
    for file in py_files {
        let file_name = file.rsplit('/').next().unwrap_or(file);
        if !file_name.starts_with("test_") || !file_name.ends_with(".py") {
            continue;
        }
        if !file.contains('/') {
            root_tests.push(file.as_str());
        } else if file.starts_with("tests/") {
            dir_tests.push(file.as_str());
        }
    }

    if root_tests.is_empty() && dir_tests.is_empty() {
        return None;
    }

    let mut uses_pytest = pyproject
        .get("tool")
        .and_then(|t| t.get("pytest"))
        .is_some();
    let mut uses_unittest = false;

    for rel_file in root_tests.iter().chain(dir_tests.iter()) {
        if let Ok(text) = fs::read_to_string(dir.join(rel_file)) {
            for line in text.lines() {
                if line_imports_module(line, "pytest") {
                    uses_pytest = true;
                }
                if line_imports_module(line, "unittest") {
                    uses_unittest = true;
                }
            }
        }
    }

    if uses_pytest && !locked_names.contains("pytest") {
        notes.push(format!(
            "`{loc}` tests appear to use pytest, which is not locked offline in uv.lock; omitted `test` attribute (configure `test = [...]` once a runner is locked)"
        ));
        return None;
    }

    if !uses_unittest {
        return None;
    }

    if !root_tests.is_empty() {
        Some(vec![
            "-m".to_owned(),
            "unittest".to_owned(),
            "discover".to_owned(),
        ])
    } else {
        Some(vec![
            "-m".to_owned(),
            "unittest".to_owned(),
            "discover".to_owned(),
            "-s".to_owned(),
            "tests".to_owned(),
        ])
    }
}

fn line_imports_module(line: &str, module: &str) -> bool {
    let trimmed = line.trim();
    if let Some(rest) = trimmed.strip_prefix("from ") {
        let head = rest.split_whitespace().next().unwrap_or("");
        return head == module || head.starts_with(&format!("{module}."));
    }
    if let Some(rest) = trimmed.strip_prefix("import ") {
        let before_comment = rest.split('#').next().unwrap_or(rest);
        return before_comment.split(',').any(|item| {
            let head = item.split_whitespace().next().unwrap_or("");
            head == module || head.starts_with(&format!("{module}."))
        });
    }
    false
}

fn render_python_stanza(name: &str, srcs: &[String], test: Option<&[String]>) -> String {
    let mut out = format!("python_workspace(\n    name = {},\n", starlark_str(name));
    if srcs.is_empty() {
        out.push_str("    srcs = [],\n");
    } else {
        out.push_str("    srcs = [\n");
        for src in srcs {
            out.push_str(&format!("        {},\n", starlark_str(src)));
        }
        out.push_str("    ],\n");
    }
    if let Some(args) = test {
        let rendered: Vec<String> = args.iter().map(|a| starlark_str(a)).collect();
        out.push_str(&format!("    test = [{}],\n", rendered.join(", ")));
    }
    out.push_str(")\n");
    out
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

fn starter_anneal_toml() -> String {
    "\
# Anneal workspace configuration.
#
# Toolchain resolution order:
#   1. ANNEAL_TOOLCHAIN_MANIFEST (Nix manifest, e.g. under `nix develop`)
#   2. Hash-pinned archive/binary entries below (`anneal toolchain add ...` / `pin ...`)
#   3. Explicit local-only opt-in: `--host-toolchains` or `provider = \"host\"`
#
# Example: pin an archive with `anneal toolchain pin mytool https://... --tool mytool=bin/mytool`

# Route generated inputs with deps or data. Keep generated copies out of Git.
# Optional for native tools: ignore the destination paths and run `anneal setup`.
# [[materialize]]
# target = \"//pkg:consumer\"

[toolchains]
# Uncomment for quick local-only experimentation without Nix or pinned archives:
# provider = \"host\"
"
    .to_owned()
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
