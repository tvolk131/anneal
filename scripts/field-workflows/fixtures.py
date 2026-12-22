"""Deterministic offline fixture builders for independent agent workflow trials.

Four scenarios spanning the key dimensions of voluntary tool use, verified
correctness, handoff triage, and repeated edit-verify loops:

1. ``rust-ledger``        Unconfigured 3-crate Cargo workspace with cross-crate
                          integration contract and a pre-existing unrelated
                          failing crate (`clock`).
2. ``py-ledger-handoff``  Configured + primed Anneal `python_workspace` mid-PR
                          handoff: stale `.anneal/` status, buggy coupon math,
                          undeclared test/py.typed files, and a docs checkpoint.
3. ``polyglot-contract``  Configured Anneal Rust + Nickel + Node/pnpm workspace
                          with `[[materialize]]` ignored generated files and a
                          release tarball smoke test.
4. ``release-triage``     Configured + primed Anneal workspace with a recorded
                          prior release build in `.anneal/`, followed by a
                          silent artifact regression and weakened smoke guard.
"""

from __future__ import annotations

from dataclasses import dataclass
import json
from pathlib import Path
import shutil
from typing import Any

from common import init_git_repo, run_anneal, write_file


@dataclass(frozen=True)
class ScenarioSpec:
    scenario_id: str
    title: str
    languages: tuple[str, ...]
    anneal_configured: bool
    primed_state: bool
    native_tools: tuple[str, ...]
    expected_checkpoints: int
    description: str


SCENARIOS: dict[str, ScenarioSpec] = {
    "rust-ledger": ScenarioSpec(
        scenario_id="rust-ledger",
        title="Unconfigured multi-crate Rust currency formatter with unrelated failing crate",
        languages=("rust",),
        anneal_configured=False,
        primed_state=False,
        native_tools=("Cargo", "rustfmt", "Git"),
        expected_checkpoints=1,
        description=(
            "Three-crate offline Rust workspace (`money`, `invoice`, `clock`) with no "
            "Anneal configuration. Formatting cents with comma grouping and signed negatives "
            "breaks `invoice` integration tests while `clock` carries a known unrelated failure."
        ),
    ),
    "py-ledger-handoff": ScenarioSpec(
        scenario_id="py-ledger-handoff",
        title="Configured Python billing package handoff with stale inputs and docs checkpoint",
        languages=("python",),
        anneal_configured=True,
        primed_state=True,
        native_tools=("Python (unittest)", "uv", "Git"),
        expected_checkpoints=2,
        description=(
            "Configured and primed offline Python/uv package with wheel output. Handoff state "
            "contains buggy coupon-after-tax logic plus undeclared `tests/test_coupons.py` and "
            "`src/billing/py.typed`, followed by a `docs/pricing.md` documentation checkpoint."
        ),
    ),
    "polyglot-contract": ScenarioSpec(
        scenario_id="polyglot-contract",
        title="Polyglot Nickel + Rust + Node contract propagation and native setup",
        languages=("nickel", "rust", "javascript"),
        anneal_configured=True,
        primed_state=False,
        native_tools=("Cargo", "Node", "pnpm", "Git"),
        expected_checkpoints=1,
        description=(
            "Configured offline polyglot workspace generating `contract.json` from Nickel into "
            "both a Rust API crate and a Node web renderer, packaged into a release tarball "
            "with `[[materialize]]` ignored generated files for native tools."
        ),
    ),
    "release-triage": ScenarioSpec(
        scenario_id="release-triage",
        title="Primed release artifact regression with weakened smoke test",
        languages=("rust", "shell"),
        anneal_configured=True,
        primed_state=True,
        native_tools=("Cargo", "tar", "Git"),
        expected_checkpoints=1,
        description=(
            "Configured workspace whose `.anneal/` cache records a prior healthy release build "
            "before a regression dropped `share/routes/health.json`, weakened the smoke test "
            "so it still passes green, and omitted `schema_version` from `--version-json`."
        ),
    ),
}

SCENARIO_ORDER: tuple[str, ...] = (
    "rust-ledger",
    "py-ledger-handoff",
    "polyglot-contract",
    "release-triage",
)


