//! Sound before-and-after graph selection under Git revisions.
//!
//! Pure current-graph selection (`affected_explained`) can miss affected targets
//! when the change itself mutates the target graph:
//! - removing a target or an entire package whose surviving dependents still
//!   reference it (or previously referenced it),
//! - removing or rerouting a dependency edge,
//! - shifting package boundaries by adding/removing a nested `BUILD`,
//!   `BUILD.anneal`, `anneal.toml`, or `CMakeCache.txt`,
//! - editing a `.bzl` macro file loaded by packages outside the `.bzl`'s own
//!   package.
//!
//! This module compares the target graph at a historical Git `revision` against
//! the current `TargetGraph` using **read-only Git object-database plumbing**
//! (`rev-parse`, `ls-tree -r -z`, `cat-file --batch`) with hooks, fsmonitor,
//! external diffs, and smudge/clean filters disabled — never checking out files
//! to the host working tree.
//!
//! To avoid unnecessary historical cost on normal source-only edits, the fast
//! path skips Git entirely whenever `changed` contains no graph-defining files
//! (`BUILD`, `BUILD.anneal`, `*.bzl`, `anneal.toml`, root library pins, `CMakeCache.txt`).
//! Whenever historical reconstruction cannot be proven complete (missing/shallow
//! revision, non-git workspace, broken or ambiguous historical `BUILD`/`.bzl`
//! files, or I/O errors), selection falls back conservatively to workspace-wide.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use anneal_core::Label;
use anneal_loader::{
    build_file_rel_path, is_build_file_name, load_package_str, load_workspace, TargetDecl,
    TargetGraph, ALT_BUILD_FILE_NAME, BUILD_FILE_NAME,
};
use anneal_rules::{builtin_rules, RuleRegistry};

use crate::{
    affected_explained, owner, package_path, reconstruct, shortest_path, Affected,
    AffectedExplanation,
};

/// Directories skipped during workspace package discovery (mirrors `anneal-loader`).
const WORKSPACE_IGNORED_DIRS: &[&str] =
    &[".git", ".hg", ".svn", ".anneal", "target", "node_modules"];

/// Upper bound on total historical `BUILD` + `.bzl` bytes read from Git in one query.
const MAX_HISTORICAL_BYTES: usize = 64 * 1024 * 1024;

/// Whether a workspace-relative path can change package boundaries or the loaded
/// [`TargetGraph`]. If no file in `changed` matches this predicate, the before
/// and after graphs and package ownership maps are guaranteed identical.
pub(crate) fn is_graph_defining(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    is_build_file_name(name)
        || name.ends_with(".bzl")
        || name == "anneal.toml"
        || crate::is_workspace_policy(path)
        || name == "CMakeCache.txt"
}

fn is_bzl_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with(".bzl"))
}

