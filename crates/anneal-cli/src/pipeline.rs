//! Build, run, and test execution pipelines (`build`, `run`, `test`, `test --base`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use anneal_action::Action;
use anneal_analysis::{ActionGraph, Analyzer};
use anneal_core::{Configuration, Digest, Label};
use anneal_exec::materialize::MaterializeStore;
use anneal_exec::{ActionResult, LocalExecutor, PhaseTimings};
use anneal_loader::{load_closure_cached, load_workspace_cached, TargetGraph};
use anneal_rules::{builtin_rules, ArtifactSource, RuleRegistry};
use anneal_store::Store;
use anneal_test::{parse_libtest, parse_tap_or_node, TestCase, TestOutcome};

use crate::cache::format_bytes;
use crate::config::{open_workspace_store, ExecOptions};
use crate::query::{change_set, incremental_cone, is_target_pattern};

/// The analyzed pipeline, ready to execute, holding the workspace lock until dropped.
pub struct Pipeline {
    pub label: Label,
    /// When `label` is an `alias`, the underlying `actual` target label.
    pub alias_actual: Option<Label>,
    pub graph: ActionGraph,
    warnings: Vec<serde_json::Value>,
    pub actions: Vec<Action>,
    pub exec: LocalExecutor,
    _store: Store,
    _guard: anneal_store::WorkspaceGuard,
}

/// The locked execution setup shared by mutating commands.
pub(crate) fn locked_exec(
    root: &Path,
    opts: &ExecOptions,
) -> Result<(Store, anneal_store::WorkspaceGuard, LocalExecutor), String> {
    let store = open_workspace_store(root, opts.store_dir.as_deref())?;
    if opts.auto_maintenance {
        crate::maintenance::maybe_maintain(&store, &opts.maintenance);
    }
    let guard = store
        .lock()
        .map_err(|e| format!("acquiring workspace lock: {e}"))?;
    let mut exec = LocalExecutor::with_store_guard(store.clone(), guard.clone());
    if opts.test.write_timings.is_some() || opts.verbose {
        exec = exec.record_timings();
    }
    if let Some(j) = opts.machine_jobs {
        exec = exec.machine_jobs(j);
    }
    if let Some(j) = opts.jobs {
        exec = exec.jobs(j);
    }
    exec = exec
        .execution_policy(opts.execution_policy.clone())
        .recheck_cache(opts.recheck_cache)
        .admission(opts.admission)
        .require_enforced(opts.require_enforced)
        .verify_macro_inputs(opts.verify_macro_inputs);
    if let Some(remote) = &opts.remote_cache {
        exec = exec.with_remote_cache(remote.clone());
    }
    Ok((store, guard, exec))
}

/// Parse the label, acquire the workspace lock, load the closure, and analyze.
pub fn analyze_target(
    target: &str,
    config: &Configuration,
    root: &Path,
    opts: &ExecOptions,
) -> Result<Pipeline, String> {
    analyze_single(target, config, root, opts, false, root)
}

/// Aliases forward providers but do not own test actions. Pass the selector
/// through before analysis so the actual rule can specialize its test action.
/// Alias interpretation is shared with discovery and planning via
/// [`anneal_query::interpret::resolve`]; an undeclared label passes through.
pub(crate) fn test_label(graph: &TargetGraph, requested: &Label) -> Result<Label, String> {
    use anneal_query::interpret::{resolve, AliasError};
    match resolve(graph, requested) {
        Ok(resolved) => Ok(resolved.label),
        Err(AliasError::Missing { label }) => Ok(label),
        Err(AliasError::Cycle { alias }) => Err(format!("dependency cycle detected at `{alias}`")),
        Err(e @ (AliasError::NoActual { .. } | AliasError::ConflictingSubtarget { .. })) => {
            Err(e.to_string())
        }
    }
}

pub(crate) fn analyze_single(
    target: &str,
    config: &Configuration,
    root: &Path,
    opts: &ExecOptions,
    for_test: bool,
    changes_root: &Path,
) -> Result<Pipeline, String> {
    let label = Label::parse(target).map_err(|e| format!("invalid target {target:?}: {e}"))?;
    let registry = builtin_rules();
    let (store, guard, exec) = locked_exec(root, opts)?;
    let graph = load_closure_cached(root, &label, &registry, &load_cache(&store))
        .map_err(|e| e.to_string())?;
    let materialized = materialized_paths(&store, root)?;
    let analyzer = configured_analyzer(
        &graph,
        &registry,
        config,
        root,
        &exec,
        materialized,
        opts,
        changes_root,
    )?;
    let label = if for_test {
        test_label(&graph, &label)?
    } else {
        label
    };
    let alias_actual = graph
        .get(&label.base())
        .filter(|d| d.kind == "alias")
        .and_then(|d| d.deps.first().cloned());
    let analyzed = analyzer.analyze(&label).map_err(|e| e.to_string())?;
    let actions: Vec<Action> = analyzed.actions().cloned().collect();
    let mut warnings = vec![];
    if for_test {
        crate::python_inputs::python(
            root,
            &graph,
            &label,
            analyzed.target_actions(&label).unwrap_or_default(),
            &mut warnings,
        );
    }
    Ok(Pipeline {
        warnings,
        label,
        alias_actual,
        graph: analyzed,
        actions,
        exec,
        _store: store,
        _guard: guard,
    })
}

fn demanded_for(pipeline: &Pipeline, include_tests: bool) -> (Vec<Action>, usize) {
    let demanded =
        anneal_analysis::demanded_actions(&pipeline.graph, &pipeline.label, include_tests);
    let pruned = pipeline.actions.len().saturating_sub(demanded.len());
    (demanded, pruned)
}

fn load_cache(store: &Store) -> PathBuf {
    store.local_root().join("load-cache")
}

fn load_workspace(
    root: &Path,
    registry: &RuleRegistry,
    store: &Store,
) -> Result<TargetGraph, String> {
    load_workspace_cached(root, registry, &load_cache(store)).map_err(|e| e.to_string())
}

fn materialized_paths(store: &Store, root: &Path) -> Result<BTreeSet<PathBuf>, String> {
    Ok(MaterializeStore::open(store.local_root(), root)
        .map_err(|e| format!("reading materialize manifest: {e}"))?
        .paths())
}

/// An analyzer configured from `opts`, restricted to the incremental cone of
/// changes under `changes_root` when automatic exec mode is enabled.
#[allow(clippy::too_many_arguments)]
fn configured_analyzer<'a>(
    graph: &'a TargetGraph,
    registry: &'a RuleRegistry,
    config: &'a Configuration,
    root: &'a Path,
    exec: &'a LocalExecutor,
    materialized: BTreeSet<PathBuf>,
    opts: &ExecOptions,
    changes_root: &Path,
) -> Result<Analyzer<'a>, String> {
    let analyzer = Analyzer::new(graph, registry, config, root, exec.cas())
        .with_executor(exec)
        .with_materialized_paths(materialized)
        .with_cargo_tests(opts.cargo_tests)
        .with_host_toolchains(opts.host_toolchains);
    if !opts.auto_cone {
        return Ok(analyzer);
    }
    let Some(cone) = incremental_cone(changes_root, graph, &opts.incremental_targets)? else {
        return Ok(analyzer);
    };
    if !opts.json {
        println!(
            "exec mode: {} incremental / {} hermetic target(s)",
            cone.len(),
            graph.len().saturating_sub(cone.len())
        );
    }
    Ok(analyzer.with_incremental_cone(cone))
}

