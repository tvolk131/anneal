//! Bounded, symlink-safe, read-only workspace scanner for `anneal audit`.
//!
//! Never follows symlinks, never executes project scripts, and enforces hard
//! limits on directory depth, directory count, file count, and per-file reads.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use serde::Serialize;

pub(super) const MAX_SCAN_DEPTH: usize = 6;
pub(super) const MAX_SCAN_DIRS: usize = 512;
pub(super) const MAX_SCAN_FILES: usize = 4096;
pub(super) const MAX_DIR_ENTRIES: usize = 1024;
pub(super) const MAX_MANIFEST_BYTES: usize = 256 * 1024;
pub(super) const MAX_LOCKFILE_BYTES: usize = 2 * 1024 * 1024;
pub(super) const MAX_HEADER_BYTES: usize = 2048;
const MAX_TRACKED_INDEX_ENTRIES: usize = 65_536;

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
    "env",
    "__pycache__",
    ".pytest_cache",
    ".ruff_cache",
    ".mypy_cache",
    ".tox",
    ".nox",
    "dist",
    "build",
    "out",
    ".next",
    ".nuxt",
    ".turbo",
    "coverage",
    "htmlcov",
    "site-packages",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScanStats {
    pub max_depth: usize,
    pub max_dirs: usize,
    pub max_files: usize,
    pub scanned_dirs: usize,
    pub scanned_files: usize,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

pub(crate) struct GitState {
    pub in_repo: bool,
    pub tracked_files: BTreeSet<String>,
    pub tracked_truncated: bool,
    pub git_note: Option<String>,
}

impl GitState {
    pub(crate) fn detect(root: &Path) -> Self {
        match anneal_query::changes::has_git_worktree(root) {
            Ok(false) => Self {
                in_repo: false,
                tracked_files: BTreeSet::new(),
                tracked_truncated: false,
                git_note: Some(
                    "not inside a Git worktree; Git tracking and ignore checks were skipped"
                        .to_owned(),
                ),
            },
            Err(e) => Self {
                in_repo: false,
                tracked_files: BTreeSet::new(),
                tracked_truncated: false,
                git_note: Some(format!("could not inspect Git worktree: {e}")),
            },
            Ok(true) => Self::load_tracked(root),
        }
    }

    fn load_tracked(root: &Path) -> Self {
        let out = Command::new("git")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .args(["-c", "core.quotePath=false", "ls-files", "-z"])
            .current_dir(root)
            .output();
        match out {
            Ok(output) if output.status.success() => {
                let mut tracked_files = BTreeSet::new();
                let mut truncated = false;
                for raw in output.stdout.split(|&b| b == 0) {
                    if raw.is_empty() {
                        continue;
                    }
                    if tracked_files.len() >= MAX_TRACKED_INDEX_ENTRIES {
                        truncated = true;
                        break;
                    }
                    if let Ok(s) = std::str::from_utf8(raw) {
                        if let Some(norm) = normalize_rel(s) {
                            tracked_files.insert(norm);
                        }
                    }
                }
                let git_note = truncated.then(|| {
                    format!(
                        "Git index exceeds {MAX_TRACKED_INDEX_ENTRIES} tracked entries; bulk header scan is bounded"
                    )
                });
                Self {
                    in_repo: true,
                    tracked_files,
                    tracked_truncated: truncated,
                    git_note,
                }
            }
            Ok(output) => Self {
                in_repo: false,
                tracked_files: BTreeSet::new(),
                tracked_truncated: false,
                git_note: Some(format!(
                    "git ls-files failed ({}); Git tracking checks were skipped",
                    String::from_utf8_lossy(&output.stderr).trim()
                )),
            },
            Err(e) => Self {
                in_repo: false,
                tracked_files: BTreeSet::new(),
                tracked_truncated: false,
                git_note: Some(format!(
                    "could not run git ls-files ({e}); Git tracking checks were skipped"
                )),
            },
        }
    }

    /// Batched tracked-file lookup for many relative paths at once.
    /// When the tracked index is complete, uses the in-memory `BTreeSet` with
    /// zero subprocesses; when truncated (> 65,536 entries), batches all paths
    /// into a single `git ls-files` invocation instead of one per path.
    pub(super) fn tracked_matches_batch<'a>(
        &self,
        root: &Path,
        rels: impl IntoIterator<Item = &'a str>,
    ) -> Option<BTreeMap<String, Vec<String>>> {
        if !self.in_repo {
            return None;
        }
        let mut norms = BTreeSet::new();
        for rel in rels {
            if let Some(norm) = normalize_rel(rel) {
                norms.insert(norm);
            }
        }
        let mut results: BTreeMap<String, Vec<String>> = BTreeMap::new();
        if norms.is_empty() {
            return Some(results);
        }
        if !self.tracked_truncated {
            for norm in norms {
                let prefix = format!("{norm}/");
                let mut matches = Vec::new();
                if self.tracked_files.contains(&norm) {
                    matches.push(norm.clone());
                }
                for path in self.tracked_files.range(prefix.clone()..) {
                    if path.starts_with(&prefix) {
                        matches.push(path.clone());
                    } else {
                        break;
                    }
                }
                results.insert(norm, matches);
            }
            return Some(results);
        }
        let targets: Vec<PathBuf> = norms.iter().map(PathBuf::from).collect();
        let found =
            anneal_query::changes::tracked(root, targets.iter().map(PathBuf::as_path)).ok()?;
        let mut normalized_found: BTreeSet<String> = BTreeSet::new();
        for p in found {
            if let Some(norm) = normalize_rel(&p.to_string_lossy()) {
                normalized_found.insert(norm);
            }
        }
        for norm in norms {
            let prefix = format!("{norm}/");
            let mut matches = Vec::new();
            if normalized_found.contains(&norm) {
                matches.push(norm.clone());
            }
            for path in normalized_found.range(prefix.clone()..) {
                if path.starts_with(&prefix) {
                    matches.push(path.clone());
                } else {
                    break;
                }
            }
            results.insert(norm, matches);
        }
        Some(results)
    }
}

