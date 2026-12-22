#!/usr/bin/env python3
"""Offline structural contract checks for Anneal's root self-hosting graph.

Verifies invariants across root `BUILD`, `scripts/outcome-selfhost/BUILD`, and
`anneal.toml` without needing the `anneal` binary or network access:
  1. `anneal.toml` contains no blanket `[[verify.native]]` host CI wrappers.
  2. Every `[[verify.required]]` label is declared in the root or selfhost BUILD
     graph, with positive `min_cases` floors paired only with `kind = "test"`.
  3. Every self-hosted `command_test` explicitly opts into `deterministic = True`
     and declares inputs via `srcs` and/or `deps`.
  4. No `command_test` or `filegroup` declares duplicate source entries.
"""

from __future__ import annotations

import ast
import tomllib
import unittest
from pathlib import Path
from typing import Any

REPO_ROOT = Path.cwd().resolve()


def parse_build_targets(build_path: Path, package: str) -> dict[str, dict[str, Any]]:
    """Parse top-level rule calls from a BUILD file using Python's AST."""
    tree = ast.parse(build_path.read_text(encoding="utf-8"), filename=str(build_path))
    env: dict[str, Any] = {}
    targets: dict[str, dict[str, Any]] = {}
    for stmt in tree.body:
        if isinstance(stmt, ast.Assign) and len(stmt.targets) == 1 and isinstance(stmt.targets[0], ast.Name):
            env[stmt.targets[0].id] = _eval_simple_expr(stmt.value, env)
            continue
        if not isinstance(stmt, ast.Expr) or not isinstance(stmt.value, ast.Call):
            continue
        call = stmt.value
        if not isinstance(call.func, ast.Name):
            continue
        kind = call.func.id
        kwargs: dict[str, Any] = {}
        for kw in call.keywords:
            if kw.arg is None:
                continue
            kwargs[kw.arg] = _eval_simple_expr(kw.value, env)
        name = kwargs.get("name")
        if not isinstance(name, str):
            continue
        label = f"//{package}:{name}"
        if label in targets:
            raise ValueError(f"duplicate target {label} in {build_path}")
        targets[label] = {"kind": kind, "attrs": kwargs, "build": build_path}
    return targets


def _eval_simple_expr(node: ast.AST, env: dict[str, Any]) -> Any:
    if isinstance(node, ast.Name) and node.id in env:
        return env[node.id]
    if isinstance(node, ast.BinOp) and isinstance(node.op, ast.Add):
        left = _eval_simple_expr(node.left, env)
        right = _eval_simple_expr(node.right, env)
        if isinstance(left, str) and isinstance(right, str):
            return left + right
        if isinstance(left, list) and isinstance(right, list):
            return left + right
    if isinstance(node, ast.List):
        return [_eval_simple_expr(elt, env) for elt in node.elts]
    if isinstance(node, ast.Dict):
        return {
            _eval_simple_expr(k, env): _eval_simple_expr(v, env)
            for k, v in zip(node.keys, node.values)
            if k is not None
        }
    return ast.literal_eval(node)


def load_graph_targets(repo_root: Path) -> dict[str, dict[str, Any]]:
    targets: dict[str, dict[str, Any]] = {}
    for rel, pkg in (
        ("BUILD", ""),
        ("scripts/outcome-selfhost/BUILD", "scripts/outcome-selfhost"),
        ("stdlib/compatibility/BUILD", "stdlib/compatibility"),
    ):
        p = repo_root / rel
        if p.is_file():
            targets.update(parse_build_targets(p, pkg))
    return targets


def validate_selfhost_contract(repo_root: Path) -> list[str]:
    """Return a list of contract violation strings (empty when valid)."""
    errors: list[str] = []
    targets = load_graph_targets(repo_root)
    toml_path = repo_root / "anneal.toml"
    cfg = tomllib.loads(toml_path.read_text(encoding="utf-8"))
    verify = cfg.get("verify", {})

    native = verify.get("native", [])
    if native:
        errors.append(
            f"anneal.toml must not wrap wholesale host CI in [[verify.native]] (found {len(native)})"
        )

    required = verify.get("required", [])
    if not required:
        errors.append("anneal.toml has no [[verify.required]] entries")

    seen_req: set[tuple[str, str]] = set()
    for entry in required:
        label = entry.get("target")
        kind = entry.get("kind")
        if label not in targets:
            errors.append(f"[[verify.required]] references undeclared target {label!r}")
        key = (str(label), str(kind))
        if key in seen_req:
            errors.append(f"duplicate [[verify.required]] entry for {label} ({kind})")
        seen_req.add(key)
        min_cases = entry.get("min_cases")
        if min_cases is not None:
            if kind != "test" or not isinstance(min_cases, int) or min_cases <= 0:
                errors.append(
                    f"[[verify.required]] {label}: min_cases={min_cases!r} requires positive int and kind='test'"
                )

    for label, info in sorted(targets.items()):
        attrs = info["attrs"]
        srcs = attrs.get("srcs")
        if isinstance(srcs, list):
            if len(srcs) != len(set(srcs)):
                seen: set[str] = set()
                dups = sorted({s for s in srcs if s in seen or seen.add(s)})
                errors.append(f"{label}: duplicate srcs entries: {dups}")
        if info["kind"] == "command_test":
            if attrs.get("deterministic") is not True:
                errors.append(f"{label}: command_test must declare deterministic = True")
            deps = attrs.get("deps")
            if not srcs and not deps:
                errors.append(f"{label}: command_test must declare srcs or deps")
            if isinstance(deps, dict):
                for dep_label in deps:
                    if dep_label not in targets:
                        errors.append(f"{label}: deps references undeclared target {dep_label!r}")

    return errors


class SelfhostGraphContractTests(unittest.TestCase):
    def test_no_native_ci_wrappers_and_all_required_targets_valid(self) -> None:
        errors = validate_selfhost_contract(REPO_ROOT)
        self.assertEqual(errors, [], "\n".join(errors))

    def test_required_targets_cover_corpus_dist_and_core_suites(self) -> None:
        cfg = tomllib.loads((REPO_ROOT / "anneal.toml").read_text(encoding="utf-8"))
        required_targets = {r["target"] for r in cfg.get("verify", {}).get("required", [])}
        for expected in (
            "//:anneal",
            "//:corpus_validation",
            "//:corpus_tests",
            "//:dist_tests",
            "//:dist_preflight",
            "//:rule_assurance_tests",
            "//:differential_tests",
            "//:determinism_tests",
            "//:wasm_research_tests",
            "//:hermit_scripts_check",
            "//scripts/outcome-selfhost:unit_tests",
            "//:selfhost_graph_contract",
        ):
            self.assertIn(expected, required_targets, f"missing required target {expected}")


if __name__ == "__main__":
    unittest.main(verbosity=2)
