//! Build, run, and test execution pipelines (`build`, `run`, `test`, `test --base`).

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use anneal_action::Action;
use anneal_analysis::{ActionGraph, Analyzer};
use anneal_core::{Configuration, Digest, Label};
use anneal_exec::materialize::MaterializeStore;
use anneal_exec::{ActionResult, LocalExecutor};
use anneal_loader::{load_closure, load_workspace};
use anneal_rules::{builtin_rules, ArtifactSource};
use anneal_store::Store;
use anneal_test::{parse_libtest, parse_tap_or_node, TestCase, TestOutcome};

use crate::config::{open_workspace_store, ExecOptions};
use crate::query::{change_set, incremental_cone, is_target_pattern, resolve_target_pattern};

/// The analyzed pipeline, ready to execute, holding the workspace lock until dropped.
pub struct Pipeline {
    pub label: Label,
    /// When `label` is an `alias`, the underlying `actual` target label.
    pub alias_actual: Option<Label>,
    pub graph: ActionGraph,
    pub actions: Vec<Action>,
    pub exec: LocalExecutor,
    _store: Store,
    _guard: anneal_store::WorkspaceGuard,
}

/// The locked execution setup shared by mutating commands.
fn locked_exec(
    root: &Path,
    opts: &ExecOptions,
) -> Result<(Store, anneal_store::WorkspaceGuard, LocalExecutor), String> {
    let store = open_workspace_store(root, opts.store_dir.as_deref())?;
    let guard = store
        .lock()
        .map_err(|e| format!("acquiring workspace lock: {e}"))?;
    let mut exec = LocalExecutor::with_store_guard(store.clone(), guard.clone());
    if let Some(j) = opts.jobs {
        exec = exec.jobs(j);
    }
    exec = exec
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
    let label = Label::parse(target).map_err(|e| format!("invalid target {target:?}: {e}"))?;
    let registry = builtin_rules();
    let (store, guard, exec) = locked_exec(root, opts)?;
    let graph = load_closure(root, &label, &registry).map_err(|e| e.to_string())?;
    let materialized = MaterializeStore::open(store.local_root(), root)
        .map_err(|e| format!("reading materialize manifest: {e}"))?
        .paths();
    let analyzer = Analyzer::new(&graph, &registry, config, root, exec.cas())
        .with_executor(&exec)
        .with_materialized_paths(materialized)
        .with_host_toolchains(opts.host_toolchains);
    let analyzer = if opts.auto_cone {
        match incremental_cone(root, &graph, &opts.incremental_targets)? {
            Some(cone) => {
                let total = graph.len();
                println!(
                    "exec mode: {} incremental / {} hermetic target(s)",
                    cone.len(),
                    total.saturating_sub(cone.len())
                );
                analyzer.with_incremental_cone(cone)
            }
            None => analyzer,
        }
    } else {
        analyzer
    };
    let alias_actual = graph
        .get(&label.base())
        .filter(|d| d.kind == "alias")
        .and_then(|d| d.deps.first().cloned());
    let analyzed = analyzer.analyze(&label).map_err(|e| e.to_string())?;
    let actions: Vec<Action> = analyzed.actions().cloned().collect();
    Ok(Pipeline {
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

/// Independent actions overlap, so their durations need not sum to wall time.
fn print_build_timings(exec: &LocalExecutor, frontend: std::time::Duration) {
    println!("timing  load and analyze {frontend:.2?}");
    for t in exec.take_timings() {
        println!(
            "timing  {}  total {:.2?}  materialize {:.2?}  restore {:.2?}  run {:.2?}  capture {:.2?}  save {:.2?}  teardown {:.2?}",
            t.action, t.total, t.materialize, t.restore, t.run, t.capture, t.save, t.teardown
        );
    }
}

/// Analyze and execute a target (or target pattern like `//...`, `//pkg/...`, `//pkg:all`).
pub fn build(
    target: &str,
    config: &Configuration,
    root: &Path,
    opts: &ExecOptions,
) -> Result<i32, String> {
    if is_target_pattern(target) {
        return build_pattern(target, config, root, opts);
    }
    let started = Instant::now();
    let mut pipeline = analyze_target(target, config, root, opts)?;
    let (actions, pruned) = demanded_for(&pipeline, /*include_tests*/ false);
    let frontend = started.elapsed();
    if opts.verbose {
        pipeline.exec = pipeline.exec.record_timings();
    }
    let observer = ProgressObserver::new(opts.verbose);
    let results = pipeline
        .exec
        .execute_graph_observed(&actions, &|action, result| observer.observe(action, result))
        .map_err(|e| e.to_string())?;
    observer.flush();
    if opts.verbose {
        print_build_timings(&pipeline.exec, frontend);
    }

    let (failed, skipped) = failure_counts(&results);
    let remote_hits = results.iter().filter(|r| r.remote_cache_hit).count();
    let local_hits = results
        .iter()
        .filter(|r| r.cache_hit && !r.remote_cache_hit)
        .count();
    let cached = local_hits + remote_hits;
    let executed = results.len().saturating_sub(cached + skipped);
    let total = pipeline.actions.len();
    let elapsed = started.elapsed().as_secs_f64();
    print_remote_telemetry(&pipeline.exec, local_hits, remote_hits);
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

fn build_pattern(
    pattern: &str,
    config: &Configuration,
    root: &Path,
    opts: &ExecOptions,
) -> Result<i32, String> {
    let started = Instant::now();
    let (graph, labels) = resolve_target_pattern(root, pattern)?;
    let registry = builtin_rules();
    let (store, _guard, exec) = locked_exec(root, opts)?;
    let materialized = MaterializeStore::open(store.local_root(), root)
        .map_err(|e| format!("reading materialize manifest: {e}"))?
        .paths();
    let mut analyzer = Analyzer::new(&graph, &registry, config, root, exec.cas())
        .with_executor(&exec)
        .with_materialized_paths(materialized)
        .with_host_toolchains(opts.host_toolchains);
    if opts.auto_cone {
        if let Some(cone) = incremental_cone(root, &graph, &opts.incremental_targets)? {
            let total = graph.len();
            println!(
                "exec mode: {} incremental / {} hermetic target(s)",
                cone.len(),
                total.saturating_sub(cone.len())
            );
            analyzer = analyzer.with_incremental_cone(cone);
        }
    }

    let mut by_name: BTreeMap<String, Action> = BTreeMap::new();
    for label in &labels {
        let analyzed = analyzer.analyze(label).map_err(|e| e.to_string())?;
        for action in anneal_analysis::demanded_actions(&analyzed, label, false) {
            by_name.entry(action.name().to_owned()).or_insert(action);
        }
    }
    let actions: Vec<Action> = by_name.into_values().collect();
    let frontend = started.elapsed();
    let exec = if opts.verbose {
        exec.record_timings()
    } else {
        exec
    };
    let observer = ProgressObserver::new(opts.verbose);
    let results = exec
        .execute_graph_observed(&actions, &|action, result| observer.observe(action, result))
        .map_err(|e| e.to_string())?;
    observer.flush();
    if opts.verbose {
        print_build_timings(&exec, frontend);
    }

    let (failed, skipped) = failure_counts(&results);
    let remote_hits = results.iter().filter(|r| r.remote_cache_hit).count();
    let local_hits = results
        .iter()
        .filter(|r| r.cache_hit && !r.remote_cache_hit)
        .count();
    let cached = local_hits + remote_hits;
    let executed = results.len().saturating_sub(cached + skipped);
    let elapsed = started.elapsed().as_secs_f64();
    print_remote_telemetry(&exec, local_hits, remote_hits);
    if failed > 0 || skipped > 0 {
        eprintln!(
            "build FAILED — {failed}/{} action(s) failed ({skipped} skipped, {cached} cached) across {} target(s) in {elapsed:.2}s",
            actions.len(),
            labels.len()
        );
        Ok(1)
    } else {
        println!(
            "build ok — {} action(s) across {} target(s) ({executed} executed, {cached} cached) in {elapsed:.2}s",
            actions.len(),
            labels.len()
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
    let observer = ProgressObserver::new(opts.verbose);
    let results = pipeline
        .exec
        .execute_graph_observed(&actions, &|action, result| observer.observe(action, result))
        .map_err(|e| e.to_string())?;
    observer.flush();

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
    if is_target_pattern(target) {
        let (graph, labels) = resolve_target_pattern(root, target)?;
        return test_targets(&graph, &labels, target, config, root, opts);
    }
    let started = Instant::now();
    let pipeline = analyze_target(target, config, root, opts)?;
    let (actions, pruned) = demanded_for(&pipeline, /*include_tests*/ true);
    let observer = ProgressObserver::new(opts.verbose);
    let results = pipeline
        .exec
        .execute_graph_observed(&actions, &|action, result| observer.observe(action, result))
        .map_err(|e| e.to_string())?;
    observer.flush();

    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut saw_test = false;
    for (action, result) in actions.iter().zip(&results) {
        if let Some((ok, text)) = read_test_result(&pipeline.exec, result) {
            saw_test = true;
            if ok {
                passed += 1;
            } else {
                failed += 1;
                print_test_failure(action.name(), &text, opts.verbose);
            }
        }
    }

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
    let (base_desc, changed) = change_set(Some(base), None, root)?;
    if changed.is_empty() {
        println!("no changes since {base_desc}");
        return Ok(0);
    }
    let registry = builtin_rules();
    let graph = load_workspace(root, &registry).map_err(|e| e.to_string())?;
    let result = anneal_query::affected(root, &graph, &changed);
    if result.workspace_wide {
        eprintln!(
            "note: {} change(s) outside any package (e.g. {}) — treating the whole workspace as affected",
            result.unowned.len(),
            result.unowned[0].display(),
        );
    }
    let affected = result.targets;
    if affected.is_empty() {
        println!("no affected targets since {base_desc}");
        return Ok(0);
    }
    eprintln!("{} affected target(s) since {base_desc}", affected.len());
    test_targets(&graph, &affected, &base_desc, config, root, opts)
}

fn test_targets(
    graph: &anneal_loader::TargetGraph,
    labels: &[Label],
    scope_desc: &str,
    config: &Configuration,
    root: &Path,
    opts: &ExecOptions,
) -> Result<i32, String> {
    let registry = builtin_rules();
    let (store, _guard, exec) = locked_exec(root, opts)?;
    let materialized = MaterializeStore::open(store.local_root(), root)
        .map_err(|e| format!("reading materialize manifest: {e}"))?
        .paths();
    let mut analyzer = Analyzer::new(graph, &registry, config, root, exec.cas())
        .with_executor(&exec)
        .with_materialized_paths(materialized)
        .with_host_toolchains(opts.host_toolchains);
    if opts.auto_cone {
        if let Some(cone) = incremental_cone(root, graph, &opts.incremental_targets)? {
            let total = graph.len();
            println!(
                "exec mode: {} incremental / {} hermetic target(s)",
                cone.len(),
                total.saturating_sub(cone.len())
            );
            analyzer = analyzer.with_incremental_cone(cone);
        }
    }

    let mut by_name: BTreeMap<String, Action> = BTreeMap::new();
    for label in labels {
        let analyzed = analyzer.analyze(label).map_err(|e| e.to_string())?;
        for action in anneal_analysis::demanded_actions(&analyzed, label, true) {
            by_name.entry(action.name().to_owned()).or_insert(action);
        }
    }
    let actions: Vec<Action> = by_name.into_values().collect();
    println!(
        "{} demanded action(s) across {} target(s) ({scope_desc})",
        actions.len(),
        labels.len()
    );

    let started = Instant::now();
    let observer = ProgressObserver::new(opts.verbose);
    let results = exec
        .execute_graph_observed(&actions, &|action, result| observer.observe(action, result))
        .map_err(|e| e.to_string())?;
    observer.flush();
    let (failed_actions, skipped) = failure_counts(&results);
    let remote_hits = results.iter().filter(|r| r.remote_cache_hit).count();
    let local_hits = results
        .iter()
        .filter(|r| r.cache_hit && !r.remote_cache_hit)
        .count();
    let cached = local_hits + remote_hits;
    print_remote_telemetry(&exec, local_hits, remote_hits);
    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut saw_test = false;
    for (i, result) in results.iter().enumerate() {
        if let Some((ok, text)) = read_test_result(&exec, result) {
            saw_test = true;
            if ok {
                passed += 1;
            } else {
                failed += 1;
                print_test_failure(actions[i].name(), &text, opts.verbose);
            }
        }
    }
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
    cached_fetches: AtomicUsize,
    cached_extractions: AtomicUsize,
}

impl ProgressObserver {
    pub fn new(verbose: bool) -> Self {
        ProgressObserver {
            verbose,
            cached_fetches: AtomicUsize::new(0),
            cached_extractions: AtomicUsize::new(0),
        }
    }

    pub fn observe(&self, action: &Action, result: &ActionResult) {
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
    let status = if result.remote_cache_hit {
        "REMOTE"
    } else if result.cache_hit {
        "CACHED"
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

fn print_remote_telemetry(exec: &LocalExecutor, local_hits: usize, remote_hits: usize) {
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
        println!(
            "rustc cache: {} crate hit(s){remote_note}, {} miss(es), {} stored{cow_note}{peers}",
            rc.hits, rc.misses, rc.stores
        );
    }
    let Some(stats) = exec.remote_cache_stats() else {
        return;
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
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.2} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

pub fn failure_counts(results: &[ActionResult]) -> (usize, usize) {
    let skipped = results
        .iter()
        .filter(|r| r.skipped_dependency.is_some())
        .count();
    let failed = results.iter().filter(|r| !r.success()).count() - skipped;
    (failed, skipped)
}

fn read_test_result(exec: &LocalExecutor, result: &ActionResult) -> Option<(bool, String)> {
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

fn print_test_failure(action_name: &str, text: &str, verbose: bool) {
    println!("  FAIL  {action_name}");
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
