//! Explain each root failure from recorded evidence only.
//!
//! A chain is reported only when the executed action graph shows it: a changed
//! file's current bytes are a direct input of an action, and that action's
//! output reaches the failing action through declared inputs. Target-level
//! selection paths are conservative and are reported separately as the
//! reason a step ran, never as a cause. Data flow does not prove causality.
use super::report::Row;
use super::{Kind, Scope, Step};
use crate::pipeline::{ActionRow, RowCode};
use anneal_action::{Action, ArtifactKind, InputSource};
use anneal_core::Label;
use anneal_exec::ActionResult;
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};

const MAX_BLOCKED: usize = 8;
const MAX_FILES: usize = 8;
const MAX_TEXT: usize = 240;

/// Evidence linking a failure to the change set, strongest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Evidence {
    /// The failing action itself reads a changed file.
    DirectInput,
    /// A changed file reaches the failing action through generated artifacts.
    GeneratedInput,
    /// Changes exist, but no action-level input path to this action was found.
    SelectionOnly,
    /// No change set to relate (full, explicit target or retry).
    NoChangeSet,
}

#[derive(Debug, Serialize)]
pub(super) struct Artifact {
    /// The producing action's logical output name.
    output: String,
    /// Content digest of the bytes the next action consumed.
    digest: String,
}

#[derive(Debug, Serialize)]
pub(super) struct Hop {
    action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    target: Option<String>,
    /// executed, cached, failed or blocked.
    status: &'static str,
    /// The input path inside the action that carries the change.
    reads: String,
    /// The routed artifact for every hop after the first.
    #[serde(skip_serializing_if = "Option::is_none")]
    artifact: Option<Artifact>,
}

#[derive(Debug, Serialize)]
pub(super) struct Selected {
    reason: &'static str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    path: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    files: Vec<PathBuf>,
}

#[derive(Debug, Serialize)]
pub(super) struct Diagnostic {
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<String>,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    line: Option<u64>,
}

#[derive(Debug, Serialize)]
pub(super) struct Explanation {
    action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    target: Option<String>,
    code: String,
    evidence: Evidence,
    /// complete, or partial when part of the upstream inputs could not be matched.
    input_scan: &'static str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    unchecked: Vec<&'static str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    changed_files: Vec<PathBuf>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    chain: Vec<Hop>,
    selected_by: Selected,
    #[serde(skip_serializing_if = "Option::is_none")]
    diagnostic: Option<Diagnostic>,
    #[serde(skip_serializing_if = "Option::is_none")]
    history: Option<String>,
    blocked: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    blocked_actions: Vec<String>,
    next: Vec<Vec<String>>,
}

pub(super) struct Context<'a> {
    pub actions: &'a [Action],
    pub results: &'a [ActionResult],
    pub rows: &'a [Row],
    pub requested_by: &'a BTreeMap<String, BTreeSet<Step>>,
    pub scope: &'a Scope,
    pub snapshot: Option<&'a crate::freshness::Snapshot>,
}

fn status(row: &Row) -> &'static str {
    match row.base.code {
        RowCode::Ok if row.base.cache == "none" => "executed",
        RowCode::Ok => "cached",
        RowCode::DependencyFailed => "blocked",
        _ => "failed",
    }
}

fn target_of(action: &str) -> Option<String> {
    action
        .split_whitespace()
        .find_map(|s| Label::parse(s).ok())
        .map(|l| l.to_string())
}

fn clip(text: &str) -> String {
    let text = text.trim();
    if text.len() <= MAX_TEXT {
        return text.to_owned();
    }
    format!("{}…", &text[..text.floor_char_boundary(MAX_TEXT)])
}

/// Same file, same bytes: the digest must match and the sandbox input path
/// must be a component suffix of the workspace path (or the reverse).
fn same_file(changed: &Path, input: &Path) -> bool {
    changed.ends_with(input) || input.ends_with(changed)
}

struct Changes<'a> {
    by_digest: HashMap<&'a str, Vec<&'a Path>>,
    unmatched: bool,
}