/// Execute `actions` with progress output, collapsing repetitive cached work.
fn execute(
    exec: &LocalExecutor,
    actions: &[Action],
    opts: &ExecOptions,
) -> Result<Vec<ActionResult>, String> {
    let observer = ProgressObserver::new(opts.verbose, opts.json);
    let results = exec
        .execute_graph_observed(actions, &|action, result| observer.observe(action, result))
        .map_err(|e| e.to_string())?;
    observer.flush();
    Ok(results)
}

/// Independent actions overlap, so their durations need not sum to wall time.
pub(crate) fn print_phase_timings(timings: &[PhaseTimings], frontend: std::time::Duration) {
    println!("timing  load and analyze {frontend:.2?}");
    for t in timings {
        println!(
            "timing  {}  total {:.2?}  materialize {:.2?}  restore {:.2?}  run {:.2?}  capture {:.2?}  save {:.2?}  teardown {:.2?}",
            t.action, t.total, t.materialize, t.restore, t.run, t.capture, t.save, t.teardown
        );
        if let Some(status) = t.test_compile {
            println!("        Cargo test state: {status}");
            if let Some(reason) = t.test_fallback {
                println!("        Cargo test fallback: {reason}");
            }
            if t.direct_test {
                println!("        Cargo test launch: direct");
            }
            println!(
                "        Cargo compile {:.2?}  checkpoint {:.2?}  Cargo test {:.2?}",
                t.cargo_compile,
                t.run.saturating_sub(t.cargo_compile + t.cargo_test),
                t.cargo_test
            );
        }
    }
}

/// Analyze and execute a target (or target pattern like `//...`, `//pkg/...`, `//pkg:all`).
pub fn build(
    target: &str,
    out: Option<&Path>,
    config: &Configuration,
    root: &Path,
    opts: &ExecOptions,
) -> Result<i32, String> {
    if is_target_pattern(target) {
        if out.is_some() {
            return Err("--out requires a single target".into());
        }
        if opts.explain {
            return Err("--explain requires a single target".into());
        }
        return build_pattern(target, config, root, opts, false);
    }
    let started = Instant::now();
    let pipeline = analyze_target(target, config, root, opts)?;
    let (actions, pruned) = demanded_for(&pipeline, /*include_tests*/ false);
    let frontend = started.elapsed();
    let results = execute(&pipeline.exec, &actions, opts)?;
    if results.iter().all(ActionResult::success) {
        if let Some(dest) = out {
            export_file(&pipeline, &actions, &results, dest)?;
            if !opts.json {
                println!("Wrote {}", dest.display());
            }
        }
        let mut products = crate::artifacts::Products::default();
        products.add(&pipeline.graph, &pipeline.label, pipeline.label.to_string());
        let _ = products.record(pipeline.exec.store(), &actions, &results);
        crate::explain::record(&pipeline.exec, target, &actions, &results, opts.explain);
    }
    if opts.json {
        return Ok(json_results(
            root,
            &pipeline.exec,
            &actions,
            &results,
            false,
            &[],
            &[],
        ));
    }
    if opts.verbose {
        print_phase_timings(&pipeline.exec.take_timings(), frontend);
    }

    let (failed, skipped) = failure_counts(&results);
    let elapsed = started.elapsed().as_secs_f64();
    let cached = print_cache_telemetry(&pipeline.exec, &results);
    let executed = results.len().saturating_sub(cached + skipped);
    let total = pipeline.actions.len();
    if failed > 0 || skipped > 0 {
        eprintln!(
            "build FAILED — {failed}/{} action(s) failed ({skipped} skipped) in {elapsed:.2}s",
            actions.len()
        );
        Ok(1)
    } else {
        println!(
            "build ok — {}/{} action(s) demanded ({executed} executed, {cached} cached, {pruned} pruned) in {elapsed:.2}s",
            actions.len(),
            total
        );
        Ok(0)
    }
}

// Copy into an independent file while the store lock is held. Never expose
// a writable link into the CAS or replace an existing checkout path.
fn export_file(
    pipeline: &Pipeline,
    actions: &[Action],
    results: &[ActionResult],
    dest: &Path,
) -> Result<(), String> {
    let files = pipeline
        .graph
        .providers_for(&pipeline.label)
        .and_then(|p| p.files)
        .map(|f| f.files)
        .unwrap_or_default();
    let [artifact] = files.as_slice() else {
        return Err(format!("--out requires one generated file, {} exports {} outputs. Select a single output group.", pipeline.label,files.len()));
    };
    let ArtifactSource::Output { action, name } = &artifact.source else {
        return Err("--out requires a generated output".into());
    };
    if artifact.kind == anneal_action::ArtifactKind::Tree {
        return Err("--out requires a file or executable".into());
    }
    let digest = actions
        .iter()
        .zip(results)
        .find(|(a, _)| a.name() == action)
        .and_then(|(_, r)| r.outputs.get(name))
        .ok_or_else(|| format!("missing output {name} from {action}"))?;
    pipeline
        .exec
        .cas()
        .export_into(
            digest,
            dest,
            artifact.kind == anneal_action::ArtifactKind::Executable,
        )
        .map_err(|e| {
            format!(
                "exporting {} to {}: {e}",
                artifact.path.display(),
                dest.display()
            )
        })
}

fn validate_target_pattern(pattern: &str) -> Result<&str, String> {
    let Some(rest) = pattern.strip_prefix("//") else {
        return Err(format!("target pattern must start with `//`: {pattern:?}"));
    };
    if rest == "..." || rest.ends_with("/...") || rest.ends_with(":all") || rest.ends_with(":*") {
        Ok(rest)
    } else {
        Err(format!("unsupported target pattern {pattern:?}"))
    }
}

fn select_pattern_labels(graph: &TargetGraph, pattern: &str) -> Result<Vec<Label>, String> {
    let rest = validate_target_pattern(pattern)?;
    let mut matched: Vec<Label> = if rest == "..." {
        graph.targets().map(|t| t.label.clone()).collect()
    } else if let Some(prefix) = rest.strip_suffix("/...") {
        let prefix_slash = format!("{prefix}/");
        graph
            .targets()
            .filter(|t| {
                let pkg = t.label.package();
                pkg == prefix || pkg.starts_with(&prefix_slash)
            })
            .map(|t| t.label.clone())
            .collect()
    } else if let Some(pkg) = rest
        .strip_suffix(":all")
        .or_else(|| rest.strip_suffix(":*"))
    {
        graph
            .targets()
            .filter(|t| t.label.package() == pkg)
            .map(|t| t.label.clone())
            .collect()
    } else {
        return Err(format!("unsupported target pattern {pattern:?}"));
    };
    matched.sort();
    matched.dedup();
    if matched.is_empty() {
        return Err(format!("target pattern {pattern:?} matched no targets"));
    }
    Ok(matched)
}

