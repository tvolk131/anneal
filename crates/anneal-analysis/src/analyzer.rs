//! The analyzer: dependency-ordered rule analysis with provider threading and
//! memoization, producing an [`ActionGraph`].

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anneal_action::{Action, InputSource};
use anneal_cas::Cas;
use anneal_core::{Configuration, ExecMode, Label};
use anneal_loader::TargetGraph;
use anneal_rules::{
    Artifact, ArtifactSource, ProviderSet, ResolvedDep, RuleContext, RuleRegistry,
    SourcePathRecorder, StateRegistry,
};

use crate::error::AnalysisError;
use crate::ownership::{SourceIndex, SourceReads};

mod external;

/// The result of analyzing one configured target.
#[derive(Debug, Clone)]
pub struct AnalyzedTarget {
    pub label: Label,
    /// The configuration this target was analyzed under — its configured
    /// identity. Differs across nodes when the focus cone colors the graph.
    pub config: Configuration,
    /// Providers exposed to dependents.
    pub providers: ProviderSet,
    /// Actions contributed by this target (often empty for provider-only rules).
    pub actions: Vec<Action>,
    /// The generated files this target's actions consume at tree-shaped paths —
    /// **derived** from the action inputs flagged `mirror_to_tree`, each `path`
    /// re-homed to a **workspace-relative** destination. This is the view `anneal
    /// materialize` parks; it is not a rule-authored field but a projection of the
    /// imports (a single source of truth — the action inputs).
    pub routed_data: Vec<Artifact>,
    /// What this target's analysis observed of the workspace source tree
    /// (files read incl. its BUILD file, enumerated directories, skipped
    /// entries, absent probes) — preserved across memo hits. The input side of
    /// [`ActionGraph::source_index`].
    pub source_reads: Arc<SourceReads>,
    /// The target's declared dependencies (base labels), in declaration order.
    pub deps: Vec<Label>,
}

/// The analyzed action graph: every reached target's result, plus a dependency
/// (topological) ordering — dependencies precede their dependents.
#[derive(Debug)]
pub struct ActionGraph {
    targets: HashMap<Label, AnalyzedTarget>,
    order: Vec<Label>,
}

impl ActionGraph {
    /// All actions, in dependency order (a producer's actions precede its
    /// consumers').
    pub fn actions(&self) -> impl Iterator<Item = &Action> + '_ {
        self.order
            .iter()
            .flat_map(move |label| self.targets[label].actions.iter())
    }

    /// Total number of actions in the graph.
    pub fn action_count(&self) -> usize {
        self.order
            .iter()
            .map(|label| self.targets[label].actions.len())
            .sum()
    }

    /// The analyzed result for a target.
    pub fn target(&self, label: &Label) -> Option<&AnalyzedTarget> {
        self.targets.get(label)
    }

    /// The providers a target exposed (for base labels without subtargets).
    pub fn providers(&self, label: &Label) -> Option<&ProviderSet> {
        self.targets.get(&label.base()).map(|t| &t.providers)
    }

    /// The providers resolved for `label`, narrowing to its `[subtarget]` output
    /// group when present.
    pub fn providers_for(&self, label: &Label) -> Option<ProviderSet> {
        let base = self.targets.get(&label.base())?;
        match label.subtarget() {
            Some(sub) => base.providers.select(sub),
            None => Some(base.providers.clone()),
        }
    }

    /// The generated files a target's build routes into its package tree
    /// (workspace-relative destinations) — the set `anneal materialize` parks
    /// so native tools see what the sandbox sees.
    pub fn routed_data(&self, label: &Label) -> Option<&[Artifact]> {
        self.targets
            .get(&label.base())
            .map(|t| t.routed_data.as_slice())
    }

    /// The actions one target's rule contributed (the per-target slice the
    /// flat [`ActionGraph::actions`] view concatenates). Demand selection
    /// reads this to find a target's test-result outputs.
    pub fn target_actions(&self, label: &Label) -> Option<&[Action]> {
        self.targets
            .get(&label.base())
            .map(|t| t.actions.as_slice())
    }

    /// The targets in dependency order.
    pub fn order(&self) -> &[Label] {
        &self.order
    }

    /// What one target's analysis observed of the workspace source tree.
    pub fn source_reads(&self, label: &Label) -> Option<&SourceReads> {
        self.targets
            .get(&label.base())
            .map(|t| t.source_reads.as_ref())
    }

    /// The input → target ownership index over every analyzed target: which
    /// labels read, enumerated or probed each workspace-relative path, plus
    /// reverse dependency edges for affected-set expansion. Pure (no I/O);
    /// linear in the total number of recorded paths.
    pub fn source_index(&self) -> SourceIndex {
        let deps = self
            .targets
            .iter()
            .map(|(label, target)| (label.clone(), target.deps.clone()))
            .collect();
        SourceIndex::build(
            self.targets
                .iter()
                .map(|(label, target)| (label, &target.source_reads)),
            &deps,
        )
    }
}

