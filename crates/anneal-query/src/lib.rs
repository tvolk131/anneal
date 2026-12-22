//! Graph queries (§11): ownership, `affected`, and `why` — plus [`changes`],
//! the VCS seam that turns "what differs from X?" into changed-file sets for
//! those queries to scope.
//!
//! Milestone-1 scope: [`owner`] (the file → package map) and [`affected`] (the
//! reverse-dependency closure of a change). `why` arrives next.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};

use anneal_core::Label;
use anneal_loader::{
    inspect_build_file, resolve_package_build_file, BuildFileResolution, LoadError, TargetDecl,
    TargetGraph,
};
use anneal_rules::AttrValue;

pub mod changes;
mod history;
pub mod interpret;
pub use history::workspace_wide_result;

// A root BUILD cannot own inputs that can affect every package. Keep
// deleted paths in this set too, without probing the current checkout.
fn is_workspace_policy(path: &Path) -> bool {
    use anneal_loader::libraries::{LOCK_FILE, MANIFEST_FILE};
    matches!(
        path.to_str(),
        Some("anneal.toml" | "flake.nix" | "flake.lock" | LOCK_FILE | MANIFEST_FILE)
    )
}

/// The package that **owns** a path: the nearest enclosing directory containing a
/// regular `BUILD` or `BUILD.anneal` file (§1.5). Returns the package path
/// (`/`-separated; empty string for the root package), or `None` if no unambiguous
/// package ancestor exists within the workspace.
///
/// `rel_path` is workspace-relative. Ownership is resolved at the **package** level (not
/// a target). Other enclosing packages can read the same file. Selection
/// includes those readers independently of this navigation lookup.
///
/// Operates on the **path string**, not a live file, so it resolves owners for *deleted*
/// files in a diff: the package ancestor still exists even when the file is gone.
pub fn owner(workspace_root: &Path, rel_path: &Path) -> Option<String> {
    try_owner(workspace_root, rel_path).ok().flatten()
}

/// Like [`owner`], but reports an error if an enclosing directory contains
/// ambiguous dual regular build files (`BUILD` and `BUILD.anneal`).
pub fn try_owner(workspace_root: &Path, rel_path: &Path) -> Result<Option<String>, LoadError> {
    // Workspace policy and toolchain pins can change every action, even
    // when a root BUILD file also exists. No single package owns them.
    if is_workspace_policy(rel_path) {
        return Ok(None);
    }
    // Walk up from the file's containing directory toward the root; the file itself is
    // never a package, so we start at its parent.
    let mut current = rel_path.parent();
    while let Some(dir) = current {
        match inspect_build_file(&workspace_root.join(dir)) {
            Ok(BuildFileResolution::Found(_)) => return Ok(Some(package_path(dir))),
            Ok(BuildFileResolution::Ambiguous) => {
                let pkg = package_path(dir);
                resolve_package_build_file(workspace_root, &pkg)?;
            }
            Ok(BuildFileResolution::None) | Err(_) => {}
        }
        current = dir.parent();
    }
    Ok(None)
}

/// A relative path as a `/`-separated package path (empty string for the root package).
fn package_path(rel: &Path) -> String {
    rel.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// The result of an [`affected`] or [`affected_with_history`] query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Affected {
    /// The affected targets, sorted and deduped: every target in a changed package, plus
    /// everything that transitively depends on one. Always a subset of the current `graph`.
    pub targets: Vec<Label>,
    /// Set when a changed file had no owning package or when historical graph
    /// reconstruction failed, forcing a conservative workspace-wide result (§11.3).
    /// `targets` is then *every* target in the graph.
    pub workspace_wide: bool,
    /// The unowned changed files (or graph-defining files triggering historical
    /// fallback) that caused `workspace_wide` (for diagnostics). Guaranteed non-empty
    /// whenever `workspace_wide` is `true`.
    pub unowned: Vec<PathBuf>,
    /// When `workspace_wide` was triggered by a conservative historical fallback
    /// (for example, an unresolvable revision or broken historical `BUILD`/`.bzl`
    /// file), describes why the historical graph could not be reconstructed.
    /// `None` for normal selection or ordinary unowned-file fallbacks.
    pub fallback_reason: Option<String>,
}

