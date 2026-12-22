//! Native workflow discovery and gap analysis against the Anneal target graph.
//!
//! Covers Cargo, Python (`pytest` / `unittest` / `uv.lock` / extended
//! `python_workspace`), JS/TS (`npm_workspace` / `pnpm_workspace` / Yarn / Bun),
//! CMake, Make/Just task runners, generator scripts, and CI workflows.
//! Never executes any project scripts.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::Value;

use super::codegen::looks_like_openapi_token;
use super::graph::{preview_list, GraphContext};
use super::scan::{
    display_dir, join_rel, read_bounded_text, safe_real_dir, safe_regular_file, WorkspaceScan,
    MAX_LOCKFILE_BYTES, MAX_MANIFEST_BYTES,
};
use super::{Basis, Finding, Proposal, Severity};

pub(super) fn audit_workflows(
    root: &Path,
    ctx: &GraphContext,
    scan: &WorkspaceScan,
    facts: &mut Vec<Finding>,
    heuristics: &mut Vec<Finding>,
    proposals: &mut Vec<Proposal>,
) {
    audit_cargo(root, ctx, scan, facts, proposals);
    audit_python(root, ctx, scan, facts, heuristics, proposals);
    audit_js(root, ctx, scan, facts, heuristics, proposals);
    audit_cmake_and_generators(root, ctx, scan, heuristics, proposals);
    super::ci::audit(root, ctx, scan, heuristics);
}

// ---------------------------------------------------------------------------
// Cargo
// ---------------------------------------------------------------------------

fn audit_cargo(
    root: &Path,
    ctx: &GraphContext,
    scan: &WorkspaceScan,
    facts: &mut Vec<Finding>,
    proposals: &mut Vec<Proposal>,
) {
    let mut workspace_roots: Vec<String> = Vec::new();
    for dir in &scan.cargo_dirs {
        if is_under_any(dir, &workspace_roots) {
            continue;
        }
        let manifest_rel = join_rel(dir, "Cargo.toml");
        let Some(text) = read_bounded_text(root, &manifest_rel, MAX_MANIFEST_BYTES) else {
            continue;
        };
        let Ok(val) = text.parse::<toml::Value>() else {
            continue;
        };
        let has_workspace = val
            .get("workspace")
            .and_then(toml::Value::as_table)
            .is_some();
        let pkg_tbl = val.get("package").and_then(toml::Value::as_table);
        let has_package = pkg_tbl
            .and_then(|p| p.get("name"))
            .and_then(toml::Value::as_str)
            .is_some();
        if !has_workspace && !has_package {
            continue;
        }
        // Skip member crates that inherit from an enclosing Cargo workspace.
        if !has_workspace && cargo_inherits_workspace(&val) {
            continue;
        }
        if has_workspace {
            workspace_roots.push(dir.clone());
        }

        let lock = join_rel(dir, "Cargo.lock");
        if scan.ignored.contains(&lock) {
            facts.push(Finding {
                code: "ignored_cargo_lock",
                basis: Basis::Fact,
                severity: Severity::High,
                subject: lock,
                summary: "Git ignores this workspace lockfile. A clean clone cannot use Cargo's locked resolution.".into(),
                evidence: vec![manifest_rel.clone()],
                suggestion: "Review the ignore rule, generate Cargo.lock and commit it alongside Cargo.toml.".into(),
            });
        }
        if ctx.has_rule_in_pkg(dir, &["cargo_workspace"]) {
            continue;
        }

        let loc = display_dir(dir);
        let has_lock = safe_regular_file(root, &join_rel(dir, "Cargo.lock")).is_some();
        let covered_native =
            ctx.has_native_check_in_dir(dir, |argv| argv.first().is_some_and(|a| a == "cargo"));
        if covered_native {
            continue;
        }
        let mut evidence = vec![format!(
            "manifest `{manifest_rel}` exists without a `cargo_workspace` target in `{loc}`"
        )];
        if !has_lock {
            evidence.push(
                "no Cargo.lock present (`cargo_workspace` runs with --offline --locked)".to_owned(),
            );
        }
        facts.push(Finding {
            code: "unmodeled_cargo_workspace",
            basis: Basis::Fact,
            severity: Severity::Medium,
            subject: manifest_rel,
            summary: format!(
                "Cargo project in `{loc}` is not modeled by a `cargo_workspace` target"
            ),
            evidence,
            suggestion: if has_lock {
                format!(
                    "Preview scaffolding with `anneal init --dry-run --only {loc}` or add `cargo_workspace(...)` to `{}`.",
                    join_rel(dir, "BUILD")
                )
            } else {
                format!(
                    "Run `cargo generate-lockfile` in `{loc}`, then preview with `anneal init --dry-run --only {loc}`."
                )
            },
        });
        proposals.push(Proposal {
            basis: Basis::Fact,
            kind: "adopt_cargo_workspace",
            subject: loc.to_owned(),
            summary: format!("Adopt Cargo project in `{loc}` with `cargo_workspace`"),
            commands: vec![
                format!("anneal init --dry-run --only {loc}"),
                format!("anneal init --only {loc}"),
            ],
        });
    }
}