pub(super) struct RawWalk {
    sources: Vec<String>,
    cargo_dirs: Vec<String>,
    package_json_dirs: Vec<String>,
    tox_configs: Vec<String>,
    pyproject_dirs: Vec<String>,
    cmake_dirs: Vec<String>,
    make_or_just_files: Vec<String>,
    openapi_configs: Vec<String>,
    openapi_specs: Vec<String>,
    generator_scripts: Vec<String>,
    contract_files: Vec<String>,
    walked_text_files: Vec<String>,
    ci_workflows: Vec<String>,
    scanned_dirs: usize,
    scanned_files: usize,
    truncated: bool,
    skipped_symlinks: usize,
}

pub(super) struct WorkspaceScan {
    pub sources: Vec<String>,
    pub ignored: BTreeSet<String>,
    pub git: GitState,
    pub cargo_dirs: Vec<String>,
    pub package_json_dirs: Vec<String>,
    pub pyproject_dirs: Vec<String>,
    pub cmake_dirs: Vec<String>,
    pub make_or_just_files: Vec<String>,
    pub openapi_configs: Vec<String>,
    pub openapi_specs: Vec<String>,
    pub generator_scripts: Vec<String>,
    pub tox_configs: Vec<String>,
    pub ci_workflows: Vec<String>,
    pub contract_files: Vec<String>,
    pub header_candidates: Vec<String>,
    pub stats: ScanStats,
}

/// Hard limits for [`walk_bounded`]. Callers choose their own budget, every
/// other traversal rule (no symlinks, skipped tool/output directories, nested
/// workspace boundaries, sorted entries) is shared.
#[derive(Debug, Clone, Copy)]
pub(crate) struct WalkLimits {
    pub max_depth: usize,
    pub max_dirs: usize,
    pub max_files: usize,
    pub max_dir_entries: usize,
}

/// Budget used by `anneal audit`.
pub(super) const AUDIT_WALK_LIMITS: WalkLimits = WalkLimits {
    max_depth: MAX_SCAN_DEPTH,
    max_dirs: MAX_SCAN_DIRS,
    max_files: MAX_SCAN_FILES,
    max_dir_entries: MAX_DIR_ENTRIES,
};

/// Counters from a [`walk_bounded`] traversal.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct WalkStats {
    pub dirs: usize,
    pub files: usize,
    pub truncated: bool,
    pub skipped_symlinks: usize,
}

