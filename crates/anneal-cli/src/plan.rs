//! Read-only change-impact planning (`anneal plan`).
//!
//! Inspects git changes and the loaded `TargetGraph` without running analysis,
//! invoking native tools, opening the cache store, or writing to the workspace.
//! Reports actual changed files, affected targets with reasons and dependency
//! chains, workspace-wide fallback on unowned changes, and prioritized runnable
//! `check` / `test` / `build` commands derived from rule declarations and
//! explicit Cargo workspace membership.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::query::ChangeSet;
use anneal_core::Label;
use anneal_loader::TargetGraph;
use anneal_query::interpret::{self, Capabilities};
use anneal_query::AffectedExplanation;
use serde::Serialize;

const MAX_HUMAN_CHANGED_FILES: usize = 20;
const MAX_HUMAN_REASON_FILES: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct PlanReport {
    #[serde(skip)]
    unconfigured: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    native_checks: Vec<String>,
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    required: BTreeSet<crate::verify::Step>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    native: Vec<crate::native::Project>,
    version: u32,
    ok: bool,
    mode: ChangeMode,
    base: String,
    changed_files: Vec<String>,
    unowned: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fallback_reason: Option<String>,
    workspace_wide: bool,
    targets: Vec<String>,
    affected: Vec<AffectedTarget>,
    suggestions: Vec<Suggestion>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ChangeMode {
    Inferred,
    Dirty,
    Base,
    Since,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct AffectedTarget {
    target: String,
    kind: String,
    reason: AffectedReason,
    path: Vec<String>,
    files: Vec<String>,
    supports: Vec<CommandKind>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum AffectedReason {
    Direct,
    Dependency,
    WorkspaceWide,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
enum CommandKind {
    Check,
    Test,
    Build,
}

impl CommandKind {
    fn as_str(self) -> &'static str {
        match self {
            CommandKind::Check => "check",
            CommandKind::Test => "test",
            CommandKind::Build => "build",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct Suggestion {
    priority: usize,
    kind: CommandKind,
    targets: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    target: Option<String>,
    command: String,
    argv: Vec<String>,
    reason: String,
}

fn command_kinds(caps: Capabilities) -> Vec<CommandKind> {
    let mut out = Vec::with_capacity(3);
    if caps.check {
        out.push(CommandKind::Check);
    }
    if caps.test {
        out.push(CommandKind::Test);
    }
    if caps.build {
        out.push(CommandKind::Build);
    }
    out
}

struct SuggestionCandidate {
    label: Label,
    focused: Vec<String>,
    kind: String,
    reason: AffectedReason,
    distance: usize,
    caps: Capabilities,
}

/// Show a read-only impact plan for the current dirty working tree, `--base REF`
/// (merge-base), or `--since REF` (literal diff).
pub fn show(
    root: &Path,
    base: Option<&str>,
    since: Option<&str>,
    json: bool,
    inference: Option<&crate::infer::InferReport>,
) -> Result<i32, String> {
    if !root.is_dir() {
        return Err(format!("missing workspace directory {}", root.display()));
    }
    let mut report = build_plan_with_inference(root, base, since, inference.is_some())?;
    if let Some(inferred) = inference {
        let flag = match inferred.mode {
            crate::infer::InferMode::Strict => "--infer",
            crate::infer::InferMode::Partial => "--infer=partial",
        };
        for suggestion in &mut report.suggestions {
            suggestion.argv.insert(1, flag.into());
            suggestion.command =
                suggestion
                    .command
                    .replacen("anneal ", &format!("anneal {flag} "), 1);
        }
    }
    if json {
        let mut value = serde_json::to_value(&report).map_err(|e| e.to_string())?;
        if let Some(inferred) = inference {
            value["inference"] = inferred.to_json();
        }
        println!("{value}");
    } else {
        print_human(&report);
    }
    Ok(0)
}

#[cfg(test)]
fn build_plan(root: &Path, base: Option<&str>, since: Option<&str>) -> Result<PlanReport, String> {
    build_plan_with_inference(root, base, since, false)
}

fn build_plan_with_inference(
    root: &Path,
    base: Option<&str>,
    since: Option<&str>,
    inference: bool,
) -> Result<PlanReport, String> {
    if base.is_some() && since.is_some() {
        return Err("specify either --base <git-ref> or --since <git-ref>, not both".to_owned());
    }
    let ChangeImpact {
        graph,
        mode,
        changes,
        result,
        explanations,
    } = change_impact(root, base, since, None, inference)?;
    let changed = &changes.files;
    let base_desc = changes.description.clone();
    let changed_files: Vec<String> = changed.iter().map(|p| normalize_path(p)).collect();
    let unconfigured = graph.is_empty();
    let policy = crate::verify::configured(root)?;
    let native_checks = policy.native.into_iter().map(|c| c.name).collect();

    if changed.is_empty() && result.targets.is_empty() && mode != ChangeMode::Inferred {
        return Ok(PlanReport {
            unconfigured,
            native_checks,
            required: crate::verify::requirements(&graph, &policy.required, &[])?,
            native: if unconfigured {
                crate::native::discover(root, &[])
            } else {
                crate::native::discover_partial(root, &graph, crate::native::PartialScope::Full)
            },
            version: 1,
            ok: true,
            mode,
            base: base_desc,
            changed_files,
            unowned: Vec::new(),
            fallback_reason: None,
            workspace_wide: false,
            targets: Vec::new(),
            affected: Vec::new(),
            suggestions: Vec::new(),
        });
    }

    let mut unowned: Vec<String> = result.unowned.iter().map(|p| normalize_path(p)).collect();
    unowned.sort();
    unowned.dedup();

    let affected_set: BTreeSet<Label> = result.targets.iter().map(Label::base).collect();
    let targets: Vec<String> = affected_set.iter().map(ToString::to_string).collect();

    let mut affected = Vec::with_capacity(explanations.len());
    let mut candidates = Vec::with_capacity(explanations.len());

    for exp in &explanations {
        let base_label = exp.target.base();
        let decl = graph.get(&base_label);
        let kind = decl.map_or_else(|| "unknown".to_owned(), |d| d.kind.clone());
        let (caps, alias_target) = match decl {
            Some(d) => interpret::capabilities(&graph, d),
            None => (Capabilities::default(), None),
        };
        let reason = explanation_reason(result.workspace_wide, exp);
        let path: Vec<String> = exp.path.iter().map(|l| l.base().to_string()).collect();
        let files: Vec<String> = exp.files.iter().map(|p| normalize_path(p)).collect();

        affected.push(AffectedTarget {
            target: base_label.to_string(),
            kind: kind.clone(),
            reason,
            path,
            files,
            supports: command_kinds(caps),
        });

        let redundant_alias = alias_target
            .as_ref()
            .is_some_and(|resolved| affected_set.contains(resolved));
        if !redundant_alias {
            let distance = if result.workspace_wide {
                0
            } else {
                exp.path.len()
            };
            candidates.push(SuggestionCandidate {
                focused: if kind == "cargo_workspace"
                    && decl.is_some_and(|d| d.attrs.get("src").is_none())
                    && reason == AffectedReason::Direct
                {
                    crate::member_tests::suggest(root, &base_label, &exp.files)
                } else {
                    Vec::new()
                },
                label: base_label,
                kind,
                reason,
                distance,
                caps,
            });
        }
    }

    let suggestions = build_suggestions(&candidates, base, result.workspace_wide);
    let native = if unconfigured {
        crate::native::discover(root, changed)
    } else {
        let packages: BTreeSet<PathBuf> = affected_set
            .iter()
            .map(|l| PathBuf::from(l.package()))
            .collect();
        crate::native::discover_partial(
            root,
            &graph,
            crate::native::PartialScope::Affected {
                changed,
                packages: &packages,
                quick: false,
            },
        )
    };

    Ok(PlanReport {
        unconfigured,
        native_checks,
        required: crate::verify::requirements(&graph, &policy.required, &result.targets)?,
        native,
        version: 1,
        ok: true,
        mode,
        base: base_desc,
        changed_files,
        unowned,
        workspace_wide: result.workspace_wide,
        fallback_reason: result.fallback_reason,
        targets,
        affected,
        suggestions,
    })
}

pub(crate) struct ChangeImpact {
    pub graph: TargetGraph,
    pub mode: ChangeMode,
    pub changes: ChangeSet,
    pub result: anneal_query::Affected,
    pub explanations: Vec<AffectedExplanation>,
}

/// The graph and ignore probe are independent of the diff. Overlap the two
/// Git operations and keep plan, affected and verify on the same selection.
pub(crate) fn change_impact(
    root: &Path,
    base: Option<&str>,
    since: Option<&str>,
    cache: Option<&Path>,
    inference: bool,
) -> Result<ChangeImpact, String> {
    if inference && base.is_none() && since.is_none() {
        let graph = crate::query::load_selection(root, None, cache)?;
        let (result, explanations) = anneal_query::workspace_wide_result(
            &graph,
            Vec::new(),
            Some("inferred workspace".into()),
        );
        return Ok(ChangeImpact {
            mode: ChangeMode::Inferred,
            changes: ChangeSet {
                description: "inferred workspace".into(),
                revision: String::new(),
                files: Vec::new(),
            },
            graph,
            result,
            explanations,
        });
    }
    std::thread::scope(|s| {
        let diff = s.spawn(|| collect_changes(root, base, since));
        let graph = crate::query::load_selection(root, None, cache)?;
        let readers = anneal_query::opaque_source_readers(root, &graph);
        let (mode, changes) = diff
            .join()
            .map_err(|_| "change collection worker panicked")??;
        let (result, explanations) = changes.impact_with_readers(root, &graph, readers);
        Ok(ChangeImpact {
            graph,
            mode,
            changes,
            result,
            explanations,
        })
    })
}

fn collect_changes(
    root: &Path,
    base: Option<&str>,
    since: Option<&str>,
) -> Result<(ChangeMode, ChangeSet), String> {
    match (base, since) {
        (Some(_), Some(_)) => {
            Err("specify either --base <git-ref> or --since <git-ref>, not both".to_owned())
        }
        (Some(git_ref), None) => {
            let (base_res, untracked_res) = std::thread::scope(|s| {
                let untracked_handle = s.spawn(|| anneal_query::changes::untracked(root));
                let base_res = anneal_query::changes::changed_base(root, git_ref);
                let untracked_res = untracked_handle.join().unwrap_or_else(|_| {
                    Err(anneal_query::changes::ChangesError(
                        "untracked file query panicked".to_owned(),
                    ))
                });
                (base_res, untracked_res)
            });
            let cb = base_res.map_err(|e| e.to_string())?;
            let mut files = cb.files;
            files.extend(untracked_res.map_err(|e| e.to_string())?);
            files.sort();
            files.dedup();
            Ok((
                ChangeMode::Base,
                ChangeSet {
                    description: format!("{git_ref} (merge-base {})", cb.base),
                    revision: cb.base,
                    files,
                },
            ))
        }
        (None, Some(git_ref)) => {
            let (since_res, untracked_res) = std::thread::scope(|s| {
                let untracked_handle = s.spawn(|| anneal_query::changes::untracked(root));
                let since_res = anneal_query::changes::changed_since(root, git_ref);
                let untracked_res = untracked_handle.join().unwrap_or_else(|_| {
                    Err(anneal_query::changes::ChangesError(
                        "untracked file query panicked".to_owned(),
                    ))
                });
                (since_res, untracked_res)
            });
            let mut files = since_res.map_err(|e| e.to_string())?;
            files.extend(untracked_res.map_err(|e| e.to_string())?);
            files.sort();
            files.dedup();
            Ok((
                ChangeMode::Since,
                ChangeSet {
                    description: git_ref.to_owned(),
                    revision: git_ref.to_owned(),
                    files,
                },
            ))
        }
        (None, None) => {
            let changed = anneal_query::changes::dirty_files(root).map_err(|e| e.to_string())?;
            Ok((
                ChangeMode::Dirty,
                ChangeSet {
                    description: "working tree".to_owned(),
                    revision: "HEAD".into(),
                    files: changed,
                },
            ))
        }
    }
}

fn explanation_reason(workspace_wide: bool, exp: &AffectedExplanation) -> AffectedReason {
    if workspace_wide {
        AffectedReason::WorkspaceWide
    } else if exp.path.len() <= 1 {
        AffectedReason::Direct
    } else {
        AffectedReason::Dependency
    }
}

fn build_suggestions(
    candidates: &[SuggestionCandidate],
    base: Option<&str>,
    workspace_wide: bool,
) -> Vec<Suggestion> {
    let mut check_list: Vec<&SuggestionCandidate> =
        candidates.iter().filter(|c| c.caps.check).collect();
    check_list.sort_by(|a, b| {
        a.distance
            .cmp(&b.distance)
            .then_with(|| a.label.cmp(&b.label))
    });

    let mut test_list: Vec<&SuggestionCandidate> =
        candidates.iter().filter(|c| c.caps.test).collect();
    test_list.sort_by(|a, b| {
        a.distance
            .cmp(&b.distance)
            .then_with(|| a.label.cmp(&b.label))
    });

    let mut build_list: Vec<&SuggestionCandidate> =
        candidates.iter().filter(|c| c.caps.build).collect();
    // Prioritize build-only targets (not yet covered by check/test) before targets
    // already covered by check or test, then nearer changes first, then sorted label.
    build_list.sort_by(|a, b| {
        let a_covered = a.caps.check || a.caps.test;
        let b_covered = b.caps.check || b.caps.test;
        a_covered
            .cmp(&b_covered)
            .then_with(|| a.distance.cmp(&b.distance))
            .then_with(|| a.label.cmp(&b.label))
    });

    let mut suggestions = Vec::new();

    for c in &test_list {
        for target in &c.focused {
            suggestions.push(Suggestion {
                priority: 0,
                kind: CommandKind::Test,
                targets: vec![c.label.to_string()],
                target: Some(target.clone()),
                command: format!("anneal test {}", shell_arg(target)),
                argv: vec!["anneal".into(), "test".into(), target.clone()],
                reason: "focused Cargo member or dependent test, then verify the wider workspace"
                    .into(),
            });
        }
    }

    // 1. Checks (fastest compile/type feedback).
    if workspace_wide && check_list.len() >= 2 {
        suggestions.push(Suggestion {
            priority: 0,
            kind: CommandKind::Check,
            targets: sorted_labels(&check_list),
            target: None,
            command: "anneal check //...".to_owned(),
            argv: vec!["anneal".into(), "check".into(), "//...".into()],
            reason: format!(
                "workspace-wide fallback: run check groups across {} targets",
                check_list.len()
            ),
        });
    }
    for c in &check_list {
        let target = c.label.to_string();
        suggestions.push(Suggestion {
            priority: 0,
            kind: CommandKind::Check,
            targets: vec![target.clone()],
            target: Some(target.clone()),
            command: format!("anneal check {}", shell_arg(&target)),
            argv: vec!["anneal".into(), "check".into(), target],
            reason: format!("{}check group on {}", scope_prefix(c.reason), c.kind),
        });
    }

    // 2. Tests (behavioral verification).
    if let Some(base_ref) = base.filter(|_| test_list.len() >= 2) {
        suggestions.push(Suggestion {
            priority: 0,
            kind: CommandKind::Test,
            targets: sorted_labels(&test_list),
            target: None,
            command: format!("anneal test --base {}", shell_arg(base_ref)),
            argv: vec![
                "anneal".into(),
                "test".into(),
                "--base".into(),
                base_ref.to_owned(),
            ],
            reason: format!(
                "run {} affected test-capable targets in one graph",
                test_list.len()
            ),
        });
    } else if workspace_wide && test_list.len() >= 2 {
        suggestions.push(Suggestion {
            priority: 0,
            kind: CommandKind::Test,
            targets: sorted_labels(&test_list),
            target: None,
            command: "anneal test //...".to_owned(),
            argv: vec!["anneal".into(), "test".into(), "//...".into()],
            reason: format!(
                "workspace-wide fallback: run {} test-capable targets",
                test_list.len()
            ),
        });
    }
    for c in &test_list {
        let target = c.label.to_string();
        suggestions.push(Suggestion {
            priority: 0,
            kind: CommandKind::Test,
            targets: vec![target.clone()],
            target: Some(target.clone()),
            command: format!("anneal test {}", shell_arg(&target)),
            argv: vec!["anneal".into(), "test".into(), target],
            reason: format!("{}test actions on {}", scope_prefix(c.reason), c.kind),
        });
    }

    // 3. Builds (declared outputs).
    if workspace_wide && build_list.len() >= 2 {
        suggestions.push(Suggestion {
            priority: 0,
            kind: CommandKind::Build,
            targets: sorted_labels(&build_list),
            target: None,
            command: "anneal build //...".to_owned(),
            argv: vec!["anneal".into(), "build".into(), "//...".into()],
            reason: format!(
                "workspace-wide fallback: build {} build-capable targets",
                build_list.len()
            ),
        });
    }
    for c in &build_list {
        let target = c.label.to_string();
        suggestions.push(Suggestion {
            priority: 0,
            kind: CommandKind::Build,
            targets: vec![target.clone()],
            target: Some(target.clone()),
            command: format!("anneal build {}", shell_arg(&target)),
            argv: vec!["anneal".into(), "build".into(), target],
            reason: format!("{}declared outputs on {}", scope_prefix(c.reason), c.kind),
        });
    }

    for (idx, suggestion) in suggestions.iter_mut().enumerate() {
        suggestion.priority = idx + 1;
    }
    suggestions
}

fn sorted_labels(list: &[&SuggestionCandidate]) -> Vec<String> {
    let mut labels: Vec<String> = list.iter().map(|c| c.label.to_string()).collect();
    labels.sort();
    labels.dedup();
    labels
}

fn scope_prefix(reason: AffectedReason) -> &'static str {
    match reason {
        AffectedReason::Direct => "direct change; ",
        AffectedReason::Dependency => "transitively affected; ",
        AffectedReason::WorkspaceWide => "",
    }
}

fn print_human(report: &PlanReport) {
    for step in &report.required {
        println!("  required by verify  {}", step.argv().join(" "));
    }
    if !report.native_checks.is_empty() {
        println!("Configured host checks: {}. Review anneal.toml before running anneal verify --with-native.", report.native_checks.join(", "));
    }
    let scope = match report.mode {
        ChangeMode::Inferred | ChangeMode::Dirty => report.base.clone(),
        ChangeMode::Base => format!("base {}", report.base),
        ChangeMode::Since => format!("since {}", report.base),
    };

    if report.changed_files.is_empty()
        && report.targets.is_empty()
        && report.mode != ChangeMode::Inferred
    {
        println!("plan ({scope}) — no changes");
        if report.unconfigured {
            crate::native::print(&report.native);
        } else {
            crate::native::print_partial(&report.native);
        }
        return;
    }

    println!("plan ({scope})");
    if report.mode != ChangeMode::Inferred {
        println!("changes ({}):", report.changed_files.len());
    }
    for file in report.changed_files.iter().take(MAX_HUMAN_CHANGED_FILES) {
        println!("  {file}");
    }
    if report.changed_files.len() > MAX_HUMAN_CHANGED_FILES {
        println!(
            "  ... (+{} more)",
            report.changed_files.len() - MAX_HUMAN_CHANGED_FILES
        );
    }

    if report.unconfigured && !report.native.is_empty() {
        crate::native::print(&report.native);
        return;
    }
    if report.mode == ChangeMode::Inferred {
        println!("All workspace targets included");
    } else if let Some(reason) = &report.fallback_reason {
        println!("workspace-wide fallback: {reason}");
    } else if report.workspace_wide {
        let sample = report
            .unowned
            .first()
            .map(String::as_str)
            .unwrap_or("<unknown>");
        println!(
            "workspace-wide fallback: {} unowned change(s) outside any package (e.g. {sample}) — treating all {} target(s) as affected",
            report.unowned.len(),
            report.targets.len()
        );
    }

    if report.affected.is_empty() {
        println!("affected targets: none");
    } else {
        println!("affected targets ({}):", report.affected.len());
        for item in &report.affected {
            let files = format_files_summary(&item.files);
            match item.reason {
                AffectedReason::WorkspaceWide if report.fallback_reason.is_some() => {
                    println!("  {} [{}] — workspace-wide", item.target, item.kind);
                }
                AffectedReason::WorkspaceWide => {
                    println!(
                        "  {} [{}] — workspace-wide (unowned: {files})",
                        item.target, item.kind
                    );
                }
                AffectedReason::Direct => {
                    println!(
                        "  {} [{}] — direct (changed: {files})",
                        item.target, item.kind
                    );
                }
                AffectedReason::Dependency => {
                    let chain = item.path.join(" → ");
                    println!(
                        "  {} [{}] — via {chain} (changed: {files})",
                        item.target, item.kind
                    );
                }
            }
        }
    }

    if report.suggestions.is_empty() {
        println!("suggestions: none");
    } else {
        println!("suggestions:");
        for s in &report.suggestions {
            println!(
                "  {}. [{:<5}] {}  ({})",
                s.priority,
                s.kind.as_str(),
                s.command,
                s.reason
            );
        }
    }
    if !report.unconfigured {
        crate::native::print_partial(&report.native);
    }
}

fn format_files_summary(files: &[String]) -> String {
    let head: Vec<&str> = files
        .iter()
        .take(MAX_HUMAN_REASON_FILES)
        .map(String::as_str)
        .collect();
    if files.len() > MAX_HUMAN_REASON_FILES {
        format!(
            "{}, +{} more",
            head.join(", "),
            files.len() - MAX_HUMAN_REASON_FILES
        )
    } else {
        head.join(", ")
    }
}

fn normalize_path(path: &Path) -> String {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

pub(crate) fn shell_arg(value: &str) -> String {
    if !value.is_empty()
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(b, b'/' | b':' | b'.' | b'_' | b'-' | b'@' | b'~' | b'^')
        })
    {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;

    fn git_ok(root: &Path, args: &[&str]) {
        let out = Command::new("git")
            .args([
                "-c",
                "user.email=test@anneal.dev",
                "-c",
                "user.name=Anneal Test",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(root)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn init_repo() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        git_ok(root, &["init", "-q", "-b", "main"]);
        tmp
    }

    fn write_file(root: &Path, rel: &str, contents: &str) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, contents).unwrap();
    }

    #[test]
    fn rejects_both_base_and_since() {
        let tmp = init_repo();
        let err = build_plan(tmp.path(), Some("main"), Some("HEAD")).unwrap_err();
        assert!(err.contains("--base") && err.contains("--since"), "{err}");
    }

    #[test]
    fn clean_tree_reports_no_changes_without_writing_workspace() {
        let tmp = init_repo();
        let root = tmp.path();
        write_file(
            root,
            "pkg/BUILD",
            "genrule(name = \"pkg\", outs = [\"o\"], cmd = \"true\")\n",
        );
        git_ok(root, &["add", "."]);
        git_ok(root, &["commit", "-q", "-m", "init"]);

        let report = build_plan(root, None, None).unwrap();
        assert_eq!(report.version, 1);
        assert!(report.ok);
        assert_eq!(report.mode, ChangeMode::Dirty);
        assert_eq!(report.base, "working tree");
        assert!(report.changed_files.is_empty());
        assert!(report.targets.is_empty());
        assert!(report.affected.is_empty());
        assert!(report.suggestions.is_empty());
        assert!(!root.join(".anneal").exists());
    }

    #[test]
    fn dirty_untracked_new_package_resolves_ownership_not_workspace_wide() {
        let tmp = init_repo();
        let root = tmp.path();
        write_file(
            root,
            "existing/BUILD",
            "genrule(name = \"existing\", outs = [\"e\"], cmd = \"true\")\n",
        );
        git_ok(root, &["add", "."]);
        git_ok(root, &["commit", "-q", "-m", "init"]);

        // Brand-new untracked package directory: `git status --porcelain` collapses
        // it to `?? brand_new/`, which must not be misclassified as unowned.
        write_file(
            root,
            "brand_new/BUILD",
            "command_test(name = \"smoke\", cmd = \"true\")\n",
        );
        write_file(root, "brand_new/input.txt", "hello\n");

        let report = build_plan(root, None, None).unwrap();
        assert!(!report.workspace_wide);
        assert!(report.unowned.is_empty());
        assert_eq!(report.targets, vec!["//brand_new:smoke"]);
        assert_eq!(report.suggestions.len(), 1);
        assert_eq!(report.suggestions[0].kind, CommandKind::Test);
        assert_eq!(
            report.suggestions[0].command,
            "anneal test //brand_new:smoke"
        );
        assert!(!root.join(".anneal").exists());
    }

    #[test]
    fn rule_capabilities_respect_rule_kinds_and_attrs() {
        let tmp = init_repo();
        let root = tmp.path();
        write_file(
            root,
            "pkg/BUILD",
            r#"
filegroup(name = "fg", srcs = ["a.txt"])
genrule(name = "gen", deps = ["//pkg:fg"], outs = ["out"], cmd = "true")
command_test(name = "ct", deps = ["//pkg:fg"], cmd = "true")
cargo_workspace(name = "rs", data = ["//pkg:fg"])
alias(name = "rs_alias", actual = "//pkg:rs")
python_workspace(name = "py_min", srcs = ["a.py"], deps = ["//pkg:fg"])
python_workspace(name = "py_full", srcs = ["a.py"], deps = ["//pkg:fg"], test = ["-m", "unittest"], wheel = "pkg-0.1.0-py3-none-any.whl")
pnpm_workspace(name = "js_check", data = ["//pkg:fg"], scripts = {"typecheck": {"kind": "build"}})
pnpm_workspace(name = "js_test", data = ["//pkg:fg"], scripts = {"unit": {"kind": "test"}})
pnpm_workspace(name = "js_all", data = ["//pkg:fg"], scripts = {"check": {"kind": "build"}, "unit": {"kind": "test"}, "build": {"kind": "build", "output_dirs": ["dist"]}})
pnpm_workspace(name = "js_empty", data = ["//pkg:fg"])
nickel_eval(name = "cfg", src = "a.ncl")
tar_pkg(name = "pkg", deps = ["//pkg:gen"])
oci_image(name = "img", deps = ["//pkg:gen"])
http_file(name = "dl", url = "https://example.com/a", sha256 = "0000000000000000000000000000000000000000000000000000000000000000")
http_archive(name = "arc", url = "https://example.com/a.tar.gz", sha256 = "0000000000000000000000000000000000000000000000000000000000000000")
"#,
        );
        write_file(root, "pkg/a.txt", "v1\n");
        git_ok(root, &["add", "."]);
        git_ok(root, &["commit", "-q", "-m", "init"]);

        write_file(root, "pkg/a.txt", "v2\n");
        let report = build_plan(root, None, None).unwrap();

        let supports = |label: &str| -> Vec<CommandKind> {
            report
                .affected
                .iter()
                .find(|t| t.target == label)
                .unwrap_or_else(|| panic!("missing {label}"))
                .supports
                .clone()
        };

        assert_eq!(supports("//pkg:fg"), vec![]);
        assert_eq!(supports("//pkg:gen"), vec![CommandKind::Build]);
        assert_eq!(supports("//pkg:ct"), vec![CommandKind::Test]);
        assert_eq!(
            supports("//pkg:rs"),
            vec![CommandKind::Check, CommandKind::Test, CommandKind::Build]
        );
        assert_eq!(
            supports("//pkg:rs_alias"),
            vec![CommandKind::Check, CommandKind::Test, CommandKind::Build]
        );
        assert_eq!(supports("//pkg:py_min"), vec![CommandKind::Check]);
        assert_eq!(
            supports("//pkg:py_full"),
            vec![CommandKind::Check, CommandKind::Test, CommandKind::Build]
        );
        assert_eq!(supports("//pkg:js_check"), vec![CommandKind::Check]);
        assert_eq!(supports("//pkg:js_test"), vec![CommandKind::Test]);
        assert_eq!(
            supports("//pkg:js_all"),
            vec![CommandKind::Check, CommandKind::Test, CommandKind::Build]
        );
        assert_eq!(supports("//pkg:js_empty"), vec![]);
        assert_eq!(supports("//pkg:cfg"), vec![CommandKind::Build]);
        assert_eq!(supports("//pkg:pkg"), vec![CommandKind::Build]);
        assert_eq!(supports("//pkg:img"), vec![CommandKind::Build]);
        assert_eq!(supports("//pkg:dl"), vec![CommandKind::Build]);
        assert_eq!(supports("//pkg:arc"), vec![CommandKind::Build]);

        // Redundant alias is omitted from suggestions when its concrete target is affected.
        assert!(!report
            .suggestions
            .iter()
            .any(|s| s.target.as_deref() == Some("//pkg:rs_alias")));

        // Suggestions are strictly monotonic in phase priority: check <= test <= build.
        for pair in report.suggestions.windows(2) {
            assert!(
                pair[0].kind <= pair[1].kind,
                "out of phase order: {:?} before {:?}",
                pair[0],
                pair[1]
            );
            assert_eq!(pair[0].priority + 1, pair[1].priority);
        }
    }

    #[test]
    fn shell_arg_quotes_only_when_needed() {
        assert_eq!(shell_arg("origin/main"), "origin/main");
        assert_eq!(shell_arg("//app:app"), "//app:app");
        assert_eq!(shell_arg("HEAD~1"), "HEAD~1");
        assert_eq!(shell_arg("branch with space"), "'branch with space'");
        assert_eq!(shell_arg("a'b"), "'a'\\''b'");
    }

    #[test]
    fn base_and_since_include_untracked_and_stay_read_only() {
        let tmp = init_repo();
        let root = tmp.path();
        write_file(
            root,
            "pkg/BUILD",
            "command_test(name = \"ok\", cmd = \"true\")\n",
        );
        write_file(root, "pkg/a.txt", "v1\n");
        git_ok(root, &["add", "."]);
        git_ok(root, &["commit", "-q", "-m", "init"]);

        write_file(root, "pkg/a.txt", "v2\n");
        write_file(root, "pkg/sub/new.txt", "new\n");

        for (base, since, expected_mode) in [
            (Some("HEAD"), None, ChangeMode::Base),
            (None, Some("HEAD"), ChangeMode::Since),
        ] {
            let report = build_plan(root, base, since).unwrap();
            assert_eq!(report.mode, expected_mode);
            assert_eq!(report.changed_files, vec!["pkg/a.txt", "pkg/sub/new.txt"]);
            assert_eq!(report.targets, vec!["//pkg:ok"]);
            assert!(!root.join(".anneal").exists());
        }
    }
}
