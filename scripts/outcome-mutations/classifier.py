#!/usr/bin/env python3
"""Independent classification engine separating Anneal verify vs native/full oracles.

Taxonomy buckets (mutually exclusive primary `verdict`):
  - `killed`: ordinary `anneal verify` caught the mutation AND an independent second oracle confirmed failure (`oracle_passed is False`).
  - `unconfirmed_kill`: ordinary `anneal verify` caught the mutation cleanly, but no independent second oracle ran (`oracle_passed is None`).
  - `equivalent_or_surviving`: ordinary `anneal verify` passed (no selection miss / cache problem) AND an independent second oracle confirmed pass (`oracle_passed is True`).
  - `unconfirmed_green`: ordinary `anneal verify` passed (no selection miss / cache problem), but no independent second oracle ran (`oracle_passed is None`).
  - `invalid_patch`: patch did not apply cleanly, escaped checkout, or produced a no-op diff.
  - `selection_miss`: ordinary affected `anneal verify` returned green (`ok: true`),
                      while `anneal verify --full` (same store) caught the failure!
  - `cache_problem`: warm `anneal verify` disagreed with a fresh clean-store `anneal verify`
                     (either stale green hit on mutant or stale red hit on repair!).
  - `coverage_false_green`: ordinary `anneal verify` AND `anneal verify --full` AND clean-store verify
                            all returned green (`ok: true`), while the independent native oracle FAILED!
  - `unsupported`: mutation targets a documented unsupported lane (e.g. nightly cargo-fuzz / Docker).
  - `infra_error`: timeout, unexpected crash, invalid JSON, sandbox/toolchain error.
  - `anneal_only_failure`: ordinary `anneal verify` failed while the independent native oracle passed
                           (e.g., stricter typecheck/lint check in Anneal or potential false red).

Repair outcomes (tracked orthogonally on every applied mutant):
  - `passed`: reverting the mutant returned `anneal verify --full` to green (`ok: true, complete: true`).
  - `repair_cache_problem`: warm `anneal verify --full` stayed red after revert while clean-store verify passed!
  - `repair_failed`: both warm and clean-store verify failed after revert.
  - `not_applicable`: patch was not applied (`invalid_patch`) or aborted by `infra_error`.
"""

from __future__ import annotations

from dataclasses import asdict, dataclass
from typing import Any

VALID_VERDICTS = frozenset(
    {
        "killed",
        "unconfirmed_kill",
        "equivalent_or_surviving",
        "unconfirmed_green",
        "invalid_patch",
        "selection_miss",
        "cache_problem",
        "coverage_false_green",
        "unsupported",
        "infra_error",
        "anneal_only_failure",
    }
)

VALID_REPAIR_STATUSES = frozenset(
    {
        "passed",
        "repair_cache_problem",
        "repair_failed",
        "not_applicable",
    }
)

GENUINE_FALSE_GREEN_VERDICTS = frozenset(
    {
        "selection_miss",
        "cache_problem",
        "coverage_false_green",
    }
)


@dataclass(frozen=True)
class VerifyOutcome:
    rc: int
    ok: bool | None
    complete: bool | None
    infra_error: bool
    executed_actions: int
    local_hits: int
    failed_actions: list[str]
    failure_codes: list[str]
    elapsed_s: float
    error_detail: str = ""

    @property
    def is_green(self) -> bool:
        return (not self.infra_error) and self.rc == 0 and self.ok is True and self.complete is True

    @property
    def is_clean_red(self) -> bool:
        return (not self.infra_error) and self.rc != 0 and self.ok is False


@dataclass(frozen=True)
class Classification:
    verdict: str
    kill_kind: str | None  # compile_or_syntax_error | type_or_lint_error | test_failure | build_failure | None
    repair_status: str
    is_genuine_false_green: bool
    reason: str

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)


