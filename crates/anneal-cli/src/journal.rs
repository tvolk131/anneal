//! Local verification evidence. Never persist tool output, commands, environment
//! values or credentials. Readers see one atomic snapshot, even during a run.
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anneal_core::Digest;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::pipeline::{ActionRow, RowCode};
use crate::verify::Step;

#[derive(Default, Serialize, Deserialize)]
pub struct Journal {
    #[serde(default)]
    pub snapshot: Option<crate::freshness::Snapshot>,
    #[serde(default)]
    warnings: Vec<Value>,
    baseline: Option<Run>,
    // Updated atomically with the local baseline. Never included in receipts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) baseline_actions: Option<Vec<(Step, String)>>,
    // Keep the last successful test counts and named case identities across
    // rolls of the run log. One configuration per action bounds this to the
    // active workspace.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    discovery_counts: BTreeMap<String, (String, u64)>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    discovery_identities: BTreeMap<String, (String, crate::cases::CaseIdentities)>,
    runs: Vec<Run>,
}

#[derive(Clone)]
pub(crate) struct ActionEvidence {
    pub cases: Option<u64>,
    pub skipped: u64,
    pub code: String,
    pub signature: Option<String>,
    pub identities: Option<crate::cases::CaseIdentities>,
}

impl ActionEvidence {
    pub fn failed(&self) -> bool {
        !matches!(self.code.as_str(), "ok" | "dependency_failed")
    }

    pub fn executed(&self) -> Option<u64> {
        self.cases.map(|n| n.saturating_sub(self.skipped))
    }
}