/// Direct file declarations in the checkout. In an external workspace
/// `srcs` and tool-discovered inputs live inside the selected archive.
pub fn local_sources(decl: &TargetDecl) -> Vec<&str> {
    let mut paths = Vec::new();
    if decl.attrs.label("src").is_err() {
        paths.extend(decl.attrs.get("src").and_then(AttrValue::as_str));
        paths.extend(
            decl.attrs
                .string_list_opt("srcs")
                .unwrap_or_default()
                .iter()
                .map(String::as_str),
        );
        if decl.kind == "npm_workspace" {
            if let Ok(Some(scripts)) = decl.attrs.dict_opt("scripts") {
                for spec in scripts.values().filter_map(AttrValue::as_dict) {
                    if let Some(inputs) = spec.get("inputs").and_then(AttrValue::as_string_list) {
                        paths.extend(inputs.iter().map(String::as_str));
                    }
                }
            }
        }
    }
    if decl.kind == "service" {
        paths.extend(
            decl.attrs
                .string_list_opt("init_sql")
                .unwrap_or_default()
                .iter()
                .map(String::as_str),
        );
    }
    if decl.kind == "patch_tree" {
        paths.extend(
            decl.attrs
                .string_list_opt("patches")
                .unwrap_or_default()
                .iter()
                .map(String::as_str),
        );
    }
    if decl.kind == "overlay_tree" {
        if let Ok(Some(files)) = decl.attrs.dict_opt("files") {
            paths.extend(files.values().filter_map(AttrValue::as_str));
        }
    }
    paths
}

/// Compute direct selection before invoking native tools. A BUILD file controls
/// naming, but a parent workspace can still sweep through that directory and a
/// parent rule can explicitly name the file. Use paths, even for deletions.
/// A rule with unknown discovery behavior conservatively covers its subtree.
fn direct_inputs<'a>(
    declarations: impl Iterator<Item = &'a TargetDecl>,
    package_files: &BTreeMap<String, Vec<PathBuf>>,
) -> BTreeMap<Label, Vec<PathBuf>> {
    let mut nested: BTreeMap<&Path, Vec<&PathBuf>> = BTreeMap::new();
    for (package, files) in package_files {
        for ancestor in Path::new(package).ancestors().skip(1) {
            nested.entry(ancestor).or_default().extend(files);
        }
    }
    let mut seeds = BTreeMap::new();
    for decl in declarations {
        let package = decl.label.package();
        let mut hits = package_files.get(package).cloned().unwrap_or_default();
        let base = Path::new(package);
        if let Some(candidates) = nested.get(base) {
            let declared = local_sources(decl)
                .into_iter()
                .map(|src| base.join(src))
                .collect::<BTreeSet<_>>();
            for &path in candidates {
                let covers = match decl.kind.as_str() {
                    "filegroup" | "alias" | "genrule" | "command_test" => declared.contains(path),
                    "cargo_workspace" => {
                        // Cargo can inspect member metadata even when the
                        // declaration excludes the member's sources.
                        decl.attrs.label("src").is_err()
                            && (path.ends_with("Cargo.toml")
                                || !decl
                                    .attrs
                                    .string_list_opt("exclude")
                                    .unwrap_or_default()
                                    .iter()
                                    .any(|dir| !dir.is_empty() && path.starts_with(base.join(dir))))
                    }
                    _ => true,
                };
                if covers {
                    hits.push(path.clone());
                }
            }
        }
        if !hits.is_empty() {
            let files = seeds.entry(decl.label.clone()).or_insert_with(Vec::new);
            files.extend(hits);
        }
    }
    for files in seeds.values_mut() {
        files.sort();
        files.dedup();
    }
    seeds
}

type Seeds = BTreeMap<Label, Vec<PathBuf>>;

/// Possible direct readers outside the nearest package, before rule analysis.
pub fn enclosing_readers(graph: &TargetGraph, package: &str, path: &Path) -> Vec<Label> {
    direct_inputs(
        graph.targets().filter(|d| d.label.package() != package),
        &BTreeMap::from([(package.to_owned(), vec![path.to_owned()])]),
    )
    .into_keys()
    .collect()
}

fn selection_inputs(
    root: &Path,
    graph: &TargetGraph,
    changed: &[PathBuf],
) -> (Seeds, Vec<PathBuf>) {
    let mut packages: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    let mut unowned = Vec::new();
    for path in changed {
        match owner(root, path) {
            Some(package) => packages.entry(package).or_default().push(path.clone()),
            None => unowned.push(path.clone()),
        }
    }
    (direct_inputs(graph.targets(), &packages), unowned)
}

/// Select direct consumers, their dependents, and all targets in each
/// changed package. A path without a package widens selection to all targets.
pub fn affected(workspace_root: &Path, graph: &TargetGraph, changed: &[PathBuf]) -> Affected {
    let (inputs, unowned) = selection_inputs(workspace_root, graph, changed);
    select(graph, &inputs, unowned)
}