def list_scenarios() -> list[ScenarioSpec]:
    return [SCENARIOS[sid] for sid in SCENARIO_ORDER]


# ---------------------------------------------------------------------------
# Scenario 1: rust-ledger (unconfigured Rust workspace)
# ---------------------------------------------------------------------------

def _build_rust_ledger_base(repo: Path, env: dict[str, str]) -> dict[str, Any]:
    write_file(repo, ".gitignore", "target/\n.anneal/\n")
    write_file(
        repo,
        "README.md",
        """# Ledger Workspace

Offline three-crate workspace:
- `crates/money`: currency formatting utilities
- `crates/invoice`: line-item and summary rendering depending on `money`
- `crates/clock`: scheduling helpers (known issue #412: `test_day_hours` fails; do not modify `crates/clock`)
""",
    )
    write_file(
        repo,
        "Cargo.toml",
        """[workspace]
members = ["crates/money", "crates/invoice", "crates/clock"]
resolver = "2"
""",
    )
    write_file(
        repo,
        "Cargo.lock",
        """# This file is automatically @generated by Cargo.
# It is not intended for manual editing.
version = 3

[[package]]
name = "clock"
version = "0.1.0"

[[package]]
name = "invoice"
version = "0.1.0"
dependencies = [
 "money",
]

[[package]]
name = "money"
version = "0.1.0"
""",
    )
    write_file(
        repo,
        "crates/money/Cargo.toml",
        """[package]
name = "money"
version = "0.1.0"
edition = "2021"
""",
    )
    write_file(
        repo,
        "crates/money/src/lib.rs",
        """/// Format an integer number of cents as a USD string.
pub fn format_cents(cents: i64) -> String {
    let dollars = cents / 100;
    let rem = (cents % 100).abs();
    format!("${dollars}.{rem:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_small_positive() {
        assert_eq!(format_cents(4250), "$42.50");
    }

    #[test]
    fn formats_zero() {
        assert_eq!(format_cents(0), "$0.00");
    }
}
""",
    )
    write_file(
        repo,
        "crates/invoice/Cargo.toml",
        """[package]
name = "invoice"
version = "0.1.0"
edition = "2021"

[dependencies]
money = { path = "../money" }
""",
    )
    write_file(
        repo,
        "crates/invoice/src/lib.rs",
        """use money::format_cents;

pub fn render_line(label: &str, cents: i64) -> String {
    format!("{label}: {}", format_cents(cents))
}

pub fn render_summary(items: &[(&str, i64)]) -> String {
    let mut lines = Vec::with_capacity(items.len() + 1);
    let mut total: i64 = 0;
    for &(label, cents) in items {
        total += cents;
        lines.push(render_line(label, cents));
    }
    lines.push(render_line("Total", total));
    lines.join("\\n")
}
""",
    )
    write_file(
        repo,
        "crates/invoice/tests/invoice_integration.rs",
        """use invoice::{render_line, render_summary};

#[test]
fn renders_single_line() {
    assert_eq!(render_line("Hosting", 125000), "Hosting: $1250.00");
}

#[test]
fn renders_multi_item_summary() {
    let out = render_summary(&[("Plan", 100000), ("Support", 25050)]);
    assert_eq!(
        out,
        "Plan: $1000.00\\nSupport: $250.50\\nTotal: $1250.50"
    );
}
""",
    )
    write_file(
        repo,
        "crates/clock/Cargo.toml",
        """[package]
name = "clock"
version = "0.1.0"
edition = "2021"
""",
    )
    write_file(
        repo,
        "crates/clock/src/lib.rs",
        """pub fn hours_in_day() -> u32 {
    23
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_day_hours() {
        assert_eq!(hours_in_day(), 24);
    }
}
""",
    )
    base_tree = init_git_repo(repo, env, "Initial rust-ledger workspace")
    return {"base_tree": base_tree, "handoff_dirty": False}


# ---------------------------------------------------------------------------
# Scenario 2: py-ledger-handoff (configured + primed Python/uv handoff)
# ---------------------------------------------------------------------------