/// Sound before-and-after affected-target selection under a Git `revision`.
///
/// `revision` is a Git revision representing the "before" state of the diff:
/// a resolved ref for `--since`, the merge-base commit hash for `--base`, or
/// `"HEAD"` for dirty working-tree queries.
pub(crate) fn affected_with_history(
    workspace_root: &Path,
    graph: &TargetGraph,
    changed: &[PathBuf],
    revision: &str,
) -> (Affected, Vec<AffectedExplanation>) {
    if changed.is_empty() {
        return (
            Affected {
                targets: Vec::new(),
                workspace_wide: false,
                unowned: Vec::new(),
                fallback_reason: None,
            },
            Vec::new(),
        );
    }

    // Fast path: when no graph-defining file changed, the package layout and
    // target graph at `revision` are guaranteed identical to `graph`, so skip
    // Git entirely and delegate to current-graph selection.
    if !changed.iter().any(|p| is_graph_defining(p)) {
        return affected_explained(workspace_root, graph, changed);
    }

    // Short-circuit before paying Git cost when an unambiguously workspace-wide
    // change is already present (workspace policy or library pins, or a live non-`.bzl` file
    // with no enclosing package in the current workspace).
    let mut immediate_unowned: Vec<PathBuf> = Vec::new();
    for path in changed {
        if crate::is_workspace_policy(path)
            || (!is_bzl_file(path)
                && owner(workspace_root, path).is_none()
                && workspace_root.join(path).symlink_metadata().is_ok())
        {
            immediate_unowned.push(path.clone());
        }
    }
    if !immediate_unowned.is_empty() {
        immediate_unowned.sort();
        immediate_unowned.dedup();
        return workspace_wide_result(graph, immediate_unowned, None);
    }

    let registry = builtin_rules();
    let snapshot = match load_historical_snapshot(workspace_root, revision, &registry) {
        Ok(snap) => snap,
        Err(reason) => {
            let mut trigger_files: Vec<PathBuf> = changed
                .iter()
                .filter(|p| is_graph_defining(p))
                .cloned()
                .collect();
            if trigger_files.is_empty() {
                trigger_files = changed.to_vec();
            }
            trigger_files.sort();
            trigger_files.dedup();
            return workspace_wide_result(graph, trigger_files, Some(reason));
        }
    };

    // 1. Resolve file ownership in both the current and historical package layouts.
    let mut new_pkg_files: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    let mut old_pkg_files: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    let mut changed_bzl_files: Vec<PathBuf> = Vec::new();
    let mut changed_graph_files: Vec<PathBuf> = Vec::new();
    let mut unowned: Vec<PathBuf> = Vec::new();

    for path in changed {
        if is_bzl_file(path) {
            changed_bzl_files.push(path.clone());
        }
        if is_graph_defining(path) {
            changed_graph_files.push(path.clone());
        }

        if crate::is_workspace_policy(path) {
            unowned.push(path.clone());
            continue;
        }

        let new_owner = owner(workspace_root, path);
        let old_owner = owner_in_packages(&snapshot.packages, path);

        match (new_owner, old_owner) {
            (Some(new_pkg), Some(old_pkg)) => {
                new_pkg_files.entry(new_pkg).or_default().push(path.clone());
                old_pkg_files.entry(old_pkg).or_default().push(path.clone());
            }
            (Some(new_pkg), None) => {
                new_pkg_files.entry(new_pkg).or_default().push(path.clone());
            }
            (None, Some(old_pkg)) => {
                if is_bzl_file(path) {
                    old_pkg_files.entry(old_pkg).or_default().push(path.clone());
                } else if workspace_root.join(path).symlink_metadata().is_ok() {
                    // A live file with no current package owner cannot be scoped.
                    unowned.push(path.clone());
                } else {
                    // Deleted file whose historical package is known: its full
                    // blast radius is captured by seeding `old_pkg` in G_old.
                    old_pkg_files.entry(old_pkg).or_default().push(path.clone());
                }
            }
            (None, None) => {
                // An unowned `.bzl` file (e.g. `tools/macros.bzl` with no root or
                // `tools/BUILD`) can only affect targets through Starlark `load()`,
                // which is fully captured by the before-and-after TargetGraph diff.
                if !is_bzl_file(path) {
                    unowned.push(path.clone());
                }
            }
        }
    }

    unowned.sort();
    unowned.dedup();
    if !unowned.is_empty() {
        return workspace_wide_result(graph, unowned, None);
    }

    for files in new_pkg_files.values_mut() {
        files.sort();
        files.dedup();
    }
    for files in old_pkg_files.values_mut() {
        files.sort();
        files.dedup();
    }
    changed_bzl_files.sort();
    changed_bzl_files.dedup();
    changed_graph_files.sort();
    changed_graph_files.dedup();

    // 2. Collect direct seeds from both package-level ownership (in old & new)
    //    and target-level graph diff (added, removed, or modified declarations).
    let mut seed_files: BTreeMap<Label, Vec<PathBuf>> = BTreeMap::new();

    let pkg_files_for = |pkg: &str| -> Vec<PathBuf> {
        let mut files = Vec::new();
        if let Some(f) = new_pkg_files.get(pkg) {
            files.extend(f.iter().cloned());
        }
        if let Some(f) = old_pkg_files.get(pkg) {
            files.extend(f.iter().cloned());
        }
        files.sort();
        files.dedup();
        files
    };

    let graph_fallback_files = || -> Vec<PathBuf> {
        if !changed_bzl_files.is_empty() {
            changed_bzl_files.clone()
        } else {
            changed_graph_files.clone()
        }
    };

    // Either graph can have a parent target that reads across a nested
    // package boundary, including when the old source no longer exists.
    for (label, files) in crate::direct_inputs(graph.targets(), &new_pkg_files)
        .into_iter()
        .chain(crate::direct_inputs(
            snapshot.targets.values(),
            &old_pkg_files,
        ))
    {
        seed_files.entry(label).or_default().extend(files);
    }

    // Graph-diff seeds: added or modified targets in `graph`.
    for decl_new in graph.targets() {
        let decl_changed = match snapshot.targets.get(&decl_new.label) {
            None => true,
            Some(decl_old) => !target_decl_equal(decl_old, decl_new, &registry),
        };
        if decl_changed {
            let mut files = pkg_files_for(decl_new.label.package());
            if files.is_empty() {
                files = graph_fallback_files();
            }
            seed_files
                .entry(decl_new.label.clone())
                .or_default()
                .extend(files);
        }
    }

    // Graph-diff seeds: removed targets that existed at `revision` but not now.
    for label in snapshot.targets.keys() {
        if graph.get(label).is_none() {
            let mut files = pkg_files_for(label.package());
            if files.is_empty() {
                files = graph_fallback_files();
            }
            seed_files.entry(label.clone()).or_default().extend(files);
        }
    }

    for files in seed_files.values_mut() {
        files.sort();
        files.dedup();
    }

    // 3. Build union reverse-dependency and forward-dependency indices over
    //    E(G_old) ∪ E(G_new).
    let mut rdeps: HashMap<Label, Vec<Label>> = HashMap::new();
    let mut union_deps: HashMap<Label, Vec<Label>> = HashMap::new();

    for decl in graph.targets().chain(snapshot.targets.values()) {
        let entry = union_deps.entry(decl.label.clone()).or_default();
        for dep in &decl.deps {
            let dep_base = dep.base();
            rdeps
                .entry(dep_base.clone())
                .or_default()
                .push(decl.label.clone());
            entry.push(dep_base);
        }
    }
    for deps in union_deps.values_mut() {
        deps.sort();
        deps.dedup();
    }

    // 4. Reverse-dependency closure from all seeds across G_old ∪ G_new,
    //    intersected with surviving targets in `graph` (callers execute against `graph`).
    let mut reached: BTreeSet<Label> = BTreeSet::new();
    let mut stack: Vec<Label> = seed_files.keys().cloned().collect();
    while let Some(label) = stack.pop() {
        if reached.insert(label.clone()) {
            if let Some(dependents) = rdeps.get(&label) {
                stack.extend(dependents.iter().cloned());
            }
        }
    }

    let targets: Vec<Label> = reached
        .into_iter()
        .filter(|l| graph.get(l).is_some())
        .collect();

    // 5. Deterministic explanations: prefer live shortest path in `graph`, falling
    //    back to shortest path in `G_old ∪ G_new` when only reachable via removed
    //    edges or removed intermediate targets.
    let seed_set: BTreeSet<Label> = seed_files.keys().cloned().collect();
    let mut explanations = Vec::with_capacity(targets.len());
    for target in &targets {
        let path = if seed_set.contains(target) {
            vec![target.clone()]
        } else {
            shortest_path(graph, target, &seed_set)
                .or_else(|| shortest_path_in_adj(&union_deps, target, &seed_set))
                .unwrap_or_else(|| vec![target.clone()])
        };
        let files = path
            .last()
            .and_then(|seed| seed_files.get(seed))
            .cloned()
            .unwrap_or_default();
        explanations.push(AffectedExplanation {
            target: target.clone(),
            path,
            files,
        });
    }

    (
        Affected {
            targets,
            workspace_wide: false,
            unowned: Vec::new(),
            fallback_reason: None,
        },
        explanations,
    )
}

