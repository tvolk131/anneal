//! Plan verification roots once, then execute the union of their demanded DAGs
//! under one workspace lock. Focused suggestions never constrain full coverage.
use crate::{config::ExecOptions, journal::Journal, pipeline, plan, query};
use anneal_action::{action_digest, Action};
use anneal_analysis::{demanded_actions, Analyzer};
use anneal_core::{Configuration, Digest, DigestHasher, Label};
use anneal_exec::materialize::MaterializeStore;
use anneal_loader::{load_closure, load_workspace, TargetGraph};
use anneal_rules::builtin_rules;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::time::Instant;

#[derive(Default, clap::Args)]
pub struct Selection {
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
}

pub enum Request {
    Verify(Selection),
    Baseline,
    Retry,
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

impl Step {
    fn argv(&self) -> [&str; 3] {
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
    mode: &'static str,
    selection: String,
    targets: Vec<String>,
    steps: BTreeSet<Step>,
    deferred: Vec<Step>,
    unsupported: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    input_groups: Vec<String>,
    workspace_wide: bool,
    unowned: Vec<std::path::PathBuf>,
}

impl Scope {
    fn plan(root: &Path, sel: &Selection) -> Result<(Self, TargetGraph), String> {
        let mut scope = Self::default();
        let mut edits = BTreeMap::new();
        let (graph, labels) = if let Some(target) = sel.target.as_deref() {
            scope.mode = "target";
            scope.selection = target.into();
            if query::is_target_pattern(target) {
                query::resolve_target_pattern(root, target)?
            } else {
                let label = Label::parse(target).map_err(|e| e.to_string())?;
                (
                    load_closure(root, &label, &builtin_rules()).map_err(|e| e.to_string())?,
                    vec![label],
                )
            }
        } else if sel.full || sel.with_native {
            scope.mode = "full";
            scope.selection = "//...".into();
            scope.workspace_wide = true;
            query::resolve_target_pattern(root, "//...")?
        } else {
            scope.mode = "affected";
            let (_, desc, files) =
                plan::collect_changes(root, sel.base.as_deref(), sel.since.as_deref()).map_err(
                    |e| format!("{e}. Use anneal verify --full to verify without a Git diff"),
                )?;
            scope.selection = desc;
            let graph = load_workspace(root, &builtin_rules()).map_err(|e| e.to_string())?;
            let (affected, reasons) = anneal_query::affected_explained(root, &graph, &files);
            scope.unowned = affected.unowned;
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
                for capability in plan::supports(&graph, decl) {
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
                .filter(|_| decl.kind == "cargo_workspace")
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
        scope.classify_inputs(&graph)?;
        Ok((scope, graph))
    }

    // Both rules stage every direct source and every file from each dependency.
    // An auxiliary filegroup listing the same paths needs no independent action.
    // Compare workspace paths, never just identical bytes from unrelated files.
    fn classify_inputs(&mut self, graph: &TargetGraph) -> Result<(), String> {
        if self.unsupported.is_empty() {
            return Ok(());
        }
        let mut files = BTreeSet::new();
        let mut routed = BTreeSet::new();
        for step in &self.steps {
            let label = Label::parse(&step.target).map_err(|e| e.to_string())?;
            let actual = pipeline::test_label(graph, &label)?;
            let Some(decl) = graph.get(&actual.base()) else {
                continue;
            };
            if !matches!(decl.kind.as_str(), "command_test" | "genrule") {
                continue;
            }
            for path in decl.attrs.string_list_opt("srcs").unwrap_or_default() {
                files.insert(Path::new(actual.package()).join(path));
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
            if covered {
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
    warnings: Vec<Value>,
    products: crate::artifacts::Products,
    actions: BTreeMap<String, Action>,
    requested_by: BTreeMap<String, BTreeSet<Step>>,
    owners: HashMap<String, Label>,
    empty: Vec<Step>,
}

impl Demand {
    fn collect(
        &mut self,
        graph: &TargetGraph,
        steps: &BTreeSet<Step>,
        root: &Path,
        config: &Configuration,
        opts: &ExecOptions,
        exec: &anneal_exec::LocalExecutor,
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
            if let Some(cone) = query::incremental_cone(root, graph, &opts.incremental_targets)? {
                analyzer = analyzer.with_incremental_cone(cone);
            }
        }
        let mut groups: BTreeMap<Label, Vec<&Step>> = BTreeMap::new();
        for step in steps {
            let requested = Label::parse(&step.target).map_err(|e| e.to_string())?;
            groups
                .entry(pipeline::test_label(graph, &requested)?)
                .or_default()
                .push(step);
        }
        for (label, steps) in groups {
            let analyzed = analyzer.analyze(&label).map_err(|e| e.to_string())?;
            pipeline::collect_test_owners(&mut self.owners, &analyzed, &label);
            crate::python_inputs::python(
                root,
                graph,
                &label,
                analyzed.target_actions(&label).unwrap_or_default(),
                &mut self.warnings,
            );
            for step in steps {
                let actions = match step.kind {
                    Kind::Check => {
                        let group =
                            Label::parse(&format!("{label}[check]")).map_err(|e| e.to_string())?;
                        demanded_actions(&analyzed, &group, false)
                    }
                    Kind::Build => {
                        self.products.add(&analyzed, &label, step.target.clone());
                        demanded_actions(&analyzed, &label, false)
                    }
                    Kind::Test => {
                        // A normal test command demands default build outputs too.
                        // Verify assigns those to the build step, independently.
                        let terminals = analyzed
                            .target_actions(&label)
                            .into_iter()
                            .flatten()
                            .filter(|a| pipeline::is_test_action(a))
                            .map(|a| anneal_exec::Terminal {
                                action: a.name().to_owned(),
                                output: anneal_exec::TEST_RESULT_OUTPUT.to_owned(),
                            })
                            .collect::<Vec<_>>();
                        anneal_exec::demanded(
                            &analyzed.actions().cloned().collect::<Vec<_>>(),
                            &terminals,
                        )
                    }
                };
                if actions.is_empty() {
                    if step.kind == Kind::Check || label.subtarget().is_some() {
                        return Err(format!("no {:?} actions for {label}", step.kind));
                    }
                    self.empty.push(step.clone());
                }
                for action in actions {
                    let name = action.name().to_string();
                    self.requested_by
                        .entry(name.clone())
                        .or_default()
                        .insert(step.clone());
                    if let Some(existing) = self.actions.get(&name) {
                        if action_digest(existing) != action_digest(&action) {
                            return Err(format!("inconsistent verification actions for {name}"));
                        }
                    } else {
                        self.actions.insert(name, action);
                    }
                }
            }
        }
        Ok(())
    }
}

pub fn run(
    root: &Path,
    config: &Configuration,
    opts: &ExecOptions,
    request: Request,
) -> Result<i32, String> {
    let started = Instant::now();
    let with_native = matches!(&request, Request::Verify(s) if s.with_native);
    let checks = crate::native_checks::configured(root)?;
    if with_native && checks.is_empty() {
        return Err("no [[verify.native]] commands in anneal.toml. Discovery suggestions never run automatically".into());
    }
    if with_native && opts.require_enforced {
        return Err(
            "--with-native runs host commands and cannot be used with --require-enforced".into(),
        );
    }
    let (store, mut guard, mut exec) = pipeline::locked_exec(root, opts)?;
    // Native scripts can invoke Anneal themselves (e.g. setup or materialize).
    // Serialize combined runs separately, without holding the store during scripts.
    let _native_guard = if with_native {
        let file = std::fs::File::options()
            .create(true)
            .append(true)
            .open(store.local_root().join("native-checks.lock"))
            .map_err(|e| e.to_string())?;
        file.try_lock().map_err(|e| {
            format!("cannot start another native verification in this checkout: {e}")
        })?;
        Some(file)
    } else {
        None
    };
    let mut journal = Journal::read(store.local_root())?;
    let configuration = Digest::of(
        format!(
            "{config:?}/{:?}/{:?}/{}/{}/{}/{}/{}",
            opts.cargo_tests,
            opts.incremental_targets,
            opts.auto_cone,
            opts.host_toolchains,
            opts.require_enforced,
            opts.verify_macro_inputs,
            env!("CARGO_PKG_VERSION")
        )
        .as_bytes(),
    )
    .to_hex();
    let mut demand = Demand::default();
    let compare = matches!(&request,Request::Verify(s) if s.compare.is_some());
    if compare {
        journal.check_baseline(&configuration)?
    }
    journal.snapshot = crate::freshness::capture(root);
    let (scope, graph) = match request {
        Request::Retry => {
            let retry = journal.retry(&configuration)?;
            exec = exec.rerun_tests();
            let mut scope = Scope {
                mode: "retry",
                selection: "failed verification steps".into(),
                ..Scope::default()
            };
            for step in retry {
                scope.steps.insert(step);
            }
            let targets = scope
                .steps
                .iter()
                .map(|s| s.target.clone())
                .collect::<BTreeSet<_>>();
            for target in targets {
                let label = Label::parse(&target).map_err(|e| e.to_string())?;
                let graph =
                    load_closure(root, &label, &builtin_rules()).map_err(|e| e.to_string())?;
                let steps = scope
                    .steps
                    .iter()
                    .filter(|s| s.target == target)
                    .cloned()
                    .collect();
                demand.collect(&graph, &steps, root, config, opts, &exec)?;
                scope.targets.push(target);
            }
            if !demand.empty.is_empty() {
                return Err("a failed step no longer exists. Run anneal verify again".into());
            }
            (scope, None)
        }
        other => {
            let baseline = matches!(other, Request::Baseline);
            let sel = if let Request::Verify(sel) = other {
                sel
            } else {
                Selection {
                    full: true,
                    ..Default::default()
                }
            };
            let (mut scope, graph) = Scope::plan(root, &sel)?;
            if baseline {
                scope.mode = "baseline";
            }
            demand.collect(&graph, &scope.steps, root, config, opts, &exec)?;
            (scope, Some(graph))
        }
    };
    let actions: Vec<_> = demand.actions.into_values().collect();
    if actions.is_empty() && (with_native || !scope.targets.is_empty()) {
        return Err("no runnable verification actions for the selected targets".into());
    }
    let mut inputs = DigestHasher::new();
    for action in &actions {
        inputs.update(action_digest(action).as_bytes());
    }
    let frontend = started.elapsed();
    let results = exec.execute_graph(&actions).map_err(|e| e.to_string())?;
    if actions.iter().any(pipeline::is_test_action) {
        pipeline::record_tests(&exec, &demand.owners, &actions, &results, None)?;
    }
    let mut report = pipeline::results_report(&exec, &actions, &results, true);
    let mut warnings = demand.warnings;
    crate::freshness::unconsumed(
        journal.snapshot.as_ref(),
        &scope.changed,
        &actions,
        &mut warnings,
    );
    warnings.extend(demand.products.record(&store, &actions, &results));
    report["warnings"] = json!(warnings);
    let mut retry = BTreeSet::new();
    let mut blocked = HashMap::<&str, usize>::new();
    for result in &results {
        if let Some(cause) = result.skipped_dependency.as_deref() {
            *blocked.entry(cause).or_default() += 1;
        }
    }
    for (row, action) in report["actions"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .zip(&actions)
    {
        if row["code"] != "ok" {
            let steps = &demand.requested_by[action.name()];
            retry.extend(steps.iter().cloned());
            row["retry"] = json!(steps.iter().map(Step::argv).collect::<Vec<_>>());
            row["blocked_count"] = json!(blocked.get(action.name()).copied().unwrap_or_default());
        }
    }
    report["mode"] = json!(scope.mode);
    report["inputs"] = json!(inputs.finalize().to_hex());
    report["scope"] = json!(scope);
    report["empty_steps"] = json!(demand.empty);
    report["zero_case_actions"] = json!(report["actions"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["cases"]["total"] == 0)
        .map(|row| &row["action"])
        .collect::<Vec<_>>());
    report["complete"] = json!(
        !actions.is_empty()
            && scope.deferred.is_empty()
            && scope.mode != "retry"
            && demand.empty.is_empty()
            && blocked.is_empty()
            && scope.unsupported.is_empty()
    );
    if opts.verbose && !opts.json {
        pipeline::print_phase_timings(&exec.take_timings(), frontend)
    }
    use crate::native_checks::State;
    let managed_ok = report["ok"] == true;
    let run_host = with_native && managed_ok;
    let outcomes = if run_host {
        drop(exec);
        drop(guard);
        let outcomes = crate::native_checks::run(root, &checks)?;
        guard = store
            .lock()
            .map_err(|e| format!("reacquiring workspace lock: {e}"))?;
        // Keep any intervening journal entries, but bind this run to its
        // original snapshot so a generator cannot make an edit look current.
        let mut latest = Journal::read(store.local_root())?;
        latest.snapshot = journal.snapshot;
        journal = latest;
        outcomes
    } else {
        let state = if with_native {
            State::Blocked
        } else {
            State::Pending
        };
        checks.iter().map(|check| check.outcome(state)).collect()
    };
    if !outcomes.is_empty() {
        report["managed_ok"] = json!(managed_ok);
        report["native_checks"] = json!(outcomes);
        if outcomes
            .iter()
            .any(|o| matches!(o.status, State::Pending | State::Blocked))
        {
            report["complete"] = json!(false);
        }
        if outcomes.iter().any(|o| o.status == State::Failed) {
            report["ok"] = json!(false);
        }
    }
    if !actions.is_empty() {
        journal.record(
            store.local_root(),
            &mut report,
            configuration,
            retry.into_iter().collect(),
            compare,
            &outcomes,
        )?;
    }
    drop(guard);
    let mut native = if let Some(graph) = graph.as_ref().filter(|_| !scope.targets.is_empty()) {
        let packages: BTreeSet<std::path::PathBuf> = scope
            .targets
            .iter()
            .filter_map(|t| Label::parse(t).ok())
            .map(|l| std::path::PathBuf::from(l.package()))
            .collect();
        let partial_scope =
            if matches!(scope.mode, "full" | "baseline") || scope.selection == "//..." {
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
    } else {
        Vec::new()
    };
    if run_host {
        crate::native::exclude_executed(&mut native, &checks);
    }
    if !native.is_empty() {
        report["native"] = json!(native);
    }
    if opts.json {
        if let Some(rows) = report["actions"].as_array_mut() {
            for row in rows {
                for field in ["diagnostics", "failed_cases"] {
                    let items = row[field].as_array_mut().unwrap();
                    let mut truncated = items.len() > 32;
                    items.truncate(32);
                    for item in items {
                        if let Some(msg) = item["message"].as_str().filter(|s| s.len() > 1024) {
                            item["message"] = json!(&msg[..msg.floor_char_boundary(1024)]);
                            truncated = true;
                        }
                    }
                    if truncated {
                        row["truncated"] = json!(true);
                    }
                }
                if let Some(text) = row["message"].as_str().filter(|s| s.len() > 4096) {
                    row["message"] = json!(tail(text));
                    row["truncated"] = json!(true);
                }
            }
        }
        println!("{report}");
    } else {
        print(&scope, &report, &native, &outcomes, opts.verbose);
    }
    Ok(i32::from(report["ok"] != true))
}

fn tail(s: &str) -> &str {
    &s[s.ceil_char_boundary(s.len().saturating_sub(4096))..]
}

fn print(
    scope: &Scope,
    report: &Value,
    native: &[crate::native::Project],
    outcomes: &[crate::native_checks::Outcome],
    verbose: bool,
) {
    for warning in report["warnings"].as_array().unwrap() {
        println!("  warning: {}", warning["message"].as_str().unwrap());
    }
    for check in outcomes {
        println!("{}", check.print());
    }
    if !outcomes.is_empty()
        && outcomes
            .iter()
            .any(|o| o.status != crate::native_checks::State::Passed)
    {
        println!("Review [[verify.native]] in anneal.toml. Run anneal verify --with-native for full verification including host checks.");
    }
    if scope.targets.is_empty() {
        println!("No changes selected. No verification ran. Use anneal verify --full for the whole workspace.");
        return;
    }
    println!("{} verification ({})", scope.mode, scope.selection);
    for step in &scope.steps {
        println!("  {}  {}", step.argv()[1], step.target)
    }
    for row in report["actions"].as_array().unwrap() {
        let name = row["action"].as_str().unwrap();
        if let Some(n) = row["cases"]["total"].as_u64() {
            println!(
                "  {name}: {n} cases reported{}",
                if n == 0 { " (no cases discovered)" } else { "" }
            );
        }
        let comparison = row["comparison"].as_str().unwrap_or("");
        if row["code"] == "dependency_failed" {
            continue;
        }
        if row["code"] == "ok" {
            if comparison == "fixed" {
                println!("  fixed  {name}");
            }
            continue;
        }
        println!(
            "  FAIL  {name}  {comparison} ({} blocked)",
            row["blocked_count"]
        );
        if let Some(message) = row["message"].as_str() {
            println!("{}", if verbose { message } else { tail(message) });
        }
    }
    if let Some(names) = report["unverified_baseline_failures"].as_array() {
        for name in names.iter().filter_map(Value::as_str) {
            println!("  baseline failure not checked  {name}");
        }
    }
    for step in &scope.deferred {
        println!("  deferred  {} {}", step.argv()[1], step.target)
    }
    for name in &scope.unsupported {
        println!("  no independent verification  {name}")
    }
    for step in report["empty_steps"].as_array().unwrap() {
        println!("  no actions for {} {}", step["kind"], step["target"])
    }
    println!(
        "{}  {} executed, {} skipped, {} local hits, {} remote hits",
        if report["ok"] == true
            && outcomes
                .iter()
                .any(|o| o.status == crate::native_checks::State::Pending)
        {
            "managed checks passed, native checks pending"
        } else if report["ok"] == true {
            "passed"
        } else {
            "FAILED"
        },
        report["summary"]["executed"],
        report["summary"]["skipped"],
        report["summary"]["local_hits"],
        report["summary"]["remote_hits"]
    );
    if report["managed_ok"] == false || (outcomes.is_empty() && report["ok"] != true) {
        println!("Retry failed managed steps with anneal retry.")
    }
    crate::native::print_partial(native);
}
