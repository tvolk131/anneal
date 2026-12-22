//! Plan verification roots once, then execute the union of their demanded DAGs
//! under one workspace lock. Focused suggestions never constrain full coverage.
use crate::{config::ExecOptions, journal::Journal, pipeline, plan, query};
use anneal_action::{action_digest, Action};
use anneal_analysis::{demanded_actions, Analyzer};
use anneal_core::{Configuration, Digest, DigestHasher, Label};
use anneal_exec::materialize::MaterializeStore;
use anneal_loader::TargetGraph;
use anneal_query::interpret;
use anneal_rules::builtin_rules;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(Default, clap::Args)]
pub struct Selection {
    #[arg(skip)]
    inference: Option<Value>,
    /// Analyze every step and widen to full verification if local baseline evidence cannot justify the selection.
    #[arg(long, conflicts_with_all=["target", "full", "quick", "with_native", "baseline_receipt"])]
    audit_scope: bool,
    /// Explain the selected checks and dependency paths.
    #[arg(long)]
    explain: bool,
    /// Require a strict repository audit and reject test discovery regressions.
    #[arg(long, conflicts_with = "quick")]
    strict: bool,
    /// Verify a target or pattern instead of using the Git change set.
    #[arg(conflicts_with_all=["base","since","full"])]
    target: Option<String>,
    /// Run focused member tests or the first available check, test or build per target.
    #[arg(long, conflicts_with = "full")]
    quick: bool,
    /// Verify all workspace targets, including in a non-Git workspace.
    #[arg(long,conflicts_with_all=["base","since"])]
    full: bool,
    /// Compare against the merge base with REF.
    #[arg(long, conflicts_with = "since", value_name = "REF")]
    base: Option<String>,
    /// Compare against REF directly.
    #[arg(long, value_name = "REF")]
    since: Option<String>,
    /// Verify the full graph and run all [[verify.native]] commands on the host, uncached.
    #[arg(long, conflicts_with_all=["base","since","target","quick","compare"])]
    with_native: bool,
    /// Show differences without changing the verdict.
    #[arg(long,value_parser=["baseline"])]
    compare: Option<String>,
    /// Write a portable JSON verification receipt to a new file.
    #[arg(long, value_name = "PATH")]
    receipt: Option<PathBuf>,
    /// Reject new audit/coverage gaps, test losses, new skips or unconsumed edits relative to a baseline.
    #[arg(long, conflicts_with_all = ["quick", "strict"])]
    no_new_gaps: bool,
    /// Compare against a portable baseline receipt instead of the local journal baseline.
    #[arg(long, value_name = "PATH", conflicts_with_all = ["compare", "quick", "with_native"])]
    baseline_receipt: Option<PathBuf>,
    /// With --json, print only the verdict, failure explanations and next commands.
    #[arg(long, requires = "json")]
    compact: bool,
}

impl Selection {
    pub fn inferred(&mut self, report: &crate::infer::InferReport) {
        self.inference = Some(report.to_json());
        // A first run should exercise the inferred targets even on a clean
        // checkout or outside Git. Explicit diff and target requests win.
        if self.base.is_none() && self.since.is_none() && self.target.is_none() && !self.audit_scope
        {
            self.full = true;
        }
    }
}