fn select(graph: &TargetGraph, inputs: &Seeds, unowned: Vec<PathBuf>) -> Affected {
    if !unowned.is_empty() {
        return Affected {
            targets: graph.targets().map(|t| t.label.clone()).collect(),
            workspace_wide: true,
            unowned,
            fallback_reason: None,
        };
    }
    Affected {
        targets: dependents(graph, inputs.keys().cloned())
            .into_iter()
            .collect(),
        workspace_wide: false,
        unowned: Vec::new(),
        fallback_reason: None,
    }
}

/// Choose warm-mode targets using the same reader rules as verification.
/// Unowned edits do not change execution mode. Explicit pins are additive.
pub fn incremental_targets(
    root: &Path,
    graph: &TargetGraph,
    changed: &[PathBuf],
    pinned: impl IntoIterator<Item = Label>,
) -> BTreeSet<Label> {
    let (inputs, _) = selection_inputs(root, graph, changed);
    dependents(graph, inputs.into_keys().chain(pinned))
}

fn dependents(graph: &TargetGraph, seeds: impl Iterator<Item = Label>) -> BTreeSet<Label> {
    // Reverse-dependency index: base dep → the targets that declared it.
    let mut rdeps: HashMap<Label, Vec<&Label>> = HashMap::new();
    for target in graph.targets() {
        for dep in &target.deps {
            rdeps.entry(dep.base()).or_default().push(&target.label);
        }
    }

    // Reverse-closure from the seeds (a seed is itself affected).
    let mut reached: BTreeSet<Label> = BTreeSet::new();
    let mut stack: Vec<_> = seeds.collect();
    while let Some(label) = stack.pop() {
        if reached.insert(label.clone()) {
            if let Some(dependents) = rdeps.get(&label) {
                stack.extend(dependents.iter().map(|l| (*l).clone()));
            }
        }
    }

    reached
}

/// A shortest forward-dependency path from `from` to **any** target in `targets`, or
/// `None` if none is reachable. The path includes both endpoints (`from` first, the
/// matched target last); if `from` is itself in `targets`, the path is just `[from]`.
///
/// **Deterministic and stable under cosmetic dep reordering:** the BFS explores each
/// node's dependencies in **sorted-label order** and uses maps only for membership /
/// parent lookup (never to *order* exploration), so the chosen path is independent of
/// declaration order and `HashMap` iteration order. Among equal-length paths, the one
/// through the earlier-sorting dependency wins.
pub fn shortest_path(
    graph: &TargetGraph,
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
        let Some(decl) = graph.get(&node) else {
            continue;
        };
        let mut deps: Vec<Label> = decl.deps.iter().map(Label::base).collect();
        deps.sort();
        deps.dedup();
        for dep in deps {
            if !visited.insert(dep.clone()) {
                continue;
            }
            parent.insert(dep.clone(), node.clone());
            if targets.contains(&dep) {
                return Some(reconstruct(&parent, from, &dep));
            }
            queue.push_back(dep);
        }
    }
    None
}

/// Why one target is affected: the shortest dependency chain from `target` to a
/// directly-changed target, plus the changed files in that target's package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AffectedExplanation {
    pub target: Label,
    /// Dependency chain starting at `target` and ending at the directly-changed
    /// target (`[target]` when `target`'s own package changed). Empty when
    /// `workspace_wide` is true.
    pub path: Vec<Label>,
    /// Changed files in the changed package (or the unowned files when
    /// `workspace_wide` is true).
    pub files: Vec<PathBuf>,
}

/// Like [`affected`], additionally returning a deterministic explanation for
/// every affected target (shortest path to a changed seed + changed files).
pub fn affected_explained(
    workspace_root: &Path,
    graph: &TargetGraph,
    changed: &[PathBuf],
) -> (Affected, Vec<AffectedExplanation>) {
    let (inputs, unowned) = selection_inputs(workspace_root, graph, changed);
    explain_seeds(graph, inputs, unowned)
}

