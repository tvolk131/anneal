//! Scenario execution engine: isolated private workspace, step execution,
//! exact verification assertions, unrelated-failure detection, and clean-vs-warm
//! semantic parity checks.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Instant;

use serde::Serialize;
use serde_json::{json, Value};
use tempfile::Builder;

use super::safety::{
    apply_validated_patch, copy_workspace_excluding_anneal, ensure_no_symlink_components,
    resolve_host_path, run_git, scenario_anneal_env, validate_anneal_toml_policy, validate_git_ref,
    validate_workspace_rel_path,
};
use super::source::{
    backup_preserved_paths, clear_workspace_preserving_git_and_anneal, materialize_source,
    overlay_staged_tree, restore_preserved_paths,
};
use super::spec::{
    ActionExpect, ApplyPatchStep, CommitStep, CompareCleanVsWarmStep, EditSpec, EditStep,
    RevertStep, ScenarioSpec, SourceSpec, StepKind, SwapSourceStep, VerifyExpect, VerifyMode,
    VerifyStep,
};

#[derive(Debug, Clone, Serialize)]
pub struct ScenarioReport {
    pub version: u32,
    pub ok: bool,
    pub command: &'static str,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub file: String,
    pub initial_source: String,
    pub wall_ms: u64,
    pub summary: ScenarioSummary,
    pub steps: Vec<StepReport>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScenarioSummary {
    pub total_steps: usize,
    pub passed_steps: usize,
    pub failed_steps: usize,
    pub skipped_steps: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct StepReport {
    pub index: usize,
    pub name: String,
    pub kind: &'static str,
    pub status: &'static str,
    pub ok: bool,
    pub wall_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mismatches: Vec<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct CasesObservation {
    pub total: u64,
    pub failed: u64,
    pub skipped: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ActionObservation {
    pub action: String,
    pub code: String,
    pub cache: String,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub output_digests: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cases: Option<CasesObservation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed_cases: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked_count: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct VerifySummaryCounts {
    pub executed: u64,
    pub skipped: u64,
    pub local_hits: u64,
    pub remote_hits: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct VerifyObservation {
    pub exit_code: i32,
    pub ok: bool,
    pub complete: bool,
    pub mode: String,
    pub wall_ms: u64,
    pub targets: Vec<String>,
    pub summary: VerifySummaryCounts,
    pub actions: Vec<ActionObservation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub empty_steps: Vec<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub zero_case_actions: Vec<String>,
    pub native_checks_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command_error: Option<String>,
}

struct WorkspaceCtx<'a> {
    host_root: &'a Path,
    anneal_bin: &'a super::ScenarioBinary,
    temp_root: &'a Path,
    repo: PathBuf,
    store_dir: PathBuf,
    source_store_dir: PathBuf,
    sources: BTreeMap<String, SourceSpec>,
    stage_counter: usize,
}

impl<'a> WorkspaceCtx<'a> {
    fn next_stage_dir(&mut self, tag: &str) -> Result<PathBuf, String> {
        self.stage_counter += 1;
        let dir = self
            .temp_root
            .join(format!("stage-{}-{tag}", self.stage_counter));
        fs::create_dir_all(&dir)
            .map_err(|e| format!("creating staging dir {}: {e}", dir.display()))?;
        Ok(dir)
    }
}

/// Execute a validated `ScenarioSpec` in a fresh private workspace.
pub fn run_scenario(
    host_root: &Path,
    file_display: &str,
    spec: &ScenarioSpec,
    anneal_bin: &super::ScenarioBinary,
) -> Result<ScenarioReport, String> {
    let started = Instant::now();
    let (sources, initial_source_name) = spec.resolved_sources()?;

    let tmp = Builder::new()
        .prefix("anneal-scenario-")
        .tempdir()
        .map_err(|e| format!("creating private scenario workspace: {e}"))?;

    let repo = tmp.path().join("repo");
    let store_dir = tmp.path().join("store");
    let source_store_dir = tmp.path().join("source-store");
    fs::create_dir_all(&repo).map_err(|e| format!("creating repo dir: {e}"))?;
    fs::create_dir_all(&store_dir).map_err(|e| format!("creating store dir: {e}"))?;
    fs::create_dir_all(&source_store_dir).map_err(|e| format!("creating source store dir: {e}"))?;

    let mut ctx = WorkspaceCtx {
        host_root,
        anneal_bin,
        temp_root: tmp.path(),
        repo,
        store_dir,
        source_store_dir,
        sources,
        stage_counter: 0,
    };

    initialize_workspace(&mut ctx, &initial_source_name, spec)?;

    let mut step_reports = Vec::with_capacity(spec.steps.len());
    let mut failed = false;

    for (idx, step) in spec.steps.iter().enumerate() {
        let index = idx + 1;
        let name = step_name(step, index);
        let kind_name = step_kind_name(step);

        if failed {
            step_reports.push(StepReport {
                index,
                name,
                kind: kind_name,
                status: "skipped",
                ok: false,
                wall_ms: 0,
                details: None,
                mismatches: Vec::new(),
            });
            continue;
        }

        let step_started = Instant::now();
        let outcome = execute_step(&mut ctx, step)?;
        let wall_ms = step_started.elapsed().as_millis() as u64;
        let step_ok = outcome.mismatches.is_empty();
        if !step_ok {
            failed = true;
        }
        step_reports.push(StepReport {
            index,
            name,
            kind: kind_name,
            status: if step_ok { "passed" } else { "failed" },
            ok: step_ok,
            wall_ms,
            details: Some(outcome.details),
            mismatches: outcome.mismatches,
        });
    }

    let passed_steps = step_reports.iter().filter(|s| s.status == "passed").count();
    let failed_steps = step_reports.iter().filter(|s| s.status == "failed").count();
    let skipped_steps = step_reports
        .iter()
        .filter(|s| s.status == "skipped")
        .count();

    Ok(ScenarioReport {
        version: 1,
        ok: failed_steps == 0,
        command: "scenario",
        name: spec.name.clone(),
        description: spec.description.clone(),
        file: file_display.to_owned(),
        initial_source: initial_source_name,
        wall_ms: started.elapsed().as_millis() as u64,
        summary: ScenarioSummary {
            total_steps: step_reports.len(),
            passed_steps,
            failed_steps,
            skipped_steps,
        },
        steps: step_reports,
    })
}

fn initialize_workspace(
    ctx: &mut WorkspaceCtx<'_>,
    initial_source_name: &str,
    spec: &ScenarioSpec,
) -> Result<(), String> {
    let initial_spec = ctx
        .sources
        .get(initial_source_name)
        .ok_or_else(|| format!("unknown initial source {initial_source_name:?}"))?
        .clone();
    let staging = ctx.next_stage_dir("init")?;
    materialize_source(
        ctx.host_root,
        initial_source_name,
        &initial_spec,
        ctx.anneal_bin,
        &ctx.source_store_dir,
        &staging,
        &ctx.repo,
    )?;
    let _ = fs::remove_dir_all(&staging);

    run_git(&ctx.repo, &["init", "-q", "--initial-branch=main"])?;
    // Ensure `.anneal/` is always excluded from Git staging regardless of upstream `.gitignore`.
    let exclude_path = ctx.repo.join(".git/info/exclude");
    if let Some(parent) = exclude_path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("creating .git/info: {e}"))?;
    }
    let mut exclude = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&exclude_path)
        .map_err(|e| format!("opening .git/info/exclude: {e}"))?;
    writeln!(exclude, "\n.anneal/").map_err(|e| format!("writing .git/info/exclude: {e}"))?;

    for patch_rel in &spec.setup.patches {
        let patch_path = resolve_host_path(ctx.host_root, patch_rel, false)
            .map_err(|e| format!("setup patch {patch_rel:?}: {e}"))?;
        let text = fs::read_to_string(&patch_path)
            .map_err(|e| format!("reading setup patch {patch_rel:?}: {e}"))?;
        apply_validated_patch(&ctx.repo, &text, false)
            .map_err(|e| format!("applying setup patch {patch_rel:?}: {e}"))?;
    }
    for edit in &spec.setup.edits {
        apply_edit(&ctx.repo, edit)?;
    }

    validate_anneal_toml_policy(&ctx.repo)?;
    run_git(&ctx.repo, &["add", "-A"])?;
    run_git(
        &ctx.repo,
        &["commit", "-qm", "Initial pinned scenario baseline"],
    )?;
    Ok(())
}

struct StepOutcome {
    details: Value,
    mismatches: Vec<String>,
}

fn execute_step(ctx: &mut WorkspaceCtx<'_>, step: &StepKind) -> Result<StepOutcome, String> {
    match step {
        StepKind::Verify(v) => execute_verify(ctx, v),
        StepKind::ApplyPatch(p) => execute_apply_patch(ctx, p),
        StepKind::Edit(e) => execute_edit(ctx, e),
        StepKind::Revert(r) => execute_revert(ctx, r),
        StepKind::Commit(c) => execute_commit(ctx, c),
        StepKind::SwapSource(s) => execute_swap_source(ctx, s),
        StepKind::CompareCleanVsWarm(c) => execute_compare_clean_vs_warm(ctx, c),
    }
}

fn execute_verify(ctx: &WorkspaceCtx<'_>, step: &VerifyStep) -> Result<StepOutcome, String> {
    validate_anneal_toml_policy(&ctx.repo)?;
    let obs = run_verify_subprocess(
        ctx.anneal_bin,
        &ctx.repo,
        &ctx.store_dir,
        step.mode,
        step.target.as_deref(),
        step.base.as_deref(),
        step.since.as_deref(),
        step.strict,
    )?;
    let mismatches = evaluate_verify_expect(&obs, &step.expect, step.mode, None);
    Ok(StepOutcome {
        details: json!({
            "verify": obs,
        }),
        mismatches,
    })
}

fn execute_apply_patch(
    ctx: &WorkspaceCtx<'_>,
    step: &ApplyPatchStep,
) -> Result<StepOutcome, String> {
    let (label, text) = if let Some(rel) = step.patch.as_deref() {
        let path = resolve_host_path(ctx.host_root, rel, false)?;
        let content =
            fs::read_to_string(&path).map_err(|e| format!("reading patch {rel:?}: {e}"))?;
        (rel.to_owned(), content)
    } else if let Some(inline) = step.inline.as_deref() {
        ("<inline>".to_owned(), inline.to_owned())
    } else {
        return Err("apply_patch requires `patch` or `inline`".into());
    };

    let touched = apply_validated_patch(&ctx.repo, &text, step.reverse)?;
    validate_anneal_toml_policy(&ctx.repo)?;

    let mut committed = false;
    if step.commit {
        let msg = step
            .commit_message
            .as_deref()
            .unwrap_or("Apply scenario patch");
        commit_all(&ctx.repo, msg)?;
        committed = true;
    }

    Ok(StepOutcome {
        details: json!({
            "patch": label,
            "reverse": step.reverse,
            "touched_files": touched.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
            "committed": committed,
        }),
        mismatches: Vec::new(),
    })
}

fn execute_edit(ctx: &WorkspaceCtx<'_>, step: &EditStep) -> Result<StepOutcome, String> {
    let rel = apply_edit(&ctx.repo, &step.as_edit())?;
    validate_anneal_toml_policy(&ctx.repo)?;

    let mut committed = false;
    if step.commit {
        let msg = step
            .commit_message
            .as_deref()
            .unwrap_or("Apply scenario edit");
        commit_all(&ctx.repo, msg)?;
        committed = true;
    }

    Ok(StepOutcome {
        details: json!({
            "path": rel.display().to_string(),
            "committed": committed,
        }),
        mismatches: Vec::new(),
    })
}

fn execute_revert(ctx: &WorkspaceCtx<'_>, step: &RevertStep) -> Result<StepOutcome, String> {
    if let Some(patch_rel) = step.patch.as_deref() {
        let path = resolve_host_path(ctx.host_root, patch_rel, false)?;
        let text =
            fs::read_to_string(&path).map_err(|e| format!("reading patch {patch_rel:?}: {e}"))?;
        let touched = apply_validated_patch(&ctx.repo, &text, true)?;
        validate_anneal_toml_policy(&ctx.repo)?;
        return Ok(StepOutcome {
            details: json!({
                "mode": "reverse_patch",
                "patch": patch_rel,
                "touched_files": touched.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
            }),
            mismatches: Vec::new(),
        });
    }

    let target_ref = step.to_ref.as_deref().unwrap_or("HEAD");
    validate_git_ref(target_ref)?;

    if !step.paths.is_empty() {
        let mut reverted = Vec::new();
        for raw in &step.paths {
            let rel = validate_workspace_rel_path(raw)?;
            ensure_no_symlink_components(&ctx.repo, &rel)?;
            let rel_str = rel.to_string_lossy().into_owned();
            let spec = format!("{target_ref}:{rel_str}");
            let tracked = run_git(&ctx.repo, &["cat-file", "-e", &spec]).is_ok();
            if tracked {
                run_git(&ctx.repo, &["checkout", target_ref, "--", &rel_str])?;
            } else {
                let abs = ctx.repo.join(&rel);
                if abs.exists() {
                    if abs.is_dir() {
                        fs::remove_dir_all(&abs)
                            .map_err(|e| format!("removing untracked dir {rel_str}: {e}"))?;
                    } else {
                        fs::remove_file(&abs)
                            .map_err(|e| format!("removing untracked file {rel_str}: {e}"))?;
                    }
                }
            }
            reverted.push(rel_str);
        }
        validate_anneal_toml_policy(&ctx.repo)?;
        return Ok(StepOutcome {
            details: json!({
                "mode": "paths",
                "to_ref": target_ref,
                "paths": reverted,
            }),
            mismatches: Vec::new(),
        });
    }

    // Full working tree revert while preserving `.anneal/` local state.
    run_git(&ctx.repo, &["reset", "--hard", target_ref])?;
    run_git(&ctx.repo, &["clean", "-fd", "-e", ".anneal"])?;
    validate_anneal_toml_policy(&ctx.repo)?;

    Ok(StepOutcome {
        details: json!({
            "mode": "worktree",
            "to_ref": target_ref,
            "anneal_state_retained": true,
        }),
        mismatches: Vec::new(),
    })
}

fn execute_commit(ctx: &WorkspaceCtx<'_>, step: &CommitStep) -> Result<StepOutcome, String> {
    let msg = step.message.as_deref().unwrap_or("Scenario step commit");
    let head = commit_all(&ctx.repo, msg)?;
    Ok(StepOutcome {
        details: json!({
            "message": msg,
            "commit": head,
        }),
        mismatches: Vec::new(),
    })
}

fn execute_swap_source(
    ctx: &mut WorkspaceCtx<'_>,
    step: &SwapSourceStep,
) -> Result<StepOutcome, String> {
    let spec = ctx
        .sources
        .get(&step.source)
        .ok_or_else(|| format!("unknown source {:?} in swap_source", step.source))?
        .clone();

    let extract_stage = ctx.next_stage_dir("swap-extract")?;
    let fetch_stage = ctx.next_stage_dir("swap-fetch")?;
    let stats = materialize_source(
        ctx.host_root,
        &step.source,
        &spec,
        ctx.anneal_bin,
        &ctx.source_store_dir,
        &fetch_stage,
        &extract_stage,
    )?;
    let _ = fs::remove_dir_all(&fetch_stage);

    let backup_dir = ctx.next_stage_dir("swap-preserve")?;
    let preserved = backup_preserved_paths(&ctx.repo, &step.preserve_paths, &backup_dir)?;

    clear_workspace_preserving_git_and_anneal(&ctx.repo)?;
    overlay_staged_tree(&extract_stage, &ctx.repo)?;
    let _ = fs::remove_dir_all(&extract_stage);

    restore_preserved_paths(&backup_dir, &preserved, &ctx.repo)?;
    let _ = fs::remove_dir_all(&backup_dir);

    for patch_rel in &step.patches {
        let patch_path = resolve_host_path(ctx.host_root, patch_rel, false)?;
        let text = fs::read_to_string(&patch_path)
            .map_err(|e| format!("reading swap patch {patch_rel:?}: {e}"))?;
        apply_validated_patch(&ctx.repo, &text, false)?;
    }
    for edit in &step.edits {
        apply_edit(&ctx.repo, edit)?;
    }

    validate_anneal_toml_policy(&ctx.repo)?;

    let mut committed = false;
    if step.commit {
        let default_msg = format!("Swap pinned source to {}", step.source);
        let msg = step.commit_message.as_deref().unwrap_or(&default_msg);
        commit_all(&ctx.repo, msg)?;
        committed = true;
    }

    let status_out = run_git(&ctx.repo, &["status", "--porcelain"])?;
    let changed_files = status_out.lines().filter(|l| !l.trim().is_empty()).count();

    Ok(StepOutcome {
        details: json!({
            "source": step.source,
            "files": stats.files,
            "sha256": stats.sha256,
            "preserved_paths": preserved.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
            "changed_files": changed_files,
            "committed": committed,
            "anneal_state_retained": true,
        }),
        mismatches: Vec::new(),
    })
}

fn execute_compare_clean_vs_warm(
    ctx: &mut WorkspaceCtx<'_>,
    step: &CompareCleanVsWarmStep,
) -> Result<StepOutcome, String> {
    validate_anneal_toml_policy(&ctx.repo)?;

    // 1. Warm run in the retained private workspace + retained store.
    let warm = run_verify_subprocess(
        ctx.anneal_bin,
        &ctx.repo,
        &ctx.store_dir,
        step.mode,
        step.target.as_deref(),
        step.base.as_deref(),
        step.since.as_deref(),
        step.strict,
    )?;

    // 2. Fresh clean run in a pristine copy of repo (with `.git/`, without `.anneal/`)
    //    and a brand-new empty store directory.
    let clean_stage = ctx.next_stage_dir("clean-compare")?;
    let clean_repo = clean_stage.join("repo");
    let clean_store = clean_stage.join("store");
    fs::create_dir_all(&clean_store).map_err(|e| format!("creating clean store: {e}"))?;
    copy_workspace_excluding_anneal(&ctx.repo, &clean_repo)?;

    let clean = run_verify_subprocess(
        ctx.anneal_bin,
        &clean_repo,
        &clean_store,
        step.mode,
        step.target.as_deref(),
        step.base.as_deref(),
        step.since.as_deref(),
        step.strict,
    );
    let _ = fs::remove_dir_all(&clean_stage);
    let clean = clean?;

    let mut mismatches = compare_semantic_parity(&clean, &warm);
    for name in &step.compare_outputs {
        let outputs = |run: &VerifyObservation| {
            run.actions
                .iter()
                .find(|a| &a.action == name && a.code == "ok" && !a.output_digests.is_empty())
                .map(|a| a.output_digests.clone())
        };
        match (outputs(&clean), outputs(&warm)) {
            (Some(a), Some(b)) if a == b => (),
            (Some(a), Some(b)) => mismatches.push(format!(
                "output digest mismatch for {name:?}: clean={a:?}, warm={b:?}"
            )),
            _ => mismatches.push(format!(
                "expected successful action {name:?} with outputs in both clean and warm runs"
            )),
        }
    }
    let parity_ok = mismatches.is_empty();

    if let Some(expect) = &step.expect {
        mismatches.extend(evaluate_verify_expect(
            &warm,
            expect,
            step.mode,
            Some("warm"),
        ));
        mismatches.extend(evaluate_verify_expect(
            &clean,
            expect,
            step.mode,
            Some("clean"),
        ));
    } else {
        if warm.native_checks_count > 0 || clean.native_checks_count > 0 {
            mismatches.push("native host checks are forbidden in scenario runs".into());
        }
        if let Some(err) = &warm.command_error {
            mismatches.push(format!("warm verify command error: {err}"));
        }
        if let Some(err) = &clean.command_error {
            mismatches.push(format!("clean verify command error: {err}"));
        }
    }

    if step.require_warm_hits && warm.summary.local_hits == 0 {
        mismatches.push(format!(
            "expected warm run to observe local cache hits, got 0 (executed={})",
            warm.summary.executed
        ));
    }
    if let Some(min_hits) = step.min_warm_local_hits {
        if warm.summary.local_hits < min_hits {
            mismatches.push(format!(
                "warm local_hits {} < expected minimum {min_hits}",
                warm.summary.local_hits
            ));
        }
    }
    if let Some(max_exec) = step.max_warm_executed {
        if warm.summary.executed > max_exec {
            mismatches.push(format!(
                "warm executed {} > expected maximum {max_exec}",
                warm.summary.executed
            ));
        }
    }
    if step.require_warm_no_more_executed && warm.summary.executed > clean.summary.executed {
        mismatches.push(format!(
            "warm run executed more actions ({}) than clean run ({})",
            warm.summary.executed, clean.summary.executed
        ));
    }

    Ok(StepOutcome {
        details: json!({
            "parity_ok": parity_ok,
            "warm": warm,
            "clean": clean,
        }),
        mismatches,
    })
}

fn compare_semantic_parity(clean: &VerifyObservation, warm: &VerifyObservation) -> Vec<String> {
    let mut diffs = Vec::new();
    if warm.ok != clean.ok {
        diffs.push(format!(
            "clean vs warm `ok` mismatch: clean={}, warm={}",
            clean.ok, warm.ok
        ));
    }
    if warm.exit_code != clean.exit_code {
        diffs.push(format!(
            "clean vs warm exit_code mismatch: clean={}, warm={}",
            clean.exit_code, warm.exit_code
        ));
    }
    if warm.complete != clean.complete {
        diffs.push(format!(
            "clean vs warm `complete` mismatch: clean={}, warm={}",
            clean.complete, warm.complete
        ));
    }
    if warm.mode != clean.mode {
        diffs.push(format!(
            "clean vs warm `mode` mismatch: clean={:?}, warm={:?}",
            clean.mode, warm.mode
        ));
    }
    if warm.targets != clean.targets {
        diffs.push(format!(
            "clean vs warm `targets` mismatch: clean={:?}, warm={:?}",
            clean.targets, warm.targets
        ));
    }
    let clean_map: BTreeMap<&str, &ActionObservation> = clean
        .actions
        .iter()
        .map(|a| (a.action.as_str(), a))
        .collect();
    let warm_map: BTreeMap<&str, &ActionObservation> = warm
        .actions
        .iter()
        .map(|a| (a.action.as_str(), a))
        .collect();
    let clean_keys: BTreeSet<&str> = clean_map.keys().copied().collect();
    let warm_keys: BTreeSet<&str> = warm_map.keys().copied().collect();
    if clean_keys != warm_keys {
        let only_clean: Vec<&str> = clean_keys.difference(&warm_keys).copied().collect();
        let only_warm: Vec<&str> = warm_keys.difference(&clean_keys).copied().collect();
        diffs.push(format!(
            "clean vs warm action set mismatch: only_in_clean={only_clean:?}, only_in_warm={only_warm:?}"
        ));
    }
    for key in clean_keys.intersection(&warm_keys) {
        let c = clean_map[key];
        let w = warm_map[key];
        if c.code != w.code {
            diffs.push(format!(
                "clean vs warm action {key:?} code mismatch: clean={:?}, warm={:?}",
                c.code, w.code
            ));
        }
        if c.cases != w.cases {
            diffs.push(format!(
                "clean vs warm action {key:?} cases mismatch: clean={:?}, warm={:?}",
                c.cases, w.cases
            ));
        }
        if c.failed_cases != w.failed_cases {
            diffs.push(format!(
                "clean vs warm action {key:?} failed_cases mismatch: clean={:?}, warm={:?}",
                c.failed_cases, w.failed_cases
            ));
        }
    }
    diffs
}

#[allow(clippy::too_many_arguments)]
fn run_verify_subprocess(
    anneal_bin: &super::ScenarioBinary,
    repo: &Path,
    store_dir: &Path,
    mode: VerifyMode,
    target: Option<&str>,
    base: Option<&str>,
    since: Option<&str>,
    strict: bool,
) -> Result<VerifyObservation, String> {
    if let Some(b) = base {
        validate_git_ref(b)?;
    }
    if let Some(s) = since {
        validate_git_ref(s)?;
    }

    let env = scenario_anneal_env(store_dir);
    let mut cmd = anneal_bin.command();
    cmd.envs(env)
        .current_dir(repo)
        .arg("--workspace-root")
        .arg(repo)
        .arg("--store-dir")
        .arg(store_dir)
        .args(["verify", "--json", "--explain"]);

    match mode {
        VerifyMode::Full => {
            cmd.arg("--full");
        }
        VerifyMode::Affected => {
            if let Some(b) = base {
                cmd.args(["--base", b]);
            }
            if let Some(s) = since {
                cmd.args(["--since", s]);
            }
        }
        VerifyMode::Target => {
            if let Some(t) = target {
                cmd.arg(t);
            }
        }
    }
    if strict {
        cmd.arg("--strict");
    }

    let started = Instant::now();
    let out = cmd
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("running anneal verify: {e}"))?;
    let wall_ms = started.elapsed().as_millis() as u64;
    let exit_code = out.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);

