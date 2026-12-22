//! Read-only native command advice for unconfigured or partially adopted
//! repositories. This module only renders commands; project scripts are never
//! executed during discovery.

mod coverage;
mod python;
mod web;

use crate::plan::shell_arg;
use anneal_loader::TargetGraph;
use anneal_rules::AttrValue;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Project {
    manifest: PathBuf,
    cwd: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    scope: Option<&'static str>,
    tests: Vec<Test>,
    #[serde(skip_serializing_if = "Option::is_none")]
    coverage: Option<coverage::Coverage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    managed: Option<Managed>,
    notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct Test {
    argv: Vec<String>,
    command: String,
    reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    kind: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scope: Option<&'static str>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    heuristic: bool,
}

impl Test {
    fn new(argv: Vec<String>, reason: &str) -> Self {
        let command = argv
            .iter()
            .map(|s| shell_arg(s))
            .collect::<Vec<_>>()
            .join(" ");
        Self {
            argv,
            command,
            reason: reason.into(),
            kind: Some("test"),
            scope: None,
            heuristic: false,
        }
    }

    fn with_kind(mut self, kind: &'static str) -> Self {
        self.kind = Some(kind);
        self
    }

    fn with_scope(mut self, scope: &'static str) -> Self {
        self.scope = Some(scope);
        self
    }
}

pub(crate) enum PartialScope<'a> {
    Full,
    Affected {
        changed: &'a [PathBuf],
        packages: &'a BTreeSet<PathBuf>,
        quick: bool,
    },
    Focused {
        packages: &'a BTreeSet<PathBuf>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct Managed {
    proposed_target: String,
    preview: String,
    setup: String,
    doctor: String,
    verify: String,
}

fn cargo(dir: &Path, changed: &[PathBuf]) -> Vec<Test> {
    let mut base = vec!["cargo".to_owned(), "test".to_owned()];
    if dir
        .join("Cargo.lock")
        .symlink_metadata()
        .is_ok_and(|m| m.is_file())
    {
        base.push("--locked".into());
    }
    let mut tests = Vec::new();
    for (args, downstream) in crate::member_tests::native(dir, changed) {
        let mut argv = base.clone();
        argv.extend(args);
        tests.push(
            Test::new(
                argv,
                if downstream {
                    "local dependent of a changed crate"
                } else {
                    "changed Cargo member"
                },
            )
            .with_scope("focused"),
        );
    }
    base.push("--workspace".into());
    tests.push(Test::new(base, "full Cargo workspace").with_scope("full"));
    tests
}

pub(crate) fn discover(root: &Path, changed: &[PathBuf]) -> Vec<Project> {
    discover_at(root, changed, None)
}

pub(crate) fn discover_at(root: &Path, changed: &[PathBuf], line: Option<u32>) -> Vec<Project> {
    let mut projects = Vec::new();
    let mut web_ancestors = BTreeMap::new();
    for candidate in crate::workspace::scan::projects(root) {
        let rel = &candidate.dir;
        let dir = root.join(rel);
        let local: Vec<_> = changed
            .iter()
            .filter_map(|p| p.strip_prefix(rel).ok().map(Path::to_owned))
            .collect();
        if !changed.is_empty() && local.is_empty() {
            continue;
        }
        let mut coverage = None;
        let tests = match candidate.manifest {
            "Cargo.toml" if candidate.starter.is_some() => cargo(&dir, &local),
            "pyproject.toml" => python::suggest(&dir, &local, line, &mut coverage),
            "package.json" => {
                web::suggest_cached(root, rel, &local, line, &mut coverage, &mut web_ancestors)
            }
            _ => Vec::new(),
        };
        if tests.is_empty() && candidate.starter.is_none() && !rel.as_os_str().is_empty() {
            continue;
        }
        projects.push(project(candidate, tests, coverage, line, None));
    }
    projects
}

fn project(
    candidate: crate::workspace::scan::Project,
    mut tests: Vec<Test>,
    coverage: Option<coverage::Coverage>,
    line: Option<u32>,
    scope: Option<&'static str>,
) -> Project {
    let rel = &candidate.dir;
    // A test with a matching basename or directory may exercise only a
    // fraction of the callers. Keep an edited test first, but promote
    // the project suite over filename guesses for source-only changes.
    tests.sort_by_key(|test| test.heuristic);
    let cwd = if rel.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        rel.clone()
    };
    let quoted = shell_arg(&cwd.to_string_lossy());
    if cwd != Path::new(".") {
        for test in &mut tests {
            test.command = format!("(cd {quoted} && {})", test.command);
        }
    }
    let managed = candidate.starter.filter(|_| scope.is_none()).map(|label| {
        let target = shell_arg(&label);
        Managed {
            proposed_target: label,
            preview: format!("anneal init --dry-run --only {quoted}"),
            setup: format!("anneal init --only {quoted}"),
            doctor: format!("anneal doctor {target}"),
            verify: format!("anneal verify {target}"),
        }
    });
    let mut notes = if scope.is_some() {
        Vec::new()
    } else {
        candidate.notes
    };
    if coverage.is_some() {
        notes.push(
            "Historical coverage can be stale or incomplete. Confirm with the project suite."
                .into(),
        );
    } else if let Some(n) = line {
        notes.push(format!(
            "No usable per-test coverage for line {n}. Showing file suggestions."
        ));
    }
    Project {
        manifest: rel.join(candidate.manifest),
        cwd,
        scope,
        tests,
        managed,
        coverage,
        notes,
    }
}