/// The demanded action subgraph for an operation on `label` (demand-driven
/// pruning): every action reachable backward from the operation's terminals
/// — `label`'s output-backed providers, plus its test-result outputs when
/// `include_tests`. Source-backed providers need no work. An alias label
/// works for providers (they forward) but contributes no test terminals of
/// its own — callers resolve alias chains first.
///
/// For a test subtarget, analyze the same full label first. Rules can specialize
/// the root's tests at analysis time to avoid duplicating whole-workspace inputs
/// for every selectable test binary.
pub fn demanded_actions(graph: &ActionGraph, label: &Label, include_tests: bool) -> Vec<Action> {
    demanded_actions_many(graph, &[(label, include_tests)])
}

/// Demand-driven pruning across multiple requested labels over a single
/// [`ActionGraph`], cloning the action list and walking backward once.
pub fn demanded_actions_many(graph: &ActionGraph, requests: &[(&Label, bool)]) -> Vec<Action> {
    let mut terminals: Vec<anneal_exec::Terminal> = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    for &(label, include_tests) in requests {
        for artifact in graph
            .providers_for(label)
            .into_iter()
            .flat_map(|p| p.files.into_iter().flat_map(|f| f.files.into_iter()))
        {
            if let ArtifactSource::Output { action, name } = artifact.source {
                if seen.insert((action.clone(), name.clone())) {
                    terminals.push(anneal_exec::Terminal {
                        action,
                        output: name,
                    });
                }
            }
        }
        if include_tests {
            for action in graph.target_actions(label).into_iter().flatten() {
                if action.is_test()
                    || action
                        .outputs()
                        .contains_key(anneal_exec::TEST_RESULT_OUTPUT)
                {
                    let action_name = action.name().to_owned();
                    let output = anneal_exec::TEST_RESULT_OUTPUT.to_owned();
                    if seen.insert((action_name.clone(), output.clone())) {
                        terminals.push(anneal_exec::Terminal {
                            action: action_name,
                            output,
                        });
                    }
                }
            }
        }
    }
    let all: Vec<Action> = graph.actions().cloned().collect();
    anneal_exec::demanded(&all, &terminals)
}

/// A memoized target; its `source_reads` (recorded while analyzing this target
/// alone) are replayed into the run's recorder on a hit.
#[derive(Clone)]
struct MemoEntry {
    analyzed: AnalyzedTarget,
}

/// Analyzes targets from a [`TargetGraph`] under a fixed [`Configuration`].
pub struct Analyzer<'a> {
    graph: &'a TargetGraph,
    registry: &'a RuleRegistry,
    config: &'a Configuration,
    workspace_root: &'a Path,
    cas: &'a Cas,
    /// Cross-target persistent-state declarations for this run (idempotence +
    /// mismatch checking; DESIGN.md §3.3).
    states: StateRegistry,
    /// Executor for analysis-time tool queries (DESIGN.md §3.6). Optional:
    /// rules that never query analyze fine without one.
    executor: Option<&'a dyn anneal_action::QueryRunner>,
    /// The focus cone (DESIGN.md §4.2): labels colored `Incremental` — the
    /// edited targets plus their transitive dependents. `None` means uniform
    /// coloring (every node gets the base configuration unchanged); `Some`
    /// means per-node coloring: cone members build Incremental, everything
    /// else Hermetic. One configuration per node per invocation, always.
    cone: Option<HashSet<Label>>,
    /// Workspace-relative tree paths written by `anneal materialize`, excluded
    /// from every rule's source discovery (they are parked copies of generated
    /// outputs, not sources — see `RuleContext::with_materialized`).
    materialized: BTreeSet<PathBuf>,
    /// Explicit opt-in to host-probed toolchains (`--host-toolchains`).
    host_toolchains: bool,
    cargo_tests: anneal_rules::CargoTestOptions,
    /// Opt-in memoization across one command’s `analyze` / `analyze_many` calls
    /// on the same [`Analyzer`] (keyed by `(base_label, requested_subtarget)`).
    memo: Option<Mutex<TargetMemo>>,
    /// Number of live `rule.analyze(&ctx)` evaluations performed by this analyzer.
    rule_evals: AtomicUsize,
}