pub enum Request {
    Verify(Selection),
    Baseline(Option<PathBuf>),
    Retry { compact: bool },
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Check,
    Test,
    Build,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Step {
    target: String,
    kind: Kind,
}

mod failures;
mod reasons;
mod scope_audit;
pub(crate) mod watch;
pub(crate) use reasons::{why_not, WhyNot};
mod receipt;
mod report;
mod requirements;
mod suites;
use requirements::Requirement;
pub(crate) use requirements::{configured, requirements, Verification};

impl Step {
    pub(crate) fn argv(&self) -> [&str; 3] {
        [
            "anneal",
            match self.kind {
                Kind::Check => "check",
                Kind::Test => "test",
                Kind::Build => "build",
            },
            &self.target,
        ]
    }
}

#[derive(Default, Serialize)]
struct Scope {
    #[serde(skip)]
    changed: Vec<std::path::PathBuf>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    explanations: Vec<reasons::Reason>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    minimum_cases: BTreeMap<String, u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    audit: Option<scope_audit::Outcome>,
    mode: &'static str,
    selection: String,
    targets: Vec<String>,
    steps: BTreeSet<Step>,
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    required: BTreeSet<Step>,
    deferred: Vec<Step>,
    unsupported: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    input_groups: Vec<String>,
    workspace_wide: bool,
    unowned: Vec<std::path::PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fallback_reason: Option<String>,
    /// Target-level selection path and changed files per affected base label.
    #[serde(skip)]
    affected: BTreeMap<String, (Vec<String>, Vec<PathBuf>)>,
    /// The comparison flags, repeated in suggested commands.
    #[serde(skip)]
    compare: Vec<String>,
}

impl Scope {
    fn plan(
        root: &Path,
        sel: &Selection,
        rules: &[Requirement],
        cache: Option<&Path>,
    ) -> Result<(Self, TargetGraph), String> {
        let mut scope = Self::default();
        let mut edits = BTreeMap::new();
        let mut explanations = Vec::new();
        let (graph, labels) = if let Some(target) = sel.target.as_deref() {
            scope.mode = "target";
            scope.selection = target.into();
            if query::is_target_pattern(target) {
                query::resolve_pattern_with_cache(root, target, cache)?
            } else {
                let label = Label::parse(target).map_err(|e| e.to_string())?;
                (
                    query::load_selection(root, Some(&label), cache)?,
                    vec![label],
                )
            }
        } else if sel.full || sel.with_native {
            scope.mode = "full";
            scope.selection = "//...".into();
            scope.workspace_wide = true;
            query::resolve_pattern_with_cache(root, "//...", cache)?
        } else {
            scope.mode = "affected";
            let plan::ChangeImpact {
                graph,
                changes,
                result: affected,
                explanations: reasons,
                ..
            } = plan::change_impact(
                root,
                sel.base.as_deref(),
                sel.since.as_deref(),
                cache,
                false,
            )
            .map_err(|e| format!("{e}. Use anneal verify --full to verify without a Git diff"))?;
            for r in &reasons {
                scope.affected.insert(
                    r.target.to_string(),
                    (
                        r.path.iter().map(ToString::to_string).collect(),
                        r.files.clone(),
                    ),
                );
            }
            if let Some(base) = &sel.base {
                scope.compare = vec!["--base".into(), base.clone()];
            } else if let Some(since) = &sel.since {
                scope.compare = vec!["--since".into(), since.clone()];
            }
            scope.selection = changes.description;
            let files = changes.files;
            if sel.explain {
                explanations = reasons.clone();
            }
            scope.unowned = affected.unowned;
            scope.fallback_reason = affected.fallback_reason;
            scope.workspace_wide = affected.workspace_wide;
            if sel.quick && !scope.workspace_wide {
                for reason in reasons.into_iter().filter(|r| r.path.len() == 1) {
                    edits.insert(reason.target, reason.files);
                }
            }
            if !files.is_empty() && affected.targets.is_empty() {
                return Err(
                    "changed files have no verification targets. Check BUILD or BUILD.anneal declarations or use `anneal plan` for native test suggestions".into(),
                );
            }
            scope.changed = files;
            (graph, affected.targets)
        };
        // A directly named target is intentionally scoped to its closure.
        if sel.target.is_none() {
            scope.required = requirements(&graph, rules, &labels)?;
            for step in &scope.required {
                if let Some(n) = rules
                    .iter()
                    .filter(|r| {
                        r.matches(step)
                            && (r.when.is_empty()
                                || labels.iter().any(|l| r.when.contains(&l.to_string())))
                    })
                    .filter_map(|r| r.min_cases)
                    .max()
                {
                    scope.minimum_cases.insert(step.target.clone(), n);
                }
            }
        }
        if sel.quick {
            scope.mode = "quick"
        }
        for label in labels {
            let decl = graph
                .get(&label.base())
                .ok_or_else(|| format!("unknown target {label}"))?;
            let target = label.to_string();
            scope.targets.push(target.clone());
            let mut kinds = Vec::new();
            if let Some(group) = label.subtarget() {
                kinds.push(if group.starts_with("test:") {
                    Kind::Test
                } else {
                    Kind::Build
                });
            } else {
                for capability in interpret::supports(&graph, decl) {
                    kinds.push(match capability {
                        "check" => Kind::Check,
                        "test" => Kind::Test,
                        _ => Kind::Build,
                    });
                }
            }
            if kinds.is_empty() {
                scope.unsupported.push(target);
                continue;
            }
            let focused = edits
                .get(&label)
                .filter(|_| decl.kind == "cargo_workspace" && decl.attrs.get("src").is_none())
                .map(|paths| crate::member_tests::suggest(root, &label, paths))
                .unwrap_or_default();
            let mut chosen = !focused.is_empty();
            scope.steps.extend(focused.into_iter().map(|target| Step {
                target,
                kind: Kind::Test,
            }));
            for kind in kinds {
                let step = Step {
                    target: target.clone(),
                    kind,
                };
                if sel.quick && chosen {
                    scope.deferred.push(step)
                } else {
                    scope.steps.insert(step);
                    chosen = true;
                }
            }
        }
        for step in &scope.required {
            if sel.quick {
                if !scope.steps.contains(step) && !scope.deferred.contains(step) {
                    scope.deferred.push(step.clone());
                }
            } else {
                if !scope.targets.contains(&step.target) {
                    scope.targets.push(step.target.clone());
                }
                scope.steps.insert(step.clone());
            }
        }
        scope.classify_inputs(&graph)?;
        if sel.explain {
            scope.explain_selection(explanations, rules);
        }
        Ok((scope, graph))
    }