/// Select all current targets when a narrower impact cannot be established.
pub fn workspace_wide_result(
    graph: &TargetGraph,
    unowned: Vec<PathBuf>,
    fallback_reason: Option<String>,
) -> (Affected, Vec<AffectedExplanation>) {
    let mut targets: Vec<Label> = graph.targets().map(|t| t.label.clone()).collect();
    targets.sort();
    let explanations = targets
        .iter()
        .map(|target| AffectedExplanation {
            target: target.clone(),
            path: Vec::new(),
            files: unowned.clone(),
        })
        .collect();
    (
        Affected {
            targets,
            workspace_wide: true,
            unowned,
            fallback_reason,
        },
        explanations,
    )
}

fn owner_in_packages(packages: &BTreeSet<String>, rel_path: &Path) -> Option<String> {
    if crate::is_workspace_policy(rel_path) {
        return None;
    }
    let mut current = rel_path.parent();
    while let Some(dir) = current {
        let pkg = package_path(dir);
        if packages.contains(&pkg) {
            return Some(pkg);
        }
        current = dir.parent();
    }
    None
}

fn target_decl_equal(old: &TargetDecl, new: &TargetDecl, registry: &RuleRegistry) -> bool {
    if old.label != new.label || old.kind != new.kind || old.deps != new.deps {
        return false;
    }
    if let Some(rule) = registry.get(&old.kind) {
        for attr in rule.schema() {
            if old.attrs.get(attr.name) != new.attrs.get(attr.name) {
                return false;
            }
        }
        true
    } else {
        format!("{:?}", old.attrs) == format!("{:?}", new.attrs)
    }
}

fn shortest_path_in_adj(
    adj: &HashMap<Label, Vec<Label>>,
    from: &Label,
    targets: &BTreeSet<Label>,
) -> Option<Vec<Label>> {
    let from = &from.base();
    if targets.contains(from) {
        return Some(vec![from.clone()]);
    }
    let mut parent: HashMap<Label, Label> = HashMap::new();
    let mut visited: BTreeSet<Label> = BTreeSet::new();
    let mut queue: VecDeque<Label> = VecDeque::new();
    visited.insert(from.clone());
    queue.push_back(from.clone());

    while let Some(node) = queue.pop_front() {
        let Some(deps) = adj.get(&node) else {
            continue;
        };
        for dep in deps {
            if !visited.insert(dep.clone()) {
                continue;
            }
            parent.insert(dep.clone(), node.clone());
            if targets.contains(dep) {
                return Some(reconstruct(&parent, from, dep));
            }
            queue.push_back(dep.clone());
        }
    }
    None
}

