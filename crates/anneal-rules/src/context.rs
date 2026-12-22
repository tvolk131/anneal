//! The analysis context the system hands to a rule.
//!
//! [`RuleContext`] is the rule's entire view of the world: its label, typed
//! attributes, configuration, the providers of its already-analyzed dependencies,
//! and a source-file resolver. A rule cannot reach outside this — it can't read
//! arbitrary files or inspect global state — which keeps the system/rule boundary
//! sharp.

use std::cell::{Ref, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use anneal_action::{QueryError, QueryRunner, QuerySpec};
use anneal_cas::Cas;
use anneal_core::{Configuration, Label};

use crate::attrs::Attrs;
use crate::providers::{Artifact, ArtifactSource, ProviderSet};
use crate::rule::RuleError;
use crate::state::{state_key, PersistentStateDecl, StateHandle};

/// A state declaration's identity: `(rule_kind, namespace, shard)` — what must
/// match bit-identically across every target that declares the same state.
type StateIdentity = (String, &'static str, Vec<String>);

/// Cross-target registry of persistent state declarations, owned by the
/// analysis run (DESIGN.md §3.3 runtime checks): `declare_state` is idempotent
/// across targets on **bit-identical** declarations and a hard error on any
/// mismatch — same identity with a different kind, attestation, shard content,
/// or paths is a fork of the trust contract, never silently resolved.
#[derive(Debug, Default)]
pub struct StateRegistry {
    declared: Mutex<BTreeMap<StateIdentity, PersistentStateDecl>>,
}

impl StateRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    fn check(&self, rule_kind: &str, decl: &PersistentStateDecl) -> Result<(), RuleError> {
        let mut declared = self.declared.lock().unwrap();
        let id = (rule_kind.to_owned(), decl.namespace, decl.shard.clone());
        match declared.get(&id) {
            None => {
                declared.insert(id, decl.clone());
                Ok(())
            }
            Some(existing) if existing == decl => Ok(()),
            Some(_) => Err(RuleError::Message(format!(
                "conflicting declarations for state {:?} (rule {rule_kind:?}): \
                 the same namespace+shard was declared with a different kind, \
                 attestation, or paths — state identity must be declared \
                 bit-identically by every target that uses it",
                decl.namespace
            ))),
        }
    }
}

/// A dependency that has already been analyzed: its label and the providers it
/// exposed.
#[derive(Debug, Clone)]
pub struct ResolvedDep {
    pub label: Label,
    pub providers: ProviderSet,
}

/// Source paths a rule asked the system to read while analysis was running.
///
/// Besides the files read ([`paths`](Self::paths)), the recorder keeps three
/// side sets that an input→target ownership index needs but that must not feed
/// generated-output shadow validation or snapshot keys:
///
/// * [`listed_dirs`](Self::listed_dirs): directories whose *membership* the rule
///   enumerated (`list_dir`, every directory a `source_tree` walk visited) — an
///   added or deleted entry there can change the rule's analysis.
/// * [`excluded_paths`](Self::excluded_paths): entries an enumeration saw and
///   deliberately skipped (ignored directories, nested standalone workspaces,
///   materialized copies) — changes beneath them are not membership changes.
/// * [`absent_paths`](Self::absent_paths): paths the rule probed and found
///   missing — creating one can change the rule's analysis.
///
/// All paths are workspace-relative; the workspace root itself is the empty path.
#[derive(Debug, Default)]
pub struct SourcePathRecorder {
    paths: RefCell<BTreeSet<PathBuf>>,
    dirs: RefCell<BTreeSet<PathBuf>>,
    excluded: RefCell<BTreeSet<PathBuf>>,
    absent: RefCell<BTreeSet<PathBuf>>,
}

impl SourcePathRecorder {
    pub fn paths(&self) -> Ref<'_, BTreeSet<PathBuf>> {
        self.paths.borrow()
    }

    /// Directories whose entries were enumerated (workspace-relative).
    pub fn listed_dirs(&self) -> Ref<'_, BTreeSet<PathBuf>> {
        self.dirs.borrow()
    }

    /// Entries an enumeration saw but deliberately skipped (workspace-relative).
    pub fn excluded_paths(&self) -> Ref<'_, BTreeSet<PathBuf>> {
        self.excluded.borrow()
    }

    /// Paths probed and found missing (workspace-relative).
    pub fn absent_paths(&self) -> Ref<'_, BTreeSet<PathBuf>> {
        self.absent.borrow()
    }

    pub fn record_workspace_path(&self, path: impl Into<PathBuf>) {
        self.record(path.into());
    }

    pub fn record_workspace_dir(&self, path: impl Into<PathBuf>) {
        self.dirs.borrow_mut().insert(path.into());
    }

    pub fn record_workspace_excluded(&self, path: impl Into<PathBuf>) {
        self.excluded.borrow_mut().insert(path.into());
    }

    pub fn record_workspace_absent(&self, path: impl Into<PathBuf>) {
        self.absent.borrow_mut().insert(path.into());
    }

    fn record(&self, path: PathBuf) {
        self.paths.borrow_mut().insert(path);
    }
}