pub(super) fn cargo_inherits_workspace(val: &toml::Value) -> bool {
    // `[package] workspace = "<root>"` names a workspace explicitly.
    val.get("package")
        .and_then(|pkg| pkg.get("workspace"))
        .and_then(toml::Value::as_str)
        .is_some()
        || crate::workspace::inherits_package_or_dependencies(val)
}

// ---------------------------------------------------------------------------
// Python (`python_workspace`, pytest, unittest, uv.lock)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UvLockKind {
    Missing,
    LocalOrPinned,
    UnsupportedSource,
    Unparseable,
}

fn audit_python(
    root: &Path,
    ctx: &GraphContext,
    scan: &WorkspaceScan,
    facts: &mut Vec<Finding>,
    heuristics: &mut Vec<Finding>,
    proposals: &mut Vec<Proposal>,
) {
    let mut python_ws_roots: Vec<String> = Vec::new();
    for dir in &scan.pyproject_dirs {
        if is_under_any(dir, &python_ws_roots) {
            continue;
        }
        let manifest_rel = join_rel(dir, "pyproject.toml");
        let Some(text) = read_bounded_text(root, &manifest_rel, MAX_MANIFEST_BYTES) else {
            continue;
        };
        let Ok(doc) = text.parse::<toml::Value>() else {
            continue;
        };
        let uv_lock_rel = join_rel(dir, "uv.lock");
        let uv_lock = inspect_uv_lock(root, &uv_lock_rel);
        let is_uv_workspace = doc
            .get("tool")
            .and_then(|t| t.get("uv"))
            .and_then(|u| u.get("workspace"))
            .is_some();
        if is_uv_workspace || uv_lock != UvLockKind::Missing {
            python_ws_roots.push(dir.clone());
        }

        let shared_env = super::shared_pytest_env(&ctx.graph, dir);
        let pytest_evidence = detect_pytest_evidence(root, dir, &doc, shared_env);
        let has_unittest = pytest_evidence.is_none() && detect_unittest_hint(root, dir);
        let loc = display_dir(dir);

        let py_targets: Vec<_> = ctx
            .targets_in_pkg(dir)
            .into_iter()
            .filter(|d| d.kind == "python_workspace")
            .collect();

        let has_native_pytest = ctx.has_native_check_in_dir(dir, |argv| {
            argv.iter().any(|a| a == "pytest" || a.ends_with("/pytest"))
        });
        let has_native_python_test = has_native_pytest
            || ctx.has_native_check_in_dir(dir, |argv| argv.iter().any(|a| a == "unittest"));
        let has_command_test_pytest = ctx.targets_in_pkg(dir).into_iter().any(|d| {
            d.kind == "command_test"
                && d.attrs
                    .string_opt("cmd")
                    .ok()
                    .flatten()
                    .is_some_and(|c| c.contains("pytest"))
        });

        if !py_targets.is_empty() {
            // Check whether existing `python_workspace` covers configured pytest.
            let any_py_test = py_targets.iter().any(|d| {
                d.attrs
                    .string_list_opt("test")
                    .ok()
                    .is_some_and(|args| !args.is_empty())
            });
            let any_py_runs_pytest = py_targets.iter().any(|d| {
                d.attrs
                    .string_list_opt("test")
                    .ok()
                    .is_some_and(|args| args.iter().any(|a| a == "pytest" || a.contains("pytest")))
            });
            if let Some(ev) = pytest_evidence {
                if !any_py_runs_pytest && !has_native_pytest && !has_command_test_pytest {
                    let labels: Vec<String> = py_targets
                        .iter()
                        .map(|d| d.label.base().to_string())
                        .collect();
                    let detail = if any_py_test {
                        "existing `python_workspace` declares `test`, but it does not invoke pytest"
                    } else {
                        "existing `python_workspace` omits the `test` attribute"
                    };
                    facts.push(Finding {
                        code: "unmodeled_pytest_workflow",
                        basis: Basis::Fact,
                        severity: Severity::High,
                        subject: manifest_rel,
                        summary: format!(
                            "Python project in `{loc}` configures pytest, but `{}` does not run pytest",
                            preview_list(&labels, 3)
                        ),
                        evidence: vec![
                            format!("pytest detected via {ev}"),
                            detail.to_owned(),
                            "no `command_test` or `[[verify.native]]` runs pytest in this directory"
                                .to_owned(),
                        ],
                        suggestion: format!(
                            "Configure `test = [\"-m\", \"pytest\"]` on `{}` (with pytest locked in `uv.lock`), or add a `[[verify.native]]` entry running pytest in `{loc}`.",
                            labels[0]
                        ),
                    });
                    proposals.push(Proposal {
                        basis: Basis::Fact,
                        kind: "wire_pytest_workflow",
                        subject: labels[0].clone(),
                        summary: format!(
                            "Wire pytest into `{}` (`test = [\"-m\", \"pytest\"]`) or declare a `[[verify.native]]` check",
                            labels[0]
                        ),
                        commands: vec![format!("anneal rules python_workspace --examples")],
                    });
                }
            }
            continue;
        }

        // No `python_workspace` target in `dir`.
        if let Some(ev) = pytest_evidence {
            if has_native_pytest || has_command_test_pytest {
                continue;
            }
            let lock_note = match uv_lock {
                UvLockKind::LocalOrPinned => {
                    "`uv.lock` is present (local packages or pinned wheels, check interpreter compatibility)"
                }
                UvLockKind::UnsupportedSource => {
                    "`uv.lock` is present with sources outside the supported local and pinned-wheel subset"
                }
                UvLockKind::Missing => {
                    "no `uv.lock` present (`python_workspace` uses `uv.lock`; otherwise use `[[verify.native]]`)"
                }
                UvLockKind::Unparseable => "`uv.lock` could not be parsed as TOML",
            };
            facts.push(Finding {
                code: "unmodeled_pytest_workflow",
                basis: Basis::Fact,
                severity: Severity::High,
                subject: manifest_rel,
                summary: format!(
                    "Python pytest suite in `{loc}` is not modeled in the target graph or [[verify.native]]"
                ),
                evidence: vec![
                    format!("pytest detected via {ev}"),
                    lock_note.to_owned(),
                    format!("no `python_workspace` target in `{loc}`"),
                ],
                suggestion: match uv_lock {
                    UvLockKind::LocalOrPinned => format!(
                        "Adopt with `anneal init --dry-run --only {loc}` or declare `python_workspace` with `test = [\"-m\", \"pytest\"]`."
                    ),
                    UvLockKind::UnsupportedSource => {
                        "Use compatible SHA-256 pinned wheels with `python_workspace` or add a `[[verify.native]]` pytest check in `anneal.toml` (with optional `[[setup.install]]` for `uv sync --frozen`).".to_owned()
                    }
                    _ => {
                        "Lock with `uv lock` to adopt `python_workspace`, or add a `[[verify.native]]` pytest check in `anneal.toml`.".to_owned()
                    }
                },
            });
            proposals.push(Proposal {
                basis: Basis::Fact,
                kind: "adopt_python_workspace",
                subject: loc.to_owned(),
                summary: format!(
                    "Model Python pytest suite in `{loc}` via `python_workspace` or `[[verify.native]]`"
                ),
                commands: if uv_lock == UvLockKind::LocalOrPinned {
                    vec![
                        format!("anneal init --dry-run --only {loc}"),
                        "anneal rules python_workspace --examples".to_owned(),
                    ]
                } else {
                    vec!["anneal rules python_workspace --examples".to_owned()]
                },
            });
        } else if has_unittest && !has_native_python_test {
            heuristics.push(Finding {
                code: "unmodeled_python_unittest",
                basis: Basis::Heuristic,
                severity: Severity::Medium,
                subject: manifest_rel,
                summary: format!(
                    "Python project in `{loc}` appears to have `unittest` tests outside the target graph"
                ),
                evidence: vec![
                    format!("found `test_*.py` importing `unittest` under `{loc}`"),
                    format!("no `python_workspace` target in `{loc}`"),
                ],
                suggestion: format!(
                    "Consider adopting `{loc}` with `python_workspace` (`test = [\"-m\", \"unittest\", \"discover\"]`) or adding a `[[verify.native]]` entry."
                ),
            });
        } else if uv_lock != UvLockKind::Missing {
            // Locked uv Python project without an obvious test runner, still unmodeled.
            facts.push(Finding {
                code: "unmodeled_python_workspace",
                basis: Basis::Fact,
                severity: Severity::Low,
                subject: manifest_rel,
                summary: format!(
                    "uv-locked Python project in `{loc}` (`pyproject.toml` + `uv.lock`) has no `python_workspace` target"
                ),
                evidence: vec![format!("found `{}` and `{uv_lock_rel}`", join_rel(dir, "pyproject.toml"))],
                suggestion: format!(
                    "Consider declaring `python_workspace` in `{}` for syntax/sync checks and optional wheel/test targets.",
                    join_rel(dir, "BUILD")
                ),
            });
        }
    }
}

