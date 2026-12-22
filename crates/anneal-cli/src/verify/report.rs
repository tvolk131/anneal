//! Typed verification verdict. Every pass/complete decision is made on these
//! types, then rendered once into the stable v1 JSON report.
use super::{suites::Evidence, Kind, Scope, Step};
use crate::audit::{Blocker, GapSnapshot};
use crate::journal::BaselineRef;
use crate::materialize::verification::Issue;
use crate::native_checks::{Outcome, State};
use crate::pipeline::{self, ActionRow, RowCode};
use anneal_action::Action;
use anneal_exec::ActionResult;
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

/// A results row with the per-step annotations verification adds.
#[derive(Serialize)]
pub(super) struct Row {
    #[serde(flatten)]
    pub base: ActionRow,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_digests: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    requested_by: Option<BTreeSet<Step>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    retry: Option<Vec<[String; 3]>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked_count: Option<usize>,
    /// History comparison, present only against a baseline.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comparison: Option<&'static str>,
    #[serde(skip_serializing_if = "is_false")]
    truncated: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl Row {
    /// Bound diagnostics and messages in the printed JSON. Receipts and the
    /// journal have already consumed the complete row.
    pub fn truncate(&mut self) {
        let row = &mut self.base;
        let mut truncated = row.diagnostics.len() > 32 || row.failed_cases.len() > 32;
        row.diagnostics.truncate(32);
        row.failed_cases.truncate(32);
        for item in &mut row.diagnostics {
            if let Some(msg) = item["message"].as_str().filter(|s| s.len() > 1024) {
                item["message"] = msg[..msg.floor_char_boundary(1024)].into();
                truncated = true;
            }
        }
        for msg in row
            .failed_cases
            .iter_mut()
            .filter_map(|c| c.message.as_mut())
        {
            if msg.len() > 1024 {
                msg.truncate(msg.floor_char_boundary(1024));
                truncated = true;
            }
        }
        if let Some(text) = row.message.as_mut().filter(|s| s.len() > 4096) {
            *text = super::tail(text).to_owned();
            truncated = true;
        }
        self.truncated |= truncated;
    }
}

/// Required test suites whose evidence cannot satisfy the configured policy.
#[derive(Default)]
pub(super) struct SuiteGaps {
    pub empty: BTreeSet<Step>,
    insufficient: BTreeMap<Step, String>,
}

impl SuiteGaps {
    pub fn evaluate(scope: &Scope, suites: &BTreeMap<&str, Evidence>) -> Self {
        let mut gaps = Self::default();
        for step in scope.required.iter().filter(|s| s.kind == Kind::Test) {
            let Some(suite) = suites.get(step.target.as_str()).filter(|s| s.successful()) else {
                continue;
            };
            if let Some(min) = scope.minimum_cases.get(&step.target) {
                let executed = suite.non_skipped_cases;
                if executed < *min {
                    gaps.insert_insufficient(step, *min, executed);
                }
            } else if suite.confirmed_empty() {
                gaps.empty.insert(step.clone());
            }
        }
        gaps
    }

    fn insert_insufficient(&mut self, step: &Step, min: u64, executed: u64) {
        self.insufficient.insert(
            step.clone(),
            format!(
                "{} requires at least {min} executed cases. Only {executed} could be confirmed.",
                step.target
            ),
        );
    }

    pub fn satisfied(&self) -> bool {
        self.empty.is_empty() && self.insufficient.is_empty()
    }

    /// The refined code for a passing test action requested by these steps.
    /// A minimum-case shortfall is the more specific explanation.
    fn refine(&self, steps: &BTreeSet<Step>) -> Option<(RowCode, String)> {
        if let Some(msg) = steps.iter().find_map(|s| self.insufficient.get(s)) {
            return Some((RowCode::InsufficientTestCases, msg.clone()));
        }
        (!steps.is_disjoint(&self.empty)).then(|| {
            (
                RowCode::EmptyRequiredSuite,
                "Required suite reported no executed tests. Check test discovery and skip conditions."
                    .to_owned(),
            )
        })
    }
}

/// Number of actions skipped because of each failed dependency.
pub(super) fn blocked_counts(results: &[ActionResult]) -> HashMap<&str, usize> {
    let mut blocked = HashMap::new();
    for cause in results
        .iter()
        .filter_map(|r| r.skipped_dependency.as_deref())
    {
        *blocked.entry(cause).or_default() += 1;
    }
    blocked
}

pub(super) struct Annotate<'a> {
    pub requested_by: &'a BTreeMap<String, BTreeSet<Step>>,
    pub suites: &'a SuiteGaps,
    pub blocked: &'a HashMap<&'a str, usize>,
    /// `--explain`: list requesting steps on each row.
    pub explain: bool,
    /// Record materialized output digests with `--explain --json`.
    pub output_digests: bool,
}