def parse_verify_outcome(rc: int, doc: dict[str, Any], elapsed_s: float, raw_err: str = "") -> VerifyOutcome:
    infra = bool(
        doc.get("infra_timeout")
        or doc.get("non_json_output")
        or doc.get("json_decode_error")
        or (rc not in (0, 1))
    )
    summary = doc.get("summary") or {}
    failed_actions: list[str] = []
    failure_codes: list[str] = []
    for act in doc.get("actions") or []:
        if not isinstance(act, dict):
            continue
        code = act.get("code")
        if code and code != "ok":
            failed_actions.append(str(act.get("action") or ""))
            failure_codes.append(str(code))
    return VerifyOutcome(
        rc=rc,
        ok=doc.get("ok"),
        complete=doc.get("complete"),
        infra_error=infra,
        executed_actions=int(summary.get("executed", 0)) if isinstance(summary, dict) else 0,
        local_hits=int(summary.get("local_hits", 0)) if isinstance(summary, dict) else 0,
        failed_actions=failed_actions,
        failure_codes=failure_codes,
        elapsed_s=elapsed_s,
        error_detail=str(doc.get("error") or raw_err or "")[:240],
    )


def infer_kill_kind(verify: VerifyOutcome, doc: dict[str, Any]) -> str:
    joined_actions = " ".join(verify.failed_actions).lower()
    if any(k in joined_actions for k in ("typing", "typecheck", "mypy", "ruff", "lint")):
        return "type_or_lint_error"
    if "test_failed" in verify.failure_codes:
        # Check if a command_test actually failed during compilation inside TAP
        for act in doc.get("actions") or []:
            if not isinstance(act, dict) or act.get("code") == "ok":
                continue
            for d in act.get("diagnostics") or []:
                msg = str((d or {}).get("message") or "").lower()
                if any(tok in msg for tok in ("syntaxerror", "error:", "error[e", "ts1", "ts2")):
                    if "compile" in joined_actions or "build" in joined_actions:
                        return "compile_or_syntax_error"
        return "test_failure"
    if "action_failed" in verify.failure_codes:
        for act in doc.get("actions") or []:
            if not isinstance(act, dict) or act.get("code") == "ok":
                continue
            for d in act.get("diagnostics") or []:
                msg = str((d or {}).get("message") or "").lower()
                if any(tok in msg for tok in ("error[e", "syntax", "mismatched types", "error:", "ts1", "ts2")):
                    return "compile_or_syntax_error"
        return "build_failure"
    return "test_failure"


def classify_repair(
    repair_warm: VerifyOutcome | None,
    repair_clean: VerifyOutcome | None = None,
) -> str:
    if repair_warm is None:
        return "not_applicable"
    if repair_warm.is_green:
        return "passed"
    if repair_clean is not None and repair_clean.is_green:
        return "repair_cache_problem"
    return "repair_failed"


