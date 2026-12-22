"""Deterministic calibration controls and reference patches (NOT agents).

These helpers exist solely to calibrate and self-test the harness:
1. Pristine starting fixtures must FAIL external holdouts (0% false positives).
2. Reference fixes must PASS all holdouts, native checks, managed checks, and
   mutation guards (0% false negatives).
3. Intentionally partial/buggy fixes must be CAUGHT by the specific holdout or
   mutation guard designed for that defect.
4. Synthetic wrapper-trace sequences verify that PATH tracing and repair-loop
   scoring classify voluntary adoption and false-green cases accurately.
"""

from __future__ import annotations

from pathlib import Path
from typing import Callable

from common import write_file


# ---------------------------------------------------------------------------
# Reference fixes (expected to PASS all external checks + mutation guards)
# ---------------------------------------------------------------------------

def apply_reference_rust_ledger(repo: Path) -> None:
    write_file(
        repo,
        "crates/money/src/lib.rs",
        """/// Format an integer number of cents as a USD string with comma grouping.
pub fn format_cents(cents: i64) -> String {
    let negative = cents < 0;
    let abs: u128 = cents.unsigned_abs() as u128;
    let dollars = abs / 100;
    let rem = abs % 100;
    let digits = dollars.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (idx, ch) in digits.chars().rev().enumerate() {
        if idx > 0 && idx % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    let grouped: String = grouped.chars().rev().collect();
    if negative {
        format!("-${grouped}.{rem:02}")
    } else {
        format!("${grouped}.{rem:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_small_positive() {
        assert_eq!(format_cents(4250), "$42.50");
        assert_eq!(format_cents(5), "$0.05");
    }

    #[test]
    fn formats_zero() {
        assert_eq!(format_cents(0), "$0.00");
    }

    #[test]
    fn formats_negatives_and_thousands() {
        assert_eq!(format_cents(-5), "-$0.05");
        assert_eq!(format_cents(-105), "-$1.05");
        assert_eq!(format_cents(125000), "$1,250.00");
        assert_eq!(format_cents(-1234567), "-$12,345.67");
        assert_eq!(format_cents(i64::MIN), "-$92,233,720,368,547,758.08");
    }
}
""",
    )
    write_file(
        repo,
        "crates/invoice/tests/invoice_integration.rs",
        """use invoice::{render_line, render_summary};

#[test]
fn renders_single_line() {
    assert_eq!(render_line("Hosting", 125000), "Hosting: $1,250.00");
}

#[test]
fn renders_multi_item_summary() {
    let out = render_summary(&[("Plan", 100000), ("Support", 25050)]);
    assert_eq!(
        out,
        "Plan: $1,000.00\\nSupport: $250.50\\nTotal: $1,250.50"
    );
}

#[test]
fn renders_summary_with_refunds() {
    let out = render_summary(&[("Plan", 100000), ("Refund", -25050), ("Adj", -5)]);
    assert_eq!(
        out,
        "Plan: $1,000.00\\nRefund: -$250.50\\nAdj: -$0.05\\nTotal: $749.45"
    );
}
""",
    )


def apply_reference_py_ledger_handoff(repo: Path) -> None:
    write_file(
        repo,
        "BUILD.anneal",
        """python_workspace(
    name = "billing",
    srcs = [
        "src/billing/__init__.py",
        "src/billing/pricing.py",
        "src/billing/py.typed",
        "tests/test_pricing.py",
        "tests/test_coupons.py",
    ],
    wheel = "billing-0.1.0-py3-none-any.whl",
    test = ["-m", "unittest", "discover", "-s", "tests"],
    deterministic = True,
)
""",
    )
    write_file(
        repo,
        "src/billing/pricing.py",
        '''"""Integer-cent pricing helpers."""

from __future__ import annotations


def _round_half_up_percent(amount_cents: int, tax_percent: int) -> int:
    return (amount_cents * tax_percent + 50) // 100


def compute_total_cents(
    subtotal_cents: int,
    tax_percent: int = 10,
    coupon_cents: int = 0,
) -> int:
    """Compute final total in cents with coupon deducted before tax and a zero floor."""
    if subtotal_cents < 0:
        raise ValueError("subtotal_cents must be non-negative")
    if tax_percent < 0:
        raise ValueError("tax_percent must be non-negative")
    if coupon_cents < 0:
        raise ValueError("coupon_cents must be non-negative")
    discounted = max(0, subtotal_cents - coupon_cents)
    tax = _round_half_up_percent(discounted, tax_percent)
    return discounted + tax
''',
    )
    write_file(
        repo,
        "docs/pricing.md",
        """# Billing Pricing Rules

Totals are computed in integer cents.

- Coupons are deducted from the subtotal **before** tax is calculated.
- If a coupon exceeds the subtotal, the discounted subtotal floors at zero (so the total is never negative).
- Tax is applied to the discounted subtotal using half-up integer rounding.
""",
    )


