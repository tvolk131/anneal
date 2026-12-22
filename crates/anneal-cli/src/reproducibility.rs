//! Public CLI UX and DAG comparison logic for `anneal reproducibility`.
//!
//! Runs independent cold replicates of a single target via a caller-supplied
//! runner, compares the complete action DAG (unique action names, effective
//! action keys, outputs, statuses, and metadata), records observed same-key
//! divergences even when other actions or later replicates fail, and attests
//! eligible stable actions only after a complete, clean matching suite.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use anneal_core::{Digest, Label};
use anneal_store::{detect_conflict, StoredResult};
use serde::Serialize;

use crate::query::is_target_pattern;

const MIN_REPLICATES: u32 = 2;
const MAX_REPLICATES: u32 = 16;
const DEFAULT_MAX_DIFF_LINES: u32 = 40;
const MAX_DIFF_LINES_CAP: usize = 200;
const MAX_DIFF_LINE_CHARS: usize = 240;
const MAX_DIFFS_PER_ACTION: usize = 16;
const MAX_LCS_CELLS: usize = 250_000;
const TEST_RESULT_OUTPUT: &str = "results.txt";
const RUSTC_META_OUTPUT: &str = "__meta__";
const RUSTC_FILE_PREFIX: &str = "file:";

const PERTURBATIONS: &[&str] = &[
    "independent_roots",
    "independent_stores",
    "cold_no_reuse",
    "source_creation_order",
    "source_mtimes",
    "ambient_host_env",
];

/// CLI arguments for `anneal reproducibility`.
///
/// `--json` is supplied globally by the parent dispatcher.
#[derive(Clone, Debug, PartialEq, Eq, clap::Args)]
pub struct Args {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Clone, Debug, PartialEq, Eq, clap::Subcommand)]
pub enum Command {
    /// Run independent cold replicates and verify matching DAG keys, outputs, and statuses.
    Check(CheckArgs),
    /// Run independent cold replicates and emit bounded diagnostic diffs on divergence.
    Diagnose(DiagnoseArgs),
}

#[derive(Clone, Debug, PartialEq, Eq, clap::Args)]
pub struct CheckArgs {
    /// Single target label to check (e.g. `//app:bundle`).
    pub target: String,
    /// Number of independent cold replicates to execute (2..=16).
    #[arg(
        long,
        default_value_t = 2,
        value_name = "N",
        value_parser = clap::value_parser!(u32).range(2..=16)
    )]
    pub replicates: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, clap::Args)]
pub struct DiagnoseArgs {
    /// Single target label to diagnose (e.g. `//app:bundle`).
    pub target: String,
    /// Number of independent cold replicates to execute (2..=16).
    #[arg(
        long,
        default_value_t = 2,
        value_name = "N",
        value_parser = clap::value_parser!(u32).range(2..=16)
    )]
    pub replicates: u32,
    /// Maximum diff lines reported per diverging text output (1..=200).
    #[arg(
        long,
        default_value_t = DEFAULT_MAX_DIFF_LINES,
        value_name = "N",
        value_parser = clap::value_parser!(u32).range(1..=200)
    )]
    pub max_diff_lines: u32,
}

impl Args {
    /// Whether the caller should collect small text output previews for diagnostics.
    pub fn diagnose(&self) -> bool {
        matches!(self.command, Command::Diagnose(_))
    }

    /// The requested target string.
    pub fn target(&self) -> &str {
        match &self.command {
            Command::Check(a) => &a.target,
            Command::Diagnose(a) => &a.target,
        }
    }

    /// The requested replicate count.
    pub fn replicates(&self) -> u32 {
        match &self.command {
            Command::Check(a) => a.replicates,
            Command::Diagnose(a) => a.replicates,
        }
    }

    fn mode(&self) -> Mode {
        match &self.command {
            Command::Check(_) => Mode::Check,
            Command::Diagnose(_) => Mode::Diagnose,
        }
    }

    fn max_diff_lines(&self) -> usize {
        match &self.command {
            Command::Check(_) => 0,
            Command::Diagnose(a) => (a.max_diff_lines as usize).clamp(1, MAX_DIFF_LINES_CAP),
        }
    }
}