/// Find readers of explicit sources that Git cannot compare by their
/// declared name. Can run concurrently with collecting the Git diff.
/// These are selection evidence, never reported as Git edits.
pub fn opaque_source_readers(root: &Path, graph: &TargetGraph) -> Vec<AffectedExplanation> {
    let mut paths = BTreeMap::<String, Vec<Label>>::new();
    for decl in graph.targets() {
        for source in local_sources(decl) {
            let path = Path::new(decl.label.package()).join(source);
            if let Some(key) = path.to_str() {
                paths
                    .entry(key.to_owned())
                    .or_default()
                    .push(decl.label.clone());
            }
        }
    }
    let mut seeds = Seeds::new();
    // check-ignore rejects paths beyond a symlink. Keep the readers of
    // links, including dangling ones, even when Git reports a clean tree.
    let mut checked = HashMap::new();
    paths.retain(|name, labels| {
        let path = Path::new(name);
        let linked = path
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
            || path
                .ancestors()
                .take_while(|a| !a.as_os_str().is_empty())
                .any(|a| {
                    *checked
                        .entry(a.to_owned())
                        .or_insert_with(|| root.join(a).is_symlink())
                });
        if linked {
            for label in labels {
                seeds
                    .entry(label.clone())
                    .or_default()
                    .push(path.to_owned());
            }
        }
        !linked
    });
    // On a failed probe, retain all possible readers. A failed Git command
    // provides no evidence for omitting a test.
    let ignored = changes::ignored_batch(root, paths.keys().map(String::as_str)).ok();
    for (name, labels) in paths {
        if ignored.as_ref().is_none_or(|set| set.contains(&name)) {
            for label in labels {
                seeds.entry(label).or_default().push(PathBuf::from(&name));
            }
        }
    }
    if seeds.is_empty() {
        return Vec::new();
    }
    explain_seeds(graph, seeds, Vec::new()).1
}

/// Preserve explanations from the actual diff when both sources agree.
pub fn include_opaque_sources(
    extra: Vec<AffectedExplanation>,
    result: &mut Affected,
    explanations: &mut Vec<AffectedExplanation>,
) {
    if result.workspace_wide || extra.is_empty() {
        return;
    }
    let mut selected: BTreeSet<_> = result.targets.drain(..).collect();
    for exp in extra {
        if selected.insert(exp.target.clone()) {
            explanations.push(exp);
        }
    }
    result.targets.extend(selected);
    explanations.sort_by(|a, b| a.target.cmp(&b.target));
}

fn explain_seeds(
    graph: &TargetGraph,
    inputs: Seeds,
    unowned: Vec<PathBuf>,
) -> (Affected, Vec<AffectedExplanation>) {
    let result = select(graph, &inputs, unowned);
    if result.workspace_wide {
        let explanations = result
            .targets
            .iter()
            .map(|target| AffectedExplanation {
                target: target.clone(),
                path: Vec::new(),
                files: result.unowned.clone(),
            })
            .collect();
        return (result, explanations);
    }

    let seeds = inputs.keys().cloned().collect();
    let mut explanations = Vec::with_capacity(result.targets.len());
    for target in &result.targets {
        let path = shortest_path(graph, target, &seeds).unwrap_or_else(|| vec![target.clone()]);
        let files = path
            .last()
            .and_then(|seed| inputs.get(seed))
            .cloned()
            .unwrap_or_default();
        explanations.push(AffectedExplanation {
            target: target.clone(),
            path,
            files,
        });
    }
    (result, explanations)
}

/// Like [`affected_explained`], but sound under graph-mutating Git diffs.
///
/// Compares the historical [`TargetGraph`] and package layout at `revision`
/// (a resolved Git ref for `--since`, the merge-base commit hash for `--base`,
/// or `"HEAD"` for dirty working-tree queries) against the current `graph`:
///
/// - **Fast path:** when `changed` contains no graph-defining files (`BUILD`,
///   `BUILD.anneal`, `*.bzl`, workspace policy and library pins, `CMakeCache.txt`), delegates
///   directly to [`affected_explained`] without invoking Git.
/// - **Before-and-after selection:** captures removed targets, removed packages,
///   removed/rerouted dependency edges, package boundary shifts (added/removed
///   nested `BUILD`/`BUILD.anneal`/`anneal.toml`/`CMakeCache.txt`), and `.bzl`
///   macro edits, taking the reverse-dependency closure over the union of old
///   and new edges and returning surviving targets in `graph`.
/// - **Conservative fallback:** if the historical graph at `revision` cannot be
///   reconstructed cleanly (missing/shallow revision, non-git workspace, broken
///   or ambiguous historical `BUILD`/`.bzl` files, etc.), falls back to
///   `workspace_wide = true` with `fallback_reason = Some(...)`.
///
/// Historical reads use read-only Git object-database plumbing (`rev-parse`,
/// `ls-tree -r -z`, `cat-file --batch`) with hooks, fsmonitor, external diffs,
/// and filters disabled — never modifying or checking out the host worktree.
pub fn affected_with_history(
    workspace_root: &Path,
    graph: &TargetGraph,
    changed: &[PathBuf],
    revision: &str,
) -> (Affected, Vec<AffectedExplanation>) {
    history::affected_with_history(workspace_root, graph, changed, revision)
}

