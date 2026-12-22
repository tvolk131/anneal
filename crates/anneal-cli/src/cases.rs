//! Only report case counts and identities recognized in the runner output.
//! A successful process alone is not evidence that any cases were discovered.
use std::collections::BTreeSet;

use anneal_core::Digest;
use anneal_test::{parse_libtest, parse_tap_or_node, TestOutcome};
use serde::{Deserialize, Serialize};

/// Upper bound on individual test names stored per action in local history and
/// portable receipts. Above this bound, counts still apply and identity
/// tracking marks itself truncated rather than bloating records.
pub const MAX_TRACKED_CASES: usize = 4096;
const MAX_CASE_NAME_BYTES: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counts {
    pub total: usize,
    pub failed: usize,
    pub skipped: usize,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaseIdentities {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub passed: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
}

impl CaseIdentities {
    pub fn digest(&self) -> Option<String> {
        if self.truncated {
            return None;
        }
        let bytes = serde_json::to_vec(self).expect("case identities serialize infallibly");
        Some(Digest::of(&bytes).to_hex())
    }

    pub fn validate(&self, counts: Option<&Counts>) -> Result<(), String> {
        if self.truncated {
            if !self.passed.is_empty() || !self.failed.is_empty() || !self.skipped.is_empty() {
                return Err("truncated case identities must not carry partial name lists".into());
            }
            return Ok(());
        }
        let total_names = self
            .passed
            .len()
            .saturating_add(self.failed.len())
            .saturating_add(self.skipped.len());
        if total_names > MAX_TRACKED_CASES {
            return Err(format!(
                "case identity list exceeds maximum of {MAX_TRACKED_CASES} entries"
            ));
        }
        let mut all = BTreeSet::new();
        for (bucket, names) in [
            ("passed", &self.passed),
            ("failed", &self.failed),
            ("skipped", &self.skipped),
        ] {
            let mut seen = BTreeSet::new();
            for name in names {
                if name.is_empty()
                    || name.len() > MAX_CASE_NAME_BYTES
                    || name.chars().any(char::is_control)
                {
                    return Err(format!("invalid test case identity in {bucket}"));
                }
                if !seen.insert(name.as_str()) {
                    return Err(format!(
                        "duplicate test case identity in {bucket}: {name:?}"
                    ));
                }
                if !all.insert(name.as_str()) {
                    return Err(format!(
                        "test case identity appears in multiple outcomes: {name:?}"
                    ));
                }
            }
        }
        if let Some(c) = counts {
            if c.failed.saturating_add(c.skipped) > c.total {
                return Err("inconsistent test counts (failed + skipped > total)".into());
            }
            let expected_passed = c.total.saturating_sub(c.failed).saturating_sub(c.skipped);
            if self.passed.len() > expected_passed
                || self.failed.len() > c.failed
                || self.skipped.len() > c.skipped
            {
                return Err("case identities exceed reported test counts".into());
            }
        }
        Ok(())
    }
}

/// Keep normal test identifiers readable while deterministically redacting
/// control characters, URLs, oversized strings, or credential-like patterns so
/// identity comparisons still work without logging secrets.
pub fn sanitize_case_name(name: &str) -> String {
    let trimmed = name.trim();
    let lower = trimmed.to_ascii_lowercase();
    let sensitive = trimmed.is_empty()
        || trimmed.len() > MAX_CASE_NAME_BYTES
        || trimmed.chars().any(char::is_control)
        || trimmed.contains("://")
        || trimmed.contains("AKIA")
        || [
            "token=",
            "secret=",
            "password=",
            "passwd=",
            "api_key=",
            "apikey=",
            "authorization=",
            "bearer ",
            "private_key",
            "ghp_",
            "github_pat_",
        ]
        .iter()
        .any(|needle| lower.contains(needle));
    if sensitive {
        format!(
            "<redacted-{}>",
            &Digest::of(trimmed.as_bytes()).to_hex()[..16]
        )
    } else {
        trimmed.to_owned()
    }
}

fn build_identities<I>(iter: I, raw_total: usize) -> CaseIdentities
where
    I: IntoIterator<Item = (String, TestOutcome)>,
{
    if raw_total > MAX_TRACKED_CASES {
        return CaseIdentities {
            truncated: true,
            ..CaseIdentities::default()
        };
    }
    let mut passed = BTreeSet::new();
    let mut failed = BTreeSet::new();
    let mut skipped = BTreeSet::new();
    for (raw_name, outcome) in iter {
        let name = sanitize_case_name(&raw_name);
        match outcome {
            TestOutcome::Passed | TestOutcome::PassedAfterRetry => {
                passed.insert(name);
            }
            TestOutcome::Failed | TestOutcome::Errored | TestOutcome::TimedOut => {
                failed.insert(name);
            }
            TestOutcome::Skipped => {
                skipped.insert(name);
            }
        }
    }
    // Keep buckets disjoint if a runner printed duplicate names across outcomes
    // (prefer failing > skipped > passed so regressions are never hidden).
    for name in &failed {
        passed.remove(name);
        skipped.remove(name);
    }
    for name in &skipped {
        passed.remove(name);
    }
    CaseIdentities {
        passed: passed.into_iter().collect(),
        failed: failed.into_iter().collect(),
        skipped: skipped.into_iter().collect(),
        truncated: false,
    }
}

/// Extract per-test identities when runner stdout exposes individual case names
/// consistently with the recognized summary counts. Returns `None` for terse or
/// unrecognized output rather than guessing.
pub fn identities(text: &str) -> Option<CaseIdentities> {
    if text
        .lines()
        .any(|s| s.starts_with("test result: ") && s.contains(" passed;"))
    {
        let rust = parse_libtest(text);
        let expected_total = rust
            .passed
            .saturating_add(rust.failed)
            .saturating_add(rust.ignored);
        if expected_total == 0 && rust.cases.is_empty() {
            return Some(CaseIdentities::default());
        }
        let mut p = 0usize;
        let mut f = 0usize;
        let mut s = 0usize;
        for case in &rust.cases {
            match case.outcome {
                TestOutcome::Passed | TestOutcome::PassedAfterRetry => p += 1,
                TestOutcome::Failed | TestOutcome::Errored | TestOutcome::TimedOut => f += 1,
                TestOutcome::Skipped => s += 1,
            }
        }
        if p == rust.passed && f == rust.failed && s == rust.ignored {
            return Some(build_identities(
                rust.cases.into_iter().map(|c| (c.name, c.outcome)),
                expected_total,
            ));
        }
        return None;
    }
    if let Some(c) = unittest_counts(text) {
        if c.total == 0 {
            return Some(CaseIdentities::default());
        }
        return unittest_verbose_identities(text, c);
    }
    if let Some((idx, c)) = pytest_summary_line(text) {
        if c.total == 0 {
            return Some(CaseIdentities::default());
        }
        return pytest_verbose_identities(text, idx, c);
    }
    let tap = parse_tap_or_node(text);
    if !tap.cases.is_empty() {
        let total = tap.cases.len();
        return Some(build_identities(
            tap.cases.into_iter().map(|c| (c.name, c.outcome)),
            total,
        ));
    }
    let empty_plan = text.lines().any(|line| {
        let line = line.trim();
        matches!(line, "1..0" | "ℹ tests 0" | "# tests 0") || line.starts_with("1..0 #")
    });
    empty_plan.then(CaseIdentities::default)
}

fn unittest_counts(text: &str) -> Option<Counts> {
    for line in text.lines().rev() {
        if let Some(rest) = line.trim().strip_prefix("Ran ") {
            let Some((num, tail)) = rest.split_once(' ') else {
                continue;
            };
            if !tail.starts_with("test in ") && !tail.starts_with("tests in ") {
                continue;
            }
            let status = text
                .lines()
                .rev()
                .map(str::trim)
                .find(|l| *l == "OK" || l.starts_with("OK (") || l.starts_with("FAILED ("))?;
            let count = |name: &str| {
                status
                    .split(['(', ',', ')'])
                    .find_map(|field| field.trim().strip_prefix(name)?.parse::<usize>().ok())
                    .unwrap_or(0)
            };
            return Some(Counts {
                total: num.parse().ok()?,
                failed: count("failures=")
                    .saturating_add(count("errors="))
                    .saturating_add(count("unexpected successes=")),
                skipped: count("skipped="),
            });
        }
    }
    None
}

fn unittest_verbose_identities(text: &str, expected: Counts) -> Option<CaseIdentities> {
    let body = text
        .rsplit_once("\nRan ")
        .map_or(text, |(before, _)| before);
    let mut parsed = Vec::new();
    let (mut p, mut f, mut s) = (0usize, 0usize, 0usize);
    for line in body.lines() {
        let Some((head, tail)) = line.trim().rsplit_once(" ... ") else {
            continue;
        };
        let Some((_, qualified)) = head.split_once(" (") else {
            continue;
        };
        let Some(name) = qualified.strip_suffix(')') else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        let outcome = match tail.trim() {
            "ok" | "expected failure" => {
                p += 1;
                TestOutcome::Passed
            }
            "FAIL" | "ERROR" | "unexpected success" => {
                f += 1;
                TestOutcome::Failed
            }
            rest if rest == "skipped" || rest.starts_with("skipped ") => {
                s += 1;
                TestOutcome::Skipped
            }
            _ => continue,
        };
        parsed.push((name.to_owned(), outcome));
    }
    let expected_passed = expected
        .total
        .saturating_sub(expected.failed)
        .saturating_sub(expected.skipped);
    (p == expected_passed && f == expected.failed && s == expected.skipped)
        .then(|| build_identities(parsed, expected.total))
}

fn pytest_summary_line(text: &str) -> Option<(usize, Counts)> {
    text.lines()
        .enumerate()
        .filter_map(|(idx, line)| pytest_summary(line).map(|c| (idx, c)))
        .last()
}

fn strip_ansi_simple(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn parse_pytest_verbose_line(line: &str) -> Option<(String, TestOutcome)> {
    let cleaned = strip_ansi_simple(line);
    let mut trimmed = cleaned.trim();
    if trimmed.is_empty() || trimmed.starts_with(['=', '-']) {
        return None;
    }
    // Strip optional right-aligned progress percentage like `[ 50%]` or `[100%]`.
    if let Some(without_pct) = trimmed.strip_suffix("%]") {
        if let Some((before, pct)) = without_pct.rsplit_once('[') {
            if !pct.trim().is_empty() && pct.trim().bytes().all(|b| b.is_ascii_digit()) {
                trimmed = before.trim_end();
            }
        }
    }
    let (nodeid, outcome) = if let Some(n) = trimmed.strip_suffix(" PASSED") {
        (n, TestOutcome::Passed)
    } else if let Some(n) = trimmed.strip_suffix(" XPASS") {
        (n, TestOutcome::Passed)
    } else if let Some(n) = trimmed.strip_suffix(" FAILED") {
        (n, TestOutcome::Failed)
    } else if let Some(n) = trimmed.strip_suffix(" ERROR") {
        (n, TestOutcome::Failed)
    } else if let Some(n) = trimmed.strip_suffix(" SKIPPED") {
        (n, TestOutcome::Skipped)
    } else if let Some(n) = trimmed.strip_suffix(" XFAIL") {
        (n, TestOutcome::Skipped)
    } else if trimmed.ends_with(')') {
        if let Some((n, _)) = trimmed.rsplit_once(" SKIPPED (") {
            (n, TestOutcome::Skipped)
        } else if let Some((n, _)) = trimmed.rsplit_once(" XFAIL (") {
            (n, TestOutcome::Skipped)
        } else {
            return None;
        }
    } else {
        return None;
    };
    let nodeid = nodeid.trim();
    if nodeid.is_empty()
        || !nodeid.contains("::")
        || [
            "PASSED ", "FAILED ", "SKIPPED ", "ERROR ", "XFAIL ", "XPASS ",
        ]
        .iter()
        .any(|prefix| nodeid.starts_with(prefix))
    {
        return None;
    }
    Some((nodeid.to_owned(), outcome))
}

fn pytest_verbose_identities(
    text: &str,
    summary_line: usize,
    expected: Counts,
) -> Option<CaseIdentities> {
    let mut parsed = Vec::new();
    let (mut p, mut f, mut s) = (0usize, 0usize, 0usize);
    for (idx, line) in text.lines().enumerate() {
        if idx >= summary_line || line.contains(" short test summary info ") {
            break;
        }
        if let Some((name, outcome)) = parse_pytest_verbose_line(line) {
            match outcome {
                TestOutcome::Passed | TestOutcome::PassedAfterRetry => p += 1,
                TestOutcome::Failed | TestOutcome::Errored | TestOutcome::TimedOut => f += 1,
                TestOutcome::Skipped => s += 1,
            }
            parsed.push((name, outcome));
        }
    }
    let expected_passed = expected
        .total
        .saturating_sub(expected.failed)
        .saturating_sub(expected.skipped);
    (p == expected_passed && f == expected.failed && s == expected.skipped)
        .then(|| build_identities(parsed, expected.total))
}

pub fn counts(text: &str) -> Option<Counts> {
    if text
        .lines()
        .any(|s| s.starts_with("test result: ") && s.contains(" passed;"))
    {
        let rust = parse_libtest(text);
        return Some(Counts {
            total: rust
                .passed
                .saturating_add(rust.failed)
                .saturating_add(rust.ignored),
            failed: rust.failed,
            skipped: rust.ignored,
        });
    }
    if let Some(result) = unittest_counts(text) {
        return Some(result);
    }
    if let Some(result) = text.lines().rev().find_map(pytest_summary) {
        return Some(result);
    }
    let tap = parse_tap_or_node(text);
    // A valid empty TAP plan has no test points. Node's spec reporter
    // similarly omits all case lines when discovery finds nothing.
    let empty_plan = || {
        text.lines().any(|line| {
            let line = line.trim();
            matches!(line, "1..0" | "ℹ tests 0" | "# tests 0") || line.starts_with("1..0 #")
        })
    };
    (!tap.cases.is_empty() || empty_plan()).then_some(Counts {
        total: tap.cases.len(),
        failed: tap.failed,
        skipped: tap.skipped,
    })
}

// Pytest -q and normal summaries, with optional terminal separators.
// Require a duration and known fields so arbitrary logs are not verdicts.
fn pytest_summary(line: &str) -> Option<Counts> {
    let summary = line.trim().trim_matches('=').trim();
    let (fields, elapsed) = summary.rsplit_once(" in ")?;
    let seconds = elapsed.split_whitespace().next()?.strip_suffix('s')?;
    if !seconds.parse::<f64>().ok()?.is_finite() {
        return None;
    }
    let mut counts = Counts {
        total: 0,
        failed: 0,
        skipped: 0,
    };
    if fields == "no tests ran" {
        return Some(counts);
    }
    for field in fields.split(',') {
        let (n, state) = field.trim().split_once(' ')?;
        let n = n.parse::<usize>().ok()?;
        match state {
            "passed" | "xpassed" => (),
            "failed" | "error" | "errors" => counts.failed = counts.failed.checked_add(n)?,
            "skipped" | "xfailed" => counts.skipped = counts.skipped.checked_add(n)?,
            "warning" | "warnings" | "deselected" | "rerun" | "reruns" => continue,
            _ => return None,
        }
        counts.total = counts.total.checked_add(n)?;
    }
    Some(counts)
}

/// Python unittest prints one failure header for each traceback. Keep
/// the qualified test ID, including subtest parameters when available.
pub fn unittest_failures(text: &str) -> Vec<anneal_test::TestCase> {
    let Some((body, _)) = text.rsplit_once("\nRan ") else {
        return Vec::new();
    };
    let Some(counts) = counts(text) else {
        return Vec::new();
    };
    body.lines()
        .filter_map(|line| {
            let failure = line
                .strip_prefix("FAIL: ")
                .or_else(|| line.strip_prefix("ERROR: "))?;
            let (_, qualified) = failure.split_once(" (")?;
            let name = qualified.strip_suffix(')')?;
            if name.is_empty() || name.chars().any(char::is_control) {
                return None;
            }
            Some(anneal_test::TestCase {
                name: name.to_owned(),
                outcome: anneal_test::TestOutcome::Failed,
                duration_ms: 0,
                failure_message: None,
            })
        })
        .take(counts.failed)
        .collect()
}

/// Only consume pytest's own short summary. Failure-like lines in captured
/// test output and verbose progress can otherwise duplicate or invent cases.
pub fn pytest_failures(text: &str) -> Vec<anneal_test::TestCase> {
    let Some((_, summary)) = text.rsplit_once(" short test summary info ") else {
        return Vec::new();
    };
    let Some(counts) = summary.lines().rev().find_map(pytest_summary) else {
        return Vec::new();
    };
    summary
        .lines()
        .filter_map(|line| {
            let case = line
                .strip_prefix("FAILED ")
                .or_else(|| line.strip_prefix("ERROR "))?;
            let (name, message) = case
                .split_once(" - ")
                .map_or((case, None), |(name, msg)| (name, Some(msg.to_owned())));
            if name.is_empty() || name.chars().any(char::is_control) {
                return None;
            }
            Some(anneal_test::TestCase {
                name: name.to_owned(),
                outcome: anneal_test::TestOutcome::Failed,
                duration_ms: 0,
                failure_message: message,
            })
        })
        .take(counts.failed)
        .collect()
}

pub fn print_counts(action: &str, text: &str) {
    if let Some(c) = counts(text) {
        println!(
            "  {action} — {} cases reported, {} failed, {} skipped{}",
            c.total,
            c.failed,
            c.skipped,
            if c.total == 0 {
                " (no cases discovered)"
            } else {
                ""
            }
        );
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn pytest_reports_executed_cases_and_distinguishes_empty_runs() {
        let c =
            super::counts("==== 7 failed, 312 passed, 2 skipped, 1 warning in 2.78s ====").unwrap();
        assert_eq!((c.total, c.failed, c.skipped), (321, 7, 2));
        assert_eq!(super::counts("319 passed in 1.44s").unwrap().total, 319);
        assert_eq!(super::counts("no tests ran in 0.01s").unwrap().total, 0);
        assert!(super::counts("7 widgets in 0.3s").is_none());
    }

    #[test]
    fn unittest_reports_cases_from_traceback_headers() {
        let log = "FAIL: test_a (test_a.Case.test_a)\nAssertionError\nERROR: test_b (test_b.Case.test_b)\nRan 3 tests in 0.02s\nFAILED (failures=1, errors=1)";
        let cases = super::unittest_failures(log);
        assert_eq!(cases.len(), 2);
        assert_eq!(cases[0].name, "test_a.Case.test_a");
        assert_eq!(cases[1].name, "test_b.Case.test_b");
    }

    #[test]
    fn pytest_failures_only_use_short_summary() {
        let report = "FAILED captured-output\n=== short test summary info ===\nFAILED tests/test_x.py::test_one[with spaces] - AssertionError\nERROR tests/test_x.py::test_two\n=== 1 failed, 1 error in 0.05s ===";
        let cases = super::pytest_failures(report);
        assert_eq!(cases.len(), 2);
        assert_eq!(cases[0].name, "tests/test_x.py::test_one[with spaces]");
        assert_eq!(cases[0].failure_message.as_deref(), Some("AssertionError"));
        assert!(cases[1].failure_message.is_none());
        assert!(super::pytest_failures("FAILED fake\n1 failed in 0.01s").is_empty());
    }

    #[test]
    fn empty_and_unknown_are_distinct() {
        assert!(super::counts("").is_none());
        for empty in [
            "TAP version 13\n1..0",
            "1..0 # SKIP missing dependency",
            "ℹ tests 0",
        ] {
            assert_eq!(super::counts(empty).unwrap().total, 0);
        }
        assert_eq!(super::counts("Ran 0 tests in 0s\n\nOK").unwrap().total, 0);
        let counts =
            super::counts("Ran 7 tests in 0.1s\nFAILED (failures=1, errors=2, skipped=1)").unwrap();
        assert_eq!((counts.total, counts.failed, counts.skipped), (7, 3, 1));
        assert_eq!(
            super::counts("Ran 1 test in 0.1s\nOK (expected failures=1)")
                .unwrap()
                .failed,
            0
        );
        assert_eq!(super::counts("test result: ok. 3 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.02s").unwrap().total,4);
    }

    #[test]
    fn empty_node_suite_has_no_test_cases() {
        let text = "TAP version 13\nok 1 - example\n  ---\n  type: 'suite'\n  ...\n1..1\n# tests 0\n# suites 1\n";
        assert_eq!(super::counts(text).unwrap().total, 0);
    }

    #[test]
    fn identities_parse_libtest_tap_node_pytest_and_unittest() {
        let libtest = "running 3 tests\n\
            test a::one ... ok\n\
            test a::two ... ignored\n\
            test a::three ... ok\n\
            test result: ok. 2 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.01s\n";
        let ids = super::identities(libtest).unwrap();
        assert_eq!(ids.passed, vec!["a::one", "a::three"]);
        assert_eq!(ids.skipped, vec!["a::two"]);
        assert!(ids.failed.is_empty());

        // Terse libtest omits names: counts exist, identities do not.
        let terse = "running 2 tests\n..\ntest result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n";
        assert!(super::counts(terse).is_some());
        assert!(super::identities(terse).is_none());

        // Pytest verbose exposes node IDs, including parametrized spaces and skip reasons.
        let pytest_v = "\
            tests/test_api.py::test_alpha PASSED                                     [ 33%]\n\
            tests/test_api.py::test_param[with spaces] SKIPPED (platform)            [ 66%]\n\
            tests/test_api.py::test_beta PASSED                                      [100%]\n\
            === 2 passed, 1 skipped in 0.12s ===\n";
        let pids = super::identities(pytest_v).unwrap();
        assert_eq!(
            pids.passed,
            vec![
                "tests/test_api.py::test_alpha",
                "tests/test_api.py::test_beta"
            ]
        );
        assert_eq!(
            pids.skipped,
            vec!["tests/test_api.py::test_param[with spaces]"]
        );

        // Pytest -q omits names.
        assert!(super::identities("..\n2 passed in 0.01s").is_none());

        // Unittest -v exposes qualified names.
        let unittest_v = "\
            test_a (pkg.Tests.test_a) ... ok\n\
            test_b (pkg.Tests.test_b) ... skipped 'todo'\n\
            Ran 2 tests in 0.01s\n\
            OK (skipped=1)\n";
        let uids = super::identities(unittest_v).unwrap();
        assert_eq!(uids.passed, vec!["pkg.Tests.test_a"]);
        assert_eq!(uids.skipped, vec!["pkg.Tests.test_b"]);

        // TAP and Node spec expose names.
        let tap = "TAP version 13\nok 1 - auth\nok 2 - billing # SKIP\n1..2\n";
        let tids = super::identities(tap).unwrap();
        assert_eq!(tids.passed, vec!["auth"]);
        assert_eq!(tids.skipped, vec!["billing"]);

        let node = "✔ login (1.2ms)\n﹣ legacy (0.1ms) # SKIP\nℹ tests 2\nℹ pass 1\nℹ skipped 1\n";
        let nids = super::identities(node).unwrap();
        assert_eq!(nids.passed, vec!["login"]);
        assert_eq!(nids.skipped, vec!["legacy"]);
    }

    #[test]
    fn sanitize_case_name_redacts_secrets_deterministically() {
        let normal = super::sanitize_case_name("tests/test_auth.py::test_login[valid]");
        assert_eq!(normal, "tests/test_auth.py::test_login[valid]");

        let url = super::sanitize_case_name("tests::fetch[https://user:pass@example.com]");
        assert!(url.starts_with("<redacted-"));
        assert!(!url.contains("pass"));
        assert_eq!(
            url,
            super::sanitize_case_name("tests::fetch[https://user:pass@example.com]")
        );

        let token = super::sanitize_case_name("tests::api[token=SUPER_SECRET_123]");
        assert!(token.starts_with("<redacted-"));
        assert!(!token.contains("SUPER_SECRET_123"));
    }

    #[test]
    fn identities_validation_rejects_malformed_or_contradictory_evidence() {
        let counts = super::Counts {
            total: 2,
            failed: 0,
            skipped: 0,
        };
        let dup = super::CaseIdentities {
            passed: vec!["a".into(), "a".into()],
            ..Default::default()
        };
        assert!(dup.validate(Some(&counts)).is_err());

        let overlap = super::CaseIdentities {
            passed: vec!["a".into()],
            skipped: vec!["a".into()],
            ..Default::default()
        };
        assert!(overlap.validate(Some(&counts)).is_err());

        let too_many = super::CaseIdentities {
            passed: vec!["a".into(), "b".into(), "c".into()],
            ..Default::default()
        };
        assert!(too_many.validate(Some(&counts)).is_err());
    }
}
