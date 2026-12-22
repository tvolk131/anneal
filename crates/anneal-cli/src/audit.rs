//! Read-only repository audit (`anneal audit [--json]`) and onboarding suggestions.
//!
//! Inspects `BUILD` / `BUILD.anneal` targets, `anneal.toml`, native project
//! manifests, OpenAPI/SDK generator configs, and tracked generated-file headers
//! without executing project scripts or modifying workspace or `.anneal/` state.
//! Every finding explicitly distinguishes observed facts from heuristic signals.

mod ci;
mod codegen;
mod contracts;
pub(crate) mod coverage;
mod graph;
mod hygiene;
mod scan;
mod workflows;

use std::fmt::Write as _;
use std::path::Path;

use serde::Serialize;

pub use graph::GraphSummary;
pub use hygiene::{Enforcement, Hygiene};
pub use scan::ScanStats;

// Symlink-safe workspace-relative path helpers shared with `anneal init`
// adoption scanning.
pub(crate) use codegen::{detect_generated_header_with, parent_dir, GenericMarkers};
pub(crate) use scan::{
    display_dir, is_excluded_source_path, is_openapi_config_name, is_skipped_dir, join_rel,
    normalize_rel, read_bounded_text, read_prefix_bytes, safe_regular_file, sort_dedup_all,
    walk_bounded, GitState, WalkLimits,
};

/// CLI arguments for `anneal audit`.
#[derive(Debug, Clone, Default, clap::Args)]
pub struct Args {
    /// Fail on verification gaps, unconfigured projects or a partial scan.
    #[arg(long)]
    pub strict: bool,
    /// With --strict, also fail on definite unused intermediate targets,
    /// as `[audit] unused_intermediates = "deny"` does.
    #[arg(long, requires = "strict")]
    pub deny_unused: bool,
    /// Emit machine-readable version 1 JSON output.
    #[arg(long)]
    pub json: bool,
}

/// Epistemic basis for an audit finding or proposal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Basis {
    /// Observed directly from BUILD declarations, `anneal.toml`, manifests, or Git state.
    Fact,
    /// Inferred from file headers, script/config patterns, or directory conventions.
    Heuristic,
}

impl Basis {
    fn label(self) -> &'static str {
        match self {
            Basis::Fact => "fact",
            Basis::Heuristic => "heuristic",
        }
    }
}

/// Relative urgency of an audit finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    High,
    Medium,
    Low,
    Info,
}

