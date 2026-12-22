//! Providers — the typed values passed along dependency edges (§5.2).
//!
//! Milestone 1 needs one: a [`FileSet`]. A target exposes a [`ProviderSet`]; a
//! dependent reads it through its [`RuleContext`]. Richer providers (ToolchainInfo,
//! TestSuite, LibraryInfo, …) are added as the rules that produce them land.
//!
//! [`RuleContext`]: crate::RuleContext

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use anneal_action::{ActionBuilder, ArtifactKind, InputSource};
use anneal_core::Digest;

use crate::context::RuleContext;
use crate::rule::RuleError;

/// Where an artifact's content comes from — mirroring [`anneal_action::InputSource`],
/// so a provider can carry both resolved sources and not-yet-produced outputs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArtifactSource {
    /// Concrete content, known at analysis time (a source file, a `filegroup`).
    Source(Digest),
    /// An output produced by an action, identified by the producing action's id
    /// (its [`anneal_action::Action::name`]) and output name. Resolved to content at
    /// execution time.
    Output { action: String, name: String },
}

impl ArtifactSource {
    /// Lower this provider-level source to the action-level [`InputSource`] an
    /// [`ActionBuilder`] consumes. A blanket `From` can't live in either crate (orphan
    /// rule: in `anneal-rules` neither `From` nor `InputSource` is local; `anneal-exec`
    /// can't see `ArtifactSource`), so it's an inherent method here, where the type is local.
    pub(crate) fn to_input_source(&self) -> InputSource {
        match self {
            ArtifactSource::Source(digest) => InputSource::Blob(*digest),
            ArtifactSource::Output { action, name } => InputSource::Output {
                action: action.clone(),
                name: name.clone(),
            },
        }
    }
}

/// A file or directory tree exposed by a target, with a logical (relative) path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Artifact {
    pub path: PathBuf,
    pub source: ArtifactSource,
    pub kind: ArtifactKind,
}

/// A set of files exposed by a target.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FileSet {
    pub files: Vec<Artifact>,
}

/// The typed providers a target exposes to its dependents.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProviderSet {
    /// Default files this target makes available (e.g. a `filegroup`'s sources).
    pub files: Option<FileSet>,
    /// Named output groups selectable via Buck2-style subtarget labels
    /// (`//pkg:target[group]`), e.g. `bin:api-server`, `bins`, `libs`, or a
    /// `pnpm_workspace` build script name.
    pub groups: BTreeMap<String, FileSet>,
    /// Runtime service specification exposed by `service(...)` targets (and
    /// forwarded through `alias(...)`).
    pub service: Option<crate::service::ServiceInfo>,
}

impl ProviderSet {
    /// Narrow this provider set to a named output group (`//pkg:target[group]`).
    pub fn select(&self, group: &str) -> Option<ProviderSet> {
        self.groups.get(group).map(|fs| ProviderSet {
            files: Some(fs.clone()),
            groups: BTreeMap::new(),
            service: None,
        })
    }

    /// Sorted list of available output group names, for diagnostics.
    pub fn group_names(&self) -> Vec<&str> {
        self.groups.keys().map(String::as_str).collect()
    }
}

/// Wire a routed, dev-tree-visible **data** collection in as action inputs — the one
/// dispatch shared by every rule that consumes generated data (`genrule`,
/// `cargo_workspace`'s `data`, `pnpm_workspace`'s routed edges). Source members are plain
/// inputs (`materialize` skips them — they already live in the tree); produced members are
/// `mirror_to_tree`-routed, so the analyzer's derived view (and `anneal materialize`) parks
/// them for native tools. Each artifact's `path` is both its input name and its tree-relative
/// destination.
///
/// This is *only* for routed-data collections. It is deliberately **not** the path for
/// Source-only collections (`with_sources`) or for produced edges that must stay out of the
/// dev tree (`cargo_workspace`'s fetched `.crate` blobs via `with_crates`, the test-bin
/// compile→run handoff) — those call [`ActionBuilder::input`] / [`ActionBuilder::input_from_output`]
/// directly. Centralizing the dispatch here keeps the "produced ⇒ routed" rule a single source
/// of truth, so a new rule can't silently wire a generated input as non-routed and break
/// `materialize`.
pub(crate) fn route_data_inputs(
    mut builder: ActionBuilder,
    artifacts: &[Artifact],
) -> ActionBuilder {
    for artifact in artifacts {
        let name = artifact.path.to_string_lossy().into_owned();
        let source = artifact.source.to_input_source();
        builder = match artifact.kind {
            ArtifactKind::File => builder.data_input(name, artifact.path.clone(), source),
            ArtifactKind::Executable => {
                builder.data_executable_input(name, artifact.path.clone(), source)
            }
            ArtifactKind::Tree => builder.data_tree_input(name, artifact.path.clone(), source),
        };
    }
    builder
}