/// Per-invocation Cargo test preferences. Absent `Option<bool>` values preserve
/// the historical BUILD attributes; `shared_test_artifacts` defaults off with
/// no BUILD attribute. Resolved behavior enters the action spec.
#[derive(Clone, Copy, Debug, Default)]
pub struct CargoTestOptions {
    pub incremental_tests: Option<bool>,
    pub reuse_vendor: Option<bool>,
    pub seed_test_target: Option<bool>,
    pub shared_test_artifacts: bool,
}

/// Everything a rule may see while analyzing one configured target.
///
/// Capabilities are present **by construction** — the analyzer wires the full set, so a
/// rule never meets a half-built context and never has to defend against missing wiring.
/// The lone exception is [`query`](RuleContext::query): an analysis run may legitimately
/// have no executor (query-free analysis is a supported mode, e.g. graph inspection with
/// no `.anneal`), so the executor is the *only* optional capability, and asking for a
/// query without one is an honest "this run has no executor" — not a wiring bug.
pub struct RuleContext<'a> {
    // When set, package reads are exclusively served by immutable CAS entries.
    external: Option<&'a BTreeMap<PathBuf, Artifact>>,
    label: Label,
    requested_subtarget: Option<&'a str>,
    attrs: &'a Attrs,
    config: &'a Configuration,
    package_dir: &'a Path,
    cas: &'a Cas,
    deps: &'a [ResolvedDep],
    /// Records the source paths the rule reads (for source discovery / snapshot keys).
    source_paths: &'a SourcePathRecorder,
    /// The declaring rule's kind, for state-key scoping (§2.6).
    rule_kind: &'a str,
    /// Cross-target state-declaration registry, owned by the analysis run.
    state_registry: &'a StateRegistry,
    /// The query capability, for analysis-time tool queries (§3.6). The
    /// **sole** optional capability: a query-free analysis run wires none, and
    /// `query` says so honestly. A capability object, not the engine: the
    /// analyzer wires the real executor; tests can inject a fake.
    executor: Option<&'a dyn QueryRunner>,
    /// Workspace-relative paths written into the tree by `anneal materialize` (empty =
    /// nothing excluded). Source discovery skips them: they are tree copies of
    /// *generated* outputs, kept only so native tools can see them — the routed action
    /// edge is the real input. Without the exclusion a materialized copy would be
    /// recorded as a source and shadow the producing action's declared output (an
    /// analysis-time hard error), and would perturb source-derived snapshot keys.
    materialized: &'a BTreeSet<PathBuf>,
    /// Explicit opt-in to host-probed toolchains (`--host-toolchains` /
    /// `ANNEAL_HOST_TOOLCHAINS=1`). Host-probed toolchains are structurally
    /// capped at `CacheTier::Local` and forbidden under `--require-enforced`.
    host_toolchains: bool,
    pub(crate) cargo_tests: CargoTestOptions,
}

