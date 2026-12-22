//! Translation from TAP v13/v14 and Node's built-in `node --test` spec reporter
//! into structured [`TestCase`] results.
//!
//! Covers JS/TS and shell test runners (Node `node --test` default spec reporter,
//! `node --test --test-reporter=tap`, `tape`, `bats`, `prove`, etc.) without
//! requiring external dependencies.

use std::collections::BTreeMap;

use crate::{TestCase, TestOutcome};

/// Parsed TAP or `node --test` spec output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TapReport {
    pub cases: Vec<TestCase>,
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub duration_ms: u64,
    pub runner_exit: Option<i32>,
}

/// Parse TAP v13/v14 if TAP test points are present; otherwise fall back to
/// Node's built-in `node --test` spec reporter output.
pub fn parse_tap_or_node(output: &str) -> TapReport {
    let cleaned = strip_ansi(output);
    let tap = parse_tap(&cleaned);
    if !tap.cases.is_empty() {
        return tap;
    }
    let spec = parse_node_spec(&cleaned);
    if !spec.cases.is_empty() {
        return spec;
    }
    // Neither matched any cases; return whichever captured runner_exit/duration.
    if tap.runner_exit.is_some() {
        tap
    } else {
        spec
    }
}

/// Parse TAP v13/v14 output (including indented subtests and YAML diagnostic blocks).
pub fn parse_tap(output: &str) -> TapReport {
    let cleaned = strip_ansi(output);
    let lines: Vec<&str> = cleaned.lines().collect();

    struct RawCase {
        indent: usize,
        case: TestCase,
        subtests_failed: bool,
    }

    let mut raw_cases: Vec<RawCase> = Vec::new();
    let mut total_duration_ms: Option<u64> = None;
    let mut runner_exit = None;

    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();

        if let Some(code) = trimmed.strip_prefix("ANNEAL_TEST_EXIT=") {
            runner_exit = code.trim().parse().ok();
            i += 1;
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("# duration_ms ") {
            if let Ok(ms) = rest.trim().parse::<f64>() {
                total_duration_ms = Some(ms.round().max(0.0) as u64);
            }
            i += 1;
            continue;
        }

        if let Some((indent, mut case)) = parse_tap_point(line) {
            let mut subtests_failed = false;
            let mut suite = false;
            // Check for an immediately following indented YAML diagnostic block (`---` ... `...`).
            if i + 1 < lines.len() {
                let next_indent = leading_spaces(lines[i + 1]);
                if next_indent > indent && lines[i + 1].trim() == "---" {
                    let yaml_indent = next_indent;
                    i += 2;
                    let mut yaml_lines = Vec::new();
                    while i < lines.len() {
                        let yl = lines[i];
                        if leading_spaces(yl) == yaml_indent && yl.trim() == "..." {
                            break;
                        }
                        let dedented = yl.get(yaml_indent..).unwrap_or(yl.trim_start());
                        // Node emits a TAP point for each describe() as well
                        // as each test. Only the direct YAML key is metadata.
                        if matches!(
                            dedented.trim_end(),
                            "type: 'suite'" | "type: \"suite\"" | "type: suite"
                        ) {
                            suite = true;
                        }
                        if let Some(dur) = dedented.strip_prefix("duration_ms:") {
                            if let Ok(ms) = dur.trim().parse::<f64>() {
                                case.duration_ms = ms.round().max(0.0) as u64;
                            }
                        }
                        if dedented.trim() == "failureType: 'subtestsFailed'"
                            || dedented.trim() == "failureType: \"subtestsFailed\""
                            || dedented.trim() == "failureType: subtestsFailed"
                        {
                            subtests_failed = true;
                        }
                        yaml_lines.push(dedented);
                        i += 1;
                    }
                    if case.outcome == TestOutcome::Failed {
                        let msg = yaml_lines.join("\n").trim().to_owned();
                        if !msg.is_empty() {
                            case.failure_message = Some(msg);
                        }
                    }
                }
            }
            if !suite {
                raw_cases.push(RawCase {
                    indent,
                    case,
                    subtests_failed,
                });
            }
        }
        i += 1;
    }

    // If nested subtests exist, drop synthetic parent wrapper failures whose sole
    // failureType is `subtestsFailed` so leaf failures are not double-counted.
    let has_nested = raw_cases.iter().any(|c| c.indent > 0);
    let cases: Vec<TestCase> = raw_cases
        .into_iter()
        .filter(|c| !(has_nested && c.indent == 0 && c.subtests_failed))
        .map(|c| c.case)
        .collect();

    summarize(cases, total_duration_ms, runner_exit)
}