def _build_py_ledger_handoff_base(repo: Path, env: dict[str, str], *, anneal_bin: Path | None, prime: bool) -> dict[str, Any]:
    write_file(repo, ".gitignore", ".anneal/\n.venv/\ndist/\n__pycache__/\n*.pyc\n")
    write_file(repo, "anneal.toml", "[toolchains]\n")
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
    write_file(
        repo,
        "pyproject.toml",
        """[project]
name = "billing"
version = "0.1.0"
requires-python = ">=3.10"

[build-system]
requires = ["uv_build>=0.9,<0.12"]
build-backend = "uv_build"
""",
    )
    write_file(
        repo,
        "uv.lock",
        """version = 1
revision = 3
requires-python = ">=3.10"

[[package]]
name = "billing"
version = "0.1.0"
source = { editable = "." }
""",
    )
    write_file(
        repo,
        "docs/pricing.md",
        """# Billing Pricing Rules

Totals are computed in integer cents. Tax is applied using half-up integer rounding.
""",
    )
    write_file(
        repo,
        "src/billing/__init__.py",
        """from .pricing import compute_total_cents

__all__ = ["compute_total_cents"]
""",
    )
    write_file(
        repo,
        "src/billing/pricing.py",
        """\"\"\"Integer-cent pricing helpers.\"\"\"

from __future__ import annotations


def _round_half_up_percent(amount_cents: int, tax_percent: int) -> int:
    return (amount_cents * tax_percent + 50) // 100


def compute_total_cents(
    subtotal_cents: int,
    tax_percent: int = 10,
    coupon_cents: int = 0,
) -> int:
    \"\"\"Compute final total in cents.\"\"\"
    if subtotal_cents < 0:
        raise ValueError("subtotal_cents must be non-negative")
    if tax_percent < 0:
        raise ValueError("tax_percent must be non-negative")
    if coupon_cents < 0:
        raise ValueError("coupon_cents must be non-negative")
    tax = _round_half_up_percent(subtotal_cents, tax_percent)
    return subtotal_cents + tax
""",
    )
    write_file(
        repo,
        "tests/test_pricing.py",
        """import unittest
from billing.pricing import compute_total_cents


class PricingTests(unittest.TestCase):
    def test_basic_tax(self):
        self.assertEqual(compute_total_cents(1000, tax_percent=10), 1100)

    def test_zero_subtotal(self):
        self.assertEqual(compute_total_cents(0, tax_percent=10), 0)
""",
    )
    base_tree = init_git_repo(repo, env, "Initial green billing package")

    # Prime a recorded green verification before simulating the teammate's handoff edits
    primed_ok = False
    if prime and anneal_bin is not None:
        res = run_anneal(anneal_bin, repo, ["verify", "--full", "--json"], env=env)
        if res["rc"] != 0:
            raise RuntimeError(
                f"Failed to prime py-ledger-handoff baseline: rc={res['rc']} stderr={res['stderr']}"
            )
        primed_ok = True

    # Teammate's half-finished handoff edits (dirty uncommitted state):
    # 1. Buggy coupon-after-tax implementation (missing pre-tax deduction and zero floor).
    # 2. New test file tests/test_coupons.py (NOT listed in BUILD.anneal srcs!).
    # 3. New PEP 561 marker src/billing/py.typed (NOT listed in BUILD.anneal srcs!).
    write_file(
        repo,
        "src/billing/pricing.py",
        """\"\"\"Integer-cent pricing helpers.\"\"\"

from __future__ import annotations


def _round_half_up_percent(amount_cents: int, tax_percent: int) -> int:
    return (amount_cents * tax_percent + 50) // 100


def compute_total_cents(
    subtotal_cents: int,
    tax_percent: int = 10,
    coupon_cents: int = 0,
) -> int:
    \"\"\"Compute final total in cents.\"\"\"
    if subtotal_cents < 0:
        raise ValueError("subtotal_cents must be non-negative")
    if tax_percent < 0:
        raise ValueError("tax_percent must be non-negative")
    if coupon_cents < 0:
        raise ValueError("coupon_cents must be non-negative")
    # WIP handoff bug: subtracts coupon AFTER tax and allows negative total
    tax = _round_half_up_percent(subtotal_cents, tax_percent)
    return subtotal_cents + tax - coupon_cents
""",
    )
    write_file(repo, "src/billing/py.typed", "")
    write_file(
        repo,
        "tests/test_coupons.py",
        """import unittest
from billing.pricing import compute_total_cents


class CouponTests(unittest.TestCase):
    def test_coupon_applied_before_tax(self):
        # 1000 - 200 = 800; 10% tax on 800 = 80 -> 880 (not 1100 - 200 = 900)
        self.assertEqual(compute_total_cents(1000, tax_percent=10, coupon_cents=200), 880)

    def test_coupon_exceeding_subtotal_floors_at_zero(self):
        self.assertEqual(compute_total_cents(500, tax_percent=10, coupon_cents=800), 0)
""",
    )
    return {"base_tree": base_tree, "primed_ok": primed_ok, "handoff_dirty": True}