    let parsed: Value = match serde_json::from_str(&stdout) {
        Ok(v) => v,
        Err(e) => {
            return Ok(VerifyObservation {
                exit_code,
                ok: false,
                complete: false,
                mode: String::new(),
                wall_ms,
                targets: Vec::new(),
                summary: VerifySummaryCounts::default(),
                actions: Vec::new(),
                empty_steps: Vec::new(),
                zero_case_actions: Vec::new(),
                native_checks_count: 0,
                command_error: Some(format!(
                    "non-JSON verify output (exit {exit_code}, parse error: {e}): stderr={:?}, stdout={:?}",
                    tail_str(stderr.trim(), 400),
                    tail_str(stdout.trim(), 400),
                )),
            });
        }
    };

    if let Some(err_obj) = parsed.get("error").filter(|v| !v.is_null()) {
        let code = err_obj["code"].as_str().unwrap_or("error");
        let msg = err_obj["message"].as_str().unwrap_or("unknown error");
        return Ok(VerifyObservation {
            exit_code,
            ok: false,
            complete: false,
            mode: String::new(),
            wall_ms,
            targets: Vec::new(),
            summary: VerifySummaryCounts::default(),
            actions: Vec::new(),
            empty_steps: Vec::new(),
            zero_case_actions: Vec::new(),
            native_checks_count: 0,
            command_error: Some(format!("{code}: {msg}")),
        });
    }