impl<'a> Changes<'a> {
    fn new(scope: &'a Scope, snapshot: Option<&'a crate::freshness::Snapshot>) -> Self {
        let mut by_digest: HashMap<&str, Vec<&Path>> = HashMap::new();
        let mut unmatched = false;
        for path in &scope.changed {
            let value = snapshot.and_then(|s| path.to_str().and_then(|p| s.get(p)));
            match value
                .filter(|v| !v.starts_with("link:"))
                .and_then(|v| v.get(2..))
            {
                Some(hex) => by_digest.entry(hex).or_default().push(path),
                // Deleted, symlinked or unsnapshotted paths cannot be matched by content.
                None => unmatched = true,
            }
        }
        Self {
            by_digest,
            unmatched,
        }
    }

    /// Changed files that are direct inputs of `action`, with the input path.
    fn direct(&self, action: &Action, tree: &mut bool) -> Vec<(String, &'a Path)> {
        let mut found = Vec::new();
        for input in action.inputs().values() {
            let InputSource::Blob(digest) = &input.source else {
                continue;
            };
            if input.kind == ArtifactKind::Tree {
                *tree = true;
                continue;
            }
            let hex = digest.to_hex();
            for changed in self.by_digest.get(hex.as_str()).into_iter().flatten() {
                if same_file(changed, &input.path) {
                    found.push((input.path.display().to_string(), *changed));
                }
            }
        }
        found
    }
}

pub(super) fn explain(ctx: &Context<'_>) -> Vec<Explanation> {
    if !ctx.rows.iter().any(|row| row.base.code.failed()) {
        return Vec::new();
    }
    let index: HashMap<&str, usize> = ctx
        .actions
        .iter()
        .enumerate()
        .map(|(i, a)| (a.name(), i))
        .collect();
    let changes = Changes::new(ctx.scope, ctx.snapshot);
    let mut blocked: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (action, result) in ctx.actions.iter().zip(ctx.results) {
        if let Some(cause) = result.skipped_dependency.as_deref() {
            blocked.entry(cause).or_default().push(action.name());
        }
    }
    let mut out = Vec::new();
    for (i, row) in ctx.rows.iter().enumerate() {
        let code = row.base.code;
        if !code.failed() {
            continue;
        }
        let Some(action) = ctx.actions.get(i) else {
            continue;
        };
        let name = action.name();
        let mut tree = false;
        let (chain, files) = if changes.by_digest.is_empty() {
            (Vec::new(), Vec::new())
        } else {
            trace(ctx, &index, &changes, i, &mut tree)
        };
        let evidence = match chain.len() {
            0 if ctx.scope.changed.is_empty() => Evidence::NoChangeSet,
            0 => Evidence::SelectionOnly,
            1 => Evidence::DirectInput,
            _ => Evidence::GeneratedInput,
        };
        let mut unchecked = Vec::new();
        if !ctx.scope.changed.is_empty() {
            if ctx.snapshot.is_none() {
                unchecked.push("no_snapshot");
            } else if changes.unmatched {
                unchecked.push("deleted_or_linked_files");
            }
            if tree {
                unchecked.push("tree_inputs");
            }
        }
        let steps = ctx.requested_by.get(name);
        let selected_by = selected(ctx.scope, steps);
        let mut next = Vec::new();
        // The nearest producer's recorded outputs show what the consumer read.
        if let Some(producer) = chain.iter().rev().nth(1) {
            let built = ctx
                .requested_by
                .get(producer.action.as_str())
                .is_some_and(|s| s.iter().any(|s| s.kind == Kind::Build));
            if built && producer.status != "failed" {
                if let Some(target) = producer.target.as_deref() {
                    let base = Label::parse(target).map(|l| l.base().to_string());
                    next.push(vec![
                        "anneal".into(),
                        "inspect".into(),
                        base.unwrap_or(target.into()),
                    ]);
                }
            }
        }
        for step in steps.into_iter().flatten() {
            next.push(step.argv().iter().map(|s| s.to_string()).collect());
        }
        if evidence == Evidence::SelectionOnly
            && matches!(ctx.scope.mode, "affected" | "quick")
            && !ctx.scope.workspace_wide
        {
            if let Some(target) = target_of(name)
                .and_then(|t| Label::parse(&t).ok())
                .map(|l| l.base().to_string())
            {
                let mut argv = vec!["anneal".into(), "why-not".into(), target];
                argv.extend(ctx.scope.compare.iter().cloned());
                next.push(argv);
            }
        }
        let mut stopped = blocked.get(name).cloned().unwrap_or_default();
        stopped.sort_unstable();
        out.push(Explanation {
            action: name.to_owned(),
            target: target_of(name),
            code: code.as_str().to_owned(),
            evidence,
            input_scan: if unchecked.is_empty() {
                "complete"
            } else {
                "partial"
            },
            unchecked,
            changed_files: files.into_iter().take(MAX_FILES).collect(),
            chain,
            selected_by,
            diagnostic: diagnostic(&row.base),
            history: row.comparison.map(str::to_owned),
            blocked: stopped.len(),
            blocked_actions: stopped
                .into_iter()
                .take(MAX_BLOCKED)
                .map(str::to_owned)
                .collect(),
            next,
        });
    }
    // Failures with a confirmed input path first; ties keep action order.
    out.sort_by_key(|e| e.evidence);
    out
}