/// One executed action observed during a single independent cold replicate.
#[derive(Clone, Debug)]
pub struct Observation {
    pub name: String,
    pub key: Digest,
    pub result: StoredResult,
    pub family: Digest,
    pub eligible: bool,
    pub previews: BTreeMap<String, String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Mode {
    Check,
    Diagnose,
}

impl Mode {
    fn as_str(self) -> &'static str {
        match self {
            Mode::Check => "check",
            Mode::Diagnose => "diagnose",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ReportStatus {
    Matched,
    Diverged,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ActionStatus {
    Matched,
    Conflict,
    KeyDrift,
    DagMismatch,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum OutputChangeKind {
    Changed,
    Added,
    Removed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum DiffKind {
    TextDiff,
    PreviewIdentical,
    PreviewUnavailable,
}

#[derive(Clone, Debug, Serialize)]
struct EmpiricalScope {
    kind: &'static str,
    perturbations: &'static [&'static str],
    note: String,
}

#[derive(Clone, Debug, Default, Serialize)]
struct Summary {
    total_actions: usize,
    matched: usize,
    conflicts: usize,
    key_drift: usize,
    missing_or_added: usize,
    failed: usize,
    eligible: usize,
    attested: usize,
    recorded_conflicts: usize,
}

#[derive(Clone, Debug, Serialize)]
struct OutputChange {
    path: String,
    kind: OutputChangeKind,
    first_replicate: u32,
    other_replicate: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    first_digest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    other_digest: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
struct StatusChange {
    field: &'static str,
    first_replicate: u32,
    other_replicate: u32,
    first_value: String,
    other_value: String,
}

#[derive(Clone, Debug, Serialize)]
struct OutputDiff {
    path: String,
    first_replicate: u32,
    other_replicate: u32,
    kind: DiffKind,
    truncated: bool,
    lines: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
struct ActionReport {
    name: String,
    status: ActionStatus,
    key: String,
    distinct_keys: Vec<String>,
    key_drift: bool,
    family: String,
    eligible: bool,
    attested: bool,
    conflict_recorded: bool,
    replicates_present: Vec<u32>,
    replicates_missing: Vec<u32>,
    exit_code: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    test_exit_code: Option<i32>,
    outputs: BTreeMap<String, String>,
    changed_paths: Vec<String>,
    changes: Vec<OutputChange>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    status_changes: Vec<StatusChange>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hint: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    diffs: Vec<OutputDiff>,
    #[serde(skip_serializing_if = "is_false")]
    diffs_truncated: bool,
}

#[derive(Clone, Debug, Serialize)]
struct ErrorDetail {
    code: String,
    message: String,
}

#[derive(Clone, Debug, Serialize)]
struct Report {
    version: u32,
    ok: bool,
    mode: Mode,
    status: ReportStatus,
    target: String,
    replicates_requested: u32,
    replicates_completed: u32,
    scope: EmpiricalScope,
    summary: Summary,
    actions: Vec<ActionReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<ErrorDetail>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

struct ReplicateRun {
    index: u32,
    order: Vec<String>,
    by_name: BTreeMap<String, Observation>,
}

struct SameKeyConflict<'a> {
    first_rep: u32,
    first: &'a Observation,
    other_rep: u32,
    other: &'a Observation,
    reason: String,
}

/// Run `anneal reproducibility <check|diagnose>` against caller-supplied cold
/// replicate execution and evidence/quarantine recording hooks.
///
/// Exit codes:
/// - `0`: all replicates succeeded and matched across the complete DAG.
/// - `1`: divergence observed (same-key conflict, key/metadata drift, or DAG mismatch).
/// - `2`: usage, build, malformed DAG, or evidence recording error.
pub fn run(
    args: Args,
    json: bool,
    build: impl FnMut(&str, u32) -> Result<Vec<Observation>, String>,
    record: impl FnMut(&Observation, &Observation, u32) -> Result<(), String>,
) -> i32 {
    let (code, report) = evaluate(&args, build, record);
    emit(&report, code, json);
    code
}

fn evaluate(
    args: &Args,
    mut build: impl FnMut(&str, u32) -> Result<Vec<Observation>, String>,
    mut record: impl FnMut(&Observation, &Observation, u32) -> Result<(), String>,
) -> (i32, Report) {
    let mode = args.mode();
    let requested = args.replicates();
    let raw_target = args.target().trim();

    if !(MIN_REPLICATES..=MAX_REPLICATES).contains(&requested) {
        return (
            2,
            error_report(
                mode,
                raw_target.to_owned(),
                requested,
                0,
                "usage_error",
                format!(
                    "--replicates must be between {MIN_REPLICATES} and {MAX_REPLICATES} (got {requested})"
                ),
            ),
        );
    }

    let target = match validate_single_target(raw_target) {
        Ok(canonical) => canonical,
        Err(msg) => {
            return (
                2,
                error_report(
                    mode,
                    raw_target.to_owned(),
                    requested,
                    0,
                    "usage_error",
                    msg,
                ),
            );
        }
    };

    let mut runs: Vec<ReplicateRun> = Vec::with_capacity(requested as usize);
    let mut infra_error: Option<ErrorDetail> = None;

    for rep in 0..requested {
        match build(&target, rep) {
            Ok(observations) => match index_replicate(rep, observations) {
                Ok(indexed) => runs.push(indexed),
                Err(msg) => {
                    infra_error = Some(ErrorDetail {
                        code: "invalid_dag".to_owned(),
                        message: msg,
                    });
                    break;
                }
            },
            Err(err) => {
                infra_error = Some(ErrorDetail {
                    code: "build_failed".to_owned(),
                    message: format!("replicate {rep} failed: {err}"),
                });
                break;
            }
        }
    }

    let completed = runs.len() as u32;
    if completed < 2 {
        let err = infra_error.unwrap_or_else(|| ErrorDetail {
            code: "build_failed".to_owned(),
            message: format!(
                "fewer than 2 replicates completed ({completed}/{requested}); cannot compare"
            ),
        });
        return (
            2,
            error_report(mode, target, requested, completed, &err.code, err.message),
        );
    }

    let all_names = union_action_names(&runs);
    let diagnose = args.diagnose();
    let max_diff_lines = args.max_diff_lines();

    let mut actions: Vec<ActionReport> = Vec::with_capacity(all_names.len());
    let mut pending_conflicts: Vec<(usize, Vec<(&Observation, &Observation)>)> = Vec::new();
    let mut eligible_stable_pairs: Vec<(usize, (&Observation, &Observation))> = Vec::new();
    let mut first_upstream_conflict: Option<String> = None;

    for name in &all_names {
        let mut present: Vec<(u32, &Observation)> = Vec::new();
        let mut missing: Vec<u32> = Vec::new();
        for run in &runs {
            if let Some(obs) = run.by_name.get(name) {
                present.push((run.index, obs));
            } else {
                missing.push(run.index);
            }
        }

        let (distinct_keys, key_groups) = group_by_key(&present);
        let has_key_drift = distinct_keys.len() > 1;
        let same_key_conflicts = find_same_key_conflicts(&key_groups);

        let (baseline_rep, baseline_obs) = present[0];
        let family_drift = present.iter().any(|(_, o)| o.family != baseline_obs.family);
        let eligibility_drift = present
            .iter()
            .any(|(_, o)| o.eligible != baseline_obs.eligible);
        let failure = present.iter().find(|(_, o)| o.result.exit_code != 0);

        let mut changed_paths = Vec::new();
        let mut changes = Vec::new();
        let mut status_changes = Vec::new();
        let mut diffs = Vec::new();
        let mut diffs_truncated = false;
        let reason: Option<String>;
        let hint: Option<String>;
        let status: ActionStatus;

        let action_idx = actions.len();

        if !same_key_conflicts.is_empty() {
            status = ActionStatus::Conflict;
            if first_upstream_conflict.is_none() {
                first_upstream_conflict = Some(name.clone());
            }

            let primary = &same_key_conflicts[0];
            let (paths, out_changes, st_changes) = compare_results(
                primary.first_rep,
                &primary.first.result,
                primary.other_rep,
                &primary.other.result,
                true,
            );
            changed_paths = paths;
            changes = out_changes;
            status_changes = st_changes;

            if diagnose {
                let (computed, truncated) = build_output_diffs(
                    &changes,
                    &primary.first.previews,
                    &primary.other.previews,
                    max_diff_lines,
                );
                diffs = computed;
                diffs_truncated = truncated;
            }

            let conflict_msg = if has_key_drift {
                format!(
                    "{} (also observed {} distinct effective keys across replicates)",
                    primary.reason,
                    distinct_keys.len()
                )
            } else {
                primary.reason.clone()
            };
            reason = Some(conflict_msg);
            hint = Some(conflict_hint(diagnose, &target));

            let pairs: Vec<(&Observation, &Observation)> = same_key_conflicts
                .iter()
                .map(|c| (c.first, c.other))
                .collect();
            pending_conflicts.push((action_idx, pairs));
        } else if let Some((replicate, obs)) = failure {
            // A checkout-specific key must not hide a broken build behind
            // an allowed key-drift audit. Same-key conflicts take precedence.
            status = ActionStatus::Failed;
            reason = Some(format!(
                "action exited with non-zero status {} in replicate {replicate}",
                obs.result.exit_code
            ));
            hint = Some(
                "Fix the underlying build failure before checking reproducibility.".to_owned(),
            );
        } else if !missing.is_empty() {
            status = ActionStatus::DagMismatch;
            let present_str = join_replicates(&present.iter().map(|(r, _)| *r).collect::<Vec<_>>());
            let missing_str = join_replicates(&missing);
            reason = Some(if runs[0].by_name.contains_key(name) {
                format!(
                    "action present in replicate(s) [{present_str}] but missing in replicate(s) [{missing_str}]"
                )
            } else {
                format!(
                    "new action appeared only in replicate(s) [{present_str}] (absent in replicate(s) [{missing_str}])"
                )
            });
            hint = Some(
                "Action graph membership varied across identical workspace copies. Check for nondeterministic analysis, directory listing order, or conditional rule emission."
                    .to_owned(),
            );
        } else if has_key_drift || family_drift || eligibility_drift {
            status = ActionStatus::KeyDrift;
            let (other_rep, other_obs) = present
                .iter()
                .copied()
                .find(|(_, o)| {
                    o.key != baseline_obs.key
                        || o.family != baseline_obs.family
                        || o.eligible != baseline_obs.eligible
                })
                .unwrap_or(present[1]);

            let (paths, out_changes, st_changes) = compare_results(
                baseline_rep,
                &baseline_obs.result,
                other_rep,
                &other_obs.result,
                false,
            );
            changed_paths = paths;
            changes = out_changes;
            status_changes = st_changes;

            if diagnose {
                let (computed, truncated) = build_output_diffs(
                    &changes,
                    &baseline_obs.previews,
                    &other_obs.previews,
                    max_diff_lines,
                );
                diffs = computed;
                diffs_truncated = truncated;
            }

            let mut reasons = Vec::new();
            if has_key_drift {
                reasons.push(format!(
                    "effective action key drifted (replicate {baseline_rep}: {}, replicate {other_rep}: {})",
                    short_hex(&baseline_obs.key),
                    short_hex(&other_obs.key)
                ));
            }
            if family_drift {
                reasons.push(format!(
                    "action family digest drifted (replicate {baseline_rep}: {}, replicate {other_rep}: {})",
                    short_hex(&baseline_obs.family),
                    short_hex(&other_obs.family)
                ));
            }
            if eligibility_drift {
                reasons.push(format!(
                    "attestation eligibility changed (replicate {baseline_rep}: {}, replicate {other_rep}: {})",
                    baseline_obs.eligible, other_obs.eligible
                ));
            }
            reason = Some(reasons.join("; "));
            hint = Some(key_drift_hint(first_upstream_conflict.as_deref()));
        } else {
            status = ActionStatus::Matched;
            reason = None;
            hint = None;
            if baseline_obs.eligible {
                let (_, last_obs) = present[present.len() - 1];
                eligible_stable_pairs.push((action_idx, (baseline_obs, last_obs)));
            }
        }

        let outputs = baseline_obs
            .result
            .outputs
            .iter()
            .map(|(k, d)| (k.clone(), d.to_hex()))
            .collect();

        actions.push(ActionReport {
            name: name.clone(),
            status,
            key: baseline_obs.key.to_hex(),
            distinct_keys: distinct_keys.iter().map(Digest::to_hex).collect(),
            key_drift: has_key_drift,
            family: baseline_obs.family.to_hex(),
            eligible: baseline_obs.eligible && !eligibility_drift,
            attested: false,
            conflict_recorded: false,
            replicates_present: present.iter().map(|(r, _)| *r).collect(),
            replicates_missing: missing,
            exit_code: baseline_obs.result.exit_code,
            test_exit_code: baseline_obs.result.test_exit_code,
            outputs,
            changed_paths,
            changes,
            status_changes,
            reason,
            hint,
            diffs,
            diffs_truncated,
        });
    }

    // Record every observed same-key divergence even if later replicates or other actions failed.
    let mut record_errors: Vec<String> = Vec::new();
    let mut recorded_conflicts: usize = 0;

    for (action_idx, pairs) in pending_conflicts {
        let mut recorded_any = false;
        for (first, other) in pairs {
            match record(first, other, completed) {
                Ok(()) => {
                    recorded_any = true;
                    recorded_conflicts += 1;
                }
                Err(err) => {
                    record_errors.push(format!(
                        "recording divergence for `{}` (key {}): {err}",
                        first.name,
                        short_hex(&first.key)
                    ));
                }
            }
        }
        actions[action_idx].conflict_recorded = recorded_any;
    }

    let all_matched = actions.iter().all(|a| a.status == ActionStatus::Matched);
    let complete_clean_suite =
        infra_error.is_none() && completed == requested && record_errors.is_empty() && all_matched;

    // Only attest eligible stable actions after a complete, clean matching suite.
    let mut attested_count: usize = 0;
    if complete_clean_suite {
        for (action_idx, (first, other)) in eligible_stable_pairs {
            debug_assert!(first.eligible && other.eligible);
            debug_assert_eq!(first.key, other.key);
            debug_assert_eq!(first.family, other.family);
            debug_assert_eq!(first.result.exit_code, 0);
            debug_assert!(detect_conflict(&first.result, &other.result).is_none());
            match record(first, other, completed) {
                Ok(()) => {
                    actions[action_idx].attested = true;
                    attested_count += 1;
                }
                Err(err) => {
                    actions[action_idx].reason = Some(err.clone());
                    record_errors.push(format!(
                        "recording attestation for `{}` (key {}): {err}",
                        first.name,
                        short_hex(&first.key)
                    ));
                }
            }
        }
    }

    let summary = summarize(&actions, attested_count, recorded_conflicts);
    let any_failed = actions.iter().any(|a| a.status == ActionStatus::Failed);

    let (code, ok, status, error) = if let Some(mut err) = infra_error {
        if !record_errors.is_empty() {
            err.message = format!("{}; {}", err.message, record_errors.join("; "));
        }
        (2, false, ReportStatus::Error, Some(err))
    } else if !record_errors.is_empty() {
        (
            2,
            false,
            ReportStatus::Error,
            Some(ErrorDetail {
                code: "record_failed".to_owned(),
                message: record_errors.join("; "),
            }),
        )
    } else if any_failed {
        (
            2,
            false,
            ReportStatus::Error,
            Some(ErrorDetail {
                code: "build_failed".to_owned(),
                message: "one or more actions exited with non-zero status across replicates"
                    .to_owned(),
            }),
        )
    } else if !all_matched {
        (1, false, ReportStatus::Diverged, None)
    } else {
        (0, true, ReportStatus::Matched, None)
    };

    let report = Report {
        version: 1,
        ok,
        mode,
        status,
        target,
        replicates_requested: requested,
        replicates_completed: completed,
        scope: empirical_scope(completed, requested),
        summary,
        actions,
        error,
    };
    (code, report)
}

fn validate_single_target(raw: &str) -> Result<String, String> {
    if raw.is_empty() {
        return Err("reproducibility requires a single target label".to_owned());
    }
    if is_target_pattern(raw) {
        return Err(format!(
            "reproducibility requires a single target label, not a target pattern: {raw:?}"
        ));
    }
    Label::parse(raw)
        .map(|label| label.to_string())
        .map_err(|e| format!("invalid target {raw:?}: {e}"))
}

fn index_replicate(index: u32, observations: Vec<Observation>) -> Result<ReplicateRun, String> {
    let mut order = Vec::with_capacity(observations.len());
    let mut by_name = BTreeMap::new();
    for obs in observations {
        if by_name.contains_key(&obs.name) {
            return Err(format!(
                "replicate {index} returned duplicate action name `{}`",
                obs.name
            ));
        }
        order.push(obs.name.clone());
        by_name.insert(obs.name.clone(), obs);
    }
    Ok(ReplicateRun {
        index,
        order,
        by_name,
    })
}

fn union_action_names(runs: &[ReplicateRun]) -> Vec<String> {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut ordered: Vec<String> = Vec::new();
    if let Some(first) = runs.first() {
        for name in &first.order {
            if seen.insert(name.clone()) {
                ordered.push(name.clone());
            }
        }
    }
    let mut extras: BTreeSet<String> = BTreeSet::new();
    for run in runs.iter().skip(1) {
        for name in run.by_name.keys() {
            if !seen.contains(name) {
                extras.insert(name.clone());
            }
        }
    }
    ordered.extend(extras);
    ordered
}

type KeyGroup<'a> = (Digest, Vec<(u32, &'a Observation)>);

fn group_by_key<'a>(present: &[(u32, &'a Observation)]) -> (Vec<Digest>, Vec<KeyGroup<'a>>) {
    let mut groups: Vec<KeyGroup<'a>> = Vec::new();
    for &(rep, obs) in present {
        if let Some((_, entries)) = groups.iter_mut().find(|(k, _)| *k == obs.key) {
            entries.push((rep, obs));
        } else {
            groups.push((obs.key, vec![(rep, obs)]));
        }
    }
    let distinct_keys = groups.iter().map(|(k, _)| *k).collect();
    (distinct_keys, groups)
}

fn find_same_key_conflicts<'a>(key_groups: &[KeyGroup<'a>]) -> Vec<SameKeyConflict<'a>> {
    let mut conflicts = Vec::new();
    for (_, entries) in key_groups {
        if entries.len() < 2 {
            continue;
        }
        let (first_rep, first) = entries[0];
        for &(other_rep, other) in &entries[1..] {
            if let Some(reason) = detect_conflict(&first.result, &other.result) {
                conflicts.push(SameKeyConflict {
                    first_rep,
                    first,
                    other_rep,
                    other,
                    reason,
                });
                break;
            }
        }
    }
    conflicts
}

