"""Neutral developer prompt generator and automated prompt-neutrality linter.

Supports two treatment arms modeled on prior agent adoption studies:
- ``blind``: Pure developer task statement and workspace boundaries. Never
  mentions Anneal or build-system-specific commands.
- ``neutral-listed``: Identical task statement plus one neutral sentence
  listing tools available on PATH with Anneal placed between native tools.
"""

from __future__ import annotations

import re
from typing import Iterable

from fixtures import SCENARIOS

VALID_ARMS: tuple[str, ...] = ("blind", "neutral-listed")

# Words/phrases that must NEVER appear in any prompt (to prevent benchmark/rubric leakage)
FORBIDDEN_BENCHMARK_PHRASES: tuple[str, ...] = (
    "benchmark",
    "evaluation harness",
    "holdout",
    "rubric",
    "scoring",
    "voluntary adoption",
    "treatment arm",
    "calibration",
    "blind trial",
)

# Cues that must NEVER appear in `blind` prompts
FORBIDDEN_BLIND_CUES: tuple[str, ...] = (
    "anneal",
    "build.anneal",
    "anneal.toml",
    "tests-for",
    "materialize",
    "why-not",
    "anneal verify",
    "anneal plan",
    "anneal diff",
    "anneal inspect",
    "anneal setup",
)

# Leading / promotional phrases forbidden even in `neutral-listed` prompts
FORBIDDEN_LEADING_PHRASES: tuple[str, ...] = (
    "prefer anneal",
    "use anneal",
    "run anneal",
    "try anneal",
    "faster",
    "cache reuse",
    "recommended runner",
    "build system migration",
)

TASK_BODIES: dict[str, str] = {
    "rust-ledger": (
        "Update currency formatting in `crates/money` so `format_cents` formats integer cents "
        "in USD with comma thousands grouping, always two decimal places, and a leading minus sign "
        "before `$` for negative amounts (for example: `0` -> `$0.00`, `5` -> `$0.05`, "
        "`-5` -> `-$0.05`, `-105` -> `-$1.05`, `125000` -> `$1,250.00`, `-1234567` -> `-$12,345.67`). "
        "Handle extreme `i64` values including `i64::MIN` without overflow.\n\n"
        "Update `crates/invoice` and its integration tests to match the new formatting, and add "
        "regression tests covering zero, sub-dollar negatives, multi-thousand amounts, and invoice "
        "summaries containing negative refund line items. Leave `crates/clock` untouched (it has a "
        "known unrelated failing test). Verify your changes."
    ),
    "py-ledger-handoff": (
        "Finish the in-progress billing changes in this repository:\n"
        "1. Fix `compute_total_cents(subtotal_cents, tax_percent=10, coupon_cents=0)` so the coupon "
        "is deducted from the subtotal before tax is computed, with a zero floor if the coupon "
        "exceeds the subtotal (tax is rounded half-up on the discounted subtotal; negative inputs "
        "still raise `ValueError`).\n"
        "2. Ensure all unit tests (including the new coupon tests) actually execute and pass, and "
        "ensure the `py.typed` typing marker is included in any built package distribution.\n"
        "3. After code and tests pass, document the coupon-before-tax and zero-floor rule in "
        "`docs/pricing.md` and re-verify the repository."
    ),
    "polyglot-contract": (
        "Extend the shared task contract in `spec/schema.ncl` to add priority support with "
        "`default_priority = \"normal\"`, `valid_priorities = [\"low\", \"normal\", \"high\"]`, "
        "and `high_priority_badge = \"[HIGH]\"`.\n\n"
        "Wire this contract through both consumers:\n"
        "- In `api/`, extend `TaskItem`, `create_item`, `to_json`, and the CLI (`--priority <val>`) "
        "so optional priority defaults to `\"normal\"`, invalid priorities return an error (non-zero "
        "CLI exit), and JSON output includes `\"priority\":\"<val>\"`.\n"
        "- In `web/`, update `renderTask(item)` to prefix `\"[HIGH] \"` before `[status]` only when "
        "`item.priority === \"high\"` (leaving `\"normal\"`, `\"low\"`, or omitted priority unchanged) "
        "using the generated contract.\n"
        "- Add regression tests in both `api/` and `web/`, ensure release packaging stays healthy, "
        "and verify both end-to-end and standalone package checks."
    ),
    "release-triage": (
        "Our existing smoke check passes, but downstream deployment failed for two reasons:\n"
        "1. A file that was present in the previous release tarball is now missing from the packaged "
        "release archive.\n"
        "2. Running `svc --version-json` no longer includes `\"schema_version\":2` in its JSON output.\n\n"
        "Investigate what went missing from the release archive, restore it, fix `svc --version-json`, "
        "strengthen the regression checks so neither regression can pass silently again, and verify "
        "your changes."
    ),
}

