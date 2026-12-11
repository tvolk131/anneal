//! Build, run, and test execution pipelines (`build`, `run`, `test`, `test --base`).

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use anneal_action::Action;
use anneal_analysis::{ActionGraph, Analyzer};
use anneal_core::{Configuration, Digest, Label};
use anneal_exec::materialize::MaterializeStore;
use anneal_exec::{ActionResult, LocalExecutor};
use anneal_loader::{load_closure, load_workspace};
use anneal_rules::{builtin_rules, ArtifactSource};
use anneal_store::Store;

use crate::config::ExecOptions;
use crate::query::{change_set, incremental_cone};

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
    let store =
        Store::open(root.join(".anneal")).map_err(|e| format!("opening .anneal store: {e}"))?;
    let guard = store
        .lock()
        .map_err(|e| format!("acquiring workspace lock: {e}"))?;
    let mut exec = LocalExecutor::with_store_guard(store.clone(), guard.clone());
    if let Some(j) = opts.jobs {
        exec = exec.jobs(j);
    }
    exec = exec.require_enforced(opts.require_enforced);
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
        match incremental_cone(root, &graph) {
            Some(cone) => {
                let total = graph.len();
                println!(
                    "focus cone: {} incremental / {} hermetic target(s)",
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
        .get(&label)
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
    let mut terminals: Vec<anneal_exec::Terminal> = pipeline
        .graph
        .providers(&pipeline.label)
        .into_iter()
        .flat_map(|p| p.files.iter().flat_map(|f| f.files.iter()))
        .filter_map(|artifact| match &artifact.source {
            ArtifactSource::Output { action, name } => Some(anneal_exec::Terminal {
                action: action.clone(),
                output: name.clone(),
            }),
            ArtifactSource::Source(_) => None,
        })
        .collect();
    if include_tests {
        for action in pipeline
            .graph
            .target_actions(&pipeline.label)
            .into_iter()
            .flatten()
        {
            for name in action.outputs().keys() {
                if name == anneal_exec::TEST_RESULT_OUTPUT {
                    terminals.push(anneal_exec::Terminal {
                        action: action.name().to_owned(),
                        output: name.clone(),
                    });
                }
            }
        }
    }
    let demanded = anneal_exec::demanded(&pipeline.actions, &terminals);
    let pruned = pipeline.actions.len() - demanded.len();
    (demanded, pruned)
}

/// Analyze and execute a target's action graph; return the process exit code.
pub fn build(
    target: &str,
    config: &Configuration,
    root: &Path,
    opts: &ExecOptions,
) -> Result<i32, String> {
    let pipeline = analyze_target(target, config, root, opts)?;
    let (actions, pruned) = demanded_for(&pipeline, /*include_tests*/ false);
    let results = pipeline
        .exec
        .execute_graph_observed(&actions, &|action, result| {
            print_action_status(action, result)
        })
        .map_err(|e| e.to_string())?;

    let (failed, skipped) = failure_counts(&results);
    let cached = results.iter().filter(|r| r.cache_hit).count();
    let total = pipeline.actions.len();
    if failed > 0 || skipped > 0 {
        eprintln!(
            "build FAILED — {failed}/{} action(s) failed ({skipped} skipped)",
            actions.len()
        );
        Ok(1)
    } else {
        println!(
            "build ok — {}/{} action(s) demanded ({cached} cached, {pruned} pruned)",
            actions.len(),
            total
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
    let results = pipeline
        .exec
        .execute_graph_observed(&actions, &|action, result| {
            print_action_status(action, result)
        })
        .map_err(|e| e.to_string())?;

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
        .providers(&pipeline.label)
        .into_iter()
        .flat_map(|p| p.files.iter().flat_map(|f| f.files.iter()))
    {
        if artifact.kind != anneal_action::ArtifactKind::File {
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
    let pipeline = analyze_target(target, config, root, opts)?;
    let (actions, pruned) = demanded_for(&pipeline, /*include_tests*/ true);
    let results = pipeline
        .exec
        .execute_graph_observed(&actions, &|action, result| {
            print_action_status(action, result)
        })
        .map_err(|e| e.to_string())?;

    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut saw_test = false;
    for (action, result) in actions.iter().zip(&results) {
        if let Some(ok) = test_outcome(&pipeline.exec, result) {
            saw_test = true;
            if ok {
                passed += 1;
            } else {
                failed += 1;
                println!("  FAIL  {}", action.name());
            }
        }
    }

    let action_failures = results.iter().filter(|r| !r.success()).count();
    if !saw_test && action_failures == 0 {
        println!("no test targets found for {target}");
        return Ok(0);
    }
    println!(
        "tests: {passed} passed, {failed} failed ({}/{} action(s) demanded, {pruned} pruned)",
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

    let (store, _guard, exec) = locked_exec(root, opts)?;
    let materialized = MaterializeStore::open(store.local_root().to_path_buf(), root)
        .map_err(|e| format!("reading materialize manifest: {e}"))?
        .paths();
    let mut analyzer = Analyzer::new(&graph, &registry, config, root, exec.cas())
        .with_executor(&exec)
        .with_materialized_paths(materialized)
        .with_host_toolchains(opts.host_toolchains);
    if opts.auto_cone {
        if let Some(cone) = incremental_cone(root, &graph) {
            let total = graph.len();
            println!(
                "focus cone: {} incremental / {} hermetic target(s)",
                cone.len(),
                total.saturating_sub(cone.len())
            );
            analyzer = analyzer.with_incremental_cone(cone);
        }
    }

    let mut by_name: BTreeMap<String, Action> = BTreeMap::new();
    for label in &affected {
        let analyzed = analyzer.analyze(label).map_err(|e| e.to_string())?;
        for action in anneal_analysis::demanded_actions(&analyzed, label, true) {
            by_name.entry(action.name().to_owned()).or_insert(action);
        }
    }
    let actions: Vec<Action> = by_name.into_values().collect();
    println!(
        "{} demanded action(s) across {} affected target(s)",
        actions.len(),
        affected.len()
    );

    let results = exec
        .execute_graph_observed(&actions, &|action, result| {
            print_action_status(action, result)
        })
        .map_err(|e| e.to_string())?;
    let (failed_actions, skipped) = failure_counts(&results);
    let cached = results.iter().filter(|r| r.cache_hit).count();
    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut saw_test = false;
    for (i, result) in results.iter().enumerate() {
        if let Some(ok) = test_outcome(&exec, result) {
            saw_test = true;
            if ok {
                passed += 1;
            } else {
                failed += 1;
                println!("  FAIL  {}", actions[i].name());
            }
        }
    }
    if !saw_test && failed_actions == 0 && skipped == 0 {
        println!(
            "tests: no test actions among the affected targets — {} action(s) executed as compile validation ({cached} cached)",
            actions.len()
        );
        return Ok(0);
    }
    println!(
        "tests: {passed} passed, {failed} failed — {} affected target(s), {} action(s) ({cached} cached)",
        affected.len(),
        actions.len()
    );
    if failed > 0 || failed_actions > 0 || skipped > 0 {
        Ok(1)
    } else {
        Ok(0)
    }
}

pub fn print_action_status(action: &Action, result: &ActionResult) {
    if let Some(root) = &result.skipped_dependency {
        println!("    skip  {} (dependency failed: {root})", action.name());
        return;
    }
    let status = if result.cache_hit {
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

pub fn failure_counts(results: &[ActionResult]) -> (usize, usize) {
    let skipped = results
        .iter()
        .filter(|r| r.skipped_dependency.is_some())
        .count();
    let failed = results.iter().filter(|r| !r.success()).count() - skipped;
    (failed, skipped)
}

fn test_outcome(exec: &LocalExecutor, result: &ActionResult) -> Option<bool> {
    let digest = result.outputs.get("results.txt")?;
    let bytes = exec.cas().get(digest).ok().flatten()?;
    let text = String::from_utf8_lossy(&bytes);
    for line in text.lines() {
        if let Some(code) = line.strip_prefix("ANNEAL_TEST_EXIT=") {
            return Some(code.trim() == "0");
        }
    }
    None
}