/// A shortest dependency path from `from` to `to` (`why <from> <to>`), or `None`.
pub fn why(graph: &TargetGraph, from: &Label, to: &Label) -> Option<Vec<Label>> {
    let mut target = BTreeSet::new();
    target.insert(to.clone());
    shortest_path(graph, from, &target)
}

/// Enumerate up to `limit` simple forward-dependency paths from `from` to `to`
/// in shortest-first, deterministic label order (`why --all <from> <to>`).
/// Returns `(paths, truncated)` where `truncated` is `true` if more than `limit`
/// paths exist.
pub fn why_all(
    graph: &TargetGraph,
    from: &Label,
    to: &Label,
    limit: usize,
) -> (Vec<Vec<Label>>, bool) {
    let from = &from.base();
    let to = &to.base();
    if limit == 0 {
        return (Vec::new(), why(graph, from, to).is_some());
    }
    if from == to {
        return (vec![vec![from.clone()]], false);
    }

    let mut paths: Vec<Vec<Label>> = Vec::new();
    let mut truncated = false;
    let mut queue: VecDeque<Vec<Label>> = VecDeque::new();
    queue.push_back(vec![from.clone()]);

    while let Some(path) = queue.pop_front() {
        let last = path.last().expect("path is non-empty");
        let Some(decl) = graph.get(last) else {
            continue;
        };
        let mut deps: Vec<Label> = decl.deps.iter().map(Label::base).collect();
        deps.sort();
        deps.dedup();
        for dep in deps {
            if path.contains(&dep) {
                continue; // keep paths simple (cycle-safe)
            }
            let mut next = path.clone();
            next.push(dep.clone());
            if &dep == to {
                if paths.len() < limit {
                    paths.push(next);
                } else {
                    truncated = true;
                    return (paths, truncated);
                }
            } else {
                queue.push_back(next);
            }
        }
    }
    (paths, truncated)
}

