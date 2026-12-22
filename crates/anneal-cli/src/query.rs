//! Graph queries (`affected`, `why`), change-set computation, and focus-cone derivation.

use std::collections::HashSet;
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
    // The historical comparison needs the entire current graph. Comparing a
    // closure against a whole revision would treat unrelated targets as removed.
    let graph = if since.is_some() && to.is_none() {
        let graph = load_workspace(root, &registry).map_err(|e| e.to_string())?;
        if graph.get(&from_label.base()).is_none() {
            return Err(format!("unknown target {from_label}"));
        }
        graph
    } else {
        load_closure(root, &from_label, &registry).map_err(|e| e.to_string())?
    };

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
    let changes = change_set(None, Some(since), root)?;
    let (affected, explanations) = changes.impact(root, graph);
    if affected.workspace_wide {
        print_fallback(&affected);
        println!("{from} is affected by changes since {since} (workspace-wide)");
    } else if let Some(reason) = explanations.iter().find(|e| e.target == from.base()) {
        println!("{from} is affected by changes since {since}:");
        print_path(&reason.path);
    } else {
        println!("{from} is not affected by changes since {since}");
    }
    Ok(0)
}

pub(crate) fn print_fallback(result: &anneal_query::Affected) {
    if let Some(reason) = &result.fallback_reason {
        eprintln!("note: {reason} — treating the whole workspace as affected");
    } else if let Some(path) = result.unowned.first() {
        eprintln!(
            "note: {} change(s) outside any package (e.g. {}) — treating the whole workspace as affected",
            result.unowned.len(), path.display()
        );
    } else if result.workspace_wide {
        eprintln!("note: could not establish a narrower impact from graph history — treating the whole workspace as affected");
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
    let crate::plan::ChangeImpact {
        changes,
        result,
        explanations,
        ..
    } = crate::plan::change_impact(root, base, since, None, false)?;
    let base_desc = &changes.description;
    let changed = &changes.files;

    if format == Some("json") {
        let mut json = serde_json::json!({
            "base": base_desc,
            "changed_files": changed,
            "unowned": result.unowned,
            "workspace_wide": result.workspace_wide,
            "targets": result.targets.iter().map(|l| l.to_string()).collect::<Vec<_>>(),
        });
        if let Some(reason) = &result.fallback_reason {
            json["fallback_reason"] = serde_json::json!(reason);
        }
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

    if changed.is_empty() && result.targets.is_empty() {
        println!("no changes since {base_desc}");
        return Ok(0);
    }
    print_fallback(&result);
    if explain {
        for exp in &explanations {
            let evidence = if exp.files.iter().any(|file| changed.contains(file)) {
                "changed"
            } else {
                "declared input"
            };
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
            if result.fallback_reason.is_some() {
                println!("{}  (workspace-wide)", exp.target);
            } else if result.workspace_wide {
                println!(
                    "{}  (workspace-wide: unowned {files_str}{extra})",
                    exp.target
                );
            } else if exp.path.len() <= 1 {
                println!("{}  ({evidence}: {files_str}{extra})", exp.target);
            } else {
                let chain = exp
                    .path
                    .iter()
                    .map(|l| l.to_string())
                    .collect::<Vec<_>>()
                    .join(" → ");
                println!(
                    "{}  (via {chain}; {evidence}: {files_str}{extra})",
                    exp.target
                );
            }
        }
    } else {
        for label in &result.targets {
            println!("{label}");
        }
    }
    Ok(0)
}

/// The incremental cone for the demanded graph: labels whose packages own dirty
/// files plus any explicitly pinned `--incremental` targets, closed upward over
/// transitive dependents (`None` = non-git workspace with no pins → uniform default).
///
/// Unowned files (e.g. a root `README.md` with no root package) are ignored here
/// rather than flipping the entire workspace to `Incremental`.
pub fn incremental_cone(
    root: &Path,
    graph: &TargetGraph,
    pinned: &[String],
) -> Result<Option<HashSet<Label>>, String> {
    let dirty = anneal_query::changes::dirty(root).ok();
    if dirty.is_none() && pinned.is_empty() {
        return Ok(None);
    }
    incremental_cone_from_dirty(root, graph, pinned, dirty.as_deref().unwrap_or_default()).map(Some)
}

pub(crate) fn incremental_cone_from_dirty(
    root: &Path,
    graph: &TargetGraph,
    pinned: &[String],
    dirty: &[PathBuf],
) -> Result<HashSet<Label>, String> {
    let pins = pinned
        .iter()
        .map(|raw| {
            Label::parse(raw)
                .map(|l| l.base())
                .map_err(|e| format!("invalid --incremental target {raw:?}: {e}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(anneal_query::incremental_targets(root, graph, dirty, pins)
        .into_iter()
        .collect())
}

/// Keep the actual comparison revision alongside the user-facing description.
/// In particular, never reconstruct the merge base from formatted output.
pub struct ChangeSet {
    pub description: String,
    pub revision: String,
    pub files: Vec<PathBuf>,
}

impl ChangeSet {
    pub fn impact(
        &self,
        root: &Path,
        graph: &TargetGraph,
    ) -> (
        anneal_query::Affected,
        Vec<anneal_query::AffectedExplanation>,
    ) {
        self.impact_with_readers(
            root,
            graph,
            anneal_query::opaque_source_readers(root, graph),
        )
    }

    pub(crate) fn impact_with_readers(
        &self,
        root: &Path,
        graph: &TargetGraph,
        readers: Vec<anneal_query::AffectedExplanation>,
    ) -> (
        anneal_query::Affected,
        Vec<anneal_query::AffectedExplanation>,
    ) {
        if anneal_loader::installed_virtual_packages(root).is_some() {
            let definitions: Vec<_> = self
                .files
                .iter()
                .filter(|p| {
                    matches!(
                        p.file_name().and_then(|s| s.to_str()),
                        Some(
                            "BUILD"
                                | "BUILD.anneal"
                                | "Cargo.toml"
                                | "Cargo.lock"
                                | "package.json"
                                | "pnpm-workspace.yaml"
                                | "pnpm-lock.yaml"
                                | "package-lock.json"
                                | "pyproject.toml"
                                | "uv.lock"
                        )
                    ) || p.extension().is_some_and(|ext| ext == "bzl")
                })
                .cloned()
                .collect();
            if !definitions.is_empty() {
                return anneal_query::workspace_wide_result(
                    graph,
                    definitions,
                    Some("inferred package history unavailable".into()),
                );
            }
        }
        let (mut result, mut explanations) =
            anneal_query::affected_with_history(root, graph, &self.files, &self.revision);
        anneal_query::include_opaque_sources(readers, &mut result, &mut explanations);
        (result, explanations)
    }
}

pub fn change_set(
    base: Option<&str>,
    since: Option<&str>,
    root: &Path,
) -> Result<ChangeSet, String> {
    use anneal_query::changes;
    let (description, revision, mut changed) = match (base, since) {
        (Some(git_ref), _) => {
            let cb = changes::changed_base(root, git_ref).map_err(|e| e.to_string())?;
            (
                format!("{git_ref} (merge-base {})", cb.base),
                cb.base,
                cb.files,
            )
        }
        (None, Some(git_ref)) => (
            git_ref.to_string(),
            git_ref.to_owned(),
            changes::changed_since(root, git_ref).map_err(|e| e.to_string())?,
        ),
        (None, None) => return Err("specify --base <git-ref> or --since <git-ref>".to_owned()),
    };
    changed.extend(changes::untracked(root).map_err(|e| e.to_string())?);
    changed.sort();
    changed.dedup();
    Ok(ChangeSet {
        description,
        revision,
        files: changed,
    })
}

/// Whether `spec` is a multi-target wildcard pattern (`//...`, `//pkg/...`, `//pkg:all`, `//pkg:*`).
pub fn is_target_pattern(spec: &str) -> bool {
    spec == "//..." || spec.ends_with("/...") || spec.ends_with(":all") || spec.ends_with(":*")
}

/// Expand a multi-target pattern (`//...`, `//pkg/...`, `//pkg:all`, `//pkg:*`)
/// against the workspace `TargetGraph`, returning the loaded graph and matched
/// target labels in deterministic sorted order.
pub fn resolve_target_pattern(
    root: &Path,
    pattern: &str,
) -> Result<(TargetGraph, Vec<Label>), String> {
    resolve_pattern_with_cache(root, pattern, None)
}

/// A cache directory is supplied only by a caller holding the workspace lock.
/// Read-only selection may consume existing entries but never populates the cache.
pub(crate) fn load_selection(
    root: &Path,
    label: Option<&Label>,
    cache: Option<&Path>,
) -> Result<TargetGraph, String> {
    let registry = builtin_rules();
    match (label, cache) {
        (Some(target), Some(dir)) => {
            anneal_loader::load_closure_cached(root, target, &registry, dir)
        }
        (Some(target), None) => load_closure(root, target, &registry),
        (None, Some(dir)) => anneal_loader::load_workspace_cached(root, &registry, dir),
        (None, None) => load_workspace(root, &registry),
    }
    .map_err(|e| e.to_string())
}

pub(crate) fn resolve_pattern_with_cache(
    root: &Path,
    pattern: &str,
    cache: Option<&Path>,
) -> Result<(TargetGraph, Vec<Label>), String> {
    let Some(rest) = pattern.strip_prefix("//") else {
        return Err(format!("target pattern must start with `//`: {pattern:?}"));
    };
    let graph = load_selection(root, None, cache)?;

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
    Ok((graph, matched))
}