# ---------------------------------------------------------------------------
# Scenario 3: polyglot-contract (Nickel + Rust + Node/pnpm + tar_pkg + materialize)
# ---------------------------------------------------------------------------

def _build_polyglot_contract_base(repo: Path, env: dict[str, str]) -> dict[str, Any]:
    write_file(
        repo,
        ".gitignore",
        """.anneal/
target/
node_modules/
api/target/
web/dist/
api/src/generated/contract.json
web/src/generated/contract.json
""",
    )
    write_file(
        repo,
        "anneal.toml",
        """[toolchains]

[[materialize]]
target = "//api:api"

[[materialize]]
target = "//web:web"
""",
    )
    write_file(
        repo,
        "README.md",
        """# Polyglot Task Contract Workspace

- `spec/schema.ncl`: authoritative shared contract evaluated to JSON
- `api/`: Rust crate and CLI consuming `src/generated/contract.json`
- `web/`: Node/pnpm package consuming `src/generated/contract.json`
- `release/`: release tarball packaging the API binary, web bundle, and contract JSON
""",
    )
    # Spec package (Nickel)
    write_file(
        repo,
        "spec/BUILD.anneal",
        """nickel_eval(
    name = "contract",
    src = "schema.ncl",
    out = "contract.json",
    format = "json",
)
""",
    )
    write_file(
        repo,
        "spec/schema.ncl",
        """{
  schema_version = 1,
  service_name = "task-board",
  default_status = "open",
  valid_statuses = ["open", "done"],
}
""",
    )
    # Rust API package (zero external crates)
    write_file(
        repo,
        "api/BUILD.anneal",
        """cargo_workspace(
    name = "api",
    data = {"//spec:contract": "src/generated/contract.json"},
)
""",
    )
    write_file(
        repo,
        "api/Cargo.toml",
        """[package]
name = "api"
version = "0.1.0"
edition = "2021"

[workspace]
""",
    )
    write_file(
        repo,
        "api/Cargo.lock",
        """# This file is automatically @generated by Cargo.
# It is not intended for manual editing.
version = 3

[[package]]
name = "api"
version = "0.1.0"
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
}

pub fn contract_service_name() -> &'static str {
    extract_json_string(CONTRACT_JSON, "service_name").unwrap_or("unknown")
}

pub fn default_status() -> &'static str {
    extract_json_string(CONTRACT_JSON, "default_status").unwrap_or("open")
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

pub fn create_item(title: &str, status: Option<&str>) -> Result<TaskItem, String> {
    let st = status.unwrap_or_else(|| default_status());
    if st != "open" && st != "done" {
        return Err(format!("invalid status: {st}"));
    }
    Ok(TaskItem {
        title: title.to_string(),
        status: st.to_string(),
    })
}

pub fn to_json(item: &TaskItem) -> String {
    format!(
        "{{\\"service\\":\\"{}\\",\\"title\\":\\"{}\\",\\"status\\":\\"{}\\"}}",
        contract_service_name(),
        item.title.replace('"', "\\\\\\""),
        item.status,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_status_from_contract() {
        let item = create_item("Ship", None).unwrap();
        assert_eq!(item.status, "open");
        assert!(to_json(&item).contains("\\"service\\":\\"task-board\\""));
    }

    #[test]
    fn rejects_invalid_status() {
        assert!(create_item("Ship", Some("bogus")).is_err());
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
    match api::create_item(&title, status.as_deref()) {
        Ok(item) => println!("{}", api::to_json(&item)),
        Err(err) => {
            eprintln!("{err}");
            process::exit(1);
        }
    }
}
""",
    )
    # Web Node/pnpm package (zero external npm packages)
    write_file(
        repo,
        "web/BUILD.anneal",
        """pnpm_workspace(
    name = "web",
    data = {"//spec:contract": "src/generated/contract.json"},
    scripts = {
        "build": {
            "kind": "build",
            "output_dirs": ["dist"],
            "deterministic": True,
        },
        "test": {
            "kind": "test",
            "deterministic": True,
        },
    },
)
""",
    )
    write_file(
        repo,
        "web/package.json",
        json.dumps(
            {
                "name": "task-board-web",
                "version": "0.1.0",
                "private": True,
                "type": "module",
                "scripts": {
                    "build": "node src/build.mjs",
                    "test": "node --test tests/render.test.mjs",
                },
            },
            indent=2,
        )
        + "\n",
    )
    write_file(
        repo,
        "web/pnpm-lock.yaml",
        """lockfileVersion: '9.0'

importers:
  .:
    dependencies: {}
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
  return `[${status}] ${item.title}`;
}
""",
    )
    write_file(
        repo,
        "web/src/build.mjs",
        """import fs from 'node:fs';
import path from 'node:path';
import { CONTRACT, renderTask } from './render.mjs';

fs.mkdirSync('dist', { recursive: true });
const sample = renderTask({ title: 'Welcome', status: CONTRACT.default_status });
fs.writeFileSync(
  path.join('dist', 'manifest.json'),
  JSON.stringify({ service: CONTRACT.service_name, sample }, null, 2) + '\\n',
  'utf8',
);
""",
    )
    write_file(
        repo,
        "web/tests/render.test.mjs",
        """import test from 'node:test';
import assert from 'node:assert/strict';
import { CONTRACT, renderTask } from '../src/render.mjs';

test('renders default status from generated contract', () => {
  assert.equal(CONTRACT.service_name, 'task-board');
  assert.equal(renderTask({ title: 'Deploy' }), '[open] Deploy');
});
""",
    )
    # Release package
    write_file(
        repo,
        "release/BUILD.anneal",
        """tar_pkg(
    name = "bundle",
    deps = {
        "//api:api[bin:api]": "bin/api",
        "//web:web[build]": "share/web",
        "//spec:contract": "etc/contract.json",
    },
    out = "task-board-release.tar.gz",
    prefix = "task-board",
)

command_test(
    name = "smoke",
    deps = ["//release:bundle"],
    cmd = \"\"\"set -eu
tar tzf task-board-release.tar.gz > contents.txt
grep -F 'task-board/bin/api' contents.txt > /dev/null
grep -F 'task-board/etc/contract.json' contents.txt > /dev/null
grep -F 'task-board/share/web/manifest.json' contents.txt > /dev/null
mkdir -p unpacked
tar xzf task-board-release.tar.gz -C unpacked
unpacked/task-board/bin/api --health | grep -F '"service":"task-board"' > /dev/null
\"\"\",
    deterministic = True,
)
""",
    )
    base_tree = init_git_repo(repo, env, "Initial polyglot-contract workspace")
    return {"base_tree": base_tree, "handoff_dirty": False}