type TargetMemo = HashMap<(Label, Option<String>), MemoEntry>;

impl<'a> Analyzer<'a> {
    pub fn new(
        graph: &'a TargetGraph,
        registry: &'a RuleRegistry,
        config: &'a Configuration,
        workspace_root: &'a Path,
        cas: &'a Cas,
    ) -> Self {
        Analyzer {
            graph,
            registry,
            config,
            workspace_root,
            cas,
            states: StateRegistry::new(),
            executor: None,
            cone: None,
            materialized: BTreeSet::new(),
            cargo_tests: Default::default(),
            host_toolchains: false,
            memo: None,
            rule_evals: AtomicUsize::new(0),
        }
    }

    /// Reuse configured dependencies across selectors in a single planning pass.
    /// Call this after configuration. Discard the analyzer before changing any
    /// workspace inputs. By default each public call observes current sources.
    pub fn with_shared_snapshot(mut self) -> Self {
        self.memo = Some(Mutex::new(HashMap::new()));
        self
    }

    /// Number of live rule evaluations performed by this analyzer.
    /// Repeated calls to [`Analyzer::analyze`] or [`Analyzer::analyze_many`] over
    /// overlapping closures share results only with `with_shared_snapshot`.
    pub fn rule_eval_count(&self) -> usize {
        self.rule_evals.load(Ordering::Relaxed)
    }

    pub fn with_cargo_tests(mut self, options: anneal_rules::CargoTestOptions) -> Self {
        self.memo = None;
        self.cargo_tests = options;
        self
    }

    /// Enable explicit opt-in host-probed toolchain discovery (`--host-toolchains`).
    pub fn with_host_toolchains(mut self, enabled: bool) -> Self {
        self.memo = None;
        self.host_toolchains = enabled;
        self
    }

    /// Exclude `anneal materialize`-written tree paths (workspace-relative,
    /// from the materialize manifest) from source discovery. Without this, a
    /// materialized copy would be recorded as a source and collide with the
    /// producing action's declared output in `validate_generated_paths`.
    pub fn with_materialized_paths(mut self, paths: BTreeSet<PathBuf>) -> Self {
        self.memo = None;
        self.materialized = paths;
        self
    }

    /// Color the graph per node (DESIGN.md §4.2): labels in `cone` analyze
    /// under `ExecMode::Incremental`, all others under `ExecMode::Hermetic`
    /// (the base configuration's other axes are shared by every node). Without
    /// this call, every node gets the base configuration unchanged — the
    /// uniform coloring the `--exec-mode` flag forces.
    pub fn with_incremental_cone(mut self, cone: HashSet<Label>) -> Self {
        self.memo = None;
        self.cone = Some(cone);
        self
    }

    /// The configuration a node analyzes under.
    fn node_config(&self, label: &Label) -> Configuration {
        match &self.cone {
            None => self.config.clone(),
            Some(cone) => {
                let mut axes = self.config.axes().clone();
                axes.exec_mode = if cone.contains(label) {
                    ExecMode::Incremental
                } else {
                    ExecMode::Hermetic
                };
                Configuration::new(self.config.platform().clone(), axes)
            }
        }
    }

    /// The §4.3 monotonicity assert, at edge-resolution time: no Hermetic node
    /// may depend on an Incremental node. By construction of the cone (edited
    /// targets plus transitive *dependents*) this cannot fire — which is
    /// exactly why it is asserted rather than trusted: a future coloring-policy
    /// tweak (or a pin flag that fails to take the monotone closure) would
    /// otherwise silently poison the shared cache.
    fn assert_monotone(&self, node: &Label, dep: &Label) -> Result<(), AnalysisError> {
        let Some(cone) = &self.cone else {
            return Ok(());
        };
        if !cone.contains(node) && cone.contains(dep) {
            return Err(AnalysisError::ConeViolation {
                hermetic: node.clone(),
                incremental: dep.clone(),
            });
        }
        Ok(())
    }