/// Reconstruct the path `from → … → to` by following parent pointers back from `to`.
fn reconstruct(parent: &HashMap<Label, Label>, from: &Label, to: &Label) -> Vec<Label> {
    let mut path = vec![to.clone()];
    let mut cur = to.clone();
    while &cur != from {
        let p = parent[&cur].clone();
        path.push(p.clone());
        cur = p;
    }
    path.reverse();
    path
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// A workspace with `BUILD` files at the root, `app/`, and the nested `app/sub/`.
    fn workspace() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        for pkg in ["", "app", "app/sub", "crates/lib"] {
            let dir = tmp.path().join(pkg);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("BUILD"), "").unwrap();
        }
        // A directory with no BUILD anywhere above it (other than... the root has one).
        std::fs::create_dir_all(tmp.path().join("docs")).unwrap();
        tmp
    }

    fn own(root: &Path, p: &str) -> Option<String> {
        owner(root, &PathBuf::from(p))
    }

    #[test]
    fn nearest_enclosing_package_wins() {
        let ws = workspace();
        let root = ws.path();
        assert_eq!(own(root, "app/src/lib.rs").as_deref(), Some("app"));
        // The nested package shadows its parent.
        assert_eq!(own(root, "app/sub/mod.rs").as_deref(), Some("app/sub"));
        assert_eq!(
            own(root, "crates/lib/src/x.rs").as_deref(),
            Some("crates/lib")
        );
    }

    #[test]
    fn falls_back_to_the_root_package() {
        let ws = workspace();
        // `docs/` has no BUILD, but the root does, so the root package owns it.
        assert_eq!(own(ws.path(), "docs/readme.md").as_deref(), Some(""));
        assert_eq!(own(ws.path(), "top.txt").as_deref(), Some(""));
    }

    #[test]
    fn deleted_file_path_still_resolves() {
        let ws = workspace();
        // The file does not exist; ownership is by path, so `app` still owns it.
        assert_eq!(
            own(ws.path(), "app/was/here/gone.rs").as_deref(),
            Some("app")
        );
    }

    #[test]
    fn unowned_when_no_build_ancestor() {
        // A workspace with no root BUILD: a file outside every package is unowned.
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("app")).unwrap();
        std::fs::write(tmp.path().join("app/BUILD"), "").unwrap();
        std::fs::create_dir_all(tmp.path().join("loose")).unwrap();
        assert_eq!(own(tmp.path(), "loose/x.txt"), None);
        assert_eq!(own(tmp.path(), "app/x.rs").as_deref(), Some("app"));
    }

    #[test]
    fn owner_supports_build_anneal_and_ignores_build_dirs_and_lowercase_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("build")).unwrap();
        std::fs::write(root.join("BUILD.anneal"), "").unwrap();
        std::fs::create_dir_all(root.join("sub/build")).unwrap();
        std::fs::create_dir_all(root.join("lower")).unwrap();
        std::fs::write(root.join("lower/build"), "#!/bin/sh\n").unwrap();
        std::fs::create_dir_all(root.join("nested")).unwrap();
        std::fs::write(root.join("nested/BUILD.anneal"), "").unwrap();
        std::fs::create_dir_all(root.join("nested/inner")).unwrap();
        std::fs::write(root.join("nested/inner/BUILD"), "").unwrap();

        // Root BUILD.anneal owns top-level files and directories containing only `build/` or lowercase `build`.
        assert_eq!(own(root, "README.md").as_deref(), Some(""));
        assert_eq!(own(root, "sub/src/main.c").as_deref(), Some(""));
        assert_eq!(own(root, "lower/file.c").as_deref(), Some(""));
        // Nested BUILD.anneal and inner BUILD shadow their ancestors, including for deleted paths.
        assert_eq!(own(root, "nested/gone/file.c").as_deref(), Some("nested"));
        assert_eq!(
            own(root, "nested/inner/mod.rs").as_deref(),
            Some("nested/inner")
        );
    }

    #[test]
    fn try_owner_rejects_ambiguous_dual_build_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("BUILD"), "").unwrap();
        std::fs::create_dir_all(root.join("dual")).unwrap();
        std::fs::write(root.join("dual/BUILD"), "").unwrap();
        std::fs::write(root.join("dual/BUILD.anneal"), "").unwrap();

        let err = try_owner(root, Path::new("dual/src.rs")).unwrap_err();
        assert!(
            err.to_string().contains("dual/BUILD") && err.to_string().contains("dual/BUILD.anneal"),
            "{err}"
        );
        // Infallible `owner` does not silently fall through to the outer root package.
        assert_eq!(own(root, "dual/src.rs"), None);
    }
}

#[cfg(test)]
mod affected_tests {
    use super::*;
    use anneal_loader::load_workspace;
    use anneal_rules::builtin_rules;