fn inspect_uv_lock(root: &Path, rel: &str) -> UvLockKind {
    let Some(text) = read_bounded_text(root, rel, MAX_LOCKFILE_BYTES) else {
        return UvLockKind::Missing;
    };
    let Ok(val) = text.parse::<toml::Value>() else {
        return UvLockKind::Unparseable;
    };
    let Some(pkgs) = val.get("package").and_then(toml::Value::as_array) else {
        return UvLockKind::Unparseable;
    };
    for pkg in pkgs {
        let Some(src) = pkg.get("source").and_then(toml::Value::as_table) else {
            return UvLockKind::UnsupportedSource;
        };
        let is_local = src.contains_key("editable")
            || src.contains_key("virtual")
            || src
                .get("path")
                .and_then(toml::Value::as_str)
                .is_some_and(|p| p.ends_with(".whl"));
        if !(is_local || src.contains_key("registry") && crate::workspace::has_pinned_wheel(pkg)) {
            return UvLockKind::UnsupportedSource;
        }
    }
    UvLockKind::LocalOrPinned
}

fn detect_pytest_evidence(
    root: &Path,
    dir: &str,
    doc: &toml::Value,
    shared_env: bool,
) -> Option<String> {
    let get = |path: &[&str]| path.iter().try_fold(doc, |v, k| v.get(*k));
    if get(&["tool", "pytest", "ini_options"]).is_some() {
        return Some(format!(
            "{} [tool.pytest.ini_options]",
            join_rel(dir, "pyproject.toml")
        ));
    }
    if get(&["tool", "pytest"]).is_some() {
        return Some(format!("{} [tool.pytest]", join_rel(dir, "pyproject.toml")));
    }
    if let Some(cfg) = read_bounded_text(root, &join_rel(dir, "setup.cfg"), MAX_MANIFEST_BYTES) {
        if cfg
            .lines()
            .any(|l| l.trim().eq_ignore_ascii_case("[tool:pytest]"))
        {
            return Some(format!("{} [tool:pytest]", join_rel(dir, "setup.cfg")));
        }
    }
    for marker in [
        "pytest.ini",
        "conftest.py",
        "tests/conftest.py",
        "test/conftest.py",
    ] {
        let rel = join_rel(dir, marker);
        if safe_regular_file(root, &rel).is_some() {
            return Some(rel);
        }
    }
    if shared_env
        && safe_real_dir(root, &join_rel(dir, "tests")).is_none()
        && safe_real_dir(root, &join_rel(dir, "test")).is_none()
    {
        return None;
    }
    let is_pytest_req = |s: &str| {
        let trimmed = s.trim_start();
        let n = trimmed
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || b"-_.".contains(b))
            .count();
        trimmed[..n].eq_ignore_ascii_case("pytest")
    };
    let arr_has_pytest = |v: &toml::Value| {
        v.as_array()
            .is_some_and(|a| a.iter().filter_map(toml::Value::as_str).any(is_pytest_req))
    };
    let tbl_arr_has_pytest =
        |v: &toml::Value| v.as_table().is_some_and(|t| t.values().any(arr_has_pytest));
    let tbl_key_has_pytest = |v: &toml::Value| {
        v.as_table()
            .is_some_and(|t| t.keys().any(|k| k.eq_ignore_ascii_case("pytest")))
    };
    if get(&["project", "dependencies"]).is_some_and(arr_has_pytest) {
        return Some(format!(
            "{} [project.dependencies]",
            join_rel(dir, "pyproject.toml")
        ));
    }
    if get(&["project", "optional-dependencies"]).is_some_and(tbl_arr_has_pytest) {
        return Some(format!(
            "{} [project.optional-dependencies]",
            join_rel(dir, "pyproject.toml")
        ));
    }
    if get(&["dependency-groups"]).is_some_and(tbl_arr_has_pytest) {
        return Some(format!(
            "{} [dependency-groups]",
            join_rel(dir, "pyproject.toml")
        ));
    }
    if get(&["tool", "uv", "dev-dependencies"]).is_some_and(arr_has_pytest) {
        return Some(format!("{} [tool.uv]", join_rel(dir, "pyproject.toml")));
    }
    if get(&["tool", "poetry", "dependencies"]).is_some_and(tbl_key_has_pytest)
        || get(&["tool", "poetry", "dev-dependencies"]).is_some_and(tbl_key_has_pytest)
        || get(&["tool", "poetry", "group"])
            .and_then(toml::Value::as_table)
            .is_some_and(|g| {
                g.values()
                    .any(|sub| sub.get("dependencies").is_some_and(tbl_key_has_pytest))
            })
    {
        return Some(format!("{} [tool.poetry]", join_rel(dir, "pyproject.toml")));
    }
    None
}