/// Historical packages and parsed target declarations reconstructed at a Git revision.
struct HistoricalSnapshot {
    packages: BTreeSet<String>,
    targets: BTreeMap<Label, TargetDecl>,
}

/// Build-defining files discovered in a historical Git tree.
struct HistoricalTree {
    /// `package -> (build_file_name, blob_oid)`.
    build_files: BTreeMap<String, (&'static str, String)>,
    /// `workspace_relative_path -> blob_oid` for all `.bzl` files.
    bzl_files: BTreeMap<PathBuf, String>,
}

/// Build a read-only Git plumbing command with hooks, fsmonitor, external diffs,
/// and external transport protocols disabled.
fn git_plumbing(root: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.untrackedCache=false",
            "-c",
            "diff.external=",
            "-c",
            "protocol.ext.allow=never",
        ])
        .args(args);
    cmd
}

fn is_valid_oid(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn resolve_tree_oid(root: &Path, revision: &str) -> Result<String, String> {
    if revision.is_empty()
        || revision
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err(format!("invalid Git revision {revision:?}"));
    }
    let spec = format!("{revision}^{{tree}}");
    let out = git_plumbing(
        root,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &spec,
        ],
    )
    .output()
    .map_err(|e| format!("running git rev-parse for {revision:?}: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        let detail = if stderr.is_empty() {
            format!("revision {revision:?} could not be resolved to a Git tree")
        } else {
            format!("revision {revision:?}: {stderr}")
        };
        return Err(detail);
    }
    let oid = String::from_utf8(out.stdout)
        .map_err(|_| format!("non-UTF-8 git rev-parse output for {revision:?}"))?
        .trim()
        .to_owned();
    if !is_valid_oid(&oid) {
        return Err(format!(
            "unexpected tree object id {oid:?} for revision {revision:?}"
        ));
    }
    Ok(oid)
}

fn is_safe_relative_path(path: &Path) -> bool {
    let mut has_component = false;
    for comp in path.components() {
        match comp {
            Component::Normal(_) => has_component = true,
            _ => return false,
        }
    }
    has_component
}

fn path_in_ignored_dir(path: &Path) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    parent.components().any(|c| {
        matches!(
            c,
            Component::Normal(seg)
                if seg
                    .to_str()
                    .is_some_and(|s| WORKSPACE_IGNORED_DIRS.contains(&s))
        )
    })
}

fn dir_is_under_any(dir: &Path, prefixes: &BTreeSet<PathBuf>) -> bool {
    let mut cur = Some(dir);
    while let Some(d) = cur {
        if !d.as_os_str().is_empty() && prefixes.contains(d) {
            return true;
        }
        cur = d.parent();
    }
    false
}

