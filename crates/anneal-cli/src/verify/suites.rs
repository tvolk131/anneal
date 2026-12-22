//! Test evidence is per selected test step. A single runner (for example a
//! Cargo doctest harness) may report zero while its siblings run real cases.
use super::{pipeline, Action, Kind, Step};
use crate::pipeline::ActionRow;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default, Serialize)]
pub(super) struct Evidence {
    actions: usize,
    reused_actions: usize,
    unsuccessful_actions: usize,
    unknown_counts: usize,
    skipped_cases: u64,
    pub(super) non_skipped_cases: u64,
}

impl Evidence {
    fn record(&mut self, row: &ActionRow) {
        self.actions += 1;
        self.reused_actions += usize::from(matches!(row.cache, "local" | "remote"));
        self.unsuccessful_actions += usize::from(!row.ok());
        if let Some(cases) = row.cases {
            let (total, skipped) = (cases.total as u64, cases.skipped as u64);
            self.skipped_cases = self.skipped_cases.saturating_add(skipped);
            self.non_skipped_cases = self
                .non_skipped_cases
                .saturating_add(total.saturating_sub(skipped));
        } else {
            self.unknown_counts += 1;
        }
    }

    pub(super) fn successful(&self) -> bool {
        self.actions > 0 && self.unsuccessful_actions == 0
    }

    pub(super) fn confirmed_empty(&self) -> bool {
        self.successful() && self.unknown_counts == 0 && self.non_skipped_cases == 0
    }
}

pub(super) fn collect<'a>(
    actions: &[Action],
    rows: &[ActionRow],
    requests: &'a BTreeMap<String, BTreeSet<Step>>,
) -> BTreeMap<&'a str, Evidence> {
    let mut suites = BTreeMap::new();
    for (action, row) in actions.iter().zip(rows) {
        if pipeline::is_test_action(action) {
            for step in &requests[action.name()] {
                if step.kind == Kind::Test {
                    suites
                        .entry(step.target.as_str())
                        .or_insert_with(Evidence::default)
                        .record(row);
                }
            }
        }
    }
    suites
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cases::Counts;
    use crate::pipeline::RowCode;

    fn row(code: RowCode, cache: &'static str, cases: Option<(usize, usize)>) -> ActionRow {
        ActionRow {
            action: "//a test".into(),
            code,
            cache,
            exit: 0,
            test_exit: None,
            message: None,
            location: None,
            failed_cases: Vec::new(),
            cases: cases.map(|(total, skipped)| Counts {
                total,
                failed: 0,
                skipped,
            }),
            diagnostics: Vec::new(),
        }
    }

    #[test]
    fn a_zero_case_binary_is_not_an_empty_suite() {
        let mut suite = Evidence::default();
        assert!(!suite.confirmed_empty());
        suite.record(&row(RowCode::Ok, "none", Some((0, 0))));
        suite.record(&row(RowCode::Ok, "none", Some((3, 3))));
        assert!(suite.confirmed_empty());
        suite.record(&row(RowCode::Ok, "local", Some((5, 2))));
        assert!(!suite.confirmed_empty());
        assert_eq!(suite.non_skipped_cases, 3);
        assert_eq!(suite.skipped_cases, 5);
        assert_eq!(suite.reused_actions, 1);
    }

    #[test]
    fn unknown_or_failed_results_cannot_confirm_zero() {
        for other in [
            row(RowCode::Ok, "none", None),
            row(RowCode::DependencyFailed, "none", Some((0, 0))),
        ] {
            let mut suite = Evidence::default();
            suite.record(&row(RowCode::Ok, "none", Some((0, 0))));
            suite.record(&other);
            assert!(!suite.confirmed_empty());
        }
    }
}