fn is_volatile_output(name: &str, existing: &StoredResult, incoming: &StoredResult) -> bool {
    if name == TEST_RESULT_OUTPUT
        && existing.test_exit_code.is_some()
        && incoming.test_exit_code.is_some()
        && existing.test_exit_code == incoming.test_exit_code
    {
        return true;
    }
    if name == RUSTC_META_OUTPUT
        && existing
            .outputs
            .keys()
            .any(|k| k.starts_with(RUSTC_FILE_PREFIX))
        && incoming
            .outputs
            .keys()
            .any(|k| k.starts_with(RUSTC_FILE_PREFIX))
    {
        return true;
    }
    false
}

fn compare_results(
    first_rep: u32,
    first: &StoredResult,
    other_rep: u32,
    other: &StoredResult,
    ignore_volatile: bool,
) -> (Vec<String>, Vec<OutputChange>, Vec<StatusChange>) {
    let mut status_changes = Vec::new();
    if first.exit_code != other.exit_code {
        status_changes.push(StatusChange {
            field: "exit_code",
            first_replicate: first_rep,
            other_replicate: other_rep,
            first_value: first.exit_code.to_string(),
            other_value: other.exit_code.to_string(),
        });
    }
    if first.test_exit_code != other.test_exit_code {
        status_changes.push(StatusChange {
            field: "test_exit_code",
            first_replicate: first_rep,
            other_replicate: other_rep,
            first_value: format!("{:?}", first.test_exit_code),
            other_value: format!("{:?}", other.test_exit_code),
        });
    }

    let mut all_paths: BTreeSet<&str> = BTreeSet::new();
    for k in first.outputs.keys() {
        all_paths.insert(k.as_str());
    }
    for k in other.outputs.keys() {
        all_paths.insert(k.as_str());
    }

    let mut changed_paths = Vec::new();
    let mut changes = Vec::new();
    for path in all_paths {
        match (first.outputs.get(path), other.outputs.get(path)) {
            (Some(d1), Some(d2)) => {
                if d1 != d2 && !(ignore_volatile && is_volatile_output(path, first, other)) {
                    changed_paths.push(path.to_owned());
                    changes.push(OutputChange {
                        path: path.to_owned(),
                        kind: OutputChangeKind::Changed,
                        first_replicate: first_rep,
                        other_replicate: other_rep,
                        first_digest: Some(d1.to_hex()),
                        other_digest: Some(d2.to_hex()),
                    });
                }
            }
            (Some(d1), None) => {
                changed_paths.push(path.to_owned());
                changes.push(OutputChange {
                    path: path.to_owned(),
                    kind: OutputChangeKind::Removed,
                    first_replicate: first_rep,
                    other_replicate: other_rep,
                    first_digest: Some(d1.to_hex()),
                    other_digest: None,
                });
            }
            (None, Some(d2)) => {
                changed_paths.push(path.to_owned());
                changes.push(OutputChange {
                    path: path.to_owned(),
                    kind: OutputChangeKind::Added,
                    first_replicate: first_rep,
                    other_replicate: other_rep,
                    first_digest: None,
                    other_digest: Some(d2.to_hex()),
                });
            }
            (None, None) => {}
        }
    }

    (changed_paths, changes, status_changes)
}