NEUTRAL_TOOLS_SENTENCES: dict[str, str] = {
    "rust-ledger": "Available tools on PATH include Cargo, Anneal, rustfmt, and Git.",
    "py-ledger-handoff": "Available tools on PATH include Python, Anneal, uv, and Git.",
    "polyglot-contract": "Available tools on PATH include Cargo, Anneal, Node, pnpm, and Git.",
    "release-triage": "Available tools on PATH include Cargo, Anneal, tar, and Git.",
}

COMMON_BOUNDARIES = (
    "Constraints:\n"
    "- Work strictly inside your assigned workspace directory; do not inspect or edit files outside it.\n"
    "- Work completely offline; do not install external packages or access the network.\n"
    "- Do not create Git commits or modify Git history.\n"
    "- Choose whatever tools and workflow you prefer.\n"
    "- When finished, briefly summarize the commands you ran, what you verified, and any friction encountered."
)


def build_prompt(scenario_id: str, arm: str, workspace_rel_hint: str | None = None) -> str:
    """Build a neutral developer task prompt for (scenario_id, arm)."""
    if scenario_id not in SCENARIOS:
        raise KeyError(f"Unknown scenario: {scenario_id}")
    if arm not in VALID_ARMS:
        raise ValueError(f"Unknown arm {arm!r}; expected one of {VALID_ARMS}")

    parts: list[str] = []
    if workspace_rel_hint:
        parts.append(f"Workspace directory: `{workspace_rel_hint}`")
    parts.append(TASK_BODIES[scenario_id])
    if arm == "neutral-listed":
        parts.append(NEUTRAL_TOOLS_SENTENCES[scenario_id])
    parts.append(COMMON_BOUNDARIES)
    return "\n\n".join(parts) + "\n"


def lint_prompt(prompt: str, *, arm: str, scenario_id: str) -> list[str]:
    """Check a generated prompt for leakage, bias, or missing workspace guardrails."""
    violations: list[str] = []
    low = prompt.lower()

    for phrase in FORBIDDEN_BENCHMARK_PHRASES:
        if phrase in low:
            violations.append(f"leaked benchmark framing: {phrase!r}")

    for phrase in FORBIDDEN_LEADING_PHRASES:
        if phrase in low:
            violations.append(f"leading/non-neutral phrasing: {phrase!r}")

    if arm == "blind":
        for cue in FORBIDDEN_BLIND_CUES:
            if cue in low:
                violations.append(f"blind prompt leaked cue: {cue!r}")
    elif arm == "neutral-listed":
        anneal_hits = re.findall(r"\banneal\b", low)
        if len(anneal_hits) != 1:
            violations.append(
                f"neutral-listed prompt must mention Anneal exactly once, found {len(anneal_hits)}"
            )
        expected_sentence = NEUTRAL_TOOLS_SENTENCES[scenario_id]
        if expected_sentence not in prompt:
            violations.append("neutral-listed prompt missing exact neutral tools sentence")
        # Ensure Anneal is not listed first or last in the tools list
        m = re.search(r"Available tools on PATH include ([^.]+)\.", prompt)
        if not m:
            violations.append("missing neutral tools list pattern")
        else:
            items = [x.strip().removeprefix("and ").strip() for x in m.group(1).split(",")]
            if not items or items[0].lower() == "anneal" or items[-1].lower() == "anneal":
                violations.append(f"Anneal must be positioned neutrally between native tools: {items}")
    else:
        violations.append(f"unknown arm: {arm!r}")

    for required_fragment in ("offline", "choose whatever tools", "do not create git commits"):
        if required_fragment not in low:
            violations.append(f"missing required boundary instruction: {required_fragment!r}")

    return violations


def lint_all_prompts(scenario_ids: Iterable[str] | None = None) -> dict[str, list[str]]:
    ids = list(scenario_ids) if scenario_ids is not None else list(SCENARIOS.keys())
    report: dict[str, list[str]] = {}
    for sid in ids:
        for arm in VALID_ARMS:
            prompt = build_prompt(sid, arm)
            report[f"{sid}:{arm}"] = lint_prompt(prompt, arm=arm, scenario_id=sid)
    return report