fn detect_unittest_hint(root: &Path, dir: &str) -> bool {
    for sub in ["", "tests", "test"] {
        let check_dir = join_rel(dir, sub);
        let Some(abs) = safe_real_dir(root, &check_dir) else {
            continue;
        };
        let Ok(rd) = std::fs::read_dir(&abs) else {
            continue;
        };
        for entry in rd.take(64).flatten() {
            if !entry.file_type().is_ok_and(|ft| ft.is_file()) {
                continue;
            }
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if name.starts_with("test_") && name.ends_with(".py") {
                let rel = join_rel(&check_dir, &name);
                if let Some(text) = read_bounded_text(root, &rel, 8192) {
                    if text.contains("unittest") && !text.contains("pytest") {
                        return true;
                    }
                }
            }
        }
    }
    false
}

// ---------------------------------------------------------------------------
// JS / TS (`npm_workspace`, `pnpm_workspace`, yarn, bun)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JsPm {
    Pnpm,
    Npm,
    Yarn,
    Bun,
    Unknown,
}

impl JsPm {
    fn as_str(self) -> &'static str {
        match self {
            JsPm::Pnpm => "pnpm",
            JsPm::Npm => "npm",
            JsPm::Yarn => "yarn",
            JsPm::Bun => "bun",
            JsPm::Unknown => "npm",
        }
    }
}

struct ClassifiedScripts {
    tests: Vec<String>,
    builds: Vec<String>,
    checks: Vec<String>,
    generators: Vec<String>,
}

impl ClassifiedScripts {
    fn is_empty(&self) -> bool {
        self.tests.is_empty()
            && self.builds.is_empty()
            && self.checks.is_empty()
            && self.generators.is_empty()
    }