    let ok = parsed["ok"].as_bool().unwrap_or(false);
    let complete = parsed["complete"].as_bool().unwrap_or(false);
    let observed_mode = parsed["mode"].as_str().unwrap_or_default().to_owned();
    let mut targets: Vec<String> = parsed["scope"]["targets"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    targets.sort();

    let summary = VerifySummaryCounts {
        executed: parsed["summary"]["executed"].as_u64().unwrap_or(0),
        skipped: parsed["summary"]["skipped"].as_u64().unwrap_or(0),
        local_hits: parsed["summary"]["local_hits"].as_u64().unwrap_or(0),
        remote_hits: parsed["summary"]["remote_hits"].as_u64().unwrap_or(0),
    };

    let mut actions = Vec::new();
    for row in parsed["actions"].as_array().into_iter().flatten() {
        let action = row["action"].as_str().unwrap_or_default().to_owned();
        let code = row["code"].as_str().unwrap_or_default().to_owned();
        let cache = row["cache"].as_str().unwrap_or_default().to_owned();
        let cases = row
            .get("cases")
            .filter(|c| c.is_object())
            .map(|c| CasesObservation {
                total: c["total"].as_u64().unwrap_or(0),
                failed: c["failed"].as_u64().unwrap_or(0),
                skipped: c["skipped"].as_u64().unwrap_or(0),
            });
        let mut failed_cases: Vec<String> = row["failed_cases"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|item| item["name"].as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        failed_cases.sort();
        let blocked_count = row["blocked_count"].as_u64();
        actions.push(ActionObservation {
            action,
            code,
            cache,
            output_digests: row
                .get("output_digests")
                .map(|v| serde_json::from_value(v.clone()))
                .transpose()
                .map_err(|e| format!("invalid output digest map: {e}"))?
                .unwrap_or_default(),
            cases,
            failed_cases,
            blocked_count,
        });
    }
    actions.sort_by(|a, b| a.action.cmp(&b.action));

    let empty_steps = parsed["empty_steps"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let zero_case_actions = parsed["zero_case_actions"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let native_checks_count = parsed["native_checks"]
        .as_array()
        .map(Vec::len)
        .unwrap_or(0);

    Ok(VerifyObservation {
        exit_code,
        ok,
        complete,
        mode: observed_mode,
        wall_ms,
        targets,
        summary,
        actions,
        empty_steps,
        zero_case_actions,
        native_checks_count,
        command_error: None,
    })
}

fn evaluate_verify_expect(
    obs: &VerifyObservation,
    expect: &VerifyExpect,
    requested_mode: VerifyMode,
    prefix: Option<&str>,
) -> Vec<String> {
    let mut errors = Vec::new();
    let tag = |msg: String| match prefix {
        Some(p) => format!("[{p}] {msg}"),
        None => msg,
    };

    if let Some(err) = &obs.command_error {
        errors.push(tag(format!(
            "verify exited with command error (unrelated failure): {err}"
        )));
        return errors;
    }

    // Security invariant: native host checks are never permitted in scenarios.
    if obs.native_checks_count > 0 {
        errors.push(tag(format!(
            "forbidden native host checks observed ({})",
            obs.native_checks_count
        )));
    }

    let expected_exit = i32::from(!expect.ok);
    if obs.exit_code != expected_exit {
        errors.push(tag(format!(
            "exit code mismatch: expected {expected_exit}, got {}",
            obs.exit_code
        )));
    }
    if obs.ok != expect.ok {
        errors.push(tag(format!(
            "verdict `ok` mismatch: expected {}, got {}",
            expect.ok, obs.ok
        )));
    }
    if let Some(exp_complete) = expect.complete {
        if obs.complete != exp_complete {
            errors.push(tag(format!(
                "`complete` mismatch: expected {exp_complete}, got {}",
                obs.complete
            )));
        }
    }
    let exp_mode = expect
        .mode
        .as_deref()
        .unwrap_or_else(|| requested_mode.as_str());
    if obs.mode != exp_mode {
        errors.push(tag(format!(
            "`mode` mismatch: expected {exp_mode:?}, got {:?}",
            obs.mode
        )));
    }

    if let Some(exp_targets) = &expect.targets {
        let mut expected_sorted = exp_targets.clone();
        expected_sorted.sort();
        if obs.targets != expected_sorted {
            errors.push(tag(format!(
                "`targets` mismatch: expected {expected_sorted:?}, got {:?}",
                obs.targets
            )));
        }
    }
    if let Some(req_targets) = &expect.targets_contain {
        for t in req_targets {
            if !obs.targets.iter().any(|x| x == t) {
                errors.push(tag(format!(
                    "expected target {t:?} in scope.targets {:?}",
                    obs.targets
                )));
            }
        }
    }

    if !obs.empty_steps.is_empty() {
        errors.push(tag(format!(
            "unexpected empty verification steps: {:?}",
            obs.empty_steps
        )));
    }
    if !expect.allow_zero_case_actions && !obs.zero_case_actions.is_empty() {
        errors.push(tag(format!(
            "unexpected zero-case test actions: {:?}",
            obs.zero_case_actions
        )));
    }

    // Aggregate case counts across test actions.
    let total_cases: u64 = obs
        .actions
        .iter()
        .filter_map(|a| a.cases.as_ref().map(|c| c.total))
        .sum();
    let failed_cases_count: u64 = obs
        .actions
        .iter()
        .filter_map(|a| a.cases.as_ref().map(|c| c.failed))
        .sum();
    let skipped_cases: u64 = obs
        .actions
        .iter()
        .filter_map(|a| a.cases.as_ref().map(|c| c.skipped))
        .sum();

    if let Some(exp) = expect.total_cases {
        if total_cases != exp {
            errors.push(tag(format!(
                "total_cases mismatch: expected {exp}, got {total_cases}"
            )));
        }
    }
    if let Some(min) = expect.min_total_cases {
        if total_cases < min {
            errors.push(tag(format!(
                "total_cases {total_cases} < expected minimum {min}"
            )));
        }
    }
    if let Some(exp) = expect.failed_cases_count {
        if failed_cases_count != exp {
            errors.push(tag(format!(
                "failed_cases_count mismatch: expected {exp}, got {failed_cases_count}"
            )));
        }
    }
    if let Some(min) = expect.min_failed_cases {
        if failed_cases_count < min {
            errors.push(tag(format!(
                "failed_cases_count {failed_cases_count} < expected minimum {min}"
            )));
        }
    }
    if let Some(exp) = expect.skipped_cases {
        if skipped_cases != exp {
            errors.push(tag(format!(
                "skipped_cases mismatch: expected {exp}, got {skipped_cases}"
            )));
        }
    }

    if let Some(max_exec) = expect.max_executed {
        if obs.summary.executed > max_exec {
            errors.push(tag(format!(
                "summary.executed {} > expected maximum {max_exec}",
                obs.summary.executed
            )));
        }
    }
    if let Some(min_hits) = expect.min_local_hits {
        if obs.summary.local_hits < min_hits {
            errors.push(tag(format!(
                "summary.local_hits {} < expected minimum {min_hits}",
                obs.summary.local_hits
            )));
        }
    }

    // Failing actions and unrelated-failure checks.
    let failing_actions: Vec<&ActionObservation> =
        obs.actions.iter().filter(|a| a.code != "ok").collect();
    let failing_names: BTreeSet<String> =
        failing_actions.iter().map(|a| a.action.clone()).collect();

    if expect.ok {
        if !failing_actions.is_empty() {
            let summary: Vec<String> = failing_actions
                .iter()
                .map(|a| format!("{} ({})", a.action, a.code))
                .collect();
            errors.push(tag(format!(
                "unexpected failing action(s) on ok=true run: {}",
                summary.join(", ")
            )));
        }
    } else {
        if failing_actions.is_empty() {
            errors.push(tag(
                "expected failure (ok=false), but all actions returned code \"ok\"".into(),
            ));
        }
        let allowed_codes: BTreeSet<&str> = match &expect.failure_codes {
            Some(codes) => codes.iter().map(String::as_str).collect(),
            None => BTreeSet::from(["test_failed"]),
        };
        if expect.disallow_unrelated_failures {
            for a in &failing_actions {
                if !allowed_codes.contains(a.code.as_str()) {
                    errors.push(tag(format!(
                        "unrelated failure in action {:?}: code {:?} (allowed: {:?})",
                        a.action, a.code, allowed_codes
                    )));
                } else if a.code == "test_failed" && a.cases.as_ref().is_none_or(|c| c.failed == 0)
                {
                    errors.push(tag(format!(
                        "unrelated failure in action {:?}: code \"test_failed\" reported 0 failed test cases",
                        a.action
                    )));
                }
            }
        }
    }

    if let Some(exp_failed_actions) = &expect.failed_actions {
        let exp_set: BTreeSet<String> = exp_failed_actions.iter().cloned().collect();
        if failing_names != exp_set {
            let unexpected: Vec<&String> = failing_names.difference(&exp_set).collect();
            let missing: Vec<&String> = exp_set.difference(&failing_names).collect();
            if !unexpected.is_empty() {
                errors.push(tag(format!("unrelated failing action(s): {unexpected:?}")));
            }
            if !missing.is_empty() {
                errors.push(tag(format!(
                    "expected failing action(s) did not fail: {missing:?}"
                )));
            }
        }
    } else if !expect.ok && expect.disallow_unrelated_failures {
        // If per-action expectations explicitly name expected failures, any OTHER
        // failing action is an unrelated failure.
        let failure_expecters: Vec<&ActionExpect> = expect
            .actions
            .iter()
            .filter(|rule| action_expect_anticipates_failure(rule))
            .collect();
        if !failure_expecters.is_empty() {
            for a in &failing_actions {
                let accounted = failure_expecters
                    .iter()
                    .any(|rule| action_matches_rule(a, rule));
                if !accounted {
                    errors.push(tag(format!(
                        "unrelated failing action {:?} (code={:?}) not listed in expected failing actions",
                        a.action, a.code
                    )));
                }
            }
        }
    }

    if let Some(req_failed_actions) = &expect.failed_actions_contain {
        for name in req_failed_actions {
            if !failing_names.contains(name) {
                errors.push(tag(format!(
                    "expected action {name:?} to fail (observed failing actions: {failing_names:?})"
                )));
            }
        }
    }

    // Aggregate failed test case names across all actions.
    let all_failed_cases: BTreeSet<String> = obs
        .actions
        .iter()
        .flat_map(|a| a.failed_cases.iter().cloned())
        .collect();

    if let Some(exp_cases) = &expect.failed_cases {
        let exp_set: BTreeSet<String> = exp_cases.iter().cloned().collect();
        if all_failed_cases != exp_set {
            let unexpected: Vec<&String> = all_failed_cases.difference(&exp_set).collect();
            let missing: Vec<&String> = exp_set.difference(&all_failed_cases).collect();
            if !unexpected.is_empty() {
                errors.push(tag(format!(
                    "unrelated failing test case(s): {unexpected:?}"
                )));
            }
            if !missing.is_empty() {
                errors.push(tag(format!(
                    "expected failing test case(s) missing: {missing:?}"
                )));
            }
        }
    }
    if let Some(req_cases) = &expect.failed_cases_contain {
        for case_name in req_cases {
            if !all_failed_cases.contains(case_name) {
                errors.push(tag(format!(
                    "expected failing test case {case_name:?} not found (observed: {all_failed_cases:?})"
                )));
            }
        }
    }

    // Per-action assertions.
    for rule in &expect.actions {
        let matched: Vec<&ActionObservation> = obs
            .actions
            .iter()
            .filter(|a| action_matches_rule(a, rule))
            .collect();
        let selector = rule
            .action
            .as_deref()
            .or(rule.action_suffix.as_deref())
            .unwrap_or("<unknown>");
        if let Some(expected_count) = rule.match_count {
            if matched.len() != expected_count {
                errors.push(tag(format!(
                    "action rule {selector:?} matched {} action(s), expected {expected_count}",
                    matched.len()
                )));
            }
        } else if matched.is_empty() {
            errors.push(tag(format!("action rule {selector:?} matched no actions")));
            continue;
        }
        for act in matched {
            if let Some(exp_code) = &rule.code {
                if &act.code != exp_code {
                    errors.push(tag(format!(
                        "action {:?} code mismatch: expected {:?}, got {:?}",
                        act.action, exp_code, act.code
                    )));
                }
            }
            if let Some(exp_cache) = &rule.cache {
                if &act.cache != exp_cache {
                    errors.push(tag(format!(
                        "action {:?} cache mismatch: expected {:?}, got {:?}",
                        act.action, exp_cache, act.cache
                    )));
                }
            }
            if rule.cases_total.is_some()
                || rule.min_cases_total.is_some()
                || rule.cases_failed.is_some()
                || rule.min_cases_failed.is_some()
                || rule.cases_skipped.is_some()
            {
                let Some(cases) = &act.cases else {
                    errors.push(tag(format!(
                        "action {:?} reported no test case counts",
                        act.action
                    )));
                    continue;
                };
                if let Some(exp) = rule.cases_total {
                    if cases.total != exp {
                        errors.push(tag(format!(
                            "action {:?} cases.total mismatch: expected {exp}, got {}",
                            act.action, cases.total
                        )));
                    }
                }
                if let Some(min) = rule.min_cases_total {
                    if cases.total < min {
                        errors.push(tag(format!(
                            "action {:?} cases.total {} < expected minimum {min}",
                            act.action, cases.total
                        )));
                    }
                }
                if let Some(exp) = rule.cases_failed {
                    if cases.failed != exp {
                        errors.push(tag(format!(
                            "action {:?} cases.failed mismatch: expected {exp}, got {}",
                            act.action, cases.failed
                        )));
                    }
                }
                if let Some(min) = rule.min_cases_failed {
                    if cases.failed < min {
                        errors.push(tag(format!(
                            "action {:?} cases.failed {} < expected minimum {min}",
                            act.action, cases.failed
                        )));
                    }
                }
                if let Some(exp) = rule.cases_skipped {
                    if cases.skipped != exp {
                        errors.push(tag(format!(
                            "action {:?} cases.skipped mismatch: expected {exp}, got {}",
                            act.action, cases.skipped
                        )));
                    }
                }
            }
            if let Some(exp_fc) = &rule.failed_cases {
                let mut exp_sorted = exp_fc.clone();
                exp_sorted.sort();
                if act.failed_cases != exp_sorted {
                    errors.push(tag(format!(
                        "action {:?} failed_cases mismatch: expected {exp_sorted:?}, got {:?}",
                        act.action, act.failed_cases
                    )));
                }
            }
            if let Some(req_fc) = &rule.failed_cases_contain {
                for name in req_fc {
                    if !act.failed_cases.iter().any(|x| x == name) {
                        errors.push(tag(format!(
                            "action {:?} missing expected failing case {name:?} (observed: {:?})",
                            act.action, act.failed_cases
                        )));
                    }
                }
            }
        }
    }

    errors
}

fn action_matches_rule(act: &ActionObservation, rule: &ActionExpect) -> bool {
    if let Some(exact) = &rule.action {
        return &act.action == exact;
    }
    if let Some(suffix) = &rule.action_suffix {
        return act.action.ends_with(suffix.as_str());
    }
    false
}

fn action_expect_anticipates_failure(rule: &ActionExpect) -> bool {
    rule.code.as_deref().is_some_and(|c| c != "ok")
        || rule.cases_failed.is_some_and(|n| n > 0)
        || rule.min_cases_failed.is_some_and(|n| n > 0)
        || rule.failed_cases.as_ref().is_some_and(|v| !v.is_empty())
        || rule
            .failed_cases_contain
            .as_ref()
            .is_some_and(|v| !v.is_empty())
}

fn apply_edit(repo: &Path, edit: &EditSpec) -> Result<PathBuf, String> {
    let rel = validate_workspace_rel_path(&edit.path)?;
    ensure_no_symlink_components(repo, &rel)?;
    let abs = repo.join(&rel);

    if edit.delete {
        if !abs.exists() {
            return Err(format!("cannot delete missing file {}", rel.display()));
        }
        let meta =
            fs::symlink_metadata(&abs).map_err(|e| format!("inspecting {}: {e}", rel.display()))?;
        if !meta.file_type().is_file() {
            return Err(format!("refusing to delete non-file {}", rel.display()));
        }
        fs::remove_file(&abs).map_err(|e| format!("deleting {}: {e}", rel.display()))?;
        return Ok(rel);
    }

    if let Some(content) = &edit.content {
        if let Some(parent) = abs.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("creating parent for {}: {e}", rel.display()))?;
        }
        fs::write(&abs, content).map_err(|e| format!("writing {}: {e}", rel.display()))?;
        return Ok(rel);
    }

    if let Some(append) = &edit.append {
        if let Some(parent) = abs.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("creating parent for {}: {e}", rel.display()))?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&abs)
            .map_err(|e| format!("opening {} for append: {e}", rel.display()))?;
        file.write_all(append.as_bytes())
            .map_err(|e| format!("appending to {}: {e}", rel.display()))?;
        return Ok(rel);
    }