    // These rules stage every direct source and every file from each dependency.
    // An auxiliary filegroup listing the same paths needs no independent action.
    // Compare workspace paths, never just identical bytes from unrelated files.
    fn classify_inputs(&mut self, graph: &TargetGraph) -> Result<(), String> {
        if self.unsupported.is_empty() {
            return Ok(());
        }
        let mut files = BTreeSet::new();
        let mut routed = BTreeSet::new();
        let mut services = BTreeSet::new();
        for step in &self.steps {
            let label = Label::parse(&step.target).map_err(|e| e.to_string())?;
            let actual = pipeline::test_label(graph, &label)?;
            let Some(decl) = graph.get(&actual.base()) else {
                continue;
            };
            if !matches!(
                decl.kind.as_str(),
                "command_test"
                    | "browser_test"
                    | "genrule"
                    | "python_workspace"
                    | "tar_pkg"
                    | "oci_image"
                    | "cargo_workspace"
                    | "npm_workspace"
                    | "pnpm_workspace"
            ) {
                continue;
            }
            // External srcs are inside the archive. They cannot cover local
            // filegroups with the same path.
            if decl.attrs.get("src").is_none() {
                for path in decl.attrs.string_list_opt("srcs").unwrap_or_default() {
                    files.insert(Path::new(actual.package()).join(path));
                }
            }
            // Services are only exercised by a selected test. A standalone
            // service with no such consumer must remain unverified.
            if step.kind == Kind::Test {
                let mut todo = vec![decl];
                while let Some(consumer) = todo.pop() {
                    for (dep, _) in consumer
                        .attrs
                        .label_routing_opt("services")
                        .map_err(|e| e.to_string())?
                    {
                        let label = pipeline::test_label(graph, &dep)?;
                        if let Some(service) = graph.get(&label).filter(|d| d.kind == "service") {
                            if services.insert(label) {
                                todo.push(service);
                            }
                        }
                    }
                }
            }
            for dep in &decl.deps {
                routed.insert(pipeline::test_label(graph, dep)?);
            }
        }
        for target in std::mem::take(&mut self.unsupported) {
            let label = Label::parse(&target).map_err(|e| e.to_string())?;
            let group = graph.get(&label).filter(|d| d.kind == "filegroup");
            let covered = group.is_some_and(|decl| {
                let sources = decl.attrs.string_list_opt("srcs").unwrap_or_default();
                !sources.is_empty()
                    && (routed.contains(&label)
                        || sources
                            .iter()
                            .all(|path| files.contains(&Path::new(label.package()).join(path))))
            });
            if covered || services.contains(&label) {
                self.input_groups.push(target);
            } else {
                self.unsupported.push(target);
            }
        }
        Ok(())
    }
}

// Deduplication is by scheduler identity, but only if the analyzed actions
// actually agree. Two different commands must never cancel each other out.
#[derive(Default)]
struct Demand {
    observations: Option<scope_audit::Observations>,
    warnings: Vec<Value>,
    products: crate::artifacts::Products,
    copies: crate::materialize::verification::Copies,
    actions: BTreeMap<String, Action>,
    /// Cached action digests, computed at most once per unique action name.
    digests: HashMap<String, Digest>,
    requested_by: BTreeMap<String, BTreeSet<Step>>,
    owners: HashMap<String, Label>,
    empty: Vec<Step>,
}

impl Demand {
    fn record_step_actions(
        &mut self,
        graph: &TargetGraph,
        analyzed: &anneal_analysis::ActionGraph,
        label: &Label,
        steps: &[&Step],
        all_actions: Option<&[Action]>,
    ) -> Result<(), String> {
        for step in steps {
            let actions = match step.kind {
                Kind::Check => {
                    let group =
                        Label::parse(&format!("{label}[check]")).map_err(|e| e.to_string())?;
                    let mut checks = demanded_actions(analyzed, &group, false);
                    // The standalone check group prefers "check". Verification
                    // also owes the user a separately declared typecheck.
                    if graph.get(label).is_some_and(|decl| {
                        interpret::has_build_script(decl, "check")
                            && interpret::has_build_script(decl, "typecheck")
                    }) {
                        let types = Label::parse(&format!("{label}[typecheck]"))
                            .map_err(|e| e.to_string())?;
                        checks.extend(demanded_actions(analyzed, &types, false));
                    }
                    checks
                }
                Kind::Build => {
                    self.products.add(analyzed, label, step.target.clone());
                    demanded_actions(analyzed, label, false)
                }
                Kind::Test => {
                    // A normal test command demands default build outputs too.
                    // Verify assigns those to the build step, independently.
                    let terminals = analyzed
                        .target_actions(label)
                        .into_iter()
                        .flatten()
                        .filter(|a| pipeline::is_test_action(a))
                        .map(|a| anneal_exec::Terminal {
                            action: a.name().to_owned(),
                            output: anneal_exec::TEST_RESULT_OUTPUT.to_owned(),
                        })
                        .collect::<Vec<_>>();
                    if let Some(cached) = all_actions {
                        anneal_exec::demanded(cached, &terminals)
                    } else {
                        let owned: Vec<_> = analyzed.actions().cloned().collect();
                        anneal_exec::demanded(&owned, &terminals)
                    }
                }
            };
            if actions.is_empty() {
                if step.kind == Kind::Check || label.subtarget().is_some() {
                    return Err(format!("no {:?} actions for {label}", step.kind));
                }
                self.empty.push((*step).clone());
            }
            for action in actions {
                let name = action.name().to_string();
                self.requested_by
                    .entry(name.clone())
                    .or_default()
                    .insert((*step).clone());
                if let Some(existing) = self.actions.get(&name) {
                    let existing_digest = *self
                        .digests
                        .entry(name.clone())
                        .or_insert_with(|| action_digest(existing));
                    if existing_digest != action_digest(&action) {
                        return Err(format!("inconsistent verification actions for {name}"));
                    }
                } else {
                    self.actions.insert(name, action);
                }
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn collect(
        &mut self,
        graph: &TargetGraph,
        steps: &BTreeSet<Step>,
        root: &Path,
        config: &Configuration,
        opts: &ExecOptions,
        exec: &anneal_exec::LocalExecutor,
        known_dirty: Option<&[PathBuf]>,
    ) -> Result<(), String> {
        let registry = builtin_rules();
        let materialized = MaterializeStore::open(exec.store().local_root(), root)
            .map_err(|e| format!("reading materialize manifest: {e}"))?
            .paths();
        let mut analyzer = Analyzer::new(graph, &registry, config, root, exec.cas())
            .with_executor(exec)
            .with_materialized_paths(materialized)
            .with_cargo_tests(opts.cargo_tests)
            .with_host_toolchains(opts.host_toolchains);
        if opts.auto_cone {
            if let Some(dirty) = known_dirty {
                let cone = query::incremental_cone_from_dirty(
                    root,
                    graph,
                    &opts.incremental_targets,
                    dirty,
                )?;
                analyzer = analyzer.with_incremental_cone(cone);
            } else if let Some(cone) =
                query::incremental_cone(root, graph, &opts.incremental_targets)?
            {
                analyzer = analyzer.with_incremental_cone(cone);
            }
        }
        let analyzer = analyzer.with_shared_snapshot();
        let mut groups: BTreeMap<Label, Vec<&Step>> = BTreeMap::new();
        for step in steps {
            let requested = Label::parse(&step.target).map_err(|e| e.to_string())?;
            groups
                .entry(pipeline::test_label(graph, &requested)?)
                .or_default()
                .push(step);
        }
        // Independent workspace variants (e.g. Cargo feature matrices) can use
        // identical fetch and build paths in separate sandboxes. Validating
        // their union as one producer graph would reject those private paths.
        // Keep collision checks within each root's dependency closure.
        let mut workspaces = BTreeSet::new();
        let can_batch = groups.len() > 1
            && groups.keys().all(|label| {
                label.subtarget().is_none()
                    && graph.get(label).is_none_or(|decl| {
                        !decl.kind.ends_with("_workspace")
                            || workspaces.insert((label.package(), decl.kind.as_str()))
                    })
            });
        if can_batch {
            let labels: Vec<Label> = groups.keys().cloned().collect();
            let analyzed = analyzer.analyze_many(&labels).map_err(|e| e.to_string())?;
            if let Some(audit) = &mut self.observations {
                audit.observe(&analyzed);
            }
            let needs_test_scan = groups
                .values()
                .any(|s| s.iter().any(|step| step.kind == Kind::Test));
            let all_actions =
                needs_test_scan.then(|| analyzed.actions().cloned().collect::<Vec<_>>());
            for (label, steps) in groups {
                pipeline::collect_test_owners(&mut self.owners, &analyzed, &label);
                self.copies
                    .record(&label, analyzed.routed_data(&label).unwrap_or_default());
                crate::python_inputs::python(
                    root,
                    graph,
                    &label,
                    analyzed.target_actions(&label).unwrap_or_default(),
                    &mut self.warnings,
                );
                self.record_step_actions(graph, &analyzed, &label, &steps, all_actions.as_deref())?;
            }
        } else {
            for (label, steps) in groups {
                let analyzed = analyzer.analyze(&label).map_err(|e| e.to_string())?;
                if let Some(audit) = &mut self.observations {
                    audit.observe(&analyzed);
                }
                pipeline::collect_test_owners(&mut self.owners, &analyzed, &label);
                self.copies
                    .record(&label, analyzed.routed_data(&label).unwrap_or_default());
                crate::python_inputs::python(
                    root,
                    graph,
                    &label,
                    analyzed.target_actions(&label).unwrap_or_default(),
                    &mut self.warnings,
                );
                self.record_step_actions(graph, &analyzed, &label, &steps, None)?;
            }
        }
        Ok(())
    }
}

impl Demand {
    /// The run's input identity: execution policy plus every action digest.
    fn inputs(&self, actions: &[Action], opts: &ExecOptions) -> String {
        let mut inputs = DigestHasher::new();
        inputs.update(opts.execution_policy.identity().as_bytes());
        for action in actions {
            let digest = self
                .digests
                .get(action.name())
                .copied()
                .unwrap_or_else(|| action_digest(action));
            inputs.update(digest.as_bytes());
        }
        inputs.finalize().to_hex()
    }
}

/// Request options and the configured policy, decoded once.
struct Settings {
    inference: Option<Value>,
    with_native: bool,
    compact: bool,
    explain: bool,
    receipt: Option<PathBuf>,
    baseline_receipt: Option<PathBuf>,
    compare_local: bool,
    strict_audit: bool,
    no_new_gaps: bool,
    policy: Verification,
}

impl Settings {
    fn new(root: &Path, opts: &ExecOptions, request: &Request) -> Result<Self, String> {
        let receipt = match request {
            Request::Verify(sel) => sel.receipt.clone(),
            Request::Baseline(path) => path.clone(),
            Request::Retry { .. } => None,
        };
        if let Some(path) = receipt.as_deref() {
            receipt::validate_output_path(path)?;
        }
        let policy = configured(root)?;
        let (strict_audit, no_new_gaps) = match request {
            Request::Verify(sel) if sel.quick => (false, false),
            Request::Verify(sel) if sel.strict => (true, false),
            Request::Verify(sel) if sel.no_new_gaps => {
                if policy.strict {
                    return Err(
                        "--no-new-gaps cannot weaken [verify] strict = true in anneal.toml".into(),
                    );
                }
                (false, true)
            }
            Request::Verify(_) => (policy.strict, policy.no_new_gaps),
            Request::Baseline(_) => (policy.strict, false),
            Request::Retry { .. } => (false, false),
        };
        let mut settings = Self {
            inference: None,
            with_native: false,
            compact: false,
            explain: false,
            receipt,
            baseline_receipt: None,
            compare_local: false,
            strict_audit,
            no_new_gaps,
            policy,
        };
        match request {
            Request::Verify(sel) => {
                settings.inference = sel.inference.clone();
                settings.with_native = sel.with_native;
                settings.compact = sel.compact && opts.json;
                settings.explain = sel.explain;
                settings.baseline_receipt = sel.baseline_receipt.clone();
                settings.compare_local = sel.compare.is_some();
            }
            Request::Retry { compact } => settings.compact = *compact && opts.json,
            Request::Baseline(_) => {}
        }
        if settings.with_native && settings.policy.native.is_empty() {
            return Err("no [[verify.native]] commands in anneal.toml. Discovery suggestions never run automatically".into());
        }
        if settings.with_native && opts.require_enforced {
            return Err(
                "--with-native runs host commands and cannot be used with --require-enforced"
                    .into(),
            );
        }
        Ok(settings)
    }

    fn baseline(
        &self,
        journal: &Journal,
        configuration: &str,
    ) -> Result<Option<crate::journal::BaselineRef>, String> {
        if let Some(path) = self.baseline_receipt.as_deref() {
            receipt::load_baseline(path, configuration, self.no_new_gaps).map(Some)
        } else if self.compare_local || self.no_new_gaps {
            journal
                .baseline_ref(configuration, self.no_new_gaps)
                .map(Some)
        } else {
            Ok(None)
        }
    }
}

/// Verification settings that change which cached results are comparable.
fn configuration_digest(config: &Configuration, opts: &ExecOptions) -> String {
    Digest::of(
        format!(
            "{config:?}/{:?}/{:?}/{}/{}/{}/{}/{}{}",
            opts.cargo_tests,
            opts.incremental_targets,
            opts.auto_cone,
            opts.host_toolchains,
            opts.require_enforced,
            opts.verify_macro_inputs,
            env!("CARGO_PKG_VERSION"),
            format_args!(
                "{}{}",
                opts.execution_policy.identity(),
                opts.admission.fingerprint()
            )
        )
        .as_bytes(),
    )
    .to_hex()
}

/// Native scripts can invoke Anneal themselves (e.g. setup or materialize).
/// Serialize combined runs separately, without holding the store during scripts.
fn native_lock(store: &anneal_store::Store) -> Result<std::fs::File, String> {
    let file = std::fs::File::options()
        .create(true)
        .append(true)
        .open(store.local_root().join("native-checks.lock"))
        .map_err(|e| e.to_string())?;
    file.try_lock()
        .map_err(|e| format!("cannot start another native verification in this checkout: {e}"))?;
    Ok(file)
}

struct Planned {
    scope: Scope,
    graph: Option<TargetGraph>,
    demand: Demand,
}

/// Plans scope and analyzes demand under the workspace lock held by `run`.
struct Planner<'a> {
    root: &'a Path,
    config: &'a Configuration,
    opts: &'a ExecOptions,
    exec: &'a anneal_exec::LocalExecutor,
    required: &'a [Requirement],
    load_cache: PathBuf,
}

impl Planner<'_> {
    fn plan(&self, sel: &Selection) -> Result<(Scope, TargetGraph), String> {
        Scope::plan(self.root, sel, self.required, Some(&self.load_cache))
    }

    fn demand(
        &self,
        demand: &mut Demand,
        graph: &TargetGraph,
        steps: &BTreeSet<Step>,
        known_dirty: Option<&[PathBuf]>,
    ) -> Result<(), String> {
        demand.collect(
            graph,
            steps,
            self.root,
            self.config,
            self.opts,
            self.exec,
            known_dirty,
        )
    }

    /// The failed steps of the last run, each analyzed in its own closure.
    fn retry(&self, journal: &Journal, configuration: &str) -> Result<Planned, String> {
        let mut scope = Scope {
            minimum_cases: journal.retry_minima(),
            mode: "retry",
            selection: "failed verification steps".into(),
            ..Scope::default()
        };
        for step in journal.retry(configuration)? {
            if self.required.iter().any(|r| r.matches(&step)) {
                scope.required.insert(step.clone());
            }
            scope.steps.insert(step);
        }
        let mut demand = Demand::default();
        let targets: BTreeSet<_> = scope.steps.iter().map(|s| s.target.clone()).collect();
        for target in targets {
            let label = Label::parse(&target).map_err(|e| e.to_string())?;
            let graph = query::load_selection(self.root, Some(&label), Some(&self.load_cache))?;
            let steps = scope
                .steps
                .iter()
                .filter(|s| s.target == target)
                .cloned()
                .collect();
            self.demand(&mut demand, &graph, &steps, None)?;
            scope.targets.push(target);
        }
        if !demand.empty.is_empty() {
            return Err("a failed step no longer exists. Run anneal verify again".into());
        }
        Ok(Planned {
            scope,
            graph: None,
            demand,
        })
    }

    fn select(
        &self,
        sel: &Selection,
        baseline: bool,
        journal: &mut Journal,
        configuration: &str,
    ) -> Result<Planned, String> {
        let dirty_mode = sel.target.is_none()
            && !sel.full
            && !sel.with_native
            && sel.base.is_none()
            && sel.since.is_none();
        // Capture the pre-execution freshness snapshot concurrently with scope planning
        // (freshness excludes `.anneal/` while scope planning only updates `.anneal/local/load-cache`).
        let (snapshot, planned) = std::thread::scope(|s| {
            let snap_handle = s.spawn(|| crate::freshness::capture(self.root));
            let planned = self.plan(sel);
            (snap_handle.join().ok().flatten(), planned)
        });
        journal.snapshot = snapshot;
        let (mut scope, graph) = planned?;
        if baseline {
            scope.mode = "baseline";
        }
        let known_dirty = dirty_mode.then(|| scope.changed.clone());
        let mut planned = if sel.audit_scope {
            self.audit(
                scope,
                graph,
                sel.explain,
                journal,
                configuration,
                known_dirty,
            )?
        } else {
            let mut demand = Demand::default();
            self.demand(&mut demand, &graph, &scope.steps, known_dirty.as_deref())?;
            Planned {
                scope,
                graph: Some(graph),
                demand,
            }
        };
        if baseline {
            let steps = &planned.scope.steps;
            journal.baseline_actions =
                Some(planned.demand.step_identities(steps).into_iter().collect());
        }
        Ok(planned)
    }

    /// Analyze every step, then keep the selection only if local baseline
    /// evidence justifies it. Otherwise widen to full verification.
    fn audit(
        &self,
        mut scope: Scope,
        graph: TargetGraph,
        explain: bool,
        journal: &Journal,
        configuration: &str,
        known_dirty: Option<Vec<PathBuf>>,
    ) -> Result<Planned, String> {
        let (mut full, full_graph) = self.plan(&Selection {
            full: true,
            explain,
            ..Default::default()
        })?;
        let mut demand = Demand {
            observations: Some(scope_audit::Observations::new(&scope.changed)),
            ..Demand::default()
        };
        self.demand(
            &mut demand,
            &full_graph,
            &full.steps,
            known_dirty.as_deref(),
        )?;
        let audit = scope_audit::compare(
            &mut demand,
            &full,
            &scope,
            journal.scope_baseline(configuration),
        );
        if let Some(reason) = &audit.reason {
            full.fallback_reason = Some(format!("scope audit: {reason}"));
            full.changed = scope.changed;
            full.unowned = scope.unowned;
            full.audit = Some(audit);
            return Ok(Planned {
                scope: full,
                graph: Some(full_graph),
                demand,
            });
        }
        scope.audit = Some(audit);
        if scope.steps != full.steps {
            // Keep only products, routed copies and diagnostics for selected steps.
            demand = Demand::default();
            self.demand(&mut demand, &graph, &scope.steps, known_dirty.as_deref())?;
        }
        Ok(Planned {
            scope,
            graph: Some(graph),
            demand,
        })
    }
}

fn case_identities(
    exec: &anneal_exec::LocalExecutor,
    actions: &[Action],
    results: &[anneal_exec::ActionResult],
) -> BTreeMap<String, crate::cases::CaseIdentities> {
    actions
        .iter()
        .zip(results)
        .filter(|(action, _)| pipeline::is_test_action(action))
        .filter_map(|(action, result)| {
            let (_, text) = pipeline::read_test_result(exec, result)?;
            let ids = crate::cases::identities(&text)?;
            Some((crate::explain::identifier(action.name()), ids))
        })
        .collect()
}

/// Native project suggestions outside the verified scope.
fn native_projects(
    root: &Path,
    graph: Option<&TargetGraph>,
    scope: &Scope,
) -> Vec<crate::native::Project> {
    let Some(graph) = graph.filter(|_| !scope.targets.is_empty()) else {
        return Vec::new();
    };
    let packages: BTreeSet<PathBuf> = scope
        .targets
        .iter()
        .filter_map(|t| Label::parse(t).ok())
        .map(|l| PathBuf::from(l.package()))
        .collect();
    let partial_scope = if matches!(scope.mode, "full" | "baseline") || scope.selection == "//..." {
        crate::native::PartialScope::Full
    } else if scope.changed.is_empty() {
        crate::native::PartialScope::Focused {
            packages: &packages,
        }
    } else {
        crate::native::PartialScope::Affected {
            changed: &scope.changed,
            packages: &packages,
            quick: scope.mode == "quick",
        }
    };
    crate::native::discover_partial(root, graph, partial_scope)
}

pub fn run(
    root: &Path,
    config: &Configuration,
    opts: &ExecOptions,
    request: Request,
) -> Result<i32, String> {
    let started = Instant::now();
    let settings = Settings::new(root, opts, &request)?;
    let (store, mut guard, mut exec) = pipeline::locked_exec(root, opts)?;
    let _native_guard = settings
        .with_native
        .then(|| native_lock(&store))
        .transpose()?;
    let mut journal = Journal::read(store.local_root())?;
    let configuration = configuration_digest(config, opts);
    let baseline_ref = settings.baseline(&journal, &configuration)?;
    if matches!(request, Request::Retry { .. }) {
        journal.snapshot = crate::freshness::capture(root);
        exec = exec.rerun_tests();
    }
    let planner = Planner {
        root,
        config,
        opts,
        exec: &exec,
        required: &settings.policy.required,
        load_cache: store.local_root().join("load-cache"),
    };
    let Planned {
        scope,
        graph,
        mut demand,
    } = match request {
        Request::Retry { .. } => planner.retry(&journal, &configuration)?,
        Request::Verify(sel) => planner.select(&sel, false, &mut journal, &configuration)?,
        Request::Baseline(_) => {
            let sel = Selection {
                full: true,
                ..Default::default()
            };
            planner.select(&sel, true, &mut journal, &configuration)?
        }
    };

    // Execute the union of demanded actions once.
    let actions: Vec<_> = std::mem::take(&mut demand.actions).into_values().collect();
    if actions.is_empty() && (settings.with_native || !scope.targets.is_empty()) {
        return Err("no runnable verification actions for the selected targets".into());
    }
    let inputs = demand.inputs(&actions, opts);
    let frontend = started.elapsed();
    let results = exec.execute_graph(&actions).map_err(|e| e.to_string())?;
    if actions.iter().any(pipeline::is_test_action) {
        pipeline::record_tests(&exec, &demand.owners, &actions, &results, None)?;
    }
    let execution = pipeline::execution_fields(&exec, &results);
    let rows = pipeline::action_rows(root, &exec, &actions, &results, true);
    let identities = case_identities(&exec, &actions, &results);

    // Collect advisory evidence: unconsumed edits, products, discovery history.
    let mut warnings = std::mem::take(&mut demand.warnings);
    crate::freshness::unconsumed(
        journal.snapshot.as_ref(),
        &scope.changed,
        &actions,
        &mut warnings,
    );
    warnings.extend(demand.products.record(&store, &actions, &results));
    if !matches!(scope.mode, "quick" | "retry") {
        // Compare discovery before suite requirements refine the action verdicts.
        journal.discovery(
            &rows,
            &identities,
            &configuration,
            baseline_ref.as_ref(),
            matches!(scope.mode, "full" | "baseline"),
            &mut warnings,
        );
    }

    // Decide the managed verdict on typed rows and suites.
    let suites = suites::collect(&actions, &rows, &demand.requested_by);
    let suite_gaps = report::SuiteGaps::evaluate(&scope, &suites);
    let blocked = report::blocked_counts(&results);
    let explain_rows = !scope.explanations.is_empty();
    let (rows, retry) = report::Annotate {
        requested_by: &demand.requested_by,
        suites: &suite_gaps,
        blocked: &blocked,
        explain: explain_rows,
        output_digests: explain_rows && opts.json,
    }
    .rows(rows, &actions, &results);
    let complete = !actions.is_empty()
        && scope.deferred.is_empty()
        && !matches!(scope.mode, "retry" | "quick")
        && suite_gaps.satisfied()
        && demand.empty.is_empty()
        && blocked.is_empty()
        && scope.unsupported.is_empty();
    if opts.verbose && !opts.json {
        pipeline::print_phase_timings(&exec.take_timings(), frontend)
    }
    let strict = !matches!(scope.mode, "quick" | "retry") && !scope.targets.is_empty();
    let mut decision = report::Decision::managed(
        rows.iter().all(|row| row.base.ok()) && suite_gaps.satisfied(),
        complete,
        strict,
    );
    if strict && decision.ok {
        let issues = demand.copies.check(root, &exec, &actions, &results)?;
        if !opts.json {
            for issue in &issues {
                println!("  {}", issue.message());
            }
        }
        decision.generated(issues);
    }
    let current_gaps =
        (settings.no_new_gaps || settings.receipt.is_some() || scope.mode == "baseline")
            .then(|| crate::audit::gap_snapshot(root))
            .transpose()?;
    decision.gate(report::Gate::evaluate(
        (settings.strict_audit, settings.no_new_gaps),
        root,
        &warnings,
        &suites,
        baseline_ref.as_ref(),
        current_gaps.as_ref(),
    )?);

    // Host checks run only after managed verification passes, without the store lock.
    let checks = &settings.policy.native;
    if settings.with_native && decision.managed_ok {
        drop(exec);
        drop(guard);
        let outcomes = crate::native_checks::run(root, checks)?;
        guard = store
            .lock()
            .map_err(|e| format!("reacquiring workspace lock: {e}"))?;
        // Keep any intervening journal entries, but bind this run to its
        // original snapshot so a generator cannot make an edit look current.
        let mut latest = Journal::read(store.local_root())?;
        latest.snapshot = journal.snapshot;
        journal = latest;
        decision.native(outcomes, true);
    } else {
        use crate::native_checks::State;
        let state = if settings.with_native {
            State::Blocked
        } else {
            State::Pending
        };
        decision.native(checks.iter().map(|c| c.outcome(state)).collect(), false);
    }

    // Record typed results first. Every output below projects them.
    let zero_cases = report::zero_case_actions(&rows).len();
    let mut rows = rows;
    let recorded = if actions.is_empty() {
        None
    } else {
        let recorded = journal.record(
            store.local_root(),
            crate::journal::RunRecord {
                mode: scope.mode,
                ok: decision.ok,
                complete: decision.complete,
                targets: &scope.targets,
                deferred: scope.deferred.len(),
                empty: demand.empty.len() + scope.unsupported.len(),
                zero_cases,
                inputs: &inputs,
                configuration: configuration.clone(),
                retry: retry.into_iter().collect(),
                blockers: decision.gate.blockers(),
                minimum_cases: &scope.minimum_cases,
                warnings: &warnings,
                native_checks: &decision.native,
                generated_issues: decision.issues.clone(),
                gaps: current_gaps.clone(),
            },
            rows.iter().map(|row| &row.base),
            baseline_ref.as_ref(),
            &identities,
        )?;
        for (row, comparison) in rows.iter_mut().zip(&recorded.comparisons) {
            row.comparison = *comparison;
        }
        Some(recorded)
    };
    drop(guard);
    let summary = pipeline::Summary::of(&results);
    if let Some(path) = settings.receipt.as_deref() {
        let doc = receipt::build(receipt::BuildContext {
            config,
            opts,
            configuration: &configuration,
            decision: &decision,
            inputs: &inputs,
            summary,
            zero_case_actions: zero_cases,
            scope: &scope,
            empty_steps: &demand.empty,
            actions: &actions,
            results: &results,
            rows: &rows,
            warnings: &warnings,
            recorded: recorded.as_ref(),
            identities: &identities,
            gaps: current_gaps.as_ref(),
            baseline: baseline_ref.as_ref(),
            freshness: receipt::capture_freshness(root, journal.snapshot.as_ref()),
        });
        receipt::write(path, &doc)?;
    }
    let mut native = native_projects(root, graph.as_ref(), &scope);
    if decision.native_executed {
        crate::native::exclude_executed(&mut native, checks);
    }
    // Explanations read the pre-execution snapshot and the executed graph only.
    let explanations = failures::explain(&failures::Context {
        actions: &actions,
        results: &results,
        rows: &rows,
        requested_by: &demand.requested_by,
        scope: &scope,
        snapshot: journal.snapshot.as_ref(),
    });
    let next = failures::next_commands(&explanations, &scope, &decision);
    let unverified = recorded
        .as_ref()
        .and_then(|r| r.unverified_baseline_failures.as_deref());
    if settings.compact {
        let out = Results {
            scope: &scope,
            decision: &decision,
            rows: &rows,
            warnings: &warnings,
            summary,
            receipt: settings.receipt.as_deref(),
            unverified,
            empty_steps: &demand.empty,
            native: &native,
            explanations: &explanations,
            next: &next,
        };
        println!("{}", failures::compact(&out));
    } else if opts.json {
        rows.iter_mut().for_each(report::Row::truncate);
        let zero_case_actions = report::zero_case_actions(&rows);
        let report = report::Fields {
            warnings: &warnings,
            test_suites: (!suites.is_empty()).then_some(&suites),
            empty_required_suites: &suite_gaps.empty,
            mode: scope.mode,
            inputs: &inputs,
            scope: &scope,
            inference: settings.inference.as_ref(),
            empty_steps: &demand.empty,
            zero_case_actions: &zero_case_actions,
            run: recorded.as_ref().map(|r| &r.summary),
            unverified_baseline_failures: unverified,
            receipt: settings.receipt.as_deref().map(|p| p.display().to_string()),
            native: &native,
            // The default v1 report is unchanged; --explain opts into the analysis.
            failure_explanations: settings.explain.then_some(explanations.as_slice()),
            next: settings.explain.then_some(next.as_slice()),
        }
        .render(execution, &rows, &decision);
        println!("{report}");
    } else {
        print(
            &Results {
                scope: &scope,
                decision: &decision,
                rows: &rows,
                warnings: &warnings,
                summary,
                receipt: settings.receipt.as_deref(),
                unverified,
                empty_steps: &demand.empty,
                native: &native,
                explanations: &explanations,
                next: &next,
            },
            opts.verbose,
        );
    }
    Ok(decision.exit_code())
}

/// Typed results of one run, projected by the text and compact outputs.
struct Results<'a> {
    scope: &'a Scope,
    decision: &'a report::Decision,
    rows: &'a [report::Row],
    warnings: &'a [Value],
    summary: pipeline::Summary,
    receipt: Option<&'a Path>,
    unverified: Option<&'a [String]>,
    empty_steps: &'a [Step],
    native: &'a [crate::native::Project],
    explanations: &'a [failures::Explanation],
    next: &'a [Vec<String>],
}

fn tail(s: &str) -> &str {
    &s[s.ceil_char_boundary(s.len().saturating_sub(4096))..]
}

fn print(out: &Results<'_>, verbose: bool) {
    let Results {
        scope,
        decision,
        explanations,
        next,
        native,
        ..
    } = *out;
    for warning in out.warnings {
        println!("  warning: {}", warning["message"].as_str().unwrap());
    }
    let outcomes = &decision.native;
    for check in outcomes {
        println!("{}", check.print());
    }
    if outcomes
        .iter()
        .any(|o| o.status != crate::native_checks::State::Passed)
    {
        println!("Review [[verify.native]] in anneal.toml. Run anneal verify --with-native for full verification including host checks.");
    }
    let blockers = decision.gate.blockers();
    if !blockers.is_empty() {
        if matches!(decision.gate, report::Gate::NoNewGaps { .. }) {
            println!(
                "No-new-gaps verification failed. Review new audit gaps and recorded warnings."
            );
        } else {
            println!(
                "Strict verification failed. Review anneal audit --strict and recorded warnings."
            );
        }
        if blockers.iter().any(|b| b.code == "empty_test_suite") {
            println!("A test suite reported no executed cases. Check discovery filters and skip conditions.");
        }
        for item in blockers {
            println!("  {}  {}", item.code, item.subject.escape_debug());
        }
    }
    if let Some(path) = out.receipt {
        println!(
            "Wrote verification receipt: {}",
            path.display().to_string().escape_debug()
        );
    }
    if let Some(audit) = &scope.audit {
        if let Some(reason) = &audit.reason {
            println!("Scope audit widened to full verification ({reason})");
        } else {
            println!(
                "Scope audit checked {} steps against the local baseline",
                audit.checked_steps
            );
        }
    }
    for reason in &scope.explanations {
        println!("  {}", reason.display());
    }
    if scope.targets.is_empty() {
        println!("No changes selected. No verification ran. Use anneal verify --full for the whole workspace.");
        return;
    }
    println!("{} verification ({})", scope.mode, scope.selection);
    for step in &scope.steps {
        println!("  {}  {}", step.argv()[1], step.target)
    }
    for row in out.rows {
        let name = row.base.action.as_str();
        if let Some(n) = row.base.cases.map(|c| c.total) {
            println!(
                "  {name}: {n} cases reported{}",
                if n == 0 { " (no cases discovered)" } else { "" }
            );
        }
        let comparison = row.comparison.unwrap_or("");
        if row.base.code == pipeline::RowCode::DependencyFailed {
            continue;
        }
        if row.base.ok() {
            if comparison == "fixed" {
                println!("  fixed  {name}");
            }
            continue;
        }
        println!(
            "  FAIL  {name}  {comparison} ({} blocked)",
            json!(row.blocked_count)
        );
        if let Some(e) = explanations.iter().find(|e| e.action() == name) {
            for line in e.lines() {
                println!("    {line}");
            }
        }
        if let Some(message) = row.base.message.as_deref() {
            println!("{}", if verbose { message } else { tail(message) });
            for d in &row.base.diagnostics {
                if d["code"] == "possible_undeclared_input"
                    || d["code"]
                        .as_str()
                        .is_some_and(|code| code.starts_with("sandbox_"))
                {
                    println!("  hint: {}", d["message"].as_str().unwrap_or_default());
                }
            }
        }
    }
    for name in out.unverified.into_iter().flatten() {
        println!("  baseline failure not checked  {name}");
    }
    for step in &scope.deferred {
        println!("  deferred  {} {}", step.argv()[1], step.target)
    }
    for name in &scope.unsupported {
        println!("  no independent verification  {name}")
    }
    for step in out.empty_steps {
        println!(
            "  no actions for {} {}",
            json!(step.kind),
            json!(step.target)
        )
    }
    println!(
        "{}  {} executed, {} skipped, {} local hits, {} remote hits",
        if decision.managed_ok && decision.native_pending() {
            if decision.ok {
                "partial result, native checks pending"
            } else {
                "INCOMPLETE: managed checks passed, native checks pending"
            }
        } else if decision.ok && !decision.complete {
            "partial pass"
        } else if decision.ok {
            "passed"
        } else {
            "FAILED"
        },
        out.summary.executed,
        out.summary.skipped,
        out.summary.local_hits,
        out.summary.remote_hits
    );
    if out.rows.iter().any(|row| !row.base.ok()) {
        println!("Retry failed managed steps with anneal retry.")
    }
    if !decision.ok || !decision.complete {
        failures::print_next(next);
    }
    crate::native::print_partial(native);
}