    fn all_names(&self) -> Vec<String> {
        let mut all = Vec::new();
        all.extend(self.tests.iter().cloned());
        all.extend(self.checks.iter().cloned());
        all.extend(self.builds.iter().cloned());
        all.extend(self.generators.iter().cloned());
        all
    }
}

struct JsWorkspaceScope {
    dir: String,
    patterns: Vec<String>,
    modeled: bool,
}

impl JsWorkspaceScope {
    fn contains(&self, rel_dir: &str) -> bool {
        let sub = if self.dir.is_empty() {
            rel_dir
        } else {
            let Some(rest) = rel_dir.strip_prefix(&format!("{}/", self.dir)) else {
                return false;
            };
            rest
        };
        workspace_matches(&self.patterns, sub)
    }
}

fn audit_js(
    root: &Path,
    ctx: &GraphContext,
    scan: &WorkspaceScan,
    facts: &mut Vec<Finding>,
    heuristics: &mut Vec<Finding>,
    proposals: &mut Vec<Proposal>,
) {
    let mut workspaces: Vec<JsWorkspaceScope> = Vec::new();

    for dir in &scan.package_json_dirs {
        let manifest_rel = join_rel(dir, "package.json");
        let Some(text) = read_bounded_text(root, &manifest_rel, MAX_MANIFEST_BYTES) else {
            continue;
        };
        let Ok(pkg) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if !pkg.is_object() {
            continue;
        }

        let patterns = js_workspace_patterns(root, dir, &pkg);
        let parent_ws = workspaces
            .iter()
            .rev()
            .find(|ws| ws.contains(dir))
            .map(|ws| ws.modeled);
        let has_js_rule = ctx.has_rule_in_pkg(dir, &["pnpm_workspace", "npm_workspace"]);
        let modeled_scripts = ctx.js_workspace_scripts(dir);
        let pm = detect_js_pm(root, dir, &pkg);
        let classified = classify_package_scripts(&pkg);
        let loc = display_dir(dir);

        if !patterns.is_empty() {
            workspaces.push(JsWorkspaceScope {
                dir: dir.clone(),
                patterns,
                modeled: has_js_rule,
            });
        }

        if has_js_rule {
            // Package is modeled by `pnpm_workspace` or `npm_workspace`:
            // find individual test/build/check/generator scripts NOT wired into `scripts` or `[[verify.native]]`.
            let unmodeled_tests: Vec<String> = classified
                .tests
                .iter()
                .filter(|s| !is_js_script_covered(ctx, dir, s, &modeled_scripts))
                .cloned()
                .collect();
            let unmodeled_checks: Vec<String> = classified
                .checks
                .iter()
                .filter(|s| !is_js_script_covered(ctx, dir, s, &modeled_scripts))
                .cloned()
                .collect();
            let unmodeled_builds: Vec<String> = classified
                .builds
                .iter()
                .filter(|s| !is_js_script_covered(ctx, dir, s, &modeled_scripts))
                .cloned()
                .collect();
            let unmodeled_gens: Vec<String> = classified
                .generators
                .iter()
                .filter(|s| !is_js_script_covered(ctx, dir, s, &modeled_scripts))
                .cloned()
                .collect();

            if !unmodeled_tests.is_empty()
                || !unmodeled_checks.is_empty()
                || !unmodeled_builds.is_empty()
            {
                let mut missing_desc = Vec::new();
                if !unmodeled_tests.is_empty() {
                    missing_desc.push(format!("test: {}", unmodeled_tests.join(", ")));
                }
                if !unmodeled_checks.is_empty() {
                    missing_desc.push(format!("check: {}", unmodeled_checks.join(", ")));
                }
                if !unmodeled_builds.is_empty() {
                    missing_desc.push(format!("build: {}", unmodeled_builds.join(", ")));
                }
                let rule_kind = ctx
                    .targets_in_pkg(dir)
                    .into_iter()
                    .find(|d| matches!(d.kind.as_str(), "pnpm_workspace" | "npm_workspace"))
                    .map(|d| d.kind.as_str())
                    .unwrap_or("pnpm_workspace");
                facts.push(Finding {
                    code: "unmodeled_js_scripts",
                    basis: Basis::Fact,
                    severity: Severity::Medium,
                    subject: manifest_rel.clone(),
                    summary: format!(
                        "`{manifest_rel}` defines runnable script(s) not declared in `{rule_kind}.scripts` ({})",
                        missing_desc.join("; ")
                    ),
                    evidence: vec![
                        format!("`{rule_kind}` target in `{loc}` models scripts: [{}]",
                            modeled_scripts.keys().cloned().collect::<Vec<_>>().join(", ")),
                        format!("unmodeled package.json scripts: {}", missing_desc.join("; ")),
                    ],
                    suggestion: format!(
                        "Add the missing scripts to `{rule_kind}(scripts = {{...}})` in `{}` (declare `output_dirs` or `outputs` for `build` scripts) or cover host-dependent scripts in `[[verify.native]]`.",
                        ctx.build_file_in_dir(dir).unwrap_or("BUILD")
                    ),
                });
            }

            if !unmodeled_gens.is_empty() {
                heuristics.push(Finding {
                    code: "unmodeled_js_generator_script",
                    basis: Basis::Heuristic,
                    severity: Severity::Medium,
                    subject: manifest_rel,
                    summary: format!(
                        "`{}` defines generator-like script(s) ({}) not wired into the target graph",
                        join_rel(dir, "package.json"),
                        unmodeled_gens.join(", ")
                    ),
                    evidence: vec![format!(
                        "script names/commands in `{}` match codegen patterns",
                        join_rel(dir, "package.json")
                    )],
                    suggestion: "Model deterministic generators with a `genrule` or `scripts` output declaration and route outputs to consumers; for runtime-dependent generators, add a `[[verify.native]]` drift check.".to_owned(),
                });
            }
            continue;
        }

        // Not directly modeled by a JS workspace rule in `dir`.
        // Skip workspace members if the enclosing JS workspace is already modeled and
        // this member has no unmodeled generator scripts.
        if let Some(modeled) = parent_ws {
            if modeled && classified.generators.is_empty() {
                continue;
            }
            if !modeled && classified.is_empty() {
                continue;
            }
        }

        if classified.is_empty() && pm == JsPm::Unknown {
            continue;
        }

        // Check whether all classified scripts are already covered by `[[verify.native]]`.
        let empty_map = BTreeMap::new();
        let uncovered: Vec<String> = classified
            .all_names()
            .into_iter()
            .filter(|s| !is_js_script_covered(ctx, dir, s, &empty_map))
            .collect();
        if uncovered.is_empty() && !classified.is_empty() {
            continue;
        }

        let has_pnpm_lock = safe_regular_file(root, &join_rel(dir, "pnpm-lock.yaml")).is_some();
        let has_npm_lock = safe_regular_file(root, &join_rel(dir, "package-lock.json")).is_some();
        let unsupported_npm = safe_regular_file(root, &join_rel(dir, "npm-shrinkwrap.json"))
            .is_some()
            || (has_npm_lock
                && (pkg.get("workspaces").is_some()
                    || safe_regular_file(root, &join_rel(dir, ".npmrc")).is_some()));

        let (recommended_rule, suggestion, cmds) = if has_pnpm_lock {
            (
                "pnpm_workspace",
                format!(
                    "Adopt `{loc}` with `pnpm_workspace` (`anneal init --dry-run --only {loc}`), wiring test/check/build scripts explicitly."
                ),
                vec![
                    format!("anneal init --dry-run --only {loc}"),
                    "anneal rules pnpm_workspace --examples".to_owned(),
                ],
            )
        } else if unsupported_npm {
            (
                "command_test",
                format!("Review `{loc}` before adoption. `npm_workspace` requires a single package with package-lock.json and no .npmrc or npm-shrinkwrap.json. Model focused checks with `command_test` or declare trusted `[[verify.native]]` checks."),
                vec!["anneal rules command_test --examples".to_owned()],
            )
        } else if has_npm_lock {
            (
                "npm_workspace",
                format!(
                    "Adopt `{loc}` with `npm_workspace` (using `package-lock.json`) and wire test/check/build scripts explicitly, or add `[[verify.native]]` entries."
                ),
                vec![
                    format!("anneal init --dry-run --only {loc}"),
                    "anneal rules npm_workspace --examples".to_owned(),
                ],
            )
        } else if matches!(pm, JsPm::Yarn | JsPm::Bun) {
            (
                "verify.native",
                format!(
                    "{} workspaces have no built-in Anneal workspace rule yet; declare `[[verify.native]]` commands in `anneal.toml` (with `[[setup.install]]` if needed) or model focused checks with `command_test`/`genrule`.",
                    pm.as_str()
                ),
                vec!["anneal rules command_test --examples".to_owned()],
            )
        } else {
            (
                "npm_workspace or pnpm_workspace",
                format!(
                    "Commit a lockfile (`package-lock.json` for `npm_workspace` or `pnpm-lock.yaml` for `pnpm_workspace`) to adopt `{loc}`, or declare `[[verify.native]]` checks."
                ),
                vec![format!("anneal init --dry-run --only {loc}")],
            )
        };

        let mut evidence = vec![format!(
            "package manager: {} (pnpm-lock.yaml={}, package-lock.json={})",
            pm.as_str(),
            has_pnpm_lock,
            has_npm_lock
        )];
        if !uncovered.is_empty() {
            evidence.push(format!(
                "unmodeled runnable scripts: {}",
                preview_list(&uncovered, 6)
            ));
        }
        if parent_ws.is_some() {
            evidence.push("workspace member package".to_owned());
        }

        facts.push(Finding {
            code: "unmodeled_js_workspace",
            basis: Basis::Fact,
            severity: if !uncovered.is_empty() {
                Severity::High
            } else {
                Severity::Low
            },
            subject: manifest_rel,
            summary: format!(
                "{} project in `{loc}` is not modeled in the target graph (recommended: `{recommended_rule}`)",
                pm.as_str()
            ),
            evidence,
            suggestion,
        });
        if parent_ws.is_none() {
            proposals.push(Proposal {
                basis: Basis::Fact,
                kind: if has_pnpm_lock {
                    "adopt_pnpm_workspace"
                } else if has_npm_lock && !unsupported_npm {
                    "adopt_npm_workspace"
                } else {
                    "configure_js_workflow"
                },
                subject: loc.to_owned(),
                summary: format!(
                    "Model {} project in `{loc}` ({recommended_rule})",
                    pm.as_str()
                ),
                commands: cmds,
            });
        }
    }
}