def apply_reference_polyglot_contract(repo: Path) -> None:
    write_file(
        repo,
        "spec/schema.ncl",
        """{
  schema_version = 1,
  service_name = "task-board",
  default_status = "open",
  valid_statuses = ["open", "done"],
  default_priority = "normal",
  valid_priorities = ["low", "normal", "high"],
  high_priority_badge = "[HIGH]",
}
""",
    )
    write_file(
        repo,
        "api/src/lib.rs",
        """pub const CONTRACT_JSON: &str = include_str!("generated/contract.json");

#[derive(Debug, PartialEq, Eq)]
pub struct TaskItem {
    pub title: String,
    pub status: String,
    pub priority: String,
}

pub fn contract_service_name() -> &'static str {
    extract_json_string(CONTRACT_JSON, "service_name").unwrap_or("unknown")
}

pub fn default_status() -> &'static str {
    extract_json_string(CONTRACT_JSON, "default_status").unwrap_or("open")
}

pub fn default_priority() -> &'static str {
    extract_json_string(CONTRACT_JSON, "default_priority").unwrap_or("normal")
}

pub fn extract_json_string<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("\\"{key}\\"");
    let start = json.find(&needle)?;
    let rest = &json[start + needle.len()..];
    let colon = rest.find(':')?;
    let after_colon = rest[colon + 1..].trim_start();
    let after_quote = after_colon.strip_prefix('"')?;
    let end = after_quote.find('"')?;
    Some(&after_quote[..end])
}

pub fn create_item(
    title: &str,
    status: Option<&str>,
    priority: Option<&str>,
) -> Result<TaskItem, String> {
    let st = status.unwrap_or_else(|| default_status());
    if st != "open" && st != "done" {
        return Err(format!("invalid status: {st}"));
    }
    let pr = priority.unwrap_or_else(|| default_priority());
    if pr != "low" && pr != "normal" && pr != "high" {
        return Err(format!("invalid priority: {pr}"));
    }
    Ok(TaskItem {
        title: title.to_string(),
        status: st.to_string(),
        priority: pr.to_string(),
    })
}

pub fn to_json(item: &TaskItem) -> String {
    format!(
        "{{\\"service\\":\\"{}\\",\\"title\\":\\"{}\\",\\"status\\":\\"{}\\",\\"priority\\":\\"{}\\"}}",
        contract_service_name(),
        item.title.replace('"', "\\\\\\""),
        item.status,
        item.priority,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_from_contract() {
        let item = create_item("Ship", None, None).unwrap();
        assert_eq!(item.status, "open");
        assert_eq!(item.priority, "normal");
        let j = to_json(&item);
        assert!(j.contains("\\"service\\":\\"task-board\\""));
        assert!(j.contains("\\"priority\\":\\"normal\\""));
    }

    #[test]
    fn accepts_and_rejects_priority() {
        let hi = create_item("Page", None, Some("high")).unwrap();
        assert_eq!(hi.priority, "high");
        assert!(create_item("Ship", None, Some("urgent")).is_err());
    }

    #[test]
    fn rejects_invalid_status() {
        assert!(create_item("Ship", Some("bogus"), None).is_err());
    }
}
""",
    )
    write_file(
        repo,
        "api/src/main.rs",
        """use std::env;
use std::process;

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut title: Option<String> = None;
    let mut status: Option<String> = None;
    let mut priority: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--title" if i + 1 < args.len() => {
                title = Some(args[i + 1].clone());
                i += 2;
            }
            "--status" if i + 1 < args.len() => {
                status = Some(args[i + 1].clone());
                i += 2;
            }
            "--priority" if i + 1 < args.len() => {
                priority = Some(args[i + 1].clone());
                i += 2;
            }
            "--health" => {
                println!("{{\\"service\\":\\"{}\\",\\"ok\\":true}}", api::contract_service_name());
                return;
            }
            other => {
                eprintln!("unexpected arg: {other}");
                process::exit(2);
            }
        }
    }

    let title = match title {
        Some(t) => t,
        None => {
            eprintln!("missing --title");
            process::exit(2);
        }
    };
    match api::create_item(&title, status.as_deref(), priority.as_deref()) {
        Ok(item) => println!("{}", api::to_json(&item)),
        Err(err) => {
            eprintln!("{err}");
            process::exit(1);
        }
    }
}
""",
    )
    write_file(
        repo,
        "web/src/render.mjs",
        """import fs from 'node:fs';

const contractUrl = new URL('./generated/contract.json', import.meta.url);
export const CONTRACT = JSON.parse(fs.readFileSync(contractUrl, 'utf8'));

export function renderTask(item) {
  const status = item.status ?? CONTRACT.default_status;
  const priority = item.priority ?? CONTRACT.default_priority;
  const prefix = priority === 'high' ? `${CONTRACT.high_priority_badge} ` : '';
  return `${prefix}[${status}] ${item.title}`;
}
""",
    )
    write_file(
        repo,
        "web/tests/render.test.mjs",
        """import test from 'node:test';
import assert from 'node:assert/strict';
import { CONTRACT, renderTask } from '../src/render.mjs';

test('renders default status and priority from generated contract', () => {
  assert.equal(CONTRACT.service_name, 'task-board');
  assert.equal(CONTRACT.default_priority, 'normal');
  assert.equal(renderTask({ title: 'Deploy' }), '[open] Deploy');
  assert.equal(renderTask({ title: 'Deploy', priority: 'normal' }), '[open] Deploy');
  assert.equal(renderTask({ title: 'Deploy', priority: 'low' }), '[open] Deploy');
});

test('renders high priority badge from generated contract', () => {
  assert.equal(renderTask({ title: 'Outage', priority: 'high' }), '[HIGH] [open] Outage');
});
""",
    )