fn build_pattern(
    pattern: &str,
    config: &Configuration,
    root: &Path,
    opts: &ExecOptions,
    check: bool,
) -> Result<i32, String> {
    let started = Instant::now();
    validate_target_pattern(pattern)?;
    let registry = builtin_rules();
    let (store, _guard, exec) = locked_exec(root, opts)?;
    let graph = load_workspace(root, &registry, &store)?;
    let labels = select_pattern_labels(&graph, pattern)?;
    let materialized = materialized_paths(&store, root)?;
    let analyzer = configured_analyzer(
        &graph,
        &registry,
        config,
        root,
        &exec,
        materialized,
        opts,
        root,
    )?;

    let analyzed = analyzer.analyze_many(&labels).map_err(|e| e.to_string())?;
    let mut products = crate::artifacts::Products::default();
    let mut requested_labels: Vec<Label> = Vec::with_capacity(labels.len());
    let mut selected = 0;
    for label in &labels {
        let requested = if check {
            if !analyzed
                .providers(label)
                .is_some_and(|p| p.groups.contains_key("check"))
            {
                continue;
            }
            Label::parse(&format!("{label}[check]")).map_err(|e| e.to_string())?
        } else {
            products.add(&analyzed, label, label.to_string());
            label.clone()
        };
        selected += 1;
        requested_labels.push(requested);
    }
    let requests: Vec<(&Label, bool)> = requested_labels.iter().map(|l| (l, false)).collect();
    let mut by_name: BTreeMap<String, Action> = BTreeMap::new();
    for action in anneal_analysis::demanded_actions_many(&analyzed, &requests) {
        by_name.entry(action.name().to_owned()).or_insert(action);
    }
    if check && (selected == 0 || by_name.is_empty()) {
        return Err(format!("no check actions for {pattern}"));
    }
    let actions: Vec<Action> = by_name.into_values().collect();
    let frontend = started.elapsed();
    let results = execute(&exec, &actions, opts)?;
    products.record(&store, &actions, &results);
    if opts.json {
        return Ok(json_results(
            root,
            &exec,
            &actions,
            &results,
            false,
            &[],
            &[],
        ));
    }
    if opts.verbose {
        print_phase_timings(&exec.take_timings(), frontend);
    }

    let (failed, skipped) = failure_counts(&results);
    let elapsed = started.elapsed().as_secs_f64();
    let cached = print_cache_telemetry(&exec, &results);
    let executed = results.len().saturating_sub(cached + skipped);
    if failed > 0 || skipped > 0 {
        eprintln!(
            "build FAILED — {failed}/{} action(s) failed ({skipped} skipped, {cached} cached) across {} target(s) in {elapsed:.2}s",
            actions.len(),
            selected
        );
        Ok(1)
    } else {
        println!(
            "build ok — {} action(s) across {} target(s) ({executed} executed, {cached} cached) in {elapsed:.2}s",
            actions.len(),
            selected
        );
        Ok(0)
    }
}

/// Build a target, stage its selected executable output, release the workspace
/// lock, and run the binary with forwarded arguments and inherited stdio.
pub fn run_target(
    target: &str,
    bin: Option<&str>,
    args: &[String],
    config: &Configuration,
    root: &Path,
    opts: &ExecOptions,
) -> Result<i32, String> {
    let pipeline = analyze_target(target, config, root, opts)?;
    let (actions, _pruned) = demanded_for(&pipeline, /*include_tests*/ false);
    let results = execute(&pipeline.exec, &actions, opts)?;

    let (failed, skipped) = failure_counts(&results);
    if failed > 0 || skipped > 0 {
        eprintln!(
            "run FAILED — {failed}/{} action(s) failed ({skipped} skipped)",
            actions.len()
        );
        return Ok(1);
    }

    let result_by_action: HashMap<&str, &ActionResult> =
        actions.iter().map(|a| a.name()).zip(&results).collect();

    let mut candidates: Vec<(String, PathBuf, Digest)> = Vec::new();
    for artifact in pipeline
        .graph
        .providers_for(&pipeline.label)
        .into_iter()
        .flat_map(|p| p.files.into_iter().flat_map(|f| f.files.into_iter()))
    {
        if !matches!(
            artifact.kind,
            anneal_action::ArtifactKind::File | anneal_action::ArtifactKind::Executable
        ) {
            continue;
        }
        let ArtifactSource::Output { action, name } = &artifact.source else {
            continue;
        };
        let Some(res) = result_by_action.get(action.as_str()) else {
            continue;
        };
        let Some(&digest) = res.outputs.get(name) else {
            continue;
        };
        let file_name = artifact
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| name.clone());
        let is_library = matches!(
            artifact.path.extension().and_then(|e| e.to_str()),
            Some("rlib" | "rmeta" | "d" | "a" | "so" | "dylib")
        );
        if bin.is_none() && is_library {
            continue;
        }
        candidates.push((file_name, artifact.path.clone(), digest));
    }

    let chosen = match bin {
        Some(wanted) => {
            let mut matched: Vec<_> = candidates
                .into_iter()
                .filter(|(fname, path, _)| {
                    fname == wanted || path.file_stem().and_then(|s| s.to_str()) == Some(wanted)
                })
                .collect();
            if matched.is_empty() {
                return Err(format!(
                    "{target} exports no output matching `--bin {wanted}`"
                ));
            }
            matched.remove(0)
        }
        None => {
            if candidates.is_empty() {
                return Err(format!(
                    "{target} exports no runnable executable output (build produced no binary)"
                ));
            }
            if candidates.len() > 1 {
                let names: Vec<&str> = candidates.iter().map(|(n, _, _)| n.as_str()).collect();
                return Err(format!(
                    "{target} exports multiple executables ({}); select one with `--bin <NAME>`",
                    names.join(", ")
                ));
            }
            candidates.remove(0)
        }
    };

    let (bin_name, _, digest) = chosen;
    let bytes = pipeline
        .exec
        .cas()
        .get(&digest)
        .map_err(|e| format!("reading binary blob {digest}: {e}"))?
        .ok_or_else(|| format!("binary blob {digest} missing from CAS"))?;
    let tmp_dir = pipeline.exec.store().local_root().join("tmp");
    std::fs::create_dir_all(&tmp_dir)
        .map_err(|e| format!("creating run temp dir `{}`: {e}", tmp_dir.display()))?;
    let run_path = tmp_dir.join(format!("run-{bin_name}-{}", std::process::id()));
    std::fs::write(&run_path, &bytes)
        .map_err(|e| format!("staging runnable binary `{}`: {e}", run_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&run_path, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("marking `{}` executable: {e}", run_path.display()))?;
    }

    // Release the workspace lock before executing the target binary.
    drop(pipeline);

    let status = std::process::Command::new(&run_path)
        .args(args)
        .status()
        .map_err(|e| {
            let _ = std::fs::remove_file(&run_path);
            format!("running `{bin_name}`: {e}")
        })?;
    let _ = std::fs::remove_file(&run_path);
    Ok(status.code().unwrap_or(1))
}