/// Parse Node's built-in `node --test` spec reporter output (`✔`, `✖`, `﹣`).
pub fn parse_node_spec(output: &str) -> TapReport {
    let cleaned = strip_ansi(output);
    let lines: Vec<&str> = cleaned.lines().collect();

    let mut cases: Vec<TestCase> = Vec::new();
    let mut failure_details: BTreeMap<String, String> = BTreeMap::new();
    let mut total_duration_ms: Option<u64> = None;
    let mut runner_exit = None;
    let mut in_failing_section = false;

    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();

        if let Some(code) = trimmed.strip_prefix("ANNEAL_TEST_EXIT=") {
            runner_exit = code.trim().parse().ok();
            i += 1;
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("ℹ duration_ms ") {
            if let Ok(ms) = rest.trim().parse::<f64>() {
                total_duration_ms = Some(ms.round().max(0.0) as u64);
            }
            i += 1;
            continue;
        }
        if trimmed == "✖ failing tests:"
            || trimmed == "✗ failing tests:"
            || trimmed == "× failing tests:"
            || trimmed == "failing tests:"
        {
            in_failing_section = true;
            i += 1;
            continue;
        }

        if in_failing_section {
            if let Some((name, TestOutcome::Failed, _dur)) = parse_node_spec_line(trimmed) {
                i += 1;
                let mut detail = Vec::new();
                while i < lines.len() {
                    let dl = lines[i];
                    let dt = dl.trim();
                    if dt.starts_with("ANNEAL_TEST_EXIT=")
                        || dt.starts_with("test at ")
                        || parse_node_spec_line(dt).is_some()
                    {
                        break;
                    }
                    if dl.starts_with("  ") || dt.is_empty() {
                        detail.push(dl.strip_prefix("  ").unwrap_or(dl));
                        i += 1;
                    } else {
                        break;
                    }
                }
                let msg = detail.join("\n").trim().to_owned();
                if !msg.is_empty() {
                    failure_details.insert(name, msg);
                }
                continue;
            }
            i += 1;
            continue;
        }

        if let Some((name, outcome, duration_ms)) = parse_node_spec_line(trimmed) {
            cases.push(TestCase {
                name,
                outcome,
                duration_ms,
                failure_message: None,
            });
        }
        i += 1;
    }

    for case in &mut cases {
        if case.outcome == TestOutcome::Failed {
            if let Some(msg) = failure_details.get(&case.name) {
                case.failure_message = Some(msg.clone());
            }
        }
    }

    summarize(cases, total_duration_ms, runner_exit)
}

fn summarize(
    cases: Vec<TestCase>,
    total_duration_ms: Option<u64>,
    runner_exit: Option<i32>,
) -> TapReport {
    let mut passed = 0;
    let mut failed = 0;
    let mut skipped = 0;
    let mut summed_ms = 0;
    for case in &cases {
        match case.outcome {
            TestOutcome::Passed | TestOutcome::PassedAfterRetry => passed += 1,
            TestOutcome::Failed | TestOutcome::Errored | TestOutcome::TimedOut => failed += 1,
            TestOutcome::Skipped => skipped += 1,
        }
        summed_ms += case.duration_ms;
    }
    TapReport {
        cases,
        passed,
        failed,
        skipped,
        duration_ms: total_duration_ms.unwrap_or(summed_ms),
        runner_exit,
    }
}

fn leading_spaces(s: &str) -> usize {
    s.bytes().take_while(|b| *b == b' ').count()
}

