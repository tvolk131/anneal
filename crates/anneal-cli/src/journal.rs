//! Local verification evidence. Never persist tool output, commands, environment
//! values or credentials. Readers see one atomic snapshot, even during a run.
use std::collections::BTreeMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anneal_core::Digest;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::verify::Step;

#[derive(Default, Serialize, Deserialize)]
pub struct Journal {
    #[serde(default)]
    pub snapshot: Option<crate::freshness::Snapshot>,
    #[serde(default)]
    warnings: Vec<Value>,
    baseline: Option<Run>,
    runs: Vec<Run>,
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
    retry: Vec<Step>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    native_checks: Vec<crate::native_checks::Outcome>,
    actions: BTreeMap<String, Outcome>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Outcome {
    #[serde(default)]
    cases: Option<u64>,
    code: String,
    signature: Option<String>,
    comparison: Option<String>,
}

impl Outcome {
    fn failed(&self) -> bool {
        !matches!(self.code.as_str(), "ok" | "dependency_failed")
    }

    fn compare(&self, old: Option<&Self>) -> &'static str {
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
fn evidence(row: &Value) -> Value {
    let Some(cases) = row["failed_cases"]
        .as_array()
        .filter(|cases| !cases.is_empty())
    else {
        return row["message"].clone();
    };
    let mut details = Vec::new();
    for case in cases {
        let Some(message) = case["message"].as_str() else {
            return row["message"].clone();
        };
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
        details.push((case["name"].as_str(), normalized));
    }
    details.sort();
    json!(details)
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
            if run
                .native_checks
                .iter()
                .any(|o| o.status == crate::native_checks::State::Failed)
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

    pub fn check_baseline(&self, configuration: &str) -> Result<(), String> {
        let base = self
            .baseline
            .as_ref()
            .ok_or("no baseline. Run anneal baseline create first")?;
        if base.configuration != configuration {
            return Err("verification settings differ from the baseline".into());
        }
        Ok(())
    }

    // Caller holds the workspace lock. The baseline and history advance together.
    pub fn record(
        &mut self,
        local: &Path,
        report: &mut Value,
        configuration: String,
        retry: Vec<Step>,
        compare: bool,
        native_checks: &[crate::native_checks::Outcome],
    ) -> Result<(), String> {
        let prior = self.baseline.as_ref().filter(|_| compare);
        let mut actions = BTreeMap::new();
        let mut warnings = Vec::new();
        for row in report["actions"].as_array_mut().unwrap() {
            let name = crate::explain::identifier(row["action"].as_str().unwrap());
            let mut entry = Outcome {
                cases: row["cases"]["total"].as_u64(),
                code: row["code"].as_str().unwrap().into(),
                signature: None,
                comparison: None,
            };
            if entry.cases == Some(0) && entry.code == "ok" {
                if let Some(old) = self
                    .runs
                    .iter()
                    .filter(|r| r.configuration == configuration)
                    .find_map(|r| r.actions.get(&name))
                    .and_then(|o| o.cases)
                    .filter(|&n| n > 0)
                {
                    warnings.push(json!({"code":"lost_test_cases","action":name,"previous":old,"message":format!("{name} reported zero cases after previously reporting {old}. Check test discovery.")}));
                }
            }
            if entry.failed() {
                // Exclude variable Cargo progress/timing lines for parsed case
                // failures. Unstructured failures require matching output.
                entry.signature = Some(
                    Digest::of(
                        json!([row["exit"], row["test_exit"], evidence(row)])
                            .to_string()
                            .as_bytes(),
                    )
                    .to_hex(),
                );
            }
            if let Some(base) = prior {
                entry.comparison = Some(entry.compare(base.actions.get(&name)).into());
                row["comparison"] = json!(entry.comparison);
            }
            actions.insert(name, entry);
        }
        let advisory = report["warnings"].as_array_mut().unwrap();
        advisory.extend(warnings);
        self.warnings = advisory.iter().take(64).cloned().collect();
        if let Some(base) = prior {
            report["unverified_baseline_failures"] = json!(base
                .actions
                .iter()
                .filter(|(name, v)| v.failed()
                    && actions
                        .get(*name)
                        .is_none_or(|a| a.code == "dependency_failed"))
                .map(|(n, _)| n)
                .collect::<Vec<_>>());
        }
        let run = Run {
            id: self.runs.first().map_or(1, |r| r.id.saturating_add(1)),
            timestamp: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            mode: report["mode"].as_str().unwrap().into(),
            ok: report["ok"] == true,
            complete: report["complete"] == true,
            targets: report["scope"]["targets"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect(),
            deferred: report["scope"]["deferred"].as_array().unwrap().len(),
            empty: report["empty_steps"].as_array().unwrap().len()
                + report["scope"]["unsupported"].as_array().unwrap().len(),
            zero_cases: report["zero_case_actions"].as_array().unwrap().len(),
            inputs: report["inputs"].as_str().unwrap().into(),
            configuration,
            compared_to: prior.map(|r| r.id),
            retry,
            native_checks: native_checks.to_owned(),
            actions,
        };
        report["run"] = run.summary();
        if run.mode == "baseline" {
            self.baseline = Some(run.clone())
        }
        self.runs.insert(0, run);
        self.runs.truncate(20);
        crate::history::save(&local.join(FILE), None, self)
            .map_err(|e| format!("saving verification history: {e}"))
    }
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
            if new && latest.is_none_or(|r| r.compared_to.is_none()) {
                return Err(
                    "the last run has no comparison. Run anneal verify --compare baseline first"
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