    /// Enable analysis-time tool queries by wiring the executor through to
    /// rule contexts. Queries are sealed, network-denied, stdout-captured
    /// actions — this is the §5.1 by-design breach of strict phasing.
    pub fn with_executor(mut self, executor: &'a dyn anneal_action::QueryRunner) -> Self {
        self.memo = None;
        self.executor = Some(executor);
        self
    }

    /// Analyze `root` and its transitive dependencies into an [`ActionGraph`].
    pub fn analyze(&self, root: &Label) -> Result<ActionGraph, AnalysisError> {
        self.analyze_many(std::slice::from_ref(root))
    }

    /// Analyze multiple `roots` and their combined transitive dependencies into one
    /// [`ActionGraph`] in a single dependency-ordered pass, avoiding repeated
    /// per-root graph construction and validation.
    ///
    /// Callers with multiple distinct `[subtarget]` selectors sharing the same base
    /// target should call [`Analyzer::analyze`] per selector in one shared snapshot.
    pub fn analyze_many(&self, roots: &[Label]) -> Result<ActionGraph, AnalysisError> {
        let mut targets = HashMap::new();
        let mut order = Vec::new();
        let mut in_progress = HashSet::new();
        let source_paths = SourcePathRecorder::default();
        for root in roots {
            let base = root.base();
            self.visit(
                &base,
                root.subtarget(),
                &mut targets,
                &mut order,
                &mut in_progress,
                &source_paths,
            )?;
            if let Some(sub) = root.subtarget() {
                let prov = &targets[&base].providers;
                if prov.select(sub).is_none() {
                    return Err(AnalysisError::UnknownSubtarget {
                        target: base,
                        subtarget: sub.to_owned(),
                        available: prov.group_names().into_iter().map(str::to_owned).collect(),
                    });
                }
            }
        }
        let graph = ActionGraph { targets, order };
        graph.validate_generated_paths(&source_paths.paths())?;
        Ok(graph)
    }