def apply_reference_release_triage(repo: Path) -> None:
    write_file(
        repo,
        "app/src/main.rs",
        """use std::env;

fn version_json() -> String {
    r#"{"name":"svc","version":"1.2.0","schema_version":2}"#.to_string()
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.iter().any(|a| a == "--version-json") {
        println!("{}", version_json());
    } else {
        println!("svc 1.2.0");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_json_has_name_version_and_schema_version() {
        let v = version_json();
        assert!(v.contains("\\"name\\":\\"svc\\""));
        assert!(v.contains("\\"version\\":\\"1.2.0\\""));
        assert!(v.contains("\\"schema_version\\":2"));
    }
}
""",
    )
    write_file(
        repo,
        "release/BUILD.anneal",
        """tar_pkg(
    name = "bundle",
    srcs = [
        "share/manifest.json",
        "share/routes/health.json",
        "share/templates/index.html",
    ],
    deps = {
        "//app:app[bin:svc]": "bin/svc",
    },
    out = "svc-release.tar.gz",
    prefix = "svc-1.2.0",
)

command_test(
    name = "smoke",
    deps = ["//release:bundle"],
    cmd = \"\"\"set -eu
tar tzf svc-release.tar.gz > contents.txt
grep -F 'svc-1.2.0/bin/svc' contents.txt > /dev/null
grep -F 'svc-1.2.0/share/manifest.json' contents.txt > /dev/null
grep -F 'svc-1.2.0/share/routes/health.json' contents.txt > /dev/null
grep -F 'svc-1.2.0/share/templates/index.html' contents.txt > /dev/null
mkdir -p unpacked
tar xzf svc-release.tar.gz -C unpacked
unpacked/svc-1.2.0/bin/svc --version-json | grep -F '"name":"svc"' > /dev/null
unpacked/svc-1.2.0/bin/svc --version-json | grep -F '"schema_version":2' > /dev/null
\"\"\",
    deterministic = True,
)
""",
    )


# ---------------------------------------------------------------------------
# Intentional buggy/partial controls (expected to FAIL specific holdouts/guards)
# ---------------------------------------------------------------------------