impl Annotate<'_> {
    /// Refine rows by suite policy and collect the steps owed a retry.
    pub fn rows(
        &self,
        rows: Vec<ActionRow>,
        actions: &[Action],
        results: &[ActionResult],
    ) -> (Vec<Row>, BTreeSet<Step>) {
        let mut retry = BTreeSet::new();
        let rows = rows
            .into_iter()
            .zip(actions.iter().zip(results))
            .map(|(mut base, (action, result))| {
                let steps = &self.requested_by[action.name()];
                if pipeline::is_test_action(action) {
                    if let Some((code, message)) = self.suites.refine(steps) {
                        base.code = code;
                        base.message = Some(message);
                    }
                }
                // Record actual materialized outputs, including restored trees. The
                // action key alone cannot distinguish two results for the same inputs.
                let output_digests =
                    (self.output_digests && !result.outputs.is_empty()).then(|| {
                        result
                            .outputs
                            .iter()
                            .map(|(name, digest)| (name.to_string(), digest.to_hex()))
                            .collect()
                    });
                let failed = !base.ok();
                if failed {
                    retry.extend(steps.iter().cloned());
                }
                Row {
                    output_digests,
                    requested_by: self.explain.then(|| steps.clone()),
                    retry: failed
                        .then(|| steps.iter().map(|s| s.argv().map(str::to_owned)).collect()),
                    blocked_count: failed
                        .then(|| self.blocked.get(action.name()).copied().unwrap_or_default()),
                    comparison: None,
                    truncated: false,
                    base,
                }
            })
            .collect();
        (rows, retry)
    }
}

/// The configured verification gate and the blockers it found.
pub(super) enum Gate {
    Default,
    Strict(Vec<Blocker>),
    NoNewGaps {
        baseline_gaps: usize,
        blockers: Vec<Blocker>,
    },
}

impl Gate {
    pub fn evaluate(
        (strict, no_new_gaps): (bool, bool),
        root: &Path,
        warnings: &[Value],
        suites: &BTreeMap<&str, Evidence>,
        baseline: Option<&BaselineRef>,
        current: Option<&GapSnapshot>,
    ) -> Result<Self, String> {
        if strict {
            let mut gaps = crate::audit::strict_gaps(root)?;
            gaps.extend(warning_blockers(warnings));
            // First runs have no history for lost_test_cases comparisons.
            gaps.extend(
                suites
                    .iter()
                    .filter(|(_, suite)| suite.confirmed_empty())
                    .map(|(target, _)| Blocker {
                        code: "empty_test_suite".into(),
                        subject: (*target).to_owned(),
                    }),
            );
            Ok(Self::Strict(gaps))
        } else if no_new_gaps {
            let base = baseline
                .and_then(|b| b.gaps.as_ref())
                .ok_or("baseline lacks gap evidence required for --no-new-gaps")?;
            let current = current.expect("gap snapshot captured for no-new-gaps");
            let mut blockers = current.diff_new_gaps(base);
            blockers.extend(warning_blockers(warnings));
            blockers.sort();
            blockers.dedup();
            Ok(Self::NoNewGaps {
                baseline_gaps: base.baseline_gap_count(),
                blockers,
            })
        } else {
            Ok(Self::Default)
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Strict(_) => "strict",
            Self::NoNewGaps { .. } => "no_new_gaps",
        }
    }

    pub fn blockers(&self) -> &[Blocker] {
        match self {
            Self::Default => &[],
            Self::Strict(blockers) | Self::NoNewGaps { blockers, .. } => blockers,
        }
    }

    pub fn baseline_gaps(&self) -> Option<usize> {
        match self {
            Self::NoNewGaps { baseline_gaps, .. } => Some(*baseline_gaps),
            _ => None,
        }
    }
}

fn warning_blockers(warnings: &[Value]) -> impl Iterator<Item = Blocker> + '_ {
    warnings.iter().filter_map(|warning| {
        let code = warning["code"].as_str().filter(|code| {
            matches!(
                *code,
                "no_direct_input"
                    | "lost_test_cases"
                    | "lost_test_identities"
                    | "new_skipped_tests"
            )
        })?;
        Some(Blocker {
            code: code.into(),
            subject: warning["action"]
                .as_str()
                .or(warning["path"].as_str())
                .unwrap_or(".")
                .into(),
        })
    })
}

/// The run's verdict and the evidence behind each downgrade.
pub(super) struct Decision {
    pub ok: bool,
    pub complete: bool,
    /// Whether managed actions and gates passed before native host checks.
    pub managed_ok: bool,
    /// A full-scope run, where an incomplete result is a failure.
    pub strict: bool,
    pub issues: Vec<Issue>,
    pub gate: Gate,
    pub native: Vec<Outcome>,
    pub native_executed: bool,
}