/// Whether a directory name is pruned from every read-only workspace walk.
pub(crate) fn is_skipped_dir(name: &str) -> bool {
    name.starts_with('.') || SKIP_DIRS.contains(&name)
}

/// Whether any segment of a relative path lies in a pruned directory.
fn in_skipped_dir(rel: &str) -> bool {
    rel.split('/')
        .any(|seg| SKIP_DIRS.contains(&seg) || seg == ".git")
}

/// Lockfiles, build declarations, docs and minified bundles are never treated
/// as generated-source candidates, whatever extension policy a caller applies.
pub(crate) fn is_excluded_source_path(rel: &str) -> bool {
    if in_skipped_dir(rel) {
        return true;
    }
    let name = rel.rsplit('/').next().unwrap_or(rel);
    matches!(
        name,
        "Cargo.lock"
            | "package-lock.json"
            | "pnpm-lock.yaml"
            | "yarn.lock"
            | "uv.lock"
            | "poetry.lock"
            | "bun.lock"
            | "BUILD"
            | "BUILD.anneal"
            | "anneal.toml"
            | "LICENSE"
            | "README.md"
    ) || name.ends_with(".lock")
        || name.ends_with(".min.js")
        || name.ends_with(".min.css")
        || name.ends_with(".map")
}

/// Bounded, symlink-safe, breadth-first filesystem walk shared by `audit` and
/// `init`. Visits each regular file as `(rel_dir, name, rel_path)` in sorted
/// order. Never follows symlinks and stops at nested standalone Anneal
/// workspaces and CMake build directories (matching
/// `anneal_loader::load_workspace`).
pub(crate) fn walk_bounded(
    root: &Path,
    limits: WalkLimits,
    mut visit: impl FnMut(&str, &str, &str),
) -> WalkStats {
    let mut stats = WalkStats::default();
    let mut queue = VecDeque::from([(String::new(), 0usize)]);

    while let Some((rel_dir, depth)) = queue.pop_front() {
        if stats.dirs >= limits.max_dirs {
            stats.truncated = true;
            break;
        }
        // A queued directory or its parent can change while visiting siblings.
        let Some(abs_dir) = safe_real_dir(root, &rel_dir) else {
            continue;
        };
        let Ok(rd) = fs::read_dir(abs_dir) else {
            continue;
        };
        stats.dirs += 1;

        let mut entries: Vec<(OsString, Option<fs::FileType>)> = Vec::new();
        for (idx, item) in rd.enumerate() {
            if idx >= limits.max_dir_entries {
                stats.truncated = true;
                break;
            }
            if let Ok(entry) = item {
                entries.push((entry.file_name(), entry.file_type().ok()));
            }
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));

        if !rel_dir.is_empty()
            && entries.iter().any(|(name, ft)| {
                ft.is_some_and(|ft| ft.is_file())
                    && (name == "anneal.toml" || name == "CMakeCache.txt")
            })
        {
            continue;
        }

        for (raw_name, ft) in entries {
            let Some(ft) = ft else {
                continue;
            };
            if ft.is_symlink() {
                stats.skipped_symlinks += 1;
                continue;
            }
            let Ok(name) = raw_name.into_string() else {
                continue;
            };
            let rel_path = join_rel(&rel_dir, &name);
            if ft.is_dir() {
                if is_skipped_dir(&name) {
                    continue;
                }
                if depth < limits.max_depth {
                    queue.push_back((rel_path, depth + 1));
                } else {
                    stats.truncated = true;
                }
                continue;
            }
            if !ft.is_file() {
                continue;
            }
            if stats.files >= limits.max_files {
                stats.truncated = true;
                continue;
            }
            stats.files += 1;
            visit(&rel_dir, &name, &rel_path);
        }
    }
    stats
}

/// Sort and deduplicate each collected path list in place.
pub(crate) fn sort_dedup_all(lists: &mut [&mut Vec<String>]) {
    for list in lists.iter_mut() {
        list.sort();
        list.dedup();
    }
}

