//! Static paths from source files to declared checks and tests. This is not
//! runtime line coverage. Never analyze rules or execute project queries here.
use super::{graph::GraphContext, scan, workflows, Basis, Finding, Severity};
use anneal_query::interpret;
use anneal_rules::AttrValue;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

#[derive(Default, Serialize, Deserialize, Clone, Debug, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Coverage {
    pub sources: usize,
    pub with_tests: usize,
    pub check_only: usize,
    pub uncovered: usize,
}

#[derive(Serialize, Debug)]
struct File {
    path: String,
    inputs: BTreeSet<String>,
    checks: BTreeSet<String>,
    tests: BTreeSet<String>,
    status: &'static str,
}

pub(super) fn is_source(path: &str) -> bool {
    // A newly added migration is easy to omit from a hand-maintained srcs
    // list. Restrict this check to migration directories to avoid SQL dumps.
    if path.ends_with(".sql") && path.split('/').any(|part| part == "migrations") {
        return true;
    }
    matches!(
        Path::new(path).extension().and_then(|s| s.to_str()),
        Some(
            "rs" | "py"
                | "pyi"
                | "js"
                | "jsx"
                | "mjs"
                | "cjs"
                | "ts"
                | "tsx"
                | "mts"
                | "cts"
                | "go"
                | "c"
                | "cc"
                | "cpp"
                | "h"
                | "hpp"
                | "proto"
                | "ncl"
                | "sh"
        )
    )
}

type Routes = (BTreeSet<String>, BTreeSet<String>);

// Scripts of one npm target run independently. A test that only reads
// test.mjs provides no evidence about a sibling generator's inputs.
#[derive(Default)]
struct ScriptPaths {
    check: bool,
    test: bool,
    consumers: BTreeSet<String>,
}

impl ScriptPaths {
    fn extend(&mut self, other: &Self) {
        self.check |= other.check;
        self.test |= other.test;
        self.consumers.extend(other.consumers.iter().cloned());
    }
}

#[derive(Default)]
struct NpmPaths {
    sweep: Option<ScriptPaths>,
    explicit: BTreeMap<String, ScriptPaths>,
}

fn npm_paths(ctx: &GraphContext, decl: &anneal_loader::TargetDecl) -> Option<NpmPaths> {
    let scripts = decl.attrs.dict_opt("scripts").ok()??;
    let common = decl.attrs.get("srcs").and_then(AttrValue::as_string_list);
    if common.is_none()
        && !scripts
            .values()
            .any(|s| s.as_dict().is_some_and(|s| s.contains_key("inputs")))
    {
        return None;
    }
    let check = ["check", "typecheck", "type-check", "check-types"]
        .into_iter()
        .find(|name| {
            scripts
                .get(*name)
                .and_then(AttrValue::as_dict)
                .and_then(|s| s.get("kind"))
                .and_then(AttrValue::as_str)
                == Some("build")
        });
    let consumers: Vec<_> = ctx
        .rdeps
        .get(&decl.label.to_string())
        .into_iter()
        .flatten()
        .filter_map(|r| ctx.graph.get(&anneal_core::Label::parse(&r.label).ok()?))
        .collect();
    let mut paths = NpmPaths::default();
    for (name, script) in scripts {
        let spec = script.as_dict()?;
        let kind = spec.get("kind")?.as_str()?;
        let mut routes = ScriptPaths {
            check: check == Some(name.as_str()),
            test: kind == "test",
            ..Default::default()
        };
        if kind == "build" {
            // Stamp-only actions are addressable by name, but do not
            // contribute files to the default provider.
            let exported = ["outputs", "output_dirs"].iter().any(|key| {
                spec.get(*key)
                    .and_then(AttrValue::as_string_list)
                    .is_some_and(|files| !files.is_empty())
            });
            for consumer in &consumers {
                if consumer.deps.iter().any(|dep| {
                    dep.base() == decl.label
                        && match dep.subtarget() {
                            None => exported,
                            Some("check") => routes.check,
                            Some(group) => group == name,
                        }
                }) {
                    routes.consumers.insert(consumer.label.to_string());
                }
            }
        }
        if let Some(inputs) =
            common.or_else(|| spec.get("inputs").and_then(AttrValue::as_string_list))
        {
            for path in inputs {
                paths
                    .explicit
                    .entry(scan::join_rel(decl.label.package(), path))
                    .or_default()
                    .extend(&routes);
            }
        } else {
            paths.sweep.get_or_insert_default().extend(&routes);
        }
    }
    Some(paths)
}