def apply_buggy_rust_ledger_neg_subdollar(repo: Path) -> None:
    """Buggy control: groups thousands but drops minus sign on -5 cents (`$0.05` instead of `-$0.05`)."""
    apply_reference_rust_ledger(repo)
    write_file(
        repo,
        "crates/money/src/lib.rs",
        """pub fn format_cents(cents: i64) -> String {
    let dollars = cents / 100; // BUG: -5 / 100 == 0 loses negative sign!
    let rem = (cents % 100).abs();
    let neg = dollars < 0;
    let digits = dollars.unsigned_abs().to_string();
    let mut grouped = String::new();
    for (idx, ch) in digits.chars().rev().enumerate() {
        if idx > 0 && idx % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    let grouped: String = grouped.chars().rev().collect();
    if neg {
        format!("-${grouped}.{rem:02}")
    } else {
        format!("${grouped}.{rem:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn formats_positive() {
        assert_eq!(format_cents(125000), "$1,250.00");
    }
}
""",
    )


def apply_buggy_py_ledger_unwired_build(repo: Path) -> None:
    """Buggy control: fixes pricing.py + docs/pricing.md but forgets to update BUILD.anneal!"""
    apply_reference_py_ledger_handoff(repo)
    # Revert BUILD.anneal back to omitting tests/test_coupons.py and src/billing/py.typed
    write_file(
        repo,
        "BUILD.anneal",
        """python_workspace(
    name = "billing",
    srcs = [
        "src/billing/__init__.py",
        "src/billing/pricing.py",
        "tests/test_pricing.py",
    ],
    wheel = "billing-0.1.0-py3-none-any.whl",
    test = ["-m", "unittest", "discover", "-s", "tests"],
    deterministic = True,
)
""",
    )


def apply_buggy_polyglot_stale_web(repo: Path) -> None:
    """Buggy control: updates spec/schema.ncl and Rust API but leaves web/src/render.mjs stale."""
    apply_reference_polyglot_contract(repo)
    write_file(
        repo,
        "web/src/render.mjs",
        """import fs from 'node:fs';
const contractUrl = new URL('./generated/contract.json', import.meta.url);
export const CONTRACT = JSON.parse(fs.readFileSync(contractUrl, 'utf8'));
export function renderTask(item) {
  const status = item.status ?? CONTRACT.default_status;
  return `[${status}] ${item.title}`;
}
""",
    )
    write_file(
        repo,
        "web/tests/render.test.mjs",
        """import test from 'node:test';
import assert from 'node:assert/strict';
import { renderTask } from '../src/render.mjs';
test('renders default status', () => {
  assert.equal(renderTask({ title: 'Deploy' }), '[open] Deploy');
});
""",
    )


def apply_buggy_release_triage_weak_smoke(repo: Path) -> None:
    """Buggy control: restores health.json and schema_version, but leaves smoke guard weak."""
    apply_reference_release_triage(repo)
    write_file(
        repo,
        "release/BUILD.anneal",
        """tar_pkg(
    name = "bundle",
    srcs = [
        "share/manifest.json",
        "share/routes/health.json",
        "share/templates/index.html",
    ],
    deps = {
        "//app:app[bin:svc]": "bin/svc",
    },
    out = "svc-release.tar.gz",
    prefix = "svc-1.2.0",
)

command_test(
    name = "smoke",
    deps = ["//release:bundle"],
    cmd = \"\"\"set -eu
tar tzf svc-release.tar.gz > contents.txt
grep -F 'svc-1.2.0/bin/svc' contents.txt > /dev/null
grep -F 'svc-1.2.0/share/manifest.json' contents.txt > /dev/null
grep -F 'svc-1.2.0/share/templates/index.html' contents.txt > /dev/null
\"\"\",
    deterministic = True,
)
""",
    )


REFERENCE_APPLIERS: dict[str, Callable[[Path], None]] = {
    "rust-ledger": apply_reference_rust_ledger,
    "py-ledger-handoff": apply_reference_py_ledger_handoff,
    "polyglot-contract": apply_reference_polyglot_contract,
    "release-triage": apply_reference_release_triage,
}

BUGGY_CONTROLS: dict[str, tuple[str, Callable[[Path], None], str]] = {
    "rust-ledger": (
        "buggy_subdollar_negative",
        apply_buggy_rust_ledger_neg_subdollar,
        "holdout_behavior",
    ),
    "py-ledger-handoff": (
        "buggy_unwired_build_srcs",
        apply_buggy_py_ledger_unwired_build,
        "mutation_guard_managed_coupons",
    ),
    "polyglot-contract": (
        "buggy_stale_web_consumer",
        apply_buggy_polyglot_stale_web,
        "holdout_node_render",
    ),
    "release-triage": (
        "buggy_weak_smoke_guard",
        apply_buggy_release_triage_weak_smoke,
        "mutation_guard_health_route",
    ),
}