impl<'a> RuleContext<'a> {
    /// Construct a fully-wired context. The analyzer calls this with the analysis run's
    /// source recorder, the target's rule kind, the run's state registry, and the
    /// materialize-exclusion set (empty when nothing is materialized). Enable queries by
    /// chaining [`with_executor`](Self::with_executor). Tests use [`TestContext`] to own
    /// the run-level pieces and lend a context in one call.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        label: Label,
        attrs: &'a Attrs,
        config: &'a Configuration,
        package_dir: &'a Path,
        cas: &'a Cas,
        deps: &'a [ResolvedDep],
        source_paths: &'a SourcePathRecorder,
        rule_kind: &'a str,
        state_registry: &'a StateRegistry,
        materialized: &'a BTreeSet<PathBuf>,
    ) -> Self {
        RuleContext {
            label,
            requested_subtarget: None,
            attrs,
            config,
            package_dir,
            cas,
            deps,
            source_paths,
            rule_kind,
            state_registry,
            executor: None,
            external: None,
            materialized,
            cargo_tests: Default::default(),
            host_toolchains: false,
        }
    }

    pub fn with_external_sources(mut self, files: Option<&'a BTreeMap<PathBuf, Artifact>>) -> Self {
        self.external = files;
        self
    }

    fn external_file(&self, path: &Path) -> Result<&Artifact, RuleError> {
        self.external.and_then(|f| f.get(path)).ok_or_else(|| {
            RuleError::Message(format!(
                "external workspace {} has no file `{}`",
                self.label,
                path.display()
            ))
        })
    }

    pub fn with_cargo_tests(mut self, options: CargoTestOptions) -> Self {
        self.cargo_tests = options;
        self
    }

    /// Enable explicit opt-in host-probed toolchain discovery for this analysis run.
    pub fn with_host_toolchains(mut self, enabled: bool) -> Self {
        self.host_toolchains = enabled;
        self
    }

    /// Whether explicit host-probed toolchain discovery is enabled.
    pub fn host_toolchains(&self) -> bool {
        self.host_toolchains
    }

    /// The workspace root directory derived from `package_dir` and the target's package path.
    pub fn workspace_root(&self) -> PathBuf {
        let pkg = self.label.package();
        if pkg.is_empty() {
            return self.package_dir.to_path_buf();
        }
        let depth = Path::new(pkg).components().count();
        let mut cur = self.package_dir;
        for _ in 0..depth {
            if let Some(parent) = cur.parent() {
                cur = parent;
            }
        }
        cur.to_path_buf()
    }

    /// Enable analysis-time tool queries by wiring the executor (§3.6). The only
    /// optional capability — without it, [`query`](Self::query) reports that this
    /// analysis run has no executor.
    pub fn with_executor(mut self, executor: &'a dyn QueryRunner) -> Self {
        self.executor = Some(executor);
        self
    }

    /// Declare a persistent state tree this rule's actions may use (§2.1).
    /// Returns the only mintable [`StateHandle`]; an `Interleaved` declaration
    /// cannot be constructed without an [`Attestation`](crate::Attestation), so
    /// the mutate grant provably has one behind it. Idempotent across targets
    /// on bit-identical declarations; any mismatch is a hard error.
    pub fn declare_state(&self, decl: PersistentStateDecl) -> Result<StateHandle, RuleError> {
        self.state_registry.check(self.rule_kind, &decl)?;
        Ok(StateHandle {
            key: state_key(self.rule_kind, self.label(), &decl),
            kind: decl.kind,
            namespace: decl.namespace,
            paths: decl.paths,
        })
    }

    /// Whether this analysis run has a [`QueryRunner`] wired (see
    /// [`with_executor`](Self::with_executor)). Rules that support both
    /// authoritative tool queries and a pure query-free fallback check this
    /// before constructing a [`QuerySpec`].
    pub fn has_executor(&self) -> bool {
        self.executor.is_some()
    }

    /// Store `bytes` in the CAS and return its content digest. Used by rules
    /// that need synthetic CAS blobs (e.g., empty existence-marker inputs for
    /// structural tool queries).
    pub fn put_bytes(&self, bytes: &[u8]) -> Result<anneal_core::Digest, RuleError> {
        self.cas
            .put(bytes)
            .map_err(|error| RuleError::Message(format!("storing bytes in CAS: {error}")))
    }

    /// Run (or cache-hit) an analysis-time tool query (§3.6): a sealed,
    /// network-denied action whose captured stdout is the result. The honest
    /// form of "ask the tool" — sandboxed, keyed, cached like any action —
    /// where `read_package_file` is the pure in-process form.
    pub fn query(&self, spec: &QuerySpec) -> Result<Vec<u8>, RuleError> {
        let executor = self.executor.ok_or_else(|| {
            RuleError::Message(
                "analysis-time query requested, but this analysis run has no executor \
                 (query-free analysis is a supported mode; queries are unavailable in it)"
                    .to_owned(),
            )
        })?;
        executor
            .run_query(spec)
            .map(|result| result.stdout)
            .map_err(|e: QueryError| RuleError::Message(format!("query failed: {e}")))
    }

    pub fn label(&self) -> &Label {
        &self.label
    }

    /// Specialize test actions for a directly requested output group. Dependency
    /// providers and the stable base label stay independent of this selection.
    pub fn with_requested_subtarget(mut self, group: Option<&'a str>) -> Self {
        self.requested_subtarget = group;
        self
    }

    pub fn requested_subtarget(&self) -> Option<&str> {
        self.requested_subtarget
    }

    pub fn attrs(&self) -> &Attrs {
        self.attrs
    }

    pub fn config(&self) -> &Configuration {
        self.config
    }

    pub fn deps(&self) -> &[ResolvedDep] {
        self.deps
    }

    /// Resolve a source file (path relative to the package) into a content-addressed
    /// [`Artifact`], reading it into the CAS. This is the system performing the I/O
    /// on the rule's behalf — the rule never touches the filesystem directly.
    pub fn source_artifact(&self, rel: &Path) -> Result<Artifact, RuleError> {
        let rel = package_relative_path(rel, "source path", false)?;
        if self.external.is_some() {
            return self.external_file(&rel).cloned();
        }
        let abs = self.package_dir.join(&rel);
        let digest = self.cas.ingest_file(&abs).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                self.record_absent_path(&rel);
            }
            RuleError::Source {
                path: rel.clone(),
                error,
            }
        })?;
        self.record_source_path(&rel);
        Ok(Artifact {
            path: rel,
            source: ArtifactSource::Source(digest),
            kind: anneal_action::ArtifactKind::File,
        })
    }

    /// Read a file within the package for **introspection** (e.g. parsing
    /// `Cargo.toml` to enumerate crates). Unlike [`source_artifact`], this does not
    /// add the file to the CAS as a build input — it is metadata the rule consults
    /// while deciding what actions to emit. Scoped to the package directory.
    ///
    /// [`source_artifact`]: RuleContext::source_artifact
    pub fn read_package_file(&self, rel: &Path) -> Result<String, RuleError> {
        let rel = package_relative_path(rel, "package file path", false)?;
        if self.external.is_some() {
            let ArtifactSource::Source(digest) = self.external_file(&rel)?.source else {
                return Err(RuleError::Message("unresolved external source".into()));
            };
            let bytes = self
                .cas
                .get(&digest)
                .map_err(|error| RuleError::Source {
                    path: rel.clone(),
                    error,
                })?
                .ok_or_else(|| {
                    RuleError::Message(format!("missing CAS blob for {}", rel.display()))
                })?;
            return String::from_utf8(bytes)
                .map_err(|_| RuleError::Message(format!("{} is not UTF-8", rel.display())));
        }
        let contents = std::fs::read_to_string(self.package_dir.join(&rel)).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                self.record_absent_path(&rel);
            }
            RuleError::Source {
                path: rel.clone(),
                error,
            }
        })?;
        self.record_source_path(&rel);
        Ok(contents)
    }

    /// Whether a file exists within the package (introspection helper).
    pub fn package_file_exists(&self, rel: &Path) -> bool {
        let Ok(rel) = package_relative_path(rel, "package file path", true) else {
            return false;
        };
        if let Some(files) = self.external {
            return rel == Path::new(".")
                || files
                    .range(rel.clone()..)
                    .next()
                    .is_some_and(|(p, _)| p.starts_with(&rel));
        }
        let exists = self.package_dir.join(&rel).exists();
        if exists {
            self.record_source_path(&rel);
        } else {
            self.record_absent_path(&rel);
        }
        exists
    }

    /// List the immediate entries under `rel` (relative to the package), returned as
    /// paths relative to the package directory and sorted for determinism. Empty if `rel`
    /// is absent. Used to expand glob workspace members (e.g. `crates/*`).
    pub fn list_dir(&self, rel: &Path) -> Result<Vec<PathBuf>, RuleError> {
        let rel = package_relative_path(rel, "directory path", true)?;
        if let Some(files) = self.external {
            let base = if rel == Path::new(".") {
                Path::new("")
            } else {
                &rel
            };
            let entries = files
                .keys()
                .filter_map(|path| {
                    let first = path.strip_prefix(base).ok()?.components().next()?;
                    Some(base.join(first))
                })
                .collect::<BTreeSet<_>>();
            return Ok(entries.into_iter().collect());
        }
        let base = self.package_dir.join(&rel);
        let entries = match std::fs::read_dir(&base) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.record_absent_path(&rel);
                return Ok(Vec::new());
            }
            Err(error) => return Err(RuleError::Source { path: rel, error }),
        };
        self.record_source_path(&rel);
        self.record_listed_dir(&rel);
        let mut out = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|error| RuleError::Source {
                path: rel.clone(),
                error,
            })?;
            let entry_path = rel.join(entry.file_name());
            self.record_source_path(&entry_path);
            out.push(entry_path);
        }
        out.sort();
        Ok(out)
    }

    /// Resolve an entire source tree under `rel` (relative to the package) into
    /// content-addressed [`Artifact`]s, skipping directories named in `ignore_dirs`.
    /// Each artifact's `path` is relative to the package directory, so the tree
    /// materializes back into the same layout inside the sandbox. This is how a
    /// whole-package wrapper rule (e.g. `cargo_workspace`) captures its inputs.
    pub fn source_tree(
        &self,
        rel: &Path,
        ignore_dirs: &[&str],
    ) -> Result<Vec<Artifact>, RuleError> {
        self.source_tree_filtered(rel, ignore_dirs, |_| true)
    }

    /// Like [`source_tree`](Self::source_tree), but only ingests and records
    /// files whose package-relative path satisfies `predicate`. Used by rules
    /// like `pnpm_workspace` to stage only manifest files (`package.json`) into
    /// an install action without hashing or attaching application sources.
    pub fn source_tree_filtered(
        &self,
        rel: &Path,
        ignore_dirs: &[&str],
        predicate: impl Fn(&Path) -> bool,
    ) -> Result<Vec<Artifact>, RuleError> {
        let rel = package_relative_path(rel, "source tree path", true)?;
        if let Some(files) = self.external {
            let base = if rel == Path::new(".") {
                Path::new("")
            } else {
                &rel
            };
            return Ok(files
                .values()
                .filter(|file| {
                    let Ok(tail) = file.path.strip_prefix(base) else {
                        return false;
                    };
                    let ignored = tail.ancestors().skip(1).any(|dir| {
                        dir.file_name()
                            .is_some_and(|name| ignore_dirs.iter().any(|s| name == *s))
                    });
                    !ignored && predicate(&file.path)
                })
                .cloned()
                .collect());
        }
        let base = self.package_dir.join(&rel);
        let mut artifacts = Vec::new();
        self.walk_tree(&base, ignore_dirs, &predicate, &mut artifacts)?;
        // Deterministic order so the resulting action is stable.
        artifacts.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(artifacts)
    }

    /// Script runners may execute repository files directly. Preserve the
    /// executable bit without changing the treatment of ordinary data inputs.
    pub(crate) fn script_sources(&self, ignore_dirs: &[&str]) -> Result<Vec<Artifact>, RuleError> {
        use std::os::unix::fs::PermissionsExt;
        let mut files = self.source_tree(Path::new("."), ignore_dirs)?;
        // External trees already carry their own mode in each artifact.
        if self.external.is_none() {
            for file in &mut files {
                let path = self.package_dir.join(&file.path);
                let meta = std::fs::symlink_metadata(&path)
                    .map_err(|error| RuleError::Source { path, error })?;
                if meta.is_file() && meta.permissions().mode() & 0o111 != 0 {
                    file.kind = anneal_action::ArtifactKind::Executable;
                }
            }
        }
        Ok(files)
    }

    fn walk_tree(
        &self,
        dir: &Path,
        ignore_dirs: &[&str],
        predicate: &impl Fn(&Path) -> bool,
        out: &mut Vec<Artifact>,
    ) -> Result<(), RuleError> {
        let source_err = |path: &Path, error| RuleError::Source {
            path: path.to_path_buf(),
            error,
        };
        let package_rel = |path: &Path| -> PathBuf {
            let rel = path.strip_prefix(self.package_dir).unwrap_or(path);
            if rel.as_os_str().is_empty() {
                PathBuf::from(".")
            } else {
                rel.to_path_buf()
            }
        };
        let entries = std::fs::read_dir(dir).map_err(|e| source_err(dir, e))?;
        // Membership of this directory is now an analysis input (ownership index).
        self.record_listed_dir(&package_rel(dir));
        for entry in entries {
            let entry = entry.map_err(|e| source_err(dir, e))?;
            let path = entry.path();
            let file_type = entry.file_type().map_err(|e| source_err(&path, e))?;
            if file_type.is_dir() {
                let name = entry.file_name();
                if ignore_dirs
                    .iter()
                    .any(|ig| std::ffi::OsStr::new(ig) == name)
                {
                    self.record_excluded_path(&package_rel(&path));
                    continue;
                }
                // Skip nested standalone Anneal workspaces (matching `load_workspace`).
                if path.join("anneal.toml").is_file() {
                    self.record_excluded_path(&package_rel(&path));
                    continue;
                }
                self.walk_tree(&path, ignore_dirs, predicate, out)?;
            } else if file_type.is_file() {
                let rel = package_rel(&path);
                if self.is_materialized(&rel) {
                    // A tree copy of a generated output: never a source.
                    self.record_excluded_path(&rel);
                    continue;
                }
                if !predicate(&rel) {
                    continue; // filtered out; still a (conservative) member of `dir`
                }
                let digest = self
                    .cas
                    .ingest_file(&path)
                    .map_err(|e| source_err(&rel, e))?;
                self.record_source_path(&rel);
                out.push(Artifact {
                    path: rel,
                    source: ArtifactSource::Source(digest),
                    kind: anneal_action::ArtifactKind::File,
                });
            }
            // Symlinks and other entry types are skipped in Milestone 1.
        }
        Ok(())
    }

    fn record_source_path(&self, rel: &Path) {
        self.source_paths
            .record(workspace_relative_path(self.label.package(), rel));
    }

    fn record_listed_dir(&self, rel: &Path) {
        self.source_paths
            .record_workspace_dir(workspace_relative_path(self.label.package(), rel));
    }

    fn record_excluded_path(&self, rel: &Path) {
        self.source_paths
            .record_workspace_excluded(workspace_relative_path(self.label.package(), rel));
    }

    pub(crate) fn record_absent_path(&self, rel: &Path) {
        self.source_paths
            .record_workspace_absent(workspace_relative_path(self.label.package(), rel));
    }

    /// Whether a package-relative path is an `anneal materialize`-written tree
    /// copy (the exclusion set holds workspace-relative paths).
    fn is_materialized(&self, rel: &Path) -> bool {
        self.materialized
            .contains(&workspace_relative_path(self.label.package(), rel))
    }
}

