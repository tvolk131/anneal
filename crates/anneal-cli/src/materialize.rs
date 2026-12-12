//! `anneal materialize`: mirror generated inputs consumed by a target into tree-shaped paths.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anneal_action::Action;
use anneal_core::{Configuration, Digest, Label};
use anneal_exec::materialize::{MaterializeStore, TreeState};
use anneal_exec::{ActionResult, LocalExecutor};
use anneal_rules::ArtifactSource;

use crate::config::{open_workspace_store, ExecOptions};
use crate::pipeline::{analyze_target, failure_counts, print_action_status};

pub fn apply(
    target: &str,
    check: bool,
    force: bool,
    config: &Configuration,
    root: &Path,
    opts: &ExecOptions,
) -> Result<i32, String> {
    let label = Label::parse(target).map_err(|e| format!("invalid target {target:?}: {e}"))?;
    let pipeline = analyze_target(target, config, root, opts)?;

    if let Some(actual) = &pipeline.alias_actual {
        return Err(format!(
            "{label} is an alias; materialize its underlying target directly: \
             `anneal materialize {actual}`"
        ));
    }

    let routed: Vec<anneal_rules::Artifact> = pipeline
        .graph
        .routed_data(&label)
        .ok_or_else(|| format!("{label} was not analyzed"))?
        .to_vec();
    if routed.is_empty() {
        println!("{label} routes no generated files — nothing to materialize");
        return Ok(0);
    }

    let producers = producer_subgraph(&pipeline.actions, &routed);
    let results = pipeline
        .exec
        .execute_graph_observed(&producers, &|action, result| {
            print_action_status(action, result)
        })
        .map_err(|e| e.to_string())?;
    let (failed, skipped) = failure_counts(&results);
    if failed > 0 || skipped > 0 {
        eprintln!(
            "materialize FAILED — {failed}/{} producing action(s) failed ({skipped} skipped)",
            producers.len()
        );
        return Ok(1);
    }

    let files = routed_files(&routed, &producers, &results, &pipeline.exec)?;
    if files.is_empty() {
        println!("{label}'s routed data is all source-backed — already in the tree");
        return Ok(0);
    }

    let open_store = || {
        let local_root = pipeline.exec.store().local_root().to_path_buf();
        MaterializeStore::open(local_root, root)
            .map_err(|e| format!("reading materialize manifest: {e}"))
    };

    if check {
        let report = open_store()?
            .check(&label.to_string(), &files)
            .map_err(|e| format!("checking materialized files: {e}"))?;
        for path in &report.fresh {
            println!("   fresh  {}", path.display());
        }
        for path in &report.stale {
            println!("   STALE  {}", path.display());
        }
        return Ok(if report.stale.is_empty() { 0 } else { 1 });
    }

    if !force {
        let tracked = git_tracked(root, files.iter().map(|(path, _)| path.as_path()));
        if !tracked.is_empty() {
            return Err(format!(
                "destination(s) tracked in git: {} — generated files should be gitignored; \
                 pass --force to overwrite anyway",
                join_paths(&tracked)
            ));
        }
    }

    let report = open_store()?
        .apply(&label.to_string(), &files, pipeline.exec.cas(), force)
        .map_err(|e| format!("materializing: {e}"))?;
    for path in &report.written {
        println!("   wrote      {}", path.display());
    }
    for path in &report.unchanged {
        println!("   unchanged  {}", path.display());
    }
    for path in &report.pruned {
        println!("   pruned     {}", path.display());
    }
    for refusal in &report.refused {
        eprintln!(
            "   refused    {} — {}",
            refusal.path.display(),
            refusal.reason
        );
    }
    warn_unignored(root, report.written.iter().chain(&report.unchanged));

    Ok(if report.refused.is_empty() { 0 } else { 1 })
}

pub fn list(root: &Path, opts: &ExecOptions) -> Result<i32, String> {
    let store = open_workspace_store(root, opts.store_dir.as_deref())?;
    let store = MaterializeStore::open(store.local_root().to_path_buf(), root)
        .map_err(|e| format!("reading materialize manifest: {e}"))?;
    let entries = store.entries();
    if entries.is_empty() {
        println!("nothing materialized");
        return Ok(0);
    }
    for entry in &entries {
        let state = match store
            .tree_state(entry)
            .map_err(|e| format!("checking {}: {e}", entry.path.display()))?
        {
            TreeState::Intact => "intact",
            TreeState::Edited => "EDITED",
            TreeState::Missing => "MISSING",
        };
        println!("  {state:>7}  {}  ({})", entry.path.display(), entry.label);
    }
    Ok(0)
}