fn is_js_script_covered(
    ctx: &GraphContext,
    dir: &str,
    script: &str,
    modeled_scripts: &BTreeMap<String, String>,
) -> bool {
    if modeled_scripts.contains_key(script) {
        return true;
    }
    if ctx.has_native_check_in_dir(dir, |argv| {
        argv.iter().any(|a| a == script)
            || (script == "test"
                && argv
                    .iter()
                    .any(|a| matches!(a.as_str(), "test" | "vitest" | "jest")))
    }) {
        return true;
    }
    ctx.targets_in_pkg(dir).into_iter().any(|d| {
        matches!(d.kind.as_str(), "genrule" | "command_test" | "browser_test")
            && d.attrs
                .string_opt("cmd")
                .ok()
                .flatten()
                .is_some_and(|cmd| super::ci::cmd_covers_js_script(cmd, script))
    })
}

fn detect_js_pm(root: &Path, dir: &str, pkg: &Value) -> JsPm {
    if let Some(head) = pkg
        .get("packageManager")
        .and_then(Value::as_str)
        .and_then(|s| s.trim().split('@').next())
    {
        match head {
            "pnpm" => return JsPm::Pnpm,
            "npm" => return JsPm::Npm,
            "yarn" => return JsPm::Yarn,
            "bun" => return JsPm::Bun,
            _ => {}
        }
    }
    let checks = [
        ("pnpm-lock.yaml", JsPm::Pnpm),
        ("pnpm-workspace.yaml", JsPm::Pnpm),
        ("package-lock.json", JsPm::Npm),
        ("npm-shrinkwrap.json", JsPm::Npm),
        ("yarn.lock", JsPm::Yarn),
        ("bun.lock", JsPm::Bun),
        ("bun.lockb", JsPm::Bun),
    ];
    for (file, pm) in checks {
        if safe_regular_file(root, &join_rel(dir, file)).is_some() {
            return pm;
        }
    }
    JsPm::Unknown
}