/// Bounded, symlink-safe filesystem walk (no Git subprocesses), designed to run
/// concurrently with [`GitState::detect`] and [`super::graph::GraphContext::load`].
pub(super) fn walk_workspace_tree(root: &Path) -> RawWalk {
    let mut cargo_dirs = Vec::new();
    let mut package_json_dirs = Vec::new();
    let mut tox_configs = Vec::new();
    let mut pyproject_dirs = Vec::new();
    let mut cmake_dirs = Vec::new();
    let mut make_or_just_files = Vec::new();
    let mut openapi_configs = Vec::new();
    let mut openapi_specs = Vec::new();
    let mut generator_scripts = Vec::new();
    let mut contract_files = Vec::new();
    let mut walked_text_files = Vec::new();
    let mut sources = Vec::new();

    let stats = walk_bounded(root, AUDIT_WALK_LIMITS, |rel_dir, name, rel_path| {
        if super::coverage::is_source(rel_path) {
            sources.push(rel_path.to_owned());
        }
        let dir = || rel_dir.to_owned();
        let path = || rel_path.to_owned();
        match name {
            "Cargo.toml" => cargo_dirs.push(dir()),
            "package.json" => package_json_dirs.push(dir()),
            "tox.ini" => tox_configs.push(path()),
            "pyproject.toml" => pyproject_dirs.push(dir()),
            "CMakeLists.txt" => cmake_dirs.push(dir()),
            "Makefile" | "GNUmakefile" | "justfile" | "Justfile" | "Taskfile.yml"
            | "Taskfile.yaml" => make_or_just_files.push(path()),
            _ => {}
        }
        if super::contracts::manifest(name) {
            contract_files.push(path());
        }
        if is_openapi_config_name(name, rel_path) {
            openapi_configs.push(path());
        }
        if is_openapi_spec_name(name) {
            openapi_specs.push(path());
        }
        if is_generator_script_path(rel_dir, name) {
            generator_scripts.push(path());
        }
        if is_header_candidate_path(rel_path) {
            walked_text_files.push(path());
        }
    });
    let mut truncated = stats.truncated;

    // Check a small fixed set of conventional dotfile/dotdir locations safely
    // without walking arbitrary dot-directories.
    for extra_cfg in [".openapi-generator-ignore", ".speakeasy/gen.yaml"] {
        if safe_regular_file(root, extra_cfg).is_some() {
            openapi_configs.push(extra_cfg.to_owned());
        }
    }
    let ci_workflows = collect_ci_workflows(root, &mut truncated);

    sort_dedup_all(&mut [
        &mut cargo_dirs,
        &mut package_json_dirs,
        &mut tox_configs,
        &mut pyproject_dirs,
        &mut cmake_dirs,
        &mut make_or_just_files,
        &mut contract_files,
        &mut openapi_configs,
        &mut openapi_specs,
        &mut generator_scripts,
    ]);

    RawWalk {
        sources,
        cargo_dirs,
        package_json_dirs,
        tox_configs,
        pyproject_dirs,
        cmake_dirs,
        make_or_just_files,
        openapi_configs,
        openapi_specs,
        generator_scripts,
        contract_files,
        walked_text_files,
        ci_workflows,
        scanned_dirs: stats.dirs,
        scanned_files: stats.files,
        truncated,
        skipped_symlinks: stats.skipped_symlinks,
    }
}

/// Candidate `Cargo.lock` paths for top-level / standalone Cargo projects,
/// skipping member crates nested inside an already-seen Cargo `[workspace]`
/// (matching `workflows::audit_cargo`) so clean workspaces do not spawn a
/// spurious `git check-ignore` for non-existent member lockfiles.
fn cargo_lock_candidates(root: &Path, sorted_cargo_dirs: &[String]) -> Vec<String> {
    let mut workspace_roots: Vec<&str> = Vec::new();
    let mut locks = Vec::new();
    for dir in sorted_cargo_dirs {
        let under_ws = workspace_roots.iter().any(|r| {
            if r.is_empty() {
                !dir.is_empty()
            } else {
                dir.strip_prefix(r)
                    .is_some_and(|rest| rest.starts_with('/'))
            }
        });
        if under_ws {
            continue;
        }
        let manifest_rel = join_rel(dir, "Cargo.toml");
        let Some(text) = read_bounded_text(root, &manifest_rel, MAX_MANIFEST_BYTES) else {
            continue;
        };
        let Ok(val) = text.parse::<toml::Value>() else {
            continue;
        };
        let has_workspace = val
            .get("workspace")
            .and_then(toml::Value::as_table)
            .is_some();
        if has_workspace {
            workspace_roots.push(dir.as_str());
        }
        locks.push(join_rel(dir, "Cargo.lock"));
    }
    locks
}