/// Build, then summarize the actions that produced a test result (`results.txt`).
pub fn test(
    target: &str,
    config: &Configuration,
    root: &Path,
    opts: &ExecOptions,
) -> Result<i32, String> {
    let started = Instant::now();
    if is_target_pattern(target) {
        validate_target_pattern(target)?;
        return test_targets(TestScope::Pattern(target), config, root, opts, started);
    }
    let pipeline = analyze_single(target, config, root, opts, true, root)?;
    let (actions, _) = demanded_for(&pipeline, /*include_tests*/ true);
    let mut actions = opts.test.select(actions)?;
    let pruned = pipeline.actions.len().saturating_sub(actions.len());
    let case = opts.test.case.as_deref();
    crate::test_options::apply_case(&mut actions, case)?;
    let frontend = started.elapsed();
    let results = execute(&pipeline.exec, &actions, opts)?;
    let mut owners = HashMap::new();
    collect_test_owners(&mut owners, &pipeline.graph, &pipeline.label);
    if let Some(code) = finish_tests(
        root,
        &pipeline.exec,
        &owners,
        &actions,
        &results,
        case,
        &pipeline.warnings,
        frontend,
        opts,
    )? {
        return Ok(code);
    }
    let (passed, failed, saw_test) = print_test_results(&pipeline.exec, &actions, &results, opts);

    let action_failures = results.iter().filter(|r| !r.success()).count();
    let cached = results.iter().filter(|r| r.cache_hit).count();
    let elapsed = started.elapsed().as_secs_f64();
    if !saw_test && action_failures == 0 {
        println!("no test targets found for {target}");
        return Ok(0);
    }
    println!(
        "tests: {passed} passed, {failed} failed ({}/{} action(s) demanded, {cached} cached, {pruned} pruned) in {elapsed:.2}s",
        actions.len(),
        pipeline.actions.len()
    );
    if failed > 0 || action_failures > 0 {
        Ok(1)
    } else {
        Ok(0)
    }
}

/// CI execute mode: test every target affected since HEAD diverged from `base`.
pub fn test_affected(
    base: &str,
    config: &Configuration,
    root: &Path,
    opts: &ExecOptions,
) -> Result<i32, String> {
    let started = Instant::now();
    let changes = change_set(Some(base), None, root)?;
    test_targets(TestScope::Affected(&changes), config, root, opts, started)
}

pub fn retry_failed(
    config: &Configuration,
    root: &Path,
    opts: &ExecOptions,
) -> Result<i32, String> {
    test_targets(TestScope::Retry, config, root, opts, Instant::now())
}

