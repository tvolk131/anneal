#!/usr/bin/env python3
"""Measure Anneal's reliance on native tool internals and resolve audit anchors.

The spec (docs/benchmarks/architecture-audit.json) owns the concern map, the
findings and their portable anchors (file + literal needle, never a line
number). This script is descriptive only: it reports numbers and anchor
status and never fails on a metric. Exit codes: 0 ok, 2 usage/spec error.

  # Describe one tree (defaults to the current checkout):
  python3 -I scripts/architecture-audit/measure.py --root .
  # Compare the frozen baseline with the current checkout:
  python3 -I scripts/architecture-audit/measure.py \
      --root target/architecture/baseline-src --root .
  # Regenerate baseline_metrics inside the spec from spec.baseline.root:
  python3 -I scripts/architecture-audit/measure.py --write-baseline
  # Machine-readable output:
  python3 -I scripts/architecture-audit/measure.py --root . --json
"""
from __future__ import annotations

import argparse
import json
import re
import sys
import tempfile
from pathlib import Path

DEFAULT_SPEC = Path("docs/benchmarks/architecture-audit.json")
TEST_SPLIT = re.compile(r"^\s*#\[cfg\(test\)\]")
RUST_TEST = re.compile(r"^\s*#\[(?:tokio::)?test\b")
PY_TEST = re.compile(r"^\s*def test_")
HEREDOC = re.compile(r"<<'ANNEAL_[A-Z_]+'")
EMBEDDED = re.compile(r'include_str!\("[^"]+\.(?:py|cjs|js|mjs|sh)"\)')
ANNEAL_ENV = re.compile(r"\bANNEAL_[A-Z0-9_]*[A-Z0-9]\b")
TOOL_ENV = re.compile(
    r"\b(?:CARGO|RUSTC|RUSTFLAGS|RUSTDOC|UV|PNPM|NPM|PIP|PYTHON|NODE)_?[A-Z0-9_]*\b"
)
BARE_PREFIXES = {"CARGO", "RUSTC", "RUSTDOC", "UV", "PNPM", "NPM", "PIP", "PYTHON", "NODE"}


def split_production(path: Path, text: str) -> tuple[list[str], list[str]]:
    """Split a file into production and test lines.

    Rust: everything from the first `#[cfg(test)]` onward counts as test code.
    Python files named test_*.py count entirely as tests. Other files are
    production code.
    """
    lines = text.splitlines()
    if path.suffix == ".rs":
        for i, line in enumerate(lines):
            if TEST_SPLIT.match(line):
                return lines[:i], lines[i:]
        return lines, []
    if path.name.startswith("test_"):
        return [], lines
    return lines, []


def expand(root: Path, patterns: list[str]) -> list[Path]:
    seen: dict[str, Path] = {}
    for pattern in patterns:
        for p in sorted(root.glob(pattern)):
            if p.is_file():
                seen[p.relative_to(root).as_posix()] = p
    return [seen[k] for k in sorted(seen)]


def measure_concern(root: Path, concern: dict, markers: dict[str, re.Pattern]) -> dict:
    files = expand(root, concern["files"])
    out = {
        "files": len(files),
        "prod_lines": 0,
        "test_lines": 0,
        "unit_tests": 0,
        "embedded_scripts": 0,
        "anneal_env_gates": 0,
        "tool_env_names": 0,
        "markers": {name: 0 for name in markers},
        "paths": [p.relative_to(root).as_posix() for p in files],
    }
    anneal_env: set[str] = set()
    tool_env: set[str] = set()
    for path in files:
        text = path.read_text(encoding="utf-8", errors="replace")
        prod, test = split_production(path, text)
        out["prod_lines"] += sum(1 for l in prod if l.strip())
        out["test_lines"] += sum(1 for l in test if l.strip())
        out["unit_tests"] += sum(1 for l in test if RUST_TEST.match(l) or PY_TEST.match(l))
        body = "\n".join(prod)
        out["embedded_scripts"] += len(HEREDOC.findall(body)) + len(EMBEDDED.findall(body))
        # Heredoc delimiters (ANNEAL_*_EOF) are not environment gates.
        anneal_env.update(n for n in ANNEAL_ENV.findall(body) if not n.endswith("_EOF"))
        tool_env.update(m for m in TOOL_ENV.findall(body) if m not in BARE_PREFIXES)
        for name, rx in markers.items():
            out["markers"][name] += len(rx.findall(body))
    out["anneal_env_gates"] = len(anneal_env)
    out["tool_env_names"] = len(tool_env)
    return out


def resolve_anchor(root: Path, anchor: dict) -> dict:
    path = root / anchor["file"]
    if not path.is_file():
        return {"status": "file-missing"}
    lines = path.read_text(encoding="utf-8", errors="replace").splitlines()
    hits = [i + 1 for i, line in enumerate(lines) if anchor["needle"] in line]
    if not hits:
        return {"status": "absent"}
    return {"status": "present", "line": hits[0], "occurrences": len(hits)}