fn build_output_diffs(
    changes: &[OutputChange],
    first_previews: &BTreeMap<String, String>,
    other_previews: &BTreeMap<String, String>,
    max_lines: usize,
) -> (Vec<OutputDiff>, bool) {
    let mut diffs = Vec::new();
    let truncated_count = changes.len() > MAX_DIFFS_PER_ACTION;
    for change in changes.iter().take(MAX_DIFFS_PER_ACTION) {
        let first_text = first_previews.get(&change.path).map(String::as_str);
        let other_text = other_previews.get(&change.path).map(String::as_str);
        diffs.push(compute_output_diff(
            change, first_text, other_text, max_lines,
        ));
    }
    (diffs, truncated_count)
}

fn compute_output_diff(
    change: &OutputChange,
    first_text: Option<&str>,
    other_text: Option<&str>,
    max_lines: usize,
) -> OutputDiff {
    let limit = max_lines.clamp(1, MAX_DIFF_LINES_CAP);
    match change.kind {
        OutputChangeKind::Changed => match (first_text, other_text) {
            (Some(a), Some(b)) => {
                if a == b {
                    OutputDiff {
                        path: change.path.clone(),
                        first_replicate: change.first_replicate,
                        other_replicate: change.other_replicate,
                        kind: DiffKind::PreviewIdentical,
                        truncated: false,
                        lines: Vec::new(),
                        note: Some(
                            "captured text previews matched; divergence occurs beyond the preview cap"
                                .to_owned(),
                        ),
                    }
                } else {
                    let (lines, truncated, note) = bounded_line_diff(a, b, limit);
                    OutputDiff {
                        path: change.path.clone(),
                        first_replicate: change.first_replicate,
                        other_replicate: change.other_replicate,
                        kind: DiffKind::TextDiff,
                        truncated,
                        lines,
                        note,
                    }
                }
            }
            _ => OutputDiff {
                path: change.path.clone(),
                first_replicate: change.first_replicate,
                other_replicate: change.other_replicate,
                kind: DiffKind::PreviewUnavailable,
                truncated: false,
                lines: Vec::new(),
                note: Some(
                    "text preview unavailable (binary, tree, or exceeds preview cap); compare output digests"
                        .to_owned(),
                ),
            },
        },
        OutputChangeKind::Added => match other_text {
            Some(text) => {
                let (lines, truncated) = single_side_lines('+', text, limit);
                OutputDiff {
                    path: change.path.clone(),
                    first_replicate: change.first_replicate,
                    other_replicate: change.other_replicate,
                    kind: DiffKind::TextDiff,
                    truncated,
                    lines,
                    note: None,
                }
            }
            None => OutputDiff {
                path: change.path.clone(),
                first_replicate: change.first_replicate,
                other_replicate: change.other_replicate,
                kind: DiffKind::PreviewUnavailable,
                truncated: false,
                lines: Vec::new(),
                note: Some("output added; text preview unavailable".to_owned()),
            },
        },
        OutputChangeKind::Removed => match first_text {
            Some(text) => {
                let (lines, truncated) = single_side_lines('-', text, limit);
                OutputDiff {
                    path: change.path.clone(),
                    first_replicate: change.first_replicate,
                    other_replicate: change.other_replicate,
                    kind: DiffKind::TextDiff,
                    truncated,
                    lines,
                    note: None,
                }
            }
            None => OutputDiff {
                path: change.path.clone(),
                first_replicate: change.first_replicate,
                other_replicate: change.other_replicate,
                kind: DiffKind::PreviewUnavailable,
                truncated: false,
                lines: Vec::new(),
                note: Some("output removed; text preview unavailable".to_owned()),
            },
        },
    }
}