enum TestScope<'a> {
    Pattern(&'a str),
    Affected(&'a crate::query::ChangeSet),
    Retry,
}

fn test_targets(
    scope: TestScope<'_>,
    config: &Configuration,
    root: &Path,
    opts: &ExecOptions,
    frontend_started: Instant,
) -> Result<i32, String> {
    let (store, _guard, mut exec) = locked_exec(root, opts)?;
    let registry = builtin_rules();
    let mut case = opts.test.case.clone();
    let mut failed = None;
    let (graph, labels, scope_desc) = match scope {
        TestScope::Pattern(pattern) => {
            let graph = load_workspace(root, &registry, &store)?;
            let labels = select_pattern_labels(&graph, pattern)?;
            (Some(graph), labels, pattern)
        }
        TestScope::Affected(changes) => {
            let graph = load_workspace(root, &registry, &store)?;
            let (result, _) = changes.impact(root, &graph);
            let base = changes.description.as_str();
            if changes.files.is_empty() && result.targets.is_empty() {
                return empty_tests(opts, format!("no changes since {base}"));
            }
            crate::query::print_fallback(&result);
            if result.targets.is_empty() {
                return empty_tests(opts, format!("no affected targets since {base}"));
            }
            eprintln!("{} affected target(s) since {base}", result.targets.len());
            (Some(graph), result.targets, base)
        }
        TestScope::Retry => {
            let bytes = std::fs::read(store.local_root().join("last-tests.json")).map_err(|e| {
                format!("cannot read previous test run ({e}). Run anneal test <target> first.")
            })?;
            let saved = serde_json::from_slice::<LastTests>(&bytes)
                .map_err(|e| format!("invalid previous test record: {e}"))?;
            if saved.failed.is_empty() {
                if saved.build_failed {
                    return Err("the previous build failed without a retryable test. Run the original test selection again.".into());
                }
                return empty_tests(opts, "no previously failed tests".to_owned());
            }
            case = saved.case;
            let labels = saved
                .labels
                .iter()
                .map(|s| Label::parse(s).map_err(|e| e.to_string()))
                .collect::<Result<Vec<_>, _>>()?;
            failed = Some(saved.failed);
            exec = exec.rerun_tests();
            (None, labels, "previous failures")
        }
    };
    let materialized = materialized_paths(&store, root)?;
    let mut owners = HashMap::new();
    let mut by_name = BTreeMap::new();
    let mut warnings = vec![];
    let mut collect = |graph: &TargetGraph, labels: &[Label]| -> Result<(), String> {
        let analyzer = configured_analyzer(
            graph,
            &registry,
            config,
            root,
            &exec,
            materialized.clone(),
            opts,
            root,
        )?
        .with_shared_snapshot();
        let mut note = |analyzed: &ActionGraph, label: &Label| {
            crate::python_inputs::python(
                root,
                graph,
                label,
                analyzed.target_actions(label).unwrap_or_default(),
                &mut warnings,
            );
            collect_test_owners(&mut owners, analyzed, label);
        };
        let resolved: Vec<Label> = labels
            .iter()
            .map(|label| test_label(graph, label))
            .collect::<Result<_, _>>()?;
        let can_batch = {
            let mut seen_bases = HashSet::with_capacity(resolved.len());
            resolved
                .iter()
                .all(|label| label.subtarget().is_none() && seen_bases.insert(label.base()))
        };
        if can_batch && !resolved.is_empty() {
            let analyzed = analyzer
                .analyze_many(&resolved)
                .map_err(|e| e.to_string())?;
            let mut requests = Vec::with_capacity(resolved.len());
            for label in &resolved {
                note(&analyzed, label);
                requests.push((label, true));
            }
            for action in anneal_analysis::demanded_actions_many(&analyzed, &requests) {
                by_name.entry(action.name().to_owned()).or_insert(action);
            }
        } else {
            for label in resolved {
                let analyzed = analyzer.analyze(&label).map_err(|e| e.to_string())?;
                note(&analyzed, &label);
                for action in anneal_analysis::demanded_actions(&analyzed, &label, true) {
                    by_name.entry(action.name().to_owned()).or_insert(action);
                }
            }
        }
        Ok(())
    };
    if let Some(graph) = &graph {
        collect(graph, &labels)?;
    } else {
        // History is sorted by label. Load each failed package's closure once,
        // without parsing unrelated BUILD files during a retry.
        for group in labels.chunk_by(|a, b| a.package() == b.package()) {
            let graph = load_closure_cached(root, &group[0], &registry, &load_cache(&store))
                .map_err(|e| e.to_string())?;
            collect(&graph, group)?;
        }
    }
    let mut actions = if let Some(failed) = failed {
        let mut terminals = Vec::new();
        for name in failed {
            if !by_name.get(&name).is_some_and(is_test_action) {
                return Err(format!("previous test action {name:?} no longer exists. Run the original test selection again."));
            }
            terminals.push(anneal_exec::Terminal {
                action: name,
                output: anneal_exec::TEST_RESULT_OUTPUT.to_string(),
            });
        }
        let actions: Vec<_> = by_name.into_values().collect();
        anneal_exec::demanded(&actions, &terminals)
    } else {
        opts.test.select(by_name.into_values().collect())?
    };
    crate::test_options::apply_case(&mut actions, case.as_deref())?;
    let frontend = frontend_started.elapsed();
    if !opts.json {
        println!(
            "{} demanded action(s) across {} target(s) ({scope_desc})",
            actions.len(),
            labels.len()
        );
    }

    let started = Instant::now();
    let results = execute(&exec, &actions, opts)?;
    if let Some(code) = finish_tests(
        root,
        &exec,
        &owners,
        &actions,
        &results,
        case.as_deref(),
        &warnings,
        frontend,
        opts,
    )? {
        return Ok(code);
    }
    let (failed_actions, skipped) = failure_counts(&results);
    let cached = print_cache_telemetry(&exec, &results);
    let (passed, failed, saw_test) = print_test_results(&exec, &actions, &results, opts);
    let elapsed = started.elapsed().as_secs_f64();
    if !saw_test && failed_actions == 0 && skipped == 0 {
        println!(
            "tests: no test actions among the matched targets — {} action(s) executed as compile validation ({cached} cached) in {elapsed:.2}s",
            actions.len()
        );
        return Ok(0);
    }
    println!(
        "tests: {passed} passed, {failed} failed — {} target(s), {} action(s) ({cached} cached) in {elapsed:.2}s",
        labels.len(),
        actions.len()
    );
    if failed > 0 || failed_actions > 0 || skipped > 0 {
        Ok(1)
    } else {
        Ok(0)
    }
}

/// Observes action completion events, collapsing repetitive cached fixed-output
/// fetches and archive extractions unless `verbose` is enabled.
pub struct ProgressObserver {
    verbose: bool,
    quiet: bool,
    cached_fetches: AtomicUsize,
    cached_extractions: AtomicUsize,
}

impl ProgressObserver {
    pub fn new(verbose: bool, quiet: bool) -> Self {
        ProgressObserver {
            quiet,
            verbose,
            cached_fetches: AtomicUsize::new(0),
            cached_extractions: AtomicUsize::new(0),
        }
    }

    pub fn observe(&self, action: &Action, result: &ActionResult) {
        if self.quiet {
            return;
        }
        if !self.verbose && result.cache_hit && result.success() {
            if action.fetch_url().is_some() {
                self.cached_fetches.fetch_add(1, Ordering::Relaxed);
                return;
            }
            if action.is_local_extraction() {
                self.cached_extractions.fetch_add(1, Ordering::Relaxed);
                return;
            }
        }
        print_action_status(action, result);
    }

    pub fn flush(&self) {
        let n = self.cached_fetches.swap(0, Ordering::Relaxed);
        if n > 0 {
            println!("  CACHED  {n} fixed-output fetch action(s)");
        }
        let n = self.cached_extractions.swap(0, Ordering::Relaxed);
        if n > 0 {
            println!("  CACHED  {n} archive extraction(s)");
        }
    }
}

pub fn print_action_status(action: &Action, result: &ActionResult) {
    if let Some(root) = &result.skipped_dependency {
        println!("    skip  {} (dependency failed: {root})", action.name());
        return;
    }
    // A test action can produce a valid result file for a failing test.
    // Its verdict is printed below once the output has been read.
    if is_test_action(action) && result.success() && result.test_exit_code.is_some_and(|c| c != 0) {
        return;
    }
    let status = if result.remote_cache_hit {
        "REMOTE"
    } else if result.cache_hit {
        "CACHED"
    } else if is_test_action(action) && result.success() && result.test_exit_code.is_none() {
        "ran"
    } else if result.success() {
        "ok"
    } else {
        "FAIL"
    };
    println!("  {status:>6}  {}", action.name());
    if let Some(output) = &result.failure_output {
        for line in output.lines() {
            println!("          | {line}");
        }
    }
}

/// Print rustc and remote cache telemetry and return the cached action count.
fn print_cache_telemetry(exec: &LocalExecutor, results: &[ActionResult]) -> usize {
    let remote_hits = results.iter().filter(|r| r.remote_cache_hit).count();
    let local_hits = results
        .iter()
        .filter(|r| r.cache_hit && !r.remote_cache_hit)
        .count();
    let cached = local_hits + remote_hits;
    let rc = exec.rustc_cache_stats();
    if rc.shared_artifacts > 0 {
        println!(
            "rustc dedup: {} identical macro consumer artifact(s) shared after compilation",
            rc.shared_artifacts
        );
    }
    if rc.hits > 0 || rc.misses > 0 || rc.stores > 0 {
        let remote_note = if rc.remote_hits > 0 {
            format!(" ({} remote)", rc.remote_hits)
        } else {
            String::new()
        };
        let peers = if rc.peer_reuses > 0 {
            format!(", {} lookup(s) satisfied by peers", rc.peer_reuses)
        } else {
            String::new()
        };
        let cow_note = if rc.cow_clones > 0 {
            format!(", {} CoW clone(s)", rc.cow_clones)
        } else {
            String::new()
        };
        let private_note = if rc.reused_bytes > 0 || rc.shared_bytes > 0 {
            format!(
                ", {} shared, {} privately reused, {} copied",
                format_bytes(rc.shared_bytes),
                format_bytes(rc.reused_bytes),
                format_bytes(rc.copied_bytes)
            )
        } else {
            String::new()
        };
        println!(
            "rustc cache: {} crate hit(s){remote_note}, {} miss(es), {} stored{cow_note}{peers}{private_note}",
            rc.hits, rc.misses, rc.stores
        );
    }
    let Some(stats) = exec.remote_cache_stats() else {
        return cached;
    };
    println!(
        "remote cache: {remote_hits} remote hit(s), {local_hits} local hit(s), {} miss(es), {} upload(s) ({} down across {} blob(s), {} up across {} blob(s))",
        stats.action_misses,
        stats.action_uploads,
        format_bytes(stats.bytes_downloaded),
        stats.blob_downloads,
        format_bytes(stats.bytes_uploaded),
        stats.blob_uploads,
    );
    if stats.corrupt_local_blobs
        + stats.corrupt_remote_blobs
        + stats.local_blobs_repaired
        + stats.remote_blobs_repaired
        > 0
    {
        println!(
            "cache integrity: {} local and {} remote corrupt blobs, {} local and {} remote repairs",
            stats.corrupt_local_blobs,
            stats.corrupt_remote_blobs,
            stats.local_blobs_repaired,
            stats.remote_blobs_repaired
        );
    }
    if stats.evidence_verified + stats.evidence_rejected + stats.evidence_uploads > 0 {
        println!(
            "remote evidence: {} published, {} verified, {} rejected, {} validations imported",
            stats.evidence_uploads,
            stats.evidence_verified,
            stats.evidence_rejected,
            stats.validations_imported
        );
    }
    cached
}

pub fn failure_counts(results: &[ActionResult]) -> (usize, usize) {
    let skipped = results
        .iter()
        .filter(|r| r.skipped_dependency.is_some())
        .count();
    let failed = results.iter().filter(|r| !r.success()).count() - skipped;
    (failed, skipped)
}

pub(crate) fn read_test_result(
    exec: &LocalExecutor,
    result: &ActionResult,
) -> Option<(bool, String)> {
    if let Some(code) = result.test_exit_code {
        let text = result
            .outputs
            .get(anneal_exec::TEST_RESULT_OUTPUT)
            .and_then(|d| exec.cas().get(d).ok().flatten())
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default();
        return Some((code == 0, text));
    }
    let digest = result.outputs.get(anneal_exec::TEST_RESULT_OUTPUT)?;
    let bytes = exec.cas().get(digest).ok().flatten()?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    for line in text.lines() {
        if let Some(code) = line.strip_prefix("ANNEAL_TEST_EXIT=") {
            return Some((code.trim() == "0", text));
        }
    }
    None
}

/// Verify the selected case, record the run for retries and write timings,
/// then report JSON (returning its exit code) or text details.
#[allow(clippy::too_many_arguments)]
fn finish_tests(
    root: &Path,
    exec: &LocalExecutor,
    owners: &HashMap<String, Label>,
    actions: &[Action],
    results: &[ActionResult],
    case: Option<&str>,
    warnings: &[serde_json::Value],
    frontend: std::time::Duration,
    opts: &ExecOptions,
) -> Result<Option<i32>, String> {
    crate::test_options::verify_case(exec, actions, results, case)?;
    record_tests(exec, owners, actions, results, case)?;
    let timings = exec.take_timings();
    opts.test.write(&timings, actions)?;
    if opts.json {
        return Ok(Some(json_results(
            root,
            exec,
            actions,
            results,
            true,
            warnings,
            if opts.verbose { &timings } else { &[] },
        )));
    }
    print_warnings(warnings);
    if opts.verbose {
        print_phase_timings(&timings, frontend);
    }
    Ok(None)
}

/// Print each test verdict and return `(passed, failed, saw_test)`.
fn print_test_results(
    exec: &LocalExecutor,
    actions: &[Action],
    results: &[ActionResult],
    opts: &ExecOptions,
) -> (usize, usize, bool) {
    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut saw_test = false;
    for (action, result) in actions.iter().zip(results) {
        if let Some((ok, text)) = read_test_result(exec, result) {
            saw_test = true;
            crate::cases::print_counts(action.name(), &text);
            if ok {
                passed += 1;
            } else {
                failed += 1;
                print_test_failure(action.name(), &text, opts.verbose);
            }
        }
    }
    (passed, failed, saw_test)
}

fn print_test_failure(action_name: &str, text: &str, verbose: bool) {
    println!("  FAIL  {action_name}");
    let failed_cases = failed_cases(text);
    if !failed_cases.is_empty() {
        let max_cases = if verbose { failed_cases.len() } else { 10 };
        let max_lines = if verbose { usize::MAX } else { 12 };
        for case in failed_cases.iter().take(max_cases) {
            println!("        x {}", case.name);
            if let Some(msg) = &case.failure_message {
                let lines: Vec<&str> = msg.lines().collect();
                for line in lines.iter().take(max_lines) {
                    println!("          | {line}");
                }
                if lines.len() > max_lines {
                    println!(
                        "          | ... ({} more line(s); pass -v for full output)",
                        lines.len() - max_lines
                    );
                }
            }
        }
        if failed_cases.len() > max_cases {
            println!(
                "        ... and {} more failing test case(s) (pass -v to show all)",
                failed_cases.len() - max_cases
            );
        }
        return;
    }

    // Non-libtest runner (e.g. `command_test`, `pnpm_workspace`, or runner crash):
    // print a bounded tail of the captured output excluding the synthetic exit marker.
    let body_lines: Vec<&str> = text
        .lines()
        .filter(|l| !l.starts_with("ANNEAL_TEST_EXIT="))
        .collect();
    let limit = if verbose { body_lines.len() } else { 25 };
    let start = body_lines.len().saturating_sub(limit);
    if start > 0 {
        println!("          | ... ({start} earlier line(s) omitted; pass -v for full output)");
    }
    for line in &body_lines[start..] {
        println!("          | {line}");
    }
}

fn failed_cases(text: &str) -> Vec<TestCase> {
    let libtest_report = parse_libtest(text);
    let mut failed_cases: Vec<TestCase> = libtest_report
        .cases
        .into_iter()
        .filter(|c| c.outcome == TestOutcome::Failed)
        .collect();
    if failed_cases.is_empty() {
        let tap_report = parse_tap_or_node(text);
        failed_cases = tap_report
            .cases
            .into_iter()
            .filter(|c| c.outcome == TestOutcome::Failed)
            .collect();
    }

    if failed_cases.is_empty() {
        failed_cases = crate::cases::pytest_failures(text);
    }
    if failed_cases.is_empty() {
        return crate::cases::unittest_failures(text);
    }
    failed_cases
}

/// Select the explicit check group. Patterns skip targets without check groups
/// and fail if none match, so an empty CI check cannot silently pass.
pub fn check(
    target: &str,
    config: &Configuration,
    root: &Path,
    opts: &ExecOptions,
) -> Result<i32, String> {
    if is_target_pattern(target) {
        return build_pattern(target, config, root, opts, true);
    }
    let label = Label::parse(target).map_err(|e| e.to_string())?;
    if label.subtarget().is_some() {
        return Err("check requires a base target without a [group]".into());
    }
    build(&format!("{label}[check]"), None, config, root, opts)
}

fn location(text: &str) -> Option<serde_json::Value> {
    text.lines().find_map(|line| {
        let mut parts = line.trim().strip_prefix("--> ")?.rsplitn(3, ':');
        let column = parts.next()?.parse::<u32>().ok()?;
        let line = parts.next()?.parse::<u32>().ok()?;
        let file = parts.next()?;
        Some(serde_json::json!({"file":file,"line":line,"column":column}))
    })
}

/// Extract primary Rust diagnostic headers and spans from Cargo's text
/// output. Keep the raw message for tools with other diagnostic formats.
fn rust_diagnostics(text: &str) -> Vec<serde_json::Value> {
    let mut rows = Vec::new();
    let mut header = None;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("error") {
            header = rest.split_once(": ").and_then(|(tag, message)| {
                let code = if tag.is_empty() {
                    None
                } else {
                    Some(tag.strip_prefix('[')?.strip_suffix(']')?)
                };
                Some((code, message))
            });
        } else if line.starts_with("warning") {
            header = None;
        } else if let (Some((code, message)), Some(span)) = (header, location(line)) {
            rows.push(serde_json::json!({"code":code,"message":message,"location":span}));
            header = None;
        }
    }
    rows
}

