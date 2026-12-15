//! Only report case counts recognized in the runner output. A successful
//! process alone is not evidence that any cases were discovered.
use anneal_test::{parse_libtest, parse_tap_or_node};
use serde::Serialize;

#[derive(Clone, Copy, Serialize)]
pub struct Counts {
    pub total: usize,
    pub failed: usize,
    pub skipped: usize,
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
    let tap = parse_tap_or_node(text);
    (!tap.cases.is_empty()).then_some(Counts {
        total: tap.cases.len(),
        failed: tap.failed,
        skipped: tap.skipped,
    })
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
    fn empty_and_unknown_are_distinct() {
        assert!(super::counts("").is_none());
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
}
