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

use anneal_core::Label;
use anneal_loader::{load_workspace, TargetDecl, TargetGraph};
use anneal_query::{affected_explained, AffectedExplanation};
use anneal_rules::{builtin_rules, AttrValue};
use serde::Serialize;

const MAX_HUMAN_CHANGED_FILES: usize = 20;
const MAX_HUMAN_REASON_FILES: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct PlanReport {
    version: u32,
    ok: bool,
    mode: ChangeMode,
    base: String,
    changed_files: Vec<String>,
    unowned: Vec<String>,
    workspace_wide: bool,
    targets: Vec<String>,
    affected: Vec<AffectedTarget>,
    suggestions: Vec<Suggestion>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ChangeMode {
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

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Capabilities {
    check: bool,
    test: bool,
    build: bool,
}

impl Capabilities {
    fn as_vec(self) -> Vec<CommandKind> {
        let mut out = Vec::with_capacity(3);
        if self.check {
            out.push(CommandKind::Check);
        }
        if self.test {
            out.push(CommandKind::Test);
        }
        if self.build {
            out.push(CommandKind::Build);
        }
        out
    }
}

struct SuggestionCandidate {
    label: Label,
    focused_lib: Option<String>,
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
) -> Result<i32, String> {
    if !root.is_dir() {
        return Err(format!("missing workspace directory {}", root.display()));
    }
    let report = build_plan(root, base, since)?;
    if json {
        println!(
            "{}",
            serde_json::to_string(&report).map_err(|e| e.to_string())?
        );
    } else {
        print_human(&report);
    }
    Ok(0)
}

fn build_plan(root: &Path, base: Option<&str>, since: Option<&str>) -> Result<PlanReport, String> {
    let (mode, base_desc, changed) = collect_changes(root, base, since)?;
    let changed_files: Vec<String> = changed.iter().map(|p| normalize_path(p)).collect();

    if changed.is_empty() {
        return Ok(PlanReport {
            version: 1,
            ok: true,
            mode,
            base: base_desc,
            changed_files,
            unowned: Vec::new(),
            workspace_wide: false,
            targets: Vec::new(),
            affected: Vec::new(),
            suggestions: Vec::new(),
        });
    }

    let graph = load_workspace(root, &builtin_rules()).map_err(|e| e.to_string())?;
    let (result, explanations) = affected_explained(root, &graph, &changed);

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
            Some(d) => resolve_capabilities(&graph, d),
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
            supports: caps.as_vec(),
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
                focused_lib: if kind == "cargo_workspace" && reason == AffectedReason::Direct {
                    changed_library(root, &base_label, &exp.files)
                } else {
                    None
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

    Ok(PlanReport {
        version: 1,
        ok: true,
        mode,
        base: base_desc,
        changed_files,
        unowned,
        workspace_wide: result.workspace_wide,
        targets,
        affected,
        suggestions,
    })
}

fn collect_changes(
    root: &Path,
    base: Option<&str>,
    since: Option<&str>,
) -> Result<(ChangeMode, String, Vec<PathBuf>), String> {
    match (base, since) {
        (Some(_), Some(_)) => {
            Err("specify either --base <git-ref> or --since <git-ref>, not both".to_owned())
        }
        (Some(git_ref), None) => {
            let (desc, changed) = crate::query::change_set(Some(git_ref), None, root)?;
            Ok((ChangeMode::Base, desc, changed))
        }
        (None, Some(git_ref)) => {
            let (desc, changed) = crate::query::change_set(None, Some(git_ref), root)?;
            Ok((ChangeMode::Since, desc, changed))
        }
        (None, None) => {
            // `git status --porcelain` collapses new untracked directories into a single
            // trailing-slash entry (`?? dir/`). Replace collapsed directory markers with
            // individual untracked files so package ownership resolves accurately.
            let mut changed: Vec<PathBuf> = anneal_query::changes::dirty(root)
                .map_err(|e| e.to_string())?
                .into_iter()
                .filter(|p| !p.to_string_lossy().ends_with('/'))
                .collect();
            for path in anneal_query::changes::untracked(root).map_err(|e| e.to_string())? {
                changed.push(path);
            }
            changed.sort();
            changed.dedup();
            Ok((ChangeMode::Dirty, "working tree".to_owned(), changed))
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

/// Derive runnable command capabilities from a target's rule kind and attributes.
///
/// For an `alias`, follows the `actual` chain (with cycle protection) and also returns
/// the resolved concrete target's base label so duplicate suggestions can be avoided
/// when the concrete target is itself affected.
fn resolve_capabilities(graph: &TargetGraph, decl: &TargetDecl) -> (Capabilities, Option<Label>) {
    if decl.kind != "alias" {
        return (rule_capabilities(decl), None);
    }

    let mut current = decl;
    let mut visited: BTreeSet<Label> = BTreeSet::new();
    visited.insert(current.label.base());
    let mut pinned_subtarget: Option<String> = None;

    while current.kind == "alias" {
        let actual = current
            .attrs
            .label("actual")
            .ok()
            .or_else(|| current.deps.first());
        let Some(actual) = actual else {
            return (Capabilities::default(), None);
        };
        if let Some(sub) = actual.subtarget() {
            if pinned_subtarget.is_some() {
                return (Capabilities::default(), None);
            }
            pinned_subtarget = Some(sub.to_owned());
        }
        let next_base = actual.base();
        if !visited.insert(next_base.clone()) {
            return (Capabilities::default(), None);
        }
        let Some(next_decl) = graph.get(&next_base) else {
            return (Capabilities::default(), None);
        };
        current = next_decl;
    }

    let concrete_label = current.label.base();
    let base_caps = rule_capabilities(current);
    let caps = match pinned_subtarget.as_deref() {
        None => base_caps,
        Some(sub) if sub.starts_with("test:") => Capabilities {
            check: false,
            test: base_caps.test,
            build: false,
        },
        Some("check") => Capabilities {
            check: false,
            test: false,
            build: base_caps.check,
        },
        Some(sub) => Capabilities {
            check: false,
            test: false,
            build: base_caps.build || pnpm_has_build_script(current, sub),
        },
    };
    (caps, Some(concrete_label))
}

fn rule_capabilities(decl: &TargetDecl) -> Capabilities {
    match decl.kind.as_str() {
        "cargo_workspace" => Capabilities {
            check: true,
            test: true,
            build: true,
        },
        "python_workspace" => {
            let has_test = decl
                .attrs
                .string_list_opt("test")
                .ok()
                .is_some_and(|args| !args.is_empty());
            let has_wheel = decl.attrs.string_opt("wheel").ok().flatten().is_some();
            Capabilities {
                check: true,
                test: has_test,
                build: has_wheel,
            }
        }
        "pnpm_workspace" => {
            let mut caps = Capabilities::default();
            if let Ok(Some(scripts)) = decl.attrs.dict_opt("scripts") {
                for (name, spec) in scripts {
                    let Some(table) = spec.as_dict() else {
                        continue;
                    };
                    let Some(kind) = table.get("kind").and_then(AttrValue::as_str) else {
                        continue;
                    };
                    match kind {
                        "test" => caps.test = true,
                        "build" => {
                            if matches!(name.as_str(), "check" | "typecheck") {
                                caps.check = true;
                            }
                            let has_outputs = table
                                .get("outputs")
                                .and_then(AttrValue::as_string_list)
                                .is_some_and(|v| !v.is_empty());
                            let has_output_dirs = table
                                .get("output_dirs")
                                .and_then(AttrValue::as_string_list)
                                .is_some_and(|v| !v.is_empty());
                            if has_outputs || has_output_dirs {
                                caps.build = true;
                            }
                        }
                        _ => {}
                    }
                }
            }
            caps
        }
        "command_test" => Capabilities {
            check: false,
            test: true,
            build: false,
        },
        "genrule" => {
            let has_outs = decl
                .attrs
                .string_list_opt("outs")
                .ok()
                .is_some_and(|v| !v.is_empty());
            let has_out_dirs = decl
                .attrs
                .string_list_opt("out_dirs")
                .ok()
                .is_some_and(|v| !v.is_empty());
            Capabilities {
                check: false,
                test: false,
                build: has_outs || has_out_dirs,
            }
        }
        "nickel_eval" | "tar_pkg" | "oci_image" | "http_file" | "http_archive" => Capabilities {
            check: false,
            test: false,
            build: true,
        },
        "filegroup" => Capabilities::default(),
        _ => Capabilities::default(),
    }
}

fn pnpm_has_build_script(decl: &TargetDecl, script_name: &str) -> bool {
    if decl.kind != "pnpm_workspace" {
        return false;
    }
    let Ok(Some(scripts)) = decl.attrs.dict_opt("scripts") else {
        return false;
    };
    scripts
        .get(script_name)
        .and_then(AttrValue::as_dict)
        .and_then(|table| table.get("kind"))
        .and_then(AttrValue::as_str)
        == Some("build")
}

/// Suggest a fast first test only when all edits in this package are Rust
/// sources in one explicitly named member. Leave full coverage in the plan.
/// Do not invoke cargo metadata or attempt Cargo's glob/path-dependency rules.
fn changed_library(root: &Path, label: &Label, files: &[PathBuf]) -> Option<String> {
    let dir = root.join(label.package()).canonicalize().ok()?;
    let manifest = |path: &Path| -> Option<toml::Value> {
        let path = path.join("Cargo.toml");
        if !path.symlink_metadata().ok()?.is_file() {
            return None;
        }
        std::fs::read_to_string(path).ok()?.parse().ok()
    };
    let cargo = manifest(&dir)?;
    let workspace = cargo.get("workspace")?;
    let members = workspace.get("members")?.as_array()?;
    let member = members.iter().filter_map(toml::Value::as_str).find(|m| {
        let src = Path::new(label.package()).join(m).join("src");
        files.iter().all(|file| {
            file.strip_prefix(&src).is_ok_and(|rel| {
                rel.extension().is_some_and(|e| e == "rs")
                    && !rel.starts_with("bin")
                    && rel != Path::new("main.rs")
            })
        })
    })?;
    if member.is_empty()
        || !Path::new(member)
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
        || member.contains(['*', '?', '['])
        || workspace
            .get("exclude")
            .and_then(toml::Value::as_array)
            .is_some_and(|list| {
                list.iter()
                    .filter_map(toml::Value::as_str)
                    .any(|p| p.contains(['*', '?', '[']) || Path::new(p) == Path::new(member))
            })
    {
        return None;
    }
    let path = dir.join(member);
    if path.canonicalize().ok()? != path || !path.join("src/lib.rs").is_file() {
        return None;
    }
    let member = manifest(&path)?;
    let package = member.get("package")?;
    let name = package.get("name")?.as_str()?;
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        || package.get("autolib").and_then(toml::Value::as_bool) == Some(false)
        || member.get("lib").is_some_and(|lib| {
            lib.get("test").and_then(toml::Value::as_bool) == Some(false)
                || lib.get("harness").and_then(toml::Value::as_bool) == Some(false)
                || lib
                    .get("path")
                    .is_some_and(|p| p.as_str() != Some("src/lib.rs"))
        })
    {
        return None;
    }
    Some(name.to_owned())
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
        if let Some(name) = &c.focused_lib {
            let target = format!("{}[test:unit:{name}]", c.label);
            suggestions.push(Suggestion {
                priority: 0,
                kind: CommandKind::Test,
                targets: vec![c.label.to_string()],
                target: Some(target.clone()),
                command: format!("anneal test {}", shell_arg(&target)),
                argv: vec!["anneal".into(), "test".into(), target],
                reason: format!("run {name} library tests first, then verify the wider workspace"),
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
    let scope = match report.mode {
        ChangeMode::Dirty => report.base.clone(),
        ChangeMode::Base => format!("base {}", report.base),
        ChangeMode::Since => format!("since {}", report.base),
    };

    if report.changed_files.is_empty() {
        println!("plan ({scope}) — no changes");
        return;
    }

    println!("plan ({scope})");
    println!("changes ({}):", report.changed_files.len());
    for file in report.changed_files.iter().take(MAX_HUMAN_CHANGED_FILES) {
        println!("  {file}");
    }
    if report.changed_files.len() > MAX_HUMAN_CHANGED_FILES {
        println!(
            "  ... (+{} more)",
            report.changed_files.len() - MAX_HUMAN_CHANGED_FILES
        );
    }

    if report.workspace_wide {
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

fn shell_arg(value: &str) -> String {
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
}
