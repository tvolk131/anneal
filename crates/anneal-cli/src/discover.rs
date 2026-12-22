//! Read-only repository discovery (`describe`, `owners`, `deps`, `rdeps`, `tests-for`).
//!
//! Inspects the loaded `TargetGraph` and package-level ownership without running
//! analysis, builds, native tools, git, or opening/writing `.anneal/`.

pub(crate) mod impact;

use std::collections::{BTreeSet, HashMap};
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use anneal_core::Label;
use anneal_loader::{
    inspect_build_file, load_closure, load_workspace, BuildFileResolution, TargetDecl, TargetGraph,
};
use anneal_query::affected_explained;
use anneal_query::interpret::{self, Producer};
use anneal_rules::{builtin_rules, AttrValue};
use serde::Serialize;

use crate::plan::shell_arg;

/// Run a read-only discovery command (`describe`, `owners`, `deps`, `rdeps`).
pub fn show(root: &Path, command: &str, subject: Option<&str>, json: bool) -> Result<i32, String> {
    if !root.is_dir() {
        return Err(format!("missing workspace directory {}", root.display()));
    }
    match command {
        "describe" => {
            let report = build_describe(root, subject)?;
            emit(&report, json, print_describe)?;
        }
        "owners" => {
            let path = subject.ok_or_else(|| "owners requires a file path".to_owned())?;
            let report = build_owners(root, path)?;
            emit(&report, json, print_owners)?;
        }
        "deps" => {
            let target = subject.ok_or_else(|| "deps requires a target label".to_owned())?;
            let report = build_deps(root, target)?;
            emit(&report, json, print_deps)?;
        }
        "rdeps" => {
            let target = subject.ok_or_else(|| "rdeps requires a target label".to_owned())?;
            let report = build_rdeps(root, target)?;
            emit(&report, json, print_rdeps)?;
        }
        other => return Err(format!("unknown discovery command {other:?}")),
    }
    Ok(0)
}