fn classify_package_scripts(pkg: &Value) -> ClassifiedScripts {
    let mut out = ClassifiedScripts {
        tests: Vec::new(),
        builds: Vec::new(),
        checks: Vec::new(),
        generators: Vec::new(),
    };
    let Some(scripts) = pkg.get("scripts").and_then(Value::as_object) else {
        return out;
    };
    for (name, val) in scripts {
        let Some(cmd) = val.as_str() else {
            continue;
        };
        let trimmed = cmd.trim();
        if trimmed.is_empty() || trimmed.to_ascii_lowercase().contains("no test specified") {
            continue;
        }
        let toks: Vec<&str> = trimmed.split_ascii_whitespace().collect();
        if toks.iter().any(|t| {
            matches!(
                *t,
                "watch" | "--watch" | "--watchAll" | "--watch=true" | "--watchAll=true" | "-w"
            )
        }) {
            continue;
        }
        let lower_name = name.to_ascii_lowercase();
        let lower_cmd = trimmed.to_ascii_lowercase();

        // OpenAPI generator scripts are analyzed in `codegen.rs` with richer context.
        if looks_like_openapi_token(&lower_name) || looks_like_openapi_token(&lower_cmd) {
            continue;
        }

        if matches!(
            lower_name.as_str(),
            "test" | "test:unit" | "test-unit" | "test:ci" | "unit" | "test:e2e" | "e2e"
        ) {
            out.tests.push(name.clone());
        } else if matches!(
            lower_name.as_str(),
            "typecheck" | "type-check" | "check" | "lint"
        ) {
            out.checks.push(name.clone());
        } else if matches!(lower_name.as_str(), "build" | "compile" | "tsc")
            || lower_name.starts_with("build:")
        {
            out.builds.push(name.clone());
        } else if lower_name == "generate"
            || lower_name == "gen"
            || lower_name == "codegen"
            || lower_name.starts_with("generate:")
            || lower_name.starts_with("generate-")
            || lower_name.starts_with("gen:")
            || lower_name.starts_with("gen-")
            || lower_name.starts_with("codegen")
            || lower_name.contains("proto")
            || lower_name.contains("graphql")
        {
            out.generators.push(name.clone());
        }
    }
    out.tests.sort();
    out.checks.sort();
    out.builds.sort();
    out.generators.sort();
    out
}

pub(super) fn js_workspace_patterns(root: &Path, dir: &str, pkg: &Value) -> Vec<String> {
    let patterns = crate::workspace::package_json_workspaces(pkg);
    if !patterns.is_empty() {
        return patterns;
    }
    read_bounded_text(
        root,
        &join_rel(dir, "pnpm-workspace.yaml"),
        MAX_MANIFEST_BYTES,
    )
    .map(|yaml| crate::workspace::pnpm_workspace_packages(&yaml, crate::workspace::PnpmList::Audit))
    .unwrap_or_default()
}

pub(super) use crate::workspace::workspace_member_matches as workspace_matches;

// ---------------------------------------------------------------------------
// CMake, Make/Just, and standalone generator scripts
// ---------------------------------------------------------------------------