/// Shortest declared-input path from an action that reads a changed file to
/// the failing action. Breadth-first over producers in input-name order.
fn trace(
    ctx: &Context<'_>,
    index: &HashMap<&str, usize>,
    changes: &Changes<'_>,
    failing: usize,
    tree: &mut bool,
) -> (Vec<Hop>, Vec<PathBuf>) {
    // parent[producer] = (consumer, consumer input path, producer output name)
    let mut parent: HashMap<usize, (usize, String, String)> = HashMap::new();
    let mut seen = BTreeSet::from([failing]);
    let mut queue = VecDeque::from([failing]);
    while let Some(at) = queue.pop_front() {
        let action = &ctx.actions[at];
        let direct = changes.direct(action, tree);
        if !direct.is_empty() {
            let reads = direct[0].0.clone();
            let mut files: Vec<PathBuf> = direct.iter().map(|(_, p)| p.to_path_buf()).collect();
            files.sort();
            files.dedup();
            let mut hops = vec![hop(ctx, at, reads, None)];
            let mut cur = at;
            while let Some((consumer, input, output)) = parent.get(&cur) {
                let digest = ctx.results[cur]
                    .outputs
                    .get(output)
                    .map(|d| d.to_hex())
                    .unwrap_or_default();
                hops.push(hop(
                    ctx,
                    *consumer,
                    input.clone(),
                    Some(Artifact {
                        output: output.clone(),
                        digest,
                    }),
                ));
                cur = *consumer;
            }
            return (hops, files);
        }
        for input in action.inputs().values() {
            if let InputSource::Output { action: from, name } = &input.source {
                if let Some(&p) = index.get(from.as_str()) {
                    if seen.insert(p) {
                        parent.insert(p, (at, input.path.display().to_string(), name.clone()));
                        queue.push_back(p);
                    }
                }
            }
        }
    }
    (Vec::new(), Vec::new())
}

fn hop(ctx: &Context<'_>, i: usize, reads: String, artifact: Option<Artifact>) -> Hop {
    let name = ctx.actions[i].name();
    Hop {
        action: name.to_owned(),
        target: target_of(name),
        status: ctx.rows.get(i).map_or("executed", status),
        reads,
        artifact,
    }
}

fn selected(scope: &Scope, steps: Option<&BTreeSet<Step>>) -> Selected {
    let mut sel = Selected {
        reason: match scope.mode {
            "retry" => "retry",
            "full" | "baseline" => "full_workspace",
            "target" => "explicit_target",
            _ if scope.fallback_reason.is_some() => "history_unavailable",
            _ if scope.workspace_wide => "unowned_change",
            _ => "required",
        },
        path: Vec::new(),
        files: Vec::new(),
    };
    if scope.workspace_wide {
        sel.files = scope.unowned.iter().take(MAX_FILES).cloned().collect();
    }
    if !matches!(scope.mode, "affected" | "quick") || scope.workspace_wide {
        return sel;
    }
    for step in steps.into_iter().flatten() {
        let base = Label::parse(&step.target)
            .map(|l| l.base().to_string())
            .unwrap_or_else(|_| step.target.clone());
        if let Some((path, files)) = scope.affected.get(&base) {
            sel.reason = if path.len() > 1 {
                "downstream"
            } else {
                "changed_package"
            };
            sel.path = path.clone();
            sel.files = files.iter().take(MAX_FILES).cloned().collect();
            return sel;
        }
    }
    if steps.is_some_and(|s| s.iter().any(|s| scope.required.contains(s))) {
        sel.reason = "required";
    } else {
        // A step can also run as a prerequisite of another selected step.
        sel.reason = "prerequisite";
    }
    sel
}