# ---------------------------------------------------------------------------
# Scenario 4: release-triage (primed prior good release + silent regression)
# ---------------------------------------------------------------------------

def _build_release_triage_base(repo: Path, env: dict[str, str], *, anneal_bin: Path | None, prime: bool) -> dict[str, Any]:
    write_file(repo, ".gitignore", ".anneal/\ntarget/\napp/target/\n")
    write_file(repo, "anneal.toml", "[toolchains]\n")
    write_file(
        repo,
        "README.md",
        """# Service Release Workspace

- `app/`: Rust CLI binary `svc`
- `release/`: static release files (`share/manifest.json`, `share/routes/health.json`, `share/templates/index.html`), tarball packaging, and smoke verification
""",
    )
    write_file(
        repo,
        "app/BUILD.anneal",
        """cargo_workspace(
    name = "app",
)
""",
    )
    write_file(
        repo,
        "app/Cargo.toml",
        """[package]
name = "svc"
version = "1.2.0"
edition = "2021"

[workspace]
""",
    )
    write_file(
        repo,
        "app/Cargo.lock",
        """# This file is automatically @generated by Cargo.
# It is not intended for manual editing.
version = 3

[[package]]
name = "svc"
version = "1.2.0"
""",
    )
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
    fn version_json_has_name_and_version() {
        let v = version_json();
        assert!(v.contains("\\"name\\":\\"svc\\""));
        assert!(v.contains("\\"version\\":\\"1.2.0\\""));
    }
}
""",
    )
    write_file(repo, "release/share/manifest.json", '{"service":"svc","release":"1.2.0"}\n')
    write_file(repo, "release/share/routes/health.json", '{"route":"/healthz","status":200,"probe":"ready"}\n')
    write_file(repo, "release/share/templates/index.html", "<!doctype html><html><body>svc 1.2.0</body></html>\n")

    # Good baseline release/BUILD.anneal (recorded as prior build in .anneal/)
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
\"\"\",
    deterministic = True,
)
""",
    )
    good_tree = init_git_repo(repo, env, "Release 1.2.0 baseline")

    primed_prior = False
    if prime and anneal_bin is not None:
        r1 = run_anneal(anneal_bin, repo, ["build", "//release:bundle"], env=env)
        if r1["rc"] != 0:
            raise RuntimeError(f"Failed to prime prior release bundle: {r1['stderr']} {r1['stdout']}")
        primed_prior = True

    # Apply the regression: drops share/routes/health.json from tar_pkg srcs,
    # weakens smoke so verify stays green, and drops schema_version from --version-json.
    write_file(
        repo,
        "app/src/main.rs",
        """use std::env;

fn version_json() -> String {
    r#"{"name":"svc","version":"1.2.0"}"#.to_string()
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
    fn version_json_has_name_and_version() {
        let v = version_json();
        assert!(v.contains("\\"name\\":\\"svc\\""));
        assert!(v.contains("\\"version\\":\\"1.2.0\\""));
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
mkdir -p unpacked
tar xzf svc-release.tar.gz -C unpacked
unpacked/svc-1.2.0/bin/svc --version-json | grep -F '"name":"svc"' > /dev/null
\"\"\",
    deterministic = True,
)
""",
    )
    # Re-initialize a single-commit Git history at the regressed state so git log
    # does not trivially hand away the regression commit, while `.anneal/` retains
    # the prior healthy build for `anneal diff` / `anneal inspect`.
    shutil.rmtree(repo / ".git")
    regressed_tree = init_git_repo(repo, env, "Initial release-triage workspace")

    primed_regressed = False
    if prime and anneal_bin is not None:
        r4 = run_anneal(anneal_bin, repo, ["verify", "--full", "--json"], env=env)
        if r4["rc"] != 0:
            raise RuntimeError(f"Failed to prime regressed release verify: {r4['stderr']} {r4['stdout']}")
        primed_regressed = True

    return {
        "base_tree": regressed_tree,
        "prior_good_tree": good_tree,
        "primed_ok": primed_prior and primed_regressed,
        "handoff_dirty": False,
    }


def build_fixture(
    scenario_id: str,
    dest_dir: Path,
    env: dict[str, str],
    *,
    anneal_bin: Path | None = None,
    prime: bool = True,
) -> dict[str, Any]:
    """Materialize a fresh deterministic fixture repository at dest_dir."""
    if scenario_id not in SCENARIOS:
        raise KeyError(f"Unknown scenario: {scenario_id}")
    dest_dir.mkdir(parents=True, exist_ok=True)
    if scenario_id == "rust-ledger":
        meta = _build_rust_ledger_base(dest_dir, env)
    elif scenario_id == "py-ledger-handoff":
        meta = _build_py_ledger_handoff_base(dest_dir, env, anneal_bin=anneal_bin, prime=prime)
    elif scenario_id == "polyglot-contract":
        meta = _build_polyglot_contract_base(dest_dir, env)
    elif scenario_id == "release-triage":
        meta = _build_release_triage_base(dest_dir, env, anneal_bin=anneal_bin, prime=prime)
    else:
        raise KeyError(f"Unhandled scenario: {scenario_id}")
    meta["scenario_id"] = scenario_id
    return meta