impl Severity {
    fn label(self) -> &'static str {
        match self {
            Severity::High => "high",
            Severity::Medium => "medium",
            Severity::Low => "low",
            Severity::Info => "info",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Finding {
    pub code: &'static str,
    pub basis: Basis,
    pub severity: Severity,
    pub subject: String,
    pub summary: String,
    pub evidence: Vec<String>,
    pub suggestion: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Proposal {
    pub basis: Basis,
    pub kind: &'static str,
    pub subject: String,
    pub summary: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Summary {
    pub configured: bool,
    pub targets: usize,
    pub packages: usize,
    pub git_repo: bool,
    pub facts: usize,
    pub heuristics: usize,
    pub proposals: usize,
    pub scan_truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Report {
    pub version: u32,
    pub ok: bool,
    pub command: &'static str,
    pub summary: Summary,
    pub graph: GraphSummary,
    pub hygiene: Hygiene,
    coverage: coverage::Coverage,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    blockers: Vec<Blocker>,
    pub facts: Vec<Finding>,
    pub heuristics: Vec<Finding>,
    pub proposals: Vec<Proposal>,
    pub scan: ScanStats,
}

/// Run `anneal audit [--json]` against `root` without modifying any files or
/// executing project scripts.
pub fn run(root: &Path, args: Args) -> Result<i32, String> {
    let mut report = build_report(root, false)?;
    if args.deny_unused {
        report.hygiene.unused_intermediates = Enforcement::Deny;
    }
    if args.strict {
        report.blockers = blockers(&report);
        report.ok = report.blockers.is_empty();
    }
    let output = format_report(&report, args.json)?;
    print!("{output}");
    Ok(i32::from(!report.ok))
}

/// Return concise, actionable, fact/heuristic-tagged discovery suggestions for
/// `anneal init --dry-run`. Never executes scripts or modifies workspace state.
pub fn suggestions(root: &Path) -> Vec<String> {
    if !root.is_dir() {
        return Vec::new();
    }
    let Ok(report) = build_report(root, true) else {
        return Vec::new();
    };
    const MAX_SUGGESTIONS: usize = 12;
    let mut lines = Vec::new();
    let mut seen = std::collections::BTreeSet::new();

    for finding in report.facts.iter().chain(report.heuristics.iter()) {
        // init already handles CMake roots and avoids duplicate advice for
        // every add_subdirectory entry.
        if finding.code == "unmodeled_cmake_project" || hygiene::CODES.contains(&finding.code) {
            continue;
        }
        if lines.len() >= MAX_SUGGESTIONS {
            break;
        }
        let line = format!(
            "[{}] {} — {}",
            finding.basis.label(),
            finding.summary,
            first_sentence(&finding.suggestion)
        );
        if seen.insert(line.clone()) {
            lines.push(line);
        }
    }

    let total = report.facts.len() + report.heuristics.len();
    if total > lines.len() {
        lines.push(format!(
            "Run `anneal audit` (or `anneal audit --json`) to inspect all {total} finding(s) ({} fact(s), {} heuristic(s)).",
            report.facts.len(),
            report.heuristics.len()
        ));
    } else if !lines.is_empty() {
        lines.push(
            "Run `anneal audit` (or `anneal audit --json`) for full evidence and migration steps."
                .to_owned(),
        );
    }
    lines
}

// An empty helper package can supply pytest to tests in another package.
// This only accounts for the dependency, never explicit local test config.
pub(crate) fn shared_pytest_env(graph: &anneal_loader::TargetGraph, dir: &str) -> bool {
    graph.targets().any(|env| {
        env.label.package() == dir
            && env.kind == "python_workspace"
            && env
                .attrs
                .string_list_opt("srcs")
                .is_ok_and(|v| v.is_empty())
            && graph.targets().any(|consumer| {
                let uses_env = consumer
                    .attrs
                    .label("venv")
                    .is_ok_and(|label| label.base() == env.label)
                    || consumer
                        .deps
                        .iter()
                        .any(|dep| dep.base() == env.label && dep.subtarget() == Some("env"));
                uses_env && ci::runs_pytest(consumer)
            })
    })
}

fn build_report(root: &Path, allow_load_error: bool) -> Result<Report, String> {
    build_report_with_uncovered(root, allow_load_error).map(|(report, _)| report)
}

fn build_report_with_uncovered(
    root: &Path,
    allow_load_error: bool,
) -> Result<(Report, Vec<String>), String> {
    if !root.is_dir() {
        return Err(format!("missing workspace directory {}", root.display()));
    }

    let (git, raw_walk, ctx_res) = std::thread::scope(|s| {
        let git_handle = s.spawn(|| scan::GitState::detect(root));
        let walk_handle = s.spawn(|| scan::walk_workspace_tree(root));
        let ctx_res = graph::GraphContext::load(root, allow_load_error);
        let git = git_handle
            .join()
            .unwrap_or_else(|_| scan::GitState::detect(root));
        let raw_walk = walk_handle
            .join()
            .unwrap_or_else(|_| scan::walk_workspace_tree(root));
        (git, raw_walk, ctx_res)
    });
    let ctx = ctx_res?;
    let tracked_map = graph::tracked_matches_for_graph(root, &ctx, &git);
    let materialize_queries = if git.in_repo {
        graph::collect_materialize_ignore_queries(&ctx, tracked_map.as_ref())
    } else {
        Vec::new()
    };
    let (scan, ignored_routes) =
        scan::finalize_scan(root, raw_walk, git, &materialize_queries, true);

    let mut facts = Vec::new();
    let mut heuristics = Vec::new();
    let mut proposals = Vec::new();

    graph::audit_graph(
        &ctx,
        &scan,
        tracked_map.as_ref(),
        &ignored_routes,
        &mut facts,
        &mut heuristics,
        &mut proposals,
    );
    let hygiene = hygiene::audit(
        root,
        &ctx,
        &scan,
        &mut facts,
        &mut heuristics,
        &mut proposals,
    );
    workflows::audit_workflows(
        root,
        &ctx,
        &scan,
        &mut facts,
        &mut heuristics,
        &mut proposals,
    );
    codegen::audit_codegen(root, &ctx, &scan, &mut heuristics, &mut proposals);
    contracts::inspect(root, &scan, &mut heuristics);

    let (coverage, uncovered_sources) = coverage::inspect(root, &ctx, &scan, &mut heuristics);
    sort_findings(&mut facts);
    sort_findings(&mut heuristics);
    proposals.sort_by(|a, b| {
        a.basis
            .cmp(&b.basis)
            .then_with(|| a.kind.cmp(b.kind))
            .then_with(|| a.subject.cmp(&b.subject))
            .then_with(|| a.summary.cmp(&b.summary))
    });
    proposals.dedup();

    let summary = Summary {
        configured: ctx.summary.configured,
        targets: ctx.summary.targets,
        packages: ctx.summary.packages,
        git_repo: scan.git.in_repo,
        facts: facts.len(),
        heuristics: heuristics.len(),
        proposals: proposals.len(),
        scan_truncated: scan.stats.truncated,
    };

    Ok((
        Report {
            version: 1,
            ok: true,
            command: "audit",
            summary,
            graph: ctx.summary,
            hygiene,
            coverage,
            blockers: vec![],
            facts,
            heuristics,
            proposals,
            scan: scan.stats,
        },
        uncovered_sources,
    ))
}

#[derive(Clone, Debug, Default, Eq, PartialEq, PartialOrd, Ord, Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Blocker {
    pub code: String,
    pub subject: String,
}

/// Baseline-comparable snapshot of static audit blockers and individual
/// uncovered source paths. Static paths are declared BUILD estimates, not
/// runtime line coverage.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GapSnapshot {
    pub scan_truncated: bool,
    #[serde(default)]
    pub coverage: coverage::Coverage,
    #[serde(default)]
    pub blockers: Vec<Blocker>,
    #[serde(default)]
    pub uncovered_sources: Vec<String>,
}

impl GapSnapshot {
    pub fn baseline_gap_count(&self) -> usize {
        self.blockers.len() + self.uncovered_sources.len() + usize::from(self.scan_truncated)
    }

    pub fn validate(&self) -> Result<(), String> {
        let mut seen_blockers = std::collections::BTreeSet::new();
        for b in &self.blockers {
            if b.code.is_empty()
                || b.subject.is_empty()
                || b.code.chars().any(char::is_control)
                || b.subject.chars().any(char::is_control)
            {
                return Err("malformed audit blocker in gap evidence".into());
            }
            if !seen_blockers.insert(b) {
                return Err(format!(
                    "duplicate audit blocker in gap evidence: {}",
                    b.code
                ));
            }
        }
        let mut seen_paths = std::collections::BTreeSet::new();
        for path in &self.uncovered_sources {
            if path.is_empty() || path.chars().any(char::is_control) {
                return Err("malformed uncovered source path in gap evidence".into());
            }
            if !seen_paths.insert(path.as_str()) {
                return Err(format!(
                    "duplicate uncovered source path in gap evidence: {path}"
                ));
            }
        }
        if self.uncovered_sources.len() != self.coverage.uncovered {
            return Err(
                "inconsistent gap evidence (uncovered_sources count differs from coverage.uncovered)"
                    .into(),
            );
        }
        if self
            .coverage
            .with_tests
            .saturating_add(self.coverage.check_only)
            .saturating_add(self.coverage.uncovered)
            != self.coverage.sources
        {
            return Err("inconsistent coverage summary totals in gap evidence".into());
        }
        Ok(())
    }

    /// Compute gaps present in `self` that were absent from `baseline`.
    /// Fails closed whenever either scan was truncated or the workspace became
    /// unconfigured.
    pub fn diff_new_gaps(&self, baseline: &Self) -> Vec<Blocker> {
        let mut new_gaps = Vec::new();
        if baseline.scan_truncated || self.scan_truncated {
            new_gaps.push(Blocker {
                code: "scan_truncated".into(),
                subject: ".".into(),
            });
        }
        let base_blockers: std::collections::BTreeSet<&Blocker> =
            baseline.blockers.iter().collect();
        for b in &self.blockers {
            if b.code == "unconfigured" || !base_blockers.contains(b) {
                new_gaps.push(b.clone());
            }
        }
        let base_uncovered: std::collections::BTreeSet<&str> = baseline
            .uncovered_sources
            .iter()
            .map(String::as_str)
            .collect();
        for path in &self.uncovered_sources {
            if !base_uncovered.contains(path.as_str()) {
                new_gaps.push(Blocker {
                    code: "uncovered_sources".into(),
                    subject: path.clone(),
                });
            }
        }
        new_gaps.sort();
        new_gaps.dedup();
        new_gaps
    }
}

fn blockers(report: &Report) -> Vec<Blocker> {
    let mut result = Vec::new();
    for (condition, code) in [
        (!report.summary.configured, "unconfigured"),
        (report.scan.truncated, "scan_truncated"),
    ] {
        if condition {
            result.push(Blocker {
                code: code.into(),
                subject: ".".into(),
            });
        }
    }
    for f in report.facts.iter().chain(&report.heuristics) {
        let deny_unused =
            f.code == hygiene::UNUSED && report.hygiene.unused_intermediates == Enforcement::Deny;
        if f.severity == Severity::High
            || deny_unused
            || matches!(
                f.code,
                "ci_workflow_gap"
                    | "unmodeled_js_scripts"
                    | "unmodeled_python_unittest"
                    | "unmodeled_cargo_workspace"
                    | "unmodeled_python_workspace"
            )
        {
            result.push(Blocker {
                code: f.code.into(),
                subject: f.subject.clone(),
            });
        }
    }
    result.sort();
    result.dedup();
    result
}

pub(crate) fn strict_gaps(root: &Path) -> Result<Vec<Blocker>, String> {
    Ok(blockers(&build_report(root, false)?))
}

pub(crate) fn gap_snapshot(root: &Path) -> Result<GapSnapshot, String> {
    let (report, uncovered_sources) = build_report_with_uncovered(root, false)?;
    let mut strict_blockers: Vec<Blocker> = blockers(&report)
        .into_iter()
        .filter(|b| !matches!(b.code.as_str(), "uncovered_sources" | "scan_truncated"))
        .collect();
    strict_blockers.sort();
    strict_blockers.dedup();
    Ok(GapSnapshot {
        scan_truncated: report.scan.truncated,
        coverage: report.coverage,
        blockers: strict_blockers,
        uncovered_sources,
    })
}

fn sort_findings(items: &mut Vec<Finding>) {
    items.sort_by(|a, b| {
        a.severity
            .cmp(&b.severity)
            .then_with(|| a.code.cmp(b.code))
            .then_with(|| a.subject.cmp(&b.subject))
            .then_with(|| a.summary.cmp(&b.summary))
    });
    items.dedup();
}

fn format_report(report: &Report, json: bool) -> Result<String, String> {
    if json {
        let mut s = serde_json::to_string(report).map_err(|e| e.to_string())?;
        s.push('\n');
        Ok(s)
    } else {
        Ok(render_human(report))
    }
}

fn render_human(report: &Report) -> String {
    let mut out = String::new();
    if report.summary.configured {
        let _ = writeln!(
            out,
            "Anneal audit · configured workspace ({} target(s) across {} package(s))",
            report.summary.targets, report.summary.packages
        );
        if !report.graph.rules.is_empty() {
            let rules: Vec<String> = report
                .graph
                .rules
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect();
            let _ = writeln!(
                out,
                "  graph: {} · materialize={} · verify.native={} · setup.install={}",
                rules.join(", "),
                report.graph.materialize_entries,
                report.graph.native_checks,
                report.graph.setup_installs
            );
        }
    } else {
        let _ = writeln!(
            out,
            "Anneal audit · unconfigured workspace (no BUILD targets)"
        );
    }

    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "Facts ({}) — observed from BUILD, anneal.toml, manifests, and Git:",
        report.facts.len()
    );
    if report.facts.is_empty() {
        let _ = writeln!(out, "  none");
    } else {
        for f in &report.facts {
            write_finding(&mut out, f);
        }
    }

    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "Heuristics ({}) — inferred from headers, scripts, and configs (confirm before acting):",
        report.heuristics.len()
    );
    if report.heuristics.is_empty() {
        let _ = writeln!(out, "  none");
    } else {
        for h in &report.heuristics {
            write_finding(&mut out, h);
        }
    }

    if report.summary.configured {
        let h = &report.hygiene;
        let _ = writeln!(
            out,
            "Graph hygiene · {} reachable of {} target(s); {} definite unused, {} uncertain, {} unselected output group(s) (entrypoints {}, unused intermediates {}{})",
            h.reachable,
            report.summary.targets,
            h.definite_unused,
            h.uncertain_unused,
            h.unused_outputs,
            h.entrypoints,
            match h.unused_intermediates {
                Enforcement::Warn => "warn",
                Enforcement::Deny => "deny",
            },
            if h.complete { "" } else { "; incomplete evidence" }
        );
    }
    let _ = writeln!(out, "Declared paths · {} sources reach tests, {} check only, {} uncovered. See anneal coverage.", report.coverage.with_tests, report.coverage.check_only, report.coverage.uncovered);
    if !report.blockers.is_empty() {
        let _ = writeln!(
            out,
            "Strict audit failed with {} blocking finding(s)",
            report.blockers.len()
        );
        for b in &report.blockers {
            let _ = writeln!(out, "  {}  {}", b.code, b.subject.escape_debug());
        }
    }
    if !report.proposals.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "Actionable proposals ({}):", report.proposals.len());
        for p in &report.proposals {
            let _ = writeln!(out, "  [{}] {}: {}", p.basis.label(), p.subject, p.summary);
            if !p.commands.is_empty() {
                let _ = writeln!(out, "    try: {}", p.commands.join(" ; "));
            }
        }
    }

    if !report.scan.notes.is_empty() {
        let _ = writeln!(out);
        for note in &report.scan.notes {
            let _ = writeln!(out, "note: {note}");
        }
    }

    let _ = writeln!(
        out,
        "\nRead-only audit complete ({} fact(s), {} heuristic(s); scanned {} dir(s), {} file(s); no project scripts executed).",
        report.summary.facts,
        report.summary.heuristics,
        report.scan.scanned_dirs,
        report.scan.scanned_files
    );
    out
}