    /// `app → lib → base`, plus an independent `other`. `data`-style genrule deps carry
    /// the edges the reverse-closure walks.
    fn diamond_workspace() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        let write = |pkg: &str, build: &str| {
            let dir = tmp.path().join(pkg);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("BUILD"), build).unwrap();
        };
        write(
            "base",
            "genrule(name = \"base\", outs = [\"b\"], cmd = \"echo > $(OUTS)\")\n",
        );
        write("lib", "genrule(name = \"lib\", deps = [\"//base:base\"], outs = [\"l\"], cmd = \"echo > $(OUTS)\")\n");
        write("app", "genrule(name = \"app\", deps = [\"//lib:lib\"], outs = [\"a\"], cmd = \"echo > $(OUTS)\")\n");
        write(
            "other",
            "genrule(name = \"other\", outs = [\"o\"], cmd = \"echo > $(OUTS)\")\n",
        );
        tmp
    }

    fn affected_labels(root: &Path, graph: &TargetGraph, changed: &[&str]) -> Vec<String> {
        let paths: Vec<PathBuf> = changed.iter().map(PathBuf::from).collect();
        affected(root, graph, &paths)
            .targets
            .iter()
            .map(|l| l.to_string())
            .collect()
    }

    #[test]
    fn change_propagates_up_the_reverse_closure() {
        let tmp = diamond_workspace();
        let graph = load_workspace(tmp.path(), &builtin_rules()).unwrap();

        // Editing base affects base and everything that (transitively) depends on it.
        assert_eq!(
            affected_labels(tmp.path(), &graph, &["base/src.txt"]),
            vec!["//app:app", "//base:base", "//lib:lib"],
        );
        // Editing a leaf consumer affects only itself.
        assert_eq!(
            affected_labels(tmp.path(), &graph, &["app/src.txt"]),
            vec!["//app:app"],
        );
        // An independent package is isolated.
        assert_eq!(
            affected_labels(tmp.path(), &graph, &["other/src.txt"]),
            vec!["//other:other"],
        );
    }

    #[test]
    fn nested_changes_reach_enclosing_readers_and_consumers_even_after_deletion() {
        let tmp = diamond_workspace();
        let root = tmp.path();
        std::fs::write(
            root.join("BUILD"),
            r#"
cargo_workspace(name="ws", exclude=["base/ignored"])
command_test(name="direct",srcs=["base/src.rs"],cmd="true")
command_test(name="unrelated",srcs=["unrelated"],cmd="true")
alias(name="use_ws", actual="//:ws")
        "#,
        )
        .unwrap();
        let graph = load_workspace(root, &builtin_rules()).unwrap();
        let path = PathBuf::from("base/src.rs");
        let (selected, reasons) = affected_explained(root, &graph, std::slice::from_ref(&path));
        assert!(!selected.workspace_wide);
        let labels: BTreeSet<String> = selected.targets.iter().map(ToString::to_string).collect();
        for name in [
            "//:ws",
            "//:use_ws",
            "//:direct",
            "//base:base",
            "//app:app",
        ] {
            assert!(labels.contains(name), "{name} absent from {labels:?}");
        }
        assert!(!labels.contains("//:unrelated"));
        let why = reasons
            .iter()
            .find(|r| r.target.to_string() == "//:use_ws")
            .unwrap();
        assert_eq!(why.path.len(), 2);
        assert_eq!(why.files.as_slice(), std::slice::from_ref(&path));
        assert_eq!(
            incremental_targets(root, &graph, &[path], []),
            selected.targets.into_iter().collect()
        );
        assert!(!affected_labels(root, &graph, &["base/ignored/file"]).contains(&"//:ws".into()));
        assert!(
            affected_labels(root, &graph, &["base/ignored/Cargo.toml"]).contains(&"//:ws".into())
        );
    }

    #[test]
    fn workspace_policy_is_global_even_with_a_root_build() {
        let tmp = diamond_workspace();
        std::fs::write(
            tmp.path().join("BUILD"),
            "command_test(name='root',cmd='true')",
        )
        .unwrap();
        let graph = load_workspace(tmp.path(), &builtin_rules()).unwrap();
        for name in [
            "anneal.toml",
            "anneal.libraries.toml",
            "anneal.libraries.lock",
            "flake.nix",
            "flake.lock",
        ] {
            let changed = [PathBuf::from(name)];
            let result = affected(tmp.path(), &graph, &changed);
            assert!(result.workspace_wide);
            assert_eq!(result.targets.len(), 5);
            assert!(history::is_graph_defining(&changed[0]));
            let (historical, _) =
                history::affected_with_history(tmp.path(), &graph, &changed, "HEAD");
            assert!(historical.workspace_wide);
            assert_eq!(historical.targets, result.targets);
            assert_eq!(historical.fallback_reason, None);
        }
        assert_eq!(
            owner(tmp.path(), Path::new("app/anneal.libraries.lock")).as_deref(),
            Some("app")
        );
    }

    #[test]
    fn unowned_change_is_conservatively_workspace_wide() {
        let tmp = diamond_workspace(); // no root BUILD → a root-level file is unowned
        let graph = load_workspace(tmp.path(), &builtin_rules()).unwrap();

        let result = affected(tmp.path(), &graph, &[PathBuf::from("flake.nix")]);
        assert!(
            result.workspace_wide,
            "an unowned change forces workspace-wide"
        );
        assert_eq!(result.unowned, vec![PathBuf::from("flake.nix")]);
        // Every target is affected.
        assert_eq!(result.targets.len(), 4);
    }
}

#[cfg(test)]
mod why_tests {
    use super::*;
    use anneal_loader::load_workspace;
    use anneal_rules::builtin_rules;

    fn label(s: &str) -> Label {
        Label::parse(s).unwrap()
    }

    fn path_str(graph: &TargetGraph, from: &str, to: &str) -> Option<Vec<String>> {
        why(graph, &label(from), &label(to)).map(|p| p.iter().map(|l| l.to_string()).collect())
    }

    #[test]
    fn finds_a_path_and_reports_none_when_unreachable() {
        let tmp = tempfile::tempdir().unwrap();
        let write = |pkg: &str, build: &str| {
            let dir = tmp.path().join(pkg);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("BUILD"), build).unwrap();
        };
        write(
            "base",
            "genrule(name = \"base\", outs = [\"b\"], cmd = \"echo > $(OUTS)\")\n",
        );
        write("lib", "genrule(name = \"lib\", deps = [\"//base:base\"], outs = [\"l\"], cmd = \"echo > $(OUTS)\")\n");
        write("app", "genrule(name = \"app\", deps = [\"//lib:lib\"], outs = [\"a\"], cmd = \"echo > $(OUTS)\")\n");
        write(
            "other",
            "genrule(name = \"other\", outs = [\"o\"], cmd = \"echo > $(OUTS)\")\n",
        );
        let graph = load_workspace(tmp.path(), &builtin_rules()).unwrap();