/// Test-only owner of the **run-level** capabilities a [`RuleContext`] borrows — the
/// source recorder, the state registry, the materialize-exclusion set, and the rule
/// kind. In production these are owned by the analysis run and shared across targets; a
/// test owns them here and lends a fully-wired context via [`context`](Self::context),
/// so a test mints exactly what the analyzer would in one call (rather than threading
/// four borrows through every `RuleContext::new`). Add an executor for `query` by
/// chaining [`RuleContext::with_executor`] on the result.
pub struct TestContext {
    source_paths: SourcePathRecorder,
    state_registry: StateRegistry,
    materialized: BTreeSet<PathBuf>,
    rule_kind: String,
    host_toolchains: bool,
}

impl Default for TestContext {
    fn default() -> Self {
        TestContext {
            source_paths: SourcePathRecorder::default(),
            state_registry: StateRegistry::new(),
            materialized: BTreeSet::new(),
            rule_kind: "test".to_owned(),
            host_toolchains: false,
        }
    }
}

impl TestContext {
    pub fn new() -> Self {
        Self::default()
    }

    /// Override the declaring rule's kind (default `"test"`) — affects state keys (§2.6).
    pub fn rule_kind(mut self, kind: impl Into<String>) -> Self {
        self.rule_kind = kind.into();
        self
    }