fn diagnostic(row: &ActionRow) -> Option<Diagnostic> {
    let d = &row.diagnostics;
    if let Some(d) = d
        .iter()
        .find(|d| d["location"].is_object())
        .or_else(|| d.first())
    {
        let loc = &d["location"];
        return Some(Diagnostic {
            code: d["code"].as_str().map(str::to_owned),
            message: clip(d["message"].as_str().unwrap_or_default()),
            file: loc["workspace_file"]
                .as_str()
                .or(loc["file"].as_str())
                .map(str::to_owned),
            line: loc["line"].as_u64(),
        });
    }
    if let Some(case) = row.failed_cases.first() {
        return Some(Diagnostic {
            code: Some("failed_case".into()),
            message: clip(&format!(
                "{}{}",
                case.name,
                case.message
                    .as_deref()
                    .map(|m| format!(": {}", m.lines().next().unwrap_or_default()))
                    .unwrap_or_default()
            )),
            file: None,
            line: None,
        });
    }
    let message = row.message.as_deref()?;
    let line = message.lines().rev().find(|l| !l.trim().is_empty())?;
    Some(Diagnostic {
        code: None,
        message: clip(line),
        file: None,
        line: None,
    })
}

fn shell(argv: &[String]) -> String {
    argv.iter()
        .map(|a| crate::plan::shell_arg(a))
        .collect::<Vec<_>>()
        .join(" ")
}

impl Explanation {
    pub(super) fn action(&self) -> &str {
        &self.action
    }

    /// Compact human lines printed beneath a failing action.
    pub(super) fn lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        let why = match self.evidence {
            Evidence::DirectInput | Evidence::GeneratedInput => {
                let mut parts: Vec<String> = self
                    .changed_files
                    .iter()
                    .take(3)
                    .map(|f| f.display().to_string().escape_debug().to_string())
                    .collect();
                if self.changed_files.len() > 3 {
                    parts.push(format!("(+{} more)", self.changed_files.len() - 3));
                }
                let mut text = parts.join(", ");
                for hop in &self.chain {
                    if hop.artifact.is_some() {
                        text.push_str(&format!(" -> {}", hop.reads.escape_debug()));
                    }
                    text.push_str(&format!(
                        " -> {}",
                        hop.target.as_deref().unwrap_or(&hop.action)
                    ));
                    if hop.status != "executed" {
                        text.push_str(&format!(" ({})", hop.status));
                    }
                }
                text
            }
            Evidence::SelectionOnly => {
                let mut text = "no changed file reaches this action's inputs".to_string();
                if self.input_scan == "partial" {
                    text = format!(
                        "no input path from a changed file confirmed ({} unchecked)",
                        self.unchecked.join(", ")
                    );
                }
                text
            }
            Evidence::NoChangeSet => "no change set to relate".into(),
        };
        lines.push(format!("why    {why}"));
        let selected = match self.selected_by.reason {
            "downstream" | "changed_package" => format!(
                "selected {}: {}",
                self.selected_by.reason.replace('_', " "),
                self.selected_by.path.join(" -> ")
            ),
            "unowned_change" => format!(
                "selected workspace-wide for {}",
                self.selected_by
                    .files
                    .iter()
                    .take(3)
                    .map(|f| f.display().to_string().escape_debug().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            "required" => "selected by [[verify.required]]".into(),
            other => format!("selected: {}", other.replace('_', " ")),
        };
        if matches!(
            self.evidence,
            Evidence::SelectionOnly | Evidence::NoChangeSet
        ) {
            lines.push(format!("       {selected}"));
        }
        if let Some(d) = &self.diagnostic {
            let at = match (&d.file, d.line) {
                (Some(f), Some(l)) => format!("{}:{l}  ", f.escape_debug()),
                (Some(f), None) => format!("{}  ", f.escape_debug()),
                _ => String::new(),
            };
            lines.push(format!(
                "error  {at}{}{}",
                d.code
                    .as_deref()
                    .filter(|c| *c != "failed_case")
                    .map(|c| format!("{c}: "))
                    .unwrap_or_default(),
                d.message.escape_debug()
            ));
        }
        match self.history.as_deref() {
            Some("same_failure") => lines.push("seen   same failure in the comparison run".into()),
            Some("changed_failure") => {
                lines.push("seen   failed differently in the comparison run".into())
            }
            _ => {}
        }
        if self.blocked > 0 {
            lines.push(format!("blocks {} dependent action(s)", self.blocked));
        }
        if let Some(first) = self.next.first() {
            lines.push(format!("next   {}", shell(first)));
        }
        lines
    }
}

/// Deduplicated next commands for the whole run, most specific first.
pub(super) fn next_commands(
    explanations: &[Explanation],
    scope: &Scope,
    decision: &super::report::Decision,
) -> Vec<Vec<String>> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    let mut push = |argv: Vec<String>| {
        if seen.insert(argv.clone()) {
            out.push(argv);
        }
    };
    for e in explanations {
        for argv in &e.next {
            push(argv.clone());
        }
    }
    let argv = |s: &[&str]| s.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    if !explanations.is_empty() {
        push(argv(&["anneal", "retry"]));
    }
    if !decision.gate.blockers().is_empty() {
        push(argv(&["anneal", "audit", "--strict"]));
    }
    if !scope.deferred.is_empty() {
        push(argv(&["anneal", "verify"]));
    }
    if decision.native_pending() {
        push(argv(&["anneal", "verify", "--with-native"]));
    }
    out
}