fn print_warnings(warnings: &[serde_json::Value]) {
    for message in warnings.iter().filter_map(|w| w["message"].as_str()) {
        println!("  warning: {message}");
    }
}

fn json_results(
    root: &Path,
    exec: &LocalExecutor,
    actions: &[Action],
    results: &[ActionResult],
    tests: bool,
    warnings: &[serde_json::Value],
    timings: &[PhaseTimings],
) -> i32 {
    let mut report = results_report(root, exec, actions, results, tests);
    if tests {
        report["warnings"] = serde_json::json!(warnings);
    }
    if !timings.is_empty() {
        let by_action: BTreeMap<_, _> = timings
            .iter()
            .filter(|t| t.test_compile.is_some())
            .map(|t| (t.action.as_str(), t))
            .collect();
        for row in report["actions"].as_array_mut().unwrap() {
            if let Some(t) = row["action"].as_str().and_then(|name| by_action.get(name)) {
                row["cargo_test"] = serde_json::json!({
                    "state": t.test_compile,
                    "direct": t.direct_test,
                    "materialize_ms": t.materialize.as_millis(),
                    "compile_ms": t.cargo_compile.as_millis(),
                    "checkpoint_ms": t.run.saturating_sub(t.cargo_compile + t.cargo_test).as_millis(),
                    "test_ms": t.cargo_test.as_millis(),
                    "teardown_ms": t.teardown.as_millis(),
                    "total_ms": t.total.as_millis(),
                });
                if let Some(reason) = t.test_fallback {
                    row["cargo_test"]["fallback"] = reason.into();
                }
            }
        }
    }
    println!("{report}");
    i32::from(report["ok"] != true)
}