fn write_finding(out: &mut String, f: &Finding) {
    let _ = writeln!(
        out,
        "  [{} · {}] {} · {}",
        f.basis.label(),
        f.severity.label(),
        f.code,
        f.subject
    );
    let _ = writeln!(out, "    {}", f.summary);
    if !f.evidence.is_empty() {
        let _ = writeln!(out, "    evidence: {}", f.evidence.join("; "));
    }
    let _ = writeln!(out, "    next: {}", f.suggestion);
}

fn first_sentence(text: &str) -> &str {
    text.split(". ")
        .next()
        .unwrap_or(text)
        .trim_end_matches('.')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_detector_matches_comment_banners_only() {
        assert!(codegen::detect_generated_header(
            "// Code generated by protoc-gen-go. DO NOT EDIT.\npackage pb\n"
        )
        .is_some());
        assert!(codegen::detect_generated_header(
            "# This file is auto-generated by @hey-api/openapi-ts\nX = 1\n"
        )
        .is_some());
        assert!(codegen::detect_generated_header("/* @generated */\nint x = 1;\n").is_some());
        assert!(
            codegen::detect_generated_header("const msg = \"DO NOT EDIT\";\n").is_none(),
            "non-comment code string must not trigger generated-header heuristic"
        );
        assert!(codegen::detect_generated_header("// @not-generated\nconst x = 1;\n").is_none());
    }

    #[test]
    fn generated_region_inside_a_migration_is_not_a_file_banner() {
        let migration = "def upgrade():\n    # commands auto generated by Alembic - please adjust!";
        assert!(codegen::detect_generated_header(migration).is_none());
    }

    #[test]
    fn suggestions_handles_missing_dir_safely() {
        let missing = Path::new("/nonexistent/anneal/audit/path");
        assert!(suggestions(missing).is_empty());
    }

    #[test]
    fn generic_generated_markers_follow_caller_policy() {
        use codegen::{detect_generated_header_with, GenericMarkers};

        let prose = "//! Methods generated by a macro.\n";
        assert!(detect_generated_header_with(prose, GenericMarkers::Anywhere).is_some());
        assert!(detect_generated_header_with(prose, GenericMarkers::Leading).is_none());
        let batch = "REM DO NOT EDIT";
        assert!(detect_generated_header_with(batch, GenericMarkers::Anywhere).is_some());
        assert!(detect_generated_header_with(batch, GenericMarkers::Leading).is_none());
        for policy in [GenericMarkers::Anywhere, GenericMarkers::Leading] {
            assert!(detect_generated_header_with("# Generated from a.proto\n", policy).is_some());
            assert!(detect_generated_header_with("// x @generated\n", policy).is_some());
            assert!(detect_generated_header_with("x = 1 # do not edit\n", policy).is_none());
        }
    }

    #[test]
    fn shared_walk_is_bounded_sorted_and_stops_at_boundaries() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for dir in ["b", "a/deep/deeper", "node_modules/x", ".hidden", "nested"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        for file in [
            "b/2.rs",
            "a/1.rs",
            "a/deep/deeper/3.rs",
            "node_modules/x/i.js",
            ".hidden/h.rs",
            "nested/anneal.toml",
            "nested/n.rs",
        ] {
            std::fs::write(root.join(file), "").unwrap();
        }
        symlink(root.join("a"), root.join("link")).unwrap();

        let limits = scan::WalkLimits {
            max_depth: 1,
            max_dirs: 16,
            max_files: 16,
            max_dir_entries: 64,
        };
        let mut seen = Vec::new();
        let stats = scan::walk_bounded(root, limits, |_, _, rel| seen.push(rel.to_owned()));
        assert_eq!(seen, ["a/1.rs", "b/2.rs"]);
        assert!(stats.truncated, "depth cap must be reported");
        assert_eq!(stats.skipped_symlinks, 1);

        let tight = scan::WalkLimits {
            max_files: 1,
            ..limits
        };
        let mut count = 0;
        let stats = scan::walk_bounded(root, tight, |_, _, _| count += 1);
        assert_eq!((count, stats.truncated), (1, true));
    }

    #[test]
    fn walk_rechecks_queued_directories_before_reading() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir(root.join("a")).unwrap();
        std::fs::create_dir(root.join(".outside")).unwrap();
        std::fs::write(root.join(".outside/hidden.rs"), "").unwrap();
        std::fs::write(root.join("b.rs"), "").unwrap();
        scan::walk_bounded(root, scan::AUDIT_WALK_LIMITS, |_, _, rel| {
            assert_eq!(rel, "b.rs");
            std::fs::remove_dir(root.join("a")).unwrap();
            std::os::unix::fs::symlink(root.join(".outside"), root.join("a")).unwrap();
        });
    }

    #[test]
    fn excluded_source_paths_cover_lockfiles_and_skipped_dirs() {
        assert!(!scan::is_header_candidate_path("web/npm-shrinkwrap.json"));
        assert!(scan::is_excluded_source_path("dist/app.ts"));
        assert!(scan::is_excluded_source_path("ui/app.min.js"));
        assert!(!scan::is_excluded_source_path("src/api/client.ts"));
        assert!(scan::is_header_candidate_path("src/api/client.ts"));
        assert!(!scan::is_header_candidate_path("src/data.json"));
    }

    #[test]
    fn dir_safety_cache_rejects_symlinks_and_reads_regular_files() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("real/sub")).unwrap();
        std::fs::write(root.join("real/sub/a.rs"), "// @generated\nfn a() {}\n").unwrap();
        std::fs::write(root.join("outside.rs"), "// @generated\n").unwrap();
        symlink(root.join("real"), root.join("link_dir")).unwrap();
        symlink(root.join("outside.rs"), root.join("real/sub/link.rs")).unwrap();

        let mut cache = scan::DirSafetyCache::default();
        let mut buf = [0u8; 64];
        let n = cache
            .read_prefix_into(root, "real/sub/a.rs", &mut buf)
            .expect("regular file under regular dirs must succeed");
        assert_eq!(&buf[..n], b"// @generated\nfn a() {}\n");
        // Second read in the same dir hits the dir cache.
        assert!(cache
            .read_prefix_into(root, "real/sub/a.rs", &mut buf)
            .is_some());
        // Replacing a previously visited directory cannot redirect the next read.
        std::fs::rename(root.join("real/sub"), root.join("real/saved")).unwrap();
        symlink(root, root.join("real/sub")).unwrap();
        assert!(cache
            .read_prefix_into(root, "real/sub/outside.rs", &mut buf)
            .is_none());
        std::fs::remove_file(root.join("real/sub")).unwrap();
        std::fs::rename(root.join("real/saved"), root.join("real/sub")).unwrap();
        // Symlinked file and symlinked parent dir are both rejected.
        assert!(cache
            .read_prefix_into(root, "real/sub/link.rs", &mut buf)
            .is_none());
        assert!(cache
            .read_prefix_into(root, "link_dir/sub/a.rs", &mut buf)
            .is_none());
    }

    #[test]
    fn audit_detects_ignored_cargo_lock_and_unignored_materialize_in_single_pass() {
        use std::process::Command;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .args([
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "user.name=t",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .current_dir(root)
                .output()
                .unwrap();
            assert!(out.status.success(), "{:?}", out);
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(root.join(".gitignore"), ".anneal/\nCargo.lock\n").unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/m\"]\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("crates/m/src")).unwrap();
        std::fs::write(
            root.join("crates/m/Cargo.toml"),
            "[package]\nname = \"m\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(root.join("crates/m/src/lib.rs"), "pub fn x() {}\n").unwrap();
        std::fs::write(
            root.join("anneal.toml"),
            "[[materialize]]\ntarget = \"//:app\"\n",
        )
        .unwrap();
        std::fs::write(
            root.join("BUILD"),
            r#"
genrule(name = "gen", outs = ["gen.txt"], cmd = "echo hi > gen.txt")
genrule(name = "app", deps = {"//:gen": "dest/gen.txt"}, outs = ["out.txt"], cmd = "true")
"#,
        )
        .unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "init"]);

        let report = build_report(root, false).unwrap();
        assert!(
            report
                .facts
                .iter()
                .any(|f| f.code == "ignored_cargo_lock" && f.subject == "Cargo.lock"),
            "expected ignored_cargo_lock finding: {:?}",
            report.facts
        );
        assert!(
            report
                .facts
                .iter()
                .any(|f| f.code == "materialize_destination_unignored"
                    && f.subject == "dest/gen.txt"),
            "expected materialize_destination_unignored finding: {:?}",
            report.facts
        );
        assert!(!root.join(".anneal").exists());
    }
}