    fn visit(
        &self,
        label: &Label,
        requested_subtarget: Option<&str>,
        targets: &mut HashMap<Label, AnalyzedTarget>,
        order: &mut Vec<Label>,
        in_progress: &mut HashSet<Label>,
        source_paths: &SourcePathRecorder,
    ) -> Result<(), AnalysisError> {
        if targets.contains_key(label) {
            return Ok(()); // memoized — diamond dependencies analyzed once
        }
        if !in_progress.insert(label.clone()) {
            return Err(AnalysisError::Cycle(label.clone()));
        }

        let decl = self
            .graph
            .get(label)
            .ok_or_else(|| AnalysisError::MissingTarget(label.clone()))?;

        let external = external::Source::parse(self.graph, label)?;
        // Analyze dependencies first so their providers are available.
        for dep in &decl.deps {
            let dep_base = dep.base();
            self.assert_monotone(label, &dep_base)?;
            self.visit(&dep_base, None, targets, order, in_progress, source_paths)?;
        }

        let memo_key = self
            .memo
            .as_ref()
            .map(|_| (label.clone(), requested_subtarget.map(str::to_owned)));
        if let (Some(memo), Some(key)) = (self.memo.as_ref(), memo_key.as_ref()) {
            if let Some(cached) = memo.lock().unwrap().get(key).cloned() {
                for path in &cached.analyzed.source_reads.files {
                    source_paths.record_workspace_path(path.clone());
                }
                in_progress.remove(label);
                order.push(label.clone());
                targets.insert(label.clone(), cached.analyzed);
                return Ok(());
            }
        }

        // Thread each dependency's providers into this target's context, narrowing
        // to the requested `[subtarget]` output group when present.
        let mut resolved_deps = Vec::with_capacity(decl.deps.len());
        for dep in &decl.deps {
            let dep_base = dep.base();
            if external.as_ref().is_some_and(|source| &source.label == dep) {
                continue;
            }
            let base_providers = &targets[&dep_base].providers;
            let providers =
                match dep.subtarget() {
                    Some(sub) => base_providers.select(sub).ok_or_else(|| {
                        AnalysisError::UnknownSubtarget {
                            target: dep_base.clone(),
                            subtarget: sub.to_owned(),
                            available: base_providers
                                .group_names()
                                .into_iter()
                                .map(str::to_owned)
                                .collect(),
                        }
                    })?,
                    None => base_providers.clone(),
                };
            resolved_deps.push(ResolvedDep {
                label: dep.clone(),
                providers,
            });
        }

        let rule = self
            .registry
            .get(&decl.kind)
            .ok_or_else(|| AnalysisError::UnknownRule {
                label: label.clone(),
                kind: decl.kind.clone(),
            })?;

        let package_dir = self.workspace_root.join(decl.label.package());
        let target_source_paths = SourcePathRecorder::default();
        let build_file = self
            .graph
            .build_file(decl.label.package())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                workspace_relative_path(
                    decl.label.package(),
                    Path::new(anneal_loader::BUILD_FILE_NAME),
                )
            });
        target_source_paths.record_workspace_path(build_file);
        let files = external
            .as_ref()
            .map(|source| source.prepare(self, targets, order))
            .transpose()?;
        let node_config = self.node_config(label);
        let ctx = RuleContext::new(
            decl.label.clone(),
            &decl.attrs,
            &node_config,
            &package_dir,
            self.cas,
            &resolved_deps,
            &target_source_paths,
            rule.kind(),
            &self.states,
            &self.materialized,
        )
        .with_external_sources(files.as_ref())
        .with_host_toolchains(self.host_toolchains)
        .with_cargo_tests(self.cargo_tests)
        .with_requested_subtarget(requested_subtarget);
        let ctx = match self.executor {
            Some(executor) => ctx.with_executor(executor),
            None => ctx,
        };
        self.rule_evals.fetch_add(1, Ordering::Relaxed);
        let analysis = rule.analyze(&ctx).map_err(|error| AnalysisError::Rule {
            label: label.clone(),
            error,
        })?;

        let reads = SourceReads::from_recorder(&target_source_paths);
        for path in &reads.files {
            source_paths.record_workspace_path(path.clone());
        }

        in_progress.remove(label);
        order.push(label.clone());
        // Derive the routed-data view (what `anneal materialize` mirrors) from this
        // target's own actions: every input flagged `mirror_to_tree` is a generated
        // file the inner tool reads at a tree path. Re-home each to its
        // workspace-relative destination — composing the action's working directory,
        // not just the package (the package alone was a latent bug for any future
        // non-"." working dir) — and dedup, since the same routed file is attached to
        // several compiling actions (cargo's build/compile/doc/integration) yet should
        // appear once. No rule-authored list: the inputs are the single source of truth.
        let mut routed_data: Vec<Artifact> = Vec::new();
        for action in &analysis.actions {
            for input in action.inputs().values() {
                if external.is_some() || !input.mirror_to_tree {
                    continue;
                }
                let artifact = Artifact {
                    path: action_workspace_path(&decl.label, action, &input.path),
                    source: match &input.source {
                        InputSource::Blob(digest) => ArtifactSource::Source(*digest),
                        InputSource::Output { action, name } => ArtifactSource::Output {
                            action: action.clone(),
                            name: name.clone(),
                        },
                    },
                    kind: input.kind,
                };
                if !routed_data.contains(&artifact) {
                    routed_data.push(artifact);
                }
            }
        }
        let analyzed = AnalyzedTarget {
            label: label.clone(),
            config: node_config,
            providers: analysis.providers,
            actions: analysis.actions,
            routed_data,
            source_reads: Arc::new(reads),
            deps: decl.deps.iter().map(Label::base).collect(),
        };
        if let (Some(memo), Some(key)) = (&self.memo, memo_key) {
            memo.lock().unwrap().insert(
                key,
                MemoEntry {
                    analyzed: analyzed.clone(),
                },
            );
        }
        targets.insert(label.clone(), analyzed);
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct OutputOwner {
    label: Label,
    action: String,
    output: String,
}

impl ActionGraph {
    fn validate_generated_paths(
        &self,
        source_paths: &BTreeSet<PathBuf>,
    ) -> Result<(), AnalysisError> {
        let mut generated: HashMap<PathBuf, OutputOwner> = HashMap::new();
        for label in &self.order {
            let target = &self.targets[label];
            for action in &target.actions {
                for (output, path) in action.outputs() {
                    let workspace_path =
                        action_workspace_path(&target.label, action, path.as_path());
                    if source_paths.contains(&workspace_path) {
                        return Err(AnalysisError::GeneratedOutputShadowsSource {
                            path: workspace_path,
                            label: target.label.clone(),
                            action: action.name().to_owned(),
                            output: output.clone(),
                        });
                    }

                    let owner = OutputOwner {
                        label: target.label.clone(),
                        action: action.name().to_owned(),
                        output: output.clone(),
                    };
                    if let Some(first) = generated.insert(workspace_path.clone(), owner.clone()) {
                        return Err(AnalysisError::GeneratedOutputCollision {
                            path: workspace_path,
                            first_label: first.label,
                            first_action: first.action,
                            first_output: first.output,
                            second_label: owner.label,
                            second_action: owner.action,
                            second_output: owner.output,
                        });
                    }
                }
            }
        }
        Ok(())
    }
}

