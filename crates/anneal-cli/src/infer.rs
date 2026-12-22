//! `anneal --infer`: opt-in manifest inference without writing BUILD files.
//!
//! Inference reuses `anneal init`'s scaffolding scan ([`crate::workspace::scan::scan_for_inference`])
//! to produce, per directory, the exact starter `BUILD` source `anneal init` would write
//! (Cargo, pnpm, npm and uv-locked Python workspaces, plus `init`'s Nickel starters).
//! Those sources are installed as in-memory **virtual packages** in `anneal-loader`
//! for the lifetime of the command, so every graph consumer (`plan`, `verify`,
//! `describe`, `build`, ...) lowers them into the same [`anneal_loader::TargetGraph`]
//! an explicit checkout would produce. Nothing is written to the checkout, nothing
//! from the manifests is executed, and Git is not consulted.
//!
//! Explicit Starlark always wins, per package: a directory with a regular `BUILD` or
//! `BUILD.anneal` is never inferred (the loader resolves disk first as well).
//!
//! Inference **fails safe**: in [`InferMode::Strict`] (the default) any detected
//! manifest that cannot be modeled faithfully is an error rather than a silent gap a
//! later `verify` would mistake for coverage. [`InferMode::Partial`] proceeds, reports
//! the gaps, and still refuses to infer packages whose sandbox would be misleading
//! (dependencies on paths outside the package, invalid starters).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anneal_loader::{
    install_virtual_packages, load_package_str, VirtualPackage, VirtualPackagesGuard,
    BUILD_FILE_NAME, BUILD_FILE_NAMES,
};
use anneal_rules::builtin_rules;
use serde::Serialize;

use crate::workspace::scan;

/// How to treat manifests inference cannot model.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum InferMode {
    /// Refuse to run when any detected manifest is left unmodeled.
    #[default]
    Strict,
    /// Infer what is safe, report every gap, and continue.
    Partial,
}