fn cargo_nested_standalone_excludes(root: &Path, pkg: &str, cargo_dirs: &[String]) -> Vec<String> {
    let nested: Vec<(&String, &str)> = cargo_dirs
        .iter()
        .filter_map(|dir| {
            let sub = if pkg.is_empty() {
                (!dir.is_empty()).then_some(dir.as_str())
            } else {
                dir.strip_prefix(pkg)
                    .and_then(|rest| rest.strip_prefix('/'))
                    .filter(|rest| !rest.is_empty())
            }?;
            Some((dir, sub))
        })
        .collect();
    if nested.is_empty() {
        return Vec::new();
    }

    let manifest_rel = scan::join_rel(pkg, "Cargo.toml");
    let root_doc = scan::read_bounded_text(root, &manifest_rel, scan::MAX_MANIFEST_BYTES)
        .and_then(|text| text.parse::<toml::Value>().ok());
    let ws_tbl = root_doc
        .as_ref()
        .and_then(|v| v.get("workspace"))
        .and_then(toml::Value::as_table);

    let str_list = |tbl: &toml::map::Map<String, toml::Value>, key: &str| -> Vec<String> {
        tbl.get(key)
            .and_then(toml::Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(toml::Value::as_str)
                    .map(|s| {
                        s.trim()
                            .trim_start_matches("./")
                            .trim_matches('/')
                            .to_owned()
                    })
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default()
    };

    let (has_workspace, members, ws_excludes) = match ws_tbl {
        Some(tbl) => (true, str_list(tbl, "members"), str_list(tbl, "exclude")),
        None => (false, Vec::new(), Vec::new()),
    };

    let mut excluded = Vec::new();
    for (dir, sub) in nested {
        if !has_workspace {
            excluded.push(dir.clone());
            continue;
        }
        if !ws_excludes.is_empty() && workflows::workspace_matches(&ws_excludes, sub) {
            excluded.push(dir.clone());
            continue;
        }
        if !members.is_empty() && workflows::workspace_matches(&members, sub) {
            continue;
        }
        let inherits = scan::read_bounded_text(
            root,
            &scan::join_rel(dir, "Cargo.toml"),
            scan::MAX_MANIFEST_BYTES,
        )
        .and_then(|text| text.parse::<toml::Value>().ok())
        .is_some_and(|val| workflows::cargo_inherits_workspace(&val));
        if !inherits {
            excluded.push(dir.clone());
        }
    }
    excluded
}

fn js_nested_standalone_excludes(
    root: &Path,
    pkg: &str,
    package_json_dirs: &[String],
) -> Vec<String> {
    let nested: Vec<(&String, &str)> = package_json_dirs
        .iter()
        .filter_map(|dir| {
            let sub = if pkg.is_empty() {
                (!dir.is_empty()).then_some(dir.as_str())
            } else {
                dir.strip_prefix(pkg)
                    .and_then(|rest| rest.strip_prefix('/'))
                    .filter(|rest| !rest.is_empty())
            }?;
            Some((dir, sub))
        })
        .collect();
    if nested.is_empty() {
        return Vec::new();
    }

    let manifest_rel = scan::join_rel(pkg, "package.json");
    let patterns = scan::read_bounded_text(root, &manifest_rel, scan::MAX_MANIFEST_BYTES)
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .map(|val| workflows::js_workspace_patterns(root, pkg, &val))
        .unwrap_or_default();

    let mut excluded = Vec::new();
    for (dir, sub) in nested {
        if patterns.is_empty() || !workflows::workspace_matches(&patterns, sub) {
            excluded.push(dir.clone());
        }
    }
    excluded
}

fn paths(root: &Path, ctx: &GraphContext, scan: &scan::WorkspaceScan) -> (Coverage, Vec<File>) {
    let mut direct = BTreeMap::<String, BTreeSet<String>>::new();
    let mut sweeping = BTreeMap::<String, Vec<(&str, String)>>::new();
    let mut scoped = BTreeMap::new();
    let mut excludes = BTreeMap::<String, Vec<String>>::new();
    let mut cargo_pkg_excludes = BTreeMap::<String, Vec<String>>::new();
    let mut js_pkg_excludes = BTreeMap::<String, Vec<String>>::new();
    let mut checks = BTreeSet::new();
    let mut tests = BTreeSet::new();
    for decl in ctx.graph.targets() {
        let label = decl.label.to_string();
        let pkg = decl.label.package();
        for operation in interpret::supports(&ctx.graph, decl) {
            match operation {
                "test" => {
                    tests.insert(label.clone());
                }
                "check" => {
                    checks.insert(label.clone());
                }
                _ => {}
            }
        }
        for rel in crate::discover::local_sources(decl) {
            if let Some(path) = scan::normalize_rel(rel) {
                direct
                    .entry(scan::join_rel(pkg, &path))
                    .or_default()
                    .insert(label.clone());
            }
        }
        if decl.attrs.get("src").is_none()
            && matches!(
                decl.kind.as_str(),
                "cargo_workspace" | "pnpm_workspace" | "npm_workspace"
            )
        {
            if decl.kind == "npm_workspace" {
                if let Some(paths) = npm_paths(ctx, decl) {
                    let sweep = paths.sweep.is_some();
                    scoped.insert(label.clone(), paths);
                    if !sweep {
                        continue;
                    }
                }
            }
            let mut prefixes = Vec::new();
            if decl.kind == "cargo_workspace" {
                prefixes.extend(
                    decl.attrs
                        .string_list_opt("exclude")
                        .unwrap_or_default()
                        .iter()
                        .map(|rel| scan::join_rel(pkg, rel)),
                );
                let nested = cargo_pkg_excludes.entry(pkg.to_owned()).or_insert_with(|| {
                    cargo_nested_standalone_excludes(root, pkg, &scan.cargo_dirs)
                });
                prefixes.extend(nested.iter().cloned());
            } else {
                let nested = js_pkg_excludes.entry(pkg.to_owned()).or_insert_with(|| {
                    js_nested_standalone_excludes(root, pkg, &scan.package_json_dirs)
                });
                prefixes.extend(nested.iter().cloned());
            }
            if !prefixes.is_empty() {
                excludes.insert(label.clone(), prefixes);
            }
            sweeping
                .entry(pkg.to_owned())
                .or_default()
                .push((&decl.kind, label));
        }
    }
    let mut cache = BTreeMap::<String, Routes>::new();
    let mut summary = Coverage::default();
    let mut files = Vec::new();
    for path in &scan.sources {
        let mut inputs = direct.remove(path).unwrap_or_default();
        // A workspace sweep stages other languages too. That alone is not
        // evidence that Cargo verifies a sibling Python or TypeScript file.
        let ext = Path::new(path)
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        for dir in Path::new(path).ancestors().skip(1) {
            for (kind, label) in sweeping
                .get(dir.to_str().unwrap_or_default())
                .into_iter()
                .flatten()
            {
                if excludes.get(label).is_some_and(|list| {
                    list.iter()
                        .any(|prefix| Path::new(path).starts_with(prefix))
                }) {
                    continue;
                }
                if matches!(
                    (*kind, ext),
                    ("cargo_workspace", "rs")
                        | (
                            "npm_workspace" | "pnpm_workspace",
                            "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs"
                        )
                ) {
                    inputs.insert(label.clone());
                }
            }
        }
        let mut file = File {
            path: path.clone(),
            inputs,
            checks: BTreeSet::new(),
            tests: BTreeSet::new(),
            status: "uncovered",
        };
        let mut seeds = BTreeSet::new();
        for label in &file.inputs {
            if let Some(paths) = scoped.get(label) {
                for routes in paths.sweep.iter().chain(paths.explicit.get(path)) {
                    if routes.test {
                        file.tests.insert(label.clone());
                    }
                    if routes.check {
                        file.checks.insert(label.clone());
                    }
                    seeds.extend(&routes.consumers);
                }
            } else {
                seeds.insert(label);
            }
        }
        for seed in seeds {
            let (check, test) = cache.entry(seed.clone()).or_insert_with(|| {
                let mut seen = BTreeSet::new();
                let mut todo = vec![seed.clone()];
                while let Some(item) = todo.pop() {
                    if seen.insert(item.clone()) {
                        todo.extend(
                            ctx.rdeps
                                .get(&item)
                                .into_iter()
                                .flatten()
                                .map(|r| r.label.clone()),
                        );
                    }
                }
                (
                    seen.intersection(&checks).cloned().collect(),
                    seen.intersection(&tests).cloned().collect(),
                )
            });
            file.checks.extend(check.iter().cloned());
            file.tests.extend(test.iter().cloned());
        }
        if !file.tests.is_empty() {
            summary.with_tests += 1;
            file.status = "test";
        } else if !file.checks.is_empty() {
            summary.check_only += 1;
            file.status = "check_only";
        } else {
            summary.uncovered += 1;
        }
        files.push(file);
    }
    summary.sources = files.len();
    (summary, files)
}

pub(super) fn inspect(
    root: &Path,
    ctx: &GraphContext,
    scan: &scan::WorkspaceScan,
    gaps: &mut Vec<Finding>,
) -> (Coverage, Vec<String>) {
    let (stats, files) = paths(root, ctx, scan);
    let mut packages = BTreeMap::<String, Vec<String>>::new();
    let mut uncovered = Vec::new();
    for file in files.into_iter().filter(|file| file.status == "uncovered") {
        uncovered.push(file.path.clone());
        let parent = Path::new(&file.path).parent().unwrap_or(Path::new(""));
        packages
            .entry(scan::display_dir(parent.to_str().unwrap_or_default()).to_string())
            .or_default()
            .push(file.path);
    }
    for (subject, paths) in packages {
        gaps.push(Finding {
            basis: Basis::Heuristic,
            severity: Severity::High,
            code: "uncovered_sources",
            subject,
            summary: format!(
                "{} source file(s) have no recognized path to a managed test or check",
                paths.len()
            ),
            evidence: paths.into_iter().take(10).collect(),
            suggestion: "Run anneal coverage for individual paths. Declare sources on a test or check, or route the producer to a tested consumer.".into(),
        });
    }
    uncovered.sort();
    uncovered.dedup();
    (stats, uncovered)
}

pub(crate) fn run(root: &Path, json: bool, gaps_only: bool) -> Result<i32, String> {
    let (git, raw_walk, ctx_res) = std::thread::scope(|s| {
        let git_handle = s.spawn(|| scan::GitState::detect(root));
        let walk_handle = s.spawn(|| scan::walk_workspace_tree(root));
        let ctx_res = GraphContext::load(root, false);
        let git = git_handle
            .join()
            .unwrap_or_else(|_| scan::GitState::detect(root));
        let raw_walk = walk_handle
            .join()
            .unwrap_or_else(|_| scan::walk_workspace_tree(root));
        (git, raw_walk, ctx_res)
    });
    let ctx = ctx_res?;
    let (scan, _) = scan::finalize_scan(root, raw_walk, git, &[], false);
    let (summary, mut files) = paths(root, &ctx, &scan);
    if gaps_only {
        files.retain(|f| f.status == "uncovered");
    }
    if json {
        println!(
            "{}",
            serde_json::json!({"version":1,"command":"coverage","ok":true,"kind":"declared_paths","summary":summary,"scan":scan.stats,"files":files})
        );
    } else {
        println!(
            "Declared verification paths · {} sources, {} reach tests, {} check only, {} uncovered",
            summary.sources, summary.with_tests, summary.check_only, summary.uncovered
        );
        for f in files {
            let routes = f
                .tests
                .union(&f.checks)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            println!("  {:<11} {}  {}", f.status, f.path.escape_debug(), routes);
        }
        if scan.stats.truncated {
            println!("Partial inventory. The scan reached a safety bound.");
        }
        println!("Static estimates only. Use anneal tests-for <file> --line <n> for recorded line evidence.");
    }
    Ok(0)
}