/// Combine a [`RawWalk`] and [`GitState`] with optional extra `(rel, is_dir)`
/// ignore probes (e.g. `[[materialize]]` destinations) into at most ONE
/// `git check-ignore -z --stdin` subprocess.
pub(super) fn finalize_scan(
    root: &Path,
    raw: RawWalk,
    git: GitState,
    extra_ignore_queries: &[(String, bool)],
    check_cargo_locks: bool,
) -> (WorkspaceScan, BTreeSet<(String, bool)>) {
    let RawWalk {
        mut sources,
        cargo_dirs,
        package_json_dirs,
        tox_configs,
        pyproject_dirs,
        cmake_dirs,
        make_or_just_files,
        openapi_configs,
        openapi_specs,
        generator_scripts,
        walked_text_files,
        mut contract_files,
        ci_workflows,
        scanned_dirs,
        scanned_files,
        mut truncated,
        skipped_symlinks,
    } = raw;

    let mut notes = Vec::new();
    if let Some(note) = &git.git_note {
        notes.push(note.clone());
    }

    let mut ignored = BTreeSet::new();
    let mut extra_ignored = BTreeSet::new();
    if git.in_repo {
        // Ignore local editor and build products, keeping untracked source
        // edits. Merge source, candidate Cargo.lock, and caller-supplied route
        // ignore queries into a single `git check-ignore -z --stdin` batch.
        let locks = if check_cargo_locks {
            cargo_lock_candidates(root, &cargo_dirs)
        } else {
            Vec::new()
        };
        let mut scan_probes: BTreeSet<String> = BTreeSet::new();
        for p in sources.iter().chain(&locks).chain(&contract_files) {
            if !git.tracked_files.contains(p) {
                scan_probes.insert(p.clone());
            }
        }
        let mut extra_probe_to_key: BTreeMap<String, (String, bool)> = BTreeMap::new();
        for (rel, directory) in extra_ignore_queries {
            let Some(norm) = normalize_rel(rel) else {
                continue;
            };
            let probe = if *directory {
                format!("{norm}/")
            } else {
                norm.clone()
            };
            extra_probe_to_key.insert(probe, (norm, *directory));
        }

        if !scan_probes.is_empty() || !extra_probe_to_key.is_empty() {
            let all_probes: BTreeSet<&str> = scan_probes
                .iter()
                .map(String::as_str)
                .chain(extra_probe_to_key.keys().map(String::as_str))
                .collect();
            match anneal_query::changes::ignored_batch(root, all_probes) {
                Ok(matched) => {
                    for probe in matched {
                        if scan_probes.contains(&probe) {
                            ignored.insert(probe.clone());
                        }
                        if let Some(key) = extra_probe_to_key.get(&probe) {
                            extra_ignored.insert(key.clone());
                        }
                    }
                }
                Err(_) => {
                    if !scan_probes.is_empty() {
                        truncated = true;
                    }
                }
            }
        }
        sources.retain(|p| !ignored.contains(p));
        contract_files.retain(|p| !ignored.contains(p));
        truncated |= git.tracked_truncated;
    }
    sources.sort();

    // When inside a Git repo, scan tracked files for generated headers so
    // untracked build artifacts are never misclassified as tracked files.
    let mut header_candidates = Vec::new();
    if git.in_repo {
        for path in &git.tracked_files {
            if !is_header_candidate_path(path) {
                continue;
            }
            if header_candidates.len() >= MAX_SCAN_FILES {
                truncated = true;
                break;
            }
            header_candidates.push(path.clone());
        }
    } else {
        header_candidates = walked_text_files;
    }
    header_candidates.sort();
    header_candidates.dedup();

    if truncated {
        notes.push(format!(
            "workspace scan reached a safety bound (max_depth={MAX_SCAN_DEPTH}, max_dirs={MAX_SCAN_DIRS}, max_files={MAX_SCAN_FILES}); some deep or large trees may not have been inspected"
        ));
    }
    if skipped_symlinks > 0 {
        notes.push(format!(
            "skipped {skipped_symlinks} symlink entry(ies) during directory scan"
        ));
    }

    (
        WorkspaceScan {
            sources,
            ignored,
            git,
            cargo_dirs,
            package_json_dirs,
            tox_configs,
            pyproject_dirs,
            cmake_dirs,
            make_or_just_files,
            openapi_configs,
            openapi_specs,
            generator_scripts,
            ci_workflows,
            contract_files,
            header_candidates,
            stats: ScanStats {
                max_depth: MAX_SCAN_DEPTH,
                max_dirs: MAX_SCAN_DIRS,
                max_files: MAX_SCAN_FILES,
                scanned_dirs,
                scanned_files,
                truncated,
                notes,
            },
        },
        extra_ignored,
    )
}