pub(crate) struct BaselineRef {
    pub run_id: Option<u64>,
    pub source: &'static str,
    pub inputs: String,
    pub recorded_at: u64,
    pub gaps: Option<crate::audit::GapSnapshot>,
    pub actions: BTreeMap<String, ActionEvidence>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Run {
    id: u64,
    timestamp: u64,
    mode: String,
    ok: bool,
    #[serde(default)]
    complete: bool,
    #[serde(default)]
    targets: Vec<String>,
    #[serde(default)]
    deferred: usize,
    #[serde(default)]
    empty: usize,
    #[serde(default)]
    zero_cases: usize,
    inputs: String,
    configuration: String,
    compared_to: Option<u64>,
    #[serde(default)]
    compared: bool,
    retry: Vec<Step>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    native_checks: Vec<crate::native_checks::Outcome>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    generated_issues: Vec<crate::materialize::verification::Issue>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    blockers: Vec<crate::audit::Blocker>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    minimum_cases: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    gaps: Option<crate::audit::GapSnapshot>,
    actions: BTreeMap<String, Outcome>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Outcome {
    #[serde(default)]
    cases: Option<u64>,
    #[serde(default)]
    skipped: u64,
    code: String,
    signature: Option<String>,
    comparison: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    identities: Option<crate::cases::CaseIdentities>,
}

impl Outcome {
    fn failed(&self) -> bool {
        !matches!(self.code.as_str(), "ok" | "dependency_failed")
    }

    fn as_evidence(&self) -> ActionEvidence {
        ActionEvidence {
            cases: self.cases,
            skipped: self.skipped,
            code: self.code.clone(),
            signature: self.signature.clone(),
            identities: self.identities.clone(),
        }
    }

    fn compare(&self, old: Option<&ActionEvidence>) -> &'static str {
        if self.code == "dependency_failed" {
            return "blocked";
        }
        match old {
            None if self.failed() => "unseen_failure",
            None => "unseen",
            Some(prev) if prev.code == "dependency_failed" => "previously_blocked",
            Some(prev) if self.failed() && !prev.failed() => "new_failure",
            Some(prev)
                if self.failed() && prev.code == self.code && prev.signature == self.signature =>
            {
                "same_failure"
            }
            Some(_) if self.failed() => "changed_failure",
            Some(prev) if prev.failed() => "fixed",
            _ => "passing",
        }
    }
}

impl Run {
    fn summary(&self) -> Value {
        let mut summary = json!({"id":self.id,"timestamp":self.timestamp,"mode":self.mode,"ok":self.ok,"inputs":self.inputs,
               "complete":self.complete,"targets":self.targets,"deferred":self.deferred,"empty":self.empty,
               "zero_cases":self.zero_cases,"configuration":self.configuration,"compared_to":self.compared_to,"actions":self.actions.len(),
               "failed":self.actions.values().filter(|v|v.failed()).count(),
               "blocked":self.actions.values().filter(|v|v.code=="dependency_failed").count(),"retry":self.retry});
        if !self.blockers.is_empty() {
            summary["blockers"] = json!(self.blockers);
        }
        if !self.generated_issues.is_empty() {
            summary["generated_issues"] = json!(self.generated_issues);
        }
        if !self.native_checks.is_empty() {
            summary["native_checks"] = json!(self.native_checks);
            summary["native_failed"] = json!(self
                .native_checks
                .iter()
                .filter(|o| o.status == crate::native_checks::State::Failed)
                .count());
        }
        summary
    }
}

// Thread IDs vary between runs. Retain the thread name, location and
// assertion text so a changed failure in the same case remains visible.
fn evidence(row: &ActionRow) -> Value {
    let cases = &row.failed_cases;
    if cases.is_empty() || cases.iter().any(|case| case.message.is_none()) {
        return json!(row.message);
    }
    let mut details = Vec::new();
    for case in cases {
        let message = case.message.as_deref().unwrap_or_default();
        let normalized = message
            .lines()
            .map(|line| {
                if line.starts_with("thread '") {
                    if let Some((name, suffix)) = line.split_once("' (") {
                        if let Some((id, rest)) = suffix.split_once(") panicked at ") {
                            if !id.is_empty() && id.bytes().all(|c| c.is_ascii_digit()) {
                                return format!("{name}' panicked at {rest}");
                            }
                        }
                    }
                }
                line.to_string()
            })
            .collect::<Vec<_>>()
            .join("\n");
        details.push((case.name.as_str(), normalized));
    }
    details.sort();
    json!(details)
}

pub(crate) fn action_signature(row: &ActionRow) -> String {
    Digest::of(
        json!([row.exit, row.test_exit, evidence(row)])
            .to_string()
            .as_bytes(),
    )
    .to_hex()
}

fn compare_identities(
    action: &str,
    previous: &crate::cases::CaseIdentities,
    current: Option<&crate::cases::CaseIdentities>,
    warnings: &mut Vec<Value>,
) {
    if previous.truncated || previous.passed.is_empty() {
        return;
    }
    let Some(curr) = current else {
        warnings.push(json!({
            "code": "lost_test_identities",
            "action": action,
            "reason": "identities_unavailable",
            "previous_count": previous.passed.len(),
            "message": format!(
                "{action} stopped exposing individual test names after previously confirming {} named case(s). Check runner output format.",
                previous.passed.len()
            )
        }));
        return;
    };
    if curr.truncated {
        return;
    }
    let curr_passed: BTreeSet<&str> = curr.passed.iter().map(String::as_str).collect();
    let curr_skipped: BTreeSet<&str> = curr.skipped.iter().map(String::as_str).collect();
    let mut newly_skipped = Vec::new();
    let mut missing = Vec::new();
    for name in &previous.passed {
        if curr_skipped.contains(name.as_str()) {
            newly_skipped.push(name.as_str());
        } else if !curr_passed.contains(name.as_str()) {
            missing.push(name.as_str());
        }
    }
    if !newly_skipped.is_empty() {
        let shown: Vec<&str> = newly_skipped.iter().copied().take(32).collect();
        let preview = shown.iter().take(5).copied().collect::<Vec<_>>().join(", ");
        let suffix = if newly_skipped.len() > 5 { ", ..." } else { "" };
        warnings.push(json!({
            "code": "new_skipped_tests",
            "action": action,
            "cases": shown,
            "count": newly_skipped.len(),
            "truncated": newly_skipped.len() > 32,
            "message": format!(
                "{action} newly skipped {} previously passing test(s): {preview}{suffix}",
                newly_skipped.len()
            )
        }));
    }
    if !missing.is_empty() {
        let shown: Vec<&str> = missing.iter().copied().take(32).collect();
        let preview = shown.iter().take(5).copied().collect::<Vec<_>>().join(", ");
        let suffix = if missing.len() > 5 { ", ..." } else { "" };
        warnings.push(json!({
            "code": "lost_test_identities",
            "action": action,
            "cases": shown,
            "count": missing.len(),
            "truncated": missing.len() > 32,
            "message": format!(
                "{action} no longer executed {} previously passing test(s): {preview}{suffix}",
                missing.len()
            )
        }));
    }
}

const FILE: &str = "verification-v1.json";
impl Journal {
    pub fn read(local: &Path) -> Result<Self, String> {
        match std::fs::read(local.join(FILE)) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| format!("invalid verification history: {e}")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("reading verification history: {e}")),
        }
    }

    pub fn retry(&self, configuration: &str) -> Result<Vec<Step>, String> {
        let run = self
            .runs
            .first()
            .ok_or("no completed verification. Run anneal verify first")?;
        if run.retry.is_empty() {
            if !run.generated_issues.is_empty() {
                return Err("resolve generated file issues and run anneal verify again".into());
            }
            if run
                .native_checks
                .iter()
                .any(|o| o.status != crate::native_checks::State::Passed)
            {
                return Err(
                    "retry never executes host commands. Run anneal verify --with-native again"
                        .into(),
                );
            }
            return Err("no failed verification steps to retry".into());
        }
        if run.configuration != configuration {
            return Err("verification settings changed. Use the previous settings or run anneal verify again".into());
        }
        Ok(run.retry.clone())
    }

    pub fn retry_minima(&self) -> BTreeMap<String, u64> {
        self.runs
            .first()
            .map(|r| r.minimum_cases.clone())
            .unwrap_or_default()
    }

    // A failed strict run must not become the reference for the next run.
    // Never compare a filtered quick/retry against the full suite.
    pub fn discovery(
        &self,
        rows: &[ActionRow],
        identities: &BTreeMap<String, crate::cases::CaseIdentities>,
        configuration: &str,
        baseline: Option<&BaselineRef>,
        full: bool,
        warnings: &mut Vec<Value>,
    ) {
        // Only full runs have enough scope to conclude an action disappeared.
        if full {
            let seen: BTreeSet<_> = rows
                .iter()
                .map(|row| crate::explain::identifier(&row.action))
                .collect();
            let mut missing = |name: &str, previous: u64| {
                if previous > 0 && !seen.contains(name) {
                    warnings.push(json!({
                        "code":"lost_test_cases", "action":name, "previous":previous, "current":null,
                        "message":format!("{name} previously ran {previous} cases and is absent from this full verification. Check for removed or renamed suites.")
                    }));
                }
            };
            if let Some(base) = baseline {
                for (name, outcome) in &base.actions {
                    if let Some(n) = outcome.executed() {
                        missing(name, n);
                    }
                }
            } else {
                for (name, (config, count)) in &self.discovery_counts {
                    if config == configuration {
                        missing(name, *count);
                    }
                }
            }
        }
        for row in rows {
            if row.code != RowCode::Ok {
                continue;
            }
            let name = crate::explain::identifier(&row.action);
            let (previous, prev_identities) = if let Some(base) = baseline {
                let old = base.actions.get(&name).filter(|o| o.code == "ok");
                (
                    old.and_then(ActionEvidence::executed),
                    old.and_then(|o| o.identities.as_ref()),
                )
            } else {
                let old = self
                    .runs
                    .iter()
                    .filter(|r| r.configuration == configuration && r.ok && r.complete)
                    .find_map(|r| r.actions.get(&name));
                let prev_count = match old {
                    Some(old) if old.code == "ok" => {
                        old.cases.map(|n| n.saturating_sub(old.skipped))
                    }
                    None => self
                        .discovery_counts
                        .get(&name)
                        .filter(|(config, _)| config == configuration)
                        .map(|(_, n)| *n),
                    _ => None,
                };
                let prev_ids = match old {
                    Some(old) if old.code == "ok" => old.identities.as_ref(),
                    None => self
                        .discovery_identities
                        .get(&name)
                        .filter(|(config, _)| config == configuration)
                        .map(|(_, ids)| ids),
                    _ => None,
                };
                (prev_count, prev_ids)
            };
            if let Some(previous) = previous.filter(|n| *n > 0) {
                let now = row.cases.map(|c| c.total.saturating_sub(c.skipped) as u64);
                if now.is_none_or(|n| n < previous) {
                    let count =
                        now.map_or_else(|| "an unknown number of".into(), |n| n.to_string());
                    warnings.push(json!({"code":"lost_test_cases","action":name,"previous":previous,"current":now,"message":format!("{name} reported {count} executed cases after previously reporting {previous}. Check discovery and skips.")}));
                }
            }
            if let Some(prev_ids) = prev_identities {
                compare_identities(&name, prev_ids, identities.get(&name), warnings);
            }
        }
    }

    pub(crate) fn scope_baseline(
        &self,
        configuration: &str,
    ) -> Result<&[(Step, String)], &'static str> {
        let run = self.baseline.as_ref().ok_or("no local baseline")?;
        if !run.ok || !run.complete {
            return Err("local baseline failed or is incomplete");
        }
        if run.configuration != configuration {
            return Err("verification settings changed");
        }
        self.baseline_actions
            .as_deref()
            .ok_or("baseline predates scope auditing")
    }

    pub fn baseline_ref(
        &self,
        configuration: &str,
        require_gaps: bool,
    ) -> Result<BaselineRef, String> {
        let base = self
            .baseline
            .as_ref()
            .ok_or("no baseline. Run anneal baseline create first")?;
        if base.configuration != configuration {
            return Err("verification settings differ from the baseline".into());
        }
        if require_gaps {
            let gaps = base
                .gaps
                .as_ref()
                .ok_or("baseline lacks gap evidence. Run anneal baseline create again")?;
            gaps.validate()?;
        }
        Ok(BaselineRef {
            run_id: Some(base.id),
            source: "local_baseline",
            inputs: base.inputs.clone(),
            recorded_at: base.timestamp,
            gaps: base.gaps.clone(),
            actions: base
                .actions
                .iter()
                .map(|(k, v)| (k.clone(), v.as_evidence()))
                .collect(),
        })
    }

    // Caller holds the workspace lock. The baseline and history advance together.
    pub(crate) fn record<'r>(
        &mut self,
        local: &Path,
        record: RunRecord<'_>,
        rows: impl IntoIterator<Item = &'r ActionRow>,
        prior: Option<&BaselineRef>,
        identities: &BTreeMap<String, crate::cases::CaseIdentities>,
    ) -> Result<Recorded, String> {
        let mut actions = BTreeMap::new();
        let mut comparisons = Vec::new();
        for row in rows {
            let name = crate::explain::identifier(&row.action);
            let mut entry = Outcome {
                cases: row.cases.map(|c| c.total as u64),
                skipped: row.cases.map_or(0, |c| c.skipped as u64),
                code: row.code.as_str().into(),
                signature: None,
                comparison: None,
                identities: identities.get(&name).cloned(),
            };
            if entry.failed() {
                // Exclude variable Cargo progress/timing lines for parsed case
                // failures. Unstructured failures require matching output.
                entry.signature = Some(action_signature(row));
            }
            let comparison = prior.map(|base| entry.compare(base.actions.get(&name)));
            entry.comparison = comparison.map(Into::into);
            comparisons.push(comparison);
            actions.insert(name, entry);
        }
        self.warnings = record.warnings.iter().take(64).cloned().collect();
        let unverified_baseline_failures = prior.map(|base| {
            base.actions
                .iter()
                .filter(|(name, v)| {
                    v.failed()
                        && actions
                            .get(*name)
                            .is_none_or(|a| a.code == "dependency_failed")
                })
                .map(|(n, _)| n.clone())
                .collect()
        });
        let baseline = record.mode == "baseline";
        let run = Run {
            id: self.runs.first().map_or(1, |r| r.id.saturating_add(1)),
            timestamp: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            mode: record.mode.to_owned(),
            ok: record.ok,
            complete: record.complete,
            targets: record.targets.to_vec(),
            deferred: record.deferred,
            empty: record.empty,
            zero_cases: record.zero_cases,
            inputs: record.inputs.to_owned(),
            configuration: record.configuration,
            compared_to: prior.and_then(|r| r.run_id),
            compared: prior.is_some(),
            retry: record.retry,
            native_checks: record.native_checks.to_owned(),
            generated_issues: record.generated_issues,
            blockers: record.blockers.to_vec(),
            minimum_cases: record.minimum_cases.clone(),
            gaps: if baseline { record.gaps } else { None },
            actions,
        };
        let recorded = Recorded {
            id: run.id,
            timestamp: run.timestamp,
            summary: run.summary(),
            comparisons,
            unverified_baseline_failures,
        };
        if baseline {
            self.baseline = Some(run.clone())
        }
        // Explicit subtargets may invoke a filtered or differently named test
        // action. Keep those out of the whole-workspace inventory.
        if run.ok && run.complete && run.mode != "target" {
            if matches!(run.mode.as_str(), "full" | "baseline") {
                self.discovery_counts.clear();
                self.discovery_identities.clear();
            }
            for (name, outcome) in &run.actions {
                if let Some(n) = outcome.cases {
                    self.discovery_counts.insert(
                        name.clone(),
                        (run.configuration.clone(), n.saturating_sub(outcome.skipped)),
                    );
                } else {
                    self.discovery_counts.remove(name);
                }
                if let Some(ids) = &outcome.identities {
                    self.discovery_identities
                        .insert(name.clone(), (run.configuration.clone(), ids.clone()));
                } else {
                    self.discovery_identities.remove(name);
                }
            }
        }
        self.runs.insert(0, run);
        self.runs.truncate(20);
        crate::history::save(&local.join(FILE), None, self)
            .map_err(|e| format!("saving verification history: {e}"))?;
        Ok(recorded)
    }
}