def classify_trial(
    *,
    applied: bool,
    apply_error: str | None,
    unsupported_reason: str | None,
    ordinary_verify: VerifyOutcome | None,
    ordinary_doc: dict[str, Any] | None,
    full_verify: VerifyOutcome | None,
    clean_store_verify: VerifyOutcome | None,
    oracle_passed: bool | None,
    oracle_infra_error: bool,
    oracle_failure_kind: str | None,
    oracle_kind: str | None,
    repair_warm: VerifyOutcome | None,
    repair_clean: VerifyOutcome | None = None,
) -> Classification:
    """Pure, deterministic state machine classifying one mutation trial."""
    if not applied:
        return Classification(
            verdict="invalid_patch",
            kill_kind=None,
            repair_status="not_applicable",
            is_genuine_false_green=False,
            reason=f"Patch rejected before execution: {apply_error or 'unknown'}",
        )

    repair_status = classify_repair(repair_warm, repair_clean)

    if unsupported_reason:
        return Classification(
            verdict="unsupported",
            kill_kind=None,
            repair_status=repair_status,
            is_genuine_false_green=False,
            reason=f"Unsupported lane: {unsupported_reason}",
        )

    if ordinary_verify is None or ordinary_verify.infra_error:
        return Classification(
            verdict="infra_error",
            kill_kind=None,
            repair_status=repair_status,
            is_genuine_false_green=False,
            reason=f"Ordinary anneal verify hit infra error: {ordinary_verify.error_detail if ordinary_verify else 'missing'}",
        )

    # Check if repair uncovered a stale-failure cache bug (even if mutant itself was killed!)
    if repair_status == "repair_cache_problem":
        return Classification(
            verdict="cache_problem",
            kill_kind=None,
            repair_status=repair_status,
            is_genuine_false_green=False,
            reason="Warm anneal verify stayed red after reverting mutant while fresh clean-store verify passed",
        )

    # Branch 1: Ordinary Anneal verify caught the mutant (RED)
    if ordinary_verify.is_clean_red:
        kill_kind = infer_kill_kind(ordinary_verify, ordinary_doc or {})
        if oracle_infra_error:
            return Classification(
                verdict="infra_error",
                kill_kind=kill_kind,
                repair_status=repair_status,
                is_genuine_false_green=False,
                reason="Ordinary anneal verify failed cleanly, but independent oracle hit infra_error",
            )
        if oracle_passed is False:
            return Classification(
                verdict="killed",
                kill_kind=kill_kind,
                repair_status=repair_status,
                is_genuine_false_green=False,
                reason=f"Killed by ordinary anneal verify ({kill_kind}) and confirmed by {oracle_kind or 'independent_oracle'}",
            )
        if oracle_passed is None:
            return Classification(
                verdict="unconfirmed_kill",
                kill_kind=kill_kind,
                repair_status=repair_status,
                is_genuine_false_green=False,
                reason=f"Caught by ordinary anneal verify ({kill_kind}) with no second independent oracle result",
            )
        # Ordinary verify failed while independent native oracle passed
        return Classification(
            verdict="anneal_only_failure",
            kill_kind=kill_kind,
            repair_status=repair_status,
            is_genuine_false_green=False,
            reason=f"Ordinary anneal verify failed ({kill_kind}) while independent oracle passed",
        )

    # Branch 2: Ordinary Anneal verify returned GREEN (`ok: true, complete: true`)
    if ordinary_verify.is_green:
        # Step 2a: Did `anneal verify --full` (same store) catch it? -> SELECTION MISS!
        if full_verify is not None:
            if full_verify.infra_error:
                return Classification(
                    verdict="infra_error",
                    kill_kind=None,
                    repair_status=repair_status,
                    is_genuine_false_green=False,
                    reason=f"anneal verify --full hit infra error: {full_verify.error_detail}",
                )
            if full_verify.is_clean_red:
                return Classification(
                    verdict="selection_miss",
                    kill_kind=None,
                    repair_status=repair_status,
                    is_genuine_false_green=True,
                    reason="Ordinary affected `anneal verify` returned green while `anneal verify --full` failed",
                )

        # Step 2b: Did a fresh clean-store `anneal verify --full` catch it? -> CACHE PROBLEM!
        if clean_store_verify is not None:
            if clean_store_verify.infra_error:
                return Classification(
                    verdict="infra_error",
                    kill_kind=None,
                    repair_status=repair_status,
                    is_genuine_false_green=False,
                    reason=f"Clean-store verify hit infra error: {clean_store_verify.error_detail}",
                )
            if clean_store_verify.is_clean_red:
                return Classification(
                    verdict="cache_problem",
                    kill_kind=None,
                    repair_status=repair_status,
                    is_genuine_false_green=True,
                    reason="Warm `anneal verify` returned stale green while fresh clean-store verify failed",
                )

        # Step 2c: Check independent native/full oracle
        if oracle_infra_error:
            return Classification(
                verdict="infra_error",
                kill_kind=None,
                repair_status=repair_status,
                is_genuine_false_green=False,
                reason="Independent oracle hit infra_error while ordinary verify passed",
            )
        if oracle_passed is False:
            return Classification(
                verdict="coverage_false_green",
                kill_kind=oracle_failure_kind,
                repair_status=repair_status,
                is_genuine_false_green=True,
                reason=f"Ordinary & full Anneal verify returned green, but independent {oracle_kind} failed ({oracle_failure_kind})",
            )
        if oracle_passed is True:
            return Classification(
                verdict="equivalent_or_surviving",
                kill_kind=None,
                repair_status=repair_status,
                is_genuine_false_green=False,
                reason=f"Both ordinary Anneal verify and independent {oracle_kind or 'independent_oracle'} passed",
            )
        return Classification(
            verdict="unconfirmed_green",
            kill_kind=None,
            repair_status=repair_status,
            is_genuine_false_green=False,
            reason="Ordinary, full, and clean-store Anneal verify passed, but no independent non-Anneal oracle ran",
        )

    # Incomplete or unexpected verify verdict
    return Classification(
        verdict="infra_error",
        kill_kind=None,
        repair_status=repair_status,
        is_genuine_false_green=False,
        reason=f"Unexpected verify state: rc={ordinary_verify.rc} ok={ordinary_verify.ok} complete={ordinary_verify.complete}",
    )