fn audit_cmake_and_generators(
    root: &Path,
    ctx: &GraphContext,
    scan: &WorkspaceScan,
    heuristics: &mut Vec<Finding>,
    proposals: &mut Vec<Proposal>,
) {
    for dir in &scan.cmake_dirs {
        if ctx.build_file_in_dir(dir).is_some() {
            continue;
        }
        let cmake_rel = join_rel(dir, "CMakeLists.txt");
        let loc = display_dir(dir);
        heuristics.push(Finding {
            code: "unmodeled_cmake_project",
            basis: Basis::Heuristic,
            severity: Severity::Low,
            subject: cmake_rel.clone(),
            summary: format!(
                "CMake project in `{loc}` has no BUILD.anneal; use `BUILD.anneal` if adopting to avoid colliding with `build/`"
            ),
            evidence: vec![format!("found `{cmake_rel}` with no Anneal BUILD file in `{loc}`")],
            suggestion: format!(
                "If adding Anneal targets in `{loc}`, name the file `{}` (not `BUILD`) so `cmake -S . -B build` keeps working on case-insensitive filesystems.",
                join_rel(dir, "BUILD.anneal")
            ),
        });
    }

    for runner_rel in &scan.make_or_just_files {
        let Some(text) = read_bounded_text(root, runner_rel, MAX_MANIFEST_BYTES) else {
            continue;
        };
        let targets = extract_generator_runner_targets(&text);
        let unmodeled: Vec<String> = targets
            .into_iter()
            .filter(|t| !looks_like_openapi_token(t) && !ctx.graph_mentions(None, t))
            .collect();
        if !unmodeled.is_empty() {
            heuristics.push(Finding {
                code: "unmodeled_task_runner_generator",
                basis: Basis::Heuristic,
                severity: Severity::Low,
                subject: runner_rel.clone(),
                summary: format!(
                    "`{runner_rel}` defines generator-like target(s) ({}) not referenced in the Anneal graph",
                    preview_list(&unmodeled, 5)
                ),
                evidence: vec![format!("targets parsed statically from `{runner_rel}`")],
                suggestion: "Check whether these targets produce files consumed by builds/tests; model deterministic generators with `genrule` and route outputs via `deps`/`data`.".to_owned(),
            });
        }
    }

    for script_rel in &scan.generator_scripts {
        let lower = script_rel.to_ascii_lowercase();
        if looks_like_openapi_token(&lower) {
            continue;
        }
        let base_name = script_rel.rsplit('/').next().unwrap_or(script_rel);
        if ctx.graph_mentions(None, script_rel) || ctx.graph_mentions(None, base_name) {
            continue;
        }
        // Peek inside script for OpenAPI tokens (if so, codegen.rs owns it).
        if let Some(snippet) = read_bounded_text(root, script_rel, 8192) {
            if looks_like_openapi_token(&snippet.to_ascii_lowercase()) {
                continue;
            }
        }
        heuristics.push(Finding {
            code: "unmodeled_generator_script",
            basis: Basis::Heuristic,
            severity: Severity::Low,
            subject: script_rel.clone(),
            summary: format!(
                "script `{script_rel}` looks like a code/data generator and is not referenced by any Anneal target"
            ),
            evidence: vec![
                format!("path `{script_rel}` matches generator script naming convention"),
                "not referenced in any target's `srcs`, `cmd`, or `[[verify.native]]`".to_owned(),
            ],
            suggestion: format!(
                "If `{script_rel}` produces build/test inputs, wrap it in a deterministic `genrule`, route outputs via `deps`/`data`, and keep generated files out of Git."
            ),
        });
        proposals.push(Proposal {
            basis: Basis::Heuristic,
            kind: "model_generator_script",
            subject: script_rel.clone(),
            summary: format!(
                "Wrap `{script_rel}` in a `genrule` if it generates build/test inputs"
            ),
            commands: vec!["anneal rules genrule --examples".to_owned()],
        });
    }
}

fn extract_generator_runner_targets(text: &str) -> Vec<String> {
    let mut targets = BTreeSet::new();
    for line in text.lines().take(500) {
        if line.starts_with([' ', '\t', '#', '.']) {
            continue;
        }
        let Some((lhs, _)) = line.split_once(':') else {
            continue;
        };
        let name = lhs.trim();
        if name.is_empty()
            || name.contains(' ')
            || name.contains('$')
            || name.contains('=')
            || name.contains('/')
        {
            continue;
        }
        let lower = name.to_ascii_lowercase();
        if lower == "generate"
            || lower == "gen"
            || lower == "codegen"
            || lower.starts_with("gen-")
            || lower.starts_with("gen_")
            || lower.starts_with("generate-")
            || lower.starts_with("generate_")
            || lower.contains("codegen")
            || lower.contains("proto")
            || lower.contains("tables")
        {
            targets.insert(name.to_owned());
        }
    }
    targets.into_iter().collect()
}

// ---------------------------------------------------------------------------
fn is_under_any(dir: &str, roots: &[String]) -> bool {
    roots.iter().any(|r| {
        if r.is_empty() {
            !dir.is_empty()
        } else {
            dir.starts_with(&format!("{r}/"))
        }
    })
}