/// The verdict and scope facts of one verification run, as history keeps them.
pub(crate) struct RunRecord<'a> {
    pub mode: &'a str,
    pub ok: bool,
    pub complete: bool,
    pub targets: &'a [String],
    pub deferred: usize,
    /// Steps without actions, including unsupported targets.
    pub empty: usize,
    pub zero_cases: usize,
    pub inputs: &'a str,
    pub configuration: String,
    pub retry: Vec<Step>,
    pub blockers: &'a [crate::audit::Blocker],
    pub minimum_cases: &'a BTreeMap<String, u64>,
    pub warnings: &'a [Value],
    pub native_checks: &'a [crate::native_checks::Outcome],
    pub generated_issues: Vec<crate::materialize::verification::Issue>,
    /// Kept only on baselines.
    pub gaps: Option<crate::audit::GapSnapshot>,
}

/// What recording a run adds to its report.
pub(crate) struct Recorded {
    pub id: u64,
    pub timestamp: u64,
    pub summary: Value,
    /// Per recorded row, in order. Present only with a comparison baseline.
    pub comparisons: Vec<Option<&'static str>>,
    pub unverified_baseline_failures: Option<Vec<String>>,
}

pub enum View {
    Status,
    History,
    Failures(bool),
}

pub fn show(root: &Path, view: View, json: bool) -> Result<i32, String> {
    let journal = Journal::read(&root.join(".anneal/local"))?;
    let latest = journal.runs.first();
    let mut report =
        json!({"version":1,"ok":true,"baseline":journal.baseline.as_ref().map(Run::summary)});
    let mut lines = vec![];
    match view {
        View::Failures(new) => {
            if new && latest.is_none_or(|r| !r.compared && r.compared_to.is_none()) {
                return Err(
                    "the last run has no comparison. Run anneal verify --compare baseline or --baseline-receipt PATH first"
                        .into(),
                );
            }
            let mut failures = vec![];
            for (name, v) in latest.into_iter().flat_map(|r| &r.actions) {
                if !v.failed()
                    || (new
                        && !matches!(
                            v.comparison.as_deref(),
                            Some(
                                "new_failure"
                                    | "unseen_failure"
                                    | "changed_failure"
                                    | "previously_blocked"
                            )
                        ))
                {
                    continue;
                }
                failures.push(json!({"action":name,"code":v.code,"comparison":v.comparison}));
                lines.push(format!(
                    "{}  {name}",
                    v.comparison.as_ref().unwrap_or(&v.code)
                ));
            }
            for gap in latest.into_iter().flat_map(|r| &r.blockers) {
                failures.push(json!({"action":gap.subject,"code":gap.code}));
                lines.push(format!("{}  {}", gap.code, gap.subject.escape_debug()));
            }
            for issue in latest.into_iter().flat_map(|r| &r.generated_issues) {
                failures.push(json!({"action":issue.target, "code":issue.code, "path":issue.path}));
                lines.push(issue.message());
            }
            for check in latest
                .into_iter()
                .flat_map(|r| &r.native_checks)
                .filter(|o| o.status == crate::native_checks::State::Failed)
            {
                failures.push(json!({"action":format!("native {}",check.name),"code":"native_failed","exit":check.exit}));
                lines.push(check.print());
            }
            if failures.is_empty() {
                lines.push(
                    if latest.is_none() {
                        "No completed verification."
                    } else {
                        "No matching failures."
                    }
                    .into(),
                )
            }
            report["failures"] = json!(failures);
        }
        View::Status | View::History => {
            let status = matches!(view, View::Status);
            if status {
                report["run"] = json!(latest.map(Run::summary));
                let state = crate::freshness::compare(root, journal.snapshot.as_ref());
                if latest.is_some() {
                    match state["state"].as_str() {
                        Some("current") => {
                            lines.push("Git-visible files match the recorded run.".into())
                        }
                        Some("stale") => {
                            lines.push(format!("STALE — {} Git-visible files changed since verification. Run anneal verify --full to cover committed changes.",state["count"]));
                            lines.extend(
                                state["changed_files"]
                                    .as_array()
                                    .unwrap()
                                    .iter()
                                    .filter_map(Value::as_str)
                                    .map(|s| format!("  {}", s.escape_debug())),
                            );
                        }
                        _ => lines.push(
                            "Freshness unknown. Run anneal verify to check this workspace.".into(),
                        ),
                    }
                }
                report["freshness"] = state;
                report["warnings"] = json!(journal.warnings);
                for message in journal
                    .warnings
                    .iter()
                    .filter_map(|w| w["message"].as_str())
                {
                    lines.push(format!("  recorded warning: {}", message.escape_debug()));
                }
            } else {
                report["runs"] = json!(journal.runs.iter().map(Run::summary).collect::<Vec<_>>())
            }
            for run in journal.runs.iter().take(if status { 1 } else { 20 }) {
                lines.extend(
                    run.native_checks
                        .iter()
                        .map(crate::native_checks::Outcome::print),
                );
                lines.push(format!(
                    "#{} {}  {}  {} managed actions, {} failed",
                    run.id,
                    run.mode,
                    if run.ok { "passed" } else { "failed" },
                    run.actions.len(),
                    run.actions.values().filter(|a| a.failed()).count()
                ));
            }
            if let Some(run) = latest.filter(|_| status) {
                lines.push(format!(
                    "  Recorded at {} (Unix time), input digest {}",
                    run.timestamp, run.inputs
                ));
                lines.push(format!("  Targets: {}", run.targets.join(", ")));
                if !run.complete {
                    lines.push(format!(
                        "  Partial scope, {} deferred, {} without actions, {} blocked",
                        run.deferred,
                        run.empty,
                        run.actions
                            .values()
                            .filter(|v| v.code == "dependency_failed")
                            .count()
                    ));
                }
                if run.zero_cases > 0 {
                    lines.push(format!(
                        "  {} test actions reported zero cases",
                        run.zero_cases
                    ));
                }
            }
            if latest.is_none() {
                lines.push("No completed verification.".into())
            }
        }
    }
    if json {
        println!("{report}")
    } else {
        println!("{}", lines.join("\n"))
    }
    Ok(0)
}
