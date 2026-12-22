"""JSONL records, CLI integer lists, and `anneal --json` result parsing."""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any


def load_jsonl(path: Path) -> list[dict[str, Any]]:
    records: list[dict[str, Any]] = []
    with path.open("r", encoding="utf-8") as fh:
        for line in fh:
            line = line.strip()
            if not line:
                continue
            records.append(json.loads(line))
    return records


def write_jsonl(path: Path, records: list[dict[str, Any]]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("w", encoding="utf-8") as fh:
        for rec in records:
            fh.write(json.dumps(rec, sort_keys=True) + "\n")


def parse_int_csv(raw: str, *, min_val: int, max_val: int, label: str) -> list[int]:
    vals: list[int] = []
    for tok in raw.split(","):
        tok = tok.strip()
        if not tok:
            continue
        try:
            v = int(tok)
        except ValueError as exc:
            raise ValueError(f"Invalid integer `{tok}` in {label}") from exc
        if v < min_val or v > max_val:
            raise ValueError(f"{label} value {v} out of range [{min_val}, {max_val}]")
        vals.append(v)
    if not vals:
        raise ValueError(f"{label} must contain at least one integer")
    return vals


def extract_failed_actions(parsed: dict[str, Any] | None) -> list[dict[str, Any]]:
    """Summarize non-`ok` rows of an `anneal build --json` result."""
    if not parsed:
        return []
    out: list[dict[str, Any]] = []
    for row in parsed.get("actions") or []:
        if isinstance(row, dict) and row.get("code") != "ok":
            out.append(
                {
                    "action": row.get("action"),
                    "code": row.get("code"),
                    "exit": row.get("exit"),
                    "message": str(row.get("message") or "")[:240],
                }
            )
    return out