#[derive(Default)]
struct ManagedCoverage {
    cargo: BTreeSet<PathBuf>,
    python_test: BTreeSet<PathBuf>,
    node_scripts: BTreeMap<PathBuf, BTreeSet<String>>,
}

impl ManagedCoverage {
    fn from_graph(graph: &TargetGraph) -> Self {
        let mut cov = Self::default();
        for decl in graph.targets() {
            if decl.attrs.label("src").is_ok() {
                continue;
            }
            let pkg = PathBuf::from(decl.label.package());
            match decl.kind.as_str() {
                "cargo_workspace" => {
                    cov.cargo.insert(pkg);
                }
                "python_workspace"
                    if decl
                        .attrs
                        .string_list_opt("test")
                        .ok()
                        .is_some_and(|args| !args.is_empty()) =>
                {
                    cov.python_test.insert(pkg);
                }
                "pnpm_workspace" | "npm_workspace" => {
                    if let Ok(Some(scripts)) = decl.attrs.dict_opt("scripts") {
                        let entry = cov.node_scripts.entry(pkg).or_default();
                        for (name, spec) in scripts {
                            let Some(kind) = spec
                                .as_dict()
                                .and_then(|t| t.get("kind"))
                                .and_then(AttrValue::as_str)
                            else {
                                continue;
                            };
                            if matches!(kind, "test" | "build") {
                                entry.insert(name.clone());
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        cov
    }
}

fn owning_package<'a>(graph: &TargetGraph, dir: &'a Path) -> Option<&'a Path> {
    dir.ancestors()
        .find(|p| p.to_str().is_some_and(|s| graph.build_file(s).is_some()))
}

fn in_packages(
    graph: &TargetGraph,
    rel: &Path,
    packages: &BTreeSet<PathBuf>,
    ws_patterns: &[String],
) -> bool {
    if packages.contains(rel)
        || owning_package(graph, rel).is_some_and(|owner| packages.contains(owner))
    {
        return true;
    }
    packages.iter().any(|pkg| {
        if rel.as_os_str().is_empty() {
            !pkg.as_os_str().is_empty() && web::workspace_matches(ws_patterns, pkg)
        } else {
            pkg.starts_with(rel)
        }
    })
}

struct WebWorkspace {
    dir: PathBuf,
    patterns: Vec<String>,
    manager: String,
    tests: bool,
}

impl WebWorkspace {
    fn contains(&self, rel: &Path) -> bool {
        rel.strip_prefix(&self.dir)
            .is_ok_and(|sub| web::workspace_matches(&self.patterns, sub))
    }
}

fn local_changed(
    graph: &TargetGraph,
    rel: &Path,
    changed: &[PathBuf],
    ws_patterns: &[String],
) -> Vec<PathBuf> {
    changed
        .iter()
        .filter_map(|p| {
            let sub = p.strip_prefix(rel).ok()?;
            if let Some(owner) = p.parent().and_then(|dir| owning_package(graph, dir)) {
                if owner != rel && owner.starts_with(rel) {
                    let owner_sub = owner.strip_prefix(rel).unwrap_or(owner);
                    if !web::workspace_matches(ws_patterns, owner_sub) {
                        return None;
                    }
                }
            }
            Some(sub.to_owned())
        })
        .collect()
}

/// Discover native test/build commands that sit outside genuine managed
/// workspace test coverage in a partially adopted repository.
pub(crate) fn discover_partial(
    root: &Path,
    graph: &TargetGraph,
    scope: PartialScope<'_>,
) -> Vec<Project> {
    let cov = ManagedCoverage::from_graph(graph);
    let empty_scripts = BTreeSet::new();
    let mut js_workspaces: Vec<WebWorkspace> = Vec::new();
    let mut projects = Vec::new();

    for candidate in crate::workspace::scan::projects(root) {
        let rel = &candidate.dir;
        let dir = root.join(rel);

        // Suppress duplicates for genuine managed workspace test coverage
        // before doing any deeper directory scans.
        let mut pyproject_doc = None;
        match candidate.manifest {
            "Cargo.toml" if cov.cargo.contains(rel) => continue,
            "pyproject.toml" if cov.python_test.contains(rel) => continue,
            "pyproject.toml"
                if rel
                    .to_str()
                    .is_some_and(|pkg| crate::audit::shared_pytest_env(graph, pkg)) =>
            {
                if let Some(doc) = python::read_pyproject(&dir) {
                    if python::dependency_only_doc(&dir, &doc) {
                        continue;
                    }
                    pyproject_doc = Some(doc);
                }
            }
            _ => {}
        }

        let pkg_doc = if candidate.manifest == "package.json" {
            web::read_pkg(&dir)
        } else {
            None
        };
        let ws_patterns = pkg_doc
            .as_ref()
            .map(|pkg| web::workspaces_from_dir(&dir, pkg))
            .unwrap_or_default();

        let (local, proj_scope) = match &scope {
            PartialScope::Full => (Vec::new(), "full"),
            PartialScope::Affected {
                changed,
                packages,
                quick,
            } => {
                let local = local_changed(graph, rel, changed, &ws_patterns);
                if local.is_empty() && !in_packages(graph, rel, packages, &ws_patterns) {
                    continue;
                }
                (local, if *quick { "focused" } else { "affected" })
            }
            PartialScope::Focused { packages } => {
                if !in_packages(graph, rel, packages, &ws_patterns) {
                    continue;
                }
                (Vec::new(), "focused")
            }
        };

        let mut coverage = None;
        let tests = match candidate.manifest {
            "Cargo.toml" if candidate.eligible => cargo(&dir, &local),
            "pyproject.toml" => match pyproject_doc.as_ref() {
                Some(doc) => python::suggest_with_doc(&dir, doc, &local, None, &mut coverage),
                None => python::suggest(&dir, &local, None, &mut coverage),
            },
            "package.json" => {
                let Some(pkg) = pkg_doc.as_ref() else {
                    continue;
                };
                let skip = cov.node_scripts.get(rel).unwrap_or(&empty_scripts);
                let parent = js_workspaces.iter().rev().find(|ws| ws.contains(rel));
                // A workspace build alone says nothing about its members' tests.
                if parent.is_some_and(|ws| ws.tests) {
                    continue;
                }
                web::suggest_with_pkg(
                    &dir,
                    pkg,
                    &local,
                    None,
                    &mut coverage,
                    parent.is_none(),
                    skip,
                    parent.map(|ws| ws.manager.as_str()),
                )
            }
            _ => Vec::new(),
        };
        if tests.is_empty() {
            continue;
        }
        if candidate.manifest == "package.json" && !ws_patterns.is_empty() {
            js_workspaces.push(WebWorkspace {
                dir: rel.clone(),
                patterns: ws_patterns,
                manager: tests[0].argv[0].clone(),
                tests: tests.iter().any(|t| t.kind == Some("test")),
            });
        }

        projects.push(project(candidate, tests, coverage, None, Some(proj_scope)));
    }
    if let Some(first) = projects.first_mut() {
        if crate::materialize::entries(root).is_ok_and(|entries| entries.iter().any(|e| e.native()))
        {
            first.notes.insert(0, "Run anneal setup from the workspace root before using native tools that need generated files.".into());
        }
    }
    projects
}

/// Only exact matches can be removed. A focused test never replaces a suite.
pub(crate) fn exclude_executed(
    projects: &mut Vec<Project>,
    checks: &[crate::native_checks::Check],
) {
    for project in projects.iter_mut() {
        project.tests.retain(|test| {
            !checks
                .iter()
                .any(|c| c.cwd == project.cwd && c.argv == test.argv)
        });
    }
    projects.retain(|p| !p.tests.is_empty());
}

pub(crate) fn print_partial(projects: &[Project]) {
    if projects.is_empty() {
        return;
    }
    let scope = projects[0].scope.unwrap_or("affected");
    println!("Native project commands ({scope} scope)");
    println!("  Run these separately unless covered by custom checks.");
    for p in projects {
        print_project(p);
    }
}

pub(crate) fn print(projects: &[Project]) {
    if projects.is_empty() {
        return;
    }
    println!("Native test suggestions · no Anneal targets configured");
    for p in projects {
        print_project(p);
        if let Some(m) = &p.managed {
            println!("  Optional sandboxed verification and caching for eligible actions");
            println!("  Preview with `{}`", m.preview);
            println!(
                "  To opt in, run `{}`, then `{}` and `{}`",
                m.setup, m.doctor, m.verify
            );
        } else {
            println!("  No managed setup detected. See `anneal init --dry-run`.");
        }
    }
    println!("Suggestions only. Review project scripts before running them.");
}

fn print_project(p: &Project) {
    println!("{}", p.manifest.display());
    if p.tests.is_empty() {
        println!("  No native test command detected.");
    }
    for test in &p.tests {
        let caveat = if test.heuristic {
            " (may miss other callers)"
        } else {
            ""
        };
        println!("  {}  # {}{caveat}", test.command, test.reason);
    }
    if let Some(c) = &p.coverage {
        let location = c.line.map(|n| format!(":{n}")).unwrap_or_default();
        println!("  Recorded in {}", c.report);
        for link in &c.matches {
            println!(
                "    {}{}  →  {}  ({} {} hit)",
                link.source,
                location,
                link.test,
                link.lines,
                if link.lines == 1 { "line" } else { "lines" }
            );
        }
    }
    for note in &p.notes {
        println!("  note: {note}");
    }
}