/// The outcome class of one reported action. Verification refines a passing
/// test row when its suite cannot satisfy the configured evidence policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RowCode {
    Ok,
    DependencyFailed,
    ActionFailed,
    TestFailed,
    MissingVerdict,
    EmptyRequiredSuite,
    InsufficientTestCases,
}

impl RowCode {
    /// The serialized code, as persisted in history and receipts.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::DependencyFailed => "dependency_failed",
            Self::ActionFailed => "action_failed",
            Self::TestFailed => "test_failed",
            Self::MissingVerdict => "missing_verdict",
            Self::EmptyRequiredSuite => "empty_required_suite",
            Self::InsufficientTestCases => "insufficient_test_cases",
        }
    }

    /// A failure of the action itself, not one inherited from a dependency.
    pub(crate) fn failed(self) -> bool {
        !matches!(self, Self::Ok | Self::DependencyFailed)
    }
}

/// One failed test case of a row.
#[derive(serde::Serialize)]
pub(crate) struct FailedCase {
    pub name: String,
    pub message: Option<String>,
}

/// One row of a results report, in the stable v1 JSON shape.
#[derive(serde::Serialize)]
pub(crate) struct ActionRow {
    pub action: String,
    pub code: RowCode,
    pub cache: &'static str,
    pub exit: i32,
    pub test_exit: Option<i32>,
    pub message: Option<String>,
    pub location: Option<serde_json::Value>,
    pub failed_cases: Vec<FailedCase>,
    pub cases: Option<crate::cases::Counts>,
    pub diagnostics: Vec<serde_json::Value>,
}

impl ActionRow {
    fn new(
        root: &Path,
        exec: &LocalExecutor,
        action: &Action,
        result: &ActionResult,
        tests: bool,
    ) -> Self {
        let test = tests.then(|| read_test_result(exec, result)).flatten();
        let mut failed = Vec::new();
        let (code, message) = if let Some(dependency) = &result.skipped_dependency {
            (RowCode::DependencyFailed, Some(dependency.as_str()))
        } else if !result.success() {
            (RowCode::ActionFailed, result.failure_output.as_deref())
        } else if let Some((false, text)) = &test {
            failed = failed_cases(text)
                .into_iter()
                .map(|case| FailedCase {
                    name: case.name,
                    message: case.failure_message,
                })
                .collect();
            (RowCode::TestFailed, Some(text.as_str()))
        } else if tests && is_test_action(action) && test.is_none() {
            (
                RowCode::MissingVerdict,
                Some("test produced no readable verdict"),
            )
        } else {
            (RowCode::Ok, None)
        };
        let diagnostics = match message {
            Some(text) if code != RowCode::DependencyFailed => {
                action_diagnostics(root, action, result, text)
            }
            _ => Vec::new(),
        };
        let location = diagnostics
            .iter()
            .find(|d| d["location"].is_object())
            .map(|d| d["location"].clone())
            .or_else(|| message.and_then(location));
        Self {
            action: action.name().to_owned(),
            code,
            cache: if result.remote_cache_hit {
                "remote"
            } else if result.cache_hit {
                "local"
            } else {
                "none"
            },
            exit: result.exit_code,
            test_exit: result.test_exit_code,
            message: message.map(str::to_owned),
            location,
            failed_cases: failed,
            cases: test
                .as_ref()
                .and_then(|(_, text)| crate::cases::counts(text)),
            diagnostics,
        }
    }

    pub(crate) fn ok(&self) -> bool {
        self.code == RowCode::Ok
    }
}

fn action_diagnostics(
    root: &Path,
    action: &Action,
    result: &ActionResult,
    text: &str,
) -> Vec<serde_json::Value> {
    let label = action
        .name()
        .split_whitespace()
        .find_map(|s| Label::parse(s).ok());
    let package = label.as_ref().map_or("", Label::package);
    let mut diagnostics = Vec::new();
    if action.toolchains().contains_key("rust") {
        diagnostics = rust_diagnostics(text);
        for diagnostic in &mut diagnostics {
            if let Some(file) = diagnostic["location"]["file"].as_str().filter(|f| {
                Path::new(f)
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_)))
            }) {
                diagnostic["location"]["workspace_file"] =
                    serde_json::json!(Path::new(package).join(file));
            }
        }
    }
    diagnostics.extend(crate::diagnostics::parse(text, package));
    let sandbox = crate::diagnostics::sandbox_findings(
        text,
        action,
        package,
        Some(root),
        result.test_exit_code.or(Some(result.exit_code)),
    );
    diagnostics.splice(0..0, sandbox);
    diagnostics.truncate(32);
    diagnostics
}