/// Parse one TAP test point (`ok ...` / `not ok ...`).
fn parse_tap_point(line: &str) -> Option<(usize, TestCase)> {
    let indent = leading_spaces(line);
    let trimmed = &line[indent..];
    let (passed, rest) = if let Some(r) = trimmed.strip_prefix("not ok") {
        if !r.is_empty() && !r.starts_with(char::is_whitespace) {
            return None;
        }
        (false, r.trim_start())
    } else {
        let r = trimmed.strip_prefix("ok")?;
        if !r.is_empty() && !r.starts_with(char::is_whitespace) {
            return None;
        }
        (true, r.trim_start())
    };

    // Strip optional test number (`1`, `2`, ...).
    let (num_str, after_num) = match rest.split_once(char::is_whitespace) {
        Some((tok, rem)) if !tok.is_empty() && tok.chars().all(|c| c.is_ascii_digit()) => {
            (Some(tok), rem.trim_start())
        }
        None if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) => (Some(rest), ""),
        _ => (None, rest),
    };

    // Split optional `# SKIP` / `# TODO` directive.
    let (desc_raw, directive) = match after_num.find('#') {
        Some(idx) => (&after_num[..idx], Some(after_num[idx + 1..].trim())),
        None => (after_num, None),
    };

    let desc = desc_raw.trim().strip_prefix('-').unwrap_or(desc_raw).trim();
    let name = if !desc.is_empty() {
        desc.to_owned()
    } else if let Some(num) = num_str {
        format!("test {num}")
    } else {
        "unnamed test".to_owned()
    };

    let is_skip_or_todo = directive.is_some_and(|d| {
        let upper = d.to_ascii_uppercase();
        upper == "SKIP"
            || upper.starts_with("SKIP ")
            || upper.starts_with("SKIP:")
            || upper == "TODO"
            || upper.starts_with("TODO ")
            || upper.starts_with("TODO:")
    });

    let outcome = if is_skip_or_todo {
        TestOutcome::Skipped
    } else if passed {
        TestOutcome::Passed
    } else {
        TestOutcome::Failed
    };

    Some((
        indent,
        TestCase {
            name,
            outcome,
            duration_ms: 0,
            failure_message: None,
        },
    ))
}

/// Parse one Node spec reporter line (`✔ name (0.5ms)`, `✖ name (1.2ms)`, `﹣ name (0.1ms) # SKIP`).
fn parse_node_spec_line(trimmed: &str) -> Option<(String, TestOutcome, u64)> {
    let (outcome, rest) = if let Some(r) = trimmed
        .strip_prefix("✔ ")
        .or_else(|| trimmed.strip_prefix("✓ "))
    {
        (TestOutcome::Passed, r)
    } else if let Some(r) = trimmed
        .strip_prefix("✖ ")
        .or_else(|| trimmed.strip_prefix("✗ "))
        .or_else(|| trimmed.strip_prefix("× "))
    {
        (TestOutcome::Failed, r)
    } else {
        let r = trimmed
            .strip_prefix("﹣ ")
            .or_else(|| trimmed.strip_prefix("− "))?;
        (TestOutcome::Skipped, r)
    };

    let without_directive = rest.split(" # ").next().unwrap_or(rest).trim();
    if without_directive.is_empty() || without_directive.ends_with(':') {
        return None;
    }

    let (name, duration_ms) = strip_trailing_duration_ms(without_directive);
    if name.is_empty() {
        return None;
    }
    Some((name.to_owned(), outcome, duration_ms))
}

fn strip_trailing_duration_ms(s: &str) -> (&str, u64) {
    if let Some(open) = s.rfind(" (") {
        if let Some(inner) = s[open + 2..].strip_suffix("ms)") {
            if let Ok(ms) = inner.parse::<f64>() {
                return (s[..open].trim_end(), ms.round().max(0.0) as u64);
            }
        }
    }
    (s, 0)
}

/// Strip ANSI CSI escape sequences (`\x1b[...m` etc.) from terminal output.
fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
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

#[cfg(test)]
mod tests {
    use super::*;

    const NODE_TAP_SAMPLE: &str = "\
TAP version 13
# Subtest: passes
ok 1 - passes
  ---
  duration_ms: 0.46175
  type: 'test'
  ...
# Subtest: fails
not ok 2 - fails
  ---
  duration_ms: 1.529667
  type: 'test'
  failureType: 'testCodeFailure'
  error: |-
    Expected values to be strictly equal:
    1 !== 2
  ...
# Subtest: skips
ok 3 - skips # SKIP
  ---
  duration_ms: 0.0665
  type: 'test'
  ...
1..3
# tests 3
# pass 1
# fail 1
# skipped 1
# duration_ms 75.6
ANNEAL_TEST_EXIT=1
";