#[derive(Debug, Clone, Serialize)]
pub struct InferredTarget {
    pub label: String,
    pub rule: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct InferredPackage {
    /// `/`-separated package path (`""` for the workspace root).
    pub package: String,
    /// The path the virtual source stands in for (never created).
    pub build_file: String,
    /// Workspace-relative manifests the package was inferred from.
    pub manifests: Vec<String>,
    pub targets: Vec<InferredTarget>,
    /// Explicit packages nested inside this package's directory. Their files are
    /// also part of this inferred package's source tree (as with `anneal init`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub contains_explicit: Vec<String>,
    /// The Starlark the virtual package evaluates (what `anneal init` would write).
    pub source: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExplicitWin {
    pub package: String,
    pub build_file: String,
    /// Manifests in that directory that were therefore **not** inferred.
    pub manifests: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Gap {
    /// `scan_truncated`, `refused`, `unmodeled`, `invalid_directory`,
    /// `outside_package`, `command_not_modeled`, `build_symlink`, or `invalid_starter`.
    pub kind: &'static str,
    pub path: String,
    pub message: String,
    /// True when the gap kept an otherwise inferable package out of the graph.
    pub excluded_package: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct InferReport {
    pub mode: InferMode,
    pub inferred: Vec<InferredPackage>,
    pub explicit_wins: Vec<ExplicitWin>,
    pub gaps: Vec<Gap>,
    pub limitations: Vec<&'static str>,
}

/// Always-on caveats of inferred graphs (also in `docs/manifest-inference.md`).
pub const LIMITATIONS: &[&str] = &[
    "inferred packages exist only for this process: `--base`/`--since` history and other tools see committed BUILD files only",
    "inferred source trees lack the BUILD (and anneal.toml) files an `anneal init` checkout would contain, so some action keys (not the target graph) differ from that checkout",
    "the manifest scan stops at depth 4 / 512 directories, like `anneal init`",
    "toolchains are not pinned by inference; rules resolve them as for explicit BUILD files",
];

impl InferReport {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or(serde_json::Value::Null)
    }

    /// Gaps rendered for humans, one per line.
    fn render_gaps(&self) -> String {
        self.gaps
            .iter()
            .map(|g| format!("  - [{}] {}: {}", g.kind, g.path, g.message))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Keeps inferred packages installed in the loader; dropping it uninstalls them.
#[derive(Debug)]
pub struct Activation {
    report: InferReport,
    _guard: VirtualPackagesGuard,
}

impl Activation {
    pub fn report(&self) -> &InferReport {
        &self.report
    }
}

/// Infer, install the virtual packages for `root`, and print a summary to stderr.
pub fn activate(root: &Path, mode: InferMode) -> Result<Activation, String> {
    let report = infer(root, mode)?;
    let guard = install(root, &report)?;
    for line in summary_lines(&report) {
        eprintln!("{line}");
    }
    Ok(Activation {
        report,
        _guard: guard,
    })
}

/// Install `report`'s inferred packages for `root` without printing.
pub fn install(root: &Path, report: &InferReport) -> Result<VirtualPackagesGuard, String> {
    let mut packages = Vec::with_capacity(report.inferred.len());
    for pkg in &report.inferred {
        let name = Path::new(&pkg.build_file)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(BUILD_FILE_NAME);
        let origin = format!("inferred from {}", pkg.manifests.join(", "));
        packages.push(
            VirtualPackage::new(pkg.package.clone(), name, origin, pkg.source.clone())
                .map_err(|e| e.to_string())?,
        );
    }
    install_virtual_packages(root, packages).map_err(|e| e.to_string())
}

/// Compute the inferred packages for `root`. Pure: installs and prints nothing.
pub fn infer(root: &Path, mode: InferMode) -> Result<InferReport, String> {
    if !root.is_dir() {
        return Err(format!("missing workspace directory {}", root.display()));
    }
    let scan = scan::scan_for_inference(root);
    let registry = builtin_rules();

    let mut gaps = Vec::new();
    if scan.scan_truncated {
        gaps.push(Gap {
            kind: "scan_truncated",
            path: ".".into(),
            message: format!(
                "the manifest scan stopped at its safety cap ({} directories scanned, max depth {}); deeper manifests were not inferred",
                scan.scanned_dirs, scan.max_depth
            ),
            excluded_package: false,
        });
    }
    for note in &scan.notes {
        if note.contains("is not a valid Anneal package segment") {
            gaps.push(Gap {
                kind: "invalid_directory",
                path: note.split('`').nth(1).unwrap_or_default().to_owned(),
                message: note.clone(),
                excluded_package: false,
            });
        }
    }

    // Manifests per directory that produced starter targets.
    let mut manifests_by_dir: BTreeMap<PathBuf, Vec<String>> = BTreeMap::new();
    for project in &scan.projects {
        if project.eligible {
            manifests_by_dir
                .entry(project.dir.clone())
                .or_default()
                .push(rel_join(&project.dir, project.manifest));
        }
    }

    // Explicit packages among the scanned directories (for overlap notes and gaps).
    let explicit_dirs: BTreeSet<PathBuf> = scan
        .discovered_dirs
        .iter()
        .filter(|dir| explicit_build_file(&root.join(dir)).is_some())
        .cloned()
        .collect();

    let mut inferred = Vec::new();
    let mut explicit_wins = Vec::new();
    for (build_rel, file) in &scan.planned {
        let content = &file.content;
        let dir = build_rel.parent().unwrap_or(Path::new("")).to_path_buf();
        let package = package_path(&dir);
        let abs = root.join(&dir);
        let mut manifests = manifests_by_dir.get(&dir).cloned().unwrap_or_default();
        if file
            .targets
            .iter()
            .any(|target| target.rule == "nickel_eval")
        {
            manifests.push(rel_join(&dir, "*.ncl"));
        }
        if let Some(existing) = explicit_build_file(&abs) {
            explicit_wins.push(ExplicitWin {
                package,
                build_file: rel_join(&dir, existing),
                manifests,
            });
            continue;
        }
        if let Some(name) = BUILD_FILE_NAMES
            .iter()
            .find(|n| abs.join(n).symlink_metadata().is_ok_and(|m| m.is_symlink()))
        {
            gaps.push(Gap {
                kind: "build_symlink",
                path: rel_join(&dir, name),
                message: "a symlinked build file is neither loaded nor overridden; replace it with a regular file".into(),
                excluded_package: true,
            });
            continue;
        }
        let build_file = build_rel.to_string_lossy().replace('\\', "/");
        let graph = match load_package_str(
            &package,
            &format!("{build_file} [inferred]"),
            content,
            &registry,
        ) {
            Ok(graph) => graph,
            Err(error) => {
                gaps.push(Gap {
                    kind: "invalid_starter",
                    path: build_file,
                    message: error.message().to_owned(),
                    excluded_package: true,
                });
                continue;
            }
        };
        let targets = graph
            .targets()
            .map(|d| InferredTarget {
                label: d.label.to_string(),
                rule: d.kind.clone(),
            })
            .collect();
        let contains_explicit = explicit_dirs
            .iter()
            .filter(|e| e.as_path() != dir && e.starts_with(&dir))
            .map(|e| format!("//{}", package_path(e)))
            .collect();
        inferred.push(InferredPackage {
            package,
            build_file,
            manifests,
            targets,
            contains_explicit,
            source: content.clone(),
        });
    }

    // A dependency on a path outside the package is absent from the hermetic
    // sandbox: the inferred target would fail or, worse, test something else.
    let mut misleading: BTreeSet<String> = BTreeSet::new();
    for dep in &scan.cross_package_deps {
        let owner = inferred
            .iter()
            .filter(|p| dep.from_dir.starts_with(Path::new(&p.package)))
            .max_by_key(|p| p.package.len());
        let excluded = owner.is_some();
        if let Some(owner) = owner {
            misleading.insert(owner.package.clone());
        }
        gaps.push(Gap {
            kind: "outside_package",
            path: scan::display_rel(&dep.from_dir),
            message: format!("{} ({} → `{}`)", dep.detail, dep.ecosystem, dep.to_path),
            excluded_package: excluded,
        });
    }
    inferred.retain(|p| !misleading.contains(&p.package));

    // An emitted starter that dropped a test or check command would let `verify`
    // pass without running it: report it instead of implying coverage.
    for project in &scan.projects {
        if !project.eligible || dir_has_explicit(root, &project.dir) {
            continue;
        }
        for note in &project.notes {
            let dropped = (note.contains("skipped `") && note.contains(" script ("))
                || note.contains("omitted `test` attribute");
            if dropped {
                gaps.push(Gap {
                    kind: "command_not_modeled",
                    path: rel_join(&project.dir, project.manifest),
                    message: note.clone(),
                    excluded_package: false,
                });
            }
        }
    }
    for project in &scan.projects {
        if project.eligible
            || explicit_dirs.contains(&project.dir)
            || dir_has_explicit(root, &project.dir)
        {
            continue;
        }
        let reason = if project.notes.is_empty() {
            "not modeled by any built-in rule".to_owned()
        } else {
            project.notes.join(" ")
        };
        gaps.push(Gap {
            kind: "refused",
            path: rel_join(&project.dir, project.manifest),
            message: reason,
            excluded_package: false,
        });
    }
    for manifest in &scan.unmodeled_manifests {
        if dir_has_explicit(root, &manifest.dir) {
            continue;
        }
        gaps.push(Gap {
            kind: "unmodeled",
            path: rel_join(&manifest.dir, manifest.manifest),
            message: format!("{} {}", manifest.reason, manifest.next_step),
            excluded_package: false,
        });
    }

    let report = InferReport {
        mode,
        inferred,
        explicit_wins,
        gaps,
        limitations: LIMITATIONS.to_vec(),
    };

    if mode == InferMode::Strict && !report.gaps.is_empty() {
        return Err(format!(
            "--infer refused: {} manifest(s) cannot be inferred faithfully, so an inferred graph would under-report coverage:\n{}\n\
             Write explicit BUILD files for them (`anneal init --dry-run` previews starters), or pass `--infer=partial` to proceed without them.",
            report.gaps.len(),
            report.render_gaps()
        ));
    }
    if report.inferred.is_empty() && !scan.existing_build && explicit_dirs.is_empty() {
        let mut message = String::from(
            "--infer found no Cargo, pnpm, npm or uv-locked Python project to infer and no explicit BUILD files",
        );
        if !report.gaps.is_empty() {
            message.push_str(":\n");
            message.push_str(&report.render_gaps());
        }
        return Err(message);
    }
    Ok(report)
}

/// Human summary (stderr): what was inferred, where explicit files won, and gaps.
pub fn summary_lines(report: &InferReport) -> Vec<String> {
    let mut lines = Vec::new();
    let targets: usize = report.inferred.iter().map(|p| p.targets.len()).sum();
    lines.push(format!(
        "infer: {} target(s) in {} package(s) inferred in memory (no files written; explicit BUILD files win)",
        targets,
        report.inferred.len()
    ));
    for pkg in &report.inferred {
        for target in &pkg.targets {
            lines.push(format!(
                "  {}  {}  (from {})",
                target.label,
                target.rule,
                pkg.manifests.join(", ")
            ));
        }
        if !pkg.contains_explicit.is_empty() {
            lines.push(format!(
                "    note: also contains explicit package(s) {}",
                pkg.contains_explicit.join(", ")
            ));
        }
    }
    for win in &report.explicit_wins {
        lines.push(format!(
            "infer: kept explicit {} (not inferring {})",
            win.build_file,
            win.manifests.join(", ")
        ));
    }
    if !report.gaps.is_empty() {
        lines.push(format!(
            "infer: {} gap(s) not covered by the graph:",
            report.gaps.len()
        ));
        lines.push(report.render_gaps());
    }
    lines
}

fn explicit_build_file(dir: &Path) -> Option<&'static str> {
    // Disk only: an installed overlay must not count as explicit.
    BUILD_FILE_NAMES
        .iter()
        .copied()
        .find(|n| dir.join(n).symlink_metadata().is_ok_and(|m| m.is_file()))
}

fn dir_has_explicit(root: &Path, rel: &Path) -> bool {
    explicit_build_file(&root.join(rel)).is_some()
}

fn package_path(rel: &Path) -> String {
    rel.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

fn rel_join(dir: &Path, file: &str) -> String {
    if dir.as_os_str().is_empty() {
        file.to_owned()
    } else {
        format!("{}/{file}", package_path(dir))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anneal_loader::{load_closure, load_workspace, TargetGraph};
    use std::fs;

    fn put(root: &Path, rel: &str, text: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// Cargo (root) + npm (`web/`) + uv-locked Python (`py/`) + pnpm (`ui/`).
    fn polyglot(root: &Path) {
        put(
            root,
            "Cargo.toml",
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        put(
            root,
            "Cargo.lock",
            "version = 4\n\n[[package]]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        );
        put(root, "src/lib.rs", "pub fn answer() -> u32 { 42 }\n");
        put(
            root,
            "web/package.json",
            r#"{"name":"web","version":"1.0.0","scripts":{"test":"node --test"}}"#,
        );
        put(
            root,
            "web/package-lock.json",
            r#"{"name":"web","version":"1.0.0","lockfileVersion":3,"requires":true,"packages":{"":{"name":"web","version":"1.0.0"}}}"#,
        );
        put(
            root,
            "web/basic.test.js",
            "require('node:test')('ok', () => {});\n",
        );
        put(
            root,
            "ui/package.json",
            r#"{"name":"ui","version":"1.0.0","packageManager":"pnpm@9.0.0","scripts":{"typecheck":"tsc --noEmit","test":"vitest run"}}"#,
        );
        put(root, "ui/pnpm-lock.yaml", "lockfileVersion: '9.0'\n");
        put(
            root,
            "py/pyproject.toml",
            "[project]\nname = \"pydemo\"\nversion = \"1.0.0\"\nrequires-python = \">=3.10\"\n",
        );
        put(
            root,
            "py/uv.lock",
            "version = 1\nrevision = 3\nrequires-python = \">=3.10\"\n\n[[package]]\nname = \"pydemo\"\nversion = \"1.0.0\"\nsource = { virtual = \".\" }\n",
        );
        put(root, "py/src/pydemo/__init__.py", "ANSWER = 42\n");
        put(
            root,
            "py/tests/test_demo.py",
            "import pydemo, unittest\n\nclass T(unittest.TestCase):\n    def test_a(self):\n        self.assertEqual(pydemo.ANSWER, 42)\n",
        );
    }

    fn listing(root: &Path) -> Vec<String> {
        fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
            let mut entries: Vec<_> = fs::read_dir(dir).unwrap().flatten().collect();
            entries.sort_by_key(|e| e.file_name());
            for entry in entries {
                let path = entry.path();
                out.push(path.strip_prefix(root).unwrap().display().to_string());
                if entry.file_type().unwrap().is_dir() {
                    walk(root, &path, out);
                }
            }
        }
        let mut out = Vec::new();
        walk(root, root, &mut out);
        out
    }

    fn copy_tree(from: &Path, to: &Path) {
        for rel in listing(from) {
            let src = from.join(&rel);
            if src.is_dir() {
                fs::create_dir_all(to.join(&rel)).unwrap();
            } else {
                fs::copy(&src, to.join(&rel)).unwrap();
            }
        }
    }

    /// Everything the analyzer consumes from a target declaration.
    fn normalized(graph: &TargetGraph) -> Vec<String> {
        graph
            .targets()
            .map(|d| {
                format!(
                    "{} {} {:?} {:?} build_file={:?}",
                    d.label,
                    d.kind,
                    d.attrs,
                    d.deps,
                    graph.build_file(d.label.package())
                )
            })
            .collect()
    }

    #[test]
    fn inferred_graph_matches_the_graph_init_would_write_and_writes_nothing() {
        let inferred_ws = tempfile::tempdir().unwrap();
        let explicit_ws = tempfile::tempdir().unwrap();
        polyglot(inferred_ws.path());
        copy_tree(inferred_ws.path(), explicit_ws.path());
        let before = listing(inferred_ws.path());

        // Explicit baseline: the files `anneal init` writes, loaded from disk.
        crate::init::run_with_report(explicit_ws.path(), false, false, None, None).unwrap();
        let explicit = load_workspace(explicit_ws.path(), &builtin_rules()).unwrap();
        assert!(explicit.len() >= 4, "{:?}", normalized(&explicit));

        let report = infer(inferred_ws.path(), InferMode::Strict).unwrap();
        assert!(report.gaps.is_empty(), "{:?}", report.gaps);
        let guard = install(inferred_ws.path(), &report).unwrap();
        let graph = load_workspace(inferred_ws.path(), &builtin_rules()).unwrap();
        assert_eq!(normalized(&graph), normalized(&explicit));
        for decl in graph.targets() {
            assert!(graph.virtual_origin(decl.label.package()).is_some());
            assert!(explicit.virtual_origin(decl.label.package()).is_none());
        }
        // On-demand closure loading resolves the same virtual packages.
        let label = anneal_core::Label::parse("//py:pydemo").unwrap();
        let closure = load_closure(inferred_ws.path(), &label, &builtin_rules()).unwrap();
        assert!(closure.get(&label).is_some());
        assert_eq!(
            anneal_query::owner(inferred_ws.path(), Path::new("web/basic.test.js")).as_deref(),
            Some("web")
        );

        drop(guard);
        assert_eq!(listing(inferred_ws.path()), before, "inference wrote files");
        // Default behavior: without the overlay nothing is loadable or owned.
        assert!(load_workspace(inferred_ws.path(), &builtin_rules())
            .unwrap()
            .is_empty());
        assert_eq!(
            anneal_query::owner(inferred_ws.path(), Path::new("web/basic.test.js")),
            None
        );
    }

    #[test]
    fn explicit_build_wins_for_its_package_only() {
        let ws = tempfile::tempdir().unwrap();
        polyglot(ws.path());
        put(
            ws.path(),
            "web/BUILD",
            "filegroup(name = \"mine\", srcs = [\"basic.test.js\"])\n",
        );
        let report = infer(ws.path(), InferMode::Strict).unwrap();
        assert_eq!(report.explicit_wins.len(), 1);
        assert_eq!(report.explicit_wins[0].build_file, "web/BUILD");
        assert_eq!(report.explicit_wins[0].manifests, ["web/package.json"]);
        assert!(report.inferred.iter().all(|p| p.package != "web"));
        let root_pkg = report
            .inferred
            .iter()
            .find(|p| p.package.is_empty())
            .unwrap();
        assert_eq!(root_pkg.contains_explicit, ["//web"]);

        let _guard = install(ws.path(), &report).unwrap();
        let graph = load_workspace(ws.path(), &builtin_rules()).unwrap();
        let labels: Vec<String> = graph.targets().map(|d| d.label.to_string()).collect();
        assert!(labels.contains(&"//web:mine".to_owned()), "{labels:?}");
        assert!(!labels.contains(&"//web:web".to_owned()), "{labels:?}");
        assert!(labels.contains(&"//:demo".to_owned()), "{labels:?}");
        assert_eq!(graph.virtual_origin("web"), None);
        assert_eq!(graph.build_file("web"), Some("web/BUILD"));
    }

    #[test]
    fn strict_refuses_unmodeled_manifests_and_partial_reports_them() {
        let ws = tempfile::tempdir().unwrap();
        polyglot(ws.path());
        put(ws.path(), "svc/go.mod", "module example.com/svc\n");
        put(
            ws.path(),
            "app/package.json",
            r#"{"name":"app","scripts":{"test":"node --test"}}"#,
        );
        let err = infer(ws.path(), InferMode::Strict).unwrap_err();
        assert!(err.contains("[unmodeled] svc/go.mod"), "{err}");
        assert!(err.contains("[refused] app/package.json"), "{err}");
        assert!(err.contains("--infer=partial"), "{err}");

        let report = infer(ws.path(), InferMode::Partial).unwrap();
        let kinds: Vec<_> = report
            .gaps
            .iter()
            .map(|g| (g.kind, g.path.as_str()))
            .collect();
        assert!(kinds.contains(&("unmodeled", "svc/go.mod")), "{kinds:?}");
        assert!(
            kinds.contains(&("refused", "app/package.json")),
            "{kinds:?}"
        );
        assert_eq!(report.inferred.len(), 4);
        // An explicit BUILD in the gap's directory makes the user responsible for it.
        put(
            ws.path(),
            "svc/BUILD",
            "filegroup(name = \"go\", srcs = [\"go.mod\"])\n",
        );
        put(
            ws.path(),
            "app/BUILD",
            "filegroup(name = \"app\", srcs = [])\n",
        );
        assert!(infer(ws.path(), InferMode::Strict).unwrap().gaps.is_empty());
    }

    #[test]
    fn dropped_test_scripts_are_gaps_not_silent_coverage() {
        let ws = tempfile::tempdir().unwrap();
        polyglot(ws.path());
        put(
            ws.path(),
            "web/package.json",
            r#"{"name":"web","version":"1.0.0","scripts":{"check":"tsc --noEmit","test":"jest --watch"}}"#,
        );
        let err = infer(ws.path(), InferMode::Strict).unwrap_err();
        assert!(
            err.contains("[command_not_modeled] web/package.json"),
            "{err}"
        );
        let report = infer(ws.path(), InferMode::Partial).unwrap();
        assert!(report.inferred.iter().any(|p| p.package == "web"));
    }

    #[test]
    fn packages_reaching_outside_their_directory_are_never_inferred() {
        let ws = tempfile::tempdir().unwrap();
        polyglot(ws.path());
        put(
            ws.path(),
            "web/package.json",
            r#"{"name":"web","version":"1.0.0","dependencies":{"shared":"file:../shared"},"scripts":{"test":"node --test"}}"#,
        );
        let err = infer(ws.path(), InferMode::Strict).unwrap_err();
        assert!(err.contains("[outside_package] web"), "{err}");
        let report = infer(ws.path(), InferMode::Partial).unwrap();
        assert!(
            report.inferred.iter().all(|p| p.package != "web"),
            "{report:?}"
        );
        let gap = report
            .gaps
            .iter()
            .find(|g| g.kind == "outside_package")
            .unwrap();
        assert!(gap.excluded_package);
    }

    #[test]
    fn nothing_to_infer_is_an_error() {
        let ws = tempfile::tempdir().unwrap();
        put(ws.path(), "README.md", "hi\n");
        let err = infer(ws.path(), InferMode::Partial).unwrap_err();
        assert!(
            err.contains("no Cargo, pnpm, npm or uv-locked Python project"),
            "{err}"
        );
    }
}
