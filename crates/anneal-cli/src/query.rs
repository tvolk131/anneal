//! Graph queries (`affected`, `why`), change-set computation, and focus-cone derivation.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use anneal_core::Label;
use anneal_loader::{load_closure, load_workspace, TargetGraph};
use anneal_rules::builtin_rules;

/// Explain a dependency relationship: `<from> <to>`, `--all <from> <to>`, or `<from> --since <ref>`.
pub fn why(
    from: &str,
    to: Option<&str>,
    since: Option<&str>,
    all: bool,
    root: &Path,
) -> Result<i32, String> {
    let from_label = Label::parse(from).map_err(|e| format!("invalid target {from:?}: {e}"))?;
    let registry = builtin_rules();
    let graph = load_closure(root, &from_label, &registry).map_err(|e| e.to_string())?;

    match (to, since) {
        (Some(to), _) => {
            let to_label = Label::parse(to).map_err(|e| format!("invalid target {to:?}: {e}"))?;
            if all {
                const MAX_PATHS: usize = 50;
                let (paths, truncated) =
                    anneal_query::why_all(&graph, &from_label, &to_label, MAX_PATHS);
                if paths.is_empty() {
                    println!("no path from {from_label} to {to_label}");
                } else {
                    for path in &paths {
                        print_path(path);
                    }
                    if truncated {
                        println!("  (... truncated at {MAX_PATHS} paths)");
                    }
                }
            } else {
                match anneal_query::why(&graph, &from_label, &to_label) {
                    Some(path) => print_path(&path),
                    None => println!("no path from {from_label} to {to_label}"),
                }
            }
            Ok(0)
        }
        (None, Some(since)) => why_affected(&graph, &from_label, since, root),
        (None, None) => Err("specify a <to> target or --since <ref>".to_owned()),
    }
}

fn why_affected(
    graph: &TargetGraph,
    from: &Label,
    since: &str,
    root: &Path,
) -> Result<i32, String> {
    let changed = anneal_query::changes::changed_since(root, since).map_err(|e| e.to_string())?;
    let mut changed_packages: BTreeSet<String> = BTreeSet::new();
    let mut unowned: Vec<PathBuf> = Vec::new();
    for path in &changed {
        match anneal_query::owner(root, path) {
            Some(pkg) => {
                changed_packages.insert(pkg);
            }
            None => unowned.push(path.clone()),
        }
    }
    if !unowned.is_empty() {
        println!(
            "{from} is affected: an unowned file changed (e.g. {}), so the whole workspace is \
             conservatively affected",
            unowned[0].display()
        );
        return Ok(0);
    }

    let changed_targets: BTreeSet<Label> = graph
        .targets()
        .filter(|t| changed_packages.contains(t.label.package()))
        .map(|t| t.label.clone())
        .collect();

    match anneal_query::shortest_path(graph, from, &changed_targets) {
        Some(path) => {
            println!("{from} is affected by changes since {since}:");
            print_path(&path);
            Ok(0)
        }
        None => {
            println!("{from} is not affected by changes since {since}");
            Ok(0)
        }
    }
}

fn print_path(path: &[Label]) {
    let rendered: Vec<String> = path.iter().map(|l| l.to_string()).collect();
    println!("  {}", rendered.join(" → "));
}

/// The targets affected by changes — the CI oracle.
pub fn affected(
    since: Option<&str>,
    base: Option<&str>,
    format: Option<&str>,
    explain: bool,
    root: &Path,
) -> Result<i32, String> {
    let (base_desc, changed) = change_set(base, since, root)?;

    if changed.is_empty() {
        if format == Some("json") {
            let mut json = serde_json::json!({
                "base": base_desc,
                "changed_files": [],
                "unowned": [],
                "workspace_wide": false,
                "targets": [],
            });
            if explain {
                json["explanations"] = serde_json::json!([]);
            }
            println!("{json}");
        } else {
            println!("no changes since {base_desc}");
        }
        return Ok(0);
    }
    let graph = load_workspace(root, &builtin_rules()).map_err(|e| e.to_string())?;
    let (result, explanations) = anneal_query::affected_explained(root, &graph, &changed);

    if format == Some("json") {
        let mut json = serde_json::json!({
            "base": base_desc,
            "changed_files": changed,
            "unowned": result.unowned,
            "workspace_wide": result.workspace_wide,
            "targets": result.targets.iter().map(|l| l.to_string()).collect::<Vec<_>>(),
        });
        if explain {
            json["explanations"] = serde_json::json!(explanations
                .iter()
                .map(|e| serde_json::json!({
                    "target": e.target.to_string(),
                    "path": e.path.iter().map(|l| l.to_string()).collect::<Vec<_>>(),
                    "files": e.files,
                }))
                .collect::<Vec<_>>());
        }
        println!("{json}");
        return Ok(0);
    }

    if result.workspace_wide {
        eprintln!(
            "note: {} change(s) outside any package (e.g. {}) — treating the whole workspace as affected",
            result.unowned.len(),
            result.unowned[0].display(),
        );
    }
    if explain {
        for exp in &explanations {
            let files_str = exp
                .files
                .iter()
                .take(3)
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ");
            let extra = if exp.files.len() > 3 {
                format!(", +{} more", exp.files.len() - 3)
            } else {
                String::new()
            };
            if result.workspace_wide {
                println!(
                    "{}  (workspace-wide: unowned {files_str}{extra})",
                    exp.target
                );
            } else if exp.path.len() <= 1 {
                println!("{}  (changed: {files_str}{extra})", exp.target);
            } else {
                let chain = exp
                    .path
                    .iter()
                    .map(|l| l.to_string())
                    .collect::<Vec<_>>()
                    .join(" → ");
                println!("{}  (via {chain}; changed: {files_str}{extra})", exp.target);
            }
        }
    } else {
        for label in &result.targets {
            println!("{label}");
        }
    }
    Ok(0)
}

/// The focus cone for the demanded graph: labels whose packages own dirty files
/// plus their transitive dependents (`None` = color everything Incremental).
pub fn incremental_cone(root: &Path, graph: &TargetGraph) -> Option<HashSet<Label>> {
    let dirty = anneal_query::changes::dirty(root).ok()?;
    if dirty.is_empty() {
        return Some(HashSet::new());
    }
    let result = anneal_query::affected(root, graph, &dirty);
    if result.workspace_wide {
        return None;
    }
    Some(result.targets.into_iter().collect())
}

/// The change set for a ref-keyed query: merge-base (`--base`) or literal (`--since`)
/// unioned with untracked-but-unignored files.
pub fn change_set(
    base: Option<&str>,
    since: Option<&str>,
    root: &Path,
) -> Result<(String, Vec<PathBuf>), String> {
    use anneal_query::changes;
    let (base_desc, mut changed) = match (base, since) {
        (Some(git_ref), _) => {
            let cb = changes::changed_base(root, git_ref).map_err(|e| e.to_string())?;
            (format!("{git_ref} (merge-base {})", cb.base), cb.files)
        }
        (None, Some(git_ref)) => (
            git_ref.to_string(),
            changes::changed_since(root, git_ref).map_err(|e| e.to_string())?,
        ),
        (None, None) => return Err("specify --base <git-ref> or --since <git-ref>".to_owned()),
    };
    for path in changes::untracked(root).map_err(|e| e.to_string())? {
        if !changed.contains(&path) {
            changed.push(path);
        }
    }
    changed.sort();
    changed.dedup();
    Ok((base_desc, changed))
}