impl Decision {
    /// Managed evidence: rows, required suites and scope coverage.
    pub fn managed(ok: bool, complete: bool, strict: bool) -> Self {
        Self {
            // A full-scope run that leaves owed work behind cannot pass.
            ok: ok && (complete || !strict),
            complete,
            managed_ok: false,
            strict,
            issues: Vec::new(),
            gate: Gate::Default,
            native: Vec::new(),
            native_executed: false,
        }
    }

    pub fn generated(&mut self, issues: Vec<Issue>) {
        self.ok &= issues.is_empty();
        self.issues = issues;
    }

    /// Apply the gate. This closes the managed verdict.
    pub fn gate(&mut self, gate: Gate) {
        if !gate.blockers().is_empty() {
            self.ok = false;
            self.complete = false;
        }
        self.gate = gate;
        self.managed_ok = self.ok;
    }

    pub fn native(&mut self, outcomes: Vec<Outcome>, executed: bool) {
        if outcomes
            .iter()
            .any(|o| matches!(o.status, State::Pending | State::Blocked))
        {
            self.complete = false;
            self.ok &= !self.strict;
        }
        self.ok &= !outcomes.iter().any(|o| o.status == State::Failed);
        self.native = outcomes;
        self.native_executed = executed;
    }

    pub fn native_pending(&self) -> bool {
        self.native.iter().any(|o| o.status == State::Pending)
    }

    pub fn exit_code(&self) -> i32 {
        i32::from(!self.ok)
    }
}

/// Verification fields of the v1 report, beside the results envelope.
#[derive(Serialize)]
pub(super) struct Fields<'a> {
    pub warnings: &'a [Value],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub test_suites: Option<&'a BTreeMap<&'a str, Evidence>>,
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub empty_required_suites: &'a BTreeSet<Step>,
    pub mode: &'a str,
    pub inputs: &'a str,
    pub scope: &'a Scope,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inference: Option<&'a Value>,
    pub empty_steps: &'a [Step],
    pub zero_case_actions: &'a [&'a str],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run: Option<&'a Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unverified_baseline_failures: Option<&'a [String]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receipt: Option<String>,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    pub native: &'a [crate::native::Project],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_explanations: Option<&'a [super::failures::Explanation]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<&'a [Vec<String>]>,
}

impl Fields<'_> {
    /// Render the v1 JSON report.
    pub fn render(
        &self,
        mut object: serde_json::Map<String, Value>,
        rows: &[Row],
        decision: &Decision,
    ) -> Value {
        let Value::Object(fields) = serde_json::to_value(self).expect("report fields") else {
            unreachable!("report fields serialize as an object")
        };
        object.extend(fields);
        object.insert("ok".into(), decision.ok.into());
        object.insert("actions".into(), serde_json::json!(rows));
        object.insert("complete".into(), decision.complete.into());
        if !decision.issues.is_empty() {
            object.insert(
                "generated_issues".into(),
                serde_json::json!(decision.issues),
            );
        }
        let gate = &decision.gate;
        match gate {
            Gate::Default => {}
            Gate::Strict(_) => {
                object.insert("strict".into(), true.into());
            }
            Gate::NoNewGaps { baseline_gaps, .. } => {
                object.insert("no_new_gaps".into(), true.into());
                object.insert("baseline_gaps".into(), (*baseline_gaps).into());
            }
        }
        if !matches!(gate, Gate::Default) {
            object.insert("policy".into(), gate.name().into());
        }
        if !gate.blockers().is_empty() {
            object.insert("blockers".into(), serde_json::json!(gate.blockers()));
        }
        if !decision.native.is_empty() {
            object.insert("managed_ok".into(), decision.managed_ok.into());
            object.insert("native_checks".into(), serde_json::json!(decision.native));
        }
        Value::Object(object)
    }
}