fn collect_ci_workflows(root: &Path, truncated: &mut bool) -> Vec<String> {
    let Some(dir) = safe_real_dir(root, ".github/workflows") else {
        return Vec::new();
    };
    let Ok(rd) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (index, entry) in rd.flatten().enumerate() {
        if index >= 64 {
            *truncated = true;
            break;
        }
        if !entry.file_type().is_ok_and(|ft| ft.is_file()) {
            continue;
        }
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if name.ends_with(".yml") || name.ends_with(".yaml") {
            out.push(format!(".github/workflows/{name}"));
        }
    }
    out.sort();
    out
}

pub(crate) fn is_openapi_config_name(name: &str, rel_path: &str) -> bool {
    matches!(
        name,
        "openapi-ts.config.ts"
            | "openapi-ts.config.js"
            | "openapi-ts.config.mjs"
            | "openapi-ts.config.cjs"
            | "orval.config.ts"
            | "orval.config.js"
            | "orval.config.mjs"
            | "orval.config.cjs"
            | "openapitools.json"
            | "openapi-generator-config.yaml"
            | "openapi-generator-config.yml"
            | "openapi-generator-config.json"
            | "oapi-codegen.yaml"
            | "oapi-codegen.yml"
            | "kiota-lock.json"
            | "speakeasy.yaml"
            | "speakeasy.yml"
            | "buf.gen.yaml"
            | "buf.gen.yml"
    ) || rel_path.ends_with("fern/generators.yml")
        || rel_path.ends_with("fern/generators.yaml")
}

fn is_openapi_spec_name(name: &str) -> bool {
    matches!(
        name,
        "openapi.json"
            | "openapi.yaml"
            | "openapi.yml"
            | "swagger.json"
            | "swagger.yaml"
            | "swagger.yml"
    )
}

fn is_generator_script_path(rel_dir: &str, name: &str) -> bool {
    let in_script_dir = rel_dir == "scripts"
        || rel_dir == "tools"
        || rel_dir.starts_with("scripts/")
        || rel_dir.starts_with("tools/")
        || rel_dir.ends_with("/scripts")
        || rel_dir.ends_with("/tools");
    if !in_script_dir {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    let is_script_ext = lower.ends_with(".py")
        || lower.ends_with(".sh")
        || lower.ends_with(".bash")
        || lower.ends_with(".js")
        || lower.ends_with(".mjs")
        || lower.ends_with(".cjs")
        || lower.ends_with(".ts");
    if !is_script_ext {
        return false;
    }
    lower.contains("gen")
        || lower.contains("openapi")
        || lower.contains("schema")
        || lower.contains("export")
        || lower.contains("make_")
        || lower.contains("codegen")
        || lower.contains("proto")
        || lower.contains("sync_")
}

pub(super) fn is_header_candidate_path(rel: &str) -> bool {
    if is_excluded_source_path(rel) {
        return false;
    }
    let name = rel.rsplit('/').next().unwrap_or(rel);
    let Some(ext) = Path::new(name).extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "ts" | "tsx"
            | "mts"
            | "cts"
            | "js"
            | "jsx"
            | "mjs"
            | "cjs"
            | "py"
            | "pyi"
            | "rs"
            | "go"
            | "c"
            | "h"
            | "cc"
            | "cpp"
            | "hpp"
            | "inc"
            | "java"
            | "kt"
            | "swift"
            | "cs"
            | "rb"
            | "php"
            | "sql"
            | "graphql"
            | "gql"
            | "proto"
            | "yaml"
            | "yml"
            | "toml"
            | "sh"
            | "ncl"
    )
}

