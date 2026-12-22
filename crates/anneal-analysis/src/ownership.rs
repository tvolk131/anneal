//! Analysis-derived input → target ownership index (scoped verification).
//!
//! Every analyzed target records what its rule observed of the workspace source
//! tree through [`RuleContext`](anneal_rules::RuleContext): files it read, the
//! directories whose membership it enumerated, entries those enumerations
//! deliberately skipped, and paths it probed and found missing (plus the
//! target's own BUILD file). [`SourceIndex`] inverts those per-target
//! observations into *workspace-relative path → labels*, independent of package
//! boundaries: a root `cargo_workspace` that walks `crates/foo/src/lib.rs` owns
//! that file even when `crates/foo/BUILD` declares a package of its own.
//!
//! The index is only as complete as the reads that go through the context.
//! Inputs the loader evaluates (`load()`ed `.bzl` files, libraries, `anneal.toml`)
//! and anything a rule reads behind the context's back are not attributed; see
//! [`ChangeOwners::fallback`] and [`ChangeOwners::unowned`].

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use anneal_core::Label;
use anneal_rules::SourcePathRecorder;

/// What one analyzed target observed of the workspace source tree. All paths
/// are workspace-relative; the workspace root is the empty path.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceReads {
    /// Files (and enumerated directory entries) read directly, including the
    /// target's BUILD file.
    pub files: BTreeSet<PathBuf>,
    /// Directories whose membership was enumerated (`list_dir`, every directory
    /// a `source_tree` walk visited).
    pub dirs: BTreeSet<PathBuf>,
    /// Entries an enumeration saw and deliberately skipped (ignored dirs,
    /// nested standalone workspaces, materialized copies).
    pub excluded: BTreeSet<PathBuf>,
    /// Paths probed and found missing.
    pub absent: BTreeSet<PathBuf>,
}

impl SourceReads {
    pub(crate) fn from_recorder(recorder: &SourcePathRecorder) -> Self {
        SourceReads {
            files: recorder.paths().clone(),
            dirs: recorder.listed_dirs().clone(),
            excluded: recorder.excluded_paths().clone(),
            absent: recorder.absent_paths().clone(),
        }
    }
}

/// Why labels own one changed path.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PathOwners {
    /// Read the path, or (for a directory path) something beneath it.
    pub read: BTreeSet<Label>,
    /// Enumerated a directory in which the path is (or would be) an entry: an
    /// added or deleted path changes what the rule saw. Conservative for
    /// predicate-filtered walks (e.g. manifest-only staging), where a modified
    /// non-matching file is reported here although its content was not read.
    pub member: BTreeSet<Label>,
    /// Probed the path (or an ancestor directory) and found it missing.
    pub probed: BTreeSet<Label>,
}

impl PathOwners {
    /// Every owning label, whatever the reason.
    pub fn all(&self) -> BTreeSet<Label> {
        let mut all = self.read.clone();
        all.extend(self.member.iter().cloned());
        all.extend(self.probed.iter().cloned());
        all
    }

    pub fn is_empty(&self) -> bool {
        self.read.is_empty() && self.member.is_empty() && self.probed.is_empty()
    }
}

/// The outcome of mapping a change set through a [`SourceIndex`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChangeOwners {
    /// Labels that read, enumerated or probed at least one changed path.
    pub direct: BTreeSet<Label>,
    /// `direct` plus all of their transitive dependents inside the analyzed
    /// graph (what must be re-verified).
    pub affected: BTreeSet<Label>,
    /// Per changed (normalized) path, who owns it and why. Paths without owners
    /// are listed with empty owners.
    pub by_path: BTreeMap<PathBuf, PathOwners>,
    /// Changed paths that no analyzed label observed. Safe to ignore only if
    /// every relevant label was analyzed and no reader bypasses the context.
    pub unowned: BTreeSet<PathBuf>,
    /// Changed paths the read index cannot attribute — loader/config inputs
    /// (root `anneal.toml`, `anneal.libraries.{toml,lock}`, `anneal-library.toml`,
    /// `load()`ed `*.bzl`) and BUILD files no analyzed target owns — plus any path that
    /// is not a clean workspace-relative path. Non-empty ⇒ run everything.
    pub fallback: BTreeSet<PathBuf>,
}