/// Names of rows whose runner reported zero cases.
pub(super) fn zero_case_actions(rows: &[Row]) -> Vec<&str> {
    rows.iter()
        .filter(|row| row.base.cases.is_some_and(|c| c.total == 0))
        .map(|row| row.base.action.as_str())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn step(target: &str) -> Step {
        Step {
            target: target.into(),
            kind: Kind::Test,
        }
    }

    fn outcome(status: State) -> Outcome {
        Outcome {
            name: "lint".into(),
            status,
            exit: None,
        }
    }

    #[test]
    fn shortfalls_outrank_empty_suites() {
        let mut gaps = SuiteGaps::default();
        assert!(gaps.satisfied());
        gaps.empty.insert(step("//a"));
        let steps = BTreeSet::from([step("//a"), step("//b")]);
        assert_eq!(
            gaps.refine(&steps).map(|(c, _)| c),
            Some(RowCode::EmptyRequiredSuite)
        );
        gaps.insert_insufficient(&step("//b"), 3, 1);
        let (code, message) = gaps.refine(&steps).unwrap();
        assert_eq!(code, RowCode::InsufficientTestCases);
        assert!(message.contains("at least 3") && message.contains("Only 1"));
        assert!(gaps.refine(&BTreeSet::from([step("//c")])).is_none());
        assert!(!gaps.satisfied());
    }

    #[test]
    fn incomplete_full_runs_fail_but_focused_runs_only_report() {
        let full = Decision::managed(true, false, true);
        assert!(!full.ok && !full.complete);
        let focused = Decision::managed(true, false, false);
        assert!(focused.ok && !focused.complete);
    }

    #[test]
    fn gate_blockers_close_the_managed_verdict() {
        let mut decision = Decision::managed(true, true, true);
        decision.gate(Gate::Strict(vec![Blocker {
            code: "empty_test_suite".into(),
            subject: "//a".into(),
        }]));
        assert!(!decision.ok && !decision.complete && !decision.managed_ok);

        let mut decision = Decision::managed(true, true, true);
        decision.gate(Gate::Strict(Vec::new()));
        assert!(decision.ok && decision.complete && decision.managed_ok);
    }

    #[test]
    fn native_states_downgrade_by_scope() {
        let mut strict = Decision::managed(true, true, true);
        strict.gate(Gate::Default);
        strict.native(vec![outcome(State::Pending)], false);
        assert!(!strict.ok && !strict.complete && strict.managed_ok);
        assert!(strict.native_pending());

        let mut focused = Decision::managed(true, true, false);
        focused.gate(Gate::Default);
        focused.native(vec![outcome(State::Blocked)], false);
        assert!(focused.ok && !focused.complete && !focused.native_pending());

        let mut failed = Decision::managed(true, true, false);
        failed.gate(Gate::Default);
        failed.native(vec![outcome(State::Passed), outcome(State::Failed)], true);
        assert!(!failed.ok && failed.complete && failed.native_executed);
    }

    #[test]
    fn only_evidence_warnings_become_blockers() {
        let warnings = [
            json!({"code": "lost_test_cases", "action": "//a test"}),
            json!({"code": "no_direct_input", "path": "src/x"}),
            json!({"code": "new_skipped_tests"}),
            json!({"code": "unconsumed_edit", "path": "src/y"}),
        ];
        let blockers: Vec<_> = warning_blockers(&warnings)
            .map(|b| (b.code, b.subject))
            .collect();
        assert_eq!(
            blockers,
            [
                ("lost_test_cases".into(), "//a test".into()),
                ("no_direct_input".into(), "src/x".into()),
                ("new_skipped_tests".into(), ".".into()),
            ]
        );
    }

    #[test]
    fn gate_renders_only_its_own_policy_fields() {
        let gate = Gate::NoNewGaps {
            baseline_gaps: 2,
            blockers: Vec::new(),
        };
        assert_eq!(gate.name(), "no_new_gaps");
        assert_eq!(gate.baseline_gaps(), Some(2));
        assert!(gate.blockers().is_empty());
        assert_eq!(Gate::Default.baseline_gaps(), None);
    }

    #[test]
    fn truncation_bounds_rows_and_marks_them() {
        fn row(message: Option<String>, diagnostics: usize, case: Option<String>) -> Row {
            Row {
                base: ActionRow {
                    action: "//a:test".into(),
                    code: RowCode::TestFailed,
                    cache: "none",
                    exit: 1,
                    test_exit: None,
                    message,
                    location: None,
                    failed_cases: case
                        .map(|message| pipeline::FailedCase {
                            name: "t".into(),
                            message: Some(message),
                        })
                        .into_iter()
                        .collect(),
                    cases: None,
                    diagnostics: (0..diagnostics).map(|_| json!({"message": "m"})).collect(),
                },
                output_digests: None,
                requested_by: None,
                retry: None,
                blocked_count: None,
                comparison: None,
                truncated: false,
            }
        }
        let mut rows = [
            row(Some("x".repeat(5000)), 40, None),
            row(Some("short".into()), 0, Some("y".repeat(2000))),
            row(None, 0, None),
        ];
        rows.iter_mut().for_each(Row::truncate);
        let rows = json!(rows);
        assert_eq!(rows[0]["message"].as_str().unwrap().len(), 4096);
        assert_eq!(rows[0]["diagnostics"].as_array().unwrap().len(), 32);
        assert_eq!(rows[0]["truncated"], true);
        assert_eq!(
            rows[1]["failed_cases"][0]["message"]
                .as_str()
                .unwrap()
                .len(),
            1024
        );
        assert_eq!(rows[1]["truncated"], true);
        assert!(rows[2].get("truncated").is_none());
        assert!(rows[2]["message"].is_null() && rows[2].get("comparison").is_none());
    }
}