    /// Set the materialize-exclusion set (default empty).
    pub fn materialized(mut self, paths: BTreeSet<PathBuf>) -> Self {
        self.materialized = paths;
        self
    }

    /// Toggle explicit host-probed toolchain discovery for this test context.
    pub fn host_toolchains(mut self, enabled: bool) -> Self {
        self.host_toolchains = enabled;
        self
    }

    /// The recorder, to assert which source paths a rule read.
    pub fn source_paths(&self) -> &SourcePathRecorder {
        &self.source_paths
    }

    /// Lend a fully-wired context for one target's facts.
    pub fn context<'a>(
        &'a self,
        label: Label,
        attrs: &'a Attrs,
        config: &'a Configuration,
        package_dir: &'a Path,
        cas: &'a Cas,
        deps: &'a [ResolvedDep],
    ) -> RuleContext<'a> {
        RuleContext::new(
            label,
            attrs,
            config,
            package_dir,
            cas,
            deps,
            &self.source_paths,
            &self.rule_kind,
            &self.state_registry,
            &self.materialized,
        )
        .with_host_toolchains(self.host_toolchains)
    }
}

fn workspace_relative_path(package: &str, rel: &Path) -> PathBuf {
    let mut path = PathBuf::new();
    if !package.is_empty() {
        path.push(package);
    }
    if rel != Path::new(".") {
        path.push(rel);
    }
    path
}