pub fn clean(
    target: Option<&str>,
    force: bool,
    root: &Path,
    opts: &ExecOptions,
) -> Result<i32, String> {
    let label = target
        .map(|t| Label::parse(t).map_err(|e| format!("invalid target {t:?}: {e}")))
        .transpose()?
        .map(|l| l.to_string());
    let _store = open_workspace_store(root, opts.store_dir.as_deref())?;
    let _guard = _store
        .lock()
        .map_err(|e| format!("acquiring workspace lock: {e}"))?;
    let mut store = MaterializeStore::open(_store.local_root().to_path_buf(), root)
        .map_err(|e| format!("reading materialize manifest: {e}"))?;
    let report = store
        .clean(label.as_deref(), force)
        .map_err(|e| format!("cleaning materialized files: {e}"))?;
    if report.removed.is_empty() && report.refused.is_empty() {
        println!("nothing materialized");
        return Ok(0);
    }
    for path in &report.removed {
        println!("   removed  {}", path.display());
    }
    for refusal in &report.refused {
        eprintln!(
            "   kept     {} — {}",
            refusal.path.display(),
            refusal.reason
        );
    }
    Ok(if report.refused.is_empty() { 0 } else { 1 })
}

fn producer_subgraph(actions: &[Action], routed: &[anneal_rules::Artifact]) -> Vec<Action> {
    let terminals: Vec<anneal_exec::Terminal> = routed
        .iter()
        .filter_map(|artifact| match &artifact.source {
            ArtifactSource::Output { action, name } => Some(anneal_exec::Terminal {
                action: action.clone(),
                output: name.clone(),
            }),
            ArtifactSource::Source(_) => None,
        })
        .collect();
    anneal_exec::demanded(actions, &terminals)
}

fn routed_files(
    routed: &[anneal_rules::Artifact],
    actions: &[Action],
    results: &[ActionResult],
    exec: &LocalExecutor,
) -> Result<Vec<(PathBuf, Digest)>, String> {
    let result_by_action: HashMap<&str, &ActionResult> =
        actions.iter().map(|a| a.name()).zip(results).collect();
    let mut files = Vec::new();
    for artifact in routed {
        match &artifact.source {
            ArtifactSource::Source(_) => continue,
            ArtifactSource::Output { action, name } => {
                let result = result_by_action.get(action.as_str()).ok_or_else(|| {
                    format!("routed data references an action not in the graph: {action:?}")
                })?;
                let digest = result
                    .outputs
                    .get(name)
                    .ok_or_else(|| format!("action {action:?} did not produce output {name:?}"))?;
                match artifact.kind {
                    anneal_action::ArtifactKind::File | anneal_action::ArtifactKind::Executable => {
                        files.push((artifact.path.clone(), *digest));
                    }
                    anneal_action::ArtifactKind::Tree => {
                        let expanded =
                            anneal_exec::tree::files_under(exec.cas(), digest, &artifact.path)
                                .map_err(|e| {
                                    format!(
                                        "expanding tree artifact `{}`: {e}",
                                        artifact.path.display()
                                    )
                                })?;
                        files.extend(expanded);
                    }
                }
            }
        }
    }
    Ok(files)
}

fn git_tracked<'p>(root: &Path, paths: impl Iterator<Item = &'p Path>) -> Vec<PathBuf> {
    anneal_query::changes::tracked(root, paths)
}

fn warn_unignored<'p>(root: &Path, paths: impl Iterator<Item = &'p PathBuf>) {
    let unignored: Vec<PathBuf> = paths
        .filter(|path| !anneal_query::changes::ignored(root, path))
        .cloned()
        .collect();
    if !unignored.is_empty() {
        eprintln!(
            "note: not gitignored: {} — add to .gitignore so generated copies don't dirty \
             `git status` (and the focus cone)",
            join_paths(&unignored)
        );
    }
}

fn join_paths(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}