def measure(spec: dict, root: Path) -> dict:
    markers = {k: re.compile(v) for k, v in spec["markers"].items()}
    concerns = {c["id"]: measure_concern(root, c, markers) for c in spec["concerns"]}
    totals = {
        key: sum(c[key] for c in concerns.values())
        for key in ("files", "prod_lines", "test_lines", "unit_tests", "embedded_scripts")
    }
    totals["markers"] = {
        k: sum(c["markers"][k] for c in concerns.values()) for k in spec["markers"]
    }
    anchors = {}
    for finding in spec["findings"]:
        for i, anchor in enumerate(finding.get("anchors", [])):
            anchors[f"{finding['id']}#{i}"] = {
                "file": anchor["file"],
                "needle": anchor["needle"],
                **resolve_anchor(root, anchor),
            }
    return {"concerns": concerns, "totals": totals, "anchors": anchors}


def fmt_delta(a: int, b: int) -> str:
    d = b - a
    return f"{a} -> {b} ({'+' if d >= 0 else ''}{d})" if d else str(a)


def render(spec: dict, roots: list[Path], results: list[dict]) -> str:
    out = []
    keys = ["files", "prod_lines", "test_lines", "unit_tests", "embedded_scripts",
            "anneal_env_gates", "tool_env_names"]
    title = " vs ".join(str(r) for r in roots)
    out.append(f"# Native-internals metrics: {title}\n")
    out.append("concern | " + " | ".join(keys))
    for concern in spec["concerns"]:
        cid = concern["id"]
        cells = []
        for key in keys:
            vals = [r["concerns"][cid][key] for r in results]
            cells.append(fmt_delta(vals[0], vals[-1]) if len(vals) > 1 else str(vals[0]))
        out.append(f"{cid} | " + " | ".join(cells))
    out.append("\nmarker category | " + " | ".join(str(r) for r in roots))
    for name in spec["markers"]:
        vals = [r["totals"]["markers"][name] for r in results]
        out.append(f"{name} | " + " | ".join(str(v) for v in vals))
    out.append("\nanchor | file | " + " | ".join(str(r) for r in roots))
    for aid in results[0]["anchors"]:
        cells = []
        for r in results:
            a = r["anchors"][aid]
            cells.append(f"{a['status']}:{a['line']}" if a["status"] == "present" else a["status"])
        out.append(f"{aid} | {results[0]['anchors'][aid]['file']} | " + " | ".join(cells))
    return "\n".join(out)


def strip_paths(result: dict) -> dict:
    slim = json.loads(json.dumps(result))
    for c in slim["concerns"].values():
        c.pop("paths", None)
    for a in slim["anchors"].values():
        a.pop("needle", None)
    return slim


def self_test() -> None:
    spec = {
        "markers": {"fp": r"\.fingerprint"},
        "concerns": [{"id": "c", "files": ["src/*.rs", "x.py"]}],
        "findings": [{"id": "F", "anchors": [
            {"file": "src/a.rs", "needle": "fn keep"},
            {"file": "src/a.rs", "needle": "fn gone"},
            {"file": "nope.rs", "needle": "x"},
        ]}],
    }
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        (root / "src").mkdir()
        (root / "src/a.rs").write_text(
            "fn keep() { let _ = \".fingerprint\"; std::env::var(\"ANNEAL_X\"); }\n"
            "\n#[cfg(test)]\nmod t {\n#[test]\nfn t() { \".fingerprint\"; }\n}\n"
        )
        (root / "x.py").write_text("ANNEAL_X = 1\nUV_OFFLINE = 1\n<<'ANNEAL_EOF'\n")
        r = measure(spec, root)["concerns"]["c"]
        assert r["files"] == 2, r
        assert r["prod_lines"] == 4, r
        assert r["unit_tests"] == 1, r
        assert r["markers"]["fp"] == 1, r
        assert r["anneal_env_gates"] == 1, r
        assert r["tool_env_names"] == 1, r
        assert r["embedded_scripts"] == 1, r
        a = measure(spec, root)["anchors"]
        assert a["F#0"]["status"] == "present" and a["F#0"]["line"] == 1, a
        assert a["F#1"]["status"] == "absent", a
        assert a["F#2"]["status"] == "file-missing", a
    print("self-test ok")


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--spec", type=Path, default=DEFAULT_SPEC)
    ap.add_argument("--root", type=Path, action="append",
                    help="tree to measure; pass twice to compare (first is the reference)")
    ap.add_argument("--json", action="store_true", help="print JSON instead of tables")
    ap.add_argument("--write-baseline", action="store_true",
                    help="store metrics for spec.baseline.root into the spec")
    ap.add_argument("--self-test", action="store_true")
    args = ap.parse_args()
    if args.self_test:
        self_test()
        return 0
    try:
        spec = json.loads(args.spec.read_text(encoding="utf-8"))
    except (OSError, ValueError) as e:
        print(f"cannot read spec {args.spec}: {e}", file=sys.stderr)
        return 2
    if args.write_baseline:
        root = Path(spec["baseline"]["root"])
        if not root.is_dir():
            print(f"baseline root {root} is missing", file=sys.stderr)
            return 2
        spec["baseline_metrics"] = strip_paths(measure(spec, root))
        args.spec.write_text(json.dumps(spec, indent=2) + "\n", encoding="utf-8")
        print(f"wrote baseline_metrics for {root} into {args.spec}")
        return 0
    roots = args.root or [Path(".")]
    for root in roots:
        if not root.is_dir():
            print(f"root {root} is not a directory", file=sys.stderr)
            return 2
    results = [measure(spec, root) for root in roots]
    if args.json:
        print(json.dumps({str(r): strip_paths(m) for r, m in zip(roots, results)}, indent=2))
    else:
        print(render(spec, roots, results))
    return 0


if __name__ == "__main__":
    sys.exit(main())