pub(super) fn print_next(next: &[Vec<String>]) {
    if next.is_empty() {
        return;
    }
    println!("Next:");
    for argv in next.iter().take(6) {
        println!("  {}", shell(argv));
    }
}

/// The opt-in compact result. Full reports keep the v1 contract unchanged.
pub(super) fn compact(out: &super::Results<'_>) -> Value {
    let (scope, decision, summary) = (out.scope, out.decision, &out.summary);
    let failed = out.rows.iter().filter(|r| r.base.code.failed()).count();
    let mut compact = serde_json::json!({
        "version": 1,
        "format": "compact",
        "command": if scope.mode == "retry" { "retry" } else { "verify" },
        "ok": decision.ok,
        "complete": decision.complete,
        "mode": scope.mode,
        "selection": scope.selection,
        "counts": {
            "actions": out.rows.len(),
            "failed": failed,
            "blocked": summary.skipped,
            "executed": summary.executed,
            "local_hits": summary.local_hits,
            "remote_hits": summary.remote_hits,
        },
        "failures": out.explanations,
        "next": out.next,
    });
    if !out.warnings.is_empty() {
        compact["warnings"] = out
            .warnings
            .iter()
            .take(16)
            .map(|w| {
                let mut item = serde_json::json!({"code": w["code"]});
                for key in ["path", "action", "target"] {
                    if !w[key].is_null() {
                        item[key] = w[key].clone();
                    }
                }
                item
            })
            .collect();
    }
    let blockers = decision.gate.blockers();
    if !blockers.is_empty() {
        compact["blockers"] = serde_json::json!(blockers);
    }
    if !decision.issues.is_empty() {
        compact["generated_issues"] = serde_json::json!(decision.issues);
    }
    if !decision.native.is_empty() {
        compact["native_checks"] = decision
            .native
            .iter()
            .map(|c| serde_json::json!({"name": c.name, "status": c.status}))
            .collect();
    }
    if !scope.deferred.is_empty() {
        compact["deferred"] = serde_json::json!(scope.deferred);
    }
    if !scope.unsupported.is_empty() {
        compact["unsupported"] = serde_json::json!(scope.unsupported);
    }
    if let Some(path) = out.receipt {
        compact["receipt"] = path.display().to_string().into();
    }
    compact
}