pub(crate) fn join_rel(dir: &str, child: &str) -> String {
    if dir.is_empty() {
        child.to_owned()
    } else if child.is_empty() {
        dir.to_owned()
    } else {
        format!("{dir}/{child}")
    }
}

pub(crate) fn display_dir(dir: &str) -> &str {
    if dir.is_empty() {
        "."
    } else {
        dir
    }
}

pub(crate) fn normalize_rel(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.contains('\0') {
        return None;
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        return None;
    }
    let mut parts = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => parts.push(seg.to_str()?.to_owned()),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

/// Resolve a workspace-relative regular file without traversing any symlink
/// component beneath `root`.
pub(crate) fn safe_regular_file(root: &Path, rel: &str) -> Option<PathBuf> {
    let norm = normalize_rel(rel)?;
    let mut cur = root.to_path_buf();
    let mut parts = norm.split('/').peekable();
    while let Some(part) = parts.next() {
        cur.push(part);
        let meta = fs::symlink_metadata(&cur).ok()?;
        if meta.is_symlink() {
            return None;
        }
        if parts.peek().is_none() {
            return meta.is_file().then_some(cur);
        }
        if !meta.is_dir() {
            return None;
        }
    }
    None
}

/// Resolve a workspace-relative directory without traversing any symlink
/// component beneath `root`.
pub(crate) fn safe_real_dir(root: &Path, rel: &str) -> Option<PathBuf> {
    if rel.is_empty() {
        return root.is_dir().then(|| root.to_path_buf());
    }
    let norm = normalize_rel(rel)?;
    let mut cur = root.to_path_buf();
    for part in norm.split('/') {
        cur.push(part);
        let meta = fs::symlink_metadata(&cur).ok()?;
        if meta.is_symlink() || !meta.is_dir() {
            return None;
        }
    }
    Some(cur)
}

/// Sorted tracked paths usually share a parent. Pin only the last directory
/// so replacing an already-checked component with a symlink cannot redirect
/// subsequent opens. The number of live file descriptors stays bounded.
#[derive(Default)]
pub(super) struct DirSafetyCache {
    last: Option<(PathBuf, File)>,
}

impl DirSafetyCache {
    fn open_regular(&mut self, root: &Path, rel: &str) -> Option<File> {
        use rustix::fs::{open, openat, Mode, OFlags};

        let norm = normalize_rel(rel)?;
        let (parent, name) = norm.rsplit_once('/').unwrap_or(("", &norm));
        let key = root.join(parent);
        let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK;
        if self.last.as_ref().is_none_or(|(dir, _)| dir != &key) {
            let mut dir = open(root, flags | OFlags::DIRECTORY, Mode::empty()).ok()?;
            for part in Path::new(parent).iter() {
                dir = openat(
                    &dir,
                    part,
                    flags | OFlags::DIRECTORY | OFlags::NOFOLLOW,
                    Mode::empty(),
                )
                .ok()?;
            }
            self.last = Some((key, dir.into()));
        }
        let (_, dir) = self.last.as_ref()?;
        let file = File::from(openat(dir, name, flags | OFlags::NOFOLLOW, Mode::empty()).ok()?);
        file.metadata().ok()?.is_file().then_some(file)
    }

    pub(super) fn read_prefix_into(
        &mut self,
        root: &Path,
        rel: &str,
        buf: &mut [u8],
    ) -> Option<usize> {
        let mut file = self.open_regular(root, rel)?;
        let mut total = 0usize;
        while total < buf.len() {
            match file.read(&mut buf[total..]) {
                Ok(0) => break,
                Ok(n) => total += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return None,
            }
        }
        Some(total)
    }
}

pub(crate) fn read_bounded_text(root: &Path, rel: &str, max_bytes: usize) -> Option<String> {
    let bytes = read_prefix_bytes(root, rel, max_bytes)?;
    String::from_utf8(bytes).ok()
}

pub(crate) fn read_prefix_bytes(root: &Path, rel: &str, max_bytes: usize) -> Option<Vec<u8>> {
    let file = DirSafetyCache::default().open_regular(root, rel)?;
    let mut buf = Vec::new();
    file.take(max_bytes as u64).read_to_end(&mut buf).ok()?;
    Some(buf)
}

pub(super) fn is_binary(bytes: &[u8]) -> bool {
    bytes.contains(&0)
}
