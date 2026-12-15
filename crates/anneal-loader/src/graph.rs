//! The target graph: the loader's output (§3.1, §3.2).

use std::collections::BTreeMap;

use anneal_core::Label;
use anneal_rules::Attrs;

/// One target as declared in a `BUILD` file: a rule instance with validated
/// attributes and its declared dependency edges.
#[derive(Debug, Clone)]
pub struct TargetDecl {
    pub label: Label,
    /// Rule kind, e.g. `"genrule"`.
    pub kind: String,
    /// Validated, typed attributes.
    pub attrs: Attrs,
    /// Dependency labels extracted from this target's label-typed attributes.
    pub deps: Vec<Label>,
    /// Source location (`file:line:col`) of the rule call, for diagnostics.
    pub location: Option<String>,
}

/// A graph of declared targets, keyed by label. Edges are the `deps` of each
/// [`TargetDecl`]. (Package-level: roughly one node per package's worth of targets.)
#[derive(Debug, Default)]
pub struct TargetGraph {
    targets: BTreeMap<Label, TargetDecl>,
    /// Workspace-relative build file path per loaded package (e.g. `"BUILD"`,
    /// `"BUILD.anneal"`, `"app/BUILD"`, or `"app/BUILD.anneal"`).
    build_files: BTreeMap<String, String>,
}

impl TargetGraph {
    /// Look up a target by label.
    pub fn get(&self, label: &Label) -> Option<&TargetDecl> {
        self.targets.get(label)
    }

    /// Iterate all targets, in label order.
    pub fn targets(&self) -> impl Iterator<Item = &TargetDecl> + '_ {
        self.targets.values()
    }

    /// Workspace-relative build file path recorded for `package`, if loaded.
    pub fn build_file(&self, package: &str) -> Option<&str> {
        self.build_files.get(package).map(String::as_str)
    }

    pub fn len(&self) -> usize {
        self.targets.len()
    }

    pub fn is_empty(&self) -> bool {
        self.targets.is_empty()
    }

    pub(crate) fn insert(&mut self, decl: TargetDecl) {
        self.targets.insert(decl.label.clone(), decl);
    }

    pub(crate) fn record_build_file(&mut self, package: String, path: String) {
        self.build_files.insert(package, path);
    }

    /// Merge another graph's targets and package build-file metadata into `self`.
    pub(crate) fn merge(&mut self, other: TargetGraph) {
        self.build_files.extend(other.build_files);
        self.targets.extend(other.targets);
    }
}