    if let (Some(needle), Some(replacement)) = (&edit.replace, &edit.with) {
        let text = fs::read_to_string(&abs)
            .map_err(|e| format!("reading {} for replace: {e}", rel.display()))?;
        let count = text.matches(needle.as_str()).count();
        let expected = edit.expected_matches.unwrap_or(1);
        if count != expected {
            return Err(format!(
                "edit {}: expected {expected} match(es) for replace pattern, found {count}",
                rel.display()
            ));
        }
        let updated = text.replace(needle.as_str(), replacement.as_str());
        fs::write(&abs, updated).map_err(|e| format!("writing {}: {e}", rel.display()))?;
        return Ok(rel);
    }

    Err(format!("edit {} has no operation", rel.display()))
}

fn commit_all(repo: &Path, message: &str) -> Result<String, String> {
    run_git(repo, &["add", "-A"])?;
    let status = run_git(repo, &["status", "--porcelain"])?;
    if status.trim().is_empty() {
        return Err("commit step found no changes to commit".into());
    }
    run_git(repo, &["commit", "-qm", message])?;
    let sha = run_git(repo, &["rev-parse", "HEAD"])?;
    Ok(sha.trim().to_owned())
}

fn step_name(step: &StepKind, index: usize) -> String {
    step.name()
        .map(str::to_owned)
        .unwrap_or_else(|| format!("step-{index}-{}", step_kind_name(step)))
}

fn step_kind_name(kind: &StepKind) -> &'static str {
    match kind {
        StepKind::Verify(_) => "verify",
        StepKind::ApplyPatch(_) => "apply_patch",
        StepKind::Edit(_) => "edit",
        StepKind::Revert(_) => "revert",
        StepKind::Commit(_) => "commit",
        StepKind::SwapSource(_) => "swap_source",
        StepKind::CompareCleanVsWarm(_) => "compare_clean_vs_warm",
    }
}

fn tail_str(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let start = s.ceil_char_boundary(s.len() - max_bytes);
    &s[start..]
}