fn emit<T: Serialize>(report: &T, json: bool, print_human: impl FnOnce(&T)) -> Result<(), String> {
    if json {
        println!(
            "{}",
            serde_json::to_string(report).map_err(|e| e.to_string())?
        );
    } else {
        print_human(report);
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct TargetCommand {
    kind: &'static str,
    command: String,
    argv: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct GeneratedRoute {
    path: String,
    destination: String,
    attr: &'static str,
    consumer: String,
    source: String,
    producer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    producer_kind: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    declared_sources: Vec<String>,
    check: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    refresh: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct DescribeReport {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    native: Vec<crate::native::Project>,
    version: u32,
    ok: bool,
    command: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    subject: Option<String>,
    targets: Vec<String>,
    descriptions: Vec<TargetDescription>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct TargetDescription {
    target: String,
    package: String,
    build_file: String,
    kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    alias_actual: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    resolved_target: Option<String>,
    supports: Vec<&'static str>,
    deps: Vec<String>,
    commands: Vec<TargetCommand>,
    generated_inputs: Vec<GeneratedRoute>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct EdgeTarget {
    target: String,
    declared: String,
    kind: String,
    supports: Vec<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct DepsReport {
    version: u32,
    ok: bool,
    command: &'static str,
    target: String,
    kind: String,
    targets: Vec<String>,
    deps: Vec<EdgeTarget>,
    generated_inputs: Vec<GeneratedRoute>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct RdepsReport {
    version: u32,
    ok: bool,
    command: &'static str,
    target: String,
    kind: String,
    targets: Vec<String>,
    rdeps: Vec<EdgeTarget>,
    generated_inputs: Vec<GeneratedRoute>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct OwnerTarget {
    target: String,
    kind: String,
    supports: Vec<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct OwnersReport {
    version: u32,
    ok: bool,
    command: &'static str,
    path: String,
    granularity: &'static str,
    owned: bool,
    package: Option<String>,
    build_file: Option<String>,
    targets: Vec<String>,
    owners: Vec<OwnerTarget>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    enclosing_readers: Vec<String>,
    generated_inputs: Vec<GeneratedRoute>,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum TestScope {
    Direct,
    Dependency,
    WorkspaceWide,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct TestRecommendation {
    target: String,
    kind: String,
    scope: TestScope,
    path: Vec<String>,
    command: String,
    argv: Vec<String>,
    reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct TestsForReport {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    native: Vec<crate::native::Project>,
    version: u32,
    ok: bool,
    command: &'static str,
    path: String,
    granularity: &'static str,
    owned: bool,
    package: Option<String>,
    workspace_wide: bool,
    targets: Vec<String>,
    focused: Vec<TargetCommand>,
    tests: Vec<TestRecommendation>,
    generated_inputs: Vec<GeneratedRoute>,
}

fn load_graph(root: &Path) -> Result<TargetGraph, String> {
    load_workspace(root, &builtin_rules()).map_err(|e| e.to_string())
}

/// Load only the transitive package closure of a single target, avoiding whole-workspace
/// BUILD evaluation on `describe //pkg:target` and `deps //pkg:target`.
fn load_target_closure(root: &Path, label: &Label) -> Result<TargetGraph, String> {
    let pkg = label.package();
    let pkg_dir = if pkg.is_empty() {
        root.to_path_buf()
    } else {
        root.join(pkg)
    };
    if matches!(inspect_build_file(&pkg_dir), Ok(BuildFileResolution::None)) {
        return Err(format!("unknown target {}", label.base()));
    }
    match load_closure(root, label, &builtin_rules()) {
        Ok(graph) => Ok(graph),
        Err(err) if err.message().contains("no `BUILD`") || err.message().contains("no BUILD") => {
            load_graph(root)
        }
        Err(err) => Err(err.to_string()),
    }
}

fn parse_target_label(raw: &str) -> Result<Label, String> {
    Label::parse(raw).map_err(|e| format!("invalid target {raw:?}: {e}"))
}

fn require_target<'a>(graph: &'a TargetGraph, label: &Label) -> Result<&'a TargetDecl, String> {
    let base = label.base();
    graph
        .get(&base)
        .ok_or_else(|| format!("unknown target {base}"))
}

fn build_describe(root: &Path, subject: Option<&str>) -> Result<DescribeReport, String> {
    let (graph, selected, normalized_subject): (TargetGraph, Vec<Label>, Option<String>) =
        match subject {
            None => {
                let graph = load_graph(root)?;
                let all = graph.targets().map(|d| d.label.base()).collect();
                (graph, all, None)
            }
            Some(raw) if crate::query::is_target_pattern(raw) => {
                let (graph, matched) = crate::query::resolve_target_pattern(root, raw)?;
                let labels = matched.into_iter().map(|l| l.base()).collect();
                (graph, labels, Some(raw.to_owned()))
            }
            Some(raw) => {
                let label = parse_target_label(raw)?;
                let graph = load_target_closure(root, &label)?;
                let decl = require_target(&graph, &label)?;
                let base = decl.label.base();
                let subject_str = base.to_string();
                (graph, vec![base], Some(subject_str))
            }
        };

    let mut targets = Vec::with_capacity(selected.len());
    let mut descriptions = Vec::with_capacity(selected.len());
    let configured = crate::materialize::entries(root)?;
    let configured_by_target: HashMap<&str, bool> = {
        let mut map = HashMap::with_capacity(configured.len());
        for entry in &configured {
            map.entry(entry.target.as_str())
                .and_modify(|native| *native |= entry.native())
                .or_insert_with(|| entry.native());
        }
        map
    };
    for label in selected {
        let Some(decl) = graph.get(&label) else {
            continue;
        };
        let target = decl.label.base().to_string();
        let pkg = decl.label.package();
        let supports = interpret::supports(&graph, decl);
        let mut commands: Vec<_> = supports
            .iter()
            .map(|&kind| TargetCommand {
                kind,
                command: format!("anneal {kind} {}", shell_arg(&target)),
                argv: vec!["anneal".to_owned(), kind.to_owned(), target.clone()],
            })
            .collect();
        if decl.kind != "alias" {
            if let Some(&has_native) = configured_by_target.get(target.as_str()) {
                if has_native {
                    commands.push(TargetCommand {
                        kind: "setup",
                        command: "anneal setup".into(),
                        argv: vec!["anneal".into(), "setup".into()],
                    });
                }
                commands.push(TargetCommand {
                    kind: "materialize",
                    command: format!("anneal materialize {} --refresh", shell_arg(&target)),
                    argv: vec![
                        "anneal".into(),
                        "materialize".into(),
                        target.clone(),
                        "--refresh".into(),
                    ],
                });
            }
        }
        let (alias_actual, resolved_target) = if decl.kind == "alias" {
            let actual = interpret::alias_actual(decl).map(ToString::to_string);
            let resolved = resolve_alias_target(&graph, decl).map(|d| d.label.base().to_string());
            (actual, resolved)
        } else {
            (None, None)
        };
        let mut deps: Vec<String> = decl.deps.iter().map(|d| d.base().to_string()).collect();
        deps.sort();
        deps.dedup();
        let generated_inputs = target_generated_routes(&graph, decl, &configured);

        targets.push(target.clone());
        descriptions.push(TargetDescription {
            target,
            package: format_package(pkg),
            build_file: build_file_path(&graph, pkg),
            kind: decl.kind.clone(),
            alias_actual,
            resolved_target,
            supports,
            deps,
            commands,
            generated_inputs,
        });
    }

    Ok(DescribeReport {
        native: if subject.is_none() && graph.is_empty() {
            crate::native::discover(root, &[])
        } else {
            Vec::new()
        },
        version: 1,
        ok: true,
        command: "describe",
        subject: normalized_subject,
        targets,
        descriptions,
    })
}

fn build_deps(root: &Path, raw_target: &str) -> Result<DepsReport, String> {
    let label = parse_target_label(raw_target)?;
    let graph = load_target_closure(root, &label)?;
    let decl = require_target(&graph, &label)?;
    let base = decl.label.base();

    let mut base_set = BTreeSet::new();
    let mut edge_set = BTreeSet::new();
    for dep in &decl.deps {
        let dep_base = dep.base();
        base_set.insert(dep_base.clone());
        edge_set.insert((dep_base, dep.to_string()));
    }

    let targets: Vec<String> = base_set.into_iter().map(|l| l.to_string()).collect();
    let deps: Vec<EdgeTarget> = edge_set
        .into_iter()
        .map(|(dep_base, declared)| {
            let dep_decl = graph.get(&dep_base);
            EdgeTarget {
                target: dep_base.to_string(),
                declared,
                kind: dep_decl.map_or_else(|| "unknown".to_owned(), |d| d.kind.clone()),
                supports: dep_decl.map_or_else(Vec::new, |d| interpret::supports(&graph, d)),
            }
        })
        .collect();
    let generated_inputs =
        target_generated_routes(&graph, decl, &crate::materialize::entries(root)?);

    Ok(DepsReport {
        version: 1,
        ok: true,
        command: "deps",
        target: base.to_string(),
        kind: decl.kind.clone(),
        targets,
        deps,
        generated_inputs,
    })
}

fn build_rdeps(root: &Path, raw_target: &str) -> Result<RdepsReport, String> {
    let label = parse_target_label(raw_target)?;
    let graph = load_graph(root)?;
    let decl = require_target(&graph, &label)?;
    let base = decl.label.base();
    let base_str = base.to_string();

    let mut base_set = BTreeSet::new();
    let mut edge_set = BTreeSet::new();
    let mut generated_inputs = Vec::new();
    let configured = crate::materialize::entries(root)?;
    for candidate in graph.targets() {
        for dep in &candidate.deps {
            if dep.base() == base {
                base_set.insert(candidate.label.base());
                edge_set.insert((candidate.label.base(), dep.to_string()));
            }
        }
        generated_inputs.extend(filtered_routes(
            &graph,
            candidate,
            &configured,
            |source, producer, _| source.base() == base || producer == Some(base_str.as_str()),
        ));
    }
    sort_and_dedup_routes(&mut generated_inputs);

    let targets: Vec<String> = base_set.into_iter().map(|l| l.to_string()).collect();
    let rdeps: Vec<EdgeTarget> = edge_set
        .into_iter()
        .map(|(cand_base, declared)| {
            let cand_decl = graph.get(&cand_base);
            EdgeTarget {
                target: cand_base.to_string(),
                declared,
                kind: cand_decl.map_or_else(|| "unknown".to_owned(), |d| d.kind.clone()),
                supports: cand_decl.map_or_else(Vec::new, |d| interpret::supports(&graph, d)),
            }
        })
        .collect();

    Ok(RdepsReport {
        version: 1,
        ok: true,
        command: "rdeps",
        target: base_str,
        kind: decl.kind.clone(),
        targets,
        rdeps,
        generated_inputs,
    })
}

fn build_owners(root: &Path, raw_path: &str) -> Result<OwnersReport, String> {
    let (rel_path, rel_str) = normalize_workspace_path(root, raw_path)?;
    let query_path = query_path_for(root, &rel_path);
    let graph = load_graph(root)?;
    let pkg = anneal_query::owner(root, &query_path);
    let generated_inputs = matching_generated_routes(root, &graph, &rel_str)?;

    let enclosing_readers = pkg
        .as_deref()
        .map(|package| {
            anneal_query::enclosing_readers(&graph, package, &query_path)
                .into_iter()
                .map(|label| label.to_string())
                .collect()
        })
        .unwrap_or_default();
    let (owned, package, build_file, targets, owners, note) = match pkg {
        Some(pkg) => {
            let mut targets = Vec::new();
            let mut owners = Vec::new();
            for decl in graph.targets() {
                if decl.label.package() == pkg {
                    let target = decl.label.base().to_string();
                    targets.push(target.clone());
                    owners.push(OwnerTarget {
                        target,
                        kind: decl.kind.clone(),
                        supports: interpret::supports(&graph, decl),
                    });
                }
            }
            (
                true,
                Some(format_package(&pkg)),
                Some(build_file_path(&graph, &pkg)),
                targets,
                owners,
                None,
            )
        }
        None => (
            false,
            None,
            None,
            Vec::new(),
            Vec::new(),
            Some(
                "unowned: no enclosing BUILD package; changes trigger conservative workspace-wide fallback"
                    .to_owned(),
            ),
        ),
    };

    Ok(OwnersReport {
        version: 1,
        ok: true,
        command: "owners",
        path: rel_str,
        granularity: "package",
        owned,
        package,
        build_file,
        targets,
        owners,
        enclosing_readers,
        generated_inputs,
        note,
    })
}

pub fn tests_for(
    root: &Path,
    raw_path: &str,
    line: Option<u32>,
    json: bool,
) -> Result<i32, String> {
    if !root.is_dir() {
        return Err(format!("missing workspace directory {}", root.display()));
    }
    let report = build_tests_for(root, raw_path, line)?;
    emit(&report, json, print_tests_for)?;
    Ok(0)
}

fn build_tests_for(
    root: &Path,
    raw_path: &str,
    line: Option<u32>,
) -> Result<TestsForReport, String> {
    let (rel_path, rel_str) = normalize_workspace_path(root, raw_path)?;
    let query_path = query_path_for(root, &rel_path);
    let graph = load_graph(root)?;
    if line.is_some() && !graph.is_empty() {
        return Err("--line filters native coverage in projects without declared targets".into());
    }
    let pkg = anneal_query::owner(root, &query_path);
    let (affected, explanations) =
        affected_explained(root, &graph, std::slice::from_ref(&query_path));
    let generated_inputs = matching_generated_routes(root, &graph, &rel_str)?;

    // First collect all affected concrete test-capable targets so redundant
    // aliases pointing at an already-selected target are not duplicated.
    let mut concrete_test_targets: BTreeSet<Label> = BTreeSet::new();
    for exp in &explanations {
        let base = exp.target.base();
        let Some(decl) = graph.get(&base) else {
            continue;
        };
        if decl.kind != "alias" && interpret::supports(&graph, decl).contains(&"test") {
            concrete_test_targets.insert(base);
        }
    }

    let mut focused = Vec::new();
    let mut candidates: Vec<(usize, Label, TestRecommendation)> = Vec::new();
    let mut target_set: BTreeSet<Label> = BTreeSet::new();
    for exp in &explanations {
        let base = exp.target.base();
        let Some(decl) = graph.get(&base) else {
            continue;
        };
        if !interpret::supports(&graph, decl).contains(&"test") {
            continue;
        }
        if decl.kind == "alias"
            && resolve_alias_target(&graph, decl)
                .is_some_and(|concrete| concrete_test_targets.contains(&concrete.label.base()))
        {
            continue;
        }

        let target_str = base.to_string();
        let path_chain: Vec<String> = exp.path.iter().map(|l| l.base().to_string()).collect();
        let (scope, distance, reason) = if affected.workspace_wide {
            (
                TestScope::WorkspaceWide,
                0,
                format!("workspace-wide fallback: {rel_str} has no enclosing BUILD package"),
            )
        } else if path_chain.len() <= 1 {
            let pkg_display = format_package(pkg.as_deref().unwrap_or(decl.label.package()));
            (
                TestScope::Direct,
                1,
                format!(
                    "directly owned by package {pkg_display} (conservative package-level match)"
                ),
            )
        } else {
            (
                TestScope::Dependency,
                path_chain.len(),
                format!("downstream dependent via {}", path_chain.join(" → ")),
            )
        };

        if decl.kind == "cargo_workspace" && distance == 1 {
            for selector in
                crate::member_tests::suggest(root, &base, std::slice::from_ref(&rel_path))
            {
                focused.push(TargetCommand {
                    kind: "test",
                    command: format!("anneal test {}", shell_arg(&selector)),
                    argv: vec!["anneal".into(), "test".into(), selector],
                });
            }
        }
        target_set.insert(base.clone());
        candidates.push((
            distance,
            base,
            TestRecommendation {
                command: format!("anneal test {}", shell_arg(&target_str)),
                argv: vec!["anneal".to_owned(), "test".to_owned(), target_str.clone()],
                target: target_str,
                kind: decl.kind.clone(),
                scope,
                path: path_chain,
                reason,
            },
        ));
    }

    candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let targets: Vec<String> = target_set.into_iter().map(|l| l.to_string()).collect();
    let tests: Vec<TestRecommendation> = candidates.into_iter().map(|(_, _, rec)| rec).collect();

    Ok(TestsForReport {
        native: if graph.is_empty() {
            crate::native::discover_at(root, &[rel_path], line)
        } else {
            Vec::new()
        },
        version: 1,
        ok: true,
        command: "tests-for",
        path: rel_str,
        granularity: "package",
        owned: pkg.is_some(),
        package: pkg.as_deref().map(format_package),
        workspace_wide: affected.workspace_wide,
        targets,
        focused,
        tests,
        generated_inputs,
    })
}

/// The concrete declaration an alias (or direct target) resolves to, if the
/// chain is well-formed.
fn resolve_alias_target<'a>(graph: &'a TargetGraph, decl: &TargetDecl) -> Option<&'a TargetDecl> {
    interpret::resolve_decl(graph, decl).ok().map(|r| r.decl)
}

pub(crate) use anneal_query::local_sources;

// Trace only explicit source declarations. Workspace rules can discover
// additional files during analysis, so these are hints, not a full input set.
fn declared_sources(graph: &TargetGraph, source: &Label) -> Vec<String> {
    let mut todo = vec![source.base()];
    let mut visited = BTreeSet::new();
    let mut paths = BTreeSet::new();
    while let Some(label) = todo.pop() {
        if !visited.insert(label.clone()) {
            continue;
        }
        let Some(decl) = graph.get(&label) else {
            continue;
        };
        for file in local_sources(decl) {
            if let Some(path) = normalize_dest(file) {
                paths.insert(Path::new(label.package()).join(path).display().to_string());
            }
        }
        todo.extend(decl.deps.iter().map(Label::base));
    }
    paths.into_iter().collect()
}

fn target_generated_routes(
    graph: &TargetGraph,
    decl: &TargetDecl,
    configured: &[crate::materialize::Entry],
) -> Vec<GeneratedRoute> {
    filtered_routes(graph, decl, configured, |_, _, _| true)
}

// Only traverse transitive source declarations for routes in the result.
fn filtered_routes(
    graph: &TargetGraph,
    decl: &TargetDecl,
    configured: &[crate::materialize::Entry],
    include: impl Fn(&Label, Option<&str>, &str) -> bool,
) -> Vec<GeneratedRoute> {
    let mut routes = Vec::new();
    if decl.attrs.label("src").is_ok() {
        return routes; // The destination only exists inside an external tree.
    }
    for attr in ["data", "deps"] {
        let Some(AttrValue::LabelKeyedStringDict(pairs)) = decl.attrs.get(attr) else {
            continue;
        };
        for (source, raw_dest) in pairs {
            let Some(destination) = normalize_dest(raw_dest) else {
                continue;
            };
            let (producer, producer_kind) = match interpret::producer(graph, source) {
                Producer::SourceOnly => continue,
                Producer::Generated(concrete) => (
                    Some(concrete.label.base().to_string()),
                    Some(concrete.kind.clone()),
                ),
                Producer::Unidentifiable => (None, None),
            };
            let path = if decl.label.package().is_empty() {
                destination.clone()
            } else {
                format!("{}/{destination}", decl.label.package())
            };
            if !include(source, producer.as_deref(), &path) {
                continue;
            }
            let consumer = decl.label.base().to_string();
            let command = format!("anneal materialize {}", shell_arg(&consumer));
            routes.push(GeneratedRoute {
                declared_sources: declared_sources(graph, source),
                check: format!("{command} --check"),
                refresh: configured
                    .iter()
                    .any(|e| e.target == consumer)
                    .then(|| format!("{command} --refresh")),
                path,
                destination,
                attr,
                consumer,
                source: source.to_string(),
                producer,
                producer_kind,
            });
        }
    }
    sort_and_dedup_routes(&mut routes);
    routes
}

fn matching_generated_routes(
    root: &Path,
    graph: &TargetGraph,
    rel_str: &str,
) -> Result<Vec<GeneratedRoute>, String> {
    let rel = Path::new(rel_str);
    let configured = crate::materialize::entries(root)?;
    let mut matched = Vec::new();
    for decl in graph.targets() {
        matched.extend(filtered_routes(
            graph,
            decl,
            &configured,
            |source, _, path| {
                path == rel_str || (rel.starts_with(path) && route_may_be_directory(graph, source))
            },
        ));
    }
    sort_and_dedup_routes(&mut matched);
    Ok(matched)
}

fn route_may_be_directory(graph: &TargetGraph, source: &Label) -> bool {
    let Ok(resolved) = interpret::resolve(graph, source) else {
        return false;
    };
    let (concrete, pinned_sub) = (resolved.decl, resolved.subtarget());
    match concrete.kind.as_str() {
        "http_archive" | "github_repository" | "git_repository" | "patch_tree" | "overlay_tree"
        | "subtree" => true,
        "genrule" | "python_workspace" => {
            let has_dirs = concrete
                .attrs
                .string_list_opt("out_dirs")
                .ok()
                .is_some_and(|v| !v.is_empty());
            let multi_outs = concrete
                .attrs
                .string_list_opt("outs")
                .ok()
                .is_some_and(|v| v.len() > 1);
            has_dirs || multi_outs
        }
        "pnpm_workspace" | "npm_workspace" => {
            let Ok(Some(scripts)) = concrete.attrs.dict_opt("scripts") else {
                return false;
            };
            let script_is_dir = |spec: &AttrValue| -> bool {
                let Some(table) = spec.as_dict() else {
                    return false;
                };
                if table.get("kind").and_then(AttrValue::as_str) != Some("build") {
                    return false;
                }
                let has_dirs = table
                    .get("output_dirs")
                    .and_then(AttrValue::as_string_list)
                    .is_some_and(|v| !v.is_empty());
                let multi_outs = table
                    .get("outputs")
                    .and_then(AttrValue::as_string_list)
                    .is_some_and(|v| v.len() > 1);
                has_dirs || multi_outs
            };
            match pinned_sub {
                Some(name) => scripts.get(name).is_some_and(script_is_dir),
                None => scripts.values().any(script_is_dir),
            }
        }
        "cargo_workspace" => !pinned_sub.is_some_and(|sub| sub.starts_with("bin:")),
        _ => false,
    }
}

fn sort_and_dedup_routes(routes: &mut Vec<GeneratedRoute>) {
    routes.sort_by(|a, b| {
        a.path
            .cmp(&b.path)
            .then_with(|| a.consumer.cmp(&b.consumer))
            .then_with(|| a.attr.cmp(b.attr))
            .then_with(|| a.source.cmp(&b.source))
    });
    routes.dedup();
}

fn normalize_dest(dest: &str) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for comp in Path::new(dest).components() {
        match comp {
            Component::Normal(seg) => parts.push(seg.to_string_lossy().into_owned()),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

fn normalize_workspace_path(root: &Path, raw: &str) -> Result<(PathBuf, String), String> {
    if raw.is_empty() {
        return Err("path must not be empty".to_owned());
    }
    let raw_path = Path::new(raw);
    let candidate = if raw_path.is_absolute() {
        let cleaned = clean_absolute(raw_path);
        if let Ok(rel) = cleaned.strip_prefix(root) {
            rel.to_path_buf()
        } else {
            let canon_root = root
                .canonicalize()
                .map_err(|e| format!("cannot resolve workspace {}: {e}", root.display()))?;
            let canon_path = canonicalize_existing_prefix(&cleaned)
                .ok_or_else(|| format!("path {raw:?} is outside workspace {}", root.display()))?;
            canon_path
                .strip_prefix(&canon_root)
                .map_err(|_| format!("path {raw:?} is outside workspace {}", root.display()))?
                .to_path_buf()
        }
    } else {
        raw_path.to_path_buf()
    };

    let mut parts: Vec<OsString> = Vec::new();
    for comp in candidate.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => parts.push(seg.to_os_string()),
            Component::ParentDir => {
                if parts.pop().is_none() {
                    return Err(format!("path {raw:?} escapes workspace root"));
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(format!("invalid workspace path {raw:?}"));
            }
        }
    }
    if parts.is_empty() {
        return Err(format!(
            "path {raw:?} must name a file inside the workspace"
        ));
    }

    let mut rel_path = PathBuf::new();
    for part in &parts {
        rel_path.push(part);
    }
    let rel_str = parts
        .iter()
        .map(|s| s.to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    Ok((rel_path, rel_str))
}

fn clean_absolute(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::RootDir | Component::Prefix(_) | Component::Normal(_) => {
                out.push(comp.as_os_str());
            }
        }
    }
    out
}

fn canonicalize_existing_prefix(path: &Path) -> Option<PathBuf> {
    let mut existing = path.to_path_buf();
    let mut suffix: Vec<OsString> = Vec::new();
    while !existing.exists() {
        let name = existing.file_name()?.to_os_string();
        suffix.push(name);
        existing = existing.parent()?.to_path_buf();
    }
    let mut resolved = existing.canonicalize().ok()?;
    for part in suffix.into_iter().rev() {
        resolved.push(part);
    }
    Some(resolved)
}

fn query_path_for(root: &Path, rel: &Path) -> PathBuf {
    if root.join(rel).is_dir() {
        rel.join(anneal_loader::BUILD_FILE_NAME)
    } else {
        rel.to_path_buf()
    }
}

fn format_package(pkg: &str) -> String {
    format!("//{pkg}")
}

fn build_file_path(graph: &TargetGraph, pkg: &str) -> String {
    if let Some(path) = graph.build_file(pkg) {
        return path.to_owned();
    }
    anneal_loader::build_file_rel_path(pkg, anneal_loader::BUILD_FILE_NAME)
}

fn print_describe(report: &DescribeReport) {
    if !report.native.is_empty() {
        crate::native::print(&report.native);
        println!("Use `anneal plan` for Git changes or `anneal tests-for PATH` for one file.");
        if report.native.len() > 1 {
            println!("Run `anneal init --dry-run` to preview all detected starter targets and adoption notes at once.");
        }
        return;
    }
    if report.descriptions.is_empty() {
        println!("no targets found");
        if report.subject.is_none() {
            println!("Run `anneal init --dry-run` to preview starter BUILD targets without writing files.");
        }
        return;
    }
    for (idx, desc) in report.descriptions.iter().enumerate() {
        if idx > 0 {
            println!();
        }
        println!("{} [{}] ({})", desc.target, desc.kind, desc.build_file);
        if let Some(actual) = &desc.alias_actual {
            match &desc.resolved_target {
                Some(resolved) if resolved != actual => {
                    println!("  actual: {actual} -> {resolved}");
                }
                _ => println!("  actual: {actual}"),
            }
        }
        let supports = if desc.supports.is_empty() {
            "none".to_owned()
        } else {
            desc.supports.join(", ")
        };
        println!("  supports: {supports}");
        let deps = if desc.deps.is_empty() {
            "none".to_owned()
        } else {
            desc.deps.join(", ")
        };
        println!("  deps: {deps}");
        if !desc.generated_inputs.is_empty() {
            println!("  generated inputs:");
            for route in &desc.generated_inputs {
                println!("    {}", format_route_line(route, false));
            }
        }
        if !desc.commands.is_empty() {
            println!("  commands:");
            for cmd in &desc.commands {
                println!("    {}", cmd.command);
            }
        }
    }
}

fn print_deps(report: &DepsReport) {
    if report.deps.is_empty() {
        println!("deps of {} [{}]: none", report.target, report.kind);
    } else {
        println!(
            "deps of {} [{}] ({}):",
            report.target,
            report.kind,
            report.deps.len()
        );
        for dep in &report.deps {
            if dep.declared != dep.target {
                println!("  {} [{}] (via {})", dep.target, dep.kind, dep.declared);
            } else {
                println!("  {} [{}]", dep.target, dep.kind);
            }
        }
    }
    if !report.generated_inputs.is_empty() {
        println!("generated inputs:");
        for route in &report.generated_inputs {
            println!("  {}", format_route_line(route, false));
        }
    }
}

fn print_rdeps(report: &RdepsReport) {
    if report.rdeps.is_empty() {
        println!("rdeps of {} [{}]: none", report.target, report.kind);
    } else {
        println!(
            "rdeps of {} [{}] ({}):",
            report.target,
            report.kind,
            report.rdeps.len()
        );
        for dep in &report.rdeps {
            if dep.declared != report.target {
                println!("  {} [{}] (via {})", dep.target, dep.kind, dep.declared);
            } else {
                println!("  {} [{}]", dep.target, dep.kind);
            }
        }
    }
    if !report.generated_inputs.is_empty() {
        println!("routed to:");
        for route in &report.generated_inputs {
            println!("  {}", format_route_line(route, true));
        }
    }
}

fn print_owners(report: &OwnersReport) {
    println!("owners of {} (package-level)", report.path);
    if !report.owned {
        println!(
            "  unowned (no enclosing BUILD package; changes fall back to all workspace targets)"
        );
    } else {
        let pkg = report.package.as_deref().unwrap_or("//");
        let bf = report.build_file.as_deref().unwrap_or("BUILD");
        println!("  package: {pkg} ({bf})");
        if report.owners.is_empty() {
            println!("  targets: none");
        } else {
            println!("  targets ({}):", report.owners.len());
            for owner in &report.owners {
                println!("    {} [{}]", owner.target, owner.kind);
            }
        }
    }
    for reader in &report.enclosing_readers {
        println!("  enclosing rule may read this path  {reader}");
    }
    if !report.generated_inputs.is_empty() {
        println!("  generated input routes:");
        for route in &report.generated_inputs {
            println!("    {}", format_route_line(route, true));
        }
    }
}

fn print_tests_for(report: &TestsForReport) {
    if !report.native.is_empty() {
        println!("tests-for {}", report.path);
        crate::native::print(&report.native);
        return;
    }
    if report.workspace_wide {
        println!(
            "tests-for {} (unowned; workspace-wide fallback)",
            report.path
        );
    } else {
        let pkg = report.package.as_deref().unwrap_or("//");
        println!("tests-for {} (package {pkg})", report.path);
    }
    for selector in &report.focused {
        println!("  focused  {}", selector.command);
    }
    if report.tests.is_empty() {
        println!("  no test-capable targets affected");
    } else {
        for test in &report.tests {
            println!(
                "  {} [{}] — {}  ({})",
                test.target, test.kind, test.command, test.reason
            );
        }
    }
    if !report.generated_inputs.is_empty() {
        println!("  generated input routes:");
        for route in &report.generated_inputs {
            println!("    {}", format_route_line(route, true));
        }
    }
}

fn format_route_line(route: &GeneratedRoute, include_consumer: bool) -> String {
    let producer = match (&route.producer, &route.producer_kind) {
        (Some(p), Some(k)) if *p != route.source => format!("{} -> {p} [{k}]", route.source),
        (Some(p), Some(k)) => format!("{p} [{k}]"),
        (Some(p), None) => p.clone(),
        (None, _) => format!("{} (unidentified producer)", route.source),
    };
    let mut line = if include_consumer {
        format!(
            "{} <- {producer} (via {} {})",
            route.path, route.consumer, route.attr
        )
    } else {
        format!("{} <- {producer} ({})", route.path, route.attr)
    };
    if !route.declared_sources.is_empty() {
        let sources = &route.declared_sources;
        let shown = sources.len().min(6);
        line.push_str(&format!(
            "\n      declared sources: {}",
            sources[..shown].join(", ")
        ));
        if shown < sources.len() {
            line.push_str(&format!(" (+{} more, use --json)", sources.len() - shown));
        }
    }
    line.push_str(&format!("\n      check: {}", route.check));
    if let Some(refresh) = &route.refresh {
        line.push_str(&format!("\n      refresh: {refresh}"));
    }
    line
}