impl ChangeOwners {
    /// The conservative signal: the change set includes inputs this index
    /// cannot attribute to targets, so scoped selection must not be trusted.
    pub fn requires_full(&self) -> bool {
        !self.fallback.is_empty()
    }
}

/// Workspace-relative source path → analyzed labels, across every target of
/// one [`ActionGraph`](crate::ActionGraph). Build with
/// [`ActionGraph::source_index`](crate::ActionGraph::source_index).
#[derive(Debug, Clone, Default)]
pub struct SourceIndex {
    readers: BTreeMap<PathBuf, BTreeSet<Label>>,
    dirs: BTreeMap<PathBuf, BTreeSet<Label>>,
    absent: BTreeMap<PathBuf, BTreeSet<Label>>,
    reads: BTreeMap<Label, Arc<SourceReads>>,
    /// label → analyzed dependents (reverse edges).
    dependents: BTreeMap<Label, BTreeSet<Label>>,
}

impl SourceIndex {
    pub(crate) fn build<'a>(
        reads: impl IntoIterator<Item = (&'a Label, &'a Arc<SourceReads>)>,
        deps: &HashMap<Label, Vec<Label>>,
    ) -> Self {
        let mut index = SourceIndex::default();
        for (label, target_reads) in reads {
            for path in &target_reads.files {
                insert(&mut index.readers, path, label);
            }
            for path in &target_reads.dirs {
                insert(&mut index.dirs, path, label);
            }
            for path in &target_reads.absent {
                insert(&mut index.absent, path, label);
            }
            index.reads.insert(label.clone(), Arc::clone(target_reads));
        }
        for (label, target_deps) in deps {
            for dep in target_deps {
                index
                    .dependents
                    .entry(dep.clone())
                    .or_default()
                    .insert(label.clone());
            }
        }
        index
    }

    /// The simple grouped view: every path read directly (files, enumerated
    /// entries, BUILD files) → the labels that read it.
    pub fn readers(&self) -> &BTreeMap<PathBuf, BTreeSet<Label>> {
        &self.readers
    }

    /// Enumerated directory → the labels whose analysis depends on its
    /// membership.
    pub fn listed_dirs(&self) -> &BTreeMap<PathBuf, BTreeSet<Label>> {
        &self.dirs
    }

    /// Path probed and found missing → the labels that probed it.
    pub fn absent_probes(&self) -> &BTreeMap<PathBuf, BTreeSet<Label>> {
        &self.absent
    }

    /// Per-label observations.
    pub fn target_reads(&self, label: &Label) -> Option<&SourceReads> {
        self.reads.get(label).map(Arc::as_ref)
    }

    /// Labels in the index (every analyzed target).
    pub fn labels(&self) -> impl Iterator<Item = &Label> + '_ {
        self.reads.keys()
    }

    /// Who owns one workspace-relative `path` — a file or directory that was
    /// added, modified or deleted. Returns `None` for paths that are not clean
    /// workspace-relative paths (absolute, `..`).
    pub fn owners(&self, path: &Path) -> Option<PathOwners> {
        let path = normalize(path)?;
        let mut owners = PathOwners::default();

        // Direct reads of the path, or of anything beneath it (a deleted or
        // renamed directory). The root path covers everything.
        for (read, labels) in self.readers.range(path.clone()..) {
            if !read.starts_with(&path) {
                break;
            }
            owners.read.extend(labels.iter().cloned());
        }

        // Membership: per label, the deepest enumerated proper ancestor `A`;
        // the path's entry in `A` is `C`. The change alters `A`'s membership
        // unless `C` was skipped, or `C` was an existing entry the label did
        // not descend into (a plain `list_dir` child).
        let mut decided: BTreeSet<&Label> = BTreeSet::new();
        for ancestor in path.ancestors().skip(1) {
            let Some(labels) = self.dirs.get(ancestor) else {
                continue;
            };
            let entry = child_toward(ancestor, &path);
            for label in labels {
                if !decided.insert(label) {
                    continue;
                }
                let reads = &self.reads[label];
                if reads.excluded.contains(&entry) {
                    continue;
                }
                if entry != path && reads.files.contains(&entry) {
                    continue;
                }
                owners.member.insert(label.clone());
            }
        }
        // A directory path itself that was enumerated: its listers own it too.
        if let Some(labels) = self.dirs.get(&path) {
            owners.member.extend(labels.iter().cloned());
        }

        // Absence probes on the path or an ancestor (creating `a/b/c` creates
        // a probed-missing `a/b`), and probes beneath a deleted directory.
        for ancestor in path.ancestors() {
            if let Some(labels) = self.absent.get(ancestor) {
                owners.probed.extend(labels.iter().cloned());
            }
        }
        for (probe, labels) in self.absent.range(path.clone()..) {
            if !probe.starts_with(&path) {
                break;
            }
            owners.probed.extend(labels.iter().cloned());
        }
        Some(owners)
    }

    /// Map a change set (workspace-relative paths; additions, modifications,
    /// deletions; files or directories) to owning and affected labels.
    pub fn owners_of_changes<I, P>(&self, paths: I) -> ChangeOwners
    where
        I: IntoIterator<Item = P>,
        P: AsRef<Path>,
    {
        let mut out = ChangeOwners::default();
        for raw in paths {
            let raw = raw.as_ref();
            let Some(path) = normalize(raw) else {
                out.fallback.insert(raw.to_path_buf());
                continue;
            };
            let owners = self.owners(&path).unwrap_or_default();
            let graph_input = is_graph_input(&path);
            if graph_input == GraphInput::Always
                || (graph_input == GraphInput::BuildFile && owners.read.is_empty())
            {
                out.fallback.insert(path.clone());
            }
            if owners.is_empty() {
                out.unowned.insert(path.clone());
            }
            out.direct.extend(owners.all());
            out.by_path.insert(path, owners);
        }
        out.affected = self.with_dependents(&out.direct);
        out
    }

    /// `labels` plus their transitive dependents within the analyzed graph.
    pub fn with_dependents(&self, labels: &BTreeSet<Label>) -> BTreeSet<Label> {
        let mut out = labels.clone();
        let mut todo: Vec<&Label> = labels.iter().collect();
        while let Some(label) = todo.pop() {
            for dependent in self.dependents.get(label).into_iter().flatten() {
                if out.insert(dependent.clone()) {
                    todo.push(dependent);
                }
            }
        }
        out
    }
}

