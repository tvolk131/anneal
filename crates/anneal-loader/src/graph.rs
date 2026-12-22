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
    /// Packages supplied by an installed virtual package (no build file on disk),
    /// with the origin description (e.g. `inferred from web/package.json`).
    virtual_origins: BTreeMap<String, String>,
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

    /// `Some(origin)` when `package` was loaded from an in-memory virtual package
    /// (opt-in manifest inference) rather than a build file on disk.
    pub fn virtual_origin(&self, package: &str) -> Option<&str> {
        self.virtual_origins.get(package).map(String::as_str)
    }

    /// All packages loaded from virtual packages, with their origins, in package order.
    pub fn virtual_packages(&self) -> impl Iterator<Item = (&str, &str)> + '_ {
        self.virtual_origins
            .iter()
            .map(|(p, o)| (p.as_str(), o.as_str()))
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

    pub(crate) fn record_virtual_origin(&mut self, package: String, origin: String) {
        self.virtual_origins.insert(package, origin);
    }

    /// Merge another graph's targets and package build-file metadata into `self`.
    pub(crate) fn merge(&mut self, other: TargetGraph) {
        self.build_files.extend(other.build_files);
        self.virtual_origins.extend(other.virtual_origins);
        self.targets.extend(other.targets);
    }
}