fn list_historical_tree(root: &Path, tree_oid: &str) -> Result<HistoricalTree, String> {
    let out = git_plumbing(root, &["ls-tree", "-r", "-z", tree_oid])
        .output()
        .map_err(|e| format!("running git ls-tree for {tree_oid}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git ls-tree failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }

    struct RawEntry {
        mode: String,
        kind: String,
        oid: String,
        path: PathBuf,
    }

    let mut entries = Vec::new();
    for record in out.stdout.split(|&b| b == 0) {
        if record.is_empty() {
            continue;
        }
        let text = std::str::from_utf8(record)
            .map_err(|_| "historical Git tree contains a non-UTF-8 path".to_owned())?;
        let Some((meta, raw_path)) = text.split_once('\t') else {
            return Err("malformed git ls-tree entry".to_owned());
        };
        let mut parts = meta.split(' ');
        let (Some(mode), Some(kind), Some(oid), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err("malformed git ls-tree metadata".to_owned());
        };
        let path = PathBuf::from(raw_path);
        if !is_safe_relative_path(&path) {
            return Err(format!("unsafe path {raw_path:?} in historical Git tree"));
        }
        if !is_graph_defining(&path) || path_in_ignored_dir(&path) {
            continue;
        }
        entries.push(RawEntry {
            mode: mode.to_owned(),
            kind: kind.to_owned(),
            oid: oid.to_owned(),
            path,
        });
    }

    // Pass 1: find nested workspace / CMake output boundaries (mirrors `anneal-loader`).
    let mut skipped_pkg_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    for entry in &entries {
        let Some(parent) = entry.path.parent() else {
            continue;
        };
        if parent.as_os_str().is_empty() {
            continue;
        }
        let Some(name) = entry.path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name == "anneal.toml" {
            if matches!(entry.mode.as_str(), "100644" | "100755") && entry.kind == "blob" {
                skipped_pkg_dirs.insert(parent.to_path_buf());
            } else if entry.mode == "120000" {
                return Err(format!(
                    "historical tree contains symlinked nested anneal.toml at {}",
                    entry.path.display()
                ));
            }
        } else if name == "CMakeCache.txt"
            && matches!(entry.mode.as_str(), "100644" | "100755")
            && entry.kind == "blob"
        {
            skipped_pkg_dirs.insert(parent.to_path_buf());
        }
    }

    // Pass 2: collect regular `BUILD` / `BUILD.anneal` and `.bzl` blobs.
    let mut build_files: BTreeMap<String, (&'static str, String)> = BTreeMap::new();
    let mut bzl_files: BTreeMap<PathBuf, String> = BTreeMap::new();

    for entry in entries {
        if !matches!(entry.mode.as_str(), "100644" | "100755") || entry.kind != "blob" {
            continue;
        }
        let Some(name) = entry.path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let build_name = if name == BUILD_FILE_NAME {
            Some(BUILD_FILE_NAME)
        } else if name == ALT_BUILD_FILE_NAME {
            Some(ALT_BUILD_FILE_NAME)
        } else {
            None
        };
        if let Some(static_name) = build_name {
            let parent = entry.path.parent().unwrap_or_else(|| Path::new(""));
            if dir_is_under_any(parent, &skipped_pkg_dirs) {
                continue;
            }
            if !is_valid_oid(&entry.oid) {
                return Err(format!("invalid blob oid {:?}", entry.oid));
            }
            let pkg = package_path(parent);
            if build_files
                .insert(pkg.clone(), (static_name, entry.oid))
                .is_some()
            {
                return Err(format!(
                    "historical tree has ambiguous dual BUILD and BUILD.anneal in package `{pkg}`"
                ));
            }
        } else if name.ends_with(".bzl") {
            if !is_valid_oid(&entry.oid) {
                return Err(format!("invalid blob oid {:?}", entry.oid));
            }
            bzl_files.insert(entry.path, entry.oid);
        }
    }

    Ok(HistoricalTree {
        build_files,
        bzl_files,
    })
}

/// Read raw blob contents for a set of object IDs in a single `git cat-file --batch`
/// invocation without running smudge, clean, or textconv filters.
fn read_blobs_batch(
    root: &Path,
    oids: &BTreeSet<String>,
    remaining: &mut usize,
) -> Result<HashMap<String, String>, String> {
    if oids.is_empty() {
        return Ok(HashMap::new());
    }
    let mut payload = Vec::with_capacity(oids.len() * 41);
    for oid in oids {
        payload.extend_from_slice(oid.as_bytes());
        payload.push(b'\n');
    }

    let mut child = git_plumbing(root, &["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("spawning git cat-file --batch: {e}"))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "missing stdin pipe for git cat-file --batch".to_owned())?;

    // Drain stdout while submitting requests. Check each header before
    // allocating its payload, and reap Git even on early budget failures.
    let writer = std::thread::spawn(move || stdin.write_all(&payload));
    let stdout = child.stdout.take().expect("piped git stdout");
    let result = parse_blobs(BufReader::new(stdout), oids, remaining);
    if result.is_err() {
        let _ = child.kill();
    }
    let status = child
        .wait()
        .map_err(|e| format!("waiting for git cat-file: {e}"))?;
    let write_result = writer
        .join()
        .map_err(|_| "git cat-file stdin writer panicked".to_owned())?;
    let blobs = result?;
    write_result.map_err(|e| format!("writing git cat-file stdin: {e}"))?;
    if !status.success() {
        return Err(format!("git cat-file --batch failed with {status}"));
    }
    Ok(blobs)
}

fn parse_blobs(
    mut input: impl BufRead,
    oids: &BTreeSet<String>,
    remaining: &mut usize,
) -> Result<HashMap<String, String>, String> {
    let mut blobs = HashMap::with_capacity(oids.len());
    for expected_oid in oids {
        let mut line = String::new();
        input
            .by_ref()
            .take(128)
            .read_line(&mut line)
            .map_err(|e| format!("reading git cat-file header: {e}"))?;
        let header = line
            .strip_suffix('\n')
            .ok_or_else(|| format!("truncated git cat-file header for blob {expected_oid}"))?;
        let mut parts = header.split(' ');
        let (Some(oid), Some(kind), Some(size_str), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(format!("unexpected git cat-file response: {header:?}"));
        };
        if oid != expected_oid || kind != "blob" {
            return Err(format!(
                "unexpected git cat-file object for {expected_oid}: {header:?}"
            ));
        }
        let size: usize = size_str
            .parse()
            .map_err(|_| format!("invalid blob size {size_str:?} for {oid}"))?;
        *remaining = remaining.checked_sub(size).ok_or_else(|| {
            format!("historical BUILD/.bzl blobs exceed {MAX_HISTORICAL_BYTES} byte limit")
        })?;
        let mut payload = vec![0; size + 1];
        if input.read_exact(&mut payload).is_err() || payload.pop() != Some(b'\n') {
            return Err(format!("truncated git cat-file payload for blob {oid}"));
        }
        let content = String::from_utf8(payload)
            .map_err(|_| format!("historical BUILD/.bzl blob {oid} is not valid UTF-8"))?;
        blobs.insert(oid.to_owned(), content);
    }
    if !input
        .fill_buf()
        .map_err(|e| format!("reading git cat-file: {e}"))?
        .is_empty()
    {
        return Err("unexpected trailing bytes from git cat-file --batch".to_owned());
    }

    Ok(blobs)
}

fn load_historical_snapshot(
    root: &Path,
    revision: &str,
    registry: &RuleRegistry,
) -> Result<HistoricalSnapshot, String> {
    let tree_oid = resolve_tree_oid(root, revision)?;
    let tree = list_historical_tree(root, &tree_oid)?;

    let packages: BTreeSet<String> = tree.build_files.keys().cloned().collect();
    if tree.build_files.is_empty() {
        return Ok(HistoricalSnapshot {
            packages,
            targets: BTreeMap::new(),
        });
    }

    let build_oids: BTreeSet<String> = tree
        .build_files
        .values()
        .map(|(_, oid)| oid.clone())
        .collect();
    let mut remaining = MAX_HISTORICAL_BYTES;
    let build_blobs = read_blobs_batch(root, &build_oids, &mut remaining)?;

    let needs_bzl_loader = build_blobs.values().any(|src| src.contains("load"));
    if !needs_bzl_loader {
        // Pure in-memory evaluation: zero temporary files on disk.
        let mut targets = BTreeMap::new();
        for (pkg, (file_name, oid)) in &tree.build_files {
            let source = build_blobs
                .get(oid)
                .ok_or_else(|| format!("missing blob {oid} for package `{pkg}`"))?;
            let filename = build_file_rel_path(pkg, file_name);
            let pkg_graph = load_package_str(pkg, &filename, source, registry)
                .map_err(|e| format!("loading historical `{filename}` at {revision}: {e}"))?;
            for decl in pkg_graph.targets() {
                targets.insert(decl.label.clone(), decl.clone());
            }
        }
        return Ok(HistoricalSnapshot { packages, targets });
    }

    // At least one historical BUILD file may call `load(...)`: materialize ONLY
    // the historical BUILD/BUILD.anneal and `.bzl` blobs into an isolated
    // ephemeral tempdir (never a git checkout) and evaluate with `load_workspace`.
    let bzl_oids: BTreeSet<String> = tree.bzl_files.values().cloned().collect();
    let bzl_blobs = read_blobs_batch(root, &bzl_oids, &mut remaining)?;

    let tmp = tempfile::tempdir()
        .map_err(|e| format!("creating ephemeral directory for historical graph: {e}"))?;

    for (pkg, (file_name, oid)) in &tree.build_files {
        let rel = PathBuf::from(build_file_rel_path(pkg, file_name));
        if !is_safe_relative_path(&rel) {
            return Err(format!("unsafe historical build path {}", rel.display()));
        }
        let dest = tmp.path().join(&rel);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "creating ephemeral dir for historical {}: {e}",
                    rel.display()
                )
            })?;
        }
        let source = build_blobs
            .get(oid)
            .ok_or_else(|| format!("missing blob {oid} for {}", rel.display()))?;
        std::fs::write(&dest, source)
            .map_err(|e| format!("writing ephemeral historical {}: {e}", rel.display()))?;
    }

    for (rel, oid) in &tree.bzl_files {
        if !is_safe_relative_path(rel) {
            return Err(format!("unsafe historical .bzl path {}", rel.display()));
        }
        let dest = tmp.path().join(rel);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "creating ephemeral dir for historical {}: {e}",
                    rel.display()
                )
            })?;
        }
        let source = bzl_blobs
            .get(oid)
            .ok_or_else(|| format!("missing blob {oid} for {}", rel.display()))?;
        std::fs::write(&dest, source)
            .map_err(|e| format!("writing ephemeral historical {}: {e}", rel.display()))?;
    }

    let old_graph = load_workspace(tmp.path(), registry)
        .map_err(|e| format!("loading historical workspace at {revision}: {e}"))?;
    let targets = old_graph
        .targets()
        .map(|decl| (decl.label.clone(), decl.clone()))
        .collect();

    Ok(HistoricalSnapshot { packages, targets })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn history_byte_limit_is_shared_and_checked_before_reading_payload() {
        let oids = BTreeSet::from(["a".to_owned()]);
        let mut remaining = 5;
        let blobs = parse_blobs(&b"a blob 3\nabc\n"[..], &oids, &mut remaining).unwrap();
        assert_eq!(blobs["a"], "abc");
        assert_eq!(remaining, 2);
        let err = parse_blobs(&b"a blob 3\n"[..], &oids, &mut remaining).unwrap_err();
        assert!(err.contains("byte limit"), "{err}");
        assert!(parse_blobs(&b"a blob 2\na"[..], &oids, &mut remaining).is_err());
    }

    fn git_ok(root: &Path, args: &[&str]) {
        let out = Command::new("git")
            .args([
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(root)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn write_file(root: &Path, rel: &str, content: &str) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    fn labels(affected: &Affected) -> Vec<String> {
        affected.targets.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn source_only_edit_uses_fast_path_without_invoking_git() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_file(
            root,
            "base/BUILD",
            "genrule(name = \"base\", outs = [\"b\"], cmd = \"echo b > $(OUTS)\")\n",
        );
        write_file(
            root,
            "app/BUILD",
            "genrule(name = \"app\", deps = [\"//base:base\"], outs = [\"a\"], cmd = \"echo a > $(OUTS)\")\n",
        );
        write_file(
            root,
            "other/BUILD",
            "genrule(name = \"other\", outs = [\"o\"], cmd = \"echo o > $(OUTS)\")\n",
        );
        let graph = load_workspace(root, &builtin_rules()).unwrap();

        // Non-git directory and bogus revision: source-only edit must NEVER call git.
        let (res, exps) = affected_with_history(
            root,
            &graph,
            &[PathBuf::from("base/src.rs")],
            "bogus-rev-must-not-be-queried",
        );
        assert!(!res.workspace_wide);
        assert!(res.fallback_reason.is_none());
        assert_eq!(labels(&res), vec!["//app:app", "//base:base"]);
        assert_eq!(exps.len(), 2);
    }

    #[test]
    fn removed_target_in_emptied_build_still_selects_surviving_dependents() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        git_ok(root, &["init", "-q", "-b", "main"]);
        write_file(
            root,
            "lib/BUILD",
            "genrule(name = \"old\", outs = [\"l\"], cmd = \"echo l > $(OUTS)\")\n",
        );
        write_file(
            root,
            "app/BUILD",
            "genrule(name = \"app\", deps = [\"//lib:old\"], outs = [\"a\"], cmd = \"echo a > $(OUTS)\")\n",
        );
        write_file(
            root,
            "other/BUILD",
            "genrule(name = \"other\", outs = [\"o\"], cmd = \"echo o > $(OUTS)\")\n",
        );
        git_ok(root, &["add", "."]);
        git_ok(root, &["commit", "-q", "-m", "initial"]);

        // Remove `//lib:old` leaving an empty `lib/BUILD`.
        write_file(root, "lib/BUILD", "# target removed\n");
        let graph = load_workspace(root, &builtin_rules()).unwrap();
        let changed = vec![PathBuf::from("lib/BUILD")];

        // Pure current-graph `affected_explained` misses `//app:app` because `lib` now has 0 targets!
        let (current_only, _) = affected_explained(root, &graph, &changed);
        assert!(current_only.targets.is_empty());

        // Historical `affected_with_history` selects `//app:app` via removed `//lib:old` and leaves `//other:other` out.
        let (res, exps) = affected_with_history(root, &graph, &changed, "HEAD");
        assert!(!res.workspace_wide);
        assert!(res.fallback_reason.is_none());
        assert_eq!(labels(&res), vec!["//app:app"]);
        assert_eq!(exps.len(), 1);
        assert_eq!(
            exps[0]
                .path
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            vec!["//app:app", "//lib:old"]
        );
        assert_eq!(exps[0].files, vec![PathBuf::from("lib/BUILD")]);
    }

    #[test]
    fn deleted_package_without_root_build_scopes_to_historical_dependents() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        git_ok(root, &["init", "-q", "-b", "main"]);
        write_file(
            root,
            "lib/BUILD",
            "genrule(name = \"lib\", outs = [\"l\"], cmd = \"echo l > $(OUTS)\")\n",
        );
        write_file(root, "lib/src.txt", "hello\n");
        write_file(
            root,
            "app/BUILD",
            "genrule(name = \"app\", deps = [\"//lib:lib\"], outs = [\"a\"], cmd = \"echo a > $(OUTS)\")\n",
        );
        write_file(
            root,
            "other/BUILD",
            "genrule(name = \"other\", outs = [\"o\"], cmd = \"echo o > $(OUTS)\")\n",
        );
        git_ok(root, &["add", "."]);
        git_ok(root, &["commit", "-q", "-m", "initial"]);

        // Delete the entire `lib/` package.
        fs::remove_dir_all(root.join("lib")).unwrap();
        let graph = load_workspace(root, &builtin_rules()).unwrap();
        let changed = vec![PathBuf::from("lib/BUILD"), PathBuf::from("lib/src.txt")];

        let (res, exps) = affected_with_history(root, &graph, &changed, "HEAD");
        assert!(
            !res.workspace_wide,
            "deleted owned package should not explode workspace-wide"
        );
        assert_eq!(labels(&res), vec!["//app:app"]);
        assert_eq!(
            exps[0]
                .path
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            vec!["//app:app", "//lib:lib"]
        );
        assert_eq!(
            exps[0].files,
            vec![PathBuf::from("lib/BUILD"), PathBuf::from("lib/src.txt")]
        );
    }

    #[test]
    fn bzl_macro_edit_selects_only_affected_macro_consumers_and_dependents() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        git_ok(root, &["init", "-q", "-b", "main"]);
        write_file(
            root,
            "macros/BUILD",
            "genrule(name = \"marker\", outs = [\"m\"], cmd = \"echo m > $(OUTS)\")\n",
        );
        write_file(
            root,
            "macros/defs.bzl",
            "def my_rule(name):\n    genrule(name = name, outs = [\"out\"], cmd = \"echo v1 > $(OUTS)\")\n",
        );
        write_file(
            root,
            "app/BUILD",
            "load(\"//macros:defs.bzl\", \"my_rule\")\nmy_rule(name = \"app\")\n",
        );
        write_file(
            root,
            "top/BUILD",
            "genrule(name = \"top\", deps = [\"//app:app\"], outs = [\"t\"], cmd = \"echo t > $(OUTS)\")\n",
        );
        write_file(
            root,
            "other/BUILD",
            "genrule(name = \"other\", outs = [\"o\"], cmd = \"echo o > $(OUTS)\")\n",
        );
        git_ok(root, &["add", "."]);
        git_ok(root, &["commit", "-q", "-m", "initial"]);

        // Edit macro command: `app/BUILD` did not change, only `macros/defs.bzl`!
        write_file(
            root,
            "macros/defs.bzl",
            "def my_rule(name):\n    genrule(name = name, outs = [\"out\"], cmd = \"echo v2 > $(OUTS)\")\n",
        );
        let graph = load_workspace(root, &builtin_rules()).unwrap();
        let changed = vec![PathBuf::from("macros/defs.bzl")];

        // Current-only selection completely misses `//app:app` and `//top:top`!
        let (current_only, _) = affected_explained(root, &graph, &changed);
        assert_eq!(labels(&current_only), vec!["//macros:marker"]);

        let (res, exps) = affected_with_history(root, &graph, &changed, "HEAD");
        assert!(!res.workspace_wide);
        assert_eq!(
            labels(&res),
            vec!["//app:app", "//macros:marker", "//top:top"]
        );
        let top_exp = exps
            .iter()
            .find(|e| e.target == Label::parse("//top:top").unwrap())
            .unwrap();
        assert_eq!(
            top_exp
                .path
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            vec!["//top:top", "//app:app"]
        );
        assert_eq!(top_exp.files, vec![PathBuf::from("macros/defs.bzl")]);
    }

    #[test]
    fn conservative_fallback_on_unresolvable_revision_or_broken_historical_build() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        git_ok(root, &["init", "-q", "-b", "main"]);
        // Commit 1 has a syntax error in `lib/BUILD`.
        write_file(root, "lib/BUILD", "this is not valid starlark !!!\n");
        write_file(
            root,
            "other/BUILD",
            "genrule(name = \"other\", outs = [\"o\"], cmd = \"echo o > $(OUTS)\")\n",
        );
        git_ok(root, &["add", "."]);
        git_ok(root, &["commit", "-q", "-m", "broken build"]);

        // Working tree fixes `lib/BUILD`.
        write_file(
            root,
            "lib/BUILD",
            "genrule(name = \"lib\", outs = [\"l\"], cmd = \"echo l > $(OUTS)\")\n",
        );
        let graph = load_workspace(root, &builtin_rules()).unwrap();
        let changed = vec![PathBuf::from("lib/BUILD")];

        let (res, exps) = affected_with_history(root, &graph, &changed, "HEAD");
        assert!(res.workspace_wide);
        assert!(res.fallback_reason.is_some());
        assert_eq!(res.unowned, vec![PathBuf::from("lib/BUILD")]);
        assert_eq!(labels(&res), vec!["//lib:lib", "//other:other"]);
        assert_eq!(exps.len(), 2);
        assert!(exps.iter().all(|e| e.path.is_empty()));

        // Missing revision also falls back conservatively.
        let (missing, _) = affected_with_history(root, &graph, &changed, "no-such-ref");
        assert!(missing.workspace_wide);
        assert!(missing.fallback_reason.is_some());
        assert_eq!(missing.unowned, vec![PathBuf::from("lib/BUILD")]);
        assert_eq!(labels(&missing), vec!["//lib:lib", "//other:other"]);
    }
}