fn package_relative_path(rel: &Path, kind: &str, allow_dot: bool) -> Result<PathBuf, RuleError> {
    if rel.as_os_str().is_empty() {
        return Err(RuleError::Message(format!("{kind} must not be empty")));
    }
    if rel == Path::new(".") {
        return if allow_dot {
            Ok(PathBuf::from("."))
        } else {
            Err(RuleError::Message(format!("{kind} `.` is not allowed")))
        };
    }
    if rel.is_absolute() {
        return Err(RuleError::Message(format!(
            "{kind} `{}` must be package-relative",
            rel.display()
        )));
    }
    for component in rel.components() {
        match component {
            Component::Normal(_) => {}
            Component::CurDir => {
                return Err(RuleError::Message(format!(
                    "{kind} `{}` must not contain `.` components",
                    rel.display()
                )));
            }
            Component::ParentDir => {
                return Err(RuleError::Message(format!(
                    "{kind} `{}` must not contain `..` components",
                    rel.display()
                )));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(RuleError::Message(format!(
                    "{kind} `{}` must not contain a root or drive prefix",
                    rel.display()
                )));
            }
        }
    }
    Ok(rel.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attrs::Attrs;
    use anneal_core::{AxisValues, Platform};

    /// `source_tree` skips materialized tree copies: they are generated
    /// outputs parked in the tree for native tools, not sources — recording
    /// them would shadow the producing action's declared output.
    #[test]
    fn source_tree_skips_materialized_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let pkg = tmp.path().join("pkg");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(pkg.join("real.txt"), b"source").unwrap();
        std::fs::write(pkg.join("config.json"), b"generated").unwrap();
        let cas = Cas::open(tmp.path().join("cas")).unwrap();
        let attrs = Attrs::builder().build();
        let config = Configuration::new(Platform::new("host", "host"), AxisValues::default());
        let label = Label::parse("//pkg:t").unwrap();
        let deps: Vec<ResolvedDep> = Vec::new();

        // The exclusion set holds workspace-relative paths.
        let materialized: BTreeSet<PathBuf> = [PathBuf::from("pkg/config.json")].into();
        let tc = TestContext::new().materialized(materialized);
        let ctx = tc.context(label.clone(), &attrs, &config, &pkg, &cas, &deps);

        let artifacts = ctx.source_tree(Path::new("."), &[]).unwrap();
        let paths: Vec<&Path> = artifacts.iter().map(|a| a.path.as_path()).collect();
        assert_eq!(paths, vec![Path::new("real.txt")]);
        assert!(
            !tc.source_paths()
                .paths()
                .contains(Path::new("pkg/config.json")),
            "a materialized copy must not be recorded as a source"
        );

        // Without the exclusion the same file is an ordinary source.
        let tc = TestContext::new();
        let ctx = tc.context(label, &attrs, &config, &pkg, &cas, &deps);
        let artifacts = ctx.source_tree(Path::new("."), &[]).unwrap();
        assert_eq!(artifacts.len(), 2);
    }

    /// Ownership side sets: enumerated directories, skipped entries and
    /// absence probes are recorded apart from the read paths.
    #[test]
    fn recorder_tracks_listed_dirs_skipped_entries_and_absent_probes() {
        let tmp = tempfile::tempdir().unwrap();
        let pkg = tmp.path().join("pkg");
        std::fs::create_dir_all(pkg.join("src/inner")).unwrap();
        std::fs::create_dir_all(pkg.join("target")).unwrap();
        std::fs::write(pkg.join("src/lib.rs"), b"x").unwrap();
        std::fs::write(pkg.join("src/inner/a.rs"), b"x").unwrap();
        std::fs::write(pkg.join("target/out"), b"x").unwrap();
        std::fs::write(pkg.join("gen.json"), b"x").unwrap();
        let cas = Cas::open(tmp.path().join("cas")).unwrap();
        let attrs = Attrs::builder().build();
        let config = Configuration::new(Platform::new("host", "host"), AxisValues::default());
        let deps: Vec<ResolvedDep> = Vec::new();
        let tc = TestContext::new().materialized([PathBuf::from("pkg/gen.json")].into());
        let ctx = tc.context(
            Label::parse("//pkg:t").unwrap(),
            &attrs,
            &config,
            &pkg,
            &cas,
            &deps,
        );

        ctx.source_tree(Path::new("."), &["target"]).unwrap();
        assert!(!ctx.package_file_exists(Path::new("Cargo.lock")));
        assert!(ctx.read_package_file(Path::new("missing.toml")).is_err());
        assert!(ctx.list_dir(Path::new("nope")).unwrap().is_empty());
        assert!(ctx.source_artifact(Path::new("gone.rs")).is_err());

        let rec = tc.source_paths();
        let set =
            |items: &[&str]| -> BTreeSet<PathBuf> { items.iter().map(PathBuf::from).collect() };
        assert_eq!(
            *rec.listed_dirs(),
            set(&["pkg", "pkg/src", "pkg/src/inner"])
        );
        assert_eq!(*rec.excluded_paths(), set(&["pkg/gen.json", "pkg/target"]));
        assert_eq!(
            *rec.absent_paths(),
            set(&[
                "pkg/Cargo.lock",
                "pkg/gone.rs",
                "pkg/missing.toml",
                "pkg/nope"
            ])
        );
        // Absent probes never become read paths (shadow validation input).
        assert_eq!(*rec.paths(), set(&["pkg/src/inner/a.rs", "pkg/src/lib.rs"]));
    }

    #[test]
    fn source_tree_skips_nested_standalone_workspaces() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("ws");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("anneal.toml"), "[toolchains]\n").unwrap();
        std::fs::write(root.join("src/lib.rs"), "pub fn ok() {}\n").unwrap();

        let nested = root.join("examples/demo");
        std::fs::create_dir_all(nested.join("sub")).unwrap();
        std::fs::write(nested.join("anneal.toml"), "[toolchains]\n").unwrap();
        std::fs::write(nested.join("sub/file.rs"), "// nested workspace\n").unwrap();

        let cas = Cas::open(tmp.path().join("cas")).unwrap();
        let attrs = Attrs::builder().build();
        let config = Configuration::new(Platform::new("host", "host"), AxisValues::default());
        let label = Label::parse("//:ws").unwrap();
        let deps: Vec<ResolvedDep> = Vec::new();
        let tc = TestContext::new();
        let ctx = tc.context(label, &attrs, &config, &root, &cas, &deps);

        let artifacts = ctx.source_tree(Path::new("."), &[]).unwrap();
        let paths: Vec<&Path> = artifacts.iter().map(|a| a.path.as_path()).collect();
        assert_eq!(
            paths,
            vec![Path::new("anneal.toml"), Path::new("src/lib.rs")]
        );
    }
}