fn action_workspace_path(label: &Label, action: &Action, path: &Path) -> PathBuf {
    let mut workspace_path = workspace_relative_path(label.package(), action.working_directory());
    workspace_path.push(path);
    workspace_path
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

#[cfg(test)]
mod tests {
    use super::*;
    use anneal_cas::Cas;
    use anneal_core::{AxisValues, Platform};
    use anneal_loader::load_workspace;
    use anneal_rules::builtin_rules;

    fn host_config() -> Configuration {
        Configuration::new(Platform::new("host", "host"), AxisValues::default())
    }

    #[test]
    fn memoizes_shared_deps_across_analyze_calls_and_analyze_many() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for i in 0..8 {
            let dir = root.join(format!("p{i}"));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("in.txt"), format!("v{i}\n")).unwrap();
            let dep = if i == 0 {
                String::new()
            } else {
                format!(", deps = [\"//p{}:g\"]", i - 1)
            };
            std::fs::write(
                dir.join("BUILD"),
                format!(
                    "filegroup(name = \"fg\", srcs = [\"in.txt\"])\n\
                     alias(name = \"g\", actual = \"//p{i}:fg\")\n"
                ),
            )
            .unwrap();
            // Add a cross-package alias chain on top of filegroup so no toolchains are needed.
            if !dep.is_empty() {
                std::fs::write(
                    dir.join("BUILD"),
                    format!(
                        "filegroup(name = \"fg\", srcs = [\"in.txt\"])\n\
                         alias(name = \"g\", actual = \"//p{}:g\")\n",
                        i - 1
                    ),
                )
                .unwrap();
            }
        }

        let registry = builtin_rules();
        let graph = load_workspace(root, &registry).unwrap();
        let cas = Cas::open(root.join(".anneal/cas")).unwrap();
        let config = host_config();
        let labels: Vec<Label> = (0..8)
            .map(|i| Label::parse(&format!("//p{i}:g")).unwrap())
            .collect();

        // Repeated analyze() calls on one Analyzer must evaluate each target once.
        let analyzer1 =
            Analyzer::new(&graph, &registry, &config, root, &cas).with_shared_snapshot();
        for label in &labels {
            let analyzed = analyzer1.analyze(label).unwrap();
            assert!(analyzed.providers(label).is_some());
        }
        // 8 aliases + 1 base filegroup //p0:fg = 9 total targets (not 1 + 2 + ... + 9 = 45).
        assert_eq!(analyzer1.rule_eval_count(), 9);

        // Single-pass analyze_many() also evaluates each target exactly once.
        let analyzer2 = Analyzer::new(&graph, &registry, &config, root, &cas);
        let combined = analyzer2.analyze_many(&labels).unwrap();
        assert_eq!(analyzer2.rule_eval_count(), 9);
        for label in &labels {
            assert!(combined.providers(label).is_some());
        }
    }

    #[test]
    fn memo_preserves_recorded_source_paths_for_shadow_validation() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("shared.txt"), "hello\n").unwrap();
        std::fs::write(
            root.join("BUILD"),
            r#"
filegroup(name = "src", srcs = ["shared.txt"])
alias(name = "ok_alias", actual = "//:src")
"#,
        )
        .unwrap();

        let registry = builtin_rules();
        let graph = load_workspace(root, &registry).unwrap();
        let cas = Cas::open(root.join(".anneal/cas")).unwrap();
        let config = host_config();
        let analyzer = Analyzer::new(&graph, &registry, &config, root, &cas).with_shared_snapshot();

        // First call populates memo for //:src.
        let src_label = Label::parse("//:src").unwrap();
        let alias_label = Label::parse("//:ok_alias").unwrap();
        let _ = analyzer.analyze(&src_label).unwrap();
        assert_eq!(analyzer.rule_eval_count(), 1);

        // Second call reuses //:src from memo and only evaluates //:ok_alias.
        let g = analyzer.analyze(&alias_label).unwrap();
        assert_eq!(analyzer.rule_eval_count(), 2);
        assert_eq!(g.order().len(), 2);
        assert!(g.providers(&alias_label).unwrap().files.is_some());
    }
}