    const NODE_SPEC_SAMPLE: &str = "\
\x1b[32m✔ passes (0.642958ms)\x1b[0m
\x1b[31m✖ fails (1.822583ms)\x1b[0m
﹣ skips (0.084917ms) # SKIP
ℹ tests 3
ℹ pass 1
ℹ fail 1
ℹ skipped 1
ℹ duration_ms 83.843375

✖ failing tests:

test at packages/app/test.mjs:4:1
✖ fails (1.822583ms)
  AssertionError [ERR_ASSERTION]: Expected values to be strictly equal:
  1 !== 2
      at TestContext.<anonymous> (file:///packages/app/test.mjs:4:28)
ANNEAL_TEST_EXIT=1
";

    #[test]
    fn parses_node_tap_with_yaml_diagnostics_and_skips() {
        let r = parse_tap_or_node(NODE_TAP_SAMPLE);
        assert_eq!((r.passed, r.failed, r.skipped), (1, 1, 1));
        assert_eq!(r.duration_ms, 76);
        assert_eq!(r.runner_exit, Some(1));
        assert_eq!(r.cases.len(), 3);
        assert_eq!(r.cases[0].name, "passes");
        assert_eq!(r.cases[0].outcome, TestOutcome::Passed);
        assert_eq!(r.cases[1].name, "fails");
        assert_eq!(r.cases[1].outcome, TestOutcome::Failed);
        assert_eq!(r.cases[1].duration_ms, 2);
        let msg = r.cases[1].failure_message.as_ref().unwrap();
        assert!(msg.contains("1 !== 2"), "got: {msg:?}");
        assert_eq!(r.cases[2].name, "skips");
        assert_eq!(r.cases[2].outcome, TestOutcome::Skipped);
    }

    #[test]
    fn parses_node_spec_reporter_with_ansi_and_failure_details() {
        let r = parse_tap_or_node(NODE_SPEC_SAMPLE);
        assert_eq!((r.passed, r.failed, r.skipped), (1, 1, 1));
        assert_eq!(r.duration_ms, 84);
        assert_eq!(r.runner_exit, Some(1));
        assert_eq!(r.cases.len(), 3);
        assert_eq!(r.cases[0].name, "passes");
        assert_eq!(r.cases[0].outcome, TestOutcome::Passed);
        assert_eq!(r.cases[1].name, "fails");
        assert_eq!(r.cases[1].outcome, TestOutcome::Failed);
        assert_eq!(r.cases[1].duration_ms, 2);
        let msg = r.cases[1].failure_message.as_ref().unwrap();
        assert!(msg.contains("AssertionError"), "got: {msg:?}");
        assert!(msg.contains("1 !== 2"), "got: {msg:?}");
        assert_eq!(r.cases[2].name, "skips");
        assert_eq!(r.cases[2].outcome, TestOutcome::Skipped);
    }

    #[test]
    fn node_suite_points_do_not_inflate_passes_or_failures() {
        let report = parse_tap_or_node(
            r#"TAP version 13
        ok 1 - first
          ---
          type: 'test'
          ...
    ok 1 - passing group
      ---
      type: 'suite'
      ...
    not ok 2 - broken
      ---
      type: 'test'
      error: |-
        type: 'suite'
      ...
not ok 1 - outer group
  ---
  type: 'suite'
  failureType: 'subtestsFailed'
  ...
1..1
# tests 2
# suites 2
# pass 1
# fail 1
"#,
        );
        assert_eq!((report.passed, report.failed), (1, 1));
        assert_eq!(report.cases[0].name, "first");
        assert_eq!(report.cases[1].name, "broken");
    }

    #[test]
    fn nested_tap_subtests_drop_redundant_parent_wrapper_failure() {
        let nested = "\
TAP version 13
    # Subtest: inner ok
    ok 1 - inner ok
    # Subtest: inner bad
    not ok 2 - inner bad
      ---
      error: 'boom'
      ...
    1..2
not ok 1 - outer suite
  ---
  failureType: 'subtestsFailed'
  ...
1..1
";
        let r = parse_tap(nested);
        assert_eq!((r.passed, r.failed), (1, 1));
        assert_eq!(r.cases.len(), 2);
        assert_eq!(r.cases[1].name, "inner bad");
        assert!(r.cases[1]
            .failure_message
            .as_deref()
            .unwrap()
            .contains("boom"));
    }
}