        assert_eq!(
            path_str(&graph, "//app:app", "//base:base"),
            Some(vec![
                "//app:app".into(),
                "//lib:lib".into(),
                "//base:base".into()
            ]),
        );
        // No path to an independent target.
        assert_eq!(path_str(&graph, "//app:app", "//other:other"), None);
        // A target trivially reaches itself.
        assert_eq!(
            path_str(&graph, "//app:app", "//app:app"),
            Some(vec!["//app:app".into()])
        );
    }

    #[test]
    fn tie_break_is_deterministic_via_sorted_labels() {
        // `app` reaches `base` through two equal-length routes (`ma` and `mz`). The
        // sorted-label rule must always pick the one through the earlier label (`ma`),
        // regardless of the order deps are declared in the BUILD file.
        let tmp = tempfile::tempdir().unwrap();
        let write = |pkg: &str, build: &str| {
            let dir = tmp.path().join(pkg);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("BUILD"), build).unwrap();
        };
        write(
            "base",
            "genrule(name = \"base\", outs = [\"b\"], cmd = \"echo > $(OUTS)\")\n",
        );
        write("ma", "genrule(name = \"m\", deps = [\"//base:base\"], outs = [\"x\"], cmd = \"echo > $(OUTS)\")\n");
        write("mz", "genrule(name = \"m\", deps = [\"//base:base\"], outs = [\"x\"], cmd = \"echo > $(OUTS)\")\n");
        // Declare deps in NON-sorted order (mz before ma) to prove the result is
        // independent of declaration order.
        write("app", "genrule(name = \"app\", deps = [\"//mz:m\", \"//ma:m\"], outs = [\"a\"], cmd = \"echo > $(OUTS)\")\n");
        let graph = load_workspace(tmp.path(), &builtin_rules()).unwrap();

        assert_eq!(
            path_str(&graph, "//app:app", "//base:base"),
            Some(vec![
                "//app:app".into(),
                "//ma:m".into(),
                "//base:base".into()
            ]),
            "sorted-label tie-break picks the `ma` route despite `mz` being declared first",
        );

        let (all_paths, truncated) = why_all(
            &graph,
            &Label::parse("//app:app").unwrap(),
            &Label::parse("//base:base").unwrap(),
            10,
        );
        assert!(!truncated);
        assert_eq!(all_paths.len(), 2);
        assert_eq!(
            all_paths[0]
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            vec!["//app:app", "//ma:m", "//base:base"]
        );
        assert_eq!(
            all_paths[1]
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            vec!["//app:app", "//mz:m", "//base:base"]
        );

        let (limited, trunc) = why_all(
            &graph,
            &Label::parse("//app:app").unwrap(),
            &Label::parse("//base:base").unwrap(),
            1,
        );
        assert!(trunc);
        assert_eq!(limited.len(), 1);
    }

    #[test]
    fn affected_explained_includes_changed_files_and_chain() {
        let tmp = tempfile::tempdir().unwrap();
        let write = |pkg: &str, build: &str| {
            let dir = tmp.path().join(pkg);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("BUILD"), build).unwrap();
        };
        write(
            "lib",
            "genrule(name = \"lib\", outs = [\"l\"], cmd = \"true\")\n",
        );
        write(
            "app",
            "genrule(name = \"app\", deps = [\"//lib:lib\"], outs = [\"a\"], cmd = \"true\")\n",
        );
        let graph = load_workspace(tmp.path(), &builtin_rules()).unwrap();
        let changed = vec![PathBuf::from("lib/src.rs")];
        let (res, explanations) = affected_explained(tmp.path(), &graph, &changed);
        assert!(!res.workspace_wide);
        assert_eq!(explanations.len(), 2);

        let app_exp = explanations
            .iter()
            .find(|e| e.target == Label::parse("//app:app").unwrap())
            .unwrap();
        assert_eq!(
            app_exp
                .path
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            vec!["//app:app", "//lib:lib"]
        );
        assert_eq!(app_exp.files, vec![PathBuf::from("lib/src.rs")]);
    }
}
