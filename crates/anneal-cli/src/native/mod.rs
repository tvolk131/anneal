//! Advice for a repository without declared targets. This module only renders
//! commands. In particular, package scripts are never evaluated by discovery.

mod coverage;
mod python;
mod web;

use crate::plan::shell_arg;
use serde::Serialize;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Project {
    manifest: PathBuf,
    cwd: PathBuf,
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
            heuristic: false,
        }
    }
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
        tests.push(Test::new(
            argv,
            if downstream {
                "local dependent of a changed crate"
            } else {
                "changed Cargo member"
            },
        ));
    }
    base.push("--workspace".into());
    tests.push(Test::new(base, "full Cargo workspace"));
    tests
}

pub(crate) fn discover(root: &Path, changed: &[PathBuf]) -> Vec<Project> {
    discover_at(root, changed, None)
}

pub(crate) fn discover_at(root: &Path, changed: &[PathBuf], line: Option<u32>) -> Vec<Project> {
    let mut projects = Vec::new();
    for candidate in crate::init::projects(root) {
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
        let mut tests = match candidate.manifest {
            "Cargo.toml" if candidate.starter.is_some() => cargo(&dir, &local),
            "pyproject.toml" => python::suggest(&dir, &local, line, &mut coverage),
            "package.json" => web::suggest(&dir, &local, line, &mut coverage),
            _ => Vec::new(),
        };
        if tests.is_empty() && candidate.starter.is_none() && !rel.as_os_str().is_empty() {
            continue;
        }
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
        let managed = candidate.starter.map(|label| {
            let target = shell_arg(&label);
            Managed {
                proposed_target: label,
                preview: format!("anneal init --dry-run --only {quoted}"),
                setup: format!("anneal init --only {quoted}"),
                doctor: format!("anneal doctor {target}"),
                verify: format!("anneal verify {target}"),
            }
        });
        let mut notes = candidate.notes;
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
        projects.push(Project {
            manifest: rel.join(candidate.manifest),
            cwd,
            tests,
            managed,
            coverage,
            notes,
        });
    }
    projects
}

pub(crate) fn print(projects: &[Project]) {
    if projects.is_empty() {
        return;
    }
    println!("Native test suggestions · no Anneal targets configured");
    for p in projects {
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
