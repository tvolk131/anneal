//! The analyzer: dependency-ordered rule analysis with provider threading and
//! memoization, producing an [`ActionGraph`].

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use anneal_action::{Action, InputSource};
use anneal_cas::Cas;
use anneal_core::{Configuration, ExecMode, Label};
use anneal_loader::TargetGraph;
use anneal_rules::{
    Artifact, ArtifactSource, ProviderSet, ResolvedDep, RuleContext, RuleRegistry,
    SourcePathRecorder, StateRegistry,
};

use crate::error::AnalysisError;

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
    let mut terminals: Vec<anneal_exec::Terminal> = graph
        .providers_for(label)
        .into_iter()
        .flat_map(|p| p.files.into_iter().flat_map(|f| f.files.into_iter()))
        .filter_map(|artifact| match artifact.source {
            ArtifactSource::Output { action, name } => Some(anneal_exec::Terminal {
                action,
                output: name,
            }),
            ArtifactSource::Source(_) => None,
        })
        .collect();
    if include_tests {
        for action in graph.target_actions(label).into_iter().flatten() {
            if action.is_test()
                || action
                    .outputs()
                    .contains_key(anneal_exec::TEST_RESULT_OUTPUT)
            {
                terminals.push(anneal_exec::Terminal {
                    action: action.name().to_owned(),
                    output: anneal_exec::TEST_RESULT_OUTPUT.to_owned(),
                });
            }
        }
    }
    let all: Vec<Action> = graph.actions().cloned().collect();
    anneal_exec::demanded(&all, &terminals)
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
}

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
        }
    }

    pub fn with_cargo_tests(mut self, options: anneal_rules::CargoTestOptions) -> Self {
        self.cargo_tests = options;
        self
    }

    /// Enable explicit opt-in host-probed toolchain discovery (`--host-toolchains`).
    pub fn with_host_toolchains(mut self, enabled: bool) -> Self {
        self.host_toolchains = enabled;
        self
    }

    /// Exclude `anneal materialize`-written tree paths (workspace-relative,
    /// from the materialize manifest) from source discovery. Without this, a
    /// materialized copy would be recorded as a source and collide with the
    /// producing action's declared output in `validate_generated_paths`.
    pub fn with_materialized_paths(mut self, paths: BTreeSet<PathBuf>) -> Self {
        self.materialized = paths;
        self
    }

    /// Color the graph per node (DESIGN.md §4.2): labels in `cone` analyze
    /// under `ExecMode::Incremental`, all others under `ExecMode::Hermetic`
    /// (the base configuration's other axes are shared by every node). Without
    /// this call, every node gets the base configuration unchanged — the
    /// uniform coloring the `--exec-mode` flag forces.
    pub fn with_incremental_cone(mut self, cone: HashSet<Label>) -> Self {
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
        self.executor = Some(executor);
        self
    }

    /// Analyze `root` and its transitive dependencies into an [`ActionGraph`].
    pub fn analyze(&self, root: &Label) -> Result<ActionGraph, AnalysisError> {
        let mut targets = HashMap::new();
        let mut order = Vec::new();
        let mut in_progress = HashSet::new();
        let source_paths = SourcePathRecorder::default();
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

        // Analyze dependencies first so their providers are available.
        for dep in &decl.deps {
            let dep_base = dep.base();
            self.assert_monotone(label, &dep_base)?;
            self.visit(&dep_base, None, targets, order, in_progress, source_paths)?;
        }

        // Thread each dependency's providers into this target's context, narrowing
        // to the requested `[subtarget]` output group when present.
        let mut resolved_deps = Vec::with_capacity(decl.deps.len());
        for dep in &decl.deps {
            let dep_base = dep.base();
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
        source_paths.record_workspace_path(build_file);
        let node_config = self.node_config(label);
        let ctx = RuleContext::new(
            decl.label.clone(),
            &decl.attrs,
            &node_config,
            &package_dir,
            self.cas,
            &resolved_deps,
            source_paths,
            rule.kind(),
            &self.states,
            &self.materialized,
        )
        .with_host_toolchains(self.host_toolchains)
        .with_cargo_tests(self.cargo_tests)
        .with_requested_subtarget(requested_subtarget);
        let ctx = match self.executor {
            Some(executor) => ctx.with_executor(executor),
            None => ctx,
        };
        let analysis = rule.analyze(&ctx).map_err(|error| AnalysisError::Rule {
            label: label.clone(),
            error,
        })?;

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
                if !input.mirror_to_tree {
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
        targets.insert(
            label.clone(),
            AnalyzedTarget {
                label: label.clone(),
                config: node_config,
                providers: analysis.providers,
                actions: analysis.actions,
                routed_data,
            },
        );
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
        let mut generated: BTreeMap<PathBuf, OutputOwner> = BTreeMap::new();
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