fn insert(map: &mut BTreeMap<PathBuf, BTreeSet<Label>>, path: &Path, label: &Label) {
    map.entry(path.to_path_buf())
        .or_default()
        .insert(label.clone());
}

/// `ancestor` joined with the first component of `path` below it.
fn child_toward(ancestor: &Path, path: &Path) -> PathBuf {
    let rest = path.strip_prefix(ancestor).unwrap_or(path);
    match rest.components().next() {
        Some(first) => ancestor.join(first),
        None => path.to_path_buf(),
    }
}

/// Clean workspace-relative form: `./a//b/` → `a/b`; `.` → the empty root path.
/// Absolute paths and `..` are rejected.
fn normalize(path: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(out)
}

#[derive(PartialEq, Eq)]
enum GraphInput {
    No,
    /// A BUILD file: attributed by reads when an analyzed target owns it.
    BuildFile,
    /// Loader/config input never attributed to targets.
    Always,
}

fn is_graph_input(path: &Path) -> GraphInput {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return GraphInput::No;
    };
    if anneal_loader::BUILD_FILE_NAMES.contains(&name) {
        return GraphInput::BuildFile;
    }
    // The root `anneal.toml` configures every target; a nested one marks a
    // separate standalone workspace that this graph never loads.
    let root_config = path == Path::new("anneal.toml");
    if root_config
        || matches!(
            name,
            "anneal.libraries.toml" | "anneal.libraries.lock" | "anneal-library.toml"
        )
        || path.extension().is_some_and(|ext| ext == "bzl")
    {
        return GraphInput::Always;
    }
    GraphInput::No
}