/// Reported rows, in action order.
pub(crate) fn action_rows(
    root: &Path,
    exec: &LocalExecutor,
    actions: &[Action],
    results: &[ActionResult],
    tests: bool,
) -> Vec<ActionRow> {
    actions
        .iter()
        .zip(results)
        .map(|(action, result)| ActionRow::new(root, exec, action, result, tests))
        .collect()
}

#[derive(Clone, Copy, Debug, Default, serde::Serialize)]
pub(crate) struct Summary {
    pub local_hits: usize,
    pub remote_hits: usize,
    pub executed: usize,
    pub skipped: usize,
}

impl Summary {
    pub(crate) fn of(results: &[ActionResult]) -> Self {
        Self {
            local_hits: results
                .iter()
                .filter(|r| r.cache_hit && !r.remote_cache_hit)
                .count(),
            remote_hits: results.iter().filter(|r| r.remote_cache_hit).count(),
            executed: results
                .iter()
                .filter(|r| !r.cache_hit && r.skipped_dependency.is_none())
                .count(),
            skipped: results
                .iter()
                .filter(|r| r.skipped_dependency.is_some())
                .count(),
        }
    }
}

/// Execution fields of a v1 results report, beside its verdict and rows.
pub(crate) fn execution_fields(
    exec: &LocalExecutor,
    results: &[ActionResult],
) -> serde_json::Map<String, serde_json::Value> {
    use serde_json::json;
    let rc = exec.rustc_cache_stats();
    let admission = exec.admission_policy();
    let serde_json::Value::Object(fields) = json!({
        "version": 1,
        "execution_policy": exec.policy().name(),
        "cache_admission": {
            "local_assurance": admission.local.as_str(),
            "remote_assurance": admission.remote.as_str(),
            "sample_percent": admission.sample_percent,
            "quarantine_family": admission.quarantine_family,
        },
        "summary": Summary::of(results),
        "remote": exec.remote_cache_stats().map(|s| json!({
            "misses":s.action_misses, "uploads":s.action_uploads,
            "bytes_downloaded":s.bytes_downloaded, "bytes_uploaded":s.bytes_uploaded,
            "downloads":s.action_hits, "errors":s.errors,
            "blob_downloads":s.blob_downloads, "blob_uploads":s.blob_uploads,
            "local_blobs_verified":s.local_blobs_verified,
            "local_blobs_repaired":s.local_blobs_repaired,
            "remote_blobs_repaired":s.remote_blobs_repaired,
            "corrupt_local_blobs":s.corrupt_local_blobs,
            "corrupt_remote_blobs":s.corrupt_remote_blobs,
            "evidence_uploads":s.evidence_uploads,
            "evidence_verified":s.evidence_verified,
            "evidence_rejected":s.evidence_rejected,
            "validations_imported":s.validations_imported,
        })),
        "rustc": {
            "hits": rc.hits, "vendor_test_hits": rc.vendor_test_hits,
            "workspace_test_hits": rc.workspace_test_hits, "remote_hits": rc.remote_hits, "misses": rc.misses, "stores": rc.stores,
            "shared_bytes":rc.shared_bytes, "copied_bytes":rc.copied_bytes, "reused_bytes":rc.reused_bytes,
            "peer_reuses": rc.peer_reuses, "shared_artifacts": rc.shared_artifacts,
        },
    }) else {
        unreachable!("execution fields are an object")
    };
    fields
}

fn results_report(
    root: &Path,
    exec: &LocalExecutor,
    actions: &[Action],
    results: &[ActionResult],
    tests: bool,
) -> serde_json::Value {
    let rows = action_rows(root, exec, actions, results, tests);
    let mut report = execution_fields(exec, results);
    report.insert("ok".into(), rows.iter().all(ActionRow::ok).into());
    report.insert("actions".into(), serde_json::json!(rows));
    serde_json::Value::Object(report)
}

#[derive(serde::Deserialize, serde::Serialize)]
struct LastTests {
    #[serde(default)]
    case: Option<String>,
    /// Sorted unique owners of failed or blocked tests, including selectors.
    labels: Vec<String>,
    failed: Vec<String>,
    #[serde(default)]
    build_failed: bool,
}

pub(crate) fn is_test_action(action: &Action) -> bool {
    action.is_test()
        || action
            .outputs()
            .contains_key(anneal_exec::TEST_RESULT_OUTPUT)
}

/// Use the rule that emitted each action, even when reached through another
/// target. Only the requested root can have selector-specific test actions.
pub(crate) fn collect_test_owners(
    owners: &mut HashMap<String, Label>,
    graph: &ActionGraph,
    root: &Label,
) {
    let base = root.base();
    for label in graph.order() {
        let owner = if label == &base { root } else { label };
        for action in graph
            .target_actions(label)
            .into_iter()
            .flatten()
            .filter(|a| is_test_action(a))
        {
            owners.insert(action.name().to_owned(), owner.clone());
        }
    }
}

pub(crate) fn record_tests(
    exec: &LocalExecutor,
    owners: &HashMap<String, Label>,
    actions: &[Action],
    results: &[ActionResult],
    case: Option<&str>,
) -> Result<(), String> {
    if actions.is_empty() {
        return Ok(());
    }
    let path = exec.store().local_root().join("last-tests.json");
    let failed: Vec<String> = actions
        .iter()
        .zip(results)
        .filter(|(a, r)| {
            is_test_action(a)
                && (!r.success()
                    || r.test_exit_code.is_some_and(|code| code != 0)
                    || (r.test_exit_code.is_none()
                        && matches!(read_test_result(exec, r), Some((false, _)))))
        })
        .map(|(a, _)| a.name().to_owned())
        .collect();
    let record = LastTests {
        case: case.map(str::to_owned),
        labels: failed
            .iter()
            .map(|name| &owners[name])
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(ToString::to_string)
            .collect(),
        failed,
        build_failed: results.iter().any(|r| !r.success()),
    };
    let previous = std::fs::read(&path).ok();
    crate::history::save(&path, previous.as_deref(), &record)
        .map_err(|e| format!("saving last test selection: {e}"))
}

fn empty_tests(opts: &ExecOptions, message: String) -> Result<i32, String> {
    opts.test.select(Vec::new())?;
    opts.test.write(&[], &[])?;
    if opts.json {
        println!(
            "{}",
            serde_json::json!({"version":1, "ok":true,"actions":[], "message":message,
                "summary":{"local_hits":0,"remote_hits":0,"executed":0,"skipped":0}})
        );
    } else {
        println!("{message}");
    }
    Ok(0)
}