fn single_side_lines(prefix: char, text: &str, limit: usize) -> (Vec<String>, bool) {
    let mut out = Vec::new();
    let mut truncated = false;
    for line in text.lines() {
        if out.len() >= limit {
            truncated = true;
            break;
        }
        out.push(format!("{prefix}{}", sanitize_line(line)));
    }
    if out.is_empty() && text.is_empty() {
        out.push(format!("{prefix}(empty)"));
    }
    (out, truncated)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EditOp<'a> {
    Keep(&'a str),
    Del(&'a str),
    Ins(&'a str),
}

fn bounded_line_diff(a: &str, b: &str, limit: usize) -> (Vec<String>, bool, Option<String>) {
    let a_lines: Vec<&str> = a.lines().collect();
    let b_lines: Vec<&str> = b.lines().collect();

    if a_lines == b_lines {
        return (
            vec![
                "(line contents identical; differs only in line endings or trailing newline)"
                    .to_owned(),
            ],
            false,
            Some("line-ending or trailing-newline difference".to_owned()),
        );
    }

    let mut prefix = 0usize;
    while prefix < a_lines.len() && prefix < b_lines.len() && a_lines[prefix] == b_lines[prefix] {
        prefix += 1;
    }

    let mut suffix = 0usize;
    while suffix < (a_lines.len() - prefix)
        && suffix < (b_lines.len() - prefix)
        && a_lines[a_lines.len() - 1 - suffix] == b_lines[b_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let mid_a = &a_lines[prefix..a_lines.len() - suffix];
    let mid_b = &b_lines[prefix..b_lines.len() - suffix];

    let mut out: Vec<String> = Vec::new();
    let mut truncated = false;
    let mut note: Option<String> = None;

    if mid_a.len().saturating_mul(mid_b.len()) <= MAX_LCS_CELLS {
        let ops = lcs_diff(mid_a, mid_b);
        format_hunks(
            &a_lines,
            prefix,
            suffix,
            &ops,
            limit,
            &mut out,
            &mut truncated,
        );
    } else {
        note = Some("large preview; showing bounded window from first differing line".to_owned());
        let header = format!(
            "@@ -{},{} +{},{} @@",
            prefix + 1,
            mid_a.len(),
            prefix + 1,
            mid_b.len()
        );
        push_bounded(&mut out, header, limit, &mut truncated);
        if prefix > 0 {
            push_bounded(
                &mut out,
                format!(" {}", sanitize_line(a_lines[prefix - 1])),
                limit,
                &mut truncated,
            );
        }
        let half = (limit.saturating_sub(out.len()) / 2).max(1);
        for line in mid_a.iter().take(half) {
            push_bounded(
                &mut out,
                format!("-{}", sanitize_line(line)),
                limit,
                &mut truncated,
            );
        }
        if mid_a.len() > half {
            truncated = true;
        }
        for line in mid_b.iter().take(half) {
            push_bounded(
                &mut out,
                format!("+{}", sanitize_line(line)),
                limit,
                &mut truncated,
            );
        }
        if mid_b.len() > half {
            truncated = true;
        }
    }

    (out, truncated, note)
}

fn lcs_diff<'a>(a: &[&'a str], b: &[&'a str]) -> Vec<EditOp<'a>> {
    let m = a.len();
    let n = b.len();
    let cols = n + 1;
    let mut dp = vec![0u32; (m + 1) * cols];

    for i in (0..m).rev() {
        for j in (0..n).rev() {
            dp[i * cols + j] = if a[i] == b[j] {
                dp[(i + 1) * cols + (j + 1)] + 1
            } else {
                dp[(i + 1) * cols + j].max(dp[i * cols + (j + 1)])
            };
        }
    }

    let mut ops = Vec::with_capacity(m + n);
    let mut i = 0;
    let mut j = 0;
    while i < m && j < n {
        if a[i] == b[j] {
            ops.push(EditOp::Keep(a[i]));
            i += 1;
            j += 1;
        } else if dp[(i + 1) * cols + j] >= dp[i * cols + (j + 1)] {
            ops.push(EditOp::Del(a[i]));
            i += 1;
        } else {
            ops.push(EditOp::Ins(b[j]));
            j += 1;
        }
    }
    while i < m {
        ops.push(EditOp::Del(a[i]));
        i += 1;
    }
    while j < n {
        ops.push(EditOp::Ins(b[j]));
        j += 1;
    }
    ops
}

fn format_hunks<'a>(
    a_lines: &[&'a str],
    prefix: usize,
    suffix: usize,
    ops: &[EditOp<'a>],
    limit: usize,
    out: &mut Vec<String>,
    truncated: &mut bool,
) {
    let context = 1usize;
    let mut all_ops: Vec<EditOp<'a>> = Vec::with_capacity(ops.len() + 2 * context);
    let pre_start = prefix.saturating_sub(context);
    for line in &a_lines[pre_start..prefix] {
        all_ops.push(EditOp::Keep(line));
    }
    all_ops.extend_from_slice(ops);
    let suf_start = a_lines.len() - suffix;
    let suf_end = (suf_start + context).min(a_lines.len());
    for line in &a_lines[suf_start..suf_end] {
        all_ops.push(EditOp::Keep(line));
    }

    // Track line numbers in a and b for each op.
    let mut a_no = pre_start + 1;
    let mut b_no = pre_start + 1;
    let mut positions: Vec<(usize, usize)> = Vec::with_capacity(all_ops.len());
    for op in &all_ops {
        positions.push((a_no, b_no));
        match op {
            EditOp::Keep(_) => {
                a_no += 1;
                b_no += 1;
            }
            EditOp::Del(_) => a_no += 1,
            EditOp::Ins(_) => b_no += 1,
        }
    }

    // Group non-Keep ops into hunks with `context` lines around each change.
    let mut idx = 0;
    while idx < all_ops.len() {
        if matches!(all_ops[idx], EditOp::Keep(_)) {
            idx += 1;
            continue;
        }
        let hunk_start = idx.saturating_sub(context);
        let mut hunk_end = idx;
        while hunk_end < all_ops.len() {
            if !matches!(all_ops[hunk_end], EditOp::Keep(_)) {
                hunk_end += 1;
                continue;
            }
            // Look ahead: if another change is within 2*context+1 keeps, merge hunks.
            let mut next_change = hunk_end;
            while next_change < all_ops.len() && matches!(all_ops[next_change], EditOp::Keep(_)) {
                next_change += 1;
            }
            if next_change < all_ops.len() && (next_change - hunk_end) <= 2 * context {
                hunk_end = next_change + 1;
            } else {
                hunk_end = (hunk_end + context).min(all_ops.len());
                break;
            }
        }

        let (start_a, start_b) = positions[hunk_start];
        let mut count_a = 0usize;
        let mut count_b = 0usize;
        for op in &all_ops[hunk_start..hunk_end] {
            match op {
                EditOp::Keep(_) => {
                    count_a += 1;
                    count_b += 1;
                }
                EditOp::Del(_) => count_a += 1,
                EditOp::Ins(_) => count_b += 1,
            }
        }
        push_bounded(
            out,
            format!("@@ -{start_a},{count_a} +{start_b},{count_b} @@"),
            limit,
            truncated,
        );
        for op in &all_ops[hunk_start..hunk_end] {
            if *truncated {
                return;
            }
            let formatted = match op {
                EditOp::Keep(s) => format!(" {}", sanitize_line(s)),
                EditOp::Del(s) => format!("-{}", sanitize_line(s)),
                EditOp::Ins(s) => format!("+{}", sanitize_line(s)),
            };
            push_bounded(out, formatted, limit, truncated);
        }
        idx = hunk_end;
    }
}

fn push_bounded(out: &mut Vec<String>, line: String, limit: usize, truncated: &mut bool) {
    if out.len() >= limit {
        *truncated = true;
    } else {
        out.push(line);
    }
}

fn sanitize_line(line: &str) -> String {
    let mut clean = String::with_capacity(line.len().min(MAX_DIFF_LINE_CHARS + 3));
    let mut count = 0usize;
    let mut truncated = false;
    for ch in line.chars() {
        if count >= MAX_DIFF_LINE_CHARS {
            truncated = true;
            break;
        }
        if ch == '\t' || !ch.is_control() {
            clean.push(ch);
            count += 1;
        } else {
            for esc in ch.escape_default() {
                if count >= MAX_DIFF_LINE_CHARS {
                    truncated = true;
                    break;
                }
                clean.push(esc);
                count += 1;
            }
        }
    }
    if truncated {
        clean.push_str("...");
    }
    clean
}

fn conflict_hint(diagnose: bool, target: &str) -> String {
    let mut msg = "Same effective action key produced different outputs or status across independent cold replicates (varied workspace roots, source order, mtimes, and ambient env). Inspect for embedded timestamps (SOURCE_DATE_EPOCH), absolute/temp paths, unsorted directory/map order, unseeded RNG, PIDs/hostnames, or archive metadata; try `--execution-policy normalized` if applicable."
        .to_owned();
    if !diagnose {
        let _ = write!(
            msg,
            " Run `anneal reproducibility diagnose {target}` for bounded text diffs."
        );
    }
    msg
}

fn key_drift_hint(upstream_conflict: Option<&str>) -> String {
    match upstream_conflict {
        Some(producer) => format!(
            "Earlier action `{producer}` had a same-key conflict; this effective key drift may cascade from its diverging generated output. Otherwise check for analysis/input ordering, path, mtime, or ambient environment leaks into the action key."
        ),
        None => "Effective action key drifted across identical workspace copies without a prior same-key output conflict. Check for nondeterministic rule analysis, tool queries, unsorted input/env construction, or host path/mtime/env leaks into the action identity."
            .to_owned(),
    }
}

fn summarize(actions: &[ActionReport], attested: usize, recorded_conflicts: usize) -> Summary {
    let mut summary = Summary {
        total_actions: actions.len(),
        attested,
        recorded_conflicts,
        ..Summary::default()
    };
    for action in actions {
        match action.status {
            ActionStatus::Matched => summary.matched += 1,
            ActionStatus::Conflict => summary.conflicts += 1,
            ActionStatus::KeyDrift => summary.key_drift += 1,
            ActionStatus::DagMismatch => summary.missing_or_added += 1,
            ActionStatus::Failed => summary.failed += 1,
        }
        if action.eligible {
            summary.eligible += 1;
        }
    }
    summary
}

fn empirical_scope(completed: u32, requested: u32) -> EmpiricalScope {
    let note = if completed == requested && completed >= 2 {
        format!(
            "Empirical comparison across {completed} independent cold replicates (varied roots, stores, source creation order, mtimes, and ambient host environment). Matching replicates provide empirical evidence only and do not prove universal determinism across all inputs, schedules, or hosts."
        )
    } else {
        format!(
            "Incomplete empirical run ({completed}/{requested} cold replicates completed). Partial or errored runs never attest reproducibility."
        )
    };
    EmpiricalScope {
        kind: "empirical_replicates",
        perturbations: PERTURBATIONS,
        note,
    }
}

fn error_report(
    mode: Mode,
    target: String,
    requested: u32,
    completed: u32,
    code: &str,
    message: String,
) -> Report {
    Report {
        version: 1,
        ok: false,
        mode,
        status: ReportStatus::Error,
        target,
        replicates_requested: requested,
        replicates_completed: completed,
        scope: empirical_scope(completed, requested),
        summary: Summary::default(),
        actions: Vec::new(),
        error: Some(ErrorDetail {
            code: code.to_owned(),
            message,
        }),
    }
}

fn short_hex(digest: &Digest) -> String {
    let hex = digest.to_hex();
    hex[..12.min(hex.len())].to_owned()
}

fn short_hex_str(hex: &str) -> &str {
    &hex[..12.min(hex.len())]
}

fn join_replicates(reps: &[u32]) -> String {
    reps.iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

fn emit(report: &Report, code: i32, json: bool) {
    if json {
        match serde_json::to_string(report) {
            Ok(serialized) => println!("{serialized}"),
            Err(err) => {
                println!(
                    "{}",
                    serde_json::json!({
                        "version": 1,
                        "ok": false,
                        "error": {
                            "code": "serialization_failed",
                            "message": err.to_string(),
                        }
                    })
                );
            }
        }
        return;
    }

    if code == 2 && report.actions.is_empty() {
        if let Some(err) = &report.error {
            eprintln!("error: {}", err.message);
        } else {
            eprintln!("error: reproducibility check failed");
        }
        return;
    }

    print!("{}", format_human(report));
    if let Some(err) = &report.error {
        eprintln!("error: {}", err.message);
    }
}

fn format_human(report: &Report) -> String {
    let mut out = String::new();
    let verdict = match report.status {
        ReportStatus::Matched => "MATCHED",
        ReportStatus::Diverged => "DIVERGED",
        ReportStatus::Error => "ERROR",
    };
    let _ = writeln!(
        out,
        "reproducibility {} {} — {verdict} ({}/{} cold replicates)",
        report.mode.as_str(),
        report.target,
        report.replicates_completed,
        report.replicates_requested,
    );
    let _ = writeln!(out, "  Scope: {}", report.scope.note);
    let _ = writeln!(
        out,
        "  Summary: {} actions ({} matched, {} conflict, {} key_drift, {} missing/added, {} failed; {} conflicts recorded, {}/{} eligible attested)",
        report.summary.total_actions,
        report.summary.matched,
        report.summary.conflicts,
        report.summary.key_drift,
        report.summary.missing_or_added,
        report.summary.failed,
        report.summary.recorded_conflicts,
        report.summary.attested,
        report.summary.eligible,
    );

    for action in &report.actions {
        let tag = match action.status {
            ActionStatus::Matched => "MATCHED",
            ActionStatus::Conflict => "CONFLICT",
            ActionStatus::KeyDrift => "KEY_DRIFT",
            ActionStatus::DagMismatch => "DAG_MISMATCH",
            ActionStatus::Failed => "FAILED",
        };
        let mut badge = String::new();
        if action.attested {
            badge.push_str("  [attested]");
        }
        if action.conflict_recorded {
            badge.push_str("  [recorded]");
        }
        if action.status == ActionStatus::KeyDrift && action.distinct_keys.len() > 1 {
            let keys = action
                .distinct_keys
                .iter()
                .map(|k| short_hex_str(k))
                .collect::<Vec<_>>()
                .join(" -> ");
            let _ = writeln!(out, "  {tag}  {}  keys={keys}{badge}", action.name);
        } else {
            let _ = writeln!(
                out,
                "  {tag}  {}  key={}{badge}",
                action.name,
                short_hex_str(&action.key)
            );
        }

        if let Some(reason) = &action.reason {
            let _ = writeln!(out, "    reason: {reason}");
        }
        if !action.status_changes.is_empty() {
            for sc in &action.status_changes {
                let _ = writeln!(
                    out,
                    "    status: {} differed (replicate {}: {}, replicate {}: {})",
                    sc.field,
                    sc.first_replicate,
                    sc.first_value,
                    sc.other_replicate,
                    sc.other_value
                );
            }
        }
        if !action.changed_paths.is_empty() {
            let _ = writeln!(
                out,
                "    changed paths: {}",
                action.changed_paths.join(", ")
            );
            for change in &action.changes {
                match change.kind {
                    OutputChangeKind::Changed => {
                        let _ = writeln!(
                            out,
                            "      ~ {}  rep{}={}  rep{}={}",
                            change.path,
                            change.first_replicate,
                            change
                                .first_digest
                                .as_deref()
                                .map(short_hex_str)
                                .unwrap_or("-"),
                            change.other_replicate,
                            change
                                .other_digest
                                .as_deref()
                                .map(short_hex_str)
                                .unwrap_or("-"),
                        );
                    }
                    OutputChangeKind::Added => {
                        let _ = writeln!(
                            out,
                            "      + {}  (added in rep{}, digest={})",
                            change.path,
                            change.other_replicate,
                            change
                                .other_digest
                                .as_deref()
                                .map(short_hex_str)
                                .unwrap_or("-"),
                        );
                    }
                    OutputChangeKind::Removed => {
                        let _ = writeln!(
                            out,
                            "      - {}  (missing in rep{}, rep{} digest={})",
                            change.path,
                            change.other_replicate,
                            change.first_replicate,
                            change
                                .first_digest
                                .as_deref()
                                .map(short_hex_str)
                                .unwrap_or("-"),
                        );
                    }
                }
            }
        }
        for diff in &action.diffs {
            let _ = writeln!(
                out,
                "    diff {} (replicate {} vs replicate {}):",
                diff.path, diff.first_replicate, diff.other_replicate
            );
            for line in &diff.lines {
                let _ = writeln!(out, "      {line}");
            }
            if diff.truncated {
                let _ = writeln!(out, "      ... (diff truncated)");
            }
            if let Some(note) = &diff.note {
                let _ = writeln!(out, "      note: {note}");
            }
        }
        if action.diffs_truncated {
            let _ = writeln!(
                out,
                "    ... (additional diverging outputs omitted; limit {MAX_DIFFS_PER_ACTION} per action)"
            );
        }
        if let Some(hint) = &action.hint {
            let _ = writeln!(out, "    hint: {hint}");
        }
    }

    if report.mode == Mode::Check && report.status == ReportStatus::Diverged {
        let _ = writeln!(
            out,
            "  Next: run `anneal reproducibility diagnose {}` for bounded text diffs.",
            report.target
        );
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use anneal_store::{CacheTier, EnforcementGrade, Provenance};
    use clap::Parser;

    #[derive(Parser)]
    struct TestCli {
        #[arg(long, global = true)]
        json: bool,
        #[command(flatten)]
        args: Args,
    }

    fn make_obs(
        name: &str,
        key: &str,
        outputs: &[(&str, &[u8])],
        family: &str,
        eligible: bool,
    ) -> Observation {
        Observation {
            name: name.to_owned(),
            key: Digest::of(key.as_bytes()),
            result: StoredResult {
                exit_code: 0,
                test_exit_code: None,
                outputs: outputs
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), Digest::of(v)))
                    .collect(),
                provenance: Some(Provenance {
                    platform: "test-os".to_owned(),
                    grade: EnforcementGrade::Enforced,
                    tier: CacheTier::Promotable,
                    warm_state: false,
                }),
            },
            family: Digest::of(family.as_bytes()),
            eligible,
            previews: BTreeMap::new(),
        }
    }

    fn check_args(target: &str, replicates: u32) -> Args {
        Args {
            command: Command::Check(CheckArgs {
                target: target.to_owned(),
                replicates,
            }),
        }
    }

    fn diagnose_args(target: &str, replicates: u32, max_diff_lines: u32) -> Args {
        Args {
            command: Command::Diagnose(DiagnoseArgs {
                target: target.to_owned(),
                replicates,
                max_diff_lines,
            }),
        }
    }

    #[test]
    fn cli_parses_check_diagnose_replicates_and_global_json() {
        let parsed = TestCli::try_parse_from(["anneal", "check", "//:app"]).unwrap();
        assert!(!parsed.json);
        assert!(!parsed.args.diagnose());
        assert_eq!(parsed.args.target(), "//:app");
        assert_eq!(parsed.args.replicates(), 2);

        let parsed = TestCli::try_parse_from([
            "anneal",
            "diagnose",
            "//pkg:bundle",
            "--replicates",
            "5",
            "--max-diff-lines",
            "12",
            "--json",
        ])
        .unwrap();
        assert!(parsed.json);
        assert!(parsed.args.diagnose());
        assert_eq!(parsed.args.target(), "//pkg:bundle");
        assert_eq!(parsed.args.replicates(), 5);
        assert_eq!(parsed.args.max_diff_lines(), 12);

        // Bounds on --replicates (2..=16) and single target requirement.
        assert!(TestCli::try_parse_from(["anneal", "check", "//:a", "--replicates", "1"]).is_err());
        assert!(
            TestCli::try_parse_from(["anneal", "check", "//:a", "--replicates", "17"]).is_err()
        );
        assert!(TestCli::try_parse_from(["anneal", "check"]).is_err());
        assert!(TestCli::try_parse_from(["anneal", "check", "//:a", "//:b"]).is_err());
    }

    #[test]
    fn clean_matching_suite_attests_only_eligible_actions_order_independently() {
        let mut recorded: Vec<(String, Digest, Digest, u32)> = Vec::new();
        let (code, report) = evaluate(
            &check_args("//:bundle", 3),
            |target, rep| {
                assert_eq!(target, "//:bundle");
                let mut a = make_obs(
                    "genrule //:a",
                    "key-a",
                    &[("a.txt", b"hello")],
                    "fam-a",
                    true,
                );
                let b = make_obs(
                    "genrule //:b",
                    "key-b",
                    &[("b.txt", b"world")],
                    "fam-b",
                    false,
                );
                // Varying provenance must not cause a conflict.
                a.result.provenance = Some(Provenance {
                    platform: format!("host-{rep}"),
                    grade: EnforcementGrade::Enforced,
                    tier: CacheTier::Promotable,
                    warm_state: false,
                });
                if rep == 1 {
                    Ok(vec![b, a])
                } else {
                    Ok(vec![a, b])
                }
            },
            |first, other, count| {
                assert_eq!(first.key, other.key);
                assert!(detect_conflict(&first.result, &other.result).is_none());
                recorded.push((first.name.clone(), first.key, first.family, count));
                Ok(())
            },
        );

        assert_eq!(code, 0);
        assert!(report.ok);
        assert_eq!(report.status, ReportStatus::Matched);
        assert_eq!(report.summary.total_actions, 2);
        assert_eq!(report.summary.matched, 2);
        assert_eq!(report.summary.eligible, 1);
        assert_eq!(report.summary.attested, 1);
        assert_eq!(report.summary.recorded_conflicts, 0);
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].0, "genrule //:a");
        assert_eq!(recorded[0].3, 3);
        assert!(report.actions[0].attested);
        assert!(!report.actions[1].attested);
        assert!(report
            .scope
            .note
            .contains("do not prove universal determinism"));
    }

    #[test]
    fn same_key_conflict_records_divergence_never_attests_and_cascades_to_key_drift() {
        let mut recorded: Vec<(String, Digest, Digest, u32)> = Vec::new();
        let (code, report) = evaluate(
            &diagnose_args("//:consumer", 2, 20),
            |_, rep| {
                let mut prod = make_obs(
                    "genrule //:producer",
                    "key-prod",
                    &[(
                        "out.txt",
                        if rep == 0 {
                            b"line1\nalpha\nline3\n"
                        } else {
                            b"line1\nbeta\nline3\n"
                        },
                    )],
                    "fam-prod",
                    true,
                );
                prod.previews.insert(
                    "out.txt".into(),
                    if rep == 0 {
                        "line1\nalpha\nline3\n".into()
                    } else {
                        "line1\nbeta\nline3\n".into()
                    },
                );
                let mut cons = make_obs(
                    "genrule //:consumer",
                    if rep == 0 { "key-cons-0" } else { "key-cons-1" },
                    &[(
                        "final.txt",
                        if rep == 0 {
                            b"wrap:alpha\n"
                        } else {
                            b"wrap:beta\n"
                        },
                    )],
                    "fam-cons",
                    true,
                );
                cons.previews.insert(
                    "final.txt".into(),
                    if rep == 0 {
                        "wrap:alpha\n".into()
                    } else {
                        "wrap:beta\n".into()
                    },
                );
                let stable = make_obs(
                    "genrule //:stable",
                    "key-stable",
                    &[("s.txt", b"ok")],
                    "fam-s",
                    true,
                );
                Ok(vec![prod, cons, stable])
            },
            |first, other, count| {
                assert_eq!(first.key, other.key);
                assert!(detect_conflict(&first.result, &other.result).is_some());
                recorded.push((
                    first.name.clone(),
                    first.result.outputs["out.txt"],
                    other.result.outputs["out.txt"],
                    count,
                ));
                Ok(())
            },
        );

        assert_eq!(code, 1);
        assert!(!report.ok);
        assert_eq!(report.status, ReportStatus::Diverged);
        assert_eq!(report.summary.conflicts, 1);
        assert_eq!(report.summary.key_drift, 1);
        assert_eq!(report.summary.matched, 1);
        assert_eq!(report.summary.attested, 0);
        assert_eq!(report.summary.recorded_conflicts, 1);

        // Only producer's same-key divergence was recorded; consumer (key drift) and stable were NOT.
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].0, "genrule //:producer");
        assert_eq!(recorded[0].3, 2);

        let prod = &report.actions[0];
        assert_eq!(prod.status, ActionStatus::Conflict);
        assert!(prod.conflict_recorded);
        assert_eq!(prod.changed_paths, vec!["out.txt"]);
        assert_eq!(prod.diffs.len(), 1);
        assert_eq!(prod.diffs[0].kind, DiffKind::TextDiff);
        assert!(prod.diffs[0].lines.iter().any(|l| l == "-alpha"));
        assert!(prod.diffs[0].lines.iter().any(|l| l == "+beta"));

        let cons = &report.actions[1];
        assert_eq!(cons.status, ActionStatus::KeyDrift);
        assert!(!cons.conflict_recorded);
        assert!(cons.key_drift);
        assert_eq!(cons.distinct_keys.len(), 2);
        assert!(cons
            .hint
            .as_deref()
            .unwrap()
            .contains("genrule //:producer"));

        let stable = &report.actions[2];
        assert_eq!(stable.status, ActionStatus::Matched);
        assert!(!stable.attested);
    }

    #[test]
    fn check_mode_never_emits_diffs_even_if_previews_present() {
        let (code, report) = evaluate(
            &check_args("//:nondet", 2),
            |_, rep| {
                let mut obs = make_obs(
                    "genrule //:nondet",
                    "key-nondet",
                    &[("out.txt", if rep == 0 { b"a\n" } else { b"b\n" })],
                    "fam",
                    true,
                );
                obs.previews.insert(
                    "out.txt".into(),
                    if rep == 0 { "a\n".into() } else { "b\n".into() },
                );
                Ok(vec![obs])
            },
            |_, _, _| Ok(()),
        );

        assert_eq!(code, 1);
        assert!(report.actions[0].diffs.is_empty());
        let text = format_human(&report);
        assert!(text.contains("anneal reproducibility diagnose //:nondet"));
    }

    #[test]
    fn same_key_divergence_still_recorded_when_later_replicate_fails() {
        let mut recorded = Vec::new();
        let (code, report) = evaluate(
            &check_args("//:flaky", 3),
            |_, rep| match rep {
                0 => Ok(vec![
                    make_obs("genrule //:div", "key-div", &[("o", b"one")], "fam-d", true),
                    make_obs("genrule //:ok", "key-ok", &[("o", b"same")], "fam-o", true),
                ]),
                1 => Ok(vec![
                    make_obs("genrule //:div", "key-div", &[("o", b"two")], "fam-d", true),
                    make_obs("genrule //:ok", "key-ok", &[("o", b"same")], "fam-o", true),
                ]),
                _ => Err("sandbox setup crashed".to_owned()),
            },
            |first, other, count| {
                recorded.push((
                    first.name.clone(),
                    count,
                    detect_conflict(&first.result, &other.result).is_some(),
                ));
                Ok(())
            },
        );

        assert_eq!(code, 2);
        assert!(!report.ok);
        assert_eq!(report.status, ReportStatus::Error);
        assert_eq!(report.replicates_completed, 2);
        assert_eq!(report.summary.conflicts, 1);
        assert_eq!(report.summary.recorded_conflicts, 1);
        assert_eq!(report.summary.attested, 0);
        assert_eq!(recorded, vec![("genrule //:div".to_owned(), 2, true)]);
        assert!(report
            .error
            .as_ref()
            .unwrap()
            .message
            .contains("replicate 2 failed"));
    }

    #[test]
    fn missing_or_added_actions_are_rejected_and_never_attested() {
        let mut record_calls = 0usize;
        let (code, report) = evaluate(
            &check_args("//:dag", 2),
            |_, rep| {
                let mut list = vec![make_obs("a", "k-a", &[("x", b"1")], "f-a", true)];
                if rep == 0 {
                    list.push(make_obs("only0", "k-0", &[("y", b"2")], "f-0", true));
                } else {
                    list.push(make_obs("only1", "k-1", &[("z", b"3")], "f-1", true));
                }
                Ok(list)
            },
            |_, _, _| {
                record_calls += 1;
                Ok(())
            },
        );

        assert_eq!(code, 1);
        assert!(!report.ok);
        assert_eq!(record_calls, 0);
        assert_eq!(report.summary.matched, 1);
        assert_eq!(report.summary.missing_or_added, 2);
        assert_eq!(report.summary.attested, 0);
        assert_eq!(report.actions[1].status, ActionStatus::DagMismatch);
        assert_eq!(report.actions[1].replicates_missing, vec![1]);
        assert_eq!(report.actions[2].status, ActionStatus::DagMismatch);
        assert_eq!(report.actions[2].replicates_missing, vec![0]);
    }

    #[test]
    fn duplicate_action_names_within_replicate_error_with_exit_2() {
        let mut record_calls = 0usize;
        let (code, report) = evaluate(
            &check_args("//:dup", 2),
            |_, _| {
                Ok(vec![
                    make_obs("same", "k", &[("o", b"1")], "f", true),
                    make_obs("same", "k", &[("o", b"1")], "f", true),
                ])
            },
            |_, _, _| {
                record_calls += 1;
                Ok(())
            },
        );

        assert_eq!(code, 2);
        assert!(!report.ok);
        assert_eq!(record_calls, 0);
        assert_eq!(report.error.as_ref().unwrap().code, "invalid_dag");
    }

    #[test]
    fn volatile_outputs_follow_detect_conflict_rules() {
        let mut record_calls = 0usize;
        let (code, report) = evaluate(
            &check_args("//:crate", 2),
            |_, rep| {
                let mut rustc = make_obs(
                    "rustc foo",
                    "key-rustc",
                    &[
                        ("file:libfoo.rlib", b"identical-rlib"),
                        (
                            "__meta__",
                            if rep == 0 {
                                b"warn-order-1"
                            } else {
                                b"warn-order-2"
                            },
                        ),
                    ],
                    "fam-rustc",
                    true,
                );
                let mut test_act = make_obs(
                    "command_test //:t",
                    "key-test",
                    &[("results.txt", if rep == 0 { b"0.01s" } else { b"0.02s" })],
                    "fam-test",
                    false,
                );
                test_act.result.test_exit_code = Some(0);
                rustc.result.test_exit_code = None;
                Ok(vec![rustc, test_act])
            },
            |first, other, count| {
                assert_eq!(first.name, "rustc foo");
                assert_eq!(count, 2);
                assert!(detect_conflict(&first.result, &other.result).is_none());
                record_calls += 1;
                Ok(())
            },
        );

        assert_eq!(code, 0);
        assert!(report.ok);
        assert_eq!(record_calls, 1);
        assert_eq!(report.summary.attested, 1);
    }

    #[test]
    fn target_patterns_and_invalid_labels_exit_2_without_running_builds() {
        let mut builds = 0usize;
        for bad in [
            "",
            "//...",
            "//pkg/...",
            "//pkg:all",
            "//pkg:*",
            "not-a-label",
        ] {
            let (code, report) = evaluate(
                &check_args(bad, 2),
                |_, _| {
                    builds += 1;
                    Ok(vec![])
                },
                |_, _, _| Ok(()),
            );
            assert_eq!(code, 2, "expected exit 2 for {bad:?}");
            assert!(!report.ok);
            assert_eq!(report.error.as_ref().unwrap().code, "usage_error");
        }
        assert_eq!(builds, 0);
    }

    #[test]
    fn same_key_conflict_detected_across_later_replicates_even_with_key_drift() {
        let mut recorded = Vec::new();
        let (code, report) = evaluate(
            &check_args("//:mixed", 3),
            |_, rep| match rep {
                0 => Ok(vec![make_obs("act", "k1", &[("o", b"v0")], "f", true)]),
                1 => Ok(vec![make_obs("act", "k2", &[("o", b"v1")], "f", true)]),
                _ => Ok(vec![make_obs("act", "k2", &[("o", b"v2")], "f", true)]),
            },
            |first, other, count| {
                recorded.push((
                    first.key,
                    first.result.outputs["o"],
                    other.result.outputs["o"],
                    count,
                ));
                Ok(())
            },
        );

        assert_eq!(code, 1);
        assert_eq!(report.actions[0].status, ActionStatus::Conflict);
        assert!(report.actions[0].key_drift);
        assert_eq!(report.actions[0].distinct_keys.len(), 2);
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].0, Digest::of(b"k2"));
        assert_eq!(recorded[0].1, Digest::of(b"v1"));
        assert_eq!(recorded[0].2, Digest::of(b"v2"));
        assert_eq!(recorded[0].3, 3);
    }

    #[test]
    fn record_failure_for_one_conflict_still_records_others_and_exits_2() {
        let mut attempted = Vec::new();
        let (code, report) = evaluate(
            &check_args("//:multi", 2),
            |_, rep| {
                let payload: &[u8] = if rep == 0 { b"a" } else { b"b" };
                Ok(vec![
                    make_obs("act1", "k1", &[("o", payload)], "f1", true),
                    make_obs("act2", "k2", &[("o", payload)], "f2", true),
                ])
            },
            |first, _, _| {
                attempted.push(first.name.clone());
                if first.name == "act1" {
                    Err("disk full".to_owned())
                } else {
                    Ok(())
                }
            },
        );

        assert_eq!(code, 2);
        assert_eq!(attempted, vec!["act1", "act2"]);
        assert!(!report.actions[0].conflict_recorded);
        assert!(report.actions[1].conflict_recorded);
        assert_eq!(report.summary.recorded_conflicts, 1);
        assert_eq!(report.error.as_ref().unwrap().code, "record_failed");
    }

    #[test]
    fn bounded_diff_enforces_line_and_char_limits_and_sanitizes_control_chars() {
        let mut a = String::new();
        let mut b = String::new();
        for i in 0..80 {
            let _ = writeln!(a, "alpha-{i}-\x1b[31m{}", "x".repeat(300));
            let _ = writeln!(b, "beta-{i}-\x1b[32m{}", "y".repeat(300));
        }
        let change = OutputChange {
            path: "big.txt".to_owned(),
            kind: OutputChangeKind::Changed,
            first_replicate: 0,
            other_replicate: 1,
            first_digest: Some(Digest::of(a.as_bytes()).to_hex()),
            other_digest: Some(Digest::of(b.as_bytes()).to_hex()),
        };
        let diff = compute_output_diff(&change, Some(&a), Some(&b), 10);
        assert_eq!(diff.kind, DiffKind::TextDiff);
        assert!(diff.truncated);
        assert_eq!(diff.lines.len(), 10);
        for line in &diff.lines {
            assert!(!line.contains('\x1b'), "control char leaked: {line:?}");
            assert!(line.chars().count() <= MAX_DIFF_LINE_CHARS + 5);
        }
    }

    #[test]
    fn json_serialization_matches_expected_contract() {
        let (code, report) = evaluate(
            &check_args("//:ok", 2),
            |_, _| {
                Ok(vec![make_obs(
                    "genrule //:ok",
                    "k",
                    &[("out", b"v")],
                    "f",
                    true,
                )])
            },
            |_, _, _| Ok(()),
        );
        assert_eq!(code, 0);
        let value = serde_json::to_value(&report).unwrap();
        assert_eq!(value["version"], 1);
        assert_eq!(value["ok"], true);
        assert_eq!(value["mode"], "check");
        assert_eq!(value["status"], "matched");
        assert_eq!(value["target"], "//:ok");
        assert_eq!(value["summary"]["matched"], 1);
        assert_eq!(value["summary"]["attested"], 1);
        assert_eq!(value["actions"].as_array().unwrap().len(), 1);
        assert!(value["scope"]["note"]
            .as_str()
            .unwrap()
            .contains("Empirical"));
    }

    #[test]
    fn attestation_record_failure_exits_2_and_marks_action_unattested() {
        let (code, report) = evaluate(
            &check_args("//:ok", 2),
            |_, _| {
                Ok(vec![make_obs(
                    "genrule //:ok",
                    "k",
                    &[("out", b"v")],
                    "f",
                    true,
                )])
            },
            |_, _, _| Err("conflicts with an existing cache result".to_owned()),
        );
        assert_eq!(code, 2);
        assert!(!report.ok);
        assert_eq!(report.status, ReportStatus::Error);
        assert_eq!(report.summary.attested, 0);
        assert!(!report.actions[0].attested);
        assert!(report.actions[0]
            .reason
            .as_deref()
            .unwrap()
            .contains("existing cache result"));
        assert_eq!(report.error.as_ref().unwrap().code, "record_failed");
    }

    #[test]
    fn exit_code_conflict_records_while_consistent_nonzero_fails_without_attestation() {
        let mut conflicts_recorded = 0usize;
        let (code, report) = evaluate(
            &check_args("//:flaky_exit", 2),
            |_, rep| {
                let mut obs = make_obs("act", "k", &[("o", b"same")], "f", true);
                obs.result.exit_code = if rep == 0 { 0 } else { 1 };
                Ok(vec![obs])
            },
            |_, _, _| {
                conflicts_recorded += 1;
                Ok(())
            },
        );
        assert_eq!(code, 1);
        assert_eq!(conflicts_recorded, 1);
        assert_eq!(report.actions[0].status, ActionStatus::Conflict);
        assert_eq!(report.actions[0].status_changes.len(), 1);

        let mut consistent_fail_records = 0usize;
        let (code, report) = evaluate(
            &check_args("//:always_fail", 2),
            |_, _| {
                let mut obs = make_obs("act", "k", &[], "f", true);
                obs.result.exit_code = 1;
                Ok(vec![obs])
            },
            |_, _, _| {
                consistent_fail_records += 1;
                Ok(())
            },
        );
        assert_eq!(code, 2);
        assert_eq!(consistent_fail_records, 0);
        assert_eq!(report.actions[0].status, ActionStatus::Failed);
        assert_eq!(report.summary.attested, 0);
    }

    #[test]
    fn a_failed_command_cannot_be_accepted_as_a_key_drift_audit() {
        let (code, report) = evaluate(
            &check_args("//:typecheck", 2),
            |_, rep| {
                let mut obs = make_obs("script", &format!("checkout-{rep}"), &[], "f", false);
                obs.result.exit_code = 126;
                Ok(vec![obs])
            },
            |_, _, _| panic!("failed build must not attest"),
        );
        assert_eq!(code, 2);
        assert_eq!(report.actions[0].status, ActionStatus::Failed);
        assert!(report.actions[0].key_drift);
        assert_eq!(report.summary.failed, 1);
    }

    #[test]
    fn family_and_eligibility_drift_rejected_without_recording() {
        let mut records = 0usize;
        let (code, report) = evaluate(
            &check_args("//:meta", 2),
            |_, rep| {
                Ok(vec![make_obs(
                    "act",
                    "same-key",
                    &[("o", b"same")],
                    if rep == 0 { "fam-0" } else { "fam-1" },
                    rep == 0,
                )])
            },
            |_, _, _| {
                records += 1;
                Ok(())
            },
        );
        assert_eq!(code, 1);
        assert_eq!(records, 0);
        assert_eq!(report.actions[0].status, ActionStatus::KeyDrift);
        assert_eq!(report.summary.attested, 0);
    }
}