/// Resolve a `LabelOrMap` attribute (list of labels or `{ label: dest }` map) into
/// staged [`Artifact`]s.
///
/// - List entries (`None` destination) keep each provided artifact's natural path.
/// - Dict entries (`Some(dest)`):
///   - 1 file / executable / tree → staged directly at `dest`
///   - 2+ artifacts → staged under prefix `dest/<artifact.path>`
///   - 0 artifacts → hard rule error
///
/// If the attribute is absent on `ctx.attrs()` (e.g. direct `RuleContext` unit tests
/// that inject `deps` without setting the attr), falls back to collecting all `ctx.deps()`
/// files at their natural paths.
pub(crate) fn resolve_routed_deps(
    ctx: &RuleContext,
    attr_name: &str,
    rule_name: &str,
) -> Result<Vec<Artifact>, RuleError> {
    if ctx.attrs().get(attr_name).is_none() {
        return Ok(ctx
            .deps()
            .iter()
            // Service binaries and data belong only in their private staging directory.
            .filter(|dep| dep.providers.service.is_none())
            .filter_map(|dep| dep.providers.files.as_ref())
            .flat_map(|fs| fs.files.iter().cloned())
            .collect());
    }

    let entries = ctx.attrs().label_routing_opt(attr_name)?;
    let mut routed = Vec::new();
    for (dep_label, opt_dest) in entries {
        let dep = ctx
            .deps()
            .iter()
            .find(|d| d.label == dep_label)
            .ok_or_else(|| {
                RuleError::Message(format!(
                    "{rule_name}: `{attr_name}` dependency {dep_label} was not resolved"
                ))
            })?;
        let files = dep
            .providers
            .files
            .as_ref()
            .map(|fs| fs.files.as_slice())
            .unwrap_or(&[]);
        match opt_dest {
            None => routed.extend(files.iter().cloned()),
            Some(dest) => {
                let dest_path = validate_route_dest(&dest, rule_name, attr_name)?;
                match files {
                    [] => {
                        return Err(RuleError::Message(format!(
                            "{rule_name}: `{attr_name}` dependency {dep_label} provides no files \
                             to route to {dest:?}"
                        )));
                    }
                    [one] => routed.push(Artifact {
                        path: dest_path,
                        source: one.source.clone(),
                        kind: one.kind,
                    }),
                    many => {
                        for a in many {
                            routed.push(Artifact {
                                path: dest_path.join(&a.path),
                                source: a.source.clone(),
                                kind: a.kind,
                            });
                        }
                    }
                }
            }
        }
    }
    Ok(routed)
}

fn validate_route_dest(dest: &str, rule_name: &str, attr_name: &str) -> Result<PathBuf, RuleError> {
    let trimmed = dest.trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(RuleError::Message(format!(
            "{rule_name}: `{attr_name}` destination path must not be empty"
        )));
    }
    let path = Path::new(trimmed);
    let mut normalized = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => normalized.push(seg),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(RuleError::Message(format!(
                    "{rule_name}: `{attr_name}` destination {dest:?} must be a clean relative path"
                )));
            }
        }
    }
    if normalized.as_os_str().is_empty() {
        return Err(RuleError::Message(format!(
            "{rule_name}: `{attr_name}` destination {dest:?} must not be empty"
        )));
    }
    Ok(normalized)
}
